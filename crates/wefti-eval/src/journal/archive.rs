//! Binary archive codec v2 of the hierarchical replay units.
//!
//! The archive is self-contained and uses no external codec crate:
//!
//! ```text
//! MAGIC (8 bytes)
//! varint string count, then for each string: varint length, bytes
//! varint body length, body bytes
//! SHA-256 of all preceding bytes (32 bytes)
//! ```
//!
//! Integers are unsigned LEB128 varints. Signed integers use zigzag encoding.
//! Repeated byte strings (paths, variable names, command names) go into the
//! interned string table once, and the body refers to them by index.
//!
//! The decoder is hardened against hostile input. It checks the size limit and the
//! full SHA-256 trailer before it decodes one byte. It checks each count against the
//! remaining bytes and against a per-collection limit before it reserves memory.
//! Each string copy and each collection reservation is charged against one budget of
//! decoded bytes ([`MAX_DECODED_BYTES`]). A short archive that refers to one large
//! interned string many times therefore cannot cause a large allocation.
//!
//! The writer counts the decoded bytes with the same rules. It refuses an archive
//! that the reader would refuse, so the codec never writes an archive that it cannot
//! read again.

use std::collections::HashMap;
use std::mem::size_of;

use sha2::{Digest as _, Sha256};

/// First bytes of a unit archive.
pub(crate) const ARCHIVE_MAGIC: &[u8; 8] = b"RCMKUA\x02\0";

/// Largest unit archive that the codec writes or reads.
pub(crate) const MAX_ARCHIVE_BYTES: usize = 64 << 20;

/// Largest number of bytes that the decoder of one unit archive allocates for strings
/// and collections.
pub(crate) const MAX_DECODED_BYTES: usize = 128 << 20;

/// Largest number of strings in the interned string table.
const MAX_STRINGS: usize = 1 << 22;

/// Length of the SHA-256 integrity trailer.
const TRAILER: usize = 32;

/// Error of the unit archive codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArchiveError {
    /// The archive is larger than [`MAX_ARCHIVE_BYTES`].
    TooLarge,
    /// The archive is too short, has another magic, or fails the SHA-256 check.
    Integrity,
    /// The archive body is malformed.
    Malformed,
}

/// Writer of one unit archive.
#[derive(Default)]
pub(crate) struct Writer {
    body: Vec<u8>,
    strings: Vec<Vec<u8>>,
    index: HashMap<Vec<u8>, u32>,
    table_bytes: usize,
    decoded: usize,
    failed: bool,
}

impl Writer {
    /// A writer that keeps the interned string table of `other` and has an empty body.
    /// An archive that refers only to strings of the table encodes to the same body
    /// bytes in both writers.
    pub(crate) fn with_table(other: Self) -> Self {
        Self {
            body: Vec::new(),
            strings: other.strings,
            index: other.index,
            table_bytes: other.table_bytes,
            decoded: 0,
            failed: false,
        }
    }

    /// Length of the body.
    pub(crate) fn body_len(&self) -> usize {
        self.body.len()
    }

    /// Encoded size of the interned string table, with a varint length for each string.
    pub(crate) fn table_bytes(&self) -> usize {
        self.table_bytes
    }

    /// Bytes that the reader allocates for the body written so far, without the string
    /// table.
    pub(crate) fn decoded(&self) -> usize {
        self.decoded
    }

    /// Bytes that the reader allocates for the interned string table.
    pub(crate) fn table_decoded(&self) -> usize {
        self.strings.len().saturating_mul(size_of::<&[u8]>())
    }

    /// Clear the body and the decoded-byte count. Keep the string table. Return `true`
    /// when a write since the last reset failed.
    pub(crate) fn reset_body(&mut self) -> bool {
        self.body.clear();
        self.decoded = 0;
        std::mem::take(&mut self.failed)
    }

    /// Write one byte.
    pub(crate) fn u8(&mut self, value: u8) {
        self.body.push(value);
    }

    /// Write a `bool` as one byte.
    pub(crate) fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    /// Write an unsigned LEB128 varint.
    pub(crate) fn varint(&mut self, value: u64) {
        write_varint(&mut self.body, value);
    }

    /// Write a `u32` as a varint.
    pub(crate) fn u32(&mut self, value: u32) {
        self.varint(u64::from(value));
    }

    /// Write a `usize` as a varint.
    pub(crate) fn usize(&mut self, value: usize) {
        self.varint(value as u64);
    }

    /// Write a signed integer with zigzag encoding.
    pub(crate) fn i64(&mut self, value: i64) {
        self.varint(((value << 1) ^ (value >> 63)) as u64);
    }

    /// Write raw 32 bytes.
    pub(crate) fn digest(&mut self, bytes: &[u8; 32]) {
        self.body.extend_from_slice(bytes);
    }

    /// Write the length of a collection of `T` that the reader reads with
    /// [`Reader::list`] or [`Reader::reserve`] with the same `max`. Count the reserved
    /// bytes, and fail the archive when `len` is above `max`.
    pub(crate) fn len<T>(&mut self, len: usize, max: usize) {
        if len > max {
            self.failed = true;
        }
        self.charge(len.saturating_mul(size_of::<T>()));
        self.usize(len);
    }

    fn charge(&mut self, bytes: usize) {
        self.decoded = self.decoded.saturating_add(bytes);
    }

    /// Write a byte string inline: varint length, then the bytes.
    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        self.charge(bytes.len());
        self.usize(bytes.len());
        self.body.extend_from_slice(bytes);
    }

    /// Write a byte string as an index into the interned string table.
    pub(crate) fn str(&mut self, bytes: &[u8]) {
        self.charge(bytes.len());
        let index = match self.index.get(bytes) {
            Some(&index) => index,
            None => {
                let Ok(index) = u32::try_from(self.strings.len()) else {
                    self.failed = true;
                    return;
                };
                if self.strings.len() >= MAX_STRINGS {
                    self.failed = true;
                    return;
                }
                self.table_bytes = self
                    .table_bytes
                    .saturating_add(bytes.len())
                    .saturating_add(varint_len(bytes.len() as u64));
                self.strings.push(bytes.to_vec());
                self.index.insert(bytes.to_vec(), index);
                index
            }
        };
        self.u32(index);
    }

    /// Write an optional byte string: a presence byte, then the string.
    pub(crate) fn opt_bytes(&mut self, bytes: Option<&[u8]>) {
        match bytes {
            None => self.u8(0),
            Some(bytes) => {
                self.u8(1);
                self.bytes(bytes);
            }
        }
    }

    /// Finish the archive: string table, body, and SHA-256 trailer.
    pub(crate) fn finish(self) -> Result<Vec<u8>, ArchiveError> {
        if self.failed || self.decoded.saturating_add(self.table_decoded()) > MAX_DECODED_BYTES {
            return Err(ArchiveError::TooLarge);
        }
        let mut out = Vec::with_capacity(self.body.len().saturating_add(64));
        out.extend_from_slice(ARCHIVE_MAGIC);
        write_varint(&mut out, self.strings.len() as u64);
        for string in &self.strings {
            write_varint(&mut out, string.len() as u64);
            out.extend_from_slice(string);
            if out.len() > MAX_ARCHIVE_BYTES {
                return Err(ArchiveError::TooLarge);
            }
        }
        write_varint(&mut out, self.body.len() as u64);
        out.extend_from_slice(&self.body);
        if out.len().saturating_add(TRAILER) > MAX_ARCHIVE_BYTES {
            return Err(ArchiveError::TooLarge);
        }
        let digest: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&digest);
        Ok(out)
    }
}

/// Number of bytes of the varint encoding of `value`.
pub(crate) fn varint_len(value: u64) -> usize {
    let bits = 64 - value.leading_zeros() as usize;
    bits.div_ceil(7).max(1)
}

pub(super) fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read an unsigned LEB128 varint. Reject overlong and overflowing encodings.
pub(super) fn read_varint(mut next: impl FnMut() -> Option<u8>) -> Option<u64> {
    let mut value = 0_u64;
    for shift in (0..64).step_by(7) {
        let byte = next()?;
        let low = u64::from(byte & 0x7f);
        if shift == 63 && low > 1 {
            return None;
        }
        value |= low << shift;
        if byte & 0x80 == 0 {
            return (byte != 0 || shift == 0).then_some(value);
        }
    }
    None
}

/// Reader of one unit archive.
pub(crate) struct Reader<'a> {
    body: &'a [u8],
    pos: usize,
    strings: Vec<&'a [u8]>,
    budget: usize,
}

impl<'a> Reader<'a> {
    /// Check the size limit, the SHA-256 trailer, and the magic, then read the string
    /// table. Return the reader positioned at the start of the body.
    pub(crate) fn open(bytes: &'a [u8]) -> Result<Self, ArchiveError> {
        if bytes.len() > MAX_ARCHIVE_BYTES {
            return Err(ArchiveError::TooLarge);
        }
        let (payload, trailer) = bytes
            .split_at_checked(
                bytes
                    .len()
                    .checked_sub(TRAILER)
                    .ok_or(ArchiveError::Integrity)?,
            )
            .ok_or(ArchiveError::Integrity)?;
        let digest: [u8; 32] = Sha256::digest(payload).into();
        if digest.as_slice() != trailer {
            return Err(ArchiveError::Integrity);
        }
        let rest = payload
            .strip_prefix(ARCHIVE_MAGIC.as_slice())
            .ok_or(ArchiveError::Integrity)?;
        let mut header = Reader {
            body: rest,
            pos: 0,
            strings: Vec::new(),
            budget: MAX_DECODED_BYTES,
        };
        // Each string needs at least its one-byte length.
        let strings = header.list::<&[u8]>(1, MAX_STRINGS, Reader::raw_bytes)?;
        let body_len = header.count(1)?;
        let start = header.pos;
        let end = start.checked_add(body_len).ok_or(ArchiveError::Malformed)?;
        if end != rest.len() {
            return Err(ArchiveError::Malformed);
        }
        let body = rest.get(start..end).ok_or(ArchiveError::Malformed)?;
        Ok(Reader {
            body,
            pos: 0,
            strings,
            budget: header.budget,
        })
    }

    /// Charge `bytes` decoded bytes against the budget of the archive.
    fn charge(&mut self, bytes: usize) -> Result<(), ArchiveError> {
        self.budget = self
            .budget
            .checked_sub(bytes)
            .ok_or(ArchiveError::TooLarge)?;
        Ok(())
    }

    /// Read the length of a collection of `T` that [`Writer::len`] wrote. Check it
    /// against the remaining bytes (each item takes at least `min_item_bytes`) and
    /// against `max`, charge the reservation, and return the length with an empty
    /// vector of that capacity.
    pub(crate) fn reserve<T>(
        &mut self,
        min_item_bytes: usize,
        max: usize,
    ) -> Result<(usize, Vec<T>), ArchiveError> {
        let count = self.count(min_item_bytes)?;
        if count > max {
            return Err(ArchiveError::Malformed);
        }
        self.charge(count.saturating_mul(size_of::<T>()))?;
        Ok((count, Vec::with_capacity(count)))
    }

    /// Read a collection that [`Writer::len`] started: the length (see
    /// [`Self::reserve`]), then each item with `item`.
    pub(crate) fn list<T>(
        &mut self,
        min_item_bytes: usize,
        max: usize,
        mut item: impl FnMut(&mut Self) -> Result<T, ArchiveError>,
    ) -> Result<Vec<T>, ArchiveError> {
        let (count, mut items) = self.reserve(min_item_bytes, max)?;
        for _ in 0..count {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn remaining(&self) -> usize {
        self.body.len().saturating_sub(self.pos)
    }

    /// Read one byte.
    pub(crate) fn u8(&mut self) -> Result<u8, ArchiveError> {
        let byte = *self.body.get(self.pos).ok_or(ArchiveError::Malformed)?;
        self.pos += 1;
        Ok(byte)
    }

    /// Read a `bool` byte. Reject values other than 0 and 1.
    pub(crate) fn bool(&mut self) -> Result<bool, ArchiveError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ArchiveError::Malformed),
        }
    }

    /// Read an unsigned LEB128 varint. Reject overlong and overflowing encodings.
    pub(crate) fn varint(&mut self) -> Result<u64, ArchiveError> {
        read_varint(|| self.u8().ok()).ok_or(ArchiveError::Malformed)
    }

    /// Read a varint that fits in `u32`.
    pub(crate) fn u32(&mut self) -> Result<u32, ArchiveError> {
        u32::try_from(self.varint()?).map_err(|_| ArchiveError::Malformed)
    }

    /// Read a varint that fits in `usize`.
    pub(crate) fn usize(&mut self) -> Result<usize, ArchiveError> {
        usize::try_from(self.varint()?).map_err(|_| ArchiveError::Malformed)
    }

    /// Read a zigzag-encoded signed integer.
    pub(crate) fn i64(&mut self) -> Result<i64, ArchiveError> {
        let raw = self.varint()?;
        Ok(((raw >> 1) as i64) ^ -((raw & 1) as i64))
    }

    /// Read a count of items that each take at least `min_item_bytes` bytes. Reject a
    /// count that the remaining bytes cannot hold, before any allocation.
    pub(crate) fn count(&mut self, min_item_bytes: usize) -> Result<usize, ArchiveError> {
        let count = self.usize()?;
        if count > self.remaining() / min_item_bytes.max(1) {
            return Err(ArchiveError::Malformed);
        }
        Ok(count)
    }

    /// Read raw 32 bytes.
    pub(crate) fn digest(&mut self) -> Result<[u8; 32], ArchiveError> {
        let end = self.pos.checked_add(32).ok_or(ArchiveError::Malformed)?;
        let bytes = self
            .body
            .get(self.pos..end)
            .ok_or(ArchiveError::Malformed)?;
        let mut out = [0_u8; 32];
        out.copy_from_slice(bytes);
        self.pos = end;
        Ok(out)
    }

    fn raw_bytes(&mut self) -> Result<&'a [u8], ArchiveError> {
        let len = self.count(1)?;
        let end = self.pos.checked_add(len).ok_or(ArchiveError::Malformed)?;
        let bytes = self
            .body
            .get(self.pos..end)
            .ok_or(ArchiveError::Malformed)?;
        self.pos = end;
        Ok(bytes)
    }

    /// Read an inline byte string.
    pub(crate) fn bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        let bytes = self.raw_bytes()?;
        self.charge(bytes.len())?;
        Ok(bytes.to_vec())
    }

    /// Read a byte string from the interned string table.
    pub(crate) fn str(&mut self) -> Result<Vec<u8>, ArchiveError> {
        let index = self.usize()?;
        let bytes = *self.strings.get(index).ok_or(ArchiveError::Malformed)?;
        self.charge(bytes.len())?;
        Ok(bytes.to_vec())
    }

    /// Read an optional inline byte string.
    pub(crate) fn opt_bytes(&mut self) -> Result<Option<Vec<u8>>, ArchiveError> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.bytes().map(Some),
            _ => Err(ArchiveError::Malformed),
        }
    }

    /// Check that the whole body was read.
    pub(crate) fn finish(&self) -> Result<(), ArchiveError> {
        if self.pos == self.body.len() {
            Ok(())
        } else {
            Err(ArchiveError::Malformed)
        }
    }
}

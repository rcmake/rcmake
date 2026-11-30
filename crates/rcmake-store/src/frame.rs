use std::cell::RefCell;
use std::io;

use crate::Digest;

const VERSION: u8 = 1;
pub(crate) const HEADER_LEN: usize = 8 + 1 + 8;
const FOOTER_LEN: usize = 32;

pub(crate) const ENTRY_MAGIC: &[u8; 8] = b"RCMENTRY";
pub(crate) const BLOB_MAGIC: &[u8; 8] = b"RCM_BLOB";
pub(crate) const ENTRY_LIMIT: usize = 16 * 1024 * 1024;
const LEVEL: i32 = 3;

thread_local! {
    // A new compression context for each frame costs more than a small frame.
    static COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { RefCell::new(None) };
}

/// Compress with the context of this thread. Use a temporary context if that
/// context is not available.
fn compress(payload: &[u8]) -> io::Result<Vec<u8>> {
    COMPRESSOR
        .try_with(|slot| {
            let mut slot = slot.try_borrow_mut().ok()?;
            if slot.is_none() {
                *slot = Some(zstd::bulk::Compressor::new(LEVEL).ok()?);
            }
            Some(slot.as_mut()?.compress(payload))
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| zstd::bulk::compress(payload, LEVEL))
}

pub(crate) fn disk_limit(limit: usize) -> u64 {
    (HEADER_LEN + zstd::zstd_safe::compress_bound(limit) + FOOTER_LEN) as u64
}

pub(crate) fn encode(magic: &[u8; 8], payload: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    if payload.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "Cache payload exceeds its size limit.",
        ));
    }
    let compressed = compress(payload)?;
    let mut bytes = Vec::with_capacity(HEADER_LEN + compressed.len() + FOOTER_LEN);
    bytes.extend_from_slice(magic);
    bytes.push(VERSION);
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&compressed);
    let checksum = Digest::hash(&bytes);
    bytes.extend_from_slice(checksum.as_bytes());
    Ok(bytes)
}

pub(crate) fn decode(magic: &[u8; 8], bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(FOOTER_LEN)?)?;
    let len = payload_len(magic, body)?;
    let compressed = body.get(HEADER_LEN..)?;
    if len > limit
        || Digest::hash(body).as_bytes() != checksum
        || zstd::zstd_safe::find_frame_compressed_size(compressed).ok()? != compressed.len()
    {
        return None;
    }
    let payload = zstd::bulk::decompress(compressed, len).ok()?;
    (payload.len() == len).then_some(payload)
}

pub(crate) fn payload_len(magic: &[u8; 8], bytes: &[u8]) -> Option<usize> {
    let header = bytes
        .get(..HEADER_LEN)?
        .strip_prefix(magic)?
        .strip_prefix(&[VERSION])?;
    usize::try_from(u64::from_le_bytes(header.try_into().ok()?)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame must not depend on the frames that the thread made before it.
    #[test]
    fn reused_context_gives_the_bytes_of_a_new_context() -> io::Result<()> {
        let large: Vec<u8> = (0..1_u32 << 20).flat_map(u32::to_le_bytes).collect();
        let small = b"probe output probe output".to_vec();
        for payload in [&large, &small, &Vec::new(), &large, &small] {
            let frame = encode(ENTRY_MAGIC, payload, ENTRY_LIMIT)?;
            let body = frame.get(HEADER_LEN..frame.len() - FOOTER_LEN);
            assert_eq!(body, Some(&*zstd::bulk::compress(payload, LEVEL)?));
            assert_eq!(
                decode(ENTRY_MAGIC, &frame, ENTRY_LIMIT).as_ref(),
                Some(payload)
            );
        }
        Ok(())
    }

    #[test]
    fn busy_context_still_encodes() -> io::Result<()> {
        let expected = encode(BLOB_MAGIC, b"payload", ENTRY_LIMIT)?;
        COMPRESSOR.with(|slot| {
            let _busy = slot.borrow_mut();
            assert_eq!(encode(BLOB_MAGIC, b"payload", ENTRY_LIMIT)?, expected);
            Ok(())
        })
    }

    #[test]
    fn limit_and_corruption_checks_hold_after_reuse() -> io::Result<()> {
        assert_eq!(
            encode(ENTRY_MAGIC, b"long", 3).map_err(|error| error.kind()),
            Err(io::ErrorKind::FileTooLarge)
        );
        let mut frame = encode(ENTRY_MAGIC, b"payload", ENTRY_LIMIT)?;
        assert_eq!(decode(ENTRY_MAGIC, &frame, 6), None);
        assert_eq!(decode(BLOB_MAGIC, &frame, ENTRY_LIMIT), None);
        if let Some(byte) = frame.get_mut(HEADER_LEN) {
            *byte ^= 1;
        }
        assert_eq!(decode(ENTRY_MAGIC, &frame, ENTRY_LIMIT), None);
        Ok(())
    }
}

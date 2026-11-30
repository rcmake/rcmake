use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufReader, ErrorKind, Read, SeekFrom};
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rcmake_base::BString;
use rcmake_host::{
    FileKind, FileTime, Follow, Host, Metadata, ReadSeek, WriteMode, path::to_native,
};
use tar::{Archive, EntryType};

use crate::pattern::Patterns;
use crate::{
    ArchiveError, ExtractRequest, absolute, archive_error, checked_name, emit_names,
    is_mac_metadata_name, read_bounded, relative_path,
};
use crate::{codec, external_filter, seven_zip, tar_budget, timestamp, zip_codec};

mod ar;
pub(super) mod stage;

use stage::{Interval, Stage};

#[derive(Clone, Copy)]
pub(super) enum Listing<'a> {
    Shared,
    Names,
    Details(&'a dyn Fn(FileTime) -> String),
    SharedDetails(&'a dyn Fn(FileTime) -> String),
}

impl<'a> Listing<'a> {
    fn time_formatter(self) -> Option<&'a dyn Fn(FileTime) -> String> {
        match self {
            Self::Details(format) | Self::SharedDetails(format) => Some(format),
            Self::Shared | Self::Names => None,
        }
    }
}

const RATIO: u64 = 200;
const FLOOR: u64 = 1024 * 1024 * 1024;
const TRAILER_BYTES: u64 = 16 * 1024 * 1024;
const MIN_TAR_OVERHEAD: u64 = 64 * 1024;
/// Bounded entry count for large source tarballs such as LLVM.
const MAX_EXTRACT_ENTRIES: usize = 500_000;
/// The largest AppleDouble metadata entry that the macOS tar reader accepts.
const MAX_MAC_METADATA: u64 = 16 * 1024 * 1024;
/// Worker thread bounds for parallel regular-file extraction.
///
/// File creation is bound by the kernel, so even a small machine gains from
/// four workers, and more than eight workers add lock contention.
const PARALLEL_WORKERS: std::ops::RangeInclusive<usize> = 4..=8;
/// Minimum independent regular files in a batch before spawning scoped workers.
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_MIN_FILES: usize = 8;
/// Maximum independent regular files queued in a single extraction batch.
const PARALLEL_BATCH_FILES: usize = 256;
/// Maximum buffered payload bytes in flight across a file-backed extraction batch.
const PARALLEL_BATCH_BYTES: usize = 2 * 1024 * 1024;
/// Maximum cached relative directory paths verified within a single extraction batch.
const MAX_VERIFIED_DIRS: usize = 512;

pub(super) fn size_limit_message(ratio_capped: bool) -> &'static str {
    if ratio_capped {
        "Archive exceeds the size limit (set RCMAKE_EXTRACT_MAX_BYTES to override)"
    } else {
        "Archive exceeds the size limit"
    }
}

struct StreamBudget<R> {
    inner: R,
    limit: u64,
    read: u64,
    ratio_capped: bool,
}

impl<R> StreamBudget<R> {
    fn new(inner: R, limit: u64, ratio_capped: bool) -> Self {
        Self {
            inner,
            limit,
            read: 0,
            ratio_capped,
        }
    }

    fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: Read> Read for StreamBudget<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.read);
        if remaining == 0 {
            let mut probe = [0_u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            return Err(io::Error::other(size_limit_message(self.ratio_capped)));
        }
        let max = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = match buf.get_mut(..max) {
            Some(target) => self.inner.read(target)?,
            None => self.inner.read(buf)?,
        };
        self.read = self.read.saturating_add(n as u64);
        Ok(n)
    }
}

fn output_limit(host: &dyn Host, archive_len: u64, floor: u64, ratio: u64) -> (u64, bool) {
    if let Some(bytes) = host
        .env_get(b"RCMAKE_EXTRACT_MAX_BYTES")
        .and_then(|value| std::str::from_utf8(&value).ok()?.parse::<u64>().ok())
    {
        return (bytes.min(stage::MAX_BYTES), false);
    }
    let limit = archive_len
        .saturating_mul(ratio)
        .clamp(floor, stage::MAX_BYTES);
    (limit, limit < stage::MAX_BYTES)
}

pub(super) fn run(
    host: &dyn Host,
    archive_path: &Path,
    request: ExtractRequest<'_>,
    listing: Listing<'_>,
) -> Result<Vec<BString>, ArchiveError> {
    run_with_limits(host, archive_path, request, listing, FLOOR, RATIO)
}

pub(super) fn run_with_limits(
    host: &dyn Host,
    archive_path: &Path,
    request: ExtractRequest<'_>,
    listing: Listing<'_>,
    floor: u64,
    ratio: u64,
) -> Result<Vec<BString>, ArchiveError> {
    run_inner(host, archive_path, request, listing, |len| {
        output_limit(host, len, floor, ratio)
    })
}

#[cfg(test)]
pub(super) fn run_with_output_limit(
    host: &dyn Host,
    archive_path: &Path,
    request: ExtractRequest<'_>,
    listing: Listing<'_>,
    limit: u64,
) -> Result<Vec<BString>, ArchiveError> {
    run_inner(host, archive_path, request, listing, |_| (limit, false))
}

#[cfg(test)]
pub(super) fn scan_tar_for_test(
    host: &dyn Host,
    destination: &Path,
    reader: impl Read,
) -> Result<Vec<BString>, ArchiveError> {
    let mut stage = Stage::new(host, destination);
    let mut scan = Scan {
        excludes: Patterns::new(&[])?,
        patterns: Patterns::new(&[])?,
        list_only: false,
        listing: Listing::Shared,
        touch: false,
        confined_links: false,
        collect_names: true,
        names: Vec::new(),
        count: 0,
        bytes_left: stage::MAX_BYTES,
        ratio_capped: false,
        metadata_left: stage::METADATA_BYTES,
        mac_extensions: false,
    };
    scan.tar_headers(reader, &mut stage)?;
    Ok(scan.names)
}

fn run_inner(
    host: &dyn Host,
    archive_path: &Path,
    request: ExtractRequest<'_>,
    listing: Listing<'_>,
    resolve_limit: impl FnOnce(u64) -> (u64, bool),
) -> Result<Vec<BString>, ArchiveError> {
    let options = request.options;
    absolute(archive_path)?;
    if !options.list_only {
        absolute(&options.destination)?;
    }
    let metadata = host.metadata(archive_path, Follow::Yes)?;
    if metadata.kind != FileKind::File {
        return Err(ArchiveError::new(format!(
            "The archive path must point to a regular file: {}",
            archive_path.display()
        )));
    }
    if options.excludes.iter().any(|pattern| pattern.is_empty()) {
        return Err(ArchiveError::new("Failed to add to exclusion list: "));
    }
    let mut source = host.open_read(archive_path)?;
    let len = source.seek(SeekFrom::End(0)).map_err(archive_error)?;
    if len > stage::MAX_BYTES {
        return Err(ArchiveError::new(format!(
            "{}: File too large",
            archive_path.display()
        )));
    }
    let (limit, ratio_capped) = resolve_limit(len);
    source.seek(SeekFrom::Start(0)).map_err(archive_error)?;
    let mut prefix = [0; 16];
    let prefix = prefix
        .get_mut(..len.min(16) as usize)
        .ok_or_else(|| ArchiveError::new("Invalid archive prefix length"))?;
    source.read_exact(prefix).map_err(archive_error)?;
    source.seek(SeekFrom::Start(0)).map_err(archive_error)?;
    let mut staged = Stage::new(host, &options.destination);
    let mut scan = Scan {
        excludes: Patterns::new(&options.excludes)?,
        patterns: Patterns::new(&options.patterns)?,
        list_only: options.list_only,
        listing,
        touch: options.touch,
        confined_links: request.confined_links,
        collect_names: request.collect_names
            || options.list_only
            || options.verbose
            || listing.time_formatter().is_some(),
        names: Vec::new(),
        count: 0,
        bytes_left: limit,
        ratio_capped,
        metadata_left: stage::METADATA_BYTES,
        mac_extensions: request.mac_extensions,
    };
    let entries = if prefix.starts_with(seven_zip::MAGIC) {
        scan.seven_zip(&mut source, len, &mut staged)?
    } else if [b"PK\x03\x04", b"PK\x05\x06", b"PK\x06\x06"]
        .iter()
        .any(|magic| prefix.starts_with(*magic))
    {
        scan.zip(&mut source, len, &host.time_zone(), &mut staged)?
    } else if prefix.starts_with(ar::MAGIC) {
        scan.ar(&mut source, len, &mut staged)?
    } else if let Some(program) = external_filter::detect(prefix) {
        let bytes = external_filter::decompress(
            host,
            archive_path,
            program,
            scan.tar_stream_limit(),
            scan.ratio_capped,
        )?;
        if bytes.starts_with(ar::MAGIC) {
            let decoded_len = bytes.len() as u64;
            let mut cursor = io::Cursor::new(bytes);
            scan.ar(&mut cursor, decoded_len, &mut staged)?
        } else {
            scan.tar_headers(bytes.as_slice(), &mut staged)?
        }
    } else {
        let input =
            BufReader::with_capacity(stage::BUFFER, (&mut source).take(stage::MAX_BYTES + 1));
        match codec::detect(prefix) {
            Some(filter) => {
                let mut decoded = StreamBudget::new(
                    codec::decoder(filter, input)?,
                    scan.tar_stream_limit(),
                    scan.ratio_capped,
                );
                let mut head = [0_u8; 8];
                let mut filled = 0;
                while let Some(slot) = head.get_mut(filled..) {
                    if slot.is_empty() {
                        break;
                    }
                    let count = decoded.read(slot).map_err(archive_error)?;
                    if count == 0 {
                        break;
                    }
                    filled += count;
                }
                let prefix_bytes = head.get(..filled).unwrap_or_default();
                if prefix_bytes == ar::MAGIC {
                    let mut bytes = Vec::with_capacity(filled);
                    bytes.extend_from_slice(prefix_bytes);
                    decoded.read_to_end(&mut bytes).map_err(archive_error)?;
                    let decoded_len = bytes.len() as u64;
                    let mut cursor = io::Cursor::new(bytes);
                    scan.ar(&mut cursor, decoded_len, &mut staged)?
                } else {
                    scan.tar_headers(prefix_bytes.chain(decoded), &mut staged)?
                }
            }
            None => scan.tar_headers(input, &mut staged)?,
        }
    };
    drop(source);
    scan.patterns.finish()?;
    if !entries.is_empty() {
        let mut unpack = Unpack::new(
            host,
            &options.destination,
            scan.bytes_left,
            request.confined_links,
        )?;
        for (entry, payload) in entries {
            if let Err(error) = unpack.entry(entry, payload, &mut staged) {
                // Keep the files that come before the failed entry, as a streaming
                // extraction does.
                unpack.flush_pending(&staged)?;
                return Err(error);
            }
        }
        unpack.finish(&mut staged)?;
    }
    drop(staged);
    emit_names(host, &scan.names, options.verbose);
    Ok(scan.names)
}

struct Scan<'a> {
    patterns: Patterns<'a>,
    excludes: Patterns<'a>,
    list_only: bool,
    listing: Listing<'a>,
    touch: bool,
    confined_links: bool,
    collect_names: bool,
    names: Vec<BString>,
    count: usize,
    bytes_left: u64,
    ratio_capped: bool,
    metadata_left: usize,
    /// Apply the macOS metadata rules of CMake (see [`crate::is_mac_metadata_name`]).
    mac_extensions: bool,
}

type StagedEntry = (Entry, Option<Interval>);

impl Scan<'_> {
    fn size_limit_error(&self) -> ArchiveError {
        ArchiveError::new(size_limit_message(self.ratio_capped))
    }

    fn tar_stream_limit(&self) -> u64 {
        let overhead = (self.bytes_left / 8).clamp(MIN_TAR_OVERHEAD, TRAILER_BYTES);
        self.bytes_left
            .saturating_add(overhead)
            .min(stage::MAX_BYTES)
    }
    fn count_entry(&mut self, name_size: usize) -> Result<(), ArchiveError> {
        self.count += 1;
        if self.count > MAX_EXTRACT_ENTRIES {
            return Err(ArchiveError::new("Archive exceeds the entry or size limit"));
        }
        self.reserve_metadata(name_size.saturating_mul(2).saturating_add(256))
    }

    fn reserve_metadata(&mut self, bytes: usize) -> Result<(), ArchiveError> {
        self.metadata_left = self
            .metadata_left
            .checked_sub(bytes)
            .ok_or_else(|| ArchiveError::new("Archive exceeds the metadata size limit"))?;
        Ok(())
    }

    fn select(&mut self, name: &[u8], path: &Path) -> Result<bool, ArchiveError> {
        let directory = name.ends_with(b"/");
        let included = self.patterns.matches(path, directory)?;
        Ok(included && !self.excludes.excludes(path, directory)?)
    }

    fn path(&self, name: &[u8]) -> Result<PathBuf, ArchiveError> {
        match self.listing {
            Listing::Shared | Listing::SharedDetails(_) => relative_path(name),
            _ => checked_name(name),
        }
    }

    fn reserve_payload(&mut self, size: u64) -> Result<(), ArchiveError> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(size)
            .ok_or_else(|| self.size_limit_error())?;
        Ok(())
    }

    fn tar_headers(
        &mut self,
        reader: impl Read,
        stage: &mut Stage<'_>,
    ) -> Result<Vec<StagedEntry>, ArchiveError> {
        let stream = StreamBudget::new(reader, self.tar_stream_limit(), self.ratio_capped);
        let mut archive = Archive::new(tar_budget::Reader::new(stream));
        let mut entries = Vec::new();
        // The entry after a metadata entry is always a normal entry, whatever its name.
        let mut after_metadata = false;
        for item in archive.entries().map_err(archive_error)? {
            let mut item = item.map_err(archive_error)?;
            let kind = item.header().entry_type();
            self.reserve_payload(item.size())?;
            let name = item.path_bytes();
            self.count_entry(name.len())?;
            if kind.is_pax_global_extensions() {
                continue;
            }
            // Discard the metadata before the path checks and the member patterns,
            // because CMake never extracts or lists it.
            if self.mac_extensions && !after_metadata && is_mac_metadata_name(&name) {
                drop(name);
                let size = item.size();
                skip_mac_metadata(&mut item, size)?;
                after_metadata = true;
                continue;
            }
            after_metadata = false;
            let kind = effective_kind(kind, &name);
            let path = self.path(&name)?;
            if !self.select(&name, &path)? {
                continue;
            }
            if self.collect_names {
                let entry_name = if let Some(format_time) = self.listing.time_formatter() {
                    let name = name.into_owned();
                    let line = tar_listing(&mut item, &name, format_time)?;
                    self.reserve_metadata(line.len().saturating_sub(name.len()))?;
                    line
                } else {
                    BString::from(name.into_owned())
                };
                self.names.push(entry_name);
            }
            if self.list_only {
                continue;
            }
            let data = match kind {
                EntryType::Directory => Data::Directory,
                EntryType::Symlink => {
                    let target = item
                        .link_name_bytes()
                        .ok_or_else(|| ArchiveError::new("The tar symbolic link has no target"))?;
                    self.reserve_metadata(target.len())?;
                    Data::Symlink(symlink_target(&path, &target, self.confined_links)?)
                }
                EntryType::Link => {
                    let target = item
                        .link_name_bytes()
                        .ok_or_else(|| ArchiveError::new("The tar hard link has no target"))?;
                    self.reserve_metadata(target.len())?;
                    let target = relative_path(&target)?;
                    if target.as_os_str().is_empty() || target == path {
                        return Err(ArchiveError::new(format!(
                            "Invalid hard link target for {}",
                            path.display()
                        )));
                    }
                    Data::HardLink(target)
                }
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                    Data::File(item.size())
                }
                EntryType::Fifo | EntryType::Char | EntryType::Block => continue,
                _ => {
                    return Err(ArchiveError::new(format!(
                        "Unsupported tar entry: {}",
                        path.display()
                    )));
                }
            };
            let mode = if matches!(data, Data::Symlink(_) | Data::HardLink(_)) {
                None
            } else {
                Some(item.header().mode().map_err(archive_error)?)
            };
            let mtime = if self.touch || matches!(data, Data::HardLink(_)) {
                None
            } else {
                Some(timestamp::tar_time(&mut item)?)
            };
            let payload = if let Data::File(size) = data {
                Some(stage.payload(size, |output| stage::copy(&mut item, output, size))?)
            } else {
                None
            };
            entries.push((
                Entry {
                    path,
                    data,
                    mode,
                    mtime,
                },
                payload,
            ));
        }
        // Drain trailing padding and compression footers until EOF, bounded by both
        // TRAILER_BYTES and the decoded-stream budget.
        let mut remaining = archive.into_inner().into_inner();
        let consumed_before = remaining.bytes_read();
        if consumed_before < 512 {
            return Err(ArchiveError::new("Invalid tar archive"));
        }
        let mut trailer = (&mut remaining).take(TRAILER_BYTES);
        io::copy(&mut trailer, &mut io::sink()).map_err(archive_error)?;
        if trailer.limit() == 0 {
            let mut probe = [0_u8; 1];
            if remaining.read(&mut probe).map_err(archive_error)? != 0 {
                return Err(self.size_limit_error());
            }
        }
        Ok(entries)
    }

    fn seven_zip(
        &mut self,
        source: &mut dyn ReadSeek,
        len: u64,
        stage: &mut Stage<'_>,
    ) -> Result<Vec<StagedEntry>, ArchiveError> {
        let archive = seven_zip::open(source, len)?;
        let mut entries = Vec::new();
        let mut selected_entries = Vec::new();
        for item in &archive.files {
            self.reserve_payload(item.size)?;
            let mut name = item.name.replace('\\', "/").into_bytes();
            if item.is_directory && !name.ends_with(b"/") {
                name.push(b'/');
            }
            let path = self.path(&name)?;
            self.count_entry(name.len())?;
            let selected = self.select(&name, &path)? && !item.is_anti_item;
            let needs_payload = if selected {
                let mode = seven_zip::mode(item);
                let mtime = seven_zip::time(item);
                let is_link = mode & 0o170000 == 0o120000;
                let needs_payload =
                    !self.list_only || (is_link && self.listing.time_formatter().is_some());
                let data = if item.is_directory {
                    Data::Directory
                } else {
                    Data::File(item.size)
                };
                let order = self.count;
                let name_index = if self.collect_names {
                    let display = match self.listing.time_formatter() {
                        Some(format_time) => listing_line(
                            mode,
                            b"0 ",
                            b"0",
                            &(if is_link { 0 } else { item.size }).to_string(),
                            &format_time(mtime.unwrap_or_default()),
                            &name,
                        ),
                        None => BString::from(name),
                    };
                    let idx = self.names.len();
                    self.names.push(display);
                    Some(idx)
                } else {
                    None
                };
                if is_link && item.size > crate::MAX_NAME_BYTES as u64 {
                    return Err(ArchiveError::new(
                        "The 7-Zip symbolic link target is too long",
                    ));
                }
                needs_payload.then_some((
                    order,
                    name_index,
                    Entry {
                        path,
                        data,
                        mode: Some(mode),
                        mtime: if self.touch { None } else { mtime },
                    },
                    is_link,
                ))
            } else {
                None
            };
            selected_entries.push(needs_payload);
        }
        if !selected_entries.iter().any(Option::is_some) {
            return Ok(Vec::new());
        }
        seven_zip::read_entries(source, &archive, |item_index, item, reader| {
            let Some((order, name_index, mut entry, is_link)) =
                selected_entries.get_mut(item_index).and_then(Option::take)
            else {
                return stage::copy(reader, &mut io::sink(), item.size);
            };
            let payload = if is_link {
                let target = read_payload(reader, item.size)?;
                self.reserve_metadata(target.len().saturating_mul(2) + 4)?;
                if self.listing.time_formatter().is_some()
                    && let Some(idx) = name_index
                    && let Some(name) = self.names.get_mut(idx)
                {
                    name.extend_from_slice(b" -> ");
                    name.extend_from_slice(&target);
                }
                if !self.list_only {
                    entry.data =
                        Data::Symlink(symlink_target(&entry.path, &target, self.confined_links)?);
                }
                None
            } else if let Data::File(size) = entry.data {
                Some(stage.payload(size, |output| stage::copy(reader, output, size))?)
            } else {
                None
            };
            if !self.list_only {
                entries.push((order, (entry, payload)));
            }
            Ok(())
        })?;
        if selected_entries.iter().any(Option::is_some) {
            return Err(ArchiveError::new("7-Zip archive is missing entry data"));
        }
        entries.sort_unstable_by_key(|(index, _)| *index);
        Ok(entries.into_iter().map(|(_, entry)| entry).collect())
    }

    fn zip(
        &mut self,
        source: &mut dyn ReadSeek,
        len: u64,
        zone: &jiff::tz::TimeZone,
        stage: &mut Stage<'_>,
    ) -> Result<Vec<StagedEntry>, ArchiveError> {
        let archive = zip_codec::open(source, len, self.bytes_left).map_err(|error| {
            if self.ratio_capped && error.message == "Archive exceeds the size limit" {
                self.size_limit_error()
            } else {
                error
            }
        })?;
        self.bytes_left = archive.bytes_left;
        self.reserve_metadata(archive.metadata_bytes())?;
        let mac = if self.mac_extensions {
            Some(MacZip::scan(archive.entries())?)
        } else {
            None
        };
        let mut entries = Vec::new();
        for (index, item) in archive.entries().enumerate() {
            let item = item?;
            if let Some(mac) = &mac {
                if mac.hidden.get(index).copied().unwrap_or(true) {
                    continue;
                }
                if let Some(fork) = mac.fork_of(item.stored_name) {
                    fork.check_mac_metadata(source)?;
                }
            }
            let name: Vec<_> = item
                .name
                .iter()
                .map(|&byte| if byte == b'\\' { b'/' } else { byte })
                .collect();
            self.count_entry(name.len())?;
            let path = self.path(&name)?;
            if !self.select(&name, &path)? {
                continue;
            }

            let kind = item.mode.unwrap_or(0) & 0o170000;
            let is_link = kind == 0o120000;
            let is_dir = name.ends_with(b"/") || kind == 0o040000;
            let formatter = self.listing.time_formatter();
            let mtime = if formatter.is_some() || (!self.list_only && !self.touch) {
                item.time(zone)?
            } else {
                None
            };
            let needs_link = is_link && (!self.list_only || formatter.is_some());
            let link = if needs_link {
                if item.size > crate::MAX_NAME_BYTES as u64 {
                    return Err(ArchiveError::new(
                        "The ZIP symbolic link target is too long",
                    ));
                }
                let mut bytes = Vec::new();
                item.payload(source, &mut bytes)?;
                self.reserve_metadata(bytes.len().saturating_mul(2) + 4)?;
                bytes
            } else {
                Vec::new()
            };
            if self.collect_names {
                let display = if let Some(format_time) = formatter {
                    let mode = item.mode.unwrap_or(if is_dir { 0o40755 } else { 0o100644 });
                    let size = if is_link { 0 } else { item.size };
                    let mut line = listing_line(
                        mode,
                        b"0 ",
                        b"0",
                        &size.to_string(),
                        &format_time(mtime.unwrap_or_default()),
                        &name,
                    );
                    if is_link {
                        line.extend_from_slice(b" -> ");
                        line.extend_from_slice(&link);
                    }
                    line
                } else {
                    BString::from(name)
                };
                self.reserve_metadata(display.len())?;
                self.names.push(display);
            }
            if self.list_only {
                continue;
            }
            let (data, payload) = if is_link {
                let target = symlink_target(&path, &link, self.confined_links)?;
                (Data::Symlink(target), None)
            } else if is_dir {
                (Data::Directory, None)
            } else {
                let interval = stage.payload(item.size, |output| item.payload(source, output))?;
                (Data::File(item.size), Some(interval))
            };
            entries.push((
                Entry {
                    path,
                    data,
                    mode: item.mode,
                    mtime,
                },
                payload,
            ));
        }
        Ok(entries)
    }
}

/// Return the type that CMake gives a tar entry.
///
/// A regular file entry with a name that ends with `/` is a directory, as in
/// old tar formats. This rule includes contiguous (`'7'`) and sparse files.
fn effective_kind(kind: EntryType, name: &[u8]) -> EntryType {
    if name.ends_with(b"/")
        && matches!(
            kind,
            EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse
        )
    {
        EntryType::Directory
    } else {
        kind
    }
}

/// Read and discard one AppleDouble metadata entry as CMake on macOS does.
fn skip_mac_metadata(item: &mut impl Read, size: u64) -> Result<(), ArchiveError> {
    if size > MAX_MAC_METADATA {
        return Err(ArchiveError::new(format!(
            "Problem with archive_read_next_header(): Oversized AppleDouble extension has size {size} > {MAX_MAC_METADATA}"
        )));
    }
    let truncated = || {
        ArchiveError::new(
            "Problem with archive_read_next_header(): Truncated archive detected while reading macOS metadata",
        )
    };
    match io::copy(item, &mut io::sink()) {
        Ok(copied) if copied == size => Ok(()),
        Ok(_) => Err(truncated()),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Err(truncated()),
        Err(error) => Err(archive_error(error)),
    }
}

/// Return `true` for a ZIP entry that CMake on macOS hides as resource fork metadata.
///
/// The rule uses the stored name: a `__MACOSX/` directory entry, or an entry
/// below `__MACOSX/` with a last component that starts with `._`.
fn is_mac_zip_metadata(name: &[u8]) -> bool {
    let last = name.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
    name.starts_with(b"__MACOSX/") && (name.ends_with(b"/") || last.starts_with(b"._"))
}

/// The ZIP entries that the macOS reader of CMake hides, and its resource fork entries.
struct MacZip<'a> {
    /// `true` for a hidden entry, in central directory order.
    hidden: Vec<bool>,
    /// The hidden metadata entries that a visible entry can pair with, by stored name.
    forks: HashMap<&'a [u8], zip_codec::Entry<'a>>,
}

impl<'a> MacZip<'a> {
    /// Classify all entries in central directory order, as libarchive does.
    ///
    /// A visible entry below `__MACOSX/` makes a hidden metadata entry visible
    /// when that entry is its parent and comes earlier in the directory. The
    /// walk to higher parents stops at the first parent that is not hidden metadata.
    fn scan(
        entries: impl Iterator<Item = Result<zip_codec::Entry<'a>, ArchiveError>>,
    ) -> Result<Self, ArchiveError> {
        let mut hidden = Vec::new();
        let mut forks = HashMap::<&[u8], (usize, zip_codec::Entry<'a>)>::new();
        for (index, item) in entries.enumerate() {
            let item = item?;
            let name = item.stored_name;
            let metadata = is_mac_zip_metadata(name);
            hidden.push(metadata);
            if metadata {
                // As in libarchive, a later entry with the same name stays hidden.
                forks.entry(name).or_insert((index, item));
            } else if name.starts_with(b"__MACOSX/") {
                let mut parent = name;
                while let Some(slash) = parent.iter().rposition(|&byte| byte == b'/') {
                    parent = parent.get(..slash).unwrap_or_default();
                    let Some((exposed, _)) = forks.remove(parent) else {
                        break;
                    };
                    if let Some(flag) = hidden.get_mut(exposed) {
                        *flag = false;
                    }
                }
            }
        }
        Ok(Self {
            hidden,
            forks: forks
                .into_iter()
                .map(|(name, (_, entry))| (name, entry))
                .collect(),
        })
    }

    /// Return the metadata entry `__MACOSX/<dir>/._<name>` of a visible entry `<dir>/<name>`.
    fn fork_of(&self, name: &[u8]) -> Option<&zip_codec::Entry<'a>> {
        if self.forks.is_empty() || name.starts_with(b"__MACOSX/") {
            return None;
        }
        let split = name
            .iter()
            .rposition(|&byte| byte == b'/')
            .map_or(0, |slash| slash + 1);
        let (parent, base) = name.split_at(split);
        let key = [b"__MACOSX/".as_slice(), parent, b"._", base].concat();
        self.forks.get(key.as_slice())
    }
}

fn tar_listing<R: Read>(
    item: &mut tar::Entry<'_, R>,
    name: &[u8],
    format_time: &dyn Fn(FileTime) -> String,
) -> Result<BString, ArchiveError> {
    let time = format_time(timestamp::tar_time(item)?);
    let header = item.header();
    let kind = effective_kind(header.entry_type(), name);
    let file_type = match kind {
        EntryType::Directory => 0o40000,
        EntryType::Symlink => 0o120000,
        EntryType::Char => 0o20000,
        EntryType::Block => 0o60000,
        EntryType::Fifo => 0o10000,
        _ => 0o100000,
    };
    let mode = file_type | (header.mode().map_err(archive_error)? & 0o7777);
    let uid = format!("{} ", header.uid().unwrap_or_default());
    let gid = header.gid().unwrap_or_default().to_string();
    let owner = header
        .username_bytes()
        .filter(|name| !name.is_empty())
        .unwrap_or(uid.as_bytes());
    let group = header
        .groupname_bytes()
        .filter(|name| !name.is_empty())
        .unwrap_or(gid.as_bytes());
    let size = if matches!(kind, EntryType::Char | EntryType::Block) {
        let major = header
            .device_major()
            .map_err(archive_error)?
            .unwrap_or_default();
        let minor = header
            .device_minor()
            .map_err(archive_error)?
            .unwrap_or_default();
        format!("{major},{minor}")
    } else {
        item.size().to_string()
    };
    let mut line = listing_line(mode, owner, group, &size, &time, name);
    if let Some(target) = item
        .link_name_bytes()
        .filter(|_| matches!(kind, EntryType::Link | EntryType::Symlink))
    {
        if target.len() > crate::MAX_NAME_BYTES {
            return Err(ArchiveError::new("The tar link target is too long"));
        }
        line.extend_from_slice(if kind == EntryType::Link {
            b" link to "
        } else {
            b" -> "
        });
        line.extend_from_slice(&target);
    }
    Ok(line)
}

fn listing_line(
    mode: u32,
    owner: &[u8],
    group: &[u8],
    size: &str,
    time: &str,
    name: &[u8],
) -> BString {
    let file_type = match mode & 0o170000 {
        0o40000 => b'd',
        0o120000 => b'l',
        0o20000 => b'c',
        0o60000 => b'b',
        0o10000 => b'p',
        0o140000 => b's',
        _ => b'-',
    };
    let mut line = BString::from([file_type].as_slice());
    for (shift, special) in [(6, b's'), (3, b's'), (0, b't')] {
        line.push(if mode & (0o4 << shift) != 0 {
            b'r'
        } else {
            b'-'
        });
        line.push(if mode & (0o2 << shift) != 0 {
            b'w'
        } else {
            b'-'
        });
        let execute = mode & (0o1 << shift) != 0;
        let special_bit = 0o1000 << (shift / 3);
        line.push(match (execute, mode & special_bit != 0) {
            (true, true) => special,
            (false, true) => special.to_ascii_uppercase(),
            (true, false) => b'x',
            (false, false) => b'-',
        });
    }
    line.extend_from_slice(b"  0 ");
    line.extend_from_slice(owner);
    line.extend(std::iter::repeat_n(
        b' ',
        6_usize.saturating_sub(owner.len()) + 1,
    ));
    line.extend_from_slice(group);
    let width = (13_usize.saturating_sub(group.len())).max(size.len() + 1);
    line.extend_from_slice(format!("{size:>width$} {time} ").as_bytes());
    line.extend_from_slice(name);
    line
}

struct Entry {
    path: PathBuf,
    data: Data,
    mode: Option<u32>,
    mtime: Option<FileTime>,
}

enum Data {
    Directory,
    File(u64),
    Symlink(PathBuf),
    HardLink(PathBuf),
}

fn symlink_target(link: &Path, target: &[u8], confined: bool) -> Result<PathBuf, ArchiveError> {
    let error = || {
        ArchiveError::new(format!(
            "Invalid symbolic link target for {}",
            link.display()
        ))
    };
    if target.is_empty() || target.contains(&0) || target.len() > crate::MAX_NAME_BYTES {
        return Err(error());
    }
    let path = to_native(target);
    if confined {
        if crate::rooted(target) || path.components().count() > crate::MAX_DEPTH {
            return Err(error());
        }
        resolve_link(link, &path).ok_or_else(error)?;
    }
    Ok(path)
}

fn resolve_link(link: &Path, target: &Path) -> Option<PathBuf> {
    let mut path = link.parent()?.to_owned();
    let mut has_name = false;
    for part in target.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if !has_name && path.pop() => {}
            Component::Normal(name)
                if !cfg!(windows) || !crate::unsafe_windows_name(name.as_encoded_bytes()) =>
            {
                has_name = true;
                path.push(name);
            }
            _ => return None,
        }
    }
    Some(path)
}

pub(super) fn read_payload(reader: impl Read, size: u64) -> Result<Vec<u8>, ArchiveError> {
    let data = read_bounded(reader, size)?;
    check_payload_size(&data, size)?;
    Ok(data)
}

fn check_payload_size(data: &[u8], size: u64) -> Result<(), ArchiveError> {
    if data.len() as u64 != size {
        return Err(ArchiveError::new(
            "Archive entry size does not match its header",
        ));
    }
    Ok(())
}

struct PendingFile {
    relative: PathBuf,
    path: PathBuf,
    range: Range<usize>,
    mode: Option<u32>,
    mtime: Option<FileTime>,
}

fn fold_path(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            if !out.is_empty() {
                out.push(b'/');
            }
            if let Some(text) = part.to_str() {
                out.extend_from_slice(text.to_lowercase().as_bytes());
            } else {
                out.extend_from_slice(&part.as_encoded_bytes().to_ascii_lowercase());
            }
        }
    }
    out
}

struct Unpack<'a> {
    host: &'a dyn Host,
    root: PathBuf,
    /// Relative directory paths already verified or created as directories that are
    /// not symbolic links. The set is bounded, and symbolic link and hard link
    /// entries clear it.
    verified_dirs: HashSet<PathBuf>,
    directories: BTreeMap<PathBuf, (Option<u32>, Option<FileTime>)>,
    regular_members: Option<BTreeMap<PathBuf, (u64, u64)>>,
    pending: Vec<PendingFile>,
    pending_folded_paths: HashSet<Vec<u8>>,
    pending_folded_ancestors: HashSet<Vec<u8>>,
    pending_bytes: usize,
    batch_buf: Vec<u8>,
    bytes_left: u64,
    /// The number of worker threads for a parallel batch.
    workers: usize,
}

impl<'a> Unpack<'a> {
    fn new(
        host: &'a dyn Host,
        destination: &Path,
        bytes_left: u64,
        confined_links: bool,
    ) -> Result<Self, ArchiveError> {
        host.create_dir_all(destination)?;
        let root = host.canonicalize(destination)?;
        ensure_directory(host, &root, false)?;
        Ok(Self {
            host,
            root,
            verified_dirs: HashSet::new(),
            directories: BTreeMap::new(),
            regular_members: confined_links.then(BTreeMap::new),
            pending: Vec::new(),
            pending_folded_paths: HashSet::new(),
            pending_folded_ancestors: HashSet::new(),
            pending_bytes: 0,
            batch_buf: Vec::new(),
            bytes_left,
            workers: usize::try_from(host.system().cpu_count)
                .unwrap_or(usize::MAX)
                .clamp(*PARALLEL_WORKERS.start(), *PARALLEL_WORKERS.end()),
        })
    }

    fn has_pending_collision(&self, folded: &[u8]) -> bool {
        if self.pending_folded_paths.contains(folded)
            || self.pending_folded_ancestors.contains(folded)
        {
            return true;
        }
        for (idx, &byte) in folded.iter().enumerate() {
            if byte == b'/'
                && let Some(prefix) = folded.get(..idx)
                && self.pending_folded_paths.contains(prefix)
            {
                return true;
            }
        }
        false
    }

    /// Return `true` when a queued file has the folded path or one of its ancestors.
    fn has_pending_file_on_path(&self, folded: &[u8]) -> bool {
        self.pending_folded_paths.contains(folded)
            || folded.iter().enumerate().any(|(idx, &byte)| {
                byte == b'/'
                    && folded
                        .get(..idx)
                        .is_some_and(|prefix| self.pending_folded_paths.contains(prefix))
            })
    }

    fn record_pending_path(&mut self, folded: Vec<u8>) {
        for (idx, &byte) in folded.iter().enumerate() {
            if byte == b'/'
                && let Some(prefix) = folded.get(..idx)
            {
                self.pending_folded_ancestors.insert(prefix.to_vec());
            }
        }
        self.pending_folded_paths.insert(folded);
    }

    fn checked_path(
        &mut self,
        relative: &Path,
        create_parents: bool,
    ) -> Result<PathBuf, ArchiveError> {
        let relative_parent = relative.parent().unwrap_or(Path::new(""));
        if !self.verified_dirs.contains(relative_parent) {
            // The root must already exist. Only directories below it are created.
            self.verify_directory(Path::new(""), false)?;
            let mut ancestor = PathBuf::new();
            for part in relative_parent {
                ancestor.push(part);
                self.verify_directory(&ancestor, create_parents)?;
            }
        }
        Ok(self.root.join(relative))
    }

    /// Make sure that `relative` below the root is a directory and not a symbolic link.
    ///
    /// A directory in `verified_dirs` is not examined again. No entry removes or
    /// replaces a directory (see [`remove_existing_file`]), and directory and
    /// regular file entries only add names. Symbolic link and hard link entries
    /// still clear the cache, as a second guard.
    fn verify_directory(&mut self, relative: &Path, create: bool) -> Result<(), ArchiveError> {
        if self.verified_dirs.contains(relative) {
            return Ok(());
        }
        let path = if relative.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        };
        ensure_directory(self.host, &path, create)?;
        if self.verified_dirs.len() < MAX_VERIFIED_DIRS {
            self.verified_dirs.insert(relative.to_path_buf());
        }
        Ok(())
    }

    fn flush_pending(&mut self, stage: &Stage<'_>) -> Result<(), ArchiveError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let jobs = std::mem::take(&mut self.pending);
        self.pending_folded_paths.clear();
        self.pending_folded_ancestors.clear();
        self.pending_bytes = 0;
        let data: &[u8] = stage.memory_bytes().unwrap_or(self.batch_buf.as_slice());
        let track_member = self.regular_members.is_some();
        let outcome = extract_file_batch(self.host, &jobs, data, track_member, self.workers);
        self.batch_buf.clear();
        let ids = outcome?;
        if let Some(members) = &mut self.regular_members {
            for (job, id) in jobs.into_iter().zip(ids) {
                if let Some(dev_ino) = id {
                    members.insert(job.relative, dev_ino);
                }
            }
        }
        Ok(())
    }

    fn entry(
        &mut self,
        entry: Entry,
        payload: Option<Interval>,
        stage: &mut Stage<'_>,
    ) -> Result<(), ArchiveError> {
        match entry.data {
            Data::File(len) => {
                let interval =
                    payload.ok_or_else(|| ArchiveError::new("Missing staged archive entry"))?;
                let folded = fold_path(&entry.path);
                if stage.memory_bytes().is_some() {
                    if self.has_pending_collision(&folded)
                        || self.pending.len() >= PARALLEL_BATCH_FILES
                    {
                        self.flush_pending(stage)?;
                    }
                    let path = self.checked_path(&entry.path, true)?;
                    let range = Stage::interval_range(interval)?;
                    self.record_pending_path(folded);
                    self.pending.push(PendingFile {
                        relative: entry.path,
                        path,
                        range,
                        mode: entry.mode,
                        mtime: entry.mtime,
                    });
                } else if len > PARALLEL_BATCH_BYTES as u64 {
                    self.flush_pending(stage)?;
                    let path = self.checked_path(&entry.path, true)?;
                    let host = self.host;
                    remove_existing_file(host, &path)?;
                    stage.publish(interval, &path)?;
                    let id = finish_regular_file(
                        host,
                        &path,
                        entry.mode,
                        entry.mtime,
                        self.regular_members.is_some(),
                    )?;
                    if let (Some(members), Some(dev_ino)) = (&mut self.regular_members, id) {
                        members.insert(entry.path, dev_ino);
                    }
                } else {
                    let len_usize = usize::try_from(len).map_err(archive_error)?;
                    if self.has_pending_collision(&folded)
                        || self.pending.len() >= PARALLEL_BATCH_FILES
                        || self.pending_bytes.saturating_add(len_usize) > PARALLEL_BATCH_BYTES
                    {
                        self.flush_pending(stage)?;
                    }
                    let path = self.checked_path(&entry.path, true)?;
                    let range = stage.read_into(interval, &mut self.batch_buf)?;
                    self.pending_bytes = self.pending_bytes.saturating_add(len_usize);
                    self.record_pending_path(folded);
                    self.pending.push(PendingFile {
                        relative: entry.path,
                        path,
                        range,
                        mode: entry.mode,
                        mtime: entry.mtime,
                    });
                }
                return Ok(());
            }
            Data::Directory => {
                // A directory entry only creates directories, so it does not
                // invalidate verified directories or queued regular files.
                // Flush first only when a queued file takes its name or the
                // name of one of its ancestors.
                if self.has_pending_file_on_path(&fold_path(&entry.path)) {
                    self.flush_pending(stage)?;
                }
                self.checked_path(&entry.path, true)?;
                self.verify_directory(&entry.path, true)?;
                self.directories
                    .insert(entry.path, (entry.mode, entry.mtime));
                return Ok(());
            }
            Data::Symlink(_) | Data::HardLink(_) => {
                self.flush_pending(stage)?;
            }
        }
        let path = self.checked_path(&entry.path, true)?;
        let host = self.host;
        match entry.data {
            Data::Directory | Data::File(_) => {}
            Data::Symlink(target) => {
                if let Some(members) = &mut self.regular_members {
                    let resolved =
                        resolve_link(&entry.path, &target).ok_or_else(|| conflict(&path))?;
                    let mut parent = self.root.clone();
                    for part in &resolved {
                        parent.push(part);
                        if existing(host, &parent)?
                            .is_some_and(|meta| meta.kind == FileKind::Symlink)
                        {
                            return Err(conflict(&parent));
                        }
                    }
                    members.remove(&entry.path);
                }
                remove_existing_file(host, &path)?;
                host.symlink(&target, &path)?;
                if let Some(mtime) = entry.mtime
                    && let Err(error) = host.set_symlink_times(&path, None, Some(mtime))
                    && error.kind != ErrorKind::Unsupported
                {
                    return Err(error.into());
                }
            }
            Data::HardLink(target) => {
                let source = self.checked_path(&target, false)?;
                let metadata = host.metadata(&source, Follow::No)?;
                if let Some(members) = &mut self.regular_members {
                    if members.get(&target) != Some(&(metadata.dev, metadata.ino)) {
                        return Err(ArchiveError::new(format!(
                            "The hard link target must be a regular member from this extraction: {}",
                            target.display()
                        )));
                    }
                    members.remove(&entry.path);
                }
                if metadata.kind != FileKind::File {
                    return Err(ArchiveError::new(format!(
                        "The hard link target must be a regular file: {}",
                        source.display()
                    )));
                }
                remove_existing_file(host, &path)?;
                if host.hard_link(&source, &path).is_err() {
                    self.bytes_left = self
                        .bytes_left
                        .checked_sub(metadata.len)
                        .ok_or_else(|| ArchiveError::new("Archive exceeds the size limit"))?;
                    let mut contents = host.open_read(&source)?;
                    host.write_from(&path, WriteMode::CreateNew, &mut contents, metadata.len)?;
                    restore(host, &path, Some(metadata.mode), Some(metadata.mtime))?;
                }
            }
        }
        self.verified_dirs.clear();
        Ok(())
    }

    fn finish(mut self, stage: &mut Stage<'_>) -> Result<(), ArchiveError> {
        self.flush_pending(stage)?;
        self.batch_buf = Vec::new();
        // Restore children first so a directory mode cannot prevent child writes.
        // Mode and time changes do not change the tree, so verified ancestors stay valid.
        let directories = std::mem::take(&mut self.directories);
        for (relative, (mode, mtime)) in directories.into_iter().rev() {
            let path = self.checked_path(&relative, false)?;
            let metadata = existing(self.host, &path)?
                .filter(|metadata| metadata.kind == FileKind::Dir)
                .ok_or_else(|| conflict(&path))?;
            let mode = mode.filter(|&mode| metadata.mode != mode & 0o777);
            restore(self.host, &path, mode, mtime)?;
        }
        Ok(())
    }
}

fn extract_file_batch(
    host: &dyn Host,
    jobs: &[PendingFile],
    data: &[u8],
    track_member: bool,
    workers: usize,
) -> Result<Vec<Option<(u64, u64)>>, ArchiveError> {
    #[cfg(not(target_arch = "wasm32"))]
    if jobs.len() >= PARALLEL_MIN_FILES {
        return extract_file_batch_parallel(host, jobs, data, track_member, workers);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = workers;
    let mut members = Vec::with_capacity(if track_member { jobs.len() } else { 0 });
    for job in jobs {
        let contents = data
            .get(job.range.clone())
            .ok_or_else(|| ArchiveError::new("Invalid staged archive entry"))?;
        let id =
            extract_regular_file(host, &job.path, contents, job.mode, job.mtime, track_member)?;
        if track_member {
            members.push(id);
        }
    }
    Ok(members)
}

#[cfg(not(target_arch = "wasm32"))]
type WorkerOutcome = (usize, Result<Option<(u64, u64)>, ArchiveError>);

#[cfg(not(target_arch = "wasm32"))]
fn extract_file_batch_parallel(
    host: &dyn Host,
    jobs: &[PendingFile],
    data: &[u8],
    track_member: bool,
    workers: usize,
) -> Result<Vec<Option<(u64, u64)>>, ArchiveError> {
    let worker_count = workers.min(jobs.len());
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let results: Vec<Vec<WorkerOutcome>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let next = &next;
            let failed = &failed;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                while !failed.load(Ordering::Acquire) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let outcome = match data.get(job.range.clone()) {
                        Some(contents) => extract_regular_file(
                            host,
                            &job.path,
                            contents,
                            job.mode,
                            job.mtime,
                            track_member,
                        ),
                        None => Err(ArchiveError::new("Invalid staged archive entry")),
                    };
                    if outcome.is_err() {
                        failed.store(true, Ordering::Release);
                        local.push((index, outcome));
                        break;
                    }
                    if track_member {
                        local.push((index, outcome));
                    }
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    vec![(
                        usize::MAX,
                        Err(ArchiveError::new("Archive extraction worker panicked")),
                    )]
                })
            })
            .collect()
    });
    let mut first_error: Option<(usize, ArchiveError)> = None;
    let mut members = if track_member {
        vec![None; jobs.len()]
    } else {
        Vec::new()
    };
    for worker_results in results {
        for (index, outcome) in worker_results {
            match outcome {
                Ok(id) => {
                    if let Some(slot) = members.get_mut(index) {
                        *slot = id;
                    }
                }
                Err(error) => {
                    if first_error.as_ref().is_none_or(|(best, _)| index < *best) {
                        first_error = Some((index, error));
                    }
                }
            }
        }
    }
    if let Some((_, error)) = first_error {
        return Err(error);
    }
    Ok(members)
}

fn extract_regular_file(
    host: &dyn Host,
    path: &Path,
    contents: &[u8],
    mode: Option<u32>,
    mtime: Option<FileTime>,
    track_member: bool,
) -> Result<Option<(u64, u64)>, ArchiveError> {
    match host.write(path, contents, WriteMode::CreateNew) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind,
                ErrorKind::AlreadyExists | ErrorKind::IsADirectory
            ) =>
        {
            remove_existing_file(host, path)?;
            if let Err(error) = host.write(path, contents, WriteMode::CreateNew) {
                if error.kind != ErrorKind::AlreadyExists {
                    let _ = host.remove_file(path);
                }
                return Err(error.into());
            }
        }
        Err(error) => {
            let _ = host.remove_file(path);
            return Err(error.into());
        }
    }
    finish_regular_file(host, path, mode, mtime, track_member)
}

fn finish_regular_file(
    host: &dyn Host,
    path: &Path,
    mode: Option<u32>,
    mtime: Option<FileTime>,
    track_member: bool,
) -> Result<Option<(u64, u64)>, ArchiveError> {
    let mut observed_meta = None;
    let mode = mode.filter(|&mode| {
        if cfg!(windows) {
            return true;
        }
        if let Ok(metadata) = host.metadata_fresh(path, Follow::No) {
            let matches = metadata.kind == FileKind::File && metadata.mode == mode & 0o777;
            observed_meta = Some(metadata);
            !matches
        } else {
            true
        }
    });
    restore(host, path, mode, mtime)?;
    if track_member {
        let metadata = match observed_meta {
            Some(metadata) => metadata,
            None => host.metadata(path, Follow::No)?,
        };
        Ok(Some((metadata.dev, metadata.ino)))
    } else {
        Ok(None)
    }
}

fn existing(host: &dyn Host, path: &Path) -> Result<Option<Metadata>, ArchiveError> {
    match host.metadata_fresh(path, Follow::No) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn ensure_directory(host: &dyn Host, path: &Path, create: bool) -> Result<(), ArchiveError> {
    match existing(host, path)? {
        None if create => Ok(host.create_dir_all(path)?),
        Some(metadata) if metadata.kind == FileKind::Dir => Ok(()),
        _ => Err(conflict(path)),
    }
}

fn remove_existing_file(host: &dyn Host, path: &Path) -> Result<(), ArchiveError> {
    match existing(host, path)? {
        None => Ok(()),
        Some(metadata) if metadata.kind == FileKind::Dir => Err(conflict(path)),
        Some(_) => Ok(host.remove_file(path)?),
    }
}

fn conflict(path: &Path) -> ArchiveError {
    ArchiveError::new(format!(
        "Cannot extract over this filesystem entry: {}",
        path.display()
    ))
}

fn restore(
    host: &dyn Host,
    path: &Path,
    mode: Option<u32>,
    mtime: Option<FileTime>,
) -> Result<(), ArchiveError> {
    if let Some(mode) = mode {
        host.set_permissions(path, mode & 0o777)?;
    }
    if let Some(mtime) = mtime {
        host.set_times(path, None, Some(mtime))?;
    }
    Ok(())
}

#[cfg(test)]
mod parallel_tests {
    use std::error::Error;
    use std::path::{Path, PathBuf};

    use rcmake_host::{FileKind, Follow, Host, PureHost, ReadRange};
    use tar::{Builder, EntryType, Header};

    use crate::{ExtractOptions, ExtractRequest, extract_archive};

    type TestResult = Result<(), Box<dyn Error>>;

    fn append_file(
        builder: &mut Builder<Vec<u8>>,
        path: &str,
        body: &[u8],
        mode: u32,
        mtime: u64,
    ) -> TestResult {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        header.set_mtime(mtime);
        builder.append_data(&mut header, path, body)?;
        Ok(())
    }

    fn append_link(
        builder: &mut Builder<Vec<u8>>,
        path: &str,
        kind: EntryType,
        target: &str,
    ) -> TestResult {
        let mut header = Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_mtime(0);
        builder.append_link(&mut header, path, target)?;
        Ok(())
    }

    #[test]
    fn parallel_extraction_preserves_contents_duplicates_permissions_and_links() -> TestResult {
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from("/bin/rcmake"));
        let archive = Path::new("/work/batch.tar");
        let dest = PathBuf::from("/extract");
        let mut builder = Builder::new(Vec::new());
        // Create 32 independent regular files across nested directories (> PARALLEL_MIN_FILES)
        // plus duplicate entries to test last-writer-wins barriers, permissions, and symlinks.
        for i in 0..32_u32 {
            let dir = format!("pkg/sub{}", i % 4);
            let name = format!("{dir}/file_{i:02}.txt");
            let mode = if i % 5 == 0 { 0o755 } else { 0o644 };
            let body = format!("payload-{i:02}");
            append_file(
                &mut builder,
                &name,
                body.as_bytes(),
                mode,
                1_700_000_000 + u64::from(i),
            )?;
        }
        // Duplicate entry inside the same regular-file run: last writer MUST win.
        append_file(
            &mut builder,
            "pkg/sub0/file_00.txt",
            b"overwritten-v2",
            0o600,
            1_700_001_000,
        )?;
        // Symlink and hardlink after regular-file batch require barrier flush first.
        append_link(
            &mut builder,
            "pkg/latest",
            EntryType::Symlink,
            "sub0/file_00.txt",
        )?;
        append_link(
            &mut builder,
            "pkg/hard",
            EntryType::Link,
            "pkg/sub1/file_01.txt",
        )?;
        // Another batch of files after the link barrier.
        for i in 32..44_u32 {
            let name = format!("pkg/after/item_{i:02}.txt");
            append_file(
                &mut builder,
                &name,
                format!("after-{i}").as_bytes(),
                0o640,
                1_700_002_000,
            )?;
        }
        host.seed_file(archive, &builder.into_inner()?)?;

        let options = ExtractOptions {
            destination: dest.clone(),
            ..Default::default()
        };
        extract_archive(&host, archive, options.with_confined_links())?;

        // Verify duplicate entry kept the second payload, mode, and mtime.
        let dup = dest.join("pkg/sub0/file_00.txt");
        assert_eq!(
            host.read(&dup, ReadRange::All { limit: 64 })?,
            b"overwritten-v2"
        );
        let dup_meta = host.metadata(&dup, Follow::No)?;
        assert_eq!(dup_meta.mode & 0o777, 0o600);
        assert_eq!(dup_meta.mtime.secs, 1_700_001_000);

        // Verify all other files, permissions, and mtimes.
        for i in 1..32_u32 {
            let path = dest.join(format!("pkg/sub{}/file_{i:02}.txt", i % 4));
            assert_eq!(
                host.read(&path, ReadRange::All { limit: 64 })?,
                format!("payload-{i:02}").as_bytes()
            );
            let meta = host.metadata(&path, Follow::No)?;
            let expected_mode = if i % 5 == 0 { 0o755 } else { 0o644 };
            assert_eq!(meta.mode & 0o777, expected_mode);
            assert_eq!(meta.mtime.secs, 1_700_000_000 + i64::from(i));
        }
        for i in 32..44_u32 {
            let path = dest.join(format!("pkg/after/item_{i:02}.txt"));
            assert_eq!(
                host.read(&path, ReadRange::All { limit: 64 })?,
                format!("after-{i}").as_bytes()
            );
            assert_eq!(host.metadata(&path, Follow::No)?.mode & 0o777, 0o640);
        }

        // Verify symlink and confined hardlink survived parallel batching.
        assert_eq!(
            host.read_link(&dest.join("pkg/latest"))?,
            Path::new("sub0/file_00.txt")
        );
        let hard = host.metadata(&dest.join("pkg/hard"), Follow::No)?;
        let target = host.metadata(&dest.join("pkg/sub1/file_01.txt"), Follow::No)?;
        assert_eq!(hard.kind, FileKind::File);
        assert_eq!(hard.ino, target.ino);
        assert_eq!(hard.nlink, 2);
        Ok(())
    }

    #[test]
    fn parallel_extraction_rejects_traversal_and_supports_without_names() -> TestResult {
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from("/bin/rcmake"));
        let bad_archive = Path::new("/work/bad.tar");
        let mut bad = Builder::new(Vec::new());
        for i in 0..16_u32 {
            append_file(&mut bad, &format!("ok/f{i}.txt"), b"ok", 0o644, 0)?;
        }
        bad.append_pax_extensions([("path", b"ok/../../escape".as_slice())])?;
        append_file(&mut bad, "placeholder", b"evil", 0o644, 0)?;
        host.seed_file(bad_archive, &bad.into_inner()?)?;

        let bad_opts = ExtractOptions {
            destination: PathBuf::from("/bad-extract"),
            ..Default::default()
        };
        assert!(extract_archive(&host, bad_archive, &bad_opts).is_err());
        assert!(
            host.metadata(Path::new("/bad-extract"), Follow::No)
                .is_err()
        );
        assert!(host.metadata(Path::new("/escape"), Follow::No).is_err());

        // `without_names()` still extracts all files while returning an empty name list.
        let good_archive = Path::new("/work/good.tar");
        let mut good = Builder::new(Vec::new());
        for i in 0..12_u32 {
            append_file(
                &mut good,
                &format!("dir/f{i}.txt"),
                format!("v{i}").as_bytes(),
                0o644,
                0,
            )?;
        }
        host.seed_file(good_archive, &good.into_inner()?)?;
        let good_opts = ExtractOptions {
            destination: PathBuf::from("/quiet-extract"),
            ..Default::default()
        };
        let names = extract_archive(
            &host,
            good_archive,
            ExtractRequest::from(&good_opts).without_names(),
        )?;
        assert!(names.is_empty());
        assert_eq!(
            host.read(
                Path::new("/quiet-extract/dir/f11.txt"),
                ReadRange::All { limit: 16 }
            )?,
            b"v11"
        );
        Ok(())
    }

    #[test]
    fn file_backed_parallel_extraction_spills_and_preserves_last_writer_wins() -> TestResult {
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from("/bin/rcmake"));
        let archive = Path::new("/work/spilled.tar");
        let dest = PathBuf::from("/spilled-extract");
        let mut builder = Builder::new(Vec::new());
        // Total payload > 2 MiB forces Stage to spill to Storage::File and exercise
        // bounded file-backed batching across multiple batches.
        let chunk = vec![b'A'; 256 * 1024];
        for i in 0..12_u32 {
            let mut body = chunk.clone();
            if let Some(first) = body.first_mut() {
                *first = b'a' + (i as u8);
            }
            append_file(
                &mut builder,
                &format!("big/part_{i:02}.bin"),
                &body,
                0o644,
                1_700_000_000,
            )?;
        }
        // Overwrite part_00.bin after spill to verify last-writer-wins across batches.
        append_file(
            &mut builder,
            "big/part_00.bin",
            b"final-small",
            0o644,
            1_700_000_500,
        )?;
        host.seed_file(archive, &builder.into_inner()?)?;

        let options = ExtractOptions {
            destination: dest.clone(),
            ..Default::default()
        };
        extract_archive(&host, archive, &options)?;
        assert_eq!(
            host.read(&dest.join("big/part_00.bin"), ReadRange::All { limit: 32 })?,
            b"final-small"
        );
        for i in 1..12_u32 {
            let path = dest.join(format!("big/part_{i:02}.bin"));
            let meta = host.metadata(&path, Follow::No)?;
            assert_eq!(meta.len, (256 * 1024) as u64);
            let head = host.read(
                &path,
                ReadRange::Slice {
                    offset: 0,
                    len: Some(1),
                },
            )?;
            assert_eq!(head, [b'a' + (i as u8)]);
        }
        Ok(())
    }

    #[test]
    fn case_folded_and_ancestor_descendant_collisions_flush_deterministically() -> TestResult {
        use super::fold_path;

        assert_eq!(
            fold_path(Path::new("Pkg/Foo")),
            fold_path(Path::new("pkg/foo"))
        );

        // Case-folded duplicate inside the same regular-file batch forces a barrier flush
        // before writing the second entry.
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from("/bin/rcmake"));
        let case_archive = Path::new("/work/case.tar");
        let case_dest = PathBuf::from("/case-extract");
        let mut case_tar = Builder::new(Vec::new());
        for i in 0..10_u32 {
            append_file(&mut case_tar, &format!("d/f{i}.txt"), b"x", 0o644, 0)?;
        }
        append_file(&mut case_tar, "d/Foo", b"first", 0o644, 0)?;
        append_file(&mut case_tar, "d/foo", b"second", 0o644, 0)?;
        host.seed_file(case_archive, &case_tar.into_inner()?)?;
        extract_archive(
            &host,
            case_archive,
            &ExtractOptions {
                destination: case_dest.clone(),
                ..Default::default()
            },
        )?;
        assert_eq!(
            host.read(&case_dest.join("d/foo"), ReadRange::All { limit: 16 })?,
            b"second"
        );

        // File followed by descendant in the same batch must flush the file first and then
        // deterministically fail with a directory conflict rather than racing.
        let file_then_child = Path::new("/work/file_then_child.tar");
        let mut tar1 = Builder::new(Vec::new());
        for i in 0..10_u32 {
            append_file(&mut tar1, &format!("ok/f{i}.txt"), b"x", 0o644, 0)?;
        }
        append_file(&mut tar1, "foo", b"file-body", 0o644, 0)?;
        append_file(&mut tar1, "foo/bar", b"child-body", 0o644, 0)?;
        host.seed_file(file_then_child, &tar1.into_inner()?)?;
        assert!(
            extract_archive(
                &host,
                file_then_child,
                &ExtractOptions {
                    destination: PathBuf::from("/conflict-1"),
                    ..Default::default()
                },
            )
            .is_err()
        );

        // Descendant followed by ancestor file in the same batch must also flush first and
        // deterministically reject overwriting the directory with a regular file.
        let child_then_file = Path::new("/work/child_then_file.tar");
        let mut tar2 = Builder::new(Vec::new());
        for i in 0..10_u32 {
            append_file(&mut tar2, &format!("ok/f{i}.txt"), b"x", 0o644, 0)?;
        }
        append_file(&mut tar2, "bar/baz", b"child-body", 0o644, 0)?;
        append_file(&mut tar2, "bar", b"file-body", 0o644, 0)?;
        host.seed_file(child_then_file, &tar2.into_inner()?)?;
        assert!(
            extract_archive(
                &host,
                child_then_file,
                &ExtractOptions {
                    destination: PathBuf::from("/conflict-2"),
                    ..Default::default()
                },
            )
            .is_err()
        );
        Ok(())
    }
}

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rcmake_host::{FileKind, FileTime, Follow, HostResult, Metadata, path};
use rcmake_json::{FieldError, FromJson, Value, deny_unknown, object, req, req_value};

use crate::{CacheRead, Digest, Domain, LockedStore, Store};

/// The age at which collection removes an item that remains in `tmp`.
const STAGING_TTL: Duration = Duration::from_secs(3600);

/// The name prefix of a directory in `tmp` that holds the files of a probe run
/// receipt. A process that stops early does not remove its directory.
const RECEIPT_STAGE_PREFIX: &[u8] = b"receipt-";

/// Files removed by one garbage collection pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GcReport {
    /// Number of removed entries.
    pub entries_removed: usize,
    /// Number of removed blobs.
    pub blobs_removed: usize,
    /// Number of removed staging files and directories, and import candidate
    /// entries and blobs.
    pub staging_removed: usize,
    /// Combined file size freed in bytes. The files in a removed staging
    /// directory are not included.
    pub bytes_removed: u64,
}

/// Counts and total size of the files that contain cache data.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StoreStats {
    /// Number of entries.
    pub entries: usize,
    /// Number of blobs.
    pub blobs: usize,
    /// Number of imported candidate entries and blobs that are not yet in use.
    pub candidates: usize,
    /// Combined size of entries, blobs, and candidates in bytes.
    pub bytes: u64,
}

/// Blob files by digest, with the number of kept entries that reference each one.
type CountedBlobs = BTreeMap<Digest, (CachedFile, usize)>;
/// An entry file with the blobs that it references.
type Referencing = (CachedFile, Vec<Digest>);

pub(crate) struct CachedFile {
    pub(crate) path: PathBuf,
    pub(crate) digest: Digest,
    pub(crate) stat: Metadata,
}

struct BlobReferences {
    blobs: Vec<Digest>,
}

impl FromJson for BlobReferences {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(obj, &["trace", "blobs", "payload"])?;
        req_value(obj, "trace")?;
        req_value(obj, "payload")?;
        Ok(Self {
            blobs: req(obj, "blobs")?,
        })
    }
}

impl Store<'_> {
    /// Count entries and blobs in the current cache.
    pub fn stats(&self) -> HostResult<StoreStats> {
        let mut stats = StoreStats::default();
        if !self.readable()? {
            return Ok(stats);
        }
        for (directory, extension) in self.data_locations() {
            let files = self.cache_files(&directory, extension)?;
            if extension == "entry" {
                stats.entries += files.len();
            } else {
                stats.blobs += files.len();
            }
            for file in files {
                stats.bytes = stats.bytes.saturating_add(file.stat.len);
            }
        }
        for (directory, extension) in self.candidate_locations() {
            for file in self.cache_files(&directory, extension)? {
                stats.candidates += 1;
                stats.bytes = stats.bytes.saturating_add(file.stat.len);
            }
        }
        Ok(stats)
    }

    /// Remove entries, blobs, and candidates under the cache lock. Return the space freed.
    pub fn clear(&self) -> HostResult<GcReport> {
        let mut report = GcReport::default();
        if !self.writable() || !self.readable()? {
            return Ok(report);
        }
        let locked = self.lock_cache(crate::PUBLISH_WAIT)?;
        for (directory, extension) in self.data_locations().chain(self.candidate_locations()) {
            for file in self.cache_files(&directory, extension)? {
                if locked.remove_if_unchanged(&file.path, &file.stat)? {
                    if extension == "entry" {
                        report.entries_removed += 1;
                    } else {
                        report.blobs_removed += 1;
                    }
                    report.bytes_removed = report.bytes_removed.saturating_add(file.stat.len);
                }
            }
        }
        Ok(report)
    }

    fn data_locations(&self) -> impl Iterator<Item = (PathBuf, &'static str)> {
        let entries = self.config.root.join("entries");
        Domain::ALL
            .into_iter()
            .map(move |domain| (entries.join(domain.as_str()), "entry"))
            .chain([(self.config.root.join("blobs"), "blob")])
    }

    /// Evict least recently used entries when over the size cap, then sweep old
    /// unreferenced blobs. A busy collection lock causes the pass to be skipped.
    pub fn gc(&self) -> HostResult<GcReport> {
        let mut report = GcReport::default();
        if !self.writable() || !self.directory_exists(&self.config.root)? {
            return Ok(report);
        }
        let locked = match self.lock_cache(Duration::ZERO) {
            Ok(locked) => locked,
            Err(error) if error.kind == ErrorKind::TimedOut => return Ok(report),
            Err(error) => return Err(error),
        };

        let now = self.host.now();
        let mut blobs: BTreeMap<_, _> = self
            .cache_files(&self.config.root.join("blobs"), "blob")?
            .into_iter()
            .map(|blob| (blob.digest, (blob, 0usize)))
            .collect();
        let mut total = blobs
            .values()
            .fold(0u64, |size, (file, _)| size.saturating_add(file.stat.len));
        let staging = self.config.root.join("tmp");
        for file in self.list_dir(&staging)? {
            let path = staging.join(path::to_native(&file.name));
            if file.kind == FileKind::Dir
                && file.name.starts_with(RECEIPT_STAGE_PREFIX)
                && self.remove_stale_stage(&path, now)
            {
                report.staging_removed += 1;
            }
            if file.kind != FileKind::File {
                continue;
            }
            if let Some(stat) = self.file_metadata(&path)? {
                if older_than(now, stat.mtime, STAGING_TTL)
                    && locked.remove_if_unchanged(&path, &stat)?
                {
                    report.staging_removed += 1;
                    report.bytes_removed = report.bytes_removed.saturating_add(stat.len);
                } else {
                    total = total.saturating_add(stat.len);
                }
            }
        }
        let (mut candidate_blobs, candidates) =
            self.inventory_candidates(&locked, now, &mut report, &mut total)?;
        let mut entries = Vec::new();
        for domain in Domain::ALL {
            let directory = self.config.root.join("entries").join(domain.as_str());
            for file in self.cache_files(&directory, "entry")? {
                let references = match self.read_entry::<BlobReferences>(
                    domain,
                    file.digest,
                    &file.path,
                    false,
                )? {
                    CacheRead::Found(entry) => entry.blobs,
                    CacheRead::Missing => continue,
                    CacheRead::Invalid => {
                        if locked.remove_if_unchanged(&file.path, &file.stat)? {
                            report.entries_removed += 1;
                            report.bytes_removed =
                                report.bytes_removed.saturating_add(file.stat.len);
                            continue;
                        }
                        Vec::new()
                    }
                };
                for digest in &references {
                    if let Some((_, count)) = blobs.get_mut(digest) {
                        *count += 1;
                    }
                }
                total = total.saturating_add(file.stat.len);
                entries.push((file, references));
            }
        }

        for (blob, count) in blobs.values() {
            if *count == 0 {
                total = total.saturating_sub(locked.sweep_blob(blob, now, &mut report)?);
            }
        }
        if total <= self.config.max_bytes {
            return Ok(report);
        }
        let goal = self.config.max_bytes - self.config.max_bytes / 5;
        for (blob, count) in candidate_blobs.values() {
            if *count == 0 && total > goal && locked.remove_if_unchanged(&blob.path, &blob.stat)? {
                report.staging_removed += 1;
                report.bytes_removed = report.bytes_removed.saturating_add(blob.stat.len);
                total = total.saturating_sub(blob.stat.len);
            }
        }
        // Candidates are never cache hits, so they go first, then the least recently used entries.
        let mut evictable: Vec<_> = candidates
            .into_iter()
            .map(|(file, references)| (true, file, references))
            .chain(
                entries
                    .into_iter()
                    .map(|(file, references)| (false, file, references)),
            )
            .collect();
        evictable.sort_unstable_by(|(left_candidate, left, _), (right_candidate, right, _)| {
            (!left_candidate, left.stat.mtime, &left.path).cmp(&(
                !right_candidate,
                right.stat.mtime,
                &right.path,
            ))
        });

        for (candidate, entry, references) in evictable {
            if total <= goal {
                break;
            }
            if !locked.remove_if_unchanged(&entry.path, &entry.stat)? {
                continue;
            }
            if candidate {
                report.staging_removed += 1;
            } else {
                report.entries_removed += 1;
            }
            report.bytes_removed = report.bytes_removed.saturating_add(entry.stat.len);
            total = total.saturating_sub(entry.stat.len);
            for digest in references {
                if candidate {
                    if let Some((blob, count)) = candidate_blobs.get_mut(&digest) {
                        *count -= 1;
                        if *count == 0 && locked.remove_if_unchanged(&blob.path, &blob.stat)? {
                            report.staging_removed += 1;
                            report.bytes_removed =
                                report.bytes_removed.saturating_add(blob.stat.len);
                            total = total.saturating_sub(blob.stat.len);
                        }
                    }
                } else if let Some((blob, count)) = blobs.get_mut(&digest) {
                    *count -= 1;
                    if *count == 0 {
                        total = total.saturating_sub(locked.sweep_blob(blob, now, &mut report)?);
                    }
                }
            }
        }
        Ok(report)
    }

    /// Remove the directory at `path` if it is older than [`STAGING_TTL`].
    /// Return `true` after a removal.
    ///
    /// A link at `path` stays. A directory that the host cannot remove stays for
    /// a later pass, and does not stop this pass.
    fn remove_stale_stage(&self, path: &Path, now: FileTime) -> bool {
        // Read the kind again without a cache, immediately before the removal.
        self.host
            .metadata_fresh(path, Follow::No)
            .is_ok_and(|stat| {
                stat.kind == FileKind::Dir && older_than(now, stat.mtime, STAGING_TTL)
            })
            && self.host.remove_dir_all(path).is_ok()
    }

    /// Remove expired and invalid candidates. Add the size of the others to `total`.
    ///
    /// A candidate blob is kept while a kept candidate entry references it.
    /// Return the kept blobs with their reference counts and the kept entries
    /// with their references.
    fn inventory_candidates(
        &self,
        locked: &LockedStore<'_, '_>,
        now: FileTime,
        report: &mut GcReport,
        total: &mut u64,
    ) -> HostResult<(CountedBlobs, Vec<Referencing>)> {
        let [(entry_dir, _), (blob_dir, _)] = self.candidate_locations();
        let removed = |file: &CachedFile, report: &mut GcReport| -> HostResult<bool> {
            let gone = locked.remove_if_unchanged(&file.path, &file.stat)?;
            if gone {
                report.staging_removed += 1;
                report.bytes_removed = report.bytes_removed.saturating_add(file.stat.len);
            }
            Ok(gone)
        };
        let mut blobs: BTreeMap<_, _> = self
            .cache_files(&blob_dir, "blob")?
            .into_iter()
            .map(|blob| (blob.digest, (blob, 0usize)))
            .collect();
        let mut entries = Vec::new();
        for file in self.cache_files(&entry_dir, "entry")? {
            if older_than(now, file.stat.mtime, crate::portable::CANDIDATE_TTL) {
                if !removed(&file, report)? {
                    *total = total.saturating_add(file.stat.len);
                }
                continue;
            }
            let references = match self.read_entry::<BlobReferences>(
                Domain::ProbeV1,
                file.digest,
                &file.path,
                false,
            )? {
                CacheRead::Found(entry) => entry.blobs,
                CacheRead::Missing => continue,
                CacheRead::Invalid => {
                    if !removed(&file, report)? {
                        *total = total.saturating_add(file.stat.len);
                    }
                    continue;
                }
            };
            for digest in &references {
                if let Some((_, count)) = blobs.get_mut(digest) {
                    *count += 1;
                }
            }
            *total = total.saturating_add(file.stat.len);
            entries.push((file, references));
        }
        let mut kept = BTreeMap::new();
        for (digest, (blob, count)) in blobs {
            if count == 0
                && older_than(now, blob.stat.mtime, crate::portable::CANDIDATE_TTL)
                && removed(&blob, report)?
            {
                continue;
            }
            *total = total.saturating_add(blob.stat.len);
            kept.insert(digest, (blob, count));
        }
        Ok((kept, entries))
    }

    pub(crate) fn cache_files(
        &self,
        directory: &Path,
        extension: &str,
    ) -> HostResult<Vec<CachedFile>> {
        let mut files = Vec::new();
        for shard in self.list_dir(directory)? {
            if shard.kind != FileKind::Dir || !lower_hex(&shard.name, 2) {
                continue;
            }
            let subdir = directory.join(path::to_native(&shard.name));
            for file in self.list_dir(&subdir)? {
                if file.kind != FileKind::File {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(&file.name) else {
                    continue;
                };
                let Some((hex, suffix)) = name.split_once('.') else {
                    continue;
                };
                if suffix != extension
                    || !lower_hex(hex.as_bytes(), 64)
                    || !hex.as_bytes().starts_with(&shard.name)
                {
                    continue;
                }
                if let Some(digest) = Digest::from_hex(hex) {
                    let path = subdir.join(name);
                    if let Some(stat) = self.file_metadata(&path)? {
                        files.push(CachedFile { path, digest, stat });
                    }
                }
            }
        }
        Ok(files)
    }

    fn list_dir(&self, directory: &Path) -> HostResult<Vec<rcmake_host::DirEntry>> {
        if !self.directory_exists(directory)? {
            return Ok(Vec::new());
        }
        match self.host.read_dir(directory) {
            Err(error) if error.kind == ErrorKind::NotFound => Ok(Vec::new()),
            result => result,
        }
    }
}

impl LockedStore<'_, '_> {
    fn sweep_blob(
        &self,
        blob: &CachedFile,
        now: FileTime,
        report: &mut GcReport,
    ) -> HostResult<u64> {
        if older_than(now, blob.stat.mtime, self.store.config.blob_grace)
            && self.remove_if_unchanged(&blob.path, &blob.stat)?
        {
            report.blobs_removed += 1;
            report.bytes_removed = report.bytes_removed.saturating_add(blob.stat.len);
            Ok(blob.stat.len)
        } else {
            Ok(0)
        }
    }

    fn remove_if_unchanged(&self, path: &Path, stat: &Metadata) -> HostResult<bool> {
        let Some(current) = self.store.file_metadata(path)? else {
            return Ok(false);
        };
        if crate::FastStat::from(&current) != crate::FastStat::from(stat) {
            return Ok(false);
        }
        self.remove(path)
    }
}

/// Run garbage collection with the configuration from the host environment.
pub fn gc(host: &dyn rcmake_host::Host) -> HostResult<GcReport> {
    Store::new(host, crate::StoreConfig::from_host(host))?.gc()
}

fn lower_hex(bytes: &[u8], len: usize) -> bool {
    bytes.len() == len
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn older_than(now: FileTime, mtime: FileTime, grace: Duration) -> bool {
    let nanos = |time: FileTime| i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos);
    nanos(now) - nanos(mtime) >= grace.as_nanos() as i128
}

#[cfg(test)]
mod tests;

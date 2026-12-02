// SPDX-License-Identifier: MIT OR Apache-2.0

//! Digests of immutable files that earlier processes computed.
//!
//! A configure hashes the same toolchain files each time: the compiler, the
//! linker, and the `wefti` executable. These files are immutable for the user
//! (see [`super::immutable`]), so the in-memory memo of [`super::TraceMemo`]
//! already trusts equal identity and metadata for them inside one process. This
//! file keeps the same entries for the next process.
//!
//! An entry applies only if the path, the size, the modification time, the mode,
//! the device, the inode, and the nanosecond change time are all equal. The
//! caller checks immutability and the age of the change time again before each
//! lookup, with the rules of the in-memory memo.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use wefti_host::{FileTime, Host, ReadRange, WriteMode};

use super::{FastStat, FileKey};
use crate::Digest;

/// First bytes of the file.
const MAGIC: &[u8] = b"wefti-file-digests.v1\n";

/// Most entries in the file. A save keeps the newest entries.
const MAX_ENTRIES: usize = 4096;

/// Largest file that a load reads.
const MAX_FILE_BYTES: u64 = 4 << 20;

/// Longest path of an entry.
const MAX_PATH_BYTES: usize = 4096;

type Entries = BTreeMap<(PathBuf, FileKey), Digest>;

/// The persistent digests of one session.
pub(super) struct PersistentDigests {
    file: PathBuf,
    loaded: Entries,
    added: Mutex<Entries>,
}

impl PersistentDigests {
    /// Load the entries of `file`. A missing or damaged file gives no entries.
    pub(super) fn load(host: &dyn Host, file: PathBuf) -> Self {
        let loaded = host
            .read(
                &file,
                ReadRange::All {
                    limit: MAX_FILE_BYTES,
                },
            )
            .ok()
            .and_then(|bytes| decode(&bytes))
            .unwrap_or_default();
        Self {
            file,
            loaded,
            added: Mutex::new(BTreeMap::new()),
        }
    }

    /// Return the kept digest of `path` with identity and metadata `key`.
    pub(super) fn get(&self, path: &Path, key: &FileKey) -> Option<Digest> {
        let entry = (path.to_path_buf(), *key);
        self.loaded.get(&entry).copied().or_else(|| {
            self.added
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&entry)
                .copied()
        })
    }

    /// Keep a digest that this process computed.
    pub(super) fn add(&self, path: &Path, key: FileKey, digest: Digest) {
        if self.loaded.get(&(path.to_path_buf(), key)) == Some(&digest) {
            return;
        }
        let mut added = self.added.lock().unwrap_or_else(PoisonError::into_inner);
        if added.len() < MAX_ENTRIES {
            added.insert((path.to_path_buf(), key), digest);
        }
    }

    /// Write the file again if this process added entries. Write a temporary
    /// sibling file and rename it, so that a reader sees the old or the new file.
    pub(super) fn save(&self, host: &dyn Host) {
        let added = std::mem::take(&mut *self.added.lock().unwrap_or_else(PoisonError::into_inner));
        if added.is_empty() {
            return;
        }
        // An entry of this process replaces an old entry of the same path.
        let mut entries: Entries = self
            .loaded
            .iter()
            .filter(|((path, _), _)| !added.keys().any(|(new, _)| new == path))
            .map(|(key, digest)| (key.clone(), *digest))
            .collect();
        let room = MAX_ENTRIES.saturating_sub(added.len());
        while entries.len() > room {
            let Some(first) = entries.keys().next().cloned() else {
                break;
            };
            entries.remove(&first);
        }
        entries.extend(added);
        let Some(name) = self.file.file_name() else {
            return;
        };
        let mut temp_name = name.to_os_string();
        temp_name.push(format!(".tmp-{}", std::process::id()));
        let temp = self.file.with_file_name(temp_name);
        if host
            .write(&temp, &encode(&entries), WriteMode::Truncate)
            .is_ok()
            && host.rename(&temp, &self.file).is_err()
        {
            let _ = host.remove_file(&temp);
        }
    }
}

fn encode(entries: &Entries) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for ((path, (stat, ctime)), digest) in entries {
        let path = wefti_host::path::from_native(path);
        out.extend_from_slice(&(path.len() as u64).to_le_bytes());
        out.extend_from_slice(&path);
        out.extend_from_slice(&stat.len.to_le_bytes());
        out.extend_from_slice(&stat.mtime_secs.to_le_bytes());
        out.extend_from_slice(&stat.mtime_nanos.to_le_bytes());
        out.extend_from_slice(&stat.mode.to_le_bytes());
        out.extend_from_slice(&stat.dev.to_le_bytes());
        out.extend_from_slice(&stat.ino.to_le_bytes());
        out.extend_from_slice(&ctime.secs.to_le_bytes());
        out.extend_from_slice(&ctime.nanos.to_le_bytes());
        out.extend_from_slice(digest.as_bytes());
    }
    out
}

/// Reader over untrusted bytes. Each read checks the bounds.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn i64(&mut self) -> Option<i64> {
        self.array().map(i64::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }
}

fn decode(bytes: &[u8]) -> Option<Entries> {
    let mut input = Reader(bytes.strip_prefix(MAGIC)?);
    let count = usize::try_from(input.u64()?).ok()?;
    if count > MAX_ENTRIES {
        return None;
    }
    let mut entries = Entries::new();
    for _ in 0..count {
        let len = usize::try_from(input.u64()?).ok()?;
        if len > MAX_PATH_BYTES {
            return None;
        }
        let path = wefti_host::path::to_native(input.take(len)?);
        let stat = FastStat {
            len: input.u64()?,
            mtime_secs: input.i64()?,
            mtime_nanos: input.u32()?,
            mode: input.u32()?,
            dev: input.u64()?,
            ino: input.u64()?,
        };
        let ctime = FileTime {
            secs: input.i64()?,
            nanos: input.u32()?,
        };
        let digest = Digest::from_bytes(input.array()?);
        if !path.is_absolute() {
            return None;
        }
        entries.insert((path, (stat, ctime)), digest);
    }
    input.0.is_empty().then_some(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute compiler path on the build OS.
    const ROOT: &str = if cfg!(windows) {
        "C:/usr/bin/cc"
    } else {
        "/usr/bin/cc"
    };
    /// An absolute cache directory on the build OS.
    const CACHE: &str = if cfg!(windows) { "C:/cache" } else { "/cache" };

    fn key(ino: u64) -> FileKey {
        (
            FastStat {
                len: 10,
                mtime_secs: 100,
                mtime_nanos: 5,
                mode: 0o755,
                dev: 1,
                ino,
            },
            FileTime {
                secs: 200,
                nanos: 7,
            },
        )
    }

    #[test]
    fn entries_round_trip_and_damage_gives_none() {
        let mut entries = Entries::new();
        entries.insert((PathBuf::from(ROOT), key(3)), Digest::from_bytes([9; 32]));
        let bytes = encode(&entries);
        assert_eq!(decode(&bytes), Some(entries));
        assert_eq!(
            decode(bytes.get(..bytes.len() - 1).unwrap_or_default()),
            None
        );
        assert_eq!(decode(b"other"), None);
    }

    #[test]
    fn save_keeps_new_entries_for_the_next_load() -> wefti_host::HostResult<()> {
        let host = wefti_host::PureHost::default();
        host.create_dir_all(Path::new(CACHE))?;
        let file = Path::new(CACHE).join("digests");
        let first = PersistentDigests::load(&host, file.clone());
        assert_eq!(first.get(Path::new(ROOT), &key(3)), None);
        first.add(Path::new(ROOT), key(3), Digest::from_bytes([1; 32]));
        first.save(&host);
        let second = PersistentDigests::load(&host, file.clone());
        assert_eq!(
            second.get(Path::new(ROOT), &key(3)),
            Some(Digest::from_bytes([1; 32]))
        );
        // Other identity: no entry.
        assert_eq!(second.get(Path::new(ROOT), &key(4)), None);
        // A new digest of the same path replaces the old entry.
        second.add(Path::new(ROOT), key(4), Digest::from_bytes([2; 32]));
        second.save(&host);
        let third = PersistentDigests::load(&host, file);
        assert_eq!(third.get(Path::new(ROOT), &key(3)), None);
        assert_eq!(
            third.get(Path::new(ROOT), &key(4)),
            Some(Digest::from_bytes([2; 32]))
        );
        Ok(())
    }
}

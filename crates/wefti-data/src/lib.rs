// SPDX-License-Identifier: MIT OR Apache-2.0

//! Embedded `share/cmake-4.5` archive support for standalone single-binary Wefti.
//!
//! When no `WEFTI_VENDORED_DATA_ROOT`, sibling `share/cmake-4.5`, or checkout
//! `modules/cmake-4.5` exists, [`materialize_cmake_root`] unpacks the embedded
//! CMake 4.5.1 `Modules/`, `Templates/`, and `Help/` archive once into the user's
//! private cache directory keyed by its content hash. The unpack decompresses the
//! archive in memory and writes the files with several threads, because file
//! creation is the main cost of a cold unpack.
//!
//! The build script packs the files into one deterministic `tar.zst` blob. The
//! blob also holds the attribution notices under `share-notices/`.
//!
//! The `wefti` binary registers [`materialize_cmake_root`] at startup, before it
//! looks for the data root, when it is built with the `embedded-data` feature.
//!
//! A standalone install has only the `wefti` binary. `CMAKE_CTEST_COMMAND` and
//! `CMAKE_CPACK_COMMAND` name `ctest` and `cpack` beside `CMAKE_COMMAND`, as in
//! CMake, so a build rule or a test that runs them needs these names in the same
//! directory. `wefti shim enable --dir <bin-dir>` creates them as links to the
//! `wefti` binary, which then runs the bundled drivers.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use wefti_host::{FileKind, Follow, Host, ReadRange, WriteMode};
use wefti_store::{StoreConfig, StoreMode, canonical_path, ensure_private_dir};

include!(concat!(env!("OUT_DIR"), "/cmake_data_meta.rs"));

/// The compressed archive that the build script created.
static EMBEDDED_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cmake_data.tar.zst"));

/// File that CMake needs in a valid data root. It is also the cheap integrity probe.
const SENTINEL: &str = "Modules/CMakeDetermineSystem.cmake";

/// Name of the marker file. It holds [`EMBEDDED_HASH_HEX`] after a full unpack.
const COMPLETE_MARKER: &str = ".complete";

/// Largest unpacked archive size. The real archive is about 9 MiB.
const MAX_UNPACKED_BYTES: u64 = 64 << 20;

/// Threads that write the unpacked files. File creation is the main cost of a
/// cold unpack, and four writers cut it by more than half on APFS.
const WRITERS: usize = 4;

/// Time to wait for the unpack lock of another process.
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);

/// Cache root and data root of the last successful call in this process.
static MEMO: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

/// Return the unpacked embedded `share/cmake-4.5` directory if available.
///
/// The first call in a process resolves the private cache directory of `host`
/// and unpacks the archive if needed. A later call with the same cache
/// directory needs one file check.
#[must_use]
pub fn materialize_cmake_root(host: &dyn Host) -> Option<PathBuf> {
    let config = StoreConfig::from_host(host);
    if config.mode == StoreMode::Off {
        return None;
    }
    let remembered = MEMO
        .lock()
        .ok()
        .and_then(|memo| memo.clone())
        .filter(|(cache_root, _)| *cache_root == config.root)
        .map(|(_, target)| target)
        .filter(|target| has_sentinel(host, target));
    if remembered.is_some() {
        return remembered;
    }
    let target = materialize_into(host, &config.root)?;
    if let Ok(mut memo) = MEMO.lock() {
        *memo = Some((config.root, target.clone()));
    }
    Some(target)
}

/// Unpack the embedded archive below `cache_root` and return the data root.
///
/// The data root is `<cache_root>/cmake-4.5-<hash16>`. `cache_root` must be an
/// absolute path. The function creates it if needed and requires that only the
/// current user can change it. Another local user then cannot change the
/// unpacked `.cmake` files.
///
/// A directory with a valid `.complete` marker is a hit and needs no unpack.
/// Otherwise the function takes a lock file, unpacks into a temporary sibling
/// directory, and moves it into place. A process that loses the race uses the
/// directory of the winner.
///
/// Return `None` if the cache directory is not private or if the unpack fails.
#[must_use]
pub fn materialize_into(host: &dyn Host, cache_root: &Path) -> Option<PathBuf> {
    let canonical_root = canonical_path(host, cache_root);
    let name = format!("cmake-4.5-{}", hash_prefix());
    let target = canonical_root.join(&name);
    let private = ensure_private_dir(host, &canonical_root).ok()?;
    if is_complete(host, &target) {
        return Some(target);
    }

    let lock_path = canonical_root.join(format!("{name}.lock"));
    let _lock = host.lock_file(&lock_path, Some(LOCK_TIMEOUT)).ok()?;
    if is_complete(host, &target) {
        return Some(target);
    }
    private.recheck(host, &canonical_root).ok()?;

    let pid = std::process::id();
    let staging = canonical_root.join(format!(".{name}.tmp-{pid}"));
    let outcome = unpack(host, &staging, &target);
    if outcome.is_none() {
        let _ = host.remove_dir_all(&staging);
        return None;
    }
    Some(target)
}

/// Unpack into `staging` and move it to `target`.
fn unpack(host: &dyn Host, staging: &Path, target: &Path) -> Option<()> {
    if host.metadata_fresh(staging, Follow::No).is_ok() {
        host.remove_dir_all(staging).ok()?;
    }
    write_entries(host, staging, &read_entries()?)?;
    host.write(
        &staging.join(COMPLETE_MARKER),
        EMBEDDED_HASH_HEX.as_bytes(),
        WriteMode::Truncate,
    )
    .ok()?;
    if !has_sentinel(host, staging) {
        return None;
    }

    swap_into_place(host, staging, target, true)
}

/// One regular file of the embedded archive.
struct Entry {
    path: PathBuf,
    executable: bool,
    bytes: Vec<u8>,
}

/// Decompress the embedded archive in memory and return its regular files.
///
/// Return `None` for an entry that is not a regular file or whose path is not a
/// plain relative path. The build script writes only such entries.
fn read_entries() -> Option<Vec<Entry>> {
    let mut tar = Vec::new();
    zstd::stream::Decoder::new(EMBEDDED_BLOB)
        .ok()?
        .take(MAX_UNPACKED_BYTES.saturating_add(1))
        .read_to_end(&mut tar)
        .ok()?;
    if tar.len() as u64 > MAX_UNPACKED_BYTES {
        return None;
    }
    let mut archive = tar::Archive::new(tar.as_slice());
    let mut entries = Vec::new();
    for entry in archive.entries().ok()? {
        let mut entry = entry.ok()?;
        if entry.header().entry_type() != tar::EntryType::Regular {
            return None;
        }
        let path = entry.path().ok()?.into_owned();
        if path.as_os_str().is_empty()
            || !path
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return None;
        }
        let executable = entry.header().mode().ok()? & 0o111 != 0;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).ok()?;
        entries.push(Entry {
            path,
            executable,
            bytes,
        });
    }
    Some(entries)
}

/// Create the directories of `entries` below `root`, then write the files with
/// [`WRITERS`] threads.
fn write_entries(host: &dyn Host, root: &Path, entries: &[Entry]) -> Option<()> {
    let dirs: BTreeSet<&Path> = entries
        .iter()
        .filter_map(|entry| entry.path.parent())
        .collect();
    host.create_dir_all(root).ok()?;
    for dir in dirs {
        host.create_dir_all(&root.join(dir)).ok()?;
    }
    let write = |entry: &Entry| -> Option<()> {
        let path = root.join(&entry.path);
        host.write(&path, &entry.bytes, WriteMode::CreateNew).ok()?;
        if entry.executable {
            host.set_permissions(&path, 0o755).ok()?;
        }
        Some(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WRITERS)
            .map(|worker| {
                scope.spawn(move || {
                    entries
                        .iter()
                        .skip(worker)
                        .step_by(WRITERS)
                        .try_for_each(write)
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().ok().flatten())
    })
}

/// Move `staging` to `target` without replacing a complete directory.
///
/// If `target` exists and is complete, another process won the race. Remove
/// `staging` and use the winner. If `target` exists and is not complete, it is
/// a leftover of an interrupted unpack. Remove it and try once more.
fn swap_into_place(host: &dyn Host, staging: &Path, target: &Path, retry: bool) -> Option<()> {
    match host.rename_noreplace(staging, target) {
        Ok(()) => Some(()),
        Err(error) if error.kind == ErrorKind::AlreadyExists => {
            if is_complete(host, target) {
                let _ = host.remove_dir_all(staging);
                return Some(());
            }
            if !retry {
                return None;
            }
            host.remove_dir_all(target).ok()?;
            swap_into_place(host, staging, target, false)
        }
        Err(error) if error.kind == ErrorKind::Unsupported => {
            if host.metadata_fresh(target, Follow::No).is_ok() {
                host.remove_dir_all(target).ok()?;
            }
            host.rename(staging, target).ok()
        }
        Err(_) => None,
    }
}

/// The first 16 hexadecimal characters of the archive digest.
fn hash_prefix() -> &'static str {
    EMBEDDED_HASH_HEX.get(..16).unwrap_or(EMBEDDED_HASH_HEX)
}

fn has_sentinel(host: &dyn Host, root: &Path) -> bool {
    host.metadata(&root.join(SENTINEL), Follow::Yes)
        .is_ok_and(|metadata| metadata.kind == FileKind::File)
}

/// Check the marker and the sentinel file of an unpacked directory.
fn is_complete(host: &dyn Host, root: &Path) -> bool {
    let marker = host.read(&root.join(COMPLETE_MARKER), ReadRange::All { limit: 128 });
    marker.is_ok_and(|bytes| bytes == EMBEDDED_HASH_HEX.as_bytes()) && has_sentinel(host, root)
}

#[cfg(test)]
mod tests;

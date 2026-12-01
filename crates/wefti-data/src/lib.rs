// SPDX-License-Identifier: MIT OR Apache-2.0

//! Embedded `share/cmake-4.5` archive support for standalone single-binary Wefti.
//!
//! When no `WEFTI_VENDORED_DATA_ROOT`, sibling `share/cmake-4.5`, or checkout
//! `modules/cmake-4.5` exists, [`materialize_cmake_root`] unpacks the embedded
//! CMake 4.5.1 `Modules/`, `Templates/`, and `Help/` archive once into the user's
//! private cache directory keyed by its content hash.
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

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use wefti_archive::ExtractOptions;
use wefti_host::{FileKind, Follow, Host, ReadRange, WriteMode};
use wefti_store::{StoreConfig, StoreMode, canonical_path, ensure_private_dir};

include!(concat!(env!("OUT_DIR"), "/cmake_data_meta.rs"));

/// The compressed archive that the build script created.
static EMBEDDED_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cmake_data.tar.zst"));

/// File that CMake needs in a valid data root. It is also the cheap integrity probe.
const SENTINEL: &str = "Modules/CMakeDetermineSystem.cmake";

/// Name of the marker file. It holds [`EMBEDDED_HASH_HEX`] after a full unpack.
const COMPLETE_MARKER: &str = ".complete";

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
    let blob_path = canonical_root.join(format!(".{name}.tmp-{pid}.tar.zst"));
    let outcome = unpack(host, &staging, &blob_path, &target);
    let _ = host.remove_file(&blob_path);
    if outcome.is_none() {
        let _ = host.remove_dir_all(&staging);
        return None;
    }
    Some(target)
}

/// Unpack into `staging` and move it to `target`.
fn unpack(host: &dyn Host, staging: &Path, blob_path: &Path, target: &Path) -> Option<()> {
    if host.metadata_fresh(staging, Follow::No).is_ok() {
        host.remove_dir_all(staging).ok()?;
    }
    host.write(blob_path, EMBEDDED_BLOB, WriteMode::Truncate)
        .ok()?;
    let options = ExtractOptions {
        destination: staging.to_path_buf(),
        ..ExtractOptions::default()
    };
    wefti_archive::extract_archive(
        host,
        blob_path,
        options.with_confined_links().without_names(),
    )
    .ok()?;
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

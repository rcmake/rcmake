// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;

use wefti_host::{HostResult, PureHost, ReadRange, WriteMode};

use super::*;

/// Return the absolute path of the POSIX-style `path` on the build OS.
fn abs(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("C:{path}"))
    } else {
        PathBuf::from(path)
    }
}

fn host() -> HostResult<PureHost> {
    let host = PureHost::new(abs("/work"), abs("/work/wefti"));
    host.set_effective_uid(Some(1000))?;
    Ok(host)
}

/// Create the directory `path` with `mode`, owned by user 1000.
fn private_dir(host: &PureHost, path: &str, mode: u32) -> HostResult<PathBuf> {
    let root = abs(path);
    host.create_dir_all(&root)?;
    host.set_permissions(&root, mode)?;
    host.set_owner(&root, Some(1000))?;
    Ok(root)
}

fn cache_root(host: &PureHost) -> HostResult<PathBuf> {
    private_dir(host, "/cache", 0o700)
}

fn data_dir_name() -> String {
    format!("cmake-4.5-{}", hash_prefix())
}

#[test]
fn hash_is_a_sha256_digest() {
    assert_eq!(EMBEDDED_HASH_HEX.len(), 64);
    assert!(
        EMBEDDED_HASH_HEX
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    );
}

#[test]
fn cold_unpack_creates_the_data_root() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = materialize_into(&host, &root);
    assert_eq!(target, Some(root.join(data_dir_name())));
    let target = target.unwrap_or_default();
    assert!(has_sentinel(&host, &target));
    assert!(is_complete(&host, &target));
    for name in ["Templates", "Help", "share-notices"] {
        assert!(
            host.metadata(&target.join(name), Follow::Yes).is_ok(),
            "{name}"
        );
    }
    assert!(
        host.metadata(
            &target.join("share-notices/THIRD_PARTY_NOTICES.md"),
            Follow::Yes
        )
        .is_ok()
    );
    let reference = include_bytes!("../../../modules/cmake-4.5/Help/reference.zst");
    let unpacked = host.read(
        &target.join("Help/reference.zst"),
        ReadRange::All {
            limit: reference.len() as u64,
        },
    )?;
    assert!(
        unpacked == reference.as_slice(),
        "The help reference bytes differ"
    );
    Ok(())
}

#[test]
fn cold_unpack_leaves_no_temporary_files() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let _ = materialize_into(&host, &root);
    let mut names: Vec<String> = host
        .read_dir(&root)?
        .into_iter()
        .map(|entry| entry.name.to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [data_dir_name(), format!("{}.lock", data_dir_name())]
    );
    Ok(())
}

#[test]
fn warm_hit_does_not_unpack_again() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let first = materialize_into(&host, &root);
    let probe = root.join(data_dir_name()).join("probe.txt");
    host.write(&probe, b"keep", WriteMode::Truncate)?;
    let second = materialize_into(&host, &root);
    assert_eq!(first, second);
    assert_eq!(host.read(&probe, ReadRange::All { limit: 16 })?, b"keep");
    Ok(())
}

#[test]
fn already_present_directory_is_used_without_unpacking() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = root.join(data_dir_name());
    host.seed_file(&target.join(SENTINEL), b"# present")?;
    host.seed_file(&target.join(COMPLETE_MARKER), EMBEDDED_HASH_HEX.as_bytes())?;
    assert_eq!(materialize_into(&host, &root), Some(target.clone()));
    assert_eq!(
        host.read(&target.join(SENTINEL), ReadRange::All { limit: 16 })?,
        b"# present"
    );
    Ok(())
}

#[test]
fn marker_with_another_hash_triggers_a_repair() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = root.join(data_dir_name());
    host.seed_file(&target.join(SENTINEL), b"# stale")?;
    host.seed_file(&target.join(COMPLETE_MARKER), b"0000")?;
    assert_eq!(materialize_into(&host, &root), Some(target.clone()));
    assert!(is_complete(&host, &target));
    assert_ne!(
        host.read(&target.join(SENTINEL), ReadRange::All { limit: 1 << 20 })?,
        b"# stale"
    );
    Ok(())
}

#[test]
fn missing_sentinel_triggers_a_repair() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = root.join(data_dir_name());
    host.seed_file(&target.join(COMPLETE_MARKER), EMBEDDED_HASH_HEX.as_bytes())?;
    assert_eq!(materialize_into(&host, &root), Some(target.clone()));
    assert!(has_sentinel(&host, &target));
    Ok(())
}

#[test]
fn concurrent_callers_get_one_complete_directory() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let results: Vec<Option<PathBuf>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| materialize_into(&host, &root)))
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    let expected = Some(root.join(data_dir_name()));
    assert!(
        results.iter().all(|result| *result == expected),
        "{results:?}"
    );
    assert!(is_complete(&host, &root.join(data_dir_name())));
    Ok(())
}

#[test]
fn lost_race_uses_the_winner_and_removes_the_staging_directory() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = root.join(data_dir_name());
    let staging = root.join(".staging");
    host.seed_file(&target.join(SENTINEL), b"# winner")?;
    host.seed_file(&target.join(COMPLETE_MARKER), EMBEDDED_HASH_HEX.as_bytes())?;
    assert_eq!(unpack(&host, &staging, &target), Some(()));
    assert!(host.metadata(&staging, Follow::No).is_err());
    assert_eq!(
        host.read(&target.join(SENTINEL), ReadRange::All { limit: 16 })?,
        b"# winner"
    );
    Ok(())
}

#[test]
fn unpacked_files_keep_the_executable_bit() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    let target = materialize_into(&host, &root).unwrap_or_default();
    let script = host.metadata(&target.join("Modules/SquishRunTestCase.sh"), Follow::Yes)?;
    let module = host.metadata(&target.join(SENTINEL), Follow::Yes)?;
    assert_eq!(script.mode & 0o777, 0o755);
    assert_eq!(module.mode & 0o777, 0o644);
    // The mode comes from the name and the content, so it is the same on each OS:
    // a `#!` script without `.sh` is executable, and a batch file is not.
    let shebang = host.metadata(&target.join("Modules/Compiler/XL-Fortran/cpp"), Follow::Yes)?;
    let batch = host.metadata(&target.join("Modules/SquishRunTestCase.bat"), Follow::Yes)?;
    assert_eq!(shebang.mode & 0o777, 0o755);
    assert_eq!(batch.mode & 0o777, 0o644);
    Ok(())
}

#[test]
fn shared_cache_directory_is_refused() -> HostResult<()> {
    let host = host()?;
    let root = private_dir(&host, "/shared", 0o777)?;
    assert_eq!(materialize_into(&host, &root), None);
    assert!(
        host.metadata(&root.join(data_dir_name()), Follow::Yes)
            .is_err()
    );
    Ok(())
}

#[test]
fn another_users_cache_directory_is_refused() -> HostResult<()> {
    let host = host()?;
    let root = cache_root(&host)?;
    host.set_owner(&root, Some(2000))?;
    assert_eq!(materialize_into(&host, &root), None);
    Ok(())
}

#[test]
fn materialize_cmake_root_uses_the_configured_cache() -> HostResult<()> {
    let host = host()?;
    let root = private_dir(&host, "/cache-env", 0o700)?;
    host.env_set(
        b"WEFTI_CACHE_DIR",
        Some(wefti_host::path::from_native(&root).as_slice()),
    );
    let first = materialize_cmake_root(&host);
    assert_eq!(first, Some(root.join(data_dir_name())));
    assert_eq!(materialize_cmake_root(&host), first);
    Ok(())
}

#[test]
fn materialize_cmake_root_without_a_cache_returns_none() -> HostResult<()> {
    let host = host()?;
    assert_eq!(materialize_cmake_root(&host), None);
    Ok(())
}

#[test]
fn materialize_cmake_root_without_a_cache_uses_a_private_temp_directory() -> HostResult<()> {
    let host = host()?;
    // No `HOME`, `XDG_CACHE_HOME`, `LOCALAPPDATA`, or `WEFTI_CACHE_DIR`, as
    // under `env -i`. The temporary directory is shared and has the sticky bit.
    let temp = private_dir(&host, "/scratch-temp", 0o1777)?;
    host.env_set(
        b"TMPDIR",
        Some(wefti_host::path::from_native(&temp).as_slice()),
    );
    let cache = temp.join("wefti-1000").join("cache");
    let target = materialize_cmake_root(&host);
    assert_eq!(target, Some(cache.join(data_dir_name())));
    assert!(is_complete(&host, &cache.join(data_dir_name())));
    for dir in [temp.join("wefti-1000"), cache] {
        let metadata = host.metadata(&dir, Follow::No)?;
        assert_eq!(metadata.mode & 0o777, 0o700, "{}", dir.display());
    }
    Ok(())
}

#[test]
fn materialize_cmake_root_falls_back_when_the_user_cache_is_refused() -> HostResult<()> {
    let host = host()?;
    // Other users can write the configured cache directory, so it is refused.
    let shared_cache = private_dir(&host, "/shared-cache", 0o777)?;
    host.env_set(
        b"WEFTI_CACHE_DIR",
        Some(wefti_host::path::from_native(&shared_cache).as_slice()),
    );
    let temp = private_dir(&host, "/scratch-ro", 0o1777)?;
    host.env_set(
        b"TMPDIR",
        Some(wefti_host::path::from_native(&temp).as_slice()),
    );
    let target = materialize_cmake_root(&host);
    assert_eq!(
        target,
        Some(temp.join("wefti-1000/cache").join(data_dir_name()))
    );
    Ok(())
}

#[test]
fn temp_fallback_ignores_relative_and_missing_temp_directories() -> HostResult<()> {
    let host = host()?;
    host.env_set(b"TMPDIR", Some(b"relative/tmp"));
    host.env_set(b"TEMP", Some(b"/missing-temp"));
    assert_eq!(temp_cache_roots(&host), Vec::<PathBuf>::new());
    assert_eq!(materialize_cmake_root(&host), None);
    Ok(())
}

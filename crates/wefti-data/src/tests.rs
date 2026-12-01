// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;

use wefti_host::{HostResult, PureHost, ReadRange, WriteMode};

use super::*;

fn host() -> HostResult<PureHost> {
    let host = PureHost::new(PathBuf::from("/work"), PathBuf::from("/work/wefti"));
    host.set_effective_uid(Some(1000))?;
    Ok(host)
}

fn cache_root(host: &PureHost) -> HostResult<PathBuf> {
    let root = PathBuf::from("/cache");
    host.create_dir_all(&root)?;
    host.set_permissions(&root, 0o700)?;
    host.set_owner(&root, Some(1000))?;
    Ok(root)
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
    let blob = root.join(".blob.tar.zst");
    host.seed_file(&target.join(SENTINEL), b"# winner")?;
    host.seed_file(&target.join(COMPLETE_MARKER), EMBEDDED_HASH_HEX.as_bytes())?;
    assert_eq!(unpack(&host, &staging, &blob, &target), Some(()));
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
    Ok(())
}

#[test]
fn shared_cache_directory_is_refused() -> HostResult<()> {
    let host = host()?;
    let root = PathBuf::from("/shared");
    host.create_dir_all(&root)?;
    host.set_permissions(&root, 0o777)?;
    host.set_owner(&root, Some(1000))?;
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
    host.env_set(b"WEFTI_CACHE_DIR", Some(b"/cache-env"));
    let root = PathBuf::from("/cache-env");
    host.create_dir_all(&root)?;
    host.set_permissions(&root, 0o700)?;
    host.set_owner(&root, Some(1000))?;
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

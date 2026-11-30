use std::path::PathBuf;

use rcmake_host::{Host, PureHost};

use super::*;
use crate::StoreConfig;

fn host() -> PureHost {
    let root = if cfg!(windows) { "C:/work" } else { "/work" };
    let path = PathBuf::from(root);
    PureHost::new(path.clone(), path.join("cmake"))
}

fn store(host: &PureHost) -> HostResult<Store<'_>> {
    Store::new(host, StoreConfig::new(host.initial_cwd().join("cache")))
}

/// Give `path` the current time, so that its age starts at this call.
fn touch(host: &PureHost, path: &Path) -> HostResult<()> {
    host.set_times(path, None, Some(host.now()))
}

fn exists(host: &PureHost, path: &Path) -> bool {
    host.metadata(path, Follow::No).is_ok()
}

#[test]
fn collection_removes_only_stale_receipt_directories() -> HostResult<()> {
    let host = host();
    let store = store(&host)?;
    let staging = store.config.root.join("tmp");
    let stale = staging.join("receipt-1-2-3-4");
    let other = staging.join("other-dir");
    for dir in [&stale.join("nested/deeper"), &other] {
        host.create_dir_all(dir)?;
        host.seed_file(&dir.join("program"), b"copy")?;
    }
    host.seed_file(&stale.join("program"), b"copy")?;
    touch(&host, &stale)?;
    touch(&host, &other)?;
    host.sleep(STAGING_TTL);
    let fresh = staging.join("receipt-5-6-7-8");
    host.create_dir_all(&fresh)?;
    host.seed_file(&fresh.join("program"), b"copy")?;
    touch(&host, &fresh)?;

    let report = store.gc()?;
    assert_eq!(report.staging_removed, 1);
    assert!(!exists(&host, &stale));
    assert!(exists(&host, &fresh.join("program")));
    assert!(exists(&host, &other.join("program")));
    assert_eq!(store.gc()?, GcReport::default());
    Ok(())
}

#[test]
fn collection_does_not_follow_links_in_staging() -> HostResult<()> {
    let host = host();
    let store = store(&host)?;
    let staging = store.config.root.join("tmp");
    let outside = host.initial_cwd().join("outside");
    let kept = outside.join("kept");
    host.create_dir_all(&outside)?;
    host.seed_file(&kept, b"data")?;
    let stale = staging.join("receipt-stale");
    host.create_dir_all(&stale)?;
    host.symlink(&outside, &stale.join("inner-link"))?;
    let link = staging.join("receipt-link");
    host.symlink(&outside, &link)?;
    touch(&host, &outside)?;
    touch(&host, &stale)?;
    host.set_symlink_times(&link, None, Some(host.now()))?;
    host.sleep(STAGING_TTL);

    assert_eq!(store.gc()?.staging_removed, 1);
    assert!(!exists(&host, &stale));
    assert!(exists(&host, &link));
    assert!(exists(&host, &kept));
    Ok(())
}

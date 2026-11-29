//! Tests for SDK listings that fresh directory stamps validate.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rcmake_host::{Host, HostError, HostResult, PureHost, WriteMode};

use super::TraceMemo;

fn io(error: std::io::Error) -> HostError {
    HostError::from_io(error, None)
}

/// Make a small SDK with a file, a subdirectory, and links to both.
fn sdk(host: &dyn Host, root: &Path) -> HostResult<std::path::PathBuf> {
    let include = root.join("usr/include");
    host.create_dir_all(&include.join("sub"))?;
    host.create_dir_all(&include.join("other"))?;
    host.write(&include.join("a.h"), b"a", WriteMode::CreateNew)?;
    host.write(&include.join("sub/b.h"), b"b", WriteMode::CreateNew)?;
    host.symlink(Path::new("sub"), &include.join("dir"))?;
    host.symlink(Path::new("a.h"), &include.join("alias.h"))?;
    Ok(include)
}

#[test]
fn verification_memos_keep_no_answers() -> HostResult<()> {
    let base: Arc<dyn Host> = Arc::new(PureHost::new("/work".into(), "/work/cmake".into()));
    let include = sdk(base.as_ref(), Path::new("/work/sdk"))?;
    let file = include.join("a.h");
    let memo = TraceMemo::verifying(Arc::clone(&base));
    let first = memo.sdk_digest(base.as_ref(), &include)?;
    memo.file_digest(base.as_ref(), &file)?;
    memo.tool_digest(base.as_ref(), &file)?;
    memo.prefetch_sdk_digest(base.as_ref(), &include, &AtomicBool::new(false));
    let lock = || io(std::io::Error::other("lock"));
    {
        let sdk = memo.sdk.lock().map_err(|_| lock())?;
        assert!(sdk.done.is_empty() && sdk.inflight.is_empty());
    }
    {
        let files = memo.files.lock().map_err(|_| lock())?;
        assert!(files.done.is_empty() && files.inflight.is_empty());
    }
    assert!(memo.tools.lock().map_err(|_| lock())?.is_empty());
    // A change through the base host is visible without a generation change.
    base.write(&include.join("new.h"), b"n", WriteMode::CreateNew)?;
    assert_ne!(memo.sdk_digest(base.as_ref(), &include)?, first);
    assert_eq!(memo.sdk_graph_hits(), 0);
    Ok(())
}

#[cfg(unix)]
mod native {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use rcmake_host::{
        Follow, Host, HostError, HostResult, MemoHost, Metadata, NativeHost, WriteMode,
    };

    use super::super::{Digest, TraceMemo, sdk_tree_listing_digest, tree_listing_digest};
    use super::{io, sdk};

    /// A native host that reports every object as owned by the superuser
    /// without group or other write permission, as a system SDK is.
    struct SystemOwned {
        base: NativeHost,
        writable: Option<PathBuf>,
        redirect: std::sync::Mutex<Option<RootRedirect>>,
        after_dir_read: std::sync::Mutex<Option<DirReadAction>>,
    }

    type DirReadAction = Box<dyn FnOnce() -> HostResult<()> + Send>;

    struct RootRedirect {
        read_root: PathBuf,
        replacement: PathBuf,
        link: PathBuf,
    }

    impl SystemOwned {
        fn new(base: NativeHost) -> Self {
            Self {
                base,
                writable: None,
                redirect: Default::default(),
                after_dir_read: Default::default(),
            }
        }
    }

    fn system_owned(mut metadata: Metadata) -> Metadata {
        metadata.owner = Some(0);
        metadata.mode &= !0o022;
        metadata
    }

    impl Host for SystemOwned {
        fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
            self.base.metadata(p, follow).map(system_owned)
        }

        fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
            let metadata = self.base.metadata_fresh(p, follow)?;
            let redirect = {
                let mut slot = self
                    .redirect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if slot
                    .as_ref()
                    .is_some_and(|redirect| redirect.read_root == p)
                {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some(redirect) = redirect {
                self.base.rename(&redirect.replacement, &redirect.link)?;
            }
            Ok(system_owned(metadata))
        }

        fn directory_times_track_names(&self) -> bool {
            true
        }

        fn write_access_denied(&self, p: &Path) -> bool {
            self.writable.as_deref() != Some(p)
        }

        fn read_dir(&self, p: &Path) -> HostResult<Vec<rcmake_host::DirEntry>> {
            let entries = self.base.read_dir(p)?;
            let action = self
                .after_dir_read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(action) = action {
                action()?;
            }
            Ok(entries)
        }

        rcmake_host::forward_host!(@ base, read);
        rcmake_host::forward_host!(@ base, read_with_origin);
        rcmake_host::forward_host!(@ base, read_chunks);
        rcmake_host::forward_host!(@method base, write(p: &::std::path::Path, data: &[u8], mode: rcmake_host::WriteMode) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, create_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, create_private_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, remove_file(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, remove_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, remove_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, rename(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, rename_noreplace(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, lock_file(path: &::std::path::Path,
        timeout: Option<::core::time::Duration>,
        ) -> rcmake_host::HostResult<Box<dyn rcmake_host::FileLockGuard>>);
        rcmake_host::forward_host!(@method base, copy_file(from: &::std::path::Path, to: &::std::path::Path, opts: rcmake_host::CopyOptions) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, symlink(target: &::std::path::Path, link: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, hard_link(src: &::std::path::Path, dst: &::std::path::Path) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@ base, read_link);
        rcmake_host::forward_host!(@method base, canonicalize(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
        rcmake_host::forward_host!(@method base, canonicalize_fresh(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
        rcmake_host::forward_host!(@method base, set_permissions(p: &::std::path::Path, mode: u32) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, set_times(p: &::std::path::Path,
        atime: Option<rcmake_host::FileTime>,
        mtime: Option<rcmake_host::FileTime>,
        ) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@method base, set_symlink_times(path: &::std::path::Path,
        atime: Option<rcmake_host::FileTime>,
        mtime: Option<rcmake_host::FileTime>,
        ) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(@ base, open_read);
        rcmake_host::forward_host!(@ base, scratch_file);
        rcmake_host::forward_host!(@ base, scratch_file_in);
        rcmake_host::forward_host!(@method base, write_from(path: &::std::path::Path,
        mode: rcmake_host::WriteMode,
        input: &mut dyn ::std::io::Read,
        len: u64,
        ) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(base, env, process, services);
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        native: Arc<dyn Host>,
        host: Arc<MemoHost<dyn Host>>,
        memo: TraceMemo,
        root: PathBuf,
    }

    impl Fixture {
        fn new(system: bool) -> HostResult<Self> {
            let temp = tempfile::tempdir().map_err(io)?;
            let native: Arc<dyn Host> = if system {
                Arc::new(SystemOwned::new(NativeHost::new()?))
            } else {
                Arc::new(NativeHost::new()?)
            };
            let root = native.canonicalize(temp.path())?;
            let host = Arc::new(MemoHost::from_shared(Arc::clone(&native)));
            let memo = TraceMemo::with_generation(Arc::clone(&host));
            Ok(Self {
                _temp: temp,
                native,
                host,
                memo,
                root,
            })
        }

        fn digest(&self, sdk: &Path) -> HostResult<Digest> {
            let digest = self.memo.sdk_digest(self.host.as_ref(), sdk)?;
            assert_eq!(digest, sdk_tree_listing_digest(self.native.as_ref(), sdk)?);
            Ok(digest)
        }

        /// Stand for a process call, which gives every path a new generation.
        fn run_process(&self) {
            self.host.clear();
        }
    }

    /// Wait until the stamps of directories made now are usable.
    fn age() {
        std::thread::sleep(std::time::Duration::from_millis(2_100));
    }

    #[test]
    fn ordinary_listing_retries_when_the_generation_changes() -> HostResult<()> {
        let temp = tempfile::tempdir().map_err(io)?;
        let native = Arc::new(SystemOwned::new(NativeHost::new()?));
        let root = native.canonicalize(temp.path())?.join("Modules");
        native.create_dir_all(&root)?;
        let digest = tree_listing_digest(native.as_ref(), &root)?;
        let base: Arc<dyn Host> = native.clone();
        let host = Arc::new(MemoHost::from_shared(base));
        let memo = TraceMemo::with_generation(Arc::clone(&host));
        let arm = |action: DirReadAction| {
            *native
                .after_dir_read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(action);
        };
        let change = Arc::clone(&host);
        arm(Box::new(move || {
            change.clear();
            Ok(())
        }));
        assert_eq!(memo.tree_digest(host.as_ref(), &root)?, digest);

        host.clear();
        let change = Arc::clone(&host);
        let file = root.join("NewModule.cmake");
        arm(Box::new(move || {
            change.write(&file, b"", WriteMode::CreateNew)
        }));
        let updated = memo.tree_digest(host.as_ref(), &root)?;
        assert_ne!(updated, digest);
        assert_eq!(updated, tree_listing_digest(native.as_ref(), &root)?);
        Ok(())
    }

    #[test]
    fn stamped_sdk_listings_survive_process_calls_and_detect_every_change() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let native = fixture.native.as_ref();
        let names = [
            "same", "add", "remove", "rename", "link", "external", "return",
        ];
        let mut sdks = Vec::new();
        for name in names {
            sdks.push(sdk(native, &fixture.root.join(name))?);
        }
        // `external` links to a directory outside the SDK through a switchable link.
        let outside = fixture.root.join("outside");
        for choice in ["A", "B"] {
            native.create_dir_all(&outside.join(choice).join("inc"))?;
        }
        native.symlink(Path::new("A"), &outside.join("choice"))?;
        native.symlink(&outside.join("choice/inc"), &sdks[5].join("ext"))?;
        // `return` resolves outside the SDK and back: `inside -> ../../../out/dir`,
        // `t -> inside/../back`, and `out/back -> <sdk>/sub`.
        let back = fixture.root.join("out");
        native.create_dir_all(&back.join("dir"))?;
        native.symlink(Path::new("../../../out/dir"), &sdks[6].join("inside"))?;
        native.symlink(Path::new("inside/../back"), &sdks[6].join("t"))?;
        native.symlink(&sdks[6].join("sub"), &back.join("back"))?;
        age();

        let first: Vec<_> = sdks
            .iter()
            .map(|sdk| fixture.digest(sdk))
            .collect::<HostResult<_>>()?;

        // Fast path 2: the stamps match after a process call.
        fixture.run_process();
        let hits = fixture.memo.sdk_graph_hits();
        assert_eq!(fixture.digest(&sdks[0])?, first[0]);
        assert_eq!(fixture.memo.sdk_graph_hits(), hits + 1);
        // Fast path 1: the stamp check refreshed the generation.
        assert_eq!(fixture.digest(&sdks[0])?, first[0]);
        assert_eq!(fixture.memo.sdk_graph_hits(), hits + 2);

        // Change each other SDK outside the configure host, as a compiler can.
        native.write(&sdks[1].join("sub/new.h"), b"n", WriteMode::CreateNew)?;
        native.remove_file(&sdks[2].join("a.h"))?;
        native.rename(&sdks[3].join("sub/b.h"), &sdks[3].join("sub/c.h"))?;
        native.remove_file(&sdks[4].join("dir"))?;
        native.symlink(Path::new("other"), &sdks[4].join("dir"))?;
        native.remove_file(&outside.join("choice"))?;
        native.symlink(Path::new("B"), &outside.join("choice"))?;
        native.remove_file(&back.join("back"))?;
        native.symlink(&sdks[6].join("other"), &back.join("back"))?;
        fixture.run_process();
        let hits = fixture.memo.sdk_graph_hits();
        for (index, sdk) in sdks.iter().enumerate().skip(1) {
            assert_ne!(fixture.digest(sdk)?, first[index], "{}", names[index]);
        }
        assert_eq!(fixture.memo.sdk_graph_hits(), hits);
        Ok(())
    }

    #[test]
    fn fresh_stamps_validate_a_listing_when_the_generation_changes() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let include = fixture.root.join("include");
        fixture.native.create_dir_all(&include)?;
        fixture
            .native
            .write(&include.join("a.h"), b"a", WriteMode::CreateNew)?;
        age();
        let digest = fixture.digest(&include)?;
        let cached = fixture
            .memo
            .sdk
            .lock()
            .map_err(|_| io(std::io::Error::other("Cannot lock the SDK memo.")))?
            .done
            .get(&include)
            .cloned()
            .ok_or_else(|| HostError::unsupported("The SDK listing was not cached."))?;
        let listing = super::super::SdkListing {
            digest: cached.digest,
            generation: cached.generation,
            protected_generation: None,
            links: Vec::new(),
            target_generations: Default::default(),
            dirs: cached.dirs.clone(),
        };
        assert!(listing.generation.is_some());
        fixture.run_process();
        let validate = || {
            fixture.memo.try_cached_sdk(
                fixture.host.as_ref(),
                &include,
                &include,
                &listing,
                listing.generation,
            )
        };
        assert_eq!(validate()?, Some(digest));
        fixture
            .native
            .write(&include.join("b.h"), b"b", WriteMode::CreateNew)?;
        assert_eq!(validate()?, None);
        Ok(())
    }

    #[test]
    fn protected_sdk_cache_detects_root_replacement() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let root = fixture.root.join("include");
        let native = fixture.native.as_ref();
        native.create_dir_all(&root)?;
        native.write(&root.join("a.h"), b"a", WriteMode::CreateNew)?;
        age();
        let digest = fixture.digest(&root)?;
        let epoch = fixture.host.stable_sdk_generation_for(&root);

        fixture.host.rename(&root, &fixture.root.join("old"))?;
        fixture.host.create_dir_all(&root)?;
        fixture
            .host
            .write(&root.join("b.h"), b"b", WriteMode::CreateNew)?;

        assert_eq!(fixture.host.stable_sdk_generation_for(&root), epoch);
        assert_ne!(fixture.digest(&root)?, digest);
        Ok(())
    }

    #[test]
    fn writable_sdk_subdirectory_disables_protected_reuse() -> HostResult<()> {
        let temp = tempfile::tempdir().map_err(io)?;
        let mut native = SystemOwned::new(NativeHost::new()?);
        let include = sdk(&native, temp.path())?;
        let include = native.canonicalize(&include)?;
        let writable = include.join("sub");
        native.writable = Some(writable.clone());
        let host: Arc<dyn Host> = Arc::new(native);
        let host = Arc::new(MemoHost::from_shared(host));
        let memo = TraceMemo::with_generation(Arc::clone(&host));
        age();
        let before = memo.sdk_digest(host.as_ref(), &include)?;
        assert!(host.stable_sdk_generation_for(&include).is_some());
        let listing = memo
            .sdk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .done
            .get(&include)
            .cloned()
            .ok_or_else(|| HostError::unsupported("The SDK listing was not cached."))?;
        assert!(!listing.dirs.is_empty());
        assert_eq!(listing.protected_generation, None);
        let generation = memo.generation(&include);
        host.write(&writable.join("new.h"), b"new", WriteMode::CreateNew)?;
        assert_ne!(memo.generation(&include), generation);
        assert_ne!(memo.sdk_digest(host.as_ref(), &include)?, before);
        Ok(())
    }

    #[test]
    fn protected_sdk_cache_checks_root_spelling_after_digest() -> HostResult<()> {
        let temp = tempfile::tempdir().map_err(io)?;
        let native = Arc::new(SystemOwned::new(NativeHost::new()?));
        let parent = native.canonicalize(temp.path())?;
        let canonical = sdk(native.as_ref(), &parent.join("a"))?;
        let other = sdk(native.as_ref(), &parent.join("b"))?;
        let link = parent.join("selected");
        let replacement = parent.join("replacement");
        native.symlink(Path::new("a"), &link)?;
        native.symlink(Path::new("b"), &replacement)?;
        let root = link.join("usr/include");
        let base: Arc<dyn Host> = native.clone();
        let host = Arc::new(MemoHost::from_shared(base));
        let memo = TraceMemo::with_generation(Arc::clone(&host));
        age();
        memo.sdk_digest(host.as_ref(), &root)?;
        let listing = memo
            .sdk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .done
            .get(&canonical)
            .cloned()
            .ok_or_else(|| HostError::unsupported("The SDK listing was not cached."))?;
        assert!(listing.protected_generation.is_some());
        assert!(
            memo.try_cached_sdk(host.as_ref(), &root, &canonical, &listing, None)?
                .is_some()
        );
        *native
            .redirect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RootRedirect {
            read_root: root.clone(),
            replacement,
            link,
        });
        assert_eq!(
            memo.try_cached_sdk(host.as_ref(), &root, &canonical, &listing, None)?,
            None
        );
        assert_eq!(host.canonicalize_fresh(&root)?, other);
        Ok(())
    }

    #[test]
    fn sdk_listings_that_this_user_can_change_are_walked_again() -> HostResult<()> {
        let fixture = Fixture::new(false)?;
        let include = sdk(fixture.native.as_ref(), &fixture.root.join("user"))?;
        age();
        let first = fixture.digest(&include)?;
        fixture.run_process();
        let hits = fixture.memo.sdk_graph_hits();
        assert_eq!(fixture.digest(&include)?, first);
        assert_eq!(fixture.memo.sdk_graph_hits(), hits);
        // A file of this user is hashed again even when its metadata is restored.
        let file = include.join("a.h");
        let before = fixture.native.metadata(&file, Follow::Yes)?;
        let digest = fixture.memo.file_digest(fixture.host.as_ref(), &file)?;
        fixture.native.write(&file, b"z", WriteMode::Truncate)?;
        fixture
            .native
            .set_times(&file, Some(before.atime), Some(before.mtime))?;
        assert_ne!(
            fixture.memo.file_digest(fixture.host.as_ref(), &file)?,
            digest
        );
        Ok(())
    }

    #[test]
    fn fresh_sdk_directories_are_walked_again_after_a_process_call() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let include = sdk(fixture.native.as_ref(), &fixture.root.join("fresh"))?;
        let first = fixture.digest(&include)?;
        fixture.run_process();
        let hits = fixture.memo.sdk_graph_hits();
        // A change within the same second can keep the stamp. Walk again.
        assert_eq!(fixture.digest(&include)?, first);
        assert_eq!(fixture.memo.sdk_graph_hits(), hits);
        Ok(())
    }

    #[test]
    fn prefetched_sdk_listings_are_checked_before_use() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let native = fixture.native.as_ref();
        let same = sdk(native, &fixture.root.join("same"))?;
        let changed = sdk(native, &fixture.root.join("changed"))?;
        age();
        fixture
            .memo
            .prefetch_sdk_digest(native, &same, &AtomicBool::new(false));
        fixture
            .memo
            .prefetch_sdk_digest(native, &changed, &AtomicBool::new(false));
        native.write(&changed.join("late.h"), b"l", WriteMode::CreateNew)?;
        let hits = fixture.memo.sdk_graph_hits();
        fixture.digest(&same)?;
        assert_eq!(fixture.memo.sdk_graph_hits(), hits + 1);
        fixture.digest(&changed)?;
        assert_eq!(fixture.memo.sdk_graph_hits(), hits + 1);
        Ok(())
    }

    #[test]
    fn cancelled_sdk_prefetches_keep_no_listing() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let native = fixture.native.as_ref();
        let include = sdk(native, &fixture.root.join("cancelled"))?;
        age();
        fixture
            .memo
            .prefetch_sdk_digest(native, &include, &AtomicBool::new(true));
        let lock = || io(std::io::Error::other("lock"));
        {
            let sdk = fixture.memo.sdk.lock().map_err(|_| lock())?;
            assert!(sdk.done.is_empty() && sdk.inflight.is_empty());
        }
        let hits = fixture.memo.sdk_graph_hits();
        fixture.digest(&include)?;
        assert_eq!(fixture.memo.sdk_graph_hits(), hits);
        Ok(())
    }

    #[test]
    fn single_flight_file_hash_shares_inflight_work_and_resists_cancel_while_waited()
    -> HostResult<()> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        type ReadGate = (mpsc::Sender<()>, Arc<std::sync::Mutex<mpsc::Receiver<()>>>);

        struct GateReader<'a> {
            inner: Box<dyn rcmake_host::ReadSeek + 'a>,
            gate: Option<ReadGate>,
            first_read: bool,
        }

        impl Read for GateReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                if !self.first_read {
                    self.first_read = true;
                    if let Some((started, release)) = self.gate.take() {
                        let _ = started.send(());
                        if let Ok(rx) = release.lock() {
                            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                        }
                    }
                }
                Ok(n)
            }
        }

        impl Seek for GateReader<'_> {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        struct CountingSystemHost {
            inner: SystemOwned,
            opens: AtomicUsize,
            gate: std::sync::Mutex<Option<ReadGate>>,
        }

        impl Host for CountingSystemHost {
            fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
                self.inner.metadata(p, follow)
            }

            fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
                self.inner.metadata_fresh(p, follow)
            }

            fn directory_times_track_names(&self) -> bool {
                true
            }

            fn open_read(&self, p: &Path) -> HostResult<Box<dyn rcmake_host::ReadSeek + '_>> {
                self.inner.open_read(p)
            }

            fn open_read_with_metadata(
                &self,
                p: &Path,
            ) -> HostResult<(Box<dyn rcmake_host::ReadSeek + '_>, Option<Metadata>)> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                let (reader, meta) = self.inner.base.open_read_with_metadata(p)?;
                let meta = meta.map(system_owned);
                let gate = self.gate.lock().ok().and_then(|mut slot| slot.take());
                Ok((
                    Box::new(GateReader {
                        inner: reader,
                        gate,
                        first_read: false,
                    }),
                    meta,
                ))
            }

            rcmake_host::forward_host!(@ inner, read);
            rcmake_host::forward_host!(@ inner, read_with_origin);
            rcmake_host::forward_host!(@ inner, read_chunks);
            rcmake_host::forward_host!(@method inner, write(p: &::std::path::Path, data: &[u8], mode: rcmake_host::WriteMode) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, read_dir(p: &::std::path::Path) -> rcmake_host::HostResult<Vec<rcmake_host::DirEntry>>);
            rcmake_host::forward_host!(@method inner, create_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, create_private_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_file(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, rename(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, rename_noreplace(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, lock_file(path: &::std::path::Path, timeout: Option<::core::time::Duration>) -> rcmake_host::HostResult<Box<dyn rcmake_host::FileLockGuard>>);
            rcmake_host::forward_host!(@method inner, copy_file(from: &::std::path::Path, to: &::std::path::Path, opts: rcmake_host::CopyOptions) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, symlink(target: &::std::path::Path, link: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, hard_link(src: &::std::path::Path, dst: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@ inner, read_link);
            rcmake_host::forward_host!(@method inner, canonicalize(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
            rcmake_host::forward_host!(@method inner, canonicalize_fresh(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
            rcmake_host::forward_host!(@method inner, set_permissions(p: &::std::path::Path, mode: u32) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, set_times(p: &::std::path::Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, set_symlink_times(path: &::std::path::Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@ inner, scratch_file);
            rcmake_host::forward_host!(@ inner, scratch_file_in);
            rcmake_host::forward_host!(@method inner, write_from(path: &::std::path::Path, mode: rcmake_host::WriteMode, input: &mut dyn ::std::io::Read, len: u64) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(inner, env, process, services);
        }

        let temp = tempfile::tempdir().map_err(io)?;
        let file = temp.path().join("big-tool.bin");
        // Write > 512 KiB so the reader spans multiple 256 KiB chunks.
        let payload = vec![0x42u8; 600 * 1024];
        let native = NativeHost::new()?;
        native.write(&file, &payload, WriteMode::CreateNew)?;
        age();

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let host = Arc::new(CountingSystemHost {
            inner: SystemOwned::new(native),
            opens: AtomicUsize::new(0),
            gate: std::sync::Mutex::new(Some((
                started_tx,
                Arc::new(std::sync::Mutex::new(release_rx)),
            ))),
        });
        let memo = Arc::new(TraceMemo::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let expected = Digest::hash(&payload);

        let bg_host = Arc::clone(&host);
        let bg_memo = Arc::clone(&memo);
        let bg_file = file.clone();
        let bg_cancel = Arc::clone(&cancel);
        let bg = std::thread::spawn(move || {
            bg_memo.prefetch_file_digest_cancellable(bg_host.as_ref(), &bg_file, &bg_cancel);
        });

        // Wait until prefetch has opened the file and paused mid-read.
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| io(std::io::Error::other("prefetch did not start")))?;

        let fg_host = Arc::clone(&host);
        let fg_memo = Arc::clone(&memo);
        let fg_file = file.clone();
        let fg = std::thread::spawn(move || fg_memo.file_digest(fg_host.as_ref(), &fg_file));

        // Wait briefly for foreground to register as a waiter on the in-flight entry.
        let deadline = host.inner.base.monotonic() + std::time::Duration::from_secs(5);
        loop {
            let waiting = memo.files.lock().ok().is_some_and(|state| {
                state
                    .inflight
                    .values()
                    .any(|entry| entry.foreground_waiters.load(Ordering::Acquire) > 0)
            });
            if waiting || host.inner.base.monotonic() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // Setting cancel while foreground is waiting MUST NOT abort the shared hash.
        cancel.store(true, Ordering::Release);
        let _ = release_tx.send(());

        let digest = fg
            .join()
            .map_err(|_| io(std::io::Error::other("fg panicked")))??;
        bg.join()
            .map_err(|_| io(std::io::Error::other("bg panicked")))?;

        assert_eq!(digest, expected);
        assert_eq!(
            host.opens.load(Ordering::SeqCst),
            1,
            "prefetch and foreground must share one single-flight file read"
        );
        Ok(())
    }

    #[test]
    fn cancelled_unused_file_prefetch_keeps_nothing() -> HostResult<()> {
        let fixture = Fixture::new(true)?;
        let file = fixture.root.join("unused-tool.bin");
        fixture
            .native
            .write(&file, &vec![0x11u8; 512 * 1024], WriteMode::CreateNew)?;
        age();
        fixture.memo.prefetch_file_digest_cancellable(
            fixture.native.as_ref(),
            &file,
            &AtomicBool::new(true),
        );
        let lock = || io(std::io::Error::other("lock"));
        let files = fixture.memo.files.lock().map_err(|_| lock())?;
        assert!(files.done.is_empty() && files.inflight.is_empty());
        Ok(())
    }

    #[test]
    fn single_flight_file_hash_waiter_rehashes_when_symlink_retargets() -> HostResult<()> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::atomic::Ordering;
        use std::sync::mpsc;

        type ReadGate = (mpsc::Sender<()>, Arc<std::sync::Mutex<mpsc::Receiver<()>>>);

        struct GateReader<'a> {
            inner: Box<dyn rcmake_host::ReadSeek + 'a>,
            gate: Option<ReadGate>,
            first_read: bool,
        }

        impl Read for GateReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                if !self.first_read {
                    self.first_read = true;
                    if let Some((started, release)) = self.gate.take() {
                        let _ = started.send(());
                        if let Ok(rx) = release.lock() {
                            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                        }
                    }
                }
                Ok(n)
            }
        }

        impl Seek for GateReader<'_> {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        struct GatedSystemHost {
            inner: SystemOwned,
            gate: std::sync::Mutex<Option<ReadGate>>,
        }

        impl Host for GatedSystemHost {
            fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
                self.inner.metadata(p, follow)
            }

            fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
                self.inner.metadata_fresh(p, follow)
            }

            fn directory_times_track_names(&self) -> bool {
                true
            }

            fn open_read(&self, p: &Path) -> HostResult<Box<dyn rcmake_host::ReadSeek + '_>> {
                self.inner.open_read(p)
            }

            fn open_read_with_metadata(
                &self,
                p: &Path,
            ) -> HostResult<(Box<dyn rcmake_host::ReadSeek + '_>, Option<Metadata>)> {
                let (reader, meta) = self.inner.base.open_read_with_metadata(p)?;
                let meta = meta.map(system_owned);
                let gate = self.gate.lock().ok().and_then(|mut slot| slot.take());
                Ok((
                    Box::new(GateReader {
                        inner: reader,
                        gate,
                        first_read: false,
                    }),
                    meta,
                ))
            }

            rcmake_host::forward_host!(@ inner, read);
            rcmake_host::forward_host!(@ inner, read_with_origin);
            rcmake_host::forward_host!(@ inner, read_chunks);
            rcmake_host::forward_host!(@method inner, write(p: &::std::path::Path, data: &[u8], mode: rcmake_host::WriteMode) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, read_dir(p: &::std::path::Path) -> rcmake_host::HostResult<Vec<rcmake_host::DirEntry>>);
            rcmake_host::forward_host!(@method inner, create_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, create_private_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_file(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_dir(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, remove_dir_all(p: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, rename(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, rename_noreplace(from: &::std::path::Path, to: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, lock_file(path: &::std::path::Path, timeout: Option<::core::time::Duration>) -> rcmake_host::HostResult<Box<dyn rcmake_host::FileLockGuard>>);
            rcmake_host::forward_host!(@method inner, copy_file(from: &::std::path::Path, to: &::std::path::Path, opts: rcmake_host::CopyOptions) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, symlink(target: &::std::path::Path, link: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, hard_link(src: &::std::path::Path, dst: &::std::path::Path) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@ inner, read_link);
            rcmake_host::forward_host!(@method inner, canonicalize(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
            rcmake_host::forward_host!(@method inner, canonicalize_fresh(p: &::std::path::Path) -> rcmake_host::HostResult<::std::path::PathBuf>);
            rcmake_host::forward_host!(@method inner, set_permissions(p: &::std::path::Path, mode: u32) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, set_times(p: &::std::path::Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@method inner, set_symlink_times(path: &::std::path::Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(@ inner, scratch_file);
            rcmake_host::forward_host!(@ inner, scratch_file_in);
            rcmake_host::forward_host!(@method inner, write_from(path: &::std::path::Path, mode: rcmake_host::WriteMode, input: &mut dyn ::std::io::Read, len: u64) -> rcmake_host::HostResult<()>);
            rcmake_host::forward_host!(inner, env, process, services);
        }

        let temp = tempfile::tempdir().map_err(io)?;
        let target_a = temp.path().join("target_a.bin");
        let target_b = temp.path().join("target_b.bin");
        let link = temp.path().join("tool_link");
        let payload_a = vec![0xAAu8; 600 * 1024];
        let payload_b = vec![0xBBu8; 600 * 1024];
        let native = NativeHost::new()?;
        native.write(&target_a, &payload_a, WriteMode::CreateNew)?;
        native.write(&target_b, &payload_b, WriteMode::CreateNew)?;
        native.symlink(&target_a, &link)?;
        age();

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let host = Arc::new(GatedSystemHost {
            inner: SystemOwned::new(native),
            gate: std::sync::Mutex::new(Some((
                started_tx,
                Arc::new(std::sync::Mutex::new(release_rx)),
            ))),
        });
        let memo = Arc::new(TraceMemo::default());
        let cancel = Arc::new(AtomicBool::new(false));

        // Leader prefetches `target_a` directly and pauses mid-read.
        let bg_host = Arc::clone(&host);
        let bg_memo = Arc::clone(&memo);
        let bg_path = target_a.clone();
        let bg_cancel = Arc::clone(&cancel);
        let bg = std::thread::spawn(move || {
            bg_memo.prefetch_file_digest_cancellable(bg_host.as_ref(), &bg_path, &bg_cancel);
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| io(std::io::Error::other("prefetch did not start")))?;

        // Foreground waiter opens via `link -> target_a` and joins the in-flight leader.
        let fg_host = Arc::clone(&host);
        let fg_memo = Arc::clone(&memo);
        let fg_link = link.clone();
        let fg = std::thread::spawn(move || fg_memo.file_digest(fg_host.as_ref(), &fg_link));

        let deadline = host.inner.base.monotonic() + std::time::Duration::from_secs(5);
        loop {
            let waiting = memo.files.lock().ok().is_some_and(|state| {
                state
                    .inflight
                    .values()
                    .any(|entry| entry.foreground_waiters.load(Ordering::Acquire) > 0)
            });
            if waiting || host.inner.base.monotonic() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        // Retarget `link` from `target_a` to `target_b` WHILE foreground is waiting!
        host.inner.base.remove_file(&link)?;
        host.inner.base.symlink(&target_b, &link)?;

        let _ = release_tx.send(());
        let digest = fg
            .join()
            .map_err(|_| io(std::io::Error::other("fg panicked")))??;
        bg.join()
            .map_err(|_| io(std::io::Error::other("bg panicked")))?;

        assert_eq!(
            digest,
            Digest::hash(&payload_b),
            "waiter must re-check its symlink target after waiting and hash the new target"
        );
        Ok(())
    }
}

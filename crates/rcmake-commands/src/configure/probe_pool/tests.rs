use super::*;
use rcmake_host::PureHost;

fn work() -> &'static Path {
    Path::new(if cfg!(windows) { "C:/work" } else { "/work" })
}

/// A file under [`work`] with `/` separators only, as the dependency trace records it.
fn work_file(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("{}/{name}", work().display()))
}

#[test]
fn limits_total_jobs_and_uses_explicit_settings_first() {
    let host = PureHost::default();
    assert_eq!(job_limit(&host, 0, None).effective, 1);
    host.env_set(b"RCMAKE_PROBE_JOBS", Some(b"100"));
    assert_eq!(job_limit(&host, 4 * GIB, None).effective, 2);
    assert_eq!(
        job_limit(&host, 4 * GIB, None).clamp,
        Some(JobClamp::Memory)
    );
    let limit = job_limit(&host, 16 * GIB, NonZeroUsize::new(1));
    assert_eq!(limit.requested, 1);
    assert_eq!(limit.effective, 1);
    assert_eq!(limit.clamp, None);
}

#[test]
fn claims_and_cleans_distinct_scratch_directories() -> HostResult<()> {
    let host = PureHost::default();
    let root = work().join("spec");
    host.create_dir_all(&root)?;
    {
        let first = Scratch::create(&host, &root)?;
        let second = Scratch::create(&host, &root)?;
        assert_ne!(first.path, second.path);
        assert_eq!(host.read_dir(&root)?.len(), 4);
    }
    assert!(host.read_dir(&root)?.is_empty());
    Ok(())
}
struct TestCompiler;

impl ProcessVerifier for TestCompiler {
    fn confines_writes(&self, _request: &RunRequest) -> bool {
        true
    }

    fn preflight(&self, request: &RunRequest) -> Option<rcmake_store::Trace> {
        let [command] = request.pipeline.as_slice() else {
            return None;
        };
        (command.program == path::from_native_cmake(&work().join("compiler"))).then(Vec::new)
    }

    fn dependencies(
        &self,
        _: &RunRequest,
        _: &rcmake_host::RunOutput,
        _: &[rcmake_store::InputStamp],
    ) -> Option<super::super::try_compile::journal::DependencyClosure> {
        use super::super::try_compile::journal::DependencyClosure;
        Some(DependencyClosure {
            files: [work_file("header.h")].into(),
            searches: Vec::new(),
        })
    }
}

#[test]
fn owns_the_request_and_recovers_after_a_worker_panics() -> HostResult<()> {
    use super::super::try_compile::{
        cache::test_support::recipe,
        plan::{SpeculativeRun, Templated},
    };
    use std::sync::mpsc;

    let host = PureHost::default();
    let root = work().join("spec");
    host.create_dir_all(&root)?;
    host.seed_file(&work_file("header.h"), b"header")?;
    host.seed_file(&work_file("compiler"), b"compiler")?;
    host.sleep(Duration::from_secs(3));
    host.env_set(b"LANG", Some(b"C"));
    let environment = host.env_all();
    let config = StoreConfig::new(work().join("cache"));
    let cache = ProbeCache::new(rcmake_store::StoreMode::ReadWrite);
    let context = WorkerContext {
        host: &host,
        store: &config,
        cache: &cache,
        scratch_root: &root,
        process_verifier: Some(&TestCompiler),
    };
    let mut good = recipe(&host, work())?;
    good.speculative_run = Some(SpeculativeRun {
        program: path::from_native_cmake(&work().join("compiler")),
        args: Vec::new(),
        artifact: None,
        timeout: Duration::from_secs(4),
    });
    let mut panicking = good.clone();
    let arg = Templated::literal(b"panic fixture")
        .ok_or_else(|| HostError::unsupported("Invalid test argument."))?;
    if let Some(run) = &mut panicking.speculative_run {
        run.args.push(arg);
    }
    let (started, jobs) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    host.set_command_handler(move |_, request, _| {
        assert_eq!(request.env, [(BString::from("LANG"), BString::from("C"))]);
        let [program] = request.pipeline.as_slice() else {
            return Err(HostError::unsupported("Missing test process."));
        };
        let _ = started.send(());
        if !released
            .lock()
            .is_ok_and(|rx| rx.recv_timeout(Duration::from_secs(2)).is_ok())
        {
            return Err(HostError::unsupported("Test process did not resume."));
        }
        assert!(program.args.is_empty(), "Panicking worker fixture.");
        Ok(rcmake_host::RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: path::from_native_cmake(&request.cwd.join("probe.c")).to_vec(),
            stderr: Vec::new(),
        })
    })?;

    ProbePool::scoped(&context, 4 * GIB, None, CancelToken::default(), |pool| {
        assert_eq!(pool.limit().effective, 2);
        let failure_key = compute_probe_key(&panicking);
        assert!(
            pool.queue()
                .submit(panicking.clone(), environment.clone(), None, 0)
        );
        jobs.recv_timeout(Duration::from_secs(2))
            .map_err(|e| HostError::unsupported(e.to_string()))?;
        assert!(!pool.queue().submit(panicking, environment.clone(), None, 0));
        release
            .send(())
            .map_err(|e| HostError::unsupported(e.to_string()))?;
        pool.queue().wait_for(failure_key);
        assert_eq!(pool.stats().failures, 1);

        assert!(!pool.queue().submit(good.clone(), Vec::new(), None, 0));
        assert!(pool.queue().submit(good.clone(), environment, None, 0));
        jobs.recv_timeout(Duration::from_secs(2))
            .map_err(|e| HostError::unsupported(e.to_string()))?;
        release
            .send(())
            .map_err(|e| HostError::unsupported(e.to_string()))?;
        pool.queue().wait_for(compute_probe_key(&good));
        assert_eq!(pool.stats().published, 1);
        assert_eq!(pool.queue().store_generation(), 1);
        assert_eq!(cache.stats(), Default::default());
        let hit = cache
            .lookup(&host, &config, &good)
            .ok_or_else(|| HostError::unsupported("Missing worker result."))?;
        assert_eq!(
            hit.output,
            path::from_native_cmake(&work().join("scratch/probe.c")).as_slice()
        );
        Ok(())
    })?;
    assert!(host.read_dir(&root)?.is_empty());
    Ok(())
}

#[test]
fn probe_publisher_waits_for_inflight_keys_and_drains_cleanly() -> HostResult<()> {
    use super::super::try_compile::{
        cache::{ObservedOutcome, test_support::recipe},
        journal::{JournalHost, JournalMode},
    };

    let host = Arc::new(PureHost::default());
    let scratch = work().join("scratch");
    host.create_dir_all(&scratch)?;
    let config = StoreConfig::new(work().join("cache"));
    let cache = Arc::new(ProbeCache::new(rcmake_store::StoreMode::ReadWrite));
    let store_generation = Arc::new(AtomicU64::new(0));
    let publisher = ProbePublisher::spawn(
        Arc::clone(&host) as Arc<dyn Host>,
        config.clone(),
        Arc::clone(&cache),
        CancelToken::default(),
        Arc::clone(&store_generation),
    )
    .ok_or_else(|| HostError::unsupported("Failed to spawn ProbePublisher."))?;
    let queue = publisher.queue();

    // Waiting for an unqueued key returns `false` immediately (no redundant store lookup).
    let absent_key = Digest::hash(b"not-queued");
    assert!(!queue.wait_for(absent_key));

    let probe_recipe = recipe(host.as_ref(), work())?;
    let outcome = ObservedOutcome {
        max_start_depth: u32::MAX,
        compiled: true,
        exit_code: 0,
        output: b"ok\n".to_vec(),
        artifact: None,
        diagnostics: Vec::new(),
    };
    let journal = JournalHost::new(host.as_ref(), &scratch, JournalMode::Observe, None)?.finish();
    let prepared = cache
        .prepare_publish(
            host.as_ref(),
            &config,
            probe_recipe.clone(),
            outcome,
            journal,
        )
        .map_err(|_| HostError::unsupported("Expected pure prepared publish."))?;
    let key = prepared.key;

    assert!(matches!(queue.enqueue(prepared), EnqueueResult::Queued));
    publisher.finish(true);
    assert_eq!(store_generation.load(Ordering::Acquire), 1);
    // After draining, the entry must be durably present in the store.
    assert!(
        cache
            .lookup(host.as_ref(), &config, &probe_recipe)
            .is_some(),
        "expected ProbePublisher::finish(true) to commit queued entry {key:?}"
    );
    Ok(())
}

#[test]
fn probe_publisher_preserves_fifo_order_under_backpressure_and_oversized_entries() -> HostResult<()>
{
    use std::sync::mpsc;

    use super::super::try_compile::{
        cache::{ObservedOutcome, test_support::recipe},
        journal::{JournalHost, JournalMode},
    };

    type CommitGate = (mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>);

    struct OrderTrackingHost {
        inner: PureHost,
        commits: Mutex<Vec<String>>,
        first_commit_gate: Mutex<Option<CommitGate>>,
    }

    impl OrderTrackingHost {
        fn record_entry_commit(&self, to: &Path) {
            let is_probe_entry = to
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "probe-v1");
            if !is_probe_entry {
                return;
            }
            if let Some((started, release)) = self
                .first_commit_gate
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
            {
                let _ = started.send(());
                if let Ok(rx) = release.lock() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            if let Some(stem) = to.file_stem().and_then(|n| n.to_str())
                && let Ok(mut log) = self.commits.lock()
            {
                log.push(stem.to_owned());
            }
        }
    }

    impl Host for OrderTrackingHost {
        fn metadata(&self, p: &Path, follow: Follow) -> HostResult<rcmake_host::Metadata> {
            self.inner.metadata(p, follow)
        }

        fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<rcmake_host::Metadata> {
            self.inner.metadata_fresh(p, follow)
        }

        fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
            self.record_entry_commit(to);
            self.inner.rename(from, to)
        }

        fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
            self.record_entry_commit(to);
            self.inner.rename_noreplace(from, to)
        }

        fn open_read_with_metadata(
            &self,
            p: &Path,
        ) -> HostResult<(
            Box<dyn rcmake_host::ReadSeek + '_>,
            Option<rcmake_host::Metadata>,
        )> {
            self.inner.open_read_with_metadata(p)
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
        rcmake_host::forward_host!(@ inner, open_read);
        rcmake_host::forward_host!(@ inner, scratch_file);
        rcmake_host::forward_host!(@ inner, scratch_file_in);
        rcmake_host::forward_host!(@method inner, write_from(path: &::std::path::Path, mode: rcmake_host::WriteMode, input: &mut dyn ::std::io::Read, len: u64) -> rcmake_host::HostResult<()>);
        rcmake_host::forward_host!(inner, env, process, services);
    }

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let host = Arc::new(OrderTrackingHost {
        inner: PureHost::default(),
        commits: Mutex::new(Vec::new()),
        first_commit_gate: Mutex::new(Some((started_tx, Arc::new(Mutex::new(release_rx))))),
    });
    let scratch = work().join("scratch");
    host.create_dir_all(&scratch)?;
    let config = StoreConfig::new(work().join("cache"));
    let cache = Arc::new(ProbeCache::new(rcmake_store::StoreMode::ReadWrite));
    let store_generation = Arc::new(AtomicU64::new(0));

    let make_job = |tag: &[u8], retained_bytes: usize| -> HostResult<PreparedPublish> {
        let mut r = recipe(host.as_ref(), work())?;
        r.target = BString::from(tag);
        let outcome = ObservedOutcome {
            max_start_depth: u32::MAX,
            compiled: true,
            exit_code: 0,
            output: tag.to_vec(),
            artifact: None,
            diagnostics: Vec::new(),
        };
        let journal =
            JournalHost::new(host.as_ref(), &scratch, JournalMode::Observe, None)?.finish();
        let mut prepared = cache
            .prepare_publish(host.as_ref(), &config, r, outcome, journal)
            .map_err(|_| HostError::unsupported("Expected pure prepared publish."))?;
        prepared.retained_bytes = retained_bytes;
        Ok(prepared)
    };

    let j1 = make_job(b"probe-1", 64)?;
    let j2 = make_job(b"probe-2", 64)?;
    let j3 = make_job(b"probe-3", 64)?;
    let j4_oversized = make_job(b"probe-4-big", 1024)?;
    let expected_order = vec![
        j1.key.to_hex(),
        j2.key.to_hex(),
        j3.key.to_hex(),
        j4_oversized.key.to_hex(),
    ];

    // Queue capacity = 1 pending slot, byte cap = 512 bytes.
    let publisher = ProbePublisher::spawn_with_limits(
        Arc::clone(&host) as Arc<dyn Host>,
        config.clone(),
        Arc::clone(&cache),
        CancelToken::default(),
        Arc::clone(&store_generation),
        1,
        512,
    )
    .ok_or_else(|| HostError::unsupported("Failed to spawn ProbePublisher."))?;
    let queue = publisher.queue();

    // Enqueue j1 and wait until the worker starts committing j1 (paused at first_commit_gate).
    assert!(matches!(queue.enqueue(j1), EnqueueResult::Queued));
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| HostError::unsupported("worker did not start j1"))?;

    // j2 fills the single pending slot (max_queue = 1).
    assert!(matches!(queue.enqueue(j2), EnqueueResult::Queued));

    // Enqueue j3 on a helper thread: it MUST block on backpressure instead of jumping ahead
    // via an immediate SyncFallback while j1 and j2 are still uncommitted.
    let q_j3 = queue.clone();
    let j3_thread = thread::spawn(move || q_j3.enqueue(j3));

    // Give j3 a moment to enter the backpressure wait, then release j1.
    thread::sleep(Duration::from_millis(20));
    assert!(
        host.commits.lock().is_ok_and(|commits| commits.is_empty()),
        "j3 must not jump ahead of j1/j2 via synchronous fallback while queue is full"
    );
    let _ = release_tx.send(());

    let j3_res = j3_thread
        .join()
        .map_err(|_| HostError::unsupported("j3 thread panicked"))?;
    assert!(matches!(j3_res, EnqueueResult::Queued));

    // Oversized j4 (> 512 byte cap) MUST wait until j1..=j3 are completely drained before
    // falling back synchronously.
    match queue.enqueue(j4_oversized) {
        EnqueueResult::SyncFallback(prepared) => {
            assert_eq!(
                host.commits.lock().map(|c| c.len()).unwrap_or(0),
                3,
                "oversized entry must wait for prior queued entries to drain before sync fallback"
            );
            let status = cache.commit_prepared_publish(host.as_ref(), &config, *prepared, || false);
            assert!(status.available());
        }
        _ => {
            return Err(HostError::unsupported(
                "Expected SyncFallback for oversized entry after drain.",
            ));
        }
    }

    publisher.finish(true);
    let commits = host
        .commits
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?
        .clone();
    assert_eq!(
        commits, expected_order,
        "publisher must preserve strict foreground FIFO crash order"
    );
    assert_eq!(store_generation.load(Ordering::Acquire), 3);
    Ok(())
}

#[test]
fn publisher_commits_a_queued_prelude_in_the_environment_it_observed() -> HostResult<()> {
    let host = Arc::new(PureHost::default());
    let scratch = work().join("scratch");
    host.create_dir_all(&scratch)?;
    host.env_set(b"PRELUDE_SETTING", Some(b"one"));
    host.sleep(Duration::from_secs(3));
    let config = StoreConfig::new(work().join("cache"));
    let cache = Arc::new(ProbeCache::new(rcmake_store::StoreMode::ReadWrite));
    let prelude = |tag: &[u8], retained_bytes: usize| -> HostResult<PreparedPrelude> {
        let journal = JournalHost::new(host.as_ref(), &scratch, JournalMode::Observe, None)?;
        let _ = journal.env_get(b"PRELUDE_SETTING");
        let (trace, checks) = journal
            .finish()
            .into_pure_inputs()
            .ok_or_else(|| HostError::unsupported("Expected a pure prelude journal."))?;
        Ok(PreparedPrelude::for_test(
            Digest::hash(tag),
            trace,
            checks,
            host.env_all(),
            retained_bytes,
        ))
    };
    let entry_exists = |key: Digest| {
        let hex = key.to_hex();
        let shard: String = hex.chars().take(2).collect();
        let file = config
            .root
            .join("entries/prelude-v1")
            .join(shard)
            .join(format!("{hex}.entry"));
        host.metadata(&file, Follow::No).is_ok()
    };

    let queued = prelude(b"prelude-queued", 64)?;
    let queued_key = queued.key();
    let publisher = ProbePublisher::spawn_with_limits(
        Arc::clone(&host) as Arc<dyn Host>,
        config.clone(),
        Arc::clone(&cache),
        CancelToken::default(),
        Arc::new(AtomicU64::new(0)),
        4,
        1 << 20,
    )
    .ok_or_else(|| HostError::unsupported("Failed to spawn ProbePublisher."))?;
    // The interpreter changes the environment before the background commit runs.
    host.env_set(b"PRELUDE_SETTING", Some(b"two"));
    assert!(publisher.queue().enqueue_prelude(queued).is_ok());
    publisher.finish(true);
    assert!(entry_exists(queued_key));

    // An entry larger than the byte limit comes back for a synchronous commit.
    host.env_set(b"PRELUDE_SETTING", Some(b"one"));
    let oversized = prelude(b"prelude-oversized", 64)?;
    let oversized_key = oversized.key();
    let small = ProbePublisher::spawn_with_limits(
        Arc::clone(&host) as Arc<dyn Host>,
        config.clone(),
        Arc::clone(&cache),
        CancelToken::default(),
        Arc::new(AtomicU64::new(0)),
        4,
        8,
    )
    .ok_or_else(|| HostError::unsupported("Failed to spawn ProbePublisher."))?;
    let Err(returned) = small.queue().enqueue_prelude(oversized) else {
        return Err(HostError::unsupported("Expected a synchronous fallback."));
    };
    small.finish(true);
    assert!(!entry_exists(oversized_key));
    returned.commit(host.as_ref(), &config, &cache, || false);
    assert!(entry_exists(oversized_key));

    // A cancelled publisher writes nothing, also for an entry that passes its checks.
    let cancelled = prelude(b"prelude-cancelled", 64)?;
    let cancelled_key = cancelled.key();
    cancelled.commit(host.as_ref(), &config, &cache, || true);
    assert!(!entry_exists(cancelled_key));
    Ok(())
}

#[test]
fn a_new_prelude_replaces_a_pending_prelude_with_the_same_key() -> HostResult<()> {
    use super::super::try_compile::journal::{JournalHost, JournalMode};

    let host = PureHost::default();
    let scratch = work().join("scratch");
    host.create_dir_all(&scratch)?;
    let key = Digest::hash(b"prelude");
    let prelude = |retained_bytes: usize| -> HostResult<PreparedPrelude> {
        let (trace, checks) = JournalHost::new(&host, &scratch, JournalMode::Observe, None)?
            .finish()
            .into_pure_inputs()
            .ok_or_else(|| HostError::unsupported("Expected a pure prelude journal."))?;
        Ok(PreparedPrelude::for_test(
            key,
            trace,
            checks,
            Vec::new(),
            retained_bytes,
        ))
    };
    // A queue without a worker keeps every admitted job pending.
    let queue = PublishQueue {
        shared: Arc::new(PublishShared {
            state: Mutex::default(),
            changed: Condvar::new(),
            cancel: CancelToken::default(),
            abort: AtomicBool::new(false),
            max_queue: 4,
            max_bytes: 1 << 20,
            store_generation: Arc::new(AtomicU64::new(0)),
        }),
    };
    let pending = |queue: &PublishQueue| {
        let state = queue.shared.state();
        let sizes: Vec<usize> = state
            .pending
            .iter()
            .map(PublishJob::retained_bytes)
            .collect();
        (sizes, state.bytes)
    };

    assert!(queue.enqueue_prelude(prelude(64)?).is_ok());
    assert!(queue.enqueue_prelude(prelude(96)?).is_ok());
    assert_eq!(pending(&queue), (vec![96], 96));

    {
        let mut state = queue.shared.state();
        state.pending.clear();
        state.bytes = 0;
        state.active = Some(key);
    }
    assert!(queue.enqueue_prelude(prelude(32)?).is_ok());
    assert_eq!(pending(&queue), (vec![32], 32));
    Ok(())
}

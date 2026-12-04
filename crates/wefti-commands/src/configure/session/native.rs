use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use wefti_base::BString;
use wefti_eval::journal::{ConfigureSnapshot, NOOP_FILE, NoopCheck, ReplayHost, ReplayReceipts};
use wefti_eval::{
    FetchLockMode, HermeticMode, Interp, LedgerLevel, ProbeCacheMode, RunOutcome, Services,
};
use wefti_host::{FileKind, Follow, Host, MemoHost, ReadRange, WriteMode};
use wefti_json::{Value, write_compact};

use crate::fetch_observe::FetchRuntime;

use super::super::try_compile::active::ProbeRuntime;
use super::super::try_compile::active::wrapper::WrapperSpeculator;

pub(super) struct NativeSession {
    base: Arc<dyn Host>,
    evaluated: Arc<dyn Host>,
    memo: Option<Arc<MemoHost<dyn Host>>>,
    services: Services,
    fetch: Option<FetchRuntime>,
    probe: Option<Arc<ProbeRuntime>>,
    platform_queries: OnceLock<Arc<super::super::platform_queries::PlatformQueries>>,
    build: PathBuf,
    snapshot: PathBuf,
    /// The configure manifest to publish at `snapshot`.
    pending: Mutex<Pending>,
    /// The setup key sidecar of a measured configure, published with `pending`.
    setup_keys: Option<Vec<u8>>,
    /// The no-op record to publish at [`NOOP_FILE`].
    noop_pending: Mutex<Pending>,
    /// Whether this session checks and records the no-op record (R0).
    noop: bool,
    /// The no-op check result and the record result of a measured configure
    /// (`WEFTI_MEASURE_REPLAY=1`).
    noop_report: Option<BString>,
    report: Option<BString>,
    prelude_report: Option<BString>,
    measure: bool,
    measure_prelude: bool,
}

/// Journal bytes that wait for the end of the session.
///
/// After the evaluation, [`NativeSession::release_speculative_jobs`] writes the
/// bytes to a staged file next to the target and drops them from memory, so that
/// the generation runs without them. [`NativeSession::finish`] renames the staged
/// file to the target, or removes it.
#[derive(Default)]
enum Pending {
    /// No bytes.
    #[default]
    None,
    /// The bytes, still in memory.
    Memory(Vec<u8>),
    /// The bytes, in a staged file below the build directory.
    Staged(PathBuf),
}

/// Return `true` if the environment variable `name` is exactly `value`.
fn env_is(host: &dyn Host, name: &[u8], value: &[u8]) -> bool {
    host.env_get(name).is_some_and(|current| current == value)
}

/// Return `true` if `WEFTI_NO_PLATFORM_QUERIES` is exactly `1` in the host environment.
pub(super) fn platform_queries_disabled(host: &dyn Host) -> bool {
    host.env_get(b"WEFTI_NO_PLATFORM_QUERIES")
        .is_some_and(|value| value == "1")
}

impl NativeSession {
    pub(super) fn new(
        base: Arc<dyn Host>,
        evaluated: Arc<dyn Host>,
        source: &Path,
        build: &Path,
        services: &Services,
    ) -> Option<Self> {
        let speed = &services.speed;
        let measure = base
            .env_get(b"WEFTI_MEASURE_REPLAY")
            .is_some_and(|value| value == "1");
        let measure_prelude = base
            .env_get(b"WEFTI_MEASURE_PRELUDE")
            .is_some_and(|value| value == "1");
        let enabled = speed.incremental
            || speed.probe_cache != ProbeCacheMode::Off
            || speed.probe_jobs.is_some_and(|jobs| jobs.get() > 1)
            || speed.fetch_prefetch
            || speed.fetch_lock != FetchLockMode::Off
            || measure
            || measure_prelude
            || base
                .env_get(b"WEFTI_FETCH_OFFLINE")
                .is_some_and(|value| value == "1");
        if !enabled {
            return None;
        }
        let can_accelerate = speed.hermetic == HermeticMode::Off;
        let memo = (can_accelerate && speed.probe_cache != ProbeCacheMode::Verify)
            .then(|| Arc::new(MemoHost::from_shared(Arc::clone(&base))));
        let fetch = FetchRuntime::new(Arc::clone(&base), source, services);
        let probe = can_accelerate
            .then(|| {
                ProbeRuntime::new(Arc::clone(&base), source, build, services, memo.clone())
                    .map(Arc::new)
            })
            .flatten();
        let snapshot = build
            .join("CMakeFiles/wefti")
            .join(ConfigureSnapshot::<()>::FILE_NAME);
        // Each incremental configure records the no-op record (R0). The caller checks
        // the record before the configure and skips the configure on a hit. The
        // oracle mode and `WEFTI_NOOP=0` turn the record off.
        let noop = !env_is(base.as_ref(), b"WEFTI_NOOP", b"0")
            && !env_is(base.as_ref(), b"WEFTI_ORACLE_MODE", b"1")
            && !env_is(base.as_ref(), b"WEFTI_NO_INCREMENTAL", b"1")
            && !env_is(base.as_ref(), b"WEFTI_REPLAY", b"0");
        let session = Self {
            base,
            evaluated,
            memo,
            services: services.clone(),
            fetch,
            probe,
            platform_queries: OnceLock::new(),
            build: build.to_owned(),
            snapshot,
            pending: Mutex::new(Pending::None),
            setup_keys: None,
            noop_pending: Mutex::new(Pending::None),
            noop,
            noop_report: None,
            report: None,
            prelude_report: None,
            measure,
            measure_prelude,
        };
        if session.prefetch_queries() {
            session.queries().prefetch_sdk(&session.evaluated);
        }
        Some(session)
    }

    fn platform_queries_enabled(&self) -> bool {
        cfg!(target_os = "macos")
            && !env_is(self.base.as_ref(), b"WEFTI_ORACLE_MODE", b"1")
            && !platform_queries_disabled(self.base.as_ref())
    }

    fn prefetch_queries(&self) -> bool {
        self.platform_queries_enabled()
            && self.probe.is_some()
            && self.services.speed.probe_cache == ProbeCacheMode::ReadWrite
            && self
                .services
                .speed
                .probe_jobs
                .is_none_or(|jobs| jobs.get() > 1)
    }

    fn queries(&self) -> &Arc<super::super::platform_queries::PlatformQueries> {
        self.platform_queries.get_or_init(|| {
            let memo = self
                .probe
                .as_ref()
                .map(|probe| Arc::clone(probe.trace_memo()));
            let mut queries = super::super::platform_queries::PlatformQueries::with_memo(memo);
            if matches!(
                self.services.speed.probe_cache,
                ProbeCacheMode::ReadOnly | ProbeCacheMode::ReadWrite
            ) {
                queries = queries.with_replay(
                    self.base.as_ref(),
                    &self.build,
                    &self.snapshot.with_file_name("platform-queries.v1.json"),
                );
            }
            Arc::new(queries)
        })
    }

    pub(super) fn host(&self) -> Arc<dyn Host> {
        self.memo.as_ref().map_or_else(
            || Arc::clone(&self.evaluated),
            |memo| Arc::clone(memo) as Arc<dyn Host>,
        )
    }

    pub(super) fn attach(&self, interp: &mut Interp) {
        let replay = self.replay_enabled(interp);
        // The opt-out is checked on the base host before any query state, prefetch
        // thread, or receipt exists.
        if (self.memo.is_some() || self.probe.is_some() || replay)
            && self.platform_queries_enabled()
        {
            let queries = self.queries();
            if self.prefetch_queries() {
                let warm_replay = replay
                    && self
                        .base
                        .metadata(&self.snapshot, Follow::No)
                        .is_ok_and(|metadata| {
                            metadata.kind == FileKind::File
                                && metadata.len <= ConfigureSnapshot::<()>::frame_limit() as u64
                        });
                // Run below MemoHost so the queries do not block its file lookups.
                queries.prefetch(&self.evaluated, warm_replay);
            }
            interp.add_session_data(Arc::clone(queries));
            if replay {
                interp.add_session_data(Arc::new(ReplayReceipts::default()));
            }
        }
        if let Some(fetch) = &self.fetch {
            fetch.install(interp);
        }
    }

    pub(super) fn run(
        &mut self,
        interp: &mut Interp,
        source: &Path,
        build: &Path,
        preloads: &[PathBuf],
    ) -> RunOutcome {
        if self.measure {
            interp.track_executed_listfiles();
            interp.set_replay_measure(true);
        }
        if let Some(memo) = &self.memo {
            memo.clear();
        }
        if let Some(probe) = &self.probe {
            interp.add_session_data(Arc::clone(probe));
            interp.add_session_data(Arc::new(probe.shared_executable_digest()));
            // Predict the probes after each call that ran a probe. The hook checks
            // the speculation gates at each call return.
            interp.set_probe_call_return_hook(Some(Arc::new(WrapperSpeculator::new(probe))));
        }
        let outcome = self.evaluate(interp, source, build, preloads);
        if let Some(probe) = &self.probe {
            let ok = outcome.exit_code == 0
                && interp.stop_reason().is_none()
                && interp.requested_exit_code().is_none();
            probe.end_configure(ok);
        }
        if self.measure && outcome.exit_code == 0 {
            self.report = Some(replay_report(interp));
        }
        if self.measure_prelude && outcome.exit_code == 0 {
            let stats = interp
                .cx()
                .session_data::<Arc<super::super::try_compile::prelude::PreludeCache>>()
                .map_or_else(
                    super::super::try_compile::prelude::empty_stats_json,
                    |cache| cache.render_stats(),
                );
            self.prelude_report = Some(stats);
        }
        outcome
    }

    /// Drop the queued speculative probe jobs: no later evaluation consumes them.
    /// Also move the pending journal bytes from memory to staged files, so that the
    /// generation runs with a smaller peak memory.
    pub(super) fn release_speculative_jobs(&self) {
        if let Some(probe) = &self.probe {
            probe.drop_speculative_pending();
        }
        self.spill(&self.pending, &self.snapshot);
        self.spill(&self.noop_pending, &self.build.join(NOOP_FILE));
    }

    /// Write in-memory journal bytes to a staged file next to `file`.
    fn spill(&self, pending: &Mutex<Pending>, file: &Path) {
        let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Pending::Memory(bytes) = &*pending
            && let Some(staged) = stage(self.base.as_ref(), &self.build, file, bytes)
        {
            *pending = Pending::Staged(staged);
        }
    }

    /// Publish journal bytes at `file`. Return `true` when `file` holds them.
    fn commit(&self, pending: &Mutex<Pending>, file: &Path) -> Option<bool> {
        let taken = std::mem::take(&mut *pending.lock().unwrap_or_else(PoisonError::into_inner));
        match taken {
            Pending::None => None,
            Pending::Memory(bytes) => Some(publish(self.base.as_ref(), &self.build, file, &bytes)),
            Pending::Staged(staged) => Some(commit_staged(
                self.base.as_ref(),
                &self.build,
                &staged,
                file,
            )),
        }
    }

    /// Remove the staged file of `pending`, if it has one.
    fn discard(&self, pending: &Mutex<Pending>) {
        let taken = std::mem::take(&mut *pending.lock().unwrap_or_else(PoisonError::into_inner));
        if let Pending::Staged(staged) = taken {
            let _ = self.base.remove_file(&staged);
        }
    }

    fn evaluate(
        &mut self,
        interp: &mut Interp,
        source: &Path,
        build: &Path,
        preloads: &[PathBuf],
    ) -> RunOutcome {
        if self.replay_enabled(interp) {
            interp.add_session_data(ReplayHost(Arc::clone(&self.base)));
            // The measurement reports the check of the previous record. The caller
            // already skipped the configure on a hit, so this check gives a miss
            // reason in the normal case.
            let check = (self.noop && self.measure).then(|| self.check_noop(interp, source, build));
            interp.set_noop_record(self.noop);
            let cached = self.read_snapshot();
            let (outcome, pending) =
                interp.configure_incremental(source, build, preloads, cached.as_deref());
            self.set_pending(&self.pending, pending);
            self.setup_keys = interp.take_replay_setup_keys();
            let record = interp.take_noop_record();
            if let Some(check) = check {
                let skipped = interp.noop_record_skipped();
                self.noop_report = Some(noop_report(check, record.is_some(), skipped));
            }
            self.set_pending(&self.noop_pending, record);
            outcome
        } else {
            self.set_pending(&self.pending, None);
            self.set_pending(&self.noop_pending, None);
            self.setup_keys = None;
            interp.run_configure(source, build, preloads)
        }
    }

    fn set_pending(&self, pending: &Mutex<Pending>, bytes: Option<Vec<u8>>) {
        self.discard(pending);
        *pending.lock().unwrap_or_else(PoisonError::into_inner) =
            bytes.map_or(Pending::None, Pending::Memory);
    }

    /// Check the no-op record of the previous configure for the measurement. The
    /// check changes nothing: the configure runs after it in all cases.
    fn check_noop(&self, interp: &Interp, source: &Path, build: &Path) -> &'static str {
        let file = self.build.join(NOOP_FILE);
        let Ok(metadata) = self.base.metadata(&file, Follow::No) else {
            return "none";
        };
        if metadata.kind != FileKind::File {
            return "none";
        }
        let Ok(bytes) = self.base.read(
            &file,
            ReadRange::All {
                limit: MAX_NOOP_BYTES,
            },
        ) else {
            return "unreadable";
        };
        match interp.check_noop_configure_stamps(source, build, &bytes) {
            NoopCheck::Hit(_) => "hit",
            NoopCheck::Miss(reason) => reason,
        }
    }

    fn replay_enabled(&self, interp: &Interp) -> bool {
        self.services.speed.incremental
            && self.services.speed.hermetic == HermeticMode::Off
            && self.services.speed.probe_cache != ProbeCacheMode::Verify
            && !self.services.collect_annotations
            && matches!(self.services.provenance, LedgerLevel::Off)
            && self.services.step_budget.is_none()
            && !interp.has_command_observers()
    }

    fn read_snapshot(&self) -> Option<Vec<u8>> {
        let metadata = self.base.metadata(&self.snapshot, Follow::No).ok()?;
        if metadata.kind != FileKind::File {
            return None;
        }
        self.base
            .read(
                &self.snapshot,
                ReadRange::All {
                    limit: ConfigureSnapshot::<()>::frame_limit() as u64,
                },
            )
            .ok()
    }

    pub(super) fn finish(mut self, complete: bool) -> Result<(), wefti_fetch::FetchError> {
        let complete = complete
            && self
                .services
                .cancel
                .as_ref()
                .is_none_or(|token| !token.is_cancelled());
        let fetch_result = match self.fetch.take() {
            Some(fetch) => fetch.finish(complete),
            None => Ok(()),
        };
        let complete = complete && fetch_result.is_ok();
        if let Some(probe) = self.probe.take() {
            probe.finish_pool(complete);
        }
        fetch_result?;
        if !complete {
            self.discard(&self.pending);
            self.discard(&self.noop_pending);
        }
        if complete && self.commit(&self.pending, &self.snapshot) == Some(true) {
            // The sidecar names the keys of the checkpoints of the published manifest.
            // An old sidecar would name the keys of another manifest.
            let sidecar = self.snapshot.with_file_name(SETUP_KEYS_FILE);
            let published = self
                .setup_keys
                .take()
                .is_some_and(|keys| publish(self.base.as_ref(), &self.build, &sidecar, &keys));
            if !published {
                remove_published(self.base.as_ref(), &self.build, &sidecar);
            }
        }
        if complete && self.noop {
            let file = self.build.join(NOOP_FILE);
            // A configure without a new record removes the old one: its key would
            // not match the cache that this configure saves.
            if self.commit(&self.noop_pending, &file) != Some(true) {
                remove_published(self.base.as_ref(), &self.build, &file);
            }
        }
        if complete && let Some(report) = self.noop_report.take() {
            publish(
                self.base.as_ref(),
                &self.build,
                &self.snapshot.with_file_name("noop-result.v1.json"),
                &report,
            );
        }
        if complete
            && let Some(queries) = self.platform_queries.get()
            && let Some(bytes) = queries.render_persisted()
        {
            publish(
                self.base.as_ref(),
                &self.build,
                &self.snapshot.with_file_name("platform-queries.v1.json"),
                &bytes,
            );
        }
        if complete && let Some(report) = self.report.take() {
            publish(
                self.base.as_ref(),
                &self.build,
                &self.snapshot.with_file_name("replay-result.v1.json"),
                &report,
            );
        }
        if complete && let Some(stats) = self.prelude_report.take() {
            publish(
                self.base.as_ref(),
                &self.build,
                &self.snapshot.with_file_name("prelude-stats.v1.json"),
                &stats,
            );
        }
        Ok(())
    }
}

impl Drop for NativeSession {
    fn drop(&mut self) {
        if let Some(probe) = &self.probe {
            probe.finish_pool(false);
        }
        self.discard(&self.pending);
        self.discard(&self.noop_pending);
    }
}

/// Largest no-op record that a session reads.
const MAX_NOOP_BYTES: u64 = 64 << 20;

/// The R0 measurement report: the check of the previous record, and whether this
/// configure wrote a new one.
fn noop_report(check: &str, recorded: bool, skipped: Option<&str>) -> BString {
    let record = if recorded {
        Value::String("written".into())
    } else {
        Value::String(skipped.unwrap_or("none").into())
    };
    write_compact(&Value::Object(BTreeMap::from([
        ("version".into(), Value::UInt(1)),
        ("check".into(), Value::String(check.into())),
        ("record".into(), record),
    ])))
}

fn replay_report(interp: &Interp) -> BString {
    let replayed = interp.replayed_listfiles();
    let replayed: BTreeSet<_> = replayed
        .iter()
        .map(|path| wefti_host::path::from_native_cmake(path))
        .collect();
    let executed: BTreeSet<_> = interp
        .executed_listfiles()
        .map(wefti_host::path::from_native_cmake)
        .collect();
    let setup: BTreeSet<_> = interp
        .replay_setup_sources()
        .iter()
        .map(|path| wefti_host::path::from_native_cmake(path))
        .collect();
    let paths = |set: BTreeSet<BString>| Value::Array(set.into_iter().map(Value::String).collect());
    let miss = interp
        .replay_setup_miss()
        .map_or(Value::Null, |reason| Value::String(reason.into()));
    let miss_key = interp
        .replay_setup_miss_key()
        .map_or(Value::Null, |key| Value::String(key.into()));
    write_compact(&Value::Object(BTreeMap::from([
        ("version".into(), Value::UInt(1)),
        ("executed".into(), paths(executed)),
        ("replayed".into(), paths(replayed)),
        ("setup_miss".into(), miss),
        ("setup_miss_key".into(), miss_key),
        ("setup_sources".into(), paths(setup)),
    ])))
}

/// File name of the setup key sidecar of a measured configure, next to the replay
/// manifest.
const SETUP_KEYS_FILE: &str = "setup-keys.v1.bin";

/// Write `bytes` to `file` below `build_root` through a new staged file and a rename.
/// Return `true` when `file` holds `bytes`.
fn publish(host: &dyn Host, build_root: &Path, file: &Path, bytes: &[u8]) -> bool {
    stage(host, build_root, file, bytes)
        .is_some_and(|staged| commit_staged(host, build_root, &staged, file))
}

/// Write `bytes` to a new private staged file in the directory of `file` below
/// `build_root`. Return the staged file.
fn stage(host: &dyn Host, build_root: &Path, file: &Path, bytes: &[u8]) -> Option<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let target = super::super::platform_queries::verified_cache_path(host, build_root, file, true)?;
    let dir = target.parent()?;
    let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
    let staged = dir.join(format!(".configure-{}-{suffix:x}", host.system().pid));
    if host.write(&staged, bytes, WriteMode::CreateNew).is_err() {
        return None;
    }
    if host.set_permissions(&staged, 0o600).is_err() {
        let _ = host.remove_file(&staged);
        return None;
    }
    Some(staged)
}

/// Rename a file of [`stage`] to `file` below `build_root`. Remove the staged file
/// when the rename fails. Return `true` when `file` holds the bytes.
fn commit_staged(host: &dyn Host, build_root: &Path, staged: &Path, file: &Path) -> bool {
    let target = super::super::platform_queries::verified_cache_path(host, build_root, file, true);
    let renamed = target
        .filter(|target| target.parent() == staged.parent())
        .is_some_and(|target| host.rename(staged, &target).is_ok());
    if !renamed {
        let _ = host.remove_file(staged);
    }
    renamed
}

/// Remove `file` below `build_root`. A symbolic link is removed, not its target.
fn remove_published(host: &dyn Host, build_root: &Path, file: &Path) {
    if let Some(target) =
        super::super::platform_queries::verified_cache_path(host, build_root, file, false)
    {
        let _ = host.remove_file(&target);
    }
}

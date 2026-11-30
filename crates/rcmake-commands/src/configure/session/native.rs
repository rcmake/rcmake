use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use rcmake_base::BString;
use rcmake_eval::journal::{ConfigureSnapshot, ReplayHost, ReplayReceipts};
use rcmake_eval::{
    FetchLockMode, HermeticMode, Interp, LedgerLevel, ProbeCacheMode, RunOutcome, Services,
};
use rcmake_host::{FileKind, Follow, Host, MemoHost, ReadRange, WriteMode};
use rcmake_json::{Value, write_compact};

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
    pending: Option<Vec<u8>>,
    /// The setup key sidecar of a measured configure, published with `pending`.
    setup_keys: Option<Vec<u8>>,
    report: Option<BString>,
    prelude_report: Option<BString>,
    measure: bool,
    measure_prelude: bool,
}

/// Return `true` if `RCMAKE_NO_PLATFORM_QUERIES` is exactly `1` in the host environment.
pub(super) fn platform_queries_disabled(host: &dyn Host) -> bool {
    host.env_get(b"RCMAKE_NO_PLATFORM_QUERIES")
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
            .env_get(b"RCMAKE_MEASURE_REPLAY")
            .is_some_and(|value| value == "1");
        let measure_prelude = base
            .env_get(b"RCMAKE_MEASURE_PRELUDE")
            .is_some_and(|value| value == "1");
        let enabled = speed.incremental
            || speed.probe_cache != ProbeCacheMode::Off
            || speed.probe_jobs.is_some_and(|jobs| jobs.get() > 1)
            || speed.fetch_prefetch
            || speed.fetch_lock != FetchLockMode::Off
            || measure
            || measure_prelude
            || base
                .env_get(b"RCMAKE_FETCH_OFFLINE")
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
            .join("CMakeFiles/rcmake")
            .join(ConfigureSnapshot::<()>::FILE_NAME);
        Some(Self {
            base,
            evaluated,
            memo,
            services: services.clone(),
            fetch,
            probe,
            platform_queries: OnceLock::new(),
            build: build.to_owned(),
            snapshot,
            pending: None,
            setup_keys: None,
            report: None,
            prelude_report: None,
            measure,
            measure_prelude,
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
            && cfg!(target_os = "macos")
            && !platform_queries_disabled(self.base.as_ref())
        {
            let queries = self.platform_queries.get_or_init(|| {
                let memo = self
                    .probe
                    .as_ref()
                    .map(|probe| Arc::clone(probe.trace_memo()));
                let queries = Arc::new(super::super::platform_queries::PlatformQueries::with_memo(
                    memo,
                ));
                let warm_replay = replay
                    && self
                        .base
                        .metadata(&self.snapshot, Follow::No)
                        .is_ok_and(|metadata| {
                            metadata.kind == FileKind::File
                                && metadata.len <= ConfigureSnapshot::<()>::frame_limit() as u64
                        });
                // Run the fixed, read-only queries below the memo. A process that runs
                // through `MemoHost` holds a global change, which stops memo lookups for
                // the whole startup. With a memo, `evaluated` is the memo's base host;
                // without one, it is the host that `host()` gives (with any audit layer).
                queries.prefetch(&self.evaluated, warm_replay);
                queries
            });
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
    pub(super) fn release_speculative_jobs(&self) {
        if let Some(probe) = &self.probe {
            probe.drop_speculative_pending();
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
            let cached = self.read_snapshot();
            let (outcome, pending) =
                interp.configure_incremental(source, build, preloads, cached.as_deref());
            self.pending = pending;
            self.setup_keys = interp.take_replay_setup_keys();
            outcome
        } else {
            self.pending = None;
            self.setup_keys = None;
            interp.run_configure(source, build, preloads)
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

    pub(super) fn finish(mut self, complete: bool) -> Result<(), rcmake_fetch::FetchError> {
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
        if complete
            && let Some(bytes) = self.pending.take()
            && publish(self.base.as_ref(), &self.build, &self.snapshot, &bytes)
        {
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
    }
}

fn replay_report(interp: &Interp) -> BString {
    let replayed = interp.replayed_listfiles();
    let replayed: BTreeSet<_> = replayed
        .iter()
        .map(|path| rcmake_host::path::from_native_cmake(path))
        .collect();
    let executed: BTreeSet<_> = interp
        .executed_listfiles()
        .map(rcmake_host::path::from_native_cmake)
        .collect();
    let setup: BTreeSet<_> = interp
        .replay_setup_sources()
        .iter()
        .map(|path| rcmake_host::path::from_native_cmake(path))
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
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(target) =
        super::super::platform_queries::verified_cache_path(host, build_root, file, true)
    else {
        return false;
    };
    let Some(dir) = target.parent() else {
        return false;
    };
    let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
    let staged = dir.join(format!(".configure-{}-{suffix:x}", host.system().pid));
    if host.write(&staged, bytes, WriteMode::CreateNew).is_err() {
        return false;
    }
    if host.set_permissions(&staged, 0o600).is_err() || host.rename(&staged, &target).is_err() {
        let _ = host.remove_file(&staged);
        return false;
    }
    true
}

/// Remove `file` below `build_root`. A symbolic link is removed, not its target.
fn remove_published(host: &dyn Host, build_root: &Path, file: &Path) {
    if let Some(target) =
        super::super::platform_queries::verified_cache_path(host, build_root, file, false)
    {
        let _ = host.remove_file(&target);
    }
}

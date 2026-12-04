use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};

use wefti_base::BString;
use wefti_build::BuildOutcome;
use wefti_diag::{Effect, MessageKind};
use wefti_eval::{Cx, LedgerLevel, ProbeCacheMode, Services};
use wefti_host::{FileKind, Follow, Host, ReadRange, path};
use wefti_store::{Digest, Domain, KeyHasher, StoreConfig, StoreMode, TraceMemo};

use crate::configure::build_tool_facts::BuildToolFacts;
use crate::configure::probe_pool::{EnqueueResult, ProbePublisher, PublishQueue, TakeResult};

use super::args::{Options, Signature, Source};
use super::cache::{Artifact, ObservedOutcome, PreparedPublish, ProbeCache, VerifyContext};
use super::journal::{CompileIntervals, Journal, JournalHost};
use super::plan::{
    Admission, BypassReason, PathBindings, ProbeEligibility, ProbeRecipe, ReuseScope, Templated,
    WeftiBuildId, compute_probe_key, process_environment_fingerprint,
};
use super::seed::TryCompileSeed;
use super::template::TemplateCapture;
use super::{ProbeDirs, ProbeResult};

mod compiler;
mod remote;
pub(super) use remote::RemoteProbe;
mod speculate;
pub(in crate::configure) mod wrapper;

/// File in the probe cache directory that keeps the digests of immutable
/// toolchain files for later processes.
const FILE_DIGESTS: &str = "file-digests-v1.bin";

/// Single-flight session cache for the handle-bound SHA-256 of the running `wefti` binary.
#[derive(Default)]
struct ExecutableDigest {
    once: OnceLock<Option<Digest>>,
    /// Path and metadata of the file that the background hash read, when the host
    /// bound that metadata to the open handle that the hash read.
    hashed: OnceLock<(PathBuf, wefti_host::Metadata)>,
    inflight: Mutex<bool>,
    ready: Condvar,
    foreground_waiters: AtomicUsize,
}

impl wefti_eval::journal::ExecutableDigestSource for ExecutableDigest {
    fn executable_digest(&self, path: &Path) -> Option<([u8; 32], wefti_host::Metadata)> {
        let digest = (*self.once.get()?)?;
        let (hashed, metadata) = self.hashed.get()?;
        (hashed == path).then(|| (*digest.as_bytes(), metadata.clone()))
    }
}

struct ExeInflightGuard<'a>(&'a ExecutableDigest);

impl Drop for ExeInflightGuard<'_> {
    fn drop(&mut self) {
        *self
            .0
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.0.ready.notify_all();
    }
}

struct ExeWaiterGuard<'a>(&'a ExecutableDigest);

impl Drop for ExeWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.foreground_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ExecutableDigest {
    fn prefetch(&self, host: &dyn Host, cancel: &AtomicBool) {
        if self.once.get().is_some() || cancel.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut active = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            if *active || self.once.get().is_some() {
                return;
            }
            *active = true;
        }
        let _guard = ExeInflightGuard(self);
        let Ok(exe) = host.current_exe() else {
            return;
        };
        let should_cancel = || {
            cancel.load(Ordering::Relaxed) && self.foreground_waiters.load(Ordering::Acquire) == 0
        };
        if let Ok((digest, opened)) =
            wefti_store::bound_file_digest_cancellable(host, &exe, &should_cancel)
            && !should_cancel()
        {
            if let Some(opened) = opened {
                let _ = self.hashed.set((exe, opened));
            }
            let _ = self.once.set(Some(digest));
        }
    }

    fn get_or_init(&self, host: &dyn Host, memo: &TraceMemo) -> Option<Digest> {
        if let Some(&digest) = self.once.get() {
            return digest;
        }
        let guard = {
            let mut active = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(&digest) = self.once.get() {
                    return digest;
                }
                if *active {
                    self.foreground_waiters.fetch_add(1, Ordering::AcqRel);
                    let _waiter = ExeWaiterGuard(self);
                    while *active {
                        active = self
                            .ready
                            .wait(active)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    continue;
                }
                *active = true;
                break ExeInflightGuard(self);
            }
        };
        let digest = host
            .current_exe()
            .ok()
            .and_then(|exe| memo.file_digest(host, &exe).ok());
        let value = *self.once.get_or_init(|| digest);
        drop(guard);
        value
    }
}

/// Probe admission counters that `WEFTI_PROBE_STATS=1` reports.
#[derive(Default)]
struct AdmissionStats {
    /// Calls that reached probe cache admission.
    calls: AtomicU64,
    /// Calls with a complete cache recipe.
    admitted: AtomicU64,
    /// Admitted calls that reused a stored or speculative result.
    hits: AtomicU64,
    /// Calls that bypassed the cache, by [`BypassReason::index`].
    bypass: [AtomicU64; BypassReason::ALL.len()],
    /// The summary was printed.
    reported: AtomicBool,
}

impl AdmissionStats {
    /// Format the one-line summary. `published` and `impure` come from the store.
    fn summary(&self, published: u64, impure: u64) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let (calls, admitted, hits) = (load(&self.calls), load(&self.admitted), load(&self.hits));
        let bypassed: u64 = self.bypass.iter().map(load).sum();
        let mut line = format!(
            "-- Probe cache: calls={calls} hits={hits} misses={} published={published} \
             impure={impure} declined={} bypassed={bypassed}",
            admitted.saturating_sub(hits),
            calls.saturating_sub(admitted).saturating_sub(bypassed),
        );
        for (reason, counter) in BypassReason::ALL.into_iter().zip(&self.bypass) {
            let count = load(counter);
            if count > 0 {
                line.push_str(&format!(" {}={count}", reason.name()));
            }
        }
        line.push('\n');
        line
    }
}

pub(in crate::configure) struct ProbeRuntime {
    host: Arc<dyn Host>,
    journal_host: Arc<dyn Host>,
    store: StoreConfig,
    cache: Arc<ProbeCache>,
    mode: ProbeCacheMode,
    source: PathBuf,
    build: PathBuf,
    executable: Arc<ExecutableDigest>,
    compiler: compiler::SessionEvidence,
    intervals: Option<Arc<CompileIntervals>>,
    purity_log: Option<PathBuf>,
    remote: Option<Arc<RemoteProbe>>,
    parallel_evidence_link: bool,
    pool_started: OnceLock<()>,
    probe_jobs: Option<std::num::NonZeroUsize>,
    cancel: Option<wefti_eval::CancelToken>,
    /// Background speculative lookahead worker pool spanning configure.
    pool: Mutex<Option<speculate::ActiveProbePool>>,
    /// Bounded ordered FIFO background publisher for foreground probe entries.
    publisher: Mutex<Option<ProbePublisher>>,
    /// Handle for enqueueing and coordinating with [`Self::publisher`].
    publish_queue: Mutex<Option<PublishQueue>>,
    /// Monotonic generation bumped when any worker or publisher commits/observes a store entry.
    store_generation: Arc<AtomicU64>,
    /// Shared cancellation flag for background prefetch threads.
    prefetch_cancel: Arc<AtomicBool>,
    /// Background `wefti` executable pre-hash worker, once started.
    exec_prefetch: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// Background toolchain & SDK prefetch worker, once started.
    toolchain_prefetch: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// Admission counters, when `WEFTI_PROBE_STATS=1`.
    stats: Option<AdmissionStats>,
    /// The predictions of wrapper speculation that wait for the foreground.
    wrapper: Mutex<wrapper::WrapperState>,
    /// Counts of wrapper speculation.
    wrapper_stats: wrapper::WrapperStats,
    /// The certifying runs of process receipts. Unit tests certify in the
    /// foreground, so that a receipt exists when the query returns.
    certifier: super::cache::receipts::Certifier,
    /// The cross-tree facts of this session, once the first use decides them.
    crosstree: OnceLock<Option<super::crosstree::CrossTree>>,
}

impl Drop for ProbeRuntime {
    fn drop(&mut self) {
        self.certifier.finish(std::time::Duration::ZERO);
        self.cancel_prefetch();
        // Cancel the publisher first so queued store writes stop immediately before waiting
        // for speculative lookahead workers to join.
        if let Ok(mut slot) = self.publish_queue.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.publisher.lock()
            && let Some(publisher) = slot.take()
        {
            publisher.finish(false);
        }
        if let Ok(mut slot) = self.pool.lock()
            && let Some(pool) = slot.take()
        {
            pool.finish(None, &self.build);
        }
        self.join_prefetch();
        if let Some(remote) = &self.remote {
            remote.record_session(self.host.as_ref(), &self.store);
        }
    }
}

impl ProbeRuntime {
    /// Get the process host and queue for compiler identification lookahead.
    pub(in crate::configure) fn compiler_id_queue(
        &self,
        cx: &Cx<'_>,
    ) -> Option<(Arc<dyn Host>, crate::configure::probe_pool::ProbeQueue)> {
        if self.mode != ProbeCacheMode::ReadWrite || !self.parallel_evidence_link {
            return None;
        }
        self.start_pool(cx);
        let queue = self.probe_queue().filter(|queue| queue.available())?;
        Some((Arc::clone(&self.host), queue))
    }

    pub(in crate::configure) fn new(
        host: Arc<dyn Host>,
        source: &Path,
        build: &Path,
        services: &Services,
        generation: Option<Arc<wefti_host::MemoHost<dyn Host>>>,
    ) -> Option<Self> {
        let mode = services.speed.probe_cache;
        if mode == ProbeCacheMode::Off
            && !services.speed.probe_jobs.is_some_and(|jobs| jobs.get() > 1)
        {
            return None;
        }
        let mut store = StoreConfig::from_host(host.as_ref());
        if let Some(root) = host
            .env_get(b"WEFTI_PROBE_CACHE_DIR")
            .filter(|v| !v.is_empty())
        {
            store.root = host.initial_cwd().join(path::to_native(&root));
        }
        if !store.root.is_absolute() {
            return None;
        }
        store.mode = match mode {
            ProbeCacheMode::Off => StoreMode::Off,
            ProbeCacheMode::ReadWrite => StoreMode::ReadWrite,
            ProbeCacheMode::ReadOnly => StoreMode::ReadOnly,
            ProbeCacheMode::Verify => StoreMode::Verify,
        };
        let remote = (mode != ProbeCacheMode::Off && !super::crosstree::oracle_mode(host.as_ref()))
            .then(|| RemoteProbe::new(host.as_ref()).map(Arc::new))
            .flatten();
        let intervals = (host
            .env_get(b"WEFTI_MEASURE_PROBE_INTERVALS")
            .is_some_and(|value| value == "1"))
        .then(|| Arc::new(CompileIntervals::default()));
        let purity_log = host
            .env_get(b"WEFTI_PROBE_PURITY_LOG")
            .filter(|value| !value.is_empty())
            .map(|value| host.initial_cwd().join(path::to_native(&value)));
        let stats = host
            .env_get(b"WEFTI_PROBE_STATS")
            .is_some_and(|value| value == "1")
            .then(AdmissionStats::default);
        let mut cache = ProbeCache::for_session(mode);
        let journal_host = generation
            .as_ref()
            .map_or_else(|| host.clone(), |memo| memo.clone() as Arc<dyn Host>);
        if mode == ProbeCacheMode::Verify {
            // Verification checks every input again with fresh reads.
            cache.memo = Arc::new(TraceMemo::verifying(Arc::clone(&host)));
        } else if let Some(host) = generation {
            cache.memo = Arc::new(TraceMemo::with_generation(host));
        }
        if matches!(mode, ProbeCacheMode::ReadWrite | ProbeCacheMode::ReadOnly)
            && wefti_store::ensure_private_dir(host.as_ref(), &store.root).is_ok()
        {
            cache
                .memo
                .attach_persistent_digests(host.as_ref(), store.root.join(FILE_DIGESTS));
        }
        let parallel_evidence_link = {
            let hw = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
            let sys_cpus = (host.system().cpu_count as usize).max(1);
            let requested = services
                .speed
                .probe_jobs
                .or_else(|| {
                    host.env_get(b"WEFTI_PROBE_JOBS")
                        .and_then(|value| std::str::from_utf8(&value).ok()?.parse().ok())
                })
                .map_or(
                    crate::configure::probe_pool::default_probe_jobs(sys_cpus),
                    std::num::NonZeroUsize::get,
                );
            hw >= 2 && sys_cpus >= 2 && requested > 1
        };
        Some(Self {
            host,
            journal_host,
            intervals,
            purity_log,
            store,
            cache: Arc::new(cache),
            mode,
            source: source.to_owned(),
            build: build.to_owned(),
            executable: Arc::new(ExecutableDigest::default()),
            compiler: compiler::SessionEvidence::default(),
            remote,
            parallel_evidence_link,
            pool_started: OnceLock::new(),
            probe_jobs: services.speed.probe_jobs,
            cancel: services.cancel.clone(),
            pool: Mutex::new(None),
            publisher: Mutex::new(None),
            publish_queue: Mutex::new(None),
            store_generation: Arc::new(AtomicU64::new(0)),
            prefetch_cancel: Arc::new(AtomicBool::new(false)),
            exec_prefetch: OnceLock::new(),
            toolchain_prefetch: OnceLock::new(),
            stats,
            wrapper: Mutex::default(),
            wrapper_stats: wrapper::WrapperStats::default(),
            certifier: super::cache::receipts::Certifier::new(cfg!(test)),
            crosstree: OnceLock::new(),
        })
    }

    /// Print the `WEFTI_PROBE_STATS=1` summary once, after the publisher drains.
    pub(super) fn report_stats(&self) {
        let Some(stats) = &self.stats else { return };
        if stats.reported.swap(true, Ordering::AcqRel) {
            return;
        }
        let cache = self.cache.stats();
        let mut line = stats.summary(cache.published, cache.impure);
        // The wrapper fields follow the earlier fields on the same line.
        line.insert_str(line.len().saturating_sub(1), &self.wrapper_stats.fields());
        line.push_str(&self.compiler.stats.summary());
        self.host
            .write_out(wefti_host::Stream::Stderr, line.as_bytes());
    }

    fn count(&self, counter: impl FnOnce(&AdmissionStats) -> &AtomicU64) {
        if let Some(stats) = &self.stats {
            counter(stats).fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Return the session memo for file digests and search listings.
    pub(in crate::configure) fn trace_memo(&self) -> &Arc<TraceMemo> {
        &self.cache.memo
    }

    /// Return the cross-tree facts of this session, if they are active.
    ///
    /// They are active only in the probe cache modes `ReadWrite` and `ReadOnly`,
    /// outside the oracle mode, and with a known engine identity. A caller with a
    /// [`Cx`] uses [`super::crosstree::for_cx`], which also checks the command
    /// observers and the process support of the host.
    pub(in crate::configure) fn crosstree(&self) -> Option<super::crosstree::CrossTree> {
        self.crosstree
            .get_or_init(|| {
                if !matches!(
                    self.mode,
                    ProbeCacheMode::ReadWrite | ProbeCacheMode::ReadOnly
                ) || !matches!(self.store.mode, StoreMode::ReadWrite | StoreMode::ReadOnly)
                    || super::crosstree::oracle_mode(self.host.as_ref())
                    || !self.store.root.is_absolute()
                {
                    return None;
                }
                let engine =
                    super::crosstree::engine_identity(self.host.as_ref(), &self.cache.memo)?;
                Some(super::crosstree::CrossTree::new(
                    Arc::clone(&self.host),
                    Arc::clone(&self.cache),
                    self.store.clone(),
                    engine,
                    self.remote.clone(),
                ))
            })
            .clone()
    }

    /// Give the cross-tree facts of the session of `cx` to the toolchain memos,
    /// so that their background queries also read and store them.
    pub(in crate::configure) fn arm_crosstree(&self, cx: &Cx<'_>) {
        if let Some(facts) = super::crosstree::for_cx(cx) {
            self.compiler.attach_crosstree(&facts);
        }
    }

    /// Return the certifier of process receipts.
    pub(in crate::configure) fn certifier(&self) -> &super::cache::receipts::Certifier {
        &self.certifier
    }

    /// Return the unwrapped live host for fresh validation outside any `MemoHost`.
    pub(super) fn live_host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    /// Return the configured local cache store settings.
    pub(in crate::configure) fn store_config(&self) -> &StoreConfig {
        &self.store
    }

    /// Return the session probe cache handle (for sharing `StoreSession` and `TraceMemo`).
    pub(super) fn probe_cache(&self) -> &Arc<ProbeCache> {
        &self.cache
    }

    /// Return the parent build directory for this configure session.
    pub(in crate::configure) fn build_dir(&self) -> &Path {
        &self.build
    }

    /// Return the SHA-256 digest of the running `wefti` executable, if available.
    pub(super) fn executable_digest(&self) -> Option<Digest> {
        self.executable()
    }

    /// Return the session executable digest for the configure journal.
    pub(in crate::configure) fn shared_executable_digest(
        &self,
    ) -> wefti_eval::journal::SharedExecutableDigest {
        wefti_eval::journal::SharedExecutableDigest(
            Arc::clone(&self.executable) as Arc<dyn wefti_eval::journal::ExecutableDigestSource>
        )
    }

    /// Return a cached environment snapshot keyed by `Host::env_epoch`.
    pub(super) fn env_snapshot(&self) -> super::plan::CachedEnv {
        self.cache.env_snapshot(self.host.as_ref())
    }

    /// Return `true` when `entries/probe-v1` exists in the local cache store.
    fn has_local_probe_entries(&self) -> bool {
        let dir = self
            .store
            .root
            .join("entries")
            .join(Domain::ProbeV1.as_str());
        self.host
            .metadata_fresh(&dir, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
    }

    /// Return `true` when local `ReadOnly` mode has no remote store, no purity log,
    /// and no `entries/probe-v1` directory yet — allowing an immediate miss before
    /// toolchain discovery or templating.
    fn skip_empty_readonly(&self) -> bool {
        self.mode == ProbeCacheMode::ReadOnly
            && self.remote.is_none()
            && self.purity_log.is_none()
            && !self.has_local_probe_entries()
    }

    fn cancel_prefetch(&self) {
        self.prefetch_cancel.store(true, Ordering::Release);
    }

    fn join_prefetch(&self) {
        for slot in [&self.exec_prefetch, &self.toolchain_prefetch] {
            if let Some(worker) = slot
                .get()
                .and_then(|mutex| mutex.lock().ok())
                .and_then(|mut worker| worker.take())
            {
                let _ = worker.join();
            }
        }
    }

    fn store_generation(&self) -> u64 {
        self.store_generation.load(Ordering::Acquire)
    }

    fn wait_for_publish(&self, key: Digest) -> bool {
        let queue = self
            .publish_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        queue.is_some_and(|queue| queue.wait_for(key))
    }

    fn enqueue_publish(&self, job: PreparedPublish) -> EnqueueResult {
        let queue = self
            .publish_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match queue {
            Some(queue) => queue.enqueue(job),
            None => EnqueueResult::SyncFallback(Box::new(job)),
        }
    }

    /// Queue a prelude entry behind earlier publications.
    ///
    /// Return the entry when no publisher accepts it, so that the caller commits it.
    pub(super) fn enqueue_prelude(
        &self,
        job: super::prelude::PreparedPrelude,
    ) -> Result<(), super::prelude::PreparedPrelude> {
        let queue = self
            .publish_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match queue {
            Some(queue) => queue.enqueue_prelude(job),
            None => Err(job),
        }
    }

    /// Start background handle-bound SHA-256 hashing of the running `wefti` binary.
    ///
    /// Populates the session `OnceLock` in normal non-verify modes before compiler
    /// identification finishes. Cancelled cleanly if the session drops early.
    pub(in crate::configure) fn prefetch_executable(&self) {
        if matches!(self.mode, ProbeCacheMode::Off | ProbeCacheMode::Verify)
            || !self.parallel_evidence_link
            || self.skip_empty_readonly()
            || self.executable.once.get().is_some()
            || self.prefetch_cancel.load(Ordering::Relaxed)
        {
            return;
        }
        if self.exec_prefetch.set(Mutex::new(None)).is_err() {
            return;
        }
        let live = Arc::clone(&self.host);
        let executable = Arc::clone(&self.executable);
        let cancel = Arc::clone(&self.prefetch_cancel);
        let worker = std::thread::Builder::new()
            .name("wefti-exe-prefetch".into())
            .spawn(move || executable.prefetch(live.as_ref(), &cancel));
        if let (Ok(worker), Some(slot)) = (worker, self.exec_prefetch.get())
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(worker);
        }
    }

    /// Start background work that warms the session memo for a C-family compiler.
    ///
    /// Overlaps compiler identification (`CMakeDetermine<LANG>Compiler.cmake`). Pre-hashes
    /// the `wefti` executable, resolved compiler driver / linker / `xcrun` / `SDKSettings.json`,
    /// and walks the SDK search directories in parallel. Single-flight deduplication in
    /// [`TraceMemo`] shares every in-flight hash and walk with foreground discovery.
    ///
    /// On Darwin it also starts the Clang driver queries and the include search
    /// query of each predicted first compile in `languages` (`false` is C,
    /// `true` is C++). Toolchain discovery and the first compile take these
    /// results only for an equal driver, driver digest, and environment.
    pub(in crate::configure) fn prefetch_toolchain(
        &self,
        cx: &Cx<'_>,
        sysroot: Option<PathBuf>,
        compilers: Vec<PathBuf>,
        has_cxx: bool,
        languages: &[bool],
    ) {
        if matches!(self.mode, ProbeCacheMode::Off | ProbeCacheMode::Verify)
            || !self.parallel_evidence_link
            || cx.observes_command_execution()
            || self.skip_empty_readonly()
            || self.prefetch_cancel.load(Ordering::Relaxed)
        {
            return;
        }
        self.prefetch_executable();
        self.arm_crosstree(cx);
        if self.toolchain_prefetch.set(Mutex::new(None)).is_err() {
            return;
        }
        let live = Arc::clone(&self.host);
        let memo = Arc::clone(&self.cache.memo);
        let cancel = Arc::clone(&self.prefetch_cancel);
        let apple_tools = Arc::clone(&self.compiler.apple_tools);
        let drivers = DriverPrefetch {
            searches: self.compiler.search_prefetch(),
            predicted: compiler::predicted_first_searches(cx, languages),
            environment: live.env_all(),
        };
        // A failure to start the thread only removes the speedup.
        let worker = std::thread::Builder::new()
            .name("wefti-toolchain-prefetch".into())
            .spawn(move || {
                prefetch_toolchain(
                    &live,
                    &memo,
                    sysroot,
                    compilers,
                    has_cxx,
                    &apple_tools,
                    &drivers,
                    &cancel,
                );
            });
        if let (Ok(worker), Some(slot)) = (worker, self.toolchain_prefetch.get())
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(worker);
        }
    }

    fn executable(&self) -> Option<Digest> {
        if self.mode == ProbeCacheMode::Verify {
            // Verification hashes the executable again for each use.
            let exe = self.host.current_exe().ok()?;
            return wefti_store::file_digest(self.host.as_ref(), &exe).ok();
        }
        self.executable
            .get_or_init(self.host.as_ref(), &self.cache.memo)
    }
}

pub(super) struct ProbeGeneratorFacts {
    pub(super) real: Arc<dyn Host>,
    pub(super) facts: Arc<BuildToolFacts>,
    pub(super) journal: Option<Arc<JournalHost<'static>>>,
    pub(super) memo: Arc<wefti_store::TraceMemo>,
    pub(super) speculative: bool,
    pub(super) preverified_ninja: Option<crate::configure::build_tool_facts::VerifiedNinja>,
}

impl wefti_resolve::GeneratorFacts for ProbeGeneratorFacts {
    fn ninja_cxx_dyndep(&self, host: &dyn Host, request: &wefti_host::RunRequest) -> Option<bool> {
        use wefti_resolve::query_ninja_cxx_dyndep;

        let program = path::to_native(&request.pipeline.first()?.program);
        let fallback = || {
            if self.speculative {
                if let Some(journal) = &self.journal {
                    journal.reject_generator_fact();
                }
                return None;
            }
            query_ninja_cxx_dyndep(host, request)
        };
        if !program.is_absolute() || !compiler::admit_environment(&request.env) {
            return fallback();
        }
        let Some(canonical) = self.real.canonicalize(&program).ok() else {
            return fallback();
        };
        // The capability contract applies to native Ninja programs.
        // A script can read its working directory or run other programs.
        if !native_ninja(self.real.as_ref(), &canonical) {
            return fallback();
        }
        let Some(digest) = self.memo.file_digest(self.real.as_ref(), &program).ok() else {
            return fallback();
        };
        if self.journal.as_ref().is_some_and(|journal| {
            journal
                .record_generator_dependency(&program, digest)
                .is_err()
        }) {
            return fallback();
        }
        let mut request = request.clone();
        super::plan::process_environment(&mut request.env);
        let env_digest = process_environment_fingerprint(&request.env);
        if self.speculative {
            let result = self
                .preverified_ninja
                .as_ref()
                .filter(|ninja| {
                    ninja.program == program && ninja.digest == digest && ninja.env == env_digest
                })
                .map(crate::configure::build_tool_facts::VerifiedNinja::supports_cxx_dyndep);
            if let Some(journal) = &self.journal
                && result.is_none()
            {
                journal.reject_generator_fact();
            }
            return result;
        }
        let result =
            self.facts
                .ninja_cxx_dyndep(self.real.as_ref(), &request, program, digest, env_digest);
        if let Some(journal) = &self.journal
            && result.is_none()
        {
            journal.reject_generator_fact();
        }
        result
    }
}

pub(in crate::configure) use compiler::admit_environment;
pub(in crate::configure) use compiler::{ReuseWarningReason, compiler_reuse_warning};

pub(super) fn native_ninja(host: &dyn Host, path: &Path) -> bool {
    crate::configure::build_tool_facts::is_native_ninja(host, path)
}

pub(super) struct PreparedProbe {
    runtime: Arc<ProbeRuntime>,
    recipe: ProbeRecipe,
    compiler: Arc<compiler::CompilerEvidence>,
    verified: Option<ObservedOutcome>,
    /// Platform files whose contents the seed binds.
    bound: std::collections::BTreeSet<PathBuf>,
}

impl PreparedProbe {
    pub(super) fn prepare(
        cx: &mut Cx<'_>,
        signature: &Signature<'_>,
        options: &Options<'_>,
        dirs: &ProbeDirs,
        target: Option<&[u8]>,
        seed: &TryCompileSeed,
        imports: &[(wefti_model::Target, Vec<BString>)],
    ) -> Option<Self> {
        if !seed.cache_ops.is_empty() {
            return None;
        }
        let runtime = Arc::clone(cx.session_data::<Arc<ProbeRuntime>>()?);
        // A shadow interpreter plans probes for wrapper speculation. It counts them
        // apart from the calls of the foreground, and it reads its files from its
        // overlay host.
        let dry_run = cx.is_dry_run();
        if !dry_run {
            runtime.count(|stats| &stats.calls);
        }
        if runtime.skip_empty_readonly() {
            return None;
        }

        let Signature::Sources { sources, .. } = signature else {
            return None;
        };
        let (name, file, external) = match sources.as_slice() {
            [Source::Content(name, _) | Source::Variable(name, _) | Source::Copy(name, _)] => (
                BString::from(*name),
                dirs.source.join(path::to_native(name)),
                false,
            ),
            [Source::File(file)] => {
                let source = path::to_native(file);
                if !source.is_absolute() {
                    return None;
                }
                let name = BString::from(source.file_name()?.as_encoded_bytes());
                // A source in the scratch directory is removed with it. The key binds
                // its contents, so it is a private input and not a traced external file.
                let external = !super::absolute(&dirs.binary, file).starts_with(&dirs.binary);
                (name, source, external)
            }
            _ => return None,
        };
        if !dry_run {
            runtime.start_pool(cx);
        }
        let store_mode = if runtime.mode == ProbeCacheMode::Off {
            runtime
                .probe_queue()?
                .available()
                .then_some(StoreMode::ReadWrite)?
        } else {
            runtime.store.mode
        };
        // `cmMakefile::TryCompile` builds each probe of a Visual Studio generator with
        // MSBuild. A stored or speculative result comes from an in-process build, so
        // it must never replace the MSBuild result.
        let msbuild = matches!(
            cx.project().generator,
            Some(wefti_model::GeneratorKind::VisualStudio(_))
        );
        let eligibility = Admission {
            store_mode,
            debug_try_compile: cx.var_is_on(b"CMAKE_DEBUG_TRY_COMPILE"),
            trace: cx.trace_config().is_some(),
            // A hit applies its results through the same writes as a miss, and the
            // cached path reads parent variables only without watch notifications, so
            // `variable_watch()` callbacks fire identically on both paths.
            profiling: cx.observes_command_execution()
                || !matches!(cx.services().provenance, LedgerLevel::Off)
                || cx.services().collect_annotations,
            sources_signature: true,
            private_scratch: dirs.scratch.is_some() && dirs.fresh_scratch,
            verified_execution: !msbuild
                && options.unknown.is_empty()
                && options
                    .many(b"CMAKE_FLAGS")
                    .iter()
                    .all(|flag| compiler::admit_cmake_flag(flag))
                && options
                    .many(b"LINK_LIBRARIES")
                    .iter()
                    .all(|flag| compiler::admit_link(flag.trim_ascii()))
                && options
                    .many(b"LINK_OPTIONS")
                    .iter()
                    .all(|flag| compiler::admit_link(flag))
                && options
                    .many(b"COMPILE_DEFINITIONS")
                    .iter()
                    .all(|flag| compiler::admit_definition(flag)),
        }
        .eligibility();
        if let ProbeEligibility::Bypass(reason) = eligibility {
            if !dry_run
                && let Some(counter) = runtime
                    .stats
                    .as_ref()
                    .and_then(|stats| stats.bypass.get(reason.index()))
            {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        let host_arc = if dry_run {
            cx.host_arc()
        } else {
            Arc::clone(&runtime.host)
        };
        let host = host_arc.as_ref();
        let contents = host.read(&file, ReadRange::All { limit: 1 << 20 }).ok()?;
        if !compiler::admit_source(&name, &contents) {
            return None;
        }
        // A shadow reads the environment of its overlay host: a wrapper can change
        // the environment around a probe, for example `LC_ALL`.
        let env_snapshot = if dry_run {
            super::plan::EnvCache::default().snapshot(host)
        } else {
            runtime.env_snapshot()
        };
        if !env_snapshot.admitted {
            return None;
        }
        let select = |cx: &mut Cx<'_>| {
            let external_source = external.then(|| (file, Digest::hash(&contents)));
            if dry_run {
                // A shadow reads only the evidence that the foreground verified. It
                // runs no discovery process and changes no session evidence.
                return compiler::ProbeCompiler::select_cached(
                    Arc::clone(&runtime.journal_host),
                    cx,
                    &runtime.compiler,
                    &name,
                    &runtime.cache.memo,
                    external_source,
                    &env_snapshot,
                );
            }
            runtime.arm_crosstree(cx);
            compiler::ProbeCompiler::select(
                Arc::clone(&runtime.journal_host),
                cx,
                &runtime.compiler,
                &name,
                &runtime.cache.memo,
                external_source,
                &dirs.binary,
                &env_snapshot,
            )
        };
        let compiler = if runtime.executable.once.get().is_none() && !dry_run {
            // The first probe hashes the Wefti executable while it selects the compiler.
            crate::configure::concurrent::join(|| runtime.executable(), || select(cx)).1
        } else {
            select(cx)
        }?;
        let cmake_root = path::to_native(&cx.var_or_empty(b"CMAKE_ROOT"));

        let source = path::to_native(&cx.var_or_empty(b"CMAKE_SOURCE_DIR"));
        let bindings = PathBindings::new(&dirs.binary, &runtime.build, &source, &cmake_root)?
            .with_target(target?)?
            .with_canonical(host);
        let project = host
            .read(
                &dirs.source.join("CMakeLists.txt"),
                ReadRange::All { limit: 1 << 20 },
            )
            .ok()?;
        let input_bindings = bindings.without_canonical_scratch();
        let template = TemplateCapture::new(&input_bindings);
        let files = BTreeMap::from([
            (BString::from("CMakeLists.txt"), template.capture(&project)?),
            (name, Templated::literal(&contents)?),
        ]);
        let (seed, bound) = seed_digest(
            cx,
            &seed.diag,
            &seed.defines,
            &seed.enabled_languages,
            &seed.probe_languages,
            &template,
            host,
        )?;
        let system = host.system();
        let model = cx.project();

        let generator =
            Digest::hash(format!("{:?}:{:?}", model.generator, model.generator_spec).as_bytes());
        let recipe = ProbeRecipe {
            eligibility,
            wefti: WeftiBuildId(runtime.executable()?),
            cmake_root: Digest::hash(&path::from_native(&cmake_root)),
            host: Digest::hash(
                format!(
                    "{:?}:{:?}:{:?}:{:?}",
                    system.sysname, system.release, system.version, system.machine
                )
                .as_bytes(),
            ),
            generator,
            files,
            tools: compiler.identity,
            flags: Vec::new(),
            definitions: Vec::new(),
            link_libraries: Vec::new(),
            target: BString::default(),
            sysroot: cx.var_or_empty(b"CMAKE_OSX_SYSROOT"),
            seed,
            imports: template
                .capture(format!("{imports:?}").as_bytes())?
                .digest(),
            environment: env_snapshot.fingerprint,
            scope: ReuseScope::VerifiedRelocation,
            bindings,
            try_run: false,
            speculative_run: None,
        };
        if !dry_run {
            runtime.count(|stats| &stats.admitted);
        }
        Some(Self {
            runtime,
            recipe,

            compiler: compiler.verifier,
            verified: None,
            bound,
        })
    }

    pub(super) fn hit(
        &mut self,
        cx: &mut Cx<'_>,
        dirs: &ProbeDirs,
        options: &Options<'_>,
    ) -> Option<ProbeResult> {
        let runtime = &self.runtime;
        let host = runtime.host.as_ref();
        let need_artifact = options.has(b"COPY_FILE") || runtime.mode == ProbeCacheMode::Verify;
        let key = compute_probe_key(&self.recipe);
        let predicted = runtime.observe_foreground_probe(key);
        let mut from_pool = false;
        // Coordinate with any in-flight ordered foreground publisher for the same key
        // BEFORE checking the store, avoiding both TOCTOU races and redundant lookups.
        let _ = runtime.wait_for_publish(key);
        let gen_before = runtime.store_generation();
        let stored =
            runtime
                .cache
                .lookup_for_probe(host, &runtime.store, &self.recipe, need_artifact);
        runtime.note_foreground_lookup(stored.is_some());
        let result = stored
            .or_else(|| {
                let queue = runtime.probe_queue()?;
                match queue.take(key) {
                    TakeResult::NotQueued => {
                        if runtime.mode == ProbeCacheMode::Off
                            || runtime.store_generation() == gen_before
                        {
                            return None;
                        }
                        runtime.cache.lookup_uncounted_for_probe(
                            host,
                            &runtime.store,
                            &self.recipe,
                            need_artifact,
                        )
                    }
                    TakeResult::Waited => {
                        if runtime.mode == ProbeCacheMode::Off {
                            return None;
                        }
                        from_pool = true;
                        runtime.cache.lookup_uncounted_for_probe(
                            host,
                            &runtime.store,
                            &self.recipe,
                            need_artifact,
                        )
                    }
                    TakeResult::Ready(spec) => {
                        let spec = *spec;
                        from_pool = true;
                        if runtime.mode == ProbeCacheMode::Off {
                            return super::cache::rebind_speculation(
                                host,
                                &self.recipe,
                                runtime.env_snapshot().fingerprint,
                                spec,
                            );
                        }
                        if runtime.mode == ProbeCacheMode::ReadWrite
                            && runtime.remote.is_none()
                            && runtime.purity_log.is_none()
                        {
                            let (observed, prepared) =
                                super::cache::rebind_speculation_with_publish(
                                    host,
                                    &self.recipe,
                                    &runtime.env_snapshot(),
                                    need_artifact,
                                    spec,
                                )?;
                            if let EnqueueResult::SyncFallback(prepared) =
                                runtime.enqueue_publish(prepared)
                            {
                                let status = runtime.cache.commit_prepared_publish(
                                    host,
                                    &runtime.store,
                                    *prepared,
                                    || {
                                        cx.services()
                                            .cancel
                                            .as_ref()
                                            .is_some_and(wefti_eval::CancelToken::is_cancelled)
                                    },
                                );
                                runtime.cache.record_publish_outcome(&status);
                                if status.available() {
                                    runtime.store_generation.fetch_add(1, Ordering::Release);
                                }
                            }
                            return Some(observed);
                        }
                        if !runtime
                            .cache
                            .publish_uncounted(
                                host,
                                &runtime.store,
                                &spec.recipe,
                                &spec.outcome,
                                &spec.journal,
                                || {
                                    cx.services()
                                        .cancel
                                        .as_ref()
                                        .is_some_and(wefti_eval::CancelToken::is_cancelled)
                                },
                            )
                            .available()
                        {
                            return None;
                        }
                        runtime.cache.lookup_uncounted_for_probe(
                            host,
                            &runtime.store,
                            &self.recipe,
                            need_artifact,
                        )
                    }
                }
            })
            .or_else(|| {
                runtime
                    .remote
                    .as_ref()?
                    .get(host, &runtime.store, &self.recipe)
            })?;
        if cx.recursion_depth() > result.max_start_depth {
            return None;
        }
        if runtime.mode == ProbeCacheMode::Verify {
            self.verified = Some(result);
            return None;
        }
        let artifact = if options.has(b"COPY_FILE") && result.compiled {
            Some(
                result
                    .artifact
                    .as_ref()?
                    .materialize(cx.host(), &dirs.binary)
                    .ok()?,
            )
        } else {
            None
        };
        cx.note_nested_recursion_limit(result.max_start_depth);
        runtime.count(|stats| &stats.hits);
        if predicted && from_pool {
            runtime.note_adopted();
        }
        Some(ProbeResult {
            max_start_depth: result.max_start_depth,
            outcome: BuildOutcome {
                success: result.compiled,
                exit_code: result.exit_code,
                ..Default::default()
            },
            artifact,
            output: result.output.into(),
            diagnostics: BString::default(),
            failure: None,
        })
    }

    pub(super) fn trace_memo(&self) -> Arc<wefti_store::TraceMemo> {
        Arc::clone(&self.runtime.cache.memo)
    }

    pub(super) fn journal(&self, dirs: &ProbeDirs) -> Option<Arc<JournalHost<'static>>> {
        // A read-only store publishes nothing, so only a purity log needs the journal.
        if self.runtime.mode == ProbeCacheMode::Off
            || (self.runtime.mode == ProbeCacheMode::ReadOnly && self.runtime.purity_log.is_none())
        {
            return None;
        }
        JournalHost::from_shared(
            Arc::clone(&self.runtime.journal_host),
            &dirs.binary,
            Arc::clone(&self.compiler) as Arc<dyn super::journal::ProcessVerifier>,
            super::journal::JournalMode::Observe,
        )
        .ok()
        .map(|journal| {
            journal
                .with_trace_memo(Arc::clone(&self.runtime.cache.memo))
                .with_parallel_evidence(self.runtime.parallel_evidence_link)
                .with_bound_inputs(self.bound.clone())
                .with_impurity_sites(self.runtime.purity_log.is_some())
        })
        .map(Arc::new)
    }

    pub(super) fn record(
        self,
        cx: &mut Cx<'_>,
        dirs: &ProbeDirs,
        name: &[u8],
        built: &ProbeResult,
        journal: Journal,
        eligible: bool,
    ) {
        let runtime = &self.runtime;
        if cx
            .services()
            .cancel
            .as_ref()
            .is_some_and(wefti_eval::CancelToken::is_cancelled)
        {
            return;
        }
        if !eligible {
            if let Some(log) = &runtime.purity_log {
                self.log_purity(log, name, &journal, false);
            }
            return;
        }
        let host = runtime.host.as_ref();
        let artifact = built
            .artifact
            .as_deref()
            .and_then(|file| read_artifact(host, dirs, file));
        let fresh = ObservedOutcome {
            max_start_depth: built.max_start_depth,
            compiled: built.outcome.success,
            exit_code: built.outcome.exit_code,
            output: built.output.to_vec(),
            artifact,
            diagnostics: Vec::new(),
        };
        if let Some(cached) = &self.verified {
            let backtrace = cx.backtrace();
            let Some(frame) = backtrace.top() else { return };
            if let Some(mismatch) = runtime.cache.verify_mode(
                VerifyContext {
                    variable: name,
                    file: &path::to_native(&frame.file),
                    line: frame.line,
                    key: compute_probe_key(&self.recipe),
                    cached_copy: None,
                    fresh_copy: None,
                },
                cached,
                &fresh,
            ) {
                cx.issue(
                    MessageKind::Warning,
                    Effect::None,
                    None,
                    mismatch.to_string().into(),
                );
            }
        }
        if runtime.purity_log.is_some() || runtime.remote.is_some() {
            let published = (!fresh.compiled || fresh.artifact.is_some())
                && journal.output().is_empty()
                && runtime
                    .cache
                    .publish(host, &runtime.store, &self.recipe, &fresh, &journal)
                    .available();
            if let Some(log) = &runtime.purity_log {
                self.log_purity(log, name, &journal, published);
            }
            if published && let Some(remote) = &runtime.remote {
                remote.put(host, &runtime.store, &self.recipe);
            }
            return;
        }
        if (fresh.compiled && fresh.artifact.is_none()) || !journal.output().is_empty() {
            return;
        }
        match runtime
            .cache
            .prepare_publish(host, &runtime.store, self.recipe, fresh, journal)
        {
            Ok(prepared) => {
                if let EnqueueResult::SyncFallback(prepared) = runtime.enqueue_publish(prepared) {
                    let status = runtime.cache.commit_prepared_publish(
                        host,
                        &runtime.store,
                        *prepared,
                        || {
                            cx.services()
                                .cancel
                                .as_ref()
                                .is_some_and(wefti_eval::CancelToken::is_cancelled)
                        },
                    );
                    if status.available() {
                        runtime.store_generation.fetch_add(1, Ordering::Release);
                    }
                    runtime.cache.record_publish_outcome(&status);
                }
            }
            Err(status) => {
                runtime.cache.record_publish_outcome(&status);
            }
        }
    }

    fn log_purity(&self, log: &Path, name: &[u8], journal: &Journal, published: bool) {
        use wefti_json::Value;
        let entry = Value::object_from([
            ("variable", Value::string(name)),
            (
                "key",
                Value::string(compute_probe_key(&self.recipe).to_string()),
            ),
            ("published", Value::Bool(published)),
            (
                "impurities",
                Value::array_from(journal.impurities().iter().map(|(reason, site)| {
                    Value::object_from([
                        ("reason", Value::string(format!("{reason:?}"))),
                        ("file", Value::string(site.file())),
                        ("line", Value::UInt(site.line().into())),
                        ("column", Value::UInt(site.column().into())),
                    ])
                })),
            ),
        ]);
        let mut line = wefti_json::write_compact(&entry).to_vec();
        line.push(b'\n');
        let _ = self
            .runtime
            .host
            .write(log, &line, wefti_host::WriteMode::Append);
    }
}

type SeedDigestParts = (Digest, std::collections::BTreeSet<PathBuf>);

#[allow(clippy::too_many_arguments)]
fn seed_digest(
    cx: &Cx<'_>,
    diag: &wefti_diag::DiagState,
    defines: &[wefti_eval::CacheDefine],
    enabled_languages: &[u8],
    probe_languages: &[BString],
    template: &TemplateCapture<'_>,
    host: &dyn Host,
) -> Option<SeedDigestParts> {
    let command = cx.var_or_empty(b"CMAKE_COMMAND");
    let platform = path::to_native(&cx.var_or_empty(b"CMAKE_PLATFORM_INFO_DIR"));
    seed_digest_with(
        cx,
        &command,
        &platform,
        diag,
        defines,
        enabled_languages,
        probe_languages,
        template,
        host,
    )
}

#[allow(clippy::too_many_arguments)]
fn seed_digest_peek(
    cx: &Cx<'_>,
    diag: &wefti_diag::DiagState,
    defines: &[wefti_eval::CacheDefine],
    enabled_languages: &[u8],
    probe_languages: &[BString],
    template: &TemplateCapture<'_>,
    host: &dyn Host,
) -> Option<SeedDigestParts> {
    let command = cx
        .peek_var(b"CMAKE_COMMAND")
        .map_or(&[][..], |v| v.as_slice());
    let platform = path::to_native(
        cx.peek_var(b"CMAKE_PLATFORM_INFO_DIR")
            .map_or(&[][..], |v| v.as_slice()),
    );
    seed_digest_with(
        cx,
        command,
        &platform,
        diag,
        defines,
        enabled_languages,
        probe_languages,
        template,
        host,
    )
}

#[allow(clippy::too_many_arguments)]
fn seed_digest_with(
    cx: &Cx<'_>,
    command: &[u8],
    platform: &Path,
    diag: &wefti_diag::DiagState,
    defines: &[wefti_eval::CacheDefine],
    enabled_languages: &[u8],
    probe_languages: &[BString],
    template: &TemplateCapture<'_>,
    host: &dyn Host,
) -> Option<SeedDigestParts> {
    let mut bound = std::collections::BTreeSet::new();
    let mut key = KeyHasher::new(Domain::ProbeV1);
    key.field(6, format!("{:?}", wrapper::effective_limits(cx)).as_bytes());
    key.field(7, command);
    for define in defines {
        key.field(8, &define.name);
        key.field(9, template.capture(&define.value)?.digest().as_bytes());
        key.field(
            10,
            define
                .ty
                .map_or("", wefti_model::CacheType::as_str)
                .as_bytes(),
        );
    }
    key.field(11, enabled_languages);
    // The diagnostic state of the test project, for example the categories that a
    // caller with `-Wno-dev` ignores. The default state keeps the earlier key.
    if *diag != wefti_diag::DiagState::default() {
        key.field(15, format!("{diag:?}").as_bytes());
    }
    if platform.is_absolute() {
        if host.metadata(platform, Follow::Yes).ok()?.kind != FileKind::Dir {
            return None;
        }
        bound.insert(platform.to_path_buf());
        let mut files = vec![BString::from("CMakeSystem.cmake")];
        for language in probe_languages {
            if !language.iter().all(u8::is_ascii_alphanumeric) {
                return None;
            }
            files.push(format!("CMake{language}Compiler.cmake").into());
        }
        files.sort_unstable();
        files.dedup();
        for name in files {
            key.field(12, &name);
            let file_path = platform.join(path::to_native(&name));
            match host.metadata(&file_path, Follow::No) {
                Ok(stat) if stat.kind == FileKind::File => {}
                Err(error) if error.kind == std::io::ErrorKind::NotFound => {
                    key.field(14, b"missing");
                    continue;
                }
                _ => return None,
            }
            let bytes = host
                .read(&file_path, ReadRange::All { limit: 1 << 20 })
                .ok()?;
            bound.insert(file_path);
            key.field(13, template.capture(&bytes)?.digest().as_bytes());
        }
    }
    Some((key.finish(), bound))
}

fn read_artifact(host: &dyn Host, dirs: &ProbeDirs, file: &Path) -> Option<Artifact> {
    let relative_path = file.strip_prefix(&dirs.binary).ok()?.to_owned();
    let attr = host.metadata(file, Follow::No).ok()?;
    if attr.kind != FileKind::File || attr.nlink != 1 {
        return None;
    }
    let bytes = host
        .read(
            file,
            ReadRange::All {
                limit: 4 * 1024 * 1024,
            },
        )
        .ok()?;
    Some(Artifact {
        relative_path,
        mode: attr.mode & 0o777,
        bytes,
    })
}

#[cfg(all(test, unix))]
mod tests;

/// Warm `memo` with digests and SDK listings that a C-family probe needs.
///
/// Runs file pre-hashing (`clang`, `ld`, `xcrun`, `SDKSettings.json`, explicit compilers)
/// concurrently with SDK tree walks so both complete while `CMakeDetermine<LANG>Compiler`
/// compiles its compiler-identification test.
#[allow(clippy::too_many_arguments)]
fn prefetch_toolchain(
    live: &Arc<dyn Host>,
    memo: &TraceMemo,
    sysroot: Option<PathBuf>,
    compilers: Vec<PathBuf>,
    has_cxx: bool,
    apple_tools: &compiler::AppleToolQueries,
    drivers: &DriverPrefetch,
    cancel: &AtomicBool,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    if live.system().sysname != "Darwin" {
        for file in compilers {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            memo.prefetch_file_digest_cancellable(live.as_ref(), &file, cancel);
        }
        return;
    }

    let known_sdk = sysroot.filter(|sdk| sdk.is_absolute());
    let run_xcrun = live.directory_times_track_names() && live.supports_process_execution();
    let (resolved_sdk, resolved_tools, resolved_drivers) = if run_xcrun
        && !cancel.load(Ordering::Relaxed)
    {
        resolve_apple_prefetch_targets(live.as_ref(), known_sdk.as_deref(), has_cxx, apple_tools)
    } else {
        (known_sdk, Vec::new(), [None, None])
    };
    let driver_queries = || {
        drivers.start(live, memo, apple_tools, &resolved_drivers, cancel);
    };

    let mut files: Vec<PathBuf> = Vec::with_capacity(resolved_tools.len() + compilers.len() + 6);
    for file in resolved_tools {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    if files.is_empty() && live.directory_times_track_names() {
        for file in apple_tool_candidates(live.as_ref()) {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    for file in compilers {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    if let Some(sdk) = &resolved_sdk {
        let settings = sdk.join("SDKSettings.json");
        if !files.contains(&settings) {
            files.push(settings);
        }
    }
    let xcrun = PathBuf::from("/usr/bin/xcrun");
    if !files.contains(&xcrun) {
        files.push(xcrun);
    }

    let hash_files = || {
        for file in &files {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            memo.prefetch_file_digest_cancellable(live.as_ref(), file, cancel);
        }
    };
    let toolchain_roots = toolchain_search_roots(live.as_ref(), &files);
    let walk_sdk = || {
        let Some(sdk) = resolved_sdk.as_deref() else {
            return;
        };
        if !live.directory_times_track_names() {
            return;
        }
        let sdk_roots = [
            "usr/include",
            "System/Library/Frameworks",
            "System/Library/SubFrameworks",
            "usr/include/c++/v1",
        ]
        .map(|root| sdk.join(root));
        // The C++ standard library and the compiler headers are separate search roots
        // under sealed directories, so coverage hashes each one by itself.
        for root in sdk_roots.iter().chain(&toolchain_roots) {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            memo.prefetch_sdk_digest(live.as_ref(), root, cancel);
        }
    };

    std::thread::scope(|scope| {
        // The driver queries are processes, so they overlap the hashes and walks.
        let driver_worker = std::thread::Builder::new()
            .name("wefti-driver-prefetch".into())
            .spawn_scoped(scope, driver_queries)
            .ok();
        if resolved_sdk.is_some() && live.directory_times_track_names() {
            let sdk_worker = std::thread::Builder::new()
                .name("wefti-sdk-prefetch".into())
                .spawn_scoped(scope, walk_sdk)
                .ok();
            hash_files();
            if let Some(worker) = sdk_worker {
                let _ = worker.join();
            } else {
                walk_sdk();
            }
        } else {
            hash_files();
        }
        if let Some(worker) = driver_worker {
            let _ = worker.join();
        } else {
            driver_queries();
        }
    });
}

/// The driver queries that a toolchain prefetch starts on Darwin.
struct DriverPrefetch {
    searches: compiler::SearchPrefetch,
    /// The predicted search flags of the first compile of each language.
    predicted: Vec<(bool, Vec<BString>)>,
    /// The environment when the prefetch started.
    environment: Vec<(BString, BString)>,
}

impl DriverPrefetch {
    /// Start the include search query of each predicted first compile, then
    /// run the Clang driver queries of each resolved driver.
    ///
    /// `drivers` holds the canonical C and C++ drivers that `xcrun --find`
    /// gives, which are the drivers of Apple toolchain discovery.
    fn start(
        &self,
        live: &Arc<dyn Host>,
        memo: &TraceMemo,
        apple_tools: &compiler::AppleToolQueries,
        drivers: &[Option<PathBuf>; 2],
        cancel: &AtomicBool,
    ) {
        for (cxx, search) in &self.predicted {
            if let Some(Some(driver)) = drivers.get(usize::from(*cxx))
                && !cancel.load(Ordering::Relaxed)
            {
                self.searches
                    .start(live, driver, search.clone(), *cxx, &self.environment);
            }
        }
        let mut started: Vec<&PathBuf> = Vec::with_capacity(2);
        for driver in drivers.iter().flatten() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if !started.contains(&driver) {
                started.push(driver);
                apple_tools.prefetch_clang(live.as_ref(), driver, memo);
            }
        }
    }
}

/// Return the include roots of each resolved Clang toolchain in `tools`.
///
/// An Apple Clang driver at `<usr>/bin/clang` searches `<usr>/include` and
/// `<usr>/lib/clang/<version>/include`. A wrong guess only walks one extra tree.
fn toolchain_search_roots(host: &dyn Host, tools: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for tool in tools {
        if !matches!(
            tool.file_name().and_then(|name| name.to_str()),
            Some("clang" | "clang++")
        ) {
            continue;
        }
        let Some(usr) = tool.parent().and_then(Path::parent) else {
            continue;
        };
        let mut candidates = vec![usr.join("include")];
        let resources = usr.join("lib/clang");
        if let Ok((entries, _)) = host.read_dir_bounded(&resources, 4) {
            candidates.extend(
                entries
                    .iter()
                    .filter(|entry| entry.kind == FileKind::Dir)
                    .map(|entry| resources.join(path::to_native(&entry.name)).join("include")),
            );
        }
        for root in candidates {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots
}

fn resolve_apple_prefetch_targets(
    host: &dyn Host,
    known_sdk: Option<&Path>,
    has_cxx: bool,
    apple_tools: &compiler::AppleToolQueries,
) -> (Option<PathBuf>, Vec<PathBuf>, [Option<PathBuf>; 2]) {
    use crate::configure::concurrent::{self, Job};

    let mut jobs: Vec<Job<'_, Option<PathBuf>>> = vec![
        Box::new(|| apple_tools.resolve(host, &["--find", "clang"])),
        Box::new(|| apple_tools.resolve(host, &["--find", "ld"])),
    ];
    if has_cxx {
        jobs.push(Box::new(|| {
            apple_tools.resolve(host, &["--find", "clang++"])
        }));
    }
    if known_sdk.is_none() {
        jobs.push(Box::new(|| apple_tools.resolve(host, &["--show-sdk-path"])));
    }
    let mut results = concurrent::run_all(jobs).into_iter();
    let clang = results.next().flatten().flatten();
    let ld = results.next().flatten().flatten();
    let clangxx = if has_cxx {
        results.next().flatten().flatten()
    } else {
        None
    };
    let sdk = match known_sdk {
        Some(sdk) => Some(host.canonicalize(sdk).unwrap_or_else(|_| sdk.to_path_buf())),
        None => results.next().flatten().flatten(),
    };
    let drivers = [clang.clone(), clangxx.clone()];
    let mut tools = Vec::with_capacity(3);
    for tool in [clang, ld, clangxx].into_iter().flatten() {
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    (sdk, tools, drivers)
}

/// Return the probable paths of the Apple compiler driver and linker.
///
/// Find the developer directory in the order that `xcode-select` uses. Use
/// `DEVELOPER_DIR`, then the first `xcode-select` link, then Xcode in
/// `/Applications` if it exists, then the Command Line Tools. Run no process.
fn apple_tool_candidates(host: &dyn Host) -> Vec<PathBuf> {
    let developer = apple_developer_dir(host);
    let toolchain = developer.join("Toolchains/XcodeDefault.xctoolchain/usr/bin");
    let tools = developer.join("usr/bin");
    let mut candidates = Vec::with_capacity(5);
    for dir in [toolchain, tools] {
        for name in ["clang", "ld"] {
            let file = dir.join(name);
            if host
                .metadata(&file, Follow::Yes)
                .is_ok_and(|stat| stat.kind == FileKind::File)
            {
                candidates.push(file);
            }
        }
    }
    candidates.push(PathBuf::from("/usr/bin/xcrun"));
    candidates
}

/// Return the probable developer directory. See [`apple_tool_candidates`].
fn apple_developer_dir(host: &dyn Host) -> PathBuf {
    if let Some(dir) = host
        .env_get(b"DEVELOPER_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| path::to_native(&value))
        .filter(|dir| dir.is_absolute())
    {
        return dir;
    }
    for link in [
        "/var/select/developer_dir",
        "/var/db/xcode_select_link",
        "/usr/share/xcode-select/xcode_dir_link",
    ] {
        if let Ok(dir) = host.read_link(Path::new(link))
            && dir.is_absolute()
        {
            return dir;
        }
    }
    let xcode = PathBuf::from("/Applications/Xcode.app/Contents/Developer");
    if host
        .metadata(&xcode, Follow::Yes)
        .is_ok_and(|stat| stat.kind == FileKind::Dir)
    {
        return xcode;
    }
    PathBuf::from("/Library/Developer/CommandLineTools")
}

//! Run private speculative probes through the journal host.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use wefti_base::BString;
use wefti_eval::CancelToken;
use wefti_host::{
    CommandSpec, FileKind, FileLockGuard, Follow, Host, HostError, HostResult, Input, Output,
    ProcessResult, ReadRange, RunRequest, WriteMode, path,
};
use wefti_store::{Digest, StoreConfig};

use super::try_compile::prelude::PreparedPrelude;
use super::try_compile::{
    cache::{
        Artifact, ObservedOutcome, PreparedPublish, ProbeCache, ProbePublishOutcome, SkipReason,
    },
    journal::{
        Journal, JournalHost, JournalMode, ProcessVerifier, SPECULATIVE_TIMEOUT, speculative_now,
    },
    plan::{
        DiagnosticStream, ProbeDiagnostic, ProbeEligibility, ProbeRecipe, ReuseScope,
        compute_probe_key, process_environment, process_environment_fingerprint, request_digest,
    },
};

const MAX_QUEUE: usize = 64;
const MAX_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PUBLISH_QUEUE: usize = 64;
const MAX_PUBLISH_BYTES: usize = 16 * 1024 * 1024;
const MAX_JOBS: usize = 32;
/// The largest default probe count. `WEFTI_PROBE_JOBS` can request more.
const DEFAULT_MAX_JOBS: usize = 16;
const MAX_RESULT_BYTES: u64 = 4 * 1024 * 1024;
const CANCEL_POLL: Duration = Duration::from_millis(50);
const GIB: u64 = 1024 * 1024 * 1024;
/// Stack of a speculative probe worker. It runs child interpreters like the main worker.
const PROBE_WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;
/// Stack kept free below the guard budget for native recursion between command frames.
const PROBE_STACK_RESERVE_BYTES: usize = 4 * 1024 * 1024;
static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn physical_memory(host: &dyn Host) -> u64 {
    let system = host.system();
    if system.total_memory != 0 || system.sysname != "Darwin" {
        return system.total_memory;
    }
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: "/usr/sbin/sysctl".into(),
            args: vec!["-n".into(), "hw.memsize".into()],
        }],
        cwd: host.initial_cwd(),
        env: Vec::new(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(Duration::from_secs(1)),
        tee: false,
        default_error_mode: false,
    };
    host.run_bounded(&request, 64)
        .ok()
        .filter(|output| output.results.as_slice() == [ProcessResult::Exited(0)])
        .and_then(|output| {
            std::str::from_utf8(output.stdout.trim_ascii())
                .ok()?
                .parse()
                .ok()
        })
        .unwrap_or_default()
}

/// Constraint that reduced the requested probe count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JobClamp {
    /// The host did not report physical memory.
    UnknownMemory,
    /// The host has insufficient memory for more concurrent jobs.
    Memory,
    /// The host has fewer logical processors than requested jobs.
    Cpu,
    /// The session reached the pool's maximum job count.
    PoolLimit,
    /// Cache publication was unavailable or a worker could not start.
    WorkerUnavailable,
}

/// Requested and effective probe counts, including the foreground slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct JobLimit {
    /// Requested total count after applying API, environment, and default precedence.
    pub(crate) requested: usize,
    /// Effective count including space for one foreground probe.
    pub(crate) effective: usize,
    /// Constraint that reduced the count, when applicable.
    pub(crate) clamp: Option<JobClamp>,
}

/// Return the default total probe count for `cpus` logical processors.
///
/// Probe storms are compiler-bound, so the default uses every processor up to
/// [`DEFAULT_MAX_JOBS`]. A single processor gives one job, which disables the
/// pool. [`job_limit`] also clamps the count to the physical memory.
pub(crate) fn default_probe_jobs(cpus: usize) -> usize {
    cpus.clamp(1, DEFAULT_MAX_JOBS)
}

/// Reserve 2 GiB for configure and 1 GiB per possible probe.
pub(crate) fn job_limit(
    host: &dyn Host,
    total_memory: u64,
    probe_jobs: Option<NonZeroUsize>,
) -> JobLimit {
    let cpus = (host.system().cpu_count as usize).max(1);
    let requested = probe_jobs
        .or_else(|| {
            host.env_get(b"WEFTI_PROBE_JOBS")
                .and_then(|value| std::str::from_utf8(&value).ok()?.parse().ok())
        })
        .map_or(default_probe_jobs(cpus), NonZeroUsize::get);
    let memory = (total_memory / GIB)
        .saturating_sub(2)
        .clamp(1, MAX_JOBS as u64) as usize;
    let effective = requested.min(memory).min(cpus).min(MAX_JOBS);
    let clamp = if effective == requested {
        None
    } else if total_memory == 0 {
        Some(JobClamp::UnknownMemory)
    } else if effective == MAX_JOBS {
        Some(JobClamp::PoolLimit)
    } else if effective == memory {
        Some(JobClamp::Memory)
    } else {
        Some(JobClamp::Cpu)
    };
    JobLimit {
        requested,
        effective,
        clamp,
    }
}

enum JobKind {
    SpeculateProcess,
    SpeculateChild(ChildJob),
}

/// State of one key in the speculative probe queue, from [`ProbeQueue::peek`].
#[derive(Debug)]
pub(crate) enum Peek<T = ObservedOutcome> {
    /// No job is queued, running, or complete for the key.
    Absent,
    /// A job is queued, and no worker started it.
    Pending,
    /// A worker runs the job.
    Running,
    /// The job is complete, and its result is in memory.
    Done(T),
}

/// Result of checking the speculative probe queue for a key.
pub(crate) enum TakeResult {
    /// No job was queued, in-flight, or completed for this key.
    NotQueued,
    /// An in-flight job existed for this key and finished (it may have published to the store).
    Waited,
    /// A speculative child job produced an in-memory result for this key.
    Ready(Box<ChildResult>),
}

struct Job {
    key: Digest,
    recipe: ProbeRecipe,
    environment: Vec<(BString, BString)>,
    deadline: Instant,
    bytes: usize,
    kind: JobKind,
}

pub(crate) struct ChildBudget {
    pub(crate) cancel: CancelToken,
    pub(crate) shutdown: CancelToken,
    pub(crate) deadline: Instant,
}

pub(crate) type ChildJob = Box<
    dyn FnOnce(
            &Path,
            &ProbeRecipe,
            Vec<(BString, BString)>,
            ChildBudget,
        ) -> HostResult<(ObservedOutcome, Journal)>
        + Send,
>;

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    compiler_id: Option<Box<dyn FnOnce() + Send>>,
    inflight: BTreeMap<Digest, Instant>,
    complete: BTreeMap<Digest, ChildResult>,
    bytes: usize,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Keep each normal probe job on the worker stack."
)]
enum Work {
    Probe(Job),
    CompilerId(Box<dyn FnOnce() + Send>),
}

pub(crate) struct ChildResult {
    pub(crate) recipe: ProbeRecipe,
    pub(crate) outcome: ObservedOutcome,
    pub(crate) journal: Journal,
}

#[derive(Default)]
struct Counters {
    rejected: AtomicU64,
    startup_failures: AtomicU64,
    failures: AtomicU64,
    cancelled: AtomicU64,
    published: AtomicU64,
    cached: AtomicU64,
}

struct Shared {
    state: Mutex<Queue>,
    changed: Condvar,
    cancel: CancelToken,
    shutdown: CancelToken,
    counters: Counters,
    store_generation: Arc<AtomicU64>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, Queue> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled() || self.shutdown.is_cancelled()
    }

    fn wait<'state>(
        &self,
        state: MutexGuard<'state, Queue>,
        timeout: Duration,
    ) -> MutexGuard<'state, Queue> {
        self.changed
            .wait_timeout(state, timeout.min(CANCEL_POLL))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn next(&self) -> Option<Work> {
        let mut state = self.state();
        while !self.cancelled() {
            if let Some(job) = state.compiler_id.take() {
                return Some(Work::CompilerId(job));
            }
            if let Some(job) = state.pending.pop_front() {
                state.bytes -= job.bytes;
                return Some(Work::Probe(job));
            }
            state = self.wait(state, CANCEL_POLL);
        }
        None
    }
}

/// Inputs shared by speculative workers.
pub(crate) struct WorkerContext<'a> {
    /// Host that owns the scratch and store files.
    pub(crate) host: &'a dyn Host,
    /// Store configuration. The workers use the same host to open the store.
    pub(crate) store: &'a StoreConfig,
    /// Cache policy and foreground counters.
    pub(crate) cache: &'a ProbeCache,
    /// Existing private parent directory for speculative scratch trees.
    pub(crate) scratch_root: &'a Path,
    /// Verifier for the complete compiler or linker process tree.
    pub(crate) process_verifier: Option<&'a dyn ProcessVerifier>,
}

/// Owned inputs shared by background probe workers spanning configure and generate.
pub(crate) struct OwnedWorkerContext {
    /// Host that owns the scratch and store files.
    pub(crate) host: Arc<dyn Host>,
    /// Store configuration. The workers use the same host to open the store.
    pub(crate) store: StoreConfig,
    /// Cache policy and foreground counters.
    pub(crate) cache: Arc<ProbeCache>,
    /// Existing private parent directory for speculative and shadow scratch trees.
    pub(crate) scratch_root: PathBuf,
    /// Verifier for the complete compiler or linker process tree.
    pub(crate) process_verifier: Option<Arc<dyn ProcessVerifier>>,
    /// Monotonic generation bumped whenever a worker publishes or observes a store entry.
    pub(crate) store_generation: Arc<AtomicU64>,
}

impl OwnedWorkerContext {
    fn as_worker_context(&self) -> WorkerContext<'_> {
        WorkerContext {
            host: self.host.as_ref(),
            store: &self.store,
            cache: self.cache.as_ref(),
            scratch_root: &self.scratch_root,
            process_verifier: self.process_verifier.as_deref(),
        }
    }
}

/// Counts for speculative work. These do not change foreground cache counters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(test)]
pub(crate) struct WorkerStats {
    /// Jobs rejected by admission, deduplication, or queue limits.
    pub(crate) rejected: u64,
    /// Threads that could not start.
    pub(crate) startup_failures: u64,
    /// Jobs that encountered an error, panicked, or could not publish.
    pub(crate) failures: u64,
    /// Jobs cancelled or expired before completion.
    pub(crate) cancelled: u64,
    /// Jobs with a result that passed publication.
    pub(crate) published: u64,
    /// Jobs skipped because a valid cache entry was already available.
    pub(crate) cached: u64,
}

/// Queue with one queued or running job per key.
pub(crate) struct ProbePool {
    shared: Arc<Shared>,
    workers: usize,
    limit: JobLimit,
    handles: Vec<thread::JoinHandle<()>>,
}

/// Queue handle that does not own the lifetime of the pool.
#[derive(Clone)]
pub(crate) struct ProbeQueue {
    shared: Arc<Shared>,
    available: bool,
}

impl ProbePool {
    /// Start workers for the scope of `use_pool`.
    ///
    /// A total limit of one leaves the foreground probe as the only job.
    /// Supply the session cancellation token when one is available.
    #[cfg(test)]
    pub(crate) fn scoped<R>(
        context: &WorkerContext<'_>,
        total_memory: u64,
        probe_jobs: Option<NonZeroUsize>,
        cancel: CancelToken,
        use_pool: impl FnOnce(&Self) -> R,
    ) -> R {
        let limit = job_limit(context.host, total_memory, probe_jobs);
        thread::scope(|scope| {
            let shared = Arc::new(Shared {
                state: Mutex::default(),
                changed: Condvar::new(),
                cancel,
                shutdown: CancelToken::default(),
                counters: Counters::default(),
                store_generation: Arc::new(AtomicU64::new(0)),
            });
            let mut pool = Self {
                shared,
                workers: 0,
                limit,
                handles: Vec::new(),
            };
            for _ in 1..limit.effective {
                let shared = Arc::clone(&pool.shared);
                if thread::Builder::new()
                    .name("wefti-probe".to_owned())
                    .stack_size(PROBE_WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || {
                        // A worker runs child interpreters, so it needs a stack budget.
                        wefti_eval::stack_guard::with_budget(
                            PROBE_WORKER_STACK_BYTES - PROBE_STACK_RESERVE_BYTES,
                            || worker(context, &shared),
                        )
                    })
                    .is_err()
                {
                    pool.shared
                        .counters
                        .startup_failures
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
                pool.workers += 1;
            }
            if pool.workers + 1 < pool.limit.effective {
                pool.limit.effective = pool.workers + 1;
                pool.limit.clamp = Some(JobClamp::WorkerUnavailable);
            }
            use_pool(&pool)
        })
    }

    /// Start background workers owned by the caller across configure and generate.
    ///
    /// Call [`Self::shutdown`] to drain pending shadow publications and join workers
    /// before dropping the session scratch directory. Dropping the pool without calling
    /// [`Self::shutdown`] cancels immediately and joins every worker thread.
    pub(crate) fn spawn(
        context: Arc<OwnedWorkerContext>,
        total_memory: u64,
        probe_jobs: Option<NonZeroUsize>,
        cancel: CancelToken,
    ) -> Self {
        let limit = job_limit(context.host.as_ref(), total_memory, probe_jobs);
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            cancel,
            shutdown: CancelToken::default(),
            counters: Counters::default(),
            store_generation: Arc::clone(&context.store_generation),
        });
        let mut pool = Self {
            shared,
            workers: 0,
            limit,
            handles: Vec::with_capacity(limit.effective.saturating_sub(1)),
        };
        for _ in 1..limit.effective {
            let shared = Arc::clone(&pool.shared);
            let context = Arc::clone(&context);
            match thread::Builder::new()
                .name("wefti-probe".to_owned())
                .stack_size(PROBE_WORKER_STACK_BYTES)
                .spawn(move || {
                    // A worker runs child interpreters, so it needs a stack budget.
                    wefti_eval::stack_guard::with_budget(
                        PROBE_WORKER_STACK_BYTES - PROBE_STACK_RESERVE_BYTES,
                        || worker(&OwnedWorkerContext::as_worker_context(&context), &shared),
                    )
                }) {
                Ok(handle) => {
                    pool.handles.push(handle);
                    pool.workers += 1;
                }
                Err(_) => {
                    pool.shared
                        .counters
                        .startup_failures
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        if pool.workers + 1 < pool.limit.effective {
            pool.limit.effective = pool.workers + 1;
            pool.limit.clamp = Some(JobClamp::WorkerUnavailable);
        }
        pool
    }

    /// Return the requested limit and its effective value.
    #[cfg(test)]
    pub(crate) fn limit(&self) -> JobLimit {
        self.limit
    }

    /// Read the counts for this pool.
    #[cfg(test)]
    pub(crate) fn stats(&self) -> WorkerStats {
        let counters = &self.shared.counters;
        WorkerStats {
            rejected: counters.rejected.load(Ordering::Relaxed),
            startup_failures: counters.startup_failures.load(Ordering::Relaxed),
            failures: counters.failures.load(Ordering::Relaxed),
            cancelled: counters.cancelled.load(Ordering::Relaxed),
            published: counters.published.load(Ordering::Relaxed),
            cached: counters.cached.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn queue(&self) -> ProbeQueue {
        ProbeQueue {
            shared: Arc::clone(&self.shared),
            available: self.workers != 0,
        }
    }

    /// Drop unconsumed speculative lookahead jobs once configure finishes.
    pub(crate) fn drop_speculative_pending(&self) {
        let mut state = self.shared.state();
        let dropped = std::mem::take(&mut state.pending);
        let compiler_id = state.compiler_id.take();
        state.bytes = 0;
        for job in &dropped {
            state.inflight.remove(&job.key);
        }
        state.complete.clear();
        if !dropped.is_empty() {
            self.shared
                .counters
                .cancelled
                .fetch_add(dropped.len() as u64, Ordering::Relaxed);
            self.shared.changed.notify_all();
        }
        drop(state);
        drop(dropped);
        drop(compiler_id);
    }

    /// Cancel pending and running speculative workers and join all background threads.
    pub(crate) fn shutdown(mut self) {
        self.cancel();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }

    /// Discard pending jobs and signal the active jobs without cancelling the session.
    pub(crate) fn cancel(&self) {
        let mut state = self.shared.state();
        self.shared.shutdown.cancel();
        let pending = std::mem::take(&mut state.pending);
        let compiler_id = state.compiler_id.take();
        state.bytes = 0;
        state.complete.clear();
        for job in &pending {
            state.inflight.remove(&job.key);
        }
        self.shared
            .counters
            .cancelled
            .fetch_add(pending.len() as u64, Ordering::Relaxed);
        self.shared.changed.notify_all();
        drop(state);
        drop(pending);
        drop(compiler_id);
    }
}

impl ProbeQueue {
    /// Queue one compiler identification job on an available probe worker.
    pub(super) fn submit_compiler_id(&self, job: impl FnOnce() + Send + 'static) -> bool {
        if !self.available() {
            return false;
        }
        let mut state = self.shared.state();
        if self.shared.cancelled() || state.compiler_id.is_some() {
            return false;
        }
        state.compiler_id = Some(Box::new(job));
        self.shared.changed.notify_one();
        true
    }

    pub(crate) fn available(&self) -> bool {
        self.available && !self.shared.cancelled()
    }

    pub(crate) fn has_capacity(&self) -> bool {
        if !self.available() {
            return false;
        }
        let state = self.shared.state();
        !self.shared.cancelled() && state.pending.len() < MAX_QUEUE && state.bytes < MAX_QUEUE_BYTES
    }

    /// Queue an owned execution plan and a snapshot of its complete child environment.
    ///
    /// Use the same plan to compute the key when the original call consumes
    /// the result. The worker only executes source writes and the declared process.
    ///
    /// The queue has at most one job per key: a key that is queued, running, or
    /// complete is not queued again, and the call returns `false`.
    pub(crate) fn submit(
        &self,
        recipe: ProbeRecipe,
        environment: Vec<(BString, BString)>,
        child: Option<ChildJob>,
        child_bytes: usize,
    ) -> bool {
        self.submit_counted(recipe, environment, child, child_bytes, true)
    }

    /// Like [`Self::submit`], but a rejection does not change the `rejected`
    /// counter of the pool. Wrapper speculation counts its rejections itself.
    pub(crate) fn submit_uncounted(
        &self,
        recipe: ProbeRecipe,
        environment: Vec<(BString, BString)>,
        child: Option<ChildJob>,
        child_bytes: usize,
    ) -> bool {
        self.submit_counted(recipe, environment, child, child_bytes, false)
    }

    fn submit_counted(
        &self,
        recipe: ProbeRecipe,
        environment: Vec<(BString, BString)>,
        child: Option<ChildJob>,
        child_bytes: usize,
        count: bool,
    ) -> bool {
        let reject = || {
            if count {
                self.shared
                    .counters
                    .rejected
                    .fetch_add(1, Ordering::Relaxed);
            }
            false
        };
        if !self.available()
            || recipe.eligibility != ProbeEligibility::Eligible
            || recipe.scope != ReuseScope::VerifiedRelocation
            || recipe.try_run
            || (recipe.speculative_run.is_none() && child.is_none())
        {
            return reject();
        }
        let bytes = environment.iter().fold(
            recipe.queued_bytes().saturating_add(child_bytes),
            |bytes, (key, value)| {
                bytes
                    .saturating_add(64)
                    .saturating_add(key.len())
                    .saturating_add(value.len())
            },
        );
        if bytes > MAX_QUEUE_BYTES
            || recipe.environment != process_environment_fingerprint(&environment)
        {
            return reject();
        }
        let key = compute_probe_key(&recipe);
        let mut state = self.shared.state();
        if self.shared.cancelled()
            || state.pending.len() >= MAX_QUEUE
            || state.bytes.saturating_add(bytes) > MAX_QUEUE_BYTES
            || state.inflight.contains_key(&key)
            || state.complete.contains_key(&key)
        {
            return reject();
        }
        let deadline = speculative_now() + SPECULATIVE_TIMEOUT;
        state.inflight.insert(key, deadline);
        state.bytes += bytes;
        let kind = match child {
            Some(job) => JobKind::SpeculateChild(job),
            None => JobKind::SpeculateProcess,
        };
        state.pending.push_back(Job {
            key,
            recipe,
            environment,
            deadline,
            bytes,
            kind,
        });
        self.shared.changed.notify_all();
        true
    }

    /// Wait until the key completes, the job deadline expires, or the session stops.
    ///
    /// Returns `true` when an in-flight job existed for `key`, or `false` when no job
    /// was queued or running for `key`.
    pub(crate) fn wait_for(&self, key: Digest) -> bool {
        let mut state = self.shared.state();
        let mut waited = false;
        while let Some(deadline) = state.inflight.get(&key) {
            waited = true;
            let remaining = deadline.saturating_duration_since(speculative_now());
            if remaining.is_zero() || self.shared.cancelled() {
                break;
            }
            state = self.shared.wait(state, remaining);
        }
        waited
    }

    /// Take the result for `key`, or wait for the job that runs it.
    ///
    /// A queued job that no worker started is removed from the queue, and the
    /// caller gets [`TakeResult::NotQueued`] at once. The caller then runs the
    /// same recipe in the foreground instead of waiting behind other queued jobs.
    pub(crate) fn take(&self, key: Digest) -> TakeResult {
        if self.steal_pending(key) {
            return TakeResult::NotQueued;
        }
        let waited = self.wait_for(key);
        if let Some(result) = self.shared.state().complete.remove(&key) {
            TakeResult::Ready(Box::new(result))
        } else if waited {
            TakeResult::Waited
        } else {
            TakeResult::NotQueued
        }
    }

    /// Return the state of `key` without a change to the queue. A complete result
    /// stays in the queue for [`Self::take`].
    pub(crate) fn peek(&self, key: Digest) -> Peek {
        self.peek_state(key, |result| result.outcome.clone())
    }

    /// Like [`Self::peek`], but map a complete result with `done`.
    ///
    /// The queue lock is held only to copy the recipe and the outcome. `done`
    /// runs after the lock is released, so the workers do not wait for it.
    pub(crate) fn peek_with<T>(
        &self,
        key: Digest,
        done: impl FnOnce(&ProbeRecipe, &ObservedOutcome) -> T,
    ) -> Peek<T> {
        match self.peek_state(key, |result| {
            (result.recipe.clone(), result.outcome.clone())
        }) {
            Peek::Done((recipe, outcome)) => Peek::Done(done(&recipe, &outcome)),
            Peek::Pending => Peek::Pending,
            Peek::Running => Peek::Running,
            Peek::Absent => Peek::Absent,
        }
    }

    /// Return the state of `key`, and map a complete result with `copy` while the
    /// queue lock is held. `copy` must only copy data.
    fn peek_state<T>(&self, key: Digest, copy: impl FnOnce(&ChildResult) -> T) -> Peek<T> {
        let state = self.shared.state();
        if let Some(result) = state.complete.get(&key) {
            Peek::Done(copy(result))
        } else if state.pending.iter().any(|job| job.key == key) {
            Peek::Pending
        } else if state.inflight.contains_key(&key) {
            Peek::Running
        } else {
            Peek::Absent
        }
    }

    /// Remove each queued job that no worker started and whose key matches `retire`.
    /// Running jobs finish within their deadline. Return the number of removed jobs.
    ///
    /// The removed jobs do not change the `cancelled` counter of the pool. The
    /// caller counts them.
    pub(crate) fn retire_pending(&self, retire: impl Fn(&Digest) -> bool) -> usize {
        let mut state = self.shared.state();
        let mut retired = Vec::new();
        let mut kept = VecDeque::with_capacity(state.pending.len());
        for job in std::mem::take(&mut state.pending) {
            if retire(&job.key) {
                retired.push(job);
            } else {
                kept.push_back(job);
            }
        }
        state.pending = kept;
        for job in &retired {
            state.bytes = state.bytes.saturating_sub(job.bytes);
            state.inflight.remove(&job.key);
        }
        if !retired.is_empty() {
            self.shared.changed.notify_all();
        }
        drop(state);
        retired.len()
    }

    /// Remove the queued job for `key` if no worker started it.
    fn steal_pending(&self, key: Digest) -> bool {
        let mut state = self.shared.state();
        let Some(index) = state.pending.iter().position(|job| job.key == key) else {
            return false;
        };
        let Some(job) = state.pending.remove(index) else {
            return false;
        };
        state.bytes = state.bytes.saturating_sub(job.bytes);
        state.inflight.remove(&key);
        self.shared.changed.notify_all();
        drop(state);
        drop(job);
        true
    }

    #[cfg(test)]
    pub(crate) fn store_generation(&self) -> u64 {
        self.shared.store_generation.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClosingMode {
    Open,
    Drain,
    Cancel,
}

/// One ordered publication for the background worker.
enum PublishJob {
    /// A probe result for `entries/probe-v1`.
    Probe(Box<PreparedPublish>),
    /// A try-compile prelude snapshot for `entries/prelude-v1`.
    Prelude(PreparedPrelude),
}

impl PublishJob {
    fn key(&self) -> Digest {
        match self {
            Self::Probe(job) => job.key,
            Self::Prelude(job) => job.key(),
        }
    }

    fn retained_bytes(&self) -> usize {
        match self {
            Self::Probe(job) => job.retained_bytes,
            Self::Prelude(job) => job.retained_bytes(),
        }
        .max(1)
    }
}

/// Why the publisher did not queue a job.
enum Refusal {
    AlreadyQueued,
    Cancelled,
    SyncFallback,
}

/// What admission does with a queued job that has the key of a new job.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SameKey {
    /// Keep the queued or active job and refuse the new job.
    Keep,
    /// Drop a pending job and queue the new job last. An active commit of the key
    /// does not refuse it.
    Replace,
}

struct PublishState {
    pending: VecDeque<PublishJob>,
    active: Option<Digest>,
    bytes: usize,
    closing: ClosingMode,
}

impl Default for PublishState {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            active: None,
            bytes: 0,
            closing: ClosingMode::Open,
        }
    }
}

struct PublishShared {
    state: Mutex<PublishState>,
    changed: Condvar,
    cancel: CancelToken,
    abort: AtomicBool,
    max_queue: usize,
    max_bytes: usize,
    store_generation: Arc<AtomicU64>,
}

impl PublishShared {
    fn state(&self) -> MutexGuard<'_, PublishState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn aborted(&self) -> bool {
        self.cancel.is_cancelled() || self.abort.load(Ordering::Acquire)
    }

    fn wait<'state>(
        &self,
        state: MutexGuard<'state, PublishState>,
        timeout: Duration,
    ) -> MutexGuard<'state, PublishState> {
        self.changed
            .wait_timeout(state, timeout.min(CANCEL_POLL))
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

struct ActivePublishGuard<'a> {
    shared: &'a PublishShared,
}

impl Drop for ActivePublishGuard<'_> {
    fn drop(&mut self) {
        self.shared.state().active = None;
        self.shared.changed.notify_all();
    }
}

struct PublishExitGuard<'a> {
    shared: &'a PublishShared,
}

impl Drop for PublishExitGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        if state.closing == ClosingMode::Open {
            state.closing = ClosingMode::Cancel;
        }
        state.pending.clear();
        state.bytes = 0;
        self.shared.changed.notify_all();
    }
}

/// Outcome of attempting to enqueue a prepared entry on the ordered background publisher.
pub(crate) enum EnqueueResult {
    /// Queued for FIFO ordered background framing, compression, and store publication.
    Queued,
    /// Same key is already queued or currently being published.
    AlreadyQueued,
    /// Publisher is cancelled or aborted; caller must not publish out of order.
    Cancelled,
    /// Publisher has fully drained (or was not started); caller may publish synchronously
    /// without violating FIFO crash order.
    SyncFallback(Box<PreparedPublish>),
}

/// Cloneable handle for submitting entries to and coordinating with [`ProbePublisher`].
#[derive(Clone)]
pub(crate) struct PublishQueue {
    shared: Arc<PublishShared>,
}

impl PublishQueue {
    /// Submit an owned [`PreparedPublish`] for ordered FIFO background publication.
    ///
    /// Applies backpressure via the queue condition variable when the bounded queue is
    /// full so probe `N+1` never jumps ahead of queued probe `N`. An oversized entry or
    /// draining publisher waits until all prior queued/active entries finish before
    /// returning [`EnqueueResult::SyncFallback`].
    pub(crate) fn enqueue(&self, job: PreparedPublish) -> EnqueueResult {
        let bytes = job.retained_bytes.max(1);
        match self.admit(job.key, bytes, SameKey::Keep) {
            Ok(state) => {
                self.push(state, PublishJob::Probe(Box::new(job)), bytes);
                EnqueueResult::Queued
            }
            Err(Refusal::AlreadyQueued) => EnqueueResult::AlreadyQueued,
            Err(Refusal::Cancelled) => EnqueueResult::Cancelled,
            Err(Refusal::SyncFallback) => EnqueueResult::SyncFallback(Box::new(job)),
        }
    }

    /// Submit a prelude entry behind every earlier queued publication.
    ///
    /// Return the entry when the caller must commit it synchronously. A cancelled
    /// publisher drops it. The entry replaces a pending entry with the same key, because
    /// that older entry can fail its checks while the newer one passes them.
    pub(crate) fn enqueue_prelude(&self, job: PreparedPrelude) -> Result<(), PreparedPrelude> {
        let bytes = job.retained_bytes().max(1);
        match self.admit(job.key(), bytes, SameKey::Replace) {
            Ok(state) => {
                self.push(state, PublishJob::Prelude(job), bytes);
                Ok(())
            }
            Err(Refusal::AlreadyQueued | Refusal::Cancelled) => Ok(()),
            Err(Refusal::SyncFallback) => Err(job),
        }
    }

    /// Wait for queue space and return the locked state that accepts a job of `bytes`.
    fn admit(
        &self,
        key: Digest,
        bytes: usize,
        same_key: SameKey,
    ) -> Result<MutexGuard<'_, PublishState>, Refusal> {
        let mut state = self.shared.state();
        loop {
            if self.shared.aborted() || state.closing == ClosingMode::Cancel {
                return Err(Refusal::Cancelled);
            }
            let queued = state
                .pending
                .iter()
                .position(|pending| pending.key() == key);
            match same_key {
                SameKey::Keep if state.active == Some(key) || queued.is_some() => {
                    return Err(Refusal::AlreadyQueued);
                }
                SameKey::Replace => {
                    if let Some(stale) = queued.and_then(|index| state.pending.remove(index)) {
                        state.bytes = state.bytes.saturating_sub(stale.retained_bytes());
                        self.shared.changed.notify_all();
                    }
                }
                SameKey::Keep => {}
            }
            let must_sync_after_drain =
                state.closing == ClosingMode::Drain || bytes > self.shared.max_bytes;
            if must_sync_after_drain {
                if state.active.is_some() || !state.pending.is_empty() {
                    state = self.shared.wait(state, CANCEL_POLL);
                    continue;
                }
                return Err(Refusal::SyncFallback);
            }
            if state.pending.len() >= self.shared.max_queue
                || state.bytes.saturating_add(bytes) > self.shared.max_bytes
            {
                state = self.shared.wait(state, CANCEL_POLL);
                continue;
            }
            return Ok(state);
        }
    }

    fn push(&self, mut state: MutexGuard<'_, PublishState>, job: PublishJob, bytes: usize) {
        state.bytes = state.bytes.saturating_add(bytes);
        state.pending.push_back(job);
        self.shared.changed.notify_all();
    }

    /// Wait until any queued or in-flight publication for `key` finishes.
    ///
    /// Returns `true` if `key` was queued or active (so the caller waited), or `false`
    /// immediately when `key` is not pending or active in this publisher.
    pub(crate) fn wait_for(&self, key: Digest) -> bool {
        let mut state = self.shared.state();
        let contains = |state: &PublishState| {
            state.active == Some(key) || state.pending.iter().any(|job| job.key() == key)
        };
        if !contains(&state) {
            return false;
        }
        while contains(&state) && !self.shared.aborted() {
            state = self.shared.wait(state, CANCEL_POLL);
        }
        true
    }
}

/// Bounded FIFO ordered single-worker publisher for foreground probe cache entries.
///
/// Publishes entries in strict foreground order so crash recovery sees prefix consistency
/// while offloading Zstd compression, framing, and locked store validation off the
/// critical path. Calling [`Self::finish`] with `drain = true` guarantees every queued
/// cold entry is durable in the store before configure returns.
pub(crate) struct ProbePublisher {
    shared: Arc<PublishShared>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ProbePublisher {
    /// Start the single ordered background publisher worker thread.
    ///
    /// Returns `None` if the worker thread could not be spawned (callers fall back to
    /// synchronous publication).
    pub(crate) fn spawn(
        host: Arc<dyn Host>,
        store: StoreConfig,
        cache: Arc<ProbeCache>,
        cancel: CancelToken,
        store_generation: Arc<AtomicU64>,
    ) -> Option<Self> {
        Self::spawn_with_limits(
            host,
            store,
            cache,
            cancel,
            store_generation,
            MAX_PUBLISH_QUEUE,
            MAX_PUBLISH_BYTES,
        )
    }

    pub(crate) fn spawn_with_limits(
        host: Arc<dyn Host>,
        store: StoreConfig,
        cache: Arc<ProbeCache>,
        cancel: CancelToken,
        store_generation: Arc<AtomicU64>,
        max_queue: usize,
        max_bytes: usize,
    ) -> Option<Self> {
        let shared = Arc::new(PublishShared {
            state: Mutex::default(),
            changed: Condvar::new(),
            cancel,
            abort: AtomicBool::new(false),
            max_queue: max_queue.max(1),
            max_bytes: max_bytes.max(1),
            store_generation,
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("wefti-probe-publish".to_owned())
            .spawn(move || publish_worker(host, store, cache, worker_shared))
            .ok()?;
        Some(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Return a handle for enqueueing prepared publications and waiting on in-flight keys.
    pub(crate) fn queue(&self) -> PublishQueue {
        PublishQueue {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Stop the publisher. When `drain` is `true`, wait until every queued entry has been
    /// published (unless session cancellation fires); when `drain` is `false`, discard
    /// pending entries immediately and join the worker.
    pub(crate) fn finish(mut self, drain: bool) {
        self.stop(drain);
    }

    fn stop(&mut self, drain: bool) {
        {
            let mut state = self.shared.state();
            if drain {
                if state.closing == ClosingMode::Open {
                    state.closing = ClosingMode::Drain;
                }
            } else {
                self.shared.abort.store(true, Ordering::Release);
                state.closing = ClosingMode::Cancel;
                state.pending.clear();
                state.bytes = 0;
            }
            self.shared.changed.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ProbePublisher {
    fn drop(&mut self) {
        self.stop(false);
    }
}

fn publish_worker(
    host: Arc<dyn Host>,
    store: StoreConfig,
    cache: Arc<ProbeCache>,
    shared: Arc<PublishShared>,
) {
    let _exit = PublishExitGuard { shared: &shared };
    loop {
        let job = {
            let mut state = shared.state();
            loop {
                if state.closing == ClosingMode::Cancel || shared.aborted() {
                    state.pending.clear();
                    state.bytes = 0;
                    shared.changed.notify_all();
                    return;
                }
                if let Some(job) = state.pending.pop_front() {
                    state.bytes = state.bytes.saturating_sub(job.retained_bytes());
                    state.active = Some(job.key());
                    shared.changed.notify_all();
                    break job;
                }
                if state.closing == ClosingMode::Drain {
                    return;
                }
                state = shared.wait(state, CANCEL_POLL);
            }
        };
        let _active = ActivePublishGuard { shared: &shared };
        let job = match job {
            PublishJob::Probe(job) => *job,
            PublishJob::Prelude(job) => {
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    job.commit(host.as_ref(), &store, &cache, || shared.aborted());
                }));
                continue;
            }
        };
        let status = catch_unwind(AssertUnwindSafe(|| {
            cache.commit_prepared_publish(host.as_ref(), &store, job, || shared.aborted())
        }));
        if let Ok(status) = status {
            if matches!(
                status,
                ProbePublishOutcome::Published | ProbePublishOutcome::AlreadyPresent
            ) {
                shared.store_generation.fetch_add(1, Ordering::Release);
            }
            cache.record_publish_outcome(&status);
        }
    }
}

impl Drop for ProbePool {
    fn drop(&mut self) {
        self.cancel();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

struct Complete<'a> {
    shared: &'a Shared,
    key: Digest,
}

impl Drop for Complete<'_> {
    fn drop(&mut self) {
        self.shared.state().inflight.remove(&self.key);
        self.shared.changed.notify_all();
    }
}

struct Scratch<'a> {
    host: &'a dyn Host,
    path: PathBuf,
    claim: PathBuf,
    lock: Option<Box<dyn FileLockGuard>>,
}

impl<'a> Scratch<'a> {
    #[cfg(test)]
    fn create(host: &'a dyn Host, root: &Path) -> HostResult<Self> {
        Self::create_with_prefix(host, root, "Spec-")
    }

    fn create_with_prefix(host: &'a dyn Host, root: &Path, prefix: &str) -> HostResult<Self> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
            || host.metadata(root, Follow::No)?.kind != FileKind::Dir
        {
            return Err(HostError::unsupported(
                "Expected a private speculative scratch root.",
            ));
        }
        let id = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().hash_one((host.system().pid, id));
        let path = root.join(format!("{prefix}{nonce:016x}-{id:x}"));
        let claim = path.with_extension("claim");
        host.write(
            &claim,
            b"wefti speculative scratch v1\n",
            WriteMode::CreateNew,
        )?;
        let lock = match host.lock_file(&claim, Some(Duration::ZERO)) {
            Ok(lock) => lock,
            Err(error) => {
                let _ = host.remove_file(&claim);
                return Err(error);
            }
        };
        if !host
            .metadata(&path, Follow::No)
            .is_err_and(|error| error.kind == std::io::ErrorKind::NotFound)
        {
            let _ = host.remove_file(&claim);
            return Err(HostError::unsupported(
                "Speculative scratch path is already in use.",
            ));
        }
        let scratch = Self {
            host,
            path,
            claim,
            lock: Some(lock),
        };
        host.create_dir_all(&scratch.path)?;
        Ok(scratch)
    }
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.path);
        drop(self.lock.take());
        let _ = self.host.remove_file(&self.claim);
    }
}

pub(super) fn reap_scratch(host: &dyn Host, root: &Path) {
    if !host
        .metadata(root, Follow::No)
        .is_ok_and(|entry| entry.kind == FileKind::Dir)
    {
        return;
    }
    let Ok(entries) = host.read_dir(root) else {
        return;
    };
    for entry in entries.into_iter().take(20_000) {
        let Some(name) = entry
            .name
            .strip_prefix(b"Spec-")
            .or_else(|| entry.name.strip_prefix(b"Shadow-"))
        else {
            continue;
        };
        let dir_name = name.strip_suffix(b".claim").unwrap_or(name);
        let mut parts = dir_name.split(|&byte| byte == b'-');
        if !matches!((parts.next(), parts.next(), parts.next()), (Some(nonce), Some(serial), None)
            if nonce.len() == 16 && !serial.is_empty()
                && nonce.iter().chain(serial).all(u8::is_ascii_hexdigit))
        {
            continue;
        }
        let name = entry.name.strip_suffix(b".claim").unwrap_or(&entry.name);
        let dir = root.join(path::to_native(name));
        let claim = dir.with_extension("claim");
        match host.metadata(&claim, Follow::No) {
            Ok(meta) if meta.kind == FileKind::File => {
                // The age decides only whether a stale claim is reclaimed.
                let age = host.now_for_cache().secs.saturating_sub(meta.mtime.secs);
                if age < 2 * SPECULATIVE_TIMEOUT.as_secs() as i64 {
                    continue;
                }
            }
            Err(error) if error.kind == std::io::ErrorKind::NotFound => {}
            _ => continue,
        }
        let Ok(lock) = host.lock_file(&claim, Some(Duration::ZERO)) else {
            continue;
        };
        if host
            .metadata(&dir, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
        {
            let _ = host.remove_dir_all(&dir);
        }
        drop(lock);
        let _ = host.remove_file(&claim);
    }
}

enum JobResult {
    Cached,
    Cancelled,
    Published,
    Ready,
    Failed,
}

fn worker(context: &WorkerContext<'_>, shared: &Shared) {
    while let Some(work) = shared.next() {
        let job = match work {
            Work::Probe(job) => job,
            Work::CompilerId(job) => {
                let _ = catch_unwind(AssertUnwindSafe(job));
                continue;
            }
        };
        let _complete = Complete {
            shared,
            key: job.key,
        };
        let result = catch_unwind(AssertUnwindSafe(|| execute(context, job, shared)));
        let counter = match result {
            Ok(Ok(JobResult::Cached | JobResult::Ready)) => &shared.counters.cached,
            Ok(Ok(JobResult::Cancelled)) => &shared.counters.cancelled,
            Ok(Ok(JobResult::Published)) => &shared.counters.published,
            Ok(Err(_)) if shared.cancelled() => &shared.counters.cancelled,
            _ => &shared.counters.failures,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

fn execute(context: &WorkerContext<'_>, job: Job, shared: &Shared) -> HostResult<JobResult> {
    let Job {
        key,
        mut recipe,
        environment,
        deadline,
        kind,
        ..
    } = job;
    let cancelled = || shared.cancelled() || speculative_now() >= deadline;
    if cancelled() {
        return Ok(JobResult::Cancelled);
    }
    if context
        .cache
        .lookup_uncounted(context.host, context.store, &recipe)
        .is_some()
    {
        shared.store_generation.fetch_add(1, Ordering::Release);
        return Ok(JobResult::Cached);
    }
    if !matches!(kind, JobKind::SpeculateChild(_)) && !context.cache.writable() {
        return Ok(JobResult::Failed);
    }
    let scratch = Scratch::create_with_prefix(context.host, context.scratch_root, "Spec-")?;
    recipe.bindings = recipe
        .bindings
        .clone()
        .with_scratch(&scratch.path)
        .ok_or_else(|| HostError::unsupported("Cannot bind speculative scratch."))?
        .with_canonical(context.host);
    match kind {
        JobKind::SpeculateChild(child) => {
            let (outcome, journal) = child(
                &scratch.path,
                &recipe,
                environment,
                ChildBudget {
                    cancel: shared.cancel.clone(),
                    shutdown: shared.shutdown.clone(),
                    deadline,
                },
            )?;
            if cancelled() {
                return Ok(JobResult::Cancelled);
            }
            let mut queue = shared.state();
            if queue.complete.len() >= MAX_JOBS || shared.cancelled() {
                return Ok(JobResult::Cancelled);
            }
            queue.complete.insert(
                key,
                ChildResult {
                    recipe,
                    outcome,
                    journal,
                },
            );
            Ok(JobResult::Ready)
        }
        JobKind::SpeculateProcess => {
            let (outcome, journal) = execute_process_plan(
                context,
                shared,
                &scratch.path,
                &recipe,
                environment,
                deadline,
            )?;
            if cancelled() {
                return Ok(JobResult::Cancelled);
            }
            let status = context.cache.publish_uncounted(
                context.host,
                context.store,
                &recipe,
                &outcome,
                &journal,
                cancelled,
            );
            Ok(match status {
                ProbePublishOutcome::Published | ProbePublishOutcome::AlreadyPresent => {
                    shared.store_generation.fetch_add(1, Ordering::Release);
                    JobResult::Published
                }
                ProbePublishOutcome::Skipped(SkipReason::Cancelled) => JobResult::Cancelled,
                ProbePublishOutcome::Skipped(_) | ProbePublishOutcome::StoreError(_) => {
                    JobResult::Failed
                }
            })
        }
    }
}

fn execute_process_plan(
    context: &WorkerContext<'_>,
    shared: &Shared,
    scratch: &Path,
    recipe: &ProbeRecipe,
    environment: Vec<(BString, BString)>,
    deadline: Instant,
) -> HostResult<(ObservedOutcome, Journal)> {
    let journal = JournalHost::new(
        context.host,
        scratch,
        JournalMode::Speculate,
        context.process_verifier,
    )?
    .with_speculation(
        environment.clone(),
        shared.cancel.clone(),
        shared.shutdown.clone(),
        deadline,
    );
    let remaining = deadline.saturating_duration_since(speculative_now());
    let mut plan = prepare(recipe, &environment, scratch, remaining)?;
    process_environment(&mut plan.env);
    let mut outcome = run_plan(&journal, scratch, recipe, &plan)?;
    let journal = journal.finish();
    outcome.diagnostics.extend(
        journal
            .output()
            .iter()
            .map(|(stream, message)| ProbeDiagnostic {
                stream: match stream {
                    wefti_host::Stream::Stdout => DiagnosticStream::Stdout,
                    wefti_host::Stream::Stderr => DiagnosticStream::Stderr,
                },
                message: message.clone(),
            }),
    );
    let [executed] = journal.processes() else {
        return Err(HostError::unsupported(
            "The process did not match the planned probe.",
        ));
    };
    // JournalHost can reduce the timeout to account for setup time.
    let mut expected = plan;
    if executed.timeout.is_none() || executed.timeout > expected.timeout {
        return Err(HostError::unsupported(
            "The process did not match the planned probe.",
        ));
    }
    expected.timeout = executed.timeout;
    if process_environment_fingerprint(&executed.env) != recipe.environment
        || request_digest(executed) != request_digest(&expected)
    {
        return Err(HostError::unsupported(
            "The process did not match the planned probe.",
        ));
    }
    Ok((outcome, journal))
}

fn prepare(
    recipe: &ProbeRecipe,
    environment: &[(BString, BString)],
    scratch: &Path,
    remaining: Duration,
) -> HostResult<RunRequest> {
    let invalid = || HostError::unsupported("Invalid speculative process plan.");
    let plan = recipe.speculative_run.as_ref().ok_or_else(invalid)?;
    let mut bytes_left = MAX_QUEUE_BYTES;
    let mut args = Vec::with_capacity(plan.args.len());
    for arg in &plan.args {
        let bytes = arg
            .render_bounded(&recipe.bindings, bytes_left)
            .ok_or_else(invalid)?;
        bytes_left -= bytes.len();
        args.push(BString::from(bytes));
    }
    Ok(RunRequest {
        pipeline: vec![CommandSpec {
            program: plan.program.clone(),
            args,
        }],
        cwd: scratch.to_owned(),
        env: environment.to_vec(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::SharedWithStdout,
        timeout: Some(remaining.min(plan.timeout)),
        tee: false,
        default_error_mode: false,
    })
}

fn run_plan(
    host: &dyn Host,
    scratch: &Path,
    recipe: &ProbeRecipe,
    plan: &RunRequest,
) -> HostResult<ObservedOutcome> {
    let invalid = || HostError::unsupported("Invalid speculative probe file.");
    let run = recipe.speculative_run.as_ref().ok_or_else(invalid)?;
    let mut bytes_left = MAX_QUEUE_BYTES;
    for (name, contents) in &recipe.files {
        let path = checked_relative(name)?;
        let file = scratch.join(path);
        if let Some(parent) = file.parent() {
            host.create_dir_all(parent)?;
        }
        let bytes = contents
            .render_bounded(&recipe.bindings, bytes_left)
            .ok_or_else(invalid)?;
        bytes_left -= bytes.len();
        host.write(&file, &bytes, WriteMode::CreateNew)?;
    }
    let mut output = host.run_bounded(plan, MAX_RESULT_BYTES as usize)?;
    let [ProcessResult::Exited(exit_code)] = output.results.as_slice() else {
        return Err(HostError::unsupported(
            "Speculative process did not complete.",
        ));
    };
    let artifact = if *exit_code == 0 {
        run.artifact
            .as_ref()
            .map(|template| {
                let bytes = template.render(&recipe.bindings).ok_or_else(invalid)?;
                let relative_path = checked_relative(&bytes)?;
                let file = scratch.join(&relative_path);
                let canonical = host.canonicalize(&file)?;
                if !canonical.starts_with(host.canonicalize(scratch)?) {
                    return Err(invalid());
                }
                let metadata = host.metadata(&file, Follow::No)?;
                if metadata.kind != FileKind::File || metadata.nlink != 1 {
                    return Err(invalid());
                }
                let bytes = host.read(
                    &file,
                    ReadRange::All {
                        limit: MAX_RESULT_BYTES,
                    },
                )?;
                Ok(Artifact {
                    bytes,
                    relative_path,
                    mode: metadata.mode,
                })
            })
            .transpose()?
    } else {
        None
    };
    output.stdout.extend_from_slice(&output.stderr);
    Ok(ObservedOutcome {
        max_start_depth: u32::MAX,
        compiled: *exit_code == 0,
        exit_code: *exit_code,
        output: output.stdout,
        artifact,
        diagnostics: Vec::new(),
    })
}

fn checked_relative(bytes: &[u8]) -> HostResult<PathBuf> {
    let file = path::to_native(bytes);
    if !super::try_compile::cache::is_relative_artifact(&file)
        || path::from_native(&file).as_slice() != bytes
    {
        return Err(HostError::unsupported("Invalid speculative probe path."));
    }
    Ok(file)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod steal_tests {
    use std::sync::mpsc;

    use wefti_host::PureHost;

    use super::super::try_compile::{
        cache::test_support::recipe,
        journal::DependencyClosure,
        plan::{SpeculativeRun, Templated},
    };
    use super::*;

    fn work() -> &'static Path {
        Path::new(if cfg!(windows) { "C:/work" } else { "/work" })
    }

    struct Compiler;

    impl ProcessVerifier for Compiler {
        fn confines_writes(&self, _request: &RunRequest) -> bool {
            true
        }

        fn preflight(&self, _request: &RunRequest) -> Option<wefti_store::Trace> {
            Some(Vec::new())
        }

        fn dependencies(
            &self,
            _: &RunRequest,
            _: &wefti_host::RunOutput,
            _: &[wefti_store::InputStamp],
        ) -> Option<DependencyClosure> {
            Some(DependencyClosure {
                files: [work().join("header.h")].into(),
                searches: Vec::new(),
            })
        }
    }

    #[test]
    fn take_steals_a_queued_job_that_no_worker_started() -> HostResult<()> {
        let host = PureHost::default();
        let root = work().join("spec");
        host.create_dir_all(&root)?;
        host.seed_file(&work().join("header.h"), b"header")?;
        host.seed_file(&work().join("compiler"), b"compiler")?;
        host.sleep(Duration::from_secs(3));
        let environment = host.env_all();
        let config = StoreConfig::new(work().join("cache"));
        let cache = ProbeCache::new(wefti_store::StoreMode::ReadWrite);
        let context = WorkerContext {
            host: &host,
            store: &config,
            cache: &cache,
            scratch_root: &root,
            process_verifier: Some(&Compiler),
        };
        let base = recipe(&host, work())?;
        let jobs = (1..=8)
            .map(|index| {
                let mut job = base.clone();
                let arg = Templated::literal(format!("job{index}").as_bytes())
                    .ok_or_else(|| HostError::unsupported("Invalid test argument."))?;
                job.speculative_run = Some(SpeculativeRun {
                    program: path::from_native_cmake(&work().join("compiler")),
                    args: vec![arg],
                    artifact: None,
                    timeout: Duration::from_secs(4),
                });
                Ok(job)
            })
            .collect::<HostResult<Vec<_>>>()?;
        let ran = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&ran);
        let (started, first) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        host.set_command_handler(move |_, request, _| {
            let [command] = request.pipeline.as_slice() else {
                return Err(HostError::unsupported("Missing test process."));
            };
            let arg = command.args.first().cloned().unwrap_or_default();
            let blocks = arg == "job1";
            if let Ok(mut log) = log.lock() {
                log.push(arg);
            }
            if blocks {
                let _ = started.send(());
                let resumed = released
                    .lock()
                    .is_ok_and(|rx| rx.recv_timeout(Duration::from_secs(5)).is_ok());
                if !resumed {
                    return Err(HostError::unsupported("Test process did not resume."));
                }
            }
            Ok(wefti_host::RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        })?;

        ProbePool::scoped(
            &context,
            4 * GIB,
            NonZeroUsize::new(2),
            CancelToken::default(),
            |pool| {
                assert_eq!(pool.limit().effective, 2);
                let queue = pool.queue();
                for job in &jobs {
                    assert!(queue.submit(job.clone(), environment.clone(), None, 0));
                }
                first
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|e| HostError::unsupported(e.to_string()))?;
                // The only worker still runs job 1, so job 5 has not started.
                let stolen = compute_probe_key(&jobs[4]);
                assert!(matches!(queue.take(stolen), TakeResult::NotQueued));
                assert!(!queue.wait_for(stolen));
                release
                    .send(())
                    .map_err(|e| HostError::unsupported(e.to_string()))?;
                for job in &jobs {
                    queue.wait_for(compute_probe_key(job));
                }
                Ok(())
            },
        )?;
        let ran = ran
            .lock()
            .map_err(|_| HostError::unsupported("Poisoned log."))?;
        assert_eq!(ran.len(), 7, "ran: {ran:?}");
        assert!(!ran.iter().any(|arg| arg == "job5"), "ran: {ran:?}");
        Ok(())
    }

    #[test]
    fn peek_and_retire_pending_leave_running_jobs_alone() -> HostResult<()> {
        let host = PureHost::default();
        let root = work().join("spec");
        host.create_dir_all(&root)?;
        host.seed_file(&work().join("header.h"), b"header")?;
        host.seed_file(&work().join("compiler"), b"compiler")?;
        host.sleep(Duration::from_secs(3));
        let environment = host.env_all();
        let config = StoreConfig::new(work().join("cache"));
        let cache = ProbeCache::new(wefti_store::StoreMode::ReadWrite);
        let context = WorkerContext {
            host: &host,
            store: &config,
            cache: &cache,
            scratch_root: &root,
            process_verifier: Some(&Compiler),
        };
        let base = recipe(&host, work())?;
        let jobs = (1..=8)
            .map(|index| {
                let mut job = base.clone();
                let arg = Templated::literal(format!("job{index}").as_bytes())
                    .ok_or_else(|| HostError::unsupported("Invalid test argument."))?;
                job.speculative_run = Some(SpeculativeRun {
                    program: path::from_native_cmake(&work().join("compiler")),
                    args: vec![arg],
                    artifact: None,
                    timeout: Duration::from_secs(4),
                });
                Ok(job)
            })
            .collect::<HostResult<Vec<_>>>()?;
        let ran = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&ran);
        let (started, first) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        host.set_command_handler(move |_, request, _| {
            let [command] = request.pipeline.as_slice() else {
                return Err(HostError::unsupported("Missing test process."));
            };
            let arg = command.args.first().cloned().unwrap_or_default();
            let blocks = arg == "job1";
            if let Ok(mut log) = log.lock() {
                log.push(arg);
            }
            if blocks {
                let _ = started.send(());
                let resumed = released
                    .lock()
                    .is_ok_and(|rx| rx.recv_timeout(Duration::from_secs(5)).is_ok());
                if !resumed {
                    return Err(HostError::unsupported("Test process did not resume."));
                }
            }
            Ok(wefti_host::RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        })?;

        ProbePool::scoped(
            &context,
            4 * GIB,
            NonZeroUsize::new(2),
            CancelToken::default(),
            |pool| {
                assert_eq!(pool.limit().effective, 2);
                let queue = pool.queue();
                for job in &jobs {
                    assert!(queue.submit(job.clone(), environment.clone(), None, 0));
                }
                first
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|e| HostError::unsupported(e.to_string()))?;
                let key = |index: usize| compute_probe_key(&jobs[index]);
                // The only worker runs job 1, and jobs 2 to 8 wait.
                assert!(matches!(queue.peek(key(0)), Peek::Running));
                assert!(matches!(queue.peek(key(4)), Peek::Pending));
                // The queue has one job per key.
                assert!(!queue.submit(jobs[1].clone(), environment.clone(), None, 0));
                let retire = [key(0), key(4), key(5)];
                assert_eq!(queue.retire_pending(|k| retire.contains(k)), 2);
                assert!(matches!(queue.peek(key(0)), Peek::Running));
                assert!(matches!(queue.peek(key(4)), Peek::Absent));
                assert!(matches!(queue.peek(key(5)), Peek::Absent));
                assert!(matches!(queue.peek(key(6)), Peek::Pending));
                release
                    .send(())
                    .map_err(|e| HostError::unsupported(e.to_string()))?;
                for job in &jobs {
                    queue.wait_for(compute_probe_key(job));
                }
                Ok(())
            },
        )?;
        let ran = ran
            .lock()
            .map_err(|_| HostError::unsupported("Poisoned log."))?;
        assert_eq!(ran.len(), 6, "ran: {ran:?}");
        assert!(ran.iter().any(|arg| arg == "job1"), "ran: {ran:?}");
        assert!(
            !ran.iter().any(|arg| arg == "job5" || arg == "job6"),
            "ran: {ran:?}"
        );
        Ok(())
    }
}

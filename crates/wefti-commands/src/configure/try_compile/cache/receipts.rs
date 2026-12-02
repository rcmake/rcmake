// SPDX-License-Identifier: MIT OR Apache-2.0

//! Certified receipts for process queries that run without side effects.
//!
//! A receipt replaces a later run of the same request while every stamped input
//! still matches. On a miss, the request runs twice: once live and once under a
//! deny-by-default Seatbelt profile. The live result is the result of the command,
//! so a miss always behaves like CMake. The store keeps a certified receipt only
//! if both runs exited with status 0 and wrote the same bytes. Otherwise it keeps
//! a declined receipt, so later runs with the same inputs skip the sandboxed run.
//!
//! The caller gets the live result at once. A [`Certifier`] runs the sandboxed run
//! and writes the receipt on one background thread, so a cold configure does not
//! wait for the sandbox. At the end of the configure, the certifier drops the
//! queued certifications and waits at most [`DRAIN_LIMIT`] for the running one.
//!
//! A certification that runs a private copy of a program ([`Staged`]) writes the
//! copy in a new directory under `<store>/tmp`. Three removals together keep no
//! such directory: the certifier removes it after its run, the end of the
//! configure removes each one that remains when it abandons the certifier, and
//! the garbage collection of the store removes each one that is older than one
//! hour, for example after a crash.
//!
//! Receipts are active only in the native probe cache modes `ReadWrite` and
//! `ReadOnly`, and only on a host that can run processes. Compatibility personas
//! and verify mode always run live.
//!
//! Configure replay never replays the result of a receipt. Only `execute_process`
//! and the run step of `try_run` use receipts, and neither command has a replay
//! contract (`Registry::mark_replay_commands`), so a listfile that runs one of
//! them is evaluated again in each configure, and each use of a receipt checks
//! its stamps again.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use wefti_eval::Cx;
use wefti_eval::journal::{MAX_PROCESS_RECEIPT_BYTES, ProcessReceipt};
use wefti_host::sandbox::{SandboxAvailability, SeatbeltProfile, availability};
use wefti_host::{Host, HostResult, RunOutput, RunRequest};
use wefti_store::{
    Digest, Domain, Entry, InputStamp, PublishOutcome, StoreConfig, StoreMode, Trace, TraceMemo,
    VerifyOutcome,
};

use super::super::active::ProbeRuntime;
use super::ProbeCache;

/// Longest run of the certifying sandboxed process. A request that runs longer
/// gets a declined receipt, so it costs at most this much extra time once.
const SANDBOX_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest number of certifications that wait for the background thread. A miss
/// above it runs live only, and a later configure records its receipt.
const QUEUE_LIMIT: usize = 32;

/// Largest total size of the program copies ([`Staged`]) that wait for the
/// background thread or that it certifies. A miss above it runs live only.
const MAX_QUEUED_STAGED_BYTES: u64 = 16 * 1024 * 1024;

/// Longest time that the end of a complete configure waits for the running
/// certification. After it, the running certification stores nothing.
pub(in crate::configure) const DRAIN_LIMIT: Duration = Duration::from_millis(250);

/// A check of a key input that no stamp can hold, such as a filtered directory
/// listing. It must give `true` before and after the certifying run.
pub(in crate::configure) type KeyCheck = Box<dyn Fn(&dyn Host) -> bool + Send>;

/// The function that gives the [`ReceiptPlan`] of a request, with file digests
/// through the session memo. The certifier calls it just before the certifying
/// run, so it must own its inputs.
pub(in crate::configure) type PlanFn =
    Box<dyn FnOnce(&dyn Host, &TraceMemo) -> Option<ReceiptPlan> + Send>;

/// The inputs that certify one process query.
pub(in crate::configure) struct ReceiptPlan {
    /// Inputs that must still match before a receipt replaces a run.
    pub(in crate::configure) stamps: Trace,
    /// Inputs that the key already binds. They must match before the
    /// certifying runs and again after them, so that a change during the runs
    /// stores no receipt. The store does not keep them.
    pub(in crate::configure) checks: Trace,
    /// The sandbox for the certifying run.
    pub(in crate::configure) profile: SeatbeltProfile,
    /// Text that must not appear in the output, because it changes between runs.
    pub(in crate::configure) forbidden: Vec<Vec<u8>>,
    /// A check of a key input that `checks` cannot hold.
    pub(in crate::configure) key_check: Option<KeyCheck>,
}

/// A new directory for the certifying run, with an optional private copy of the
/// program, for a program that the caller removes when the command returns. The
/// profile and the `checks` of the plan name the copy.
///
/// The certifying run starts in the directory. Without a copy, the directory
/// stays empty, so the certifying run sees another working directory than the
/// live run.
///
/// The certifier writes the directory just before the certifying run and removes
/// it after the run, so a certification that never starts leaves no file.
pub(in crate::configure) struct Staged {
    /// A new directory in [`stage_dir`]. The certifying run starts in it.
    pub(in crate::configure) dir: PathBuf,
    /// The path of the copy in `dir`, or `None` to run the program of the request.
    pub(in crate::configure) program: Option<PathBuf>,
    /// The program bytes, empty without a copy. `checks` holds their digest.
    pub(in crate::configure) bytes: Vec<u8>,
}

impl Staged {
    /// The number of program bytes, for [`MAX_QUEUED_STAGED_BYTES`].
    fn size(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap_or(u64::MAX)
    }

    /// Write the directory and the copy, and register the directory in `gate`
    /// first. Return `None` if the configure abandoned the certifier or on a host
    /// error.
    ///
    /// The returned guard removes the directory. The write holds the lock of
    /// `gate`, so the end of the configure removes a directory that this write
    /// makes, or this write makes no directory.
    fn write<'a>(self, host: &'a dyn Host, gate: &'a Gate) -> Option<StagedDir<'a>> {
        let written = {
            let mut state = gate.write.lock().unwrap_or_else(PoisonError::into_inner);
            if state.abandoned {
                return None;
            }
            state.staged.push(self.dir.clone());
            host.create_dir_all(&self.dir)
                .and_then(|()| match &self.program {
                    Some(program) => host
                        .write(program, &self.bytes, wefti_host::WriteMode::CreateNew)
                        .and_then(|()| host.set_permissions(program, 0o700)),
                    None => Ok(()),
                })
                .is_ok()
        };
        let guard = StagedDir {
            host,
            gate,
            dir: self.dir,
        };
        written.then_some(guard)
    }

    /// The request of the certifying run: the copy, started in its directory.
    fn request(&self, request: &RunRequest) -> RunRequest {
        let mut staged = request.clone();
        if let Some(program) = &self.program
            && let Some(command) = staged.pipeline.first_mut()
        {
            command.program = wefti_host::path::from_native(program);
        }
        staged.cwd = self.dir.clone();
        staged
    }
}

/// The number of the next [`stage_dir`] of this process.
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

/// Return a new path for a [`Staged`] directory of the store of `config`:
/// `<canonical root>/tmp/receipt-<kind><pid>-<time>-<count>`, where `kind` is
/// empty or ends with `-`. The garbage collection of the store removes a
/// `tmp/receipt-*` directory that is older than one hour.
pub(in crate::configure) fn stage_dir(
    host: &dyn Host,
    config: &StoreConfig,
    kind: &str,
) -> PathBuf {
    let writable = config.mode == StoreMode::ReadWrite;
    // The time only makes the directory name unique.
    let time = host.now_for_cache();
    stage_parent(host, &config.root, writable).join(format!(
        "receipt-{kind}{}-{}-{}-{}",
        host.system().pid,
        time.secs,
        time.nanos,
        NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Return the directory that holds the [`Staged`] directories of the store at
/// `root`: the canonical path of `<root>/tmp`. If `writable`, make the directory
/// first. A store that is not writable never certifies, so it makes no copy.
///
/// The Seatbelt profile of the certifying run allows the execution of one exact
/// path. On macOS, `/tmp` is a link to `/private/tmp`, and the kernel checks the
/// resolved path. Thus a copy under a path with a link would always get a
/// declined receipt. If the directory cannot be made or resolved, the result
/// is `<root>/tmp`, and the certification of the copy fails without a receipt.
pub(in crate::configure) fn stage_parent(
    host: &dyn Host,
    root: &std::path::Path,
    writable: bool,
) -> PathBuf {
    let parent = root.join("tmp");
    if writable && host.create_dir_all(&parent).is_err() {
        return parent;
    }
    host.canonicalize(&parent).unwrap_or(parent)
}

/// The registered directory of a written [`Staged`] copy. The drop removes the
/// directory and its registration.
struct StagedDir<'a> {
    host: &'a dyn Host,
    gate: &'a Gate,
    dir: PathBuf,
}

impl Drop for StagedDir<'_> {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.dir);
        self.gate
            .write
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .staged
            .retain(|dir| dir != &self.dir);
    }
}

/// How a receipted request ran.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::configure) enum ReceiptUse {
    /// A certified receipt replaced the run. No process started.
    Replayed,
    /// A declined receipt matched. The request ran live only.
    Declined,
    /// No receipt matched. The request ran live and under the sandbox, and the
    /// store kept the result of the comparison.
    Recorded,
    /// No receipt matched. The request ran live, and the background certifier
    /// runs it under the sandbox and stores the result of the comparison.
    Certifying,
    /// No receipt matched and none was recorded.
    Live,
}

/// Return `true` if receipts are active: the configure host can run processes,
/// the native probe cache reads or writes entries, and the host has the Seatbelt
/// sandbox.
///
/// A caller checks this first, so an inactive configure does no receipt work.
/// A host that refuses processes, such as `NoProcessHost`, never starts the
/// sandbox launcher and never replays a receipt.
pub(in crate::configure) fn active(cx: &Cx<'_>) -> bool {
    cx.host().supports_process_execution()
        && cx
            .session_data::<Arc<ProbeRuntime>>()
            .is_some_and(|runtime| {
                matches!(
                    runtime.store_config().mode,
                    StoreMode::ReadWrite | StoreMode::ReadOnly
                ) && availability(runtime.live_host().as_ref()) != SandboxAvailability::Unavailable
            })
}

/// Return the content digest of the file at `path` through the session memo.
pub(in crate::configure) fn content_digest(cx: &Cx<'_>, path: &std::path::Path) -> Option<Digest> {
    let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
    runtime
        .trace_memo()
        .file_digest(runtime.live_host().as_ref(), path)
        .ok()
}

/// Run `request` through the receipt store of the native probe cache.
///
/// `key` identifies the request: its program, arguments, environment, working
/// directory, output modes, and operating system build. `plan` gives the stamps
/// and the sandbox profile. It runs only on a miss, in the certifier after the
/// live run. The stamps that it takes must hold until after the certifying run,
/// so the certifying run sees the inputs of the receipt. `staged` is a private
/// copy of the program for the certifying run, or `None` to run the program of
/// `request`. `live` runs the request as the caller would run it without
/// receipts, and gives the result that the caller returns.
///
/// Return `None` if receipts are not active, so the caller runs the request in
/// its usual way. Receipts are not active outside the native probe cache, in
/// verify mode, and on a host without the Seatbelt sandbox.
pub(in crate::configure) fn run(
    cx: &Cx<'_>,
    key: Digest,
    request: &RunRequest,
    plan: PlanFn,
    staged: Option<Staged>,
    live: &mut dyn FnMut() -> HostResult<RunOutput>,
) -> Option<(HostResult<RunOutput>, ReceiptUse)> {
    if !cx.host().supports_process_execution() {
        return None;
    }
    let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
    let config = runtime.store_config().clone();
    if !matches!(config.mode, StoreMode::ReadWrite | StoreMode::ReadOnly) {
        return None;
    }
    let host = runtime.live_host().as_ref();
    // A host without the sandbox never records a receipt, so it runs as before.
    let SandboxAvailability::Available(launcher) = availability(host) else {
        return None;
    };
    let cache = runtime.probe_cache();
    let found = cache
        .with_store(host, config.clone(), |store| {
            store.get_entry::<ProcessReceipt>(Domain::ConfigureV1, key)
        })
        .ok()
        .and_then(Result::ok)
        .flatten();
    match found.map(|entry| entry.payload) {
        Some(ProcessReceipt::Declined) => return Some((live(), ReceiptUse::Declined)),
        Some(certified) => {
            if let Some(output) = certified.replay() {
                return Some((Ok(output), ReceiptUse::Replayed));
            }
        }
        None => {}
    }
    if config.mode != StoreMode::ReadWrite {
        return Some((live(), ReceiptUse::Live));
    }
    let output = live();
    let Ok(result) = &output else {
        return Some((output, ReceiptUse::Live));
    };
    // Output above the limit can never certify, so it is not copied or queued.
    if result.stdout.len().saturating_add(result.stderr.len()) > MAX_PROCESS_RECEIPT_BYTES {
        return Some((output, ReceiptUse::Live));
    }
    let job = Certification {
        key,
        config,
        launcher,
        request: request.clone(),
        plan,
        staged,
        reserved: None,
        live: result.clone(),
    };
    let used = runtime
        .certifier()
        .submit(runtime.live_host(), cache, runtime.trace_memo(), job);
    Some((output, used))
}

/// Return `true` if the key inputs `checks` and `key_check` still hold.
fn key_inputs_hold(
    host: &dyn Host,
    memo: &TraceMemo,
    checks: &[InputStamp],
    key_check: Option<&KeyCheck>,
) -> bool {
    memo.verify(host, checks) == VerifyOutcome::Hit && key_check.is_none_or(|check| check(host))
}

/// One request that ran live and waits for its certifying sandboxed run.
pub(in crate::configure) struct Certification {
    key: Digest,
    config: StoreConfig,
    /// The Seatbelt launcher.
    launcher: std::path::PathBuf,
    /// The request of the certifying run, before the sandbox wraps it.
    request: RunRequest,
    plan: PlanFn,
    /// The private copy of the program for the certifying run.
    staged: Option<Staged>,
    /// The share of [`MAX_QUEUED_STAGED_BYTES`] that `staged` holds.
    reserved: Option<Reservation>,
    /// The result of the live run.
    live: RunOutput,
}

/// The state that the certifier shares with its thread.
#[derive(Default)]
struct Gate {
    /// The configure ended: start no new certification.
    stopped: AtomicBool,
    /// Held while a receipt or a [`Staged`] copy is written. The end of the
    /// configure takes it to wait for a running write, and sets `abandoned` to
    /// refuse later writes.
    write: Mutex<WriteState>,
    /// The total size of the [`Staged`] copies of the queued and running
    /// certifications.
    queued_bytes: AtomicU64,
}

impl Gate {
    /// Wait for a running write, refuse each later one, and remove each
    /// [`Staged`] directory that exists.
    fn abandon(&self, host: &dyn Host) {
        let staged = {
            let mut state = self.write.lock().unwrap_or_else(PoisonError::into_inner);
            state.abandoned = true;
            std::mem::take(&mut state.staged)
        };
        for dir in staged {
            let _ = host.remove_dir_all(&dir);
        }
    }
}

/// The state that [`Gate::write`] holds.
#[derive(Default)]
struct WriteState {
    /// The configure abandoned the certifier: write nothing.
    abandoned: bool,
    /// The directories of the [`Staged`] copies that exist now.
    staged: Vec<PathBuf>,
}

/// A share of [`MAX_QUEUED_STAGED_BYTES`]. The drop gives the share back.
struct Reservation {
    gate: Arc<Gate>,
    bytes: u64,
}

impl Reservation {
    /// Take `bytes` of the budget, or return `None` if the budget is too small.
    fn take(gate: &Arc<Gate>, bytes: u64) -> Option<Self> {
        gate.queued_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                queued
                    .checked_add(bytes)
                    .filter(|total| *total <= MAX_QUEUED_STAGED_BYTES)
            })
            .ok()?;
        Some(Self {
            gate: Arc::clone(gate),
            bytes,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.gate
            .queued_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// The background thread that certifies receipts.
struct Worker {
    /// The host of the thread. The end of the configure removes the remaining
    /// [`Staged`] directories through it.
    host: Arc<dyn Host>,
    queue: SyncSender<Certification>,
    /// Closed when the thread ends.
    done: Receiver<()>,
    thread: std::thread::JoinHandle<()>,
}

/// Run the certifying runs of cold receipt misses.
///
/// The certifier starts its thread at the first miss. In foreground mode, which
/// the unit tests use, it certifies on the calling thread, so that a receipt
/// exists when [`run`] returns.
pub(in crate::configure) struct Certifier {
    foreground: AtomicBool,
    gate: Arc<Gate>,
    worker: Mutex<Option<Worker>>,
}

impl Certifier {
    /// Return a certifier. `foreground` certifies on the calling thread.
    pub(in crate::configure) fn new(foreground: bool) -> Self {
        Self {
            foreground: AtomicBool::new(foreground),
            gate: Arc::default(),
            worker: Mutex::new(None),
        }
    }

    /// Certify on the calling thread (`true`) or on the background thread.
    #[cfg(all(test, unix))]
    pub(in crate::configure) fn set_foreground(&self, foreground: bool) {
        self.foreground.store(foreground, Ordering::Relaxed);
    }

    /// Certify `job`, or queue it for the background thread.
    fn submit(
        &self,
        host: &Arc<dyn Host>,
        cache: &Arc<ProbeCache>,
        memo: &Arc<TraceMemo>,
        mut job: Certification,
    ) -> ReceiptUse {
        if self.foreground.load(Ordering::Relaxed) {
            return if certify(host.as_ref(), cache, memo, job, &self.gate) {
                ReceiptUse::Recorded
            } else {
                ReceiptUse::Live
            };
        }
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if self.gate.stopped.load(Ordering::Acquire) {
            return ReceiptUse::Live;
        }
        if worker.is_none() {
            *worker = self.spawn(host, cache, memo);
        }
        let Some(running) = worker.as_ref() else {
            return ReceiptUse::Live;
        };
        if let Some(staged) = &job.staged {
            // Above the budget, drop the job and its copy of the program now.
            let Some(reserved) = Reservation::take(&self.gate, staged.size()) else {
                return ReceiptUse::Live;
            };
            job.reserved = Some(reserved);
        }
        match running.queue.try_send(job) {
            Ok(()) => ReceiptUse::Certifying,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => ReceiptUse::Live,
        }
    }

    fn spawn(
        &self,
        host: &Arc<dyn Host>,
        cache: &Arc<ProbeCache>,
        memo: &Arc<TraceMemo>,
    ) -> Option<Worker> {
        let (queue, jobs) = std::sync::mpsc::sync_channel::<Certification>(QUEUE_LIMIT);
        let (finished, done) = std::sync::mpsc::channel::<()>();
        let (thread_host, cache, memo, gate) = (
            Arc::clone(host),
            Arc::clone(cache),
            Arc::clone(memo),
            Arc::clone(&self.gate),
        );
        let thread = std::thread::Builder::new()
            .name("wefti-receipts".into())
            .spawn(move || {
                // The end of the thread closes the channel.
                let _finished = finished;
                for job in jobs {
                    if gate.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    certify(thread_host.as_ref(), &cache, &memo, job, &gate);
                }
            })
            .ok()?;
        Some(Worker {
            host: Arc::clone(host),
            queue,
            done,
            thread,
        })
    }

    /// Stop the certifier: drop the queued certifications, and wait at most `limit`
    /// for the running one. After that, the running certification writes nothing.
    ///
    /// [`Host::run`] has no cancellation, so a sandboxed process that runs when
    /// `limit` expires continues. The thread detaches and ends when its process
    /// ends, at the latest when the [`SANDBOX_TIMEOUT`] of the run expires.
    /// Before it returns, this function removes each [`Staged`] directory that
    /// exists, and the thread removes its directory again when its run ends. If
    /// the process stops before that, the garbage collection of the store removes
    /// the directory later.
    pub(in crate::configure) fn finish(&self, limit: Duration) {
        self.gate.stopped.store(true, Ordering::Release);
        self.close(limit);
    }

    /// Close the queue and wait at most `limit` for the thread to end. After that,
    /// the running certification writes nothing.
    fn close(&self, limit: Duration) {
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(Worker {
            host,
            queue,
            done,
            thread,
        }) = worker
        else {
            return;
        };
        drop(queue);
        if matches!(
            done.recv_timeout(limit),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ) {
            let _ = thread.join();
            return;
        }
        // The thread still runs a sandboxed process. The thread ends when its
        // process ends.
        self.gate.abandon(host.as_ref());
    }

    /// Wait until the background thread certified each queued request. Tests use
    /// this to see the receipts of the background mode. A later miss starts a new
    /// thread.
    #[cfg(all(test, unix))]
    pub(in crate::configure) fn join(&self) {
        self.close(Duration::from_secs(60));
    }
}

/// Plan `job`, run its certifying sandboxed run, and store the receipt if the
/// inputs did not change. Return `true` if the store has the receipt.
fn certify(
    host: &dyn Host,
    cache: &ProbeCache,
    memo: &TraceMemo,
    job: Certification,
    gate: &Gate,
) -> bool {
    let Certification {
        key,
        config,
        launcher,
        request,
        plan,
        staged,
        reserved,
        live,
    } = job;
    let Some(plan) = plan(host, memo) else {
        return false;
    };
    let certifying = match &staged {
        Some(staged) => staged.request(&request),
        None => request,
    };
    let Some(mut sandboxed) = plan.profile.wrap(&launcher, &certifying) else {
        return false;
    };
    sandboxed.timeout = Some(
        certifying
            .timeout
            .map_or(SANDBOX_TIMEOUT, |limit| limit.min(SANDBOX_TIMEOUT)),
    );
    // The guard removes the directory of the copy when this function returns.
    let _copy = match staged {
        Some(staged) => match staged.write(host, gate) {
            Some(copy) => Some(copy),
            None => return false,
        },
        None => None,
    };
    // The bytes of the copy are on disk now.
    drop(reserved);
    certify_planned(
        host,
        cache,
        memo,
        (key, config),
        &sandboxed,
        plan,
        &live,
        gate,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "The certifying run takes the session state and the parts of one job."
)]
fn certify_planned(
    host: &dyn Host,
    cache: &ProbeCache,
    memo: &TraceMemo,
    (key, config): (Digest, StoreConfig),
    sandboxed: &RunRequest,
    plan: ReceiptPlan,
    live: &RunOutput,
    gate: &Gate,
) -> bool {
    if !key_inputs_hold(host, memo, &plan.checks, plan.key_check.as_ref()) {
        return false;
    }
    // An error, such as output above the limit, cannot certify anything.
    let output = host
        .run_bounded(sandboxed, MAX_PROCESS_RECEIPT_BYTES.saturating_add(1))
        .unwrap_or_default();
    // An input that changed during the run makes both results unreliable.
    if !key_inputs_hold(host, memo, &plan.checks, plan.key_check.as_ref())
        || memo.verify(host, &plan.stamps) != VerifyOutcome::Hit
    {
        return false;
    }
    let forbidden: Vec<&[u8]> = plan.forbidden.iter().map(Vec::as_slice).collect();
    let entry = Entry {
        trace: plan.stamps,
        blobs: Vec::new(),
        payload: ProcessReceipt::certify(&output, live, &forbidden),
    };
    let state = gate.write.lock().unwrap_or_else(PoisonError::into_inner);
    if state.abandoned {
        return false;
    }
    let stored = cache.with_store(host, config, |store| {
        store.put_entry(Domain::ConfigureV1, key, &entry)
    });
    drop(state);
    matches!(
        stored,
        Ok(Ok(
            PublishOutcome::Published | PublishOutcome::AlreadyPresent
        ))
    )
}

/// Return the digest of an exact environment, in its order.
pub(in crate::configure) fn environment_digest(
    env: &[(wefti_base::BString, wefti_base::BString)],
) -> Digest {
    let mut key = wefti_store::KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"process receipt environment v1");
    for (name, value) in env {
        key.field(1, name);
        key.field(2, value);
    }
    key.finish()
}

/// Return the key field for the timeout of a request.
///
/// The first byte tells an absent timeout (`0`) from a present one (`1`), so no
/// timeout and a zero timeout give different keys. The present form adds the
/// timeout in nanoseconds.
pub(in crate::configure) fn timeout_field(timeout: Option<std::time::Duration>) -> Vec<u8> {
    match timeout {
        None => vec![0],
        Some(limit) => {
            let mut field = vec![1];
            field.extend_from_slice(&limit.as_nanos().to_le_bytes());
            field
        }
    }
}

/// Add the operating system build to a receipt key.
pub(in crate::configure) fn add_system(key: &mut wefti_store::KeyHasher, host: &dyn Host) {
    let system = host.system();
    key.field(900, &system.sysname);
    key.field(901, &system.release);
    key.field(902, &system.version);
    key.field(903, &system.machine);
}

/// Return a stamp for the file at `path`: its content digest, or its absence.
///
/// The digest comes through the session memo `memo`, so repeated queries of one
/// configure share the digests of files that cannot change.
///
/// Return `None` for a path that exists but is not a readable regular file.
pub(in crate::configure) fn file_or_missing(
    host: &dyn Host,
    memo: &TraceMemo,
    path: &std::path::Path,
) -> Option<InputStamp> {
    match host.metadata(path, wefti_host::Follow::Yes) {
        Ok(metadata) if metadata.kind == wefti_host::FileKind::File => Some(InputStamp::FileHash {
            path: path.to_path_buf(),
            digest: memo.file_digest(host, path).ok()?,
        }),
        Ok(_) => None,
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Some(InputStamp::Missing {
            path: path.to_path_buf(),
        }),
        Err(_) => None,
    }
}

/// Return a stamp for the entries of the directory at `path`, or its absence.
pub(in crate::configure) fn entries_or_missing(
    host: &dyn Host,
    path: &std::path::Path,
) -> Option<InputStamp> {
    match host.metadata(path, wefti_host::Follow::Yes) {
        Ok(metadata) if metadata.kind == wefti_host::FileKind::Dir => {
            Some(InputStamp::DirEntries {
                path: path.to_path_buf(),
                digest: wefti_store::directory_digest(host, path).ok()?,
            })
        }
        Ok(_) => None,
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Some(InputStamp::Missing {
            path: path.to_path_buf(),
        }),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{Gate, MAX_QUEUED_STAGED_BYTES, Reservation, timeout_field};

    #[test]
    fn queued_copies_stay_within_the_byte_budget() {
        let gate = Arc::new(Gate::default());
        let half = MAX_QUEUED_STAGED_BYTES / 2;
        let first = Reservation::take(&gate, half);
        let second = Reservation::take(&gate, half);
        assert!(first.is_some() && second.is_some());
        // The budget is full, so a third copy is refused and takes nothing.
        assert!(Reservation::take(&gate, 1).is_none());
        assert!(Reservation::take(&gate, u64::MAX).is_none());
        drop(first);
        assert!(Reservation::take(&gate, half).is_some());
        drop(second);
        assert_eq!(
            gate.queued_bytes.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_abandoned_certifier_removes_its_copies_and_writes_no_more()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_host::{Host, NativeHost};

        use super::Staged;

        let host = NativeHost::new()?;
        let base = std::env::temp_dir().join(format!("wefti-receipt-gate-{}", host.system().pid));
        let _ = host.remove_dir_all(&base);
        let staged = |name: &str| Staged {
            dir: base.join(name),
            program: Some(base.join(name).join("program")),
            bytes: b"bytes".to_vec(),
        };
        let gate = Gate::default();
        let exists = |path: &str| {
            host.metadata_fresh(&base.join(path), wefti_host::Follow::No)
                .is_ok()
        };

        // A finished certification removes its copy.
        let finished = staged("receipt-finished")
            .write(&host, &gate)
            .ok_or("cannot write the copy")?;
        assert!(exists("receipt-finished/program"));
        drop(finished);
        assert!(!exists("receipt-finished"));

        // The end of the configure removes the copy of a running certification.
        let running = staged("receipt-running")
            .write(&host, &gate)
            .ok_or("cannot write the copy")?;
        gate.abandon(&host);
        assert!(!exists("receipt-running"));
        drop(running);

        // After the end of the configure, a certification writes no copy.
        assert!(staged("receipt-late").write(&host, &gate).is_none());
        assert!(!exists("receipt-late"));
        let _ = host.remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn timeout_fields_tell_no_timeout_from_a_zero_timeout() {
        assert_eq!(timeout_field(None), vec![0]);
        let zero = timeout_field(Some(Duration::ZERO));
        assert_ne!(zero, timeout_field(None));
        assert_eq!(zero.first(), Some(&1));
        // Nanoseconds, so timeouts that differ below one millisecond differ too.
        assert_ne!(
            timeout_field(Some(Duration::from_nanos(1))),
            timeout_field(Some(Duration::from_nanos(2)))
        );
    }
}

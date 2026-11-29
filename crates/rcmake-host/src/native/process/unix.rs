#![allow(clippy::disallowed_methods)]

use core::time::Duration;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::OFlags;
use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, kill_process, kill_process_group, waitid,
};

use super::super::{io_at, open_output};
use crate::error::{HostError, HostResult, from_errno};
use crate::{
    GracefulTimeout, Input, Output, ProcessResult, RunOutput, RunRequest, Stream, TimeoutSignal,
    WriteMode,
};

enum Destination {
    Inherit,
    Null,
    Fd(OwnedFd),
}

impl Destination {
    fn stdio(&self) -> io::Result<Stdio> {
        Ok(match self {
            Self::Inherit => Stdio::inherit(),
            Self::Null => Stdio::null(),
            Self::Fd(fd) => Stdio::from(fd.try_clone()?),
        })
    }
}

struct Capture {
    pipe: PipeReader,
    stream: Stream,
    /// The bytes go to [`RunOutput`] ([`Output::Capture`]), not only to the callback
    /// ([`Output::Stream`]).
    retain: bool,
}

fn nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

/// Pipe-backed cancellation signal used to wake nonblocking reader and writer threads
/// blocked in `poll(2)` with zero polling sleep.
struct CancelSignal {
    rx: PipeReader,
    tx: Mutex<Option<PipeWriter>>,
    cancelled: AtomicBool,
}

impl CancelSignal {
    fn new() -> io::Result<Self> {
        let (rx, tx) = io::pipe()?;
        nonblocking(&tx)?;
        Ok(Self {
            rx,
            tx: Mutex::new(Some(tx)),
            cancelled: AtomicBool::new(false),
        })
    }

    fn fd(&self) -> BorrowedFd<'_> {
        self.rx.as_fd()
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let writer = match self.tx.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(mut tx) = writer {
            // Best-effort byte write plus dropping `tx` guarantees both `POLLIN` and `POLLHUP`
            // on `rx`, waking every thread polling `rx` immediately.
            let _ = tx.write(&[1]);
        }
    }

    /// Wait up to `timeout` for cancellation, returning `true` if cancelled.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let Ok(ts) = Timespec::try_from(timeout) else {
            thread::sleep(timeout);
            return self.is_cancelled();
        };
        let mut fds = [PollFd::from_borrowed_fd(self.fd(), PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(_) => {
                let [cancel_fd] = fds;
                !cancel_fd.revents().is_empty() || self.is_cancelled()
            }
            Err(Errno::INTR) => self.is_cancelled(),
            Err(_) => {
                thread::sleep(timeout);
                self.is_cancelled()
            }
        }
    }
}

enum ReadStep {
    Bytes(usize),
    Eof,
    Cancelled,
}

/// Read from a nonblocking capture pipe, blocking in `poll(2)` until bytes arrive, EOF is
/// reached, or `cancel` is triggered.
///
/// While the pipe is empty and open, the call waits in `poll(2)` and counts itself in `idle`.
fn read_cancellable(
    pipe: &mut PipeReader,
    buffer: &mut [u8],
    cancel: &CancelSignal,
    idle: Option<&AtomicUsize>,
) -> io::Result<ReadStep> {
    loop {
        if cancel.is_cancelled() {
            return Ok(ReadStep::Cancelled);
        }
        match pipe.read(buffer) {
            Ok(0) => return Ok(ReadStep::Eof),
            Ok(n) => return Ok(ReadStep::Bytes(n)),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
        let mut fds = [
            PollFd::from_borrowed_fd(pipe.as_fd(), PollFlags::IN),
            PollFd::from_borrowed_fd(cancel.fd(), PollFlags::IN),
        ];
        if let Some(idle) = idle {
            idle.fetch_add(1, Ordering::AcqRel);
        }
        let polled = poll(&mut fds, None);
        if let Some(idle) = idle {
            idle.fetch_sub(1, Ordering::AcqRel);
        }
        match polled {
            Ok(_) => {
                let [_pipe_fd, cancel_fd] = fds;
                if !cancel_fd.revents().is_empty() || cancel.is_cancelled() {
                    return Ok(ReadStep::Cancelled);
                }
            }
            Err(Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
        }
    }
}

/// Write remaining stdin bytes to a nonblocking pipe, blocking in `poll(2)` until the pipe
/// accepts more data or `cancel` is triggered.
fn write_cancellable(mut input: Feed<'_>, cancel: &CancelSignal, sender: SyncSender<Event>) {
    while !input.bytes.is_empty() {
        if cancel.is_cancelled() {
            return;
        }
        match input.pipe.write(input.bytes) {
            Ok(0) => return,
            Ok(n) => input.bytes = input.bytes.get(n..).unwrap_or_default(),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::BrokenPipe => return,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut fds = [
                    PollFd::from_borrowed_fd(input.pipe.as_fd(), PollFlags::OUT),
                    PollFd::from_borrowed_fd(cancel.fd(), PollFlags::IN),
                ];
                match poll(&mut fds, None) {
                    Ok(_) => {
                        let [_pipe_fd, cancel_fd] = fds;
                        if !cancel_fd.revents().is_empty() || cancel.is_cancelled() {
                            return;
                        }
                    }
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        let _ = sender.send(Event::IoError(err.into()));
                        return;
                    }
                }
            }
            Err(err) => {
                let _ = sender.send(Event::IoError(err));
                return;
            }
        }
    }
}

fn destination(
    output: &Output,
    stream: Stream,
    capture: &mut Vec<Capture>,
) -> HostResult<Destination> {
    Ok(match output {
        Output::Capture | Output::Stream => {
            let (reader, writer) = io_at_process(io::pipe())?;
            capture.push(Capture {
                pipe: reader,
                stream,
                retain: *output == Output::Capture,
            });
            Destination::Fd(writer.into())
        }
        Output::File { path, append } => {
            let mode = if *append {
                WriteMode::Append
            } else {
                WriteMode::Truncate
            };
            Destination::Fd(open_output(path, mode)?.into())
        }
        Output::Inherit => Destination::Inherit,
        Output::Null => Destination::Null,
        Output::SharedWithStdout => return Err(from_errno(Errno::INVAL, None)),
    })
}

struct Feed<'a> {
    pipe: PipeWriter,
    bytes: &'a [u8],
}

fn open_process_input(path: &Path, has_deadline: bool) -> HostResult<File> {
    if !has_deadline {
        return io_at(File::open(path), path);
    }

    // Open without waiting for a writer, even if the input path now names a FIFO.
    let file = io_at(
        OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NONBLOCK.bits().cast_signed())
            .open(path),
        path,
    )?;
    let kind = io_at(file.metadata(), path)?.file_type();
    if kind.is_fifo() || kind.is_socket() {
        return Err(HostError::from_io(
            io::Error::new(
                ErrorKind::InvalidInput,
                "Process input cannot use a FIFO or socket when a time limit applies.",
            ),
            Some(path.to_path_buf()),
        ));
    }
    let flags = rustix::fs::fcntl_getfl(&file).map_err(|error| from_errno(error, Some(path)))?;
    rustix::fs::fcntl_setfl(&file, flags - OFlags::NONBLOCK)
        .map_err(|error| from_errno(error, Some(path)))?;
    Ok(file)
}

fn process_input(input: &Input, has_deadline: bool) -> HostResult<(Stdio, Option<Feed<'_>>)> {
    match input {
        Input::Inherit => Ok((Stdio::inherit(), None)),
        Input::Null => Ok((Stdio::null(), None)),
        Input::File(path) => Ok((open_process_input(path, has_deadline)?.into(), None)),
        Input::Bytes(bytes) => {
            let (reader, writer) = io_at_process(io::pipe())?;
            if bytes.is_empty() {
                drop(writer);
                return Ok((reader.into(), None));
            }
            Ok((
                reader.into(),
                Some(Feed {
                    pipe: writer,
                    bytes,
                }),
            ))
        }
    }
}

fn io_at_process<T>(result: io::Result<T>) -> HostResult<T> {
    result.map_err(|err| HostError::from_io(err, None))
}

struct Stage {
    child: Option<Child>,
    result: Option<ProcessResult>,
}

struct Pipeline {
    stages: Vec<Stage>,
    grouped: bool,
}

fn exit_status_result(status: ExitStatus) -> Option<ProcessResult> {
    status
        .code()
        .map(ProcessResult::Exited)
        .or_else(|| status.signal().map(ProcessResult::Signaled))
}

fn waitid_status_result(status: WaitIdStatus) -> Option<ProcessResult> {
    status
        .exit_status()
        .map(ProcessResult::Exited)
        .or_else(|| status.terminating_signal().map(ProcessResult::Signaled))
}

fn child_status(child: &mut Child, grouped: bool) -> io::Result<Option<ProcessResult>> {
    if grouped {
        // Keep the leader's PID reserved until we finish or signal its group.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let status = waitid(WaitId::Pid(Pid::from_child(child)), options)?;
        Ok(status.and_then(waitid_status_result))
    } else {
        Ok(child.try_wait()?.and_then(exit_status_result))
    }
}

/// Block until `pid` terminates without reaping it so the parent retains PID ownership.
fn wait_pid_nowait(pid: Pid) -> Result<Option<ProcessResult>, Errno> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), options) {
            Ok(Some(status)) => return Ok(waitid_status_result(status)),
            Ok(None) => continue,
            Err(Errno::INTR) => continue,
            Err(err) => return Err(err),
        }
    }
}

impl Pipeline {
    fn collect_status(&mut self) -> io::Result<bool> {
        let mut done = true;
        for stage in &mut self.stages {
            if stage.result.is_none()
                && let Some(child) = &mut stage.child
            {
                match child_status(child, self.grouped) {
                    Ok(status) => stage.result = status,
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
                done &= stage.result.is_some();
            }
        }
        Ok(done)
    }

    fn live_pids(&self) -> Vec<(usize, Pid)> {
        self.stages
            .iter()
            .enumerate()
            .filter_map(|(index, stage)| {
                if stage.result.is_none() {
                    stage
                        .child
                        .as_ref()
                        .map(|child| (index, Pid::from_child(child)))
                } else {
                    None
                }
            })
            .collect()
    }

    fn all_pids(&self) -> Vec<Pid> {
        self.stages
            .iter()
            .filter_map(|stage| stage.child.as_ref().map(Pid::from_child))
            .collect()
    }

    fn wait_all(&mut self) -> io::Result<()> {
        for stage in &mut self.stages {
            if let Some(mut child) = stage.child.take() {
                let status = loop {
                    match child.wait() {
                        Ok(status) => break status,
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err),
                    }
                };
                if stage.result.is_none() {
                    stage.result = exit_status_result(status);
                }
            }
        }
        Ok(())
    }

    fn reap(&mut self) {
        for stage in &mut self.stages {
            if let Some(mut child) = stage.child.take() {
                let _ = child.wait();
            }
        }
    }

    fn signal(&self, signal: TimeoutSignal) {
        let signal = match signal {
            TimeoutSignal::Interrupt => Signal::INT,
            TimeoutSignal::Quit => Signal::QUIT,
            TimeoutSignal::Terminate => Signal::TERM,
            TimeoutSignal::User1 => Signal::USR1,
            TimeoutSignal::User2 => Signal::USR2,
        };
        for stage in &self.stages {
            if stage.result.is_none()
                && let Some(child) = &stage.child
            {
                let _ = kill_process(Pid::from_child(child), signal);
            }
        }
    }

    /// Terminate every stage (and its process group when `grouped`) without reaping so
    /// scoped waiter and pipe threads can unblock and join before [`Self::reap`].
    fn kill_all(&mut self) {
        for stage in &mut self.stages {
            if let Some(child) = &mut stage.child {
                if self.grouped {
                    let group = Pid::from_child(child);
                    let _ = kill_process_group(group, Signal::KILL);
                }
                if stage.result.is_none() {
                    let _ = child.kill();
                }
            }
        }
    }

    fn stop(&mut self) {
        self.kill_all();
        self.reap();
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_pipeline(
    req: &RunRequest,
    input: Stdio,
    stdout: Destination,
    stderr: Option<Destination>,
    pipeline: &mut Pipeline,
    deadlines: &Deadlines,
) -> HostResult<()> {
    let mut next_input = Some(input);
    let mut specs = req.pipeline.iter().peekable();
    while let Some(spec) = specs.next() {
        if deadlines.remaining() == Some(Duration::ZERO) {
            pipeline.stages.push(Stage {
                child: None,
                result: Some(ProcessResult::TimedOut),
            });
            continue;
        }
        let stage_in = next_input
            .take()
            .ok_or_else(|| from_errno(Errno::INVAL, None))?;
        let stage_out = if specs.peek().is_some() {
            let (reader, writer) = io_at_process(io::pipe())?;
            next_input = Some(reader.into());
            writer.into()
        } else {
            io_at_process(stdout.stdio())?
        };
        let stage_err = io_at_process(stderr.as_ref().unwrap_or(&stdout).stdio())?;
        let program = crate::path::to_native(spec.program.as_slice());
        let mut command = Command::new(&program);
        command
            .args(
                spec.args
                    .iter()
                    .map(|arg| crate::path::to_native(arg.as_slice())),
            )
            .env_clear()
            .envs(req.env.iter().map(|(k, v)| {
                (
                    crate::path::to_native(k.as_slice()),
                    crate::path::to_native(v.as_slice()),
                )
            }))
            .current_dir(&req.cwd)
            .stdin(stage_in)
            .stdout(stage_out)
            .stderr(stage_err);
        if pipeline.grouped {
            // Each stage leads its own group. A fast first stage can exit before the next spawn.
            command.process_group(0);
        }
        let stage = match command.spawn() {
            Ok(child) => Stage {
                child: Some(child),
                result: None,
            },
            Err(err) => Stage {
                child: None,
                result: Some(ProcessResult::SpawnFailed(HostError::from_io(
                    err,
                    Some(program),
                ))),
            },
        };
        pipeline.stages.push(stage);
    }
    Ok(())
}

/// Write as much of `feed` as fits in the OS pipe buffer without blocking.
/// Clears `feed` if all bytes fit (or the child closed stdin), avoiding a feed thread for small inputs.
/// Leaves `feed.pipe` in nonblocking mode for [`write_cancellable`].
fn try_drain_feed_inline(feed: &mut Option<Feed<'_>>) -> io::Result<()> {
    let Some(input) = feed.as_mut() else {
        return Ok(());
    };
    nonblocking(&input.pipe)?;
    while !input.bytes.is_empty() {
        match input.pipe.write(input.bytes) {
            Ok(0) => break,
            Ok(n) => input.bytes = input.bytes.get(n..).unwrap_or_default(),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                input.bytes = &[];
                break;
            }
            Err(err) => return Err(err),
        }
    }
    if input.bytes.is_empty() {
        *feed = None;
    }
    Ok(())
}

fn output_limit_error() -> io::Error {
    io::Error::other("Process output exceeds the size limit")
}

/// Read a single capture pipe on the current thread (no timeout, no concurrent pipe).
fn read_single_capture(
    mut capture: Capture,
    output: &mut RunOutput,
    tee: bool,
    output_limit: usize,
    on_output: &mut dyn FnMut(Stream, &[u8]),
) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        match capture.pipe.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                let bytes = buffer.get(..n).unwrap_or_default();
                if !capture.retain {
                    on_output(capture.stream, bytes);
                    continue;
                }
                if output
                    .stdout
                    .len()
                    .saturating_add(output.stderr.len())
                    .saturating_add(n)
                    > output_limit
                {
                    return Err(output_limit_error());
                }
                match capture.stream {
                    Stream::Stdout => output.stdout.extend_from_slice(bytes),
                    Stream::Stderr => output.stderr.extend_from_slice(bytes),
                }
                if tee {
                    on_output(capture.stream, bytes);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn reserve_output_bytes(used: &AtomicUsize, limit: usize, add: usize) -> bool {
    let mut current = used.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(add) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match used.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn read_retained_bounded(
    mut pipe: PipeReader,
    dest: &mut Vec<u8>,
    used: &AtomicUsize,
    limit: usize,
    cancel: &CancelSignal,
    pids: &[Pid],
) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        match read_cancellable(&mut pipe, &mut buffer, cancel, None) {
            Ok(ReadStep::Eof | ReadStep::Cancelled) => return Ok(()),
            Ok(ReadStep::Bytes(n)) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if !reserve_output_bytes(used, limit, n) {
                    cancel.cancel();
                    for &pid in pids {
                        let _ = kill_process(pid, Signal::KILL);
                    }
                    return Err(output_limit_error());
                }
                dest.extend_from_slice(buffer.get(..n).unwrap_or_default());
            }
            Err(err) => {
                cancel.cancel();
                for &pid in pids {
                    let _ = kill_process(pid, Signal::KILL);
                }
                return Err(err);
            }
        }
    }
}

/// RAII guard inside [`read_dual_captures_direct`]'s thread scope so spawn errors or panics
/// immediately wake the sibling reader thread and kill child stages before joining.
struct DualCaptureGuard<'a> {
    cancel: &'a CancelSignal,
    pids: &'a [Pid],
    armed: bool,
}

impl Drop for DualCaptureGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
            for &pid in self.pids {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }
}

/// Fast path for no-timeout capture of both stdout and stderr with `tee == false`:
/// reads stdout on the current thread and spawns only one scoped thread for stderr.
fn read_dual_captures_direct(
    stdout_capture: Capture,
    stderr_capture: Capture,
    output: &mut RunOutput,
    output_limit: usize,
    pids: &[Pid],
) -> HostResult<()> {
    io_at_process(nonblocking(&stdout_capture.pipe))?;
    io_at_process(nonblocking(&stderr_capture.pipe))?;
    let cancel = io_at_process(CancelSignal::new())?;
    let used = AtomicUsize::new(0);
    let (stdout_buf, stderr_buf) = (&mut output.stdout, &mut output.stderr);
    let (stdout_res, stderr_res) = thread::scope(|scope| {
        let mut guard = DualCaptureGuard {
            cancel: &cancel,
            pids,
            armed: true,
        };
        let stderr_thread = thread::Builder::new().spawn_scoped(scope, || {
            read_retained_bounded(
                stderr_capture.pipe,
                stderr_buf,
                &used,
                output_limit,
                &cancel,
                pids,
            )
        });
        let stderr_handle = match stderr_thread {
            Ok(handle) => handle,
            Err(err) => return (Err(err), Ok(())),
        };
        let stdout_res = read_retained_bounded(
            stdout_capture.pipe,
            stdout_buf,
            &used,
            output_limit,
            &cancel,
            pids,
        );
        let stderr_res = match stderr_handle.join() {
            Ok(res) => res,
            Err(_) => Err(io::Error::other("Stderr reader thread panicked")),
        };
        if stdout_res.is_ok() && stderr_res.is_ok() {
            guard.armed = false;
        }
        (stdout_res, stderr_res)
    });
    io_at_process(stdout_res)?;
    io_at_process(stderr_res)?;
    Ok(())
}

/// Worker-thread observation sent to the supervisor.
///
/// Each `at` is the instant the worker observed the event. The supervisor can process an
/// event later than that, so deadlines compare these instants and not the processing time.
enum Event {
    Output {
        stream: Stream,
        retain: bool,
        bytes: Vec<u8>,
        at: Instant,
    },
    CaptureClosed {
        at: Instant,
        /// End of the last wait of this capture on a full event channel.
        stalled_until: Option<Instant>,
    },
    StageExited {
        index: usize,
        result: ProcessResult,
    },
    AllStagesExited {
        at: Instant,
    },
    IoError(io::Error),
}

/// Capacity of the bounded event channel between the workers and the supervisor.
const EVENT_CAPACITY: usize = 16;

/// Most queue waits after the deadline while all stages exited in time. The queue and the
/// pipe buffers hold far fewer events, so more waits mean new output after the deadline.
const MAX_BACKLOG_WAITS: usize = 4 * EVENT_CAPACITY;

/// Longest single queue wait after the deadline while all stages exited in time.
const BACKLOG_WAIT: Duration = Duration::from_millis(10);

/// Facts that the workers publish outside the bounded event channel.
///
/// A full channel delays the events that carry these facts. The supervisor reads them at
/// the deadline, so a delay in its own queue cannot change an on-time run into a timeout.
#[derive(Debug, Default)]
struct Progress {
    /// Instant at which the waiter saw the last stage exit.
    exited_at: OnceLock<Instant>,
    /// Capture workers that wait on a full event channel.
    stalled: AtomicUsize,
    /// Capture workers that wait in `poll(2)` on an empty, open pipe.
    idle: AtomicUsize,
}

impl Progress {
    /// Whether all stages exited before the deadline.
    fn exited_by(&self, deadlines: &Deadlines) -> bool {
        self.exited_at
            .get()
            .is_some_and(|&at| !deadlines.expired_at(at))
    }

    /// Whether a capture that is still open waits on this run's own queue, not on its pipe.
    ///
    /// Each of the `open` capture workers is idle in `poll(2)`, stalled on a full channel,
    /// or busy between a read and a send. Only idle workers wait on their pipes.
    fn backlogged(&self, open: usize) -> bool {
        self.stalled.load(Ordering::Acquire) > 0 || self.idle.load(Ordering::Acquire) < open
    }
}

/// Send `event`, and count the wait in `stalled` when the channel is full.
///
/// Return the instant at which a wait ended, or `Err` when the supervisor is gone.
fn send_tracked(
    sender: &SyncSender<Event>,
    event: Event,
    stalled: &AtomicUsize,
) -> Result<Option<Instant>, ()> {
    match sender.try_send(event) {
        Ok(()) => Ok(None),
        Err(TrySendError::Full(event)) => {
            stalled.fetch_add(1, Ordering::AcqRel);
            let sent = sender.send(event);
            stalled.fetch_sub(1, Ordering::AcqRel);
            sent.map(|()| Some(Instant::now())).map_err(|_| ())
        }
        Err(TrySendError::Disconnected(_)) => Err(()),
    }
}

fn capture_output(
    mut capture: Capture,
    cancel: &CancelSignal,
    progress: &Progress,
    sender: SyncSender<Event>,
) {
    let mut buffer = [0u8; 8192];
    let mut stalled_until = None;
    loop {
        match read_cancellable(&mut capture.pipe, &mut buffer, cancel, Some(&progress.idle)) {
            Ok(ReadStep::Eof) => {
                let at = Instant::now();
                let _ = sender.send(Event::CaptureClosed { at, stalled_until });
                return;
            }
            Ok(ReadStep::Cancelled) => return,
            Ok(ReadStep::Bytes(n)) => {
                let at = Instant::now();
                let Some(bytes) = buffer.get(..n) else {
                    let _ =
                        sender.send(Event::IoError(io::Error::other("Invalid pipe read length")));
                    return;
                };
                let event = Event::Output {
                    stream: capture.stream,
                    retain: capture.retain,
                    bytes: bytes.to_vec(),
                    at,
                };
                match send_tracked(&sender, event, &progress.stalled) {
                    Ok(Some(end)) => stalled_until = Some(end),
                    Ok(None) => {}
                    Err(()) => return,
                }
            }
            Err(err) => {
                let _ = sender.send(Event::IoError(err));
                return;
            }
        }
    }
}

fn wait_stages(
    pids: Vec<(usize, Pid)>,
    cancel: &CancelSignal,
    progress: &Progress,
    sender: SyncSender<Event>,
) {
    // Wait for every stage before the first send: a send on a full channel blocks, and it
    // must not delay the observation of a later exit.
    let mut exits = Vec::with_capacity(pids.len());
    let mut exited_at = Instant::now();
    for (index, pid) in pids {
        let mut backoff = Duration::from_millis(1);
        let result = loop {
            if cancel.is_cancelled() {
                return;
            }
            match wait_pid_nowait(pid) {
                Ok(Some(result)) => {
                    exited_at = Instant::now();
                    break result;
                }
                Ok(None) => {
                    // On Linux, `waitid(WEXITED | WNOWAIT)` can leave a `CLD_TRAPPED` stop
                    // pending; back off on the cancel pipe instead of spinning at 100% CPU.
                    if cancel.wait_timeout(backoff) {
                        return;
                    }
                    backoff = (backoff * 2).min(Duration::from_millis(10));
                }
                Err(Errno::CHILD) => return,
                Err(err) => {
                    let _ = sender.send(Event::IoError(err.into()));
                    return;
                }
            }
        };
        exits.push((index, result));
    }
    let _ = progress.exited_at.set(exited_at);
    for (index, result) in exits {
        if sender.send(Event::StageExited { index, result }).is_err() {
            return;
        }
    }
    let _ = sender.send(Event::AllStagesExited { at: exited_at });
}

/// Deadline state of one supervised run, measured from the instant the run started.
///
/// A precise timer fires at the deadline. The supervisor can wake late, and events that
/// happened after the deadline can then wait in the queue. Each event therefore carries the
/// instant its worker observed it, and this type compares those instants with the deadline.
#[derive(Debug)]
struct Deadlines {
    start: Instant,
    /// Soft limit (`timeout`, `TIMEOUT_AFTER_MATCH`, or the graceful-stop grace period).
    time_limit: Option<Duration>,
    /// Limit that no restart of the soft limit can extend.
    hard_limit: Option<Duration>,
    /// Instant at which all stages exited.
    exited_at: Option<Instant>,
    /// Instant at which each capture closed, with the end of its last wait on a full channel.
    closed: Vec<(Instant, Option<Instant>)>,
}

impl Deadlines {
    fn new(start: Instant, time_limit: Option<Duration>, hard_limit: Option<Duration>) -> Self {
        Self {
            start,
            time_limit,
            hard_limit,
            exited_at: None,
            closed: Vec::new(),
        }
    }

    fn limit(&self) -> Option<Duration> {
        match (self.time_limit, self.hard_limit) {
            (Some(base), Some(hard)) => Some(base.min(hard)),
            (base, hard) => base.or(hard),
        }
    }

    /// Time left before the deadline, measured now.
    fn remaining(&self) -> Option<Duration> {
        self.limit()
            .map(|limit| limit.saturating_sub(self.start.elapsed()))
    }

    /// Whether the deadline had already passed at `at`.
    fn expired_at(&self, at: Instant) -> bool {
        self.limit()
            .is_some_and(|limit| at.saturating_duration_since(self.start) >= limit)
    }

    /// Restart the soft limit so that it expires `delay` after `at`.
    fn restart(&mut self, at: Instant, delay: Duration) {
        self.time_limit = Some(
            at.saturating_duration_since(self.start)
                .saturating_add(delay),
        );
    }

    /// Record that all stages exited at `at`.
    fn exit(&mut self, at: Instant) {
        self.exited_at = Some(at);
    }

    /// Record that a capture closed at `at` after a wait on a full channel that ended at
    /// `stalled_until`.
    fn close(&mut self, at: Instant, stalled_until: Option<Instant>) {
        self.closed.push((at, stalled_until));
    }

    /// Whether the run finished at or after the deadline, so that the deadline came first.
    ///
    /// The exit instant is exact. A close instant counts only when its worker was not
    /// waiting on this run's own full channel at the deadline: such a wait, and not the
    /// child, can delay the end of file.
    fn finished_late(&self) -> bool {
        self.exited_at.is_some_and(|at| self.expired_at(at))
            || self.closed.iter().any(|&(at, stalled_until)| {
                self.expired_at(at) && !stalled_until.is_some_and(|end| self.expired_at(end))
            })
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_supervised_event(
    event: Event,
    req: &RunRequest,
    pipeline: &mut Pipeline,
    output: &mut RunOutput,
    output_limit: usize,
    on_output: &mut dyn FnMut(Stream, &[u8]),
    update: Option<&mut crate::DeadlineUpdate<'_>>,
    timeout_signal: Option<TimeoutSignal>,
    deadlines: &mut Deadlines,
    active_captures: &mut usize,
    done: &mut bool,
) -> HostResult<()> {
    match event {
        Event::Output {
            stream,
            retain,
            bytes,
            at,
        } => {
            if !retain {
                on_output(stream, &bytes);
            } else {
                if output
                    .stdout
                    .len()
                    .saturating_add(output.stderr.len())
                    .saturating_add(bytes.len())
                    > output_limit
                {
                    return io_at_process(Err(output_limit_error()));
                }
                match stream {
                    Stream::Stdout => output.stdout.extend_from_slice(&bytes),
                    Stream::Stderr => output.stderr.extend_from_slice(&bytes),
                }
                if req.tee {
                    on_output(stream, &bytes);
                }
            }
            // Output read after the deadline cannot restart it: the deadline came first.
            if timeout_signal.is_none()
                && !deadlines.expired_at(at)
                && let Some(delay) = update.and_then(|update| update(stream, &bytes))
            {
                deadlines.restart(at, delay);
            }
        }
        Event::CaptureClosed { at, stalled_until } => {
            *active_captures = active_captures.saturating_sub(1);
            deadlines.close(at, stalled_until);
        }
        Event::StageExited { index, result } => {
            if let Some(stage) = pipeline.stages.get_mut(index)
                && stage.result.is_none()
            {
                stage.result = Some(result);
            }
        }
        Event::AllStagesExited { at } => {
            *done = true;
            deadlines.exit(at);
        }
        Event::IoError(err) => return io_at_process(Err(err)),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn drain_queued_events(
    rx: &mpsc::Receiver<Event>,
    max_events: usize,
    req: &RunRequest,
    pipeline: &mut Pipeline,
    output: &mut RunOutput,
    output_limit: usize,
    on_output: &mut dyn FnMut(Stream, &[u8]),
    mut update: Option<&mut crate::DeadlineUpdate<'_>>,
    timeout_signal: Option<TimeoutSignal>,
    deadlines: &mut Deadlines,
    active_captures: &mut usize,
    done: &mut bool,
    disconnected: &mut bool,
) -> HostResult<()> {
    for _ in 0..max_events {
        match rx.try_recv() {
            Ok(event) => apply_supervised_event(
                event,
                req,
                pipeline,
                output,
                output_limit,
                on_output,
                update.as_deref_mut(),
                timeout_signal,
                deadlines,
                active_captures,
                done,
            )?,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                *disconnected = true;
                break;
            }
        }
    }
    Ok(())
}

fn drain_pending_io_error(rx: &mpsc::Receiver<Event>) -> HostResult<()> {
    while let Ok(event) = rx.try_recv() {
        if let Event::IoError(err) = event {
            return io_at_process(Err(err));
        }
    }
    Ok(())
}

/// RAII guard inside [`run_supervised`]'s thread scope so any error, timeout, or callback panic
/// cancels worker polls, kills child stages when armed, and drops `rx` before scoped threads join.
struct SupervisedGuard<'a> {
    cancel: &'a CancelSignal,
    pipeline: &'a mut Pipeline,
    rx: mpsc::Receiver<Event>,
    kill_on_drop: bool,
}

impl Drop for SupervisedGuard<'_> {
    fn drop(&mut self) {
        self.cancel.cancel();
        if self.kill_on_drop {
            self.pipeline.kill_all();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_supervised(
    req: &RunRequest,
    pipeline: &mut Pipeline,
    captures: Vec<Capture>,
    feed: Option<Feed<'_>>,
    mut graceful: Option<GracefulTimeout>,
    output_limit: usize,
    on_output: &mut dyn FnMut(Stream, &[u8]),
    hard_limit: Option<Duration>,
    mut update: Option<&mut crate::DeadlineUpdate<'_>>,
    start: Instant,
) -> HostResult<crate::ControlledOutput> {
    /// Maximum number of queued channel events drained per loop iteration before re-checking
    /// deadlines (2x channel capacity so all already-queued events are drained without starving
    /// deadline enforcement under continuous streaming output).
    const MAX_DRAIN_PER_TICK: usize = 32;

    for capture in &captures {
        io_at_process(nonblocking(&capture.pipe))?;
    }
    let cancel = io_at_process(CancelSignal::new())?;
    let progress = Progress::default();

    let mut output = RunOutput::default();
    let mut deadlines = Deadlines::new(start, req.timeout, hard_limit);
    let mut timeout_signal = None;
    let mut graceful_exit = false;
    let live_pids = if pipeline.grouped {
        pipeline.live_pids()
    } else {
        Vec::new()
    };
    let mut done = !pipeline.grouped || live_pids.is_empty();

    let scope_result: HostResult<()> = thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(EVENT_CAPACITY);
        let mut guard = SupervisedGuard {
            cancel: &cancel,
            pipeline,
            rx,
            kill_on_drop: true,
        };
        let mut active_captures = captures.len();
        let mut spawn_err: Option<HostError> = None;

        for capture in captures {
            let sender = tx.clone();
            let cancel_ref = &cancel;
            let progress_ref = &progress;
            if let Err(err) = thread::Builder::new().spawn_scoped(scope, move || {
                capture_output(capture, cancel_ref, progress_ref, sender)
            }) {
                spawn_err = Some(HostError::from_io(err, None));
                break;
            }
        }
        let feed_handle = if spawn_err.is_none() {
            match feed
                .map(|input| {
                    let sender = tx.clone();
                    let cancel_ref = &cancel;
                    thread::Builder::new()
                        .spawn_scoped(scope, move || write_cancellable(input, cancel_ref, sender))
                })
                .transpose()
            {
                Ok(handle) => handle,
                Err(err) => {
                    spawn_err = Some(HostError::from_io(err, None));
                    None
                }
            }
        } else {
            None
        };
        if spawn_err.is_none() && !live_pids.is_empty() {
            let sender = tx.clone();
            let cancel_ref = &cancel;
            let progress_ref = &progress;
            if let Err(err) = thread::Builder::new().spawn_scoped(scope, move || {
                wait_stages(live_pids, cancel_ref, progress_ref, sender)
            }) {
                spawn_err = Some(HostError::from_io(err, None));
            }
        }
        drop(tx);

        if let Some(err) = spawn_err {
            return Err(err);
        }

        if !guard.pipeline.grouped && active_captures == 0 {
            // No timeout and no capture pipes: let the stdin feed finish naturally while waiting
            // for all stages to exit before cancelling any leftover stdin holder.
            io_at_process(guard.pipeline.wait_all())?;
            drain_pending_io_error(&guard.rx)?;
            guard.kill_on_drop = false;
            return Ok(());
        }

        let mut disconnected = false;
        let mut backlog_waits = 0;
        loop {
            // Drain immediately available events before checking completion or deadline expiry
            // so an output chunk that arrived before the deadline can still restart it. Events
            // carry the instant they happened, so draining cannot make a late exit look on time.
            drain_queued_events(
                &guard.rx,
                MAX_DRAIN_PER_TICK,
                req,
                guard.pipeline,
                &mut output,
                output_limit,
                on_output,
                update.as_deref_mut(),
                timeout_signal,
                &mut deadlines,
                &mut active_captures,
                &mut done,
                &mut disconnected,
            )?;

            if done && active_captures == 0 {
                if deadlines.finished_late() {
                    // The run ended after the deadline, so the deadline fired first.
                    if let Some(last) = guard
                        .pipeline
                        .stages
                        .iter_mut()
                        .rfind(|stage| stage.child.is_some())
                    {
                        last.result = Some(ProcessResult::TimedOut);
                    }
                    break;
                }
                if !guard.pipeline.grouped {
                    // Captures reached EOF without a deadline; stages may still be reading stdin.
                    // Wait for stages to finish before dropping `guard` cancels the feed thread.
                    io_at_process(guard.pipeline.wait_all())?;
                    drain_pending_io_error(&guard.rx)?;
                    guard.kill_on_drop = false;
                } else {
                    graceful_exit = timeout_signal.is_some();
                    guard.kill_on_drop = graceful_exit
                        || feed_handle
                            .as_ref()
                            .is_some_and(|handle| !handle.is_finished());
                }
                break;
            }

            if disconnected {
                if !guard.pipeline.grouped {
                    io_at_process(guard.pipeline.wait_all())?;
                    guard.kill_on_drop = false;
                } else {
                    done |= io_at_process(guard.pipeline.collect_status())?;
                    if done {
                        guard.kill_on_drop = false;
                    }
                }
                break;
            }

            let remaining = deadlines.remaining();
            if remaining == Some(Duration::ZERO) {
                // Final bounded drain before signaling or killing so an already-queued output
                // chunk (restarting the deadline) or stage exit is never lost.
                drain_queued_events(
                    &guard.rx,
                    MAX_DRAIN_PER_TICK,
                    req,
                    guard.pipeline,
                    &mut output,
                    output_limit,
                    on_output,
                    update.as_deref_mut(),
                    timeout_signal,
                    &mut deadlines,
                    &mut active_captures,
                    &mut done,
                    &mut disconnected,
                )?;
                if (done && active_captures == 0) || deadlines.remaining() != Some(Duration::ZERO) {
                    continue;
                }
                // All stages exited in time, and only this run's own queue still holds the
                // exit event or keeps a capture open. Process the queue before deciding,
                // within a bound: a detached process that keeps writing also keeps it busy.
                if backlog_waits < MAX_BACKLOG_WAITS
                    && progress.exited_by(&deadlines)
                    && (!done || progress.backlogged(active_captures))
                {
                    backlog_waits += 1;
                    match guard.rx.recv_timeout(BACKLOG_WAIT) {
                        Ok(event) => apply_supervised_event(
                            event,
                            req,
                            guard.pipeline,
                            &mut output,
                            output_limit,
                            on_output,
                            update.as_deref_mut(),
                            timeout_signal,
                            &mut deadlines,
                            &mut active_captures,
                            &mut done,
                        )?,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => disconnected = true,
                    }
                    continue;
                }
                if guard.pipeline.grouped {
                    done |= io_at_process(guard.pipeline.collect_status())?;
                }
                if let Some(timeout) = graceful
                    .take()
                    .filter(|_| !done && !hard_limit.is_some_and(|hard| start.elapsed() >= hard))
                {
                    guard.pipeline.signal(timeout.signal);
                    timeout_signal = Some(timeout.signal);
                    deadlines.restart(Instant::now(), timeout.grace);
                    continue;
                }
                if done
                    && let Some(last) = guard
                        .pipeline
                        .stages
                        .iter_mut()
                        .rfind(|stage| stage.child.is_some())
                {
                    last.result = Some(ProcessResult::TimedOut);
                }
                break;
            }

            let received = match remaining {
                Some(timeout) => guard.rx.recv_timeout(timeout),
                None => guard.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(event) => apply_supervised_event(
                    event,
                    req,
                    guard.pipeline,
                    &mut output,
                    output_limit,
                    on_output,
                    update.as_deref_mut(),
                    timeout_signal,
                    &mut deadlines,
                    &mut active_captures,
                    &mut done,
                )?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !guard.pipeline.grouped {
                        io_at_process(guard.pipeline.wait_all())?;
                        guard.kill_on_drop = false;
                    } else {
                        done |= io_at_process(guard.pipeline.collect_status())?;
                        if done {
                            guard.kill_on_drop = false;
                        }
                    }
                    break;
                }
            }
        }
        Ok(())
    });

    scope_result?;
    if pipeline.grouped {
        pipeline.reap();
    } else {
        io_at_process(pipeline.wait_all())?;
    }

    output.results = std::mem::take(&mut pipeline.stages)
        .into_iter()
        .map(|stage| {
            if timeout_signal.is_some() {
                ProcessResult::TimedOut
            } else {
                stage.result.unwrap_or(ProcessResult::TimedOut)
            }
        })
        .collect();
    Ok(crate::ControlledOutput {
        output,
        timeout_signal: timeout_signal.filter(|_| graceful_exit),
    })
}

pub(in crate::native) fn run_pipeline(
    req: &RunRequest,
    graceful: Option<GracefulTimeout>,
    output_limit: usize,
    on_output: &mut dyn FnMut(Stream, &[u8]),
    hard_limit: Option<Duration>,
    update: Option<&mut crate::DeadlineUpdate<'_>>,
) -> HostResult<crate::ControlledOutput> {
    let start = Instant::now();
    let (input, mut feed) =
        process_input(&req.stdin, req.timeout.is_some() || hard_limit.is_some())?;
    let mut captures = Vec::new();
    let mut stdout = destination(&req.stdout, Stream::Stdout, &mut captures)?;
    let stderr = if req.stderr == Output::SharedWithStdout {
        if matches!(stdout, Destination::Inherit) {
            stdout = Destination::Fd(io_at_process(io::stdout().as_fd().try_clone_to_owned())?);
        }
        None
    } else {
        Some(destination(&req.stderr, Stream::Stderr, &mut captures)?)
    };
    let mut pipeline = Pipeline {
        stages: Vec::new(),
        grouped: req.timeout.is_some() || hard_limit.is_some() || update.is_some(),
    };
    let spawn_deadlines = Deadlines::new(start, req.timeout, hard_limit);
    spawn_pipeline(req, input, stdout, stderr, &mut pipeline, &spawn_deadlines)?;
    io_at_process(try_drain_feed_inline(&mut feed))?;

    // Fast path for the common no-timeout case: avoid waiter thread and channel overhead.
    if !pipeline.grouped && feed.is_none() {
        let mut output = RunOutput::default();
        match captures.len() {
            0 => {
                io_at_process(pipeline.wait_all())?;
                output.results = std::mem::take(&mut pipeline.stages)
                    .into_iter()
                    .map(|stage| stage.result.unwrap_or(ProcessResult::TimedOut))
                    .collect();
                return Ok(crate::ControlledOutput {
                    output,
                    timeout_signal: None,
                });
            }
            1 => {
                if let Some(capture) = captures.pop() {
                    io_at_process(read_single_capture(
                        capture,
                        &mut output,
                        req.tee,
                        output_limit,
                        on_output,
                    ))?;
                }
                io_at_process(pipeline.wait_all())?;
                output.results = std::mem::take(&mut pipeline.stages)
                    .into_iter()
                    .map(|stage| stage.result.unwrap_or(ProcessResult::TimedOut))
                    .collect();
                return Ok(crate::ControlledOutput {
                    output,
                    timeout_signal: None,
                });
            }
            2 if !req.tee && captures.iter().all(|capture| capture.retain) => {
                let mut iter = captures.into_iter();
                if let (Some(first), Some(second)) = (iter.next(), iter.next()) {
                    let pids = pipeline.all_pids();
                    read_dual_captures_direct(first, second, &mut output, output_limit, &pids)?;
                }
                io_at_process(pipeline.wait_all())?;
                output.results = std::mem::take(&mut pipeline.stages)
                    .into_iter()
                    .map(|stage| stage.result.unwrap_or(ProcessResult::TimedOut))
                    .collect();
                return Ok(crate::ControlledOutput {
                    output,
                    timeout_signal: None,
                });
            }
            _ => {}
        }
    }

    run_supervised(
        req,
        &mut pipeline,
        captures,
        feed,
        graceful,
        output_limit,
        on_output,
        hard_limit,
        update,
        start,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::CommandSpec;

    const MATCH_DELAY: Duration = Duration::from_millis(100);

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    fn request(pipeline: Vec<CommandSpec>) -> RunRequest {
        RunRequest {
            pipeline,
            cwd: PathBuf::from("/"),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: false,
            default_error_mode: false,
        }
    }

    fn output(text: &str, at: Instant) -> Event {
        Event::Output {
            stream: Stream::Stdout,
            retain: true,
            bytes: text.as_bytes().to_vec(),
            at,
        }
    }

    fn closed(at: Instant, stalled_until: Option<Instant>) -> Event {
        Event::CaptureClosed { at, stalled_until }
    }

    struct Applied {
        deadlines: Deadlines,
        active_captures: usize,
        done: bool,
        matched: bool,
    }

    /// Apply `events` in processing order, as a supervisor that woke late would, with a
    /// `TIMEOUT_AFTER_MATCH`-style update that restarts the deadline on `Test started`.
    fn apply(start: Instant, time_limit: Option<Duration>, events: Vec<Event>) -> Applied {
        let req = request(Vec::new());
        let mut pipeline = Pipeline {
            stages: Vec::new(),
            grouped: true,
        };
        let mut run_output = RunOutput::default();
        let mut deadlines = Deadlines::new(start, time_limit, Some(Duration::from_secs(60)));
        let mut active_captures = 2;
        let mut done = false;
        let mut matched = false;
        let mut update = |_: Stream, bytes: &[u8]| {
            (!matched && bytes.starts_with(b"Test started")).then(|| {
                matched = true;
                MATCH_DELAY
            })
        };
        for event in events {
            apply_supervised_event(
                event,
                &req,
                &mut pipeline,
                &mut run_output,
                usize::MAX,
                &mut |_, _| {},
                Some(&mut update),
                None,
                &mut deadlines,
                &mut active_captures,
                &mut done,
            )
            .expect("event applies");
        }
        Applied {
            deadlines,
            active_captures,
            done,
            matched,
        }
    }

    /// Events of a run whose match at 10 ms sets the deadline to 110 ms.
    fn matched_run(start: Instant, closes: [Event; 2], exited: u64) -> Applied {
        let [first, second] = closes;
        apply(
            start,
            None,
            vec![
                output("Test started\n", after(start, 10)),
                first,
                second,
                Event::AllStagesExited {
                    at: after(start, exited),
                },
            ],
        )
    }

    #[test]
    fn exit_after_a_tight_match_deadline_is_late_even_when_processed_before_the_check() {
        let start = Instant::now();
        let applied = matched_run(
            start,
            [
                closed(after(start, 113), None),
                closed(after(start, 113), None),
            ],
            114,
        );
        assert!(applied.matched);
        // The deadline starts when the match was read, not when the supervisor processed it.
        assert_eq!(
            applied.deadlines.time_limit,
            Some(Duration::from_millis(110))
        );
        assert!(applied.done);
        assert_eq!(applied.active_captures, 0);
        assert!(applied.deadlines.finished_late());
    }

    #[test]
    fn exit_before_a_tight_match_deadline_is_on_time_even_when_processed_late() {
        let start = Instant::now();
        let applied = matched_run(
            start,
            [
                closed(after(start, 105), None),
                closed(after(start, 105), None),
            ],
            106,
        );
        assert!(applied.done);
        assert_eq!(applied.active_captures, 0);
        assert!(!applied.deadlines.finished_late());
    }

    #[test]
    fn exit_after_the_deadline_is_late_when_the_captures_closed_before_it() {
        let start = Instant::now();
        let applied = matched_run(
            start,
            [
                closed(after(start, 50), None),
                closed(after(start, 50), None),
            ],
            111,
        );
        assert!(applied.deadlines.finished_late());
    }

    #[test]
    fn close_delayed_by_a_full_channel_is_on_time_when_the_stages_exited_in_time() {
        let start = Instant::now();
        // The capture waited on the full channel until 115 ms, so its end of file at 120 ms
        // says nothing about the child, which exited at 60 ms.
        let applied = matched_run(
            start,
            [
                closed(after(start, 60), None),
                closed(after(start, 120), Some(after(start, 115))),
            ],
            60,
        );
        assert!(applied.done);
        assert!(!applied.deadlines.finished_late());
    }

    #[test]
    fn close_after_the_deadline_is_late_when_its_last_channel_wait_ended_before_it() {
        let start = Instant::now();
        // A pipe that stays open after a wait that ended at 40 ms is held by a process.
        let applied = matched_run(
            start,
            [
                closed(after(start, 60), None),
                closed(after(start, 120), Some(after(start, 40))),
            ],
            60,
        );
        assert!(applied.deadlines.finished_late());
    }

    #[test]
    fn output_read_after_the_deadline_cannot_restart_it() {
        let start = Instant::now();
        let base = Duration::from_millis(50);
        let applied = apply(
            start,
            Some(base),
            vec![
                output("Test started\n", after(start, 60)),
                closed(after(start, 70), None),
            ],
        );
        assert!(!applied.matched);
        assert_eq!(applied.deadlines.time_limit, Some(base));
        assert!(applied.deadlines.finished_late());
    }

    #[test]
    fn hard_limit_caps_a_restarted_deadline() {
        let start = Instant::now();
        let mut deadlines = Deadlines::new(start, None, Some(Duration::from_millis(30)));
        deadlines.restart(after(start, 10), MATCH_DELAY);
        assert!(!deadlines.expired_at(after(start, 29)));
        assert!(deadlines.expired_at(after(start, 30)));
    }

    #[test]
    fn only_idle_capture_workers_wait_on_their_pipes() {
        let progress = Progress::default();
        // Two open captures: one worker is busy between a read and a send.
        progress.idle.store(1, Ordering::Release);
        assert!(progress.backlogged(2));
        // Both workers wait in `poll(2)`: something outside this run holds the pipes.
        progress.idle.store(2, Ordering::Release);
        assert!(!progress.backlogged(2));
        // A worker waits on the full channel.
        progress.stalled.store(1, Ordering::Release);
        assert!(progress.backlogged(2));
    }

    #[test]
    fn stage_exit_counts_against_the_deadline_that_applies() {
        let start = Instant::now();
        let deadlines = Deadlines::new(start, Some(Duration::from_millis(50)), None);
        let progress = Progress::default();
        assert!(!progress.exited_by(&deadlines));
        progress
            .exited_at
            .set(after(start, 40))
            .expect("first exit");
        assert!(progress.exited_by(&deadlines));
        let late = Progress::default();
        late.exited_at.set(after(start, 50)).expect("first exit");
        assert!(!late.exited_by(&deadlines));
    }

    fn shell(script: &str) -> CommandSpec {
        CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }
    }

    fn run_with_match_timeout(script: &str) -> ProcessResult {
        let req = request(vec![shell(script)]);
        let mut matched = false;
        let mut update = |_: Stream, bytes: &[u8]| {
            (!matched && bytes.windows(5).any(|window| window == b"ready")).then(|| {
                matched = true;
                MATCH_DELAY
            })
        };
        let controlled = run_pipeline(
            &req,
            None,
            usize::MAX,
            &mut |_, _| {},
            Some(Duration::from_secs(30)),
            Some(&mut update),
        )
        .expect("process runs");
        assert!(matched);
        let [result] = controlled.output.results.as_slice() else {
            panic!("one stage: {:?}", controlled.output.results);
        };
        result.clone()
    }

    #[test]
    fn expired_hard_limit_starts_no_pipeline_stage() {
        let marker = std::env::temp_dir().join(format!(
            "rcmake-hard-limit-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let touch = format!("echo started > '{}'", marker.display());
        let req = request(vec![shell(&touch), shell(&touch)]);
        let controlled = run_pipeline(
            &req,
            None,
            usize::MAX,
            &mut |_, _| {},
            Some(Duration::ZERO),
            None,
        )
        .expect("the pipeline reports its stages");
        assert_eq!(
            controlled.output.results,
            [ProcessResult::TimedOut, ProcessResult::TimedOut]
        );
        assert!(!marker.exists(), "no stage may start after the hard limit");
    }

    #[test]
    fn match_timeout_stops_a_process_that_outlives_it() {
        assert_eq!(
            run_with_match_timeout("echo ready; exec /bin/sleep 5"),
            ProcessResult::TimedOut
        );
    }

    #[test]
    fn match_timeout_keeps_the_exit_of_a_process_that_ends_first() {
        assert_eq!(
            run_with_match_timeout("echo ready; exit 3"),
            ProcessResult::Exited(3)
        );
    }

    #[test]
    fn output_burst_queued_behind_a_slow_supervisor_is_not_a_false_timeout() {
        // The child writes many small lines and exits at once, well before the deadline.
        // The supervisor is busy for three deadlines on the first chunk, so the channel
        // fills and the capture worker reaches end of file only after the deadline.
        let mut req = request(vec![shell(
            "i=0; while [ $i -lt 500 ]; do echo line; i=$((i+1)); done; exit 4",
        )]);
        req.timeout = Some(Duration::from_millis(250));
        let mut first = true;
        let mut update = |_: Stream, _: &[u8]| {
            if first {
                first = false;
                thread::sleep(Duration::from_millis(750));
            }
            None
        };
        let controlled = run_pipeline(
            &req,
            None,
            usize::MAX,
            &mut |_, _| {},
            None,
            Some(&mut update),
        )
        .expect("process runs");
        assert_eq!(controlled.output.results, [ProcessResult::Exited(4)]);
        assert_eq!(controlled.output.stdout.len(), 500 * "line\n".len());
    }
}

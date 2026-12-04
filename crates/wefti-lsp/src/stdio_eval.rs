use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use wefti_host::{Follow, Host, native::NativeHost};
use wefti_json::Value;
use wefti_lsp::{
    RequestId, RpcMessage, Server,
    build_context::BuildContext,
    compdb_sync::{self, SaveTrigger},
    eval_provider::{EvalSemanticProvider, RefreshStatus},
};

enum Event {
    Message(RpcMessage),
    ParseError(RpcMessage),
    FrameError,
    InputError(io::Error),
    EndOfInput,
    SnapshotReady,
    PackageTraceChanged,
    Log(String),
}

const EDIT_DEBOUNCE: Duration = Duration::from_millis(250);
const DISK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// State that the main loop shares with the evaluation worker.
#[derive(Default)]
struct Shared {
    context: Option<BuildContext>,
    package_traces: Arc<[PathBuf]>,
    trigger: SaveTrigger,
}

struct Worker {
    provider: Arc<EvalSemanticProvider>,
    host: Arc<dyn Host>,
    refresh: mpsc::SyncSender<()>,
    shared: Arc<Mutex<Shared>>,
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write `compile_commands.json` if a save is due and return a log line.
fn sync_compile_commands(
    host: &dyn Host,
    provider: &EvalSemanticProvider,
    shared: &Mutex<Shared>,
) -> Option<String> {
    let context = {
        let mut state = lock(shared);
        if !state.trigger.take_due(host.monotonic()) {
            return None;
        }
        state.context.clone()?
    };
    let outcome = provider
        .snapshots()
        .with_latest_result(|result, fresh| compdb_sync::sync(host, &context, result, fresh))?;
    outcome.message(&context.build_dir.join("compile_commands.json"))
}

impl Worker {
    fn start(
        provider: Arc<EvalSemanticProvider>,
        host: Arc<dyn Host>,
        context: Option<BuildContext>,
        events: mpsc::SyncSender<Event>,
    ) -> io::Result<Self> {
        let (refresh, work) = mpsc::sync_channel(1);
        let evaluator = Arc::clone(&provider);
        let shared = Arc::new(Mutex::new(Shared {
            context,
            ..Shared::default()
        }));
        let state = Arc::clone(&shared);
        let worker_host = Arc::clone(&host);
        thread::Builder::new()
            .name("wefti-lsp-eval".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                wefti_api::stack_guard::with_budget(24 * 1024 * 1024, || {
                    let mut trace_stamps = BTreeMap::new();
                    loop {
                        let wait = lock(&state)
                            .trigger
                            .wait(host.monotonic())
                            .map_or(DISK_POLL_INTERVAL, |wait| wait.min(DISK_POLL_INTERVAL));
                        match work.recv_timeout(wait) {
                            // Coalesce a burst of edits. A due save or a disk
                            // poll does not wait for more edits.
                            Ok(()) => loop {
                                match work.recv_timeout(EDIT_DEBOUNCE) {
                                    Ok(()) => continue,
                                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                                }
                            },
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                evaluator.snapshots().check_disk_inputs();
                                let paths = Arc::clone(&lock(&state).package_traces);
                                let current = paths
                                    .iter()
                                    .map(|path| {
                                        let stamp =
                                            host.metadata(path, Follow::Yes).ok().map(|file| {
                                                (
                                                    file.dev, file.ino, file.len, file.mtime,
                                                    file.ctime, file.kind,
                                                )
                                            });
                                        (path.clone(), stamp)
                                    })
                                    .collect();
                                if trace_stamps != current {
                                    trace_stamps = current;
                                    if events.send(Event::PackageTraceChanged).is_err() {
                                        break;
                                    }
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                        let result = evaluator.snapshots().refresh_once();
                        if !matches!(
                            result,
                            Ok(RefreshStatus::Busy) | Err(wefti_api::ApiError::Cancelled)
                        ) && let Some(line) =
                            sync_compile_commands(host.as_ref(), &evaluator, &state)
                            && events.send(Event::Log(line)).is_err()
                        {
                            break;
                        }
                        if matches!(
                            result,
                            Ok(RefreshStatus::Busy | RefreshStatus::UpToDate)
                                | Err(wefti_api::ApiError::Cancelled)
                        ) {
                            continue;
                        }
                        if events.send(Event::SnapshotReady).is_err() {
                            break;
                        }
                    }
                })
            })?;
        Ok(Self {
            provider,
            host: worker_host,
            refresh,
            shared,
        })
    }

    fn wake(&self) {
        let _ = self.refresh.try_send(());
    }

    fn set_context(&self, context: Option<BuildContext>) {
        lock(&self.shared).context = context;
    }

    fn watch_package_traces(&self, paths: Vec<PathBuf>) {
        lock(&self.shared).package_traces = paths.into();
    }

    fn note_save(&self) {
        lock(&self.shared).trigger.note_save(self.host.monotonic());
        self.wake();
    }

    /// Cancel a pending save sync, because a buffer now has text that is not saved.
    fn cancel_save(&self) {
        lock(&self.shared).trigger.cancel();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.provider.snapshots().cancel();
    }
}

pub(super) fn serve() -> io::Result<ExitCode> {
    let host: Arc<NativeHost> = Arc::new(NativeHost::new().map_err(io::Error::other)?);
    let shared_host: Arc<dyn Host> = host.clone();
    let mut server = Server::new(host.as_ref());
    let mut worker: Option<Worker> = None;
    let (sender, events) = mpsc::sync_channel(8);
    let input = sender.clone();
    thread::Builder::new()
        .name("wefti-lsp-input".to_owned())
        .spawn(move || {
            let mut stream = io::stdin().lock();
            loop {
                let event = match wefti_lsp::rpc::read_frame(&mut stream) {
                    Ok(Some(body)) => match RpcMessage::decode(&body) {
                        Ok(message) => Event::Message(message),
                        Err(error) => Event::ParseError(error),
                    },
                    Ok(None) => Event::EndOfInput,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        Event::FrameError
                    }
                    Err(error) => Event::InputError(error),
                };
                let done = !matches!(event, Event::Message(_) | Event::ParseError(_));
                if input.send(event).is_err() || done {
                    break;
                }
            }
        })?;

    let mut output = io::stdout().lock();
    while let Ok(event) = events.recv() {
        match event {
            Event::Message(message) => {
                let initialized = matches!(&message, RpcMessage::Call { method, id: None, .. }
                    if method == "initialized");
                let saved_listfile = server.saves_workspace_listfile(&message);
                let edited = matches!(&message, RpcMessage::Call { method, id: None, .. }
                    if method == "textDocument/didChange");
                let build_input = server.changes_build_input(&message);
                let (initialize, refresh, disk_change) = match &message {
                    RpcMessage::Call {
                        method,
                        id: Some(_),
                        ..
                    } => (method == "initialize", false, false),
                    RpcMessage::Call {
                        method, id: None, ..
                    } => {
                        let disk_change = method == "workspace/didChangeWatchedFiles";
                        (
                            false,
                            disk_change
                                || matches!(
                                    method.as_str(),
                                    "textDocument/didOpen"
                                        | "textDocument/didChange"
                                        | "textDocument/didSave"
                                        | "textDocument/didClose"
                                ),
                            disk_change,
                        )
                    }
                    _ => (false, false, false),
                };
                if disk_change && let Some(worker) = &worker {
                    worker.provider.snapshots().invalidate();
                }
                // Cancel before the server applies the edit, so that a sync
                // never sees the text that is not saved.
                if edited && let Some(worker) = &worker {
                    worker.cancel_save();
                }
                for response in server.handle(message) {
                    super::send(&mut output, response)?;
                }
                if initialize
                    && worker.is_none()
                    && let Some(provider) = server.attach_workspace_evaluator(shared_host.clone())
                {
                    worker = Worker::start(
                        provider,
                        shared_host.clone(),
                        server.build_context().cloned(),
                        sender.clone(),
                    )
                    .ok();
                    if let Some(worker) = &worker {
                        worker.wake();
                    }
                }
                let settings_changed = server.take_settings_changed();
                if (settings_changed || build_input)
                    && let Some(worker) = &worker
                {
                    if server.apply_build_settings(&worker.provider) {
                        worker.wake();
                    }
                    worker.set_context(server.build_context().cloned());
                    for request in
                        server.reconcile_disk_watches(worker.provider.snapshots().disk_paths())
                    {
                        super::send(&mut output, request)?;
                    }
                }
                if saved_listfile && let Some(worker) = &worker {
                    worker.note_save();
                }
                if initialized && let Some(worker) = &worker {
                    for request in
                        server.reconcile_disk_watches(worker.provider.snapshots().disk_paths())
                    {
                        super::send(&mut output, request)?;
                    }
                }
                if let Some(worker) = &worker {
                    if settings_changed || refresh || initialized {
                        worker.watch_package_traces(server.package_trace_watch_paths());
                    }
                    if refresh {
                        worker.wake();
                    }
                }
                if let Some(code) = server.exit_code() {
                    return Ok(if code == 0 {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    });
                }
            }
            Event::SnapshotReady => {
                if let Some(worker) = &worker {
                    for request in
                        server.reconcile_disk_watches(worker.provider.snapshots().disk_paths())
                    {
                        super::send(&mut output, request)?;
                    }
                }
                for response in server.refresh_open_diagnostics() {
                    super::send(&mut output, response)?;
                }
                for request in [
                    server.semantic_tokens_refresh(),
                    server.inlay_hints_refresh(),
                    server.code_lens_refresh(),
                ]
                .into_iter()
                .flatten()
                {
                    super::send(&mut output, request)?;
                }
            }
            Event::PackageTraceChanged => {
                if let Some(request) = server.code_lens_refresh() {
                    super::send(&mut output, request)?;
                }
            }
            Event::Log(line) => {
                super::send(
                    &mut output,
                    RpcMessage::notification(
                        "window/logMessage",
                        Value::Object(
                            [
                                ("type".into(), Value::Int(3)),
                                ("message".into(), Value::string(line)),
                            ]
                            .into_iter()
                            .collect(),
                        ),
                    ),
                )?;
            }
            Event::ParseError(error) => super::send(&mut output, error)?,
            Event::FrameError => {
                super::send(
                    &mut output,
                    RpcMessage::error(RequestId::Null, -32700, "Invalid Content-Length frame."),
                )?;
                return Ok(ExitCode::FAILURE);
            }
            Event::InputError(error) => return Err(error),
            Event::EndOfInput => break,
        }
    }
    Ok(ExitCode::SUCCESS)
}

//! Run read-only `cmake -E` commands of this executable in the current process.
//!
//! A project can run `execute_process(COMMAND ${CMAKE_COMMAND} -E compare_files ...)`
//! many times. Each call starts a new copy of this executable. For a small set of
//! commands that only read files and write to stdout or stderr, the result of the
//! child is a function of its arguments, its working directory, and the files.
//! [`InProcessToolEHost`] runs those commands in this process and gives the same
//! [`RunOutput`]. It sends all other requests to its inner host.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    ControlledOutput, DeadlineUpdate, DirEntry, FileKind, Follow, GracefulTimeout, Host, HostError,
    HostResult, Input, Metadata, Output, ProcessResult, ReadSeek, RunOutput, RunRequest, Stream,
    WriteScope,
};
use wefti_json::Value;

/// `cmake -E` commands that can run in the process.
///
/// Each of these commands reads only the files that its arguments name, and writes
/// only to stdout or stderr. None reads stdin, an environment variable, or the
/// clock, and none starts a process or writes a file. `wefti_tool_e::run`
/// implements all of them.
const READ_ONLY_COMMANDS: &[&[u8]] = &[
    b"compare_files",
    b"true",
    b"false",
    b"echo",
    b"echo_append",
    b"md5sum",
    b"sha1sum",
    b"sha224sum",
    b"sha256sum",
    b"sha384sum",
    b"sha512sum",
];

/// Forward the non-process [`Host`] methods that `forward_host!` does not
/// include. Their default implementations would bypass the base host.
macro_rules! forward_extra {
    ($base:ident) => {
        fn write_access_denied(&self, p: &Path) -> bool {
            self.$base.write_access_denied(p)
        }

        fn directory_times_track_names(&self) -> bool {
            self.$base.directory_times_track_names()
        }

        fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
            self.$base.read_dir_bounded(p, limit)
        }

        fn env_epoch(&self) -> Option<u64> {
            self.$base.env_epoch()
        }

        fn open_read_with_metadata(
            &self,
            path: &Path,
        ) -> HostResult<(Box<dyn ReadSeek + '_>, Option<Metadata>)> {
            self.$base.open_read_with_metadata(path)
        }
    };
}

/// A [`Host`] that runs read-only `cmake -E` commands of this executable in the
/// process, and sends every other operation to its inner host.
///
/// The host runs a request in the process only when all of these conditions are
/// true:
///
/// - The request is not bounded: the `run_bounded*` methods always go to the
///   inner host, so that no output above the limit is buffered or sent.
/// - The request has one pipeline stage and no timeout.
/// - Stdin is [`Input::Inherit`] or [`Input::Null`].
/// - Stdout is [`Output::Capture`], [`Output::Inherit`], or [`Output::Null`].
///   Stderr is one of these or [`Output::SharedWithStdout`].
/// - The environment does not set `WEFTI_EXEC_LOG`, because the child would add
///   a record to that log.
/// - The working directory is an existing absolute directory.
/// - The program has the file stem `cmake` or `wefti`, and it is this executable
///   (by path, or by its canonical path now).
/// - The arguments are `-E` and a command from a fixed read-only set, with an
///   argument list that does not print the usage text or read stdin.
/// - Each file argument is absolute, or relative with no root and no drive
///   (`same_in_child`), so that it names the same file in the child.
pub struct InProcessToolEHost {
    inner: Arc<dyn Host>,
    /// The executable path and its canonical path, found on first use.
    exe: OnceLock<Option<(PathBuf, PathBuf)>>,
}

impl InProcessToolEHost {
    /// Wrap `inner`. The executable is `inner.current_exe()`.
    #[must_use]
    pub fn new(inner: Arc<dyn Host>) -> Self {
        Self {
            inner,
            exe: OnceLock::new(),
        }
    }

    /// Wrap `inner`, and use `exe` as the executable that runs in the process.
    ///
    /// Use this when the executable is not `inner.current_exe()`, for example in a
    /// test that runs the built `wefti` binary.
    #[must_use]
    pub fn with_executable(inner: Arc<dyn Host>, exe: &Path) -> Self {
        let canonical = inner.canonicalize(exe).unwrap_or_else(|_| exe.to_owned());
        let host = Self::new(inner);
        let _ = host.exe.set(Some((exe.to_owned(), canonical)));
        host
    }

    /// Run `req` in the process if it is safe, and return `None` otherwise.
    fn try_run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> Option<RunOutput> {
        let [command] = req.pipeline.as_slice() else {
            return None;
        };
        let (dash_e, args) = command.args.split_first()?;
        if dash_e != b"-E".as_slice()
            || !read_only_arguments(args)
            || req.timeout.is_some()
            || !matches!(req.stdin, Input::Inherit | Input::Null)
            || !matches!(req.stdout, Output::Capture | Output::Inherit | Output::Null)
            || !matches!(
                req.stderr,
                Output::Capture | Output::Inherit | Output::Null | Output::SharedWithStdout
            )
            || req
                .env
                .iter()
                .any(|(key, value)| key == "WEFTI_EXEC_LOG" && !value.is_empty())
            || !req.cwd.is_absolute()
            || !self.is_self(&command.program)
            || !self
                .inner
                .metadata(&req.cwd, Follow::Yes)
                .is_ok_and(|meta| meta.kind == FileKind::Dir)
        {
            return None;
        }

        let capture = CaptureHost {
            base: Arc::clone(&self.inner),
            writes: Mutex::new(Vec::new()),
        };
        let display = command.program.clone();
        let ctx = wefti_tool_e::ToolCtx {
            host: &capture,
            cwd: &req.cwd,
            exe_display: &display,
            capabilities: &|| Value::Null,
        };
        let code = child_exit_code(wefti_tool_e::run(args, &ctx));
        let writes = capture
            .writes
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());

        let mut output = RunOutput {
            results: vec![ProcessResult::Exited(code)],
            ..RunOutput::default()
        };
        for (stream, bytes) in writes {
            let (target, label) = match (stream, &req.stderr) {
                (Stream::Stdout, _) | (Stream::Stderr, Output::SharedWithStdout) => {
                    (&req.stdout, Stream::Stdout)
                }
                (Stream::Stderr, stderr) => (stderr, Stream::Stderr),
            };
            match target {
                Output::Capture => {
                    if req.tee {
                        on_output(label, &bytes);
                    }
                    match label {
                        Stream::Stdout => output.stdout.extend_from_slice(&bytes),
                        Stream::Stderr => output.stderr.extend_from_slice(&bytes),
                    }
                }
                Output::Inherit => self.inner.write_out(label, &bytes),
                _ => {}
            }
        }
        Some(output)
    }

    /// Return whether `program` names this executable.
    fn is_self(&self, program: &[u8]) -> bool {
        let path = wefti_host::path::to_native(program);
        let stem_ok = path.file_stem().is_some_and(|stem| {
            stem.eq_ignore_ascii_case("cmake") || stem.eq_ignore_ascii_case("wefti")
        });
        if !stem_ok || !path.is_absolute() {
            return false;
        }
        let Some((exe, canonical)) = self
            .exe
            .get_or_init(|| {
                let exe = self.inner.current_exe().ok()?;
                let canonical = self.inner.canonicalize(&exe).ok()?;
                Some((exe, canonical))
            })
            .as_ref()
        else {
            return false;
        };
        // A link can point somewhere else at each request, so resolve it each
        // time and remember nothing.
        path == *exe
            || path == *canonical
            || self
                .inner
                .canonicalize(&path)
                .is_ok_and(|resolved| resolved == *canonical)
    }
}

/// Return the exit code that a parent sees from a child `cmake` that returns
/// `code`, as `main` gives it to the operating system. On Unix, the status keeps
/// only the low 8 bits. On Windows, `main` calls `std::process::exit(code)`, and
/// the parent reads the same value.
fn child_exit_code(code: i32) -> i32 {
    #[cfg(windows)]
    {
        code
    }
    #[cfg(not(windows))]
    {
        code & 0xff
    }
}

/// Return whether the file argument `arg` names the same file in this process
/// (`cwd.join(arg)`) and in a child that starts in `cwd`: an absolute path, or a
/// relative path with no root and no drive. On Windows, `C:file` and `\file`
/// depend on the current directory of a drive or of the process, which can
/// differ between the two.
fn same_in_child(arg: &[u8]) -> bool {
    let path = wefti_host::path::to_native(arg);
    path.is_absolute()
        || !matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_) | std::path::Component::RootDir)
        )
}

/// Return whether `args` (after `-E`) select a read-only command with an
/// argument list that neither prints the usage text nor reads stdin.
fn read_only_arguments(args: &[BString]) -> bool {
    let Some((command, rest)) = args.split_first() else {
        return false;
    };
    if !READ_ONLY_COMMANDS.contains(&command.as_slice()) {
        return false;
    }
    match command.as_slice() {
        b"compare_files" => match rest {
            [first, second] => same_in_child(first) && same_in_child(second),
            [flag, first, second] => {
                flag == b"--ignore-eol".as_slice() && same_in_child(first) && same_in_child(second)
            }
            _ => false,
        },
        b"true" | b"false" | b"echo" | b"echo_append" => true,
        // A `-` argument reads stdin, and no argument prints the usage text.
        _ => {
            !rest.is_empty()
                && rest
                    .iter()
                    .all(|file| file != b"-".as_slice() && same_in_child(file))
        }
    }
}

/// The host that an in-process command sees. It records stdout and stderr writes,
/// and sends every other operation to the base host.
struct CaptureHost {
    base: Arc<dyn Host>,
    writes: Mutex<Vec<(Stream, Vec<u8>)>>,
}

impl Host for CaptureHost {
    wefti_host::forward_host!(base, fs, env, process);
    forward_extra!(base);

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.base.run_bounded_streaming(req, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.base
            .run_bounded_confined_streaming(req, limit, scope, on_output)
    }

    fn write_out(&self, stream: Stream, bytes: &[u8]) {
        if let Ok(mut writes) = self.writes.lock() {
            writes.push((stream, bytes.to_vec()));
        }
    }

    fn read_stdin(&self, _limit: u64) -> HostResult<Vec<u8>> {
        Err(HostError::unsupported(
            "An in-process `cmake -E` command cannot read stdin",
        ))
    }

    fn is_terminal(&self, _stream: Stream) -> bool {
        false
    }

    fn terminal_width(&self, _stream: Stream) -> Option<usize> {
        None
    }

    wefti_host::forward_host!(@method base, registry_host_view() -> Option<wefti_host::RegistryView>);
    wefti_host::forward_host!(@method base, registry_value(root: wefti_host::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: wefti_host::RegistryView,
    ) -> HostResult<Option<BString>>);
    wefti_host::forward_host!(@method base, registry_value_with_separator(root: wefti_host::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: wefti_host::RegistryView,
        separator: Option<&[u8]>,
    ) -> HostResult<Option<BString>>);
    wefti_host::forward_host!(@method base, registry_value_names(root: wefti_host::RegistryRoot,
        subkey: &[u8],
        view: wefti_host::RegistryView,
    ) -> HostResult<Option<Vec<BString>>>);
    wefti_host::forward_host!(@method base, registry_subkeys(root: wefti_host::RegistryRoot,
        subkey: &[u8],
        view: wefti_host::RegistryView,
    ) -> HostResult<Option<Vec<BString>>>);
    wefti_host::forward_host!(@method base, now() -> wefti_host::FileTime);
    wefti_host::forward_host!(@method base, note_clock_content());
    wefti_host::forward_host!(@method base, monotonic() -> Duration);
    wefti_host::forward_host!(@method base, sleep(duration: Duration));
    wefti_host::forward_host!(@method base, time_zone() -> wefti_host::TimeZone);
    wefti_host::forward_host!(@method base, current_exe() -> HostResult<PathBuf>);
    wefti_host::forward_host!(@method base, initial_cwd() -> PathBuf);
    wefti_host::forward_host!(@method base, system() -> wefti_host::SystemInfo);
    wefti_host::forward_host!(@method base, effective_uid() -> Option<u32>);
}

impl Host for InProcessToolEHost {
    wefti_host::forward_host!(inner, fs, env, services);
    forward_extra!(inner);

    fn supports_process_execution(&self) -> bool {
        self.inner.supports_process_execution()
    }

    fn open_jobserver(&self, auth: &[u8]) -> Option<wefti_host::JobServerPipe> {
        self.inner.open_jobserver(auth)
    }

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        match self.try_run(req, on_output) {
            Some(output) => Ok(output),
            None => self.inner.run(req, on_output),
        }
    }

    fn run_confined(
        &self,
        req: &RunRequest,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        // The in-process commands write no files, so they stay in any scope.
        match self.try_run(req, on_output) {
            Some(output) => Ok(output),
            None => self.inner.run_confined(req, scope, on_output),
        }
    }

    // A bounded request goes to the inner host, which stops reading at the limit.
    // The in-process run would buffer the whole output first.
    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        self.inner.run_bounded(req, limit)
    }

    fn run_windows_raw_bounded(
        &self,
        req: &RunRequest,
        raw_args: &[u8],
        limit: usize,
    ) -> HostResult<RunOutput> {
        self.inner.run_windows_raw_bounded(req, raw_args, limit)
    }

    fn run_bounded_confined(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        self.inner.run_bounded_confined(req, limit, scope)
    }

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.inner.run_bounded_streaming(req, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.inner
            .run_bounded_confined_streaming(req, limit, scope, on_output)
    }

    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.inner.run_with_timeout_signal(req, timeout, on_output)
    }

    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut DeadlineUpdate<'_>,
    ) -> HostResult<ControlledOutput> {
        self.inner.run_controlled(req, graceful, hard_limit, update)
    }
}

#[cfg(test)]
#[path = "in_process_tool_tests.rs"]
mod tests;

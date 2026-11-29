//! Direct make-program (`ninja` / `make`) build instrumentation lifecycle.
//!
//! When a user invokes the native build tool directly (instead of `cmake --build`),
//! the build manifest runs `ctest --instrument --start-instrumentation <build-dir>`
//! as its earliest step. That command:
//!
//! 1. Exits immediately if running under `cmake --build` (`IN_CMAKE_BUILD_ENV`).
//! 2. Deduplicates mid-build regeneration reloads against a per-build monitor claim
//!    protected by a file lock, keyed to the native build tool's process identity.
//! 3. Runs the `preBuild` hook once synchronously.
//! 4. Spawns a detached collector (`ctest --instrument --wait-and-collect ...` or
//!    `cmake -E __instrument --wait-and-collect ...` matching the active binary's
//!    tool persona) with stdin/stdout redirected to null and stderr logged to a
//!    hidden file in the instrumentation API directory so errors are diagnosable
//!    without holding build-tool pipes open.
//! 5. Waits for the detached collector to confirm it entered its wait handler
//!    before recording the active monitor claim.
//! 6. Once the build tool exits, the detached collector writes one `build` snippet,
//!    runs the `postBuild` hook, and releases the monitor claim only after both
//!    complete.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_host::{FileKind, Follow, Host, HostError, WriteMode, path};

use crate::files::{absolute, api_dir, epoch_millis, newest_content};
use crate::hooks::run_hook;
use crate::query::read_queries;
use crate::snippet::{SnippetDetails, SystemSample, write_snippet_with_details};
use crate::{
    Hook, IN_CMAKE_BUILD_ENV, InstrumentError, InstrumentOption, Snippet, SnippetRole, invalid,
};

const MONITOR_FILE: &str = ".build-monitor.pid";
const START_LOCK: &str = ".build-start.lock";
const DAEMON_LOG: &str = ".build-daemon.log";
const START_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(10);
const TEST_PARENT_PID_ENV: &[u8] = b"_RCMAKE_INSTRUMENT_TEST_PARENT_PID";
static NEXT_CLAIM_SERIAL: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
struct MonitorClaim {
    parent_pid: u32,
    daemon_pid: u32,
    parent_identity: String,
    claim_token: String,
}

/// A collector process that [`ProcessOps::spawn_detached`] started.
struct SpawnedCollector {
    pid: u32,
    /// The process handle on Windows. While it is open, Windows does not give
    /// `pid` to a new process, and `terminate_child` stops this exact process.
    #[cfg(windows)]
    process: Option<rcmake_winproc::SpawnedProcess>,
}

impl SpawnedCollector {
    /// Return a collector that is known only by its identifier.
    #[cfg_attr(
        all(windows, not(test)),
        expect(dead_code, reason = "On Windows, only the tests use it.")
    )]
    fn from_pid(pid: u32) -> Self {
        Self {
            pid,
            #[cfg(windows)]
            process: None,
        }
    }
}

trait ProcessOps {
    /// Find the PID of the native build tool (`ninja`, `make`, and so on) that
    /// started `--start-instrumentation`. `Err` gives the reason for a failure.
    fn parent_build_pid(&self, host: &dyn Host) -> Result<u32, String>;
    fn parent_identity(&self, pid: u32) -> String;
    fn is_alive(&self, pid: u32) -> bool;
    fn wait_for_exit(&self, host: &dyn Host, pid: u32, expected_identity: Option<&str>);
    fn spawn_detached(
        &self,
        exe: &Path,
        cwd: &Path,
        args: &[BString],
        env: &[(BString, BString)],
        stderr_log: &Path,
    ) -> Result<SpawnedCollector, InstrumentError>;
    fn terminate_child(&self, child: &SpawnedCollector);
}

struct OsProcessOps;

impl ProcessOps for OsProcessOps {
    fn parent_build_pid(&self, host: &dyn Host) -> Result<u32, String> {
        if let Some(pid) = host
            .env_get(TEST_PARENT_PID_ENV)
            .and_then(|value| value.to_string().parse::<u32>().ok())
            .filter(|&pid| pid > 0)
        {
            return Ok(pid);
        }
        if host.system().sysname.as_slice() == b"PureOS" {
            return Err("the synthetic host has no parent build process".to_owned());
        }
        platform::parent_build_pid(host)
    }

    fn parent_identity(&self, pid: u32) -> String {
        platform::parent_identity(pid)
    }

    fn is_alive(&self, pid: u32) -> bool {
        platform::is_alive(pid)
    }

    fn wait_for_exit(&self, host: &dyn Host, pid: u32, expected_identity: Option<&str>) {
        if host.system().sysname.as_slice() != b"PureOS" {
            platform::wait_for_exit(host, pid, expected_identity);
        }
    }

    fn spawn_detached(
        &self,
        exe: &Path,
        cwd: &Path,
        args: &[BString],
        env: &[(BString, BString)],
        stderr_log: &Path,
    ) -> Result<SpawnedCollector, InstrumentError> {
        platform::spawn_detached(exe, cwd, args, env, stderr_log)
    }

    fn terminate_child(&self, child: &SpawnedCollector) {
        platform::terminate_child(child);
    }
}

fn read_monitor(host: &dyn Host, file: &Path) -> Result<Option<MonitorClaim>, InstrumentError> {
    Ok(read_optional_regular(host, file, 512)?
        .as_deref()
        .and_then(parse_monitor))
}

fn parse_monitor(bytes: &[u8]) -> Option<MonitorClaim> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    let parent_pid = lines.next()?.trim().parse::<u32>().ok()?;
    let daemon_pid = lines.next()?.trim().parse::<u32>().ok()?;
    let parent_identity = lines.next().unwrap_or_default().trim().to_owned();
    let claim_token = lines.next().unwrap_or_default().trim().to_owned();
    Some(MonitorClaim {
        parent_pid,
        daemon_pid,
        parent_identity,
        claim_token,
    })
}

fn write_monitor(
    host: &dyn Host,
    file: &Path,
    claim: &MonitorClaim,
) -> Result<(), InstrumentError> {
    let content = format!(
        "{}\n{}\n{}\n{}\n",
        claim.parent_pid, claim.daemon_pid, claim.parent_identity, claim.claim_token
    );
    host.write(file, content.as_bytes(), WriteMode::TruncateRegular)?;
    Ok(())
}

fn checked_api_dir(host: &dyn Host, build: &Path) -> Result<PathBuf, InstrumentError> {
    let cmake = build.join(".cmake");
    let instrumentation = cmake.join("instrumentation");
    let api = api_dir(build);
    for dir in [&cmake, &instrumentation, &api] {
        match host.metadata_fresh(dir, Follow::No) {
            Ok(entry) if entry.kind == FileKind::Dir => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "Build instrumentation requires a directory at {}. Symbolic links are not allowed.",
                    dir.display()
                )));
            }
            Err(error) if error.kind == ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(api)
}

/// Require a regular file or allow the caller to create a missing file.
fn require_regular_or_missing(host: &dyn Host, file: &Path) -> Result<(), InstrumentError> {
    match host.metadata_fresh(file, Follow::No) {
        Ok(entry) if entry.kind != FileKind::File => Err(invalid(format!(
            "Build instrumentation cannot use {} because it is not a regular file.",
            file.display()
        ))),
        Err(error) if error.kind != ErrorKind::NotFound => Err(error.into()),
        Ok(_) | Err(_) => Ok(()),
    }
}

fn read_optional_regular(
    host: &dyn Host,
    file: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, InstrumentError> {
    match host.read_regular(file, limit) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_optional(host: &dyn Host, file: &Path) -> Result<(), InstrumentError> {
    match host.remove_file(file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn record_daemon_error(host: &dyn Host, api: &Path, message: &str) -> Result<(), InstrumentError> {
    let log = api.join(DAEMON_LOG);
    let mut line = Vec::with_capacity(message.len() + 1);
    line.extend_from_slice(message.as_bytes());
    line.push(b'\n');
    host.write(&log, &line, WriteMode::AppendRegular)?;
    Ok(())
}

fn is_ctest_exe(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("ctest"))
}

struct DaemonLaunch<'a> {
    exe: &'a Path,
    build: &'a Path,
    parent_pid: u32,
    parent_identity: &'a str,
    claim_token: &'a str,
    time_start: u64,
    before: Option<SystemSample>,
    ready_file: &'a Path,
}

fn build_daemon_args(launch: &DaemonLaunch<'_>) -> Vec<BString> {
    let mut args: Vec<BString> = if is_ctest_exe(launch.exe) {
        vec!["--instrument".into(), "--wait-and-collect".into()]
    } else {
        vec![
            "-E".into(),
            "__instrument".into(),
            "--wait-and-collect".into(),
        ]
    };
    args.extend([
        "--build-dir".into(),
        path::from_native_cmake(launch.build),
        "--parent-pid".into(),
        launch.parent_pid.to_string().into(),
        "--time-start".into(),
        launch.time_start.to_string().into(),
        "--ready-file".into(),
        path::from_native_cmake(launch.ready_file),
    ]);
    if !launch.claim_token.is_empty() {
        args.extend(["--claim-token".into(), launch.claim_token.into()]);
    }
    if !launch.parent_identity.is_empty() {
        args.extend(["--parent-id".into(), launch.parent_identity.into()]);
    }
    if let Some(sample) = launch.before {
        args.extend(["--before-mem".into(), sample.memory_used.to_string().into()]);
        if let Some(cpu) = sample.cpu_load {
            args.extend(["--before-cpu".into(), cpu.to_string().into()]);
        }
    }
    args
}

fn wait_for_ready(
    host: &dyn Host,
    ready_file: &Path,
    daemon_pid: u32,
    ops: &dyn ProcessOps,
) -> Result<bool, InstrumentError> {
    let pid_text = format!("{daemon_pid}\n");
    let is_ready = || -> Result<bool, InstrumentError> {
        Ok(read_optional_regular(host, ready_file, 32)?
            .is_some_and(|bytes| bytes == pid_text.as_bytes()))
    };
    let start = host.monotonic();
    loop {
        if is_ready()? {
            return Ok(true);
        }
        if !ops.is_alive(daemon_pid) || host.monotonic().saturating_sub(start) >= READY_TIMEOUT {
            return is_ready();
        }
        host.sleep(READY_POLL_INTERVAL);
    }
}

/// Handle `--start-instrumentation <build-dir>`.
pub(crate) fn start(host: &dyn Host, args: &[BString]) -> Result<i32, InstrumentError> {
    start_with(host, args, &OsProcessOps)
}

fn start_with(
    host: &dyn Host,
    args: &[BString],
    ops: &dyn ProcessOps,
) -> Result<i32, InstrumentError> {
    if host.env_get(IN_CMAKE_BUILD_ENV).is_some() {
        return Ok(0);
    }
    let build_arg = args
        .first()
        .ok_or_else(|| invalid("Missing build directory for --start-instrumentation."))?;
    let build = absolute(host, &path::to_native(build_arg));
    let api = checked_api_dir(host, &build)?;
    let queries = read_queries(host, &build)?;
    if queries.is_empty() {
        return Ok(0);
    }
    host.create_dir_all(&api)?;
    let api = checked_api_dir(host, &build)?;
    let lock = api.join(START_LOCK);
    require_regular_or_missing(host, &lock)?;
    let _lock = match host.lock_file(&lock, Some(START_LOCK_TIMEOUT)) {
        Ok(lock) => lock,
        Err(error) if error.kind == ErrorKind::TimedOut => {
            checked_api_dir(host, &build)?;
            require_regular_or_missing(host, &lock)?;
            return Ok(0);
        }
        Err(error) => return Err(error.into()),
    };
    checked_api_dir(host, &build)?;
    let monitor = api.join(MONITOR_FILE);
    let stderr_log = api.join(DAEMON_LOG);
    require_regular_or_missing(host, &monitor)?;
    require_regular_or_missing(host, &stderr_log)?;
    let synthetic = host.system().sysname.as_slice() == b"PureOS";
    let parent_pid = match ops.parent_build_pid(host) {
        Ok(pid) => Some(pid),
        Err(_) if synthetic => None,
        Err(detail) => {
            // Without the build tool PID, the collector cannot wait for the
            // build to end. Skip the hooks and the `build` snippet instead of
            // running `postBuild` too early. Keep exit code 0, as CMake does,
            // and log the reason so that a failed CI run shows the cause.
            record_daemon_error(
                host,
                &api,
                &format!(
                    "Build instrumentation: cannot find the parent build tool process: {detail}"
                ),
            )?;
            return Ok(0);
        }
    };
    let parent_identity = parent_pid
        .map(|pid| ops.parent_identity(pid))
        .unwrap_or_default();
    if let (Some(parent), Some(claim)) = (parent_pid, read_monitor(host, &monitor)?)
        && claim.parent_pid == parent
        && claim.parent_identity == parent_identity
        && ops.is_alive(claim.daemon_pid)
    {
        return Ok(0);
    }

    run_hook(host, &build, Hook::PreBuild)?;
    checked_api_dir(host, &build)?;

    let dynamic = queries.iter().any(|query| {
        query
            .options
            .contains(&InstrumentOption::DynamicSystemInformation)
    });
    let before = dynamic.then(|| SystemSample::collect(host));
    let time_start = epoch_millis(host);

    let Some(parent_pid) = parent_pid else {
        // Synthetic host (PureHost unit tests without an OS parent PID):
        // finalize synchronously instead of spawning a detached OS process.
        finalize_build(host, &build, time_start, before)?;
        return Ok(0);
    };

    let exe = host.current_exe()?;
    let claim_serial = NEXT_CLAIM_SERIAL.fetch_add(1, Ordering::Relaxed);
    let claim_token = format!(
        "{parent_pid}-{time_start}-{}-{claim_serial}",
        host.system().pid
    );
    let ready_file = api.join(format!(
        ".build-daemon-ready-{parent_pid}-{}-{claim_serial}.tmp",
        host.system().pid
    ));
    match host.metadata_fresh(&ready_file, Follow::No) {
        Ok(_) => {
            return Err(
                HostError::from_io(ErrorKind::AlreadyExists.into(), Some(ready_file)).into(),
            );
        }
        Err(error) if error.kind != ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }

    let daemon_args = build_daemon_args(&DaemonLaunch {
        exe: &exe,
        build: &build,
        parent_pid,
        parent_identity: &parent_identity,
        claim_token: &claim_token,
        time_start,
        before,
        ready_file: &ready_file,
    });
    // `daemon` keeps the collector process handle (Windows) until this
    // function returns, so `daemon_pid` cannot name another process here.
    let daemon = ops.spawn_detached(&exe, &build, &daemon_args, &host.env_all(), &stderr_log)?;
    let daemon_pid = daemon.pid;
    let ready = wait_for_ready(host, &ready_file, daemon_pid, ops);
    let cleanup = if matches!(ready, Ok(true)) {
        remove_optional(host, &ready_file)
    } else {
        Ok(())
    };
    if !matches!(ready, Ok(true)) || cleanup.is_err() {
        ops.terminate_child(&daemon);
    }
    let ready = ready?;
    cleanup?;
    if !ready {
        let log = read_optional_regular(host, &stderr_log, 4096)?.unwrap_or_default();
        let detail = String::from_utf8_lossy(&log);
        let detail = detail.trim();
        let message = if detail.is_empty() {
            format!(
                "Build instrumentation collector (pid {daemon_pid}) exited before entering wait handler."
            )
        } else {
            format!("Build instrumentation collector (pid {daemon_pid}) failed to start: {detail}")
        };
        record_daemon_error(host, &api, &message)?;
        return Err(invalid(message));
    }

    let result = write_monitor(
        host,
        &monitor,
        &MonitorClaim {
            parent_pid,
            daemon_pid,
            parent_identity,
            claim_token,
        },
    );
    if result.is_err() {
        ops.terminate_child(&daemon);
    }
    result?;
    Ok(0)
}

/// Handle `--wait-and-collect --build-dir <dir> --parent-pid <pid> --time-start <ms> ...`.
pub(crate) fn wait_and_collect(host: &dyn Host, args: &[BString]) -> Result<i32, InstrumentError> {
    wait_and_collect_with(host, args, &OsProcessOps)
}

fn wait_and_collect_with(
    host: &dyn Host,
    args: &[BString],
    ops: &dyn ProcessOps,
) -> Result<i32, InstrumentError> {
    let mut build: Option<PathBuf> = None;
    let mut parent_pid: Option<u32> = None;
    let mut parent_identity: Option<String> = None;
    let mut claim_token: Option<String> = None;
    let mut time_start: Option<u64> = None;
    let mut before_mem: Option<u64> = None;
    let mut before_cpu: Option<f64> = None;
    let mut ready_file: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let value = iter
            .next()
            .ok_or_else(|| invalid(format!("Missing value for {flag}.")))?;
        match flag.as_slice() {
            b"--build-dir" => build = Some(absolute(host, &path::to_native(value))),
            b"--parent-pid" => {
                parent_pid = Some(
                    value
                        .to_string()
                        .parse::<u32>()
                        .map_err(|_| invalid(format!("Invalid --parent-pid: {value}")))?,
                );
            }
            b"--parent-id" => {
                parent_identity = Some(value.to_string());
            }
            b"--claim-token" => {
                claim_token = Some(value.to_string());
            }
            b"--time-start" => {
                time_start = Some(
                    value
                        .to_string()
                        .parse::<u64>()
                        .map_err(|_| invalid(format!("Invalid --time-start: {value}")))?,
                );
            }
            b"--before-mem" => {
                before_mem = value.to_string().parse::<u64>().ok();
            }
            b"--before-cpu" => {
                before_cpu = value.to_string().parse::<f64>().ok();
            }
            b"--ready-file" => {
                ready_file = Some(absolute(host, &path::to_native(value)));
            }
            _ => {
                return Err(invalid(format!(
                    "Unknown --wait-and-collect option: {flag}"
                )));
            }
        }
    }

    let build = build.ok_or_else(|| invalid("Missing --build-dir for --wait-and-collect."))?;
    let parent_pid =
        parent_pid.ok_or_else(|| invalid("Missing --parent-pid for --wait-and-collect."))?;
    let time_start = time_start.unwrap_or_else(|| epoch_millis(host));
    let before = before_mem.map(|memory_used| SystemSample {
        memory_used,
        cpu_load: before_cpu,
    });

    let api = checked_api_dir(host, &build)?;
    let lock = api.join(START_LOCK);
    require_regular_or_missing(host, &lock)?;
    if let Some(ready_file) = &ready_file {
        let pid_text = format!("{}\n", host.system().pid);
        host.write(ready_file, pid_text.as_bytes(), WriteMode::CreateNew)?;
    }

    ops.wait_for_exit(host, parent_pid, parent_identity.as_deref());

    checked_api_dir(host, &build)?;
    require_regular_or_missing(host, &lock)?;
    if let Some(expected_token) = claim_token.as_deref() {
        let Ok(_lock) = host.lock_file(&lock, Some(START_LOCK_TIMEOUT)) else {
            return Ok(0);
        };
        checked_api_dir(host, &build)?;
        let active = read_monitor(host, &api.join(MONITOR_FILE))?.is_some_and(|claim| {
            claim.daemon_pid == host.system().pid && claim.claim_token == expected_token
        });
        if !active {
            return Ok(0);
        }
    }

    let result = finalize_build(host, &build, time_start, before);
    checked_api_dir(host, &build)?;
    let log_result = if let Err(error) = &result {
        record_daemon_error(
            host,
            &api,
            &format!("post-build collection failed: {error}"),
        )
    } else {
        Ok(())
    };

    require_regular_or_missing(host, &lock)?;
    if let Ok(_lock) = host.lock_file(&lock, Some(START_LOCK_TIMEOUT)) {
        checked_api_dir(host, &build)?;
        let monitor = api.join(MONITOR_FILE);
        if read_monitor(host, &monitor)?.is_some_and(|claim| {
            claim.daemon_pid == host.system().pid
                && claim_token
                    .as_deref()
                    .is_none_or(|token| claim.claim_token == token)
        }) {
            remove_optional(host, &monitor)?;
        }
    }

    log_result.and(result)?;
    Ok(0)
}

fn finalize_build(
    host: &dyn Host,
    build: &Path,
    time_start: u64,
    before: Option<SystemSample>,
) -> Result<(), InstrumentError> {
    let queries = read_queries(host, build)?;
    if queries.is_empty() {
        return Ok(());
    }
    let data = api_dir(build).join("data");
    let end = epoch_millis(host);
    let duration = end.saturating_sub(time_start);
    let dynamic_enabled = queries.iter().any(|query| {
        query
            .options
            .contains(&InstrumentOption::DynamicSystemInformation)
    });
    let dynamic = if dynamic_enabled {
        let before = before.unwrap_or_else(|| SystemSample::collect(host));
        Some((before, SystemSample::collect(host)))
    } else {
        None
    };
    let snippet = Snippet {
        role: SnippetRole::Build,
        command: BString::default(),
        working_dir: path::from_native_cmake(build),
        result: None,
        time_start,
        duration,
        target: None,
        outputs: Vec::new(),
        source: None,
        language: None,
        test_name: None,
        config: None,
        stdout: None,
        stderr: None,
    };
    let details = SnippetDetails {
        cmake_content: newest_content(host, &data)?,
        dynamic,
        ..SnippetDetails::default()
    };
    write_snippet_with_details(host, &data, &snippet, &details)?;
    run_hook(host, build, Hook::PostBuild)?;
    Ok(())
}

#[cfg(unix)]
mod platform {
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_host::{Host, HostError, NativeHost, path};
    use rustix::io::Errno;
    use rustix::process::{Pid, getppid, test_kill_process};

    use super::SpawnedCollector;
    use crate::InstrumentError;

    pub(super) fn parent_build_pid(_host: &dyn Host) -> Result<u32, String> {
        let ppid = getppid()
            .ok_or_else(|| "the process has no parent".to_owned())?
            .as_raw_nonzero()
            .get();
        match u32::try_from(ppid) {
            Ok(pid) if pid > 1 => Ok(pid),
            _ => Err(format!(
                "the parent process {ppid} is not a build tool (the build tool exited)"
            )),
        }
    }

    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "Inspect /proc/<pid>/stat starttime to identify a parent build process across PID reuse."
    )]
    pub(super) fn parent_identity(pid: u32) -> String {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return String::new();
        };
        // Fields after `(<comm>)` start at field 3 (`state`); field 22 (`starttime`) is index 19.
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_ascii_whitespace().nth(19))
            .unwrap_or_default()
            .to_owned()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn parent_identity(_pid: u32) -> String {
        String::new()
    }

    pub(super) fn is_alive(pid: u32) -> bool {
        let Ok(raw) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = Pid::from_raw(raw) else {
            return false;
        };
        if is_zombie(raw) {
            return false;
        }
        match test_kill_process(pid) {
            Ok(()) => true,
            Err(Errno::PERM) => true,
            Err(_) => false,
        }
    }

    #[cfg(target_os = "linux")]
    #[expect(
        clippy::disallowed_methods,
        reason = "Inspect /proc/<pid>/stat to avoid treating a zombie parent build process as alive."
    )]
    fn is_zombie(pid: i32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_ascii_whitespace().next())
            == Some("Z")
    }

    #[cfg(not(target_os = "linux"))]
    #[expect(
        clippy::disallowed_methods,
        reason = "Inspect process state with /bin/ps on non-Linux Unix hosts to detect zombies."
    )]
    fn is_zombie(pid: i32) -> bool {
        let Ok(output) = Command::new("/bin/ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        std::str::from_utf8(&output.stdout)
            .ok()
            .is_some_and(|state| state.trim_ascii().starts_with('Z'))
    }

    pub(super) fn wait_for_exit(host: &dyn Host, pid: u32, expected_identity: Option<&str>) {
        while is_alive(pid) {
            if let Some(expected) = expected_identity
                && !expected.is_empty()
            {
                let current = parent_identity(pid);
                if !current.is_empty() && current != expected {
                    break;
                }
            }
            host.sleep(Duration::from_millis(10));
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Detached build collector must close inherited stdio pipes and outlive the parent process without blocking Host::run."
    )]
    pub(super) fn spawn_detached(
        exe: &Path,
        cwd: &Path,
        args: &[BString],
        env: &[(BString, BString)],
        stderr_log: &Path,
    ) -> Result<SpawnedCollector, InstrumentError> {
        let stderr = Stdio::from(NativeHost::open_regular_output(stderr_log)?);
        let mut command = Command::new(exe);
        command
            .args(args.iter().map(|arg| path::to_native(arg)))
            .current_dir(cwd)
            .env_clear()
            .envs(
                env.iter()
                    .map(|(k, v)| (path::to_native(k), path::to_native(v))),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .process_group(0);
        let child = command
            .spawn()
            .map_err(|error| HostError::from_io(error, Some(exe.to_path_buf())))?;
        Ok(SpawnedCollector::from_pid(child.id()))
    }

    /// Stop `child`. The collector is a child of this process, and no code
    /// waits for it. So after it exits, its identifier stays reserved (a
    /// zombie) until this process exits, and the signal cannot reach another
    /// process.
    pub(super) fn terminate_child(child: &SpawnedCollector) {
        if let Ok(raw) = i32::try_from(child.pid)
            && raw > 0
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(raw),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_host::{Host, HostError, NativeHost, path};
    use rcmake_winproc::{ProcessHandle, build_tool_ancestor, spawn_detached_isolated};

    use super::SpawnedCollector;
    use crate::InstrumentError;

    /// Launchers between the build tool and this process. The walk skips them:
    /// `ninja.exe` starts the `ctest.exe` (or `cmake.exe`) shim, and the shim
    /// starts `rcmake.exe`.
    const LAUNCHERS: &[&str] = &["ctest.exe", "cmake.exe", "rcmake.exe", "cmd.exe"];
    const MAX_LAUNCHER_DEPTH: usize = 6;
    const REOPEN_INTERVAL: Duration = Duration::from_millis(100);
    /// The number of failed `OpenProcess` or wait calls in a row after which
    /// `wait_for_exit` stops. At `REOPEN_INTERVAL`, this is about 10 s.
    const MAX_WAIT_FAILURES: u32 = 100;
    /// The identity of a build tool whose identifier a newer process reuses.
    /// It is equal to no creation time, so the collector sees the reused
    /// identifier at once and finalizes, as CMake does when the build tool
    /// is gone.
    const EXITED_IDENTITY: &str = "exited";

    /// Return the `GetProcessTimes` creation time of `pid`, when this process
    /// can open it.
    fn creation_time(pid: u32) -> Option<u64> {
        ProcessHandle::open(pid)
            .ok()
            .flatten()
            .and_then(|handle| handle.creation_time().ok())
    }

    pub(super) fn parent_build_pid(host: &dyn Host) -> Result<u32, String> {
        match build_tool_ancestor(host.system().pid, LAUNCHERS, MAX_LAUNCHER_DEPTH) {
            Ok(Some(pid)) => Ok(pid),
            Ok(None) => Err(format!(
                "no ancestor other than {} within {MAX_LAUNCHER_DEPTH} levels",
                LAUNCHERS.join(", ")
            )),
            Err(error) => Err(format!("the process snapshot failed: {error}")),
        }
    }

    /// Return the process creation time as the PID-reuse identity.
    ///
    /// The build tool started before this process. When the process with
    /// `pid` started later, it reuses the identifier of a build tool that
    /// exited, and the function returns [`EXITED_IDENTITY`].
    pub(super) fn parent_identity(pid: u32) -> String {
        let Some(created) = creation_time(pid) else {
            return String::new();
        };
        if creation_time(std::process::id()).is_some_and(|own| created > own) {
            return EXITED_IDENTITY.to_owned();
        }
        created.to_string()
    }

    pub(super) fn is_alive(pid: u32) -> bool {
        match ProcessHandle::open(pid) {
            Ok(Some(handle)) => handle.is_running().unwrap_or(true),
            Ok(None) => false,
            // The process exists but this process cannot open it (like EPERM).
            Err(_) => true,
        }
    }

    /// Return whether `handle` is a new process that reuses the identifier of
    /// the build tool. `started` is the creation time of this collector. The
    /// build tool started before the collector.
    fn is_reused(
        handle: &ProcessHandle,
        expected_identity: Option<&str>,
        started: Option<u64>,
    ) -> bool {
        let Ok(created) = handle.creation_time() else {
            return false;
        };
        let other_identity = expected_identity
            .filter(|expected| !expected.is_empty())
            .is_some_and(|expected| created.to_string() != expected);
        other_identity || started.is_some_and(|started| created > started)
    }

    pub(super) fn wait_for_exit(host: &dyn Host, pid: u32, expected_identity: Option<&str>) {
        let started = creation_time(host.system().pid);
        for _ in 0..MAX_WAIT_FAILURES {
            match ProcessHandle::open(pid) {
                Ok(None) => return,
                Ok(Some(handle)) => {
                    if is_reused(&handle, expected_identity, started) || handle.wait().is_ok() {
                        return;
                    }
                }
                Err(_) => {}
            }
            // The open or the wait failed: try again so that the collector
            // does not finalize while the build tool still runs. The limit
            // stops a persistent failure, for example `ERROR_ACCESS_DENIED`,
            // from keeping the collector alive for all time.
            host.sleep(REOPEN_INTERVAL);
        }
    }

    pub(super) fn spawn_detached(
        exe: &Path,
        cwd: &Path,
        args: &[BString],
        env: &[(BString, BString)],
        stderr_log: &Path,
    ) -> Result<SpawnedCollector, InstrumentError> {
        let stderr = NativeHost::open_regular_output(stderr_log)?;
        let args: Vec<OsString> = args
            .iter()
            .map(|arg| path::to_native(arg).into_os_string())
            .collect();
        let env: Vec<(OsString, OsString)> = env
            .iter()
            .map(|(key, value)| {
                (
                    path::to_native(key).into_os_string(),
                    path::to_native(value).into_os_string(),
                )
            })
            .collect();
        // The handle list keeps the collector from inheriting the output pipe
        // of the build tool (CMake uses `uv_disable_stdio_inheritance`), so
        // the build tool sees EOF when this step ends.
        let process = spawn_detached_isolated(exe, &args, cwd, &env, &stderr)
            .map_err(|error| HostError::from_io(error, Some(exe.to_path_buf())))?;
        Ok(SpawnedCollector {
            pid: process.pid(),
            process: Some(process),
        })
    }

    /// Stop `child` through its process handle, so that a new process that
    /// reuses the identifier is never affected. A collector without a handle
    /// is not stopped.
    pub(super) fn terminate_child(child: &SpawnedCollector) {
        if let Some(process) = &child.process {
            let _ = process.terminate();
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::path::Path;

    use rcmake_base::BString;
    use rcmake_host::Host;

    use super::SpawnedCollector;
    use crate::InstrumentError;

    pub(super) fn parent_build_pid(_host: &dyn Host) -> Result<u32, String> {
        Err("process queries are not supported on this platform".to_owned())
    }

    pub(super) fn parent_identity(_pid: u32) -> String {
        String::new()
    }

    pub(super) fn is_alive(_pid: u32) -> bool {
        false
    }

    pub(super) fn wait_for_exit(_host: &dyn Host, _pid: u32, _expected_identity: Option<&str>) {}

    pub(super) fn spawn_detached(
        _exe: &Path,
        _cwd: &Path,
        _args: &[BString],
        _env: &[(BString, BString)],
        _stderr_log: &Path,
    ) -> Result<SpawnedCollector, InstrumentError> {
        Ok(SpawnedCollector::from_pid(0))
    }

    pub(super) fn terminate_child(_child: &SpawnedCollector) {}
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_host::{
        Follow, Host, ProcessResult, PureHost, RunOutput, Stream, SystemInfo, WriteMode, path,
    };

    use super::{
        DAEMON_LOG, DaemonLaunch, MONITOR_FILE, OsProcessOps, ProcessOps, START_LOCK,
        START_LOCK_TIMEOUT, SpawnedCollector, TEST_PARENT_PID_ENV, build_daemon_args, read_monitor,
        start_with, wait_and_collect_with,
    };
    use crate::files::{api_dir, json_files, read_json};

    struct MockOps {
        host: Arc<PureHost>,
        parent_error: Option<String>,
        parent_identity: String,
        daemon_pid: u32,
        daemon_alive: AtomicBool,
        signal_ready: bool,
        stay_alive_when_unready: bool,
        spawn_error_log: Option<String>,
        spawned: Mutex<Vec<Vec<BString>>>,
        terminated: Mutex<Vec<u32>>,
    }

    impl ProcessOps for MockOps {
        fn parent_build_pid(&self, host: &dyn Host) -> Result<u32, String> {
            match &self.parent_error {
                Some(detail) => Err(detail.clone()),
                None => OsProcessOps.parent_build_pid(host),
            }
        }

        fn parent_identity(&self, _pid: u32) -> String {
            self.parent_identity.clone()
        }

        fn is_alive(&self, pid: u32) -> bool {
            pid == self.daemon_pid && self.daemon_alive.load(Ordering::SeqCst)
        }

        fn wait_for_exit(&self, _host: &dyn Host, _pid: u32, _expected_identity: Option<&str>) {}

        fn spawn_detached(
            &self,
            _exe: &Path,
            _cwd: &Path,
            args: &[BString],
            _env: &[(BString, BString)],
            stderr_log: &Path,
        ) -> Result<SpawnedCollector, crate::InstrumentError> {
            self.spawned.lock().unwrap().push(args.to_vec());
            if let Some(error_text) = &self.spawn_error_log {
                self.host
                    .write(stderr_log, error_text.as_bytes(), WriteMode::Truncate)?;
            }
            if self.signal_ready {
                if let Some(idx) = args.iter().position(|a| a.as_slice() == b"--ready-file")
                    && let Some(ready) = args.get(idx + 1)
                {
                    let ready_path = path::to_native(ready);
                    self.host.write(
                        &ready_path,
                        format!("{}\n", self.daemon_pid).as_bytes(),
                        WriteMode::CreateNew,
                    )?;
                }
                self.daemon_alive.store(true, Ordering::SeqCst);
            } else {
                self.daemon_alive
                    .store(self.stay_alive_when_unready, Ordering::SeqCst);
            }
            Ok(SpawnedCollector::from_pid(self.daemon_pid))
        }

        fn terminate_child(&self, child: &SpawnedCollector) {
            self.terminated.lock().unwrap().push(child.pid);
            if child.pid == self.daemon_pid {
                self.daemon_alive.store(false, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn daemon_args_match_ctest_and_cmake_tool_personas() {
        let build = Path::new("/build");
        let ready = Path::new("/build/.cmake/instrumentation/v1/.ready");

        let ctest_args = build_daemon_args(&DaemonLaunch {
            exe: Path::new("/stage/bin/ctest"),
            build,
            parent_pid: 4242,
            parent_identity: "987654",
            claim_token: "tok-1",
            time_start: 1000,
            before: None,
            ready_file: ready,
        });
        assert_eq!(ctest_args[0], "--instrument");
        assert_eq!(ctest_args[1], "--wait-and-collect");
        assert!(ctest_args.iter().any(|arg| arg == "--parent-id"));
        assert!(ctest_args.iter().any(|arg| arg == "--claim-token"));
        assert!(ctest_args.iter().any(|arg| arg == "--ready-file"));

        let ctest_win = build_daemon_args(&DaemonLaunch {
            exe: Path::new("C:/stage/bin/CTEST.EXE"),
            build,
            parent_pid: 4242,
            parent_identity: "",
            claim_token: "tok-2",
            time_start: 1000,
            before: None,
            ready_file: ready,
        });
        assert_eq!(ctest_win[0], "--instrument");
        assert_eq!(ctest_win[1], "--wait-and-collect");
        assert!(!ctest_win.iter().any(|arg| arg == "--parent-id"));

        let cmake_args = build_daemon_args(&DaemonLaunch {
            exe: Path::new("/stage/bin/rcmake"),
            build,
            parent_pid: 4242,
            parent_identity: "",
            claim_token: "tok-3",
            time_start: 1000,
            before: None,
            ready_file: ready,
        });
        assert_eq!(cmake_args[0], "-E");
        assert_eq!(cmake_args[1], "__instrument");
        assert_eq!(cmake_args[2], "--wait-and-collect");
    }

    #[test]
    fn start_refuses_a_linked_log_monitor_or_lock_without_changing_the_target()
    -> Result<(), crate::InstrumentError> {
        for name in [DAEMON_LOG, MONITOR_FILE, START_LOCK] {
            let host = Arc::new(PureHost::new(
                PathBuf::from("/work"),
                PathBuf::from("/stage/bin/ctest"),
            ));
            let api = api_dir(Path::new("/build"));
            host.seed_file(&api.join("query/plain.json"), br#"{"version":1}"#)?;
            host.env_set(TEST_PARENT_PID_ENV, Some(b"7777"));
            let target = Path::new("/home/user/keep.txt");
            host.seed_file(target, b"keep")?;
            host.symlink(target, &api.join(name))?;
            let ops = MockOps {
                host: Arc::clone(&host),
                parent_error: None,
                parent_identity: "555".to_owned(),
                daemon_pid: 8888,
                daemon_alive: AtomicBool::new(true),
                signal_ready: true,
                stay_alive_when_unready: false,
                spawn_error_log: None,
                spawned: Mutex::new(Vec::new()),
                terminated: Mutex::new(Vec::new()),
            };

            let error = start_with(host.as_ref(), &[BString::from("/build")], &ops)
                .expect_err("a linked file must stop the start");
            assert!(
                error.to_string().contains("not a regular file"),
                "{name}: {error}"
            );
            assert!(ops.spawned.lock().unwrap().is_empty(), "{name}");
            assert_eq!(
                host.read(target, rcmake_host::ReadRange::All { limit: 64 })?,
                b"keep",
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn daemon_refuses_symlinks_in_the_api_directory_path() -> Result<(), crate::InstrumentError> {
        let build = Path::new("/work/build");
        let checks = [
            (".cmake", "instrumentation/v1"),
            (".cmake/instrumentation", "v1"),
            (".cmake/instrumentation/v1", ""),
        ];
        for (linked_directory, remaining_path) in checks {
            let host = PureHost::default();
            let target = Path::new("/outside");
            let outside_api = target.join(remaining_path);
            let sentinel = outside_api.join(START_LOCK);
            host.seed_file(&sentinel, b"keep")?;
            host.seed_file(&outside_api.join("query/plain.json"), br#"{"version":1}"#)?;
            let link = build.join(linked_directory);
            if let Some(parent) = link.parent() {
                host.create_dir_all(parent)?;
            }
            host.symlink(target, &link)?;

            let build_arg = path::from_native_cmake(build);
            let error = start_with(&host, std::slice::from_ref(&build_arg), &OsProcessOps)
                .expect_err("The start must reject a linked directory.");
            assert!(error.to_string().contains("Symbolic links"), "{error}");
            let ready = outside_api.join("ready");
            let args = [
                "--build-dir".into(),
                build_arg,
                "--parent-pid".into(),
                "1".into(),
                "--ready-file".into(),
                path::from_native_cmake(&api_dir(build).join("ready")),
            ];
            let error = wait_and_collect_with(&host, &args, &OsProcessOps)
                .expect_err("The collector must reject a linked directory.");
            assert!(error.to_string().contains("Symbolic links"), "{error}");
            assert_eq!(host.read_regular(&sentinel, 64)?, b"keep");
            assert_eq!(
                host.metadata(&ready, Follow::No).unwrap_err().kind,
                ErrorKind::NotFound
            );
        }
        Ok(())
    }

    #[test]
    fn start_skips_daemon_while_another_caller_holds_the_lock() -> Result<(), crate::InstrumentError>
    {
        let host = Arc::new(PureHost::default());
        let build = Path::new("/work/build");
        let api = api_dir(build);
        host.seed_file(&api.join("query/plain.json"), br#"{"version":1}"#)?;
        let lock = api.join(START_LOCK);
        let guard = host.lock_file(&lock, None)?;
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = start_with(
                host.as_ref(),
                &[path::from_native_cmake(build)],
                &OsProcessOps,
            );
            let _ = send.send(result);
        });
        let result = receive.recv_timeout(START_LOCK_TIMEOUT + Duration::from_secs(2));
        drop(guard);
        worker.join().expect("The start thread must finish.");
        assert_eq!(result.expect("The lock wait must end.")?, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn daemon_outputs_refuse_links_and_truncate_or_append_regular_files()
    -> Result<(), crate::InstrumentError> {
        let host = rcmake_host::NativeHost::new()?;
        let dir = std::env::temp_dir().join(format!("rcmake-daemon-log-{}", std::process::id()));
        let _ = host.remove_dir_all(&dir);
        host.create_dir_all(&dir)?;
        let target = dir.join("target.txt");
        let log = dir.join(DAEMON_LOG);
        let monitor = dir.join(MONITOR_FILE);
        let all = rcmake_host::ReadRange::All { limit: 64 };
        host.write(&target, b"keep", WriteMode::Truncate)?;
        host.symlink(&target, &log)?;
        host.symlink(&target, &monitor)?;
        let claim = super::MonitorClaim {
            parent_pid: 17,
            daemon_pid: 51,
            parent_identity: "parent".to_owned(),
            claim_token: "claim".to_owned(),
        };
        assert!(rcmake_host::NativeHost::open_regular_output(&log).is_err());
        assert!(super::record_daemon_error(&host, &dir, "failure").is_err());
        assert!(super::write_monitor(&host, &monitor, &claim).is_err());
        assert!(read_monitor(&host, &monitor).is_err());
        assert_eq!(host.read(&target, all)?, b"keep");
        host.remove_file(&log)?;
        host.remove_file(&monitor)?;
        host.write(&log, b"old", WriteMode::Truncate)?;
        rcmake_host::NativeHost::open_regular_output(&log)?;
        assert!(host.read(&log, all)?.is_empty());
        super::record_daemon_error(&host, &dir, "failure")?;
        assert_eq!(host.read_regular(&log, 64)?, b"failure\n");
        super::write_monitor(&host, &monitor, &claim)?;
        assert_eq!(read_monitor(&host, &monitor)?, Some(claim));
        host.remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn collector_refuses_a_ready_file_that_already_exists() -> Result<(), crate::InstrumentError> {
        let host = PureHost::default();
        let ready = Path::new("/work/ready");
        let target = Path::new("/work/target");
        host.seed_file(target, b"keep")?;
        host.symlink(target, ready)?;
        let args = [
            "--build-dir".into(),
            "/work".into(),
            "--parent-pid".into(),
            "1".into(),
            "--ready-file".into(),
            path::from_native(ready),
        ];
        let error = wait_and_collect_with(&host, &args, &OsProcessOps)
            .expect_err("The collector must create the ready file.");
        assert!(matches!(
            error,
            crate::InstrumentError::Host(error) if error.kind == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(host.read_regular(target, 64)?, b"keep");
        Ok(())
    }

    #[test]
    fn forced_regeneration_claims_one_collector_and_keeps_claim_through_post_build()
    -> Result<(), crate::InstrumentError> {
        let host = Arc::new(PureHost::new(
            PathBuf::from("/work"),
            PathBuf::from("/stage/bin/ctest"),
        ));
        let build = Path::new("/build");
        let api = api_dir(build);
        let data = api.join("data");
        host.seed_file(
            &api.join("query/build.json"),
            br#"{"version":1,"hooks":["preBuild","postBuild"],"callbacks":["observe"]}"#,
        )?;
        host.env_set(TEST_PARENT_PID_ENV, Some(b"4242"));

        let claim_seen_during_post_build = Arc::new(AtomicBool::new(false));
        let claim_flag = Arc::clone(&claim_seen_during_post_build);
        let monitor_path = api.join(MONITOR_FILE);
        host.set_command_handler(move |host, request, _| {
            let stage = request.pipeline.first().expect("one stage");
            let file = path::to_native(stage.args.last().expect("index arg"));
            let index = read_json(host, &file).expect("read index");
            if let rcmake_json::Value::Object(map) = &index
                && let Some(rcmake_json::Value::String(hook)) = map.get(b"hook".as_slice())
            {
                if hook == "postBuild"
                    && read_monitor(host, &monitor_path).is_ok_and(|v| v.is_some())
                {
                    claim_flag.store(true, Ordering::SeqCst);
                }
                host.write_out(Stream::Stdout, format!("{hook}\n").as_bytes());
            }
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;

        let daemon_pid = host.system().pid;
        let ops = MockOps {
            host: Arc::clone(&host),
            parent_error: None,
            parent_identity: "123456789".to_owned(),
            daemon_pid,
            daemon_alive: AtomicBool::new(false),
            signal_ready: true,
            stay_alive_when_unready: false,
            spawn_error_log: None,
            spawned: Mutex::new(Vec::new()),
            terminated: Mutex::new(Vec::new()),
        };

        let start_args = [BString::from("/build")];
        // Initial start runs preBuild and launches one collector.
        assert_eq!(start_with(host.as_ref(), &start_args, &ops)?, 0);
        // Forced regeneration (`touch CMakeCache.txt`) re-enters with the same parent build PID:
        // must NOT re-run preBuild or spawn a second collector.
        assert_eq!(start_with(host.as_ref(), &start_args, &ops)?, 0);
        assert_eq!(ops.spawned.lock().unwrap().len(), 1);
        assert_eq!(host.stream_bytes(Stream::Stdout), "preBuild\n");

        // Run the claimed collector's `--wait-and-collect` payload.
        let spawned_args = ops.spawned.lock().unwrap()[0].clone();
        assert_eq!(spawned_args[0], "--instrument");
        assert_eq!(spawned_args[1], "--wait-and-collect");
        assert_eq!(
            wait_and_collect_with(host.as_ref(), &spawned_args[2..], &ops)?,
            0
        );
        assert!(
            claim_seen_during_post_build.load(Ordering::SeqCst),
            "monitor claim must remain alive through build snippet publication and postBuild"
        );
        assert_eq!(host.stream_bytes(Stream::Stdout), "preBuild\npostBuild\n");
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE))?.is_none());
        assert!(json_files(host.as_ref(), &data)?.is_empty());
        Ok(())
    }

    #[test]
    fn collector_launch_failure_records_error_and_leaves_no_stale_claim()
    -> Result<(), crate::InstrumentError> {
        let host = Arc::new(PureHost::new(
            PathBuf::from("/work"),
            PathBuf::from("/stage/bin/ctest"),
        ));
        let build = Path::new("/build");
        let api = api_dir(build);
        host.seed_file(&api.join("query/plain.json"), br#"{"version":1}"#)?;
        host.env_set(TEST_PARENT_PID_ENV, Some(b"7777"));

        let ops = MockOps {
            host: Arc::clone(&host),
            parent_error: None,
            parent_identity: "555".to_owned(),
            daemon_pid: 8888,
            daemon_alive: AtomicBool::new(false),
            signal_ready: false,
            stay_alive_when_unready: false,
            spawn_error_log: Some("ctest: invalid option --wait-and-collect\n".to_owned()),
            spawned: Mutex::new(Vec::new()),
            terminated: Mutex::new(Vec::new()),
        };

        let err = start_with(host.as_ref(), &[BString::from("/build")], &ops)
            .expect_err("failed collector launch must surface error");
        let message = err.to_string();
        assert!(
            message.contains("invalid option --wait-and-collect"),
            "message={message}"
        );
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE))?.is_none());
        let log_bytes = host.read(
            &api.join(DAEMON_LOG),
            rcmake_host::ReadRange::All { limit: 4096 },
        )?;
        assert!(
            String::from_utf8_lossy(&log_bytes).contains("invalid option --wait-and-collect"),
            "daemon log should preserve failure details"
        );
        Ok(())
    }

    #[test]
    fn startup_timeout_terminates_collector_and_unclaimed_collector_never_finalizes()
    -> Result<(), crate::InstrumentError> {
        let host = Arc::new(PureHost::new(
            PathBuf::from("/work"),
            PathBuf::from("/stage/bin/ctest"),
        ));
        let build = Path::new("/build");
        let api = api_dir(build);
        let data = api.join("data");
        host.seed_file(
            &api.join("query/build.json"),
            br#"{"version":1,"hooks":["postBuild"],"callbacks":["observe"]}"#,
        )?;
        host.env_set(TEST_PARENT_PID_ENV, Some(b"9191"));
        host.set_command_handler(|host, _, _| {
            host.write_out(Stream::Stdout, b"postBuild-ran\n");
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;

        let daemon_pid = host.system().pid;
        let ops = MockOps {
            host: Arc::clone(&host),
            parent_error: None,
            parent_identity: "777".to_owned(),
            daemon_pid,
            daemon_alive: AtomicBool::new(false),
            signal_ready: false,
            stay_alive_when_unready: true,
            spawn_error_log: None,
            spawned: Mutex::new(Vec::new()),
            terminated: Mutex::new(Vec::new()),
        };

        let _ = start_with(host.as_ref(), &[BString::from("/build")], &ops)
            .expect_err("ready handshake timeout must fail start");
        assert_eq!(*ops.terminated.lock().unwrap(), vec![daemon_pid]);
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE))?.is_none());

        // Even if a delayed collector somehow outlived termination and entered
        // `wait_and_collect`, its claim token is absent from `.build-monitor.pid`
        // so it must neither publish a build snippet nor invoke `postBuild`.
        let delayed_args = ops.spawned.lock().unwrap()[0].clone();
        assert_eq!(
            wait_and_collect_with(host.as_ref(), &delayed_args[2..], &ops)?,
            0
        );
        assert!(host.stream_bytes(Stream::Stdout).is_empty());
        assert!(json_files(host.as_ref(), &data)?.is_empty());
        Ok(())
    }

    #[test]
    fn parent_lookup_failure_logs_and_skips_hooks() -> Result<(), crate::InstrumentError> {
        let host = Arc::new(PureHost::new(
            PathBuf::from("/work"),
            PathBuf::from("/stage/bin/ctest"),
        ));
        // A real OS host: a failed lookup must not fall back to the
        // synchronous synthetic-host path.
        host.set_system(SystemInfo {
            sysname: BString::from("Windows"),
            ..host.system()
        })?;
        let build = Path::new("/build");
        let api = api_dir(build);
        host.seed_file(
            &api.join("query/build.json"),
            br#"{"version":1,"hooks":["preBuild","postBuild"],"callbacks":["observe"]}"#,
        )?;
        let hook_ran = Arc::new(AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_ran);
        host.set_command_handler(move |_, _, _| {
            hook_flag.store(true, Ordering::SeqCst);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        let ops = MockOps {
            host: Arc::clone(&host),
            parent_error: Some("probe".to_owned()),
            parent_identity: String::new(),
            daemon_pid: 4321,
            daemon_alive: AtomicBool::new(false),
            signal_ready: true,
            stay_alive_when_unready: false,
            spawn_error_log: None,
            spawned: Mutex::new(Vec::new()),
            terminated: Mutex::new(Vec::new()),
        };

        assert_eq!(
            start_with(host.as_ref(), &[BString::from("/build")], &ops)?,
            0
        );
        assert!(!hook_ran.load(Ordering::SeqCst), "preBuild must not run");
        assert!(ops.spawned.lock().unwrap().is_empty());
        assert!(
            host.metadata(&api.join(MONITOR_FILE), Follow::No).is_err(),
            "no monitor claim"
        );
        assert!(json_files(host.as_ref(), &api.join("data"))?.is_empty());
        let log = host.read(
            &api.join(DAEMON_LOG),
            rcmake_host::ReadRange::All { limit: 4096 },
        )?;
        assert!(
            String::from_utf8_lossy(&log)
                .contains("cannot find the parent build tool process: probe"),
            "daemon log must give the lookup failure"
        );
        Ok(())
    }
}

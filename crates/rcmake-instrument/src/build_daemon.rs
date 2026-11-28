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
use rcmake_host::{Follow, Host, ReadRange, WriteMode, path};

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

trait ProcessOps {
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
    ) -> Result<u32, InstrumentError>;
    fn terminate_child(&self, pid: u32);
}

struct OsProcessOps;

impl ProcessOps for OsProcessOps {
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
    ) -> Result<u32, InstrumentError> {
        platform::spawn_detached(exe, cwd, args, env, stderr_log)
    }

    fn terminate_child(&self, pid: u32) {
        platform::terminate_child(pid);
    }
}

fn read_monitor(host: &dyn Host, file: &Path) -> Option<MonitorClaim> {
    let bytes = host.read(file, ReadRange::All { limit: 512 }).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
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
    host.write(file, content.as_bytes(), WriteMode::Truncate)?;
    Ok(())
}

fn remove_optional(host: &dyn Host, file: &Path) {
    let _ = match host.remove_file(file) {
        Ok(()) => Ok(()),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
}

fn record_daemon_error(host: &dyn Host, api: &Path, message: &str) {
    let log = api.join(DAEMON_LOG);
    let mut line = Vec::with_capacity(message.len() + 1);
    line.extend_from_slice(message.as_bytes());
    line.push(b'\n');
    let _ = host.write(&log, &line, WriteMode::Append);
}

fn read_daemon_log(host: &dyn Host, file: &Path) -> String {
    match host.read(file, ReadRange::All { limit: 4096 }) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(_) => String::new(),
    }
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
) -> bool {
    let start = host.monotonic();
    loop {
        if host.metadata(ready_file, Follow::No).is_ok() {
            return true;
        }
        if !ops.is_alive(daemon_pid) {
            return host.metadata(ready_file, Follow::No).is_ok();
        }
        if host.monotonic().saturating_sub(start) >= READY_TIMEOUT {
            return host.metadata(ready_file, Follow::No).is_ok();
        }
        host.sleep(READY_POLL_INTERVAL);
    }
}

/// Find the PID of the native build tool (`ninja`, `make`, etc.) that invoked
/// `--start-instrumentation`.
fn native_parent_pid(host: &dyn Host) -> Option<u32> {
    if let Some(pid) = host
        .env_get(TEST_PARENT_PID_ENV)
        .and_then(|value| value.to_string().parse::<u32>().ok())
        .filter(|&pid| pid > 0)
    {
        return Some(pid);
    }
    if host.system().sysname.as_slice() == b"PureOS" {
        return None;
    }
    platform::parent_build_pid(host)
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
    let queries = read_queries(host, &build)?;
    if queries.is_empty() {
        return Ok(0);
    }
    let api = api_dir(&build);
    host.create_dir_all(&api)?;
    let _lock = host.lock_file(&api.join(START_LOCK), None)?;
    let monitor = api.join(MONITOR_FILE);
    let synthetic = host.system().sysname.as_slice() == b"PureOS";
    let parent_pid = native_parent_pid(host);
    if !synthetic && parent_pid.is_none() {
        // Parent build-tool PID lookup failed on a real OS host: abort daemon
        // startup cleanly rather than prematurely running `postBuild` or writing
        // a `build` snippet before the native build finishes.
        return Ok(0);
    }
    let parent_identity = parent_pid
        .map(|pid| ops.parent_identity(pid))
        .unwrap_or_default();
    if let (Some(parent), Some(claim)) = (parent_pid, read_monitor(host, &monitor))
        && claim.parent_pid == parent
        && claim.parent_identity == parent_identity
        && ops.is_alive(claim.daemon_pid)
    {
        return Ok(0);
    }

    run_hook(host, &build, Hook::PreBuild)?;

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
    let stderr_log = api.join(DAEMON_LOG);
    remove_optional(host, &ready_file);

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
    let daemon_pid =
        ops.spawn_detached(&exe, &build, &daemon_args, &host.env_all(), &stderr_log)?;
    let ready = wait_for_ready(host, &ready_file, daemon_pid, ops);
    remove_optional(host, &ready_file);
    if !ready {
        ops.terminate_child(daemon_pid);
        let detail = read_daemon_log(host, &stderr_log);
        let message = if detail.is_empty() {
            format!(
                "Build instrumentation collector (pid {daemon_pid}) exited before entering wait handler."
            )
        } else {
            format!("Build instrumentation collector (pid {daemon_pid}) failed to start: {detail}")
        };
        record_daemon_error(host, &api, &message);
        return Err(invalid(message));
    }

    write_monitor(
        host,
        &monitor,
        &MonitorClaim {
            parent_pid,
            daemon_pid,
            parent_identity,
            claim_token,
        },
    )?;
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

    if let Some(ready_file) = &ready_file {
        let pid_text = format!("{}\n", host.system().pid);
        let _ = host.write(ready_file, pid_text.as_bytes(), WriteMode::Truncate);
    }

    ops.wait_for_exit(host, parent_pid, parent_identity.as_deref());

    let api = api_dir(&build);
    if let Some(expected_token) = claim_token.as_deref() {
        let active = host
            .lock_file(&api.join(START_LOCK), Some(Duration::from_secs(5)))
            .ok()
            .is_some_and(|_lock| {
                read_monitor(host, &api.join(MONITOR_FILE)).is_some_and(|claim| {
                    claim.daemon_pid == host.system().pid && claim.claim_token == expected_token
                })
            });
        if !active {
            return Ok(0);
        }
    }

    let result = finalize_build(host, &build, time_start, before);
    if let Err(error) = &result {
        record_daemon_error(
            host,
            &api,
            &format!("post-build collection failed: {error}"),
        );
    }

    if let Ok(_lock) = host.lock_file(&api.join(START_LOCK), Some(Duration::from_secs(5))) {
        let monitor = api.join(MONITOR_FILE);
        if read_monitor(host, &monitor).is_some_and(|claim| {
            claim.daemon_pid == host.system().pid
                && claim_token
                    .as_deref()
                    .is_none_or(|token| claim.claim_token == token)
        }) {
            remove_optional(host, &monitor);
        }
    }

    result?;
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
    use std::fs::OpenOptions;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_host::{Host, HostError, path};
    use rustix::io::Errno;
    use rustix::process::{Pid, getppid, test_kill_process};

    use crate::InstrumentError;

    pub(super) fn parent_build_pid(_host: &dyn Host) -> Option<u32> {
        let ppid = getppid()?.as_raw_nonzero().get();
        u32::try_from(ppid).ok().filter(|&pid| pid > 1)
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
    ) -> Result<u32, InstrumentError> {
        let stderr = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(stderr_log)
            .map_or_else(|_| Stdio::null(), Stdio::from);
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
        Ok(child.id())
    }

    pub(super) fn terminate_child(pid: u32) {
        if let Ok(raw) = i32::try_from(pid)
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
    use std::fs::OpenOptions;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_host::{
        CommandSpec, Host, HostError, Input, Output, ProcessResult, RunRequest, path,
    };

    use crate::InstrumentError;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    fn powershell_path(host: &dyn Host) -> BString {
        let root = host
            .env_get(b"SystemRoot")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| BString::from(r"C:\Windows"));
        let mut full = path::to_native(&root);
        full.push(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        path::from_native(&full)
    }

    pub(super) fn parent_build_pid(host: &dyn Host) -> Option<u32> {
        let my_pid = host.system().pid;
        let script = format!(
            "$cur = {my_pid}; for ($i = 0; $i -lt 6; $i++) {{ \
             $p = Get-CimInstance Win32_Process -Filter \"ProcessId=$cur\" -ErrorAction SilentlyContinue; \
             if (-not $p) {{ break }}; \
             $pp = [int]$p.ParentProcessId; \
             if ($pp -le 0) {{ break }}; \
             $par = Get-CimInstance Win32_Process -Filter \"ProcessId=$pp\" -ErrorAction SilentlyContinue; \
             if (-not $par) {{ Write-Output $pp; break }}; \
             $name = $par.Name.ToLowerInvariant(); \
             if ($name -in @('ctest.exe','cmake.exe','rcmake.exe','cmd.exe')) {{ $cur = $pp; continue }}; \
             Write-Output $pp; break }}"
        );
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: powershell_path(host),
                args: vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    script.into(),
                ],
            }],
            cwd: host.initial_cwd(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Null,
            timeout: Some(Duration::from_secs(10)),
            tee: false,
            default_error_mode: false,
        };
        let output = host.run(&request, &mut |_, _| {}).ok()?;
        if !matches!(output.results.as_slice(), [ProcessResult::Exited(0)]) {
            return None;
        }
        std::str::from_utf8(&output.stdout)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&pid| pid > 0)
    }

    pub(super) fn parent_identity(_pid: u32) -> String {
        String::new()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Check whether a Windows PID is still alive without unsafe Win32 calls."
    )]
    fn query_alive(pid: u32) -> Option<bool> {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&output.stdout).ok()?;
        let needle = format!("\"{pid}\"");
        Some(text.lines().any(|line| line.contains(&needle)))
    }

    pub(super) fn is_alive(pid: u32) -> bool {
        query_alive(pid).unwrap_or(false)
    }

    pub(super) fn wait_for_exit(host: &dyn Host, pid: u32, _expected_identity: Option<&str>) {
        // Distinguish "target process already exited" (exit 0) from PowerShell
        // startup/runtime errors (non-zero or spawn failure) so we never finalize
        // early while the native build is still running.
        let script = format!(
            "try {{ $p = Get-Process -Id {pid} -ErrorAction Stop; $p.WaitForExit(); exit 0 }} \
             catch [System.ArgumentException] {{ exit 0 }} \
             catch {{ if ($_.FullyQualifiedErrorId -like 'NoProcessFoundForGivenId*') {{ exit 0 }} else {{ exit 2 }} }}"
        );
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: powershell_path(host),
                args: vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    script.into(),
                ],
            }],
            cwd: host.initial_cwd(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Null,
            stderr: Output::Null,
            timeout: None,
            tee: false,
            default_error_mode: false,
        };
        let waited_ok = host
            .run(&request, &mut |_, _| {})
            .is_ok_and(|out| matches!(out.results.as_slice(), [ProcessResult::Exited(0)]));
        if waited_ok {
            return;
        }
        // Fallback: poll with `tasklist` until the process is confirmed gone.
        let mut consecutive_errors = 0u32;
        loop {
            match query_alive(pid) {
                Some(true) => {
                    consecutive_errors = 0;
                    host.sleep(Duration::from_millis(50));
                }
                Some(false) => break,
                None => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= 5 {
                        break;
                    }
                    host.sleep(Duration::from_millis(50));
                }
            }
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
    ) -> Result<u32, InstrumentError> {
        let stderr = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(stderr_log)
            .map_or_else(|_| Stdio::null(), Stdio::from);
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
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        let child = command
            .spawn()
            .map_err(|error| HostError::from_io(error, Some(exe.to_path_buf())))?;
        Ok(child.id())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Terminate an unready detached build collector child on startup timeout."
    )]
    pub(super) fn terminate_child(pid: u32) {
        if pid == 0 {
            return;
        }
        let _ = Command::new("taskkill.exe")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::path::Path;

    use rcmake_base::BString;
    use rcmake_host::Host;

    use crate::InstrumentError;

    pub(super) fn parent_build_pid(_host: &dyn Host) -> Option<u32> {
        None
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
    ) -> Result<u32, InstrumentError> {
        Ok(0)
    }

    pub(super) fn terminate_child(_pid: u32) {}
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use rcmake_base::BString;
    use rcmake_host::{Host, ProcessResult, PureHost, RunOutput, Stream, WriteMode, path};

    use super::{
        DAEMON_LOG, DaemonLaunch, MONITOR_FILE, ProcessOps, TEST_PARENT_PID_ENV, build_daemon_args,
        read_monitor, start_with, wait_and_collect_with,
    };
    use crate::files::{api_dir, json_files, read_json};

    struct MockOps {
        host: Arc<PureHost>,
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
        ) -> Result<u32, crate::InstrumentError> {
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
                        WriteMode::Truncate,
                    )?;
                }
                self.daemon_alive.store(true, Ordering::SeqCst);
            } else {
                self.daemon_alive
                    .store(self.stay_alive_when_unready, Ordering::SeqCst);
            }
            Ok(self.daemon_pid)
        }

        fn terminate_child(&self, pid: u32) {
            self.terminated.lock().unwrap().push(pid);
            if pid == self.daemon_pid {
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
                if hook == "postBuild" && read_monitor(host, &monitor_path).is_some() {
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
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE)).is_none());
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
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE)).is_none());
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
        assert!(read_monitor(host.as_ref(), &api.join(MONITOR_FILE)).is_none());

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
}

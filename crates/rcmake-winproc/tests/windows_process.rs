//! Windows integration tests for `rcmake-winproc` (ADR-056).
//!
//! Two tests in this file are helper entry points. The pipe test starts this
//! test binary again with `HELPER_ENV` set and a `--exact` filter, so that
//! only one helper runs in the child process. Without `HELPER_ENV`, the
//! helpers return at once.
#![cfg(windows)]
#![allow(
    clippy::disallowed_methods,
    reason = "These tests start real Windows processes and read the test environment."
)]
#![allow(clippy::print_stdout, reason = "The helper reports a PID on stdout.")]

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rcmake_winproc::{
    ProcessHandle, SpawnedProcess, build_tool_ancestor, process_snapshot, spawn_detached_isolated,
};

const HELPER_ENV: &str = "RCMAKE_WINPROC_TEST_HELPER";
const PID_MARKER: &str = "RCMAKE_WINPROC_CHILD_PID=";
const SLEEP_SECONDS: u64 = 5;
/// How long G may still run after EOF. Windows closes the handles of an
/// exiting process before it signals the process object, so G can be seen
/// running for a short time after EOF. G sleeps `SLEEP_SECONDS`, so a child
/// that still runs after this grace did not hold the pipe.
const EXIT_GRACE: Duration = Duration::from_secs(1);

fn helper_mode() -> Option<String> {
    std::env::var(HELPER_ENV).ok()
}

/// Start this test binary with only the test `name`, and `HELPER_ENV=mode`.
fn helper_command(name: &str, mode: &str) -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(HELPER_ENV, mode);
    Ok(command)
}

/// Helper G: sleep, then exit. The parent test checks that G still runs
/// when the pipe closes.
#[test]
fn helper_sleeps() {
    if helper_mode().as_deref() == Some("sleep") {
        std::thread::sleep(Duration::from_secs(SLEEP_SECONDS));
    }
}

/// Start helper G with `spawn_detached_isolated`.
fn spawn_isolated_sleeper() -> io::Result<SpawnedProcess> {
    let exe = std::env::current_exe()?;
    let args: Vec<OsString> = ["helper_sleeps", "--exact", "--test-threads=1"]
        .into_iter()
        .map(OsString::from)
        .collect();
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, _)| !name.eq_ignore_ascii_case(HELPER_ENV))
        .collect();
    env.push((HELPER_ENV.into(), "sleep".into()));
    let stderr = OpenOptions::new().write(true).open("NUL")?;
    let cwd = std::env::current_dir()?;
    spawn_detached_isolated(&exe, &args, &cwd, &env, &stderr)
}

/// Helper H: start G and print its PID. Mode `isolated` uses
/// `spawn_detached_isolated`. Mode `inherit` uses `std::process::Command`
/// (the defect that ADR-056 fixes) as a control.
#[test]
fn helper_spawns_sleeper() -> io::Result<()> {
    let Some(mode) = helper_mode() else {
        return Ok(());
    };
    let pid = match mode.as_str() {
        "isolated" => spawn_isolated_sleeper()?.pid(),
        "inherit" => helper_command("helper_sleeps", "sleep")?.spawn()?.id(),
        _ => return Ok(()),
    };
    // With `--nocapture`, the harness writes `test helper_spawns_sleeper ... `
    // with no line ending before the test runs. The first line feed puts the
    // marker at the start of a new line.
    println!("\n{PID_MARKER}{pid}");
    Ok(())
}

/// Whether `handle` still runs `EXIT_GRACE` after the call.
fn runs_after_grace(handle: &ProcessHandle) -> io::Result<bool> {
    let start = Instant::now();
    while handle.is_running()? {
        if start.elapsed() >= EXIT_GRACE {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(false)
}

/// Run helper H in `mode` with stdout on a new pipe. Read the pipe to EOF.
/// Return G's PID and whether G still ran `EXIT_GRACE` after EOF.
fn run_pipe_case(mode: &str) -> io::Result<(u32, bool)> {
    let (reader, writer) = io::pipe()?;
    let mut helper = {
        let mut command = helper_command("helper_spawns_sleeper", mode)?;
        command
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::null());
        // Dropping `command` closes this process's copy of `writer`.
        command.spawn()?
    };
    // Open G as soon as its PID arrives. The open handle keeps the identifier
    // valid, so a reused identifier cannot affect the result.
    let mut child: Option<(u32, ProcessHandle)> = None;
    let mut output = String::new();
    for line in BufReader::new(reader).lines() {
        let line = line?;
        if child.is_none()
            && let Some(pid) = line
                .split_once(PID_MARKER)
                .and_then(|(_, pid)| pid.trim_end().parse::<u32>().ok())
        {
            let handle = ProcessHandle::open(pid)?
                .ok_or_else(|| io::Error::other(format!("child {pid} exited too early")))?;
            child = Some((pid, handle));
        }
        output.push_str(&line);
        output.push('\n');
    }
    // EOF: no process holds the pipe writer any more.
    let status = helper.wait()?;
    assert!(status.success(), "helper failed: {status}\n{output}");
    let (pid, handle) = child.ok_or_else(|| io::Error::other(format!("no PID in:\n{output}")))?;
    let running = runs_after_grace(&handle)?;
    handle.wait()?;
    Ok((pid, running))
}

#[test]
fn isolated_child_does_not_hold_parent_pipe() -> io::Result<()> {
    if helper_mode().is_some() {
        return Ok(());
    }
    // Control: a child started by std inherits the pipe, so EOF comes only
    // after the child exits. This proves that the test detects the defect.
    let (_, control_running) = run_pipe_case("inherit")?;
    assert!(
        !control_running,
        "the std child must hold the pipe until it exits"
    );

    // The isolated child gets only NUL and stderr, so EOF comes when the
    // helper exits, while the child still sleeps.
    let (pid, isolated_running) = run_pipe_case("isolated")?;
    assert!(pid > 0);
    assert!(
        isolated_running,
        "the isolated child must not hold the parent pipe open"
    );
    Ok(())
}

#[test]
fn spawned_process_terminates_by_handle() -> io::Result<()> {
    if helper_mode().is_some() {
        return Ok(());
    }
    let child = spawn_isolated_sleeper()?;
    assert!(child.pid() > 0);
    assert!(child.handle().is_running()?);
    child.terminate()?;
    child.handle().wait()?;
    assert!(!child.handle().is_running()?);
    // A second call after the exit is not an error.
    child.terminate()?;
    Ok(())
}

#[test]
fn ancestor_skips_listed_names() -> io::Result<()> {
    if helper_mode().is_some() {
        return Ok(());
    }
    let me = std::process::id();
    let snapshot = process_snapshot()?;
    let parent = snapshot
        .iter()
        .find(|entry| entry.pid == me)
        .map(|entry| entry.parent_pid)
        .ok_or_else(|| io::Error::other("the test process is not in the snapshot"))?;
    assert!(parent > 0);
    assert_eq!(build_tool_ancestor(me, &[], 1)?, Some(parent));

    let Some(parent_entry) = snapshot.iter().find(|entry| entry.pid == parent) else {
        return Ok(());
    };
    let grandparent_name = snapshot
        .iter()
        .find(|entry| entry.pid == parent_entry.parent_pid)
        .map(|entry| entry.exe.clone());
    if grandparent_name.is_some_and(|name| name.eq_ignore_ascii_case(&parent_entry.exe)) {
        // The walk would skip the grandparent too. The unit tests cover
        // that case.
        return Ok(());
    }
    let skip = [parent_entry.exe.as_str()];
    assert_eq!(
        build_tool_ancestor(me, &skip, 2)?,
        Some(parent_entry.parent_pid)
    );
    assert_eq!(build_tool_ancestor(me, &skip, 1)?, None);
    Ok(())
}

#[test]
fn handle_wait_and_identity() -> io::Result<()> {
    if helper_mode().is_some() {
        return Ok(());
    }
    assert!(ProcessHandle::open(0)?.is_none());
    // Windows process identifiers are multiples of 4, so 3 never exists.
    assert!(ProcessHandle::open(3)?.is_none());

    let mut child = Command::new("cmd.exe")
        .args(["/D", "/C", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // `child` keeps its process handle open, so the identifier stays valid.
    let handle = ProcessHandle::open(child.id())?
        .ok_or_else(|| io::Error::other("cannot open the child process"))?;
    let created = handle.creation_time()?;
    assert!(created > 0);
    handle.wait()?;
    assert!(!handle.is_running()?);
    assert_eq!(handle.creation_time()?, created);
    assert!(child.wait()?.success());

    let me = ProcessHandle::open(std::process::id())?
        .ok_or_else(|| io::Error::other("cannot open the test process"))?;
    assert!(me.is_running()?);
    Ok(())
}

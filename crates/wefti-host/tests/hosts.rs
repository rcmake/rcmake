//! Run the shared host checks and exercise process input and output.

use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use rustix::io::Errno;
use wefti_base::BString;
#[cfg(unix)]
use wefti_host::ReadRange;
use wefti_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, PureHost, RunOutput,
    RunRequest, Stream, WriteMode, conformance,
};

#[test]
fn native_conformance() {
    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    conformance::run_all(&host, temp.path());
}

#[test]
fn native_scratch_file_uses_the_requested_directory_without_leaving_a_file()
-> Result<(), Box<dyn std::error::Error>> {
    use std::io::{Read, Seek, Write};

    let host = wefti_host::MemoHost::new(wefti_host::NoProcessHost::new(NativeHost::new()?));
    let directory = tempfile::tempdir()?;
    let missing = directory.path().join("missing");
    assert!(host.scratch_file_in(&missing).is_err());
    {
        let mut scratch = host.scratch_file_in(directory.path())?;
        scratch.write_all(b"archive payload")?;
        scratch.rewind()?;
        let mut payload = Vec::new();
        scratch.read_to_end(&mut payload)?;
        assert_eq!(payload, b"archive payload");
        #[cfg(unix)]
        assert!(host.read_dir(directory.path())?.is_empty());
    }
    assert!(host.read_dir(directory.path())?.is_empty());
    Ok(())
}

#[cfg(windows)]
#[test]
fn native_windows_system_values_and_path_validation() {
    let host = NativeHost::new().expect("native host");
    let info = host.system();
    assert_eq!(info.sysname, "Windows");
    assert!(!info.hostname.is_empty());
    assert!(!info.release.is_empty());
    assert!(!info.version.is_empty());
    assert!(host.initial_cwd().is_absolute());
    assert!(
        host.metadata(Path::new("/work"), Follow::No)
            .is_err_and(|error| error.kind == std::io::ErrorKind::InvalidInput)
    );
    host.env_set(b"example", Some(b"value"));
    assert_eq!(host.env_get(b"EXAMPLE"), Some(BString::from("value")));
}

#[test]
fn pure_conformance() {
    conformance::run_all(&PureHost::default(), Path::new("/work/conformance"));
}

#[test]
fn pure_host_gives_new_entries_to_the_effective_user() -> wefti_host::HostResult<()> {
    let host = PureHost::default();
    assert_eq!(host.effective_uid(), Some(0));
    host.create_dir_all(Path::new("/system"))?;
    assert_eq!(
        host.metadata(Path::new("/system"), Follow::No)?.owner,
        Some(0)
    );

    host.set_effective_uid(Some(1000))?;
    assert_eq!(host.effective_uid(), Some(1000));
    host.create_private_dir(Path::new("/mine"))?;
    let mine = host.metadata(Path::new("/mine"), Follow::No)?;
    assert_eq!((mine.mode, mine.owner), (0o700, Some(1000)));

    host.set_owner(Path::new("/mine"), Some(1001))?;
    assert_eq!(
        host.metadata(Path::new("/mine"), Follow::No)?.owner,
        Some(1001)
    );
    Ok(())
}

#[test]
fn pure_host_private_dir_does_not_follow_a_final_symlink() -> wefti_host::HostResult<()> {
    let host = PureHost::default();
    host.create_dir_all(Path::new("/target"))?;
    host.symlink(Path::new("/target"), Path::new("/link"))?;
    let result = host.create_private_dir(Path::new("/link"));
    assert!(result.is_err_and(|error| error.kind == std::io::ErrorKind::AlreadyExists));
    assert_eq!(host.metadata(Path::new("/target"), Follow::No)?.mode, 0o755);
    Ok(())
}

#[test]
fn pure_host_reports_a_replaced_system() -> wefti_host::HostResult<()> {
    let host = PureHost::default();
    let mut system = host.system();
    system.sysname = BString::from("Windows");
    host.set_system(system.clone())?;
    assert_eq!(host.system(), system);
    Ok(())
}

#[cfg(unix)]
fn shell(command: &str) -> CommandSpec {
    CommandSpec {
        program: BString::from("/bin/sh"),
        args: vec![BString::from("-c"), BString::from(command)],
    }
}

fn request(cwd: &Path, pipeline: Vec<CommandSpec>) -> RunRequest {
    RunRequest {
        pipeline,
        cwd: cwd.to_path_buf(),
        env: Vec::new(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(Duration::from_secs(5)),
        tee: false,
        default_error_mode: false,
    }
}

#[cfg(unix)]
#[test]
fn native_pipeline_with_bytes_and_explicit_environment() {
    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    let cwd = host.canonicalize(temp.path()).expect("cwd");
    host.env_set(b"WEFTI_HIDDEN", Some(b"hidden"));
    let mut req = request(
        &cwd,
        vec![
            shell(
                "printf '%s:%s:%s\\n' \"$WEFTI_VALUE\" \"${WEFTI_HIDDEN-unset}\" \"$PWD\"; /bin/cat; printf first >&2",
            ),
            shell("/usr/bin/tr '[:lower:]' '[:upper:]'"),
            shell("/bin/cat"),
        ],
    );
    req.env
        .push((BString::from("WEFTI_VALUE"), BString::from("visible")));
    let input = b"abc\0def\n".repeat(32_768);
    req.stdin = Input::Bytes(input.clone());
    let result = host
        .run(&req, &mut |_, _| panic!("tee disabled"))
        .expect("run");
    assert_eq!(result.results, vec![ProcessResult::Exited(0); 3]);
    let mut expected = format!("visible:unset:{}\n", cwd.display()).into_bytes();
    expected.extend(input);
    expected.make_ascii_uppercase();
    assert_eq!(result.stdout, expected);
    assert_eq!(result.stderr, b"first");
}

#[cfg(unix)]
#[test]
fn native_shares_stdout_and_stderr_with_tee() {
    let host = NativeHost::new().expect("native host");
    let mut req = request(
        &host.initial_cwd(),
        vec![shell("printf a; printf b >&2; printf c; printf d >&2")],
    );
    req.stderr = Output::SharedWithStdout;
    req.tee = true;
    let mut chunks = Vec::new();
    let result = host
        .run(&req, &mut |stream, bytes| {
            assert_eq!(stream, Stream::Stdout);
            chunks.extend_from_slice(bytes);
        })
        .expect("run");
    assert_eq!(result.results, [ProcessResult::Exited(0)]);
    assert_eq!(result.stdout, b"abcd");
    assert!(result.stderr.is_empty());
    assert_eq!(chunks, result.stdout);
}

#[cfg(unix)]
#[test]
fn native_process_file_redirection_and_spawn_failure() {
    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    let input = temp.path().join("input");
    let output = temp.path().join("output");
    host.write(&input, b"bytes", WriteMode::CreateNew)
        .expect("input");
    host.write(&output, b"old", WriteMode::CreateNew)
        .expect("output");
    let mut req = request(temp.path(), vec![shell("/bin/cat; printf error >&2")]);
    req.stdin = Input::File(input);
    req.stdout = Output::File {
        path: output.clone(),
        append: false,
    };
    req.stderr = Output::SharedWithStdout;
    let result = host.run(&req, &mut |_, _| {}).expect("run");
    assert_eq!(result.results, [ProcessResult::Exited(0)]);
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    req.stdout = Output::File {
        path: output.clone(),
        append: true,
    };
    req.stderr = Output::Null;
    host.run(&req, &mut |_, _| {}).expect("run");
    assert_eq!(
        host.read(&output, ReadRange::All { limit: 64 })
            .expect("output"),
        b"byteserrorbytes"
    );

    let missing = CommandSpec {
        program: BString::from("/nonexistent/wefti-host-test"),
        args: Vec::new(),
    };
    let req = request(temp.path(), vec![missing, shell("/bin/cat")]);
    let result = host.run(&req, &mut |_, _| {}).expect("run");
    assert!(
        matches!(result.results.as_slice(), [ProcessResult::SpawnFailed(err), ProcessResult::Exited(0)] if err.errno == Some(Errno::NOENT.raw_os_error()))
    );
}

#[cfg(unix)]
#[test]
fn native_timeout_kills_pipeline_and_descendants() {
    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    let mut req = request(
        temp.path(),
        vec![
            shell("(/bin/sleep 5; : > survived) & wait"),
            shell("/bin/cat"),
        ],
    );
    req.timeout = Some(Duration::from_millis(250));
    req.stdin = Input::Bytes(vec![0; 1_048_576]);
    let start = host.monotonic();
    let result = host.run(&req, &mut |_, _| {}).expect("run");
    assert_eq!(
        result.results,
        [ProcessResult::TimedOut, ProcessResult::TimedOut]
    );
    assert!(host.monotonic() - start < Duration::from_secs(4));
}

#[test]
fn pure_process_hook_and_virtual_io() {
    let host = PureHost::default();
    let path = Path::new("/work/seed/nested");
    host.seed_file(path, b"fixture").expect("seed file");
    let original = host.metadata(path, Follow::Yes).expect("metadata");
    host.write(path, b"!", WriteMode::Append).expect("append");
    let changed = host.metadata(path, Follow::Yes).expect("metadata");
    assert!(changed.atime > original.atime && changed.mtime > original.mtime);

    host.seed_stdin(b"abc").expect("seed stdin");
    assert_eq!(host.read_stdin(1).expect("stdin"), b"a");
    let command = CommandSpec {
        program: BString::from("scripted"),
        args: Vec::new(),
    };
    let mut req = request(&host.initial_cwd(), vec![command.clone()]);
    host.set_command_handler(move |host, req, emit| {
        assert_eq!(req.pipeline.as_slice(), std::slice::from_ref(&command));
        let stdout = host.read_stdin(5)?;
        host.write_out(Stream::Stderr, b"logged");
        emit(Stream::Stdout, &stdout);
        Ok(RunOutput {
            stdout,
            results: vec![ProcessResult::Exited(2)],
            ..RunOutput::default()
        })
    })
    .expect("handler");
    req.tee = true;
    let mut chunks = Vec::new();
    let result = host
        .run(&req, &mut |stream, bytes| {
            chunks.push((stream, bytes.to_vec()))
        })
        .expect("run");
    assert_eq!(result.results, [ProcessResult::Exited(2)]);
    assert_eq!(result.stdout, b"bc");
    assert_eq!(chunks, [(Stream::Stdout, b"bc".to_vec())]);
    assert_eq!(host.stream_bytes(Stream::Stderr), BString::from("logged"));
    assert_eq!(host.events().len(), 1);
    assert!(host.read_stdin(5).expect("stdin").is_empty());
}

#[cfg(unix)]
#[test]
fn native_timeout_after_pipeline_leader_exits() {
    let host = NativeHost::new().expect("native host");
    let mut req = request(
        &host.initial_cwd(),
        vec![shell("/bin/sleep 5 & printf 'started'")],
    );
    req.timeout = Some(Duration::from_millis(500));
    let result = host.run(&req, &mut |_, _| {}).expect("run");
    assert_eq!(result.stdout, b"started");
    assert_eq!(result.results, [ProcessResult::TimedOut]);
}

#[test]
fn pure_symlink_hop_limit() {
    let host = PureHost::default();
    let base = Path::new("/work");
    host.seed_file(&base.join("0"), b"target").expect("seed");
    for hop in 1..=41 {
        host.symlink(
            Path::new(&(hop - 1).to_string()),
            &base.join(hop.to_string()),
        )
        .expect("link");
    }
    assert_eq!(
        host.canonicalize(&base.join("40")).expect("resolve"),
        base.join("0")
    );
    assert_eq!(
        host.canonicalize(&base.join("41"))
            .expect_err("link limit")
            .os_message,
        "Too many levels of symbolic links"
    );
}

/// Hold a lock in a second thread. The waiting thread must get the lock after the
/// release, both without a timeout and with a timeout that is long enough.
fn check_lock_wait(host: &(dyn Host + Sync), path: &Path) -> Result<(), String> {
    for timeout in [None, Some(Duration::from_secs(30))] {
        let guard = host
            .lock_file(path, Some(Duration::ZERO))
            .map_err(|err| format!("first lock: {err}"))?;
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| host.lock_file(path, timeout).map(|_| ()));
            std::thread::sleep(Duration::from_millis(50));
            drop(guard);
            match waiter.join() {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(format!("waiting lock: {err}")),
                Err(_) => Err("the waiting thread panicked".to_owned()),
            }
        })?;
    }
    Ok(())
}

#[test]
fn native_lock_waits_for_release() {
    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    assert_eq!(
        check_lock_wait(&host, &temp.path().join("wait.lock")),
        Ok(())
    );
}

#[test]
fn pure_lock_waits_for_release() {
    let host = PureHost::default();
    host.create_dir_all(Path::new("/work"))
        .expect("work directory");
    assert_eq!(check_lock_wait(&host, Path::new("/work/wait.lock")), Ok(()));
}

#[test]
fn pure_host_keeps_virtual_roots_and_resolves_cross_root_links() -> wefti_host::HostResult<()> {
    let host = PureHost::default();
    host.seed_file(Path::new(r"C:\new\file"), b"N")?;
    host.seed_file(Path::new(r"\virtual\new\file"), b"V")?;
    assert!(host.metadata(Path::new("C:/new/file"), Follow::No).is_ok());
    assert!(
        host.metadata(Path::new("/virtual/new/file"), Follow::No)
            .is_ok()
    );
    let cases = [
        (
            "/work/tree/item",
            r"\work/tree/item",
            "/work/tree/item",
            b'P',
        ),
        (
            "C:/work/tree/item",
            r"c:\work\tree\item",
            "C:/work/tree/item",
            b'C',
        ),
        (
            "D:/work/tree/item",
            r"D:\work\tree\item",
            "D:/work/tree/item",
            b'D',
        ),
        (
            "//server/share/work/tree/item",
            r"\\server\share\work\tree\item",
            "//server/share/work/tree/item",
            b'U',
        ),
    ];
    let range = wefti_host::ReadRange::All { limit: 1 };
    for (file, alias, canonical, value) in cases {
        host.seed_file(Path::new(file), &[value])?;
        assert_eq!(host.read(Path::new(alias), range)?, [value]);
        assert_eq!(
            wefti_host::path::from_native(&host.canonicalize(Path::new(alias))?),
            canonical
        );
    }
    host.seed_file(Path::new("/server/share/work/tree/item"), b"S")?;
    assert_eq!(
        host.read(Path::new("//server/share/work/tree/item"), range)?,
        b"U"
    );
    for (file, value) in [
        ("/../../work/tree/item", b'P'),
        ("C:/../../work/tree/item", b'C'),
        ("//server/share/../../work/tree/item", b'U'),
    ] {
        assert_eq!(host.read(Path::new(file), range)?, [value]);
    }

    host.symlink(Path::new(r"C:\work\tree"), Path::new("/work/drive"))?;
    host.symlink(Path::new("/work/tree"), Path::new("D:/work/synthetic"))?;
    host.symlink(Path::new(r"..\tree"), Path::new("D:/work/tree/relative"))?;
    host.symlink(
        Path::new(r"\\server\share\work\tree"),
        Path::new("C:/work/share"),
    )?;
    for (file, value) in [
        ("/work/drive/item", b'C'),
        ("D:/work/synthetic/item", b'P'),
        ("D:/work/tree/relative/item", b'D'),
        ("C:/work/share/item", b'U'),
    ] {
        assert_eq!(host.read(Path::new(file), range)?, [value]);
    }

    assert!(host.read(Path::new("C:work/tree/item"), range).is_err());
    assert!(host.create_dir_all(Path::new("C:work")).is_err());
    for root in ["/", r"\", r"C:\", "//server/share", r"\\server\share\"] {
        assert!(host.remove_dir_all(Path::new(root)).is_err());
    }
    assert!(host.remove_dir_all(Path::new("C:/work/tree/.")).is_err());
    assert!(host.remove_dir_all(Path::new("C:/work/tree/..")).is_err());
    host.remove_dir_all(Path::new(r"c:\work\tree\"))?;
    host.remove_dir_all(Path::new(r"\work/tree/"))?;
    assert!(
        host.metadata(Path::new("C:/work/tree"), Follow::No)
            .is_err()
    );
    assert!(host.metadata(Path::new("/work/tree"), Follow::No).is_err());
    assert_eq!(host.read(Path::new("D:/work/tree/item"), range)?, b"D");
    assert_eq!(
        host.read(Path::new("//server/share/work/tree/item"), range)?,
        b"U"
    );
    host.create_dir_all(Path::new("C:/work/empty"))?;
    host.remove_dir(Path::new(r"C:\work\empty\"))?;
    Ok(())
}

#[test]
fn memo_host_fresh_metadata_bypasses_the_cache() -> wefti_host::HostResult<()> {
    let base = std::sync::Arc::new(PureHost::default());
    let dir = Path::new("/work/dir");
    base.create_dir_all(dir)?;
    let memo = wefti_host::MemoHost::from_shared(std::sync::Arc::clone(&base));
    assert_eq!(memo.metadata(dir, Follow::No)?.mode, 0o755);
    // A change through another handle is invisible to the cache, but not to a fresh read.
    base.set_permissions(dir, 0o777)?;
    assert_eq!(memo.metadata(dir, Follow::No)?.mode, 0o755);
    assert_eq!(memo.metadata_fresh(dir, Follow::No)?.mode, 0o777);
    Ok(())
}

#[test]
fn host_adapters_follow_the_shared_contract() {
    let root = Path::new("/work/conformance");
    let memo = wefti_host::MemoHost::new(PureHost::default());
    conformance::run_all(&memo, root);

    let no_process = wefti_host::NoProcessHost::new(PureHost::default());
    conformance::run_all(&no_process, root);
}

mod forwarding {
    use std::path::Path;
    use std::sync::Arc;

    struct Adapter {
        base: Arc<dyn wefti_host::Host>,
    }

    impl wefti_host::Host for Adapter {
        wefti_host::forward_host!(base, fs, env, process, services);
    }

    #[test]
    fn exports_all_groups_to_other_crates() {
        let host = Adapter {
            base: Arc::new(wefti_host::NoProcessHost::new(
                wefti_host::PureHost::default(),
            )),
        };
        wefti_host::conformance::run_all(&host, Path::new("/work/conformance"));
        assert!(!wefti_host::Host::supports_process_execution(&host));
    }
}

#[test]
fn pure_streamed_output_reaches_the_callback_and_not_the_capture() {
    let host = PureHost::default();
    host.set_command_handler(|_, _, emit| {
        emit(Stream::Stderr, b"live");
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: vec![b'x'; 4096],
            stderr: b"live".to_vec(),
        })
    })
    .expect("handler");
    let command = CommandSpec {
        program: BString::from("scripted"),
        args: Vec::new(),
    };
    let mut req = request(&host.initial_cwd(), vec![command]);
    req.stdout = Output::Stream;
    let mut chunks = Vec::new();
    let output = host
        .run_bounded_streaming(&req, 16, &mut |stream, bytes| {
            chunks.push((stream, bytes.len()));
        })
        .expect("run");
    assert_eq!(chunks, [(Stream::Stdout, 4096)]);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"live");
}

#[cfg(unix)]
#[test]
fn native_streamed_output_is_outside_the_capture_limit() {
    let host = NativeHost::new().expect("native host");
    let mut req = request(
        &host.initial_cwd(),
        vec![shell("head -c 1048576 /dev/zero; printf err >&2")],
    );
    req.stdout = Output::Stream;
    let mut streamed = 0;
    let output = host
        .run_bounded_streaming(&req, 8, &mut |stream, bytes| {
            assert_eq!(stream, Stream::Stdout);
            streamed += bytes.len();
        })
        .expect("run");
    assert_eq!(streamed, 1 << 20);
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"err");
    assert_eq!(output.results, [ProcessResult::Exited(0)]);
}

#[cfg(unix)]
#[test]
fn native_unix_fast_exit_signal_and_bounded_paths() {
    let host = NativeHost::new().expect("native host");
    let cwd = host.initial_cwd();

    // Fast path (timeout = None) across 0-capture, 1-capture, and 2-capture shapes.
    for (stdout, stderr, expected_out, expected_err) in [
        (Output::Null, Output::Null, b"".as_slice(), b"".as_slice()),
        (Output::Capture, Output::Null, b"ok", b""),
        (Output::Capture, Output::SharedWithStdout, b"okerr", b""),
        (Output::Capture, Output::Capture, b"ok", b"err"),
    ] {
        let mut req = request(&cwd, vec![shell("printf ok; printf err >&2")]);
        req.timeout = None;
        req.stdout = stdout;
        req.stderr = stderr.clone();
        let out = host.run(&req, &mut |_, _| {}).expect("fast path run");
        assert_eq!(out.results, [ProcessResult::Exited(0)]);
        assert_eq!(out.stdout, expected_out);
        assert_eq!(out.stderr, expected_err);
    }

    // Signal classification on both fast path (timeout = None) and supervised path (timeout = Some).
    for timeout in [None, Some(Duration::from_secs(5))] {
        let mut req = request(&cwd, vec![shell("kill -9 $$")]);
        req.timeout = timeout;
        let out = host.run(&req, &mut |_, _| {}).expect("signaled child");
        assert_eq!(out.results, [ProcessResult::Signaled(9)]);
    }

    // Output limit enforcement on 1-capture no-timeout, 2-capture no-timeout, and 2-capture timed.
    for (stderr, timeout) in [
        (Output::SharedWithStdout, None),
        (Output::Capture, None),
        (Output::Capture, Some(Duration::from_secs(5))),
    ] {
        let mut req = request(
            &cwd,
            vec![shell(
                "head -c 65536 /dev/zero; head -c 65536 /dev/zero >&2",
            )],
        );
        req.timeout = timeout;
        req.stderr = stderr.clone();
        assert!(
            host.run_bounded(&req, 128).is_err(),
            "expected output limit error for stderr={stderr:?} timeout={timeout:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_unix_multistage_partial_exit_and_graceful_timeout() {
    let host = NativeHost::new().expect("native host");
    let cwd = host.initial_cwd();

    // Stage 1 exits immediately while stage 0 blocks until timeout: stage 1 keeps its exit code.
    let mut req = request(&cwd, vec![shell("/bin/sleep 5"), shell("exit 7")]);
    req.timeout = Some(Duration::from_millis(250));
    let out = host.run(&req, &mut |_, _| {}).expect("partial timeout");
    assert_eq!(
        out.results,
        [ProcessResult::TimedOut, ProcessResult::Exited(7)]
    );

    // Graceful timeout via run_controlled: child handles SIGTERM and exits within grace period.
    let mut req = request(
        &cwd,
        vec![shell(
            "trap 'printf caught; exit 0' TERM; printf ready; while :; do /bin/sleep 0.05; done",
        )],
    );
    req.timeout = Some(Duration::from_millis(200));
    let graceful = wefti_host::GracefulTimeout {
        signal: wefti_host::TimeoutSignal::Terminate,
        grace: Duration::from_secs(2),
    };
    let mut saw_ready = false;
    let controlled = host
        .run_controlled(
            &req,
            Some(graceful),
            Some(Duration::from_secs(5)),
            &mut |_, bytes| {
                if bytes.windows(5).any(|w| w == b"ready") {
                    saw_ready = true;
                }
                None
            },
        )
        .expect("graceful controlled run");
    assert!(saw_ready);
    assert!(controlled.output.stdout.ends_with(b"caught"));
    assert_eq!(controlled.output.results, [ProcessResult::TimedOut]);
    assert_eq!(
        controlled.timeout_signal,
        Some(wefti_host::TimeoutSignal::Terminate)
    );
}

#[cfg(unix)]
#[test]
fn native_timeout_and_output_limit_do_not_hang_on_detached_pipe_holder() {
    struct PidFileGuard<'a> {
        host: &'a NativeHost,
        path: std::path::PathBuf,
    }

    impl Drop for PidFileGuard<'_> {
        fn drop(&mut self) {
            if let Ok(bytes) = self.host.read(&self.path, ReadRange::All { limit: 128 })
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(first) = text.split_whitespace().next()
                && let Ok(raw) = first.parse::<i32>()
                && raw > 0
                && let Some(pid) = rustix::process::Pid::from_raw(raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }

    // Portable helper that forks a child, calls `setsid()` to place it in a new session and
    // process group, writes `<holder_pid> <holder_pgid> <parent_pgid>` to `$1`, signals readiness
    // over a pipe before the parent continues, and then sleeps while holding the inherited pipe.
    let detach_script = |pid_name: &str, redirect: &str| {
        format!(
            concat!(
                "if command -v python3 >/dev/null 2>&1; then ",
                "python3 -c 'import os, sys, time\n",
                "r, w = os.pipe()\n",
                "pp = os.getpgrp()\n",
                "pid = os.fork()\n",
                "if pid == 0:\n",
                "    os.close(r)\n",
                "    os.setsid()\n",
                "    hp = os.getpgrp()\n",
                "    with open(sys.argv[1], \"w\") as f:\n",
                "        f.write(f\"{{os.getpid()}} {{hp}} {{pp}}\\n\")\n",
                "    os.write(w, b\"1\")\n",
                "    os.close(w)\n",
                "    time.sleep(10)\n",
                "    os._exit(0)\n",
                "os.close(w)\n",
                "os.read(r, 1)\n",
                "os.close(r)' {pid_name} {redirect}; ",
                "else ",
                "perl -MPOSIX=setsid -e 'pipe(my $r, my $w) or die; my $pp = getpgrp(0); ",
                "my $pid = fork(); die unless defined $pid; if ($pid == 0) {{ close $r; ",
                "setsid() or die; my $hp = getpgrp(0); open(my $f, \">\", $ARGV[0]) or die; ",
                "print $f \"$$ $hp $pp\\n\"; close $f; syswrite($w, \"1\"); close $w; ",
                "sleep 10; exit 0; }} close $w; my $b; sysread($r, $b, 1); close $r;' ",
                "{pid_name} {redirect}; fi"
            ),
            pid_name = pid_name,
            redirect = redirect,
        )
    };

    let parse_pid_info = |host: &NativeHost, path: &Path| -> (i32, i32, i32) {
        let bytes = host
            .read(path, ReadRange::All { limit: 128 })
            .expect("read pid file");
        let text = std::str::from_utf8(&bytes).expect("utf8 pid file");
        let nums: Vec<i32> = text
            .split_whitespace()
            .map(|part| part.parse::<i32>().expect("pid integer"))
            .collect();
        assert_eq!(nums.len(), 3, "expected '<pid> <pgid> <parent_pgid>'");
        (nums[0], nums[1], nums[2])
    };

    let host = NativeHost::new().expect("native host");
    let temp = tempfile::tempdir().expect("temporary directory");
    let inherited_path = host
        .env_get(b"PATH")
        .unwrap_or_else(|| BString::from("/usr/bin:/bin"));

    // 1. Supervised timeout path: a detached session leader keeps stdout open after the stage
    // exits and its process group is killed.
    let pid_file = temp.path().join("holder.pid");
    let _guard1 = PidFileGuard {
        host: &host,
        path: pid_file.clone(),
    };
    let mut req = request(
        temp.path(),
        vec![shell(&format!(
            "{}; printf started",
            detach_script("holder.pid", "2>/dev/null")
        ))],
    );
    req.env
        .push((BString::from("PATH"), inherited_path.clone()));
    // The timeout must let `python3` start and print under a loaded CI runner. The holder
    // sleeps 10 s, so the elapsed-time check below still detects a hang.
    req.timeout = Some(Duration::from_millis(1500));
    let start = host.monotonic();
    let result = host.run(&req, &mut |_, _| {}).expect("run");
    let elapsed = host.monotonic() - start;
    let (holder_pid, holder_pgid, parent_pgid) = parse_pid_info(&host, &pid_file);
    assert_eq!(holder_pid, holder_pgid);
    assert_ne!(holder_pgid, parent_pgid);
    assert_eq!(result.stdout, b"started");
    assert_eq!(result.results, [ProcessResult::TimedOut]);
    assert!(
        elapsed < Duration::from_secs(6),
        "timed-out run hung waiting on detached stdout holder ({elapsed:?})"
    );

    // 2. Dual-capture no-timeout fast path: stdout exceeds output limit while a detached session
    // leader keeps stderr open.
    let pid_file2 = temp.path().join("holder2.pid");
    let _guard2 = PidFileGuard {
        host: &host,
        path: pid_file2.clone(),
    };
    let mut req = request(
        temp.path(),
        vec![shell(&format!(
            "{}; head -c 65536 /dev/zero",
            detach_script("holder2.pid", ">/dev/null")
        ))],
    );
    req.env.push((BString::from("PATH"), inherited_path));
    req.timeout = None;
    req.stdout = Output::Capture;
    req.stderr = Output::Capture;
    let start = host.monotonic();
    let bounded = host.run_bounded(&req, 128);
    let elapsed = host.monotonic() - start;
    let (holder_pid2, holder_pgid2, parent_pgid2) = parse_pid_info(&host, &pid_file2);
    assert_eq!(holder_pid2, holder_pgid2);
    assert_ne!(holder_pgid2, parent_pgid2);
    assert!(bounded.is_err(), "expected output limit error");
    assert!(
        elapsed < Duration::from_secs(3),
        "output-limit fast path hung waiting on detached stderr holder ({elapsed:?})"
    );

    // 3. Closing both capture pipes before reading large `Input::Bytes` without a deadline must
    // NOT cancel/truncate the stdin feed thread.
    let stdin_copy = temp.path().join("stdin_copy.bin");
    let payload = b"stdin-payload-0123456789\n".repeat(16_384);
    let mut req = request(
        temp.path(),
        vec![shell("exec >/dev/null 2>&1; /bin/cat > stdin_copy.bin")],
    );
    req.timeout = None;
    req.stdin = Input::Bytes(payload.clone());
    req.stdout = Output::Capture;
    req.stderr = Output::Capture;
    let result = host.run(&req, &mut |_, _| {}).expect("stdin drain run");
    assert_eq!(result.results, [ProcessResult::Exited(0)]);
    assert!(result.stdout.is_empty() && result.stderr.is_empty());
    assert_eq!(
        host.read(
            &stdin_copy,
            ReadRange::All {
                limit: payload.len() as u64 + 1,
            },
        )
        .expect("read stdin copy"),
        payload
    );
}

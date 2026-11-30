//! Compare in-process `rcmake -E` results with the results of the `rcmake` child.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_cli::InProcessToolEHost;
use rcmake_host::{
    CommandSpec, Host, HostResult, Input, NativeHost, Output, RunOutput, RunRequest, Stream,
    WriteMode, path::from_native,
};

/// A native host that counts the processes that it starts.
struct CountingHost {
    base: NativeHost,
    runs: AtomicUsize,
}

impl Host for CountingHost {
    rcmake_host::forward_host!(base, fs, env, services);

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.base.run(req, on_output)
    }
}

fn request(exe: &Path, cwd: &Path, args: &[&str], env: &[(BString, BString)]) -> RunRequest {
    RunRequest {
        pipeline: vec![CommandSpec {
            program: from_native(exe),
            args: args.iter().copied().map(BString::from).collect(),
        }],
        cwd: cwd.to_owned(),
        env: env.to_vec(),
        stdin: Input::Inherit,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    }
}

#[test]
fn in_process_results_match_the_child_process() -> Result<(), Box<dyn std::error::Error>> {
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_rcmake"));
    let native = Arc::new(CountingHost {
        base: NativeHost::new()?,
        runs: AtomicUsize::new(0),
    });
    let host = InProcessToolEHost::with_executable(native.clone(), &exe);
    let dir = std::env::temp_dir().join(format!("rcmake-in-process-{}", std::process::id()));
    native.create_dir_all(&dir.join("sub"))?;
    for (name, text) in [
        ("a.txt", "one\ntwo\n".as_bytes()),
        ("same.txt", b"one\ntwo\n"),
        ("crlf.txt", b"one\r\ntwo\r\n"),
        ("sub/b.txt", b"other\n"),
    ] {
        native.write(&dir.join(name), text, WriteMode::Truncate)?;
    }
    let env = native.env_all();
    let a = dir.join("a.txt");
    let a = a.to_str().ok_or("path is not UTF-8")?;
    for args in [
        &["-E", "compare_files", "a.txt", "same.txt"][..],
        &["-E", "compare_files", a, "sub/b.txt"],
        &["-E", "compare_files", "a.txt", "missing.txt"],
        &["-E", "compare_files", "a.txt", "crlf.txt"],
        &["-E", "compare_files", "--ignore-eol", "a.txt", "crlf.txt"],
        &["-E", "compare_files", "a.txt", "sub"],
        &["-E", "true"],
        &["-E", "false", "x"],
        &["-E", "echo", "a", "b c"],
        &["-E", "echo_append", "a"],
        &["-E", "echo"],
        &["-E", "md5sum", "a.txt", "missing.txt", "sub"],
        &["-E", "sha1sum", "a.txt"],
        &["-E", "sha224sum", "a.txt"],
        &["-E", "sha256sum", "a.txt", "crlf.txt"],
        &["-E", "sha384sum", "a.txt"],
        &["-E", "sha512sum", "a.txt"],
    ] {
        for shared in [false, true] {
            let mut req = request(&exe, &dir, args, &env);
            if shared {
                req.stderr = Output::SharedWithStdout;
            }
            let before = native.runs.load(Ordering::SeqCst);
            let in_process = host.run(&req, &mut |_, _| {})?;
            assert_eq!(native.runs.load(Ordering::SeqCst), before, "{args:?}");
            // A timeout makes the wrapper start the child process.
            req.timeout = Some(Duration::from_secs(60));
            let child = host.run(&req, &mut |_, _| {})?;
            assert_eq!(native.runs.load(Ordering::SeqCst), before + 1, "{args:?}");
            assert_eq!(in_process, child, "{args:?} shared={shared}");
        }
    }
    native.remove_dir_all(&dir)?;
    Ok(())
}

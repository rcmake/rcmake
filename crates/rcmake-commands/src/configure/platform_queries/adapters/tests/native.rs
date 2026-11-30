// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receipts against the real Seatbelt sandbox, `python3`, and `git`.
//!
//! Each test returns early if the tool or the sandbox is not on this machine.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_eval::{Interp, InterpConfig, ProbeCacheMode, RunMode, Services};
use rcmake_host::sandbox::{SandboxAvailability, availability};
use rcmake_host::{
    CommandSpec, Host, Input, NativeHost, Output, ProcessResult, RunRequest, WriteMode, path,
};

use super::super::super::super::try_compile::active::ProbeRuntime;
use super::super::super::super::try_compile::cache::receipts::ReceiptUse;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Session {
    host: Arc<NativeHost>,
    interp: Interp,
    dir: PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.dir);
    }
}

fn session(name: &str) -> Result<Option<Session>, Box<dyn std::error::Error>> {
    let host = Arc::new(NativeHost::new()?);
    if availability(host.as_ref()) == SandboxAvailability::Unavailable {
        return Ok(None);
    }
    let base = host.canonicalize(&std::env::temp_dir())?;
    let dir = base.join(format!("rcmake-receipts-{name}-{}", host.system().pid));
    let _ = host.remove_dir_all(&dir);
    host.create_dir_all(&dir.join("build"))?;
    host.create_dir_all(&dir.join("work"))?;
    let dir = host.canonicalize(&dir)?;
    let store = path::from_native(&dir.join("store"));
    host.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(&store));
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    let runtime = ProbeRuntime::new(host.clone(), &dir, &dir.join("build"), &services, None)
        .ok_or("no probe runtime")?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Script,
            "/share/cmake",
            "/bin/cmake",
            dir.clone(),
        ),
        crate::register_all,
    );
    interp.add_session_data(Arc::new(runtime));
    Ok(Some(Session { host, interp, dir }))
}

impl Session {
    fn request(&self, program: &str, args: &[&str], cwd: &Path) -> RunRequest {
        RunRequest {
            pipeline: vec![CommandSpec {
                program: program.into(),
                args: args.iter().map(|arg| BString::from(*arg)).collect(),
            }],
            cwd: cwd.to_path_buf(),
            // `cargo test` sets `DYLD_FALLBACK_LIBRARY_PATH`, which a receipt refuses.
            env: self
                .host
                .env_all()
                .into_iter()
                .filter(|(name, _)| !name.starts_with(b"DYLD_") && !name.starts_with(b"LD_"))
                .collect(),
            stdin: Input::Inherit,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: false,
            default_error_mode: false,
        }
    }

    fn run(&mut self, request: &RunRequest) -> Option<(Vec<u8>, ReceiptUse)> {
        let cx = self.interp.cx();
        let (output, used) = super::super::run(&cx, request)?;
        let output = output.ok()?;
        assert_eq!(output.results, [ProcessResult::Exited(0)]);
        Some((output.stdout, used))
    }

    fn live(&self, request: &RunRequest) -> Option<Vec<u8>> {
        let output = self.host.run_bounded(request, 1 << 20).ok()?;
        (output.results == [ProcessResult::Exited(0)]).then_some(output.stdout)
    }

    fn write(&self, file: &Path, text: &str) -> rcmake_host::HostResult<()> {
        self.host.write(file, text.as_bytes(), WriteMode::Truncate)
    }
}

fn find(host: &NativeHost, name: &str) -> Option<PathBuf> {
    let value = host.env_get(b"PATH")?;
    std::env::split_paths(&path::to_native(&value))
        .map(|dir| dir.join(name))
        .find(|candidate| {
            host.metadata(candidate, rcmake_host::Follow::Yes)
                .is_ok_and(|meta| {
                    meta.kind == rcmake_host::FileKind::File && meta.mode & 0o111 != 0
                })
        })
}

#[test]
fn python_receipts_follow_pyvenv_and_pythonpath_with_seatbelt() -> TestResult {
    let Some(mut session) = session("python")? else {
        return Ok(());
    };
    let Some(python) = find(&session.host, "python3") else {
        return Ok(());
    };
    let real = session.host.canonicalize(&python)?;
    if super::super::installation_prefix(&real).is_none() {
        return Ok(());
    }
    // The interpreter found on `PATH`.
    let plain = session.request(
        "python3",
        &[
            "-c",
            "import sys; sys.stdout.write(sys.prefix + ';' + ';'.join(sys.path))",
        ],
        &session.dir.join("work"),
    );
    let expected = session.live(&plain).ok_or("python3 does not run")?;
    assert_eq!(
        session.run(&plain),
        Some((expected.clone(), ReceiptUse::Recorded))
    );
    assert_eq!(session.run(&plain), Some((expected, ReceiptUse::Replayed)));

    // A virtual environment: a link to the interpreter beside `pyvenv.cfg`.
    let venv = session.dir.join("venv");
    session.host.create_dir_all(&venv.join("bin"))?;
    let link = venv.join("bin/python3");
    session.host.symlink(&real, &link)?;
    let home = real.parent().ok_or("no bin")?;
    let config = venv.join("pyvenv.cfg");
    session.write(
        &config,
        &format!(
            "home = {}\ninclude-system-site-packages = false\n",
            home.display()
        ),
    )?;

    let snippet = "import sys; sys.stdout.write(sys.prefix + ';' + ';'.join(sys.path))";
    let program = path::from_native(&link);
    let program = std::str::from_utf8(&program)?;
    let request = session.request(program, &["-c", snippet], &session.dir.join("work"));
    let expected = session.live(&request).ok_or("python3 does not run")?;

    let (first, used) = session.run(&request).ok_or("python3 is not admitted")?;
    assert_eq!(first, expected);
    assert_eq!(used, ReceiptUse::Recorded);
    let (second, used) = session.run(&request).ok_or("no second run")?;
    assert_eq!(second, expected);
    assert_eq!(used, ReceiptUse::Replayed);

    // T41: an edit of `pyvenv.cfg` misses at once.
    session.write(
        &config,
        &format!(
            "home = {}\ninclude-system-site-packages = true\n",
            home.display()
        ),
    )?;
    let changed = session.live(&request).ok_or("python3 does not run")?;
    let (third, used) = session.run(&request).ok_or("no third run")?;
    assert_eq!(third, changed);
    assert_ne!(used, ReceiptUse::Replayed);

    // T42: a new `PYTHONPATH` misses at once.
    let extra = session.dir.join("extra");
    session.host.create_dir_all(&extra)?;
    let mut with_path = request.clone();
    with_path
        .env
        .push(("PYTHONPATH".into(), path::from_native(&extra)));
    let (fourth, used) = session.run(&with_path).ok_or("no fourth run")?;
    assert_eq!(used, ReceiptUse::Recorded);
    assert!(fourth.windows(5).any(|window| window == b"extra"));
    assert_eq!(
        session.run(&with_path),
        Some((fourth, ReceiptUse::Replayed))
    );
    // A new module in a `PYTHONPATH` directory misses.
    session.write(&extra.join("sysconfig.py"), "")?;
    assert_eq!(
        session.run(&with_path).map(|(_, used)| used),
        Some(ReceiptUse::Recorded)
    );
    Ok(())
}

#[test]
fn git_receipts_follow_new_tags_with_seatbelt() -> TestResult {
    let Some(mut session) = session("git")? else {
        return Ok(());
    };
    let Some(git) = find(&session.host, "git") else {
        return Ok(());
    };
    let git = session.host.canonicalize(&git)?;
    if super::super::installation_prefix(&git).is_none() {
        return Ok(());
    }
    let git = path::from_native(&git);
    let git = std::str::from_utf8(&git)?.to_owned();
    let repo = session.dir.join("repo");
    session.host.create_dir_all(&repo)?;
    session.write(&repo.join("file.txt"), "one\n")?;
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "add",
            "file.txt",
        ],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "one",
        ],
        &["tag", "v1"],
    ] {
        session
            .live(&session.request(&git, args, &repo))
            .ok_or("git setup failed")?;
    }

    let describe = session.request(&git, &["describe", "--tags"], &repo);
    let (first, used) = session.run(&describe).ok_or("git is not admitted")?;
    assert_eq!(first, b"v1\n");
    assert_eq!(used, ReceiptUse::Recorded);
    let (second, used) = session.run(&describe).ok_or("no second run")?;
    assert_eq!(second, b"v1\n");
    assert_eq!(used, ReceiptUse::Replayed);

    // T40: a new tag misses at once and gives the new tag.
    session.write(&repo.join("file.txt"), "two\n")?;
    for args in [
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qam",
            "two",
        ][..],
        &["tag", "v2"],
    ] {
        session
            .live(&session.request(&git, args, &repo))
            .ok_or("git setup failed")?;
    }
    let (third, used) = session.run(&describe).ok_or("no third run")?;
    assert_eq!(third, b"v2\n");
    assert_eq!(used, ReceiptUse::Recorded);
    let (fourth, used) = session.run(&describe).ok_or("no fourth run")?;
    assert_eq!(
        (fourth.as_slice(), used),
        (&b"v2\n"[..], ReceiptUse::Replayed)
    );

    // `--dirty` is never admitted.
    let dirty = session.request(&git, &["describe", "--tags", "--dirty"], &repo);
    assert!(session.run(&dirty).is_none());
    Ok(())
}

#[test]
fn shell_scripts_and_other_tools_never_get_receipts_with_seatbelt() -> TestResult {
    let Some(mut session) = session("script")? else {
        return Ok(());
    };
    let script = session.dir.join("guess.sh");
    session.write(&script, "#!/bin/sh\necho guess\n")?;
    let script_text = path::from_native(&script);
    let work = session.dir.join("work");
    for (program, args) in [
        ("/bin/sh", vec![std::str::from_utf8(&script_text)?]),
        ("/bin/sh", vec!["-c", "uname -m"]),
        ("/bin/date", Vec::new()),
        ("/usr/bin/env", vec!["true"]),
    ] {
        let request = session.request(program, &args, &work);
        assert!(session.run(&request).is_none(), "{program} {args:?}");
    }
    Ok(())
}

#[test]
fn python_version_receipts_replay_across_empty_build_directories_with_seatbelt() -> TestResult {
    let Some(mut session) = session("pyreloc")? else {
        return Ok(());
    };
    let Some(python) = find(&session.host, "python3") else {
        return Ok(());
    };
    if super::super::installation_prefix(&session.host.canonicalize(&python)?).is_none() {
        return Ok(());
    }
    let other = session.dir.join("another-build-directory");
    session.host.create_dir_all(&other)?;
    let version = ["-c", "import sys; print(sys.version_info[:2])"];
    let first = session.request("python3", &version, &session.dir.join("work"));
    let expected = session.live(&first).ok_or("python3 does not run")?;
    assert_eq!(
        session.run(&first),
        Some((expected.clone(), ReceiptUse::Recorded))
    );
    let second = session.request("python3", &version, &other);
    assert_eq!(session.run(&second), Some((expected, ReceiptUse::Replayed)));
    // The certifying run left no empty working directory in the store.
    let left: Vec<_> = session
        .host
        .read_dir(&session.dir.join("store/tmp"))
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.name.starts_with(b"receipt-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    Ok(())
}

#[test]
fn an_edit_of_a_pythonpath_module_misses_with_seatbelt() -> TestResult {
    let Some(mut session) = session("pymodule")? else {
        return Ok(());
    };
    let Some(python) = find(&session.host, "python3") else {
        return Ok(());
    };
    if super::super::installation_prefix(&session.host.canonicalize(&python)?).is_none() {
        return Ok(());
    }
    let modules = session.dir.join("modules");
    session.host.create_dir_all(&modules)?;
    session.write(&modules.join("mymod.py"), "x = 1\n")?;
    let mut request = session.request(
        "python3",
        &[
            "-B",
            "-c",
            "import sys, mymod; sys.stdout.write(str(mymod.x))",
        ],
        &session.dir.join("work"),
    );
    request
        .env
        .push(("PYTHONPATH".into(), path::from_native(&modules)));
    assert_eq!(
        session.run(&request),
        Some((b"1".to_vec(), ReceiptUse::Recorded))
    );
    assert_eq!(
        session.run(&request),
        Some((b"1".to_vec(), ReceiptUse::Replayed))
    );
    // The same names with new content: the next run misses and gives the
    // new output.
    session.write(&modules.join("mymod.py"), "x = 2\n")?;
    let (output, used) = session.run(&request).ok_or("no third run")?;
    assert_eq!(output, b"2");
    assert_ne!(used, ReceiptUse::Replayed);
    Ok(())
}

#[test]
fn git_queries_that_read_the_index_or_the_reflog_are_refused_with_seatbelt() -> TestResult {
    let Some(mut session) = session("gitrefuse")? else {
        return Ok(());
    };
    let Some(git) = find(&session.host, "git") else {
        return Ok(());
    };
    let git = session.host.canonicalize(&git)?;
    if super::super::installation_prefix(&git).is_none() {
        return Ok(());
    }
    let git = path::from_native(&git);
    let git = std::str::from_utf8(&git)?.to_owned();
    let repo = session.dir.join("repo");
    session.host.create_dir_all(&repo)?;
    session.write(&repo.join("file.txt"), "one\n")?;
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "add",
            "file.txt",
        ],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "one",
        ],
    ] {
        session
            .live(&session.request(&git, args, &repo))
            .ok_or("git setup failed")?;
    }
    for args in [
        &["rev-parse", ":file.txt"][..],
        &["rev-parse", "HEAD@{0}"],
        &["log", "-1", "--format=%(describe:dirty)"],
        &["log", "-1", "--format=%ah"],
        &["rev-parse", "--parseopt"],
        &["describe", "--always", "--dirty"],
    ] {
        let request = session.request(&git, args, &repo);
        assert!(session.run(&request).is_none(), "{args:?}");
    }
    // An admitted query still certifies.
    let head = session.request(&git, &["rev-parse", "HEAD"], &repo);
    assert_eq!(
        session.run(&head).map(|(_, used)| used),
        Some(ReceiptUse::Recorded)
    );
    assert_eq!(
        session.run(&head).map(|(_, used)| used),
        Some(ReceiptUse::Replayed)
    );
    Ok(())
}

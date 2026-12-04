// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use wefti_host::WriteMode;
use wefti_host::{Follow, Host, ProcessResult, PureHost, RunOutput, RunRequest};

use crate::{BuildOptions, NinjaError, run_build};
#[cfg(unix)]
use crate::{invalid, read_optional};

fn sandbox(manifest: &str) -> Result<(PureHost, BuildOptions), NinjaError> {
    let host = PureHost::new("/b".into(), "/wefti".into());
    host.seed_file(Path::new("/b/build.ninja"), manifest.as_bytes())?;
    let options = BuildOptions {
        dir: "/b".into(),
        jobs: Some(1),
        keep_going: 1,
        ..BuildOptions::default()
    };
    Ok((host, options))
}

fn command(request: &RunRequest) -> &str {
    request
        .pipeline
        .first()
        .and_then(|command| command.args.last())
        .and_then(|arg| std::str::from_utf8(arg.as_slice()).ok())
        .unwrap_or_default()
}

fn exited(code: i32) -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Exited(code)],
        ..RunOutput::default()
    }
}

#[test]
fn restat_cleans_dependents_and_records_input_timestamp() -> Result<(), NinjaError> {
    let (host, options) = sandbox(
        "rule r\n  command = $out\n  restat = 1\nrule n\n  command = $out\nbuild a: r input\nbuild b: n a\ndefault b\n",
    )?;
    host.seed_file(Path::new("/b/input"), b"old")?;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    host.set_command_handler(move |host, request, _| {
        let path = request.cwd.join(command(request));
        observed.lock().unwrap().push(command(request).to_owned());
        if host.metadata(&path, Follow::Yes).is_err() {
            host.seed_file(&path, b"stable")?;
        }
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 2);
    host.seed_file(Path::new("/b/input"), b"changed")?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    assert_eq!(*calls.lock().unwrap(), ["a", "b", "a"]);
    Ok(())
}

#[test]
fn phony_alias_propagates_input_timestamp_and_missing_phony_is_dirty() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "rule r\n  command = $out\nbuild marker: phony\nbuild alias: phony source\nbuild a: r alias\nbuild b: r marker\ndefault a b\n",
    )?;
    host.seed_file(Path::new("/b/source"), b"source")?;
    host.set_command_handler(|host, request, _| {
        host.seed_file(&request.cwd.join(command(request)), b"object")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 2);
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    options.targets = vec!["a".into()];
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    host.seed_file(Path::new("/b/source"), b"new")?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    Ok(())
}

#[test]
fn validation_does_not_add_an_ordering_dependency() -> Result<(), NinjaError> {
    let (host, options) = sandbox(
        "rule r\n  command = $out\nbuild app: r |@ valid\nbuild valid: r app\ndefault app\n",
    )?;
    host.set_command_handler(|host, request, _| {
        host.seed_file(&request.cwd.join(command(request)), b"file")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 2);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    Ok(())
}

#[test]
fn dyndep_waits_for_scan_and_schedules_new_dependencies() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "rule r\n  command = $out\nbuild scan.dd: r\nbuild reader.o: r || scan.dd\n  dyndep = scan.dd\nbuild writer.o: r || scan.dd\n  dyndep = scan.dd\ndefault reader.o\n",
    )?;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    options.jobs = Some(4);
    host.set_command_handler(move |host, request, _| {
        let name = command(request);
        observed.lock().unwrap().push(name.to_owned());
        let path = request.cwd.join(name);
        if name == "scan.dd" {
            host.seed_file(&path, b"ninja_dyndep_version = 1\nbuild reader.o: dyndep | writer.mod\nbuild writer.o | writer.mod: dyndep\n")?;
        } else {
            host.seed_file(&path, b"object")?;
            if name == "writer.o" {
                host.seed_file(&request.cwd.join("writer.mod"), b"module")?;
            }
        }
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 3);
    assert_eq!(*calls.lock().unwrap(), ["scan.dd", "writer.o", "reader.o"]);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    Ok(())
}

#[test]
fn manifest_regenerates_before_selecting_default_targets() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox("")?;
    options.manifest = Some("custom.ninja".into());
    host.seed_file(
        Path::new("/b/custom.ninja"),
        b"rule regen\n  command = regen\n  generator = 1\nbuild custom.ninja: regen source\n",
    )?;
    host.seed_file(Path::new("/b/source"), b"new")?;
    host.set_command_handler(|host, request, _| {
        if command(request) == "regen" {
            host.seed_file(
                &request.cwd.join("custom.ninja"),
                b"rule r\n  command = $out\nbuild new: r\ndefault new\n",
            )?;
        } else {
            host.seed_file(&request.cwd.join("new"), b"target")?;
        }
        Ok(exited(0))
    })?;
    let result = run_build(&options, &host)?;
    assert_eq!(result.reloads, 1);
    assert_eq!(result.edges_built, 2);
    Ok(())
}

#[test]
fn manifest_reload_has_a_limit() -> Result<(), NinjaError> {
    let (host, options) = sandbox(
        "rule regen\n  command = regen\n  generator = 1\nbuild build.ninja: regen force\nbuild force: phony\n",
    )?;
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = count.clone();
    host.set_command_handler(move |host, request, _| {
        observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = request.cwd.join("build.ninja");
        let bytes = host.read(&path, wefti_host::ReadRange::All { limit: 4096 })?;
        host.seed_file(&path, &bytes)?;
        Ok(exited(0))
    })?;
    let error = run_build(&options, &host).expect_err("regeneration must terminate");
    assert!(error.to_string().contains("100 reloads"));
    assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 101);
    Ok(())
}

#[test]
fn failures_obey_keep_going_and_block_downstream_edges() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "rule r\n  command = $out\nbuild a: r\nbuild b: r\nbuild downstream: r a\ndefault downstream b\n",
    )?;
    host.set_command_handler(|host, request, _| match command(request) {
        "a" => Ok(exited(2)),
        "b" => {
            host.seed_file(&request.cwd.join("b"), b"independent")?;
            Ok(exited(0))
        }
        _ => panic!("A failed prerequisite must block its dependent"),
    })?;
    let first = run_build(&options, &host)?;
    assert_eq!((first.failed, first.edges_built), (1, 0));
    options.keep_going = 0;
    let second = run_build(&options, &host)?;
    assert_eq!((second.failed, second.edges_built), (1, 1));
    Ok(())
}

#[test]
fn limited_pool_preserves_capacity_and_console_inherits_streams() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "pool serial\n  depth = 1\nrule r\n  command = $out\n  pool = serial\nbuild a: r\nbuild b: r\nbuild c: r\n  pool = console\ndefault a b c\n",
    )?;
    let rendezvous = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let sync = rendezvous.clone();
    options.jobs = Some(3);
    host.set_command_handler(move |host, request, _| {
        assert_ne!(command(request), "");
        if command(request) == "c" {
            assert_eq!(request.stdout, wefti_host::Output::Inherit);
            assert_eq!(request.stderr, wefti_host::Output::Inherit);
            assert_eq!(request.stdin, wefti_host::Input::Inherit);
            *sync.0.lock().unwrap() = true;
            sync.1.notify_all();
        } else if command(request) == "a" {
            let (_guard, wait) = sync
                .1
                .wait_timeout_while(sync.0.lock().unwrap(), Duration::from_secs(5), |console| {
                    !*console
                })
                .unwrap();
            assert!(
                !wait.timed_out(),
                "The console edge must have a worker while a runs"
            );
        } else {
            assert!(
                host.metadata(&request.cwd.join("a"), Follow::Yes).is_ok(),
                "The serial pool must wait for a"
            );
        }
        host.seed_file(&request.cwd.join(command(request)), b"out")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 3);
    Ok(())
}

#[test]
fn dry_run_and_response_file_lifecycle() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "rule r\n  command = tool @$out.rsp\n  rspfile = $out.rsp\n  rspfile_content = $in_newline\nbuild a: r first second\n",
    )?;
    host.seed_file(Path::new("/b/first"), b"1")?;
    host.seed_file(Path::new("/b/second"), b"2")?;
    let rsp = Path::new("/b/a.rsp");
    options.dry_run = true;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    for path in [
        rsp,
        Path::new("/b/.ninja_log"),
        Path::new("/b/.ninja_deps"),
        Path::new("/b/.wefti-ninja.lock"),
    ] {
        assert!(host.metadata(path, Follow::Yes).is_err());
    }
    options.dry_run = false;
    host.set_command_handler(|host, _, _| {
        let bytes = host.read(
            Path::new("/b/a.rsp"),
            wefti_host::ReadRange::All { limit: 4096 },
        )?;
        assert_eq!(bytes, b"first\nsecond");
        Ok(exited(1))
    })?;
    assert_eq!(run_build(&options, &host)?.failed, 1);
    assert!(host.metadata(rsp, Follow::Yes).is_ok());
    host.set_command_handler(|host, _, _| {
        host.seed_file(Path::new("/b/a"), b"out")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert!(host.metadata(rsp, Follow::Yes).is_err());
    Ok(())
}

#[test]
fn rejects_cycles_and_missing_sources() -> Result<(), NinjaError> {
    let (host, options) = sandbox("build a: phony b\nbuild b: phony a\n")?;
    assert!(
        run_build(&options, &host)
            .expect_err("cycle")
            .to_string()
            .contains("Dependency cycle")
    );
    host.seed_file(Path::new("/b/build.ninja"), b"build a: phony source\n")?;
    assert!(
        run_build(&options, &host)
            .expect_err("missing")
            .to_string()
            .contains("'source'")
    );
    Ok(())
}

#[test]
fn order_only_changes_do_not_rebuild_the_consumer() -> Result<(), NinjaError> {
    let (host, options) = sandbox(
        "rule r\n  command = $out\nbuild order: r stamp\nbuild app: r input || order\ndefault app\n",
    )?;
    for path in ["input", "stamp"] {
        host.seed_file(&options.dir.join(path), b"in")?;
    }
    host.set_command_handler(|host, request, _| {
        host.seed_file(&request.cwd.join(command(request)), b"out")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 2);
    host.seed_file(&options.dir.join("stamp"), b"new")?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    Ok(())
}

#[test]
fn missing_depfile_rebuilds_and_removed_header_dirties_the_edge() -> Result<(), NinjaError> {
    let (host, options) =
        sandbox("rule r\n  command = $out\n  depfile = $out.d\nbuild a: r src\n")?;
    host.seed_file(Path::new("/b/src"), b"source")?;
    host.seed_file(Path::new("/b/header.h"), b"header")?;
    host.set_command_handler(|host, request, _| {
        let deps = if host
            .metadata(&request.cwd.join("header.h"), Follow::Yes)
            .is_ok()
        {
            &b"a: src header.h\n"[..]
        } else {
            &b"a: src\n"[..]
        };
        host.seed_file(&request.cwd.join("a.d"), deps)?;
        host.seed_file(&request.cwd.join("a"), b"output")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    host.remove_file(Path::new("/b/a.d"))?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    host.remove_file(Path::new("/b/header.h"))?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn golden_ninja_interop() -> Result<(), NinjaError> {
    use std::io::ErrorKind;
    use wefti_host::{CommandSpec, Input, NativeHost, Output};

    let host = NativeHost::new()?;
    let ninja = host
        .env_get(b"WEFTI_NINJA_TEST_BINARY")
        .unwrap_or_else(|| "ninja".into());
    let run_ninja = |dir: &Path, args: &[&str]| {
        host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: ninja.clone(),
                    args: args.iter().map(|&arg| arg.into()).collect(),
                }],
                cwd: dir.into(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::SharedWithStdout,
                timeout: Some(Duration::from_secs(30)),
                tee: false,
                default_error_mode: false,
            },
            1024 * 1024,
        )
    };
    let version = run_ninja(&host.initial_cwd(), &["--version"])?;
    if matches!(version.results.first(), Some(ProcessResult::SpawnFailed(error)) if error.kind == ErrorKind::NotFound)
    {
        return Ok(());
    }
    assert_eq!(version.results, [ProcessResult::Exited(0)]);
    let now = host.now();
    let dir = Path::new("/tmp").join(format!(
        "wefti-ninja-golden-{}-{}-{}",
        host.system().pid,
        now.secs,
        now.nanos
    ));
    host.create_private_dir(&dir)?;
    struct Cleanup<'a>(&'a dyn Host, &'a Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self.0.remove_dir_all(self.1);
        }
    }
    let _cleanup = Cleanup(&host, &dir);
    for (path, bytes) in [
        ("shared.h", &b"#define NUMBER 2\n"[..]),
        ("a.c", &b"#include \"shared.h\"\nint a(void) { return NUMBER; }\n"[..]),
        ("b.cpp", &b"#include \"shared.h\"\nint b() { return NUMBER; }\n"[..]),
        ("main.cpp", &b"extern \"C\" int a(); int b(); int main() { return a() - b(); }\n"[..]),
        ("rules.ninja", &b"rule cc\n  command = cc -MMD -MF $out.d -c $in -o $out\n  deps = gcc\n  depfile = $out.d\nrule cxx\n  command = c++ -MMD -MF $out.d -c $in -o $out\n  deps = gcc\n  depfile = $out.d\nrule link\n  command = c++ $in -o $out\n"[..]),
        ("build.ninja", &b"ninja_required_version = 1.11\ninclude rules.ninja\nbuild a.o: cc a.c\nbuild b.o: cxx b.cpp\nbuild main.o: cxx main.cpp\nbuild app: link a.o b.o main.o\ndefault app\n"[..]),
    ] {
        host.write(&dir.join(path), bytes, WriteMode::CreateNew)?;
    }
    let build_dir = dir.clone();
    let objects = ["a.o", "b.o", "main.o", "app"];
    let initial = run_ninja(&build_dir, &["-j", "2"])?;
    assert_eq!(
        initial.results,
        [ProcessResult::Exited(0)],
        "{}",
        String::from_utf8_lossy(&initial.stdout)
    );
    let options = BuildOptions {
        dir: build_dir.clone(),
        jobs: Some(2),
        keep_going: 1,
        ..BuildOptions::default()
    };
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    let before = objects.map(|path| {
        host.metadata(&build_dir.join(path), Follow::Yes)
            .map(|meta| meta.mtime)
    });
    host.sleep(Duration::from_millis(20));
    host.write(
        &dir.join("shared.h"),
        b"#define NUMBER 3\n",
        WriteMode::Truncate,
    )?;
    let outcome = run_build(&options, &host)?;
    assert_eq!((outcome.edges_built, outcome.failed), (3, 0));
    for (index, (path, before)) in objects.into_iter().zip(before).enumerate() {
        let after = host.metadata(&build_dir.join(path), Follow::Yes)?.mtime;
        let before = before?;
        assert_eq!(after > before, index != 2, "{path}");
    }
    let final_run = run_ninja(&build_dir, &[])?;
    assert_eq!(final_run.results, [ProcessResult::Exited(0)]);
    assert!(
        String::from_utf8_lossy(&final_run.stdout).contains("no work to do"),
        "{}",
        String::from_utf8_lossy(&final_run.stdout)
    );
    let log = read_optional(&host, &build_dir.join(".ninja_log"), 4096)?
        .ok_or_else(|| invalid("Missing build log"))?;
    let version = String::from_utf8_lossy(&version.stdout);
    let expected = if version.starts_with("1.11") {
        Some(5)
    } else if version.starts_with("1.12") {
        Some(6)
    } else if version.starts_with("1.13") {
        Some(7)
    } else {
        None
    };
    if let Some(version) = expected {
        assert!(log.starts_with(format!("# ninja log v{version}\n").as_bytes()));
    }
    Ok(())
}

#[test]
fn persists_dependencies_before_dispatch_and_cleans_interrupted_outputs() -> Result<(), NinjaError>
{
    use std::sync::atomic::{AtomicBool, Ordering};

    let (host, mut options) = sandbox(
        "rule cc\n  command = $out\n  deps = gcc\n  depfile = $out.d\nbuild first: cc\nbuild interrupted: cc first\nbuild last: cc interrupted\ndefault last\n",
    )?;
    let stop = Arc::new(AtomicBool::new(false));
    let observed = stop.clone();
    options.cancel = Some(Arc::new(move || stop.load(Ordering::Relaxed)));
    host.set_command_handler(move |host, request, _| {
        let dir = &request.cwd;
        match command(request) {
            "first" => {
                host.seed_file(&dir.join("first.d"), b"first: header.h\n")?;
                host.seed_file(&dir.join("header.h"), b"header")?;
                host.seed_file(&dir.join("first"), b"output")?;
                Ok(exited(0))
            }
            "interrupted" => {
                let error =
                    |error: NinjaError| wefti_host::HostError::unsupported(error.to_string());
                assert!(
                    crate::build_log::BuildLog::load(host, dir)
                        .map_err(error)?
                        .entries
                        .contains_key("first")
                );
                assert!(
                    crate::deps_log::DepsLog::load(host, dir)
                        .map_err(error)?
                        .get("first")
                        .is_some()
                );
                host.seed_file(&dir.join("interrupted.d"), b"interrupted:")?;
                host.seed_file(&dir.join("interrupted"), b"partial output")?;
                observed.store(true, Ordering::Relaxed);
                Ok(RunOutput {
                    results: vec![ProcessResult::Signaled(2)],
                    ..RunOutput::default()
                })
            }
            unexpected => panic!("Unexpected command {unexpected}"),
        }
    })?;
    let outcome = run_build(&options, &host)?;
    assert!(outcome.interrupted);
    assert_eq!(outcome.edges_built, 1);
    assert!(
        host.metadata(Path::new("/b/interrupted"), Follow::No)
            .is_err()
    );
    assert!(
        host.metadata(Path::new("/b/interrupted.d"), Follow::No)
            .is_err()
    );
    assert!(host.metadata(Path::new("/b/last"), Follow::No).is_err());
    Ok(())
}

#[test]
fn generator_inherits_lock_and_preserves_nested_restat_entries() -> Result<(), NinjaError> {
    use crate::build_log::{BuildLog, Entry};
    use crate::tools::run_tool;

    let (host, options) = sandbox(
        "rule regen\n  command = regen\n  generator = 1\n  restat = 1\nbuild build.ninja | other: regen input\nbuild all: phony\ndefault all\n",
    )?;
    let dir = Path::new("/b");
    let mut log = BuildLog::default();
    for path in ["build.ninja", "other", "untouched-by-parent"] {
        log.record(
            path,
            Entry {
                start: 0,
                end: 0,
                mtime: -1,
                hash: 0,
            },
        );
    }
    log.write(&host, dir)?;
    host.seed_file(&dir.join("other"), b"other")?;
    host.seed_file(&dir.join("untouched-by-parent"), b"file")?;
    host.seed_file(&dir.join("input"), b"new input")?;
    host.set_command_handler(|host, request, _| {
        let token = request
            .env
            .iter()
            .find(|(name, _)| name == "WEFTI_NINJA_LOCK_DIR")
            .map(|(_, value)| value.as_slice());
        assert_eq!(token, Some(b"/b".as_slice()));
        host.env_set(b"WEFTI_NINJA_LOCK_DIR", token);
        let path = request.cwd.join("build.ninja");
        let data = host.read(&path, wefti_host::ReadRange::All { limit: 4096 })?;
        host.seed_file(&path, &data)?;
        host.seed_file(&request.cwd.join("other"), b"regenerated")?;
        let names = ["build.ninja", "other", "untouched-by-parent"].map(String::from);
        let result = run_tool(&request.cwd, None, "restat", &names, host);
        host.env_set(b"WEFTI_NINJA_LOCK_DIR", None);
        result.map_err(|error| wefti_host::HostError::unsupported(error.to_string()))?;
        Ok(exited(0))
    })?;
    let outcome = run_build(&options, &host)?;
    assert_eq!((outcome.edges_built, outcome.reloads), (1, 1));
    let log = BuildLog::load(&host, dir)?;
    for path in ["build.ninja", "other", "untouched-by-parent"] {
        assert_eq!(
            log.entries[path].mtime,
            crate::dirty::mtime(&host, &dir.join(path), false)?.unwrap_or_default()
        );
    }
    Ok(())
}

#[test]
fn loads_ready_dyndep_while_another_command_runs() -> Result<(), NinjaError> {
    let (host, mut options) = sandbox(
        "rule r\n  command = $out\nbuild long: r\nbuild compiled: r || ready.dd\n  dyndep = ready.dd\ndefault long compiled\n",
    )?;
    options.jobs = Some(2);
    host.seed_file(
        Path::new("/b/ready.dd"),
        b"ninja_dyndep_version = 1.0.0\nbuild compiled: dyndep\n",
    )?;
    let sync = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    host.set_command_handler(move |host, request, _| {
        let name = command(request);
        if name == "long" {
            let (_guard, wait) = sync
                .1
                .wait_timeout_while(sync.0.lock().unwrap(), Duration::from_secs(3), |compiled| {
                    !*compiled
                })
                .unwrap();
            assert!(
                !wait.timed_out(),
                "The dependent command needs a worker while long runs"
            );
        } else if name == "compiled" {
            *sync.0.lock().unwrap() = true;
            sync.1.notify_all();
        }
        host.seed_file(&request.cwd.join(name), b"output")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 2);
    Ok(())
}

#[test]
fn builds_successfully_after_both_logs_exceed_the_size_limit() -> Result<(), NinjaError> {
    let (host, options) = sandbox("rule r\n  command = $out\nbuild a: r\n")?;
    let bytes = vec![b'x'; crate::build_log::MAX_LOG as usize + 1];
    for path in ["/b/.ninja_log", "/b/.ninja_deps"] {
        host.seed_file(Path::new(path), &bytes)?;
    }
    drop(bytes);
    host.set_command_handler(|host, request, _| {
        host.seed_file(&request.cwd.join(command(request)), b"output")?;
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    let stderr = host.stream_bytes(wefti_host::Stream::Stderr);
    let warnings = String::from_utf8_lossy(stderr.as_slice());
    assert_eq!(
        warnings.matches("exceeds the size limit").count(),
        2,
        "{warnings}"
    );
    Ok(())
}

#[test]
fn rejects_depfile_that_only_names_a_secondary_output() -> Result<(), NinjaError> {
    let (host, options) =
        sandbox("rule cc\n  command = cc\n  depfile = a.d\nbuild a | b: cc\ndefault a\n")?;
    host.seed_file(Path::new("/b/a.d"), b"b: missing.h\n")?;
    let depfile = options.dir.join("a.d");
    let error = run_build(&options, &host).expect_err("depfile must name the primary output");
    assert!(error.to_string().contains(&format!(
        "depfile {} does not mention output a",
        depfile.display()
    )));
    Ok(())
}

#[test]
fn gcc_depfile_merges_rules_that_name_only_secondary_or_other_outputs() -> Result<(), NinjaError> {
    let (host, options) = sandbox(
        "rule cc\n  command = compile\n  deps = gcc\n  depfile = out.d\nbuild primary | secondary: cc\n",
    )?;
    for path in ["first.h", "second.h"] {
        host.seed_file(&Path::new("/b").join(path), b"header")?;
    }
    host.set_command_handler(|host, request, _| {
        let dir = &request.cwd;
        host.seed_file(
            &dir.join("out.d"),
            b"secondary: first.h\nalternate: second.h first.h\n",
        )?;
        for path in ["primary", "secondary"] {
            host.seed_file(&dir.join(path), b"file")?;
        }
        Ok(exited(0))
    })?;
    assert_eq!(run_build(&options, &host)?.edges_built, 1);
    let log = crate::deps_log::DepsLog::load(&host, Path::new("/b"))?;
    for path in ["primary", "secondary"] {
        let entry = log
            .get(path)
            .ok_or_else(|| crate::invalid("Missing dependency record"))?;
        assert_eq!(
            entry
                .inputs
                .iter()
                .map(|&id| log.path(id))
                .collect::<Vec<_>>(),
            ["first.h", "second.h"]
        );
    }
    assert_eq!(run_build(&options, &host)?.edges_built, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn drains_large_output_and_keeps_diagnostics_and_dependencies() -> Result<(), NinjaError> {
    let (host, mut options) =
        sandbox("rule cc\n  command = compile\n  deps = msvc\nbuild compiled: cc\n")?;
    options.jobs = Some(256);
    host.set_command_handler(|host, request, emit| {
        use wefti_host::{Output, Stream};
        assert_eq!(request.stdout, Output::Stream);
        host.seed_file(&request.cwd.join("compiled"), b"output")?;
        emit(Stream::Stdout, b"start of diagnostics\n");
        let line = [b'x'; 4096];
        for _ in 0..60 {
            emit(Stream::Stdout, &line);
            emit(Stream::Stdout, b"\n");
        }
        emit(Stream::Stdout, b"Note: including fi");
        emit(Stream::Stdout, b"le: header.h\n");
        for _ in 0..60 {
            emit(Stream::Stdout, &line);
            emit(Stream::Stdout, b"\n");
        }
        emit(Stream::Stdout, b"end of diagnostics\n");
        Ok(exited(0))
    })?;
    let outcome = run_build(&options, &host)?;
    assert_eq!((outcome.edges_built, outcome.failed), (1, 0));
    let stdout = host.stream_bytes(wefti_host::Stream::Stdout);
    let stdout = String::from_utf8_lossy(stdout.as_slice());
    assert!(stdout.contains("start of diagnostics\n"));
    assert!(stdout.contains("end of diagnostics\n"));
    assert_eq!(
        stdout.matches("wefti: command output truncated (").count(),
        1
    );
    let log = crate::deps_log::DepsLog::load(&host, Path::new("/b"))?;
    let entry = log
        .get("compiled")
        .ok_or_else(|| crate::invalid("Missing dependency record"))?;
    assert_eq!(
        entry
            .inputs
            .iter()
            .map(|&id| log.path(id))
            .collect::<Vec<_>>(),
        ["header.h"]
    );
    Ok(())
}

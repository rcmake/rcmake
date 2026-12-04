// SPDX-License-Identifier: MIT OR Apache-2.0

//! Golden interop test between CMake 4.5.1, real `ninja`, and `wefti-ninja`.

#![forbid(unsafe_code)]

#[cfg(unix)]
#[test]
fn golden_cmake_generated_ninja_interop() -> Result<(), Box<dyn std::error::Error>> {
    golden(false)
}

#[cfg(unix)]
#[test]
fn golden_cmake_generated_wefti_first_ninja_interop() -> Result<(), Box<dyn std::error::Error>> {
    golden(true)
}

#[cfg(unix)]
fn golden(wefti_first: bool) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::ErrorKind;
    use std::path::Path;
    use std::time::Duration;

    use wefti_host::{
        CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, ReadRange, RunRequest,
        Stream, WriteMode,
    };
    use wefti_ninja::{BuildOptions, run_build};

    let host = NativeHost::new()?;
    let Some(cmake) = host.env_get(b"WEFTI_ORACLE_CMAKE") else {
        return Ok(());
    };
    let cmake_path = Path::new(std::str::from_utf8(cmake.as_slice())?);
    if host.metadata(cmake_path, Follow::Yes).is_err() {
        return Ok(());
    }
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
    if matches!(
        version.results.first(),
        Some(ProcessResult::SpawnFailed(error)) if error.kind == ErrorKind::NotFound
    ) {
        return Ok(());
    }
    assert_eq!(version.results, [ProcessResult::Exited(0)]);
    let version = std::str::from_utf8(&version.stdout)?.trim();
    let mut parts = version.split('.');
    let major = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    if wefti_first && (major, minor) < (1, 13) {
        host.write_out(
            Stream::Stderr,
            format!("v7 Ninja log verification requires Ninja 1.13 or later. Found {version}.\n")
                .as_bytes(),
        );
        return Ok(());
    }

    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    for (path, bytes) in [
        ("shared.h", &b"#define NUMBER 2\n"[..]),
        (
            "a.c",
            &b"#include \"shared.h\"\nint a(void) { return NUMBER; }\n"[..],
        ),
        (
            "b.cpp",
            &b"#include \"shared.h\"\nint b() { return NUMBER; }\n"[..],
        ),
        (
            "main.cpp",
            &b"extern \"C\" int a(); int b(); int main() { return a() - b(); }\n"[..],
        ),
        (
            "CMakeLists.txt",
            &b"cmake_minimum_required(VERSION 3.20)\nproject(golden LANGUAGES C CXX)\nadd_executable(app a.c b.cpp main.cpp)\n"[..],
        ),
    ] {
        host.write(&dir.join(path), bytes, WriteMode::CreateNew)?;
    }

    let mut args = vec![
        "-S".into(),
        ".".into(),
        "-B".into(),
        "out".into(),
        "-G".into(),
        "Ninja".into(),
    ];
    if host.env_get(b"WEFTI_NINJA_TEST_BINARY").is_some() {
        let mut make_program = wefti_base::BString::from("-DCMAKE_MAKE_PROGRAM=");
        make_program.extend_from_slice(ninja.as_slice());
        args.push(make_program);
    }
    let configured = host.run_bounded(
        &RunRequest {
            pipeline: vec![CommandSpec {
                program: cmake,
                args,
            }],
            cwd: dir.into(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::SharedWithStdout,
            timeout: Some(Duration::from_secs(60)),
            tee: false,
            default_error_mode: false,
        },
        1024 * 1024,
    )?;
    assert_eq!(
        configured.results,
        [ProcessResult::Exited(0)],
        "{}",
        String::from_utf8_lossy(&configured.stdout)
    );

    let build_dir = dir.join("out");
    let objects = [
        "CMakeFiles/app.dir/a.c.o",
        "CMakeFiles/app.dir/b.cpp.o",
        "CMakeFiles/app.dir/main.cpp.o",
        "app",
    ];
    let options = BuildOptions {
        dir: build_dir.clone(),
        jobs: Some(2),
        ..BuildOptions::default()
    };
    if wefti_first {
        let built = run_build(&options, &host)?;
        assert_eq!((built.edges_built, built.failed), (4, 0));
        let log = host.read(
            &build_dir.join(".ninja_log"),
            ReadRange::All { limit: 4096 },
        )?;
        assert!(log.starts_with(b"# ninja log v7\n"));
        let proof = run_ninja(&build_dir, &[])?;
        assert_eq!(proof.results, [ProcessResult::Exited(0)]);
        assert_eq!(proof.stdout, b"ninja: no work to do.\n");
        host.write_out(
            Stream::Stderr,
            format!(
                "Wefti-first v7 log accepted by Ninja {version}: {}\n",
                std::str::from_utf8(&proof.stdout)?.trim()
            )
            .as_bytes(),
        );
        return Ok(());
    }
    let initial = run_ninja(&build_dir, &["-j", "2"])?;
    assert_eq!(
        initial.results,
        [ProcessResult::Exited(0)],
        "{}",
        String::from_utf8_lossy(&initial.stdout)
    );
    assert_eq!(run_build(&options, &host)?.edges_built, 0);

    let before: Vec<_> = objects
        .iter()
        .map(|path| {
            host.metadata(&build_dir.join(path), Follow::Yes)
                .map(|m| m.mtime)
        })
        .collect::<Result<_, _>>()?;
    host.sleep(Duration::from_millis(20));
    host.write(
        &dir.join("shared.h"),
        b"#define NUMBER 3\n",
        WriteMode::Truncate,
    )?;

    let outcome = run_build(&options, &host)?;
    assert_eq!((outcome.edges_built, outcome.failed), (3, 0));
    for (index, (path, prev)) in objects.iter().zip(before).enumerate() {
        let after = host.metadata(&build_dir.join(path), Follow::Yes)?.mtime;
        assert_eq!(after > prev, index != 2, "{path}");
    }

    let final_run = run_ninja(&build_dir, &[])?;
    assert_eq!(final_run.results, [ProcessResult::Exited(0)]);
    assert!(
        String::from_utf8_lossy(&final_run.stdout).contains("no work to do"),
        "{}",
        String::from_utf8_lossy(&final_run.stdout)
    );
    let log = host.read(
        &build_dir.join(".ninja_log"),
        ReadRange::All { limit: 4096 },
    )?;
    assert!(log.starts_with(b"# ninja log v"));
    Ok(())
}

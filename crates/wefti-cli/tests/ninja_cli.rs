// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for the native and compatibility Ninja frontends.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, PureHost, ReadRange,
    RunOutput, RunRequest, Stream, WriteMode, path,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WEFTI: &str = env!("CARGO_BIN_EXE_wefti");

struct Temp<'a>(&'a NativeHost, PathBuf);

impl<'a> Temp<'a> {
    fn new(host: &'a NativeHost) -> wefti_host::HostResult<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = host.canonicalize(&std::env::temp_dir())?.join(format!(
            "wefti-ninja-cli-{}-{}-{}",
            host.system().pid,
            host.now().nanos,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        host.create_private_dir(&dir)?;
        Ok(Self(host, dir))
    }
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        let _ = self.0.remove_dir_all(&self.1);
    }
}

fn read(host: &dyn Host, dir: &Path, file: &str) -> wefti_host::HostResult<Vec<u8>> {
    host.read(&dir.join(file), ReadRange::All { limit: 64 * 1024 })
}

fn run(
    host: &dyn Host,
    dir: &Path,
    program: &Path,
    args: &[&str],
    path_override: Option<&Path>,
) -> wefti_host::HostResult<RunOutput> {
    let mut env = host.env_all();
    if let Some(path) = path_override {
        env.retain(|(name, _)| !name.eq_ignore_ascii_case(b"PATH"));
        env.push(("PATH".into(), path::from_native(path)));
    }
    host.run_bounded(
        &RunRequest {
            pipeline: vec![CommandSpec {
                program: path::from_native(program),
                args: args.iter().map(|&arg| BString::from(arg)).collect(),
            }],
            cwd: dir.into(),
            env,
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(60)),
            tee: false,
            default_error_mode: false,
        },
        1024 * 1024,
    )
}

fn success(output: &RunOutput) {
    assert_eq!(
        output.results,
        [ProcessResult::Exited(0)],
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn ninja_name() -> &'static str {
    if cfg!(windows) { "ninja.exe" } else { "ninja" }
}

#[test]
fn native_build_uses_default_directory_and_selected_configuration_and_writes_profiles() -> TestResult
{
    let host = NativeHost::new()?;
    let temp = Temp::new(&host)?;
    let dir = &temp.1;
    let build = dir.join("build");
    host.create_dir_all(&build)?;
    host.write(
        &build.join("build-Release.ninja"),
        b"rule cc\n  command = echo release\nbuild app.o: cc\ndefault app.o\n",
        WriteMode::CreateNew,
    )?;
    host.write(
        &build.join("build-Debug.ninja"),
        b"rule cc\n  command = echo debug\nbuild app.o: cc\ndefault app.o\n",
        WriteMode::CreateNew,
    )?;
    host.write(
        &build.join("CMakeCache.txt"),
        b"CMAKE_GENERATOR:INTERNAL=Ninja Multi-Config\nCMAKE_DEFAULT_BUILD_TYPE:STRING=Debug\n",
        WriteMode::CreateNew,
    )?;
    let output = run(
        &host,
        dir,
        Path::new(WEFTI),
        &["build", "-n", "-j2", "-k", "0"],
        None,
    )?;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("echo debug"));
    let output = run(
        &host,
        dir,
        Path::new(WEFTI),
        &["build", "build", "-n", "--config", "Release", "app.o"],
        None,
    )?;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("echo release"));

    let command = if cfg!(windows) {
        "cmd.exe /C echo release > app.o"
    } else {
        "echo release > app.o"
    };
    host.write(
        &build.join("build-Release.ninja"),
        format!("rule cc\n  command = {command}\nbuild app.o: cc\ndefault app.o\n").as_bytes(),
        WriteMode::TruncateRegular,
    )?;
    let output = run(
        &host,
        dir,
        Path::new(WEFTI),
        &["build", "--config", "Release", "--profile=profile"],
        None,
    )?;
    success(&output);
    let trace = read(&host, &build, "profile/build-trace.json")?;
    assert!(String::from_utf8_lossy(&trace).contains("\"output\":\"app.o\""));
    let summary = read(&host, &build, "profile/build-summary.txt")?;
    assert!(String::from_utf8_lossy(&summary).contains("Critical path"));
    assert!(host.metadata(&build.join("app.o"), Follow::Yes).is_ok());
    Ok(())
}

#[test]
fn cmake_build_reports_exact_missing_program_error_and_native_build_falls_back() -> TestResult {
    let host = Arc::new(PureHost::new("/b".into(), "/wefti".into()));
    host.seed_file(
        Path::new("/b/build.ninja"),
        b"rule cc\n  command = build\nbuild out: cc\ndefault out\n",
    )?;
    let cache_path = Path::new("/b/CMakeCache.txt");
    host.seed_file(
        cache_path,
        b"CMAKE_GENERATOR:INTERNAL=Ninja\nCMAKE_PROJECT_NAME:STATIC=Example\nCMAKE_MAKE_PROGRAM:FILEPATH=/missing/ninja\n",
    )?;
    host.set_command_handler(|host, request, _| {
        if request
            .pipeline
            .first()
            .is_some_and(|command| command.program == "/missing/ninja")
        {
            let error = host
                .metadata(Path::new("/missing/ninja"), Follow::Yes)
                .err()
                .ok_or_else(|| wefti_host::HostError::unsupported("Expected a missing program"))?;
            return Ok(RunOutput {
                results: vec![ProcessResult::SpawnFailed(error)],
                ..RunOutput::default()
            });
        }
        host.seed_file(&request.cwd.join("out"), b"output")?;
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let compat = ["cmake", "--build", "/b"].map(BString::from);
    assert_eq!(wefti_cli::run(&compat, host.clone()), 1);
    assert_eq!(host.stream_bytes(Stream::Stderr).as_slice(),
        b"no such file or directory\nCMake Error: Generator: build tool execution failed, command was: /missing/ninja\n");
    assert!(host.metadata(Path::new("/b/out"), Follow::Yes).is_err());

    let native = ["wefti", "--build", "/b"].map(BString::from);
    assert_eq!(wefti_cli::run(&native, host.clone()), 0);
    assert!(
        host.stream_bytes(Stream::Stderr)
            .ends_with(b"wefti: ninja not found; using the built-in executor\n")
    );
    assert!(host.metadata(Path::new("/b/out"), Follow::Yes).is_ok());

    let unset = Arc::new(PureHost::new("/b".into(), "/wefti".into()));
    unset.env_set(b"PATH", Some(b"/missing"));
    unset.seed_file(
        cache_path,
        b"CMAKE_GENERATOR:INTERNAL=Ninja\nCMAKE_PROJECT_NAME:STATIC=Example\n",
    )?;
    assert_eq!(wefti_cli::run(&compat, unset.clone()), 1);
    assert_eq!(unset.stream_bytes(Stream::Stderr).as_slice(),
        b"no such file or directory\nCMake Error: Generator: build tool execution failed, command was: \n");
    Ok(())
}

#[test]
fn configure_without_ninja_installs_a_working_build_tree_shim() -> TestResult {
    let host = NativeHost::new()?;
    let temp = Temp::new(&host)?;
    let dir = &temp.1;
    let empty_path = dir.join("empty-path");
    host.create_dir_all(&empty_path)?;
    host.write(
        &dir.join("CMakeLists.txt"),
        b"cmake_minimum_required(VERSION 3.20)\nproject(NoNinja NONE)\nadd_custom_target(stamp ALL COMMAND \"${CMAKE_COMMAND}\" -E touch stamp.txt)\n",
        WriteMode::CreateNew,
    )?;
    let output = run(
        &host,
        dir,
        Path::new(WEFTI),
        &[
            "-S",
            ".",
            "-B",
            "out",
            "-G",
            "Ninja",
            "-DCMAKE_FIND_USE_CMAKE_SYSTEM_PATH=FALSE",
            "-DCMAKE_FIND_USE_SYSTEM_ENVIRONMENT_PATH=FALSE",
        ],
        Some(&empty_path),
    )?;
    success(&output);

    let build = dir.join("out");
    let shim = build.join("CMakeFiles/wefti/bin").join(ninja_name());
    let cache = read(&host, &build, "CMakeCache.txt")?;
    let program = format!(
        "CMAKE_MAKE_PROGRAM:FILEPATH={}",
        path::from_native_cmake(&shim)
    );
    assert!(String::from_utf8_lossy(&cache).contains(&program));
    let output = run(&host, dir, &shim, &["--version"], Some(&empty_path))?;
    success(&output);
    assert_eq!(output.stdout, b"1.13.2\n");
    let help = run(&host, dir, &shim, &["-h"], Some(&empty_path))?;
    assert_eq!(help.results, [ProcessResult::Exited(1)]);
    assert!(help.stdout.is_empty());
    assert!(help.stderr.starts_with(b"usage: ninja"));
    let tools = run(&host, dir, &shim, &["-tlist"], Some(&empty_path))?;
    success(&tools);
    assert!(tools.stdout.starts_with(b"ninja subtools:"));
    let output = run(
        &host,
        dir,
        &shim,
        &["-Cout", "-fbuild.ninja", "-ttargets"],
        Some(&empty_path),
    )?;
    success(&output);
    let output = run(
        &host,
        dir,
        &shim,
        &["-C", "out", "-n", "-k0", "-v", "stamp"],
        Some(&empty_path),
    )?;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("stamp.txt"));
    let output = run(
        &host,
        dir,
        &shim,
        &["-C", "out", "stamp"],
        Some(&empty_path),
    )?;
    success(&output);
    assert!(host.metadata(&build.join("stamp.txt"), Follow::Yes).is_ok());
    Ok(())
}

#[test]
fn ninja_shim_install_is_opt_in_and_does_not_replace_foreign_files() -> TestResult {
    let host = NativeHost::new()?;
    let temp = Temp::new(&host)?;
    let dir = &temp.1;
    let binary = Path::new(WEFTI);
    let shims = dir.join("shims");
    let shim = shims.join(ninja_name());
    let invoke = |args: &[&str]| run(&host, dir, binary, args, None);
    host.create_dir_all(&shims)?;
    host.write(&shim, b"other ninja", WriteMode::CreateNew)?;
    let output = invoke(&["shim", "install", "ninja", "--dir", "shims"])?;
    assert_eq!(output.results, [ProcessResult::Exited(1)]);
    assert_eq!(read(&host, &shims, ninja_name())?, b"other ninja");
    host.remove_file(&shim)?;

    success(&invoke(&["shim", "install", "ninja", "--dir", "shims"])?);
    let output = invoke(&["shim", "status", "--dir", "shims"])?;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains(ninja_name()));
    success(&run(&host, dir, &shim, &["--version"], None)?);
    success(&invoke(&["shim", "uninstall", "ninja", "--dir", "shims"])?);
    assert!(host.metadata(&shim, Follow::No).is_err());
    Ok(())
}

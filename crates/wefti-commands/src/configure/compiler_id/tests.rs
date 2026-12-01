// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wefti_base::BString;
use wefti_eval::{Interp, InterpConfig, ProbeCacheMode, RunMode};
use wefti_host::{
    Host, HostError, HostResult, ProcessResult, PureHost, ReadRange, RunOutput, Stream, WriteMode,
    path,
};

use crate::configure::try_compile::crosstree::test_support::{darwin_host, program, runtime};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A stand-in for the compiles of the bundled `CMakeDetermineCompilerId.cmake`:
/// write the identification source, compile it, read the strings of `a.out`,
/// and preprocess `apple-sdk.c`, with merged output as in the module.
const MODULE: &str = r##"
set(id_dir "${CMAKE_PLATFORM_INFO_DIR}/CompilerIdC")
file(REMOVE_RECURSE "${id_dir}")
file(MAKE_DIRECTORY "${id_dir}/tmp")
file(WRITE "${id_dir}/CMakeCCompilerId.c" "int main(void) { return 0; }\n")
execute_process(
  COMMAND "${COMPILER}" ${FLAGS} CMakeCCompilerId.c
  WORKING_DIRECTORY "${id_dir}"
  OUTPUT_VARIABLE out ERROR_VARIABLE out
  RESULT_VARIABLE res)
file(STRINGS "${id_dir}/a.out" strings REGEX "INFO:")
message(STATUS "The C compiler identification is ${strings}")
file(WRITE "${id_dir}/apple-sdk.c" "#include <AvailabilityMacros.h>\n")
execute_process(
  COMMAND "${COMPILER}" ${FLAGS} -E apple-sdk.c
  WORKING_DIRECTORY "${id_dir}"
  OUTPUT_VARIABLE sdk_out ERROR_VARIABLE sdk_out
  RESULT_VARIABLE sdk_res)
message(STATUS "apple sdk: ${sdk_res}")
set(RESULT "${strings}|${res}|${out}|${sdk_res}|${sdk_out}")
"##;

const COMPILER: &str = "/usr/bin/cc";
const HEADER: &str = "/sdk/usr/include/AvailabilityMacros.h";

struct Fixture {
    host: Arc<PureHost>,
    spawns: Arc<AtomicUsize>,
}

/// What one configure of a build directory observed.
#[derive(Debug, PartialEq)]
struct Observed {
    result: BString,
    stdout: BString,
    files: Vec<(String, Vec<u8>)>,
}

impl Fixture {
    fn new() -> HostResult<Self> {
        let host = darwin_host()?;
        program(&host, COMPILER, b"compiler v1")?;
        program(&host, "/usr/bin/xcrun", b"xcrun")?;
        host.seed_file(
            Path::new(HEADER),
            b"#define MAC_OS_X_VERSION_MIN_REQUIRED 1\n",
        )?;
        host.seed_file(
            Path::new("/share/cmake/Modules/CMakeDetermineCompilerId.cmake"),
            MODULE.as_bytes(),
        )?;
        let spawns = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&spawns);
        host.set_command_handler(move |host, request, _| {
            count.fetch_add(1, Ordering::SeqCst);
            let [command] = request.pipeline.as_slice() else {
                return Err(HostError::unsupported("Expected one command."));
            };
            assert_eq!(request.stderr, wefti_host::Output::SharedWithStdout);
            let compiler = host.read(
                &path::to_native(&command.program),
                ReadRange::All { limit: 64 },
            )?;
            let leak = command.args.iter().any(|arg| arg == "-DLEAK");
            if command.args.iter().any(|arg| arg == "-E") {
                let stdout = format!("# 1 \"apple-sdk.c\"\n# 1 \"{HEADER}\" 1 3\nint x;\n");
                return Ok(RunOutput {
                    results: vec![ProcessResult::Exited(0)],
                    stdout: stdout.into_bytes(),
                    stderr: Vec::new(),
                });
            }
            let mut binary = b"\xcf\xfa\xed\xfeINFO:compiler[AppleClang]\n".to_vec();
            binary.extend_from_slice(&compiler);
            host.write(&request.cwd.join("a.out"), &binary, WriteMode::Truncate)?;
            host.set_permissions(&request.cwd.join("a.out"), 0o755)?;
            let stdout = if leak {
                request.cwd.as_os_str().as_encoded_bytes().to_vec()
            } else {
                Vec::new()
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout,
                stderr: Vec::new(),
            })
        })?;
        Ok(Self { host, spawns })
    }

    /// Configure the build directory `build` and return what it observed and
    /// the number of processes that it started.
    fn configure(
        &self,
        build: &str,
        mode: ProbeCacheMode,
        setup: &str,
    ) -> Result<(Observed, usize), Box<dyn std::error::Error>> {
        let runtime = runtime(&self.host, build, mode)?;
        let mut interp = Interp::new(
            InterpConfig::new(
                self.host.clone(),
                RunMode::Script,
                "/share/cmake",
                "/bin/cmake",
                "/work",
            ),
            crate::register_all,
        );
        interp.add_session_data(runtime);
        let script = format!(
            "set(CMAKE_BINARY_DIR \"{build}\")\n\
             set(CMAKE_SOURCE_DIR \"/work/src\")\n\
             set(CMAKE_PLATFORM_INFO_DIR \"{build}/CMakeFiles/4.5.1\")\n\
             set(COMPILER \"{COMPILER}\")\n\
             {setup}\n\
             include(\"/share/cmake/Modules/CMakeDetermineCompilerId.cmake\")\n"
        );
        let file = Path::new("/work/configure.cmake");
        self.host
            .write(file, script.as_bytes(), WriteMode::Truncate)?;
        let stdout_before = self.host.stream_bytes(Stream::Stdout).len();
        let spawns = self.spawns.load(Ordering::SeqCst);
        let outcome = interp.run_script(file);
        assert_eq!(outcome.exit_code, 0);
        let stdout = self.host.stream_bytes(Stream::Stdout);
        let id_dir = Path::new(build).join("CMakeFiles/4.5.1/CompilerIdC");
        let mut files = Vec::new();
        let mut names: Vec<_> = self
            .host
            .read_dir(&id_dir)?
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        names.sort();
        for name in names {
            let file = id_dir.join(path::to_native(&name));
            let bytes = if self.host.metadata(&file, wefti_host::Follow::No)?.kind
                == wefti_host::FileKind::File
            {
                self.host.read(&file, ReadRange::All { limit: 1 << 20 })?
            } else {
                b"<dir>".to_vec()
            };
            files.push((String::from_utf8_lossy(&name).into_owned(), bytes));
        }
        let observed = Observed {
            result: interp.cx().var_or_empty(b"RESULT"),
            stdout: stdout.get(stdout_before..).unwrap_or_default().into(),
            files,
        };
        Ok((observed, self.spawns.load(Ordering::SeqCst) - spawns))
    }
}

#[test]
fn a_second_build_directory_replays_the_compiles_without_processes() -> TestResult {
    let fixture = Fixture::new()?;
    let (cold, cold_spawns) = fixture.configure("/work/b1", ProbeCacheMode::ReadWrite, "")?;
    assert_eq!(cold_spawns, 2);
    assert!(
        cold.result
            .starts_with(b"INFO:compiler[AppleClang]|0||0|# 1")
    );
    let (warm, warm_spawns) = fixture.configure("/work/b2", ProbeCacheMode::ReadWrite, "")?;
    assert_eq!(warm_spawns, 0);
    // The replayed files, variables, and messages are those of the live run.
    assert_eq!(warm, cold);
    let mode = fixture
        .host
        .metadata(
            Path::new("/work/b2/CMakeFiles/4.5.1/CompilerIdC/a.out"),
            wefti_host::Follow::No,
        )?
        .mode;
    assert_eq!(mode & 0o777, 0o755);
    // A read-only session also replays.
    let (read_only, spawns) = fixture.configure("/work/b3", ProbeCacheMode::ReadOnly, "")?;
    assert_eq!((read_only, spawns), (cold, 0));
    Ok(())
}

#[test]
fn changed_inputs_and_disabled_modes_run_the_compiles() -> TestResult {
    let fixture = Fixture::new()?;
    let (cold, _) = fixture.configure("/work/b1", ProbeCacheMode::ReadWrite, "")?;
    let mut build = 2;
    let mut configure =
        |mode, setup: &str| -> Result<(Observed, usize), Box<dyn std::error::Error>> {
            build += 1;
            fixture.configure(&format!("/work/b{build}"), mode, setup)
        };
    // Flags, the SDK selection, and a toolchain file change the request.
    assert_eq!(
        configure(ProbeCacheMode::ReadWrite, "set(FLAGS -DCHANGED)")?.1,
        2
    );
    fixture.host.env_set(b"SDKROOT", Some(b"macosx"));
    assert_eq!(configure(ProbeCacheMode::ReadWrite, "")?.1, 2);
    fixture.host.env_set(b"SDKROOT", None);
    assert_eq!(
        configure(
            ProbeCacheMode::ReadWrite,
            "set(CMAKE_TOOLCHAIN_FILE /work/toolchain.cmake)"
        )?
        .1,
        2
    );
    // Off and verify modes and the oracle mode never replay.
    assert_eq!(configure(ProbeCacheMode::Off, "")?.1, 2);
    assert_eq!(configure(ProbeCacheMode::Verify, "")?.1, 2);
    fixture.host.env_set(b"WEFTI_ORACLE_MODE", Some(b"1"));
    assert_eq!(configure(ProbeCacheMode::ReadWrite, "")?.1, 2);
    fixture.host.env_set(b"WEFTI_ORACLE_MODE", None);
    // The unchanged request still replays.
    assert_eq!(configure(ProbeCacheMode::ReadWrite, "")?, (cold, 0));
    // A changed compiler binary gives new results.
    program(&fixture.host, COMPILER, b"compiler v2")?;
    let (changed, spawns) = configure(ProbeCacheMode::ReadWrite, "")?;
    assert_eq!(spawns, 2);
    let a_out = |observed: &Observed| {
        observed
            .files
            .iter()
            .find(|(name, _)| name == "a.out")
            .map(|(_, bytes)| bytes.clone())
    };
    assert!(a_out(&changed).is_some_and(|bytes| bytes.ends_with(b"compiler v2")));
    assert_eq!(configure(ProbeCacheMode::ReadWrite, "")?, (changed, 0));
    // A changed header of the preprocessed output runs that query again.
    fixture
        .host
        .seed_file(Path::new(HEADER), b"#define CHANGED 1\n")?;
    assert_eq!(configure(ProbeCacheMode::ReadWrite, "")?.1, 1);
    Ok(())
}

#[test]
fn an_output_with_the_build_directory_is_not_recorded() -> TestResult {
    let fixture = Fixture::new()?;
    let (cold, spawns) =
        fixture.configure("/work/b1", ProbeCacheMode::ReadWrite, "set(FLAGS -DLEAK)")?;
    assert_eq!(spawns, 2);
    assert!(cold.result.windows(8).any(|window| window == b"/work/b1"));
    // The preprocessed output holds no path of the build tree, so only it replays.
    let (warm, spawns) =
        fixture.configure("/work/b2", ProbeCacheMode::ReadWrite, "set(FLAGS -DLEAK)")?;
    assert_eq!(spawns, 1);
    assert!(warm.result.windows(8).any(|window| window == b"/work/b2"));
    Ok(())
}

#[test]
fn requests_from_other_files_are_not_replayed() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.host.seed_file(
        Path::new("/work/own/CMakeDetermineCompilerId.cmake"),
        MODULE.as_bytes(),
    )?;
    let run = |build: &str| -> Result<usize, Box<dyn std::error::Error>> {
        let runtime = runtime(&fixture.host, build, ProbeCacheMode::ReadWrite)?;
        let mut interp = Interp::new(
            InterpConfig::new(
                fixture.host.clone(),
                RunMode::Script,
                "/share/cmake",
                "/bin/cmake",
                "/work",
            ),
            crate::register_all,
        );
        interp.add_session_data(runtime);
        let script = format!(
            "set(CMAKE_BINARY_DIR \"{build}\")\nset(CMAKE_PLATFORM_INFO_DIR \"{build}/CMakeFiles/4.5.1\")\n\
             set(COMPILER \"{COMPILER}\")\ninclude(\"/work/own/CMakeDetermineCompilerId.cmake\")\n"
        );
        fixture.host.write(
            Path::new("/work/own.cmake"),
            script.as_bytes(),
            WriteMode::Truncate,
        )?;
        let before = fixture.spawns.load(Ordering::SeqCst);
        assert_eq!(interp.run_script(Path::new("/work/own.cmake")).exit_code, 0);
        Ok(fixture.spawns.load(Ordering::SeqCst) - before)
    };
    assert_eq!(run("/work/b1")?, 2);
    assert_eq!(run("/work/b2")?, 2);
    Ok(())
}

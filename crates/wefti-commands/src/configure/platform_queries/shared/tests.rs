// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wefti_base::BString;
use wefti_eval::{Interp, InterpConfig, ProbeCacheMode, RunMode};
use wefti_host::{Host, HostResult, ProcessResult, PureHost, RunOutput, WriteMode, path};

use super::super::PlatformQueries;
use crate::configure::try_compile::crosstree::test_support::{darwin_host, program, runtime};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const LINKER: &str = "/Library/Developer/CommandLineTools/usr/bin/ld";
const LINKER_MODULE: &str = "/share/cmake/Modules/Internal/CMakeDetermineLinkerId.cmake";
const DARWIN_MODULE: &str = "/share/cmake/Modules/Platform/Darwin-Initialize.cmake";
const CLASSIC: &str = "/Library/Developer/CommandLineTools/usr/bin/ld-classic";

struct Fixture {
    host: Arc<PureHost>,
    spawns: Arc<AtomicUsize>,
}

impl Fixture {
    fn new() -> HostResult<Self> {
        let host = darwin_host()?;
        host.env_set(b"PATH", Some(b"/usr/bin:/bin:/opt/tools"));
        host.create_dir_all(Path::new("/opt/tools"))?;
        program(&host, LINKER, b"ld64")?;
        program(&host, "/usr/bin/xcrun", b"xcrun")?;
        program(&host, "/usr/bin/sw_vers", b"sw_vers")?;
        host.seed_file(
            Path::new("/System/Library/CoreServices/SystemVersion.plist"),
            b"<plist>27.0</plist>",
        )?;
        // The linker identification runs `ld -v` once for each language.
        host.seed_file(
            Path::new(LINKER_MODULE),
            br#"execute_process(COMMAND "${LINKER}" -v
  OUTPUT_VARIABLE desc ERROR_VARIABLE desc
  OUTPUT_STRIP_TRAILING_WHITESPACE ERROR_STRIP_TRAILING_WHITESPACE
  COMMAND_ERROR_IS_FATAL NONE RESULT_VARIABLE res)
list(APPEND RESULT "${res}:${desc}")
"#,
        )?;
        host.seed_file(
            Path::new(DARWIN_MODULE),
            b"execute_process(COMMAND sw_vers -productVersion OUTPUT_VARIABLE RESULT \
              OUTPUT_STRIP_TRAILING_WHITESPACE)\n",
        )?;
        let spawns = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&spawns);
        host.set_command_handler(move |host, request, _| {
            count.fetch_add(1, Ordering::SeqCst);
            let Some(command) = request.pipeline.first() else {
                return Ok(RunOutput::default());
            };
            let output = |code, stdout: &[u8], stderr: &[u8]| RunOutput {
                results: vec![ProcessResult::Exited(code)],
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            };
            match command.program.as_slice() {
                b"/Library/Developer/CommandLineTools/usr/bin/ld" => {
                    // `ld -v` writes its version to the error stream, which the
                    // request merges into the output stream.
                    assert_eq!(request.stderr, wefti_host::Output::SharedWithStdout);
                    Ok(output(1, b"@(#)PROGRAM:ld PROJECT:ld-1167.5\n", b""))
                }
                b"/usr/bin/xcrun" => {
                    if host
                        .metadata(Path::new(CLASSIC), wefti_host::Follow::No)
                        .is_ok()
                    {
                        Ok(output(0, format!("{CLASSIC}\n").as_bytes(), b""))
                    } else {
                        Ok(output(
                            72,
                            b"",
                            b"xcrun: error: unable to find utility \"ld-classic\"\n",
                        ))
                    }
                }
                b"/usr/bin/sw_vers" => Ok(output(0, b"27.0\n", b"")),
                _ => Ok(output(127, b"", b"unknown program\n")),
            }
        })?;
        Ok(Self { host, spawns })
    }

    /// Run `script` in a new configure session of `build`, after an optional
    /// session-start prefetch, and return `RESULT` and the started processes.
    fn configure(
        &self,
        build: &str,
        mode: ProbeCacheMode,
        prefetch: bool,
        script: &str,
    ) -> Result<(BString, usize), Box<dyn std::error::Error>> {
        let before = self.spawns.load(Ordering::SeqCst);
        let runtime = runtime(&self.host, build, mode)?;
        let queries = Arc::new(PlatformQueries::with_memo(Some(Arc::clone(
            runtime.trace_memo(),
        ))));
        if prefetch {
            let live: Arc<dyn Host> = self.host.clone();
            queries.prefetch(&live, false);
        }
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
        interp.add_session_data(queries);
        let file = Path::new("/work/configure.cmake");
        self.host
            .write(file, script.as_bytes(), WriteMode::Truncate)?;
        assert_eq!(interp.run_script(file).exit_code, 0);
        let result = interp.cx().var_or_empty(b"RESULT");
        drop(interp);
        Ok((result, self.spawns.load(Ordering::SeqCst) - before))
    }
}

fn linker_script() -> String {
    format!(
        "set(LINKER \"{LINKER}\")\ninclude(\"{LINKER_MODULE}\")\ninclude(\"{LINKER_MODULE}\")\n"
    )
}

#[test]
fn merged_linker_version_runs_once_cold_and_never_warm() -> TestResult {
    let fixture = Fixture::new()?;
    let expected =
        BString::from("1:@(#)PROGRAM:ld PROJECT:ld-1167.5;1:@(#)PROGRAM:ld PROJECT:ld-1167.5");
    let script = linker_script();
    assert_eq!(
        fixture.configure("/work/b1", ProbeCacheMode::ReadWrite, false, &script)?,
        (expected.clone(), 1)
    );
    assert_eq!(
        fixture.configure("/work/b2", ProbeCacheMode::ReadWrite, false, &script)?,
        (expected.clone(), 0)
    );
    // The LTO library that `ld -v` reports is part of its state.
    fixture.host.seed_file(
        Path::new("/Library/Developer/CommandLineTools/usr/lib/libLTO.dylib"),
        b"lto",
    )?;
    assert_eq!(
        fixture.configure("/work/b3", ProbeCacheMode::ReadWrite, false, &script)?,
        (expected.clone(), 1)
    );
    // A changed linker binary runs the query again.
    program(&fixture.host, LINKER, b"ld64 v2")?;
    assert_eq!(
        fixture
            .configure("/work/b4", ProbeCacheMode::ReadWrite, false, &script)?
            .1,
        1
    );
    // Off, verify, and the oracle mode use no stored result.
    assert_eq!(
        fixture
            .configure("/work/b5", ProbeCacheMode::Verify, false, &script)?
            .1,
        1
    );
    fixture.host.env_set(b"WEFTI_ORACLE_MODE", Some(b"1"));
    assert_eq!(
        fixture
            .configure("/work/b6", ProbeCacheMode::ReadWrite, false, &script)?
            .1,
        1
    );
    fixture.host.env_set(b"WEFTI_ORACLE_MODE", None);
    assert_eq!(
        fixture.configure("/work/b7", ProbeCacheMode::ReadWrite, false, &script)?,
        (expected, 0)
    );
    Ok(())
}

#[test]
fn a_linker_version_outside_the_linker_module_is_not_sampled() -> TestResult {
    let fixture = Fixture::new()?;
    let script = format!(
        "execute_process(COMMAND \"{LINKER}\" -v OUTPUT_VARIABLE RESULT ERROR_VARIABLE RESULT)\n"
    );
    assert_eq!(
        fixture
            .configure("/work/b1", ProbeCacheMode::ReadWrite, false, &script)?
            .1,
        1
    );
    assert_eq!(
        fixture
            .configure("/work/b2", ProbeCacheMode::ReadWrite, false, &script)?
            .1,
        1
    );
    Ok(())
}

#[test]
fn an_xcrun_find_miss_is_reused_until_a_tool_appears_in_a_searched_directory() -> TestResult {
    let fixture = Fixture::new()?;
    let script = "execute_process(COMMAND xcrun -find ld-classic OUTPUT_VARIABLE path \
                  OUTPUT_STRIP_TRAILING_WHITESPACE ERROR_QUIET RESULT_VARIABLE code)\n\
                  set(RESULT \"${code}|${path}\")\n";
    let mut build = 0;
    let mut configure = || -> Result<(BString, usize), Box<dyn std::error::Error>> {
        build += 1;
        fixture.configure(
            &format!("/work/b{build}"),
            ProbeCacheMode::ReadWrite,
            false,
            script,
        )
    };
    assert_eq!(configure()?, (BString::from("72|"), 1));
    assert_eq!(configure()?, (BString::from("72|"), 0));
    // A new program in a `PATH` directory changes the miss state.
    program(&fixture.host, "/opt/tools/ld-classic", b"classic")?;
    assert_eq!(configure()?, (BString::from("72|"), 1));
    assert_eq!(configure()?, (BString::from("72|"), 0));
    // A new tool in the Command Line Tools changes the result.
    program(&fixture.host, CLASSIC, b"classic")?;
    let found = BString::from(format!("0|{CLASSIC}"));
    assert_eq!(configure()?, (found.clone(), 1));
    assert_eq!(configure()?, (found, 0));
    Ok(())
}

#[test]
fn a_session_start_query_reads_the_facts_only_for_an_active_session() -> TestResult {
    let fixture = Fixture::new()?;
    // Without `xcrun`, the prefetch starts only the `sw_vers` query of the module.
    fixture.host.remove_file(Path::new("/usr/bin/xcrun"))?;
    let script = format!("include(\"{DARWIN_MODULE}\")\n");
    let version = BString::from("27.0");
    assert_eq!(
        fixture.configure("/work/b1", ProbeCacheMode::ReadWrite, true, &script)?,
        (version.clone(), 1)
    );
    // The prefetch of a new build directory reads the stored result.
    assert_eq!(
        fixture.configure("/work/b2", ProbeCacheMode::ReadWrite, true, &script)?,
        (version.clone(), 0)
    );
    // A verify session discards the stored prefetch and runs the query.
    assert_eq!(
        fixture.configure("/work/b3", ProbeCacheMode::Verify, true, &script)?,
        (version.clone(), 1)
    );
    // A changed system version file changes the platform state.
    fixture.host.seed_file(
        Path::new("/System/Library/CoreServices/SystemVersion.plist"),
        b"<plist>27.1</plist>",
    )?;
    assert_eq!(
        fixture.configure("/work/b4", ProbeCacheMode::ReadWrite, true, &script)?,
        (version, 1)
    );
    Ok(())
}

#[test]
fn only_successful_samples_reach_a_try_compile_child() -> HostResult<()> {
    let fixture = Fixture::new()?;
    let queries = PlatformQueries::default();
    let request = wefti_host::RunRequest {
        pipeline: vec![wefti_host::CommandSpec {
            program: path::from_native(Path::new("/usr/bin/xcrun")),
            args: vec!["-find".into(), "ld-classic".into()],
        }],
        cwd: fixture.host.initial_cwd(),
        env: fixture.host.env_all(),
        stdin: wefti_host::Input::Inherit,
        stdout: wefti_host::Output::Capture,
        stderr: wefti_host::Output::Null,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    let key = super::super::query(fixture.host.as_ref(), &request)
        .ok_or_else(|| wefti_host::HostError::unsupported("Expected a query."))?;
    let launched = super::super::launch_observed(None, fixture.host.as_ref(), &key, &request);
    assert!(launched.state_digest.is_some());
    if let Ok(mut memo) = queries.0.lock() {
        super::super::record(
            None,
            fixture.host.as_ref(),
            &mut memo,
            key,
            &request,
            launched,
            |_| {},
        )?;
        assert_eq!(memo.0.len(), 1);
        assert!(
            memo.get_with_stamps(fixture.host.as_ref(), &request)
                .is_none()
        );
    }
    let snapshot = queries.snapshot(fixture.host.as_ref(), &request.env);
    assert!(snapshot.is_some_and(|snapshot| snapshot.0.is_empty()));
    Ok(())
}

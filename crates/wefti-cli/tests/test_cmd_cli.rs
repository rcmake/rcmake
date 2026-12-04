// SPDX-License-Identifier: MIT OR Apache-2.0

//! Check the native test command with real test processes.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, Host, HostResult, Input, NativeHost, Output, ProcessResult, PureHost, ReadRange,
    RunOutput, RunRequest, Stream, WriteMode,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    host: NativeHost,
    root: PathBuf,
}

impl Fixture {
    fn new() -> HostResult<Self> {
        let host = NativeHost::new()?;
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = Path::new("/tmp").join(format!("wefti-test-cli.{}.{number}", host.system().pid));
        host.create_private_dir(&root)?;
        let fixture = Self { host, root };
        let build = fixture.root.join("build");
        fixture.host.create_dir_all(&build)?;
        fixture.host.write(
            &build.join("fail.cmake"),
            b"message(FATAL_ERROR \"test failure detail\")\n",
            WriteMode::CreateNew,
        )?;
        let program = env!("CARGO_BIN_EXE_wefti");
        let tests = format!(
            "add_test(pass [==[{program}]==] -E echo \"test pass detail\")\n\
             add_test(fail [==[{program}]==] -P fail.cmake)\n\
             add_test(skip [==[{program}]==] -E true)\n\
             set_tests_properties(pass PROPERTIES LABELS \"fast;unit\")\n\
             set_tests_properties(fail PROPERTIES LABELS \"slow;unit\")\n\
             set_tests_properties(skip PROPERTIES DISABLED TRUE)\n"
        );
        fixture.host.write(
            &build.join("CTestTestfile.cmake"),
            tests.as_bytes(),
            WriteMode::CreateNew,
        )?;
        Ok(fixture)
    }

    fn invoke(&self, args: &[&str], exit: i32) -> HostResult<RunOutput> {
        let result = self.host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: env!("CARGO_BIN_EXE_wefti").into(),
                    args: args.iter().copied().map(BString::from).collect(),
                }],
                cwd: self.root.clone(),
                env: self
                    .host
                    .env_all()
                    .into_iter()
                    .filter(|(key, _)| {
                        !matches!(
                            key.as_slice(),
                            b"CTEST_PARALLEL_LEVEL"
                                | b"CTEST_OUTPUT_ON_FAILURE"
                                | b"CLICOLOR_FORCE"
                        )
                    })
                    .collect(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(30)),
                tee: false,
                default_error_mode: false,
            },
            64 * 1024,
        )?;
        assert_eq!(
            result.results,
            [ProcessResult::Exited(exit)],
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(result)
    }

    fn failure_log(&self) -> HostResult<Vec<u8>> {
        self.host.read(
            &self
                .root
                .join("build/Testing/Temporary/LastTestsFailed.log"),
            ReadRange::All { limit: 1024 },
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.root);
    }
}

#[test]
fn reports_parallel_results_and_replays_failed_tests() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let empty = fixture.invoke(&["test", "--failed"], 0)?;
    assert_eq!(empty.stdout, b"No previous test failures.\n");

    let run = fixture.invoke(&["test", "-j", "2", "--slow"], 8)?;
    let text = std::str::from_utf8(&run.stdout)?;
    let mut lines = text
        .lines()
        .take(3)
        .filter_map(|line| {
            Some((
                line.split_whitespace().next()?,
                line.split_whitespace().last()?,
            ))
        })
        .collect::<Vec<_>>();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [("FAIL", "fail"), ("PASS", "pass"), ("SKIP", "skip")]
    );
    let failure_block = text
        .split_once("--- Output for fail ---")
        .ok_or("missing failure output")?
        .1;
    assert!(failure_block.contains("test failure detail"), "{text}");
    assert!(text.contains("1 passed, 1 failed, 1 skipped"), "{text}");
    assert!(
        text.contains("Slowest tests") && text.contains("Duration histogram"),
        "{text}"
    );
    assert!(
        !text.contains("test pass detail") && !text.contains('\x1b'),
        "{text}"
    );
    assert!(run.stderr.is_empty());
    assert_eq!(fixture.failure_log()?, b"2:fail\n");

    let failed = fixture.invoke(&["test", "build", "--failed", "--output-on-failure"], 8)?;
    let text = std::str::from_utf8(&failed.stdout)?;
    assert!(text.contains("0 passed, 1 failed, 0 skipped"), "{text}");
    assert!(text.contains("test failure detail"), "{text}");
    assert_eq!(fixture.failure_log()?, b"2:fail\n");
    Ok(())
}

#[test]
fn repeats_a_name_match_and_filters_labels() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let repeat = fixture.invoke(
        &["test", "-R", "^pass$", "--repeat-until-fail", "2", "-V"],
        0,
    )?;
    let text = std::str::from_utf8(&repeat.stdout)?;
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("PASS "))
            .count(),
        2
    );
    assert_eq!(text.matches("test pass detail").count(), 2);
    assert!(text.contains("1 passed, 0 failed, 0 skipped"), "{text}");

    let filtered = fixture.invoke(&["test", "-L", "^unit$", "-LE", "^slow$", "-E", "skip"], 0)?;
    let text = std::str::from_utf8(&filtered.stdout)?;
    assert!(
        text.starts_with("PASS ") && text.contains("1 passed, 0 failed, 0 skipped"),
        "{text}"
    );
    assert!(!text.contains("FAIL ") && !text.contains("SKIP "), "{text}");
    Ok(())
}

#[test]
fn ctest_persona_keeps_its_exact_output_and_failure_log() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(
        Path::new("/work/CTestTestfile.cmake"),
        b"add_test(fail example)\n",
    )?;
    host.set_command_handler(|_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(1)],
            stdout: b"why it failed\n".to_vec(),
            ..RunOutput::default()
        })
    })?;
    let argv = ["ctest", "--output-on-failure"].map(BString::from);
    assert_eq!(wefti_cli::run(&argv, host.clone()), 8);
    assert_eq!(
        host.stream_bytes(Stream::Stdout),
        b"Test project /work\n    Start 1: fail\n1/1 Test #1: fail .............................***Failed    0.00 sec\nwhy it failed\n\n\n0% tests passed, 1 tests failed out of 1\n\nTotal Test time (real) =   0.00 sec\n\nThe following tests FAILED:\n\t  1 - fail (Failed)\n"
    );
    assert_eq!(
        host.stream_bytes(Stream::Stderr),
        b"Errors while running CTest\n"
    );
    assert_eq!(
        host.read(
            Path::new("/work/Testing/Temporary/LastTestsFailed.log"),
            ReadRange::All { limit: 1024 }
        )?,
        b"1:fail\n"
    );
    Ok(())
}

#[test]
fn reports_a_test_that_cannot_start() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fixture.host.write(
        &fixture.root.join("build/CTestTestfile.cmake"),
        b"add_test(missing NOT_AVAILABLE)\n",
        WriteMode::Append,
    )?;
    let run = fixture.invoke(&["test", "-R", "^missing$"], 8)?;
    let output = std::str::from_utf8(&run.stdout)?;
    assert!(
        output.contains("missing - The test is unavailable in this configuration."),
        "{output}"
    );
    assert!(run.stderr.is_empty());
    Ok(())
}

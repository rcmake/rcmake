// SPDX-License-Identifier: MIT OR Apache-2.0

//! Test execution callbacks for clients that render their own reports.

use std::path::{Path, PathBuf};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::Host;

use crate::execution::{ResultLine, Status};
use crate::selection::PlannedTest;
use crate::{CtestError, state};

/// Identifies a test in the execution plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestEventInfo {
    /// One-based CTest test number.
    pub index: usize,
    /// Number of tests in the plan, including fixtures.
    pub total: usize,
    /// Test name.
    pub name: BString,
    /// Labels of the test.
    pub labels: Vec<BString>,
    /// Program and arguments of the test. The program is resolved when possible.
    pub command: Vec<BString>,
    /// Working directory used to resolve relative paths in the command.
    pub working_directory: PathBuf,
}

/// Result of one test attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestEventStatus {
    /// The test passed.
    Passed,
    /// The test failed.
    Failed,
    /// CTest could not start the test.
    NotRun,
    /// The test exceeded its time limit.
    Timeout,
    /// CTest skipped the test or the project disabled it.
    Skipped,
}

/// Process result and captured output from one attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestEventResult {
    /// Result after CTest applies the test properties.
    pub status: TestEventStatus,
    /// Time spent in the test process.
    pub duration: Duration,
    /// Exit code if the process exited normally.
    pub exit_code: Option<i32>,
    /// Captured standard output and standard error.
    pub output: Vec<u8>,
    /// Diagnostic that explains an execution problem, if available.
    pub detail: Option<BString>,
}

/// Receives synchronous callbacks on the scheduler thread.
pub trait TestEvents: Send + Sync {
    /// Reports the total number of tests before scheduling starts.
    fn plan(&self, total: usize) {
        let _ = total;
    }

    /// Reports the start of a test attempt.
    fn started(&self, test: &TestEventInfo);

    /// Reports the result of a test attempt.
    fn finished(&self, test: &TestEventInfo, result: &TestEventResult);

    /// Reports captured output after the attempt finishes and before `finished`.
    fn output(&self, test: &TestEventInfo, bytes: &[u8]) {
        let _ = (test, bytes);
    }
}

impl TestEventInfo {
    pub(crate) fn new(test: &PlannedTest, total: usize) -> Self {
        Self {
            index: test.number,
            total,
            name: test.name.clone(),
            labels: test.list(b"LABELS"),
            working_directory: test.working_directory(),
            command: std::iter::once(&test.command.program)
                .chain(&test.command.args)
                .cloned()
                .collect(),
        }
    }
}

impl From<&ResultLine> for TestEventResult {
    fn from(result: &ResultLine) -> Self {
        Self {
            status: match result.status {
                Status::Passed => TestEventStatus::Passed,
                Status::Failed => TestEventStatus::Failed,
                Status::NotRun => TestEventStatus::NotRun,
                Status::Timeout => TestEventStatus::Timeout,
                Status::Disabled | Status::Skipped => TestEventStatus::Skipped,
            },
            duration: result.elapsed,
            exit_code: result.exit_code,
            output: result.output.clone(),
            detail: result.detail.as_deref().map(BString::from),
        }
    }
}

pub(crate) const FAILURE_LOG: &str = "Testing/Temporary/LastTestsFailed.log";

pub(crate) fn configured_failure_log(
    host: &dyn Host,
    dir: &Path,
    config: Option<&BString>,
) -> Result<Option<Vec<u8>>, CtestError> {
    let Some(config) =
        config.filter(|name| !name.is_empty() && !name.iter().any(|byte| b"\\/:\0".contains(byte)))
    else {
        return Ok(None);
    };
    let path = dir
        .join("Testing/Temporary")
        .join(wefti_host::path::to_native(
            &[b"LastTestsFailed_", config.as_slice(), b".log"].concat(),
        ));
    state::read_optional(host, &path)
}

/// Check for previous failures. Prefer the configuration log when it exists.
///
/// # Errors
///
/// Returns an error if the failure log cannot be read.
pub fn has_previous_failures(
    host: &dyn Host,
    dir: &Path,
    config: Option<&BString>,
) -> Result<bool, CtestError> {
    if let Some(data) = configured_failure_log(host, dir, config)? {
        return Ok(state::lines(&data).any(|line| {
            let mut fields = line.splitn(2, |&byte| byte == b':');
            let number = fields
                .next()
                .and_then(|number| std::str::from_utf8(number).ok()?.parse::<usize>().ok());
            fields.next().is_some() && number.is_some_and(|number| number > 0)
        }));
    }
    Ok(!state::last_failed(host, dir)?.is_empty())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::{Arc, Mutex, PoisonError};

    use wefti_host::{HostResult, ProcessResult, PureHost, ReadRange, RunOutput, Stream};

    use super::*;
    use crate::{main, run_ctest_with_events};

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Plan(usize),
        Start(TestEventInfo),
        Output(usize, Vec<u8>),
        Finish(usize, TestEventResult),
    }

    #[derive(Default)]
    struct Observer(Mutex<Vec<Event>>);

    impl Observer {
        fn push(&self, event: Event) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event);
        }
    }

    impl TestEvents for Observer {
        fn plan(&self, total: usize) {
            self.push(Event::Plan(total));
        }

        fn started(&self, test: &TestEventInfo) {
            self.push(Event::Start(test.clone()));
        }

        fn output(&self, test: &TestEventInfo, bytes: &[u8]) {
            self.push(Event::Output(test.index, bytes.to_vec()));
        }

        fn finished(&self, test: &TestEventInfo, result: &TestEventResult) {
            self.push(Event::Finish(test.index, result.clone()));
        }
    }

    fn fixture() -> HostResult<Arc<PureHost>> {
        let host = Arc::new(PureHost::default());
        host.seed_file(
            Path::new("/work/CTestTestfile.cmake"),
            b"add_test(pass example good)\nset_tests_properties(pass PROPERTIES LABELS \"fast;smoke\")\nadd_test(fail example bad)\nadd_test(skip example ignored)\nset_tests_properties(skip PROPERTIES DISABLED TRUE)\n",
        )?;
        host.set_command_handler(|host, request, _| {
            let failure = request
                .pipeline
                .first()
                .and_then(|command| command.args.first())
                .is_some_and(|value| value == "bad");
            host.sleep(Duration::from_millis(20));
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(i32::from(failure))],
                stdout: if failure {
                    b"broken\n".to_vec()
                } else {
                    b"ok\n".to_vec()
                },
                ..RunOutput::default()
            })
        })?;
        Ok(host)
    }

    #[test]
    fn events_include_the_working_directory_and_start_failure_detail() -> HostResult<()> {
        let host = Arc::new(PureHost::default());
        host.seed_file(
            Path::new("/work/CTestTestfile.cmake"),
            b"add_test(missing NOT_AVAILABLE)\nset_tests_properties(missing PROPERTIES WORKING_DIRECTORY test-data)\n",
        )?;
        let observer = Arc::new(Observer::default());
        assert_eq!(
            run_ctest_with_events(&[], host, Some(observer.clone()), true),
            8
        );
        let events = observer.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(matches!(
            events.as_slice(),
            [Event::Plan(1), Event::Start(info), Event::Finish(1, result)]
                if info.working_directory == Path::new("/work/test-data")
                    && result.status == TestEventStatus::NotRun
                    && result.detail.as_ref().is_some_and(|detail| detail == "The test is unavailable in this configuration.")
        ));
        Ok(())
    }

    #[test]
    fn events_report_the_plan_and_each_attempt_without_changing_ctest_bytes()
    -> Result<(), Box<dyn Error>> {
        let ordinary = fixture()?;
        let observed = fixture()?;
        let quiet = fixture()?;
        let argv: Vec<_> = [
            "ctest",
            "--repeat",
            "until-fail:2",
            "--output-on-failure",
            "--output-junit",
            "/work/results.xml",
        ]
        .into_iter()
        .map(BString::from)
        .collect();
        let observer = Arc::new(Observer::default());
        assert_eq!(main(&argv, ordinary.clone()), 8);
        let args = argv.get(1..).ok_or("missing CTest arguments")?;
        assert_eq!(
            run_ctest_with_events(args, observed.clone(), Some(observer.clone()), false),
            8
        );
        assert_eq!(
            run_ctest_with_events(
                args,
                quiet.clone(),
                Some(Arc::new(Observer::default())),
                true
            ),
            8
        );
        for stream in [Stream::Stdout, Stream::Stderr] {
            assert_eq!(ordinary.stream_bytes(stream), observed.stream_bytes(stream));
            assert!(quiet.stream_bytes(stream).is_empty());
        }
        let read = |host: &PureHost, file: &str| {
            host.read(
                &Path::new("/work").join(file),
                ReadRange::All { limit: 64 * 1024 },
            )
        };
        for file in [FAILURE_LOG, "Testing/Temporary/LastTest.log", "results.xml"] {
            let expected = read(&ordinary, file)?;
            assert_eq!(expected, read(&observed, file)?);
            assert_eq!(expected, read(&quiet, file)?);
        }
        assert_eq!(read(&ordinary, FAILURE_LOG)?, b"2:fail\n");

        let info = |index, name: &str, args: &str, labels: &[&str]| TestEventInfo {
            index,
            total: 3,
            name: name.into(),
            labels: labels.iter().copied().map(BString::from).collect(),
            command: ["example", args].into_iter().map(BString::from).collect(),
            working_directory: PathBuf::from("/work"),
        };
        let result = |status, ms, exit_code, output: &[u8]| TestEventResult {
            status,
            duration: Duration::from_millis(ms),
            exit_code,
            output: output.to_vec(),
            detail: None,
        };
        let pass = info(1, "pass", "good", &["fast", "smoke"]);
        let passed = result(TestEventStatus::Passed, 20, Some(0), b"ok\n");
        assert_eq!(
            *observer.0.lock().unwrap_or_else(PoisonError::into_inner),
            [
                Event::Plan(3),
                Event::Start(pass.clone()),
                Event::Output(1, b"ok\n".to_vec()),
                Event::Finish(1, passed.clone()),
                Event::Start(pass),
                Event::Output(1, b"ok\n".to_vec()),
                Event::Finish(1, passed),
                Event::Start(info(2, "fail", "bad", &[])),
                Event::Output(2, b"broken\n".to_vec()),
                Event::Finish(2, result(TestEventStatus::Failed, 20, Some(1), b"broken\n")),
                Event::Start(info(3, "skip", "ignored", &[])),
                Event::Finish(3, result(TestEventStatus::Skipped, 0, None, b"")),
            ]
        );
        Ok(())
    }
}

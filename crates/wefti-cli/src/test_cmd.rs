// SPDX-License-Identifier: MIT OR Apache-2.0

//! Run CTest tests with the native Wefti reporter.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wefti_base::BString;
use wefti_ctest::{TestEventInfo, has_previous_failures, run_ctest_with_events};
use wefti_host::{FileKind, Follow, Host, Stream, path};
use wefti_instrument::interrupt::{guard_and_flush, is_interrupted};

use crate::options::split_flag;

mod reporter;
mod watch;

const HELP: &[u8] = b"\
Usage: wefti test [<dir>] [options]
  -j, --parallel N        Run up to N jobs at a time. Use 0 for the maximum.
  -C, --config CONFIG     Select a build configuration.
  --failed                Run the tests from the previous failure log.
  --watch                 Rebuild and test when source files change.
  --repeat-until-fail N   Run each test up to N times or until it fails.
  -R REGEX, -E REGEX      Include or exclude tests by name.
  -L LABEL, -LE LABEL     Include or exclude tests by label.
  --slow                  Show the slowest tests and a duration histogram.
  --output-on-failure     Show output from failed tests. This is the default.
  -V, --verbose           Show output from all tests.
  --stop-on-failure       Stop starting tests after a failure.
  --timeout SECONDS       Set the default time limit for a test.
  -h, --help              Show this help.
";

#[derive(Default)]
struct Options {
    directory: Option<BString>,
    config: Option<BString>,
    jobs: Option<usize>,
    include: Option<BString>,
    forwarded: Vec<BString>,
    failed: bool,
    watch: bool,
    slow: bool,
    verbose: bool,
}

impl Options {
    fn parse(args: &[BString]) -> Result<Option<Self>, String> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = split_flag(arg, b'=');
            let flag_name = String::from_utf8_lossy(flag);
            let mut value = || {
                inline
                    .or_else(|| args.next().map(|arg| arg.as_slice()))
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("Give a value for {flag_name}."))
            };
            let invalid_number = || format!("Give a valid number for {flag_name}.");
            match flag {
                b"-h" | b"--help" if inline.is_none() => return Ok(None),
                b"--failed" if inline.is_none() => options.failed = true,
                b"--watch" if inline.is_none() => options.watch = true,
                b"--slow" if inline.is_none() => options.slow = true,
                b"-V" | b"--verbose" if inline.is_none() => options.verbose = true,
                b"--output-on-failure" | b"--stop-on-failure" if inline.is_none() => {
                    options.forwarded.push(arg.clone());
                }
                b"-j" | b"--parallel" => {
                    options.jobs = Some(parse_number(value()?).ok_or_else(invalid_number)?);
                }
                _ if flag.starts_with(b"-j") && inline.is_none() => {
                    options.jobs = Some(
                        flag.get(2..)
                            .and_then(parse_number)
                            .ok_or_else(invalid_number)?,
                    );
                }
                b"-C" | b"--config" => options.config = Some(value()?.into()),
                b"-R" => options.include = Some(value()?.into()),
                b"-E" | b"-L" | b"-LE" => {
                    options.forwarded.push(option_value(flag, value()?));
                }
                b"--repeat-until-fail" => {
                    let count: i32 = parse_number(value()?)
                        .filter(|count| *count > 0)
                        .ok_or_else(invalid_number)?;
                    options
                        .forwarded
                        .push(format!("--repeat=until-fail:{count}").into());
                }
                b"--timeout" => {
                    let seconds: f64 = parse_number(value()?)
                        .filter(|&seconds| Duration::try_from_secs_f64(seconds).is_ok())
                        .ok_or_else(invalid_number)?;
                    options
                        .forwarded
                        .push(format!("--timeout={seconds:e}").into());
                }
                _ if !arg.starts_with(b"-") && options.directory.is_none() => {
                    options.directory = Some(arg.clone());
                }
                _ => return Err(format!("Unknown argument '{arg}'.")),
            }
        }
        Ok(Some(options))
    }

    fn directory(&self, host: &dyn Host) -> PathBuf {
        if let Some(dir) = &self.directory {
            return crate::resolve_cli_path(host, dir);
        }
        let cwd = host.initial_cwd();
        let build = cwd.join("build");
        if ["CTestTestfile.cmake", "CMakeCache.txt"]
            .iter()
            .any(|name| is_file(host, &build.join(name)))
        {
            build
        } else {
            cwd
        }
    }

    fn ctest_args(&self, dir: &Path, include: Option<&BString>) -> Vec<BString> {
        let mut args = vec![option_value(b"--test-dir", &path::from_native(dir))];
        if let Some(config) = &self.config {
            args.push(option_value(b"-C", config));
        }
        if let Some(jobs) = self.jobs {
            args.push(format!("--parallel={jobs}").into());
        }
        if let Some(include) = include.or(self.include.as_ref()) {
            args.push(option_value(b"-R", include));
        }
        if self.failed {
            args.push("--rerun-failed".into());
        }
        args.extend(self.forwarded.iter().cloned());
        args
    }
}

fn parse_number<T: std::str::FromStr>(value: &[u8]) -> Option<T> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn option_value(flag: &[u8], value: &[u8]) -> BString {
    [flag, b"=", value].concat().into()
}

fn is_file(host: &dyn Host, file: &Path) -> bool {
    host.metadata_fresh(file, Follow::Yes)
        .is_ok_and(|metadata| metadata.kind == FileKind::File)
}

fn error(host: &dyn Host, message: impl std::fmt::Display) {
    host.write_out(
        Stream::Stderr,
        format!("wefti test: {message}\n").as_bytes(),
    );
}

pub(crate) fn run(argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let options = match Options::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            host.write_out(Stream::Stdout, HELP);
            return 0;
        }
        Err(message) => {
            error(host.as_ref(), message);
            return 2;
        }
    };
    let dir = options.directory(host.as_ref());
    if let Some(code) = failure_history_exit(&options, &dir, host.as_ref()) {
        return code;
    }
    if options.watch {
        return watch::run(argv0, &options, &dir, &host);
    }
    run_tests(&options, &dir, &host, None).0
}

fn failure_history_exit(options: &Options, dir: &Path, host: &dyn Host) -> Option<i32> {
    if !options.failed {
        return None;
    }
    match has_previous_failures(host, dir, options.config.as_ref()) {
        Ok(true) => None,
        Ok(false) => {
            host.write_out(Stream::Stdout, b"No previous test failures.\n");
            Some(0)
        }
        Err(message) => {
            error(host, message);
            Some(1)
        }
    }
}

fn run_tests(
    options: &Options,
    dir: &Path,
    host: &Arc<dyn Host>,
    include: Option<&BString>,
) -> (i32, Option<Vec<TestEventInfo>>) {
    if options.watch && is_interrupted() {
        return (130, None);
    }
    let reporter = Arc::new(reporter::Reporter::new(
        Arc::clone(host),
        options.slow,
        options.verbose,
    ));
    // The interrupt thread must stay independent of reporter writes.
    let run = guard_and_flush(
        options.watch,
        |_| {},
        || {
            if options.watch && is_interrupted() {
                return 130;
            }
            run_ctest_with_events(
                &options.ctest_args(dir, include),
                Arc::clone(host),
                Some(reporter.clone()),
                true,
            )
        },
    );
    if run.signal.is_some() || (options.watch && is_interrupted()) {
        return (130, None);
    }
    (run.value, reporter.complete())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use wefti_host::{ProcessResult, PureHost, RunOutput};

    use super::*;

    fn argv(args: &[&str]) -> Vec<BString> {
        args.iter().copied().map(BString::from).collect()
    }

    #[test]
    fn parses_and_forwards_options() -> Result<(), Box<dyn Error>> {
        let options = Options::parse(&argv(&[
            "out=debug",
            "--parallel=3",
            "-C",
            "Debug",
            "--failed",
            "--watch",
            "--repeat-until-fail",
            "2",
            "-R",
            "a|b",
            "-E",
            "skip",
            "-L",
            "unit",
            "-LE",
            "slow",
            "--slow",
            "--output-on-failure",
            "-V",
            "--stop-on-failure",
            "--timeout",
            "0.25",
        ]))?
        .ok_or("expected options")?;
        let host = PureHost::default();
        assert_eq!(options.directory(&host), Path::new("/work/out=debug"));
        assert!(options.failed && options.watch && options.slow && options.verbose);
        assert_eq!(
            options.ctest_args(Path::new("/work/out=debug"), None),
            argv(&[
                "--test-dir=/work/out=debug",
                "-C=Debug",
                "--parallel=3",
                "-R=a|b",
                "--rerun-failed",
                "--repeat=until-fail:2",
                "-E=skip",
                "-L=unit",
                "-LE=slow",
                "--output-on-failure",
                "--stop-on-failure",
                "--timeout=2.5e-1",
            ])
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_counts_timeouts_and_extra_operands() {
        let host = Arc::new(PureHost::default());
        for args in [
            &["-j", "-1"][..],
            &["-j", "bad"],
            &["--parallel"],
            &["--repeat-until-fail", "0"],
            &["--repeat-until-fail", "2147483648"],
            &["--timeout", "NaN"],
            &["--timeout=1e100"],
            &["--timeout", "-1"],
            &["--timeout", "1s"],
            &["one", "two"],
            &["--unknown"],
        ] {
            assert_eq!(run(None, &argv(args), host.clone()), 2, "{args:?}");
        }
        assert_eq!(run(None, &argv(&["--help"]), host.clone()), 0);
        assert_eq!(host.stream_bytes(Stream::Stdout), HELP);
    }

    #[test]
    fn failed_prefers_config_history_and_falls_back_to_shared_history() -> Result<(), Box<dyn Error>>
    {
        let host = Arc::new(PureHost::default());
        let seed = |file: &str, data: &[u8]| host.seed_file(Path::new(file), data);
        seed(
            "/work/build/CTestTestfile.cmake",
            b"add_test(shared test shared)\nadd_test(config test config)\n",
        )?;
        host.set_command_handler(|_, _, _| {
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        assert_eq!(run(None, &argv(&["--failed"]), host.clone()), 0);
        assert_eq!(run(None, &argv(&["--failed", "--watch"]), host.clone()), 0);
        let empty = host.stream_bytes(Stream::Stdout);
        assert_eq!(
            empty,
            b"No previous test failures.\nNo previous test failures.\n"
        );

        seed(
            "/work/build/Testing/Temporary/LastTestsFailed.log",
            b"1:shared\n",
        )?;
        seed(
            "/work/build/Testing/Temporary/LastTestsFailed_Debug.log",
            b"2:config:\r\n",
        )?;
        assert_eq!(
            run(None, &argv(&["--failed", "-C", "Debug"]), host.clone()),
            0
        );
        let first = host.stream_bytes(Stream::Stdout);
        let debug = std::str::from_utf8(
            first
                .strip_prefix(empty.as_slice())
                .ok_or("missing first run")?,
        )?;
        assert!(debug.contains(" config\n"), "{debug}");
        assert!(!debug.contains("shared"), "{debug}");

        assert_eq!(
            run(
                None,
                &argv(&["--failed", "--config", "Release"]),
                host.clone()
            ),
            0
        );
        let second = host.stream_bytes(Stream::Stdout);
        let release = std::str::from_utf8(
            second
                .strip_prefix(first.as_slice())
                .ok_or("missing Debug run")?,
        )?;
        assert!(release.contains(" shared\n"), "{release}");
        assert!(!release.contains("config"), "{release}");
        Ok(())
    }
}

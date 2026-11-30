use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rcmake_base::BString;
use rcmake_eval::{CmdError, CmdResult, Cx};
use rcmake_expr::ExpandedArg;
use rcmake_host::{Host, Stream, path};

use super::{
    Arguments, HandlerResult, SESSION, Settings, Start, absolute, configuration, directory, error,
    extra_verbose, prior_start, verbose, with_capture,
};
use crate::cli::{self, Invocation};
use crate::dart::{Dashboard, Tag};
use crate::{CtestError, CtestOptions, runner::run_tests_with_dashboard};

/// The keywords with a value that `ctest_test()` and `ctest_memcheck()` accept.
const TEST_KEYS: &[&[u8]] = &[
    b"INCLUDE",
    b"EXCLUDE",
    b"INCLUDE_LABEL",
    b"EXCLUDE_LABEL",
    b"EXCLUDE_FIXTURE",
    b"EXCLUDE_FIXTURE_SETUP",
    b"EXCLUDE_FIXTURE_CLEANUP",
    b"INCLUDE_FROM_FILE",
    b"EXCLUDE_FROM_FILE",
    b"COVERAGE_TOOL",
    b"PARALLEL_LEVEL",
    b"PRESET",
    b"PRESETS_FILE",
    b"OUTPUT_JUNIT",
    b"REPEAT",
    b"RESOURCE_SPEC_FILE",
    b"TEST_LOAD",
    b"START",
    b"END",
    b"STRIDE",
    b"SCHEDULE_RANDOM",
    b"STOP_TIME",
];

/// The memory check settings and the script variables that set them.
const MEMCHECK_VARIABLES: &[(&[u8], &[u8])] = &[
    (b"MemoryCheckType", b"CTEST_MEMORYCHECK_TYPE"),
    (
        b"MemoryCheckSanitizerOptions",
        b"CTEST_MEMORYCHECK_SANITIZER_OPTIONS",
    ),
    (b"MemoryCheckCommand", b"CTEST_MEMORYCHECK_COMMAND"),
    (
        b"MemoryCheckCommandOptions",
        b"CTEST_MEMORYCHECK_COMMAND_OPTIONS",
    ),
    (
        b"MemoryCheckSuppressionFile",
        b"CTEST_MEMORYCHECK_SUPPRESSIONS_FILE",
    ),
];

/// Runs the memory check step: `ctest_memcheck(...)`.
///
/// It takes the `ctest_test()` arguments and `DEFECT_COUNT <var>`, which
/// receives the number of defects that the memory checker found.
pub(super) fn ctest_memcheck(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let keys: Vec<&[u8]> = TEST_KEYS
        .iter()
        .copied()
        .chain([b"DEFECT_COUNT".as_slice()])
        .collect();
    with_capture(
        cx,
        args,
        &keys,
        &[b"STOP_ON_FAILURE", b"APPEND"],
        |cx, args| run_handler(cx, args, true),
    )
}

pub(super) fn ctest_test(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    with_capture(
        cx,
        args,
        TEST_KEYS,
        &[b"STOP_ON_FAILURE", b"APPEND"],
        |cx, args| run_handler(cx, args, false),
    )
}

fn run_handler(
    cx: &mut Cx<'_>,
    args: &Arguments<'_>,
    memcheck: bool,
) -> Result<HandlerResult, CmdError> {
    let previous = prior_start();
    let build = directory(
        cx,
        args.value(b"BUILD"),
        b"CTEST_BINARY_DIRECTORY",
        previous.as_ref().map(|start| start.build.as_path()),
    )?;
    let config = cx.var(b"CTEST_CONFIGURATION_TYPE");
    let (host, settings) = SESSION
        .with_borrow_mut(|session| {
            session.as_mut().map(|session| {
                if let Some(config) = config {
                    session.settings.config = Some(config);
                }
                (Arc::clone(&session.host), session.settings.clone())
            })
        })
        .ok_or_else(|| error("requires a dashboard script session"))?;
    let mut invocation =
        test_invocation(cx, args, host.as_ref(), settings, previous.as_ref(), &build)?;
    if memcheck {
        invocation.actions = vec!["memcheck".into()];
        let mut read = |name: &[u8]| {
            let value = cx.var_or_empty(name);
            crate::discovery::split_commands(cx, &value)
                .ok_or_else(|| error(format!("cannot split the {} commands", BString::from(name))))
        };
        let pre = read(b"CTEST_CUSTOM_PRE_MEMCHECK")?;
        let post = read(b"CTEST_CUSTOM_POST_MEMCHECK")?;
        invocation.memcheck_custom = Some(crate::memcheck::Custom {
            pre,
            post,
            ignore: rcmake_base::list::split(
                &cx.var_or_empty(b"CTEST_CUSTOM_MEMCHECK_IGNORE"),
                rcmake_base::list::Empty::Drop,
            ),
        });
    }
    let _environment = crate::PresetEnvironment::apply(host.as_ref(), &invocation.environment);
    let mut configuration = configuration(
        cx,
        &build,
        previous.as_ref().map(|start| start.source.as_path()),
    )?;
    if memcheck {
        for &(key, variable) in MEMCHECK_VARIABLES {
            if cx.var_defined(variable) {
                configuration.set(key, &cx.var_or_empty(variable));
            }
        }
    }
    let tag = match previous.filter(|start| start.build == build) {
        Some(start) => start.tag,
        None => Tag::read(host.as_ref(), &build).map_err(|err| error(err.to_string()))?,
    };
    let dashboard = Dashboard {
        directory: build,
        tag,
        configuration,
        show_project: !args.flag(b"QUIET"),
    };
    let run = match run_tests_with_dashboard(Arc::clone(&host), &invocation, true, Some(dashboard))
    {
        Ok(run) => run,
        Err(failure) => {
            let (message, capture_error) = match failure {
                // CTest logs these as errors and the test handler returns -1.
                // The script continues, and the error marks the script as
                // failed unless `CAPTURE_CMAKE_ERROR` captures it.
                failure @ (CtestError::DependencyCycle(_) | CtestError::TestList(_)) => {
                    (failure.to_string(), true)
                }
                CtestError::Memcheck { message, error } => (message, error),
                CtestError::Resource(message) => (message, false),
                failure => return Err(error(failure.to_string())),
            };
            host.write_out(Stream::Stderr, format!("{message}\n").as_bytes());
            // The handler returned before it ran a test, so the memory check
            // found no defects. `ctest_memcheck()` sets `DEFECT_COUNT` after
            // each handler return.
            if memcheck && let Some(variable) = args.value(b"DEFECT_COUNT") {
                cx.set_var(variable, "0".to_string().into());
            }
            return Ok(HandlerResult {
                code: -1,
                capture_error,
            });
        }
    };
    if run.no_tests && !invocation.options.ignore_no_tests && !args.flag(b"RETURN_VALUE") {
        cx.set_fatal();
        return Err(CmdError::Reported);
    }
    let mut capture_error = run.start_error;
    if let Some((defects, errors)) = run.memcheck {
        capture_error |= errors;
        if let Some(variable) = args.value(b"DEFECT_COUNT") {
            cx.set_var(variable, defects.to_string().into());
        }
    }
    Ok(HandlerResult {
        code: if run.outcome.exit_code == 0 { 0 } else { -1 },
        capture_error,
    })
}

fn test_invocation(
    cx: &mut Cx<'_>,
    args: &Arguments<'_>,
    host: &dyn Host,
    settings: Settings,
    previous: Option<&Start>,
    build: &Path,
) -> Result<Invocation, CmdError> {
    let config = settings.config.filter(|value| !value.is_empty());
    let global_timeout = settings.timeout.filter(|timeout| !timeout.is_zero());
    let ctest_timeout = script_test_timeout(
        cx.var(b"CTEST_TEST_TIMEOUT")
            .as_ref()
            .map(|value| value.as_slice()),
    );
    let parallel = args
        .value(b"PARALLEL_LEVEL")
        .map(|value| value.as_slice())
        .or_else(|| args.flag(b"PARALLEL_LEVEL").then_some(b"".as_slice()));
    let jobs = parallel
        .map(|value| {
            if value.is_empty() {
                return Ok(rcmake_presets::TestJobs::Automatic);
            }
            parse_number(value)
                .and_then(|jobs| u32::try_from(jobs).ok())
                .map(rcmake_presets::TestJobs::Count)
                .ok_or_else(|| {
                    dashboard_argument_error(
                        cx,
                        args,
                        format!("ParallelLevel invalid value: {}", BString::from(value)),
                    )
                })
        })
        .transpose()?;
    let (test_load, load_diagnostic) = args.value(b"TEST_LOAD").map_or_else(
        || {
            (
                cx.var_or_empty(b"CTEST_TEST_LOAD"),
                "Invalid value for 'CTEST_TEST_LOAD' : ",
            )
        },
        |value| (value.clone(), "Invalid value for 'TEST_LOAD' : "),
    );
    let test_load = if test_load.is_empty() {
        None
    } else {
        cli::warning_number(host, &test_load, load_diagnostic)
    };
    let setting = |key, vars: &[&[u8]]| {
        args.value(key).cloned().or_else(|| {
            vars.iter()
                .map(|var| cx.var_or_empty(var))
                .find(|value| !value.is_empty())
        })
    };
    let source = previous.map_or_else(
        || {
            absolute(
                &host.initial_cwd(),
                &cx.var_or_empty(b"CTEST_SOURCE_DIRECTORY"),
            )
        },
        |start| start.source.clone(),
    );
    let mut invocation = Invocation {
        options: CtestOptions {
            test_dir: build.to_path_buf(),
            config,
            include: args.value(b"INCLUDE").cloned().or(settings.include),
            exclude: args.value(b"EXCLUDE").cloned().or(settings.exclude),
            include_labels: if args.flag(b"INCLUDE_LABEL") {
                args.labels(b"INCLUDE_LABEL")
            } else {
                settings.include_labels
            },
            exclude_labels: if args.flag(b"EXCLUDE_LABEL") {
                args.labels(b"EXCLUDE_LABEL")
            } else {
                settings.exclude_labels
            },
            ..CtestOptions::default()
        },
        preset: setting(b"PRESET", &[b"CTEST_TEST_PRESET", b"CTEST_PRESET"]),
        presets_file: setting(b"PRESETS_FILE", &[b"CTEST_PRESETS_FILE"])
            .map(|file| absolute(&source, &file)),
        selection: settings.selection,
        test_load,
        ..Invocation::default()
    };
    for (option, var) in [
        (
            &mut invocation.selection.exclude_fixture,
            b"EXCLUDE_FIXTURE".as_slice(),
        ),
        (
            &mut invocation.selection.exclude_fixture_setup,
            b"EXCLUDE_FIXTURE_SETUP",
        ),
        (
            &mut invocation.selection.exclude_fixture_cleanup,
            b"EXCLUDE_FIXTURE_CLEANUP",
        ),
    ] {
        if let Some(value) = args.value(var) {
            *option = Some(value.clone());
        }
    }
    if let Some(file) = args.value(b"INCLUDE_FROM_FILE") {
        invocation.selection.tests_from_file = Some(path::to_native(file));
    }
    if let Some(file) = args.value(b"EXCLUDE_FROM_FILE") {
        invocation.selection.exclude_from_file = Some(path::to_native(file));
    }
    let range = [b"START".as_slice(), b"END", b"STRIDE"]
        .map(|key| args.value(key).cloned().unwrap_or_default());
    if range.iter().any(|value| !value.is_empty()) {
        invocation.selection.indices = Some(crate::selection::IndexSource::Argument(
            range.join(b",".as_slice()).into(),
        ));
    }
    if let Some(random) = args.value(b"SCHEDULE_RANDOM") {
        invocation.execution.schedule_random = Some(rcmake_base::truth::is_on(random));
    }
    if let Some(stop) = args.value(b"STOP_TIME") {
        invocation.stop_time = cli::parse_stop_time(stop);
    }
    invocation.coverage_tool = args.value(b"COVERAGE_TOOL").cloned();
    invocation.execution.no_tests_action = settings.no_tests_action;
    invocation.execution.resource_spec_file = args
        .value(b"RESOURCE_SPEC_FILE")
        .filter(|file| !file.is_empty())
        .cloned()
        .or_else(|| {
            cx.var(b"CTEST_RESOURCE_SPEC_FILE")
                .filter(|file| !file.is_empty())
        })
        .or(settings.resource_spec_file);
    invocation.execution.interactive_debugging = settings.interactive_debugging.or(Some(false));
    invocation.output.max_passed_test_output_size =
        parse_output_limit(cx, b"CTEST_CUSTOM_MAXIMUM_PASSED_TEST_OUTPUT_SIZE");
    invocation.output.max_failed_test_output_size =
        parse_output_limit(cx, b"CTEST_CUSTOM_MAXIMUM_FAILED_TEST_OUTPUT_SIZE");
    let truncation = cx.var_or_empty(b"CTEST_CUSTOM_TEST_OUTPUT_TRUNCATION");
    if !truncation.is_empty() {
        invocation.output.test_output_truncation =
            Some(cli::truncation_mode(&truncation).ok_or_else(|| {
                dashboard_argument_error(
                    cx,
                    args,
                    format!("Invalid value for CTEST_CUSTOM_TEST_OUTPUT_TRUNCATION: {truncation}"),
                )
            })?);
    }
    invocation.output.quiet = (!verbose()).then_some(true);
    invocation.output.verbosity = extra_verbose().then_some(rcmake_presets::TestVerbosity::Extra);
    invocation.output.output_junit_file = args.value(b"OUTPUT_JUNIT").cloned();
    invocation.execution.stop_on_failure = args.flag(b"STOP_ON_FAILURE").then_some(true);
    invocation.execution.jobs = jobs;
    if let Some(repeat) = args.value(b"REPEAT") {
        let mut repeat = repeat.to_ascii_lowercase();
        for byte in &mut repeat {
            if *byte == b'_' {
                *byte = b'-';
            }
        }
        invocation.execution.repeat =
            Some(cli::parse_repeat(b"--repeat", &repeat).map_err(|_| {
                let value = args.value(b"REPEAT").cloned().unwrap_or_default();
                dashboard_argument_error(cx, args, format!("Repeat option invalid value: {value}"))
            })?);
    }
    invocation
        .load_test_preset(host, &source, false)
        .map_err(|message| {
            host.write_out(
                Stream::Stderr,
                b"Cannot instantiate test handler ctest_test\n",
            );
            error(message)
        })?;
    invocation.resolve_options(host, None).map_err(error)?;
    // A test `TIMEOUT` property and a positive global `--timeout` have
    // precedence over the dashboard script timeout. `ctest_test()` does not
    // apply the `execution.timeout` of a `PRESET`: only `ctest --preset` does.
    // A zero or negative `--timeout` gives the dashboard script timeout.
    invocation.options.timeout = global_timeout.or(Some(ctest_timeout));
    Ok(invocation)
}

/// The default test timeout of `ctest_test()` and `ctest_memcheck()` when the
/// script does not set `CTEST_TEST_TIMEOUT`: 10 minutes.
const SCRIPT_DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// Returns the per-test timeout of a dashboard script test step.
///
/// CTest reads `CTEST_TEST_TIMEOUT` with `atof`, so a defined value that is
/// not a number gives zero, which means no timeout. In `ctest -S` mode CTest
/// does not read `TimeOut` from `DartConfiguration.tcl`, so an undefined
/// variable gives the default of 10 minutes.
fn script_test_timeout(variable: Option<&[u8]>) -> Duration {
    variable.map_or(SCRIPT_DEFAULT_TIMEOUT, |value| {
        cli::number_prefix(value)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds.max(0.0)).ok())
            .unwrap_or(Duration::ZERO)
    })
}

fn parse_output_limit(cx: &Cx<'_>, name: &[u8]) -> Option<i32> {
    cx.var_or_empty(name).to_string().parse().ok()
}

fn parse_number(value: &[u8]) -> Option<usize> {
    std::str::from_utf8(value).ok()?.trim().parse().ok()
}

fn dashboard_argument_error(cx: &mut Cx<'_>, args: &Arguments<'_>, message: String) -> CmdError {
    if args.flag(b"CAPTURE_CMAKE_ERROR") {
        return error(message);
    }
    cx.host()
        .write_out(Stream::Stderr, format!("{message}\n").as_bytes());
    cx.set_fatal();
    CmdError::Reported
}

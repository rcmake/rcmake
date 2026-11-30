use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rcmake_base::{BString, Limits, list, path_lex::Lexical};
use rcmake_eval::{
    CmdError, CmdFlags, CmdResult, Cx, Flow, Interp, InterpConfig, LogLevel, Registry, RunMode,
};
use rcmake_expr::ExpandedArg;
use rcmake_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, RunOutput, RunRequest,
    Stream, path,
};

use crate::CtestError;
use crate::cli::{Invocation, Script};
use crate::dart::{self, Configuration, Tag};

pub(crate) mod build;
mod configure;
mod preset;
mod reports;
mod start;
mod submit;
mod test;

const SCRIPTABLE: CmdFlags = CmdFlags { scriptable: true };
const DEPTH_KEY: &[u8] = b"RCMAKE_CTEST_SCRIPT_DEPTH";
const MAX_SCRIPT_DEPTH: usize = 32;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone)]
struct Settings {
    ctest: BString,
    verbose: bool,
    extra_verbose: bool,
    debug: bool,
    quiet: bool,
    depth: usize,
    config: Option<BString>,
    timeout: Option<Duration>,
    include: Option<BString>,
    exclude: Option<BString>,
    selection: crate::selection::SelectionOptions,
    interactive_debugging: Option<bool>,
    no_tests_action: Option<rcmake_presets::NoTestsAction>,
    resource_spec_file: Option<BString>,
    include_labels: Vec<BString>,
    exclude_labels: Vec<BString>,
    definitions: BTreeMap<BString, BString>,
    overrides: Vec<BString>,
}

struct Session {
    host: Arc<dyn Host>,
    settings: Settings,
    start: Option<Start>,
    failed: bool,
}

#[derive(Clone)]
struct Start {
    source: PathBuf,
    build: PathBuf,
    tag: Tag,
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

struct Scope(Option<Session>);

impl Drop for Scope {
    fn drop(&mut self) {
        SESSION.replace(self.0.take());
    }
}

pub(crate) fn run_script(
    host: &Arc<dyn Host>,
    invocation: &Invocation,
    script: &Script,
) -> Result<i32, CtestError> {
    let exe = host
        .current_exe()
        .unwrap_or_else(|_| host.initial_cwd().join("ctest"));
    let ctest = exe.with_file_name(if cfg!(windows) { "ctest.exe" } else { "ctest" });
    let settings = Settings {
        ctest: path::from_native(&ctest),
        verbose: invocation.options.verbose,
        extra_verbose: invocation.output.verbosity == Some(rcmake_presets::TestVerbosity::Extra),
        quiet: invocation.options.quiet,
        debug: invocation.output.debug.unwrap_or(false),
        depth: host
            .env_get(DEPTH_KEY)
            .and_then(|n| n.to_string().parse().ok())
            .unwrap_or_default(),
        config: invocation.options.config.clone(),
        timeout: invocation.options.timeout,
        include: invocation.options.include.clone(),
        exclude: invocation.options.exclude.clone(),
        selection: invocation.selection.clone(),
        interactive_debugging: invocation.execution.interactive_debugging,
        no_tests_action: invocation.execution.no_tests_action,
        resource_spec_file: invocation.execution.resource_spec_file.clone(),
        include_labels: invocation.options.include_labels.clone(),
        exclude_labels: invocation.options.exclude_labels.clone(),
        overrides: invocation.overwrite_configuration_file.clone(),
        definitions: invocation
            .definitions
            .iter()
            .filter_map(|definition| {
                let (key, value) = dart::split(definition, b'=')?;
                let key = dart::split(key, b':').map_or(key, |(key, _)| key);
                Some((key.into(), value.into()))
            })
            .collect(),
    };
    execute_script(host, settings, &script.argument, script.new_process, 0)
        .map(|outcome| outcome.code)
}

struct ScriptOutcome {
    code: i32,
    failed: bool,
}

impl ScriptOutcome {
    fn status(code: i32) -> Self {
        Self {
            code,
            failed: false,
        }
    }
}

fn execute_script(
    host: &Arc<dyn Host>,
    settings: Settings,
    argument: &[u8],
    new_process: bool,
    depth: u32,
) -> Result<ScriptOutcome, CtestError> {
    if settings.depth >= MAX_SCRIPT_DEPTH {
        return Err(CtestError::Schedule(
            "Dashboard script nesting limit exceeded.".into(),
        ));
    }
    let (file, arg) = dart::split(argument, b',').unwrap_or((argument, b""));
    let cwd = host.initial_cwd();
    let file = absolute(&cwd, file);
    if new_process {
        let mut argument = path::from_native_cmake(&file);
        if !arg.is_empty() {
            argument.push(b',');
            argument.extend_from_slice(arg);
        }
        let mut args = vec![BString::from("-S"), argument];
        if settings.quiet {
            args.push("-Q".into());
        } else if settings.extra_verbose {
            args.push("-VV".into());
        } else if settings.verbose {
            args.push("-V".into());
        }
        if let Some(config) = settings.config {
            args.extend(["-C".into(), config]);
        }
        if let Some(timeout) = settings.timeout {
            args.extend(["--timeout".into(), timeout.as_secs_f64().to_string().into()]);
        }
        for (key, value) in settings.definitions {
            args.push(format!("-D{key}={value}").into());
        }
        let mut env: BTreeMap<_, _> = host.env_all().into_iter().collect();
        env.insert(DEPTH_KEY.into(), (settings.depth + 1).to_string().into());
        let output = run_process(
            host.as_ref(),
            cwd,
            settings.ctest,
            args,
            env.into_iter().collect(),
            !settings.quiet,
        )
        .map_err(|source| CtestError::Access { path: file, source })?;
        return Ok(ScriptOutcome::status(process_code(&output).unwrap_or(1)));
    }

    if !host
        .metadata(&file, Follow::Yes)
        .is_ok_and(|metadata| metadata.kind == FileKind::File)
    {
        host.write_out(
            Stream::Stderr,
            format!(
                "CMake Error: Cannot find file: {}\n",
                path::from_native_cmake(&file)
            )
            .as_bytes(),
        );
        return Ok(ScriptOutcome::status(1));
    }
    let cmake_command = cmake_executable(host.as_ref());
    let (_, cmake_root) = rcmake_host::discover_cmake_root(host.as_ref(), None);
    let mut interp = Interp::new(
        InterpConfig {
            services: Default::default(),
            host: Arc::clone(host),
            mode: RunMode::Script,
            cmake_root: cmake_root.unwrap_or_default(),
            cmake_command,
            cwd,
            limits: Limits {
                max_recursion: 128,
                ..Limits::default()
            },
            diag: rcmake_diag::DiagOptions::default(),
            defines: Vec::new(),
            script_args: Vec::new(),
        },
        register,
    );
    interp.inherit_recursion_depth(depth);
    if settings.quiet || !settings.verbose {
        interp.set_log_level(Some(LogLevel::Notice));
    }
    let mut cx = interp.cx();
    cx.global()
        .props
        .set(b"_RCMAKE_CMAKE_ROLE".as_slice().into(), "CTEST".into());
    cx.set_var(b"CMAKE_CTEST_COMMAND", settings.ctest.clone());
    cx.set_var(
        b"CTEST_SCRIPT_DIRECTORY",
        path::from_native_cmake(file.parent().unwrap_or(&file)),
    );
    cx.set_var(
        b"CTEST_SCRIPT_NAME",
        file.file_name()
            .map_or_else(BString::default, |name| path::from_native(Path::new(name))),
    );
    if !arg.is_empty() {
        cx.set_var(b"CTEST_SCRIPT_ARG", arg.into());
    }
    if let Some(config) = &settings.config {
        cx.set_var(b"CTEST_CONFIGURATION_TYPE", config.clone());
    }
    for (key, value) in &settings.definitions {
        cx.set_var(key, value.clone());
    }
    cx.set_var(b"CTEST_ELAPSED_TIME", "0".into());
    let _scope = Scope(SESSION.replace(Some(Session {
        host: Arc::clone(host),
        settings,
        start: None,
        failed: false,
    })));
    let code = interp.run_script(&file).exit_code;
    let nested_failure =
        SESSION.with_borrow(|session| session.as_ref().is_some_and(|session| session.failed));
    let diagnostic_failure = interp.diag_engine().error_occurred();
    if let Some(code) = interp.requested_exit_code() {
        // Match the exit status from a CTest script that runs in a child process.
        #[cfg(unix)]
        let code = code & 0xff;
        return Ok(ScriptOutcome {
            code,
            failed: nested_failure || diagnostic_failure,
        });
    }
    let failed = (code == 0 && nested_failure)
        || (code == 1 && (diagnostic_failure || interp.fatal_occurred()));
    Ok(ScriptOutcome {
        code: if failed { 255 } else { code },
        failed,
    })
}

pub(crate) fn cmake_executable(host: &dyn Host) -> PathBuf {
    let exe = host
        .current_exe()
        .unwrap_or_else(|_| host.initial_cwd().join("cmake"));
    let executable = host.canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    let cmake_name = if cfg!(windows) { "cmake.exe" } else { "cmake" };
    [
        exe.with_file_name(cmake_name),
        executable.with_file_name(cmake_name),
    ]
    .into_iter()
    .find(|candidate| host.metadata(candidate, Follow::Yes).is_ok())
    .unwrap_or(executable)
}

/// Return the environment for a CMake child that ctest selects itself.
///
/// The `rcmake` program name selects the native persona. That persona can
/// write native find traces and print native hints. A child that ctest selects
/// on its own must behave like CMake, so the child gets `RCMAKE_ORACLE_MODE=1`.
/// A command that the project names explicitly does not use this function.
pub(crate) fn builtin_cmake_env(host: &dyn Host, program: &[u8]) -> Vec<(BString, BString)> {
    let mut env = host.env_all();
    if selects_native_persona(&path::to_native(program)) {
        env.retain(|(key, _)| !key.eq_ignore_ascii_case(b"RCMAKE_ORACLE_MODE"));
        env.push(("RCMAKE_ORACLE_MODE".into(), "1".into()));
    }
    env
}

/// Return whether `program` has the program name of the native persona.
fn selects_native_persona(program: &Path) -> bool {
    program.file_stem().is_some_and(|stem| {
        if cfg!(windows) {
            stem.eq_ignore_ascii_case("rcmake")
        } else {
            stem == "rcmake"
        }
    })
}

fn register(registry: &mut Registry) {
    rcmake_commands::register_all(registry);
    for (name, command) in [
        ("ctest_start", start::ctest_start as rcmake_eval::BuiltinFn),
        ("ctest_configure", configure::ctest_configure),
        ("ctest_build", build::ctest_build),
        ("ctest_submit", submit::ctest_submit),
        ("ctest_coverage", reports::ctest_coverage),
        ("ctest_update", reports::ctest_update),
        ("ctest_upload", reports::ctest_upload),
        ("ctest_read_custom_files", ctest_read_custom_files),
        ("ctest_test", test::ctest_test),
        ("ctest_memcheck", test::ctest_memcheck),
        ("ctest_empty_binary_directory", ctest_empty_binary_directory),
        ("ctest_run_script", ctest_run_script),
    ] {
        registry.add(name, command, SCRIPTABLE);
    }
}

fn absolute(cwd: &Path, raw: &[u8]) -> PathBuf {
    let native = path::to_native(raw);
    let joined = if native.has_root() {
        native
    } else {
        cwd.join(native)
    };
    let file = path::from_native_cmake(&joined);
    path::to_native(&Lexical::new(&file).normalize())
}

#[cfg(test)]
mod path_tests {
    use std::path::Path;

    use rcmake_host::path;

    use super::absolute;

    #[test]
    fn rooted_preset_path_is_not_prefixed_by_cwd() {
        let resolved = absolute(Path::new("/work/src"), b"/nonexistent/path/presets.json");
        assert_eq!(
            path::from_native_cmake(&resolved),
            "/nonexistent/path/presets.json"
        );
    }
}

fn error(message: impl Into<BString>) -> CmdError {
    CmdError::Status(message.into())
}

fn prior_start() -> Option<Start> {
    SESSION.with_borrow(|session| session.as_ref()?.start.clone())
}

fn configuration(
    cx: &Cx<'_>,
    build: &Path,
    source: Option<&Path>,
) -> Result<Configuration, CmdError> {
    let host = cx.host();
    let selected = [Some(build), source]
        .into_iter()
        .flatten()
        .find(|dir| {
            ["CTestConfiguration.ini", "DartConfiguration.tcl"]
                .iter()
                .any(|name| host.metadata(&dir.join(name), Follow::Yes).is_ok())
        })
        .unwrap_or(build);
    let mut config =
        Configuration::load(host, selected, &[]).map_err(|err| error(err.to_string()))?;
    for (key, value) in [
        (b"CTEST_SITE".as_slice(), &mut config.site),
        (b"CTEST_BUILD_NAME", &mut config.build_name),
        (b"CTEST_NIGHTLY_START_TIME", &mut config.nightly_start),
        (b"CTEST_CHANGE_ID", &mut config.change_id),
        (
            b"CTEST_LABELS_FOR_SUBPROJECTS",
            &mut config.labels_for_subprojects,
        ),
        (b"CTEST_TEST_COVERAGE_TOOL", &mut config.coverage_tool),
    ] {
        if cx.var_defined(key) {
            *value = cx.var_or_empty(key);
        }
    }
    SESSION.with_borrow(|session| {
        if let Some(session) = session {
            for entry in &session.settings.overrides {
                if let Some((key, value)) = dart::split(entry, b'=') {
                    config.set(key, value);
                }
            }
        }
    });
    Ok(config)
}

fn directory(
    cx: &Cx<'_>,
    arg: Option<&BString>,
    var: &[u8],
    prior: Option<&Path>,
) -> Result<PathBuf, CmdError> {
    let value = arg.cloned().unwrap_or_else(|| cx.var_or_empty(var));
    if !value.is_empty() {
        return Ok(absolute(&cx.host().initial_cwd(), &value));
    }
    prior
        .map(Path::to_path_buf)
        .ok_or_else(|| error(format!("requires {}", String::from_utf8_lossy(var))))
}

fn verbose() -> bool {
    SESSION.with_borrow(|session| {
        session
            .as_ref()
            .is_some_and(|session| session.settings.verbose && !session.settings.quiet)
    })
}

fn extra_verbose() -> bool {
    SESSION.with_borrow(|session| {
        session
            .as_ref()
            .is_some_and(|session| session.settings.extra_verbose && !session.settings.quiet)
    })
}

fn debug() -> bool {
    SESSION.with_borrow(|session| {
        session
            .as_ref()
            .is_some_and(|session| session.settings.debug && !session.settings.quiet)
    })
}

struct Arguments<'a>(BTreeMap<&'a [u8], Vec<&'a BString>>);

impl<'a> Arguments<'a> {
    fn parse(args: &'a [ExpandedArg], keys: &[&[u8]], flags: &[&[u8]]) -> Result<Self, CmdError> {
        let common = [b"BUILD".as_slice(), b"RETURN_VALUE", b"CAPTURE_CMAKE_ERROR"];
        let takes_value = |key: &[u8]| common.contains(&key) || keys.contains(&key);
        let is_flag = |key: &[u8]| key == b"QUIET" || flags.contains(&key);
        let mut args = args.iter().map(|arg| &arg.value).peekable();
        let mut parsed = BTreeMap::new();
        while let Some(key) = args.next() {
            let key = key.as_slice();
            let mut values = Vec::new();
            if takes_value(key) {
                let multiple = matches!(
                    key,
                    b"INCLUDE_LABEL"
                        | b"EXCLUDE_LABEL"
                        | b"PARTS"
                        | b"FILES"
                        | b"HTTPHEADER"
                        | b"LABELS"
                );
                while let Some(value) = args.next_if(|value| !takes_value(value) && !is_flag(value))
                {
                    values.push(value);
                    if !multiple {
                        break;
                    }
                }
                if values.is_empty()
                    && matches!(key, b"INCLUDE_LABEL" | b"EXCLUDE_LABEL" | b"CDASH_UPLOAD")
                {
                    return Err(error(format!(
                        "Error after keyword \"{}\":\n  missing required value",
                        BString::from(key)
                    )));
                }
                if values.is_empty()
                    && !matches!(key, b"PARALLEL_LEVEL" | b"PARTS" | b"FILES" | b"LABELS")
                {
                    return Err(error(format!(
                        "requires a value for {}",
                        String::from_utf8_lossy(key)
                    )));
                }
            } else if !is_flag(key) {
                return Err(error(format!(
                    "called with unknown argument \"{}\".",
                    String::from_utf8_lossy(key)
                )));
            }
            if key == b"HTTPHEADER" {
                parsed.entry(key).or_insert_with(Vec::new).extend(values);
            } else if parsed.insert(key, values).is_some() {
                return Err(error(format!(
                    "called with more than one value for {}",
                    String::from_utf8_lossy(key)
                )));
            }
        }
        Ok(Self(parsed))
    }

    fn value(&self, key: &[u8]) -> Option<&'a BString> {
        self.0.get(key)?.first().copied()
    }

    fn labels(&self, key: &[u8]) -> Vec<BString> {
        self.0
            .get(key)
            .into_iter()
            .flatten()
            .copied()
            .filter(|value| !value.is_empty())
            .cloned()
            .collect()
    }

    fn flag(&self, key: &[u8]) -> bool {
        self.0.contains_key(key)
    }

    fn set(&self, cx: &mut Cx<'_>, key: &[u8], value: impl Into<BString>) {
        if let Some(var) = self.value(key).filter(|name| !name.is_empty()) {
            cx.set_var(var, value.into());
        }
    }
}

struct HandlerResult {
    code: i32,
    capture_error: bool,
}

fn with_capture(
    cx: &mut Cx<'_>,
    args: &[ExpandedArg],
    keys: &[&[u8]],
    flags: &[&[u8]],
    run: impl FnOnce(&mut Cx<'_>, &Arguments<'_>) -> Result<HandlerResult, CmdError>,
) -> CmdResult {
    let result = Arguments::parse(args, keys, flags).and_then(|args| {
        let result = run(cx, &args)?;
        args.set(cx, b"RETURN_VALUE", result.code.to_string());
        args.set(
            cx,
            b"CAPTURE_CMAKE_ERROR",
            if result.capture_error { "-1" } else { "0" },
        );
        if result.capture_error && !args.flag(b"CAPTURE_CMAKE_ERROR") {
            SESSION.with_borrow_mut(|session| {
                if let Some(session) = session {
                    session.failed = true;
                }
            });
        }
        Ok(Flow::Normal)
    });
    if let Err(CmdError::Status(message)) = &result {
        if let Some([_, var]) = args.windows(2).find(|pair| {
            pair.first()
                .is_some_and(|arg| arg.value == "CAPTURE_CMAKE_ERROR")
        }) {
            let mut diagnostic = BString::default();
            if message.starts_with(b"called with unknown argument ")
                && let Some(name) = cx.backtrace().top().and_then(|frame| frame.name.clone())
            {
                diagnostic.extend_from_slice(&name);
                diagnostic.push(b' ');
            }
            diagnostic.extend_from_slice(message);
            diagnostic.push(b'\n');
            cx.host().write_out(Stream::Stderr, &diagnostic);
            cx.set_var(&var.value, "-1".into());
            return Ok(Flow::Normal);
        }
        if message.starts_with(b"Error after keyword ") {
            cx.issue(
                rcmake_diag::MessageKind::Error,
                rcmake_diag::Effect::Fatal,
                None,
                message.clone(),
            );
            return Err(CmdError::Reported);
        }
    }
    result
}

pub(crate) fn split_dashboard_command(
    host: &Arc<dyn Host>,
    command: &[u8],
) -> Result<Vec<BString>, String> {
    let mut interp = Interp::new(
        InterpConfig {
            services: Default::default(),
            host: Arc::clone(host),
            mode: RunMode::Script,
            cmake_root: PathBuf::new(),
            cmake_command: cmake_executable(host.as_ref()),
            cwd: host.initial_cwd(),
            limits: Limits::default(),
            diag: rcmake_diag::DiagOptions::default(),
            defines: Vec::new(),
            script_args: Vec::new(),
        },
        rcmake_commands::register_all,
    );
    split_command(&mut interp.cx(), command).map_err(|failure| match failure {
        CmdError::Status(message) => message.to_string(),
        CmdError::Reported => "Cannot parse the command line.".into(),
    })
}

pub(crate) fn split_command(cx: &mut Cx<'_>, command: &[u8]) -> Result<Vec<BString>, CmdError> {
    const VAR: &[u8] = b"_RCMAKE_CTEST_COMMAND_LINE";
    let previous = cx.var_normal_only(VAR);
    cx.set_var(VAR, command.into());
    let result = cx.eval_code(b"separate_arguments(_RCMAKE_CTEST_COMMAND_LINE NATIVE_COMMAND \"${_RCMAKE_CTEST_COMMAND_LINE}\")");
    let value = cx.var_or_empty(VAR);
    if let Some(previous) = previous {
        cx.set_var(VAR, previous);
    } else {
        cx.unset_var(VAR);
    }
    result?;
    Ok(list::split(&value, list::Empty::Keep))
}

fn handler_process(
    cx: &Cx<'_>,
    args: &Arguments<'_>,
    cwd: PathBuf,
    build: &Path,
    command: Vec<BString>,
) -> Result<RunOutput, CmdError> {
    handler_process_with(cx, args, cwd, build, command, false)
}

/// Run a handler command. `builtin` marks a CMake child that ctest selects.
fn handler_process_with(
    cx: &Cx<'_>,
    args: &Arguments<'_>,
    cwd: PathBuf,
    build: &Path,
    command: Vec<BString>,
    builtin: bool,
) -> Result<RunOutput, CmdError> {
    let mut command = command.into_iter();
    let program = command
        .next()
        .filter(|program| !program.is_empty())
        .ok_or_else(|| error("has an empty command"))?;
    let host = cx.host();
    let configure = cx
        .backtrace()
        .top()
        .and_then(|frame| frame.name.as_ref())
        .is_some_and(|name| name.eq_ignore_ascii_case(b"ctest_configure"));
    let mut spec = CommandSpec {
        program,
        args: command.collect(),
    };
    if configure
        && cx.var_is_on(b"CTEST_USE_LAUNCHERS")
        && cx.var_or_empty(b"CTEST_CONFIGURE_COMMAND").is_empty()
    {
        spec.args.push("-DCTEST_USE_LAUNCHERS:BOOL=TRUE".into());
    }
    let report_command = configure.then(|| spec.clone());
    let mut env: BTreeMap<_, _> = if builtin {
        builtin_cmake_env(host, &spec.program)
    } else {
        host.env_all()
    }
    .into_iter()
    .collect();
    if !configure && cx.var_is_on(b"CTEST_USE_LAUNCHERS") {
        env.insert(
            "CTEST_LAUNCH_LOGS".into(),
            path::from_native(&build.join("Testing/Temporary/Launch")),
        );
    }
    let output = run_process(
        host,
        cwd,
        spec.program,
        spec.args,
        env.into_iter().collect(),
        extra_verbose() && !args.flag(b"QUIET"),
    )
    .map_err(|err| error(err.to_string()))?;
    if let Some(spec) = report_command {
        if let Ok(tag) = Tag::read(host, build) {
            let file = build
                .join("Testing")
                .join(tag.stamp())
                .join("Configure.xml");
            let source = prior_start().map(|start| start.source);
            let config = configuration(cx, build, source.as_deref())?;
            crate::dashboard::write_configure_report(
                host,
                &file,
                &spec,
                &output,
                process_code(&output).unwrap_or(-1),
                &config.labels_for_subprojects,
            )
            .map_err(error)?;
        }
        if verbose() {
            report_size(host, &output);
        }
    }
    Ok(output)
}

fn report_size(host: &dyn Host, output: &RunOutput) {
    let size = (output.stdout.len() + output.stderr.len()) / 1024;
    host.write_out(
        Stream::Stdout,
        format!("   Each . represents 1024 bytes of output\n    . Size of output: {size}K\n")
            .as_bytes(),
    );
}

pub(crate) fn run_process(
    host: &dyn Host,
    cwd: PathBuf,
    program: BString,
    args: Vec<BString>,
    env: Vec<(BString, BString)>,
    tee: bool,
) -> rcmake_host::HostResult<RunOutput> {
    host.run(
        &RunRequest {
            pipeline: vec![CommandSpec { program, args }],
            cwd,
            env,
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(PROCESS_TIMEOUT),
            tee,
            default_error_mode: false,
        },
        &mut |stream, bytes| host.write_out(stream, bytes),
    )
}

fn process_code(output: &RunOutput) -> Option<i32> {
    match output.results.last()? {
        ProcessResult::Exited(code) => Some(*code),
        _ => None,
    }
}

fn ctest_empty_binary_directory(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [dir] = args else {
        return Err(error("requires exactly one directory"));
    };
    if dir.value.is_empty() {
        return Err(error("requires a binary directory"));
    }
    let host = cx.host();
    let dir = absolute(&host.initial_cwd(), &dir.value);
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(error("requires a non-root directory"));
    };
    let dir = match host.canonicalize(parent) {
        Ok(parent) => parent.join(name),
        Err(err) if err.kind == ErrorKind::NotFound => return Ok(Flow::Normal),
        Err(err) => return Err(error(err.to_string())),
    };
    let kind = match host.metadata(&dir, Follow::No) {
        Ok(metadata) => metadata.kind,
        Err(err) if err.kind == ErrorKind::NotFound => return Ok(Flow::Normal),
        Err(err) => return Err(error(err.to_string())),
    };
    if kind != FileKind::Dir {
        return Err(error("requires a directory as the final path component"));
    }
    if !host
        .metadata(&dir.join("CMakeCache.txt"), Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
    {
        cx.issue_and_continue(
            rcmake_diag::MessageKind::Error,
            rcmake_diag::Effect::SetError,
            None,
            format!(
                "Did not remove the binary directory:\n {}\nbecause:\n path does not contain an existing CMakeCache.txt file",
                path::from_native_cmake(&dir)
            )
            .into(),
        );
        return Ok(Flow::Normal);
    }
    host.remove_dir_all(&dir)
        .map_err(|err| error(err.to_string()))?;
    Ok(Flow::Normal)
}

fn ctest_read_custom_files(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if args.is_empty() {
        return Err(error("called with incorrect number of arguments"));
    }
    let cwd = cx.host().initial_cwd();
    for arg in args {
        let directory = absolute(&cwd, &arg.value);
        let file = ["CTestCustom.cmake", "CTestCustom.ctest"]
            .into_iter()
            .map(|name| directory.join(name))
            .find(|path| {
                cx.host()
                    .metadata(path, Follow::Yes)
                    .is_ok_and(|meta| meta.kind == FileKind::File)
            });
        if let Some(file) = file
            && (cx.include_file(&file, Default::default()).is_err() || cx.fatal_occurred())
        {
            cx.host().write_out(
                Stream::Stderr,
                format!(
                    "Problem reading custom configuration: {}\n",
                    path::from_native_cmake(&file)
                )
                .as_bytes(),
            );
            return Err(CmdError::Reported);
        }
    }
    Ok(Flow::Normal)
}

fn ctest_run_script(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let mut scripts = Vec::new();
    let mut new_process = false;
    let mut return_value = None;
    let mut args = args.iter().map(|arg| &arg.value);
    while let Some(arg) = args.next() {
        match arg.as_slice() {
            b"NEW_PROCESS" => new_process = true,
            b"RETURN_VALUE" => {
                return_value = Some(
                    args.next()
                        .ok_or_else(|| error("requires a variable for RETURN_VALUE"))?,
                )
            }
            _ => scripts.push(arg),
        }
    }
    if scripts.is_empty() {
        return Err(error("requires at least one script"));
    }
    let (host, mut settings) = SESSION
        .with_borrow(|session| {
            session
                .as_ref()
                .map(|session| (Arc::clone(&session.host), session.settings.clone()))
        })
        .ok_or_else(|| error("requires a dashboard script session"))?;
    let mut code = 0;
    settings.depth += usize::from(!new_process);
    for script in scripts {
        let outcome = execute_script(
            &host,
            settings.clone(),
            script,
            new_process,
            cx.recursion_depth(),
        )
        .map_err(|err| error(err.to_string()))?;
        code = outcome.code;
        if outcome.failed {
            SESSION.with_borrow_mut(|session| {
                if let Some(session) = session {
                    session.failed = true;
                }
            });
        }
    }
    if let Some(var) = return_value {
        cx.set_var(var, code.to_string().into());
    }
    Ok(Flow::Normal)
}

#[cfg(test)]
mod tests;

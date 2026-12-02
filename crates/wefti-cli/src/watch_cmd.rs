// SPDX-License-Identifier: MIT OR Apache-2.0

//! `wefti watch` native subcommand.
//!
//! The command configures a project, then polls the CMake input files. When one
//! changes, it waits for the files to settle and runs the same steps again.
//! It uses only [`Host::sleep`] and [`Host::metadata_fresh`], so it adds no dependency.
//!
//! # Watched files
//!
//! If `CMakeFiles/wefti/why.v1.json` exists in the build directory, its
//! `listfiles` array names the files to watch. Each item is a path string, or an
//! object with a `path` member. A relative path starts at the source directory.
//! Without that file, the command walks the source directory instead.
//!
//! The command never watches `CMakeCache.txt`, the build directory, or the
//! `CMAKE_ROOT` directory. A change to a generated file therefore cannot start a loop.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, ReadRange, RunRequest,
    Stream, path,
};
use wefti_json::{ParseBudget, ReadOptions, Value};
use wefti_presets::{EnvSnapshot, PresetKind};

use crate::resolve_cli_path;
use crate::unused_cmd::option_value;

const HELP: &str = "\
Usage: wefti watch [-S <source-dir>] [-B <build-dir>] [--preset <name>]
                   [--build] [--test] [--interval <ms>] [--once] [--help]

Configure the project, then run the steps again each time a CMake input file changes.

  -S <source-dir>  Project source directory. Default is the current directory.
  -B <build-dir>   Build directory. Default is the binaryDir of the preset,
                   or build inside the source directory.
  --preset <name>  Configure with this configure preset.
  --build          Build after each successful configure.
  --test           Run ctest after each successful build or configure.
  --interval <ms>  Time between checks. Default is 300.
  --once           Run the steps one time and exit.
  -h, --help       Show this help.

Watched files include CMakeLists.txt, *.cmake, and preset files in the source directory.
Wefti never watches CMakeCache.txt or the build directory.
If a configure fails, Wefti keeps watching and runs again when you save a fix.
Press Ctrl-C to stop.

Exit status
  0  The steps passed, or you stopped a running watch.
  1  A step failed in --once mode, or the project could not be read.
  2  The arguments are not valid.
";

/// Build-tree file with the files that the last configure read.
const TRACE_PATH: &str = "CMakeFiles/wefti/why.v1.json";
/// Largest trace file that the command reads.
const TRACE_LIMIT: u64 = 16 << 20;
/// Most files that the command watches.
const MAX_FILES: usize = 4096;
/// Deepest directory that the walk enters.
const MAX_DEPTH: usize = 64;
/// Most entries that the walk reads from one directory.
const MAX_DIR_ENTRIES: usize = 65_536;
/// Time that the files must stay unchanged before a run starts.
const SETTLE: Duration = Duration::from_millis(200);
/// Most settle checks before a run starts anyway.
const MAX_SETTLE_ROUNDS: u32 = 25;
/// Default time between checks, in milliseconds.
const DEFAULT_INTERVAL_MS: u64 = 300;
/// Largest accepted interval, in milliseconds.
const MAX_INTERVAL_MS: u64 = 3_600_000;
/// Directory names that the walk never enters.
const SKIPPED_DIRS: [&[u8]; 3] = [b".git", b"target", b"node_modules"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    source: Option<BString>,
    build: Option<BString>,
    preset: Option<BString>,
    build_step: bool,
    test_step: bool,
    interval_ms: u64,
    once: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

fn parse(args: &[BString]) -> Result<Invocation, String> {
    let mut options = Options {
        source: None,
        build: None,
        preset: None,
        build_step: false,
        test_step: false,
        interval_ms: DEFAULT_INTERVAL_MS,
        once: false,
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let arg = arg.as_slice();
        match arg {
            b"-h" | b"--help" => return Ok(Invocation::Help),
            b"--build" => options.build_step = true,
            b"--test" => options.test_step = true,
            b"--once" => options.once = true,
            _ => {
                if let Some(value) = option_value(arg, &[b"-S"], &mut rest) {
                    options.source = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"-B"], &mut rest) {
                    options.build = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--preset"], &mut rest) {
                    options.preset = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--interval"], &mut rest) {
                    options.interval_ms = String::from_utf8_lossy(value?.as_slice())
                        .parse::<u64>()
                        .ok()
                        .filter(|ms| (1..=MAX_INTERVAL_MS).contains(ms))
                        .ok_or_else(|| {
                            format!("--interval needs a number from 1 to {MAX_INTERVAL_MS}.")
                        })?;
                } else {
                    return Err(format!(
                        "Unknown argument {}.",
                        String::from_utf8_lossy(arg)
                    ));
                }
            }
        }
    }
    Ok(Invocation::Run(options))
}

fn out(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stdout, text.as_bytes());
}

fn err(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stderr, text.as_bytes());
}

fn show(path: &Path) -> String {
    String::from_utf8_lossy(path::from_native_cmake(path).as_slice()).into_owned()
}

/// Everything that the loop needs to know about one project.
#[derive(Clone)]
struct Plan {
    exe: PathBuf,
    source: PathBuf,
    build: PathBuf,
    /// The user passed `-B`.
    build_given: bool,
    preset: Option<BString>,
    build_step: bool,
    test_step: bool,
    interval: Duration,
    once: bool,
    cmake_root: Option<PathBuf>,
}

/// Run `wefti watch`.
pub(crate) fn run(argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let host = host.as_ref();
    let options = match parse(args) {
        Ok(Invocation::Help) => {
            out(host, HELP);
            return 0;
        }
        Ok(Invocation::Run(options)) => options,
        Err(message) => {
            err(
                host,
                &format!("wefti watch: {message}\nRun wefti watch --help for usage.\n"),
            );
            return 2;
        }
    };
    let plan = match make_plan(argv0, &options, host) {
        Ok(plan) => plan,
        Err((code, message)) => {
            err(host, &format!("wefti watch: {message}\n"));
            return code;
        }
    };
    watch(host, &plan, Limits::default())
}

fn make_plan(
    argv0: Option<&BString>,
    options: &Options,
    host: &dyn Host,
) -> Result<Plan, (i32, String)> {
    let source = options.source.as_ref().map_or_else(
        || host.initial_cwd(),
        |dir| resolve_cli_path(host, dir.as_slice()),
    );
    if host
        .metadata(&source, Follow::Yes)
        .map_or(true, |meta| meta.kind != FileKind::Dir)
    {
        return Err((
            2,
            format!("The source directory {} does not exist.", show(&source)),
        ));
    }
    let exe = host.current_exe().map_err(|_| {
        (
            1,
            "Cannot find the path of the running wefti binary.".to_owned(),
        )
    })?;
    let build = match (&options.build, &options.preset) {
        (Some(dir), _) => resolve_cli_path(host, dir.as_slice()),
        (None, Some(name)) => {
            preset_build_dir(host, &source, name.as_slice()).map_err(|m| (1, m))?
        }
        (None, None) => source.join("build"),
    };
    let (_, cmake_root) = wefti_host::discover_cmake_root(host, argv0);
    Ok(Plan {
        exe,
        source,
        build,
        build_given: options.build.is_some(),
        preset: options.preset.clone(),
        build_step: options.build_step,
        test_step: options.test_step,
        interval: Duration::from_millis(options.interval_ms),
        once: options.once,
        cmake_root,
    })
}

/// Return the `binaryDir` of a configure preset.
fn preset_build_dir(host: &dyn Host, source: &Path, name: &[u8]) -> Result<PathBuf, String> {
    let presets = wefti_presets::load(source, host).map_err(|error| error.message)?;
    let inspection = presets
        .inspect(PresetKind::Configure, name, &EnvSnapshot::from_host(host))
        .map_err(|error| error.message)?
        .ok_or_else(|| {
            format!(
                "There is no configure preset named {}.",
                String::from_utf8_lossy(name)
            )
        })?;
    let dir = inspection
        .preset
        .binary_dir
        .ok_or_else(|| "The preset has no binaryDir. Pass -B <build-dir>.".to_owned())?;
    Ok(source.join(path::to_native(dir.as_slice())))
}

/// State of one watched file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    secs: i64,
    nanos: u32,
}

/// Stamp of each watched path. `None` marks a path that does not exist now.
type Snapshot = BTreeMap<PathBuf, Option<Stamp>>;

fn stamp(host: &dyn Host, file: &Path) -> Option<Stamp> {
    host.metadata_fresh(file, Follow::Yes)
        .ok()
        .filter(|meta| meta.kind == FileKind::File)
        .map(|meta| Stamp {
            len: meta.len,
            secs: meta.mtime.secs,
            nanos: meta.mtime.nanos,
        })
}

fn stamp_all<'a>(host: &dyn Host, files: impl IntoIterator<Item = &'a PathBuf>) -> Snapshot {
    files
        .into_iter()
        .map(|file| (file.clone(), stamp(host, file)))
        .collect()
}

/// Return the paths whose stamp differs between `old` and `new`.
fn changed_paths(old: &Snapshot, new: &Snapshot) -> BTreeSet<PathBuf> {
    old.keys()
        .chain(new.keys())
        .filter(|file| old.get(*file).copied().flatten() != new.get(*file).copied().flatten())
        .cloned()
        .collect()
}

fn is_under(file: &Path, dir: &Path) -> bool {
    file.starts_with(dir)
}

/// Return `true` for a file that the command can watch.
fn is_watchable(plan: &Plan, file: &Path) -> bool {
    let name = file
        .file_name()
        .map(|name| path::from_native(Path::new(name)))
        .unwrap_or_default();
    let name = name.as_slice();
    !is_under(file, &plan.build)
        && !plan
            .cmake_root
            .as_deref()
            .is_some_and(|root| is_under(file, root))
        && name != b"CMakeCache.txt"
        && !name.starts_with(b"._")
}

fn is_input_name(name: &[u8]) -> bool {
    name == b"CMakeLists.txt" || name.ends_with(b".cmake")
}

/// Files that a discovery found.
struct Discovery {
    files: BTreeSet<PathBuf>,
    truncated: bool,
}

/// Read the list files of the last configure. `None` means there is no usable trace.
fn read_trace(host: &dyn Host, plan: &Plan) -> Option<Vec<PathBuf>> {
    let bytes = host
        .read(
            &plan.build.join(TRACE_PATH),
            ReadRange::All { limit: TRACE_LIMIT },
        )
        .ok()?;
    let budget = ParseBudget::artifact(usize::try_from(TRACE_LIMIT).ok()?);
    let value = wefti_json::parse_bounded(&bytes, &ReadOptions::default(), &budget).ok()?;
    let list = value
        .get("listfiles")
        .or_else(|| value.get("listFiles"))?
        .as_array()?;
    let files: Vec<PathBuf> = list
        .iter()
        .filter_map(|item| match item {
            Value::String(text) => Some(text.as_slice()),
            other => other
                .get("path")
                .or_else(|| other.get("file"))
                .and_then(Value::as_bytes),
        })
        .filter(|text| !text.is_empty())
        .map(|text| plan.source.join(path::to_native(text)))
        .collect();
    (!files.is_empty()).then_some(files)
}

/// Find the files to watch now.
fn discover(host: &dyn Host, plan: &Plan) -> Discovery {
    let excluded: Vec<_> = std::iter::once(plan.build.as_path())
        .chain(plan.cmake_root.as_deref())
        .filter_map(|dir| host.canonicalize_fresh(dir).ok())
        .collect();
    let mut files = wefti_presets::watched_files(&plan.source, host, |file| {
        is_watchable(plan, file) && !excluded.iter().any(|dir| is_under(file, dir))
    });
    let mut truncated = false;
    match read_trace(host, plan) {
        Some(listed) => {
            for file in listed {
                if is_watchable(plan, &file) {
                    if files.len() >= MAX_FILES {
                        truncated = true;
                        break;
                    }
                    files.insert(file);
                }
            }
        }
        None => truncated = walk(host, plan, &mut files),
    }
    Discovery { files, truncated }
}

/// Walk the source directory. Returns `true` when the file limit stopped the walk.
fn walk(host: &dyn Host, plan: &Plan, files: &mut BTreeSet<PathBuf>) -> bool {
    let mut pending = vec![(plan.source.clone(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        let Ok((mut entries, _)) = host.read_dir_bounded(&dir, MAX_DIR_ENTRIES) else {
            continue;
        };
        if dir != plan.source
            && entries
                .iter()
                .any(|entry| entry.name.as_slice() == b"CMakeCache.txt")
        {
            continue;
        }
        wefti_base::sort::sort_by_dyn(&mut entries, &mut |a, b| a.name.cmp(&b.name));
        let mut subdirs = Vec::new();
        for entry in entries {
            let name = entry.name.as_slice();
            if name.starts_with(b"._") {
                continue;
            }
            let file = dir.join(path::to_native(name));
            match entry.kind {
                FileKind::Dir => {
                    if depth < MAX_DEPTH
                        && !SKIPPED_DIRS.contains(&name)
                        && file != plan.build
                        && is_watchable(plan, &file)
                    {
                        subdirs.push((file, depth + 1));
                    }
                }
                FileKind::File | FileKind::Symlink => {
                    if is_input_name(name) && is_watchable(plan, &file) {
                        if files.len() >= MAX_FILES {
                            return true;
                        }
                        if entry.kind == FileKind::File || stamp(host, &file).is_some() {
                            files.insert(file);
                        }
                    }
                }
                FileKind::Other => {}
            }
        }
        pending.extend(subdirs.into_iter().rev());
    }
    false
}

/// Take stamps for the files of `baseline` and the files that exist now.
/// Return the new stamps and the paths that changed.
fn poll(host: &dyn Host, plan: &Plan, baseline: &Snapshot) -> (Snapshot, BTreeSet<PathBuf>) {
    let found = discover(host, plan).files;
    let keys: BTreeSet<&PathBuf> = baseline.keys().chain(found.iter()).collect();
    let current = stamp_all(host, keys);
    let changed = changed_paths(baseline, &current);
    (current, changed)
}

/// Return the baseline after a run.
///
/// The stamps taken before the run stay in force, so an edit during the run starts
/// another run. After a failed configure, the watch set keeps the files it had and adds new
/// files. After a good configure, the watch set is exactly what discovery finds.
fn next_baseline(host: &dyn Host, plan: &Plan, before: &Snapshot, configured: bool) -> Snapshot {
    let found = discover(host, plan).files;
    let mut keys: BTreeSet<PathBuf> = found;
    if !configured {
        keys.extend(before.keys().cloned());
    }
    keys.into_iter()
        .map(|file| {
            let value = before
                .get(&file)
                .copied()
                .unwrap_or_else(|| stamp(host, &file));
            (file, value)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Configure,
    Build,
    Test,
}

impl Step {
    const fn success(self) -> &'static str {
        match self {
            Self::Configure => "configured",
            Self::Build => "built",
            Self::Test => "tested",
        }
    }

    const fn failure(self) -> &'static str {
        match self {
            Self::Configure => "configure failed",
            Self::Build => "build failed",
            Self::Test => "tests failed",
        }
    }
}

fn step_args(plan: &Plan, step: Step) -> Vec<BString> {
    let text = |value: &Path| path::from_native(value);
    match step {
        Step::Configure => match &plan.preset {
            Some(name) => {
                let mut args = vec![BString::from("--preset"), name.clone()];
                if plan.build_given {
                    args.extend([BString::from("-B"), text(&plan.build)]);
                }
                args
            }
            None => vec![
                BString::from("-S"),
                text(&plan.source),
                BString::from("-B"),
                text(&plan.build),
            ],
        },
        Step::Build => vec![BString::from("--build"), text(&plan.build)],
        Step::Test => vec![
            BString::from("ctest"),
            BString::from("--test-dir"),
            text(&plan.build),
            BString::from("--output-on-failure"),
        ],
    }
}

/// Run one step and return its exit code.
fn run_step(host: &dyn Host, plan: &Plan, step: Step) -> i32 {
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: path::from_native(&plan.exe),
            args: step_args(plan, step),
        }],
        cwd: plan.source.clone(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Inherit,
        stderr: Output::Inherit,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    match host.run(&request, &mut |_, _| {}) {
        Ok(output) => match output.results.first() {
            Some(ProcessResult::Exited(code)) => *code,
            Some(ProcessResult::SpawnFailed(_)) => {
                err(host, "wefti watch: Cannot start the wefti binary.\n");
                1
            }
            _ => 1,
        },
        Err(_) => {
            err(host, "wefti watch: Cannot run the wefti binary.\n");
            1
        }
    }
}

fn elapsed_ms(host: &dyn Host, since: Duration) -> u128 {
    host.monotonic().saturating_sub(since).as_millis()
}

fn clock(host: &dyn Host) -> String {
    let now = host.now();
    i32::try_from(now.nanos)
        .ok()
        .and_then(|nanos| jiff::Timestamp::new(now.secs, nanos).ok())
        .map(|timestamp| {
            timestamp
                .to_zoned(host.time_zone())
                .strftime("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

/// Result of one run of the steps.
struct Outcome {
    code: i32,
    configured: bool,
}

/// Run configure, then build and test if asked. Print one summary line.
fn run_cycle(host: &dyn Host, plan: &mut Plan, label: &str) -> Outcome {
    if !plan.build_given
        && let Some(name) = &plan.preset
    {
        match preset_build_dir(host, &plan.source, name) {
            Ok(build) => plan.build = build,
            Err(message) => {
                err(host, &format!("wefti watch: {message}\n"));
                return Outcome {
                    code: 1,
                    configured: false,
                };
            }
        }
    }
    let mut steps = vec![Step::Configure];
    if plan.build_step {
        steps.push(Step::Build);
    }
    if plan.test_step {
        steps.push(Step::Test);
    }
    let mut parts = Vec::new();
    let mut code = 0;
    let mut configured = false;
    for step in steps {
        let started = host.monotonic();
        code = run_step(host, plan, step);
        let ms = elapsed_ms(host, started);
        if code == 0 {
            configured |= step == Step::Configure;
            parts.push(format!("{} in {ms} ms", step.success()));
        } else {
            parts.push(format!(
                "{} with exit code {code} in {ms} ms",
                step.failure()
            ));
            break;
        }
    }
    out(
        host,
        &format!("[watch] {} {label} -> {}\n", clock(host), parts.join(", ")),
    );
    Outcome { code, configured }
}

/// Describe changed files, for example `changed CMakeLists.txt, a.cmake and 2 more`.
fn change_label(plan: &Plan, changed: &BTreeSet<PathBuf>) -> String {
    let names: Vec<String> = changed
        .iter()
        .take(3)
        .map(|file| show(file.strip_prefix(&plan.source).unwrap_or(file)))
        .collect();
    let more = changed.len().saturating_sub(names.len());
    let mut label = format!("changed {}", names.join(", "));
    if more > 0 {
        label.push_str(&format!(" and {more} more"));
    }
    label
}

/// Bounds that stop the loop. A real run has none, and tests use them.
#[derive(Clone, Copy, Debug, Default)]
struct Limits {
    /// Stop after this many runs.
    cycles: Option<u32>,
    /// Stop after this many checks in a row that find no change.
    idle_polls: Option<u32>,
}

fn watch(host: &dyn Host, plan: &Plan, limits: Limits) -> i32 {
    let mut plan = plan.clone();
    let first = discover(host, &plan);
    let mut baseline = stamp_all(host, first.files.iter());
    out(
        host,
        &format!(
            "[watch] Watching {} files in {}.{}\n",
            baseline.len(),
            show(&plan.source),
            if plan.once {
                ""
            } else {
                " Press Ctrl-C to stop."
            }
        ),
    );
    if first.truncated {
        err(
            host,
            &format!("wefti watch: Stopped at {MAX_FILES} files. Some files are not watched.\n"),
        );
    }
    let mut outcome = run_cycle(host, &mut plan, "start");
    baseline = next_baseline(host, &plan, &baseline, outcome.configured);
    if plan.once {
        return outcome.code;
    }
    let mut cycles = 1u32;
    let mut idle = 0u32;
    loop {
        if limits.cycles.is_some_and(|max| cycles >= max) {
            return outcome.code;
        }
        host.sleep(plan.interval);
        let (mut current, mut changed) = poll(host, &plan, &baseline);
        if changed.is_empty() {
            idle += 1;
            if limits.idle_polls.is_some_and(|max| idle >= max) {
                return outcome.code;
            }
            continue;
        }
        idle = 0;
        for _ in 0..MAX_SETTLE_ROUNDS {
            host.sleep(SETTLE);
            let (next, more) = poll(host, &plan, &current);
            current = next;
            if more.is_empty() {
                break;
            }
            changed.extend(more);
        }
        let label = change_label(&plan, &changed);
        outcome = run_cycle(host, &mut plan, &label);
        cycles += 1;
        if !outcome.configured {
            out(
                host,
                "[watch] Fix the problem and save. Wefti runs again after the next change.\n",
            );
        }
        baseline = next_baseline(host, &plan, &current, outcome.configured);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver_tests::fixture_path;
    use std::sync::Mutex;
    use wefti_host::{HostResult, PureHost, RunOutput};

    type Calls = Arc<Mutex<Vec<Vec<String>>>>;
    type Script = dyn Fn(&PureHost, usize, &[String]) -> i32 + Send + Sync;

    fn host() -> Arc<PureHost> {
        let host = Arc::new(PureHost::new(
            PathBuf::from(fixture_path!("/work")),
            PathBuf::from(fixture_path!("/usr/bin/wefti")),
        ));
        host.seed_file(
            Path::new(fixture_path!("/work/CMakeLists.txt")),
            b"project(x)\n",
        )
        .unwrap();
        host
    }

    /// Record every command and let `script` act and choose the exit code.
    fn script(host: &Arc<PureHost>, script: Box<Script>) -> Calls {
        let calls: Calls = Arc::default();
        let log = Arc::clone(&calls);
        host.set_command_handler(move |host, request, _| -> HostResult<RunOutput> {
            let args: Vec<String> = request
                .pipeline
                .iter()
                .flat_map(|stage| stage.args.iter())
                .map(|arg| String::from_utf8_lossy(arg.as_slice()).into_owned())
                .collect();
            let index = {
                let mut log = log.lock().unwrap();
                log.push(args.clone());
                log.len()
            };
            let code = script(host, index, &args);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(code)],
                ..RunOutput::default()
            })
        })
        .unwrap();
        calls
    }

    fn argv(args: &[&str]) -> Vec<BString> {
        args.iter().map(|arg| BString::from(*arg)).collect()
    }

    fn stdout(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stdout).as_slice()).into_owned()
    }

    fn stderr(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stderr).as_slice()).into_owned()
    }

    fn plan(host: &Arc<PureHost>, args: &[&str]) -> Plan {
        let Ok(Invocation::Run(options)) = parse(&argv(args)) else {
            panic!("bad test arguments");
        };
        make_plan(None, &options, host.as_ref()).unwrap()
    }

    fn calls(calls: &Calls) -> Vec<Vec<String>> {
        calls.lock().unwrap().clone()
    }

    fn write(host: &PureHost, file: &str, bytes: &[u8]) {
        host.seed_file(Path::new(file), bytes).unwrap();
    }

    fn paths(discovery: &Discovery) -> Vec<String> {
        discovery.files.iter().map(|file| show(file)).collect()
    }

    #[test]
    fn help_and_bad_arguments_use_the_documented_exit_codes() {
        let host = host();
        assert_eq!(run(None, &argv(&["--help"]), host.clone()), 0);
        assert!(stdout(&host).starts_with("Usage: wefti watch"));
        assert_eq!(run(None, &argv(&["--interval", "0"]), host.clone()), 2);
        assert_eq!(run(None, &argv(&["--interval", "fast"]), host.clone()), 2);
        assert_eq!(run(None, &argv(&["--frobnicate"]), host.clone()), 2);
        assert_eq!(
            run(
                None,
                &argv(&["-S", fixture_path!("/nowhere")]),
                host.clone()
            ),
            2
        );
        assert!(stderr(&host).contains("does not exist"));
    }

    #[test]
    fn options_accept_both_value_forms() {
        let Ok(Invocation::Run(options)) = parse(&argv(&[
            "-S",
            "src",
            "-Bout",
            "--preset=dev",
            "--interval",
            "50",
            "--build",
            "--test",
            "--once",
        ])) else {
            panic!("expected options");
        };
        assert_eq!(options.source, Some(BString::from("src")));
        assert_eq!(options.build, Some(BString::from("out")));
        assert_eq!(options.preset, Some(BString::from("dev")));
        assert_eq!(options.interval_ms, 50);
        assert!(options.build_step && options.test_step && options.once);
    }

    #[test]
    fn discovery_walks_the_source_tree_and_skips_generated_and_hidden_files() {
        let host = host();
        for (file, body) in [
            (fixture_path!("/work/cmake/mod.cmake"), "a"),
            (fixture_path!("/work/sub/CMakeLists.txt"), "b"),
            (fixture_path!("/work/CMakePresets.json"), "{}"),
            (fixture_path!("/work/CMakeUserPresets.json"), "{}"),
            (fixture_path!("/work/notes.txt"), "n"),
            (fixture_path!("/work/build/CMakeCache.txt"), "c"),
            (fixture_path!("/work/build/generated.cmake"), "g"),
            (fixture_path!("/work/build/CMakeLists.txt"), "g"),
            (fixture_path!("/work/out2/CMakeCache.txt"), "c"),
            (fixture_path!("/work/out2/CMakeLists.txt"), "g"),
            (fixture_path!("/work/.git/config.cmake"), "g"),
            (fixture_path!("/work/target/debug/x.cmake"), "g"),
            (fixture_path!("/work/node_modules/pkg/CMakeLists.txt"), "g"),
            (fixture_path!("/work/sub/._CMakeLists.txt"), "apple"),
            (fixture_path!("/work/._junk.cmake"), "apple"),
        ] {
            write(&host, file, body.as_bytes());
        }
        let plan = plan(&host, &[]);
        let found = discover(host.as_ref(), &plan);
        assert!(!found.truncated);
        assert_eq!(
            paths(&found),
            [
                fixture_path!("/work/CMakeLists.txt"),
                fixture_path!("/work/CMakePresets.json"),
                fixture_path!("/work/CMakeUserPresets.json"),
                fixture_path!("/work/cmake/mod.cmake"),
                fixture_path!("/work/sub/CMakeLists.txt"),
            ]
        );
    }

    #[test]
    fn discovery_uses_the_trace_and_drops_cmake_root_and_build_files() {
        let host = host();
        write(&host, fixture_path!("/work/cmake/a.cmake"), b"a");
        write(&host, fixture_path!("/work/unlisted.cmake"), b"u");
        write(&host, fixture_path!("/work/CMakeUserPresets.json"), b"{}");
        write(&host, fixture_path!("/ext/shared.cmake"), b"s");
        write(&host, fixture_path!("/cmake-root/Modules/Foo.cmake"), b"m");
        write(
            &host,
            fixture_path!("/work/build/CMakeFiles/gen.cmake"),
            b"g",
        );
        write(&host, fixture_path!("/work/build/CMakeCache.txt"), b"c");
        write(
            &host,
            fixture_path!("/work/build/CMakeFiles/wefti/why.v1.json"),
            format!(
                r#"{{"listfiles":["CMakeLists.txt","{}",{{"path":"{}"}},"{}","{}","{}"]}}"#,
                fixture_path!("/work/cmake/a.cmake"),
                fixture_path!("/ext/shared.cmake"),
                fixture_path!("/cmake-root/Modules/Foo.cmake"),
                fixture_path!("/work/build/CMakeFiles/gen.cmake"),
                fixture_path!("/work/build/CMakeCache.txt"),
            )
            .as_bytes(),
        );
        let mut plan = plan(&host, &[]);
        plan.cmake_root = Some(PathBuf::from(fixture_path!("/cmake-root")));
        let found = discover(host.as_ref(), &plan);
        assert_eq!(
            paths(&found),
            [
                fixture_path!("/ext/shared.cmake"),
                fixture_path!("/work/CMakeLists.txt"),
                fixture_path!("/work/CMakeUserPresets.json"),
                fixture_path!("/work/cmake/a.cmake"),
            ]
        );
    }

    #[test]
    fn a_broken_trace_falls_back_to_the_walk() {
        let host = host();
        write(
            &host,
            fixture_path!("/work/build/CMakeFiles/wefti/why.v1.json"),
            b"{not json",
        );
        let found = discover(host.as_ref(), &plan(&host, &[]));
        assert_eq!(paths(&found), [fixture_path!("/work/CMakeLists.txt")]);
    }

    #[test]
    fn the_walk_stops_at_the_file_limit() {
        let host = host();
        for index in 0..MAX_FILES {
            write(
                &host,
                &format!("{}/m/f{index}.cmake", fixture_path!("/work")),
                b"x",
            );
        }
        let found = discover(host.as_ref(), &plan(&host, &[]));
        assert!(found.truncated);
        assert_eq!(found.files.len(), MAX_FILES);
    }

    #[test]
    fn changed_paths_reports_edits_additions_and_removals_only() {
        let stamp = |len| {
            Some(Stamp {
                len,
                secs: 1,
                nanos: 0,
            })
        };
        let old: Snapshot = [
            (PathBuf::from(fixture_path!("/a")), stamp(1)),
            (PathBuf::from(fixture_path!("/b")), stamp(1)),
            (PathBuf::from(fixture_path!("/c")), stamp(1)),
            (PathBuf::from(fixture_path!("/gone")), None),
        ]
        .into();
        let new: Snapshot = [
            (PathBuf::from(fixture_path!("/a")), stamp(1)),
            (PathBuf::from(fixture_path!("/b")), stamp(2)),
            (PathBuf::from(fixture_path!("/c")), None),
            (PathBuf::from(fixture_path!("/d")), stamp(1)),
            (PathBuf::from(fixture_path!("/gone")), None),
        ]
        .into();
        let changed: Vec<_> = changed_paths(&old, &new).into_iter().collect();
        assert_eq!(
            changed,
            [
                PathBuf::from(fixture_path!("/b")),
                PathBuf::from(fixture_path!("/c")),
                PathBuf::from(fixture_path!("/d"))
            ]
        );
    }

    #[test]
    fn once_configures_one_time_and_exits() {
        let host = host();
        let log = script(&host, Box::new(|_, _, _| 0));
        assert_eq!(run(None, &argv(&["--once"]), host.clone()), 0);
        let build = Path::new(fixture_path!("/work")).join("build");
        assert_eq!(
            calls(&log),
            [vec![
                "-S",
                fixture_path!("/work"),
                "-B",
                &build.to_string_lossy()
            ]]
        );
        let text = stdout(&host);
        assert!(
            text.contains(&format!(
                "[watch] Watching 1 files in {}.",
                fixture_path!("/work")
            )),
            "{text}"
        );
        assert!(text.contains(" start -> configured in "), "{text}");
        assert!(text.contains(" ms\n"), "{text}");
    }

    #[test]
    fn once_with_build_and_test_runs_the_three_steps_in_order() {
        let host = host();
        let log = script(&host, Box::new(|_, _, _| 0));
        let source = Path::new(fixture_path!("/work"));
        let code = run(
            None,
            &argv(&[
                "-S",
                fixture_path!("/work"),
                "-B",
                fixture_path!("/work/out"),
                "--build",
                "--test",
                "--once",
            ]),
            host.clone(),
        );
        assert_eq!(code, 0, "{}", stderr(&host));
        let source: PathBuf = source.components().collect();
        let build = source.join("out");
        let source = source.to_string_lossy();
        let build = build.to_string_lossy();
        assert_eq!(
            calls(&log),
            [
                vec!["-S", &source, "-B", &build],
                vec!["--build", &build],
                vec!["ctest", "--test-dir", &build, "--output-on-failure"],
            ]
        );
        assert!(stdout(&host).contains("configured in"), "{}", stdout(&host));
        assert!(stdout(&host).contains("built in"));
        assert!(stdout(&host).contains("tested in"));
    }

    #[test]
    fn a_failed_step_stops_the_run_and_sets_the_exit_code() {
        let host = host();
        let log = script(
            &host,
            Box::new(|_, _, args| i32::from(args.first().is_some_and(|a| a == "--build")) * 3),
        );
        let code = run(None, &argv(&["--build", "--test", "--once"]), host.clone());
        assert_eq!(code, 3);
        assert_eq!(calls(&log).len(), 2);
        assert!(stdout(&host).contains("build failed with exit code 3"));
    }

    #[test]
    fn a_preset_configure_uses_the_binary_dir_of_the_preset() {
        let host = host();
        write(
            &host,
            fixture_path!("/work/CMakePresets.json"),
            br#"{"version":6,"configurePresets":[{"name":"dev","generator":"Ninja","binaryDir":"${sourceDir}/out"}]}"#,
        );
        let log = script(&host, Box::new(|_, _, _| 0));
        let code = run(
            None,
            &argv(&["--preset", "dev", "--build", "--once"]),
            host.clone(),
        );
        assert_eq!(code, 0, "{}", stderr(&host));
        assert_eq!(
            calls(&log),
            [
                vec!["--preset", "dev"],
                vec!["--build", fixture_path!("/work/out")]
            ]
            .map(|args| args.into_iter().map(String::from).collect::<Vec<_>>())
        );
    }

    #[test]
    fn an_included_preset_edit_changes_the_next_build_and_test_directory() {
        let root = Path::new(fixture_path!("/work"));
        let host = Arc::new(PureHost::new(root.into(), root.join("wefti")));
        write(
            &host,
            fixture_path!("/work/CMakeLists.txt"),
            b"project(x)\n",
        );
        write(
            &host,
            fixture_path!("/work/CMakePresets.json"),
            br#"{"version":6,"include":["presets/entry.json"]}"#,
        );
        write(
            &host,
            fixture_path!("/work/presets/entry.json"),
            br#"{"version":6,"include":["nested/dev.json"]}"#,
        );
        write(
            &host,
            fixture_path!("/work/out/CMakeFiles/wefti/why.v1.json"),
            br#"{"listfiles":["CMakeLists.txt"]}"#,
        );
        let set_preset = |host: &PureHost, binary: &str| {
            let preset = format!(
                r#"{{"version":6,"configurePresets":[{{"name":"dev","generator":"Ninja","binaryDir":"${{sourceDir}}/{binary}"}}]}}"#,
            );
            write(
                host,
                fixture_path!("/work/presets/nested/dev.json"),
                preset.as_bytes(),
            );
        };
        set_preset(&host, "out");
        let log = script(
            &host,
            Box::new(move |host, index, _| {
                if index == 1 {
                    set_preset(host, "new-out");
                }
                0
            }),
        );
        let plan = plan(&host, &["--preset", "dev", "--build", "--test"]);
        let limits = Limits {
            cycles: Some(2),
            idle_polls: Some(2),
        };
        assert_eq!(watch(host.as_ref(), &plan, limits), 0);
        let args = calls(&log);
        let old_path = show(&root.join("out"));
        let new_path = show(&root.join("new-out"));
        let expected = [
            vec!["--preset", "dev"],
            vec!["--build", &old_path],
            vec!["ctest", "--test-dir", &old_path, "--output-on-failure"],
            vec!["--preset", "dev"],
            vec!["--build", &new_path],
            vec!["ctest", "--test-dir", &new_path, "--output-on-failure"],
        ];
        assert_eq!(args, expected);
    }

    #[test]
    fn preset_discovery_tolerates_cycles_and_missing_files_and_stays_in_the_source() {
        let host = host();
        write(&host, fixture_path!("/external.json"), br#"{"version":13}"#);
        write(
            &host,
            fixture_path!("/work/build/generated.json"),
            br#"{"version":13}"#,
        );
        write(
            &host,
            fixture_path!("/work/CMakePresets.json"),
            br#"{"version":13,"include":["missing.json","presets/entry.json","../external.json","external-link.json","build/generated.json"]}"#,
        );
        write(
            &host,
            fixture_path!("/work/presets/entry.json"),
            br#"{"version":13,"include":["../CMakePresets.json","$penv{WATCH_PRESET}"]}"#,
        );
        host.env_set(b"WATCH_PRESET", Some(b"local.json"));
        write(
            &host,
            fixture_path!("/work/presets/local.json"),
            br#"{"version":13}"#,
        );
        host.symlink(
            Path::new(fixture_path!("/external.json")),
            Path::new(fixture_path!("/work/external-link.json")),
        )
        .unwrap();
        let plan = plan(&host, &[]);
        let found = discover(host.as_ref(), &plan);
        assert_eq!(
            paths(&found),
            [
                fixture_path!("/work/CMakeLists.txt"),
                fixture_path!("/work/CMakePresets.json"),
                fixture_path!("/work/presets/entry.json"),
                fixture_path!("/work/presets/local.json"),
            ]
        );
        let baseline = stamp_all(host.as_ref(), found.files.iter());
        write(
            &host,
            fixture_path!("/work/missing.json"),
            br#"{"version":13}"#,
        );
        let (_, changed) = poll(host.as_ref(), &plan, &baseline);
        assert_eq!(
            changed,
            BTreeSet::from([PathBuf::from(fixture_path!("/work/missing.json"))])
        );
    }

    #[test]
    fn an_unknown_preset_is_an_error_before_any_run() {
        let host = host();
        write(
            &host,
            fixture_path!("/work/CMakePresets.json"),
            br#"{"version":6,"configurePresets":[{"name":"dev","generator":"Ninja","binaryDir":"out"}]}"#,
        );
        let log = script(&host, Box::new(|_, _, _| 0));
        assert_eq!(
            run(None, &argv(&["--preset", "nope", "--once"]), host.clone()),
            1
        );
        assert!(stderr(&host).contains("no configure preset named nope"));
        assert!(calls(&log).is_empty());
    }

    #[test]
    fn a_saved_file_starts_another_run_with_its_name() {
        let host = host();
        let log = script(
            &host,
            Box::new(|host, index, _| {
                if index == 1 {
                    host.sleep(Duration::from_secs(1));
                    write(
                        host,
                        fixture_path!("/work/CMakeLists.txt"),
                        b"project(x LANGUAGES C)\n",
                    );
                }
                0
            }),
        );
        let plan = plan(&host, &[]);
        let code = watch(
            host.as_ref(),
            &plan,
            Limits {
                cycles: None,
                idle_polls: Some(3),
            },
        );
        assert_eq!(code, 0);
        assert_eq!(calls(&log).len(), 2);
        let text = stdout(&host);
        assert!(
            text.contains(" changed CMakeLists.txt -> configured in "),
            "{text}"
        );
    }

    #[test]
    fn unchanged_files_do_not_start_another_run() {
        let host = host();
        let log = script(&host, Box::new(|_, _, _| 0));
        let plan = plan(&host, &[]);
        watch(
            host.as_ref(),
            &plan,
            Limits {
                cycles: Some(5),
                idle_polls: Some(4),
            },
        );
        assert_eq!(calls(&log).len(), 1);
    }

    #[test]
    fn build_output_and_the_cache_never_start_another_run() {
        let host = host();
        let log = script(
            &host,
            Box::new(|host, _, _| {
                host.sleep(Duration::from_secs(1));
                write(host, fixture_path!("/work/build/CMakeCache.txt"), b"cache");
                write(host, fixture_path!("/work/build/build.ninja"), b"ninja");
                write(
                    host,
                    fixture_path!("/work/build/CMakeFiles/gen.cmake"),
                    b"gen",
                );
                0
            }),
        );
        let plan = plan(&host, &[]);
        watch(
            host.as_ref(),
            &plan,
            Limits {
                cycles: Some(5),
                idle_polls: Some(4),
            },
        );
        assert_eq!(calls(&log).len(), 1);
    }

    #[test]
    fn a_failed_configure_keeps_the_watch_set_so_a_fix_runs_again() {
        let host = host();
        write(&host, fixture_path!("/ext/mod.cmake"), b"set(A 1)\n");
        write(
            &host,
            fixture_path!("/work/build/CMakeFiles/wefti/why.v1.json"),
            format!(
                r#"{{"listfiles":["CMakeLists.txt","{}"]}}"#,
                fixture_path!("/ext/mod.cmake"),
            )
            .as_bytes(),
        );
        let log = script(
            &host,
            Box::new(|host, index, _| {
                host.sleep(Duration::from_secs(1));
                match index {
                    // The first run is good. It edits the top file, which starts run two.
                    1 => {
                        write(
                            host,
                            fixture_path!("/work/CMakeLists.txt"),
                            b"project(x BROKEN\n",
                        );
                        0
                    }
                    // Run two fails. The failed configure also loses the trace file,
                    // and the user fixes the module while it runs.
                    2 => {
                        host.remove_file(Path::new(fixture_path!(
                            "/work/build/CMakeFiles/wefti/why.v1.json"
                        )))
                        .unwrap();
                        write(host, fixture_path!("/ext/mod.cmake"), b"set(A 22)\n");
                        1
                    }
                    _ => 0,
                }
            }),
        );
        let plan = plan(&host, &[]);
        let code = watch(
            host.as_ref(),
            &plan,
            Limits {
                cycles: Some(3),
                idle_polls: Some(3),
            },
        );
        assert_eq!(code, 0);
        assert_eq!(calls(&log).len(), 3);
        let text = stdout(&host);
        assert!(text.contains("configure failed with exit code 1"), "{text}");
        assert!(text.contains("Fix the problem and save."), "{text}");
        assert!(
            text.contains(&format!(
                "changed {} -> configured",
                fixture_path!("/ext/mod.cmake")
            )),
            "{text}"
        );
    }

    #[test]
    fn the_baseline_after_a_good_configure_replaces_the_set_and_after_a_failure_extends_it() {
        let host = host();
        write(&host, fixture_path!("/work/old.cmake"), b"o");
        let plan = plan(&host, &[]);
        let before = stamp_all(
            host.as_ref(),
            [
                PathBuf::from(fixture_path!("/work/old.cmake")),
                PathBuf::from(fixture_path!("/work/gone.cmake")),
            ]
            .iter(),
        );
        write(&host, fixture_path!("/work/new.cmake"), b"n");

        let good = next_baseline(host.as_ref(), &plan, &before, true);
        let good: Vec<_> = good.keys().map(|file| show(file)).collect();
        assert_eq!(
            good,
            [
                fixture_path!("/work/CMakeLists.txt"),
                fixture_path!("/work/new.cmake"),
                fixture_path!("/work/old.cmake")
            ]
        );

        let bad = next_baseline(host.as_ref(), &plan, &before, false);
        let bad: Vec<_> = bad.keys().map(|file| show(file)).collect();
        assert_eq!(
            bad,
            [
                fixture_path!("/work/CMakeLists.txt"),
                fixture_path!("/work/gone.cmake"),
                fixture_path!("/work/new.cmake"),
                fixture_path!("/work/old.cmake")
            ]
        );
    }

    #[test]
    fn the_change_label_names_up_to_three_files() {
        let host = host();
        let plan = plan(&host, &[]);
        let changed: BTreeSet<PathBuf> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|name| PathBuf::from(format!("{}/{name}.cmake", fixture_path!("/work"))))
            .collect();
        assert_eq!(
            change_label(&plan, &changed),
            "changed a.cmake, b.cmake, c.cmake and 2 more"
        );
    }
}

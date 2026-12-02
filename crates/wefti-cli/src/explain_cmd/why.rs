//! `wefti explain --why-rebuilt`: why the last configure ran, and why Ninja would
//! rebuild.
//!
//! The configure part compares the receipt of the last configure
//! (`CMakeFiles/wefti/why.v1.json`) with the receipt of the configure before it
//! (`why.prev.v1.json`). The build part runs `ninja -d explain -n [target]` and
//! reads its `ninja explain:` lines.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{CommandSpec, Host, Input, Output, ProcessResult, RunRequest, Stream, path};
use wefti_json::{Value, write_compact};

use super::args::Color;
use crate::configure::receipt;

pub(super) const HELP: &str = "\
Usage: wefti explain --why-rebuilt [<target>] [-B <build-dir>] [--json]
                     [--color=auto|always|never]

Show why the last configure ran and why Ninja would rebuild a target.

  <target>         Ask Ninja about this target. Default: the default target.
  -B <build-dir>   Read the build tree in this directory. Default: current directory.
  --json           Write one JSON report to standard output.
  --color=<mode>   Set terminal color. Default: auto.
  -h, --help       Show this help.

The configure part compares the receipts that each Native configure writes to
CMakeFiles/wefti. The build part finds Ninja in an absolute directory on PATH
and runs ninja -d explain -n.

Exit status
  0  The report was written.
  2  Invalid arguments or no configure receipt in the build directory.
";

/// The most `ninja explain:` lines that the report keeps.
const MAX_REASONS: usize = 200;

/// The longest time that the Ninja dry run may take.
const NINJA_TIMEOUT: Duration = Duration::from_secs(60);

/// The largest Ninja output that the report reads.
const NINJA_OUTPUT_LIMIT: usize = 8 << 20;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Options {
    target: Option<BString>,
    build: Option<PathBuf>,
    json: bool,
    color: Option<Color>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Parsed {
    Help,
    Run(Options),
}

/// Return `true` if `args` ask for `--why-rebuilt`.
pub(super) fn wants(args: &[BString]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_slice() != b"--")
        .any(|arg| arg.as_slice() == b"--why-rebuilt")
}

pub(super) fn parse(args: &[BString]) -> Result<Parsed, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let raw = arg.as_slice();
        match raw {
            b"--why-rebuilt" => {}
            b"-h" | b"--help" => return Ok(Parsed::Help),
            b"--json" => options.json = true,
            b"-B" => {
                let value = args.next().ok_or("-B needs a build directory.")?;
                options.build = Some(path::to_native(value));
            }
            _ if raw.starts_with(b"-B") => {
                options.build = raw.get(2..).map(path::to_native);
            }
            _ if raw.starts_with(b"--color=") => {
                options.color = Some(match raw.get(8..).unwrap_or_default() {
                    b"auto" => Color::Auto,
                    b"always" => Color::Always,
                    b"never" => Color::Never,
                    _ => return Err("--color takes auto, always, or never.".into()),
                });
            }
            _ if raw.starts_with(b"-") => {
                return Err(format!(
                    "{} is not an option of --why-rebuilt.",
                    String::from_utf8_lossy(raw)
                ));
            }
            _ => {
                if options.target.is_some() {
                    return Err("--why-rebuilt takes at most one target.".into());
                }
                options.target = Some(arg.clone());
            }
        }
    }
    Ok(Parsed::Run(options))
}

pub(super) fn run(args: &[BString], host: &Arc<dyn Host>) -> i32 {
    let options = match parse(args) {
        Ok(Parsed::Help) => {
            host.write_out(Stream::Stdout, HELP.as_bytes());
            return 0;
        }
        Ok(Parsed::Run(options)) => options,
        Err(message) => {
            return super::error(
                host.as_ref(),
                &format!("{message} Run wefti explain --why-rebuilt --help."),
                2,
            );
        }
    };
    let cwd = host.initial_cwd();
    let build = options
        .build
        .as_ref()
        .map_or_else(|| cwd.clone(), |dir| cwd.join(dir));
    let Some(current) = receipt::read(host.as_ref(), &build.join(receipt::RECEIPT)) else {
        return super::error(
            host.as_ref(),
            &format!(
                "No configure receipt in {}. Configure the build tree with wefti first.",
                build.display()
            ),
            2,
        );
    };
    let previous = receipt::read(host.as_ref(), &build.join(receipt::PREVIOUS));
    let configure = compare(&current, previous.as_ref());
    let build_part = ninja_reasons(host.as_ref(), &build, options.target.as_ref());
    let text = if options.json {
        let mut text = write_compact(&json(&configure, &build_part));
        text.push(b'\n');
        text
    } else {
        let color = match options.color.unwrap_or(Color::Auto) {
            Color::Always => true,
            Color::Never => false,
            Color::Auto => host.is_terminal(Stream::Stdout),
        };
        BString::from(render(&configure, &build_part, color))
    };
    host.write_out(Stream::Stdout, &text);
    0
}

/// The changes of one receipt field between two configures.
#[derive(Debug, Default, PartialEq, Eq)]
struct Changes {
    added: Vec<BString>,
    removed: Vec<BString>,
    changed: Vec<BString>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// Compare two string maps by key.
    fn of(old: &BTreeMap<BString, BString>, new: &BTreeMap<BString, BString>) -> Self {
        let mut changes = Self::default();
        for (key, value) in new {
            match old.get(key) {
                None => changes.added.push(key.clone()),
                Some(previous) if previous != value => changes.changed.push(key.clone()),
                Some(_) => {}
            }
        }
        changes.removed = old
            .keys()
            .filter(|key| !new.contains_key(*key))
            .cloned()
            .collect();
        changes
    }
}

/// The configure-level causes of the last configure.
#[derive(Debug, Default, PartialEq, Eq)]
struct Configure {
    mode: String,
    f0: String,
    generator: Option<(BString, BString)>,
    first: bool,
    listfiles: Changes,
    cache: Changes,
    env: Changes,
    definitions: Changes,
    argv: Option<(Vec<BString>, Vec<BString>)>,
}

fn string_map(value: &Value, key: &str) -> BTreeMap<BString, BString> {
    value
        .get(key)
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, item)| Some((name.clone(), BString::from(item.as_bytes()?))))
                .collect()
        })
        .unwrap_or_default()
}

fn string_list(value: &Value, key: &str) -> Vec<BString> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_bytes)
                .map(BString::from)
                .collect()
        })
        .unwrap_or_default()
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn compare(current: &Value, previous: Option<&Value>) -> Configure {
    let mut configure = Configure {
        mode: text(current, "mode"),
        f0: text(current, "f0Decision"),
        ..Configure::default()
    };
    let Some(previous) = previous else {
        configure.first = true;
        return configure;
    };
    let listfiles = |value: &Value| {
        let mut map = string_map(value, "listfileDigests");
        for file in string_list(value, "listfiles") {
            map.entry(file).or_default();
        }
        map
    };
    configure.listfiles = Changes::of(&listfiles(previous), &listfiles(current));
    configure.cache = Changes::of(
        &string_map(previous, "cacheEntries"),
        &string_map(current, "cacheEntries"),
    );
    configure.env = Changes::of(
        &string_map(previous, "envDigests"),
        &string_map(current, "envDigests"),
    );
    configure.definitions = Changes::of(
        &string_map(previous, "argFingerprints"),
        &string_map(current, "argFingerprints"),
    );
    let (old_argv, new_argv) = (string_list(previous, "argv"), string_list(current, "argv"));
    if old_argv != new_argv {
        configure.argv = Some((old_argv, new_argv));
    }
    let (old, new) = (text(previous, "generator"), text(current, "generator"));
    if old != new {
        configure.generator = Some((old.into(), new.into()));
    }
    configure
}

/// The build-level part of the report.
#[derive(Debug, PartialEq, Eq)]
enum Build {
    /// The build tree has no `build.ninja`.
    NotNinja,
    /// Ninja did not run.
    Unavailable(String),
    /// The `ninja explain:` lines, and whether Ninja has work to do.
    Reasons { lines: Vec<String>, work: bool },
}

/// Run `ninja -d explain -n [target]` in `build`.
fn ninja_reasons(host: &dyn Host, build: &Path, target: Option<&BString>) -> Build {
    if host
        .metadata(&build.join("build.ninja"), wefti_host::Follow::Yes)
        .is_err()
    {
        return Build::NotNinja;
    }
    if !host.supports_process_execution() {
        return Build::Unavailable("this host cannot run processes".into());
    }
    let Some(program) = path::executable_on_absolute_path(host, "ninja") else {
        return Build::Unavailable("Ninja was not found on PATH".into());
    };
    let program = path::from_native(&program);
    let mut args: Vec<BString> = ["-C", "", "-d", "explain", "-n"]
        .iter()
        .map(|arg| BString::from(*arg))
        .collect();
    if let Some(dir) = args.get_mut(1) {
        *dir = path::from_native(build);
    }
    if let Some(target) = target {
        args.extend([BString::from("--"), target.clone()]);
    }
    let request = RunRequest {
        pipeline: vec![CommandSpec { program, args }],
        cwd: build.to_path_buf(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(NINJA_TIMEOUT),
        tee: false,
        default_error_mode: false,
    };
    let output = match host.run_bounded(&request, NINJA_OUTPUT_LIMIT) {
        Ok(output) => output,
        Err(_) => return Build::Unavailable("ninja did not start".into()),
    };
    match output.results.first() {
        Some(ProcessResult::Exited(0)) => {}
        Some(ProcessResult::SpawnFailed(_)) => {
            return Build::Unavailable("ninja did not start".into());
        }
        _ => {
            let message = String::from_utf8_lossy(&output.stderr);
            let first = message.lines().next().unwrap_or("ninja failed").trim();
            return Build::Unavailable(first.chars().take(300).collect());
        }
    }
    let all = [output.stderr.as_slice(), output.stdout.as_slice()].concat();
    let all = String::from_utf8_lossy(&all);
    let lines = all
        .lines()
        .filter_map(|line| line.strip_prefix("ninja explain: "))
        .map(str::to_owned)
        .take(MAX_REASONS)
        .collect();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let work = !stdout
        .lines()
        .any(|line| line.trim() == "ninja: no work to do.");
    Build::Reasons { lines, work }
}

fn json(configure: &Configure, build: &Build) -> Value {
    let strings = |items: &[BString]| {
        Value::Array(
            items
                .iter()
                .map(|item| Value::String(item.clone()))
                .collect(),
        )
    };
    let changes = |changes: &Changes| {
        Value::Object(BTreeMap::from([
            ("added".into(), strings(&changes.added)),
            ("removed".into(), strings(&changes.removed)),
            ("changed".into(), strings(&changes.changed)),
        ]))
    };
    let mut fields = BTreeMap::from([
        ("schemaVersion".into(), Value::UInt(1)),
        ("mode".into(), Value::String(configure.mode.clone().into())),
        (
            "f0Decision".into(),
            Value::String(configure.f0.clone().into()),
        ),
        ("firstConfigure".into(), Value::Bool(configure.first)),
        ("listfiles".into(), changes(&configure.listfiles)),
        ("cacheEntries".into(), changes(&configure.cache)),
        ("envVars".into(), changes(&configure.env)),
        ("cacheDefinitions".into(), changes(&configure.definitions)),
        (
            "argvChanged".into(),
            Value::Bool(configure.argv.is_some() || !configure.definitions.is_empty()),
        ),
    ]);
    if let Some((old, new)) = &configure.generator {
        fields.insert(
            "generatorChanged".into(),
            Value::Object(BTreeMap::from([
                ("from".into(), Value::String(old.clone())),
                ("to".into(), Value::String(new.clone())),
            ])),
        );
    }
    let build = match build {
        Build::NotNinja => Value::Object(BTreeMap::from([(
            "status".into(),
            Value::String("not-ninja".into()),
        )])),
        Build::Unavailable(reason) => Value::Object(BTreeMap::from([
            ("status".into(), Value::String("unavailable".into())),
            ("reason".into(), Value::String(reason.clone().into())),
        ])),
        Build::Reasons { lines, work } => Value::Object(BTreeMap::from([
            (
                "status".into(),
                Value::String(if *work { "work" } else { "up-to-date" }.into()),
            ),
            (
                "reasons".into(),
                Value::Array(
                    lines
                        .iter()
                        .map(|line| Value::String(line.clone().into()))
                        .collect(),
                ),
            ),
        ])),
    };
    fields.insert("build".into(), build);
    Value::Object(fields)
}

fn render(configure: &Configure, build: &Build, color: bool) -> String {
    let heading = |title: &str| {
        if color {
            format!("\x1b[1m{title}\x1b[0m\n")
        } else {
            format!("{title}\n")
        }
    };
    let mut out = heading("Configure");
    let summary = match configure.mode.as_str() {
        "noop" => "The last configure was a no-op. Wefti reused the previous result.",
        "incremental" => {
            "The last configure ran the listfiles and replayed the parts that did not change."
        }
        "full" => "The last configure ran all listfiles.",
        _ => "The last configure left no mode in its receipt.",
    };
    out.push_str(&format!("  - {summary}\n"));
    let generation = match configure.f0.as_str() {
        "noop" | "skip" => "The generation did not run because its inputs did not change.",
        "rerun-only" => {
            "The generation wrote only the inputs of the rule that runs the configure again."
        }
        "filegen-only" => "The generation wrote only the changed file(GENERATE) outputs.",
        _ => "The generation ran in full.",
    };
    out.push_str(&format!("  - {generation}\n"));
    if configure.first {
        out.push_str(
            "  - No earlier receipt exists, so this is the first configure that Wefti recorded.\n",
        );
    }
    if let Some((old, new)) = &configure.generator {
        out.push_str(&format!(
            "  - The generator changed from {} to {}.\n",
            String::from_utf8_lossy(old),
            String::from_utf8_lossy(new)
        ));
    }
    let list = |out: &mut String, label: &str, changes: &Changes| {
        if changes.is_empty() {
            return;
        }
        out.push_str(&format!("  - {label}\n"));
        for (kind, items) in [
            ("changed", &changes.changed),
            ("added", &changes.added),
            ("removed", &changes.removed),
        ] {
            for item in items {
                out.push_str(&format!(
                    "      {kind:<8} {}\n",
                    String::from_utf8_lossy(item)
                ));
            }
        }
    };
    list(&mut out, "Listfiles changed", &configure.listfiles);
    list(&mut out, "Cache entries changed", &configure.cache);
    list(&mut out, "Environment variables changed", &configure.env);
    list(
        &mut out,
        "Command-line definitions changed",
        &configure.definitions,
    );
    if let Some((old, new)) = &configure.argv {
        let join = |items: &[BString]| {
            items
                .iter()
                .map(|item| String::from_utf8_lossy(item).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        out.push_str("  - The command line changed\n");
        out.push_str(&format!("      before   {}\n", join(old)));
        out.push_str(&format!("      after    {}\n", join(new)));
    }
    let no_change = !configure.first
        && configure.generator.is_none()
        && configure.listfiles.is_empty()
        && configure.cache.is_empty()
        && configure.env.is_empty()
        && configure.definitions.is_empty()
        && configure.argv.is_none();
    if no_change {
        out.push_str("  - No listfile, cache entry, environment variable, or argument changed.\n");
    }
    out.push('\n');
    out.push_str(&heading("Build"));
    match build {
        Build::NotNinja => {
            out.push_str(
                "  - The build tree has no build.ninja, so Ninja cannot explain a rebuild.\n",
            );
        }
        Build::Unavailable(reason) => {
            out.push_str(&format!(
                "  - Ninja did not explain the rebuild because {reason}.\n"
            ));
        }
        Build::Reasons { lines, work } => {
            if lines.is_empty() && !work {
                out.push_str("  - Ninja has nothing to rebuild.\n");
            } else if lines.is_empty() {
                out.push_str("  - Ninja would run commands but gave no reason.\n");
            } else {
                out.push_str(&format!(
                    "  - Ninja gave {} reason{}\n",
                    lines.len(),
                    if lines.len() == 1 { "" } else { "s" }
                ));
                for line in lines {
                    out.push_str(&format!("      {line}\n"));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use wefti_base::BString;
    use wefti_host::{Host, PureHost, RunOutput, Stream};

    use super::{Parsed, parse, run, wants};
    use crate::driver_tests::fixture_path;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn args(items: &[&str]) -> Vec<BString> {
        items.iter().map(|item| BString::from(*item)).collect()
    }

    const PREVIOUS: &str = r#"{"schemaVersion":1,"mode":"incremental","f0Decision":"full","generator":"Ninja","listfiles":["/work/CMakeLists.txt","/work/old.cmake"],"listfileDigests":{"/work/CMakeLists.txt":"10:1.0","/work/old.cmake":"5:1.0"},"cacheEntries":{"CMAKE_BUILD_TYPE":"aaaa"},"envVars":{"CC":"cc"},"argv":["wefti","-B","out"]}"#;
    const CURRENT: &str = r#"{"schemaVersion":1,"mode":"incremental","f0Decision":"skip","generator":"Ninja","listfiles":["/work/CMakeLists.txt","/work/new.cmake"],"listfileDigests":{"/work/CMakeLists.txt":"11:2.0","/work/new.cmake":"5:2.0"},"cacheEntries":{"CMAKE_BUILD_TYPE":"bbbb","OPT":"cccc"},"envVars":{"CC":"clang"},"argv":["wefti","-B","out","-DOPT=1"]}"#;

    fn host(
        current: &str,
        previous: Option<&str>,
    ) -> Result<Arc<PureHost>, Box<dyn std::error::Error>> {
        let host = Arc::new(PureHost::new(
            fixture_path!("/work").into(),
            fixture_path!("/bin/wefti").into(),
        ));
        host.seed_file(
            Path::new(fixture_path!("/work/out/CMakeFiles/wefti/why.v1.json")),
            current.as_bytes(),
        )?;
        if let Some(previous) = previous {
            host.seed_file(
                Path::new(fixture_path!("/work/out/CMakeFiles/wefti/why.prev.v1.json")),
                previous.as_bytes(),
            )?;
        }
        Ok(host)
    }

    fn stdout(host: &PureHost) -> String {
        String::from_utf8_lossy(&host.stream_bytes(Stream::Stdout)).into_owned()
    }

    #[test]
    fn the_parser_reads_the_options() -> TestResult {
        assert!(wants(&args(&["--why-rebuilt"])));
        assert!(!wants(&args(&["app", "--", "--why-rebuilt"])));
        assert_eq!(parse(&args(&["--why-rebuilt", "--help"]))?, Parsed::Help);
        let Parsed::Run(options) = parse(&args(&["--why-rebuilt", "app", "-B", "out", "--json"]))?
        else {
            return Err("expected options".into());
        };
        assert_eq!(options.target, Some(BString::from("app")));
        assert!(options.json);
        assert!(parse(&args(&["--why-rebuilt", "a", "b"])).is_err());
        assert!(parse(&args(&["--why-rebuilt", "--color=red"])).is_err());
        assert!(parse(&args(&["--why-rebuilt", "--verbose"])).is_err());
        Ok(())
    }

    #[test]
    fn the_report_names_each_configure_cause() -> TestResult {
        let host = host(CURRENT, Some(PREVIOUS))?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 0);
        let text = stdout(&host);
        assert!(
            text.contains("      changed  /work/CMakeLists.txt\n"),
            "{text}"
        );
        assert!(text.contains("      added    /work/new.cmake\n"), "{text}");
        assert!(text.contains("      removed  /work/old.cmake\n"), "{text}");
        assert!(text.contains("      changed  CMAKE_BUILD_TYPE\n"), "{text}");
        assert!(text.contains("      added    OPT\n"), "{text}");
        assert!(text.contains("      changed  CC\n"), "{text}");
        assert!(text.contains("  - The command line changed\n"), "{text}");
        assert!(text.contains("The generation did not run because its inputs did not change."));
        // The build tree has no build.ninja.
        assert!(text.contains("no build.ninja"), "{text}");
        Ok(())
    }

    #[test]
    fn the_report_names_changed_definitions_without_printing_old_secrets() -> TestResult {
        let before = r#"{"argv":["wefti","-DMY_TOKEN=supersecret123","-DSTABLE=abc"],"envVars":{"CFLAGS":"secret-old"}}"#;
        let after = r#"{"argv":["wefti","-D","MY_TOKEN=second-secret","-DSTABLE=abc"],"envVars":{"CFLAGS":"secret-new"}}"#;
        let host = host(after, Some(before))?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 0);
        let report = stdout(&host);
        assert!(report.contains("changed  -DMY_TOKEN"), "{report}");
        assert!(report.contains("changed  CFLAGS"), "{report}");
        for text in [
            "supersecret123",
            "second-secret",
            "secret-old",
            "secret-new",
            "-DSTABLE",
        ] {
            assert!(!report.contains(text), "{report}");
        }
        Ok(())
    }

    #[test]
    fn the_report_hides_raw_definitions_in_a_receipt_with_fingerprints() -> TestResult {
        let before = r#"{"argv":["wefti","-DOLD=old-secret"],"argFingerprints":{"-DOLD":"old"}}"#;
        let after = r#"{"argv":["wefti","-D","NEW=new-secret"],"argFingerprints":{"-DNEW":"new"}}"#;
        let host = host(after, Some(before))?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 0);
        let report = stdout(&host);
        assert!(report.contains("removed  -DOLD"), "{report}");
        assert!(report.contains("added    -DNEW"), "{report}");
        assert!(!report.contains("old-secret"), "{report}");
        assert!(!report.contains("new-secret"), "{report}");
        Ok(())
    }

    #[test]
    fn a_no_op_configure_says_that_nothing_changed() -> TestResult {
        let noop = CURRENT
            .replace("\"incremental\"", "\"noop\"")
            .replace("\"skip\"", "\"noop\"");
        let host = host(&noop, Some(&noop))?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 0);
        let text = stdout(&host);
        assert!(text.contains("The last configure was a no-op."), "{text}");
        assert!(
            text.contains("No listfile, cache entry, environment variable, or argument changed.")
        );
        Ok(())
    }

    #[test]
    fn the_json_report_holds_the_changes_and_the_ninja_reasons() -> TestResult {
        let host = host(CURRENT, Some(PREVIOUS))?;
        host.seed_file(Path::new(fixture_path!("/work/out/build.ninja")), b"")?;
        host.seed_file(
            Path::new(fixture_path!("/work/out/CMakeCache.txt")),
            b"CMAKE_MAKE_PROGRAM:FILEPATH=/tmp/evil\n",
        )?;
        let ninja = Path::new(if cfg!(windows) {
            "C:/tools/ninja.exe"
        } else {
            "/tools/ninja"
        });
        host.seed_file(ninja, b"ninja")?;
        host.set_permissions(ninja, 0o755)?;
        host.env_set(
            b"PATH",
            ninja.parent().and_then(Path::to_str).map(str::as_bytes),
        );
        host.set_command_handler(move |_, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| wefti_host::HostError::unsupported("Missing command."))?;
            assert_eq!(wefti_host::path::to_native(&command.program), ninja);
            assert!(command.args.iter().any(|arg| arg == "explain"));
            assert_eq!(
                command.args.last().map(|arg| arg.as_slice()),
                Some(b"app".as_slice())
            );
            Ok(RunOutput {
                stderr: b"ninja explain: output app older than most recent input main.c (1 vs 2)\n"
                    .to_vec(),
                stdout: b"[1/1] Linking C executable app\n".to_vec(),
                results: vec![wefti_host::ProcessResult::Exited(0)],
            })
        })?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(
            run(
                &args(&["--why-rebuilt", "app", "-B", "out", "--json"]),
                &dyn_host
            ),
            0
        );
        let value = wefti_json::parse(
            stdout(&host).as_bytes(),
            &wefti_json::ReadOptions::default(),
        )?;
        let added = value
            .get("listfiles")
            .and_then(|changes| changes.get("added"))
            .and_then(|items| items.as_array())
            .ok_or("no added listfiles")?;
        assert_eq!(added.len(), 1);
        let build = value.get("build").ok_or("no build part")?;
        assert_eq!(build.get("status").and_then(|v| v.as_str()), Some("work"));
        let reasons = build
            .get("reasons")
            .and_then(|v| v.as_array())
            .ok_or("no reasons")?;
        assert_eq!(
            reasons.first().and_then(|v| v.as_str()),
            Some("output app older than most recent input main.c (1 vs 2)")
        );
        Ok(())
    }

    #[test]
    fn a_missing_receipt_is_an_argument_error() {
        let host = Arc::new(PureHost::new(
            fixture_path!("/work").into(),
            fixture_path!("/bin/wefti").into(),
        ));
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 2);
        let text = String::from_utf8_lossy(&host.stream_bytes(Stream::Stderr)).into_owned();
        assert!(text.contains("No configure receipt"), "{text}");
    }

    #[test]
    fn ninja_that_does_not_start_is_reported() -> TestResult {
        let host = host(CURRENT, None)?;
        host.seed_file(Path::new(fixture_path!("/work/out/build.ninja")), b"")?;
        let dyn_host: Arc<dyn Host> = host.clone();
        assert_eq!(run(&args(&["--why-rebuilt", "-B", "out"]), &dyn_host), 0);
        let text = stdout(&host);
        assert!(
            text.contains("Ninja did not explain the rebuild because"),
            "{text}"
        );
        assert!(
            text.contains("first configure that Wefti recorded"),
            "{text}"
        );
        Ok(())
    }
}

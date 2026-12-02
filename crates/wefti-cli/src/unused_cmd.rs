//! Run the Native persona's `wefti unused` subcommand.
//!
//! The command configures the project again in memory (overlay writes, denied
//! subprocesses), so it does not change the build tree. It reports found packages
//! that the project does not use, links that CMake proves redundant, and, with
//! `--only vars`, project-local variables that no code reads.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use jiff::tz::TimeZone;
use wefti_api::{
    ApiError, ConfigureRequest, ConfigureResult, ExplainRenderOptions, ProcessPolicy, Services,
    UnusedOptions, UnusedRenderOptions, WriteMode, render_unused_json, render_unused_sarif,
    render_unused_terminal, run_configure,
};
use wefti_base::BString;
use wefti_eval::FindTraceLevel;
use wefti_host::{
    FileKind, FileTime, Follow, Host, HostResult, ReadRange, Stream, SystemInfo, path,
};
use wefti_model::GeneratorKind;

use crate::{explain_cmd, resolve_cli_path};

const HELP: &str = "\
Usage: wefti unused [-B <build-dir>] [-S <source-dir>] [--only packages|links|vars]
                     [--include-optional] [--json] [--sarif] [--deny]
                     [--color=auto|always|never]

Find packages that the project does not use and links that CMake proves redundant.
The command configures the project again in memory. It does not change the build tree.

  -B <build-dir>       Read CMakeCache.txt from this directory. Default: current directory.
  -S <source-dir>      Evaluate this source directory when the build directory has
                       no CMakeCache.txt.
  --only <groups>      Report only these groups, separated by commas:
                       packages, links, vars. Default: packages,links.
  --include-optional   Also report optional packages that were not found.
  --json               Write one JSON report (schema wefti-unused-v1) to standard output.
  --sarif              Write a SARIF 2.1.0 log to standard output.
  --deny               Exit with status 1 when there are findings.
  --color=<mode>       Set terminal color. Default: auto.
  -h, --help           Show this help.

Exit status
  0  The analysis completed. Without --deny, findings do not change the status.
  1  The configure failed, or --deny is set and there are findings.
  2  Invalid arguments or an unavailable build or source directory.
";

/// Maximum size of one project listfile read for text references.
const READ_LIMIT: u64 = wefti_api::MAX_SOURCE_BYTES as u64;

/// Terminal color selection for analysis subcommands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ColorMode {
    /// Use color when the output is a terminal.
    #[default]
    Auto,
    /// Always use color.
    Always,
    /// Never use color or hyperlinks.
    Never,
}

impl ColorMode {
    /// Parse the value of `--color=<mode>`.
    pub(crate) fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"auto" => Some(Self::Auto),
            b"always" => Some(Self::Always),
            b"never" => Some(Self::Never),
            _ => None,
        }
    }

    /// Return whether to use color and hyperlinks on standard output.
    pub(crate) fn resolve(self, host: &dyn Host) -> (bool, bool) {
        let detected = ExplainRenderOptions::for_host(host, Stream::Stdout);
        match self {
            Self::Auto => (detected.color, detected.hyperlinks),
            Self::Always => (true, detected.hyperlinks),
            Self::Never => (false, false),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    build: Option<BString>,
    source: Option<BString>,
    packages: bool,
    links: bool,
    vars: bool,
    include_optional: bool,
    json: bool,
    sarif: bool,
    deny: bool,
    color: ColorMode,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

/// Return the value of an option given as `-X value`, `-Xvalue`, `--opt value`,
/// or `--opt=value`.
pub(crate) fn option_value<'a>(
    arg: &'a [u8],
    names: &[&[u8]],
    rest: &mut std::slice::Iter<'a, BString>,
) -> Option<Result<BString, String>> {
    for name in names {
        if arg == *name {
            let display = String::from_utf8_lossy(name).into_owned();
            return Some(
                rest.next()
                    .filter(|value| !value.is_empty())
                    .cloned()
                    .ok_or_else(|| format!("{display} needs a value.")),
            );
        }
        let Some(tail) = arg.strip_prefix(*name) else {
            continue;
        };
        let value = if name.starts_with(b"--") {
            tail.strip_prefix(b"=")
        } else {
            Some(tail)
        };
        if let Some(value) = value {
            let display = String::from_utf8_lossy(name).into_owned();
            return Some(if value.is_empty() {
                Err(format!("{display} needs a value."))
            } else {
                Ok(BString::from(value))
            });
        }
    }
    None
}

fn parse(args: &[BString]) -> Result<Invocation, String> {
    let mut options = Options {
        packages: true,
        links: true,
        ..Options::default()
    };
    let mut only: Option<Vec<BString>> = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let arg = arg.as_slice();
        match arg {
            b"-h" | b"--help" => return Ok(Invocation::Help),
            b"--include-optional" => options.include_optional = true,
            b"--json" => options.json = true,
            b"--sarif" => options.sarif = true,
            b"--deny" => options.deny = true,
            _ => {
                if let Some(value) = option_value(arg, &[b"-B"], &mut rest) {
                    options.build = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"-S"], &mut rest) {
                    options.source = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--only"], &mut rest) {
                    let value = value?;
                    only.get_or_insert_with(Vec::new).extend(
                        value
                            .split(|&byte| byte == b',')
                            .filter(|part| !part.is_empty())
                            .map(BString::from),
                    );
                } else if let Some(mode) = arg.strip_prefix(b"--color=") {
                    options.color = ColorMode::parse(mode).ok_or_else(|| {
                        format!(
                            "Unknown color mode {}. Use auto, always, or never.",
                            String::from_utf8_lossy(mode)
                        )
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
    if let Some(groups) = only {
        if groups.is_empty() {
            return Err("--only needs packages, links, or vars.".to_owned());
        }
        options.packages = false;
        options.links = false;
        for group in groups {
            match group.as_slice() {
                b"packages" => options.packages = true,
                b"links" => options.links = true,
                b"vars" => options.vars = true,
                other => {
                    return Err(format!(
                        "Unknown group {}. Use packages, links, or vars.",
                        String::from_utf8_lossy(other)
                    ));
                }
            }
        }
    }
    if options.json && options.sarif {
        return Err("--json and --sarif exclude each other.".to_owned());
    }
    Ok(Invocation::Run(options))
}

/// Build a read-only re-configure request for an analysis subcommand.
///
/// With a `CMakeCache.txt` in the build directory, reuse the explain request,
/// which seeds the cache. Otherwise, with `-S`, evaluate the source directory in
/// memory with an overlay build directory. `command` is the subcommand name,
/// such as `unused`, for error hints.
pub(crate) fn analysis_request(
    command: &str,
    build: Option<&BString>,
    source: Option<&BString>,
    argv0: Option<&BString>,
    host: &Arc<dyn Host>,
) -> Result<ConfigureRequest, String> {
    let build_dir = build.map_or_else(
        || host.initial_cwd(),
        |dir| resolve_cli_path(host.as_ref(), dir),
    );
    let has_cache = host
        .metadata(&build_dir.join("CMakeCache.txt"), Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File);
    let Some(source) = source.filter(|_| !has_cache) else {
        return explain_cmd::request_for(command, build, argv0, host, FindTraceLevel::Off);
    };
    let source = resolve_cli_path(host.as_ref(), source);
    let lists = source.join("CMakeLists.txt");
    if !host
        .metadata(&lists, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
    {
        return Err(format!("Cannot read {}.", lists.display()));
    }
    let (exe, cmake_root) = wefti_host::discover_cmake_root(host.as_ref(), argv0);
    let cmake_root = cmake_root.ok_or_else(|| {
        "Cannot find the CMake modules. Set WEFTI_VENDORED_DATA_ROOT to the CMake data directory."
            .to_owned()
    })?;
    let overlay_build = if build.is_some() {
        build_dir
    } else {
        source.join("build")
    };
    let configure_host = Arc::new(StderrHost {
        base: Arc::clone(host),
        exe,
    });
    Ok(
        ConfigureRequest::new(source, overlay_build, cmake_root, configure_host)
            .generator(GeneratorKind::Ninja)
            .write_mode(WriteMode::Overlay)
            .process_policy(ProcessPolicy::Deny),
    )
}

/// Run the configure of an analysis request and print the partial notice.
pub(crate) fn configure(
    host: &dyn Host,
    request: ConfigureRequest,
    command: &str,
) -> Result<ConfigureResult, i32> {
    match run_configure(request) {
        Ok(result) => {
            explain_cmd::report_partial(host, &result, false);
            Ok(result)
        }
        Err(err) => {
            let code = if matches!(err, ApiError::InvalidConfig { .. }) {
                2
            } else {
                1
            };
            Err(error(host, command, &err.to_string(), code))
        }
    }
}

/// Print an error message for an analysis subcommand and return `code`.
pub(crate) fn error(host: &dyn Host, command: &str, message: &str, code: i32) -> i32 {
    host.write_out(
        Stream::Stderr,
        format!("wefti {command}: {message}\n").as_bytes(),
    );
    code
}

/// Run `wefti unused` after the Native dispatcher consumes the subcommand name.
pub(crate) fn run(argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let options = match parse(args) {
        Ok(Invocation::Help) => {
            host.write_out(Stream::Stdout, HELP.as_bytes());
            return 0;
        }
        Ok(Invocation::Run(options)) => options,
        Err(message) => {
            return error(
                host.as_ref(),
                "unused",
                &format!("{message} Run wefti unused --help."),
                2,
            );
        }
    };
    let mut request = match analysis_request(
        "unused",
        options.build.as_ref(),
        options.source.as_ref(),
        argv0,
        &host,
    ) {
        Ok(request) => request,
        Err(message) => return error(host.as_ref(), "unused", &message, 2),
    };
    request.services = Services {
        track_usage: true,
        ..Services::default()
    };
    let result = match configure(host.as_ref(), request, "unused") {
        Ok(result) => result,
        Err(code) => return code,
    };
    let analysis = UnusedOptions {
        packages: options.packages,
        links: options.links,
        vars: options.vars,
        include_optional: options.include_optional,
        module_root: explain_cmd::module_root(host.as_ref(), argv0),
    };
    let mut read_source = |file: &[u8], limit: usize| {
        host.read(
            &path::to_native(file),
            ReadRange::Slice {
                offset: 0,
                len: Some(u64::try_from(limit).unwrap_or(READ_LIMIT).min(READ_LIMIT)),
            },
        )
        .ok()
    };
    let report = result.unused(&analysis, &mut read_source);
    if options.json {
        let mut json = render_unused_json(&report).to_vec();
        json.push(b'\n');
        host.write_out(Stream::Stdout, &json);
    } else if options.sarif {
        let mut sarif = render_unused_sarif(&report).to_vec();
        sarif.push(b'\n');
        host.write_out(Stream::Stdout, &sarif);
    } else {
        let (color, hyperlinks) = options.color.resolve(host.as_ref());
        let text = render_unused_terminal(&report, UnusedRenderOptions { color, hyperlinks });
        host.write_out(Stream::Stdout, text.as_bytes());
    }
    i32::from(options.deny && !report.findings.is_empty())
}

/// A host that sends configure output to standard error, so that standard output
/// holds only the report.
pub(crate) struct StderrHost {
    base: Arc<dyn Host>,
    exe: PathBuf,
}

impl Host for StderrHost {
    wefti_host::forward_host!(base, fs, env, process);

    fn registry_host_view(&self) -> Option<wefti_host::RegistryView> {
        self.base.registry_host_view()
    }

    fn registry_value(
        &self,
        root: wefti_host::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: wefti_host::RegistryView,
    ) -> HostResult<Option<BString>> {
        self.base.registry_value(root, subkey, name, view)
    }

    fn write_out(&self, _stream: Stream, bytes: &[u8]) {
        self.base.write_out(Stream::Stderr, bytes);
    }

    fn read_stdin(&self, limit: u64) -> HostResult<Vec<u8>> {
        self.base.read_stdin(limit)
    }

    fn is_terminal(&self, _stream: Stream) -> bool {
        self.base.is_terminal(Stream::Stderr)
    }

    fn terminal_width(&self, _stream: Stream) -> Option<usize> {
        self.base.terminal_width(Stream::Stderr)
    }

    fn now(&self) -> FileTime {
        self.base.now()
    }

    fn note_clock_content(&self) {
        self.base.note_clock_content();
    }

    fn monotonic(&self) -> Duration {
        self.base.monotonic()
    }

    fn sleep(&self, duration: Duration) {
        self.base.sleep(duration);
    }

    fn time_zone(&self) -> TimeZone {
        self.base.time_zone()
    }

    fn format_now(&self, format: &[u8], utc: bool) -> Option<wefti_base::BString> {
        self.base.format_now(format, utc)
    }

    fn current_exe(&self) -> HostResult<PathBuf> {
        Ok(self.exe.clone())
    }

    fn initial_cwd(&self) -> PathBuf {
        self.base.initial_cwd()
    }

    fn system(&self) -> SystemInfo {
        self.base.system()
    }

    fn effective_uid(&self) -> Option<u32> {
        self.base.effective_uid()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use wefti_base::ByteSlice;
    use wefti_host::PureHost;

    use super::*;

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        parse(&args.iter().copied().map(BString::from).collect::<Vec<_>>())
    }

    pub(crate) fn root() -> &'static Path {
        Path::new(if cfg!(windows) { "C:/" } else { "/" })
    }

    /// Seed a configured build directory `out` for the source directory `src`.
    pub(crate) fn configured_host(files: &[(&str, &str)]) -> Result<Arc<PureHost>, String> {
        let host = Arc::new(PureHost::new(root().to_owned(), root().join("bin/wefti")));
        for (file, text) in files {
            host.seed_file(&root().join(file), text.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        host.seed_file(&root().join("data/Modules/CMakeDetermineSystem.cmake"), b"")
            .map_err(|error| error.to_string())?;
        let source = path::from_native_cmake(&root().join("src"));
        let cache =
            format!("CMAKE_HOME_DIRECTORY:INTERNAL={source}\nCMAKE_GENERATOR:INTERNAL=Ninja\n");
        host.seed_file(&root().join("out/CMakeCache.txt"), cache.as_bytes())
            .map_err(|error| error.to_string())?;
        host.env_set(b"WEFTI_VENDORED_DATA_ROOT", Some(b"data"));
        Ok(host)
    }

    /// System variables that let a `LANGUAGES NONE` project configure in a `PureHost`.
    pub(crate) const PRELUDE: &str = "cmake_minimum_required(VERSION 4.5)\nset(CMAKE_SYSTEM Generic)\nset(CMAKE_SYSTEM_LOADED 1)\nset(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\nset(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n";

    pub(crate) fn run_args(host: &Arc<PureHost>, args: &[&str]) -> i32 {
        let shared: Arc<dyn Host> = host.clone();
        run(
            None,
            &args.iter().copied().map(BString::from).collect::<Vec<_>>(),
            shared,
        )
    }

    const LISTS: &str = r#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_SYSTEM Generic)
set(CMAKE_SYSTEM_LOADED 1)
set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)
set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)
project(UnusedCli LANGUAGES NONE)
find_package(Unused CONFIG PATHS /pkgs/unused NO_DEFAULT_PATH)
find_package(Used CONFIG PATHS /pkgs/used NO_DEFAULT_PATH)
find_package(Optional CONFIG QUIET PATHS /nowhere NO_DEFAULT_PATH)
add_library(core INTERFACE)
target_compile_definitions(core INTERFACE CORE=1)
add_library(empty INTERFACE)
add_library(app INTERFACE)
target_link_libraries(app INTERFACE Used::lib core core empty)
set(DEAD_VALUE 1)
"#;

    fn project() -> Result<Arc<PureHost>, String> {
        configured_host(&[
            ("src/CMakeLists.txt", LISTS),
            (
                "pkgs/unused/UnusedConfig.cmake",
                "add_library(Unused::lib INTERFACE IMPORTED)\n",
            ),
            (
                "pkgs/used/UsedConfig.cmake",
                "add_library(Used::lib INTERFACE IMPORTED)\n",
            ),
        ])
    }

    #[test]
    fn parses_groups_formats_and_flags() {
        assert_eq!(
            parse_args(&[
                "-Bout",
                "-S",
                "src",
                "--only=links,vars",
                "--include-optional",
                "--sarif",
                "--deny",
                "--color=never",
            ]),
            Ok(Invocation::Run(Options {
                build: Some("out".into()),
                source: Some("src".into()),
                packages: false,
                links: true,
                vars: true,
                include_optional: true,
                json: false,
                sarif: true,
                deny: true,
                color: ColorMode::Never,
            }))
        );
        assert_eq!(parse_args(&["-h"]), Ok(Invocation::Help));
        for args in [
            &["--only"][..],
            &["--only=bogus"],
            &["--only="],
            &["--json", "--sarif"],
            &["--color=sometimes"],
            &["-B"],
            &["--what"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn help_and_usage_errors_have_their_status() {
        let host = Arc::new(PureHost::default());
        assert_eq!(run_args(&host, &["--help"]), 0);
        assert!(
            host.stream_bytes(Stream::Stdout)
                .contains_str("Usage: wefti unused")
        );
        let host = Arc::new(PureHost::default());
        assert_eq!(run_args(&host, &["--bogus"]), 2);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .contains_str("Run wefti unused --help.")
        );
        let host = Arc::new(PureHost::default());
        assert_eq!(run_args(&host, &[]), 2);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .contains_str("No configured build directory")
        );
        let host = Arc::new(PureHost::default());
        host.seed_file(&host.initial_cwd().join("build/CMakeCache.txt"), b"")
            .expect("seed cache");
        assert_eq!(run_args(&host, &[]), 2);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .contains_str("Try `wefti unused ... -B build`.")
        );
    }

    #[test]
    fn terminal_report_lists_packages_and_links() -> Result<(), String> {
        let host = project()?;
        assert_eq!(run_args(&host, &["-B", "out", "--color=never"]), 0);
        let stdout = host.stream_bytes(Stream::Stdout).to_string();
        assert!(
            stdout.contains("CMakeLists.txt:7: unused package: find_package(Unused) has no effect that the project uses."),
            "{stdout}"
        );
        assert!(
            stdout.contains("duplicate link: app links core more than once"),
            "{stdout}"
        );
        assert!(
            stdout.contains("empty interface link: app links the INTERFACE library empty"),
            "{stdout}"
        );
        assert!(!stdout.contains("Used)"), "{stdout}");
        assert!(!stdout.contains("Optional"), "{stdout}");
        assert!(!stdout.contains("DEAD_VALUE"), "{stdout}");
        assert!(stdout.ends_with("3 findings.\n"), "{stdout}");
        assert!(!stdout.contains('\x1b'));
        Ok(())
    }

    #[test]
    fn json_report_honors_groups_and_optional_packages() -> Result<(), String> {
        let host = project()?;
        assert_eq!(
            run_args(
                &host,
                &[
                    "-B",
                    "out",
                    "--json",
                    "--only",
                    "packages,vars",
                    "--include-optional"
                ]
            ),
            0
        );
        let stdout = host.stream_bytes(Stream::Stdout);
        assert_eq!(stdout.split(|&byte| byte == b'\n').count(), 2);
        let value = wefti_json::parse(&stdout, &wefti_json::ReadOptions::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            value.get("schema").and_then(wefti_json::Value::as_str),
            Some("wefti-unused-v1")
        );
        let categories: Vec<_> = value
            .get("findings")
            .and_then(wefti_json::Value::as_array)
            .ok_or("findings")?
            .iter()
            .filter_map(|finding| {
                Some(format!(
                    "{}:{}",
                    finding.get("category")?.as_str()?,
                    finding.get("name")?.as_str()?
                ))
            })
            .collect();
        assert_eq!(
            categories,
            [
                "unused_package:Unused",
                "optional_not_found:Optional",
                "unused_variable:DEAD_VALUE"
            ]
        );
        Ok(())
    }

    #[test]
    fn sarif_and_deny_exit_status() -> Result<(), String> {
        let host = project()?;
        assert_eq!(run_args(&host, &["-B", "out", "--sarif", "--deny"]), 1);
        let stdout = host.stream_bytes(Stream::Stdout);
        let value = wefti_json::parse(&stdout, &wefti_json::ReadOptions::default())
            .map_err(|error| error.to_string())?;
        assert_eq!(
            value.get("version").and_then(wefti_json::Value::as_str),
            Some("2.1.0")
        );
        let results = value
            .get("runs")
            .and_then(wefti_json::Value::as_array)
            .and_then(|runs| runs.first())
            .and_then(|run| run.get("results"))
            .and_then(wefti_json::Value::as_array)
            .ok_or("results")?;
        assert_eq!(results.len(), 3);

        let lists = format!("{PRELUDE}project(Clean LANGUAGES NONE)\nadd_library(lib INTERFACE)\n");
        let clean = configured_host(&[("src/CMakeLists.txt", &lists)])?;
        assert_eq!(run_args(&clean, &["-B", "out", "--deny"]), 0);
        assert_eq!(
            clean.stream_bytes(Stream::Stdout),
            b"No unused items found.\n"
        );
        Ok(())
    }

    #[test]
    fn source_directory_runs_without_a_cache() -> Result<(), String> {
        let host = Arc::new(PureHost::new(root().to_owned(), root().join("bin/wefti")));
        let lists = format!(
            "{PRELUDE}project(Direct LANGUAGES NONE)\nmessage(STATUS \"hello\")\nadd_library(a INTERFACE)\nadd_library(b INTERFACE)\ntarget_compile_options(b INTERFACE -w)\ntarget_link_libraries(a INTERFACE b b)\n"
        );
        host.seed_file(&root().join("proj/CMakeLists.txt"), lists.as_bytes())
            .map_err(|error| error.to_string())?;
        host.seed_file(&root().join("data/Modules/CMakeDetermineSystem.cmake"), b"")
            .map_err(|error| error.to_string())?;
        host.env_set(b"WEFTI_VENDORED_DATA_ROOT", Some(b"data"));
        assert_eq!(run_args(&host, &["-S", "proj", "--json"]), 0);
        let stdout = host.stream_bytes(Stream::Stdout);
        assert!(stdout.starts_with(b"{"), "{}", stdout.as_bstr());
        assert!(stdout.contains_str("\"duplicate_link\""));
        assert!(host.stream_bytes(Stream::Stderr).contains_str("hello"));
        assert!(
            host.metadata(&root().join("proj/build/CMakeCache.txt"), Follow::Yes)
                .is_err(),
            "the analysis must not write the build tree"
        );
        Ok(())
    }
}

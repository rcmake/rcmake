//! Run the Native persona's `rcmake graph` subcommand.
//!
//! The command configures the project again in memory (overlay writes, denied
//! subprocesses) and prints the target dependency graph as a tree, Graphviz DOT,
//! Mermaid, or JSON.

#![forbid(unsafe_code)]

use std::sync::Arc;

use rcmake_api::{
    GraphOptions, GraphRenderOptions, HeaderSource, Services, render_graph_dot, render_graph_json,
    render_graph_mermaid, render_graph_tree,
};
use rcmake_base::BString;
use rcmake_host::{FileKind, Follow, Host, ReadRange, Stream, WriteMode, path};

use crate::resolve_cli_path;
use crate::unused_cmd::{ColorMode, analysis_request, configure, error, option_value};

const HELP: &str = "\
Usage: rcmake graph [-B <build-dir>] [-S <source-dir>] [--target <name>] [--reverse]
                    [--format tree|dot|mermaid|json] [--config <cfg>]
                    [--no-external] [--highlight-public-bloat] [--check-headers]
                    [--cycles-only] [--depth <N>] [-o <file>]
                    [--color=auto|always|never]

Show the target dependency graph of a configured project.
The command configures the project again in memory. It does not change the build tree.

  -B <build-dir>            Read CMakeCache.txt from this directory. Default: current directory.
  -S <source-dir>           Evaluate this source directory when the build directory has
                            no CMakeCache.txt.
  --target <name>           Show this target and its dependencies.
  --reverse                 Show the targets that depend on the target instead.
  --format <format>         Output format: tree, dot, mermaid, or json. Default: tree.
  --config <cfg>            Show the dependencies of this configuration.
  --no-external             Omit IMPORTED targets and external libraries.
  --highlight-public-bloat  Mark PUBLIC links that could be PRIVATE.
  --check-headers           Also read public headers to find PUBLIC links that no
                            public header uses.
  --cycles-only             Show only the targets of dependency cycles.
  --depth <N>               Show at most N levels of dependencies.
  -o <file>                 Write the output to this file instead of standard output.
  --color=<mode>            Set terminal color. Default: auto.
  -h, --help                Show this help.

Exit status
  0  The graph was written.
  1  The configure failed, or the target or configuration is unknown.
  2  Invalid arguments or an unavailable build or source directory.
";

/// Maximum size of the rendered graph.
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Format {
    #[default]
    Tree,
    Dot,
    Mermaid,
    Json,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    build: Option<BString>,
    source: Option<BString>,
    target: Option<BString>,
    reverse: bool,
    format: Format,
    config: Option<BString>,
    no_external: bool,
    highlight_public_bloat: bool,
    check_headers: bool,
    cycles_only: bool,
    depth: Option<usize>,
    output: Option<BString>,
    color: ColorMode,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

fn parse(args: &[BString]) -> Result<Invocation, String> {
    let mut options = Options::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let arg = arg.as_slice();
        match arg {
            b"-h" | b"--help" => return Ok(Invocation::Help),
            b"--reverse" => options.reverse = true,
            b"--no-external" => options.no_external = true,
            b"--highlight-public-bloat" => options.highlight_public_bloat = true,
            b"--check-headers" => options.check_headers = true,
            b"--cycles-only" => options.cycles_only = true,
            _ => {
                if let Some(value) = option_value(arg, &[b"-B"], &mut rest) {
                    options.build = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"-S"], &mut rest) {
                    options.source = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"-o"], &mut rest) {
                    options.output = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--target"], &mut rest) {
                    options.target = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--config"], &mut rest) {
                    options.config = Some(value?);
                } else if let Some(value) = option_value(arg, &[b"--format"], &mut rest) {
                    options.format = match value?.as_slice() {
                        b"tree" => Format::Tree,
                        b"dot" => Format::Dot,
                        b"mermaid" => Format::Mermaid,
                        b"json" => Format::Json,
                        other => {
                            return Err(format!(
                                "Unknown format {}. Use tree, dot, mermaid, or json.",
                                String::from_utf8_lossy(other)
                            ));
                        }
                    };
                } else if let Some(value) = option_value(arg, &[b"--depth"], &mut rest) {
                    let value = value?;
                    let depth = core::str::from_utf8(&value)
                        .ok()
                        .and_then(|text| text.parse::<usize>().ok())
                        .ok_or_else(|| {
                            format!(
                                "--depth needs a number, not {}.",
                                String::from_utf8_lossy(&value)
                            )
                        })?;
                    options.depth = Some(depth);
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
    if options.reverse && options.target.is_none() {
        return Err("--reverse needs --target <name>.".to_owned());
    }
    Ok(Invocation::Run(options))
}

/// Header reads through the host, for `--check-headers`.
struct HostHeaders<'a>(&'a dyn Host);

impl HeaderSource for HostHeaders<'_> {
    fn read(&mut self, file: &[u8], limit: usize) -> Option<Vec<u8>> {
        self.0
            .read(
                &path::to_native(file),
                ReadRange::Slice {
                    offset: 0,
                    len: Some(u64::try_from(limit).unwrap_or(u64::MAX)),
                },
            )
            .ok()
    }

    fn exists(&mut self, file: &[u8]) -> bool {
        self.0
            .metadata(&path::to_native(file), Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    }
}

/// Run `rcmake graph` after the Native dispatcher consumes the subcommand name.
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
                "graph",
                &format!("{message} Run rcmake graph --help."),
                2,
            );
        }
    };
    let mut request = match analysis_request(
        "graph",
        options.build.as_ref(),
        options.source.as_ref(),
        argv0,
        &host,
    ) {
        Ok(request) => request,
        Err(message) => return error(host.as_ref(), "graph", &message, 2),
    };
    request.services = Services::default();
    let result = match configure(host.as_ref(), request, "graph") {
        Ok(result) => result,
        Err(code) => return code,
    };
    let graph_options = GraphOptions {
        target: options.target.clone(),
        reverse: options.reverse,
        config: options.config.clone(),
        no_external: options.no_external,
        cycles_only: options.cycles_only,
        depth: options.depth,
        check_headers: options.check_headers,
    };
    let graph = match result.dependency_graph(&graph_options, &mut HostHeaders(host.as_ref())) {
        Ok(graph) => graph,
        Err(err) => return error(host.as_ref(), "graph", &err.to_string(), 1),
    };
    let (color, _) = if options.output.is_some() {
        (false, false)
    } else {
        options.color.resolve(host.as_ref())
    };
    let render = GraphRenderOptions {
        color,
        highlight_public_bloat: options.highlight_public_bloat,
        depth: options.depth,
    };
    let mut bytes = match options.format {
        Format::Tree => render_graph_tree(&graph, render).into_bytes(),
        Format::Dot => render_graph_dot(&graph, render).into_bytes(),
        Format::Mermaid => render_graph_mermaid(&graph, render).into_bytes(),
        Format::Json => {
            let mut json = render_graph_json(&graph).to_vec();
            json.push(b'\n');
            json
        }
    };
    if bytes.len() > MAX_OUTPUT_BYTES {
        return error(
            host.as_ref(),
            "graph",
            "The graph is larger than 64 MiB. Use --target, --depth, or --no-external.",
            1,
        );
    }
    match &options.output {
        Some(file) => {
            let target = resolve_cli_path(host.as_ref(), file);
            if let Err(err) = host.write(&target, &bytes, WriteMode::Truncate) {
                return error(
                    host.as_ref(),
                    "graph",
                    &format!("Cannot write {}. {err}", target.display()),
                    1,
                );
            }
        }
        None => {
            if bytes.is_empty() {
                bytes.push(b'\n');
            }
            host.write_out(Stream::Stdout, &bytes);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use rcmake_base::ByteSlice;
    use rcmake_host::PureHost;

    use super::*;
    use crate::unused_cmd::tests::{PRELUDE, configured_host, root};

    fn parse_args(args: &[&str]) -> Result<Invocation, String> {
        parse(&args.iter().copied().map(BString::from).collect::<Vec<_>>())
    }

    fn run_args(host: &Arc<PureHost>, args: &[&str]) -> i32 {
        let shared: Arc<dyn Host> = host.clone();
        run(
            None,
            &args.iter().copied().map(BString::from).collect::<Vec<_>>(),
            shared,
        )
    }

    const LISTS: &str = r#"project(GraphCli LANGUAGES NONE)
add_library(base INTERFACE)
add_library(mid INTERFACE)
add_library(top INTERFACE)
add_library(Ext::lib INTERFACE IMPORTED)
target_link_libraries(mid INTERFACE base Ext::lib)
target_link_libraries(top INTERFACE mid)
add_library(loop_a INTERFACE)
add_library(loop_b INTERFACE)
target_link_libraries(loop_a INTERFACE loop_b)
target_link_libraries(loop_b INTERFACE loop_a)
"#;

    fn project() -> Result<Arc<PureHost>, String> {
        configured_host(&[("src/CMakeLists.txt", &format!("{PRELUDE}{LISTS}"))])
    }

    #[test]
    fn parses_every_option() {
        assert_eq!(
            parse_args(&[
                "-Bout",
                "-S",
                "src",
                "--target=top",
                "--reverse",
                "--format",
                "mermaid",
                "--config=Debug",
                "--no-external",
                "--highlight-public-bloat",
                "--check-headers",
                "--cycles-only",
                "--depth=2",
                "-o",
                "graph.mmd",
                "--color=always",
            ]),
            Ok(Invocation::Run(Options {
                build: Some("out".into()),
                source: Some("src".into()),
                target: Some("top".into()),
                reverse: true,
                format: Format::Mermaid,
                config: Some("Debug".into()),
                no_external: true,
                highlight_public_bloat: true,
                check_headers: true,
                cycles_only: true,
                depth: Some(2),
                output: Some("graph.mmd".into()),
                color: ColorMode::Always,
            }))
        );
        for args in [
            &["--format=svg"][..],
            &["--depth=-1"],
            &["--depth"],
            &["--reverse"],
            &["--color=x"],
            &["extra"],
        ] {
            assert!(parse_args(args).is_err(), "{args:?}");
        }
        assert_eq!(parse_args(&["--help"]), Ok(Invocation::Help));
    }

    #[test]
    fn tree_output_has_targets_cycles_and_deepest_chain() -> Result<(), String> {
        let host = project()?;
        assert_eq!(run_args(&host, &["-B", "out", "--color=never"]), 0);
        let stdout = host.stream_bytes(Stream::Stdout).to_string();
        assert!(
            stdout.contains("top (interface library)\n└── mid (INTERFACE, interface library)\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("├── Ext::lib (INTERFACE, imported interface library)"),
            "{stdout}"
        );
        assert!(stdout.contains("Cycles: 1 (1 illegal)"), "{stdout}");
        assert!(stdout.contains("loop_a <-> loop_b  (illegal)"), "{stdout}");
        assert!(
            stdout.contains("Deepest chain (2): top -> mid -> "),
            "{stdout}"
        );
        Ok(())
    }

    #[test]
    fn target_reverse_depth_and_external_filters() -> Result<(), String> {
        let host = project()?;
        assert_eq!(
            run_args(
                &host,
                &[
                    "-B",
                    "out",
                    "--target",
                    "base",
                    "--reverse",
                    "--format=json"
                ]
            ),
            0
        );
        let value = rcmake_json::parse(
            &host.stream_bytes(Stream::Stdout),
            &rcmake_json::ReadOptions::default(),
        )
        .map_err(|error| error.to_string())?;
        let names: Vec<_> = value
            .get("nodes")
            .and_then(rcmake_json::Value::as_array)
            .ok_or("nodes")?
            .iter()
            .filter_map(|node| node.get("name")?.as_str().map(str::to_owned))
            .collect();
        assert_eq!(names, ["base", "mid", "top"]);

        let host = project()?;
        assert_eq!(
            run_args(
                &host,
                &[
                    "-B",
                    "out",
                    "--target=top",
                    "--depth=1",
                    "--no-external",
                    "--format=dot"
                ]
            ),
            0
        );
        let stdout = host.stream_bytes(Stream::Stdout).to_string();
        assert!(stdout.starts_with("digraph \"rcmake\" {"), "{stdout}");
        assert!(stdout.contains("label=\"mid\""), "{stdout}");
        assert!(!stdout.contains("label=\"base\""), "{stdout}");
        assert!(!stdout.contains("Ext::lib"), "{stdout}");
        assert!(stdout.contains("style=dashed"), "{stdout}");
        Ok(())
    }

    #[test]
    fn cycles_only_mermaid_written_to_a_file() -> Result<(), String> {
        let host = project()?;
        assert_eq!(
            run_args(
                &host,
                &[
                    "-B",
                    "out",
                    "--cycles-only",
                    "--format",
                    "mermaid",
                    "-o",
                    "/out/graph.mmd"
                ]
            ),
            0
        );
        assert!(host.stream_bytes(Stream::Stdout).is_empty());
        let written = host
            .read(
                &root().join("out/graph.mmd"),
                ReadRange::All { limit: 1 << 20 },
            )
            .map_err(|error| error.to_string())?;
        let text = written.to_str_lossy();
        assert!(text.starts_with("flowchart LR\n"), "{text}");
        assert!(text.contains("[\"loop_a\"]"), "{text}");
        assert!(!text.contains("\"top\""), "{text}");
        Ok(())
    }

    #[test]
    fn unknown_target_and_configuration_fail() -> Result<(), String> {
        let host = project()?;
        assert_eq!(run_args(&host, &["-B", "out", "--target", "mdi"]), 1);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .contains_str("rcmake graph: No target named mdi.")
        );
        let host = project()?;
        assert_eq!(run_args(&host, &["-B", "out", "--config", "Nope"]), 1);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .contains_str("Configuration Nope is not available.")
        );
        let host = Arc::new(PureHost::default());
        assert_eq!(run_args(&host, &["--bogus"]), 2);
        assert_eq!(run_args(&host, &["--help"]), 0);
        assert!(
            host.stream_bytes(Stream::Stdout)
                .contains_str("Usage: rcmake graph")
        );
        Ok(())
    }
}

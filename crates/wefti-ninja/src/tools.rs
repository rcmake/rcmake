// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use wefti_host::{Host, Stream};
use wefti_json::{Value, write_compact};

use crate::build_log::BuildLog;
use crate::dirty::{self, Logs};
use crate::eval::shell_quote;
use crate::graph::{EdgeId, Manifest, NodeId, normalize};
use crate::{NinjaError, invalid, parse_manifest, remove_optional, run};

/// Run a Ninja maintenance or inspection tool.
///
/// The available tools are `clean`, `targets`, `commands`, `compdb`, `restat`,
/// `recompact`, `cleandead`, `deps`, `query`, and `inputs`.
///
/// # Errors
///
/// Returns an error if the tool name, arguments, or build state are invalid.
pub fn run_tool(
    dir: &Path,
    manifest: Option<&Path>,
    tool: &str,
    args: &[String],
    host: &dyn Host,
) -> Result<i32, NinjaError> {
    let dir = host.initial_cwd().join(dir);
    let mutating = matches!(tool, "clean" | "restat" | "recompact" | "cleandead");
    let _guard = if mutating {
        run::lock(host, &dir, matches!(tool, "restat" | "recompact"))?
    } else {
        None
    };
    let mut graph = parse_manifest(&dir, manifest, host)?;
    if matches!(tool, "clean" | "cleandead" | "recompact") {
        load_clean_dyndeps(host, &mut graph)?;
    }
    let mut text = String::new();
    match tool {
        "clean" => clean(host, &graph, args, &mut text)?,
        "targets" => targets(&graph, args, &mut text)?,
        "commands" => commands(&graph, args, &mut text)?,
        "compdb" => {
            let database = compdb(&graph, args)?;
            host.write_out(Stream::Stdout, &write_compact(&database));
            host.write_out(Stream::Stdout, b"\n");
        }
        "restat" => {
            let paths = args.iter().map(PathBuf::from).collect::<Vec<_>>();
            restat(host, &graph.dir, &graph.builddir, &paths, graph.windows)?;
        }
        "recompact" => {
            let mut logs = Logs::load(host, &graph.builddir)?;
            let keep = |path: &str| {
                graph
                    .lookup(path)
                    .and_then(|node| graph.producer(node))
                    .is_some()
            };
            logs.deps.recompact(keep)?;
            host.create_dir_all(&graph.builddir)?;
            logs.deps.write(host, &graph.builddir, keep)?;
            logs.build.write(host, &graph.builddir)?;
        }
        "cleandead" => {
            let mut log = BuildLog::load(host, &graph.builddir)?;
            let mut count = 0;
            let used = graph
                .edges
                .iter()
                .flat_map(|edge| {
                    edge.outputs()
                        .chain(edge.inputs())
                        .chain(edge.order_only.iter().copied())
                        .chain(edge.validations.iter().copied())
                        .chain(edge.dyndep)
                })
                .collect::<HashSet<_>>();
            let canonical_dir = host.canonicalize_fresh(&dir)?;
            let old = std::mem::take(&mut log.entries);
            for (path, entry) in old {
                if graph.lookup(&path).is_some_and(|node| used.contains(&node)) {
                    log.entries.insert(path, entry);
                } else if let Some(path) =
                    contained_output(host, &canonical_dir, &path, graph.windows)?
                {
                    count += usize::from(remove_optional(host, &path)?);
                } else {
                    log.entries.insert(path, entry);
                }
            }
            host.create_dir_all(&graph.builddir)?;
            log.write(host, &graph.builddir)?;
            let _ = writeln!(text, "Cleaning... {count} files.");
        }
        "deps" => deps(host, &graph, args, &mut text)?,
        "query" => query(&graph, args, &mut text)?,
        "inputs" => inputs(&graph, args, &mut text)?,
        _ => return Err(invalid(format!("Unknown Ninja tool '{tool}'"))),
    }
    if !text.is_empty() {
        host.write_out(Stream::Stdout, text.as_bytes());
    }
    Ok(0)
}

/// Update Ninja build-log timestamps to match the specified outputs.
///
/// Paths resolve from `build_dir`. An empty path list selects every logged output.
/// The function leaves the log format and command hashes intact.
///
/// # Errors
///
/// Returns an error if the build directory cannot be locked or a file operation fails.
pub fn restat_paths(
    host: &dyn Host,
    build_dir: &Path,
    paths: &[PathBuf],
) -> Result<(), NinjaError> {
    let dir = host.initial_cwd().join(build_dir);
    let _guard = run::lock(host, &dir, true)?;
    restat(
        host,
        &dir,
        &dir,
        paths,
        host.system().sysname.as_slice() == b"Windows",
    )
}

fn contained_output(
    host: &dyn Host,
    dir: &Path,
    path: &str,
    windows: bool,
) -> Result<Option<PathBuf>, NinjaError> {
    let raw = if windows {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    };
    let path = Path::new(&raw);
    if (windows && raw.contains(':'))
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Ok(None);
    }
    let Some(name) = path.file_name() else {
        return Ok(None);
    };
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    match host.canonicalize_fresh(&dir.join(parent)) {
        Ok(parent) if parent.starts_with(dir) => Ok(Some(parent.join(name))),
        Ok(_) => Ok(None),
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn restat(
    host: &dyn Host,
    dir: &Path,
    log_dir: &Path,
    paths: &[PathBuf],
    windows: bool,
) -> Result<(), NinjaError> {
    let mut log = BuildLog::load(host, log_dir)?;
    let paths = paths
        .iter()
        .filter_map(|path| path.to_str())
        .flat_map(|path| {
            let absolute = dir.join(path);
            let relative = absolute
                .strip_prefix(dir)
                .ok()
                .and_then(Path::to_str)
                .unwrap_or(path);
            [normalize(relative, windows), normalize(path, windows)]
        })
        .collect::<HashSet<_>>();
    for (path, entry) in &mut log.entries {
        if paths.is_empty() || paths.contains(path) {
            let mtime = dirty::mtime(host, &dir.join(path), windows)?.unwrap_or(0);
            log.changed |= entry.mtime != mtime;
            entry.mtime = mtime;
        }
    }
    if log.changed {
        log.write(host, log_dir)?;
    }
    Ok(())
}

fn target_nodes(graph: &Manifest, names: &[String]) -> Result<Vec<NodeId>, NinjaError> {
    if names.is_empty() {
        return Ok(graph.roots());
    }
    names
        .iter()
        .map(|name| {
            graph
                .lookup(name)
                .ok_or_else(|| invalid(format!("Unknown target '{name}'")))
        })
        .collect()
}

fn walk(graph: &Manifest, nodes: &[NodeId]) -> Result<Vec<EdgeId>, NinjaError> {
    let mut edges = Vec::new();
    let mut active = HashSet::new();
    let mut done = HashSet::new();
    let mut stack = nodes
        .iter()
        .rev()
        .filter_map(|&node| graph.producer(node))
        .map(|id| (id, false))
        .collect::<Vec<_>>();
    while let Some((id, finish)) = stack.pop() {
        if finish {
            active.remove(&id);
            done.insert(id);
            edges.push(id);
        } else if !done.contains(&id) {
            let edge = graph.edges.get(id).ok_or_else(|| invalid("Unknown edge"))?;
            if !active.insert(id) {
                return Err(invalid("Dependency cycle in selected targets"));
            }
            stack.push((id, true));
            let deps = edge
                .inputs()
                .chain(edge.order_only.iter().copied())
                .filter_map(|node| graph.producer(node))
                .collect::<Vec<_>>();
            stack.extend(deps.into_iter().rev().map(|dep| (dep, false)));
        }
    }
    Ok(edges)
}

fn load_clean_dyndeps(host: &dyn Host, graph: &mut Manifest) -> Result<(), NinjaError> {
    let mut files = BTreeMap::<_, Vec<_>>::new();
    for (id, edge) in graph.edges.iter().enumerate() {
        if let Some(file) = edge.dyndep {
            files.entry(file).or_default().push(id);
        }
    }
    for (file, edges) in files {
        let path = graph.dir.join(graph.path(file));
        if dirty::mtime(host, &path, graph.windows)?.is_some() {
            crate::dyndep::load(graph, file, &edges, host)?;
        }
    }
    Ok(())
}

fn clean(
    host: &dyn Host,
    graph: &Manifest,
    args: &[String],
    text: &mut String,
) -> Result<(), NinjaError> {
    let mut generators = false;
    let mut rules = false;
    let mut names = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-g" => generators = true,
            "-r" => rules = true,
            flag if flag.starts_with('-') => {
                return Err(invalid(format!("Unknown clean option '{flag}'")));
            }
            _ => names.push(arg.clone()),
        }
    }
    let edges = if names.is_empty() || rules {
        (0..graph.edges.len()).collect()
    } else {
        walk(graph, &target_nodes(graph, &names)?)?
    };
    let mut count = 0;
    for id in edges {
        let Some(edge) = graph.edges.get(id) else {
            continue;
        };
        if edge.rule.is_none() || (rules && !names.iter().any(|name| name == graph.rule_name(edge)))
        {
            continue;
        }
        if !generators && names.is_empty() && !graph.binding(edge, "generator", false)?.is_empty() {
            continue;
        }
        for node in edge.outputs() {
            count += usize::from(remove_optional(host, &graph.dir.join(graph.path(node)))?);
        }
        for key in ["depfile", "rspfile"] {
            let path = graph.binding(edge, key, false)?;
            if !path.is_empty() {
                count += usize::from(remove_optional(host, &graph.dir.join(path))?);
            }
        }
    }
    let _ = writeln!(text, "Cleaning... {count} files.");
    Ok(())
}

fn targets(graph: &Manifest, args: &[String], text: &mut String) -> Result<(), NinjaError> {
    let format = args.first().map_or("depth", String::as_str);
    match format {
        "all" | "rule" => {
            let rule = args.get(1);
            if format == "rule" && rule.is_none() {
                for node in graph.nodes.iter().filter(|node| node.producer.is_none()) {
                    let _ = writeln!(text, "{}", node.path);
                }
            } else {
                for edge in &graph.edges {
                    let name = graph.rule_name(edge);
                    if format == "all" || rule.is_some_and(|rule| rule == name) {
                        for node in edge.outputs() {
                            if format == "all" {
                                let _ = writeln!(text, "{}: {name}", graph.path(node));
                            } else {
                                let _ = writeln!(text, "{}", graph.path(node));
                            }
                        }
                    }
                }
            }
        }
        "depth" => {
            let depth = args
                .get(1)
                .map_or(Ok(1), |depth| depth.parse::<usize>())
                .map_err(|_| invalid("Invalid target depth"))?;
            let depth = if depth == 0 { usize::MAX } else { depth };
            let mut stack = graph
                .root_nodes()
                .into_iter()
                .rev()
                .map(|node| (node, 0))
                .collect::<Vec<_>>();
            let mut seen = HashSet::new();
            while let Some((node, level)) = stack.pop() {
                if !seen.insert(node) {
                    continue;
                }
                let _ = write!(text, "{}{}", "  ".repeat(level.min(64)), graph.path(node));
                if let Some(edge) = graph.producer(node).and_then(|id| graph.edges.get(id)) {
                    let _ = write!(text, ": {}", graph.rule_name(edge));
                    if level + 1 < depth {
                        let inputs = edge
                            .inputs()
                            .chain(edge.order_only.iter().copied())
                            .collect::<Vec<_>>();
                        stack.extend(inputs.into_iter().rev().map(|node| (node, level + 1)));
                    }
                }
                text.push('\n');
            }
        }
        _ => return Err(invalid(format!("Unknown targets mode '{format}'"))),
    }
    Ok(())
}

fn commands(graph: &Manifest, args: &[String], text: &mut String) -> Result<(), NinjaError> {
    let single = args.first().is_some_and(|arg| arg == "-s");
    let names = if single {
        args.get(1..).unwrap_or_default()
    } else {
        args
    };
    let nodes = target_nodes(graph, names)?;
    let edges = if single {
        nodes
            .iter()
            .filter_map(|&node| graph.producer(node))
            .collect()
    } else {
        walk(graph, &nodes)?
    };
    for id in edges {
        if let Some(edge) = graph.edges.get(id).filter(|edge| edge.rule.is_some()) {
            let _ = writeln!(text, "{}", graph.binding(edge, "command", true)?);
        }
    }
    Ok(())
}

fn compdb(graph: &Manifest, args: &[String]) -> Result<Value, NinjaError> {
    let expand = args.iter().any(|arg| arg == "-x");
    let rules = args
        .iter()
        .filter(|arg| arg.as_str() != "-x")
        .collect::<HashSet<_>>();
    let mut result = Vec::new();
    for edge in &graph.edges {
        if edge.rule.is_none()
            || (!rules.is_empty()
                && !rules
                    .iter()
                    .any(|rule| rule.as_str() == graph.rule_name(edge)))
        {
            continue;
        }
        let (Some(&input), Some(&output)) = (edge.explicit_in.first(), edge.explicit_out.first())
        else {
            continue;
        };
        let mut command = graph.binding(edge, "command", true)?;
        if expand {
            let path = graph.binding(edge, "rspfile", true)?;
            if !path.is_empty() {
                let content = graph
                    .binding(edge, "rspfile_content", true)?
                    .replace('\n', " ");
                command = command.replace(&format!("@{path}"), &content);
            }
        }
        result.push(Value::object_from([
            (
                "directory",
                Value::string(graph.dir.to_string_lossy().as_ref()),
            ),
            ("command", Value::string(command)),
            ("file", Value::string(graph.path(input))),
            ("output", Value::string(graph.path(output))),
        ]));
    }
    Ok(Value::Array(result))
}

fn deps(
    host: &dyn Host,
    graph: &Manifest,
    args: &[String],
    text: &mut String,
) -> Result<(), NinjaError> {
    let logs = Logs::load(host, &graph.builddir)?;
    let targets = if args.is_empty() {
        logs.deps
            .outputs()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>()
    } else {
        args.iter()
            .map(|path| normalize(path, graph.windows))
            .collect()
    };
    for target in targets {
        if let Some(entry) = logs.deps.get(&target) {
            let time = dirty::mtime(host, &graph.dir.join(&target), graph.windows)?;
            let status = if time.is_some_and(|time| time <= entry.mtime) {
                "VALID"
            } else {
                "STALE"
            };
            let _ = writeln!(
                text,
                "{target}: #deps {}, deps mtime {} ({status})",
                entry.inputs.len(),
                entry.mtime
            );
            for &node in &entry.inputs {
                let _ = writeln!(text, "    {}", logs.deps.path(node));
            }
            text.push('\n');
        } else {
            let _ = writeln!(text, "{target}: deps not found");
        }
    }
    Ok(())
}

fn query(graph: &Manifest, args: &[String], text: &mut String) -> Result<(), NinjaError> {
    for node in target_nodes(graph, args)? {
        let _ = writeln!(text, "{}:", graph.path(node));
        if let Some(edge) = graph.producer(node).and_then(|id| graph.edges.get(id)) {
            let _ = writeln!(text, "  input: {}", graph.rule_name(edge));
            for (prefix, group) in [
                ("", &edge.explicit_in),
                ("| ", &edge.implicit_in),
                ("|| ", &edge.order_only),
            ] {
                for &source in group {
                    let _ = writeln!(text, "    {prefix}{}", graph.path(source));
                }
            }
        }
        if let Some(edge) = graph.producer(node).and_then(|id| graph.edges.get(id))
            && !edge.validations.is_empty()
        {
            text.push_str("  validations:\n");
            for &validation in &edge.validations {
                let _ = writeln!(text, "    {}", graph.path(validation));
            }
        }
        text.push_str("  outputs:\n");
        for edge in &graph.edges {
            if edge
                .inputs()
                .chain(edge.order_only.iter().copied())
                .any(|input| input == node)
            {
                for output in edge.outputs() {
                    let _ = writeln!(text, "    {}", graph.path(output));
                }
            }
        }
        let mut heading = false;
        for edge in &graph.edges {
            if edge.validations.contains(&node) {
                if !heading {
                    text.push_str("  validation for:\n");
                    heading = true;
                }
                for output in edge.outputs() {
                    let _ = writeln!(text, "    {}", graph.path(output));
                }
            }
        }
    }
    Ok(())
}

fn inputs(graph: &Manifest, args: &[String], text: &mut String) -> Result<(), NinjaError> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        text.push_str("Usage: ninja -t inputs [-0] [-d] [-E] [targets]\n");
        return Ok(());
    }
    let mut delimiter = '\n';
    let mut dependency_order = false;
    let mut escape = true;
    let mut names = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-0" | "--print0" => delimiter = '\0',
            "-d" | "--dependency-order" => dependency_order = true,
            "-E" | "--no-shell-escape" => escape = false,
            other if other.starts_with('-') => {
                return Err(invalid(format!("Unknown inputs option '{other}'")));
            }
            _ => names.push(arg.clone()),
        }
    }
    let nodes = target_nodes(graph, &names)?;
    let edges = walk(graph, &nodes)?;
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for edge in edges.iter().filter_map(|&id| graph.edges.get(id)) {
        for node in edge.inputs().chain(edge.order_only.iter().copied()) {
            if seen.insert(node) {
                let path = graph.path(node);
                paths.push(if escape {
                    shell_quote(path, graph.windows)
                } else {
                    path.into()
                });
            }
        }
    }
    if !dependency_order {
        paths.sort_unstable();
    }
    for path in paths {
        text.push_str(&path);
        text.push(delimiter);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn cleandead_keeps_live_paths_and_files_outside_the_build_directory() -> Result<(), NinjaError>
    {
        let host = PureHost::new("/b".into(), "/wefti".into());
        let dir = Path::new("/b");
        host.seed_file(&dir.join("build.ninja"), b"rule cc\n  command = cc\nbuild a.o: cc a.c | implicit.h || scan.dd order.h |@ validate.h\n  dyndep = scan.dd\n")?;
        host.seed_file(
            &dir.join("scan.dd"),
            b"ninja_dyndep_version = 1\nbuild a.o | shared.pcm: dyndep | dynamic.h\n",
        )?;
        host.seed_file(Path::new("/outside/another"), b"outside")?;
        host.symlink(Path::new("/outside"), &dir.join("external"))?;
        let entry = crate::build_log::Entry {
            start: 0,
            end: 0,
            mtime: 0,
            hash: 0,
        };
        let mut log = BuildLog::default();
        let live = [
            "a.o",
            "a.c",
            "implicit.h",
            "order.h",
            "validate.h",
            "shared.pcm",
            "dynamic.h",
            "scan.dd",
        ];
        for path in live.into_iter().chain(["dead.o"]) {
            if path != "scan.dd" {
                host.seed_file(&dir.join(path), b"file")?;
            }
            log.record(path, entry);
        }
        for path in ["/outside/another", "../outside/another", "external/another"] {
            log.record(path, entry);
        }
        log.write(&host, dir)?;
        assert_eq!(run_tool(dir, None, "cleandead", &[], &host)?, 0);
        for path in live {
            assert!(
                host.metadata(&dir.join(path), wefti_host::Follow::Yes)
                    .is_ok(),
                "{path}"
            );
        }
        assert!(
            host.metadata(Path::new("/outside/another"), wefti_host::Follow::Yes)
                .is_ok()
        );
        assert!(
            host.metadata(&dir.join("dead.o"), wefti_host::Follow::No)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn supports_inspection_and_maintenance_tools() -> Result<(), NinjaError> {
        let host = PureHost::new("/b".into(), "/wefti".into());
        let dir = Path::new("/b");
        host.seed_file(
            &dir.join("build.ninja"),
            b"rule cc\n  command = cc -c $in -o $out\nbuild a.o: cc a.c\ndefault a.o\n",
        )?;
        host.seed_file(&dir.join("a.o"), b"object")?;
        let mut log = BuildLog::default();
        let entry = crate::build_log::Entry {
            start: 0,
            end: 0,
            mtime: -1,
            hash: 1,
        };
        log.record("a.o", entry);
        log.record("dead.o", entry);
        log.write(&host, dir)?;
        host.seed_file(&dir.join("dead.o"), b"dead")?;
        restat_paths(&host, dir, &["a.o".into()])?;
        assert_ne!(BuildLog::load(&host, dir)?.entries["a.o"].mtime, -1);
        let names = ["a.o".to_owned()];
        for tool in [
            "query",
            "inputs",
            "commands",
            "targets",
            "compdb",
            "deps",
            "restat",
            "recompact",
            "cleandead",
            "clean",
        ] {
            let args = if matches!(tool, "query" | "inputs" | "deps") {
                &names[..]
            } else {
                &[]
            };
            assert_eq!(run_tool(dir, None, tool, args, &host)?, 0, "{tool}");
        }
        let stream = host.stream_bytes(Stream::Stdout);
        let output = String::from_utf8_lossy(stream.as_slice());
        assert!(output.contains("input: cc"));
        assert!(output.contains("cc -c a.c -o a.o"));
        assert!(output.contains("Cleaning... 1 files."));
        assert!(dirty::mtime(&host, &dir.join("dead.o"), false)?.is_none());
        assert!(dirty::mtime(&host, &dir.join("a.o"), false)?.is_none());
        Ok(())
    }
}

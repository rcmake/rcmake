// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use wefti_host::{Follow, Host};

use crate::build_log::{BuildLog, timestamp};
use crate::deps_log::DepsLog;
use crate::graph::{Edge, Manifest, NodeId};
use crate::{NinjaError, depfile, invalid};

#[derive(Default)]
pub(crate) struct Scan {
    times: HashMap<String, Option<i64>>,
    pub(crate) changed: HashSet<NodeId>,
}

pub(crate) fn mtime(
    host: &dyn Host,
    path: &Path,
    windows: bool,
) -> Result<Option<i64>, NinjaError> {
    match host.metadata_fresh(path, Follow::Yes) {
        Ok(meta) => Ok(Some(timestamp(meta.mtime, windows))),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Scan {
    pub(crate) fn time(
        &mut self,
        host: &dyn Host,
        graph: &Manifest,
        path: &str,
    ) -> Result<Option<i64>, NinjaError> {
        if let Some(&time) = self.times.get(path) {
            return Ok(time);
        }
        let time = mtime(host, &graph.dir.join(path), graph.windows)?;
        self.times.insert(path.to_owned(), time);
        Ok(time)
    }

    pub(crate) fn set(&mut self, graph: &Manifest, node: NodeId, time: Option<i64>, changed: bool) {
        self.times.insert(graph.path(node).to_owned(), time);
        if changed {
            self.changed.insert(node);
        }
    }

    pub(crate) fn require_inputs(
        &mut self,
        host: &dyn Host,
        graph: &Manifest,
        edge: &Edge,
    ) -> Result<(), NinjaError> {
        for input in edge.inputs().chain(edge.order_only.iter().copied()) {
            let path = graph.path(input);
            if graph.producer(input).is_none() && self.time(host, graph, path)?.is_none() {
                let output = edge.outputs().next().map_or("", |node| graph.path(node));
                return Err(invalid(format!(
                    "'{path}', needed by '{output}', is missing and no rule can build it"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn phony(
        &mut self,
        host: &dyn Host,
        graph: &Manifest,
        edge: &Edge,
    ) -> Result<(), NinjaError> {
        let mut latest = None;
        let mut changed = false;
        for input in edge.inputs() {
            latest = latest.max(self.time(host, graph, graph.path(input))?);
            changed |= self.changed.contains(&input);
        }
        for output in edge.outputs() {
            let real = self.time(host, graph, graph.path(output))?;
            self.set(
                graph,
                output,
                real.or(latest),
                changed
                    || (edge.inputs().next().is_none()
                        && edge.order_only.is_empty()
                        && real.is_none()),
            );
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum DepsMode {
    None,
    Gcc,
    Msvc,
}

pub(crate) struct Command {
    pub(crate) line: String,
    pub(crate) description: String,
    pub(crate) depfile: Option<PathBuf>,
    pub(crate) deps: DepsMode,
    pub(crate) msvc_prefix: String,
    pub(crate) generator: bool,
    pub(crate) restat: bool,
    pub(crate) rspfile: Option<PathBuf>,
    pub(crate) rsp_content: String,
    pub(crate) hash: u64,
}

pub(crate) fn command(
    graph: &Manifest,
    edge: &Edge,
    log: &BuildLog,
) -> Result<Command, NinjaError> {
    let line = graph.binding(edge, "command", true)?;
    let rsp_content = graph.binding(edge, "rspfile_content", true)?;
    let hash = log.command_hash(&line, &rsp_content);
    let path = |name| {
        graph
            .binding(edge, name, false)
            .map(|value| (!value.is_empty()).then(|| graph.dir.join(value)))
    };
    let depfile = path("depfile")?;
    let deps = match graph.binding(edge, "deps", false)?.as_str() {
        "" => DepsMode::None,
        "gcc" if depfile.is_some() => DepsMode::Gcc,
        "gcc" => return Err(invalid("deps = gcc requires a depfile")),
        "msvc" => DepsMode::Msvc,
        other => return Err(invalid(format!("Unknown Ninja deps mode '{other}'"))),
    };
    Ok(Command {
        line,
        hash,
        rsp_content,
        deps,
        depfile,
        description: graph.binding(edge, "description", true)?,
        msvc_prefix: graph.binding(edge, "msvc_deps_prefix", false)?,
        generator: !graph.binding(edge, "generator", false)?.is_empty(),
        restat: edge.dynamic_restat || !graph.binding(edge, "restat", false)?.is_empty(),
        rspfile: path("rspfile")?,
    })
}

pub(crate) struct Inputs {
    pub(crate) discovered: Vec<String>,
    pub(crate) incomplete: bool,
}

pub(crate) struct Logs {
    pub(crate) build: BuildLog,
    pub(crate) deps: DepsLog,
}

impl Logs {
    pub(crate) fn load(host: &dyn Host, dir: &Path) -> Result<Self, NinjaError> {
        Ok(Self {
            build: BuildLog::load(host, dir)?,
            deps: DepsLog::load(host, dir)?,
        })
    }

    pub(crate) fn save(&mut self, host: &dyn Host, graph: &Manifest) -> Result<(), NinjaError> {
        if self.deps.needs_rewrite() {
            host.create_dir_all(&graph.builddir)?;
            self.deps.write(host, &graph.builddir, |path| {
                graph
                    .lookup(path)
                    .and_then(|node| graph.producer(node))
                    .is_some()
            })?;
        }
        if self.build.needs_rewrite() {
            host.create_dir_all(&graph.builddir)?;
            self.build.write(host, &graph.builddir)?;
        }
        Ok(())
    }
}

pub(crate) fn discover(
    host: &dyn Host,
    graph: &Manifest,
    edge: &Edge,
    logs: &Logs,
    scan: &mut Scan,
) -> Result<Inputs, NinjaError> {
    let mut result = Inputs {
        discovered: Vec::new(),
        incomplete: false,
    };
    let mode = graph.binding(edge, "deps", false)?;
    if !mode.is_empty() {
        let mut seen = HashSet::new();
        for output in edge.outputs() {
            let path = graph.path(output);
            let time = scan.time(host, graph, path)?;
            if let Some(entry) = logs
                .deps
                .get(path)
                .filter(|entry| time.is_some_and(|time| entry.mtime >= time))
            {
                for &input in &entry.inputs {
                    if seen.insert(input) {
                        result.discovered.push(logs.deps.path(input).into());
                    }
                }
            } else {
                result.incomplete = true;
            }
        }
    } else {
        let path = graph.binding(edge, "depfile", false)?;
        if !path.is_empty() {
            if let Some(inputs) = depfile::read(host, graph, Some(edge), &graph.dir.join(path))? {
                result.discovered = inputs;
            } else {
                result.incomplete = true;
            }
        }
    }
    Ok(result)
}

pub(crate) struct Check {
    pub(crate) dirty: bool,
    pub(crate) before: Vec<(NodeId, Option<i64>)>,
}

pub(crate) struct DirtyCheck<'a> {
    pub(crate) host: &'a dyn Host,
    pub(crate) graph: &'a Manifest,
    pub(crate) log: &'a BuildLog,
}

impl DirtyCheck<'_> {
    pub(crate) fn check(
        &self,
        scan: &mut Scan,
        edge: &Edge,
        command: &Command,
        inputs: &Inputs,
    ) -> Result<Check, NinjaError> {
        let Self { host, graph, log } = *self;
        let mut dirty = inputs.incomplete;
        let mut latest = None;
        for input in edge.inputs() {
            latest = latest.max(scan.time(host, graph, graph.path(input))?);
            dirty |= scan.changed.contains(&input);
        }
        for path in &inputs.discovered {
            let time = scan.time(host, graph, path)?;
            latest = latest.max(time);
            dirty |= time.is_none()
                || graph
                    .lookup(path)
                    .is_some_and(|input| scan.changed.contains(&input));
        }
        let mut before = Vec::new();
        for output in edge.outputs() {
            let path = graph.path(output);
            let time = scan.time(host, graph, path)?;
            let entry = log.entries.get(path);
            dirty |= time.is_none();
            if !command.restat || entry.is_none() {
                dirty |= time < latest;
            }
            dirty |= entry.is_some_and(|entry| Some(entry.mtime) < latest);
            if !command.generator {
                dirty |= entry.is_none_or(|entry| entry.hash != command.hash);
            }
            before.push((output, time));
        }
        Ok(Check { dirty, before })
    }
}

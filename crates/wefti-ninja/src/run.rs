// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, Host, Input, Output, ProcessResult, RunOutput, RunRequest, Stream, WriteMode,
};

use crate::build_log::{Entry, timestamp};
use crate::dirty::{self, Check, Command, DepsMode, DirtyCheck, Logs, Scan};
use crate::graph::{EdgeId, Manifest, NodeId};
use crate::plan::{Done, Plan};
use crate::status::{BUFFER_LIMIT, Status};
use crate::trace::{Sample, Trace};
use crate::{
    BuildOptions, BuildOutcome, NinjaError, depfile, dyndep, invalid, msvc, parse_manifest,
    remove_optional,
};

const MAX_RELOADS: usize = 100;
const MAX_JOBS: usize = 256;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const OUTPUT_BUDGET: usize = 64 * 1024 * 1024 - BUFFER_LIMIT;
const TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const LOCK: &str = ".wefti-ninja.lock";
const LOCK_ENV: &[u8] = b"WEFTI_NINJA_LOCK_DIR";

/// Run a Ninja build in the specified directory.
///
/// A nonzero failure count indicates that at least one command failed.
/// The outcome includes commands used to regenerate the manifest.
///
/// # Errors
///
/// Returns an error if the manifest, selected graph, or build state cannot be used.
pub fn run_build(options: &BuildOptions, host: &dyn Host) -> Result<BuildOutcome, NinjaError> {
    let dir = host.initial_cwd().join(&options.dir);
    let _guard = if options.dry_run {
        None
    } else {
        let retry = options.cancel.as_ref().map(|_| Duration::from_millis(100));
        loop {
            if cancelled(options) {
                report_interrupted(host);
                return Ok(BuildOutcome {
                    interrupted: true,
                    ..BuildOutcome::default()
                });
            }
            match host.lock_file(&dir.join(LOCK), retry) {
                Ok(guard) => break Some(guard),
                Err(error) if retry.is_some() && error.kind == std::io::ErrorKind::TimedOut => {}
                Err(error) => return Err(error.into()),
            }
        }
    };
    let lock_dir = if options.dry_run {
        None
    } else {
        Some(host.canonicalize_fresh(&dir)?)
    };
    let jobs = options
        .jobs
        .unwrap_or_else(|| (host.system().cpu_count as usize).saturating_add(2));
    let jobs = if jobs == 0 {
        MAX_JOBS
    } else {
        jobs.min(MAX_JOBS)
    };
    let mut session = Session {
        options,
        host,
        jobs,
        lock_dir: lock_dir.as_deref(),
        origin: host.monotonic(),
        status: Status::new(host, host.monotonic()),
        outcome: BuildOutcome::default(),
        trace: Trace::default(),
    };
    let result = session.build(&dir);
    session.status.end();
    if let Some(profile) = &options.profile_dir {
        let profile_result = session.trace.write(host, &dir, &dir.join(profile));
        if result.is_ok() {
            profile_result?;
        }
    }
    session.outcome.interrupted |= session.cancelled();
    result?;
    if session.outcome.interrupted {
        report_interrupted(host);
    } else if session.outcome.edges_built == 0 && session.outcome.failed == 0 {
        host.write_out(Stream::Stdout, b"ninja: no work to do.\n");
    }
    Ok(session.outcome)
}

fn cancelled(options: &BuildOptions) -> bool {
    options.cancel.as_ref().is_some_and(|cancel| cancel())
}

fn report_interrupted(host: &dyn Host) {
    host.write_out(
        Stream::Stderr,
        b"ninja: build stopped: interrupted by user.\n",
    );
}

struct Session<'a> {
    options: &'a BuildOptions,
    host: &'a dyn Host,
    jobs: usize,
    lock_dir: Option<&'a Path>,
    origin: Duration,
    status: Status<'a>,
    outcome: BuildOutcome,
    trace: Trace,
}

impl Session<'_> {
    fn build(&mut self, dir: &Path) -> Result<(), NinjaError> {
        while !self.cancelled() {
            let mut graph = parse_manifest(dir, self.options.manifest.as_deref(), self.host)?;
            let path = graph.dir.join(&graph.file);
            let relative = path.strip_prefix(&graph.dir).ok().and_then(Path::to_str);
            let manifest_node = [relative, path.to_str(), Some(graph.file.as_str())]
                .into_iter()
                .flatten()
                .filter_map(|name| graph.lookup(name))
                .find(|&node| graph.producer(node).is_some());
            let logs = Logs::load(self.host, &graph.builddir)?;
            let mut phase = Phase::new(&mut graph, logs);
            let result = self.build_manifest(&mut phase, manifest_node);
            let reload = result.as_ref().is_ok_and(|reload| *reload);
            let result = result.and_then(|_| {
                if reload || self.outcome.failed != 0 || self.cancelled() {
                    return Ok(());
                }
                let roots = if self.options.targets.is_empty() {
                    let mut roots = phase.graph.roots();
                    if roots.is_empty() && !phase.graph.edges.is_empty() {
                        roots.extend(phase.graph.edges.iter().flat_map(|edge| edge.outputs()));
                    }
                    roots
                } else {
                    self.options
                        .targets
                        .iter()
                        .map(|path| {
                            phase
                                .graph
                                .lookup(path)
                                .ok_or_else(|| invalid(format!("Unknown target '{path}'")))
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                phase.run(self, roots)
            });
            if !self.options.dry_run {
                let saved = phase.logs.save(self.host, phase.graph);
                if result.is_ok() {
                    saved?;
                }
            }
            result?;
            if !reload || self.cancelled() {
                return Ok(());
            }
            if self.outcome.reloads == MAX_RELOADS {
                return Err(invalid("Manifest still changes after 100 reloads"));
            }
            self.outcome.reloads += 1;
        }
        Ok(())
    }

    fn build_manifest(
        &mut self,
        phase: &mut Phase<'_>,
        node: Option<NodeId>,
    ) -> Result<bool, NinjaError> {
        let Some(node) = node else {
            return Ok(false);
        };
        phase.run(self, vec![node])?;
        Ok(self.outcome.failed == 0 && !self.options.dry_run && phase.scan.changed.contains(&node))
    }

    fn cancelled(&self) -> bool {
        self.outcome.interrupted || cancelled(self.options)
    }

    fn stop(&self) -> bool {
        self.cancelled()
            || (self.options.keep_going != 0 && self.outcome.failed >= self.options.keep_going)
    }
}

struct Phase<'a> {
    graph: &'a mut Manifest,
    logs: Logs,
    scan: Scan,
    done: HashMap<EdgeId, Done>,
    loaded: HashSet<NodeId>,
    dynamic_edges: HashMap<NodeId, Vec<EdgeId>>,
    critical: HashMap<EdgeId, usize>,
}

impl<'a> Phase<'a> {
    fn new(graph: &'a mut Manifest, logs: Logs) -> Self {
        let mut dynamic_edges = HashMap::<_, Vec<_>>::new();
        for (id, edge) in graph.edges.iter().enumerate() {
            if let Some(file) = edge.dyndep {
                dynamic_edges.entry(file).or_default().push(id);
            }
        }
        Self {
            graph,
            logs,
            scan: Scan::default(),
            done: HashMap::new(),
            loaded: HashSet::new(),
            dynamic_edges,
            critical: HashMap::new(),
        }
    }

    fn run(&mut self, session: &mut Session<'_>, mut roots: Vec<NodeId>) -> Result<(), NinjaError> {
        let mut root_set = roots.iter().copied().collect::<HashSet<_>>();
        let mut jobs = Jobs::new(session.jobs, self.graph.pools.len());
        let plan = self.plan(session, &mut roots, &mut root_set, &mut jobs)?;
        self.pass(session, plan, &mut roots, &mut root_set, &mut jobs)
    }

    fn plan(
        &mut self,
        session: &mut Session<'_>,
        roots: &mut Vec<NodeId>,
        root_set: &mut HashSet<NodeId>,
        jobs: &mut Jobs,
    ) -> Result<Plan, NinjaError> {
        let mut plan = Plan::create(
            session.host,
            self.graph,
            roots,
            &self.logs,
            &mut self.scan,
            &self.done,
            &self.loaded,
        )?;
        for &node in &plan.validations {
            if root_set.insert(node) {
                roots.push(node);
            }
        }
        plan.ready.retain(|id| !jobs.running.contains(id));
        for pool in &mut jobs.pools {
            pool.waiting.clear();
        }
        session.status.total =
            session.status.started + self.estimate(session.host, &plan, &jobs.running)?;
        Ok(plan)
    }

    fn estimate(
        &mut self,
        host: &dyn Host,
        plan: &Plan,
        running: &HashSet<EdgeId>,
    ) -> Result<usize, NinjaError> {
        // Keep metadata from the estimate, but discard changes that only the estimate predicted.
        let changed = self.scan.changed.clone();
        let result = (|| {
            let mut count = 0;
            let check_dirty = DirtyCheck {
                host,
                graph: self.graph,
                log: &self.logs.build,
            };
            for &id in &plan.ordered {
                let Some(task) = plan.tasks.get(&id) else {
                    continue;
                };
                let Some(edge) = self.graph.edges.get(id) else {
                    continue;
                };
                if task.blocked || task.dyndep.is_some() {
                    continue;
                }
                if edge.rule.is_none() {
                    if edge
                        .inputs()
                        .any(|input| self.scan.changed.contains(&input))
                    {
                        self.scan.changed.extend(edge.outputs());
                    }
                    continue;
                }
                let command = dirty::command(self.graph, edge, &self.logs.build)?;
                let check = check_dirty.check(&mut self.scan, edge, &command, &task.inputs)?;
                if running.contains(&id) {
                    self.scan.changed.extend(edge.outputs());
                } else if check.dirty {
                    count += 1;
                    self.scan.changed.extend(edge.outputs());
                }
            }
            Ok(count)
        })();
        self.scan.changed = changed;
        result
    }

    fn previous(&self, session: &Session<'_>, plan: &Plan, id: EdgeId) -> Option<usize> {
        plan.tasks
            .get(&id)?
            .predecessors
            .iter()
            .filter_map(|dep| self.critical.get(dep).copied())
            .max_by_key(|&index| session.trace.weight(Some(index)))
    }

    fn pass(
        &mut self,
        session: &mut Session<'_>,
        mut plan: Plan,
        roots: &mut Vec<NodeId>,
        root_set: &mut HashSet<NodeId>,
        jobs: &mut Jobs,
    ) -> Result<(), NinjaError> {
        let mut error = None;
        let mut generator_running = false;
        let mut dyndep_passes = 0;
        let host = session.host;
        let settings = Execution {
            host,
            lock_dir: session.lock_dir,
            env: session.options.env.as_deref(),
            limit: MAX_OUTPUT.min(OUTPUT_BUDGET / session.jobs),
        };
        let (send, receive) = mpsc::channel();
        std::thread::scope(|scope| {
            loop {
                while !session.stop()
                    && error.is_none()
                    && !generator_running
                    && !jobs.slots.is_empty()
                {
                    let Some(id) = plan.ready.pop_front() else {
                        break;
                    };
                    let prepared = (|| {
                        // A generator can update the logs through a nested Ninja tool.
                        let edge = self
                            .graph
                            .edges
                            .get(id)
                            .ok_or_else(|| invalid("Unknown scheduled edge"))?;
                        if !self.graph.binding(edge, "generator", false)?.is_empty() {
                            if !jobs.running.is_empty() {
                                plan.ready.push_front(id);
                                return Ok(Ready::Wait);
                            }
                            if !session.options.dry_run {
                                self.logs.save(host, self.graph)?;
                            }
                        }
                        self.prepare(session, &mut plan, id, jobs)
                    })();
                    match prepared {
                        Ok(Ready::Wait) => break,
                        Ok(Ready::Dyndep(file)) => {
                            let next = (|| {
                                dyndep_passes += 1;
                                if dyndep_passes > 1024 {
                                    return Err(invalid("Too many Ninja dyndep planning passes"));
                                }
                                let files = std::iter::once(file).chain(
                                    plan.ready.iter().filter_map(|id| {
                                        plan.tasks
                                            .get(id)
                                            .filter(|task| !task.blocked)
                                            .and_then(|task| task.dyndep)
                                    }),
                                );
                                for file in files {
                                    if !self.loaded.insert(file) {
                                        continue;
                                    }
                                    if !session.options.dry_run
                                        || dirty::mtime(
                                            host,
                                            &self.graph.dir.join(self.graph.path(file)),
                                            self.graph.windows,
                                        )?
                                        .is_some()
                                    {
                                        let required = self
                                            .dynamic_edges
                                            .get(&file)
                                            .map_or(&[][..], Vec::as_slice);
                                        dyndep::load(self.graph, file, required, host)?;
                                    }
                                }
                                self.plan(session, roots, root_set, jobs)
                            })();
                            match next {
                                Ok(next) => plan = next,
                                Err(err) => error = Some(err),
                            }
                        }
                        Ok(Ready::Skip) => {}
                        Ok(Ready::Command(job)) => {
                            let sender = send.clone();
                            let graph = &*self.graph;
                            let dir = graph.dir.clone();
                            let outputs = job
                                .check
                                .before
                                .iter()
                                .map(|&(node, _)| dir.join(graph.path(node)))
                                .collect();
                            let windows = graph.windows;
                            generator_running = job.command.generator;
                            let spawn =
                                std::thread::Builder::new().spawn_scoped(scope, move || {
                                    let result =
                                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                            || settings.execute(&dir, windows, outputs, job),
                                        ))
                                        .ok();
                                    let _ = sender.send((id, result));
                                });
                            if let Err(err) = spawn {
                                error =
                                    Some(invalid(format!("Cannot start a Ninja worker: {err}")));
                            } else {
                                jobs.running.insert(id);
                            }
                        }
                        Err(err) => error = Some(err),
                    }
                }
                if jobs.running.is_empty() {
                    break;
                }
                let Ok((id, result)) = receive.recv() else {
                    error = Some(invalid("A Ninja worker stopped without returning a result"));
                    break;
                };
                jobs.running.remove(&id);
                let Some(result) = result else {
                    error = Some(invalid("A Ninja worker stopped unexpectedly"));
                    continue;
                };
                if result.job.command.generator {
                    generator_running = false;
                    match Logs::load(host, &self.graph.builddir) {
                        Ok(logs) => self.logs = logs,
                        Err(err) => {
                            error.get_or_insert(err);
                        }
                    }
                }
                jobs.release(&mut plan, result.job.pool, result.job.slot);
                self.complete(session, &mut plan, result);
            }
        });
        error.map_or(Ok(()), Err)
    }

    fn prepare(
        &mut self,
        session: &mut Session<'_>,
        plan: &mut Plan,
        id: EdgeId,
        jobs: &mut Jobs,
    ) -> Result<Ready, NinjaError> {
        let edge = self
            .graph
            .edges
            .get(id)
            .ok_or_else(|| invalid("Unknown scheduled edge"))?;
        let task = plan
            .tasks
            .get(&id)
            .ok_or_else(|| invalid("Unknown scheduled task"))?;
        if task.blocked {
            self.done.insert(id, Done::Failed);
            plan.finish(id, Done::Failed);
            return Ok(Ready::Skip);
        }
        if let Some(file) = task.dyndep {
            return Ok(Ready::Dyndep(file));
        }
        let previous = self.previous(session, plan, id);
        if let Some(previous) = previous {
            self.critical.insert(id, previous);
        }
        self.scan.require_inputs(session.host, self.graph, edge)?;
        if edge.rule.is_none() {
            self.scan.phony(session.host, self.graph, edge)?;
            self.done.insert(id, Done::Success);
            plan.finish(id, Done::Success);
            return Ok(Ready::Skip);
        }
        if let Some(pool) = edge.pool
            && let (Some(limit), Some(state)) =
                (self.graph.pools.get(pool), jobs.pools.get_mut(pool))
            && limit.depth != 0
            && state.running >= limit.depth
        {
            state.waiting.push_back(id);
            return Ok(Ready::Skip);
        }
        let command = dirty::command(self.graph, edge, &self.logs.build)?;
        let check = DirtyCheck {
            host: session.host,
            graph: self.graph,
            log: &self.logs.build,
        }
        .check(&mut self.scan, edge, &command, &task.inputs)?;
        if !check.dirty {
            self.done.insert(id, Done::Success);
            plan.finish(id, Done::Success);
            jobs.promote(plan, edge.pool);
            return Ok(Ready::Skip);
        }
        let console = edge
            .pool
            .and_then(|id| self.graph.pools.get(id))
            .is_some_and(|pool| pool.name == "console");
        let label = if session.options.verbose || command.description.is_empty() {
            &command.line
        } else {
            &command.description
        };
        let label = label.to_owned();
        if session.options.dry_run {
            session.status.start(&label, false);
            session.status.finish(&label, false, b"");
            for (node, time) in check.before {
                self.scan.set(self.graph, node, time, true);
            }
            self.done.insert(id, Done::Success);
            plan.finish(id, Done::Success);
            session.outcome.edges_built += 1;
            return Ok(Ready::Skip);
        }
        let slot = jobs
            .slots
            .pop_front()
            .ok_or_else(|| invalid("No Ninja worker slot is free"))?;
        if let Some(state) = edge.pool.and_then(|pool| jobs.pools.get_mut(pool)) {
            state.running += 1;
        }
        session.status.start(&label, console);
        let logged_mtimes = if command.generator {
            edge.outputs()
                .map(|node| {
                    (
                        node,
                        self.logs
                            .build
                            .entries
                            .get(self.graph.path(node))
                            .map(|entry| entry.mtime),
                    )
                })
                .collect()
        } else {
            HashMap::new()
        };
        let msvc_sources = if command.deps == DepsMode::Msvc {
            edge.explicit_in
                .iter()
                .map(|&node| self.graph.path(node).to_owned())
                .collect()
        } else {
            Vec::new()
        };
        Ok(Ready::Command(Box::new(Job {
            id,
            command,
            check,
            slot,
            console,
            pool: edge.pool,
            label,
            previous,
            logged_mtimes,
            msvc_sources,
        })))
    }

    fn complete(&mut self, session: &mut Session<'_>, plan: &mut Plan, completion: Completion) {
        let Completion {
            job,
            result,
            start,
            end,
            mtime,
            mut includes,
        } = completion;
        let id = job.id;
        let command = &job.command;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut code = 1;
        let result = result
            .and_then(|output| {
                stdout = output.stdout;
                stderr = output.stderr;
                if command.deps == DepsMode::Msvc && self.graph.windows {
                    let sources = job
                        .msvc_sources
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    let parser =
                        msvc::Parser::new(&command.msvc_prefix, &self.graph.dir, true, &sources);
                    parser.filter(&mut stdout, &mut includes)?;
                    parser.filter(&mut stderr, &mut includes)?;
                }
                match output.results.first() {
                    Some(ProcessResult::Exited(0)) => Ok(()),
                    Some(ProcessResult::Exited(value)) => {
                        code = *value;
                        Err(invalid(format!("Command exited with status {value}")))
                    }
                    Some(ProcessResult::Signaled(value)) => {
                        code = 128 + *value;
                        if *value == 2 {
                            session.outcome.interrupted = true;
                        }
                        Err(invalid(format!("Command ended with signal {value}")))
                    }
                    Some(ProcessResult::TimedOut) => Err(invalid("Command timed out")),
                    Some(ProcessResult::SpawnFailed(error)) => Err(error.clone().into()),
                    None => Err(invalid("The host returned no command result")),
                }
            })
            .and_then(|()| {
                self.record(
                    session,
                    &job,
                    mtime,
                    start,
                    end,
                    includes.into_iter().collect(),
                )
            });
        let Some(edge) = self.graph.edges.get(id) else {
            return;
        };
        let mut output = Vec::new();
        let done = match result {
            Ok(()) => {
                code = 0;
                session.outcome.edges_built += 1;
                Done::Success
            }
            Err(error) => {
                session.outcome.failed += 1;
                if let Some(depfile) = &command.depfile
                    && (session.cancelled() || code > 128)
                {
                    // A cleared or incomplete depfile cannot describe an output from an older run.
                    for node in edge.outputs() {
                        let path = self.graph.dir.join(self.graph.path(node));
                        let _ = remove_optional(session.host, &path);
                    }
                    let _ = remove_optional(session.host, depfile);
                }
                for node in edge.outputs() {
                    self.logs.build.changed |= self
                        .logs
                        .build
                        .entries
                        .remove(self.graph.path(node))
                        .is_some();
                }
                let path = edge
                    .outputs()
                    .next()
                    .map_or("", |node| self.graph.path(node));
                output.extend_from_slice(
                    format!("FAILED: {path}\n{}\n{error}\n", job.command.line).as_bytes(),
                );
                Done::Failed
            }
        };
        output.extend(stdout);
        output.extend(stderr);
        if !output.is_empty() && !output.ends_with(b"\n") {
            output.push(b'\n');
        }
        session.status.finish(&job.label, job.console, &output);
        if session.options.profile_dir.is_some() {
            let output = edge
                .outputs()
                .next()
                .map_or("", |node| self.graph.path(node));
            let index = session.trace.push(Sample {
                start: start.saturating_sub(session.origin),
                elapsed: end.saturating_sub(start),
                worker: job.slot as u32,
                rule: self.graph.rule_name(edge).into(),
                output: output.into(),
                label: job.label,
                code,
                previous: job.previous,
                weight: Duration::ZERO,
            });
            self.critical.insert(id, index);
        }
        self.done.insert(id, done);
        plan.finish(id, done);
    }

    fn record(
        &mut self,
        session: &Session<'_>,
        job: &Job,
        start_time: i64,
        start: Duration,
        end: Duration,
        mut inputs: Vec<String>,
    ) -> Result<(), NinjaError> {
        let command = &job.command;
        let host = session.host;
        if command.deps == DepsMode::Gcc {
            let path = command
                .depfile
                .as_deref()
                .ok_or_else(|| invalid("Missing depfile path"))?;
            inputs = depfile::read(host, self.graph, None, path)?.unwrap_or_default();
        }
        let times = job
            .check
            .before
            .iter()
            .map(|&(node, before)| {
                let after = dirty::mtime(
                    host,
                    &self.graph.dir.join(self.graph.path(node)),
                    self.graph.windows,
                )?;
                Ok((node, after, !command.restat || before != after))
            })
            .collect::<Result<Vec<_>, NinjaError>>()?;
        let mtime = if (command.generator || command.restat)
            && times.iter().all(|&(_, _, changed)| changed)
        {
            times
                .iter()
                .filter_map(|&(_, time, _)| time)
                .max()
                .unwrap_or(start_time)
                .max(start_time)
        } else {
            start_time
        };
        let entry = Entry {
            start: millis(start.saturating_sub(session.origin)),
            end: millis(end.saturating_sub(session.origin)),
            mtime,
            hash: command.hash,
        };
        if command.deps == DepsMode::Gcc
            && let Some(path) = &command.depfile
        {
            remove_optional(host, path)?;
        }
        if let Some(path) = &command.rspfile {
            remove_optional(host, path)?;
        }
        host.create_dir_all(&self.graph.builddir)?;
        if command.deps != DepsMode::None {
            let outputs = times
                .iter()
                .map(|&(node, time, _)| (self.graph.path(node), time.unwrap_or(0)))
                .collect::<Vec<_>>();
            self.logs
                .deps
                .record_edge(host, &self.graph.builddir, &outputs, &inputs)?;
        }
        let entries = times
            .iter()
            .map(|&(node, _, _)| {
                let path = self.graph.path(node);
                let mut entry = entry;
                if command.generator {
                    let log = &self.logs.build;
                    entry.hash = log.command_hash(&command.line, &command.rsp_content);
                    // Preserve a timestamp that the generator's nested restat updated.
                    if let Some(updated) = log.entries.get(path)
                        && Some(updated.mtime) != job.logged_mtimes.get(&node).copied().flatten()
                    {
                        entry.mtime = updated.mtime;
                    }
                }
                (path, entry)
            })
            .collect::<Vec<_>>();
        for (node, time, changed) in times {
            self.scan.set(self.graph, node, time, changed);
        }
        self.logs
            .build
            .append(host, &self.graph.builddir, &entries)?;
        Ok(())
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Default)]
struct PoolJobs {
    running: usize,
    waiting: VecDeque<EdgeId>,
}

struct Jobs {
    slots: VecDeque<usize>,
    running: HashSet<EdgeId>,
    pools: Vec<PoolJobs>,
}

impl Jobs {
    fn new(jobs: usize, pools: usize) -> Self {
        Self {
            slots: (0..jobs).collect(),
            running: HashSet::new(),
            pools: (0..pools).map(|_| PoolJobs::default()).collect(),
        }
    }

    fn promote(&mut self, plan: &mut Plan, pool: Option<usize>) {
        if let Some(waiting) = pool
            .and_then(|pool| self.pools.get_mut(pool))
            .and_then(|state| state.waiting.pop_front())
        {
            plan.ready.push_front(waiting);
        }
    }

    fn release(&mut self, plan: &mut Plan, pool: Option<usize>, slot: usize) {
        self.slots.push_back(slot);
        if let Some(state) = pool.and_then(|pool| self.pools.get_mut(pool)) {
            state.running -= 1;
        }
        self.promote(plan, pool);
    }
}

enum Ready {
    Skip,
    Wait,
    Dyndep(NodeId),
    Command(Box<Job>),
}

struct Job {
    id: EdgeId,
    command: Command,
    check: Check,
    slot: usize,
    console: bool,
    pool: Option<usize>,
    label: String,
    previous: Option<usize>,
    logged_mtimes: HashMap<NodeId, Option<i64>>,
    msvc_sources: Vec<String>,
}

struct Completion {
    job: Box<Job>,
    result: Result<RunOutput, NinjaError>,
    start: Duration,
    end: Duration,
    mtime: i64,
    includes: BTreeSet<String>,
}

#[derive(Clone, Copy)]
struct Execution<'a> {
    host: &'a dyn Host,
    lock_dir: Option<&'a Path>,
    env: Option<&'a [(BString, BString)]>,
    limit: usize,
}

impl Execution<'_> {
    fn execute(
        self,

        dir: &Path,
        windows: bool,
        outputs: Vec<std::path::PathBuf>,
        job: Box<Job>,
    ) -> Completion {
        let host = self.host;
        let start = host.monotonic();
        let mut mtime = timestamp(host.now(), windows);
        let mut includes = BTreeSet::new();
        let result = (|| {
            for path in outputs {
                if let Some(parent) = path.parent() {
                    host.create_dir_all(parent)?;
                }
            }
            if let Some(path) = &job.command.rspfile {
                if let Some(parent) = path.parent() {
                    host.create_dir_all(parent)?;
                }
                host.write(
                    path,
                    job.command.rsp_content.as_bytes(),
                    WriteMode::Truncate,
                )?;
            }
            let (spec, raw_args) = if windows {
                windows_command(&job.command.line)?
            } else {
                (
                    CommandSpec {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), job.command.line.as_str().into()],
                    },
                    "",
                )
            };
            let mut env = self.env.map_or_else(|| host.env_all(), <[_]>::to_vec);
            if let Some(lock_dir) = self.lock_dir.filter(|_| job.command.generator) {
                env.retain(|(key, _)| key.as_slice() != LOCK_ENV);
                env.push((LOCK_ENV.into(), wefti_host::path::from_native(lock_dir)));
            }
            let request = RunRequest {
                pipeline: vec![spec],
                cwd: dir.into(),
                env,
                stdin: if job.console {
                    Input::Inherit
                } else {
                    Input::Null
                },
                stdout: if job.console {
                    Output::Inherit
                } else if windows {
                    Output::Capture
                } else {
                    Output::Stream
                },
                stderr: if job.console {
                    Output::Inherit
                } else {
                    Output::SharedWithStdout
                },
                timeout: Some(TIMEOUT),
                tee: false,
                default_error_mode: false,
            };
            mtime = if job.command.restat || job.command.generator {
                filesystem_time(host, dir, windows)
            } else {
                timestamp(host.now(), windows)
            };
            if windows {
                Ok(host.run_windows_raw_bounded(&request, raw_args.as_bytes(), MAX_OUTPUT)?)
            } else {
                let mut buffer = OutputBuffer::new(self.limit);
                let mut output = if job.command.deps == DepsMode::Msvc && !job.console {
                    let sources = job
                        .msvc_sources
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>();
                    let parser = msvc::Parser::new(&job.command.msvc_prefix, dir, false, &sources);
                    let mut lines = MsvcLines::default();
                    let output = host.run_bounded_streaming(&request, 0, &mut |_, chunk| {
                        lines.push(chunk, &parser, &mut includes, &mut buffer);
                    })?;
                    lines.finish(&parser, &mut includes, &mut buffer)?;
                    output
                } else {
                    host.run_bounded_streaming(&request, 0, &mut |_, chunk| buffer.push(chunk))?
                };
                output.stdout = buffer.finish();
                Ok(output)
            }
        })();
        Completion {
            job,
            result,
            start,
            end: host.monotonic(),
            mtime,
            includes,
        }
    }
}

// Dependency lines must reach the dep log even when the diagnostic buffer fills.
#[derive(Default)]
struct MsvcLines {
    line: Vec<u8>,
    long_line: bool,
    seen_include: bool,
    error: Option<NinjaError>,
}

impl MsvcLines {
    fn push(
        &mut self,
        chunk: &[u8],
        parser: &msvc::Parser<'_>,
        includes: &mut BTreeSet<String>,
        output: &mut OutputBuffer,
    ) {
        for piece in chunk.split_inclusive(|&byte| byte == b'\n') {
            if self.line.len() + piece.len() > 64 * 1024 {
                output.push(&self.line);
                self.line.clear();
                self.long_line = true;
            }
            if self.long_line {
                output.push(piece);
            } else {
                self.line.extend_from_slice(piece);
            }
            if piece.ends_with(b"\n") {
                self.flush_line(parser, includes, output);
                self.long_line = false;
            }
        }
    }

    fn flush_line(
        &mut self,
        parser: &msvc::Parser<'_>,
        includes: &mut BTreeSet<String>,
        output: &mut OutputBuffer,
    ) {
        if !self.line.is_empty() {
            match parser.record_line(&self.line, &mut self.seen_include, includes) {
                Ok(true) => output.push(&self.line),
                Ok(false) => {}
                Err(error) => {
                    self.error.get_or_insert(error);
                }
            }
            self.line.clear();
        }
    }

    fn finish(
        mut self,
        parser: &msvc::Parser<'_>,
        includes: &mut BTreeSet<String>,
        output: &mut OutputBuffer,
    ) -> Result<(), NinjaError> {
        self.flush_line(parser, includes, output);
        self.error.map_or(Ok(()), Err)
    }
}

struct OutputBuffer {
    limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    received: usize,
}

impl OutputBuffer {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            received: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.received = self.received.saturating_add(chunk.len());
        let split = (self.limit / 2)
            .saturating_sub(self.head.len())
            .min(chunk.len());
        let (head, chunk) = chunk.split_at(split);
        self.head.extend_from_slice(head);
        let tail_limit = self.limit - self.limit / 2;
        let skip = chunk.len().saturating_sub(tail_limit);
        let chunk = chunk.get(skip..).unwrap_or_default();
        let evict = (self.tail.len() + chunk.len()).saturating_sub(tail_limit);
        self.tail.drain(..evict);
        self.tail.extend(chunk);
    }

    fn finish(mut self) -> Vec<u8> {
        let omitted = self.received - self.head.len() - self.tail.len();
        if omitted != 0 {
            self.head.push(b'\n');
        }
        self.head.extend(self.tail);
        if omitted != 0 {
            self.head.extend_from_slice(
                format!("\nwefti: command output truncated ({omitted} bytes omitted)\n").as_bytes(),
            );
        }
        self.head
    }
}

fn filesystem_time(host: &dyn Host, dir: &Path, windows: bool) -> i64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("{LOCK}.clock-{}-{sequence}", host.system().pid));
    if host.write(&path, b"", WriteMode::CreateNew).is_ok() {
        let time = dirty::mtime(host, &path, windows).ok().flatten();
        let _ = host.remove_file(&path);
        if let Some(time) = time {
            return time;
        }
    }
    timestamp(host.now(), windows)
}

fn windows_command(line: &str) -> Result<(CommandSpec, &str), NinjaError> {
    let line = line.trim_start_matches([' ', '\t']);
    let (program, rest) = if let Some(quoted) = line.strip_prefix('"') {
        quoted
            .split_once('"')
            .ok_or_else(|| invalid("Unterminated Windows executable path"))?
    } else {
        line.split_at(line.find([' ', '\t']).unwrap_or(line.len()))
    };
    if program.is_empty() {
        return Err(invalid("Empty Windows command"));
    }
    let raw = rest.trim_start_matches([' ', '\t']);
    Ok((
        CommandSpec {
            program: program.into(),
            args: windows_fallback_args(raw),
        },
        raw,
    ))
}

fn windows_fallback_args(raw: &str) -> Vec<wefti_base::BString> {
    // Hosts that cannot pass a raw argument string use the decoded arguments.
    let mut chars = raw.chars().peekable();
    let mut args = Vec::new();
    while chars.peek().is_some() {
        let mut word = String::new();
        let mut quoted = false;
        let mut started = false;
        while let Some(character) = chars.next() {
            match character {
                ' ' | '\t' if !quoted => break,
                '\\' => {
                    let mut count = 1;
                    while chars.next_if_eq(&'\\').is_some() {
                        count += 1;
                    }
                    if chars.peek() == Some(&'"') {
                        word.extend(std::iter::repeat_n('\\', count / 2));
                        chars.next();
                        if count % 2 == 0 {
                            quoted = !quoted;
                        } else {
                            word.push('"');
                        }
                    } else {
                        word.extend(std::iter::repeat_n('\\', count));
                    }
                }
                '"' => {
                    if quoted && chars.next_if_eq(&'"').is_some() {
                        word.push('"');
                    } else {
                        quoted = !quoted;
                    }
                }
                _ => word.push(character),
            }
            started = true;
        }
        if started {
            args.push(wefti_base::BString::from(word));
        }
    }
    args
}

pub(crate) fn lock(
    host: &dyn Host,
    dir: &Path,
    allow_inherited: bool,
) -> Result<Option<Box<dyn wefti_host::FileLockGuard>>, NinjaError> {
    let matching = allow_inherited
        && host.env_get(LOCK_ENV).is_some_and(|value| {
            host.canonicalize_fresh(dir)
                .is_ok_and(|path| path == wefti_host::path::to_native(&value))
        });
    if matching {
        match host.lock_file(&dir.join(LOCK), Some(Duration::ZERO)) {
            Ok(guard) => return Ok(Some(guard)),
            Err(error) if error.kind == std::io::ErrorKind::TimedOut => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(host.lock_file(&dir.join(LOCK), None)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_windows_shell_args_verbatim() -> Result<(), NinjaError> {
        let raw = r#"/C "cd /D C:\build && "C:\Program Files\CMake\bin\cmake.exe" -E copy a b""#;
        let command = format!("cmd.exe  {raw}");
        let (spec, args) = windows_command(&command)?;
        assert_eq!(spec.program, "cmd.exe");
        assert_eq!(args, raw);
        let (spec, args) = windows_command(r#""C:\Program Files\cl.exe" /c a.cpp"#)?;
        assert_eq!(spec.program, r"C:\Program Files\cl.exe");
        assert_eq!(args, "/c a.cpp");
        assert_eq!(spec.args, ["/c", "a.cpp"].map(wefti_base::BString::from));
        Ok(())
    }
}

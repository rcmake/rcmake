// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use wefti_host::{
    CommandSpec, Host, Input, Output, ProcessResult, RunOutput, RunRequest, Stream, WriteMode,
};

use crate::build_log::{Entry, timestamp};
use crate::dirty::{self, Check, Command, DepsMode, DirtyCheck, Logs, Scan};
use crate::graph::{EdgeId, Manifest, NodeId};
use crate::plan::{Done, Plan};
use crate::status::Status;
use crate::trace::{Sample, Trace};
use crate::{
    BuildOptions, BuildOutcome, NinjaError, depfile, dyndep, invalid, msvc, parse_manifest,
    remove_optional,
};

const MAX_RELOADS: usize = 100;
const MAX_JOBS: usize = 256;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const LOCK: &str = ".wefti-ninja.lock";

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
        Some(host.lock_file(&dir.join(LOCK), None)?)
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
    result?;
    if session.outcome.edges_built == 0 && session.outcome.failed == 0 {
        host.write_out(Stream::Stdout, b"ninja: no work to do.\n");
    }
    Ok(session.outcome)
}

struct Session<'a> {
    options: &'a BuildOptions,
    host: &'a dyn Host,
    jobs: usize,
    origin: Duration,
    status: Status<'a>,
    outcome: BuildOutcome,
    trace: Trace,
}

impl Session<'_> {
    fn build(&mut self, dir: &Path) -> Result<(), NinjaError> {
        loop {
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
                if reload || self.outcome.failed != 0 {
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
            if !reload {
                return Ok(());
            }
            if self.outcome.reloads == MAX_RELOADS {
                return Err(invalid("Manifest still changes after 100 reloads"));
            }
            self.outcome.reloads += 1;
        }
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

    fn stop(&self) -> bool {
        self.options.keep_going != 0 && self.outcome.failed >= self.options.keep_going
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
        for _ in 0..=1024 {
            let plan = Plan::create(
                session.host,
                self.graph,
                &roots,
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
            session.status.total = session.status.started + self.estimate(session.host, &plan)?;
            let files = self.pass(session, plan)?;
            if files.is_empty() {
                return Ok(());
            }
            for file in files {
                if !session.options.dry_run
                    || dirty::mtime(
                        session.host,
                        &self.graph.dir.join(self.graph.path(file)),
                        self.graph.windows,
                    )?
                    .is_some()
                {
                    let required = self.dynamic_edges.get(&file).map_or(&[][..], Vec::as_slice);
                    dyndep::load(self.graph, file, required, session.host)?;
                }
                self.loaded.insert(file);
            }
        }
        Err(invalid("Too many Ninja dyndep planning passes"))
    }

    fn estimate(&self, host: &dyn Host, plan: &Plan) -> Result<usize, NinjaError> {
        let mut scan = self.scan.clone();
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
                scan.phony(host, self.graph, edge)?;
                continue;
            }
            let command = dirty::command(self.graph, edge, &self.logs.build)?;
            let check = check_dirty.check(&mut scan, edge, &command, &task.inputs)?;
            if check.dirty {
                count += 1;
                scan.changed.extend(edge.outputs());
            }
        }
        Ok(count)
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
    ) -> Result<Vec<NodeId>, NinjaError> {
        let mut jobs = Jobs::new(session.jobs, self.graph.pools.len());
        let mut dyndep = None;
        let mut error = None;
        let host = session.host;
        let (send, receive) = mpsc::channel();
        std::thread::scope(|scope| {
            loop {
                while !session.stop()
                    && error.is_none()
                    && dyndep.is_none()
                    && !jobs.slots.is_empty()
                {
                    let Some(id) = plan.ready.pop_front() else {
                        break;
                    };
                    let prepared = self.prepare(session, &mut plan, id, &mut jobs);
                    match prepared {
                        Ok(Ready::Dyndep(file)) => dyndep = Some(file),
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
                            let spawn =
                                std::thread::Builder::new().spawn_scoped(scope, move || {
                                    let result =
                                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                            || execute(host, &dir, windows, outputs, job),
                                        ))
                                        .ok();
                                    let _ = sender.send(result);
                                });
                            if let Err(err) = spawn {
                                error =
                                    Some(invalid(format!("Cannot start a Ninja worker: {err}")));
                            } else {
                                jobs.running += 1;
                            }
                        }
                        Err(err) => error = Some(err),
                    }
                }
                if jobs.running == 0 {
                    break;
                }
                let Ok(result) = receive.recv() else {
                    error = Some(invalid("A Ninja worker stopped without returning a result"));
                    break;
                };
                jobs.running -= 1;
                let Some(result) = result else {
                    error = Some(invalid("A Ninja worker stopped unexpectedly"));
                    continue;
                };
                jobs.release(&mut plan, result.job.pool, result.job.slot);
                self.complete(session, &mut plan, result);
            }
        });
        if let Some(error) = error {
            Err(error)
        } else if session.stop() {
            Ok(Vec::new())
        } else if let Some(file) = dyndep {
            let mut ready = vec![file];
            let mut seen = HashSet::from([file]);
            for id in plan.ready {
                if let Some(next) = plan
                    .tasks
                    .get(&id)
                    .filter(|task| !task.blocked)
                    .and_then(|task| task.dyndep)
                    && seen.insert(next)
                {
                    ready.push(next);
                }
            }
            Ok(ready)
        } else {
            Ok(Vec::new())
        }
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
        Ok(Ready::Command(Box::new(Job {
            id,
            command,
            check,
            slot,
            console,
            pool: edge.pool,
            label,
            previous,
        })))
    }

    fn complete(&mut self, session: &mut Session<'_>, plan: &mut Plan, completion: Completion) {
        let Completion {
            job,
            result,
            start,
            end,
            mtime,
        } = completion;
        let id = job.id;
        let command = &job.command;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut includes = std::collections::BTreeSet::new();
        let mut code = 1;
        let result = result
            .and_then(|output| {
                stdout = output.stdout;
                stderr = output.stderr;
                if command.deps == DepsMode::Msvc {
                    msvc::filter(
                        &mut stdout,
                        &command.msvc_prefix,
                        self.graph.windows,
                        &mut includes,
                    )?;
                    msvc::filter(
                        &mut stderr,
                        &command.msvc_prefix,
                        self.graph.windows,
                        &mut includes,
                    )?;
                }
                match output.results.first() {
                    Some(ProcessResult::Exited(0)) => Ok(()),
                    Some(ProcessResult::Exited(value)) => {
                        code = *value;
                        Err(invalid(format!("Command exited with status {value}")))
                    }
                    Some(ProcessResult::Signaled(value)) => {
                        code = 128 + *value;
                        if command.depfile.is_some() {
                            for &(node, before) in &job.check.before {
                                let path = self.graph.dir.join(self.graph.path(node));
                                if dirty::mtime(session.host, &path, self.graph.windows)
                                    .is_ok_and(|time| time != before)
                                {
                                    let _ = remove_optional(session.host, &path);
                                }
                            }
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
        for &(node, time, _) in &times {
            let path = self.graph.path(node);
            if command.deps != DepsMode::None {
                self.logs.deps.record(path, time.unwrap_or(0), &inputs)?;
            }
        }
        if command.deps == DepsMode::Gcc
            && let Some(path) = &command.depfile
        {
            remove_optional(host, path)?;
        }
        if let Some(path) = &command.rspfile {
            remove_optional(host, path)?;
        }
        for (node, time, changed) in times {
            self.logs.build.record(self.graph.path(node), entry);
            self.scan.set(self.graph, node, time, changed);
        }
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
    running: usize,
    pools: Vec<PoolJobs>,
}

impl Jobs {
    fn new(jobs: usize, pools: usize) -> Self {
        Self {
            slots: (0..jobs).collect(),
            running: 0,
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
}

struct Completion {
    job: Box<Job>,
    result: Result<RunOutput, NinjaError>,
    start: Duration,
    end: Duration,
    mtime: i64,
}

fn execute(
    host: &dyn Host,
    dir: &Path,
    windows: bool,
    outputs: Vec<std::path::PathBuf>,
    job: Box<Job>,
) -> Completion {
    let start = host.monotonic();
    let mut mtime = timestamp(host.now(), windows);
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
        let spec = if windows {
            windows_command(&job.command.line)?
        } else {
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), job.command.line.as_str().into()],
            }
        };
        let request = RunRequest {
            pipeline: vec![spec],
            cwd: dir.into(),
            env: host.env_all(),
            stdin: if job.console {
                Input::Inherit
            } else {
                Input::Null
            },
            stdout: if job.console {
                Output::Inherit
            } else {
                Output::Capture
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
        mtime = timestamp(host.now(), windows);
        Ok(host.run_bounded(&request, MAX_OUTPUT)?)
    })();
    Completion {
        job,
        result,
        start,
        end: host.monotonic(),
        mtime,
    }
}

fn windows_command(line: &str) -> Result<CommandSpec, NinjaError> {
    // Host accepts argv. Decode the Windows quoting rules before passing the arguments.
    let mut chars = line.chars().peekable();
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
    let mut args = args.into_iter();
    let program = args
        .next()
        .ok_or_else(|| invalid("Empty Windows command"))?;
    Ok(CommandSpec {
        program,
        args: args.collect(),
    })
}

pub(crate) fn lock(
    host: &dyn Host,
    dir: &Path,
) -> Result<Box<dyn wefti_host::FileLockGuard>, NinjaError> {
    Ok(host.lock_file(&dir.join(LOCK), None)?)
}

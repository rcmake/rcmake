//! Shadow interpreter for wrapper speculation.
//!
//! A foreground `try_compile` often runs inside a user wrapper, for example
//! `ocv_check_compiler_flag()` inside a loop over flags. When such a call returns,
//! a [`crate::ProbeCallReturnHook`] can predict the next probes: it copies the visible
//! state into a [`DryRunSeed`], takes the commands that run after the call as a
//! [`Continuation`], and runs them in a separate shadow [`Interp`] with
//! [`Interp::run_dry`].
//!
//! The shadow owns all of its state. It shares only immutable data with the
//! foreground: the user command definitions (`Arc`) and the registry. It discards
//! all diagnostics, has no trace, profiler, debugger, watches, replay, or hooks, and
//! stops at the first command that its restricted registry does not have. A shadow
//! result is only a prediction: the foreground runs every command itself.

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::Arc;

use indexmap::IndexMap;
use rcmake_base::{BString, fold_command_name};
use rcmake_diag::{Backtrace, PolicyMap};
use rcmake_model::{Cache, DirId, Target, TargetKind, TargetOrigin};
use rcmake_syntax::CommandInvocation;

use crate::code::Code;
use crate::flow::FlowFrameKind;
use crate::interp::BodyMode;
use crate::{
    CallSiteFrame, Command, Cx, Flow, Interp, InterpConfig, LedgerLevel, Registry, StopReason,
    UserCommandKind, hooks::ProbeCallReturnHook, services::SessionData, util::FxBuildHasher,
};

/// Most segments in a [`Continuation`].
const MAX_SEGMENTS: usize = 64;

/// Most commands that [`Continuation::may_reach_probe`] scans.
const MAX_SCAN: usize = 64;

/// Most remaining iterations of one `foreach()` loop in a [`Continuation`].
const MAX_ITERATIONS: usize = 4096;

/// Most value bytes of the remaining iterations of one `foreach()` loop.
const MAX_ITERATION_BYTES: usize = 1024 * 1024;

/// Most target names in a [`DryRunSeed`].
const MAX_TARGETS: usize = 65536;

/// State of a shadow interpreter.
pub(crate) struct DryRunState {
    /// First command that the restricted registry does not have.
    pub(crate) unsupported: Option<BString>,
    /// A live variable budget stopped the shadow.
    pub(crate) budget_hit: bool,
    /// Data that commands of the shadow add to ([`Cx::dry_run_data_mut`]).
    sink: Option<Box<dyn Any + Send + Sync>>,
}

/// Limits of one dry run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DryRunBudget {
    /// Most commands and loop iterations.
    pub steps: u64,
    /// Most nested command calls. The foreground limit applies when it is lower.
    pub recursion: u32,
    /// Most bytes of live variables. The foreground limit applies when it is lower.
    pub live_bytes: usize,
    /// Most bytes that the shadow host can hold for written files. The driver
    /// applies it to the host that it gives the shadow.
    pub overlay_bytes: usize,
}

impl Default for DryRunBudget {
    fn default() -> Self {
        Self {
            steps: 20_000,
            recursion: 256,
            live_bytes: 64 * 1024 * 1024,
            overlay_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Why a dry run stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DryRunStop {
    /// The shadow ran the complete continuation.
    Finished,
    /// The shadow used all of its steps, its recursion limit, or its variable budget.
    Budget,
    /// The shadow reached a command that its registry does not have. The name is
    /// lowercase.
    Unsupported(BString),
    /// A fatal error stopped the shadow.
    Error,
}

/// The foreground state that a shadow interpreter starts with.
///
/// [`Cx::dry_run_seed`] copies it at a call return. The shadow binds all variables in
/// one scope, so `set(... PARENT_SCOPE)` at the top level of the continuation has no
/// effect in the shadow.
///
/// The seed holds only the names of the targets that `if(TARGET)` finds at the call
/// site. The shadow makes each one an empty `INTERFACE` library with no properties.
/// Thus a restricted registry must never have a command that reads target
/// properties, for example `get_target_property()` or `get_property(TARGET)`: it
/// would read the empty stub, not the foreground target.
pub struct DryRunSeed {
    vars: Vec<(BString, BString)>,
    cache: Cache,
    commands: IndexMap<BString, Command, FxBuildHasher>,
    policies: PolicyMap,
    targets: BTreeSet<BString>,
    env: Vec<(BString, BString)>,
    source_dir: BString,
    binary_dir: BString,
}

impl DryRunSeed {
    /// Variables visible at the call site, sorted by name.
    #[must_use]
    pub fn vars(&self) -> &[(BString, BString)] {
        &self.vars
    }

    /// The host environment at the call site. The driver can give it to the host of
    /// the shadow.
    #[must_use]
    pub fn env(&self) -> &[(BString, BString)] {
        &self.env
    }

    /// Names of the targets and aliases that `if(TARGET)` finds in the shadow.
    #[must_use]
    pub fn targets(&self) -> &BTreeSet<BString> {
        &self.targets
    }
}

/// Session data and the result sink of one dry run.
#[derive(Default)]
pub struct DryRunSession {
    data: SessionData,
    sink: Option<Box<dyn Any + Send + Sync>>,
}

impl DryRunSession {
    /// An empty session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add session data of type `T`. Commands of the shadow read it with
    /// [`Cx::session_data`].
    pub fn add_session_data<T: Any + Send + Sync>(&mut self, value: T) {
        self.data
            .insert(std::any::TypeId::of::<T>(), Box::new(value));
    }

    /// Set the result sink. Commands of the shadow get it with
    /// [`Cx::dry_run_data_mut`], and [`DryRunOutcome::take_sink`] returns it.
    pub fn set_sink<T: Any + Send + Sync>(&mut self, sink: T) {
        self.sink = Some(Box::new(sink));
    }
}

/// Result of [`Interp::run_dry`].
pub struct DryRunOutcome {
    /// Why the dry run stopped.
    pub stop: DryRunStop,
    /// Steps that the shadow used.
    pub steps: u64,
    sink: Option<Box<dyn Any + Send + Sync>>,
}

impl DryRunOutcome {
    /// Take the result sink of type `T` that [`DryRunSession::set_sink`] set.
    pub fn take_sink<T: Any>(&mut self) -> Option<T> {
        let sink = self.sink.take()?;
        match (sink as Box<dyn Any>).downcast::<T>() {
            Ok(value) => Some(*value),
            Err(_) => None,
        }
    }
}

/// One part of a [`Continuation`].
#[derive(Clone, Debug)]
pub struct ContinuationSegment {
    kind: Segment,
}

#[derive(Clone, Debug)]
enum Segment {
    /// Commands `start..end` of `code`. A loop segment re-runs a `while()` loop from its
    /// `while` command.
    Commands {
        code: Code,
        start: usize,
        end: usize,
        looping: bool,
    },
    /// The iterations of a `foreach()` loop after the current one, with the exact
    /// bindings of the loop variables. The body is `start..end` of `code`.
    ForeachRest {
        code: Code,
        start: usize,
        end: usize,
        vars: Vec<BString>,
        iterations: Vec<Vec<Option<BString>>>,
        /// The bindings of the loop variables before the loop, restored when the
        /// loop ends (`CMP0124`).
        saved: Vec<(BString, Option<BString>)>,
    },
}

impl ContinuationSegment {
    /// The commands of the segment: the loop body for the rest of a `foreach()` loop.
    #[must_use]
    pub fn commands(&self) -> &[CommandInvocation] {
        let (code, start, end) = match &self.kind {
            Segment::Commands {
                code, start, end, ..
            }
            | Segment::ForeachRest {
                code, start, end, ..
            } => (code, *start, *end),
        };
        code.cmds.get(start..end).unwrap_or_default()
    }

    /// The number of remaining iterations of a `foreach()` loop segment.
    #[must_use]
    pub fn remaining_iterations(&self) -> Option<usize> {
        match &self.kind {
            Segment::ForeachRest { iterations, .. } => Some(iterations.len()),
            Segment::Commands { .. } => None,
        }
    }

    /// `true` for a loop segment: a `break()` before it skips it, and a `continue()`
    /// before it runs it.
    fn is_loop(&self) -> bool {
        match &self.kind {
            Segment::Commands { looping, .. } => *looping,
            Segment::ForeachRest { .. } => true,
        }
    }
}

/// The commands that the foreground runs after a call returns, as segments from the
/// innermost block to the outermost.
///
/// The segments are: the rest of the call site's sequence; for each enclosing
/// block at the same variable scope depth, the rest of the loop (`foreach` and
/// `while`) and the commands after the block; and, through each enclosing macro,
/// the commands after the macro call. The walk stops at a function body, at an
/// included or directory listfile, at a block with its own variable scope, or after
/// 64 segments.
#[derive(Clone, Debug, Default)]
pub struct Continuation {
    segments: Vec<ContinuationSegment>,
}

impl Continuation {
    /// The segments, from the innermost block to the outermost.
    #[must_use]
    pub fn segments(&self) -> &[ContinuationSegment] {
        &self.segments
    }

    /// `true` if one of the next 64 commands can run a probe: `try_compile`,
    /// `include`, `cmake_language`, a user command, a command that is not defined
    /// yet, or a command that the continuation defines.
    #[must_use]
    pub fn may_reach_probe(&self, cx: &Cx<'_>) -> bool {
        let mut defined = BTreeSet::new();
        let commands = self
            .segments
            .iter()
            .flat_map(ContinuationSegment::commands)
            .take(MAX_SCAN);
        for cmd in commands {
            let name = cmd.lower.as_slice();
            if matches!(name, b"function" | b"macro") {
                if let Some(first) = cmd.args.first() {
                    defined.insert(fold_command_name(&first.text));
                }
                continue;
            }
            if matches!(name, b"try_compile" | b"include" | b"cmake_language")
                || defined.contains(name)
            {
                return true;
            }
            match cx.interp.lookup_command(name) {
                Some(Command::Builtin(..)) => {}
                Some(Command::User(_)) => return true,
                None => {
                    if !crate::FLOW_CONTROL.contains(&name) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn push(&mut self, kind: Segment) -> bool {
        if self.segments.len() >= MAX_SEGMENTS {
            return false;
        }
        self.segments.push(ContinuationSegment { kind });
        true
    }

    fn push_commands(&mut self, code: &Code, start: usize, end: usize) -> bool {
        let end = end.min(code.len());
        self.push(Segment::Commands {
            code: code.clone(),
            start: start.min(end),
            end,
            looping: false,
        })
    }
}

impl Interp {
    /// Set (`Some`) or remove (`None`) the hook that runs when a call that ran a
    /// probe returns.
    pub fn set_probe_call_return_hook(&mut self, hook: Option<Arc<dyn ProbeCallReturnHook>>) {
        self.hooks.probe_return = hook;
    }

    /// The [`Code`] of the active sequence `cmds` from listfile `file`.
    fn code_for(&self, cmds: &Arc<[CommandInvocation]>, file: &Arc<[u8]>) -> Code {
        self.flow_frames
            .iter()
            .rev()
            .find(|frame| Arc::ptr_eq(&frame.code.cmds, cmds))
            .map_or_else(
                || Code::new(Arc::clone(cmds), Arc::clone(file)),
                |frame| frame.code.clone(),
            )
    }

    /// Run `continuation` in a new shadow interpreter. The foreground interpreter does
    /// not change.
    ///
    /// The shadow uses `config` (its host should keep writes in memory) with the
    /// limits of `budget`, and `registry` (usually [`Registry::restricted`]). It starts
    /// with the state of `seed` and the data of `session`. It discards all
    /// diagnostics and has no trace, profiler, debugger, watches, replay, or hooks.
    ///
    /// The recursion budget also caps the ceiling of `CMAKE_MAXIMUM_RECURSION_DEPTH`,
    /// so a seed variable cannot raise the limit above `budget.recursion`.
    ///
    /// `registry` must not have a command that reads target properties (for example
    /// `get_target_property()` or `get_property(TARGET)`): the targets of the shadow
    /// are empty stubs. See [`DryRunSeed`].
    #[must_use]
    pub fn run_dry(
        config: InterpConfig,
        registry: Arc<Registry>,
        seed: DryRunSeed,
        continuation: &Continuation,
        budget: &DryRunBudget,
        session: DryRunSession,
    ) -> DryRunOutcome {
        let mut config = config;
        let mut services = (*config.services).clone();
        services.step_budget = Some(budget.steps);
        services.provenance = LedgerLevel::Off;
        services.collect_annotations = false;
        services.track_usage = false;
        services.track_branches = false;
        services.track_compiler_identifications = false;
        services.speed.hermetic = crate::HermeticMode::Off;
        config.services = Arc::new(services);
        config.defines.clear();
        config.diag.sarif = false;
        config.limits.wall_budget = None;
        config.limits.max_recursion = config.limits.max_recursion.min(budget.recursion);
        config.limits.max_recursion_ceiling =
            config.limits.max_recursion_ceiling.min(budget.recursion);
        config.limits.max_live_variable_bytes =
            config.limits.max_live_variable_bytes.min(budget.live_bytes);

        let mut shadow = Self::with_registry(config, registry);
        shadow.dry_run = Some(Box::new(DryRunState {
            unsupported: None,
            budget_hit: false,
            sink: session.sink,
        }));
        shadow.session_data = session.data;
        shadow.parse_cache = None;
        let stop = shadow.seed_dry_run(seed);
        let stop = stop.unwrap_or_else(|| {
            shadow.run_segments(continuation);
            shadow.dry_run_stop()
        });
        let sink = shadow.dry_run.take().and_then(|state| state.sink);
        DryRunOutcome {
            stop,
            steps: shadow.steps,
            sink,
        }
    }

    /// Load `seed` into a new shadow. `Some` when the shadow must stop already.
    fn seed_dry_run(&mut self, seed: DryRunSeed) -> Option<DryRunStop> {
        self.project
            .set_root_dirs(seed.source_dir.clone(), seed.binary_dir.clone());
        self.project.cache = seed.cache;
        self.vars = crate::scope::VarStack::default();
        for (name, value) in seed.vars {
            if !self.store_var(&name, value) {
                return Some(DryRunStop::Budget);
            }
        }
        self.policies = crate::stack::LayeredStack::new(seed.policies);
        for (name, command) in seed.commands {
            match command {
                Command::User(user) => {
                    self.scripted.insert(name, Command::User(user));
                }
                // A saved built-in (`_name`) is the restricted registry's command of
                // the same name, if it has one.
                Command::Builtin(..) => {
                    let base = name
                        .iter()
                        .position(|byte| *byte != b'_')
                        .and_then(|start| name.get(start..))
                        .unwrap_or_default();
                    if let Some(builtin) = self.registry.get_lower(base) {
                        self.scripted.insert(
                            name,
                            Command::Builtin(builtin.func, builtin.flags, builtin.raw),
                        );
                    }
                }
            }
        }
        for name in seed.targets {
            let _ = self.project.add_target(Target::new(
                name,
                TargetKind::InterfaceLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Backtrace::default(),
                PolicyMap::default(),
            ));
        }
        None
    }

    /// Run the segments of `continuation` in order. A `break()` skips to after the
    /// next loop segment, a `continue()` skips to the next loop segment, and a
    /// `return()` ends the run.
    fn run_segments(&mut self, continuation: &Continuation) {
        enum Pending {
            Break,
            Continue,
        }
        let segments = continuation.segments();
        let mut pending = None;
        for (index, segment) in segments.iter().enumerate() {
            match pending {
                Some(Pending::Break) => {
                    if segment.is_loop() {
                        pending = None;
                    }
                    continue;
                }
                Some(Pending::Continue) if !segment.is_loop() => continue,
                _ => pending = None,
            }
            // `break()` and `continue()` check the enclosing loops.
            let loops = segments
                .iter()
                .skip(index.saturating_add(1))
                .filter(|segment| segment.is_loop())
                .count();
            let loops = u32::try_from(loops).unwrap_or(u32::MAX);
            self.loop_blocks = vec![loops];
            let result = match &segment.kind {
                Segment::Commands {
                    code, start, end, ..
                } => self.run_code(code, *start, *end, BodyMode::Nested),
                Segment::ForeachRest {
                    code,
                    start,
                    end,
                    vars,
                    iterations,
                    saved,
                } => {
                    self.loop_blocks = vec![loops.saturating_add(1)];
                    self.run_foreach_rest(code, *start, *end, vars, iterations, saved)
                }
            };
            if self.fatal {
                return;
            }
            match result {
                Ok(Flow::Normal) | Err(_) => {}
                Ok(Flow::Break) => pending = Some(Pending::Break),
                Ok(Flow::Continue) => pending = Some(Pending::Continue),
                Ok(Flow::Return { .. }) => return,
            }
        }
    }

    /// Run the body `start..end` of `code` once for each binding of `iterations`.
    /// When the loop ends normally, with `break()`, or with `return()`, restore the
    /// bindings of `saved` like the foreground loop does (`CMP0124`).
    fn run_foreach_rest(
        &mut self,
        code: &Code,
        start: usize,
        end: usize,
        vars: &[BString],
        iterations: &[Vec<Option<BString>>],
        saved: &[(BString, Option<BString>)],
    ) -> crate::CmdResult {
        let mut flow = Flow::Normal;
        for values in iterations {
            if self.fatal || !self.take_step() {
                return Err(crate::CmdError::Reported);
            }
            for (var, value) in vars.iter().zip(values) {
                match value {
                    Some(value) => self.define(var, value.clone()),
                    None => self.undefine(var),
                }
            }
            match self.run_body(code, start, end) {
                Ok(Flow::Normal | Flow::Continue) => {}
                Ok(Flow::Break) => break,
                Ok(ret @ Flow::Return { .. }) => {
                    flow = ret;
                    break;
                }
                Err(error) => {
                    if self.fatal {
                        return Err(error);
                    }
                }
            }
        }
        for (var, value) in saved {
            match value {
                Some(value) => self.define(var, value.clone()),
                None => self.undefine(var),
            }
        }
        Ok(flow)
    }

    fn dry_run_stop(&mut self) -> DryRunStop {
        let Some(state) = self.dry_run.as_mut() else {
            return DryRunStop::Error;
        };
        if let Some(name) = state.unsupported.take() {
            DryRunStop::Unsupported(name)
        } else if state.budget_hit
            || self.recursion_exceeded
            || matches!(
                self.stop_reason,
                Some(StopReason::StepBudgetExceeded { .. })
            )
        {
            DryRunStop::Budget
        } else if self.fatal {
            DryRunStop::Error
        } else {
            DryRunStop::Finished
        }
    }
}

impl Cx<'_> {
    /// `true` inside a shadow interpreter ([`Interp::run_dry`]).
    #[must_use]
    pub fn is_dry_run(&self) -> bool {
        self.interp.dry_run.is_some()
    }

    /// Note that a foreground `try_compile` probe ran. A shadow interpreter does not
    /// count probes.
    pub fn note_probe(&mut self) {
        if self.interp.dry_run.is_none() {
            self.interp.probe_epoch = self.interp.probe_epoch.wrapping_add(1);
        }
    }

    /// The result sink of type `T` of the running dry run.
    pub fn dry_run_data_mut<T: Any>(&mut self) -> Option<&mut T> {
        let sink = self.interp.dry_run.as_mut()?.sink.as_mut()?;
        (sink.as_mut() as &mut dyn Any).downcast_mut::<T>()
    }

    /// The commands that run after the call at `frame` returns. `frame` is the frame
    /// that a [`ProbeCallReturnHook`] gets. `None` when the call site is not known.
    #[must_use]
    pub fn continuation_after(&self, frame: &CallSiteFrame) -> Option<Continuation> {
        let interp = &*self.interp;
        let anchor = frame.scope_depth;
        let mut out = Continuation::default();
        let mut cmds = Arc::clone(&frame.cmds);
        let code = interp.code_for(&cmds, &frame.file);
        out.push_commands(&code, frame.index.saturating_add(1), frame.end);
        let mut level = interp.call_frames.len();
        let mut flows = interp.flow_frames.iter().rev().peekable();
        loop {
            while let Some(flow) = flows.next_if(|flow| flow.call_depth >= level) {
                if flow.call_depth != level
                    || !Arc::ptr_eq(&flow.code.cmds, &cmds)
                    || flow.scope_depth != anchor
                {
                    return Some(out);
                }
                let looped = match flow.kind {
                    FlowFrameKind::If | FlowFrameKind::Block => true,
                    FlowFrameKind::While { head } => out.push(Segment::Commands {
                        code: flow.code.clone(),
                        start: head,
                        end: head.saturating_add(1).min(flow.code.len()),
                        looping: true,
                    }),
                    FlowFrameKind::Foreach {
                        body_start,
                        foreach_base,
                    } => {
                        let frame = interp
                            .foreach_frames
                            .get(foreach_base)
                            .filter(|frame| frame.is_loop(&cmds, body_start));
                        // Without a frame (a loop with one iteration), the bindings
                        // that the loop restores are not known, so the continuation
                        // ends after the loop.
                        let (vars, iterations, saved, complete) = frame.map_or_else(
                            || (Vec::new(), Vec::new(), Vec::new(), false),
                            |frame| {
                                let (iterations, complete) =
                                    frame.remaining_bindings(MAX_ITERATIONS, MAX_ITERATION_BYTES);
                                match frame.saved_bindings(MAX_ITERATION_BYTES) {
                                    Some(saved) => {
                                        (frame.vars().to_vec(), iterations, saved, complete)
                                    }
                                    None => (frame.vars().to_vec(), iterations, Vec::new(), false),
                                }
                            },
                        );
                        let body_end = flow.resume.saturating_sub(1).max(body_start);
                        out.push(Segment::ForeachRest {
                            code: flow.code.clone(),
                            start: body_start,
                            end: body_end,
                            vars,
                            iterations,
                            saved,
                        }) && complete
                    }
                };
                if !looped || !out.push_commands(&flow.code, flow.resume, flow.end) {
                    return Some(out);
                }
            }
            // The top of the body at `level`. Only a macro body continues in its caller.
            let Some(caller) = level
                .checked_sub(1)
                .and_then(|index| interp.call_frames.get(index))
                .and_then(Option::as_ref)
            else {
                return Some(out);
            };
            if caller.kind != UserCommandKind::Macro
                || !Arc::ptr_eq(&caller.body, &cmds)
                || caller.scope_depth != anchor
            {
                return Some(out);
            }
            cmds = Arc::clone(&caller.cmds);
            let code = interp.code_for(&cmds, &caller.file);
            if !out.push_commands(&code, caller.index.saturating_add(1), caller.end) {
                return Some(out);
            }
            level -= 1;
        }
    }

    /// Copy the state that a shadow interpreter starts with. `None` when the visible
    /// variables are larger than `max_var_bytes` or the cache is larger than
    /// `max_cache_bytes` (names and values).
    #[must_use]
    pub fn dry_run_seed(&self, max_var_bytes: usize, max_cache_bytes: usize) -> Option<DryRunSeed> {
        let interp = &*self.interp;
        let visible = interp.vars.visible_in(interp.vars.depth());
        let mut bytes = 0_usize;
        let mut vars = Vec::with_capacity(visible.len());
        for (name, value) in visible {
            bytes = bytes.checked_add(name.len())?.checked_add(value.len())?;
            if bytes > max_var_bytes {
                return None;
            }
            vars.push((name.clone(), value.clone()));
        }
        let mut cache_bytes = 0_usize;
        for (name, entry) in interp.project.cache.iter() {
            cache_bytes = cache_bytes
                .checked_add(name.len())?
                .checked_add(entry.value.len())?;
            if cache_bytes > max_cache_bytes {
                return None;
            }
        }
        // The names that `if(TARGET)` finds from the current directory
        // (`Interp::target_exists`): its local imported targets and aliases, and
        // the global names. A local imported target of another directory is not
        // visible.
        let dir = interp.project.dir(interp.current_dir_id());
        let mut targets = BTreeSet::new();
        let names = dir.local_targets.keys().chain(
            interp
                .project
                .global_target_bindings()
                .map(|(name, _)| name),
        );
        for name in names {
            if targets.contains(name) {
                continue;
            }
            if targets.len() >= MAX_TARGETS {
                return None;
            }
            targets.insert(name.clone());
        }
        Some(DryRunSeed {
            vars,
            cache: interp.project.cache.clone(),
            commands: interp.scripted.clone(),
            policies: *interp.policies.top(),
            targets,
            env: interp.config.host.env_all(),
            source_dir: dir.source_dir.clone(),
            binary_dir: dir.binary_dir.clone(),
        })
    }
}

#[cfg(test)]
#[path = "dry_run_tests.rs"]
mod tests;

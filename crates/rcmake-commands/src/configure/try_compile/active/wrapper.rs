//! Wrapper speculation: predict the probes that run after a call that ran a probe.
//!
//! A project often runs its probes through its own functions and macros, for
//! example a function that checks one compiler flag and appends it to a list.
//! When such a call returns, [`WrapperSpeculator`] runs the commands that follow
//! the call in a shadow interpreter ([`Interp::run_dry`]). The shadow plans each
//! `try_compile` that it reaches without a build ([`plan`]), and the driver
//! queues the planned recipes on the speculative probe pool.
//!
//! A prediction never changes the result of the configure. The foreground runs
//! every command itself, and it takes a pool result only for an equal probe key.
//! A wrong prediction only uses CPU time in the background.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, Weak};

use rcmake_base::{BString, Limits, list};
use rcmake_build::BuildOutcome;
use rcmake_eval::{
    CallSiteFrame, CmdError, CmdResult, Cx, DryRunBudget, DryRunSession, Flow, Interp,
    InterpConfig, LedgerLevel, ProbeCacheMode, ProbeCallReturnHook, Registry,
};
use rcmake_expr::ExpandedArg;
use rcmake_host::{FileKind, Follow, OverlayHost, path};
use rcmake_model::{GeneratorKind, GeneratorSpec, PropertyMap};
use rcmake_store::Digest;

use crate::configure::probe_pool::{Peek, ProbeQueue, job_limit};

use super::super::args::{Options, Signature};
use super::super::cache::ObservedOutcome;
use super::super::child::{ChildConfig, child_registry};
use super::super::plan::{ProbeRecipe, compute_probe_key};
use super::super::{ProbeDirs, ProbeResult, apply_probe, first_source, probe_inputs};
use super::speculate::{PlannedJob, enqueue_planned, speculation_fanout_limit};
use super::{PreparedProbe, ProbeRuntime, compiler};

/// Most bytes of the variables that a shadow interpreter starts with.
const MAX_SEED_VAR_BYTES: usize = 8 << 20;
/// Most bytes of the cache that a shadow interpreter starts with.
const MAX_SEED_CACHE_BYTES: usize = 4 << 20;
/// Most predictions that wait for the foreground.
const MAX_PREDICTED: usize = 256;
/// Refills after which a prediction that the foreground did not reach is stale.
const STALE_GENERATIONS: u64 = 8;

/// The commands that a shadow interpreter runs as the foreground does. Each other
/// command, for example `add_library()` or `execute_process()`, stops the shadow.
///
/// The list must never have a command that reads target properties, for example
/// `get_target_property()`: the targets of a shadow are empty stubs.
const SHADOW_COMMANDS: &[&[u8]] = &[
    b"if",
    b"elseif",
    b"else",
    b"endif",
    b"foreach",
    b"endforeach",
    b"while",
    b"endwhile",
    b"block",
    b"endblock",
    b"break",
    b"continue",
    b"return",
    b"function",
    b"endfunction",
    b"macro",
    b"endmacro",
    b"set",
    b"unset",
    b"string",
    b"list",
    b"math",
    b"cmake_parse_arguments",
    b"get_filename_component",
    b"separate_arguments",
    b"cmake_policy",
    b"include_guard",
    b"try_compile",
];

/// The `file()` subcommands that a shadow interpreter runs on its overlay host.
const SHADOW_FILE_COMMANDS: &[&[u8]] = &[
    b"WRITE",
    b"APPEND",
    b"READ",
    b"STRINGS",
    b"RELATIVE_PATH",
    b"TO_CMAKE_PATH",
    b"TO_NATIVE_PATH",
    b"MAKE_DIRECTORY",
    b"REMOVE",
    b"GLOB",
];

/// The registry of a shadow interpreter.
fn shadow_registry() -> Arc<Registry> {
    static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();
    Arc::clone(REGISTRY.get_or_init(|| {
        Arc::new(child_registry().restricted(
            SHADOW_COMMANDS,
            &[
                (b"message", shadow_message),
                (b"file", shadow_file),
                (b"include", shadow_include),
                (b"get_property", shadow_get_property),
                (b"get_cmake_property", shadow_get_cmake_property),
            ],
        ))
    }))
}

/// Stop the shadow interpreter. The driver keeps the probes planned before.
fn stop(cx: &mut Cx<'_>) -> CmdError {
    cx.set_fatal();
    CmdError::Reported
}

/// Run the command `name` of the full registry.
fn delegate(cx: &mut Cx<'_>, name: &[u8], args: &[ExpandedArg]) -> CmdResult {
    match child_registry().get(name) {
        Some((command, _)) => command(cx, args),
        None => Err(stop(cx)),
    }
}

/// `message()` prints nothing. An error message stops the shadow.
fn shadow_message(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    match args.first().map(|arg| arg.value.as_slice()) {
        Some(b"FATAL_ERROR" | b"SEND_ERROR") => Err(stop(cx)),
        _ => Ok(Flow::Normal),
    }
}

/// `file()` with the subcommands of [`SHADOW_FILE_COMMANDS`].
fn shadow_file(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let allowed = args
        .first()
        .is_some_and(|arg| SHADOW_FILE_COMMANDS.contains(&arg.value.as_slice()));
    if !allowed {
        return Err(stop(cx));
    }
    delegate(cx, b"file", args)
}

/// `get_property()` for the `GLOBAL`, `CACHE`, and `VARIABLE` scopes.
fn shadow_get_property(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let scope = args.get(1).map(|arg| arg.value.as_slice());
    if !matches!(scope, Some(b"GLOBAL" | b"CACHE" | b"VARIABLE")) {
        return Err(stop(cx));
    }
    ensure_shadow_project(cx);
    delegate(cx, b"get_property", args)
}

/// `get_cmake_property()` with the global state of the foreground.
fn shadow_get_cmake_property(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    ensure_shadow_project(cx);
    delegate(cx, b"get_cmake_property", args)
}

/// `include()` of a file in `<CMAKE_ROOT>/Modules` only.
fn shadow_include(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let Some(name) = args.first().map(|arg| arg.value.clone()) else {
        return Err(stop(cx));
    };
    let modules = cx.cmake_root().join("Modules");
    if !includes_stock_module(cx, &modules, &name) {
        return Err(stop(cx));
    }
    delegate(cx, b"include", args)
}

/// Check that `include(<name>)` reads a file in `modules`. A relative name is a
/// module name, and `CMAKE_MODULE_PATH` comes first in the search.
///
/// The check finds the file that `include()` reads, as `cmMakefile::GetModulesFile`
/// finds it, and requires that its canonical path is in the canonical `modules`
/// directory. A `..` component or a symbolic link cannot move the file out. A
/// relative `CMAKE_MODULE_PATH` entry, or an entry with a `..` component, stops
/// the shadow.
pub(super) fn includes_stock_module(cx: &Cx<'_>, modules: &Path, name: &[u8]) -> bool {
    let host = cx.host();
    let normal = |file: &Path| {
        file.components()
            .all(|part| !matches!(part, Component::ParentDir | Component::CurDir))
    };
    let is_file = |file: &Path| {
        host.metadata(file, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    };
    let native = path::to_native(name);
    if !normal(&native) {
        return false;
    }
    let file = if native.is_absolute() {
        native
    } else {
        let mut module = name.to_vec();
        module.extend_from_slice(b".cmake");
        let module = path::to_native(&module);
        let search = cx
            .peek_var(b"CMAKE_MODULE_PATH")
            .cloned()
            .unwrap_or_default();
        let mut found = None;
        for dir in list::split(&search, list::Empty::Drop) {
            let dir = path::to_native(&dir);
            if !dir.is_absolute() || !normal(&dir) {
                return false;
            }
            let candidate = dir.join(&module);
            if is_file(&candidate) {
                found = Some(candidate);
                break;
            }
        }
        found.unwrap_or_else(|| modules.join(module))
    };
    let (Ok(stock), Ok(canonical)) = (host.canonicalize(modules), host.canonicalize(&file)) else {
        return false;
    };
    canonical.starts_with(&stock) && is_file(&canonical)
}

/// The foreground facts that a shadow interpreter needs, as its session data.
pub(super) struct ShadowProject {
    generator: Option<GeneratorKind>,
    generator_spec: GeneratorSpec,
    global: PropertyMap,
    /// The limits of the foreground. The probe key contains them.
    pub(super) limits: Limits,
}

impl ShadowProject {
    fn new(cx: &mut Cx<'_>) -> Self {
        let limits = cx.limits().clone();
        let model = cx.project();
        Self {
            generator: model.generator,
            generator_spec: model.generator_spec.clone(),
            global: model.global.props.clone(),
            limits,
        }
    }
}

/// Copy the generator and the global properties of the foreground into the shadow,
/// once, before the first command that reads them.
fn ensure_shadow_project(cx: &mut Cx<'_>) {
    let Some(sink) = cx.dry_run_data_mut::<DryRunSink>() else {
        return;
    };
    if std::mem::replace(&mut sink.initialized, true) {
        return;
    }
    let Some(project) = cx.session_data::<ShadowProject>() else {
        return;
    };
    let (generator, spec, global) = (
        project.generator,
        project.generator_spec.clone(),
        project.global.clone(),
    );
    let model = cx.project();
    model.generator = generator;
    model.generator_spec = spec;
    model.global.props = global;
}

/// The limits that a probe key contains: the limits of the foreground also in a
/// shadow interpreter.
pub(super) fn effective_limits<'a>(cx: &'a Cx<'_>) -> &'a Limits {
    if cx.is_dry_run()
        && let Some(project) = cx.session_data::<ShadowProject>()
    {
        return &project.limits;
    }
    cx.limits()
}

/// A probe that a shadow interpreter planned.
pub(super) struct PlannedProbe {
    recipe: ProbeRecipe,
    pub(super) key: Digest,
    compiler: Arc<compiler::CompilerEvidence>,
    child: ChildConfig,
    bound: BTreeSet<PathBuf>,
    target: String,
    dir_len: usize,
    /// The environment of the test project: the environment of the shadow.
    environment: Vec<(BString, BString)>,
    /// The pool or the store has the result already.
    known: bool,
}

/// The result sink of one shadow run.
#[derive(Default)]
pub(super) struct DryRunSink {
    pub(super) planned: Vec<PlannedProbe>,
    /// [`ensure_shadow_project`] ran.
    initialized: bool,
}

/// A probe key that a shadow interpreter predicted.
#[derive(Clone, Copy)]
struct Prediction {
    /// The refill that predicted the key.
    generation: u64,
    /// Wrapper speculation queued the job of the key. Only such a job is retired
    /// on a misprediction: the stock check-module lookahead owns the other jobs.
    queued: bool,
}

/// The predictions that wait for the foreground.
#[derive(Default)]
pub(super) struct WrapperState {
    /// Predicted probe keys.
    predicted: BTreeMap<Digest, Prediction>,
    generation: u64,
    /// The last foreground probe was not predicted, so the next call return refills.
    force_refill: bool,
    /// The last foreground probe missed the persistent store. A shadow runs only
    /// after such a probe: after a store hit, the next probes are most likely
    /// stored too, so a shadow would cost time and memory and save nothing.
    store_missed: bool,
    /// Planned (`true`) and foreground (`false`) probe keys in order.
    #[cfg(test)]
    pub(super) trail: Vec<(bool, Digest)>,
}

/// Counts of wrapper speculation for `RCMAKE_PROBE_STATS=1`.
#[derive(Default)]
pub(super) struct WrapperStats {
    /// Probes that a shadow interpreter planned.
    pub(super) planned: AtomicU64,
    /// Foreground probes that took a predicted pool result.
    pub(super) adopted: AtomicU64,
    /// Queued predictions that a misprediction removed.
    pub(super) retired: AtomicU64,
    /// Planned probes that the pool did not queue.
    pub(super) rejected: AtomicU64,
}

impl WrapperStats {
    /// The fields of the summary line, with a leading space.
    pub(super) fn fields(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        format!(
            " wrapper_planned={} wrapper_adopted={} wrapper_retired={} wrapper_rejected={}",
            load(&self.planned),
            load(&self.adopted),
            load(&self.retired),
            load(&self.rejected)
        )
    }
}

impl ProbeRuntime {
    /// Note a foreground probe with `key`. Return whether a shadow predicted it.
    ///
    /// A foreground probe that no shadow predicted shows that the predictions
    /// went a different way, so the queued predictions are removed and the next
    /// call return refills.
    pub(super) fn observe_foreground_probe(&self, key: Digest) -> bool {
        let mut state = self.wrapper.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        state.trail.push((false, key));
        if state.predicted.remove(&key).is_some() {
            return true;
        }
        state.force_refill = true;
        let stale = std::mem::take(&mut state.predicted);
        drop(state);
        self.retire(&stale);
        false
    }

    /// Note whether the persistent store had the result of the last foreground
    /// probe.
    pub(super) fn note_foreground_lookup(&self, stored: bool) {
        self.wrapper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .store_missed = !stored;
    }

    /// Note that a predicted foreground probe took its result from the pool.
    pub(super) fn note_adopted(&self) {
        self.wrapper_stats.adopted.fetch_add(1, Ordering::Relaxed);
    }

    /// Remove the queued jobs of the `stale` predictions that wrapper speculation
    /// queued.
    fn retire(&self, stale: &BTreeMap<Digest, Prediction>) {
        let queued: BTreeSet<Digest> = stale
            .iter()
            .filter(|(_, prediction)| prediction.queued)
            .map(|(key, _)| *key)
            .collect();
        if queued.is_empty() {
            return;
        }
        if let Some(queue) = self.probe_queue() {
            let retired = queue.retire_pending(|key| queued.contains(key));
            self.wrapper_stats
                .retired
                .fetch_add(retired as u64, Ordering::Relaxed);
        }
    }

    /// The gates of [`PreparedProbe::queue`] and of the pool for a foreground call.
    fn speculation_allowed(&self, cx: &Cx<'_>) -> bool {
        !matches!(self.mode, ProbeCacheMode::Verify | ProbeCacheMode::ReadOnly)
            && !cx.observes_command_execution()
            && cx.trace_config().is_none()
            && matches!(cx.services().provenance, LedgerLevel::Off)
            && !cx.services().collect_annotations
            && !self
                .host
                .env_get(b"RCMAKE_ORACLE_MODE")
                .is_some_and(|value| value == b"1")
            && job_limit(self.host.as_ref(), 0, self.probe_jobs).requested > 1
    }
}

/// The hook that runs a shadow interpreter when a call that ran a probe returns.
pub(in crate::configure) struct WrapperSpeculator {
    runtime: Weak<ProbeRuntime>,
}

impl WrapperSpeculator {
    /// A hook for the probes of `runtime`.
    pub(in crate::configure) fn new(runtime: &Arc<ProbeRuntime>) -> Self {
        Self {
            runtime: Arc::downgrade(runtime),
        }
    }
}

impl ProbeCallReturnHook for WrapperSpeculator {
    fn probe_call_returned(&self, cx: &mut Cx<'_>, frame: &CallSiteFrame) {
        if let Some(runtime) = self.runtime.upgrade() {
            speculate(&runtime, cx, frame);
        }
    }
}

/// Run the commands after the call at `frame` in a shadow interpreter, and queue
/// the probes that it plans.
fn speculate(runtime: &Arc<ProbeRuntime>, cx: &mut Cx<'_>, frame: &CallSiteFrame) {
    if cx.is_dry_run() || !runtime.speculation_allowed(cx) {
        return;
    }
    let Some(queue) = runtime.probe_queue() else {
        return;
    };
    if !queue.has_capacity() {
        return;
    }
    let window = speculation_fanout_limit(cx);
    let outstanding = {
        let state = runtime
            .wrapper
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !state.store_missed {
            return;
        }
        if !state.force_refill && state.predicted.len().saturating_mul(2) >= window {
            return;
        }
        state.predicted.len()
    };
    let Some(continuation) = cx.continuation_after(frame) else {
        return;
    };
    if !continuation.may_reach_probe(cx) {
        return;
    }
    let Some(seed) = cx.dry_run_seed(MAX_SEED_VAR_BYTES, MAX_SEED_CACHE_BYTES) else {
        return;
    };
    let budget = DryRunBudget::default();
    let config = shadow_config(cx, &budget);
    let mut session = DryRunSession::new();
    session.add_session_data(Arc::clone(runtime));
    session.add_session_data(ShadowProject::new(cx));
    session.set_sink(DryRunSink::default());
    let mut outcome = Interp::run_dry(
        config,
        shadow_registry(),
        seed,
        &continuation,
        &budget,
        session,
    );
    let Some(sink) = outcome.take_sink::<DryRunSink>() else {
        return;
    };
    submit(
        runtime,
        cx,
        &queue,
        sink.planned,
        window.saturating_sub(outstanding),
    );
}

/// The configuration of a shadow interpreter for the foreground `cx`.
fn shadow_config(cx: &Cx<'_>, budget: &DryRunBudget) -> InterpConfig {
    InterpConfig {
        services: Arc::new(cx.services().clone()),
        host: Arc::new(OverlayHost::dry_run(cx.host_arc(), budget.overlay_bytes)),
        mode: cx.mode(),
        cmake_root: cx.cmake_root().to_path_buf(),
        cmake_command: path::to_native(cx.peek_var(b"CMAKE_COMMAND").map_or(&[][..], |v| v)),
        cwd: cx.current_binary_dir(),
        limits: cx.limits().clone(),
        diag: rcmake_diag::DiagOptions {
            initial_state: *cx.diag_state(),
            ..Default::default()
        },
        defines: Vec::new(),
        script_args: Vec::new(),
    }
}

/// Queue up to `slots` planned probes that the pool and the store do not have.
fn submit(
    runtime: &ProbeRuntime,
    cx: &Cx<'_>,
    queue: &ProbeQueue,
    planned: Vec<PlannedProbe>,
    mut slots: usize,
) {
    let mut state = runtime
        .wrapper
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    state.generation = state.generation.wrapping_add(1);
    state.force_refill = false;
    let generation = state.generation;
    let oldest = generation.saturating_sub(STALE_GENERATIONS);
    let stale: BTreeMap<Digest, Prediction> = state
        .predicted
        .iter()
        .filter(|(_, prediction)| prediction.generation < oldest)
        .map(|(key, prediction)| (*key, *prediction))
        .collect();
    state.predicted.retain(|key, _| !stale.contains_key(key));
    for planned in planned {
        #[cfg(test)]
        state.trail.push((true, planned.key));
        if slots == 0 || state.predicted.len() >= MAX_PREDICTED || !queue.has_capacity() {
            continue;
        }
        if state.predicted.contains_key(&planned.key) {
            continue;
        }
        let prediction = |queued| Prediction { generation, queued };
        if planned.known || !matches!(queue.peek(planned.key), Peek::Absent) {
            // Another job has the key, or the store has its result.
            state.predicted.insert(planned.key, prediction(false));
            continue;
        }
        let job = PlannedJob {
            recipe: planned.recipe,
            environment: planned.environment,
            compiler: planned.compiler,
            target: &planned.target,
            child: &planned.child,
            bound: planned.bound,
            allow_failure: true,
            target_dir_len: planned.dir_len,
            wrapper: true,
        };
        if enqueue_planned(runtime, cx, queue, job) {
            state.predicted.insert(planned.key, prediction(true));
            slots -= 1;
        } else {
            runtime
                .wrapper_stats
                .rejected
                .fetch_add(1, Ordering::Relaxed);
        }
    }
    drop(state);
    runtime.retire(&stale);
}

/// Plan a `try_compile()` in a shadow interpreter without a build.
///
/// Record the recipe and the key of the probe in the [`DryRunSink`], predict its
/// result, and apply the prediction as the foreground applies a result. A
/// complete pool result or a stored result gives the prediction. Otherwise the
/// prediction is a successful build with no output.
pub(in crate::configure::try_compile) fn plan(
    cx: &mut Cx<'_>,
    signature: &Signature<'_>,
    options: &Options<'_>,
    dirs: &ProbeDirs,
    build_var: &[u8],
) -> Result<(), CmdError> {
    ensure_shadow_project(cx);
    let Some(inputs) = probe_inputs(cx, signature, options, dirs, build_var, None)? else {
        return Ok(());
    };
    // The targets of a shadow are empty stubs, so their imports are not known.
    if !inputs.imports.is_empty() {
        return Err(stop(cx));
    }
    let target = inputs.target.as_ref().map(|target| target.as_slice());
    let prepared = if inputs.seed.cache_ops.is_empty() {
        PreparedProbe::prepare(
            cx,
            signature,
            options,
            dirs,
            target,
            &inputs.seed,
            &inputs.imports,
        )
    } else {
        None
    };
    let mut predicted = None;
    if let Some(probe) = prepared {
        let key = compute_probe_key(&probe.recipe);
        let (outcome, known) = predict(&probe, cx, key);
        predicted = outcome;
        let mut child = ChildConfig::new(cx, dirs, inputs.seed);
        // The configuration must not keep the overlay alive in a queued job, and the
        // test project gets the limits of the foreground.
        child.rehost(
            Arc::clone(&probe.runtime.host),
            effective_limits(cx).clone(),
        );
        let target = inputs
            .target
            .as_ref()
            .map(|target| String::from_utf8_lossy(target).into_owned())
            .unwrap_or_default();
        let runtime = Arc::clone(&probe.runtime);
        let environment = cx.host().env_all();
        if let Some(sink) = cx.dry_run_data_mut::<DryRunSink>() {
            sink.planned.push(PlannedProbe {
                recipe: probe.recipe,
                key,
                compiler: probe.compiler,
                child,
                bound: probe.bound,
                target,
                dir_len: dirs.source.as_os_str().len(),
                environment,
                known,
            });
            runtime
                .wrapper_stats
                .planned
                .fetch_add(1, Ordering::Relaxed);
        }
    }
    let outcome = predicted.unwrap_or_else(|| ObservedOutcome {
        max_start_depth: u32::MAX,
        compiled: true,
        exit_code: 0,
        output: Vec::new(),
        artifact: None,
        diagnostics: Vec::new(),
    });
    let result = ProbeResult {
        max_start_depth: outcome.max_start_depth,
        outcome: BuildOutcome {
            success: outcome.compiled,
            exit_code: outcome.exit_code,
            ..Default::default()
        },
        output: outcome.output.into(),
        diagnostics: BString::default(),
        artifact: None,
        failure: None,
    };
    apply_probe(
        cx,
        options,
        dirs,
        (build_var, None),
        (&inputs.variables, first_source(signature)),
        result,
    )
}

/// Predict the result of `probe`: a complete pool result, then a stored result.
/// The flag tells whether the pool or the store has the result.
fn predict(probe: &PreparedProbe, cx: &Cx<'_>, key: Digest) -> (Option<ObservedOutcome>, bool) {
    let runtime = &probe.runtime;
    let host = cx.host();
    if let Some(queue) = runtime.probe_queue() {
        match queue.peek_with(key, |recipe, outcome| {
            super::super::cache::rebind_speculation_peek(host, &probe.recipe, recipe, outcome)
        }) {
            Peek::Done(Some(outcome)) => return (Some(outcome), true),
            Peek::Done(None) | Peek::Pending | Peek::Running => return (None, true),
            Peek::Absent => {}
        }
    }
    if runtime.mode == ProbeCacheMode::Off {
        return (None, false);
    }
    let stored =
        runtime
            .cache
            .lookup_uncounted_for_probe(host, &runtime.store, &probe.recipe, false);
    let known = stored.is_some();
    (stored, known)
}

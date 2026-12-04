//! Core CMake 4.5.1 interpreter runtime, variable/policy/diagnostic scope stacks,
//! control flow (`if`, `foreach`, `while`, `function`, `macro`, `block`, `return`,
//! `break`, `continue`), `include`, `message`, and the builtin [`Cx`] API (ADR-005).
//!
//! # Architecture
//!
//! - [`Interp`] owns four independent stacks: variable scopes, policies, diagnostics,
//!   and the execution [`Backtrace`].
//! - The executor runs a flat command list. Block structure (`if`/`endif` and so on) is
//!   computed once per listfile, so block bodies run without copying.
//! - Built-in commands receive expanded arguments through [`BuiltinFn`] and talk to the
//!   interpreter only through [`Cx`].
//! - Argument expansion and condition evaluation go through `wefti_expr::expand_args` and
//!   `wefti_expr::eval_condition`. [`Interp`] implements [`ExpandEnv`] and [`CondEnv`].

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use wefti_base::{BString, Limits, fold_command_name};
use wefti_diag::{
    Backtrace, DiagEngine, DiagOptions, DiagState, PolicyMap, RenderOptions, SourceMap,
};
use wefti_expr::{CondEnv, CondError, ExpandEnv, ExpandError, ExpandedArg};
use wefti_host::Host;
use wefti_model::{CacheType, DirId, ProjectModel, PropertyMap};
use wefti_regex::RegexCache;
use wefti_syntax::{Argument, CommandInvocation};

/// Shared keyword argument parser helpers (`cmArgumentParser`-style) for command families.
pub mod args;

mod access;
mod branch_coverage;
mod builtins;
mod code;
mod configure_log;
mod cx;
pub mod debug;
mod digest;
mod dry_run;
mod env;
mod file_lock;
pub mod find_trace;
mod flow;
pub mod hermetic;
mod hooks;
mod interp;
#[cfg(feature = "replay")]
pub mod journal;
#[cfg(not(feature = "replay"))]
mod journal;
mod profiler;
mod provenance;
mod scope;
mod services;
mod stack;
pub mod stack_guard;
mod usage_track;
mod util;

#[cfg(test)]
mod tests;

pub use branch_coverage::{BranchCoverage, BranchState, MAX_BRANCH_RECORDS};
pub use code::SharedParseCache;
pub use configure_log::{FindEvent, TryBuildOutcome, TryCompileEvent, TryRunOutcome};
pub use cx::Cx;
pub use dry_run::{
    Continuation, ContinuationSegment, DryRunBudget, DryRunOutcome, DryRunSeed, DryRunSession,
    DryRunStop,
};
pub use env::CxEnv;
pub use file_lock::FileLockScope;
pub use find_trace::{FindTraceLevel, FindTraceLimits, FindTraceStore};
pub use flow::ForeachLookahead;
pub use hooks::{ProbeCallReturnHook, TraceConfig, TraceFormat, WatchAccess};
pub use interp::StopReason;
pub use profiler::{CommandProfiler, CommandSample, SampleKind};
pub use profiler::{EvalPhase, EvalPhaseProfiler, EvalPhaseSpan};
pub use provenance::{ValuePreview, VarEvent, VarLedger, VarOp, VarWrite};
pub use services::{
    CancelToken, FetchLockMode, HermeticMode, InlayFact, InlayFacts, LedgerLevel, ProbeCacheMode,
    Services, Site, SpeedOptions,
};
pub use usage_track::{
    LocalVarWrite, MAX_LOCAL_WRITES, MAX_PACKAGE_NAMES, MAX_PACKAGE_RECORDS, MAX_PROJECT_FILES,
    MAX_USAGE_NAMES, PackageEffectRecord, UsageSite, UsageSnapshot, is_bookkeeping_var,
};
pub use wefti_model::Binding;

/// Timeout shared by build-tool `--version` probes and configure no-op replay.
pub const VERSION_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Captured-output limit shared by build-tool `--version` probes and configure no-op replay.
pub const VERSION_QUERY_OUTPUT_LIMIT: usize = 4096;

use code::Code;
use scope::VarStack;
use stack::LayeredStack;

/// Signature of every built-in CMake command registered in [`Registry`].
pub type BuiltinFn = fn(&mut Cx<'_>, &[ExpandedArg]) -> CmdResult;

/// Check expanded arguments before a built-in command runs.
pub type BuiltinGuard = fn(&mut Cx<'_>, &[ExpandedArg]) -> Result<(), CmdError>;

/// Result returned by every built-in command.
pub type CmdResult = Result<Flow, CmdError>;

/// Structured control-flow transfer emitted by commands (`break`, `continue`, `return`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Continue normal sequential execution.
    Normal,
    /// Break out of the innermost `foreach` or `while` loop.
    Break,
    /// Jump to the next iteration of the innermost `foreach` or `while` loop.
    Continue,
    /// Return from the innermost `function`, `include` file, or directory, optionally
    /// propagating variable names across variable scopes (`CMP0140`).
    Return {
        /// Variable names passed to `return(PROPAGATE ...)`.
        propagate: Option<Vec<BString>>,
    },
}

/// Error returned by a built-in command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdError {
    /// Renders `<command> <text>` as an error (`cmExecutionStatus::SetError`). The command
    /// name is spelled as written at the call site, as in CMake.
    Status(BString),
    /// The command already issued its own diagnostic(s) through [`Cx::issue`].
    Reported,
}

impl CmdError {
    /// Create an error that the evaluator reports with the command name.
    pub fn status(message: impl Into<BString>) -> Self {
        Self::Status(message.into())
    }
}

/// Metadata flags for a registered command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdFlags {
    /// `true` if this command is allowed in `-P` script mode.
    pub scriptable: bool,
}

/// Registry of built-in commands indexed by ASCII-lowercased name.
#[derive(Clone, Default)]
pub struct Registry {
    builtins: IndexMap<BString, Builtin, util::FxBuildHasher>,
    guards: Vec<(BString, BuiltinGuard)>,
}

#[derive(Clone, Copy)]
struct Builtin {
    func: BuiltinFn,
    flags: CmdFlags,
    raw: bool,
    #[cfg(feature = "replay")]
    replay: bool,
    /// Whether a replay unit may run this standard implementation (see
    /// `journal::unit`). Registering a replacement clears it.
    #[cfg(feature = "replay")]
    unit: bool,
}

impl Registry {
    /// Set the guard for a built-in command.
    pub fn guard(&mut self, name: &'static str, check: BuiltinGuard) {
        let key = fold_command_name(name.as_bytes());
        if let Some((_, existing)) = self.guards.iter_mut().find(|(k, _)| *k == key) {
            *existing = check;
        } else {
            self.guards.push((key, check));
        }
    }

    pub(crate) fn get_guard(&self, name: &[u8]) -> Option<BuiltinGuard> {
        if self.guards.is_empty() {
            return None;
        }
        self.guards
            .iter()
            .find(|(k, _)| k.as_slice() == name)
            .or_else(|| {
                let stripped = name.strip_prefix(b"_")?;
                self.guards.iter().find(|(k, _)| k.as_slice() == stripped)
            })
            .map(|(_, guard)| *guard)
    }

    /// Register a built-in command under its canonical lowercase name.
    ///
    /// A later registration of the same name replaces the earlier one (also one from
    /// [`Self::add_raw`]). `wefti-ctest` uses this to override `add_test`,
    /// `set_tests_properties`, `subdirs`, and other commands after
    /// `wefti_commands::register_all`.
    pub fn add(&mut self, name: &'static str, func: BuiltinFn, flags: CmdFlags) {
        self.insert(name, func, flags, false);
    }

    /// Register a built-in command that expands its own arguments, as CMake commands
    /// that take `cmListFileArgument`s do (`cmake_language`, so that
    /// `cmake_language(DEFER CALL)` keeps the call arguments unexpanded).
    ///
    /// The evaluator does not expand the arguments of such a command and passes an
    /// empty argument slice. The command reads [`Cx::raw_args`] and expands them with
    /// [`Cx::expand_raw_args`].
    pub fn add_raw(&mut self, name: &'static str, func: BuiltinFn, flags: CmdFlags) {
        self.insert(name, func, flags, true);
    }

    fn insert(&mut self, name: &str, func: BuiltinFn, flags: CmdFlags, raw: bool) {
        self.builtins.insert(
            fold_command_name(name.as_bytes()),
            Builtin {
                func,
                flags,
                raw,
                #[cfg(feature = "replay")]
                replay: false,
                #[cfg(feature = "replay")]
                unit: false,
            },
        );
    }

    /// `true` if the command was registered with [`Self::add_raw`].
    #[must_use]
    pub fn takes_raw_args(&self, name: &[u8]) -> bool {
        self.get_lower(&fold_command_name(name))
            .is_some_and(|b| b.raw)
    }

    /// Look up a built-in command by any-case name.
    #[must_use]
    pub fn get(&self, name: &[u8]) -> Option<(BuiltinFn, CmdFlags)> {
        self.get_lower(&fold_command_name(name))
            .map(|b| (b.func, b.flags))
    }

    fn get_lower(&self, name: &[u8]) -> Option<Builtin> {
        self.builtins.get(name).copied()
    }

    /// All registered lowercase names in sorted order.
    pub fn names(&self) -> impl Iterator<Item = &BString> {
        let mut keys: Vec<&BString> = self.builtins.keys().collect();
        keys.sort_unstable();
        keys.into_iter()
    }

    /// A registry with only the commands of `allow` (any case) that this registry
    /// has, and then each command of `overrides` with its replacement function.
    ///
    /// The shadow interpreter of [`Interp::run_dry`] uses such a registry: a command
    /// that the restricted registry does not have stops the dry run with
    /// [`DryRunStop::Unsupported`]. Guards of the allowed commands are kept, once
    /// for each command when `allow` names a command more than once.
    ///
    /// An override keeps the `scriptable` flag of the replaced command, and is
    /// scriptable when this registry does not have the command. An override always
    /// takes expanded arguments, also when the replaced command takes raw ones, and
    /// it has no guard.
    #[must_use]
    pub fn restricted(&self, allow: &[&[u8]], overrides: &[(&[u8], BuiltinFn)]) -> Self {
        let mut out = Self::default();
        for name in allow {
            let key = fold_command_name(name);
            if out.builtins.contains_key(&key) {
                continue;
            }
            if let Some(builtin) = self.get_lower(&key) {
                if let Some((_, guard)) = self.guards.iter().find(|(k, _)| *k == key) {
                    out.guards.push((key.clone(), *guard));
                }
                out.builtins.insert(key, builtin);
            }
        }
        for (name, func) in overrides {
            let key = fold_command_name(name);
            let builtin = match self.get_lower(&key) {
                Some(existing) => Builtin {
                    func: *func,
                    raw: false,
                    #[cfg(feature = "replay")]
                    unit: false,
                    ..existing
                },
                None => Builtin {
                    func: *func,
                    flags: CmdFlags { scriptable: true },
                    raw: false,
                    #[cfg(feature = "replay")]
                    replay: false,
                    #[cfg(feature = "replay")]
                    unit: false,
                },
            };
            out.guards.retain(|(k, _)| *k != key);
            out.builtins.insert(key, builtin);
        }
        out
    }
}

/// Execution mode of an [`Interp`] session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// Standalone script mode (`cmake -P <script>`).
    Script,
    /// Project configure mode (`CMakeLists.txt`).
    Configure,
}

/// A `-D<VAR>[:<TYPE>]=<VALUE>` CLI define applied before script execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheDefine {
    /// Variable name.
    pub name: BString,
    /// Optional explicit cache type (defaults to `Uninitialized`).
    pub ty: Option<CacheType>,
    /// Value bytes.
    pub value: BString,
}

/// Configuration used to initialize an [`Interp`] session.
#[derive(Clone)]
pub struct InterpConfig {
    /// Host abstraction for FS, env, processes, stdio, and clock.
    pub host: Arc<dyn Host>,
    /// Script vs Configure execution mode.
    pub mode: RunMode,
    /// Path to `share/cmake-4.5` containing vendored `Modules/` and `Templates/`.
    pub cmake_root: PathBuf,
    /// Path to the `cmake` executable (`CMAKE_COMMAND`).
    pub cmake_command: PathBuf,
    /// Initial working directory.
    pub cwd: PathBuf,
    /// Execution safety limits.
    pub limits: Limits,
    /// Initial diagnostic options (`-W*`, `--sarif-output`, etc.).
    pub diag: DiagOptions,
    /// Optional services for this session.
    pub services: Arc<Services>,
    /// Pre-script `-D` definitions in CLI order.
    pub defines: Vec<CacheDefine>,
    /// Script arguments (`CMAKE_ARGV0..N` / `CMAKE_ARGC`): the complete command line,
    /// starting with the `cmake` executable.
    pub script_args: Vec<BString>,
}

impl InterpConfig {
    /// Create a configuration with default limits, diagnostics, and services.
    #[must_use]
    pub fn new(
        host: Arc<dyn Host>,
        mode: RunMode,
        cmake_root: impl Into<PathBuf>,
        cmake_command: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        Self {
            host,
            mode,
            cmake_root: cmake_root.into(),
            cmake_command: cmake_command.into(),
            cwd: cwd.into(),
            limits: Limits::default(),
            diag: DiagOptions::default(),
            services: Arc::default(),
            defines: Vec::new(),
            script_args: Vec::new(),
        }
    }
}

/// Options for [`Cx::include_file`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IncludeOptions {
    /// Ignore missing file without error (`OPTIONAL`).
    pub optional: bool,
    /// Do not push a policy scope (`NO_POLICY_SCOPE`).
    pub no_policy_scope: bool,
    /// Do not push a diagnostic scope (`NO_DIAGNOSTIC_SCOPE`).
    pub no_diagnostic_scope: bool,
}

/// Options for [`Cx::run_subdirectory`] (`add_subdirectory()` keywords).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubdirOptions {
    /// `EXCLUDE_FROM_ALL`.
    pub exclude_from_all: bool,
    /// `SYSTEM`.
    pub system: bool,
}

/// Active function or macro call site captured before entering the callee body.
///
/// A [`ProbeCallReturnHook`] gets the frame of the call that returned. Pass it to
/// [`Cx::continuation_after`] to get the commands that run after the call.
#[derive(Debug)]
pub struct CallSiteFrame {
    pub(crate) cmds: Arc<[CommandInvocation]>,
    pub(crate) index: usize,
    pub(crate) end: usize,
    pub(crate) scope_depth: usize,
    /// [`Interp`]'s probe epoch when the call started.
    pub(crate) probe_epoch_at_entry: u64,
    /// Listfile of the call site.
    pub(crate) file: Arc<[u8]>,
    /// Commands of the callee body (the substituted copy for a macro).
    pub(crate) body: Arc<[CommandInvocation]>,
    /// Kind of the called command.
    pub(crate) kind: UserCommandKind,
}

impl CallSiteFrame {
    /// The call command as written at the call site.
    #[must_use]
    pub fn command(&self) -> Option<&CommandInvocation> {
        self.cmds.get(self.index)
    }

    /// Kind of the called command.
    #[must_use]
    pub fn kind(&self) -> UserCommandKind {
        self.kind
    }

    /// Variable scope depth of the call site.
    #[must_use]
    pub fn scope_depth(&self) -> usize {
        self.scope_depth
    }
}

/// One active directory on [`Interp`]'s directory stack.
#[derive(Debug)]
pub(crate) struct DirFrame {
    /// The directory in the [`ProjectModel`] arena.
    pub(crate) id: DirId,
    pub(crate) trace_base: u32,
    /// Deferred-call queue of the directory listfile being processed (`None` outside
    /// a directory listfile).
    pub(crate) defer: Option<Vec<hooks::DeferredCall>>,
}

/// Outcome of running a CMake script or configure session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    /// Process exit code (`0` on success, `1` on error).
    pub exit_code: i32,
}

/// Message log level (`--log-level`, `CMAKE_MESSAGE_LOG_LEVEL`), from least to most
/// verbose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    /// `ERROR`.
    Error,
    /// `WARNING`.
    Warning,
    /// `NOTICE`.
    Notice,
    /// `STATUS` (default).
    Status,
    /// `VERBOSE`.
    Verbose,
    /// `DEBUG`.
    Debug,
    /// `TRACE`.
    Trace,
}

impl LogLevel {
    /// Parse a log level name (ASCII case-insensitive).
    #[must_use]
    pub fn parse(name: &[u8]) -> Option<Self> {
        let upper = name.to_ascii_uppercase();
        match upper.as_slice() {
            b"ERROR" => Some(Self::Error),
            b"WARNING" => Some(Self::Warning),
            b"NOTICE" => Some(Self::Notice),
            b"STATUS" => Some(Self::Status),
            b"VERBOSE" => Some(Self::Verbose),
            b"DEBUG" => Some(Self::Debug),
            b"TRACE" => Some(Self::Trace),
            _ => None,
        }
    }
}

/// Kind of a user-defined command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserCommandKind {
    /// Defined with `function()`.
    Function,
    /// Defined with `macro()`.
    Macro,
}

/// Commands that `function()` and `macro()` can not override.
pub(crate) const FLOW_CONTROL: [&[u8]; 17] = [
    b"block",
    b"break",
    b"continue",
    b"else",
    b"elseif",
    b"endblock",
    b"endforeach",
    b"endfunction",
    b"endif",
    b"endmacro",
    b"endwhile",
    b"foreach",
    b"function",
    b"if",
    b"macro",
    b"return",
    b"while",
];

/// A recorded `function()` or `macro()` definition.
#[derive(Debug)]
pub(crate) struct UserCommand {
    pub(crate) kind: UserCommandKind,
    /// Name as written in the definition (`Args[0]`).
    pub(crate) name: BString,
    /// Formal parameter names.
    pub(crate) params: Vec<BString>,
    /// Precomputed `${<param>}` substitution patterns for macros.
    pub(crate) formal_patterns: Vec<BString>,
    pub(crate) body: Code,
    /// Precomputed directory of `body.file` (`CMAKE_CURRENT_FUNCTION_LIST_DIR`).
    pub(crate) file_dir: BString,
    /// Line of the `function()`/`macro()` command.
    pub(crate) line: u32,
    /// Precomputed decimal text of `line` (`CMAKE_CURRENT_FUNCTION_LIST_LINE`).
    pub(crate) line_str: BString,
    /// Policy settings recorded at definition time.
    pub(crate) policies: PolicyMap,
    /// Diagnostic settings recorded at definition time.
    pub(crate) diags: DiagState,
}

/// A command entry in the scripted command table.
#[derive(Clone)]
pub(crate) enum Command {
    /// A built-in command. The `bool` is `true` for a command that expands its own
    /// arguments ([`Registry::add_raw`]).
    Builtin(BuiltinFn, CmdFlags, bool),
    User(Arc<UserCommand>),
}

/// Policy/diagnostic stack lengths recorded when a snapshot (file, call, block) starts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Snapshot {
    pub(crate) policy_base: usize,
    pub(crate) diag_base: usize,
}

type ExpandFn =
    fn(&[Argument], &mut dyn ExpandEnv, &mut Vec<ExpandedArg>) -> Result<(), ExpandError>;
type CondFn = fn(&[ExpandedArg], &mut dyn CondEnv) -> Result<bool, CondError>;
type ExpandStringFn = fn(&[u8], &mut dyn ExpandEnv) -> Result<BString, ExpandError>;

/// Argument expansion and condition evaluation entry points (`wefti-expr`).
#[derive(Clone, Copy)]
pub(crate) struct Frontend {
    pub(crate) expand: ExpandFn,
    pub(crate) expand_string: ExpandStringFn,
    pub(crate) cond: CondFn,
}

impl Default for Frontend {
    fn default() -> Self {
        Self {
            expand: wefti_expr::expand_args,
            expand_string: wefti_expr::expand_string,
            cond: wefti_expr::eval_condition,
        }
    }
}

/// The table of user-defined commands and renamed previous definitions.
pub(crate) type CommandTable = IndexMap<BString, Command, util::FxBuildHasher>;

#[cfg(feature = "replay")]
pub(crate) use watch::SetupWatch;
pub(crate) use watch::Watched;

/// [`Watched`] state. The module keeps the watched value private, so no code
/// outside it can change the value without [`std::ops::DerefMut`].
mod watch {
    /// What a late setup span snapshots of one part of the interpreter state before
    /// the first change of that part. See `journal::setup`.
    #[cfg(feature = "replay")]
    pub(crate) trait SetupWatch {
        /// What the snapshot needs besides the state, for example the directories
        /// that the directory domain covers.
        type Context;
        /// The snapshot.
        type Snapshot;

        /// Take the snapshot of the current state.
        fn snapshot(&self, context: &Self::Context) -> Self::Snapshot;
    }

    /// The watch of an armed [`Watched`] value: the context of the snapshot, and the
    /// snapshot after the first mutable access.
    #[cfg(feature = "replay")]
    struct Watch<T: SetupWatch> {
        context: T::Context,
        before: Option<T::Snapshot>,
    }

    /// Interpreter state whose first mutable access a late setup span observes.
    ///
    /// Soundness invariant: the value is private to this module, and [`std::ops::DerefMut`] is the
    /// only way to get a `&mut T`. The watched types have no interior mutability. Thus
    /// the value cannot change between [`Self::arm`] and the first `deref_mut()`, which
    /// takes the snapshot before it gives out the reference. A value that
    /// [`Self::disarm`] returns with no snapshot did not change while it was armed.
    #[cfg(feature = "replay")]
    pub(crate) struct Watched<T: SetupWatch> {
        value: T,
        watch: Option<Watch<T>>,
        /// Number of mutable accesses through [`std::ops::DerefMut`]. Replay units use
        /// it to detect a change that no unit effect describes.
        mutations: u64,
    }

    /// Interpreter state. Without the `replay` feature, nothing watches it.
    #[cfg(not(feature = "replay"))]
    pub(crate) struct Watched<T> {
        value: T,
    }

    #[cfg(feature = "replay")]
    impl<T: SetupWatch> Watched<T> {
        pub(crate) fn new(value: T) -> Self {
            Self {
                value,
                watch: None,
                mutations: 0,
            }
        }

        /// Number of mutable accesses through [`std::ops::DerefMut`] so far.
        pub(crate) fn mutations(&self) -> u64 {
            self.mutations
        }

        /// Mutable access that a setup watch observes, but that the mutation counter
        /// does not count. Only a caller that records a replay unit effect for each
        /// change (or that guards the access for replay units) may use it.
        pub(crate) fn untracked_mut(&mut self) -> &mut T {
            if let Some(watch) = &mut self.watch
                && watch.before.is_none()
            {
                watch.before = Some(self.value.snapshot(&watch.context));
            }
            &mut self.value
        }

        /// Start to watch. The next mutable access first takes a snapshot with `context`.
        pub(crate) fn arm(&mut self, context: T::Context) {
            self.watch = Some(Watch {
                context,
                before: None,
            });
        }

        /// Stop to watch. `None` when the value was not armed. `Some(None)` when no
        /// mutable access happened, so the value did not change. `Some(Some(before))`
        /// gives the snapshot from before the first mutable access.
        pub(crate) fn disarm(&mut self) -> Option<Option<T::Snapshot>> {
            self.watch.take().map(|watch| watch.before)
        }
    }

    #[cfg(not(feature = "replay"))]
    impl<T> Watched<T> {
        pub(crate) fn new(value: T) -> Self {
            Self { value }
        }
    }

    #[cfg(feature = "replay")]
    impl<T: SetupWatch> std::ops::Deref for Watched<T> {
        type Target = T;

        fn deref(&self) -> &T {
            &self.value
        }
    }

    #[cfg(feature = "replay")]
    impl<T: SetupWatch> std::ops::DerefMut for Watched<T> {
        fn deref_mut(&mut self) -> &mut T {
            self.mutations = self.mutations.wrapping_add(1);
            self.untracked_mut()
        }
    }

    #[cfg(not(feature = "replay"))]
    impl<T> Watched<T> {
        /// Mutable access. Without the `replay` feature, nothing counts it.
        pub(crate) fn untracked_mut(&mut self) -> &mut T {
            &mut self.value
        }
    }

    #[cfg(not(feature = "replay"))]
    impl<T> std::ops::Deref for Watched<T> {
        type Target = T;

        fn deref(&self) -> &T {
            &self.value
        }
    }

    #[cfg(not(feature = "replay"))]
    impl<T> std::ops::DerefMut for Watched<T> {
        fn deref_mut(&mut self) -> &mut T {
            &mut self.value
        }
    }
}

/// Hard ceiling for the recursion limit, so that a large
/// `CMAKE_MAXIMUM_RECURSION_DEPTH` can not exhaust the native stack.
pub const HARD_RECURSION_CEILING: u32 = 20_000;

/// Default project file name of a directory.
pub const DEFAULT_LIST_FILE_NAME: &str = "CMakeLists.txt";

/// Core CMake 4.5.1 interpreter.
pub struct Interp {
    config: InterpConfig,
    /// Project model: cache, global state, and the directory/target arenas.
    project: Watched<ProjectModel>,
    /// The root directory frame (script mode, or the top-level `CMakeLists.txt`).
    root_frame: DirFrame,
    /// Active subdirectory frames (`add_subdirectory()`), innermost last.
    dir_stack: Vec<DirFrame>,
    registry: Arc<Registry>,
    /// User-defined commands and renamed (`_name`) previous definitions.
    scripted: Watched<CommandTable>,
    vars: VarStack,
    policies: LayeredStack<PolicyMap>,
    diags: LayeredStack<DiagState>,
    snapshots: Vec<Snapshot>,
    engine: DiagEngine,
    render: RenderOptions,
    bt: Backtrace,
    /// Name of the project file read in each directory (`cmake --project-file`).
    list_file_name: BString,
    depth: u32,
    /// Nesting depth of structured block bodies (`if`, `foreach`, `while`, `block`, ...).
    block_depth: u32,
    /// Bytes of temporary call data (macro argument copies and substituted bodies) that
    /// active calls hold. They count against `limits.max_live_variable_bytes`.
    temp_bytes: usize,
    recursion_fallback: Mutex<(BString, Option<u32>)>,
    recursion_exceeded: bool,
    inherited_recursion: Option<(u32, u32)>,
    check_system_vars: bool,
    package_file_depth: usize,
    unwinding_package: bool,
    /// `LoopBlockCounter`: one counter per function/directory barrier.
    loop_blocks: Vec<u32>,
    fatal: bool,
    stop_reason: Option<StopReason>,
    steps: u64,
    var_ledger: Option<VarLedger>,
    write_seq: u64,
    try_run_results_started: bool,
    /// The command being executed issued an error (`SetNestedError`).
    cmd_failed: bool,
    cur_line: u32,
    /// Inject `project(Project)` into a top-level listfile without `project()`.
    inject_project: bool,
    sources: SourceMap,
    regex_cache: RegexCache,
    checks: Vec<BString>,
    warned_cmp0219: BTreeSet<BString>,
    log_level: Option<LogLevel>,
    /// `--log-context`.
    show_log_context: bool,
    /// Host monotonic time at session start (wall-clock budget).
    started: core::time::Duration,
    /// Optional explicit exit code requested by `cmake_language(EXIT <code>)`.
    exit_override: Option<i32>,
    frontend: Frontend,
    hooks: hooks::Hooks,
    #[cfg(feature = "replay")]
    replay: journal::ReplayState,
    variable_access: BTreeMap<BString, std::sync::atomic::AtomicBool>,
    tracks_recursion_limit: bool,
    unread_tracked: AtomicUsize,
    non_stock_var_guard: Option<access::NonStockVarGuard>,
    /// Command tracing configuration (`--trace*`).
    trace: Option<TraceConfig>,
    command_profiler: Option<Arc<CommandProfiler>>,
    phase_profiler: Option<Arc<EvalPhaseProfiler>>,
    /// Configure log events for this run.
    configure_log: Vec<u8>,
    /// Expansion settings for nested `cmake_language(TRACE ON)` calls.
    trace_stack: Vec<bool>,
    find_debug_variables: Vec<BString>,
    find_debug_packages: Vec<BString>,
    /// The listfile command being executed (raw arguments for [`Cx::raw_args`]).
    cur_cmd: Option<(Arc<[CommandInvocation]>, usize)>,
    command_end: usize,
    call_frames: Vec<Option<CallSiteFrame>>,
    foreach_frames: Vec<flow::ForeachFrame>,
    /// Active `if`/`while`/`block`/`foreach` bodies, innermost last.
    flow_frames: Vec<flow::FlowFrame>,
    /// Number of foreground `try_compile` probes so far ([`Cx::note_probe`]).
    probe_epoch: u64,
    /// A [`ProbeCallReturnHook`] call is running.
    in_probe_hook: bool,
    /// State of a shadow interpreter ([`Interp::run_dry`]). `None` in the foreground.
    dry_run: Option<Box<dry_run::DryRunState>>,
    session_data: services::SessionData,
    /// Mirrored from `session_data` to avoid per-command `BTreeMap<TypeId>` lookups.
    hermetic: Option<hermetic::HermeticContext>,
    hermetic_sources: Option<hermetic::HermeticSources>,
    expanded_observer: Option<services::ExpandedObserver>,
    parse_cache: Option<Arc<SharedParseCache>>,
    /// Precomputed `<CMAKE_ROOT>/Modules/` prefix for `include()` module lookup.
    cmake_modules_prefix: BString,
    /// Pooled expanded argument vectors reused across hot command/condition dispatches.
    arg_bufs: Vec<Vec<ExpandedArg>>,
    /// `--trace-expand` is expanding the arguments of a traced command.
    trace_expanding: bool,
    /// Listfile of each file and function call scope (`LISTFILE_STACK`).
    listfiles: Vec<Arc<[u8]>>,
    file_locks: Vec<file_lock::ScopeLocks>,
    function_locks: Vec<file_lock::ScopeLocks>,
    /// Attached debugger (`--debugger`). It is out of its slot while a hook method runs.
    debugger: Option<Box<dyn debug::DebugHook>>,
    /// A debugger is attached ([`Interp::has_debugger`]), also while the hook runs.
    debug_attached: bool,
    /// Arguments of the command that starts the next debugger frame.
    debug_call_args: Option<Vec<BString>>,
    /// Usage tracker for `wefti unused` (`Services::track_usage`).
    usage: usage_track::UsageSlot,
    /// Branch coverage for editor dimming (`Services::track_branches`).
    branches: branch_coverage::BranchSlot,
    inlay_facts: Option<Box<InlayFacts>>,
    policy_inlay_anchor: Option<usize>,
}

impl Interp {
    /// Build a shared [`Registry`] containing core commands and `register`'s commands.
    ///
    /// Reuse the returned [`Arc<Registry>`] across interpreters (such as `try_compile`
    /// children) via [`Self::with_registry`] to avoid rebuilding the command table.
    #[must_use]
    pub fn build_registry(register: fn(&mut Registry)) -> Arc<Registry> {
        let mut registry = Registry::default();
        builtins::register_core(&mut registry);
        register(&mut registry);
        Arc::new(registry)
    }

    /// Create a new interpreter with registered command families.
    ///
    /// The core commands owned by this crate (`message`, `include`, `include_guard`,
    /// `break`, `continue`, `return`) are registered first. Then `register` adds the
    /// other command families.
    #[must_use]
    pub fn new(config: InterpConfig, register: fn(&mut Registry)) -> Self {
        Self::with_registry(config, Self::build_registry(register))
    }

    /// Create a new interpreter backed by a prebuilt [`Registry`].
    #[must_use]
    pub fn with_registry(config: InterpConfig, registry: Arc<Registry>) -> Self {
        let mut project = ProjectModel::default();
        for def in &config.defines {
            project.cache.insert(
                def.name.clone(),
                wefti_model::CacheEntry {
                    value: def.value.clone(),
                    ty: def.ty.unwrap_or(CacheType::Uninitialized),
                    help: BString::default(),
                    advanced: false,
                    props: PropertyMap::default(),
                },
            );
        }
        let diag_state = config.diag.initial_state;
        let engine = DiagEngine::new(config.diag.clone());
        // List file paths use forward slashes, so the base must too.
        let initial_dir = wefti_host::path::from_native_cmake(&config.cwd);
        let render = RenderOptions {
            relative_base: Some(initial_dir.clone()),
            ..RenderOptions::default()
        };
        let started = config.host.monotonic();
        let cmake_modules_prefix = util::cat(&[
            &wefti_host::path::from_native_cmake(&config.cmake_root),
            b"/Modules/",
        ]);
        project.set_root_dirs(initial_dir.clone(), initial_dir);
        let usage = usage_track::new_slot(config.services.track_usage);
        let branches = branch_coverage::new_slot(config.services.track_branches);
        let inlay_facts = config.services.track_inlay_facts.then(Box::default);
        let var_ledger = (!matches!(config.services.provenance, LedgerLevel::Off)).then(|| {
            project.set_prop_ledger(Some(Box::default()));
            VarLedger::new(config.services.provenance.clone())
        });
        let mut interp = Self {
            var_ledger,
            write_seq: 0,
            try_run_results_started: false,
            stop_reason: None,
            steps: 0,
            config,
            project: Watched::new(project),
            root_frame: DirFrame {
                id: DirId::ROOT,
                trace_base: 0,
                defer: None,
            },
            dir_stack: Vec::new(),
            registry,
            scripted: Watched::new(CommandTable::default()),
            vars: VarStack::default(),
            policies: LayeredStack::new(PolicyMap::default()),
            diags: LayeredStack::new(diag_state),
            snapshots: vec![Snapshot {
                policy_base: 1,
                diag_base: 1,
            }],
            engine,
            render,
            bt: Backtrace::default(),
            list_file_name: BString::from(DEFAULT_LIST_FILE_NAME),
            depth: 0,
            block_depth: 0,
            temp_bytes: 0,
            recursion_fallback: Mutex::default(),
            recursion_exceeded: false,
            inherited_recursion: None,
            check_system_vars: false,
            package_file_depth: 0,
            unwinding_package: false,
            loop_blocks: vec![0],
            fatal: false,
            cmd_failed: false,
            cur_line: 0,
            inject_project: false,
            sources: SourceMap::default(),
            regex_cache: RegexCache::default(),
            checks: Vec::new(),
            warned_cmp0219: BTreeSet::new(),
            log_level: None,
            show_log_context: false,
            started,
            exit_override: None,
            frontend: Frontend::default(),
            hooks: hooks::Hooks::default(),
            #[cfg(feature = "replay")]
            replay: journal::ReplayState::default(),
            variable_access: BTreeMap::new(),
            tracks_recursion_limit: false,
            unread_tracked: AtomicUsize::new(0),
            non_stock_var_guard: None,
            trace: None,
            command_profiler: None,
            phase_profiler: None,
            configure_log: Vec::new(),
            trace_stack: Vec::new(),
            find_debug_variables: Vec::new(),
            find_debug_packages: Vec::new(),
            cur_cmd: None,
            command_end: 0,
            call_frames: Vec::new(),
            foreach_frames: Vec::new(),
            flow_frames: Vec::new(),
            probe_epoch: 0,
            in_probe_hook: false,
            dry_run: None,
            session_data: services::SessionData::default(),
            hermetic: None,
            hermetic_sources: None,
            expanded_observer: None,
            parse_cache: Some(Arc::default()),
            cmake_modules_prefix,
            arg_bufs: Vec::new(),
            trace_expanding: false,
            listfiles: Vec::new(),
            file_locks: Vec::new(),
            function_locks: Vec::new(),
            debugger: None,
            debug_attached: false,
            debug_call_args: None,
            usage,
            branches,
            inlay_facts,
            policy_inlay_anchor: None,
        };
        interp.init_default_vars();
        interp
    }

    /// Execution context for embedding code (CLI setup, presets, tests).
    pub fn cx(&mut self) -> Cx<'_> {
        Cx { interp: self }
    }

    /// Release the evaluator state that only command evaluation uses, to lower the
    /// peak memory of the generate step.
    ///
    /// Call it after the last command evaluation of a configure: after the rule
    /// configurators run, before the build graph is resolved. It releases:
    ///
    /// - the handle of this interpreter to the shared parse cache. A later parse
    ///   still works, without the cache. Other holders of the cache keep its entries.
    /// - the compiled regular expression cache. A later match compiles again.
    /// - the `function()` and `macro()` definitions, when no debugger is attached.
    ///   The built-in commands stay.
    /// - the text of the parsed listfiles, when `keep_sources` is `false`. Rich
    ///   diagnostics show this text, so keep it when they are on. Each source
    ///   identifier stays valid: a later diagnostic cannot point into another file.
    ///
    /// The project model, the variables and the cache, the diagnostic engine and
    /// state, the variable use tracking, the find trace, and the replay results stay.
    pub fn release_evaluation_state(&mut self, keep_sources: bool) {
        self.parse_cache = None;
        self.regex_cache = RegexCache::default();
        self.arg_bufs = Vec::new();
        if !self.debug_attached && self.debugger.is_none() {
            let table = self.scripted.untracked_mut();
            table.retain(|_, command| !matches!(command, Command::User(_)));
            table.shrink_to_fit();
        }
        if !keep_sources {
            let mut sources = SourceMap::default();
            for file in self.sources.files() {
                // A new empty text for each file keeps the identifier of each file.
                let _ = sources.add(file.path.clone(), file.kind, Arc::from(Vec::new()));
            }
            self.sources = sources;
        }
    }

    /// Make a top-level `CMakeLists.txt` without `project()` warn and run an implicit
    /// `project(Project)` first, as the `cmake` tool does (`cmMakefile::Configure`).
    pub fn set_project_injection(&mut self, inject: bool) {
        self.inject_project = inject;
    }

    /// Set the `--log-level` override (`None` uses `CMAKE_MESSAGE_LOG_LEVEL`).
    pub fn set_log_level(&mut self, level: Option<LogLevel>) {
        self.log_level = level;
    }

    /// Show `CMAKE_MESSAGE_CONTEXT` in messages (`--log-context`).
    pub fn set_log_context(&mut self, show: bool) {
        self.show_log_context = show;
    }

    /// Turn command tracing on (`Some`) or off (`None`).
    ///
    /// Each traced command writes one line before it runs. End commands (`endif`,
    /// `endforeach`, and so on) write their line after the block. With
    /// [`TraceFormat::JsonV1`], this call first writes the version line
    /// `{"version":{"major":1,"minor":2}}`. With [`TraceConfig::redirect`], this call
    /// truncates the output file.
    pub fn set_trace_config(&mut self, config: Option<TraceConfig>) {
        self.install_trace(config);
    }

    /// Active trace configuration.
    #[must_use]
    pub fn trace_config(&self) -> Option<&TraceConfig> {
        self.trace.as_ref()
    }

    /// Diagnostic engine with error flags and recorded SARIF results
    /// ([`DiagEngine::sarif_json`]).
    #[must_use]
    pub fn diag_engine(&self) -> &DiagEngine {
        &self.engine
    }

    /// `true` once a fatal error stopped processing.
    #[must_use]
    pub fn fatal_occurred(&self) -> bool {
        self.fatal
    }

    /// Explicit exit code from `cmake_language(EXIT)`, if the script requested one.
    #[must_use]
    pub fn requested_exit_code(&self) -> Option<i32> {
        self.exit_override
    }

    /// Exit code for the current state (`1` if any error was issued, or explicit `cmake_language(EXIT)` code).
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.exit_override
            .unwrap_or_else(|| i32::from(self.fatal || self.engine.error_occurred()))
    }

    /// Include system files in variable usage diagnostics.
    pub fn set_check_system_vars(&mut self, check: bool) {
        self.check_system_vars = check;
    }

    /// Select the project file name that each directory reads (`cmake --project-file`).
    ///
    /// A directory without this file reads `CMakeLists.txt`.
    pub fn set_list_file_name(&mut self, name: BString) {
        self.list_file_name = name;
    }

    /// Return whether a command exceeded the recursion limit.
    pub fn recursion_exceeded(&self) -> bool {
        self.recursion_exceeded
    }

    /// Start a nested configure with the caller's command recursion depth.
    pub fn inherit_recursion_depth(&mut self, depth: u32) {
        self.depth = depth;
        self.inherited_recursion = Some((depth, u32::MAX));
        self.root_frame.trace_base = depth;
    }

    /// Return the largest starting depth that permits all observed commands.
    #[must_use]
    pub fn max_inherited_recursion_depth(&self) -> u32 {
        self.inherited_recursion
            .map_or(u32::MAX, |(_, maximum)| maximum)
    }

    pub(crate) fn note_recursion_limit(&mut self, limit: u32) {
        if let Some((start, maximum)) = &mut self.inherited_recursion {
            let relative = self.depth.saturating_sub(*start);
            *maximum = (*maximum).min(limit.saturating_sub(relative));
        }
    }
}

//! Timing samples for commands and listfiles.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use wefti_host::Host;

use crate::{Cx, Interp};

/// The kind of execution that produced a timing sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    /// Built-in command or evaluator control flow.
    Builtin,
    /// User-defined function.
    Function,
    /// User-defined macro.
    Macro,
    /// Listfile execution.
    ListFile,
    /// A phase of the configure probe.
    ProbePhase,
}

/// Timing and source information for completed execution.
pub struct CommandSample<'a> {
    /// Command name or listfile label.
    pub name: &'a [u8],
    /// Source file path as bytes.
    pub file: &'a [u8],
    /// One-based source line, or zero when no line applies.
    pub line: u32,
    /// Nesting depth of the execution frame.
    pub depth: u32,
    /// Start time measured by the monotonic clock.
    pub start: Duration,
    /// Time elapsed from start to completion.
    pub elapsed: Duration,
    /// Kind of execution frame.
    pub kind: SampleKind,
}

/// Callback for a completed execution frame.
pub type CommandProfiler = dyn Fn(&CommandSample<'_>) + Send + Sync;

/// A configure operation that can be timed without observing commands.
#[derive(Clone, Copy, Debug)]
pub enum EvalPhase {
    /// Read and parse listfiles.
    Parse,
    /// Initialize platform tools and check compilers.
    Probes,
    /// Encode configure replay records.
    JournalEncode,
}

/// Callback for a completed configure operation.
pub type EvalPhaseProfiler = dyn Fn(EvalPhase, Duration, Duration) + Send + Sync;

/// Records elapsed time when the measured operation exits.
#[must_use]
pub struct EvalPhaseSpan {
    profiler: Arc<EvalPhaseProfiler>,
    host: Arc<dyn Host>,
    phase: EvalPhase,
    start: Duration,
}

impl Drop for EvalPhaseSpan {
    fn drop(&mut self) {
        (self.profiler)(self.phase, self.start, self.host.monotonic());
    }
}

impl Cx<'_> {
    /// Start timing a configure operation if phase profiling is active.
    pub fn start_eval_phase(&self, phase: EvalPhase) -> Option<EvalPhaseSpan> {
        self.interp.start_eval_phase(phase)
    }

    /// Get the timing callback for the current interpreter.
    #[must_use]
    pub fn command_profiler(&self) -> Option<&Arc<CommandProfiler>> {
        self.interp.command_profiler.as_ref()
    }
}

impl Interp {
    /// Set a phase callback without disabling configure replay.
    pub fn set_eval_phase_profiler(&mut self, profiler: Arc<EvalPhaseProfiler>) {
        self.phase_profiler = Some(profiler);
    }

    pub(crate) fn start_eval_phase(&self, phase: EvalPhase) -> Option<EvalPhaseSpan> {
        let profiler = self.phase_profiler.as_ref()?;
        let host = &self.config.host;
        Some(EvalPhaseSpan {
            profiler: Arc::clone(profiler),
            host: Arc::clone(host),
            phase,
            start: host.monotonic(),
        })
    }

    /// Set the callback for completed command executions.
    pub fn set_command_profiler(&mut self, profiler: Option<Arc<CommandProfiler>>) {
        self.command_profiler = profiler;
    }
}

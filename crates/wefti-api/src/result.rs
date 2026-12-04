use std::collections::BTreeMap;
use std::sync::Arc;

use wefti_base::BString;
use wefti_diag::{Diagnostic, SourceMap};
use wefti_eval::{ValuePreview, VarOp};
use wefti_host::no_process::DeniedCommand;
use wefti_model::{BT, DirId, ProjectModel, TargetId};
use wefti_resolve::{ChainKey, GenerationResult};

use crate::{
    CallableDefinition, ExecutedSites, FileEdge, OverlayDiff, SourceLocation, VarLedgerSnapshot,
    WorkspaceIndex,
};

/// Whether evaluation reached a complete result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CompletionState {
    /// Configure completed and no subprocess request was denied.
    #[default]
    Complete,
    /// Configure stopped early or ran with unavailable subprocess results.
    Partial {
        /// Retained subprocess requests that the host denied.
        denied_processes: Vec<DeniedCommand>,
        /// Number of complete denial records that the host evicted.
        omitted_denials: usize,
        /// Total request bytes in the evicted records.
        omitted_denial_bytes: usize,
        /// Number of denied subprocess requests confirmed to have reused a cached probe result.
        module_denials: usize,
        /// Call sites of denied subprocess requests attributed to project code.
        project_denial_sites: Vec<(BString, u32)>,
        /// Whether the evaluator stopped because the caller cancelled it.
        cancelled: bool,
    },
}

impl CompletionState {
    /// Return whether the result is partial.
    #[must_use]
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Partial { .. })
    }

    /// Return whether the result can differ from a full configure of the project code.
    ///
    /// A denial counts as covered only with positive attribution: it reused a cached
    /// probe result, or it has its own recorded call site under `module_root`, the
    /// bundled CMake modules. A recorded site stands for at least one denial, so the
    /// recorded sites must be at least as many as the denials without a cached
    /// result. A cancelled run, an early stop, an unattributed denial, or a denial in
    /// project code makes the result provisional.
    #[must_use]
    pub fn provisional_outside(&self, module_root: Option<&[u8]>) -> bool {
        let Self::Partial {
            denied_processes,
            omitted_denials,
            module_denials,
            project_denial_sites,
            cancelled,
            ..
        } = self
        else {
            return false;
        };
        let total = denied_processes.len().saturating_add(*omitted_denials);
        if *cancelled || total == 0 {
            return true;
        }
        if total <= *module_denials {
            return false;
        }
        let Some(root) = module_root.filter(|root| !root.is_empty()) else {
            return true;
        };
        let uncovered = total - *module_denials;
        project_denial_sites.len() < uncovered
            || project_denial_sites
                .iter()
                .any(|(file, _)| !under(file, root))
    }
}

/// Return whether `file` is `root` or a path below it, on a component boundary.
fn under(file: &[u8], root: &[u8]) -> bool {
    let root = root.strip_suffix(b"/").unwrap_or(root);
    file.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

/// An alias declaration recorded when the evaluator registered its name.
#[derive(Clone, Debug)]
pub struct AliasSite {
    /// Name that refers to the target.
    pub name: BString,
    /// Directory in which the alias was declared.
    pub dir: DirId,
    /// Whether the alias was registered with global visibility.
    pub global: bool,
    /// Source site of the alias declaration.
    pub location: SourceLocation,
}

/// The previous value at a recorded write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PreviousValue {
    /// The evaluator did not record the previous value.
    #[default]
    Unknown,
    /// The variable had no value in the written scope.
    Unset,
    /// A preview of the value in the written scope.
    Value(ValuePreview),
}

/// Information captured at a variable write before its scope can change.
#[derive(Clone, Debug, Default)]
pub struct VariableWriteDetails {
    /// Directory in which the write occurred, when recorded.
    pub dir: Option<DirId>,
    /// Directory whose persistent normal binding changed, if applicable.
    /// A function or block local write has no directory binding.
    pub binding_dir: Option<DirId>,
    /// Command and operation, such as `list(APPEND)`, when recorded.
    pub command: Option<BString>,
    /// Value in the written scope immediately before the write.
    pub previous: PreviousValue,
}

/// One resolved value in the same output order used by the chain recorder.
#[derive(Clone, Debug)]
pub struct ResolvedEntry {
    /// Exact key assigned to this entry by the resolver.
    pub key: ChainKey,
    /// Value and original property or link call stack.
    pub value: BT<BString>,
    /// Targets referenced by a link item, in link order.
    pub link_targets: Vec<TargetId>,
}

/// Evaluation data that requires a source-site or resolver hook.
///
/// Supply these records from the same evaluation as the model. Index and
/// explain queries use available records when a hook was disabled.
#[derive(Clone, Debug, Default)]
pub struct EvaluationFacts {
    /// Alias declaration sites in evaluation order.
    pub aliases: Vec<AliasSite>,
    /// Definition locations for real targets, when recorded.
    pub target_sites: BTreeMap<TargetId, SourceLocation>,
    /// Registered buffers used during evaluation, if available.
    pub source_map: Option<Arc<SourceMap>>,
    /// Bounded executed symbol references for position-sensitive queries.
    pub executed_sites: Arc<ExecutedSites>,
    /// Evaluated command definitions in registration order.
    pub callables: Vec<CallableDefinition>,
    /// Resolved include and subdirectory edges in evaluation order.
    pub file_edges: Vec<FileEdge>,
    /// Source of each final normal variable value, grouped by directory.
    pub variable_sites: BTreeMap<DirId, BTreeMap<BString, SourceLocation>>,
    /// Source of each final cache entry, when recorded.
    pub cache_sites: BTreeMap<BString, SourceLocation>,
    /// Whether the write that produced each current cache entry used `FORCE`.
    pub cache_force: BTreeMap<BString, bool>,
    /// Details for each retained variable write, keyed by the ledger sequence number.
    pub variable_writes: BTreeMap<u64, VariableWriteDetails>,
    /// Ordered entries from the resolver stage that recorded provenance chains.
    pub resolved_entries: Vec<ResolvedEntry>,
    /// `find_package()` records, when the services requested them.
    pub find_traces: Option<wefti_eval::FindTraceStore>,
    /// Package effects and project references, when `Services::track_usage` was set.
    pub usage: Option<wefti_eval::UsageSnapshot>,
    /// Byte spans of `if()` branch bodies that the evaluator reached but never ran,
    /// grouped by listfile path, when `Services::track_branches` was set.
    ///
    /// A body inside a function or loop counts as run if it ran in any call or
    /// iteration. Code that the evaluator never reached has no entry.
    pub inactive_branches: BTreeMap<BString, Vec<std::ops::Range<u32>>>,
    /// Observations collected for editor inlay hints, when requested.
    pub inlay: Option<Arc<wefti_eval::InlayFacts>>,
}

/// Data produced by one configure session.
#[derive(Clone, Debug, Default)]
pub struct ConfigureResult {
    /// Diagnostics in emission order, after CMake warning policy was applied.
    pub diagnostics: Vec<Diagnostic>,
    /// Whether all steps completed with the required capabilities.
    pub completion: CompletionState,
    /// Evaluated project model.
    pub model: ProjectModel,
    /// Resolved targets and build graphs, when resolution completed.
    pub generation: Option<GenerationResult>,
    /// Evaluated index, when requested.
    pub index: Option<WorkspaceIndex>,
    /// Retained variable history, when requested.
    pub var_ledger: Option<VarLedgerSnapshot>,
    /// Filesystem changes, when the configure used overlay writes.
    pub overlay_diff: Option<OverlayDiff>,
    /// Source-site information and resolved values collected by the session.
    pub facts: EvaluationFacts,
}

impl ConfigureResult {
    pub(crate) fn cache_location(&self, name: &[u8], value: &[u8]) -> Option<SourceLocation> {
        self.facts
            .cache_sites
            .get(name)
            .cloned()
            .or_else(|| infer_cache_location(self.var_ledger.as_ref(), name, value))
    }

    pub(crate) fn binding_location(&self, dir: DirId, name: &[u8]) -> Option<SourceLocation> {
        if self.model.dir(dir).vars.contains_key(name) {
            return self.facts.variable_sites.get(&dir)?.get(name).cloned();
        }
        let entry = self.model.cache().get(name)?;
        self.cache_location(name, &entry.value)
    }

    /// Build an index from the result's current model and recorded data.
    pub fn build_index(&mut self) {
        self.index = Some(WorkspaceIndex::build(
            &self.model,
            self.generation
                .as_ref()
                .and_then(|result| result.chains.as_deref()),
            self.var_ledger.as_ref(),
            &self.facts,
            self.completion.is_partial(),
        ));
    }
}

pub(crate) fn infer_cache_location(
    ledger: Option<&VarLedgerSnapshot>,
    name: &[u8],
    value: &[u8],
) -> Option<SourceLocation> {
    let ledger = ledger.filter(|ledger| {
        ledger.session_truncated() == Some(false)
            || ledger.coverage(name) == crate::VariableHistory::Complete
    })?;
    let event = ledger
        .history(name)
        .rfind(|event| matches!(event.op, VarOp::CacheSet | VarOp::CacheUnset))
        .or_else(|| {
            ledger
                .history(name)
                .rfind(|event| event.op == VarOp::CacheDeclare)
        })?;
    let preview = event.new_value.as_ref()?;
    (matches!(event.op, VarOp::CacheSet | VarOp::CacheDeclare)
        && preview.len == value.len()
        && preview.prefix == value)
        .then(|| SourceLocation::from_backtrace(&event.backtrace))
        .flatten()
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    fn partial(sites: &[&str], module_denials: usize, cancelled: bool) -> CompletionState {
        CompletionState::Partial {
            denied_processes: Vec::new(),
            omitted_denials: 3,
            omitted_denial_bytes: 0,
            module_denials,
            project_denial_sites: sites.iter().map(|site| (BString::from(*site), 1)).collect(),
            cancelled,
        }
    }

    #[test]
    fn module_only_denials_are_not_provisional() {
        let root = Some(b"/share/cmake".as_slice());
        assert!(!CompletionState::Complete.provisional_outside(root));
        let darwin = "/share/cmake/Modules/Platform/Darwin.cmake";
        assert!(!partial(&[darwin], 2, false).provisional_outside(root));
        assert!(
            partial(&[darwin], 0, false).provisional_outside(root),
            "one site cannot attribute three denials"
        );
        assert!(!partial(&[darwin, darwin, darwin], 0, false).provisional_outside(root));
        assert!(
            partial(&["/share/cmake-extra/X.cmake"], 2, false).provisional_outside(root),
            "a sibling directory is not under the module root"
        );
        assert!(partial(&["/src/CMakeLists.txt"], 0, false).provisional_outside(root));
        assert!(partial(&[], 0, false).provisional_outside(root));
        assert!(!partial(&[], 3, false).provisional_outside(root));
        assert!(partial(&["/share/cmake/Modules/X.cmake"], 0, true).provisional_outside(root));
        assert!(partial(&["/share/cmake/Modules/X.cmake"], 0, false).provisional_outside(None));
    }
}

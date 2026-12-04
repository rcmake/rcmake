//! Transitive usage requirements (ADR-007 item 6).
//!
//! Compile usage follows `INTERFACE_LINK_LIBRARIES` but skips `$<LINK_ONLY:...>` items.
//! Link usage includes them. Compile-usage deduplication (encounter order and `SYSTEM`
//! classification) stays separate from link-line ordering.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use wefti_base::{BString, Limits, list, truth};
use wefti_diag::{Backtrace, Frame};
use wefti_genex::{
    EvalContext, EvalFlags, GenexAst, GenexError, ParseCache, TargetHandle, UsageTraversal,
};
use wefti_model::{
    BT, DirId, FileSet, FileSetId, FileSetKind, ProjectModel, Target, TargetId, TargetKind,
    UsageField, UsageScope,
};

use crate::{InterfaceInclude, lower::definition, sources::SourcePaths};

pub(crate) mod artifacts;
mod compatible;
mod debug;
mod entries;
mod host;
pub(crate) mod includes;
mod link;
pub(crate) mod link_options;
pub(crate) mod paths;
pub(crate) mod provenance;
mod wrappers;

pub use artifacts::import_info_config;
pub use host::{ModelGenexHost, ObjectPaths};
pub use link::{ResolvedLinkItem, ResolvedLinkKind, collect_link_items};
pub(crate) use link_options::traversal as link_property_traversal;

use crate::ResolveError;

pub(crate) type SourceFileSetEntry<'a> = (FileSetId, &'a FileSet, Option<Backtrace>);

/// Memoization key of one transitive evaluation (ADR-006 item 4). `head` is only part
/// of the key when the cached value is head-sensitive.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsageKey {
    /// Target whose interface is walked.
    pub target: TargetId,
    /// Property.
    pub field: UsageField,
    /// Configuration name.
    pub config: BString,
    /// Compile language, if any.
    pub language: Option<BString>,
    /// Consuming target, when the value depends on it.
    pub head: Option<TargetId>,
    /// Walk kind.
    pub traversal: UsageTraversal,
}

/// Result of a transitive walk: entries in encounter order plus dependency flags.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageValue {
    /// Evaluated entries.
    pub entries: Vec<BT<BString>>,
    /// What the value depends on.
    pub flags: EvalFlags,
}

#[derive(Default)]
struct WalkValue {
    contributions: Vec<(TargetId, Arc<[BT<BString>]>)>,
    chains: Option<IndexMap<TargetId, Vec<crate::Hop>>>,
    /// Range-encoded direct consumer link backtrace for each inherited contribution slice
    /// (`(start, end, link_bt)` covering `contributions[start..end]`).
    first_links: Vec<(usize, usize, Backtrace)>,
    /// Whether `first_links` was recorded during this walk (true when
    /// `codemodel_backtraces` was active or the property was `SOURCES`).
    has_first_links: bool,
    flags: EvalFlags,
}

impl WalkValue {
    fn first_link_bt(&self, contrib_index: usize) -> Option<&Backtrace> {
        if self.first_links.is_empty() {
            return None;
        }
        let pos = self
            .first_links
            .partition_point(|&(_, end, _)| end <= contrib_index);
        let (start, end, bt) = self.first_links.get(pos)?;
        (*start..*end).contains(&contrib_index).then_some(bt)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MemoKey<'a> {
    target: TargetId,
    property: Cow<'a, [u8]>,
    config: Cow<'a, [u8]>,
    language: Option<Cow<'a, [u8]>>,
    head: Option<TargetId>,
    traversal: UsageTraversal,
    link_language: Option<Cow<'a, [u8]>>,
    device_link: bool,
    property_read: bool,
    command_config: Option<Cow<'a, [u8]>>,
    output_config: Option<Cow<'a, [u8]>>,
}

impl MemoKey<'_> {
    fn into_owned(self) -> MemoKey<'static> {
        let owned = |value: Cow<'_, [u8]>| Cow::Owned(value.into_owned());
        MemoKey {
            target: self.target,
            property: owned(self.property),
            config: owned(self.config),
            language: self.language.map(owned),
            head: self.head,
            traversal: self.traversal,
            link_language: self.link_language.map(owned),
            device_link: self.device_link,
            property_read: self.property_read,
            command_config: self.command_config.map(owned),
            output_config: self.output_config.map(owned),
        }
    }
}

type UsagePaths = Vec<Vec<crate::Hop>>;

const MAX_WALK_DEPTH: usize = 256;

/// One artifact property lookup in progress: target, configuration, property name, and the
/// class that a cycle error names (`OUTPUT_NAME`, `PDB_NAME`, or `OUTPUT_DIRECTORY`).
type ArtifactFrame = (TargetId, wefti_genex::ConfigId, BString, &'static str);

/// The target, configuration, and class of one artifact name cycle.
pub(crate) type ArtifactCycleKey = (TargetId, wefti_genex::ConfigId, &'static str);

/// Artifact name cycles found by one session and its forks.
///
/// CMake stores an empty name before it evaluates an artifact name. A lookup that finds the
/// empty name reports that the name depends on itself and continues with the empty name,
/// and every later lookup that finds it reports again. Poisoned keys stand for those empty
/// names. Each key is reported once, in the order the cycles are found.
#[derive(Debug, Default)]
pub(crate) struct ArtifactCycles {
    poisoned: IndexSet<ArtifactCycleKey>,
    reported: IndexSet<ArtifactCycleKey>,
    errors: Vec<(ArtifactCycleKey, ResolveError)>,
}

/// Evaluate usage requirements against one immutable project model.
pub struct UsageResolver<'a> {
    model: &'a ProjectModel,
    ide: Option<crate::ide::IdeFlavor>,
    pub(crate) pch_objects: IndexMap<(TargetId, wefti_genex::ConfigId), Vec<BString>>,
    /// Artifact property lookups in progress: target, configuration, property, and class.
    artifact_properties: Vec<ArtifactFrame>,
    /// Artifact name cycles that this session records instead of failing, shared with the
    /// forks of the session. `None` makes a cycle an error, as before.
    artifact_cycles: Option<Rc<RefCell<ArtifactCycles>>>,
    source_paths: Option<&'a SourcePaths<'a>>,
    pub(super) object_paths: Option<&'a ObjectPaths<'a>>,
    pub(crate) source_reads: Option<Rc<RefCell<IndexSet<TargetId>>>>,
    traced_sources: Option<&'a IndexMap<TargetId, IndexSet<BString>>>,
    ids: Arc<[TargetId]>,
    parsed: ParseCache,
    memo: HashMap<MemoKey<'static>, Arc<WalkValue>>,
    shared_memo: Option<Arc<HashMap<MemoKey<'static>, Arc<WalkValue>>>>,
    link_memo: HashMap<link::LinkMemoKey, link::SharedLinks>,
    shared_link_memo: Option<Arc<HashMap<link::LinkMemoKey, link::SharedLinks>>>,
    target_languages: HashMap<(TargetId, wefti_genex::ConfigId), Arc<IndexSet<BString>>>,
    active_compile_language: Option<(TargetId, BString)>,
    debug_configs: Vec<BString>,
    debug_properties: bool,
    codemodel_backtraces: bool,
    active: Vec<(TargetId, BString)>,
    cycle_count: usize,
    has_injections: bool,
    has_system_interface_includes: bool,
    has_compatible_decls: bool,
    has_interface_pic: bool,
    has_language_runtime_libraries: bool,
    has_shared_or_imported_targets: bool,
    /// Object lists kept during one build of the object index, shared with
    /// the forks of this session. See [`artifacts::ObjectsMemo`].
    objects_memo: Option<Rc<RefCell<artifacts::ObjectsMemo>>>,
    /// Whether any target sets `LINK_LIBRARY_OVERRIDE` or
    /// `LINK_LIBRARY_OVERRIDE_<item>`. `None` until the first link walk needs
    /// it, so that [`UsageResolver::new`] does not copy every property name.
    has_link_feature_overrides: Option<bool>,
    /// The session that [`UsageResolver::plain`] returns, built on first use.
    plain: Option<Box<UsageResolver<'a>>>,
    compatible: compatible::Properties,
    pub(crate) provenance: Option<provenance::Provenance>,
    pub(crate) runtime_install_targets: IndexSet<TargetId>,
    /// Number of active `$<TARGET_PROPERTY>` reads. CMake checks for relative
    /// interface paths only when it collects the usage requirements of a
    /// consumer, not when an expression reads the property.
    property_reads: usize,
    /// Backtrace of the outermost link edge being traversed for policy warnings.
    current_link_bt: Option<Backtrace>,
}

/// Read-only snapshot of memoized usage walks and link lists that can be shared
/// across worker threads and resolution phases for the same [`ProjectModel`].
#[derive(Clone, Default)]
pub(crate) struct MemoSnapshot {
    memo: Option<Arc<HashMap<MemoKey<'static>, Arc<WalkValue>>>>,
    link_memo: Option<Arc<HashMap<link::LinkMemoKey, link::SharedLinks>>>,
}

impl MemoSnapshot {
    pub(crate) fn merge_from(&mut self, other: Self) {
        if let Some(other_memo) = other.memo {
            match &mut self.memo {
                None => self.memo = Some(other_memo),
                Some(existing) => {
                    // Copy the entries only while another owner shares them.
                    Arc::make_mut(existing)
                        .extend(other_memo.iter().map(|(k, v)| (k.clone(), Arc::clone(v))));
                }
            }
        }
        if let Some(other_links) = other.link_memo {
            match &mut self.link_memo {
                None => self.link_memo = Some(other_links),
                Some(existing) => {
                    Arc::make_mut(existing).extend(
                        other_links
                            .iter()
                            .map(|(&k, (v, f))| (k, (Arc::clone(v), *f))),
                    );
                }
            }
        }
    }
}

/// Thread-safe snapshot of immutable per-model metadata used to instantiate
/// per-worker [`UsageResolver`] sessions without rescanning the project model.
pub(crate) struct WorkerUsageTemplate<'a> {
    model: &'a ProjectModel,
    ide: Option<crate::ide::IdeFlavor>,
    pch_objects: IndexMap<(TargetId, wefti_genex::ConfigId), Vec<BString>>,
    runtime_install_targets: IndexSet<TargetId>,
    traced_sources: Option<&'a IndexMap<TargetId, IndexSet<BString>>>,
    ids: Arc<[TargetId]>,
    debug_configs: Vec<BString>,
    debug_properties: bool,
    has_injections: bool,
    has_system_interface_includes: bool,
    has_compatible_decls: bool,
    has_interface_pic: bool,
    has_language_runtime_libraries: bool,
    has_shared_or_imported_targets: bool,
    has_link_feature_overrides: Option<bool>,
    shared_memo: Option<Arc<HashMap<MemoKey<'static>, Arc<WalkValue>>>>,
    shared_link_memo: Option<Arc<HashMap<link::LinkMemoKey, link::SharedLinks>>>,
    target_languages: HashMap<(TargetId, wefti_genex::ConfigId), Arc<IndexSet<BString>>>,
    compatible_implied: HashMap<(TargetId, wefti_genex::ConfigId), HashSet<BString>>,
}

impl<'a> WorkerUsageTemplate<'a> {
    pub(crate) fn build<'w>(
        &'w self,
        source_paths: Option<&'w SourcePaths<'w>>,
        provenance: bool,
    ) -> UsageResolver<'w> {
        UsageResolver {
            model: self.model,
            ide: self.ide,
            pch_objects: self.pch_objects.clone(),
            artifact_properties: Vec::new(),
            artifact_cycles: None,
            source_paths,
            object_paths: None,
            source_reads: None,
            traced_sources: self.traced_sources,
            ids: Arc::clone(&self.ids),
            parsed: ParseCache::default(),
            memo: HashMap::new(),
            shared_memo: self.shared_memo.clone(),
            link_memo: HashMap::new(),
            shared_link_memo: self.shared_link_memo.clone(),
            target_languages: self.target_languages.clone(),
            active_compile_language: None,
            debug_configs: self.debug_configs.clone(),
            debug_properties: self.debug_properties,
            codemodel_backtraces: false,
            active: Vec::new(),
            cycle_count: 0,
            has_injections: self.has_injections,
            has_system_interface_includes: self.has_system_interface_includes,
            has_compatible_decls: self.has_compatible_decls,
            has_interface_pic: self.has_interface_pic,
            has_language_runtime_libraries: self.has_language_runtime_libraries,
            has_shared_or_imported_targets: self.has_shared_or_imported_targets,
            objects_memo: None,
            has_link_feature_overrides: self.has_link_feature_overrides,
            plain: None,
            compatible: compatible::Properties::with_implied(self.compatible_implied.clone()),
            provenance: provenance.then(provenance::Provenance::default),
            runtime_install_targets: self.runtime_install_targets.clone(),
            property_reads: 0,
            current_link_bt: None,
        }
    }
}

/// Return whether any target of `model` sets `LINK_LIBRARY_OVERRIDE` or a
/// property whose name starts with `LINK_LIBRARY_OVERRIDE_`.
fn any_link_feature_override(model: &ProjectModel) -> bool {
    model.targets().any(|(_, target)| {
        target.props.get(b"LINK_LIBRARY_OVERRIDE").is_some()
            || target
                .props
                .names()
                .iter()
                .any(|key| key.starts_with(b"LINK_LIBRARY_OVERRIDE_"))
    })
}

impl<'a> UsageResolver<'a> {
    /// Start a resolution session. Reuse it across targets and configurations.
    #[must_use]
    pub fn new(model: &'a ProjectModel) -> Self {
        let mut ids = Vec::new();
        let mut has_injections = false;
        let mut has_system_interface_includes = false;
        let mut has_compatible_decls = false;
        let mut has_interface_pic = false;
        let mut has_shared_or_imported_targets = false;
        let is_darwin = model
            .dirs()
            .any(|(id, _)| crate::lower::is_darwin(model, id));
        for (id, target) in model.targets() {
            ids.push(id);
            has_injections |= target.props.get(link::DIRECT).is_some()
                || target.props.get(link::EXCLUDE).is_some();
            let default_system = target
                .props
                .get(b"SYSTEM")
                .map_or(target.is_imported(), |value| truth::is_on(value));
            has_system_interface_includes |= !target
                .usage
                .entries(UsageField::InterfaceSystemIncludeDirectories)
                .is_empty()
                || (default_system
                    && (!target
                        .usage
                        .entries(UsageField::InterfaceIncludeDirectories)
                        .is_empty()
                        || (is_darwin
                            && (target.is_imported()
                                || matches!(
                                    crate::ide::bundle_kind(target),
                                    crate::ide::BundleKind::Framework { .. }
                                )))));
            has_compatible_decls |= compatible::Properties::has_declarations(target);
            has_interface_pic |= target
                .props
                .get(b"INTERFACE_POSITION_INDEPENDENT_CODE")
                .is_some();
            has_shared_or_imported_targets |=
                target.is_imported() || target.kind == TargetKind::SharedLibrary;
        }
        let has_language_runtime_libraries = model.dirs().any(|(id, _)| {
            definition(model, id, b"CMAKE_HIP_RUNTIME_LIBRARY_DEFAULT")
                .is_some_and(|value| !value.is_empty())
                || definition(model, id, b"CMAKE_CUDA_RUNTIME_LIBRARY_DEFAULT")
                    .is_some_and(|value| !value.is_empty())
        });
        Self {
            model,
            ide: crate::ide::IdeFlavor::from_model(model),
            artifact_properties: Vec::new(),
            artifact_cycles: None,
            pch_objects: IndexMap::new(),
            runtime_install_targets: IndexSet::new(),
            source_paths: None,
            object_paths: None,
            source_reads: None,
            traced_sources: None,
            ids: ids.into(),
            parsed: ParseCache::default(),
            memo: HashMap::new(),
            shared_memo: None,
            link_memo: HashMap::new(),
            shared_link_memo: None,
            target_languages: HashMap::new(),
            active_compile_language: None,
            debug_configs: model
                .global
                .props
                .get(b"DEBUG_CONFIGURATIONS")
                .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop)),
            debug_properties: model.dirs().any(|(id, _)| {
                definition(model, id, b"CMAKE_DEBUG_TARGET_PROPERTIES")
                    .is_some_and(|value| !value.is_empty())
            }),
            codemodel_backtraces: false,
            active: Vec::new(),
            cycle_count: 0,
            compatible: compatible::Properties::default(),
            provenance: None,
            property_reads: 0,
            current_link_bt: None,
            has_injections,
            has_system_interface_includes,
            has_compatible_decls,
            has_interface_pic,
            has_language_runtime_libraries,
            has_shared_or_imported_targets,
            objects_memo: None,
            has_link_feature_overrides: None,
            plain: None,
        }
    }

    /// Return a session that behaves as a new [`UsageResolver::new`] session
    /// for the same model, and keep it for later calls.
    ///
    /// Use it where code needs the settings of a new session (no source paths,
    /// no IDE flavor change, no registered objects) but runs once for each
    /// item. The session is built once, so the target index and the model
    /// facts are not computed again for each item. Each call clears the
    /// state of earlier queries with [`UsageResolver::fresh`].
    pub(crate) fn plain(&mut self) -> &mut UsageResolver<'a> {
        let model = self.model;
        self.plain
            .get_or_insert_with(|| Box::new(UsageResolver::new(model)))
            .fresh()
    }

    /// Record artifact name cycles from now on, and continue each one with an empty name as
    /// CMake does. Take the errors with [`Self::take_artifact_cycle_errors`].
    pub(crate) fn record_artifact_cycles(&mut self) {
        self.artifact_cycles
            .get_or_insert_with(|| Rc::new(RefCell::new(ArtifactCycles::default())));
    }

    /// Stop recording artifact name cycles, so that later cycles are errors again. Return
    /// the errors that were not taken yet.
    pub(crate) fn stop_recording_artifact_cycles(
        &mut self,
    ) -> Vec<(ArtifactCycleKey, ResolveError)> {
        let errors = self.take_artifact_cycle_errors();
        self.artifact_cycles = None;
        errors
    }

    /// Take the artifact name cycle errors recorded since the last call, in discovery order.
    pub(crate) fn take_artifact_cycle_errors(&self) -> Vec<(ArtifactCycleKey, ResolveError)> {
        self.artifact_cycles
            .as_ref()
            .map(|cycles| std::mem::take(&mut cycles.borrow_mut().errors))
            .unwrap_or_default()
    }

    /// Clear the state that earlier queries left in this session, and return
    /// the session.
    ///
    /// Use it only on a session from [`UsageResolver::new`] that nothing else
    /// changed. After the call, the session gives the results of a new
    /// session: memoized walks, link lists, compile languages, compatible
    /// property records (for example a property that a `$<LINK_ONLY:...>`
    /// link walk implied), and walk stacks start empty. A memo cannot stay,
    /// because a memo hit skips the compatible property records that the walk
    /// makes. The target index, the model facts, and the parse cache stay,
    /// because they depend only on the model.
    pub(crate) fn fresh(&mut self) -> &mut Self {
        self.memo.clear();
        self.link_memo.clear();
        self.target_languages.clear();
        self.compatible.implied.clear();
        self.active_compile_language = None;
        self.active.clear();
        self.artifact_properties.clear();
        self.cycle_count = 0;
        self.property_reads = 0;
        self.current_link_bt = None;
        self
    }

    /// Return whether any target sets a link feature override property.
    pub(crate) fn has_link_feature_overrides(&mut self) -> bool {
        let model = self.model;
        *self
            .has_link_feature_overrides
            .get_or_insert_with(|| any_link_feature_override(model))
    }

    pub(crate) fn worker_template(&self) -> WorkerUsageTemplate<'a> {
        let shared_memo = if !self.memo.is_empty() {
            let mut merged = self
                .shared_memo
                .as_deref()
                .cloned()
                .unwrap_or_else(|| HashMap::with_capacity(self.memo.len()));
            merged.extend(self.memo.iter().map(|(k, v)| (k.clone(), Arc::clone(v))));
            Some(Arc::new(merged))
        } else {
            self.shared_memo.clone()
        };
        let shared_link_memo = if !self.link_memo.is_empty() {
            let mut merged = self
                .shared_link_memo
                .as_deref()
                .cloned()
                .unwrap_or_else(|| HashMap::with_capacity(self.link_memo.len()));
            merged.extend(
                self.link_memo
                    .iter()
                    .map(|(&k, (v, f))| (k, (Arc::clone(v), *f))),
            );
            Some(Arc::new(merged))
        } else {
            self.shared_link_memo.clone()
        };
        WorkerUsageTemplate {
            model: self.model,
            ide: self.ide,
            pch_objects: self.pch_objects.clone(),
            runtime_install_targets: self.runtime_install_targets.clone(),
            traced_sources: self.traced_sources,
            ids: Arc::clone(&self.ids),
            debug_configs: self.debug_configs.clone(),
            debug_properties: self.debug_properties,
            has_injections: self.has_injections,
            has_system_interface_includes: self.has_system_interface_includes,
            has_compatible_decls: self.has_compatible_decls,
            has_interface_pic: self.has_interface_pic,
            has_language_runtime_libraries: self.has_language_runtime_libraries,
            has_shared_or_imported_targets: self.has_shared_or_imported_targets,
            has_link_feature_overrides: Some(
                self.has_link_feature_overrides
                    .unwrap_or_else(|| any_link_feature_override(self.model)),
            ),
            shared_memo,
            shared_link_memo,
            target_languages: self.target_languages.clone(),
            compatible_implied: self.compatible.implied.clone(),
        }
    }

    /// Extract a read-only [`MemoSnapshot`] combining local and shared memos.
    #[cfg(test)]
    pub(crate) fn memo_snapshot(&self) -> MemoSnapshot {
        let memo = if !self.memo.is_empty() {
            let mut merged = self
                .shared_memo
                .as_deref()
                .cloned()
                .unwrap_or_else(|| HashMap::with_capacity(self.memo.len()));
            merged.extend(self.memo.iter().map(|(k, v)| (k.clone(), Arc::clone(v))));
            Some(Arc::new(merged))
        } else {
            self.shared_memo.clone()
        };
        let link_memo = if !self.link_memo.is_empty() {
            let mut merged = self
                .shared_link_memo
                .as_deref()
                .cloned()
                .unwrap_or_else(|| HashMap::with_capacity(self.link_memo.len()));
            merged.extend(
                self.link_memo
                    .iter()
                    .map(|(&k, (v, f))| (k, (Arc::clone(v), *f))),
            );
            Some(Arc::new(merged))
        } else {
            self.shared_link_memo.clone()
        };
        MemoSnapshot { memo, link_memo }
    }

    /// Install a read-only [`MemoSnapshot`] from an earlier phase on the same model.
    pub(crate) fn with_memos(mut self, memos: &MemoSnapshot) -> Self {
        self.shared_memo = memos.memo.clone();
        self.shared_link_memo = memos.link_memo.clone();
        self
    }

    /// Move the memos of this session into a snapshot, with the shared memos
    /// of the session. Use it when the session ends: the entries move, so no
    /// key is copied, and the session keeps no memo.
    pub(crate) fn take_memo_snapshot(&mut self) -> MemoSnapshot {
        fn merge<K: Eq + std::hash::Hash + Clone, V: Clone>(
            shared: Option<Arc<HashMap<K, V>>>,
            local: HashMap<K, V>,
        ) -> Option<Arc<HashMap<K, V>>> {
            match shared {
                Some(shared) if local.is_empty() => Some(shared),
                Some(shared) => {
                    let mut merged =
                        Arc::try_unwrap(shared).unwrap_or_else(|shared| (*shared).clone());
                    merged.extend(local);
                    Some(Arc::new(merged))
                }
                None => (!local.is_empty()).then(|| Arc::new(local)),
            }
        }
        MemoSnapshot {
            memo: merge(self.shared_memo.take(), std::mem::take(&mut self.memo)),
            link_memo: merge(
                self.shared_link_memo.take(),
                std::mem::take(&mut self.link_memo),
            ),
        }
    }

    /// Extract the worker's locally learned memos into an owned [`MemoSnapshot`].
    pub(crate) fn take_local_memos(&mut self) -> MemoSnapshot {
        MemoSnapshot {
            memo: (!self.memo.is_empty()).then(|| Arc::new(std::mem::take(&mut self.memo))),
            link_memo: (!self.link_memo.is_empty())
                .then(|| Arc::new(std::mem::take(&mut self.link_memo))),
        }
    }

    /// Merge read-only memo entries learned by a worker back into this resolver.
    pub(crate) fn absorb_memos(&mut self, other: MemoSnapshot) {
        if let Some(memo) = other.memo {
            match Arc::try_unwrap(memo) {
                Ok(map) => {
                    if self.memo.is_empty() {
                        self.memo = map;
                    } else {
                        self.memo.extend(map);
                    }
                }
                Err(shared) => {
                    self.memo
                        .extend(shared.iter().map(|(k, v)| (k.clone(), Arc::clone(v))));
                }
            }
        }
        if let Some(link_memo) = other.link_memo {
            match Arc::try_unwrap(link_memo) {
                Ok(map) => {
                    if self.link_memo.is_empty() {
                        self.link_memo = map;
                    } else {
                        self.link_memo.extend(map);
                    }
                }
                Err(shared) => {
                    self.link_memo
                        .extend(shared.iter().map(|(&k, (v, f))| (k, (Arc::clone(v), *f))));
                }
            }
        }
    }

    pub(crate) fn seed_target_languages(
        &mut self,
        config: &wefti_genex::ConfigId,
        resolved: &IndexMap<TargetId, crate::ResolvedTarget>,
    ) {
        for (&id, facts) in resolved {
            let languages: IndexSet<BString> = facts
                .compile_groups
                .iter()
                .map(|group| group.language.clone())
                .collect();
            self.target_languages
                .insert((id, config.clone()), Arc::new(languages));
        }
    }

    pub(crate) fn with_compile_group_language<T>(
        &mut self,
        target: TargetId,
        language: &[u8],
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self
            .active_compile_language
            .replace((target, language.into()));
        let output = f(self);
        self.active_compile_language = previous;
        output
    }

    /// Return the resolved compile languages of `owner` in `config`, evaluating
    /// generator expressions in `SOURCES` and `FILE_SET` entries when not yet seeded.
    pub(crate) fn target_compile_languages(
        &mut self,
        owner: TargetId,
        config: &wefti_genex::ConfigId,
    ) -> Result<Arc<IndexSet<BString>>, ResolveError> {
        let target = self.target(owner)?;
        if target.is_imported() || !target.kind.compiles_objects() {
            return Ok(Arc::default());
        }
        if let Some(cached) = self.target_languages.get(&(owner, config.clone())) {
            return Ok(Arc::clone(cached));
        }
        if self.active.iter().any(|(id, prop)| {
            *id == owner
                && matches!(
                    prop.as_slice(),
                    b"SOURCES" | b"INTERFACE_SOURCES" | b"\0wefti-target-languages"
                )
        }) {
            return Ok(Arc::default());
        }
        let languages = self.with_property(owner, b"\0wefti-target-languages", |this| {
            let src_ctx = EvalContext {
                config: config.clone(),
                head: Some(handle(owner)),
                traversal: UsageTraversal::Compile,
                ..EvalContext::default()
            };
            let sources = this.collect_property(owner, b"SOURCES", &src_ctx)?.entries;
            let file_sets = this.source_file_sets(owner, &src_ctx)?;
            let target = this.target(owner)?;
            let dir = this.model.dir(target.dir);
            let source_paths = this.source_paths;
            let resolve_abs = |raw: &[u8]| {
                source_paths
                    .and_then(|paths| paths.find(dir, raw))
                    .unwrap_or_else(|| crate::sources::absolute_path(&dir.source_dir, raw))
            };
            let mut header_set_files = HashSet::new();
            let mut file_set_langs: HashMap<BString, Option<BString>> = HashMap::new();
            let mut candidates: Vec<(BString, Option<BString>)> = Vec::new();
            for entry in &sources {
                candidates.push((resolve_abs(&entry.value), None));
            }
            for (_, set, _) in file_sets {
                let files = this.file_set_target_sources(set, &src_ctx)?;
                if set.kind == FileSetKind::Headers {
                    for entry in files {
                        header_set_files.insert(resolve_abs(&entry.value));
                    }
                } else {
                    let set_lang = set
                        .props
                        .get(b"LANGUAGE")
                        .filter(|value| !value.is_empty())
                        .cloned();
                    for entry in files {
                        let abs = resolve_abs(&entry.value);
                        file_set_langs
                            .entry(abs.clone())
                            .or_insert_with(|| set_lang.clone());
                        candidates.push((abs, set_lang.clone()));
                    }
                }
            }
            if let Some(traced) = this.traced_sources.and_then(|map| map.get(&owner)) {
                for path in traced {
                    candidates.push((path.clone(), None));
                }
            }
            let mut seen = HashSet::new();
            let mut langs = IndexSet::new();
            for (abs, set_lang) in candidates {
                if !seen.insert(abs.clone()) {
                    continue;
                }
                if let Some(obj_owner) = this.source_paths.and_then(|p| p.object_owner(&abs)) {
                    if obj_owner != owner {
                        let nested = this.target_compile_languages(obj_owner, config)?;
                        langs.extend(nested.iter().cloned());
                    }
                    continue;
                }
                if crate::sources::external_object(dir, &abs)
                    || this.source_paths.is_some_and(|p| p.is_directory(&abs))
                    || header_set_files.contains(&abs)
                {
                    continue;
                }
                let source_props = this.source_paths.map_or_else(
                    || crate::sources::properties(dir, &abs),
                    |paths| paths.properties(dir, &abs),
                );
                if source_props.get(b"MACOSX_PACKAGE_LOCATION").is_some()
                    && crate::lower::is_darwin(this.model, target.dir)
                    && crate::ide::bundle_kind(target) != crate::ide::BundleKind::None
                {
                    continue;
                }
                let header_only = source_props
                    .get(b"HEADER_FILE_ONLY")
                    .is_some_and(|value| truth::is_on(value))
                    || this
                        .source_paths
                        .is_some_and(|p| p.is_header_only(target.dir, &abs));
                if header_only {
                    continue;
                }
                let lang = set_lang
                    .or_else(|| file_set_langs.get(&abs).and_then(Clone::clone))
                    .or_else(|| {
                        source_props
                            .get(b"LANGUAGE")
                            .filter(|value| !value.is_empty())
                            .cloned()
                    })
                    .or_else(|| crate::lower::source_language(this.model, target, &abs));
                if let Some(lang) = lang {
                    langs.insert(lang);
                }
            }
            Ok(langs)
        })?;
        let languages = Arc::new(languages);
        if self.source_reads.is_none() {
            self.target_languages
                .insert((owner, config.clone()), Arc::clone(&languages));
        }
        Ok(languages)
    }

    /// Use the generated rule sources when evaluating target source properties.
    #[must_use]
    pub fn with_traced_sources(
        mut self,
        sources: &'a IndexMap<TargetId, IndexSet<BString>>,
    ) -> Self {
        self.traced_sources = Some(sources);
        self
    }

    /// Return whether a walk of `name` records the consumer link backtrace of
    /// each inherited contribution. `SOURCES`, `LINK_OPTIONS`, and
    /// `LINK_DIRECTORIES` always do, as the generated sources and the link step
    /// use that backtrace outside the File API too.
    fn tracks_first_links(&self, name: &[u8]) -> bool {
        self.codemodel_backtraces
            || matches!(name, b"SOURCES" | b"LINK_OPTIONS" | b"LINK_DIRECTORIES")
    }

    /// Attribute inherited usage to the consumer's first link edge for the File API.
    #[must_use]
    pub fn for_codemodel(model: &'a ProjectModel) -> Self {
        Self {
            codemodel_backtraces: true,
            ..Self::new(model)
        }
    }

    /// Use the final compile units for object file queries made through this session.
    #[must_use]
    pub fn with_object_paths(mut self, paths: &'a ObjectPaths<'a>) -> Self {
        self.object_paths = Some(paths);
        self
    }

    /// Return inherited target-usage `(original_entry, consumer_link_backtrace)` pairs
    /// for File API codemodel backtrace attribution.
    ///
    /// # Errors
    ///
    /// Returns an error if the target or its usage generator expressions are invalid.
    pub fn codemodel_inherited_backtraces(
        &mut self,
        target: TargetId,
        field: UsageField,
        ctx: &EvalContext,
    ) -> Result<Vec<(BT<BString>, Backtrace)>, ResolveError> {
        let name = field.name().as_bytes();
        let mut ctx = self.property_context(target, name, ctx)?;
        if matches!(field, UsageField::LinkOptions | UsageField::LinkDirectories) {
            ctx.traversal = link_options::traversal(self.target(target)?);
        }
        let result = self.walk(target, name, &ctx)?;
        let mut pairs = Vec::new();
        for (contrib_idx, (owner, entries)) in result.contributions.iter().enumerate() {
            if *owner == target {
                continue;
            }
            let Some(link_bt) = result.first_link_bt(contrib_idx) else {
                continue;
            };
            for entry in &**entries {
                let value = if field == UsageField::CompileDefinitions {
                    entry
                        .value
                        .strip_prefix(b"-D")
                        .map_or_else(|| entry.value.clone(), BString::from)
                } else if field == UsageField::IncludeDirectories {
                    includes::normalize_include_separators(&entry.value)
                } else {
                    entry.value.clone()
                };
                pairs.push((BT::new(value, entry.backtrace.clone()), link_bt.clone()));
            }
        }
        Ok(pairs)
    }

    pub(crate) fn with_source_paths(model: &'a ProjectModel, paths: &'a SourcePaths<'a>) -> Self {
        Self {
            ide: paths.ide,
            source_paths: Some(paths),
            ..Self::new(model)
        }
    }

    /// Keep the object lists of [`Self::target_objects`] for the life of this
    /// session and its forks.
    ///
    /// Use it only while the object index of the source paths cannot change,
    /// such as during one build of that index.
    pub(crate) fn with_objects_memo(mut self) -> Self {
        self.objects_memo = Some(Rc::new(RefCell::new(artifacts::ObjectsMemo::new(
            self.model,
        ))));
        self
    }

    fn fork_for_artifacts(&self) -> Self {
        Self {
            model: self.model,
            ide: self.ide,
            artifact_properties: self.artifact_properties.clone(),
            artifact_cycles: self.artifact_cycles.clone(),
            pch_objects: self.pch_objects.clone(),
            runtime_install_targets: IndexSet::new(),
            source_paths: None,
            object_paths: self.object_paths,
            source_reads: self.source_reads.clone(),
            traced_sources: self.traced_sources,
            ids: Arc::clone(&self.ids),
            parsed: ParseCache::default(),
            memo: HashMap::new(),
            shared_memo: self.shared_memo.clone(),
            link_memo: HashMap::new(),
            shared_link_memo: self.shared_link_memo.clone(),
            target_languages: self.target_languages.clone(),
            active_compile_language: None,
            debug_configs: self.debug_configs.clone(),
            debug_properties: self.debug_properties,
            codemodel_backtraces: false,
            active: Vec::new(),
            cycle_count: 0,
            compatible: compatible::Properties::default(),
            provenance: None,
            property_reads: 0,
            has_injections: self.has_injections,
            has_system_interface_includes: self.has_system_interface_includes,
            has_compatible_decls: self.has_compatible_decls,
            has_interface_pic: self.has_interface_pic,
            has_language_runtime_libraries: self.has_language_runtime_libraries,
            has_shared_or_imported_targets: self.has_shared_or_imported_targets,
            objects_memo: self.objects_memo.clone(),
            has_link_feature_overrides: self.has_link_feature_overrides,
            plain: None,
            current_link_bt: None,
        }
    }

    pub(crate) fn with_ide(mut self, ide: Option<crate::ide::IdeFlavor>) -> Self {
        self.ide = ide;
        self
    }

    pub(crate) fn ide(&self) -> Option<crate::ide::IdeFlavor> {
        self.ide
    }

    pub(crate) fn eval_ide_property(
        &mut self,
        id: TargetId,
        property: &[u8],
        value: &BString,
        ctx: &EvalContext,
    ) -> Result<BString, ResolveError> {
        self.eval_ide_property_with_flags(id, property, value, ctx)
            .map(|(value, _)| value)
    }

    pub(crate) fn eval_ide_property_with_flags(
        &mut self,
        id: TargetId,
        property: &[u8],
        value: &BString,
        ctx: &EvalContext,
    ) -> Result<(BString, EvalFlags), ResolveError> {
        let target = self.target(id)?;
        // CMake reports Xcode attribute errors without a call stack.
        if property.starts_with(b"XCODE_ATTRIBUTE_") {
            let entry = BT::new(value.clone(), Default::default());
            return self
                .eval_entry(id, target.dir, property, &entry, ctx, false)
                .map_err(|error| match error {
                    ResolveError::Genex(error) => ResolveError::Genex(error.without_location()),
                    error => error,
                });
        }
        let entry = BT::new(value.clone(), target.backtrace.clone());
        self.eval_entry(id, target.dir, property, &entry, ctx, false)
    }

    pub(crate) fn source_paths(&self) -> Option<&'a SourcePaths<'a>> {
        self.source_paths
    }

    pub(crate) fn parse_genex(&mut self, input: &[u8]) -> Result<Arc<GenexAst>, GenexError> {
        self.parsed.parse(input)
    }

    /// Borrow a generator expression host with the given default lookup directory.
    pub fn host(&mut self, lookup_dir: DirId) -> ModelGenexHost<'a, '_> {
        ModelGenexHost::new(self, lookup_dir)
    }

    /// Collect a typed usage property in encounter order.
    pub fn collect(
        &mut self,
        target: TargetId,
        field: UsageField,
        ctx: &EvalContext,
    ) -> Result<UsageValue, ResolveError> {
        self.collect_usage(target, field, ctx, false, false)
            .map(|(value, _)| value)
    }

    pub(crate) fn collect_for_result(
        &mut self,
        target: TargetId,
        field: UsageField,
        ctx: &EvalContext,
    ) -> Result<UsageValue, ResolveError> {
        // A resolver that records provenance keeps the provider origin of each
        // entry, which `wefti explain` reports.
        let record = self.provenance.is_some();
        let (value, chains) = self.collect_usage(target, field, ctx, record, !record)?;
        if let (Some(provenance), Some(chains)) = (&mut self.provenance, chains) {
            for (entry, hops) in value.entries.iter().zip(chains) {
                provenance.record(
                    target,
                    &ctx.config,
                    crate::ChainKind::Usage(field),
                    entry,
                    hops,
                    Vec::new(),
                );
            }
        }
        Ok(value)
    }

    /// Collect a usage property. With `link_step`, an inherited link option
    /// has the backtrace of the consumer link item that brought it, as the link
    /// step of `cmGeneratorTarget::GetLinkOptions` gives it.
    fn collect_usage(
        &mut self,
        target: TargetId,
        field: UsageField,
        ctx: &EvalContext,
        record: bool,
        link_step: bool,
    ) -> Result<(UsageValue, Option<UsagePaths>), ResolveError> {
        let name = field.name().as_bytes();
        let mut ctx = self.property_context(target, name, ctx)?;
        let mut chains = record.then(Vec::new);
        let mut value = if field == UsageField::LinkOptions
            && self.target(target)?.kind == TargetKind::StaticLibrary
        {
            let mut value = self.archive_options(target, &ctx)?;
            let mut seen = IndexMap::new();
            for entry in std::mem::take(&mut value.entries) {
                seen.entry(entry.value).or_insert(entry.backtrace);
            }
            value.entries.extend(
                seen.into_iter()
                    .map(|(value, backtrace)| BT::new(value, backtrace)),
            );
            if let Some(chains) = &mut chains {
                chains.resize_with(value.entries.len(), Vec::new);
            }
            value
        } else {
            // CMP0099 makes link properties transitive over private static dependencies.
            if matches!(field, UsageField::LinkOptions | UsageField::LinkDirectories) {
                ctx.traversal = link_options::traversal(self.target(target)?);
            }
            let result = self.walk(target, name, &ctx)?;
            self.log_usage(target, name, &result);
            let total_entries: usize = result
                .contributions
                .iter()
                .map(|(_, entries)| entries.len())
                .sum();
            let mut value = UsageValue {
                entries: Vec::with_capacity(total_entries),
                flags: result.flags,
            };
            let mut seen = HashSet::with_capacity(total_entries);
            for (contrib_idx, (owner, entries)) in result.contributions.iter().enumerate() {
                if field == UsageField::LinkDirectories
                    && self.property_reads == 0
                    && let Some(paths) = self.source_paths()
                {
                    crate::resolve_link::directories::check_relative(
                        self.model,
                        paths,
                        self.target(target)?,
                        self.target(*owner)?,
                        entries,
                    )?;
                }
                // `cmEvaluatedTargetProperty`: an inherited entry has the
                // backtrace of the consumer link item that brought it.
                let codemodel_bt = if self.codemodel_backtraces
                    || (link_step
                        && matches!(field, UsageField::LinkOptions | UsageField::LinkDirectories))
                {
                    result.first_link_bt(contrib_idx)
                } else {
                    None
                };
                for entry in &**entries {
                    if seen.insert(entry.value.as_slice()) {
                        let mut entry = entry.clone();
                        if let Some(link_bt) = codemodel_bt {
                            entry.backtrace.clone_from(link_bt);
                        }
                        value.entries.push(entry);
                        if let Some(chains) = &mut chains {
                            chains.push(
                                result
                                    .chains
                                    .as_ref()
                                    .and_then(|paths| paths.get(owner))
                                    .cloned()
                                    .unwrap_or_default(),
                            );
                        }
                    }
                }
            }
            value
        };
        if field == UsageField::LinkOptions {
            self.prepare_link_options(target, &ctx, &mut value, chains.as_mut())?;
        }
        Ok((value, chains))
    }

    /// Collect a usage property by name, including sources and custom transitive properties.
    pub fn collect_property(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<UsageValue, ResolveError> {
        self.collect_property_with(target, name, ctx, None)
    }

    /// Collect a usage property with an optional traversal in place of the
    /// traversal that the property name selects.
    pub(crate) fn collect_property_with(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
        traversal: Option<UsageTraversal>,
    ) -> Result<UsageValue, ResolveError> {
        if self
            .active
            .last()
            .is_some_and(|(id, prop)| *id != target || prop != name)
            && self
                .active
                .iter()
                .any(|(id, prop)| *id == target && prop == name)
        {
            self.cycle_count += 1;
            return Ok(UsageValue::default());
        }
        let mut ctx = self.property_context(target, name, ctx)?;
        if let Some(traversal) = traversal {
            ctx.traversal = traversal;
        }
        if matches!(name, b"LINK_LIBRARIES" | b"INTERFACE_LINK_LIBRARIES") {
            return self.link_property(target, name, &ctx);
        }
        let result = self.walk(target, name, &ctx)?;
        if self.property_reads == 0 {
            self.log_usage(target, name, &result);
        }
        let entries = if self.codemodel_backtraces {
            let total: usize = result
                .contributions
                .iter()
                .map(|(_, entries)| entries.len())
                .sum();
            let mut entries = Vec::with_capacity(total);
            for (contrib_idx, (_, contrib_entries)) in result.contributions.iter().enumerate() {
                let codemodel_bt = result.first_link_bt(contrib_idx);
                for entry in &**contrib_entries {
                    let mut entry = entry.clone();
                    if let Some(link_bt) = codemodel_bt {
                        entry.backtrace.clone_from(link_bt);
                    }
                    entries.push(entry);
                }
            }
            entries
        } else {
            result
                .contributions
                .iter()
                .flat_map(|(_, entries)| entries.iter().cloned())
                .collect()
        };
        Ok(UsageValue {
            entries,
            flags: result.flags,
        })
    }

    fn property_context(
        &self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<EvalContext, ResolveError> {
        let mut ctx = context(target, ctx, self.traversal(target, name));
        ctx.head.get_or_insert(handle(target));
        self.check_reentry(target, name)?;
        Ok(ctx)
    }

    fn traversal(&self, target: TargetId, name: &[u8]) -> UsageTraversal {
        let base = interface_base(name);
        if base.starts_with(b"LINK_")
            || self
                .model
                .target(target)
                .and_then(|t| t.props.get(b"TRANSITIVE_LINK_PROPERTIES"))
                .is_some_and(|props| {
                    list::split(props, list::Empty::Drop)
                        .iter()
                        .any(|p| p == base)
                })
        {
            UsageTraversal::Link
        } else {
            UsageTraversal::Compile
        }
    }

    fn target(&self, target: TargetId) -> Result<&'a Target, ResolveError> {
        self.model
            .target(target)
            .ok_or_else(|| ResolveError::Message("Unknown target.".into()))
    }

    fn check_reentry(&self, target: TargetId, name: &[u8]) -> Result<(), ResolveError> {
        if self
            .active
            .iter()
            .any(|(id, prop)| *id == target && prop == name)
        {
            return Err(GenexError::SelfReference {
                target: self.target(target)?.name.clone(),
            }
            .into());
        }
        Ok(())
    }

    fn with_property<T>(
        &mut self,
        target: TargetId,
        name: &[u8],
        evaluate: impl FnOnce(&mut Self) -> Result<T, ResolveError>,
    ) -> Result<T, ResolveError> {
        if self.active.len() >= MAX_WALK_DEPTH {
            return Err(GenexError::TooDeep.into());
        }
        self.active.push((target, name.into()));
        let result = evaluate(self);
        self.active.pop();
        result
    }

    fn walk(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<Arc<WalkValue>, ResolveError> {
        if self.active.is_empty() && self.property_reads == 0 && self.source_reads.is_none() {
            self.warm_dependencies(target, name, ctx)?;
        }
        let mut visited = HashMap::new();
        let (value, _) = self.walk_with(target, name, ctx, &mut visited)?;
        Ok(value)
    }

    /// Build the memo key of one walk with no head.
    fn memo_key<'k>(&self, target: TargetId, name: &'k [u8], ctx: &'k EvalContext) -> MemoKey<'k> {
        MemoKey {
            target,
            property: Cow::Borrowed(name),
            config: Cow::Borrowed(&ctx.config.0),
            language: ctx
                .language
                .as_ref()
                .map(|value| Cow::Borrowed(value.as_slice())),
            head: None,
            traversal: ctx.traversal,
            link_language: ctx
                .link_language
                .as_ref()
                .map(|value| Cow::Borrowed(value.as_slice())),
            device_link: ctx.device_link,
            property_read: self.property_reads > 0,
            command_config: ctx
                .command_config
                .as_ref()
                .map(|value| Cow::Borrowed(value.0.as_slice())),
            output_config: ctx
                .output_config
                .as_ref()
                .map(|value| Cow::Borrowed(value.0.as_slice())),
        }
    }

    fn memo_get(&self, key: &MemoKey<'_>) -> Option<Arc<WalkValue>> {
        self.memo
            .get(key)
            .or_else(|| {
                self.shared_memo
                    .as_deref()
                    .and_then(|shared| shared.get(key))
            })
            .cloned()
    }

    fn is_memoized(&self, target: TargetId, name: &[u8], ctx: &EvalContext) -> bool {
        let need_first_links = self.tracks_first_links(name);
        let mut key = self.memo_key(target, name, ctx);
        if self
            .memo_get(&key)
            .is_some_and(|value| !need_first_links || value.has_first_links)
        {
            return true;
        }
        key.head = ctx.head.and_then(|id| self.ids.get(id.0 as usize).copied());
        key.head.is_some()
            && self
                .memo_get(&key)
                .is_some_and(|value| !need_first_links || value.has_first_links)
    }

    /// Targets that a walk of `name` on `target` visits next.
    fn edge_targets(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<Vec<TargetId>, ResolveError> {
        let (links, _) = self.usage_links(target, name.starts_with(b"INTERFACE_"), ctx)?;
        Ok(links.iter().flat_map(|item| item.edge_targets()).collect())
    }

    /// Memoize the interface walks of a deep dependency chain bottom-up.
    ///
    /// A walk recurses once per link hop. The memo keeps the recursion shallow
    /// only when the dependencies were walked first, and this depends on the
    /// declaration order and on how the targets are split between workers.
    /// This pass finds the dependencies that are not in the memo with an
    /// iterative depth-first search. When the longest chain of such
    /// dependencies is deep, it walks them in post-order, so that each walk
    /// finds the walks of its dependencies in the memo. Shallow graphs keep
    /// their usual evaluation order. A cycle or an expression that prevents
    /// memoization keeps the walk deep, and the real walk then reports
    /// [`GenexError::TooDeep`] as before.
    fn warm_dependencies(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
    ) -> Result<(), ResolveError> {
        const WARM_DEPTH: usize = MAX_WALK_DEPTH / 8;
        let dependency_name = if name.starts_with(b"INTERFACE_") {
            Cow::Borrowed(name)
        } else {
            interface_property_name(name)
        };
        let (root_links, _) = self.usage_links(target, name.starts_with(b"INTERFACE_"), ctx)?;
        if root_links
            .iter()
            .flat_map(|item| item.edge_targets())
            .all(|dep| dep == target || self.is_memoized(dep, &dependency_name, ctx))
        {
            return Ok(());
        }
        // Depth of each finished node; `None` marks a node on the search path.
        let mut depth: HashMap<TargetId, Option<usize>> = HashMap::from([(target, None)]);
        let mut order = Vec::new();
        let root_edges: Vec<TargetId> = root_links
            .iter()
            .flat_map(|item| item.edge_targets())
            .collect();
        let mut stack = vec![(target, root_edges, 0usize)];
        while let Some((node, edges, next)) = stack.last_mut() {
            let Some(&dependency) = edges.get(*next) else {
                let node = *node;
                let deepest = edges
                    .iter()
                    .filter_map(|child| depth.get(child).copied().flatten())
                    .max()
                    .unwrap_or(0);
                stack.pop();
                depth.insert(node, Some(deepest + 1));
                if node != target {
                    order.push(node);
                }
                continue;
            };
            *next += 1;
            if depth.contains_key(&dependency)
                || self.is_memoized(dependency, &dependency_name, ctx)
            {
                continue;
            }
            depth.insert(dependency, None);
            let edges = self.edge_targets(dependency, &dependency_name, ctx)?;
            stack.push((dependency, edges, 0));
        }
        if depth.get(&target).copied().flatten().unwrap_or(0) < WARM_DEPTH {
            return Ok(());
        }
        for dependency in order {
            let mut visited = HashMap::new();
            if self
                .walk_with(dependency, &dependency_name, ctx, &mut visited)
                .is_err()
            {
                break;
            }
        }
        Ok(())
    }

    fn walk_with(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
        visited: &mut HashMap<(TargetId, bool), usize>,
    ) -> Result<(Arc<WalkValue>, usize), ResolveError> {
        // A link graph may contain a cycle. Stop this branch and avoid caching its
        // partial result. A generator expression that re-enters a property is an error.
        let in_cycle = self
            .active
            .iter()
            .any(|(id, prop)| *id == target && prop == name);
        if in_cycle {
            self.cycle_count += 1;
            return Ok((Arc::default(), 0));
        }
        let is_iface = name.starts_with(b"INTERFACE_");
        let need_first_links = self.tracks_first_links(name);
        let start_seq = visited.len();
        let mut key = self.memo_key(target, name, ctx);
        let lookup_cached = |this: &Self,
                             key: &MemoKey<'_>,
                             visited: &mut HashMap<(TargetId, bool), usize>|
         -> Option<Arc<WalkValue>> {
            let value = this.memo_get(key)?;
            if need_first_links && !value.has_first_links {
                return None;
            }
            if ctx.traversal == UsageTraversal::Link && !visited.is_empty() {
                if visited.contains_key(&(target, is_iface))
                    || value
                        .contributions
                        .iter()
                        .any(|(owner, _)| visited.contains_key(&(*owner, true)))
                {
                    return None;
                }
                let seq = visited.len();
                visited.entry((target, is_iface)).or_insert(seq);
                for (owner, _) in &value.contributions {
                    let seq = visited.len();
                    visited.entry((*owner, true)).or_insert(seq);
                }
            }
            Some(value)
        };
        if self.source_reads.is_none()
            && let Some(value) = lookup_cached(self, &key, visited)
        {
            return Ok((value, usize::MAX));
        }
        key.head = ctx.head.and_then(|id| self.ids.get(id.0 as usize).copied());
        if self.source_reads.is_none()
            && let Some(value) = lookup_cached(self, &key, visited)
        {
            return Ok((value, usize::MAX));
        }
        let cycle_count = self.cycle_count;
        let (walk_value, min_dep_seq) = self.walk_once(target, name, ctx, visited)?;
        let value = Arc::new(walk_value);
        let self_contained = ctx.traversal == UsageTraversal::Compile || min_dep_seq >= start_seq;
        if self.source_reads.is_none() && self.cycle_count == cycle_count && self_contained {
            if !value.flags.head_sensitive {
                key.head = None;
            }
            self.memo.insert(key.into_owned(), Arc::clone(&value));
        }
        Ok((value, min_dep_seq))
    }

    fn walk_once(
        &mut self,
        target: TargetId,
        name: &[u8],
        ctx: &EvalContext,
        visited: &mut HashMap<(TargetId, bool), usize>,
    ) -> Result<(WalkValue, usize), ResolveError> {
        // A query on a direct property can reach the root's interface.
        let key = (target, name.starts_with(b"INTERFACE_"));
        if let Some(&seq) = visited.get(&key) {
            self.cycle_count += usize::from(ctx.traversal == UsageTraversal::Compile);
            return Ok((WalkValue::default(), seq));
        }
        let seq = visited.len();
        visited.insert(key, seq);
        self.with_property(target, name, |this| {
            this.walk_uncached(target, name, ctx, visited)
        })
    }

    fn walk_uncached(
        &mut self,
        id: TargetId,
        name: &[u8],
        ctx: &EvalContext,
        visited: &mut HashMap<(TargetId, bool), usize>,
    ) -> Result<(WalkValue, usize), ResolveError> {
        let target = self.target(id)?;
        let mut own = UsageValue::default();
        if let Some(field) = UsageField::from_name(name) {
            let directory = &self.model.dir(target.dir).usage;
            let entries = target.usage.entries(field);
            if field == UsageField::CompileDefinitions
                && !target.is_imported()
                && target.kind != TargetKind::InterfaceLibrary
            {
                // Replace the directory snapshot with the directory's current definitions.
                let definitions = directory.entries(field);
                let inherited: HashSet<_> = definitions.iter().map(entry_origin).collect();
                let target_definitions = entries.iter().filter(|entry| {
                    !is_directory_definition(entry) && !inherited.contains(&entry_origin(entry))
                });
                self.eval_entries(
                    id,
                    name,
                    target_definitions.chain(definitions),
                    ctx,
                    &mut own,
                )?;
            } else {
                // include_directories() updates existing targets in search order.
                let entries = if field == UsageField::IncludeDirectories
                    && !target.is_imported()
                    && !target.usage.fields.contains_key(&field)
                {
                    directory.entries(field)
                } else {
                    entries
                };
                self.eval_entries(id, name, entries, ctx, &mut own)?;
            }
        } else if name == b"SOURCES" {
            self.eval_entries(id, name, &target.sources, ctx, &mut own)?;
            if let Some(sources) = self.traced_sources.and_then(|sources| sources.get(&id)) {
                let dir = self.model.dir(target.dir);
                for source in sources {
                    if !own.entries.iter().any(|entry| {
                        [&dir.source_dir, &dir.binary_dir].into_iter().any(|base| {
                            crate::sources::absolute_path(base, &entry.value) == *source
                        })
                    }) {
                        own.entries
                            .push(BT::new(source.clone(), target.backtrace.clone()));
                    }
                }
            }
        } else if let Some(entries) = target.props.tracked_entries(name) {
            self.eval_entries(id, name, entries, ctx, &mut own)?;
        } else if let Some(raw) = target.props.get(name) {
            let entry = BT::new(raw.clone(), target.backtrace.clone());
            self.eval_entries(id, name, &[entry], ctx, &mut own)?;
        }

        let interface = name.starts_with(b"INTERFACE_");
        let dependency_name = if interface {
            Cow::Borrowed(name)
        } else {
            interface_property_name(name)
        };
        let (links, flags) = self.usage_links(id, interface, ctx)?;
        let track_first_links = self.tracks_first_links(name);
        let mut result = WalkValue {
            has_first_links: track_first_links,
            flags: own.flags.union(flags),
            ..WalkValue::default()
        };
        if !own.entries.is_empty()
            || (matches!(name, b"SOURCES" | b"INTERFACE_SOURCES") && !target.file_sets.is_empty())
        {
            result.contributions.push((id, own.entries.into()));
        }
        let direct_edge_count = links.iter().flat_map(|item| item.edges()).take(2).count();
        let mut seen =
            (ctx.traversal == UsageTraversal::Compile && direct_edge_count > 1).then(HashSet::new);
        let track_full_chains = self.provenance.is_some() || self.debug_properties;
        let mut min_dep_seq = usize::MAX;
        for (dependency, edge) in links.iter().flat_map(|item| item.edges()) {
            if ctx.traversal == UsageTraversal::Link
                && let Some(&dep_seq) = visited.get(&(dependency, true))
            {
                min_dep_seq = min_dep_seq.min(dep_seq);
                if self
                    .active
                    .iter()
                    .any(|(active_id, _)| *active_id == dependency)
                {
                    self.cycle_count += 1;
                }
                continue;
            }
            let previous_link_bt = if self.current_link_bt.is_none() {
                self.current_link_bt.replace(edge.text.backtrace.clone())
            } else {
                None
            };
            let restore_link_bt = previous_link_bt.is_none() && self.current_link_bt.is_some();
            let value = self.walk_with(dependency, &dependency_name, ctx, visited);
            if restore_link_bt {
                self.current_link_bt = previous_link_bt;
            }
            let (value, child_min_dep) = value?;
            min_dep_seq = min_dep_seq.min(child_min_dep);
            result.flags = result.flags.union(value.flags);
            let start = result.contributions.len();
            result.contributions.reserve(value.contributions.len());
            for (owner, entries) in &value.contributions {
                if *owner == id || seen.as_mut().is_some_and(|seen| !seen.insert(*owner)) {
                    continue;
                }
                result.contributions.push((*owner, Arc::clone(entries)));
                if track_full_chains {
                    let mut chain = vec![edge.hop(dependency)];
                    if let Some(path) = value.chains.as_ref().and_then(|chains| chains.get(owner)) {
                        chain.extend_from_slice(path);
                    }
                    result
                        .chains
                        .get_or_insert_with(IndexMap::new)
                        .insert(*owner, chain);
                }
            }
            let end = result.contributions.len();
            if track_first_links && end > start {
                result
                    .first_links
                    .push((start, end, edge.text.backtrace.clone()));
            }
        }
        Ok((result, min_dep_seq))
    }

    pub(crate) fn source_file_sets(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<Vec<SourceFileSetEntry<'a>>, ResolveError> {
        let mut ctx = context(target, ctx, UsageTraversal::Compile);
        ctx.head.get_or_insert(handle(target));
        let owners = self.walk(target, b"SOURCES", &ctx)?;
        let model = self.model;
        Ok(owners
            .contributions
            .iter()
            .enumerate()
            .filter_map(|(contrib_idx, (owner, _))| {
                let link_bt = (*owner != target)
                    .then(|| owners.first_link_bt(contrib_idx).cloned())
                    .flatten();
                Some((model.target(*owner)?, link_bt))
            })
            .flat_map(|(owner, link_bt)| {
                owner.file_sets.iter().map(move |id| (*id, link_bt.clone()))
            })
            .filter_map(|(id, link_bt)| Some((id, model.file_set(id)?, link_bt)))
            .filter(|(_, set, _)| {
                let own = set.target == target;
                match set.kind {
                    FileSetKind::Headers => own,
                    FileSetKind::Sources if !own => set.scope != UsageScope::Private,
                    _ => {
                        own && (set.scope != UsageScope::Interface
                            || model.target(target).is_some_and(|target| {
                                crate::cxx_modules::is_std_provider(target)
                                    || crate::cxx_modules::is_synthetic_provider(target)
                            }))
                    }
                }
            })
            .collect())
    }

    /// Evaluate file set paths in the property owner and consumer contexts.
    ///
    /// For file-set `BASE_DIRS` and `SOURCES` entries, mirrors CMake's
    /// `cmGeneratorFileSet::CompileFileEntries` and `EvaluateFileEntry` (two list
    /// splits across generator-expression evaluation) without the extra list
    /// serialization step that only target-source expansion performs.
    pub fn file_set_paths(
        &mut self,
        owner: TargetId,
        property: &[u8],
        entries: &[BT<BString>],
        ctx: &EvalContext,
    ) -> Result<Vec<BT<BString>>, ResolveError> {
        let mut result = UsageValue::default();
        let dir = self.target(owner)?.dir;
        let is_file_set_entries = matches!(property, b"BASE_DIRS" | b"SOURCES");
        for entry in entries {
            if is_file_set_entries {
                for raw in list::split(&entry.value, list::Empty::Drop) {
                    let item = BT::new(raw, entry.backtrace.clone());
                    let (value, _) = self.eval_entry(owner, dir, property, &item, ctx, false)?;
                    for evaluated in list::split(&value, list::Empty::Drop) {
                        result.entries.push(BT::new(
                            self.usage_path(dir, property, evaluated),
                            entry.backtrace.clone(),
                        ));
                    }
                }
            } else {
                let (value, _) = self.eval_entry(owner, dir, property, entry, ctx, false)?;
                result
                    .entries
                    .extend(
                        list::split(&value, list::Empty::Drop)
                            .into_iter()
                            .map(|value| {
                                BT::new(
                                    self.usage_path(dir, property, value),
                                    entry.backtrace.clone(),
                                )
                            }),
                    );
            }
        }
        Ok(result.entries)
    }

    /// Evaluate a file set's `SOURCES` entries at the target-source boundary.
    ///
    /// `PRIVATE`/`PUBLIC` file sets (and propagated `SOURCES` file sets) enter a
    /// target's `SOURCES` through `FileSetPropertyEntry::Evaluate`
    /// (`cmList::to_string` followed by target `SOURCES` list expansion).
    /// `INTERFACE` `HEADERS` file sets are never added to `SOURCES`, so they
    /// stay on the two-split `EvaluateFileEntry` path.
    pub(crate) fn file_set_target_sources(
        &mut self,
        set: &wefti_model::FileSet,
        ctx: &EvalContext,
    ) -> Result<Vec<BT<BString>>, ResolveError> {
        let evaluated = self.file_set_paths(set.target, b"SOURCES", &set.files, ctx)?;
        if set.kind == FileSetKind::Headers && set.scope == UsageScope::Interface {
            return Ok(evaluated);
        }
        let mut out = Vec::with_capacity(evaluated.len());
        for entry in evaluated {
            for item in list::split(&entry.value, list::Empty::Drop) {
                out.push(BT::new(item, entry.backtrace.clone()));
            }
        }
        Ok(out)
    }

    pub(crate) fn eval_source_compile_flags(
        &mut self,
        target: TargetId,
        entry: &BT<BString>,
        ctx: &EvalContext,
    ) -> Result<BString, ResolveError> {
        let dir = self.target(target)?.dir;
        let (value, _) = self.eval_entry(target, dir, b"COMPILE_FLAGS", entry, ctx, false)?;
        Ok(value)
    }
}

fn entry_origin(entry: &BT<BString>) -> (&[u8], Option<*const Frame>) {
    // Copies of an entry share the same backtrace frame.
    (
        entry.value.as_slice(),
        entry.backtrace.top().map(std::ptr::from_ref),
    )
}

fn is_directory_definition(entry: &BT<BString>) -> bool {
    entry
        .backtrace
        .top()
        .and_then(|frame| frame.name.as_deref())
        .is_some_and(|name| {
            [
                b"add_definitions".as_slice(),
                b"add_compile_definitions",
                b"set_directory_properties",
            ]
            .iter()
            .any(|command| name.eq_ignore_ascii_case(command))
        })
}

/// Collect `field` for `target` and its transitive interface in `ctx`.
pub fn collect(
    model: &ProjectModel,
    target: TargetId,
    field: UsageField,
    ctx: &EvalContext,
) -> Result<UsageValue, ResolveError> {
    UsageResolver::new(model).collect(target, field, ctx)
}

/// Collect includes in search order and mark system paths.
pub fn collect_includes(
    model: &ProjectModel,
    target: TargetId,
    ctx: &EvalContext,
) -> Result<Vec<InterfaceInclude>, ResolveError> {
    UsageResolver::new(model).collect_includes(target, ctx)
}

fn context(target: TargetId, ctx: &EvalContext, traversal: UsageTraversal) -> EvalContext {
    EvalContext {
        current: Some(handle(target)),
        traversal,
        ..ctx.clone()
    }
}

pub(crate) fn handle(id: TargetId) -> TargetHandle {
    TargetHandle(id.index() as u32)
}

fn interface_property_name(name: &[u8]) -> Cow<'static, [u8]> {
    match name {
        b"INCLUDE_DIRECTORIES" => Cow::Borrowed(b"INTERFACE_INCLUDE_DIRECTORIES"),
        b"COMPILE_DEFINITIONS" => Cow::Borrowed(b"INTERFACE_COMPILE_DEFINITIONS"),
        b"COMPILE_OPTIONS" => Cow::Borrowed(b"INTERFACE_COMPILE_OPTIONS"),
        b"COMPILE_FEATURES" => Cow::Borrowed(b"INTERFACE_COMPILE_FEATURES"),
        b"LINK_OPTIONS" => Cow::Borrowed(b"INTERFACE_LINK_OPTIONS"),
        b"LINK_DIRECTORIES" => Cow::Borrowed(b"INTERFACE_LINK_DIRECTORIES"),
        b"LINK_DEPENDS" => Cow::Borrowed(b"INTERFACE_LINK_DEPENDS"),
        b"SOURCES" => Cow::Borrowed(b"INTERFACE_SOURCES"),
        b"PRECOMPILE_HEADERS" => Cow::Borrowed(b"INTERFACE_PRECOMPILE_HEADERS"),
        _ => Cow::Owned([b"INTERFACE_", name].concat()),
    }
}

fn interface_base(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"INTERFACE_").unwrap_or(name)
}

fn on(target: &Target, property: &[u8]) -> bool {
    target
        .props
        .get(property)
        .is_some_and(|value| truth::is_on(value))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod codemodel_backtrace_tests {
    use wefti_diag::{Backtrace, Frame, FrameKind};
    use wefti_genex::EvalContext;
    use wefti_model::{
        BT, DirId, LinkItem, ProjectModel, Target, TargetKind, TargetOrigin, UsageField, UsageScope,
    };

    use wefti_base::BString;

    use super::{UsageResolver, UsageValue, provenance};

    fn trace(file: &str, line: u32, command: &str) -> Backtrace {
        Backtrace::default().push(Frame {
            file: file.as_bytes().into(),
            line,
            name: Some(command.as_bytes().into()),
            kind: FrameKind::Command,
        })
    }

    fn link_item(target: &str, scope: UsageScope, bt: Backtrace) -> LinkItem {
        LinkItem {
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
            text: BT::new(target.into(), bt),
            lookup_dir: DirId::ROOT,
        }
    }

    #[test]
    fn collect_property_for_codemodel_attributes_inherited_sources_to_consumer_link()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());

        let mut iface = Target::new(
            "usearch".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/CMakeLists.txt", 1, "add_library"),
            Default::default(),
        );
        // The resolver reads `INTERFACE_SOURCES` from the usage requirements.
        iface.usage.push(
            UsageField::InterfaceSources,
            BT::new(
                "/src/usearch.hpp".into(),
                trace("/src/CMakeLists.txt", 2, "target_sources"),
            ),
        );
        model.add_target(iface)?;

        let own_bt = trace("/src/CMakeLists.txt", 5, "add_executable");
        let link_bt = trace("/src/CMakeLists.txt", 6, "target_link_libraries");
        let mut app = Target::new(
            "bench".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            own_bt.clone(),
            Default::default(),
        );
        app.sources
            .push(BT::new("/src/bench.cpp".into(), own_bt.clone()));
        app.usage.link_libraries = Some(vec![link_item(
            "usearch",
            UsageScope::Private,
            link_bt.clone(),
        )]);
        let app_id = model.add_target(app)?;

        let mut resolver = UsageResolver::for_codemodel(&model);
        let collected = resolver.collect_property(app_id, b"SOURCES", &EvalContext::default())?;
        assert_eq!(collected.entries.len(), 2);
        assert_eq!(collected.entries[0].value, "/src/bench.cpp");
        assert!(collected.entries[0].backtrace.same_call(&own_bt));
        assert_eq!(collected.entries[1].value, "/src/usearch.hpp");
        assert!(
            collected.entries[1].backtrace.same_call(&link_bt),
            "inherited INTERFACE_SOURCES must carry consumer target_link_libraries backtrace"
        );
        Ok(())
    }

    #[test]
    fn inherited_link_options_carry_the_consumer_link_item_backtrace_only_in_the_link_step()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let option_bt = trace("/src/CMakeLists.txt", 4, "target_link_options");
        let mut opts = Target::new(
            "opts".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/CMakeLists.txt", 3, "add_library"),
            Default::default(),
        );
        opts.usage.push(
            UsageField::InterfaceLinkOptions,
            BT::new("-Wl,-dead_strip".into(), option_bt.clone()),
        );
        model.add_target(opts)?;
        let mut mid = Target::new(
            "mid".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/CMakeLists.txt", 5, "add_library"),
            Default::default(),
        );
        let mid_link_bt = trace("/src/CMakeLists.txt", 6, "target_link_libraries");
        mid.usage.link_libraries = Some(vec![link_item(
            "opts",
            UsageScope::Public,
            mid_link_bt.clone(),
        )]);
        mid.usage.interface_link_libraries =
            Some(vec![link_item("opts", UsageScope::Public, mid_link_bt)]);
        model.add_target(mid)?;
        let own_bt = trace("/src/CMakeLists.txt", 8, "target_link_options");
        let link_bt = trace("/src/CMakeLists.txt", 9, "target_link_libraries");
        let mut app = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/CMakeLists.txt", 7, "add_executable"),
            Default::default(),
        );
        app.usage.push(
            UsageField::LinkOptions,
            BT::new("-Wl,-headerpad_max_install_names".into(), own_bt.clone()),
        );
        app.usage.link_libraries =
            Some(vec![link_item("mid", UsageScope::Private, link_bt.clone())]);
        let app_id = model.add_target(app)?;

        let values = |collected: &UsageValue| -> Vec<BString> {
            collected.entries.iter().map(|e| e.value.clone()).collect()
        };
        let expected = ["-Wl,-headerpad_max_install_names", "-Wl,-dead_strip"];

        // A plain resolver keeps the provider origin, which `wefti explain` reports.
        let mut resolver = UsageResolver::new(&model);
        let ctx = EvalContext::default();
        let collected = resolver.collect(app_id, UsageField::LinkOptions, &ctx)?;
        assert_eq!(values(&collected), expected);
        assert!(collected.entries[0].backtrace.same_call(&own_bt));
        assert!(
            collected.entries[1].backtrace.same_call(&option_bt),
            "plain collect must keep the target_link_options backtrace of the provider"
        );

        // The link step gives an inherited option the consumer link item backtrace.
        let collected = resolver.collect_for_result(app_id, UsageField::LinkOptions, &ctx)?;
        assert_eq!(values(&collected), expected);
        assert!(collected.entries[0].backtrace.same_call(&own_bt));
        assert!(
            collected.entries[1].backtrace.same_call(&link_bt),
            "the link step must carry the consumer target_link_libraries backtrace"
        );

        // A link step that records provenance keeps the provider origin.
        let mut resolver = UsageResolver::new(&model);
        resolver.provenance = Some(provenance::Provenance::default());
        let collected = resolver.collect_for_result(app_id, UsageField::LinkOptions, &ctx)?;
        assert!(collected.entries[1].backtrace.same_call(&option_bt));

        // The File API resolver gives the consumer link item backtrace.
        let mut resolver = UsageResolver::for_codemodel(&model);
        let collected = resolver.collect(app_id, UsageField::LinkOptions, &ctx)?;
        assert!(collected.entries[1].backtrace.same_call(&link_bt));
        Ok(())
    }

    #[test]
    fn codemodel_preserves_consumer_link_backtrace_for_transitive_includes_after_memoization()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());

        let mbedtls_inc_bt = trace(
            "/src/mbedtls/CMakeLists.txt",
            10,
            "target_include_directories",
        );
        let mut mbedtls = Target::new(
            "mbedtls".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/mbedtls/CMakeLists.txt", 1, "add_library"),
            Default::default(),
        );
        mbedtls.usage.push(
            UsageField::InterfaceIncludeDirectories,
            BT::new("/src/mbedtls/include/".into(), mbedtls_inc_bt.clone()),
        );
        model.add_target(mbedtls)?;

        let libssh2_link_bt = trace("/src/libssh2/CMakeLists.txt", 20, "target_link_libraries");
        let mut libssh2 = Target::new(
            "libssh2".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/libssh2/CMakeLists.txt", 1, "add_library"),
            Default::default(),
        );
        libssh2.usage.interface_link_libraries = Some(vec![link_item(
            "mbedtls",
            UsageScope::Interface,
            libssh2_link_bt,
        )]);
        model.add_target(libssh2)?;

        let sfml_link_bt = trace("/src/sfml/CMakeLists.txt", 30, "target_link_libraries");
        let mut sfml_network = Target::new(
            "sfml-network".into(),
            TargetKind::SharedLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace("/src/sfml/CMakeLists.txt", 1, "add_library"),
            Default::default(),
        );
        sfml_network.usage.link_libraries = Some(vec![link_item(
            "libssh2",
            UsageScope::Private,
            sfml_link_bt.clone(),
        )]);
        let sfml_id = model.add_target(sfml_network)?;

        // Warm a non-codemodel resolver first and share its memo snapshot with a codemodel resolver.
        let mut warm = UsageResolver::new(&model);
        let _ = warm.collect(
            sfml_id,
            UsageField::IncludeDirectories,
            &EvalContext::default(),
        )?;
        let snapshot = warm.memo_snapshot();

        let mut codemodel = UsageResolver::for_codemodel(&model).with_memos(&snapshot);
        let pairs = codemodel.codemodel_inherited_backtraces(
            sfml_id,
            UsageField::IncludeDirectories,
            &EvalContext::default(),
        )?;
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].0.value, "/src/mbedtls/include");
        assert!(pairs[0].0.backtrace.same_call(&mbedtls_inc_bt));
        assert!(
            pairs[0].1.same_call(&sfml_link_bt),
            "transitive INTERFACE_INCLUDE_DIRECTORIES must attribute to sfml-network link edge"
        );
        Ok(())
    }
}

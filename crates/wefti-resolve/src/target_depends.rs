//! Target-level build order (`cmComputeTargetDepends`).
//!
//! The graph has one node for each target in the build system, in directory and
//! creation order. Its edges come from the link implementation, the transitive
//! link interfaces, object library references, and the utility items of each
//! target. Cycles among static libraries become one strongly connected component.
//! The final graph orders the members of each component as a linked list and
//! connects components from tail to head.

use indexmap::{IndexMap, IndexSet};
use wefti_base::{BString, list, truth};
use wefti_diag::Backtrace;
use wefti_genex::{ConfigId, EvalContext, UsageTraversal};
use wefti_model::{CustomCommandKind, ProjectModel, Target, TargetId, TargetKind};

use crate::sources::SourcePaths;
use crate::usage::{ResolvedLinkItem, ResolvedLinkKind, UsageResolver, handle};
use crate::{BuildGraph, ResolveError, ResolvedTarget};

/// One edge of the final target dependency graph (`cmTargetDepend`).
#[derive(Clone, Debug)]
pub struct TargetDepend {
    /// The target that must build first.
    pub target: TargetId,
    /// `true` for a utility edge, `false` for a link edge.
    pub strong: bool,
    /// `true` when the dependency uses the command configuration.
    pub cross: bool,
    /// Where the project created the edge (empty for a linearization edge).
    pub backtrace: Backtrace,
}

/// One utility item of a target (`cmGeneratorTarget::GetUtilityItems`).
#[derive(Clone, Debug)]
pub struct UtilityItem {
    /// The target that the utility names. It can be an imported target.
    pub target: TargetId,
    /// `true` when the dependency uses the command configuration.
    pub cross: bool,
    /// Where the project named the utility (empty when CMake records none).
    pub backtrace: Backtrace,
}

/// The target dependency graph of one generation.
#[derive(Clone, Debug, Default)]
pub struct TargetDependGraph {
    nodes: Vec<TargetId>,
    index: IndexMap<TargetId, usize>,
    direct: Vec<Vec<TargetDepend>>,
    utilities: IndexMap<TargetId, Vec<UtilityItem>>,
    traced_sources: IndexMap<TargetId, Vec<BString>>,
    source_paths: IndexMap<TargetId, IndexMap<BString, BString>>,
    generated_sources: IndexMap<TargetId, IndexSet<BString>>,
}

impl TargetDependGraph {
    /// Targets in the build system, in `cmComputeTargetDepends::CollectTargets` order.
    #[must_use]
    pub fn targets(&self) -> &[TargetId] {
        &self.nodes
    }

    /// Return the `cmComputeTargetDepends::CollectTargets` index of `target`,
    /// or `None` for targets outside the build system (such as imported targets).
    #[must_use]
    pub fn target_index(&self, target: TargetId) -> Option<usize> {
        self.index.get(&target).copied()
    }

    /// Direct dependencies of `target` (`GetTargetDirectDepends`), one entry per
    /// dependency, in final graph order. A repeated edge keeps the attributes of
    /// its last occurrence, as `cmTargetDependSet` does.
    #[must_use]
    pub fn direct_depends(&self, target: TargetId) -> &[TargetDepend] {
        self.index
            .get(&target)
            .and_then(|&node| self.direct.get(node))
            .map_or(&[], Vec::as_slice)
    }

    /// All utility items of `target`, in target and cross-configuration order.
    #[must_use]
    pub fn utility_items(&self, target: TargetId) -> &[UtilityItem] {
        self.utilities.get(&target).map_or(&[], Vec::as_slice)
    }

    /// Utility items for the codemodel `orderDependencies`
    /// (`cmFileAPICodemodel.cxx`): all utility items except reserved targets.
    /// The target itself and imported targets stay.
    pub fn order_dependencies<'a>(
        &'a self,
        model: &'a ProjectModel,
        target: TargetId,
    ) -> impl Iterator<Item = &'a UtilityItem> + 'a {
        self.utility_items(target).iter().filter(move |item| {
            model
                .target(item.target)
                .is_some_and(|dependency| !is_reserved_target(&dependency.name))
        })
    }

    /// The full path that a source name of `target` resolves to
    /// (`cmMakefile::GetSource`). A relative name resolves to an earlier
    /// generated output in the binary directory before a file in the source
    /// directory. `name` is one item of a `SOURCES` entry, as written.
    #[must_use]
    pub fn resolved_source(&self, target: TargetId, name: &[u8]) -> Option<&BString> {
        self.source_paths.get(&target)?.get(name)
    }

    /// Return whether `path` (normalized absolute path) is a generated source
    /// visible to `target`, including custom-command outputs/byproducts under
    /// CMP0118/CMP0163 and `file(GENERATE)` outputs.
    #[must_use]
    pub fn is_generated_source(&self, target: TargetId, path: &[u8]) -> bool {
        self.generated_sources
            .get(&target)
            .is_some_and(|set| set.contains(path))
    }

    /// Sources that the dependency trace appends to the sources of `target`
    /// (`cmGeneratorTarget::AddTracedSources`), in discovery order. Each entry is
    /// the `MAIN_DEPENDENCY` of a custom command or `<output>.rule`.
    #[must_use]
    pub fn traced_sources(&self, target: TargetId) -> &[BString] {
        self.traced_sources.get(&target).map_or(&[], Vec::as_slice)
    }
}

/// Return `true` for a name that a generator reserves
/// (`cmGlobalGenerator::IsReservedTarget`).
#[must_use]
pub fn is_reserved_target(name: &[u8]) -> bool {
    matches!(
        name,
        b"all"
            | b"ALL_BUILD"
            | b"help"
            | b"install"
            | b"INSTALL"
            | b"preinstall"
            | b"clean"
            | b"edit_cache"
            | b"rebuild_cache"
            | b"ZERO_CHECK"
    )
}

#[derive(Clone, Debug)]
struct Edge {
    to: usize,
    strong: bool,
    cross: bool,
    backtrace: Backtrace,
}

type Graph = Vec<Vec<Edge>>;

/// Compute the target dependency graph from the resolved targets and the
/// lowered build graphs of all configurations.
pub(crate) fn compute(
    model: &ProjectModel,
    configs: &[ConfigId],
    (targets, graphs): (&[ResolvedTarget], &[BuildGraph]),
    paths: &SourcePaths<'_>,
    usage: &mut UsageResolver<'_>,
) -> Result<TargetDependGraph, ResolveError> {
    let mut graph = TargetDependGraph::default();
    let mut by_dir = IndexMap::<_, Vec<TargetId>>::new();
    for (id, target) in model.targets() {
        if !target.is_imported() {
            by_dir.entry(target.dir).or_default().push(id);
        }
    }
    for (dir, _) in model.dirs() {
        for &id in by_dir.get(&dir).into_iter().flatten() {
            graph.index.insert(id, graph.nodes.len());
            graph.nodes.push(id);
        }
    }
    let resolved: IndexMap<(TargetId, &ConfigId), &ResolvedTarget> = targets
        .iter()
        .map(|target| ((target.id, &target.config), target))
        .collect();
    let link_items = LinkItems::collect(model, configs, &resolved, &graph.nodes, paths, usage)?;
    // The object libraries that own an object file in the evaluated `SOURCES`
    // and `INTERFACE_SOURCES` of a target (`GetExternalObjects`).
    let mut source_objects = IndexMap::<TargetId, IndexSet<TargetId>>::new();
    let mut attached = IndexMap::<TargetId, Vec<wefti_model::CommandId>>::new();
    for (command_id, command) in model.commands() {
        if let CustomCommandKind::Utility(owner)
        | CustomCommandKind::TargetEvent { target: owner, .. } = command.kind
        {
            attached.entry(owner).or_default().push(command_id);
        }
    }
    // An imported target is not a graph node, but a link to it follows its
    // utility items (`AddTargetDepend` for a target outside the build system).
    for (id, target) in model.targets() {
        if target.is_imported() {
            let utilities = utility_items(model, (id, target), &[], graphs);
            if !utilities.is_empty() {
                graph.utilities.insert(id, utilities);
            }
        }
    }
    for &id in &graph.nodes {
        let Some(target) = model.target(id) else {
            continue;
        };
        let commands = attached.get(&id).map_or(&[][..], Vec::as_slice);
        let mut utilities = utility_items(model, (id, target), commands, graphs);
        let traced = traced_sources(model, id, target, graphs);
        if !traced.is_empty() {
            graph.traced_sources.insert(id, traced);
        }
        let dir = model.dir(target.dir);
        let mut names = IndexMap::<BString, BString>::new();
        let mut generated = IndexSet::<BString>::new();
        let mut candidates = IndexSet::<BString>::new();
        let record_name = |name: BString,
                           names: &mut IndexMap<BString, BString>,
                           generated: &mut IndexSet<BString>,
                           candidates: &mut IndexSet<BString>| {
            let resolved_path = if let Some(existing) = names.get(&name) {
                Some(existing.clone())
            } else if let Some(path) = paths.find(dir, &name) {
                names.insert(name.clone(), path.clone());
                Some(path)
            } else {
                None
            };
            let check_path = resolved_path.unwrap_or_else(|| {
                wefti_base::path_lex::Lexical::new(&crate::sources::absolute_path(
                    &dir.source_dir,
                    &name,
                ))
                .normalize()
            });
            candidates.insert(check_path.clone());
            if paths.is_generated(dir, &check_path) {
                generated.insert(check_path);
            }
        };
        for entry in &target.sources {
            for name in list::split(&entry.value, list::Empty::Drop) {
                if wefti_genex::find_genex(&name).is_none() {
                    record_name(name, &mut names, &mut generated, &mut candidates);
                }
            }
        }
        if !matches!(
            target.kind,
            TargetKind::InterfaceLibrary | TargetKind::GlobalTarget
        ) {
            for config in configs {
                let ctx = EvalContext {
                    config: config.clone(),
                    head: Some(handle(id)),
                    traversal: UsageTraversal::Compile,
                    ..EvalContext::default()
                };
                if let Ok(collected) = usage.collect_property(id, b"SOURCES", &ctx) {
                    for entry in collected.entries {
                        if let Some(owner) = paths.object_owner(&entry.value) {
                            if owner != id {
                                source_objects.entry(id).or_default().insert(owner);
                            }
                        } else {
                            record_name(entry.value, &mut names, &mut generated, &mut candidates);
                        }
                    }
                }
                if let Some(resolved_target) = resolved.get(&(id, config)) {
                    for unit in &resolved_target.compile_units {
                        let abs = wefti_base::path_lex::Lexical::new(
                            &crate::sources::absolute_path(&dir.source_dir, &unit.source.value),
                        )
                        .normalize();
                        candidates.insert(abs.clone());
                        if paths.is_generated(dir, &abs) {
                            generated.insert(abs);
                        }
                    }
                }
                for &set_id in &target.file_sets {
                    if let Some(set) = model.file_set(set_id)
                        && let Ok(files) =
                            usage.file_set_paths(set.target, b"SOURCES", &set.files, &ctx)
                    {
                        for file in files {
                            let abs = wefti_base::path_lex::Lexical::new(
                                &crate::sources::absolute_path(&dir.source_dir, &file.value),
                            )
                            .normalize();
                            candidates.insert(abs.clone());
                            if paths.is_generated(dir, &abs) {
                                generated.insert(abs);
                            }
                        }
                    }
                }
            }
        }
        // A source that a utility or event command of this directory writes as a byproduct
        // adds the owner as a utility without a backtrace (`FollowName`).
        for path in &candidates {
            let key = (target.dir, crate::lower::build_relative(model, path));
            if let Some(&owner) = graphs
                .iter()
                .find_map(|graph| graph.byproduct_owners.get(&key))
                .filter(|&&owner| owner != id)
                && !utilities
                    .iter()
                    .any(|item| item.target == owner && !item.cross)
            {
                utilities.push(UtilityItem {
                    target: owner,
                    cross: false,
                    backtrace: Backtrace::default(),
                });
            }
        }
        utilities.sort_by_key(|item| utility_order(model, item));
        graph.utilities.insert(id, utilities);
        if !names.is_empty() {
            graph.source_paths.insert(id, names);
        }
        if !generated.is_empty() {
            graph.generated_sources.insert(id, generated);
        }
    }
    let mut collector = Collector {
        model,
        graph: &graph,
        paths,
        initial: vec![Vec::new(); graph.nodes.len()],
        object_utilities: IndexMap::new(),
        emitted: Emitted::new(graph.nodes.len()),
    };
    for (node, &id) in graph.nodes.iter().enumerate() {
        let objects = source_objects.get(&id);
        collector.collect_target(node, id, (&link_items, objects), usage)?;
    }
    let initial = collector.initial;
    for (id, owners) in collector.object_utilities {
        let utilities = graph.utilities.entry(id).or_default();
        for owner in owners {
            if !utilities
                .iter()
                .any(|item| item.target == owner && !item.cross)
            {
                utilities.push(UtilityItem {
                    target: owner,
                    cross: false,
                    backtrace: Backtrace::default(),
                });
            }
        }
        utilities.sort_by_key(|item| utility_order(model, item));
    }
    // The initial graph is the union of all configurations, so a cycle can
    // exist here even when no single configuration has one.
    let initial_components = Components::compute(&initial);
    check_components(model, &graph.nodes, &initial, &initial_components)?;
    let (components, optimized) =
        if let Some(intermediate) = intermediate_graph(model, &graph, targets, graphs, &initial) {
            let components = Components::compute(&intermediate);
            check_components(model, &graph.nodes, &initial, &components)?;
            (components, Some(intermediate))
        } else {
            (initial_components, None)
        };
    let final_edges = if components.all_singletons {
        if let Some(mut intermediate) = optimized {
            for (node, edges) in intermediate.iter_mut().enumerate() {
                edges.retain(|edge| edge.to != node);
            }
            intermediate
        } else {
            initial
        }
    } else {
        final_graph(&initial, &components).map_err(|component| {
            cycle_error(
                model,
                &graph.nodes,
                &initial,
                &components,
                component,
                "The component contains at least one cycle consisting of strong dependencies (created by add_dependencies) that cannot be broken.",
            )
        })?
    };
    let mut pos = vec![usize::MAX; graph.nodes.len()];
    let mut touched = Vec::new();
    graph.direct = final_edges
        .into_iter()
        .map(|edges| {
            let mut out: Vec<TargetDepend> = Vec::with_capacity(edges.len());
            touched.clear();
            for edge in edges {
                let Some(&target) = graph.nodes.get(edge.to) else {
                    continue;
                };
                let depend = TargetDepend {
                    target,
                    strong: edge.strong,
                    cross: edge.cross,
                    backtrace: edge.backtrace,
                };
                if let Some(slot) = pos.get_mut(edge.to) {
                    if *slot == usize::MAX {
                        *slot = out.len();
                        touched.push(edge.to);
                        out.push(depend);
                    } else if let Some(existing) = out.get_mut(*slot) {
                        *existing = depend;
                    }
                }
            }
            for &idx in &touched {
                if let Some(slot) = pos.get_mut(idx) {
                    *slot = usize::MAX;
                }
            }
            out
        })
        .collect();
    Ok(graph)
}

/// The target items of one configuration's link implementation.
struct ConfigLinks {
    config: ConfigId,
    /// `UseTo::Link` libraries with the backtrace of their entry.
    link: Vec<(TargetId, Backtrace)>,
    /// Object libraries of the `UseTo::Link` objects.
    objects: Vec<TargetId>,
    /// `UseTo::Compile` libraries.
    compile: Vec<(TargetId, Backtrace)>,
}

/// Direct link items of each node for every configuration.
#[derive(Default)]
struct LinkItems {
    implementation: IndexMap<TargetId, Vec<ConfigLinks>>,
}

impl LinkItems {
    fn collect(
        model: &ProjectModel,
        configs: &[ConfigId],
        resolved: &IndexMap<(TargetId, &ConfigId), &ResolvedTarget>,
        nodes: &[TargetId],
        paths: &SourcePaths<'_>,
        usage: &mut UsageResolver<'_>,
    ) -> Result<Self, ResolveError> {
        let mut items = Self::default();
        for &id in nodes {
            let Some(target) = model.target(id) else {
                continue;
            };
            if !model.is_in_build_system(target) {
                continue;
            }
            let mut per_config = Vec::new();
            for config in configs {
                let link_language = resolved
                    .get(&(id, config))
                    .and_then(|target| target.link.as_ref())
                    .map(|link| link.language.clone());
                let mut links = ConfigLinks {
                    config: config.clone(),
                    link: Vec::new(),
                    objects: Vec::new(),
                    compile: Vec::new(),
                };
                for traversal in [UsageTraversal::Link, UsageTraversal::Compile] {
                    let ctx = EvalContext {
                        config: config.clone(),
                        traversal,
                        link_language: link_language.clone(),
                        ..EvalContext::default()
                    };
                    for item in usage.direct_link_items(id, false, &ctx)?.iter() {
                        let owner = object_owner(item, paths);
                        if traversal == UsageTraversal::Link
                            && let Some(owner) = owner
                        {
                            links.objects.push(owner);
                        }
                        if item.kind == ResolvedLinkKind::ObjectFile {
                            continue;
                        }
                        let found = item.targets().map(|dep| (dep, item.text.backtrace.clone()));
                        if traversal == UsageTraversal::Link {
                            links.link.extend(found);
                        } else {
                            links.compile.extend(found);
                        }
                    }
                }
                per_config.push(links);
            }
            items.implementation.insert(id, per_config);
        }
        Ok(items)
    }
}

/// Collect the utility items of one target.
fn utility_items(
    model: &ProjectModel,
    (id, target): (TargetId, &Target),
    commands: &[wefti_model::CommandId],
    graphs: &[BuildGraph],
) -> Vec<UtilityItem> {
    let mut utilities = Utilities::default();
    let mut add = |name: &[u8], dependency: TargetId, cross: bool, backtrace: &Backtrace| {
        utilities.add(name, dependency, cross, backtrace);
    };
    let real_name = |dependency: TargetId| {
        model
            .target(dependency)
            .map(|target| target.name.clone())
            .unwrap_or_default()
    };
    for entry in &target.utility_deps {
        if let Some(dependency) = model.find_target(target.dir, &entry.value) {
            add(&entry.value, dependency, false, &entry.backtrace);
        }
    }
    for &command_id in commands {
        let Some(command) = model.command(command_id) else {
            continue;
        };
        for graph in graphs {
            add_command_utilities(model, graph, command_id, &command.backtrace, &mut add);
        }
    }
    for graph in graphs {
        for step in graph.custom_source_steps.get(&id).into_iter().flatten() {
            let Some(command_id) = graph
                .custom_output_owners
                .get(step)
                .map(|owners| owners.command)
            else {
                continue;
            };
            let Some(command) = model
                .command(command_id)
                .filter(|command| command.dir == target.dir)
            else {
                continue;
            };
            match command.kind {
                CustomCommandKind::Utility(owner)
                | CustomCommandKind::TargetEvent { target: owner, .. }
                    if owner != id =>
                {
                    // A source that another target's command writes (`FollowName`).
                    add(&real_name(owner), owner, false, &Backtrace::default());
                }
                _ => {}
            }
            add_command_utilities(model, graph, command_id, &command.backtrace, &mut add);
        }
    }
    if let Some(reuse) = target
        .props
        .get(b"PRECOMPILE_HEADERS_REUSE_FROM")
        .and_then(|name| model.find_target(target.dir, name))
    {
        add(&real_name(reuse), reuse, false, &Backtrace::default());
    }
    utilities.finish(model)
}

/// The utilities of one target (`cmTarget::Utilities`).
///
/// CMake keeps them in a set that is ordered by the stored name and the cross flag. The
/// stored name of a program in a command is the name of the target, and the stored name
/// of a `DEPENDS` entry is the name as written, for example an alias. The first entry of a
/// name keeps its backtrace. When two names find one target, the first name in
/// the set supplies its backtrace. The resulting generator-target set uses
/// target identity and the cross flag for traversal.
#[derive(Default)]
struct Utilities {
    named: std::collections::BTreeMap<(BString, bool), (TargetId, Backtrace)>,
}

impl Utilities {
    fn add(&mut self, name: &[u8], dependency: TargetId, cross: bool, backtrace: &Backtrace) {
        self.named
            .entry((name.into(), cross))
            .or_insert_with(|| (dependency, backtrace.clone()));
    }

    fn finish(self, model: &ProjectModel) -> Vec<UtilityItem> {
        let mut chosen = std::collections::BTreeMap::<(TargetId, bool), Backtrace>::new();
        for ((_, cross), (dependency, backtrace)) in self.named {
            chosen.entry((dependency, cross)).or_insert(backtrace);
        }
        let mut utilities: Vec<_> = chosen
            .into_iter()
            .map(|((target, cross), backtrace)| UtilityItem {
                target,
                cross,
                backtrace,
            })
            .collect();
        utilities.sort_by_key(|item| utility_order(model, item));
        utilities
    }
}

fn utility_order(
    model: &ProjectModel,
    item: &UtilityItem,
) -> (bool, wefti_model::DirId, TargetId, bool) {
    // CMake allocates imported generator targets before normal targets,
    // in directory order and then in declaration order within a directory.
    let (normal, dir) = model
        .target(item.target)
        .map_or((true, wefti_model::DirId::ROOT), |target| {
            (!target.is_imported(), target.dir)
        });
    (normal, dir, item.target, item.cross)
}

/// Add the utilities of one command: programs and generator expression targets
/// first, then relative (`cross = true`) and full-path (`cross = false`)
/// `DEPENDS` targets without a backtrace (`CheckCustomCommand`).
fn add_command_utilities(
    model: &ProjectModel,
    graph: &BuildGraph,
    command: wefti_model::CommandId,
    backtrace: &Backtrace,
    add: &mut impl FnMut(&[u8], TargetId, bool, &Backtrace),
) {
    let Some(utilities) = graph.command_utilities.get(&command) else {
        return;
    };
    let real_name = |dependency: TargetId| {
        model
            .target(dependency)
            .map(|target| target.name.clone())
            .unwrap_or_default()
    };
    for &dependency in &utilities.commands {
        add(&real_name(dependency), dependency, true, backtrace);
    }
    for (dependency, name) in &utilities.depends {
        add(name, *dependency, true, &Backtrace::default());
    }
    for &dependency in &utilities.depends_local {
        add(
            &real_name(dependency),
            dependency,
            false,
            &Backtrace::default(),
        );
    }
}

/// Sources that the trace appends to a target (`cmTargetTraceDependencies`).
/// The trace looks up outputs only in the directory of the target.
fn traced_sources(
    model: &ProjectModel,
    id: TargetId,
    target: &Target,
    graphs: &[BuildGraph],
) -> Vec<BString> {
    let mut sources = IndexSet::new();
    for graph in graphs {
        for step in graph.custom_source_steps.get(&id).into_iter().flatten() {
            let Some(owners) = graph.custom_output_owners.get(step) else {
                continue;
            };
            let Some(command) = model
                .command(owners.command)
                .filter(|command| command.dir == target.dir)
            else {
                continue;
            };
            if let Some(main) = graph.custom_main_sources.get(step) {
                sources.insert(main.clone());
                continue;
            }
            let Some(crate::BuildStep::Custom(custom)) = graph.steps.get(*step) else {
                continue;
            };
            let (Some(output), false) = (custom.outputs.first(), command.outputs.is_empty()) else {
                continue;
            };
            let root = &model.dir(wefti_model::DirId::ROOT).binary_dir;
            let output = crate::sources::absolute_path(root, output);
            sources.insert(crate::generator_rule_file(model, &output));
        }
    }
    sources.into_iter().collect()
}

/// Return the object library of an `Objects` item or of an object file path.
fn object_owner(item: &ResolvedLinkItem, paths: &SourcePaths<'_>) -> Option<TargetId> {
    match item.kind {
        ResolvedLinkKind::Objects(owner) => Some(owner),
        ResolvedLinkKind::ObjectFile => paths.object_owner(&item.text.value),
        _ => None,
    }
}

struct Collector<'a> {
    model: &'a ProjectModel,
    graph: &'a TargetDependGraph,
    paths: &'a SourcePaths<'a>,
    initial: Graph,
    /// Object libraries that `AddObjectDepends` adds as utilities of the depender.
    object_utilities: IndexMap<TargetId, Vec<TargetId>>,
    emitted: Emitted,
}

/// Epoch-stamped dense visited set for build-system nodes with a sparse fallback
/// for targets outside the build system (such as imported targets).
struct Emitted {
    normal_marks: Vec<u32>,
    cross_marks: Vec<u32>,
    epoch: u32,
    extra: IndexSet<(TargetId, bool)>,
}

impl Emitted {
    fn new(nodes: usize) -> Self {
        Self {
            normal_marks: vec![0; nodes],
            cross_marks: vec![0; nodes],
            epoch: 0,
            extra: IndexSet::new(),
        }
    }

    fn reset(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.normal_marks.fill(0);
            self.cross_marks.fill(0);
            self.epoch = 1;
        }
        self.extra.clear();
    }

    fn insert(&mut self, graph: &TargetDependGraph, id: TargetId, cross: bool) -> bool {
        if let Some(&node) = graph.index.get(&id) {
            let marks = if cross {
                &mut self.cross_marks
            } else {
                &mut self.normal_marks
            };
            if let Some(slot) = marks.get_mut(node) {
                if *slot == self.epoch {
                    return false;
                }
                *slot = self.epoch;
                return true;
            }
        }
        self.extra.insert((id, cross))
    }
}

impl Collector<'_> {
    fn in_build_system(&self, id: TargetId) -> bool {
        self.model
            .target(id)
            .is_some_and(|target| self.model.is_in_build_system(target))
    }

    fn executable_without_exports(&self, id: TargetId) -> bool {
        self.model.target(id).is_some_and(|target| {
            target.kind == TargetKind::Executable
                && !target
                    .props
                    .get(b"ENABLE_EXPORTS")
                    .is_some_and(|value| truth::is_on(value))
        })
    }

    fn links_objects(&self, id: TargetId) -> bool {
        self.model.target(id).is_some_and(|target| {
            matches!(
                target.kind,
                TargetKind::Executable
                    | TargetKind::StaticLibrary
                    | TargetKind::SharedLibrary
                    | TargetKind::ModuleLibrary
                    | TargetKind::ObjectLibrary
            )
        })
    }

    fn collect_target(
        &mut self,
        node: usize,
        id: TargetId,
        (link_items, source_objects): (&LinkItems, Option<&IndexSet<TargetId>>),
        usage: &mut UsageResolver<'_>,
    ) -> Result<(), ResolveError> {
        if !self.in_build_system(id) {
            return Ok(());
        }
        self.emitted.reset();
        self.emitted.insert(self.graph, id, false);
        self.emitted.insert(self.graph, id, true);
        for links in link_items.implementation.get(&id).into_iter().flatten() {
            for (dependency, backtrace) in &links.link {
                let dependency = (*dependency, backtrace);
                self.add_link_depend(node, id, dependency, &links.config, usage)?;
            }
            for &owner in &links.objects {
                self.add_object_depends(id, owner);
            }
            for (dependency, backtrace) in &links.compile {
                let dependency = (*dependency, backtrace);
                self.add_link_depend(node, id, dependency, &links.config, usage)?;
            }
            for &owner in source_objects.into_iter().flatten() {
                self.add_object_depends(id, owner);
            }
        }
        self.emitted.reset();
        self.emitted.insert(self.graph, id, false);
        self.emitted.insert(self.graph, id, true);
        let objects = self.object_utilities.get(&id).cloned().unwrap_or_default();
        let extra = objects.into_iter().map(|target| UtilityItem {
            target,
            cross: false,
            backtrace: Backtrace::default(),
        });
        let mut items: Vec<_> = self
            .graph
            .utility_items(id)
            .iter()
            .cloned()
            .chain(extra)
            .collect();
        items.sort_by_key(|item| utility_order(self.model, item));
        for item in items {
            if self.emitted.insert(self.graph, item.target, item.cross) {
                self.add_target_depend(node, item.target, &item.backtrace, false, item.cross);
            }
        }
        Ok(())
    }

    fn add_link_depend(
        &mut self,
        node: usize,
        depender: TargetId,
        (dependency, backtrace): (TargetId, &Backtrace),
        config: &ConfigId,
        usage: &mut UsageResolver<'_>,
    ) -> Result<(), ResolveError> {
        if self.emitted.insert(self.graph, dependency, false) {
            self.add_target_depend(node, dependency, backtrace, true, false);
            self.add_interface_depends(node, depender, dependency, backtrace, config, usage)?;
        }
        Ok(())
    }

    /// `AddObjectDepends`: an object library that is not already a link item
    /// becomes a utility of the depender.
    fn add_object_depends(&mut self, depender: TargetId, owner: TargetId) {
        if self.links_objects(depender) && self.emitted.insert(self.graph, owner, false) {
            self.object_utilities
                .entry(depender)
                .or_default()
                .push(owner);
        }
    }

    fn add_interface_depends(
        &mut self,
        node: usize,
        depender: TargetId,
        dependee: TargetId,
        backtrace: &Backtrace,
        config: &ConfigId,
        usage: &mut UsageResolver<'_>,
    ) -> Result<(), ResolveError> {
        let ctx = EvalContext {
            config: config.clone(),
            traversal: UsageTraversal::Link,
            head: Some(handle(depender)),
            ..EvalContext::default()
        };
        if self.executable_without_exports(dependee) {
            return Ok(());
        }
        // Each frame is one link interface and the position of its next item.
        let mut stack = vec![(usage.direct_link_items(dependee, true, &ctx)?, 0usize)];
        let mut interface_objects = Vec::new();
        while let Some((items, position)) = stack.last_mut() {
            let Some(item) = items.get(*position).cloned() else {
                stack.pop();
                continue;
            };
            *position += 1;
            // `$<TARGET_OBJECTS>` in a link interface is an object item
            // (`cmLinkInterface::Objects`); a linked object library is a library.
            // Defer `AddObjectDepends` until after the library items so an object
            // library already visited as a link dependency does not become a utility.
            if item.kind == ResolvedLinkKind::ObjectFile {
                if let Some(owner) = object_owner(&item, self.paths) {
                    interface_objects.push(owner);
                }
                continue;
            }
            for dependency in item.targets() {
                if !self.emitted.insert(self.graph, dependency, false) {
                    continue;
                }
                self.add_target_depend(node, dependency, backtrace, true, false);
                if !self.executable_without_exports(dependency)
                    && self.model.target(dependency).is_some()
                {
                    stack.push((usage.direct_link_items(dependency, true, &ctx)?, 0));
                }
            }
        }
        for owner in interface_objects {
            self.add_object_depends(depender, owner);
        }
        Ok(())
    }

    fn add_target_depend(
        &mut self,
        node: usize,
        dependee: TargetId,
        backtrace: &Backtrace,
        linking: bool,
        cross: bool,
    ) {
        if linking && self.executable_without_exports(dependee) {
            return;
        }
        if !self.in_build_system(dependee) {
            // Follow the utilities of a target that is not in the build system.
            let mut pending: Vec<_> = self.graph.utility_items(dependee).iter().rev().collect();
            while let Some(item) = pending.pop() {
                if !self.emitted.insert(self.graph, item.target, item.cross) {
                    continue;
                }
                if self.in_build_system(item.target) {
                    self.push_edge(node, item.target, &item.backtrace, false, item.cross);
                } else {
                    pending.extend(self.graph.utility_items(item.target).iter().rev());
                }
            }
            return;
        }
        self.push_edge(node, dependee, backtrace, linking, cross);
    }

    fn push_edge(
        &mut self,
        node: usize,
        dependee: TargetId,
        backtrace: &Backtrace,
        linking: bool,
        cross: bool,
    ) {
        if let (Some(&to), Some(edges)) =
            (self.graph.index.get(&dependee), self.initial.get_mut(node))
        {
            edges.push(Edge {
                to,
                strong: !linking,
                cross,
                backtrace: backtrace.clone(),
            });
        }
    }
}

/// Apply `OPTIMIZE_DEPENDENCIES` to static and object libraries
/// (`ComputeIntermediateGraph`).
fn intermediate_graph(
    model: &ProjectModel,
    graph: &TargetDependGraph,
    targets: &[ResolvedTarget],
    graphs: &[BuildGraph],
    initial: &Graph,
) -> Option<Graph> {
    let optimized: Vec<bool> = graph
        .nodes
        .iter()
        .map(|&id| {
            model.target(id).is_some_and(|target| {
                matches!(
                    target.kind,
                    TargetKind::StaticLibrary | TargetKind::ObjectLibrary
                ) && target
                    .props
                    .get(b"OPTIMIZE_DEPENDENCIES")
                    .is_some_and(|value| truth::is_on(value))
            })
        })
        .collect();
    if !optimized.contains(&true) {
        return None;
    }
    let languages: Vec<IndexSet<BString>> = graph
        .nodes
        .iter()
        .map(|&id| {
            targets
                .iter()
                .filter(|target| target.id == id)
                .flat_map(|target| {
                    target
                        .compile_groups
                        .iter()
                        .map(|group| group.language.clone())
                })
                .collect()
        })
        .collect();
    let side_effects = SideEffects::collect(model, graph, graphs, initial, &languages);
    Some(
        initial
            .iter()
            .enumerate()
            .map(|(node, edges)| {
                if !optimized.get(node).copied().unwrap_or(false) {
                    return edges.clone();
                }
                let mut output = Vec::new();
                let mut emitted = IndexSet::new();
                for edge in edges {
                    if edge.strong {
                        output.push(edge.clone());
                        continue;
                    }
                    let Some(effects) = side_effects.get(edge.to) else {
                        continue;
                    };
                    let language_effects = languages
                        .get(node)
                        .into_iter()
                        .flatten()
                        .flat_map(|language| effects.languages.get(language).into_iter().flatten());
                    for &dependency in effects.custom.iter().chain(language_effects) {
                        if emitted.insert(dependency) {
                            output.push(Edge {
                                to: dependency,
                                strong: false,
                                cross: edge.cross,
                                backtrace: edge.backtrace.clone(),
                            });
                        }
                    }
                }
                output
            })
            .collect(),
    )
}

#[derive(Clone, Default)]
struct SideEffects {
    custom: IndexSet<usize>,
    languages: IndexMap<BString, IndexSet<usize>>,
}

impl SideEffects {
    fn collect(
        model: &ProjectModel,
        graph: &TargetDependGraph,
        graphs: &[BuildGraph],
        initial: &Graph,
        languages: &[IndexSet<BString>],
    ) -> Vec<Self> {
        let own: Vec<Self> = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(node, &id)| {
                let mut effects = Self::default();
                let commands = model.commands().any(|(_, command)| match command.kind {
                    CustomCommandKind::TargetEvent { target, .. }
                    | CustomCommandKind::Utility(target) => target == id,
                    CustomCommandKind::Output => false,
                }) || graphs.iter().any(|graph| {
                    graph
                        .custom_source_steps
                        .get(&id)
                        .is_some_and(|steps| !steps.is_empty())
                });
                if commands {
                    effects.custom.insert(node);
                }
                for language in languages.get(node).into_iter().flatten() {
                    if !matches!(
                        language.as_slice(),
                        b"ASM"
                            | b"ASM-ATT"
                            | b"ASM_MASM"
                            | b"ASM_NASM"
                            | b"ASM_MARMASM"
                            | b"C"
                            | b"CSharp"
                            | b"CUDA"
                            | b"CXX"
                            | b"HIP"
                            | b"ISPC"
                            | b"OBJC"
                            | b"OBJCXX"
                            | b"RC"
                            | b"Swift"
                    ) {
                        effects
                            .languages
                            .entry(language.clone())
                            .or_default()
                            .insert(node);
                    }
                }
                effects
            })
            .collect();
        // Propagate along the initial graph in post order (`CollectSideEffectsForTarget`).
        let mut result: Vec<Option<Self>> = vec![None; own.len()];
        for start in 0..own.len() {
            let mut stack = vec![(start, 0usize)];
            let mut on_stack = IndexSet::from([start]);
            while let Some(&mut (node, ref mut next)) = stack.last_mut() {
                if result.get(node).is_some_and(Option::is_some) {
                    stack.pop();
                    continue;
                }
                let edges = initial.get(node).map_or(&[][..], Vec::as_slice);
                if let Some(edge) = edges.get(*next) {
                    *next += 1;
                    if result.get(edge.to).is_some_and(Option::is_none) && on_stack.insert(edge.to)
                    {
                        stack.push((edge.to, 0));
                    }
                    continue;
                }
                let mut effects = own.get(node).cloned().unwrap_or_default();
                for edge in edges {
                    if let Some(Some(dependency)) = result.get(edge.to) {
                        effects.custom.extend(dependency.custom.iter().copied());
                        for (language, targets) in &dependency.languages {
                            effects
                                .languages
                                .entry(language.clone())
                                .or_default()
                                .extend(targets.iter().copied());
                        }
                    }
                }
                if let Some(slot) = result.get_mut(node) {
                    *slot = Some(effects);
                }
                stack.pop();
            }
        }
        result.into_iter().map(Option::unwrap_or_default).collect()
    }
}

/// Strongly connected components (`cmComputeComponentGraph`, Tarjan).
struct Components {
    /// Members of each component, sorted by node index.
    members: Vec<Vec<usize>>,
    /// Component of each node.
    map: Vec<usize>,
    /// Inter-component edges with multiplicity (empty when `all_singletons` is true).
    edges: Vec<Vec<Edge>>,
    /// True when every strongly connected component has exactly one node (DAG).
    all_singletons: bool,
}

impl Components {
    fn compute(graph: &Graph) -> Self {
        const UNSET: usize = usize::MAX;
        let n = graph.len();
        let mut root = vec![0usize; n];
        let mut visit_index = vec![0usize; n];
        let mut component = vec![UNSET; n];
        let mut visited = vec![0usize; n];
        let mut members: Vec<Vec<usize>> = Vec::new();
        let mut walk = 0usize;
        for start in 0..n {
            if visited.get(start).copied().unwrap_or(1) != 0 {
                continue;
            }
            walk += 1;
            let mut counter = 0usize;
            let mut stack = Vec::new();
            let mut frames = vec![(start, 0usize)];
            enter(
                start,
                walk,
                &mut counter,
                &mut visited,
                &mut root,
                &mut visit_index,
                &mut component,
                &mut stack,
            );
            while let Some(&mut (node, ref mut next)) = frames.last_mut() {
                let edges = graph.get(node).map_or(&[][..], Vec::as_slice);
                if let Some(edge) = edges.get(*next) {
                    let j = edge.to;
                    let state = visited.get(j).copied().unwrap_or(walk);
                    if state > 0 && state < walk {
                        *next += 1;
                        continue;
                    }
                    if state == 0 {
                        enter(
                            j,
                            walk,
                            &mut counter,
                            &mut visited,
                            &mut root,
                            &mut visit_index,
                            &mut component,
                            &mut stack,
                        );
                        frames.push((j, 0));
                        continue;
                    }
                    *next += 1;
                    improve_root(node, j, &mut root, &visit_index, &component);
                    continue;
                }
                frames.pop();
                if root.get(node) == Some(&node) {
                    let index = members.len();
                    let mut list = Vec::new();
                    while let Some(member) = stack.pop() {
                        if let Some(slot) = component.get_mut(member) {
                            *slot = index;
                        }
                        if let Some(slot) = root.get_mut(member) {
                            *slot = node;
                        }
                        list.push(member);
                        if member == node {
                            break;
                        }
                    }
                    list.sort_unstable();
                    members.push(list);
                }
                if let Some(&mut (parent, ref mut next)) = frames.last_mut() {
                    *next += 1;
                    improve_root(parent, node, &mut root, &visit_index, &component);
                }
            }
        }
        let all_singletons = members.len() == n && members.iter().all(|list| list.len() == 1);
        let mut edges = vec![Vec::new(); members.len()];
        if !all_singletons {
            for (i, list) in graph.iter().enumerate() {
                let from = component.get(i).copied().unwrap_or(UNSET);
                for edge in list {
                    let to = component.get(edge.to).copied().unwrap_or(UNSET);
                    if from != to
                        && let Some(out) = edges.get_mut(from)
                    {
                        out.push(Edge { to, ..edge.clone() });
                    }
                }
            }
        }
        Self {
            members,
            map: component,
            edges,
            all_singletons,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Tarjan state is split into parallel vectors."
)]
fn enter(
    node: usize,
    walk: usize,
    counter: &mut usize,
    visited: &mut [usize],
    root: &mut [usize],
    visit_index: &mut [usize],
    component: &mut [usize],
    stack: &mut Vec<usize>,
) {
    *counter += 1;
    if let Some(slot) = visited.get_mut(node) {
        *slot = walk;
    }
    if let Some(slot) = root.get_mut(node) {
        *slot = node;
    }
    if let Some(slot) = component.get_mut(node) {
        *slot = usize::MAX;
    }
    if let Some(slot) = visit_index.get_mut(node) {
        *slot = *counter;
    }
    stack.push(node);
}

fn improve_root(
    node: usize,
    dependee: usize,
    root: &mut [usize],
    visit_index: &[usize],
    component: &[usize],
) {
    if component.get(dependee) != Some(&usize::MAX) {
        return;
    }
    let (Some(&dependee_root), Some(&node_root)) = (root.get(dependee), root.get(node)) else {
        return;
    };
    if visit_index.get(dependee_root) < visit_index.get(node_root)
        && let Some(slot) = root.get_mut(node)
    {
        *slot = dependee_root;
    }
}

/// Reject a non-trivial component that is not only static libraries, or any
/// non-trivial component when `GLOBAL_DEPENDS_NO_CYCLES` is on
/// (`CheckComponents`).
fn check_components(
    model: &ProjectModel,
    nodes: &[TargetId],
    initial: &Graph,
    components: &Components,
) -> Result<(), ResolveError> {
    let no_cycles = model
        .global
        .props
        .get(b"GLOBAL_DEPENDS_NO_CYCLES")
        .is_some_and(|value| truth::is_on(value));
    for (index, members) in components.members.iter().enumerate() {
        if members.len() < 2 {
            continue;
        }
        let reason = if no_cycles {
            "The GLOBAL_DEPENDS_NO_CYCLES global property is enabled, so cyclic dependencies are not allowed even among static libraries."
        } else if members.iter().any(|&member| {
            nodes
                .get(member)
                .and_then(|&id| model.target(id))
                .is_none_or(|target| target.kind != TargetKind::StaticLibrary)
        }) {
            "At least one of these targets is not a STATIC_LIBRARY.  Cyclic dependencies are allowed only among static libraries."
        } else {
            continue;
        };
        return Err(cycle_error(
            model, nodes, initial, components, index, reason,
        ));
    }
    Ok(())
}

/// The message of `ComplainAboutBadComponent`. It lists the initial edges of
/// each member that stay inside the component.
fn cycle_error(
    model: &ProjectModel,
    nodes: &[TargetId],
    initial: &Graph,
    components: &Components,
    component: usize,
    reason: &str,
) -> ResolveError {
    use std::fmt::Write as _;
    let mut message = String::from(
        "The inter-target dependency graph contains the following strongly connected component (cycle):\n",
    );
    let name = |node: usize| nodes.get(node).and_then(|&id| model.target(id));
    for &member in components.members.get(component).into_iter().flatten() {
        let Some(depender) = name(member) else {
            continue;
        };
        let _ = writeln!(
            message,
            "  \"{}\" of type {}",
            depender.name,
            depender.kind.as_str()
        );
        for edge in initial.get(member).into_iter().flatten() {
            if components.map.get(edge.to) == Some(&component)
                && let Some(dependee) = name(edge.to)
            {
                let strength = if edge.strong { "strong" } else { "weak" };
                let _ = writeln!(message, "    depends on \"{}\" ({strength})", dependee.name);
            }
        }
    }
    message.push_str(reason);
    ResolveError::Message(BString::from(message))
}

/// Linearize each component and connect components (`ComputeFinalDepends`).
/// The error is the index of a component whose strong edges form a cycle.
fn final_graph(initial: &Graph, components: &Components) -> Result<Graph, usize> {
    let mut graph: Graph = vec![Vec::new(); initial.len()];
    let mut heads = vec![usize::MAX; components.members.len()];
    let mut tails = vec![usize::MAX; components.members.len()];
    for (index, members) in components.members.iter().enumerate() {
        let mut head = usize::MAX;
        let mut emitted = IndexSet::new();
        for &member in members.iter().rev() {
            let linked = intra_component(
                (initial, components, index),
                member,
                &mut head,
                &mut emitted,
                &mut graph,
                tails.get_mut(index),
            );
            if !linked {
                return Err(index);
            }
        }
        if let Some(slot) = heads.get_mut(index) {
            *slot = head;
        }
    }
    for (component, edges) in components.edges.iter().enumerate() {
        let Some(&tail) = tails.get(component) else {
            continue;
        };
        for edge in edges {
            if let (Some(&head), Some(out)) = (heads.get(edge.to), graph.get_mut(tail)) {
                out.push(Edge {
                    to: head,
                    ..edge.clone()
                });
            }
        }
    }
    Ok(graph)
}

/// Walk the strong edges inside one component from `root` in post order and
/// prepend each new node to the linked list that starts at `head`
/// (`IntraComponent`). The walk uses an explicit stack. Return `false` when the
/// walk reaches a node a second time, as CMake does.
fn intra_component(
    (initial, components, component): (&Graph, &Components, usize),
    root: usize,
    head: &mut usize,
    emitted: &mut IndexSet<usize>,
    graph: &mut Graph,
    mut tail: Option<&mut usize>,
) -> bool {
    let mut visited = IndexSet::new();
    let mut enter = |node: usize, emitted: &mut IndexSet<usize>| -> Option<bool> {
        if !visited.insert(node) {
            return None;
        }
        Some(emitted.insert(node))
    };
    // Each frame is a node and the position of its next initial edge.
    let mut frames = Vec::new();
    match enter(root, emitted) {
        None => return false,
        Some(true) => frames.push((root, 0usize)),
        Some(false) => {}
    }
    while let Some(&mut (node, ref mut next)) = frames.last_mut() {
        let edges = initial.get(node).map_or(&[][..], Vec::as_slice);
        if let Some(edge) = edges.get(*next) {
            *next += 1;
            if !edge.strong || components.map.get(edge.to) != Some(&component) {
                continue;
            }
            if let Some(out) = graph.get_mut(node) {
                out.push(edge.clone());
            }
            match enter(edge.to, emitted) {
                None => return false,
                Some(true) => frames.push((edge.to, 0)),
                Some(false) => {}
            }
            continue;
        }
        frames.pop();
        if *head == usize::MAX {
            if let Some(tail) = tail.as_deref_mut() {
                *tail = node;
            }
        } else if let Some(out) = graph.get_mut(node) {
            out.push(Edge {
                to: *head,
                strong: false,
                cross: false,
                backtrace: Backtrace::default(),
            });
        }
        *head = node;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(to: usize, strong: bool) -> Edge {
        Edge {
            to,
            strong,
            cross: false,
            backtrace: Backtrace::default(),
        }
    }

    #[test]
    fn linearization_of_a_very_deep_strong_chain_uses_no_recursion() {
        const COUNT: usize = 200_000;
        // Node `i` depends strongly on `i - 1`; node 0 closes the cycle weakly.
        let mut initial: Graph = (0..COUNT)
            .map(|node| {
                node.checked_sub(1)
                    .map(|dep| edge(dep, true))
                    .into_iter()
                    .collect()
            })
            .collect();
        if let Some(first) = initial.first_mut() {
            first.push(edge(COUNT - 1, false));
        }
        let components = Components::compute(&initial);
        assert_eq!(components.members.len(), 1);
        let Ok(graph) = final_graph(&initial, &components) else {
            panic!("the chain has no strong cycle");
        };
        assert!(graph.first().is_some_and(Vec::is_empty));
        for (node, edges) in graph.iter().enumerate().skip(1) {
            let targets: Vec<_> = edges.iter().map(|edge| (edge.to, edge.strong)).collect();
            assert_eq!(targets, [(node - 1, true), (node - 1, false)]);
        }
    }

    #[test]
    fn strong_diamond_inside_a_component_fails_as_in_cmake() {
        // `IntraComponent` keeps `visited` for the whole walk from one root.
        // The walk starts at the last member: 3 -> 2 -> 0, then 3 -> 1 -> 0.
        let initial: Graph = vec![
            vec![edge(3, false)],
            vec![edge(0, true)],
            vec![edge(0, true)],
            vec![edge(2, true), edge(1, true)],
        ];
        let components = Components::compute(&initial);
        assert_eq!(final_graph(&initial, &components).err(), Some(0));
    }

    fn make_target(
        model: &mut ProjectModel,
        name: &str,
        kind: TargetKind,
    ) -> Result<TargetId, Box<dyn std::error::Error>> {
        Ok(model.add_target(Target::new(
            name.into(),
            kind,
            wefti_model::TargetOrigin::Normal,
            wefti_model::DirId::ROOT,
            Backtrace::default(),
            wefti_diag::PolicyMap::default(),
        ))?)
    }

    fn link_target(model: &mut ProjectModel, id: TargetId, dep: &str) {
        let Some(dir) = model.target(id).map(|target| target.dir) else {
            return;
        };
        if let Some(target) = model.target_mut(id) {
            target
                .usage
                .link_libraries
                .get_or_insert_default()
                .push(wefti_model::LinkItem {
                    opens_lookup_scope: false,
                    closes_lookup_scope: false,
                    scope: None,
                    text: wefti_model::BT::new(dep.into(), Backtrace::default()),
                    lookup_dir: dir,
                });
        }
    }

    fn add_utility_command(model: &mut ProjectModel, owner: TargetId) {
        assert!(
            model
                .add_command(wefti_model::CustomCommand::new(
                    wefti_model::DirId::ROOT,
                    CustomCommandKind::Utility(owner),
                    Backtrace::default(),
                    wefti_diag::PolicyMap::default(),
                ))
                .is_ok()
        );
    }

    #[test]
    fn optimize_dependencies_preserves_strong_and_side_effect_edges_on_acyclic_graph()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let codegen = make_target(&mut model, "codegen", TargetKind::Utility)?;
        let plain = make_target(&mut model, "plain", TargetKind::StaticLibrary)?;
        let gen_lib = make_target(&mut model, "gen_lib", TargetKind::StaticLibrary)?;
        add_utility_command(&mut model, gen_lib);
        let a = make_target(&mut model, "a", TargetKind::StaticLibrary)?;
        if let Some(target) = model.target_mut(a) {
            target
                .props
                .set("OPTIMIZE_DEPENDENCIES".into(), "ON".into());
            target
                .utility_deps
                .push(wefti_model::BT::new("codegen".into(), Backtrace::default()));
        }
        link_target(&mut model, a, "plain");
        link_target(&mut model, a, "gen_lib");

        let host = wefti_host::PureHost::default();
        let configs = vec![ConfigId::default()];
        let paths = SourcePaths::new(&host);
        let mut usage = UsageResolver::new(&model);
        let depends = compute(&model, &configs, (&[], &[]), &paths, &mut usage)?;
        let a_deps: Vec<(TargetId, bool)> = depends
            .direct_depends(a)
            .iter()
            .map(|dep| (dep.target, dep.strong))
            .collect();
        assert!(
            a_deps.contains(&(codegen, true)),
            "strong add_dependencies edge a -> codegen must be preserved: {a_deps:?}"
        );
        assert!(
            a_deps.contains(&(gen_lib, false)),
            "side-effect link edge a -> gen_lib must be preserved: {a_deps:?}"
        );
        assert!(
            !a_deps.iter().any(|(target, _)| *target == plain),
            "side-effect-free static lib edge a -> plain should be optimized away: {a_deps:?}"
        );
        Ok(())
    }

    #[test]
    fn optimize_dependencies_drops_self_loops_on_singleton_components()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let a = make_target(&mut model, "a", TargetKind::StaticLibrary)?;
        let b = make_target(&mut model, "b", TargetKind::StaticLibrary)?;
        add_utility_command(&mut model, a);
        for id in [a, b] {
            if let Some(target) = model.target_mut(id) {
                target
                    .props
                    .set("OPTIMIZE_DEPENDENCIES".into(), "ON".into());
            }
        }
        link_target(&mut model, a, "b");
        link_target(&mut model, b, "a");

        let host = wefti_host::PureHost::default();
        let configs = vec![ConfigId::default()];
        let paths = SourcePaths::new(&host);
        let mut usage = UsageResolver::new(&model);
        let depends = compute(&model, &configs, (&[], &[]), &paths, &mut usage)?;
        let a_deps: Vec<TargetId> = depends
            .direct_depends(a)
            .iter()
            .map(|dep| dep.target)
            .collect();
        let b_deps: Vec<TargetId> = depends
            .direct_depends(b)
            .iter()
            .map(|dep| dep.target)
            .collect();
        assert!(
            !a_deps.contains(&a),
            "singleton optimized component must not retain self-loop a -> a: {a_deps:?}"
        );
        assert_eq!(b_deps, vec![a]);
        Ok(())
    }

    #[test]
    fn command_utilities_preserve_cross_flag_distinction() -> Result<(), Box<dyn std::error::Error>>
    {
        use wefti_diag::PolicyMap;
        use wefti_model::{CustomCommand, DirId, TargetOrigin};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let tool = model.add_target(Target::new(
            "tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        ))?;
        let bare = model.add_target(Target::new(
            "bare".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        ))?;
        let app = model.add_target(Target::new(
            "app".into(),
            TargetKind::Utility,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        ))?;
        let cmd = model.add_command(CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Utility(app),
            Backtrace::default(),
            PolicyMap::default(),
        ))?;
        let mut graph = BuildGraph::default();
        graph
            .steps
            .push(crate::BuildStep::Custom(crate::CustomStep {
                depends: vec!["bin/tool".into(), "bin/bare".into()],
                ..crate::CustomStep::default()
            }));
        graph.target_ids.push(app);
        graph.targets.push(crate::GraphTarget {
            name: "app".into(),
            steps: vec![0],
            depends: Vec::new(),
            in_all: false,
        });
        graph.command_utilities.insert(
            cmd,
            crate::CommandUtilities {
                commands: IndexSet::from([tool]),
                depends: IndexSet::from([(bare, "bare".into())]),
                depends_local: IndexSet::from([tool]),
            },
        );
        let app_target = model.target(app).ok_or("missing app")?;
        let items = utility_items(&model, (app, app_target), &[cmd], &[graph]);
        let flags: Vec<(TargetId, bool)> =
            items.iter().map(|item| (item.target, item.cross)).collect();
        // `COMMAND tool` -> cross = true; bare `DEPENDS bare` -> cross = true;
        // full-path `DEPENDS /build/bin/tool` -> cross = false.
        assert_eq!(flags, vec![(tool, false), (tool, true), (bare, true)]);
        Ok(())
    }

    #[test]
    fn custom_output_name_and_mismatched_dir_do_not_emit_duplicate_utilities()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::PolicyMap;
        use wefti_host::PureHost;
        use wefti_model::{BT, CustomCommand, DirId, TargetOrigin};

        let mut model = ProjectModel::default();
        model.generator = Some(wefti_model::GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        let src = || vec![BT::new("a.c".into(), Backtrace::default())];
        let mut wrap = Target::new(
            "WrapHierarchy".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        wrap.sources = src();
        wrap.props
            .set("OUTPUT_NAME".into(), "vtkWrapHierarchy-9.5".into());
        let wrap_id = model.add_target(wrap)?;
        let mut tool = Target::new(
            "tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        tool.sources = src();
        let _tool_id = model.add_target(tool)?;
        let mut win_tool = Target::new(
            "win_tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        win_tool.sources = src();
        let win_tool_id = model.add_target(win_tool)?;
        let mut rel_tool = Target::new(
            "rel_tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        rel_tool.sources = src();
        let rel_tool_id = model.add_target(rel_tool)?;
        // Colliding target pair (`capnp` lib + `capnp_tool` executable with `OUTPUT_NAME capnp`).
        let mut capnp = Target::new(
            "capnp".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        capnp.sources = src();
        let _capnp_id = model.add_target(capnp)?;
        let mut capnp_tool = Target::new(
            "capnp_tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        capnp_tool.sources = src();
        capnp_tool.props.set("OUTPUT_NAME".into(), "capnp".into());
        let capnp_tool_id = model.add_target(capnp_tool)?;

        let mut custom_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        custom_cmd
            .outputs
            .push(BT::new("/build/gen.c".into(), Backtrace::default()));
        custom_cmd.command_lines.push(vec!["WrapHierarchy".into()]);
        custom_cmd.depends.extend([
            BT::new("capnp_tool".into(), Backtrace::default()),
            BT::new("/elsewhere/bin/tool".into(), Backtrace::default()),
            BT::new("/build/win_tool.exe".into(), Backtrace::default()),
            BT::new("sub/rel_tool".into(), Backtrace::default()),
        ]);
        model.add_command(custom_cmd)?;

        let mut consumer = Target::new(
            "consumer".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        consumer
            .sources
            .push(BT::new("/build/gen.c".into(), Backtrace::default()));
        let consumer_id = model.add_target(consumer)?;

        let host = PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"int f(void){return 0;}\n")?;
        let resolved = crate::resolve(&model, &host, &[ConfigId::default()])?;
        let flags: Vec<(TargetId, bool)> = resolved
            .target_depends
            .utility_items(consumer_id)
            .iter()
            .map(|item| (item.target, item.cross))
            .collect();
        // `capnp_tool` (OUTPUT_NAME `capnp`) must emit ONLY `(capnp_tool_id, true)`, NOT `capnp`;
        // `/elsewhere/bin/tool` has the wrong output directory;
        // `/build/win_tool.exe` strips `.exe` and matches `win_tool` in `/build` (`cross = false`);
        // relative `sub/rel_tool` keeps `cross = true`.
        assert_eq!(
            flags,
            vec![
                (wrap_id, true),
                (win_tool_id, false),
                (rel_tool_id, true),
                (capnp_tool_id, true),
            ]
        );
        Ok(())
    }

    #[test]
    fn moc_autogen_and_custom_command_preserve_distinct_cross_rows_and_dedup_add_dependencies()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::{Frame, FrameKind, PolicyMap};
        use wefti_host::PureHost;
        use wefti_model::{BT, CustomCommand, DirId, TargetOrigin};

        let trace = |line| {
            Backtrace::default().push(Frame {
                file: b"/src/CMakeLists.txt".as_slice().into(),
                line,
                name: None,
                kind: FrameKind::Command,
            })
        };
        let mut model = ProjectModel::default();
        model.generator = Some(wefti_model::GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        let src = || vec![BT::new("a.c".into(), trace(1))];

        let mut moc = Target::new(
            "moc".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace(2),
            PolicyMap::default(),
        );
        moc.sources = src();
        moc.props
            .set("RUNTIME_OUTPUT_DIRECTORY".into(), "/build/libexec".into());
        let moc_id = model.add_target(moc)?;

        // AUTOGEN-style timestamp command referencing moc by full path (`cross = false`).
        let mut stamp_core = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        stamp_core.outputs.push(BT::new(
            "/build/core_timestamp".into(),
            Backtrace::default(),
        ));
        stamp_core
            .depends
            .push(BT::new("/build/libexec/moc".into(), Backtrace::default()));
        stamp_core.command_lines.push(vec!["true".into()]);
        model.add_command(stamp_core)?;

        // Metatypes-style custom command referencing moc by target name (`cross = true`).
        let mut meta_core = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            trace(20),
            PolicyMap::default(),
        );
        meta_core
            .outputs
            .push(BT::new("/build/core_meta.json".into(), trace(20)));
        meta_core.depends.push(BT::new("moc".into(), trace(20)));
        meta_core.command_lines.push(vec!["moc".into()]);
        model.add_command(meta_core)?;

        let mut qt_core = Target::new(
            "QtCore".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace(21),
            PolicyMap::default(),
        );
        qt_core.sources.extend([
            BT::new("a.c".into(), trace(21)),
            BT::new("/build/core_timestamp".into(), Backtrace::default()),
            BT::new("/build/core_meta.json".into(), trace(21)),
        ]);
        let qt_core_id = model.add_target(qt_core)?;

        // tst_qmake pattern: explicit add_dependencies(tst_qmake moc) + AUTOGEN stamp full-path moc.
        let mut stamp_qmake = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        stamp_qmake.outputs.push(BT::new(
            "/build/qmake_timestamp".into(),
            Backtrace::default(),
        ));
        stamp_qmake
            .depends
            .push(BT::new("/build/libexec/moc".into(), Backtrace::default()));
        stamp_qmake.command_lines.push(vec!["true".into()]);
        model.add_command(stamp_qmake)?;

        let mut tst_qmake = Target::new(
            "tst_qmake".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            trace(30),
            PolicyMap::default(),
        );
        tst_qmake.sources.extend([
            BT::new("a.c".into(), trace(30)),
            BT::new("/build/qmake_timestamp".into(), Backtrace::default()),
        ]);
        tst_qmake
            .utility_deps
            .push(BT::new("moc".into(), trace(31)));
        let tst_qmake_id = model.add_target(tst_qmake)?;

        let host = PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"int main(void){return 0;}\n")?;
        let resolved = crate::resolve(&model, &host, &[ConfigId::default()])?;

        let core_moc: Vec<(bool, Option<u32>)> = resolved
            .target_depends
            .utility_items(qt_core_id)
            .iter()
            .filter(|item| item.target == moc_id)
            .map(|item| (item.cross, item.backtrace.top().map(|f| f.line)))
            .collect();
        assert_eq!(core_moc, vec![(false, None), (true, Some(20))]);

        let qmake_moc: Vec<(bool, Option<u32>)> = resolved
            .target_depends
            .utility_items(tst_qmake_id)
            .iter()
            .filter(|item| item.target == moc_id)
            .map(|item| (item.cross, item.backtrace.top().map(|f| f.line)))
            .collect();
        assert_eq!(qmake_moc, vec![(false, Some(31))]);
        Ok(())
    }

    #[test]
    fn windows_cmp0212_new_full_path_exe_depends_records_local_utility()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::{PolicyId, PolicyMap, PolicyStatus};
        use wefti_host::PureHost;
        use wefti_model::{BT, CustomCommand, DirId, TargetOrigin};

        let mut model = ProjectModel::default();
        model.generator = Some(wefti_model::GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        model
            .global
            .props
            .set("CMAKE_SYSTEM_NAME".into(), "Windows".into());
        model
            .global
            .props
            .set("CMAKE_EXECUTABLE_SUFFIX".into(), ".exe".into());

        let mut tool = Target::new(
            "tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        tool.sources
            .push(BT::new("a.c".into(), Backtrace::default()));
        tool.props
            .set("RUNTIME_OUTPUT_DIRECTORY".into(), "/build/bin".into());
        let tool_id = model.add_target(tool)?;

        let mut cmp0212_new = PolicyMap::default();
        cmp0212_new.set(PolicyId::new(212), PolicyStatus::New)?;
        let mut full_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            cmp0212_new,
        );
        full_cmd
            .outputs
            .push(BT::new("/build/gen_full.c".into(), Backtrace::default()));
        full_cmd
            .depends
            .push(BT::new("/build/bin/tool.exe".into(), Backtrace::default()));
        full_cmd.command_lines.push(vec!["true".into()]);
        model.add_command(full_cmd)?;

        let mut rel_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            cmp0212_new,
        );
        rel_cmd
            .outputs
            .push(BT::new("/build/gen_rel.c".into(), Backtrace::default()));
        rel_cmd
            .depends
            .push(BT::new("tool.exe".into(), Backtrace::default()));
        rel_cmd.command_lines.push(vec!["true".into()]);
        model.add_command(rel_cmd)?;

        let mut c_full = Target::new(
            "c_full".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            cmp0212_new,
        );
        c_full
            .sources
            .push(BT::new("/build/gen_full.c".into(), Backtrace::default()));
        let c_full_id = model.add_target(c_full)?;

        let mut c_rel = Target::new(
            "c_rel".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            cmp0212_new,
        );
        c_rel
            .sources
            .push(BT::new("/build/gen_rel.c".into(), Backtrace::default()));
        let c_rel_id = model.add_target(c_rel)?;

        let host = PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"int main(void){return 0;}\n")?;
        let resolved = crate::resolve(&model, &host, &[ConfigId::default()])?;

        let full_flags: Vec<(TargetId, bool)> = resolved
            .target_depends
            .utility_items(c_full_id)
            .iter()
            .map(|item| (item.target, item.cross))
            .collect();
        assert_eq!(
            full_flags,
            vec![(tool_id, false)],
            "CMP0212=NEW full-path DEPENDS on <dir>/tool.exe must still record (tool, cross = false)"
        );

        let rel_flags: Vec<(TargetId, bool)> = resolved
            .target_depends
            .utility_items(c_rel_id)
            .iter()
            .map(|item| (item.target, item.cross))
            .collect();
        assert!(
            rel_flags.is_empty(),
            "CMP0212=NEW relative DEPENDS on tool.exe must remain a plain file dependency: {rel_flags:?}"
        );
        Ok(())
    }

    fn line_trace(line: u32) -> Backtrace {
        use wefti_diag::{Frame, FrameKind};

        Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line,
            name: None,
            kind: FrameKind::Command,
        })
    }

    fn utility_backtrace_lines(items: &[UtilityItem]) -> Vec<(bool, Option<u32>)> {
        items
            .iter()
            .map(|item| (item.cross, item.backtrace.top().map(|frame| frame.line)))
            .collect()
    }

    #[test]
    fn utility_name_order_decides_which_backtrace_a_target_keeps()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        let target = make_target(&mut model, "tool", TargetKind::Executable)?;
        // A program is stored by its target name and `DEPENDS` by the name as written.
        // `"ns::tool"` sorts before `"tool"`, so the `DEPENDS` entry has no backtrace.
        let mut utilities = Utilities::default();
        utilities.add(b"tool", target, true, &line_trace(11));
        utilities.add(b"ns::tool", target, true, &Backtrace::default());
        assert_eq!(
            utility_backtrace_lines(&utilities.finish(&model)),
            [(true, None)]
        );

        // An uppercase alias prefix sorts before the lowercase name too.
        let mut utilities = Utilities::default();
        utilities.add(b"btool", target, true, &line_trace(12));
        utilities.add(b"A::btool", target, true, &Backtrace::default());
        assert_eq!(
            utility_backtrace_lines(&utilities.finish(&model)),
            [(true, None)]
        );

        // `"atool"` sorts before `"z::atool"`, so the program entry keeps its backtrace.
        let mut utilities = Utilities::default();
        utilities.add(b"z::atool", target, true, &Backtrace::default());
        utilities.add(b"atool", target, true, &line_trace(8));
        assert_eq!(
            utility_backtrace_lines(&utilities.finish(&model)),
            [(true, Some(8))]
        );
        Ok(())
    }

    #[test]
    fn utility_with_one_name_keeps_the_first_backtrace_and_each_cross_flag()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        let target = make_target(&mut model, "tool", TargetKind::Executable)?;
        let mut utilities = Utilities::default();
        utilities.add(b"tool", target, true, &line_trace(2));
        utilities.add(b"tool", target, true, &line_trace(3));
        utilities.add(b"tool", target, false, &Backtrace::default());
        assert_eq!(
            utility_backtrace_lines(&utilities.finish(&model)),
            [(false, None), (true, Some(2))]
        );
        Ok(())
    }

    #[test]
    fn imported_executables_share_first_visit_to_provider() -> Result<(), Box<dyn std::error::Error>>
    {
        use wefti_model::{BT, DirId, ImportedVisibility, TargetOrigin};

        for (declarations, expected_line) in [
            ([("one", 11), ("two", 12)], 11),
            ([("two", 12), ("one", 11)], 12),
        ] {
            let mut model = ProjectModel::default();
            model.set_root_dirs("/src".into(), "/build".into());
            let provider = make_target(&mut model, "provider", TargetKind::Utility)?;
            for (name, line) in declarations {
                let mut tool = Target::new(
                    name.into(),
                    TargetKind::Executable,
                    TargetOrigin::Imported(ImportedVisibility::Global),
                    DirId::ROOT,
                    Backtrace::default(),
                    Default::default(),
                );
                tool.utility_deps
                    .push(BT::new("provider".into(), line_trace(line)));
                model.add_target(tool)?;
            }
            let host = wefti_host::PureHost::default();
            let paths = SourcePaths::new(&host);
            for (names, direct) in [
                (["two", "one"], false),
                (["one", "two"], false),
                (["two", "one"], true),
            ] {
                let mut model = model.clone();
                let consumer = make_target(&mut model, "consumer", TargetKind::StaticLibrary)?;
                let raw = model.target_mut(consumer).ok_or("Missing consumer.")?;
                raw.utility_deps
                    .extend(names.map(|name| BT::new(name.into(), line_trace(20))));
                if direct {
                    raw.utility_deps
                        .push(BT::new("provider".into(), line_trace(23)));
                }
                let mut usage = UsageResolver::new(&model);
                let graph = compute(
                    &model,
                    &[ConfigId::default()],
                    (&[], &[]),
                    &paths,
                    &mut usage,
                )?;
                let [dependency] = graph.direct_depends(consumer) else {
                    return Err("Expected one provider dependency.".into());
                };
                assert_eq!(dependency.target, provider);
                assert_eq!(
                    dependency.backtrace.top().map(|frame| frame.line),
                    Some(expected_line)
                );
                if direct {
                    let direct_utility = graph
                        .order_dependencies(&model, consumer)
                        .find(|item| item.target == provider)
                        .ok_or("Missing direct utility.")?;
                    assert_eq!(
                        direct_utility.backtrace.top().map(|frame| frame.line),
                        Some(23)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn target_objects_in_command_leave_explicit_dependencies_without_command_backtrace()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;
        use wefti_model::{BT, CustomCommand, DirId, GeneratorKind};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        model.generator = Some(GeneratorKind::Ninja);
        let object = make_target(&mut model, "o", TargetKind::ObjectLibrary)?;
        model
            .target_mut(object)
            .ok_or("Missing object library.")?
            .sources
            .push(BT::new("a.c".into(), line_trace(1)));
        let mut consumers = Vec::new();
        for (name, output, explicit) in [
            ("with", "with.out", true),
            ("without", "without.out", false),
        ] {
            let mut copy = CustomCommand::new(
                DirId::ROOT,
                CustomCommandKind::Output,
                line_trace(2),
                Default::default(),
            );
            copy.outputs
                .push(BT::new(format!("/build/{output}").into(), line_trace(2)));
            copy.command_lines
                .push(vec!["echo".into(), "$<TARGET_OBJECTS:o>".into()]);
            if explicit {
                copy.depends.push(BT::new("o".into(), line_trace(2)));
            }
            model.add_command(copy)?;
            let consumer = make_target(&mut model, name, TargetKind::Utility)?;
            let mut utility = CustomCommand::new(
                DirId::ROOT,
                CustomCommandKind::Utility(consumer),
                line_trace(3),
                Default::default(),
            );
            utility.depends.push(BT::new(output.into(), line_trace(3)));
            model.add_command(utility)?;
            consumers.push((consumer, output, explicit));
        }
        let host = wefti_host::PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"")?;
        let result = crate::resolve(&model, &host, &[])?;
        for (consumer, output, explicit) in consumers {
            let graph = result.graphs.first().ok_or("Missing build graph.")?;
            let command = graph
                .steps
                .iter()
                .find_map(|step| match step {
                    crate::BuildStep::Custom(step)
                        if step.outputs.iter().any(|path| path == output) =>
                    {
                        Some(step)
                    }
                    _ => None,
                })
                .ok_or("Missing custom command.")?;
            assert_eq!(
                command
                    .target_dependencies
                    .iter()
                    .any(|(id, _)| *id == object),
                explicit
            );
            for items in [
                result
                    .target_depends
                    .direct_depends(consumer)
                    .iter()
                    .map(|edge| (edge.target, &edge.backtrace))
                    .collect::<Vec<_>>(),
                result
                    .target_depends
                    .order_dependencies(&model, consumer)
                    .map(|edge| (edge.target, &edge.backtrace))
                    .collect(),
            ] {
                assert_eq!(items.len(), usize::from(explicit));
                for (id, backtrace) in items {
                    assert_eq!(id, object);
                    assert!(backtrace.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn utility_and_event_byproducts_add_a_utility_only_in_the_same_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::PolicyMap;
        use wefti_host::PureHost;
        use wefti_model::{BT, CustomCommand, DirId, TargetEvent, TargetOrigin};

        let mut model = ProjectModel::default();
        model.generator = Some(wefti_model::GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        let sub = model.add_directory(
            DirId::ROOT,
            "/src/sub".into(),
            "/build/sub".into(),
            Backtrace::default(),
        )?;
        let new_target = |name: &str, kind, dir, sources: &[&str]| {
            let mut target = Target::new(
                name.into(),
                kind,
                TargetOrigin::Normal,
                dir,
                line_trace(1),
                PolicyMap::default(),
            );
            target.sources = sources
                .iter()
                .map(|source| BT::new((*source).into(), Backtrace::default()))
                .collect();
            target
        };
        let utility = model.add_target(new_target("ut", TargetKind::Utility, DirId::ROOT, &[]))?;
        let events = model.add_target(new_target(
            "ev",
            TargetKind::StaticLibrary,
            DirId::ROOT,
            &["a.c"],
        ))?;
        let owner_of_output =
            model.add_target(new_target("owner", TargetKind::Utility, DirId::ROOT, &[]))?;
        let command = |kind, byproduct: &str| {
            let mut command = CustomCommand::new(
                DirId::ROOT,
                kind,
                Backtrace::default(),
                PolicyMap::default(),
            );
            command.command_lines.push(vec!["true".into()]);
            command
                .byproducts
                .push(BT::new(byproduct.into(), Backtrace::default()));
            command
        };
        model.add_command(command(CustomCommandKind::Utility(utility), "/build/u.c"))?;
        model.add_command(command(
            CustomCommandKind::TargetEvent {
                target: events,
                event: TargetEvent::PostBuild,
            },
            "/build/pb.c",
        ))?;
        let mut stamp = command(CustomCommandKind::Output, "/build/bp.c");
        stamp
            .outputs
            .push(BT::new("/build/stamp".into(), Backtrace::default()));
        model.add_command(stamp)?;
        let _ = owner_of_output;
        for path in ["/build/u.c", "/build/pb.c", "/build/bp.c"] {
            model.mark_generated(DirId::ROOT, path.into());
            model.mark_generated(sub, path.into());
        }

        let same_directory = model.add_target(new_target(
            "same",
            TargetKind::StaticLibrary,
            DirId::ROOT,
            &["/build/u.c", "/build/pb.c", "/build/bp.c"],
        ))?;
        let other_directory = model.add_target(new_target(
            "other",
            TargetKind::StaticLibrary,
            sub,
            &["/build/u.c"],
        ))?;

        let host = PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"int a;\n")?;
        let resolved = crate::resolve(&model, &host, &[ConfigId::default()])?;
        let items = |id| {
            resolved
                .target_depends
                .utility_items(id)
                .iter()
                .map(|item| (item.target, item.cross, item.backtrace.top().is_some()))
                .collect::<Vec<_>>()
        };
        // The utility byproduct and the event byproduct add their owners without a backtrace.
        // The byproduct of an `OUTPUT` command adds nothing.
        assert_eq!(
            items(same_directory),
            [(utility, false, false), (events, false, false)]
        );
        assert_eq!(items(other_directory), []);
        Ok(())
    }
}

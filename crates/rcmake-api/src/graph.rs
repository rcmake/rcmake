//! Target dependency graphs for `rcmake graph`.
//!
//! [`ConfigureResult::dependency_graph`] reads the direct dependencies of each
//! project target with `rcmake_resolve::graphviz::dependencies`, then selects a
//! subgraph, finds cycles with Tarjan's algorithm, computes depth metrics, and
//! finds `PUBLIC` link edges that propagate more than the consumers need.

use core::fmt::Write as _;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rcmake_base::{BString, list, truth};
use rcmake_genex::ConfigId;
use rcmake_json::{Value, write_compact};
use rcmake_model::{
    DirId, FileSetKind, LinkItem, ProjectModel, Target, TargetId, TargetKind, UsageField,
    UsageScope,
};
use rcmake_resolve::graphviz::{self, Node, Scope};
use rcmake_resolve::usage::UsageResolver;

use crate::{ConfigureResult, SourceLocation};

/// Schema identifier of [`render_graph_json`] output.
pub const GRAPH_SCHEMA: &str = "rcmake-graph-v1";
/// Maximum number of nodes that a graph reads before it stops.
pub const MAX_GRAPH_NODES: usize = 50_000;
/// Maximum number of edges that a graph reads before it stops.
pub const MAX_GRAPH_EDGES: usize = 500_000;
/// Maximum number of bytes read from one header for `--check-headers`.
pub const MAX_HEADER_BYTES: usize = 256 * 1024;
/// Maximum number of public headers read for one target.
pub const MAX_HEADERS_PER_TARGET: usize = 256;
/// Maximum number of steps for the transitive dependency counts.
const MAX_METRIC_STEPS: usize = 50_000_000;
/// Fanout limits for [`BloatTier::HighTransitiveFanout`].
const FANOUT_TRANSITIVE: usize = 5;
const FANOUT_USAGE: usize = 10;
const FANOUT_CONSUMERS: usize = 2;

/// How a dependency edge propagates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeScope {
    /// The target and its consumers use the dependency.
    Public,
    /// Only the target uses the dependency.
    Private,
    /// Only the consumers use the dependency.
    Interface,
    /// A build order dependency from `add_dependencies()`.
    Utility,
}

impl EdgeScope {
    /// Return the keyword of the scope.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "PUBLIC",
            Self::Private => "PRIVATE",
            Self::Interface => "INTERFACE",
            Self::Utility => "UTILITY",
        }
    }
}

/// One node of a dependency graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphNode {
    /// Target name, or the link item spelling of an external library.
    pub name: BString,
    /// Target kind, or `None` for an external link item.
    pub kind: Option<TargetKind>,
    /// Whether the target is `IMPORTED`.
    pub imported: bool,
    /// Number of edges into this node in the selected graph.
    pub in_degree: usize,
    /// Number of edges out of this node in the selected graph.
    pub out_degree: usize,
    /// Number of other nodes that this node reaches in the selected graph.
    pub transitive_dep_count: usize,
    /// Number of edges in the longest path that starts at this node, counting
    /// each cycle as one step.
    pub max_depth: usize,
}

impl GraphNode {
    /// Return whether the node is an external link item.
    #[must_use]
    pub const fn is_external(&self) -> bool {
        self.kind.is_none()
    }
}

/// One edge of a dependency graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphEdge {
    /// Index of the depending node in [`DependencyGraph::nodes`].
    pub from: usize,
    /// Index of the dependency in [`DependencyGraph::nodes`].
    pub to: usize,
    /// How the dependency propagates.
    pub scope: EdgeScope,
}

/// A strongly connected set of nodes with more than one node, or with a self edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphCycle {
    /// Node indices, sorted by name.
    pub nodes: Vec<usize>,
    /// Whether CMake accepts the cycle. Only link cycles of static libraries are
    /// legal. A cycle with an `add_dependencies()` edge is never legal.
    pub legal: bool,
}

/// The rule that found a [`PublicBloatInfo`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BloatTier {
    /// An executable without `ENABLE_EXPORTS` has no consumers of its interface.
    ExecutablePublic,
    /// A library without consumers that no export set contains.
    NoConsumersUnexported,
    /// The edge propagates many targets or usage entries to several consumers.
    HighTransitiveFanout,
    /// No public header of the target includes a header of the dependency.
    HeaderHeuristic,
}

impl BloatTier {
    /// Return the stable identifier of the tier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExecutablePublic => "provable_executable_public",
            Self::NoConsumersUnexported => "no_consumers_unexported",
            Self::HighTransitiveFanout => "high_transitive_fanout",
            Self::HeaderHeuristic => "header_heuristic",
        }
    }

    /// Return a short description of the tier for terminal output.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ExecutablePublic => "executable without ENABLE_EXPORTS",
            Self::NoConsumersUnexported => "no consumers and not exported",
            Self::HighTransitiveFanout => "high transitive fanout",
            Self::HeaderHeuristic => "no public header uses it",
        }
    }
}

/// A `PUBLIC` link edge that could be `PRIVATE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicBloatInfo {
    /// Index of the depending target in [`DependencyGraph::nodes`].
    pub from: usize,
    /// Index of the dependency in [`DependencyGraph::nodes`].
    pub to: usize,
    /// The rule that found the edge.
    pub tier: BloatTier,
    /// Number of targets that the edge propagates, the dependency included.
    pub added_transitive_deps: usize,
    /// Number of interface usage entries of the propagated targets.
    pub added_usage_entries: usize,
    /// Number of targets that depend on the depending target.
    pub affected_consumers: usize,
    /// Position of the `PUBLIC` link item.
    pub location: Option<SourceLocation>,
}

/// Totals of a dependency graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphSummary {
    /// Number of nodes.
    pub node_count: usize,
    /// Number of edges.
    pub edge_count: usize,
    /// Number of cycles.
    pub cycle_count: usize,
    /// Number of cycles that CMake rejects.
    pub illegal_cycle_count: usize,
    /// Node indices of the longest dependency chain.
    pub deepest_path: Vec<usize>,
    /// Configuration whose dependencies the graph shows. Empty is the default.
    pub config: BString,
    /// Whether a limit stopped the graph or its metrics.
    pub truncated: bool,
}

/// A selected target dependency graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DependencyGraph {
    /// Nodes sorted by name.
    pub nodes: Vec<GraphNode>,
    /// Edges sorted by source and destination name.
    pub edges: Vec<GraphEdge>,
    /// Cycles sorted by their first node name.
    pub cycles: Vec<GraphCycle>,
    /// `PUBLIC` edges that could be `PRIVATE`.
    pub public_bloat: Vec<PublicBloatInfo>,
    /// Totals.
    pub summary: GraphSummary,
    /// Start nodes for a tree view.
    pub roots: Vec<usize>,
    /// Whether the edges point from a dependency to its dependers.
    pub reverse: bool,
}

/// Selection options for [`ConfigureResult::dependency_graph`].
#[derive(Clone, Debug, Default)]
pub struct GraphOptions {
    /// Show only this target and its dependencies (or dependers with `reverse`).
    pub target: Option<BString>,
    /// Show the targets that depend on `target`.
    pub reverse: bool,
    /// Configuration to show. The default is the configured build type or the
    /// first multi-config configuration.
    pub config: Option<BString>,
    /// Omit `IMPORTED` targets and external link items.
    pub no_external: bool,
    /// Keep only the nodes of cycles.
    pub cycles_only: bool,
    /// Maximum number of edges from a start node.
    pub depth: Option<usize>,
    /// Read public headers to find `PUBLIC` dependencies that no header uses.
    pub check_headers: bool,
}

/// Bounded read access to header files for `--check-headers`.
pub trait HeaderSource {
    /// Read at most `limit` bytes of a file. Return `None` if it cannot be read.
    fn read(&mut self, path: &[u8], limit: usize) -> Option<Vec<u8>>;
    /// Return whether a regular file exists at `path`.
    fn exists(&mut self, path: &[u8]) -> bool;
}

/// A header source that has no files.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoHeaders;

impl HeaderSource for NoHeaders {
    fn read(&mut self, _path: &[u8], _limit: usize) -> Option<Vec<u8>> {
        None
    }

    fn exists(&mut self, _path: &[u8]) -> bool {
        false
    }
}

/// A failure to build a dependency graph.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    /// No target or alias has the requested name.
    #[error("No target named {name}.{}", suggestion_text(.suggestions))]
    UnknownTarget {
        /// Requested name.
        name: BString,
        /// Similar target names.
        suggestions: Vec<BString>,
    },
    /// The requested configuration is not available.
    #[error("Configuration {name} is not available. Available: {}.", available_text(.available))]
    UnknownConfig {
        /// Requested configuration.
        name: BString,
        /// Available configurations.
        available: Vec<BString>,
    },
    /// The resolver could not read the dependencies of a target.
    #[error("Cannot read target dependencies: {0}")]
    Resolve(String),
}

fn suggestion_text(suggestions: &[BString]) -> String {
    if suggestions.is_empty() {
        String::new()
    } else {
        let names: Vec<_> = suggestions.iter().map(ToString::to_string).collect();
        format!(" Did you mean: {}?", names.join(", "))
    }
}

fn available_text(available: &[BString]) -> String {
    let names: Vec<_> = available
        .iter()
        .map(|name| {
            if name.is_empty() {
                "(default)".to_owned()
            } else {
                name.to_string()
            }
        })
        .collect();
    names.join(", ")
}

/// The full graph of all project targets and the nodes that they reach.
pub(crate) struct RawGraph {
    pub(crate) nodes: Vec<Node>,
    index: BTreeMap<Node, usize>,
    pub(crate) out: Vec<Vec<(usize, EdgeScope)>>,
    pub(crate) truncated: bool,
}

impl RawGraph {
    fn node(&mut self, node: Node) -> Option<usize> {
        if let Some(&index) = self.index.get(&node) {
            return Some(index);
        }
        if self.nodes.len() >= MAX_GRAPH_NODES {
            self.truncated = true;
            return None;
        }
        let index = self.nodes.len();
        self.index.insert(node.clone(), index);
        self.nodes.push(node);
        self.out.push(Vec::new());
        Some(index)
    }

    #[allow(
        clippy::indexing_slicing,
        reason = "Edge destinations are indices of this graph"
    )]
    /// Count the link edges into each node. `add_dependencies()` edges do not
    /// count, because they propagate no usage requirements.
    fn link_in_degrees(&self) -> Vec<usize> {
        let mut degrees = vec![0; self.nodes.len()];
        for edges in &self.out {
            for &(to, scope) in edges {
                if scope != EdgeScope::Utility {
                    degrees[to] += 1;
                }
            }
        }
        degrees
    }
}

/// Return whether a target is a root of the project graph.
fn is_project_root(target: &Target) -> bool {
    !target.is_imported()
        && target.kind != TargetKind::GlobalTarget
        && !target.name.starts_with(b"__cmake_")
}

/// Return the name of a node.
pub(crate) fn node_name<'a>(model: &'a ProjectModel, node: &'a Node) -> &'a [u8] {
    match node {
        Node::Target(id) => model
            .target(*id)
            .map_or(b"", |target| target.name.as_slice()),
        Node::External(name) => name,
    }
}

/// Return the configurations of the configured build tree.
pub(crate) fn configurations(model: &ProjectModel) -> Vec<BString> {
    if model.generator.is_some_and(|kind| kind.multi_config()) {
        let names = model.definition(DirId::ROOT, b"CMAKE_CONFIGURATION_TYPES");
        let names = list::split(
            names.map_or(b"", |value| value.as_slice()),
            list::Empty::Drop,
        );
        if !names.is_empty() {
            return names.into_iter().collect();
        }
    }
    vec![
        model
            .definition(DirId::ROOT, b"CMAKE_BUILD_TYPE")
            .cloned()
            .unwrap_or_default(),
    ]
}

/// Return the resolved target of a plain link item, if it names one.
fn link_target(model: &ProjectModel, item: &LinkItem) -> Option<TargetId> {
    let text = item.text.value.as_slice();
    if text.is_empty() || text.starts_with(b"-") || contains(text, b"$<") {
        return None;
    }
    model.find_target(item.lookup_dir, text)
}

/// Return the graph node of a link item: its target, or an external item.
fn link_node(model: &ProjectModel, item: &LinkItem) -> Node {
    link_target(model, item).map_or_else(|| Node::External(item.text.value.clone()), Node::Target)
}

/// Return whether a target sets `ENABLE_EXPORTS`.
fn enables_exports(target: &Target) -> bool {
    target
        .props
        .get(b"ENABLE_EXPORTS")
        .is_some_and(|value| truth::is_on(value))
}

/// Return the nodes of the plain `PUBLIC` and `INTERFACE` link items of a target.
fn declared_public(model: &ProjectModel, target: &Target) -> BTreeSet<Node> {
    link_items(target)
        .filter(|item| {
            let text = item.text.value.as_slice();
            matches!(item.scope, Some(UsageScope::Public | UsageScope::Interface))
                && !text.is_empty()
                && !contains(text, b"$<")
        })
        .map(|item| link_node(model, item))
        .collect()
}

fn link_items(target: &Target) -> impl Iterator<Item = &LinkItem> {
    target
        .usage
        .link_libraries
        .iter()
        .chain(&target.usage.interface_link_libraries)
        .flatten()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Read the direct dependencies of all project targets and of the nodes that
/// they reach, for the listed configurations.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
pub(crate) fn collect(model: &ProjectModel, configs: &[ConfigId]) -> Result<RawGraph, GraphError> {
    let mut graph = RawGraph {
        nodes: Vec::new(),
        index: BTreeMap::new(),
        out: Vec::new(),
        truncated: false,
    };
    let mut roots: Vec<_> = model
        .targets()
        .filter(|(_, target)| is_project_root(target))
        .map(|(id, _)| id)
        .collect();
    roots.sort_by(|left, right| {
        let name = |id: &TargetId| model.target(*id).map(|target| target.name.clone());
        name(left).cmp(&name(right))
    });
    let mut pending = VecDeque::new();
    for id in roots {
        if let Some(index) = graph.node(Node::Target(id)) {
            pending.push_back(index);
        }
    }
    let mut usage = UsageResolver::new(model);
    let mut visited = BTreeSet::new();
    let mut edge_count = 0usize;
    while let Some(index) = pending.pop_front() {
        if !visited.insert(index) {
            continue;
        }
        let Node::Target(id) = graph.nodes[index] else {
            continue;
        };
        let Some(target) = model.target(id) else {
            continue;
        };
        let deps = graphviz::dependencies(model, &mut usage, id, configs)
            .map_err(|error| GraphError::Resolve(error.to_string()))?;
        let linked: BTreeSet<TargetId> = link_items(target)
            .filter_map(|item| link_target(model, item))
            .collect();
        let utility: BTreeSet<TargetId> = target
            .utility_deps
            .iter()
            .filter_map(|dep| model.find_target(target.dir, &dep.value))
            .collect();
        // The resolver reads only the link implementation of an executable
        // without `ENABLE_EXPORTS`, so all its edges come back `PRIVATE`. Keep the
        // declared `PUBLIC` scope, so that the edge agrees with its bloat record.
        let declared = if target.kind == TargetKind::Executable && !enables_exports(target) {
            declared_public(model, target)
        } else {
            BTreeSet::new()
        };
        let mut edges: Vec<(Node, EdgeScope)> = deps
            .edges
            .into_iter()
            .map(|(node, scope)| {
                let scope = match (scope, &node) {
                    (Scope::Public, Node::Target(dep))
                        if utility.contains(dep) && !linked.contains(dep) =>
                    {
                        EdgeScope::Utility
                    }
                    (Scope::Public, _) => EdgeScope::Public,
                    (Scope::Private, _) if declared.contains(&node) => EdgeScope::Public,
                    (Scope::Private, _) => EdgeScope::Private,
                    (Scope::Interface, _) => EdgeScope::Interface,
                };
                (node, scope)
            })
            .collect();
        edges.sort_by(|(left, _), (right, _)| node_name(model, left).cmp(node_name(model, right)));
        for (node, scope) in edges {
            if edge_count >= MAX_GRAPH_EDGES {
                graph.truncated = true;
                break;
            }
            let Some(to) = graph.node(node) else {
                continue;
            };
            graph.out[index].push((to, scope));
            edge_count += 1;
            if !visited.contains(&to) {
                pending.push_back(to);
            }
        }
    }
    Ok(graph)
}

/// Find the strongly connected components with an iterative Tarjan algorithm.
/// The components come in reverse topological order: a component comes after
/// all components that it reaches.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn tarjan(adjacency: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let count = adjacency.len();
    let mut order = vec![UNSEEN; count];
    let mut low = vec![0; count];
    let mut on_stack = vec![false; count];
    let mut stack = Vec::new();
    let mut components = Vec::new();
    let mut next = 0;
    for start in 0..count {
        if order[start] != UNSEEN {
            continue;
        }
        let mut calls = vec![(start, 0usize)];
        order[start] = next;
        low[start] = next;
        next += 1;
        stack.push(start);
        on_stack[start] = true;
        while let Some(&mut (node, ref mut child)) = calls.last_mut() {
            if let Some(&dep) = adjacency[node].get(*child) {
                *child += 1;
                if order[dep] == UNSEEN {
                    order[dep] = next;
                    low[dep] = next;
                    next += 1;
                    stack.push(dep);
                    on_stack[dep] = true;
                    calls.push((dep, 0));
                } else if on_stack[dep] {
                    low[node] = low[node].min(order[dep]);
                }
                continue;
            }
            calls.pop();
            if let Some(&(parent, _)) = calls.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == order[node] {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component.push(member);
                    if member == node {
                        break;
                    }
                }
                components.push(component);
            }
        }
    }
    components
}

/// Selected node indices of the raw graph and the reason each is shown.
struct Selection {
    nodes: BTreeSet<usize>,
    start: Option<usize>,
}

#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn bfs(
    starts: &[usize],
    adjacency: &[Vec<usize>],
    keep: &[bool],
    depth: Option<usize>,
) -> BTreeSet<usize> {
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<(usize, usize)> = starts.iter().map(|&start| (start, 0)).collect();
    while let Some((node, level)) = queue.pop_front() {
        if !seen.insert(node) {
            continue;
        }
        if depth.is_some_and(|limit| level >= limit) {
            continue;
        }
        for &next in &adjacency[node] {
            if keep[next] && !seen.contains(&next) {
                queue.push_back((next, level + 1));
            }
        }
    }
    seen
}

fn find_named_target(model: &ProjectModel, name: &[u8]) -> Option<TargetId> {
    model.find_target(DirId::ROOT, name).or_else(|| {
        model
            .dirs()
            .find_map(|(dir, _)| model.find_target(dir, name))
    })
}

fn suggestions(model: &ProjectModel, name: &[u8]) -> Vec<BString> {
    let wanted = name.to_ascii_lowercase();
    let mut names: Vec<BString> = model
        .targets()
        .filter(|(_, target)| target.kind != TargetKind::GlobalTarget)
        .map(|(_, target)| target.name.clone())
        .filter(|candidate| {
            let lower = candidate.to_ascii_lowercase();
            contains(&lower, &wanted) || (!lower.is_empty() && contains(&wanted, &lower))
        })
        .collect();
    names.sort();
    names.dedup();
    names.truncate(3);
    names
}

impl ConfigureResult {
    /// Build the selected dependency graph of the configured project.
    ///
    /// # Errors
    ///
    /// Return an error for an unknown target or configuration, or when the
    /// resolver cannot read the dependencies of a target.
    pub fn dependency_graph(
        &self,
        options: &GraphOptions,
        headers: &mut dyn HeaderSource,
    ) -> Result<DependencyGraph, GraphError> {
        let model = &self.model;
        let available = configurations(model);
        let config = match &options.config {
            Some(requested) => available
                .iter()
                .find(|name| name.eq_ignore_ascii_case(requested))
                .cloned()
                .ok_or_else(|| GraphError::UnknownConfig {
                    name: requested.clone(),
                    available: available.clone(),
                })?,
            None => available.first().cloned().unwrap_or_default(),
        };
        let raw = collect(model, &[ConfigId(config.clone())])?;
        let start = match &options.target {
            Some(name) => {
                let id =
                    find_named_target(model, name).ok_or_else(|| GraphError::UnknownTarget {
                        name: name.clone(),
                        suggestions: suggestions(model, name),
                    })?;
                Some(raw.index.get(&Node::Target(id)).copied().ok_or_else(|| {
                    GraphError::UnknownTarget {
                        name: name.clone(),
                        suggestions: Vec::new(),
                    }
                })?)
            }
            None => None,
        };
        let keep: Vec<bool> = raw
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                Some(index) == start
                    || !options.no_external
                    || matches!(node, Node::Target(id) if model.target(*id).is_some_and(|target| !target.is_imported()))
            })
            .collect();
        let forward: Vec<Vec<usize>> = raw
            .out
            .iter()
            .map(|edges| edges.iter().map(|&(to, _)| to).collect())
            .collect();
        let mut backward = vec![Vec::new(); raw.nodes.len()];
        for (from, edges) in forward.iter().enumerate() {
            for &to in edges {
                if let Some(sources) = backward.get_mut(to) {
                    sources.push(from);
                }
            }
        }
        let selection = select(&raw, &forward, &backward, &keep, start, options);
        let (bloat, bloat_truncated) = public_bloat(model, &raw, options, headers);
        let mut graph = assemble(model, &raw, &selection, &bloat, options, config);
        graph.summary.truncated |= bloat_truncated;
        Ok(graph)
    }
}

#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn select(
    raw: &RawGraph,
    forward: &[Vec<usize>],
    backward: &[Vec<usize>],
    keep: &[bool],
    start: Option<usize>,
    options: &GraphOptions,
) -> Selection {
    let mut nodes = match start {
        Some(start) if options.reverse => bfs(&[start], backward, keep, options.depth),
        Some(start) => bfs(&[start], forward, keep, options.depth),
        None => {
            let kept: Vec<usize> = (0..raw.nodes.len()).filter(|&index| keep[index]).collect();
            if options.depth.is_none() {
                kept.into_iter().collect()
            } else {
                let adjacency = if options.reverse { backward } else { forward };
                let opposite = if options.reverse { forward } else { backward };
                let mut starts: Vec<usize> = kept
                    .iter()
                    .copied()
                    .filter(|&index| !opposite[index].iter().any(|&other| keep[other]))
                    .collect();
                let mut reached = bfs(&starts, adjacency, keep, None);
                // Nodes that only a cycle reaches have no root. Start at each of them.
                for &index in &kept {
                    if !reached.contains(&index) {
                        starts.push(index);
                        reached.extend(bfs(&[index], adjacency, keep, None));
                    }
                }
                bfs(&starts, adjacency, keep, options.depth)
            }
        }
    };
    if options.cycles_only {
        let members = cycle_members(forward, &nodes);
        nodes.retain(|index| members.contains(index));
    }
    Selection { nodes, start }
}

/// Return the nodes of the subgraph that are part of a cycle.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn cycle_members(forward: &[Vec<usize>], nodes: &BTreeSet<usize>) -> BTreeSet<usize> {
    let order: Vec<usize> = nodes.iter().copied().collect();
    let local: BTreeMap<usize, usize> = order
        .iter()
        .enumerate()
        .map(|(local, &global)| (global, local))
        .collect();
    let adjacency: Vec<Vec<usize>> = order
        .iter()
        .map(|&global| {
            forward[global]
                .iter()
                .filter_map(|to| local.get(to).copied())
                .collect()
        })
        .collect();
    tarjan(&adjacency)
        .into_iter()
        .filter(|component| {
            component.len() > 1
                || component
                    .first()
                    .is_some_and(|&node| adjacency[node].contains(&node))
        })
        .flatten()
        .map(|local| order[local])
        .collect()
}

/// Bloat records keyed by raw node indices.
struct RawBloat {
    from: usize,
    to: usize,
    tier: BloatTier,
    added_transitive_deps: usize,
    added_usage_entries: usize,
    affected_consumers: usize,
    location: Option<SourceLocation>,
}

#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn reach_count(
    start: usize,
    adjacency: &[Vec<usize>],
    raw: &RawGraph,
    model: &ProjectModel,
) -> (usize, Vec<TargetId>) {
    let mut seen = BTreeSet::from([start]);
    let mut queue = VecDeque::from([start]);
    let mut targets = Vec::new();
    while let Some(node) = queue.pop_front() {
        if let Node::Target(id) = raw.nodes[node]
            && model.target(id).is_some()
        {
            targets.push(id);
        }
        for &next in &adjacency[node] {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    (targets.len(), targets)
}

/// Count the targets that receive the usage requirements of `start`: the direct
/// link consumers, then the consumers of each consumer that links it `PUBLIC` or
/// `INTERFACE`. `backward` holds the dependers of each node with the edge scope.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn consumer_count(start: usize, backward: &[Vec<(usize, EdgeScope)>]) -> usize {
    let mut consumers = BTreeSet::new();
    let mut propagated = BTreeSet::from([start]);
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        for &(depender, scope) in &backward[node] {
            if scope == EdgeScope::Utility || depender == start {
                continue;
            }
            consumers.insert(depender);
            if matches!(scope, EdgeScope::Public | EdgeScope::Interface)
                && propagated.insert(depender)
            {
                queue.push_back(depender);
            }
        }
    }
    consumers.len()
}

fn usage_entries(model: &ProjectModel, id: TargetId) -> usize {
    const INTERFACE_FIELDS: [UsageField; 9] = [
        UsageField::InterfaceIncludeDirectories,
        UsageField::InterfaceSystemIncludeDirectories,
        UsageField::InterfaceCompileDefinitions,
        UsageField::InterfaceCompileOptions,
        UsageField::InterfaceCompileFeatures,
        UsageField::InterfaceLinkOptions,
        UsageField::InterfaceLinkDirectories,
        UsageField::InterfacePrecompileHeaders,
        UsageField::InterfaceSources,
    ];
    model.target(id).map_or(0, |target| {
        INTERFACE_FIELDS
            .iter()
            .map(|field| target.usage.entries(*field).len())
            .sum()
    })
}

fn is_exported(model: &ProjectModel, id: TargetId) -> bool {
    model.exports.values().any(|set| set.targets.contains(&id))
        || model
            .build_exports
            .iter()
            .any(|export| export.targets.contains(&id))
}

/// Return the explicit `PUBLIC` (and, for executables, `INTERFACE`) link items of
/// a target as raw node indices, with the position of the first item.
fn public_items(
    model: &ProjectModel,
    raw: &RawGraph,
    target: &Target,
) -> Vec<(usize, Option<SourceLocation>)> {
    let executable = target.kind == TargetKind::Executable;
    let mut found: Vec<(usize, Option<SourceLocation>)> = Vec::new();
    for item in link_items(target) {
        let public = match item.scope {
            Some(UsageScope::Public) => true,
            Some(UsageScope::Interface) => executable,
            _ => false,
        };
        let text = item.text.value.as_slice();
        if !public || text.is_empty() || contains(text, b"$<") {
            continue;
        }
        let node = link_node(model, item);
        if let Some(&index) = raw.index.get(&node)
            && !found.iter().any(|(existing, _)| *existing == index)
        {
            found.push((index, SourceLocation::from_backtrace(&item.text.backtrace)));
        }
    }
    found
}

#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
/// Find the `PUBLIC` edges that could be `PRIVATE`. Also return whether a
/// `--check-headers` limit stopped a header scan.
fn public_bloat(
    model: &ProjectModel,
    raw: &RawGraph,
    options: &GraphOptions,
    headers: &mut dyn HeaderSource,
) -> (Vec<RawBloat>, bool) {
    let in_degree = raw.link_in_degrees();
    // Only `PUBLIC` and `INTERFACE` edges give a dependency to the consumers.
    let interface_forward: Vec<Vec<usize>> = raw
        .out
        .iter()
        .map(|edges| {
            edges
                .iter()
                .filter(|(_, scope)| matches!(scope, EdgeScope::Public | EdgeScope::Interface))
                .map(|&(to, _)| to)
                .collect()
        })
        .collect();
    let mut backward = vec![Vec::new(); raw.nodes.len()];
    for (from, edges) in raw.out.iter().enumerate() {
        for &(to, scope) in edges {
            if let Some(dependers) = backward.get_mut(to) {
                dependers.push((from, scope));
            }
        }
    }
    let mut records = Vec::new();
    let mut truncated = false;
    let mut header_cache: BTreeMap<TargetId, Includes> = BTreeMap::new();
    for (from, node) in raw.nodes.iter().enumerate() {
        let Node::Target(id) = node else {
            continue;
        };
        let Some(target) = model.target(*id).filter(|target| is_project_root(target)) else {
            continue;
        };
        let items = public_items(model, raw, target);
        if items.is_empty() {
            continue;
        }
        let exports = enables_exports(target);
        let library = target.kind.is_library();
        let consumers = if library {
            consumer_count(from, &backward)
        } else {
            0
        };
        for (to, location) in items {
            let (transitive, reached) = reach_count(to, &interface_forward, raw, model);
            let usage: usize = reached.iter().map(|&dep| usage_entries(model, dep)).sum();
            let tier = if target.kind == TargetKind::Executable && !exports {
                Some(BloatTier::ExecutablePublic)
            } else if library && in_degree[from] == 0 && !is_exported(model, *id) {
                Some(BloatTier::NoConsumersUnexported)
            } else if library
                && target.kind != TargetKind::InterfaceLibrary
                && (transitive >= FANOUT_TRANSITIVE || usage >= FANOUT_USAGE)
                && consumers >= FANOUT_CONSUMERS
            {
                Some(BloatTier::HighTransitiveFanout)
            } else if options.check_headers
                && library
                && let Node::Target(dep) = raw.nodes[to]
                && headers_ignore(
                    model,
                    target,
                    *id,
                    dep,
                    headers,
                    &mut header_cache,
                    &mut truncated,
                )
            {
                Some(BloatTier::HeaderHeuristic)
            } else {
                None
            };
            if let Some(tier) = tier {
                records.push(RawBloat {
                    from,
                    to,
                    tier,
                    added_transitive_deps: transitive,
                    added_usage_entries: usage,
                    affected_consumers: consumers,
                    location,
                });
            }
        }
    }
    (records, truncated)
}

fn is_absolute(path: &[u8]) -> bool {
    path.starts_with(b"/")
        || (path.get(1) == Some(&b':') && path.first().is_some_and(u8::is_ascii_alphabetic))
}

fn join(dir: &[u8], path: &[u8]) -> BString {
    if is_absolute(path) {
        return BString::from(path);
    }
    let mut joined = dir.strip_suffix(b"/").unwrap_or(dir).to_vec();
    joined.push(b'/');
    joined.extend_from_slice(path);
    BString::from(joined)
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/' || byte == b'\\')
        .next()
        .unwrap_or(path)
}

/// Return the public header files of a target as absolute paths, and whether
/// the list reached [`MAX_HEADERS_PER_TARGET`].
fn public_headers(model: &ProjectModel, target: &Target) -> (Vec<BString>, bool) {
    let base = &model.dir(target.dir).source_dir;
    let mut files = Vec::new();
    for set in &target.file_sets {
        let Some(set) = model.file_set(*set) else {
            continue;
        };
        if set.kind != FileSetKind::Headers || set.scope == UsageScope::Private {
            continue;
        }
        for file in &set.files {
            for path in list::split(&file.value, list::Empty::Drop) {
                if !contains(&path, b"$<") {
                    files.push(join(base, &path));
                }
            }
        }
    }
    if let Some(value) = target.props.get(b"PUBLIC_HEADER") {
        for path in list::split(value, list::Empty::Drop) {
            if !contains(&path, b"$<") {
                files.push(join(base, &path));
            }
        }
    }
    files.sort();
    files.dedup();
    let truncated = files.len() > MAX_HEADERS_PER_TARGET;
    files.truncate(MAX_HEADERS_PER_TARGET);
    (files, truncated)
}

/// Return the plain build-tree interface include directories of a target.
fn interface_dirs(model: &ProjectModel, target: &Target) -> Vec<BString> {
    let base = &model.dir(target.dir).source_dir;
    let mut dirs = Vec::new();
    for entry in target
        .usage
        .entries(UsageField::InterfaceIncludeDirectories)
    {
        for value in list::split(&entry.value, list::Empty::Drop) {
            let value = value
                .strip_prefix(b"$<BUILD_INTERFACE:")
                .and_then(|inner| inner.strip_suffix(b">"))
                .unwrap_or(&value);
            if !value.is_empty() && !contains(value, b"$<") {
                dirs.push(join(base, value));
            }
        }
    }
    dirs
}

/// Return the `#include` operands of a header.
fn include_operands(text: &[u8]) -> Vec<BString> {
    let mut operands = Vec::new();
    for line in text.split(|&byte| byte == b'\n') {
        let line = line.trim_ascii_start();
        let Some(rest) = line.strip_prefix(b"#") else {
            continue;
        };
        let rest = rest.trim_ascii_start();
        let Some(rest) = rest
            .strip_prefix(b"include")
            .or_else(|| rest.strip_prefix(b"import"))
        else {
            continue;
        };
        let rest = rest.trim_ascii_start();
        let close = match rest.first() {
            Some(b'<') => b'>',
            Some(b'"') => b'"',
            _ => continue,
        };
        let inner = rest.get(1..).unwrap_or_default();
        if let Some(operand) = inner
            .iter()
            .position(|&byte| byte == close)
            .and_then(|end| inner.get(..end))
        {
            operands.push(BString::from(operand));
        }
    }
    operands
}

/// The `#include` operands of the public headers of one target.
#[derive(Clone)]
enum Includes {
    /// No public header could be read.
    Unknown,
    /// A header limit stopped the scan, so the operands are incomplete.
    Truncated,
    /// The operands of all public headers.
    Known(Vec<BString>),
}

/// Read the `#include` operands of the public headers of a target.
fn scan_includes(
    model: &ProjectModel,
    target: &Target,
    headers: &mut dyn HeaderSource,
) -> Includes {
    let (files, truncated) = public_headers(model, target);
    if truncated {
        return Includes::Truncated;
    }
    let mut operands = Vec::new();
    let mut read_any = false;
    for file in files {
        if let Some(bytes) = headers.read(&file, MAX_HEADER_BYTES) {
            if bytes.len() >= MAX_HEADER_BYTES {
                return Includes::Truncated;
            }
            read_any = true;
            operands.extend(include_operands(&bytes));
        }
    }
    if read_any {
        Includes::Known(operands)
    } else {
        Includes::Unknown
    }
}

/// Return whether `target` has readable public headers and none of them includes
/// a header of `dep`. Return `false` when the headers of `dep` are unknown, or
/// when a header limit stops a scan. In that case, set `truncated`.
fn headers_ignore(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    dep: TargetId,
    headers: &mut dyn HeaderSource,
    cache: &mut BTreeMap<TargetId, Includes>,
    truncated: &mut bool,
) -> bool {
    let Some(dep_target) = model.target(dep) else {
        return false;
    };
    let (dep_files, dep_truncated) = public_headers(model, dep_target);
    if dep_truncated {
        *truncated = true;
        return false;
    }
    let dep_names: BTreeSet<&[u8]> = dep_files.iter().map(|file| basename(file)).collect();
    let dep_dirs = interface_dirs(model, dep_target);
    if dep_names.is_empty() && dep_dirs.is_empty() {
        return false;
    }
    let includes = cache
        .entry(id)
        .or_insert_with(|| scan_includes(model, target, headers))
        .clone();
    let operands = match includes {
        Includes::Known(operands) => operands,
        Includes::Truncated => {
            *truncated = true;
            return false;
        }
        Includes::Unknown => return false,
    };
    !operands.iter().any(|operand| {
        dep_names.contains(basename(operand))
            || dep_dirs
                .iter()
                .any(|dir| headers.exists(&join(dir, operand)))
    })
}

#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn assemble(
    model: &ProjectModel,
    raw: &RawGraph,
    selection: &Selection,
    bloat: &[RawBloat],
    options: &GraphOptions,
    config: BString,
) -> DependencyGraph {
    let mut order: Vec<usize> = selection.nodes.iter().copied().collect();
    order.sort_by(|&left, &right| {
        node_name(model, &raw.nodes[left])
            .cmp(node_name(model, &raw.nodes[right]))
            .then(left.cmp(&right))
    });
    let local: BTreeMap<usize, usize> = order
        .iter()
        .enumerate()
        .map(|(local, &global)| (global, local))
        .collect();
    let mut nodes: Vec<GraphNode> = order
        .iter()
        .map(|&global| {
            let node = &raw.nodes[global];
            let target = match node {
                Node::Target(id) => model.target(*id),
                Node::External(_) => None,
            };
            GraphNode {
                name: BString::from(node_name(model, node)),
                kind: target.map(|target| target.kind),
                imported: target.is_some_and(Target::is_imported),
                in_degree: 0,
                out_degree: 0,
                transitive_dep_count: 0,
                max_depth: 0,
            }
        })
        .collect();
    let mut edges = Vec::new();
    for (from_local, &global) in order.iter().enumerate() {
        for &(to, scope) in &raw.out[global] {
            if let Some(&to_local) = local.get(&to) {
                let (from, to) = if options.reverse {
                    (to_local, from_local)
                } else {
                    (from_local, to_local)
                };
                edges.push(GraphEdge { from, to, scope });
            }
        }
    }
    edges.sort_by_key(|edge| (edge.from, edge.to));
    let mut adjacency = vec![Vec::new(); nodes.len()];
    for edge in &edges {
        adjacency[edge.from].push(edge.to);
        nodes[edge.from].out_degree += 1;
        nodes[edge.to].in_degree += 1;
    }
    let components = tarjan(&adjacency);
    let mut component_of = vec![0; nodes.len()];
    for (index, component) in components.iter().enumerate() {
        for &node in component {
            component_of[node] = index;
        }
    }
    let mut cycles: Vec<GraphCycle> = components
        .iter()
        .enumerate()
        .filter(|(_, component)| {
            component.len() > 1
                || component
                    .first()
                    .is_some_and(|&node| adjacency[node].contains(&node))
        })
        .map(|(index, component)| {
            let mut members = component.clone();
            members.sort_unstable();
            // CMake accepts link cycles of static libraries, but no cycle of
            // `add_dependencies()` build order edges.
            let legal = members
                .iter()
                .all(|&node| nodes[node].kind == Some(TargetKind::StaticLibrary))
                && !edges.iter().any(|edge| {
                    edge.scope == EdgeScope::Utility
                        && component_of[edge.from] == index
                        && component_of[edge.to] == index
                });
            GraphCycle {
                nodes: members,
                legal,
            }
        })
        .collect();
    cycles.sort_by_key(|cycle| cycle.nodes.first().copied());
    let mut truncated = raw.truncated;
    let (longest, deepest_path) = longest_paths(&adjacency, &components, &component_of);
    for (node, value) in nodes.iter_mut().zip(&longest) {
        node.max_depth = *value;
    }
    if !transitive_counts(&mut nodes, &adjacency, &components, &component_of) {
        truncated = true;
    }
    let public_bloat = bloat
        .iter()
        .filter_map(|record| {
            let from = *local.get(&record.from)?;
            let to = *local.get(&record.to)?;
            Some(PublicBloatInfo {
                from,
                to,
                tier: record.tier,
                added_transitive_deps: record.added_transitive_deps,
                added_usage_entries: record.added_usage_entries,
                affected_consumers: record.affected_consumers,
                location: record.location.clone(),
            })
        })
        .collect();
    let roots = match selection.start.and_then(|start| local.get(&start).copied()) {
        Some(start) => vec![start],
        None => tree_roots(&nodes, &adjacency, &components),
    };
    let summary = GraphSummary {
        node_count: nodes.len(),
        edge_count: edges.len(),
        cycle_count: cycles.len(),
        illegal_cycle_count: cycles.iter().filter(|cycle| !cycle.legal).count(),
        deepest_path,
        config,
        truncated,
    };
    DependencyGraph {
        nodes,
        edges,
        cycles,
        public_bloat,
        summary,
        roots,
        reverse: options.reverse,
    }
}

/// Return the nodes without incoming edges, plus the first node of each cycle
/// that no such node reaches.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn tree_roots(
    nodes: &[GraphNode],
    adjacency: &[Vec<usize>],
    components: &[Vec<usize>],
) -> Vec<usize> {
    let mut roots: Vec<usize> = (0..nodes.len())
        .filter(|&node| nodes[node].in_degree == 0)
        .collect();
    let keep = vec![true; nodes.len()];
    let reached = bfs(&roots, adjacency, &keep, None);
    // Components come in reverse topological order. Walk them from the sources.
    let mut covered = reached;
    for component in components.iter().rev() {
        let Some(&first) = component.iter().min() else {
            continue;
        };
        if covered.contains(&first) {
            continue;
        }
        roots.push(first);
        covered.extend(bfs(&[first], adjacency, &keep, None));
    }
    roots.sort_unstable();
    roots
}

/// Return the longest path length from each node (each component counts as one
/// step) and the node indices of one longest path.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn longest_paths(
    adjacency: &[Vec<usize>],
    components: &[Vec<usize>],
    component_of: &[usize],
) -> (Vec<usize>, Vec<usize>) {
    let mut longest = vec![0usize; components.len()];
    let mut next: Vec<Option<(usize, usize)>> = vec![None; components.len()];
    for (index, component) in components.iter().enumerate() {
        for &node in component {
            for &dep in &adjacency[node] {
                let target = component_of[dep];
                if target == index {
                    continue;
                }
                let candidate = longest[target] + 1;
                if candidate > longest[index] {
                    longest[index] = candidate;
                    next[index] = Some((node, dep));
                }
            }
        }
    }
    let per_node = component_of.iter().map(|&c| longest[c]).collect();
    let mut path = Vec::new();
    if let Some(start) = (0..components.len()).max_by_key(|&c| (longest[c], usize::MAX - c)) {
        let mut current = start;
        while let Some((from, to)) = next[current] {
            if path.last() != Some(&from) {
                path.push(from);
            }
            path.push(to);
            current = component_of[to];
        }
        if path.is_empty()
            && let Some(&only) = components[start].iter().min()
        {
            path.push(only);
        }
    }
    (per_node, path)
}

/// Fill the transitive dependency counts. Return `false` if the step limit
/// stopped the computation.
#[allow(
    clippy::indexing_slicing,
    reason = "Node indices come from the vectors of the same graph"
)]
fn transitive_counts(
    nodes: &mut [GraphNode],
    adjacency: &[Vec<usize>],
    components: &[Vec<usize>],
    component_of: &[usize],
) -> bool {
    let mut successors: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); components.len()];
    for (index, component) in components.iter().enumerate() {
        for &node in component {
            for &dep in &adjacency[node] {
                if component_of[dep] != index {
                    successors[index].insert(component_of[dep]);
                }
            }
        }
    }
    let mut steps = 0usize;
    let mut stamp = vec![usize::MAX; components.len()];
    let mut counts = vec![0usize; components.len()];
    for start in 0..components.len() {
        let mut stack = vec![start];
        stamp[start] = start;
        let mut total = 0usize;
        while let Some(component) = stack.pop() {
            steps += 1;
            if steps > MAX_METRIC_STEPS {
                return false;
            }
            if component != start {
                total += components[component].len();
            }
            for &next in &successors[component] {
                if stamp[next] != start {
                    stamp[next] = start;
                    stack.push(next);
                }
            }
        }
        let own = components[start].len();
        let cyclic = own > 1
            || components[start]
                .first()
                .is_some_and(|&node| adjacency[node].contains(&node));
        counts[start] = total + if cyclic { own - 1 } else { 0 };
    }
    for (node, entry) in nodes.iter_mut().enumerate() {
        entry.transitive_dep_count = counts[component_of[node]];
    }
    true
}

/// Rendering options for terminal, DOT, and Mermaid output.
#[derive(Clone, Copy, Debug, Default)]
pub struct GraphRenderOptions {
    /// Use ANSI colors in tree output.
    pub color: bool,
    /// Mark `PUBLIC` bloat edges.
    pub highlight_public_bloat: bool,
    /// Maximum number of edges from a root in tree output.
    pub depth: Option<usize>,
}

fn kind_label(node: &GraphNode) -> String {
    let Some(kind) = node.kind else {
        return "external".to_owned();
    };
    let base = match kind {
        TargetKind::Executable => "executable",
        TargetKind::StaticLibrary => "static library",
        TargetKind::SharedLibrary => "shared library",
        TargetKind::ModuleLibrary => "module library",
        TargetKind::ObjectLibrary => "object library",
        TargetKind::InterfaceLibrary => "interface library",
        TargetKind::UnknownLibrary => "unknown library",
        TargetKind::Utility => "utility",
        TargetKind::GlobalTarget => "global target",
    };
    if node.imported {
        format!("imported {base}")
    } else {
        base.to_owned()
    }
}

fn paint(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn bloat_for(graph: &DependencyGraph, from: usize, to: usize) -> Option<&PublicBloatInfo> {
    let (from, to) = if graph.reverse {
        (to, from)
    } else {
        (from, to)
    };
    graph
        .public_bloat
        .iter()
        .find(|record| record.from == from && record.to == to)
}

fn bloat_badge(record: &PublicBloatInfo) -> String {
    match record.tier {
        BloatTier::HighTransitiveFanout => format!(
            "[PUBLIC bloat: {} ({} targets, {} usage entries, {} consumers)]",
            record.tier.description(),
            record.added_transitive_deps,
            record.added_usage_entries,
            record.affected_consumers
        ),
        tier => format!("[PUBLIC bloat: {}]", tier.description()),
    }
}

fn name_at(graph: &DependencyGraph, index: usize) -> String {
    graph
        .nodes
        .get(index)
        .map(|node| node.name.to_string())
        .unwrap_or_default()
}

/// One open node of the tree walk.
struct TreeFrame {
    node: usize,
    next: usize,
    level: usize,
    prefix: String,
}

/// Render a graph as a Unicode tree with a cycle summary and the deepest chain.
#[must_use]
pub fn render_graph_tree(graph: &DependencyGraph, options: GraphRenderOptions) -> String {
    let mut out = String::new();
    let mut children = vec![Vec::new(); graph.nodes.len()];
    for edge in &graph.edges {
        if let Some(list) = children.get_mut(edge.from) {
            list.push((edge.to, edge.scope));
        }
    }
    let mut expanded = BTreeSet::new();
    for &root in &graph.roots {
        let Some(node) = graph.nodes.get(root) else {
            continue;
        };
        let _ = writeln!(
            out,
            "{} ({})",
            paint(&node.name.to_string(), "1", options.color),
            kind_label(node)
        );
        expanded.insert(root);
        write_subtree(graph, &children, root, &mut expanded, options, &mut out);
    }
    if graph.nodes.is_empty() {
        out.push_str("No targets.\n");
    }
    if !graph.cycles.is_empty() {
        let illegal = graph.summary.illegal_cycle_count;
        let _ = writeln!(out, "\nCycles: {} ({illegal} illegal)", graph.cycles.len());
        for cycle in &graph.cycles {
            let names: Vec<String> = cycle
                .nodes
                .iter()
                .map(|&node| name_at(graph, node))
                .collect();
            let status = if cycle.legal {
                "legal: static libraries".to_owned()
            } else {
                paint("illegal", "31", options.color)
            };
            let _ = writeln!(out, "  {}  ({status})", names.join(" <-> "));
        }
    }
    if graph.summary.deepest_path.len() > 1 {
        let names: Vec<String> = graph
            .summary
            .deepest_path
            .iter()
            .map(|&node| name_at(graph, node))
            .collect();
        let _ = writeln!(
            out,
            "\nDeepest chain ({}): {}",
            names.len() - 1,
            names.join(" -> ")
        );
    }
    if graph.summary.truncated {
        out.push_str("\nThe graph is incomplete because it reached a size limit.\n");
    }
    out
}

/// Write the children of `root` without recursion. A node that the walk has
/// already expanded gets `(*)`, and an edge back to the current path gets `(cycle)`.
fn write_subtree(
    graph: &DependencyGraph,
    children: &[Vec<(usize, EdgeScope)>],
    root: usize,
    expanded: &mut BTreeSet<usize>,
    options: GraphRenderOptions,
    out: &mut String,
) {
    let mut stack = vec![TreeFrame {
        node: root,
        next: 0,
        level: 0,
        prefix: String::new(),
    }];
    while let Some(frame) = stack.last_mut() {
        let list = children.get(frame.node).map_or(&[][..], Vec::as_slice);
        let too_deep = options.depth.is_some_and(|limit| frame.level >= limit);
        let Some(&(child, scope)) = list.get(frame.next).filter(|_| !too_deep) else {
            stack.pop();
            continue;
        };
        frame.next += 1;
        let last = frame.next == list.len();
        let parent = frame.node;
        let level = frame.level + 1;
        let prefix = frame.prefix.clone();
        let Some(entry) = graph.nodes.get(child) else {
            continue;
        };
        let branch = if last { "└── " } else { "├── " };
        let code = match scope {
            EdgeScope::Public => "1",
            EdgeScope::Private | EdgeScope::Utility => "2",
            EdgeScope::Interface => "36",
        };
        let mut line = format!(
            "{prefix}{branch}{} ({}, {})",
            entry.name,
            paint(scope.as_str(), code, options.color),
            kind_label(entry)
        );
        if options.highlight_public_bloat
            && let Some(record) = bloat_for(graph, parent, child)
        {
            line.push(' ');
            line.push_str(&paint(&bloat_badge(record), "31", options.color));
        }
        let cycle = stack.iter().any(|open| open.node == child);
        let repeat = !cycle
            && expanded.contains(&child)
            && children.get(child).is_some_and(|list| !list.is_empty());
        if cycle {
            line.push_str(" (cycle)");
        } else if repeat {
            line.push_str(" (*)");
        }
        out.push_str(&line);
        out.push('\n');
        if cycle || repeat {
            continue;
        }
        expanded.insert(child);
        stack.push(TreeFrame {
            node: child,
            next: 0,
            level,
            prefix: format!("{prefix}{}", if last { "    " } else { "│   " }),
        });
    }
}

fn dot_escape(text: &[u8]) -> String {
    let mut out = String::new();
    for ch in String::from_utf8_lossy(text).chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a graph as one Graphviz DOT document.
#[must_use]
pub fn render_graph_dot(graph: &DependencyGraph, options: GraphRenderOptions) -> String {
    let mut out = String::from(
        "digraph \"rcmake\" {\n  rankdir=LR;\n  node [shape=box, fontname=\"Helvetica\"];\n",
    );
    for (index, node) in graph.nodes.iter().enumerate() {
        let shape = if node.is_external() {
            ", shape=ellipse, style=dashed"
        } else if node.imported {
            ", style=rounded"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "  \"n{index}\" [label=\"{}\"{shape}];",
            dot_escape(&node.name)
        );
    }
    for edge in &graph.edges {
        let mut attributes = vec![format!("label=\"{}\"", edge.scope.as_str())];
        match edge.scope {
            EdgeScope::Private | EdgeScope::Utility => attributes.push("style=dotted".to_owned()),
            EdgeScope::Interface => attributes.push("style=dashed".to_owned()),
            EdgeScope::Public => {}
        }
        if options.highlight_public_bloat && bloat_for(graph, edge.from, edge.to).is_some() {
            attributes.push("color=\"red\"".to_owned());
            attributes.push("penwidth=2.0".to_owned());
        }
        let _ = writeln!(
            out,
            "  \"n{}\" -> \"n{}\" [{}];",
            edge.from,
            edge.to,
            attributes.join(", ")
        );
    }
    out.push_str("}\n");
    out
}

fn mermaid_label(text: &[u8]) -> String {
    let mut out = String::new();
    for ch in String::from_utf8_lossy(text).chars() {
        match ch {
            '"' => out.push_str("#quot;"),
            '<' => out.push_str("#lt;"),
            '>' => out.push_str("#gt;"),
            '#' => out.push_str("#35;"),
            '`' => out.push_str("#96;"),
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a graph as a Mermaid `flowchart LR`.
#[must_use]
pub fn render_graph_mermaid(graph: &DependencyGraph, options: GraphRenderOptions) -> String {
    let mut out = String::from("flowchart LR\n");
    for (index, node) in graph.nodes.iter().enumerate() {
        let label = mermaid_label(&node.name);
        if node.is_external() {
            let _ = writeln!(out, "  n{index}([\"{label}\"])");
        } else {
            let _ = writeln!(out, "  n{index}[\"{label}\"]");
        }
    }
    let mut red = Vec::new();
    for (position, edge) in graph.edges.iter().enumerate() {
        let arrow = match edge.scope {
            EdgeScope::Public => "==>",
            EdgeScope::Private => "-.->",
            EdgeScope::Interface => "-->",
            EdgeScope::Utility => "-. depends .->",
        };
        let _ = writeln!(out, "  n{} {arrow} n{}", edge.from, edge.to);
        if options.highlight_public_bloat && bloat_for(graph, edge.from, edge.to).is_some() {
            red.push(position.to_string());
        }
    }
    if !red.is_empty() {
        let _ = writeln!(
            out,
            "  linkStyle {} stroke:red,stroke-width:2px",
            red.join(",")
        );
    }
    out
}

fn location_json(location: Option<&SourceLocation>) -> Value {
    location.map_or(Value::Null, |location| {
        Value::object_from([
            ("path", Value::String(location.path.clone())),
            ("line", Value::UInt(u64::from(location.line))),
        ])
    })
}

fn count(value: usize) -> Value {
    Value::UInt(u64::try_from(value).unwrap_or(u64::MAX))
}

/// Render a graph as compact JSON in the [`GRAPH_SCHEMA`] schema.
///
/// The top-level object has `schema`, `summary`, `nodes`, `edges`, `cycles`, and
/// `public_bloat`. Each node has an `id`, its index in `nodes`. Edges and bloat
/// records name their nodes in `from` and `to`, with the ids in `from_id` and
/// `to_id`. Cycles name their nodes in `nodes`, with the ids in `ids`.
#[must_use]
pub fn render_graph_json(graph: &DependencyGraph) -> BString {
    let name = |index: usize| {
        Value::String(
            graph
                .nodes
                .get(index)
                .map(|node| node.name.clone())
                .unwrap_or_default(),
        )
    };
    let nodes = graph.nodes.iter().enumerate().map(|(index, node)| {
        Value::object_from([
            ("id", count(index)),
            ("name", Value::String(node.name.clone())),
            (
                "kind",
                node.kind.map_or_else(
                    || Value::string("EXTERNAL"),
                    |kind| Value::string(kind.as_str()),
                ),
            ),
            ("imported", Value::Bool(node.imported)),
            ("external", Value::Bool(node.is_external())),
            ("in_degree", count(node.in_degree)),
            ("out_degree", count(node.out_degree)),
            ("transitive_dep_count", count(node.transitive_dep_count)),
            ("max_depth", count(node.max_depth)),
        ])
    });
    let edges = graph.edges.iter().map(|edge| {
        Value::object_from([
            ("from", name(edge.from)),
            ("from_id", count(edge.from)),
            ("to", name(edge.to)),
            ("to_id", count(edge.to)),
            ("scope", Value::string(edge.scope.as_str())),
        ])
    });
    let cycles = graph.cycles.iter().map(|cycle| {
        Value::object_from([
            (
                "nodes",
                Value::array_from(cycle.nodes.iter().map(|&node| name(node))),
            ),
            (
                "ids",
                Value::array_from(cycle.nodes.iter().map(|&node| count(node))),
            ),
            ("legal", Value::Bool(cycle.legal)),
        ])
    });
    let bloat = graph.public_bloat.iter().map(|record| {
        Value::object_from([
            ("from", name(record.from)),
            ("from_id", count(record.from)),
            ("to", name(record.to)),
            ("to_id", count(record.to)),
            ("tier", Value::string(record.tier.as_str())),
            ("added_transitive_deps", count(record.added_transitive_deps)),
            ("added_usage_entries", count(record.added_usage_entries)),
            ("affected_consumers", count(record.affected_consumers)),
            ("location", location_json(record.location.as_ref())),
        ])
    });
    let summary = &graph.summary;
    let document = Value::object_from([
        ("schema", Value::string(GRAPH_SCHEMA)),
        (
            "summary",
            Value::object_from([
                ("node_count", count(summary.node_count)),
                ("edge_count", count(summary.edge_count)),
                ("cycle_count", count(summary.cycle_count)),
                ("illegal_cycle_count", count(summary.illegal_cycle_count)),
                (
                    "max_depth",
                    count(summary.deepest_path.len().saturating_sub(1)),
                ),
                (
                    "deepest_path",
                    Value::array_from(summary.deepest_path.iter().map(|&node| name(node))),
                ),
                ("config", Value::String(summary.config.clone())),
                ("reverse", Value::Bool(graph.reverse)),
                ("truncated", Value::Bool(summary.truncated)),
            ]),
        ),
        ("nodes", Value::array_from(nodes)),
        ("edges", Value::array_from(edges)),
        ("cycles", Value::array_from(cycles)),
        ("public_bloat", Value::array_from(bloat)),
    ]);
    write_compact(&document)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rcmake_diag::{Backtrace, Frame, FrameKind, PolicyMap};
    use rcmake_model::{BT, ImportedVisibility, TargetOrigin};

    use super::*;

    fn trace(line: u32) -> Backtrace {
        Backtrace::default().push(Frame {
            file: Arc::from(b"/src/CMakeLists.txt".as_slice()),
            line,
            name: Some(Arc::from(b"target_link_libraries".as_slice())),
            kind: FrameKind::Command,
        })
    }

    struct Builder {
        result: ConfigureResult,
        line: u32,
    }

    impl Builder {
        fn new() -> Self {
            let mut result = ConfigureResult::default();
            result.model.set_root_dirs("/src".into(), "/build".into());
            Self { result, line: 1 }
        }

        fn add(&mut self, name: &str, kind: TargetKind) -> TargetId {
            self.add_with(name, kind, TargetOrigin::Normal)
        }

        fn add_with(&mut self, name: &str, kind: TargetKind, origin: TargetOrigin) -> TargetId {
            self.line += 1;
            self.result
                .model
                .add_target(Target::new(
                    name.into(),
                    kind,
                    origin,
                    DirId::ROOT,
                    trace(self.line),
                    PolicyMap::default(),
                ))
                .expect("add target")
        }

        fn link(&mut self, from: TargetId, to: &str, scope: UsageScope) {
            self.line += 1;
            let item = LinkItem {
                text: BT::new(to.into(), trace(self.line)),
                lookup_dir: DirId::ROOT,
                opens_lookup_scope: false,
                closes_lookup_scope: false,
                scope: Some(scope),
            };
            let target = self.result.model.target_mut(from).expect("target");
            if scope != UsageScope::Interface {
                target
                    .usage
                    .link_libraries
                    .get_or_insert_with(Vec::new)
                    .push(item.clone());
            }
            if scope != UsageScope::Private {
                target
                    .usage
                    .interface_link_libraries
                    .get_or_insert_with(Vec::new)
                    .push(item);
            }
        }

        fn depend(&mut self, from: TargetId, to: &str) {
            self.line += 1;
            let line = self.line;
            self.result
                .model
                .target_mut(from)
                .expect("target")
                .utility_deps
                .push(BT::new(to.into(), trace(line)));
        }

        fn graph(&self, options: &GraphOptions) -> DependencyGraph {
            self.result
                .dependency_graph(options, &mut NoHeaders)
                .expect("graph")
        }
    }

    fn sample() -> Builder {
        let mut b = Builder::new();
        let app = b.add("app", TargetKind::Executable);
        let core = b.add("core", TargetKind::StaticLibrary);
        let util = b.add("util", TargetKind::StaticLibrary);
        b.add("hdr", TargetKind::InterfaceLibrary);
        b.add_with(
            "ZLIB::ZLIB",
            TargetKind::UnknownLibrary,
            TargetOrigin::Imported(ImportedVisibility::Global),
        );
        b.link(app, "core", UsageScope::Private);
        b.link(core, "util", UsageScope::Public);
        b.link(core, "hdr", UsageScope::Interface);
        b.link(core, "m", UsageScope::Private);
        b.link(util, "ZLIB::ZLIB", UsageScope::Private);
        b
    }

    fn names(graph: &DependencyGraph) -> Vec<String> {
        graph
            .nodes
            .iter()
            .map(|node| node.name.to_string())
            .collect()
    }

    fn edge(graph: &DependencyGraph, from: &str, to: &str) -> Option<EdgeScope> {
        graph
            .edges
            .iter()
            .find(|edge| graph.nodes[edge.from].name == from && graph.nodes[edge.to].name == to)
            .map(|edge| edge.scope)
    }

    #[test]
    fn full_graph_has_scopes_metrics_and_deepest_path() {
        let graph = sample().graph(&GraphOptions::default());
        assert_eq!(
            names(&graph),
            ["ZLIB::ZLIB", "app", "core", "hdr", "m", "util"]
        );
        assert_eq!(edge(&graph, "app", "core"), Some(EdgeScope::Private));
        assert_eq!(edge(&graph, "core", "util"), Some(EdgeScope::Public));
        assert_eq!(edge(&graph, "core", "hdr"), Some(EdgeScope::Interface));
        assert_eq!(edge(&graph, "core", "m"), Some(EdgeScope::Private));
        let app = &graph.nodes[1];
        assert_eq!((app.in_degree, app.out_degree), (0, 1));
        assert_eq!(app.transitive_dep_count, 5);
        assert_eq!(app.max_depth, 3);
        let path: Vec<_> = graph
            .summary
            .deepest_path
            .iter()
            .map(|&node| graph.nodes[node].name.to_string())
            .collect();
        assert_eq!(path, ["app", "core", "util", "ZLIB::ZLIB"]);
        assert_eq!(graph.roots, [1]);
        assert!(graph.cycles.is_empty());
    }

    #[test]
    fn target_selection_reverse_depth_and_external_filters() {
        let b = sample();
        let forward = b.graph(&GraphOptions {
            target: Some("core".into()),
            depth: Some(1),
            ..GraphOptions::default()
        });
        assert_eq!(names(&forward), ["core", "hdr", "m", "util"]);
        let reverse = b.graph(&GraphOptions {
            target: Some("util".into()),
            reverse: true,
            ..GraphOptions::default()
        });
        assert_eq!(names(&reverse), ["app", "core", "util"]);
        assert!(reverse.reverse);
        assert_eq!(edge(&reverse, "util", "core"), Some(EdgeScope::Public));
        let shallow = b.graph(&GraphOptions {
            target: Some("util".into()),
            reverse: true,
            depth: Some(1),
            ..GraphOptions::default()
        });
        assert_eq!(names(&shallow), ["core", "util"]);
        let local = b.graph(&GraphOptions {
            no_external: true,
            ..GraphOptions::default()
        });
        assert_eq!(names(&local), ["app", "core", "hdr", "util"]);
        let depth = b.graph(&GraphOptions {
            depth: Some(1),
            ..GraphOptions::default()
        });
        assert_eq!(names(&depth), ["app", "core"]);
        let error = b
            .result
            .dependency_graph(
                &GraphOptions {
                    target: Some("cor".into()),
                    ..GraphOptions::default()
                },
                &mut NoHeaders,
            )
            .expect_err("unknown target");
        assert_eq!(
            error.to_string(),
            "No target named cor. Did you mean: core?"
        );
        let error = b
            .result
            .dependency_graph(
                &GraphOptions {
                    config: Some("Debug".into()),
                    ..GraphOptions::default()
                },
                &mut NoHeaders,
            )
            .expect_err("unknown config");
        assert!(matches!(error, GraphError::UnknownConfig { .. }));
    }

    #[test]
    fn tarjan_separates_legal_static_cycles_from_illegal_interface_cycles() {
        let mut b = Builder::new();
        let s1 = b.add("s1", TargetKind::StaticLibrary);
        let s2 = b.add("s2", TargetKind::StaticLibrary);
        let i1 = b.add("i1", TargetKind::InterfaceLibrary);
        let i2 = b.add("i2", TargetKind::InterfaceLibrary);
        let top = b.add("top", TargetKind::Executable);
        b.link(s1, "s2", UsageScope::Public);
        b.link(s2, "s1", UsageScope::Public);
        b.link(i1, "i2", UsageScope::Interface);
        b.link(i2, "i1", UsageScope::Interface);
        b.link(top, "s1", UsageScope::Private);
        let graph = b.graph(&GraphOptions::default());
        assert_eq!(graph.cycles.len(), 2);
        let legality: Vec<(Vec<String>, bool)> = graph
            .cycles
            .iter()
            .map(|cycle| {
                (
                    cycle
                        .nodes
                        .iter()
                        .map(|&node| graph.nodes[node].name.to_string())
                        .collect(),
                    cycle.legal,
                )
            })
            .collect();
        assert!(legality.contains(&(vec!["s1".into(), "s2".into()], true)));
        assert!(legality.contains(&(vec!["i1".into(), "i2".into()], false)));
        assert_eq!(graph.summary.illegal_cycle_count, 1);
        let only = b.graph(&GraphOptions {
            cycles_only: true,
            ..GraphOptions::default()
        });
        assert_eq!(names(&only), ["i1", "i2", "s1", "s2"]);
        let tree = render_graph_tree(&only, GraphRenderOptions::default());
        assert!(tree.contains("(cycle)"), "{tree}");
        assert!(tree.contains("Cycles: 2 (1 illegal)"), "{tree}");
        assert!(
            tree.contains("s1 <-> s2  (legal: static libraries)"),
            "{tree}"
        );
        assert!(tree.contains("i1 <-> i2  (illegal)"), "{tree}");
    }

    #[derive(Default)]
    struct Headers(BTreeMap<BString, Vec<u8>>);

    impl HeaderSource for Headers {
        fn read(&mut self, path: &[u8], limit: usize) -> Option<Vec<u8>> {
            self.0
                .get(path)
                .map(|bytes| bytes.iter().copied().take(limit).collect())
        }

        fn exists(&mut self, path: &[u8]) -> bool {
            self.0.contains_key(path)
        }
    }

    fn tiers(graph: &DependencyGraph) -> Vec<(String, String, BloatTier)> {
        graph
            .public_bloat
            .iter()
            .map(|record| {
                (
                    graph.nodes[record.from].name.to_string(),
                    graph.nodes[record.to].name.to_string(),
                    record.tier,
                )
            })
            .collect()
    }

    #[test]
    fn public_bloat_has_four_tiers() {
        let mut b = Builder::new();
        let tool = b.add("tool", TargetKind::Executable);
        let orphan = b.add("orphan", TargetKind::StaticLibrary);
        let mid = b.add("mid", TargetKind::StaticLibrary);
        let c1 = b.add("c1", TargetKind::Executable);
        let c2 = b.add("c2", TargetKind::Executable);
        let big = b.add("big", TargetKind::StaticLibrary);
        let mut previous = big;
        for name in ["d1", "d2", "d3", "d4"] {
            let next = b.add(name, TargetKind::StaticLibrary);
            b.link(previous, name, UsageScope::Public);
            previous = next;
        }
        b.add("small", TargetKind::StaticLibrary);
        let api = b.add("api", TargetKind::StaticLibrary);
        let api_ok = b.add("api_ok", TargetKind::StaticLibrary);
        let user = b.add("user", TargetKind::Executable);
        let dep = b.add("hdrdep", TargetKind::StaticLibrary);
        b.link(tool, "small", UsageScope::Public);
        b.link(orphan, "small", UsageScope::Public);
        b.link(mid, "big", UsageScope::Public);
        b.link(c1, "mid", UsageScope::Private);
        b.link(c2, "mid", UsageScope::Private);
        b.link(api, "hdrdep", UsageScope::Public);
        b.link(api_ok, "hdrdep", UsageScope::Public);
        b.link(user, "api", UsageScope::Private);
        b.link(user, "api_ok", UsageScope::Private);
        for (id, header) in [(api, "api.h"), (api_ok, "api_ok.h"), (dep, "hdrdep.h")] {
            b.result
                .model
                .target_mut(id)
                .expect("target")
                .props
                .set("PUBLIC_HEADER".into(), header.into());
        }
        let graph = b.graph(&GraphOptions::default());
        let mut found = tiers(&graph);
        found.sort();
        assert_eq!(
            found,
            [
                ("mid".into(), "big".into(), BloatTier::HighTransitiveFanout),
                (
                    "orphan".into(),
                    "small".into(),
                    BloatTier::NoConsumersUnexported
                ),
                ("tool".into(), "small".into(), BloatTier::ExecutablePublic),
            ]
        );
        let fanout = graph
            .public_bloat
            .iter()
            .find(|record| record.tier == BloatTier::HighTransitiveFanout)
            .expect("fanout");
        assert_eq!(
            (fanout.added_transitive_deps, fanout.affected_consumers),
            (5, 2)
        );
        assert_eq!(
            fanout.location.as_ref().map(|location| location.line > 0),
            Some(true)
        );
        let mut headers = Headers::default();
        headers.0.insert(
            "/src/api.h".into(),
            b"#include <vector>\n#include \"other.h\"\n".to_vec(),
        );
        headers.0.insert(
            "/src/api_ok.h".into(),
            b"  #  include <hdrdep.h>\n".to_vec(),
        );
        let checked = b
            .result
            .dependency_graph(
                &GraphOptions {
                    check_headers: true,
                    ..GraphOptions::default()
                },
                &mut headers,
            )
            .expect("graph");
        let header_tiers: Vec<_> = tiers(&checked)
            .into_iter()
            .filter(|(_, _, tier)| *tier == BloatTier::HeaderHeuristic)
            .collect();
        assert_eq!(
            header_tiers,
            [("api".into(), "hdrdep".into(), BloatTier::HeaderHeuristic)]
        );
        assert_eq!(tiers(&checked).len(), 4);

        let options = GraphRenderOptions {
            highlight_public_bloat: true,
            ..GraphRenderOptions::default()
        };
        let tree = render_graph_tree(&graph, options);
        assert!(
            tree.contains(
                "small (PUBLIC, static library) [PUBLIC bloat: executable without ENABLE_EXPORTS]"
            ),
            "{tree}"
        );
        assert!(
            tree.contains("(5 targets, 0 usage entries, 2 consumers)"),
            "{tree}"
        );
        let dot = render_graph_dot(&graph, options);
        assert!(dot.contains("color=\"red\", penwidth=2.0"), "{dot}");
        let mermaid = render_graph_mermaid(&graph, options);
        assert!(mermaid.contains("stroke:red,stroke-width:2px"), "{mermaid}");
        let plain = render_graph_dot(&graph, GraphRenderOptions::default());
        assert!(!plain.contains("color=\"red\""));
    }

    #[test]
    fn utility_cycle_of_static_libraries_is_illegal() {
        let mut b = Builder::new();
        let s1 = b.add("s1", TargetKind::StaticLibrary);
        b.add("s2", TargetKind::StaticLibrary);
        b.link(s1, "s2", UsageScope::Public);
        let s2 = b.result.model.find_target(DirId::ROOT, b"s2").expect("s2");
        b.depend(s2, "s1");
        let graph = b.graph(&GraphOptions::default());
        assert_eq!(edge(&graph, "s2", "s1"), Some(EdgeScope::Utility));
        assert_eq!(graph.cycles.len(), 1);
        assert!(!graph.cycles[0].legal);
        assert_eq!(graph.summary.illegal_cycle_count, 1);
    }

    #[test]
    fn executable_public_edge_keeps_its_declared_scope() {
        let mut b = Builder::new();
        let tool = b.add("tool", TargetKind::Executable);
        b.add("lib", TargetKind::StaticLibrary);
        b.add("other", TargetKind::StaticLibrary);
        b.link(tool, "lib", UsageScope::Public);
        b.link(tool, "other", UsageScope::Private);
        let graph = b.graph(&GraphOptions::default());
        assert_eq!(edge(&graph, "tool", "lib"), Some(EdgeScope::Public));
        assert_eq!(edge(&graph, "tool", "other"), Some(EdgeScope::Private));
        assert_eq!(
            tiers(&graph),
            [("tool".into(), "lib".into(), BloatTier::ExecutablePublic)]
        );
        let options = GraphRenderOptions {
            highlight_public_bloat: true,
            ..GraphRenderOptions::default()
        };
        let tree = render_graph_tree(&graph, options);
        assert!(
            tree.contains(
                "lib (PUBLIC, static library) [PUBLIC bloat: executable without ENABLE_EXPORTS]"
            ),
            "{tree}"
        );
        let mermaid = render_graph_mermaid(&graph, options);
        assert!(mermaid.contains("n2 ==> n0"), "{mermaid}");
    }

    #[test]
    fn fanout_ignores_private_and_utility_edges() {
        let mut b = Builder::new();
        let mid = b.add("mid", TargetKind::StaticLibrary);
        let big = b.add("big", TargetKind::StaticLibrary);
        let mut previous = big;
        // `big` reaches four targets, but only through PRIVATE and UTILITY edges.
        for (index, name) in ["p1", "p2", "p3"].into_iter().enumerate() {
            let next = b.add(name, TargetKind::StaticLibrary);
            if index == 1 {
                b.depend(previous, name);
            } else {
                b.link(previous, name, UsageScope::Private);
            }
            previous = next;
        }
        b.add("u1", TargetKind::StaticLibrary);
        b.depend(big, "u1");
        b.link(mid, "big", UsageScope::Public);
        // Two UTILITY dependers and one PRIVATE consumer of `mid`.
        for name in ["w1", "w2"] {
            let id = b.add(name, TargetKind::Executable);
            b.depend(id, "mid");
        }
        let c1 = b.add("c1", TargetKind::Executable);
        b.link(c1, "mid", UsageScope::Private);
        let graph = b.graph(&GraphOptions::default());
        assert!(
            !tiers(&graph)
                .iter()
                .any(|(_, _, tier)| *tier == BloatTier::HighTransitiveFanout),
            "{:?}",
            tiers(&graph)
        );

        // A second PRIVATE consumer reaches the consumer limit, but the PRIVATE
        // and UTILITY dependencies of `big` still do not count.
        let c2 = b.add("c2", TargetKind::Executable);
        b.link(c2, "mid", UsageScope::Private);
        let graph = b.graph(&GraphOptions::default());
        assert!(
            !tiers(&graph)
                .iter()
                .any(|(_, _, tier)| *tier == BloatTier::HighTransitiveFanout),
            "{:?}",
            tiers(&graph)
        );

        // Consumers propagate through PUBLIC edges, but not through PRIVATE ones.
        let mut b = Builder::new();
        let mid = b.add("mid", TargetKind::StaticLibrary);
        let big = b.add("big", TargetKind::StaticLibrary);
        let mut previous = big;
        for name in ["d1", "d2", "d3", "d4"] {
            let next = b.add(name, TargetKind::StaticLibrary);
            b.link(previous, name, UsageScope::Public);
            previous = next;
        }
        b.link(mid, "big", UsageScope::Public);
        let wrap = b.add("wrap", TargetKind::StaticLibrary);
        b.link(wrap, "mid", UsageScope::Public);
        let hide = b.add("hide", TargetKind::StaticLibrary);
        b.link(hide, "mid", UsageScope::Private);
        for (name, dep) in [("e1", "wrap"), ("e2", "hide")] {
            let id = b.add(name, TargetKind::Executable);
            b.link(id, dep, UsageScope::Private);
        }
        let graph = b.graph(&GraphOptions::default());
        let fanout = graph
            .public_bloat
            .iter()
            .find(|record| {
                record.tier == BloatTier::HighTransitiveFanout
                    && graph.nodes[record.from].name == "mid"
            })
            .expect("fanout");
        // `wrap`, `hide`, and `e1` (through the PUBLIC edge of `wrap`), not `e2`.
        assert_eq!(fanout.affected_consumers, 3);
        assert_eq!(fanout.added_transitive_deps, 5);
    }

    #[test]
    fn header_limits_suppress_the_header_tier_and_truncate() {
        let mut b = Builder::new();
        let api = b.add("api", TargetKind::StaticLibrary);
        let dep = b.add("dep", TargetKind::StaticLibrary);
        let user = b.add("user", TargetKind::Executable);
        b.link(api, "dep", UsageScope::Public);
        b.link(user, "api", UsageScope::Private);
        for (id, header) in [(api, "api.h"), (dep, "dep.h")] {
            b.result
                .model
                .target_mut(id)
                .expect("target")
                .props
                .set("PUBLIC_HEADER".into(), header.into());
        }
        let options = GraphOptions {
            check_headers: true,
            ..GraphOptions::default()
        };
        let check = |b: &Builder, headers: &mut Headers| {
            b.result.dependency_graph(&options, headers).expect("graph")
        };
        let mut headers = Headers::default();
        headers
            .0
            .insert("/src/api.h".into(), b"#include <vector>\n".to_vec());
        let graph = check(&b, &mut headers);
        assert_eq!(
            tiers(&graph),
            [("api".into(), "dep".into(), BloatTier::HeaderHeuristic)]
        );
        assert!(!graph.summary.truncated);

        // A header at the byte limit can hide an include after the limit.
        let mut big = b"#include <vector>\n".to_vec();
        big.resize(MAX_HEADER_BYTES + 10, b' ');
        headers.0.insert("/src/api.h".into(), big);
        let graph = check(&b, &mut headers);
        assert!(graph.public_bloat.is_empty());
        assert!(graph.summary.truncated);

        // Too many public headers.
        headers
            .0
            .insert("/src/api.h".into(), b"#include <vector>\n".to_vec());
        let many: Vec<String> = (0..=MAX_HEADERS_PER_TARGET)
            .map(|index| format!("h{index}.h"))
            .collect();
        b.result
            .model
            .target_mut(api)
            .expect("target")
            .props
            .set("PUBLIC_HEADER".into(), many.join(";").into());
        let graph = check(&b, &mut headers);
        assert!(graph.public_bloat.is_empty());
        assert!(graph.summary.truncated);
    }

    #[test]
    fn renderers_write_tree_dot_mermaid_and_json() {
        let graph = sample().graph(&GraphOptions::default());
        let tree = render_graph_tree(&graph, GraphRenderOptions::default());
        let expected = "\
app (executable)
└── core (PRIVATE, static library)
    ├── hdr (INTERFACE, interface library)
    ├── m (PRIVATE, external)
    └── util (PUBLIC, static library)
        └── ZLIB::ZLIB (PRIVATE, imported unknown library)

Deepest chain (3): app -> core -> util -> ZLIB::ZLIB
";
        assert_eq!(tree, expected);
        let limited = render_graph_tree(
            &graph,
            GraphRenderOptions {
                depth: Some(1),
                ..GraphRenderOptions::default()
            },
        );
        assert!(!limited.contains("util (PUBLIC"), "{limited}");
        let dot = render_graph_dot(&graph, GraphRenderOptions::default());
        assert!(dot.starts_with("digraph \"rcmake\" {\n"));
        assert!(dot.contains("[label=\"PRIVATE\", style=dotted]"), "{dot}");
        assert!(dot.contains("[label=\"INTERFACE\", style=dashed]"), "{dot}");
        assert!(dot.contains("[label=\"PUBLIC\"]"), "{dot}");
        assert!(dot.contains("label=\"m\", shape=ellipse"), "{dot}");
        let mermaid = render_graph_mermaid(&graph, GraphRenderOptions::default());
        assert!(mermaid.starts_with("flowchart LR\n"));
        assert!(mermaid.contains("n0[\"ZLIB::ZLIB\"]"), "{mermaid}");
        assert!(mermaid.contains("n2 ==> n5"), "{mermaid}");
        assert!(mermaid.contains("n1 -.-> n2"), "{mermaid}");
        assert!(mermaid.contains("n2 --> n3"), "{mermaid}");
        let json = render_graph_json(&graph);
        let value = rcmake_json::parse(&json, &rcmake_json::ReadOptions::default()).expect("json");
        assert_eq!(
            value.get("schema").and_then(Value::as_str),
            Some(GRAPH_SCHEMA)
        );
        let summary = value.get("summary").expect("summary");
        assert_eq!(summary.get("node_count").and_then(Value::as_u64), Some(6));
        assert_eq!(summary.get("max_depth").and_then(Value::as_u64), Some(3));
        for key in ["nodes", "edges", "cycles", "public_bloat"] {
            assert!(value.get(key).and_then(Value::as_array).is_some(), "{key}");
        }
        assert_eq!(mermaid_label(b"a\"<b>"), "a#quot;#lt;b#gt;");
        assert_eq!(mermaid_label(b"a#`b\r"), "a#35;#96;b ");
        assert_eq!(dot_escape(b"a\"b\\"), "a\\\"b\\\\");
        assert_eq!(dot_escape(b"a\rb"), "a\\nb");
        let edge_json = value
            .get("edges")
            .and_then(Value::as_array)
            .and_then(|edges| edges.first())
            .expect("edge");
        for key in ["from", "from_id", "to", "to_id", "scope"] {
            assert!(edge_json.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn include_operands_read_quoted_and_angle_forms() {
        assert_eq!(
            include_operands(
                b"#include <a/b.h>\n # include \"c.h\"\n#import <d.h>\n#define X\n#include MACRO\n"
            ),
            ["a/b.h", "c.h", "d.h"].map(BString::from)
        );
    }

    #[test]
    fn tarjan_orders_components_in_reverse_topological_order() {
        let adjacency = vec![vec![1], vec![2], vec![1, 3], vec![]];
        let components = tarjan(&adjacency);
        assert_eq!(components.len(), 3);
        assert_eq!(components[0], vec![3]);
        let mut middle = components[1].clone();
        middle.sort_unstable();
        assert_eq!(middle, vec![1, 2]);
        assert_eq!(components[2], vec![0]);
    }
}

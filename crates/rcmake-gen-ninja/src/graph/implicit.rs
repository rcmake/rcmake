use std::collections::{BTreeMap, BTreeSet, HashMap};

use rcmake_base::BString;
use rcmake_model::{CommandId, ProjectModel, TargetId};
use rcmake_resolve::BuildStep;

use super::{Graph, OrderOnly};
use crate::syntax::{Edge, Ninja};

#[derive(Default)]
pub(crate) struct CustomOwners(BTreeMap<CommandId, BTreeSet<TargetId>>);

impl CustomOwners {
    pub(crate) fn new<'a, 'graph>(graphs: impl IntoIterator<Item = &'a Graph<'graph>>) -> Self
    where
        'graph: 'a,
    {
        let mut result = Self::default();
        for graph in graphs {
            for owners in graph.input.custom_output_owners.values() {
                result
                    .0
                    .entry(owners.command)
                    .or_default()
                    .extend(owners.targets.iter().copied());
            }
        }
        result
    }
}

impl Graph<'_> {
    pub(crate) fn inherited_custom_inputs(
        &self,
        file_graph: &Self,
        owners: &CustomOwners,
        cross: bool,
    ) -> BTreeMap<usize, Vec<BString>> {
        let mut result: BTreeMap<usize, BTreeSet<BString>> = BTreeMap::new();
        // The targets that reach each command, computed once for each command
        // from the owners of the command and the reversed target dependencies.
        let mut command_owners: Option<HashMap<CommandId, Vec<usize>>> = None;
        let mut reverse_depends: Option<Vec<Vec<usize>>> = None;
        let mut reach: HashMap<CommandId, TargetSet> = HashMap::new();
        // Carry cross-config command executable/utility dependencies for utility
        // custom targets (`add_custom_target`), matching `cmGlobalNinjaGenerator.cxx:1673`.
        for &step_idx in &self.input.utility_steps {
            let Some(BuildStep::Custom(custom)) = self.input.steps.get(step_idx) else {
                continue;
            };
            let mut nodes = BTreeSet::new();
            for (dep_target, dep_config) in &custom.target_dependencies {
                if dep_config == &self.input.config || dep_config != &file_graph.input.config {
                    continue;
                }
                if let Some(dep_idx) = file_graph.target_index(*dep_target) {
                    nodes.extend(file_graph.concrete_node(dep_idx));
                    self.collect_target_dependencies(
                        file_graph, true, dep_idx, None, false, &mut nodes,
                    );
                }
            }
            if !nodes.is_empty() {
                result.entry(step_idx).or_default().extend(nodes);
            }
        }
        for (&step, local) in &self.input.custom_output_owners {
            if local.explicit_only {
                continue;
            }
            let Some(targets) = owners.0.get(&local.command) else {
                continue;
            };
            let command_reach: &TargetSet = reach.entry(local.command).or_insert_with(|| {
                let reverse = reverse_depends.get_or_insert_with(|| {
                    reverse_edges(self.input.targets.len(), |index| {
                        self.input
                            .targets
                            .get(index)
                            .map_or(&[][..], |target| target.depends.as_slice())
                    })
                });
                let owners = command_owners.get_or_insert_with(|| self.command_owners());
                reach_from(
                    reverse,
                    owners.get(&local.command).into_iter().flatten().copied(),
                )
            });
            let mut closures =
                targets
                    .iter()
                    .filter_map(|&id| self.target_index(id))
                    .map(|index| {
                        self.owner_dependencies(
                            file_graph,
                            index,
                            command_reach,
                            cross && local.shared_output,
                        )
                    });
            let Some(mut common) = closures.next() else {
                continue;
            };
            for dependencies in closures {
                common.retain(|node| dependencies.contains(node));
            }
            if !common.is_empty() {
                result.entry(step).or_default().extend(common);
            }
        }
        result
            .into_iter()
            .map(|(step, nodes)| (step, nodes.into_iter().collect()))
            .collect()
    }

    fn target_index(&self, id: TargetId) -> Option<usize> {
        self.input
            .target_ids
            .iter()
            .position(|target| *target == id)
    }

    fn concrete_node(&self, index: usize) -> Option<BString> {
        self.target_meta
            .get(index)
            .and_then(|meta| meta.artifact_outputs.first().cloned())
            .or_else(|| self.aliases.get(index).cloned())
    }

    fn per_config(&self, index: usize) -> bool {
        self.input.targets.get(index).is_some_and(|target| {
            target
                .steps
                .iter()
                .any(|step| !self.input.native_custom_steps.contains(step))
        }) || self.artifact_targets.contains(&index)
    }

    /// Return the indices of the targets that own a step of each custom
    /// command: a target owns a command when one of its steps produces an
    /// output of the command.
    fn command_owners(&self) -> HashMap<CommandId, Vec<usize>> {
        let mut owners: HashMap<CommandId, Vec<usize>> = HashMap::new();
        for (index, target) in self.input.targets.iter().enumerate() {
            for step in &target.steps {
                if let Some(local) = self.input.custom_output_owners.get(step) {
                    owners.entry(local.command).or_default().push(index);
                }
            }
        }
        owners
    }

    /// Collect the target dependencies of `root` that an output of a custom
    /// command inherits. `reach` tells, for each target of this graph,
    /// whether it reaches the command (see [`reach_from`]).
    fn owner_dependencies(
        &self,
        file_graph: &Self,
        root: usize,
        reach: &TargetSet,
        shared: bool,
    ) -> BTreeSet<BString> {
        let mut nodes = BTreeSet::new();
        self.collect_target_dependencies(file_graph, false, root, Some(reach), shared, &mut nodes);
        nodes
    }

    fn collect_target_dependencies(
        &self,
        file_graph: &Self,
        root_file_config: bool,
        root: usize,
        command_reach: Option<&TargetSet>,
        shared: bool,
        nodes: &mut BTreeSet<BString>,
    ) {
        let mut pending = vec![(root_file_config, root)];
        let mut visited = BTreeSet::from([(root_file_config, root)]);
        while let Some((file_config, index)) = pending.pop() {
            let graph = if file_config { file_graph } else { self };
            let Some(target) = graph.input.targets.get(index) else {
                continue;
            };
            let mut add = |file_config, dependency| {
                if visited.insert((file_config, dependency)) {
                    let graph = if file_config { file_graph } else { self };
                    // A target of this graph that reaches the command does not
                    // add its own node.
                    if !command_reach
                        .is_some_and(|reach| !file_config && reach.contains(dependency))
                    {
                        nodes.extend(graph.concrete_node(dependency));
                    }
                    // A target that needs this command can have prerequisites of its own.
                    pending.push((file_config, dependency));
                }
            };
            let command_targets: Vec<_> = target
                .steps
                .iter()
                .filter_map(|step| {
                    let BuildStep::Custom(step) = graph.input.steps.get(*step)? else {
                        return None;
                    };
                    Some(step.target_dependencies.iter())
                })
                .flatten()
                .collect();

            for &dependency in &target.depends {
                let ordinary = !shared
                    || file_config
                    || !graph.per_config(index)
                    || !graph.per_config(dependency);
                if ordinary {
                    add(file_config, dependency);
                }
            }
            for (target, config) in command_targets {
                let target_file_config =
                    config != &self.input.config && config == &file_graph.input.config;
                if config != &self.input.config && !target_file_config {
                    continue;
                }
                let dep_graph = if target_file_config { file_graph } else { self };
                if let Some(dependency) = dep_graph.target_index(*target) {
                    add(target_file_config, dependency);
                }
            }
        }
    }

    pub(crate) fn emit_assumed_sources(&self, ninja: &mut Ninja, _model: Option<&ProjectModel>) {
        if self.assumed_sources.is_empty() {
            return;
        }
        let mut sources = BTreeMap::<&BString, BTreeSet<&BString>>::new();
        for target in &self.input.targets {
            for &index in &target.steps {
                let Some(BuildStep::Compile { source, .. } | BuildStep::Scan { source, .. }) =
                    self.input.steps.get(index)
                else {
                    continue;
                };
                if !self.assumed_sources.contains(source) {
                    continue;
                }
                let inputs = sources.entry(source).or_default();
                if let Some(nodes) = self.steps.get(index) {
                    for entry in &nodes.order_only {
                        if let OrderOnly::ObjectOrder(target_index) = entry {
                            if let Some(order_target) =
                                self.target_meta.get(*target_index).and_then(|meta| {
                                    meta.order_depends_private
                                        .as_ref()
                                        .or(meta.order_depends_target.as_ref())
                                })
                            {
                                inputs.insert(order_target);
                            } else {
                                inputs.extend(self.compile_prerequisite_paths(*target_index));
                            }
                        }
                    }
                }
            }
        }
        for (source, inputs) in sources {
            let outputs = [self.commands.path(source)];
            ninja.edge(
                b"phony",
                Edge {
                    outputs: &outputs,
                    order_only: &inputs.into_iter().collect::<Vec<_>>(),
                    ..Edge::default()
                },
            );
        }
    }
}

/// Return the reversed `depends` edges of `count` targets: entry `v` lists
/// each target `u` that depends on `v`. An edge to an index outside
/// `0..count` names no target and is dropped.
fn reverse_edges<'d>(count: usize, depends: impl Fn(usize) -> &'d [usize]) -> Vec<Vec<usize>> {
    let mut reverse = vec![Vec::new(); count];
    for index in 0..count {
        for &dependency in depends(index) {
            if let Some(users) = reverse.get_mut(dependency) {
                users.push(index);
            }
        }
    }
    reverse
}

/// Return, for each target, whether a walk along `depends` edges from the
/// target reaches one of `owners`. A target reaches itself. An owner
/// outside the range of `reverse` names no target and is ignored.
///
/// One search over the reversed edges (`reverse`, from [`reverse_edges`])
/// answers the question for all targets, also when the edges have cycles.
fn reach_from(reverse: &[Vec<usize>], owners: impl IntoIterator<Item = usize>) -> TargetSet {
    let mut reaches = TargetSet::new(reverse.len());
    let mut pending = Vec::new();
    for owner in owners {
        if reaches.insert(owner) {
            pending.push(owner);
        }
    }
    while let Some(index) = pending.pop() {
        for &user in reverse.get(index).map_or(&[][..], Vec::as_slice) {
            if reaches.insert(user) {
                pending.push(user);
            }
        }
    }
    reaches
}

/// A set of target indices below a fixed length, with one bit for each target.
///
/// The generator keeps one set for each custom command, so a bit for each target
/// uses an eighth of the memory of a `bool` for each target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TargetSet {
    words: Vec<u64>,
    len: usize,
}

impl TargetSet {
    /// Return an empty set for the indices `0..len`.
    fn new(len: usize) -> Self {
        Self {
            words: vec![0; len.div_ceil(64)],
            len,
        }
    }

    /// Return `true` if the set contains `index`. An index past the end is never
    /// in the set.
    pub(super) fn contains(&self, index: usize) -> bool {
        index < self.len
            && self
                .words
                .get(index / 64)
                .is_some_and(|word| word >> (index % 64) & 1 == 1)
    }

    /// Add `index`, and return `true` if the set did not contain it. An index past
    /// the end is not added.
    fn insert(&mut self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        let Some(word) = self.words.get_mut(index / 64) else {
            return false;
        };
        let bit = 1_u64 << (index % 64);
        let added = *word & bit == 0;
        *word |= bit;
        added
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{reach_from, reverse_edges};

    /// The depth-first walk that `reach_from` replaces.
    fn reaches_by_walk(depends: &[Vec<usize>], owners: &BTreeSet<usize>, start: usize) -> bool {
        let mut visited = BTreeSet::new();
        let mut pending = vec![start];
        while let Some(index) = pending.pop() {
            if !visited.insert(index) {
                continue;
            }
            if owners.contains(&index) {
                return true;
            }
            if let Some(edges) = depends.get(index) {
                pending.extend(edges.iter().copied());
            }
        }
        false
    }

    fn check(depends: &[Vec<usize>], owners: &[usize]) {
        let reverse = reverse_edges(depends.len(), |index| {
            depends.get(index).map_or(&[][..], Vec::as_slice)
        });
        let reach = reach_from(&reverse, owners.iter().copied());
        let owners: BTreeSet<usize> = owners.iter().copied().collect();
        // Include one index past the end, which names no target.
        for start in 0..=depends.len() {
            assert_eq!(
                reach.contains(start),
                reaches_by_walk(depends, &owners, start),
                "start {start}, depends {depends:?}, owners {owners:?}",
            );
        }
    }

    #[test]
    fn reach_matches_a_walk_on_chains_cycles_and_dangling_edges() {
        // A chain 0 -> 1 -> 2 -> 3.
        let chain = [vec![1], vec![2], vec![3], vec![]];
        check(&chain, &[3]);
        check(&chain, &[1]);
        check(&chain, &[0]);
        check(&chain, &[]);
        // A cycle 0 -> 1 -> 2 -> 0, a target 3 that enters it, and an
        // unrelated target 4.
        let cycle = [vec![1], vec![2], vec![0], vec![1], vec![]];
        check(&cycle, &[2]);
        check(&cycle, &[4]);
        check(&cycle, &[3]);
        // A self edge, a diamond, and an edge to an index past the end.
        let mixed = [vec![0, 1, 2], vec![3], vec![3, 9], vec![], vec![2]];
        check(&mixed, &[3]);
        check(&mixed, &[2]);
        check(&mixed, &[0, 4]);
    }

    #[test]
    fn reach_marks_every_target_that_reaches_an_owner() {
        let depends = [vec![1], vec![2], vec![], vec![0]];
        let reverse = reverse_edges(depends.len(), |index| {
            depends.get(index).map_or(&[][..], Vec::as_slice)
        });
        let bits = |owner: usize| {
            let reach = reach_from(&reverse, [owner]);
            (0..5)
                .map(|index| reach.contains(index))
                .collect::<Vec<_>>()
        };
        assert_eq!(bits(2), vec![true, true, true, true, false]);
        assert_eq!(bits(0), vec![true, false, false, true, false]);
        assert_eq!(bits(3), vec![false, false, false, true, false]);
    }

    #[test]
    fn target_set_spans_word_boundaries() {
        let mut set = super::TargetSet::new(130);
        for index in [0, 63, 64, 127, 129] {
            assert!(set.insert(index));
            assert!(!set.insert(index));
        }
        assert!(!set.insert(130));
        let members: Vec<usize> = (0..140).filter(|&index| set.contains(index)).collect();
        assert_eq!(members, vec![0, 63, 64, 127, 129]);
    }
}

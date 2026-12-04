//! Per-target keys for incremental generation (wave F3).
//!
//! A generator can reuse the output of a step from an earlier generation only
//! if every input of that output is unchanged. This module computes SHA-256
//! keys over the resolved generation result and the project model:
//!
//! - [`TargetResolveKey`]: one target, its directory chain, and the keys of
//!   every target that it depends on, transitively.
//! - [`GlobalLayoutKey`]: every fact that is not part of one target, for
//!   example the target set, the step shapes, install rules, and the cache.
//! - [`AuxFeaturesKey`]: the facts of features with cross-target rules
//!   (precompiled headers, unity builds, autogen, and Swift actions).
//!
//! The keys are conservative. A change that cannot change a step output can
//! still change a key. Then the generator renders the step again, and the
//! output stays correct. The keys encode common target and step inputs directly.
//! Other records use their `Debug` representation.

use std::collections::{HashMap, HashSet};
use std::fmt;

use wefti_base::BString;
use wefti_base::hash::Sha256Hasher;
use wefti_model::{DirId, Directory, GeneratorKind, ProjectModel, TargetId};

use crate::{BuildGraph, BuildStep, GenerationResult};

mod fingerprint;
/// Admission and dirty-target selection for single-config Ninja leaf updates.
pub mod leaf;

/// The version of the key layout. A change of a key input increments it.
pub const SCHEMA_VERSION: u32 = 3;

/// A SHA-256 digest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest(pub [u8; 32]);

/// The key of one target of a configuration graph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetResolveKey(pub [u8; 32]);

/// The key of the facts that no single target owns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlobalLayoutKey(pub [u8; 32]);

/// The key of the features that make rules across targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuxFeaturesKey(pub [u8; 32]);

/// The reason that incremental generation is not possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Fallback {
    /// The generator is not the single-configuration Ninja generator.
    #[error("the generator is not the single-configuration Ninja generator")]
    Generator,
    /// The result has more or less than one configuration graph.
    #[error("the result does not have exactly one configuration")]
    MultiConfig,
    /// The result has cross-configuration graphs.
    #[error("the result has cross-configuration graphs")]
    CrossConfig,
    /// The model has `cmake_instrumentation()` requests.
    #[error("the project uses cmake_instrumentation()")]
    Instrumentation,
    /// A target step index is not in the graph.
    #[error("a target refers to a step or target that is not in the graph")]
    InvalidGraph,
    /// The digest computation gave an invalid result.
    #[error("the digest computation gave an invalid result")]
    Digest,
}

impl Fallback {
    /// A short stable name for measurement output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generator => "generator",
            Self::MultiConfig => "multi-config",
            Self::CrossConfig => "cross-config",
            Self::Instrumentation => "instrumentation",
            Self::InvalidGraph => "invalid-graph",
            Self::Digest => "digest",
        }
    }
}

/// The key of one graph target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetKeyEntry {
    /// The graph target name.
    pub name: BString,
    /// The key of the target.
    pub key: TargetResolveKey,
}

/// The incremental generation keys of the single configuration of a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncrementalKeys {
    /// The key of the facts that no single target owns.
    pub global: GlobalLayoutKey,
    /// The key of the features that make rules across targets.
    pub aux: AuxFeaturesKey,
    /// The digest of the visible variables of all directories, in directory order.
    pub vars: Digest,
    /// One key for each graph target, in graph target order.
    pub targets: Vec<TargetKeyEntry>,
    /// One key for each graph step. `None` marks a step that no target owns.
    /// A step key combines the keys of all targets that own the step.
    pub steps: Vec<Option<Digest>>,
}

/// A SHA-256 sink for key input.
///
/// Each value has a length frame, so two different value sequences never give
/// the same hash input.
pub struct DigestSink {
    hasher: Sha256Hasher,
    debug_buffer: Vec<u8>,
}

impl fmt::Debug for DigestSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DigestSink")
    }
}

impl DigestSink {
    /// Start a sink. `domain` separates the keys of different kinds.
    #[must_use]
    pub fn new(domain: &[u8]) -> Self {
        let mut sink = Self {
            hasher: Sha256Hasher::new(),
            debug_buffer: Vec::new(),
        };
        sink.bytes(domain);
        sink
    }

    /// Add one byte string.
    pub fn bytes(&mut self, data: &[u8]) {
        self.u64(data.len() as u64);
        self.hasher.update(data);
    }

    /// Add one number.
    pub fn u64(&mut self, value: u64) {
        self.hasher.update(&value.to_le_bytes());
    }

    /// Add one flag.
    pub fn flag(&mut self, value: bool) {
        self.hasher.update(&[u8::from(value)]);
    }

    /// Add a digest.
    pub fn digest(&mut self, digest: &[u8; 32]) {
        self.hasher.update(digest);
    }

    /// Add the `Debug` text of `value`, followed by the length of the text.
    pub fn debug(&mut self, value: &dyn fmt::Debug) {
        let mut writer = DebugWriter {
            hasher: &mut self.hasher,
            buffer: &mut self.debug_buffer,
            written: 0,
        };
        let _ = fmt::write(&mut writer, format_args!("{value:?}"));
        let written = writer.written;
        self.hasher.update(&self.debug_buffer);
        self.debug_buffer.clear();
        self.u64(written);
    }

    /// Finish the hash.
    ///
    /// # Errors
    ///
    /// The raw SHA-256 implementation always returns a 32-byte digest.
    pub fn finish(self) -> Result<Digest, Fallback> {
        Ok(Digest(self.hasher.finalize_bytes()))
    }
}

struct DebugWriter<'h> {
    hasher: &'h mut Sha256Hasher,
    buffer: &'h mut Vec<u8>,
    written: u64,
}

impl fmt::Write for DebugWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        const BUFFER_BYTES: usize = 4096;
        if self.buffer.len().saturating_add(text.len()) > BUFFER_BYTES {
            self.hasher.update(self.buffer);
            self.buffer.clear();
        }
        if text.len() >= BUFFER_BYTES {
            self.hasher.update(text.as_bytes());
        } else {
            self.buffer.extend_from_slice(text.as_bytes());
        }
        self.written = self.written.saturating_add(text.len() as u64);
        Ok(())
    }
}

/// The name of the kind of `step`, and the link kind of a link step.
///
/// The generator reads these facts of a step when it renders a step of a
/// different target, so they are part of the global key.
fn step_shape(step: &BuildStep, sink: &mut DigestSink) {
    match step {
        BuildStep::Compile { .. } => sink.bytes(b"compile"),
        BuildStep::Scan { .. } => sink.bytes(b"scan"),
        BuildStep::Collate { .. } => sink.bytes(b"collate"),
        BuildStep::Link { step, .. } => {
            sink.bytes(b"link");
            sink.debug(&step.kind);
        }
        BuildStep::DeviceLink { .. } => sink.bytes(b"device-link"),
        BuildStep::Custom(_) => sink.bytes(b"custom"),
    }
}

/// Target properties of features that make rules across targets.
const AUX_TARGET_PROPERTIES: &[&[u8]] = &[
    b"UNITY_BUILD",
    b"UNITY_BUILD_MODE",
    b"UNITY_BUILD_BATCH_SIZE",
    b"UNITY_BUILD_CODE_BEFORE_INCLUDE",
    b"UNITY_BUILD_CODE_AFTER_INCLUDE",
    b"UNITY_BUILD_UNIQUE_ID",
    b"AUTOMOC",
    b"AUTOUIC",
    b"AUTORCC",
    b"AUTOGEN_BUILD_DIR",
    b"AUTOGEN_TARGET_DEPENDS",
    b"AUTOGEN_ORIGIN_DEPENDS",
    b"AUTOMOC_MOC_OPTIONS",
    b"AUTOUIC_OPTIONS",
    b"AUTORCC_OPTIONS",
    b"CXX_SCAN_FOR_MODULES",
    b"CXX_MODULE_STD",
    b"DISABLE_PRECOMPILE_HEADERS",
    b"PRECOMPILE_HEADERS_REUSE_FROM",
    b"PRECOMPILE_HEADERS",
];

/// Global properties that hold engine ledgers. They do not change a build file.
fn is_engine_ledger(name: &[u8]) -> bool {
    name.starts_with(b"_WEFTI_")
}

/// Compute the incremental generation keys of the single configuration of `result`.
///
/// # Errors
///
/// Returns the reason when incremental generation is not possible for this result.
pub fn compute_keys(
    model: &ProjectModel,
    result: &GenerationResult,
) -> Result<IncrementalKeys, Fallback> {
    if model.generator != Some(GeneratorKind::Ninja) {
        return Err(Fallback::Generator);
    }
    let [graph] = result.graphs.as_slice() else {
        return Err(Fallback::MultiConfig);
    };
    if result.configs.len() != 1 {
        return Err(Fallback::MultiConfig);
    }
    if !result.cross_graphs.is_empty() {
        return Err(Fallback::CrossConfig);
    }
    if !model.global.instrumentation.is_empty() {
        return Err(Fallback::Instrumentation);
    }
    let owners = step_owners(graph)?;
    let dirs = DirDigests::new(model)?;
    let own = (0..graph.targets.len())
        .map(|index| own_digest(model, graph, &dirs, index))
        .collect::<Result<Vec<_>, _>>()?;
    let edges = dependency_edges(model, result, graph);
    let keys = closure_keys(&edges, &own)?;
    let steps = owners
        .iter()
        .map(|owners| {
            if owners.is_empty() {
                return Ok(None);
            }
            let mut sink = DigestSink::new(b"wefti-f3-step");
            for &owner in owners {
                let key = keys.get(owner).ok_or(Fallback::InvalidGraph)?;
                sink.digest(&key.0);
            }
            sink.finish().map(Some)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let targets = graph
        .targets
        .iter()
        .zip(&keys)
        .map(|(target, key)| TargetKeyEntry {
            name: target.name.clone(),
            key: *key,
        })
        .collect();
    Ok(IncrementalKeys {
        global: global_key(model, result, graph, &owners)?,
        aux: aux_key(model, graph)?,
        vars: dirs.all_vars,
        targets,
        steps,
    })
}

/// For each step, the indices of the graph targets that own it, in target order.
fn step_owners(graph: &BuildGraph) -> Result<Vec<Vec<usize>>, Fallback> {
    let mut owners = vec![Vec::new(); graph.steps.len()];
    for (index, target) in graph.targets.iter().enumerate() {
        for &step in &target.steps {
            let slot = owners.get_mut(step).ok_or(Fallback::InvalidGraph)?;
            if slot.last() != Some(&index) {
                slot.push(index);
            }
        }
    }
    Ok(owners)
}

/// Directory digests: the own facts of each directory, chained with the parent chain.
struct DirDigests {
    chains: Vec<Digest>,
    all_vars: Digest,
}

impl DirDigests {
    fn new(model: &ProjectModel) -> Result<Self, Fallback> {
        let mut own = Vec::new();
        let mut parents = Vec::new();
        let mut all_vars = DigestSink::new(b"wefti-f3-vars");
        for (id, dir) in model.dirs() {
            if id.index() != own.len() {
                return Err(Fallback::InvalidGraph);
            }
            let vars = vars_digest(dir)?;
            all_vars.digest(&vars.0);
            own.push(directory_digest(dir, &vars)?);
            parents.push(dir.parent);
        }
        // A parent is created before its children, so one pass in id order
        // sees each parent chain first.
        let mut chains: Vec<Digest> = Vec::with_capacity(own.len());
        for (index, (digest, parent)) in own.iter().zip(&parents).enumerate() {
            let mut sink = DigestSink::new(b"wefti-f3-dir-chain");
            sink.digest(&digest.0);
            match parent {
                Some(parent) if parent.index() < index => {
                    let chain = chains.get(parent.index()).ok_or(Fallback::InvalidGraph)?;
                    sink.digest(&chain.0);
                }
                Some(_) => return Err(Fallback::InvalidGraph),
                None => sink.flag(false),
            }
            chains.push(sink.finish()?);
        }
        Ok(Self {
            chains,
            all_vars: all_vars.finish()?,
        })
    }

    fn chain(&self, dir: DirId) -> Result<&Digest, Fallback> {
        self.chains.get(dir.index()).ok_or(Fallback::InvalidGraph)
    }
}

fn vars_digest(dir: &Directory) -> Result<Digest, Fallback> {
    // The digest of the visible variables only, so that equal variables give an
    // equal key whatever the layers of the snapshot are.
    let mut sink = DigestSink::new(b"wefti-f3-dir-vars");
    sink.bytes(&dir.vars.visible_digest());
    sink.finish()
}

fn directory_digest(dir: &Directory, vars: &Digest) -> Result<Digest, Fallback> {
    let Directory {
        parent,
        children,
        install_position,
        source_dir,
        binary_dir,
        backtrace,
        props,
        usage,
        define_flags,
        source_groups,
        source_props,
        generated_sources,
        exclude_from_all,
        listfiles,
        final_policies,
        targets,
        local_targets,
        tests,
        discoveries,
        vars: _,
    } = dir;
    let mut sink = DigestSink::new(b"wefti-f3-dir");
    sink.debug(parent);
    sink.debug(children);
    sink.debug(install_position);
    sink.debug(source_dir);
    sink.debug(binary_dir);
    sink.backtrace(backtrace);
    sink.properties(props, None, |_| false);
    sink.usage(usage, &[]);
    sink.debug(define_flags);
    sink.debug(source_groups);
    sink.debug(source_props);
    sink.debug(generated_sources);
    sink.debug(exclude_from_all);
    sink.debug(listfiles);
    sink.debug(final_policies);
    sink.debug(targets);
    sink.debug(local_targets);
    sink.debug(tests);
    sink.debug(discoveries);
    sink.digest(&vars.0);
    sink.finish()
}

/// The digest of the facts of one graph target, without its dependencies.
fn own_digest(
    model: &ProjectModel,
    graph: &BuildGraph,
    dirs: &DirDigests,
    index: usize,
) -> Result<Digest, Fallback> {
    let target = graph.targets.get(index).ok_or(Fallback::InvalidGraph)?;
    let mut sink = DigestSink::new(b"wefti-f3-target");
    let crate::GraphTarget {
        name,
        steps,
        depends,
        in_all,
    } = target;
    sink.bytes(name);
    sink.flag(*in_all);
    sink.u64(depends.len() as u64);
    for &dep in depends {
        sink.u64(dep as u64);
    }
    match graph
        .target_ids
        .get(index)
        .and_then(|&id| model.target(id).map(|record| (id, record)))
    {
        Some((id, record)) => {
            sink.flag(true);
            sink.u64(id.index() as u64);
            sink.target(record, &[], |_| false);
            for &set in &record.file_sets {
                sink.debug(&model.file_set(set));
            }
            sink.digest(&dirs.chain(record.dir)?.0);
        }
        None => sink.flag(false),
    }
    sink.u64(steps.len() as u64);
    for &step in steps {
        let payload = graph.steps.get(step).ok_or(Fallback::InvalidGraph)?;
        sink.u64(step as u64);
        sink.build_step(payload);
        sink.optional_string(graph.compile_db_commands.get(&step));
    }
    sink.finish()
}

/// The dependency edges of each graph target.
///
/// The edges are the union of these dependencies:
///
/// - the build-order dependencies of the graph;
/// - the direct dependencies of the target depend graph and of the resolved
///   target;
/// - the link items and `add_dependencies()` entries of the model, which keep
///   the edges of a static library cycle that the build order breaks.
///
/// The model resolves each name from its lookup directory, so an `ALIAS` or a
/// directory-local imported target gives the edge to the real target. A
/// target outside the graph, such as an `INTERFACE` or `IMPORTED` target,
/// gives the edges of its own link items and dependencies, transitively.
fn dependency_edges(
    model: &ProjectModel,
    result: &GenerationResult,
    graph: &BuildGraph,
) -> Vec<Vec<usize>> {
    let count = graph.targets.len();
    let node_of: HashMap<TargetId, usize> = graph
        .target_ids
        .iter()
        .enumerate()
        .filter(|&(node, _)| node < count)
        .map(|(node, &id)| (id, node))
        .collect();
    let resolved: HashMap<TargetId, &[TargetId]> = result
        .targets
        .iter()
        .filter(|target| target.config == graph.config)
        .map(|target| (target.id, target.dependencies.as_slice()))
        .collect();
    // The targets that one target names directly: through link items,
    // `add_dependencies()`, and the resolved dependencies.
    let direct = |id: TargetId| -> Vec<TargetId> {
        let mut found: Vec<TargetId> = result
            .target_depends
            .direct_depends(id)
            .iter()
            .map(|depend| depend.target)
            .chain(
                resolved
                    .get(&id)
                    .copied()
                    .unwrap_or_default()
                    .iter()
                    .copied(),
            )
            .collect();
        if let Some(record) = model.target(id) {
            let links = record
                .usage
                .link_libraries
                .iter()
                .chain(&record.usage.interface_link_libraries)
                .flatten()
                .filter_map(|item| model.find_target(item.lookup_dir, &item.text.value));
            let utilities = record
                .utility_deps
                .iter()
                .filter_map(|dep| model.find_target(record.dir, &dep.value));
            found.extend(links.chain(utilities));
        }
        found
    };
    graph
        .targets
        .iter()
        .enumerate()
        .map(|(node, target)| {
            let mut edges: Vec<usize> = target
                .depends
                .iter()
                .copied()
                .filter(|&dep| dep < count)
                .collect();
            if let Some(&id) = graph.target_ids.get(node).filter(|_| node < count) {
                // Walk through the targets outside the graph. Each target is
                // visited once, so a cycle of such targets ends.
                let mut visited: HashSet<TargetId> = HashSet::from([id]);
                let mut pending = direct(id);
                while let Some(next) = pending.pop() {
                    if !visited.insert(next) {
                        continue;
                    }
                    match node_of.get(&next) {
                        Some(&dep) => edges.push(dep),
                        None => pending.extend(direct(next)),
                    }
                }
            }
            edges.retain(|&dep| dep != node);
            edges.sort_unstable();
            edges.dedup();
            edges
        })
        .collect()
}

/// Combine each own digest with the keys of the dependency closure.
///
/// The members of one strongly connected component (a dependency cycle) all
/// get the digests of all members, so each member depends on the others.
fn closure_keys(edges: &[Vec<usize>], own: &[Digest]) -> Result<Vec<TargetResolveKey>, Fallback> {
    let count = edges.len();
    if own.len() != count || edges.iter().flatten().any(|&dep| dep >= count) {
        return Err(Fallback::InvalidGraph);
    }
    let components =
        strongly_connected(count, |node| edges.get(node).map_or(&[][..], Vec::as_slice));
    let mut component_of = vec![usize::MAX; count];
    for (component, members) in components.iter().enumerate() {
        for &member in members {
            if let Some(slot) = component_of.get_mut(member) {
                *slot = component;
            }
        }
    }
    // Tarjan's algorithm gives each component after all components that it reaches.
    let mut component_keys: Vec<Digest> = Vec::with_capacity(components.len());
    for (component, members) in components.iter().enumerate() {
        let mut sink = DigestSink::new(b"wefti-f3-component");
        let mut sorted: Vec<usize> = members.clone();
        sorted.sort_unstable();
        let mut deps = Vec::new();
        for &member in &sorted {
            sink.digest(&own.get(member).ok_or(Fallback::InvalidGraph)?.0);
            for &dep in edges.get(member).ok_or(Fallback::InvalidGraph)? {
                let dep_component = *component_of.get(dep).ok_or(Fallback::InvalidGraph)?;
                if dep_component != component {
                    deps.push(dep_component);
                }
            }
        }
        deps.sort_unstable();
        deps.dedup();
        for dep in deps {
            if dep >= component {
                return Err(Fallback::InvalidGraph);
            }
            let key = component_keys.get(dep).ok_or(Fallback::InvalidGraph)?;
            sink.digest(&key.0);
        }
        component_keys.push(sink.finish()?);
    }
    (0..count)
        .map(|node| {
            let component = *component_of.get(node).ok_or(Fallback::InvalidGraph)?;
            let mut sink = DigestSink::new(b"wefti-f3-target-key");
            sink.digest(&own.get(node).ok_or(Fallback::InvalidGraph)?.0);
            sink.digest(
                &component_keys
                    .get(component)
                    .ok_or(Fallback::InvalidGraph)?
                    .0,
            );
            sink.finish().map(|digest| TargetResolveKey(digest.0))
        })
        .collect()
}

/// Return the strongly connected components of a graph with `count` nodes,
/// each component after the components that it reaches (iterative Tarjan).
fn strongly_connected<'d>(count: usize, edges: impl Fn(usize) -> &'d [usize]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let mut index_of = vec![UNSEEN; count];
    let mut low = vec![0_usize; count];
    let mut on_stack = vec![false; count];
    let mut stack = Vec::new();
    let mut components = Vec::new();
    let mut next = 0_usize;
    for root in 0..count {
        if index_of.get(root) != Some(&UNSEEN) {
            continue;
        }
        // Each frame is a node and the position of its next edge.
        let mut frames = vec![(root, 0_usize)];
        while let Some(&mut (node, ref mut edge)) = frames.last_mut() {
            if *edge == 0 && index_of.get(node) == Some(&UNSEEN) {
                if let (Some(index), Some(lowest), Some(marked)) = (
                    index_of.get_mut(node),
                    low.get_mut(node),
                    on_stack.get_mut(node),
                ) {
                    *index = next;
                    *lowest = next;
                    *marked = true;
                }
                next += 1;
                stack.push(node);
            }
            let targets = edges(node);
            if let Some(&dep) = targets.get(*edge) {
                *edge += 1;
                match index_of.get(dep).copied() {
                    Some(UNSEEN) => frames.push((dep, 0)),
                    Some(dep_index) if on_stack.get(dep).copied().unwrap_or(false) => {
                        if let Some(lowest) = low.get_mut(node) {
                            *lowest = (*lowest).min(dep_index);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            frames.pop();
            let node_low = low.get(node).copied().unwrap_or(0);
            if let Some(&(parent, _)) = frames.last()
                && let Some(parent_low) = low.get_mut(parent)
            {
                *parent_low = (*parent_low).min(node_low);
            }
            if index_of.get(node).copied() == Some(node_low) {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    if let Some(marked) = on_stack.get_mut(member) {
                        *marked = false;
                    }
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

/// The digest of every fact that no single target owns.
fn global_key(
    model: &ProjectModel,
    result: &GenerationResult,
    graph: &BuildGraph,
    owners: &[Vec<usize>],
) -> Result<GlobalLayoutKey, Fallback> {
    let mut sink = DigestSink::new(b"wefti-f3-global");
    sink.u64(u64::from(SCHEMA_VERSION));
    sink.bytes(env!("CARGO_PKG_VERSION").as_bytes());
    graph_layout(graph, owners, &mut sink);
    let GenerationResult {
        configs,
        // The generator fingerprints the graph that it builds from the targets.
        targets: _,
        graphs: _,
        cross_graphs,
        compile_inputs,
        install,
        install_targets,
        exports,
        file_generate_cycles,
        traced_sources,
        target_depends,
        metadata,
        provenance_entries,
        chains,
        resolved_model,
    } = result;
    sink.debug(configs);
    sink.debug(cross_graphs);
    sink.debug(compile_inputs);
    sink.debug(install);
    sink.debug(install_targets);
    sink.debug(exports);
    sink.debug(file_generate_cycles);
    sink.debug(traced_sources);
    sink.debug(target_depends);
    sink.debug(metadata);
    sink.debug(provenance_entries);
    sink.debug(chains);
    // The generator reads the configure model, not the prepared model. A
    // prepared model only marks that one exists.
    sink.flag(resolved_model.is_some());
    model_layout(model, graph, &mut sink);
    sink.finish().map(|digest| GlobalLayoutKey(digest.0))
}

fn graph_layout(graph: &BuildGraph, owners: &[Vec<usize>], sink: &mut DigestSink) {
    let BuildGraph {
        config,
        steps,
        targets,
        file_set_order,
        install_name_dirs,
        link_descriptions,
        link_depfiles,
        link_runtime_paths,
        native_custom_steps,
        custom_output_owners,
        custom_main_sources,
        custom_source_steps,
        command_utilities,
        byproduct_owners,
        target_ids,
        utility_steps,
        pch_details,
        pch_pdb_targets,
        pch_pdb_provider_outputs,
        compile_launchers,
        link_extra_outputs,
        link_event_byproducts,
        swift_output_file_maps,
        swift_actions,
        compile_db_commands,
        nmake_temp_file_markers,
        configure_inputs,
        link_target_items,
    } = graph;
    sink.debug(config);
    sink.u64(steps.len() as u64);
    for (index, step) in steps.iter().enumerate() {
        step_shape(step, sink);
        // A step without an owner is in no target key, so its payload is here.
        if owners.get(index).is_none_or(Vec::is_empty) {
            sink.debug(step);
            sink.debug(&compile_db_commands.get(&index));
        }
    }
    sink.u64(targets.len() as u64);
    for (index, target) in targets.iter().enumerate() {
        sink.debug(target);
        sink.debug(&target_ids.get(index));
    }
    sink.debug(file_set_order);
    sink.debug(install_name_dirs);
    sink.debug(link_descriptions);
    sink.debug(link_depfiles);
    sink.debug(link_runtime_paths);
    sink.debug(native_custom_steps);
    sink.debug(custom_output_owners);
    sink.debug(custom_main_sources);
    sink.debug(custom_source_steps);
    sink.debug(command_utilities);
    sink.debug(byproduct_owners);
    sink.debug(target_ids);
    sink.debug(utility_steps);
    sink.debug(pch_details);
    sink.debug(pch_pdb_targets);
    sink.debug(pch_pdb_provider_outputs);
    sink.debug(compile_launchers);
    sink.debug(link_extra_outputs);
    sink.debug(link_event_byproducts);
    sink.debug(swift_output_file_maps);
    sink.debug(swift_actions);
    sink.debug(nmake_temp_file_markers);
    sink.debug(configure_inputs);
    sink.debug(link_target_items);
}

/// The model facts that are not in a directory or target key.
///
/// The records of the targets outside the graph, such as `INTERFACE` and
/// `IMPORTED` targets, are here. A graph target can depend on them through a
/// link item, so a change of such a record changes every key.
fn model_layout(model: &ProjectModel, graph: &BuildGraph, sink: &mut DigestSink) {
    sink.debug(&model.generator);
    sink.debug(&model.generator_spec);
    for (name, entry) in model.cache.iter() {
        sink.bytes(name);
        sink.debug(entry);
    }
    sink.debug(&model.global.defined_props);
    for name in model.global.props.names() {
        if is_engine_ledger(&name) {
            continue;
        }
        sink.bytes(&name);
        sink.debug(&model.global.props.get(&name));
    }
    sink.debug(&model.installs);
    sink.debug(&model.runtime_dependency_installs);
    sink.debug(&model.unnamed_runtime_dependencies);
    sink.debug(&model.install_props);
    sink.debug(&model.exports);
    sink.debug(&model.build_exports);
    sink.debug(&model.export_xcframeworks);
    sink.debug(&model.export_dependencies);
    sink.debug(&model.package_lookups);
    sink.debug(&model.glob_checks);
    sink.debug(&model.property_prints);
    sink.debug(model.languages());
    for (id, command) in model.commands() {
        sink.debug(&id);
        sink.debug(command);
    }
    let graph_ids: HashSet<TargetId> = graph.target_ids.iter().copied().collect();
    for (id, record) in model.targets() {
        if graph_ids.contains(&id) {
            continue;
        }
        sink.debug(&id);
        sink.target(record, &[], |_| false);
        for &set in &record.file_sets {
            sink.debug(&model.file_set(set));
        }
    }
    for (id, _) in model.dirs() {
        for (test, entry) in model.dir_tests(id) {
            sink.debug(&test);
            sink.debug(entry);
        }
    }
}

/// The digest of the features that make rules across targets.
fn aux_key(model: &ProjectModel, graph: &BuildGraph) -> Result<AuxFeaturesKey, Fallback> {
    let mut sink = DigestSink::new(b"wefti-f3-aux");
    for (index, id) in graph.target_ids.iter().enumerate() {
        sink.u64(index as u64);
        let Some(record) = model.target(*id) else {
            sink.flag(false);
            continue;
        };
        sink.flag(true);
        for &name in AUX_TARGET_PROPERTIES {
            sink.debug(&record.props.get(name));
        }
    }
    sink.debug(&graph.pch_details);
    sink.debug(&graph.pch_pdb_targets);
    sink.debug(&graph.pch_pdb_provider_outputs);
    sink.debug(&graph.swift_actions);
    sink.debug(&graph.swift_output_file_maps);
    sink.finish().map(|digest| AuxFeaturesKey(digest.0))
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use std::path::Path;

    use wefti_genex::ConfigId;
    use wefti_host::PureHost;
    use wefti_model::{
        BT, DirId, GeneratorKind, ImportedVisibility, LinkItem, ProjectModel, Target, TargetKind,
        TargetOrigin, UsageField, UsageScope,
    };

    use super::{
        DigestSink, Fallback, IncrementalKeys, compute_keys, dependency_edges, strongly_connected,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Edit {
        None,
        Leaf,
        Interface,
        Directory,
        CycleMember,
    }

    fn link(name: &str, scope: UsageScope) -> LinkItem {
        LinkItem {
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
            text: BT::new(name.into(), Default::default()),
            lookup_dir: DirId::ROOT,
        }
    }

    /// A, B, C in the root (C links B, B links A publicly), D in `sub`, E in
    /// `sub/leaf`, and the cycle P <-> Q of static libraries in the root.
    fn project(edit: Edit) -> TestResult<(PureHost, ProjectModel)> {
        let host = PureHost::default();
        for file in ["a.c", "b.c", "c.c", "p.c", "q.c", "sub/d.c", "sub/leaf/e.c"] {
            host.seed_file(&Path::new("/work/src").join(file), b"int x;\n")?;
        }
        let mut model = ProjectModel::default();
        model.set_root_dirs("/work/src".into(), "/work/build".into());
        model.generator = Some(GeneratorKind::Ninja);
        for (name, value) in [
            ("CMAKE_HOST_SYSTEM_NAME", "Linux"),
            ("CMAKE_SYSTEM_NAME", "Linux"),
            ("CMAKE_C_COMPILER", "/usr/bin/cc"),
            ("CMAKE_C_COMPILER_ID", "GNU"),
            ("CMAKE_C_COMPILER_LOADED", "1"),
            ("CMAKE_C_OUTPUT_EXTENSION", ".o"),
            ("CMAKE_C_DEFINE_FLAG", "-D"),
            ("CMAKE_STATIC_LIBRARY_PREFIX", "lib"),
            ("CMAKE_STATIC_LIBRARY_SUFFIX", ".a"),
            (
                "CMAKE_C_COMPILE_OBJECT",
                "<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -o <OBJECT> -c <SOURCE>",
            ),
            (
                "CMAKE_C_LINK_EXECUTABLE",
                "<CMAKE_C_COMPILER> <OBJECTS> -o <TARGET> <LINK_LIBRARIES>",
            ),
            (
                "CMAKE_C_ARCHIVE_CREATE",
                "/usr/bin/ar qc <TARGET> <OBJECTS>",
            ),
        ] {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert(name.into(), value.into());
        }
        let vars = model.dir(DirId::ROOT).vars.clone();
        let sub = model.add_directory(
            DirId::ROOT,
            "/work/src/sub".into(),
            "/work/build/sub".into(),
            Default::default(),
        )?;
        let leaf = model.add_directory(
            sub,
            "/work/src/sub/leaf".into(),
            "/work/build/sub/leaf".into(),
            Default::default(),
        )?;
        for dir in [sub, leaf] {
            model.dir_mut(dir).vars = vars.clone();
        }
        if edit == Edit::Directory {
            model.dir_mut(sub).usage.push(
                UsageField::CompileDefinitions,
                BT::new("DIR_DEF=1".into(), Default::default()),
            );
        }
        let target = |name: &str, kind: TargetKind, dir: DirId, source: &str| {
            let mut target = Target::new(
                name.into(),
                kind,
                TargetOrigin::Normal,
                dir,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new(source.into(), Default::default()));
            target
        };
        let mut a = target("A", TargetKind::StaticLibrary, DirId::ROOT, "a.c");
        if edit == Edit::Interface {
            a.usage.push(
                UsageField::InterfaceCompileDefinitions,
                BT::new("BAR=2".into(), Default::default()),
            );
        }
        model.add_target(a)?;
        let mut b = target("B", TargetKind::StaticLibrary, DirId::ROOT, "b.c");
        b.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("A", UsageScope::Public));
        b.usage
            .interface_link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("A", UsageScope::Public));
        model.add_target(b)?;
        let mut c = target("C", TargetKind::Executable, DirId::ROOT, "c.c");
        c.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("B", UsageScope::Private));
        model.add_target(c)?;
        model.add_target(target("D", TargetKind::StaticLibrary, sub, "d.c"))?;
        let mut e = target("E", TargetKind::StaticLibrary, leaf, "e.c");
        if edit == Edit::Leaf {
            e.usage.push(
                UsageField::CompileDefinitions,
                BT::new("FOO=1".into(), Default::default()),
            );
        }
        model.add_target(e)?;
        let mut p = target("P", TargetKind::StaticLibrary, DirId::ROOT, "p.c");
        p.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("Q", UsageScope::Private));
        if edit == Edit::CycleMember {
            p.usage.push(
                UsageField::CompileDefinitions,
                BT::new("CYCLE=1".into(), Default::default()),
            );
        }
        model.add_target(p)?;
        let mut q = target("Q", TargetKind::StaticLibrary, DirId::ROOT, "q.c");
        q.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("P", UsageScope::Private));
        model.add_target(q)?;
        Ok((host, model))
    }

    fn keys(edit: Edit) -> TestResult<IncrementalKeys> {
        let (host, model) = project(edit)?;
        let result = crate::resolve(&model, &host, &[])?;
        Ok(compute_keys(&model, &result).map_err(Fallback::as_str)?)
    }

    fn changed(old: &IncrementalKeys, new: &IncrementalKeys) -> Vec<String> {
        old.targets
            .iter()
            .zip(&new.targets)
            .filter(|(old, new)| old.key != new.key)
            .map(|(_, new)| new.name.to_string())
            .collect()
    }

    /// The model edges resolve an `ALIAS` name to the real target, and walk
    /// through an imported `INTERFACE` target outside the graph. The build
    /// order edges are removed, so only the model edges remain.
    #[test]
    fn model_edges_follow_aliases_and_targets_outside_the_graph() -> TestResult {
        let (host, mut model) = project(Edit::None)?;
        let a = model.find_target(DirId::ROOT, b"A").ok_or("no A")?;
        model.add_alias(DirId::ROOT, "ns::A".into(), a)?;
        let mut bridge = Target::new(
            "Bridge".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Imported(ImportedVisibility::Global),
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        bridge
            .usage
            .interface_link_libraries
            .get_or_insert_with(Vec::new)
            .push(link("ns::A", UsageScope::Interface));
        model.add_target(bridge)?;
        for (name, linked) in [("X", "ns::A"), ("Y", "Bridge")] {
            let mut target = Target::new(
                name.into(),
                TargetKind::StaticLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new("c.c".into(), Default::default()));
            target
                .usage
                .link_libraries
                .get_or_insert_with(Vec::new)
                .push(link(linked, UsageScope::Private));
            model.add_target(target)?;
        }
        let mut result = crate::resolve(&model, &host, &[])?;
        result.target_depends = Default::default();
        for target in &mut result.targets {
            target.dependencies.clear();
        }
        let mut graph = result.graphs.first().cloned().ok_or("no graph")?;
        for target in &mut graph.targets {
            target.depends.clear();
        }
        let node = |name: &str| {
            graph
                .targets
                .iter()
                .position(|target| target.name == name)
                .ok_or(format!("no graph target {name}"))
        };
        assert!(
            !graph.targets.iter().any(|target| target.name == "Bridge"),
            "the imported target is outside the graph"
        );
        let edges = dependency_edges(&model, &result, &graph);
        let a_node = node("A")?;
        for name in ["X", "Y"] {
            let deps = edges.get(node(name)?).ok_or("no edges")?;
            assert!(deps.contains(&a_node), "{name}: {deps:?}");
        }
        Ok(())
    }

    #[test]
    fn keys_are_deterministic() -> TestResult {
        assert_eq!(keys(Edit::None)?, keys(Edit::None)?);
        Ok(())
    }

    #[test]
    fn leaf_definition_changes_only_the_leaf_key() -> TestResult {
        let base = keys(Edit::None)?;
        let edited = keys(Edit::Leaf)?;
        assert_eq!(changed(&base, &edited), ["E"]);
        assert_eq!(base.global, edited.global);
        assert_eq!(base.aux, edited.aux);
        Ok(())
    }

    #[test]
    fn interface_definition_changes_the_consumer_keys() -> TestResult {
        let base = keys(Edit::None)?;
        let edited = keys(Edit::Interface)?;
        assert_eq!(changed(&base, &edited), ["A", "B", "C"]);
        assert_eq!(base.global, edited.global);
        Ok(())
    }

    #[test]
    fn directory_definition_changes_the_directory_subtree() -> TestResult {
        let base = keys(Edit::None)?;
        let edited = keys(Edit::Directory)?;
        assert_eq!(changed(&base, &edited), ["D", "E"]);
        Ok(())
    }

    #[test]
    fn a_cycle_member_change_changes_every_member() -> TestResult {
        let base = keys(Edit::None)?;
        let edited = keys(Edit::CycleMember)?;
        assert_eq!(changed(&base, &edited), ["P", "Q"]);
        Ok(())
    }

    #[test]
    fn a_step_key_follows_its_owner_keys() -> TestResult {
        let base = keys(Edit::None)?;
        let edited = keys(Edit::Leaf)?;
        assert_eq!(base.steps.len(), edited.steps.len());
        let differ = base
            .steps
            .iter()
            .zip(&edited.steps)
            .filter(|(old, new)| old != new)
            .count();
        // E has one compile step and one archive step.
        assert_eq!(differ, 2);
        Ok(())
    }

    #[test]
    fn other_generators_and_configurations_fall_back() -> TestResult {
        let (host, mut model) = project(Edit::None)?;
        let result = crate::resolve(&model, &host, &[])?;
        model.generator = Some(GeneratorKind::UnixMakefiles);
        assert_eq!(compute_keys(&model, &result), Err(Fallback::Generator));
        model.generator = Some(GeneratorKind::Ninja);
        let multi = crate::resolve(
            &model,
            &host,
            &[ConfigId("Debug".into()), ConfigId("Release".into())],
        )?;
        assert_eq!(compute_keys(&model, &multi), Err(Fallback::MultiConfig));
        Ok(())
    }

    #[test]
    fn sink_frames_each_value() -> TestResult {
        let digest = |parts: &[&[u8]]| {
            let mut sink = DigestSink::new(b"test");
            for part in parts {
                sink.bytes(part);
            }
            sink.finish()
        };
        assert_ne!(digest(&[b"ab", b"c"])?, digest(&[b"a", b"bc"])?);
        assert_eq!(digest(&[b"ab"])?, digest(&[b"ab"])?);
        Ok(())
    }

    #[test]
    fn components_come_after_the_components_that_they_reach() {
        // 0 -> 1 -> 2 -> 1, 3 -> 0, 4 alone.
        let edges: [&[usize]; 5] = [&[1], &[2], &[1], &[0], &[]];
        let components = strongly_connected(5, |node| edges.get(node).copied().unwrap_or(&[]));
        let position = |node: usize| {
            components
                .iter()
                .position(|members| members.contains(&node))
                .unwrap_or_else(|| panic!("node {node} has no component"))
        };
        assert_eq!(components.len(), 4);
        assert_eq!(position(1), position(2));
        assert!(position(1) < position(0));
        assert!(position(0) < position(3));
    }
}

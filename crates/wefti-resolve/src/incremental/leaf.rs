//! Partial resolution of compile definitions for single-configuration Ninja.

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;
use wefti_base::{
    BString,
    list::{Empty, split},
    truth,
};
use wefti_genex::{ConfigId, EvalContext};
use wefti_host::Host;
use wefti_model::{DirId, GeneratorKind, ProjectModel, TargetId, TargetKind, UsageField};

use crate::{
    BuildGraph, CompileDbSelection, ResolveError, incremental::DigestSink, lower,
    sources::SourcePaths, target::resolve_target, usage::UsageResolver,
};

/// A target's inputs. The last two digests cover values that can affect consumers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetInputs {
    /// Inputs that must stay fixed during a partial configure.
    pub layout: [u8; 32],
    /// Private compile definitions.
    pub private: [u8; 32],
    /// Interface compile definitions.
    pub interface: [u8; 32],
    /// User properties named by a compile definition expression.
    pub properties: [u8; 32],
}

/// The relations used to select targets for partial resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// Targets in model order.
    pub targets: Vec<TargetInputs>,
    /// Direct reverse link relations.
    pub links: Vec<Vec<usize>>,
    /// Direct reverse property reference relations.
    pub references: Vec<Vec<usize>>,
}

const DEFINITIONS: [UsageField; 2] = [
    UsageField::CompileDefinitions,
    UsageField::InterfaceCompileDefinitions,
];

fn has_genex(value: &[u8]) -> bool {
    value.windows(2).any(|window| window == b"$<")
}

fn plain_definition(value: &[u8]) -> bool {
    value
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_=.-+; ".contains(byte))
}

fn property_reference(value: &[u8]) -> Option<(&[u8], &[u8])> {
    let value = value
        .strip_prefix(b"$<TARGET_PROPERTY:")?
        .strip_suffix(b">")?;
    let split = value.iter().position(|&byte| byte == b',')?;
    let (target, property) = value.split_at_checked(split)?;
    let property = property.get(1..)?;
    if target.is_empty()
        || property.is_empty()
        || !property
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
    {
        return None;
    }
    Some((target, property))
}

fn user_property(name: &[u8], config: &ConfigId) -> bool {
    const RESERVED: &[&[u8]] = &[
        b"_",
        b"C_",
        b"CXX_",
        b"CMAKE_",
        b"INTERFACE_",
        b"IMPORTED_",
        b"COMPATIBLE_",
        b"MAP_",
        b"LINK_LIBRARY_OVERRIDE_",
    ];
    if RESERVED.iter().any(|prefix| name.starts_with(prefix))
        || UsageResolver::is_builtin_target_property(name)
        || matches!(
            name,
            b"UNDEFINED_PROPERTIES" | b"LINK_LIBRARIES_ONLY_TARGETS"
        )
    {
        return false;
    }
    // A configured built-in name such as OUTPUT_NAME_DEBUG is also reserved.
    let upper = config.0.to_ascii_uppercase();
    if !upper.is_empty()
        && name
            .strip_prefix(upper.as_slice())
            .is_some_and(|rest| rest.starts_with(b"_"))
    {
        return false;
    }
    let suffix = [b"_", upper.as_slice()].concat();
    name.strip_suffix(suffix.as_slice()).is_none_or(|base| {
        !UsageResolver::is_builtin_target_property(&[base, b"_CONFIG"].concat())
            && !UsageResolver::is_builtin_target_property(base)
    })
}

fn fixed_props(props: &wefti_model::PropertyMap) -> bool {
    props
        .names()
        .into_iter()
        .all(|name| props.get(&name).is_none_or(|value| !has_genex(value)))
}

/// Inspect a model for the compile-definition fast path.
///
/// A change to a compile definition is local to C and C++ compile commands when
/// no other generator feature evaluates the definition. Unsupported features
/// and ambiguous target references require the full pipeline.
pub fn snapshot(model: &ProjectModel, config: &ConfigId) -> Option<Snapshot> {
    if model.generator != Some(GeneratorKind::Ninja)
        || model.commands().next().is_some()
        || !model.installs.is_empty()
        || !model.build_exports.is_empty()
        || !model.exports.is_empty()
        || !model.runtime_dependency_installs.is_empty()
        || !model.glob_checks.is_empty()
        || !model.global.instrumentation.is_empty()
        || model
            .global
            .props
            .get(b"_WEFTI_FILE_GENERATE_COUNT")
            .is_some()
        || !fixed_props(&model.global.props)
    {
        return None;
    }
    let on = |dir, name| {
        model
            .definition(dir, name)
            .is_some_and(|value| truth::is_on(value))
    };
    for (id, dir) in model.dirs() {
        if !dir.tests.is_empty()
            || !dir.discoveries.is_empty()
            || !dir.source_props.is_empty()
            || !dir.generated_sources.is_empty()
            || !fixed_props(&dir.props)
            || dir
                .usage
                .fields
                .values()
                .flatten()
                .any(|item| has_genex(&item.value))
            || [
                &dir.usage.link_libraries,
                &dir.usage.interface_link_libraries,
            ]
            .into_iter()
            .flatten()
            .flatten()
            .any(|item| has_genex(&item.text.value))
            || [
                b"CMAKE_NINJA_FORCE_RESPONSE_FILE".as_slice(),
                b"CMAKE_EXPORT_COMPILE_COMMANDS",
                b"CMAKE_DEBUG_TARGET_PROPERTIES",
                b"CMAKE_LINK_WHAT_YOU_USE",
            ]
            .iter()
            .any(|name| on(id, name))
            || model
                .definition(id, b"CMAKE_NINJA_OUTPUT_PATH_PREFIX")
                .is_some_and(|value| !value.is_empty())
        {
            return None;
        }
    }
    let count = model.targets().count();
    let mut links = vec![Vec::new(); count];
    let mut references = vec![Vec::new(); count];
    let mut observed: HashMap<_, HashSet<BString>> = HashMap::new();
    for (id, target) in model.targets() {
        if !matches!(
            target.kind,
            TargetKind::StaticLibrary | TargetKind::Executable | TargetKind::InterfaceLibrary
        ) || target.is_imported()
            || !target.file_sets.is_empty()
            || !target.event_commands.is_empty()
            || !target.utility_deps.is_empty()
            || target.sources.iter().any(|source| has_genex(&source.value))
            || !fixed_props(&target.props)
            || target.props.names().iter().any(|name| {
                let name = name.as_slice();
                [
                    b"COMPATIBLE_INTERFACE_".as_slice(),
                    b"TRANSITIVE_",
                    b"INTERFACE_LINK_LIBRARIES_DIRECT",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            })
            || [
                b"AUTOMOC".as_slice(),
                b"AUTOUIC",
                b"AUTORCC",
                b"UNITY_BUILD",
                b"CXX_SCAN_FOR_MODULES",
                b"EXPORT_COMPILE_COMMANDS",
            ]
            .iter()
            .any(|name| {
                target
                    .props
                    .get(name)
                    .is_some_and(|value| truth::is_on(value))
            })
            || [
                b"PRECOMPILE_HEADERS".as_slice(),
                b"PRECOMPILE_HEADERS_REUSE_FROM",
                b"C_COMPILER_LAUNCHER",
                b"CXX_COMPILER_LAUNCHER",
            ]
            .iter()
            .any(|name| {
                target
                    .props
                    .get(name)
                    .is_some_and(|value| !value.is_empty())
            })
        {
            return None;
        }
        for list in [
            &target.usage.link_libraries,
            &target.usage.interface_link_libraries,
        ]
        .into_iter()
        .flatten()
        {
            for item in list {
                if has_genex(&item.text.value) {
                    // A static library can publish its private link as LINK_ONLY.
                    let value = item
                        .text
                        .value
                        .strip_prefix(b"$<LINK_ONLY:")?
                        .strip_suffix(b">")?;
                    if has_genex(value) {
                        return None;
                    }
                }
                let text = item
                    .text
                    .value
                    .strip_prefix(b"$<LINK_ONLY:")
                    .and_then(|value| value.strip_suffix(b">"))
                    .unwrap_or(&item.text.value);
                for name in split(text, Empty::Drop) {
                    if let Some(dep) = model.find_target(item.lookup_dir, &name) {
                        links.get_mut(dep.index())?.push(id.index());
                    }
                }
            }
        }
        for (field, entries) in &target.usage.fields {
            for entry in entries {
                if DEFINITIONS.contains(field) {
                    if plain_definition(&entry.value) {
                        continue;
                    }
                    let (name, property) = property_reference(&entry.value)?;
                    if !user_property(property, config) {
                        return None;
                    }
                    let referenced = model.find_target(target.dir, name)?;
                    let record = model.target(referenced)?;
                    if record
                        .props
                        .get(property)
                        .is_some_and(|value| !plain_definition(value))
                    {
                        return None;
                    }
                    references.get_mut(referenced.index())?.push(id.index());
                    observed
                        .entry(referenced)
                        .or_default()
                        .insert(property.into());
                } else if has_genex(&entry.value) {
                    return None;
                }
            }
        }
    }
    let mut targets = Vec::with_capacity(count);
    for (id, target) in model.targets() {
        if id.index() != targets.len() {
            return None;
        }
        let mut properties = DigestSink::new(b"leaf-properties");
        let mut layout = DigestSink::new(b"leaf-target-layout");
        let observed = observed.get(&id);
        layout.target(target, &DEFINITIONS, |name| {
            observed.is_some_and(|names| names.contains(name))
        });
        if let Some(names) = observed {
            let mut names: Vec<_> = names.iter().collect();
            names.sort_unstable();
            for name in names {
                properties.bytes(name);
                properties.optional_string(target.props.get(name));
            }
        }
        let hash_definitions = |field| {
            let mut digest = DigestSink::new(b"leaf-definitions");
            for entry in target.usage.entries(field) {
                digest.bytes(&entry.value);
            }
            digest.finish().ok().map(|digest| digest.0)
        };
        targets.push(TargetInputs {
            layout: layout.finish().ok()?.0,
            private: hash_definitions(DEFINITIONS[0])?,
            interface: hash_definitions(DEFINITIONS[1])?,
            properties: properties.finish().ok()?.0,
        });
    }
    Some(Snapshot {
        targets,
        links,
        references,
    })
}

impl Snapshot {
    /// Return the targets to re-resolve, in model order.
    ///
    /// A private definition affects only its owner. An interface change follows
    /// all link consumers. A user property change follows its named readers and
    /// each reader's link consumers because the reader can publish the result.
    pub fn dirty(&self, old: &Self, model: &ProjectModel) -> Option<Vec<TargetId>> {
        if self.targets.len() != old.targets.len() {
            return None;
        }
        let mut dirty = vec![false; self.targets.len()];
        let mut propagate = Vec::new();
        for (id, target) in model.targets() {
            let (new, prior) = (self.targets.get(id.index())?, old.targets.get(id.index())?);
            if new.layout != prior.layout {
                return None;
            }
            if new == prior {
                continue;
            }
            if target.dir == DirId::ROOT || !model.dir(target.dir).children.is_empty() {
                return None;
            }
            *dirty.get_mut(id.index())? = true;
            if new.interface != prior.interface {
                propagate.push(id.index());
            }
            if new.properties != prior.properties {
                propagate.extend(self.references.get(id.index())?);
                propagate.extend(old.references.get(id.index())?);
            }
        }
        let mut visited = HashSet::new();
        // Named references read literal user properties. Only the property's
        // own change seeds those readers. Definition changes flow over links.
        while let Some(target) = propagate.pop() {
            if visited.insert(target) {
                *dirty.get_mut(target)? = true;
                propagate.extend(self.links.get(target)?);
                propagate.extend(old.links.get(target)?);
            }
        }
        let dirty: Vec<_> = model
            .targets()
            .filter_map(|(id, _)| {
                dirty
                    .get(id.index())
                    .copied()
                    .unwrap_or(false)
                    .then_some(id)
            })
            .collect();
        (!dirty.is_empty() && dirty.len() <= 16).then_some(dirty)
    }
}

/// Resolve and lower the compile actions of the selected targets.
///
/// # Errors
///
/// Returns a resolver error if any target cannot be lowered.
pub fn resolve_compiles(
    model: &ProjectModel,
    host: &dyn Host,
    config: &ConfigId,
    dirty: &[TargetId],
    lower_timing: &dyn Fn(std::time::Duration, std::time::Duration),
) -> Result<BuildGraph, ResolveError> {
    let mut paths = SourcePaths::new(host);
    paths.index_source_records(model);
    let ctx = EvalContext {
        config: config.clone(),
        ..EvalContext::default()
    };
    let mut usage = UsageResolver::with_source_paths(model, &paths);
    let mut facts = Vec::with_capacity(dirty.len());
    let mut inputs = IndexMap::new();
    for &id in dirty {
        let target = model
            .target(id)
            .ok_or_else(|| ResolveError::Message("Missing leaf target.".into()))?;
        let (target, target_inputs) = resolve_target(model, &paths, &mut usage, id, target, &ctx)?;
        inputs.insert(id, target_inputs);
        facts.push(target);
    }
    let start = host.monotonic();
    let result = lower::lower_with_inputs_workers(
        model,
        &facts,
        config,
        &inputs,
        &IndexMap::new(),
        &mut usage,
        (&mut lower::IdeLowering::default(), None),
        &mut BTreeMap::new(),
        (None, None),
        None,
        &CompileDbSelection::None,
        Some(1),
    );
    lower_timing(start, host.monotonic());
    result
}

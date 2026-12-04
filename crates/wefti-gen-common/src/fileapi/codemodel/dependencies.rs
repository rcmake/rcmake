//! Direct target dependencies in a codemodel reply.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;

use wefti_base::{BString, list, path_lex::Lexical, truth::is_on};
use wefti_diag::Backtrace;
use wefti_genex::{EvalContext, UsageTraversal};
use wefti_model::{DirId, ProjectModel, Target, TargetId, TargetKind};
use wefti_resolve::target_depends::is_reserved_target;
use wefti_resolve::usage::UsageResolver;

use crate::GenError;

use super::super::{Members, Object, Value, members};
use super::{FileApi, backtraces::Backtraces, optional_array, targets::TargetRef};

#[allow(clippy::too_many_arguments)]
pub(super) fn write(
    api: &FileApi<'_, '_>,
    reference: &TargetRef<'_>,
    targets: &BTreeMap<TargetId, TargetRef<'_>>,
    raw: &Target,
    zero_check: Option<String>,
    usage: &mut UsageResolver<'_>,
    graph: &mut Backtraces<'_>,
    body: &mut Members,
) -> Result<(), GenError> {
    let model = api.model;
    let target_depends = &api.result.target_depends;
    let target = reference.target;
    let mut context = EvalContext {
        config: target.config.clone(),
        link_language: target.link.as_ref().map(|link| link.language.clone()),
        ..EvalContext::default()
    };
    let id_value = |id| {
        targets
            .get(&id)
            .map(|entry| Value::string(entry.id.as_str()))
    };
    let use_depend_graph = !target_depends.targets().is_empty();
    let emit_dependencies = !reference.abstract_target && !raw.is_imported();
    let dep_backtraces = super::targets::dependency_backtraces(model, raw);
    let mut dependencies: IndexMap<TargetId, (&str, Option<Backtrace>)> = if emit_dependencies {
        if use_depend_graph {
            target_depends
                .direct_depends(target.id)
                .iter()
                .filter_map(|dep| {
                    targets
                        .get(&dep.target)
                        .filter(|entry| !entry.abstract_target)
                        .map(|entry| {
                            (
                                dep.target,
                                (
                                    entry.id.as_str(),
                                    (!dep.backtrace.is_empty()).then(|| dep.backtrace.clone()),
                                ),
                            )
                        })
                })
                .collect()
        } else {
            target
                .dependencies
                .iter()
                .filter_map(|&id| {
                    targets
                        .get(&id)
                        .filter(|entry| !entry.abstract_target)
                        .map(|entry| {
                            (
                                id,
                                (
                                    entry.id.as_str(),
                                    dep_backtraces.get(&id).map(|trace| (*trace).clone()),
                                ),
                            )
                        })
                })
                .collect()
        }
    } else {
        IndexMap::new()
    };
    let mut link_fields = Vec::with_capacity(4);
    for (field, interface, traversal) in [
        ("linkLibraries", false, UsageTraversal::Link),
        ("interfaceLinkLibraries", true, UsageTraversal::Link),
        ("compileDependencies", false, UsageTraversal::Compile),
        (
            "interfaceCompileDependencies",
            true,
            UsageTraversal::Compile,
        ),
    ] {
        if interface
            && raw.kind == TargetKind::Executable
            && !raw
                .props
                .get(b"ENABLE_EXPORTS")
                .is_some_and(|value| is_on(value))
        {
            continue;
        }
        context.traversal = traversal;
        let items = usage
            .direct_link_items(target.id, interface, &context)
            .map_err(|error| GenError::Invalid(error.to_string().into()))?;
        if !interface && emit_dependencies && !use_depend_graph {
            for item in items.iter() {
                for id in item.targets() {
                    if let Some((_, trace)) = dependencies.get_mut(&id)
                        && trace.is_none()
                    {
                        *trace = Some(item.text.backtrace.clone());
                    }
                }
            }
        }
        link_fields.push((field, traversal, items));
    }

    // `cmFileAPICodemodel` `Target::Dump` writes `dependencies` before the link
    // and compile dependency fields, so it adds those backtraces to the graph
    // first. CMake orders the dependency set by `cmGeneratorTarget` address,
    // which follows the order in which CMake creates the generator targets:
    // directory by directory, and targets in definition order in each one.
    if emit_dependencies {
        dependencies.sort_by_cached_key(|id, _| creation_order(model, *id));
        // The Xcode and Visual Studio generators make every target except
        // `ZERO_CHECK` depend on `ZERO_CHECK`, without a backtrace.
        let zero_check = zero_check.map(|id| Object(members([("id", Value::string(id))])));
        optional_array(
            body,
            "dependencies",
            zero_check
                .into_iter()
                .chain(dependencies.into_values().map(|(id, trace)| {
                    let mut entry = members([("id", Value::string(id))]);
                    if let Some(trace) = trace {
                        graph.tag(&mut entry, &trace);
                    }
                    Object(entry)
                })),
        );
    }

    let mut external_objects = None;
    for (field, traversal, items) in link_fields {
        optional_array(
            body,
            field,
            items.iter().filter_map(|item| {
                // CMake reports a linked external object in `Objects`, not in
                // `Libraries` (`cmGeneratorTarget::ComputeLinkImplementationLibraries`).
                // The full path check is `cmSystemTools::FileIsFullPath`, so a
                // leading `/` is a full path also on Windows.
                if item.targets().next().is_none()
                    && wefti_resolve::file_is_full_path(&item.text.value)
                    && external_objects
                        .get_or_insert_with(|| known_external_objects(api, raw, targets))
                        .contains(&Lexical::new(&item.text.value).normalize())
                {
                    return None;
                }
                let mut value = if let Some(id) = item.targets().next().and_then(id_value) {
                    members([("id", id)])
                } else if traversal == UsageTraversal::Link {
                    members([("fragment", Value::string(item.text.value.clone()))])
                } else {
                    return None;
                };
                if let Some(provider) = item.injected_by.and_then(id_value) {
                    value.insert("fromDependency".into(), Object(members([("id", provider)])));
                }
                graph.tag(&mut value, &item.text.backtrace);
                Some(Object(value))
            }),
        );
    }

    let mut object_dependencies = BTreeMap::<&str, (TargetId, &Backtrace)>::new();
    for entry in &raw.sources {
        for source in list::split(&entry.value, list::Empty::Drop) {
            let Some(name) = source
                .strip_prefix(b"$<TARGET_OBJECTS:")
                .and_then(|name| name.strip_suffix(b">"))
            else {
                continue;
            };
            if let Some(id) = model.find_target(raw.dir, name)
                && let Some(target_ref) = targets.get(&id)
            {
                object_dependencies
                    .entry(target_ref.id.as_str())
                    .or_insert((id, &entry.backtrace));
            }
        }
    }
    optional_array(
        body,
        "objectDependencies",
        object_dependencies
            .iter()
            .filter_map(|(&id, (_, trace))| tagged_dependency(Value::string(id), trace, graph)),
    );

    let mut ordered = IndexMap::<(&str, bool), (CreationOrder, Option<&Backtrace>)>::new();
    if use_depend_graph {
        for item in target_depends.order_dependencies(model, target.id) {
            if let Some(target_ref) = targets.get(&item.target) {
                ordered
                    .entry((target_ref.id.as_str(), item.cross))
                    .or_insert((
                        creation_order(model, item.target),
                        (!item.backtrace.is_empty()).then_some(&item.backtrace),
                    ));
            }
        }
    } else {
        for entry in &raw.utility_deps {
            if is_reserved_target(&entry.value) {
                continue;
            }
            if let Some(id) = model.find_target(raw.dir, &entry.value)
                && !model
                    .target(id)
                    .is_some_and(|dep| is_reserved_target(&dep.name))
                && let Some(target_ref) = targets.get(&id)
            {
                ordered
                    .entry((target_ref.id.as_str(), false))
                    .or_insert((creation_order(model, id), Some(&entry.backtrace)));
            }
        }
        for (&name, &(id, _)) in &object_dependencies {
            if !model
                .target(id)
                .is_some_and(|dep| is_reserved_target(&dep.name))
            {
                ordered
                    .entry((name, false))
                    .or_insert((creation_order(model, id), None));
            }
        }
    }
    // `GetUtilityItems` is a set ordered by generator target, then by the
    // cross-configuration flag.
    let mut ordered: Vec<_> = ordered.into_iter().collect();
    wefti_base::sort::sort_by_key_dyn(&mut ordered, |((_, cross), (order, _))| (*order, *cross));
    optional_array(
        body,
        "orderDependencies",
        ordered
            .into_iter()
            .filter_map(|((id, _), (_, trace))| match trace {
                Some(trace) => tagged_dependency(Value::string(id), trace, graph),
                None => Some(Object(members([("id", Value::string(id))]))),
            }),
    );
    Ok(())
}

/// Position of a generator target in CMake's creation order:
/// (normal target, directory, target).
type CreationOrder = (bool, usize, usize);

/// Return the position of the generator target of `id` in CMake's creation order.
///
/// `cmGlobalGenerator::CreateGeneratorTargets` first creates the imported
/// targets of all directories, then the other targets directory by directory.
fn creation_order(model: &ProjectModel, id: TargetId) -> CreationOrder {
    model
        .target(id)
        .map_or((true, usize::MAX, id.index()), |target| {
            (!target.is_imported(), target.dir.index(), id.index())
        })
}

/// Full paths of the files that CMake knows as external objects for a target
/// in the directory of `raw`: compiled target objects (`$<TARGET_OBJECTS>`,
/// including PCH objects) and directory sources marked `EXTERNAL_OBJECT` (or
/// defaulting on for `.o`, `.obj`, `.lo` when `EXTERNAL_OBJECT` is unset).
fn known_external_objects(
    api: &FileApi<'_, '_>,
    raw: &Target,
    targets: &BTreeMap<TargetId, TargetRef<'_>>,
) -> BTreeSet<BString> {
    let build = Lexical::new(&api.model.dir(DirId::ROOT).binary_dir);
    let objects = targets
        .values()
        .filter(|entry| {
            matches!(
                entry.target.metadata.kind,
                TargetKind::Executable
                    | TargetKind::StaticLibrary
                    | TargetKind::SharedLibrary
                    | TargetKind::ModuleLibrary
                    | TargetKind::ObjectLibrary
            )
        })
        .flat_map(|entry| {
            api.pch_objects(entry.target)
                .into_iter()
                .chain(entry.target.compile_units.iter().map(|unit| &unit.object))
        })
        .map(|object| build.append(object));
    let sources = api
        .model
        .dir(raw.dir)
        .source_props
        .iter()
        .filter(|(path, props)| {
            props.get(b"EXTERNAL_OBJECT").map_or_else(
                || {
                    matches!(
                        Lexical::new(path.as_slice()).stem_extension(true).1,
                        b".o" | b".obj" | b".lo"
                    )
                },
                |value| is_on(value),
            )
        })
        .map(|(path, _)| path.clone());
    objects
        .chain(sources)
        .map(|path| Lexical::new(&path).normalize())
        .collect()
}

fn tagged_dependency(id: Value, trace: &Backtrace, graph: &mut Backtraces<'_>) -> Option<Value> {
    let mut entry = members([("id", id)]);
    graph.tag(&mut entry, trace);
    Some(Object(entry))
}

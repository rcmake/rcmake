//! `install(TARGETS)` argument parsing.

use std::collections::BTreeMap;

use wefti_base::BString;
use wefti_eval::Cx;
use wefti_model::{InstallKind, InstallOptions, RuntimeDependencyFilters, TargetId, UsageScope};

use super::{
    Args, Result, apple, artifact, common, components, destination, fail, keyword, runtime,
    target_ids, value, values,
};

/// Result of [`parse`]: the rule kind, whether `LIBRARY NAMELINK_ONLY` is given, the
/// install components, and the filters of an unnamed `RUNTIME_DEPENDENCIES` set.
pub(super) type Parsed = (
    InstallKind,
    bool,
    std::collections::BTreeSet<BString>,
    Option<RuntimeDependencyFilters>,
);

/// Split the arguments of `install(TARGETS)` into the arguments that [`parse`] and
/// every later reader of the recorded call use, and the `INCLUDES` directories.
///
/// An `INCLUDES` section ends only at an artifact keyword. Repeated sections make one
/// list. CMake 4.5.1 drops the first token of the list, which is `DESTINATION` in the
/// documented form. All other tokens are include directories, also tokens such as
/// `COMPONENT`, `EXPORT`, or `NAMELINK_COMPONENT`.
///
/// CMake 4.5.1 also ignores `NAMELINK_COMPONENT` without a value, at each position.
/// An empty value removes an earlier value of the same group.
pub(super) fn split_arguments<'a>(input: &[&'a [u8]]) -> (Vec<&'a [u8]>, Vec<&'a [u8]>) {
    let mut arguments = Vec::with_capacity(input.len());
    let mut includes = Vec::new();
    let mut in_includes = false;
    let mut group_start = 0;
    let mut tokens = input.iter().copied().peekable();
    while let Some(token) = tokens.next() {
        if artifact(token) {
            in_includes = false;
            group_start = arguments.len();
        } else if token == b"INCLUDES" {
            in_includes = true;
            continue;
        } else if in_includes {
            includes.push(token);
            continue;
        } else if token == b"NAMELINK_COMPONENT" {
            match tokens.next_if(|next| !keyword(next)) {
                None => {}
                Some(b"") => remove_namelink_component(&mut arguments, group_start),
                Some(component) => arguments.extend([token, component]),
            }
            continue;
        }
        arguments.push(token);
    }
    (arguments, includes.into_iter().skip(1).collect())
}

/// Remove each `NAMELINK_COMPONENT <component>` pair at or after `start`.
fn remove_namelink_component(arguments: &mut Vec<&[u8]>, start: usize) {
    let mut tail = arguments.split_off(start).into_iter();
    while let Some(token) = tail.next() {
        if token == b"NAMELINK_COMPONENT" {
            tail.next();
        } else {
            arguments.push(token);
        }
    }
}

/// Parse the generic and artifact-specific arguments of `install(TARGETS)`.
pub(super) fn parse(
    cx: &mut Cx<'_>,
    args: &mut Args<'_>,
    options: &mut InstallOptions,
    destinations: &mut Vec<(usize, BString, bool)>,
) -> Result<Parsed> {
    let argument_count = args.len() + 1;
    let names = values(args);
    let mut export = None;
    let mut artifact_options = InstallOptions::default();
    let mut destination_argument = None;
    let mut group: Option<&[u8]> = None;
    let mut anonymous_dependencies = false;
    let mut filters = RuntimeDependencyFilters {
        cmp0207: cx.policy(runtime::CMP0207),
        ..RuntimeDependencyFilters::default()
    };
    let mut dependency_set = None;
    let mut transitive = false;
    let mut namelink = None;
    let mut namelink_component = None;
    let mut component_groups = Vec::new();
    let mut file_set = None;
    let mut library_namelink_only = false;
    let mut apple_destinations = Vec::new();
    let mut file_sets = Vec::new();
    let mut types = BTreeMap::new();
    while let Some(key) = args.next() {
        match key {
            b"EXPORT" if group.is_none() => {
                if let Some(name) = args.next_if(|token| !keyword(token)) {
                    export = (!name.is_empty()).then(|| name.into());
                }
            }
            b"TYPE" => {
                // Artifact keywords delimit the groups before this pass. A
                // missing value leaves the preceding value of this group in place.
                if let Some(value) = args.next_if(|token| !keyword(token)) {
                    let file_set = group.filter(|group| *group == b"FILE_SET");
                    types.insert((group, file_set.map(|_| file_sets.len())), value);
                }
            }
            b"RUNTIME_DEPENDENCY_SET" if group.is_none() => {
                dependency_set = Some(value(args, key)?).filter(|name| !name.is_empty());
            }
            b"RUNTIME_DEPENDENCIES" if group.is_none() => anonymous_dependencies = true,
            b"RUNTIME_DEPENDENCY_TARGETS" if group.is_none() => transitive = true,
            key if anonymous_dependencies && group.is_none() && runtime::filter_keyword(key) => {
                runtime::add_filter(&mut filters, key, values(args));
            }
            b"NAMELINK_COMPONENT" | b"NAMELINK_ONLY" | b"NAMELINK_SKIP" => {
                if !matches!(group, Some(b"LIBRARY" | b"ARCHIVE")) {
                    return Err(fail(format!(
                        "TARGETS given {key} option not in LIBRARY or ARCHIVE group.  The {key} option may be specified only following LIBRARY or ARCHIVE.",
                        key = BString::from(key),
                    )));
                }
                if key == b"NAMELINK_COMPONENT" {
                    namelink_component = Some(value(args, key)?);
                } else if namelink
                    .replace(key)
                    .is_some_and(|previous| previous != key)
                {
                    return Err(fail("TARGETS given both NAMELINK_ONLY and NAMELINK_SKIP."));
                }
                library_namelink_only |= group == Some(b"LIBRARY") && key == b"NAMELINK_ONLY";
            }
            key if artifact(key) => {
                if let Some(group) = group {
                    component_groups.push(components::Group {
                        key: group,
                        file_set,
                        component: artifact_options.component.take(),
                        namelink,
                        namelink_component,
                    });
                }
                destinations.extend(
                    destination_argument
                        .take()
                        .zip(artifact_options.destination.take())
                        .map(|(index, path)| (index, path, group == Some(b"CXX_MODULES_BMI"))),
                );
                artifact_options = InstallOptions::default();
                group = Some(key);
                namelink = None;
                namelink_component = None;
                file_set = None;
                if key == b"FILE_SET" {
                    let name = args
                        .next_if(|token| !token.is_empty() && !keyword(token))
                        .ok_or_else(|| {
                            fail("TARGETS given FILE_SET option without file set name.")
                        })?;
                    file_sets.push(name);
                    file_set = Some(name);
                }
            }
            _ => {
                if matches!(key, b"COMPONENT" | b"DESTINATION")
                    && args.peek().is_none_or(|next| keyword(next))
                {
                    continue;
                }
                if group.is_some() && key == b"DESTINATION" {
                    destination_argument = Some(argument_count - args.len());
                    if let (Some(group @ (b"BUNDLE" | b"FRAMEWORK")), Some(path)) =
                        (group, args.peek())
                    {
                        apple_destinations.push((group.into(), destination(cx, path)));
                    }
                }
                let options = if group.is_some() {
                    &mut artifact_options
                } else {
                    &mut *options
                };
                if !common(cx, b"TARGETS", options, key, args)? {
                    return Err(fail(
                        [b"TARGETS given unknown argument \"", key, b"\"."].concat(),
                    ));
                }
            }
        }
    }
    if types.values().any(|value| !value.is_empty()) {
        return Err(fail(
            "TARGETS given TYPE option. The TYPE option may only be specified in  install(FILES) and install(DIRECTORIES).",
        ));
    }
    if transitive && export.is_some() {
        return Err(fail(
            "TARGETS RUNTIME_DEPENDENCY_TARGETS cannot be used with EXPORT.",
        ));
    }
    runtime::validate_target_dependencies(
        cx,
        anonymous_dependencies,
        dependency_set,
        options,
        &apple_destinations,
    )?;
    let targets = target_ids(cx, names, true)?;
    if let Some(group) = group {
        component_groups.push(components::Group {
            key: group,
            file_set,
            component: artifact_options.component.take(),
            namelink,
            namelink_component,
        });
    }
    destinations.extend(
        destination_argument
            .zip(artifact_options.destination)
            .map(|(index, path)| (index, path, group == Some(b"CXX_MODULES_BMI"))),
    );
    apple::validate_destinations(
        cx,
        &targets,
        options,
        &apple_destinations,
        library_namelink_only,
    )?;
    if export.is_some() {
        require_exported_file_sets(cx, &targets, &file_sets)?;
    }
    if anonymous_dependencies || dependency_set.is_some() {
        runtime::register_target_bundles(cx, dependency_set, &targets)?;
    }
    let components = components::for_targets(
        cx,
        &targets,
        options,
        &component_groups,
        anonymous_dependencies,
    );
    Ok((
        InstallKind::Targets { targets, export },
        library_namelink_only,
        components,
        anonymous_dependencies.then_some(filters),
    ))
}

fn require_exported_file_sets(
    cx: &mut Cx<'_>,
    targets: &[TargetId],
    file_sets: &[&[u8]],
) -> Result<()> {
    let project = cx.project();
    for target in targets.iter().filter_map(|id| project.target(*id)) {
        if target
            .file_sets
            .iter()
            .filter_map(|id| project.file_set(*id))
            .any(|set| {
                set.scope != UsageScope::Private && !file_sets.contains(&set.name.as_slice())
            })
        {
            return Err(fail(
                [
                    b"TARGETS target ",
                    target.name.as_slice(),
                    b" is exported but not all of its interface file sets are installed",
                ]
                .concat(),
            ));
        }
    }
    Ok(())
}

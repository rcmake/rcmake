use rcmake_base::{BString, path_lex::Lexical};
use rcmake_diag::PolicyId;
use rcmake_eval::{CmdResult, Cx, Flow};
use rcmake_model::{
    InstallOptions, RuntimeDependencyFilters, RuntimeDependencyInstall, TargetId, TargetKind,
};
use rcmake_resolve::ide::{BundleKind, bundle_kind};

use super::{Result, common, fail, keyword, record_request, values, warn_absolute_destination};

/// `file(GET_RUNTIME_DEPENDENCIES)` normalizes paths before matching. Each
/// `install()` call records its own status.
pub(super) const CMP0207: PolicyId = PolicyId::new(207);

#[derive(Default)]
struct DependencySetOptions {
    common: InstallOptions,
    library: InstallOptions,
    runtime: InstallOptions,
    framework: InstallOptions,
}

pub(super) fn set(cx: &mut Cx<'_>, input: &[&[u8]]) -> CmdResult {
    let Some((name, options)) = input.split_first().filter(|(name, _)| !name.is_empty()) else {
        return Err(fail(
            "RUNTIME_DEPENDENCY_SET not given a runtime dependency set.",
        ));
    };
    let system = require_supported(cx, b"RUNTIME_DEPENDENCY_SET")?;

    let mut groups = DependencySetOptions::default();
    let mut filters = RuntimeDependencyFilters {
        cmp0207: cx.policy(CMP0207),
        ..RuntimeDependencyFilters::default()
    };
    let mut group = &mut groups.common;
    let mut options = options.iter().copied().peekable();
    while let Some(key) = options.next() {
        match key {
            b"LIBRARY" => group = &mut groups.library,
            b"RUNTIME" => group = &mut groups.runtime,
            b"FRAMEWORK" => group = &mut groups.framework,
            b"DESTINATION" | b"COMPONENT" if options.peek().is_none_or(|arg| keyword(arg)) => {}
            key if filter_keyword(key) => add_filter(&mut filters, key, values(&mut options)),
            key if common(cx, b"RUNTIME_DEPENDENCY_SET", group, key, &mut options)? => {}
            _ => {
                return Err(fail(
                    [
                        b"RUNTIME_DEPENDENCY_SET given unknown argument \"".as_slice(),
                        key,
                        b"\".",
                    ]
                    .concat(),
                ));
            }
        }
    }

    let libraries = if uses_runtime_group(cx) {
        groups.runtime
    } else {
        groups.library
    };
    let frameworks = (system == b"Darwin").then_some(groups.framework);
    for artifact in std::iter::once(&libraries).chain(frameworks.as_ref()) {
        if let Some(destination) = artifact
            .destination
            .as_ref()
            .or(groups.common.destination.as_ref())
            .filter(|destination| Lexical::new(destination).absolute())
        {
            warn_absolute_destination(cx, destination);
        }
    }
    if !cx.fatal_occurred() {
        record_request(cx, "_RCMAKE_RUNTIME_DEPENDENCY_SET", input);
        groups
            .common
            .component
            .get_or_insert_with(|| super::default_component(cx));
        let dir = cx.current_dir_id();
        let backtrace = cx.backtrace();
        let model = cx.project();
        model
            .runtime_dependency_installs
            .push(RuntimeDependencyInstall {
                dir,
                position: model.installs.len(),
                name: (*name).into(),
                backtrace,
                library: groups.common.with_group(&libraries),
                framework: frameworks
                    .as_ref()
                    .map(|group| groups.common.with_group(group)),
                filters,
            });
    }
    Ok(Flow::Normal)
}

fn require_supported(cx: &Cx<'_>, signature: &[u8]) -> Result<BString> {
    let system = cx.var_or_empty(b"CMAKE_HOST_SYSTEM_NAME");
    if matches!(system.as_slice(), b"Linux" | b"Darwin" | b"Windows") {
        Ok(system)
    } else {
        Err(fail(
            [signature, b" is not supported on system \"", &system, b"\""].concat(),
        ))
    }
}

pub(super) fn uses_runtime_group(cx: &Cx<'_>) -> bool {
    !cx.var_or_empty(b"CMAKE_IMPORT_LIBRARY_SUFFIX").is_empty()
}

pub(super) fn validate_target_dependencies(
    cx: &Cx<'_>,
    anonymous: bool,
    named: Option<&[u8]>,
    options: &InstallOptions,
    apple_destinations: &[(BString, BString)],
) -> Result<()> {
    if !anonymous {
        if named.is_some() {
            require_supported(cx, b"TARGETS RUNTIME_DEPENDENCY_SET")?;
        }
        return Ok(());
    }
    if named.is_some() {
        return Err(fail(
            "TARGETS cannot have both RUNTIME_DEPENDENCIES and RUNTIME_DEPENDENCY_SET.",
        ));
    }
    let system = require_supported(cx, b"TARGETS RUNTIME_DEPENDENCIES")?;
    if cx.var_is_on(b"CMAKE_CROSSCOMPILING") {
        return Err(fail(
            "TARGETS RUNTIME_DEPENDENCIES is not supported when cross-compiling.",
        ));
    }
    if system == b"Darwin"
        && options
            .destination
            .as_ref()
            .is_none_or(|path| path.is_empty())
        && apple_destinations
            .iter()
            .rev()
            .find(|(group, _)| group == b"FRAMEWORK")
            .is_none_or(|(_, path)| path.is_empty())
    {
        return Err(fail(
            "TARGETS RUNTIME_DEPENDENCIES given no FRAMEWORK DESTINATION",
        ));
    }
    Ok(())
}

pub(super) fn register_target_bundles(
    cx: &mut Cx<'_>,
    set: Option<&[u8]>,
    targets: &[TargetId],
) -> Result<()> {
    if !super::apple::is_apple(cx) {
        return Ok(());
    }
    let model = cx.project();
    let count = targets
        .iter()
        .filter_map(|&id| model.target(id))
        .filter(|target| {
            target.kind == TargetKind::Executable
                && matches!(bundle_kind(target), BundleKind::App { .. })
        })
        .count();
    register_bundles(cx, set, count)
}

fn register_bundles(cx: &mut Cx<'_>, set: Option<&[u8]>, count: usize) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let key = set.map(|name| BString::from([b"_RCMAKE_RDS_BUNDLE_", name].concat()));
    let props = &mut cx.global().props;
    if count > 1 || key.as_ref().is_some_and(|key| props.get(key).is_some()) {
        return Err(fail(
            "A runtime dependency set may only have one bundle executable.",
        ));
    }
    if let Some(key) = key {
        props.set(key, "1".into());
    }
    Ok(())
}

/// Append the values of the filter keyword `key` to `filters`.
pub(super) fn add_filter(filters: &mut RuntimeDependencyFilters, key: &[u8], items: Vec<&[u8]>) {
    let list = match key {
        b"DIRECTORIES" => &mut filters.directories,
        b"PRE_INCLUDE_REGEXES" => &mut filters.pre_include_regexes,
        b"PRE_EXCLUDE_REGEXES" => &mut filters.pre_exclude_regexes,
        b"POST_INCLUDE_REGEXES" => &mut filters.post_include_regexes,
        b"POST_EXCLUDE_REGEXES" => &mut filters.post_exclude_regexes,
        b"POST_INCLUDE_FILES" => &mut filters.post_include_files,
        b"POST_EXCLUDE_FILES" => &mut filters.post_exclude_files,
        _ => return,
    };
    list.extend(items.into_iter().map(BString::from));
}

pub(super) fn filter_keyword(key: &[u8]) -> bool {
    matches!(
        key,
        b"DIRECTORIES"
            | b"PRE_INCLUDE_REGEXES"
            | b"PRE_EXCLUDE_REGEXES"
            | b"POST_INCLUDE_REGEXES"
            | b"POST_EXCLUDE_REGEXES"
            | b"POST_INCLUDE_FILES"
            | b"POST_EXCLUDE_FILES"
    )
}

const IMPORTED: &[u8] = b"IMPORTED_RUNTIME_ARTIFACTS";

pub(super) fn imported(cx: &mut Cx<'_>, input: &[&[u8]]) -> CmdResult {
    use rcmake_model::{BT, InstallKind, InstallRule};

    let mut args = input.iter().copied().peekable();
    let names = values(&mut args);
    let mut groups = std::collections::BTreeMap::new();
    let mut group = b"".as_slice();
    let mut dependency_set = None;
    while let Some(key) = args.next() {
        match key {
            b"RUNTIME_DEPENDENCY_SET" if group.is_empty() => {
                dependency_set =
                    Some(super::value(&mut args, key)?).filter(|name| !name.is_empty());
            }
            b"LIBRARY" | b"RUNTIME" | b"FRAMEWORK" | b"BUNDLE" => group = key,
            _ if common(
                cx,
                IMPORTED,
                groups.entry(group).or_default(),
                key,
                &mut args,
            )? => {}
            _ => {
                return Err(fail(format!(
                    "IMPORTED_RUNTIME_ARTIFACTS given unknown argument \"{}\".",
                    BString::from(key)
                )));
            }
        }
    }

    if dependency_set.is_some() {
        require_supported(cx, b"IMPORTED_RUNTIME_ARTIFACTS RUNTIME_DEPENDENCY_SET")?;
    }
    let system = cx.var_or_empty(b"CMAKE_SYSTEM_NAME");
    let apple = super::apple::is_apple(cx);
    let dll = system.starts_with(b"Windows") || system == b"CYGWIN";
    let dir = cx.current_dir_id();
    let trace = cx.backtrace();
    let default_component = super::default_component(cx);
    let base = groups.remove(b"".as_slice()).unwrap_or_default();
    let dist = cx.project();
    let mut rules = Vec::new();
    let mut bundle_count = 0;
    for name in names {
        let Some(target) = dist
            .find_target(dir, name)
            .and_then(|id| dist.target(id))
            .filter(|target| target.is_imported())
        else {
            return Err(fail(format!(
                "IMPORTED_RUNTIME_ARTIFACTS given target \"{}\" which does not exist.",
                BString::from(name)
            )));
        };
        let property = |key: &[u8]| {
            target
                .props
                .get(key)
                .is_some_and(|value| rcmake_base::truth::is_on(value))
        };
        let kind = match target.kind {
            TargetKind::Executable if apple && property(b"MACOSX_BUNDLE") => b"BUNDLE".as_slice(),
            TargetKind::SharedLibrary if apple && property(b"FRAMEWORK") => b"FRAMEWORK",
            TargetKind::ModuleLibrary if apple && property(b"BUNDLE") => b"BUNDLE",
            TargetKind::Executable => b"RUNTIME",
            TargetKind::SharedLibrary if dll => b"RUNTIME",
            TargetKind::SharedLibrary | TargetKind::ModuleLibrary => b"LIBRARY",
            _ => {
                return Err(fail(format!(
                    "IMPORTED_RUNTIME_ARTIFACTS given target \"{}\" which is not an executable, shared library, or module library.",
                    BString::from(name)
                )));
            }
        };
        let grouped = groups.get(kind).cloned().unwrap_or_default();
        let options = merge_imported_options(&base, grouped, &default_component, target);
        let program = target.kind == TargetKind::Executable || dll;
        if target.kind == TargetKind::Executable && kind == b"BUNDLE" {
            bundle_count += 1;
        }
        rules.push((name, kind, program, options));
    }
    for (name, kind, _, options) in &mut rules {
        if options
            .destination
            .as_ref()
            .is_none_or(|path| path.is_empty())
        {
            options.destination = Some(match *kind {
                b"RUNTIME" => super::type_destination(cx, b"BIN")?,
                b"LIBRARY" => super::type_destination(cx, b"LIB")?,
                _ => {
                    return Err(fail(format!(
                        "IMPORTED_RUNTIME_ARTIFACTS given no {} DESTINATION for imported target \"{}\".",
                        BString::from(*kind),
                        BString::from(*name)
                    )));
                }
            });
        }
        if let Some(path) = options
            .destination
            .as_ref()
            .filter(|path| Lexical::new(path).absolute())
        {
            warn_absolute_destination(cx, path);
        }
    }
    if dependency_set.is_some() {
        register_bundles(cx, dependency_set, bundle_count)?;
    }
    for (name, _, program, options) in rules {
        let file = BT::new(
            [b"$<TARGET_FILE:".as_slice(), name, b">"].concat().into(),
            trace.clone(),
        );
        let index = cx.project().add_install(InstallRule {
            dir,
            backtrace: trace.clone(),
            kind: if program {
                InstallKind::Programs(vec![file])
            } else {
                InstallKind::Files(vec![file])
            },
            options,
        });
        let mut recorded = vec![IMPORTED, name];
        if let Some(set) = dependency_set {
            recorded.extend([b"RUNTIME_DEPENDENCY_SET", set]);
        }
        super::record_args(cx, &format!("_RCMAKE_INSTALL_{index}"), &recorded);
    }
    Ok(Flow::Normal)
}

fn merge_imported_options(
    base: &InstallOptions,
    group: InstallOptions,
    default_component: &BString,
    target: &rcmake_model::Target,
) -> InstallOptions {
    InstallOptions {
        destination: group.destination.or_else(|| base.destination.clone()),
        component: group
            .component
            .or_else(|| base.component.clone())
            .or_else(|| Some(default_component.clone())),
        permissions: if group.permissions.is_empty() {
            base.permissions.clone()
        } else {
            group.permissions
        },
        configurations: if group.configurations.is_empty() {
            base.configurations.clone()
        } else {
            group.configurations
        },
        optional: group.optional || base.optional,
        exclude_from_all: group.exclude_from_all || base.exclude_from_all,
        build_depends: target
            .utility_deps
            .iter()
            .map(|dep| dep.value.clone())
            .collect(),
        ..Default::default()
    }
}

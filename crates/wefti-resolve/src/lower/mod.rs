//! Lowering of resolved targets into a build graph and install manifest.

pub(crate) mod apple;
pub(crate) mod artifacts;
pub(crate) mod autogen;
pub(crate) mod compile;
pub(crate) mod cuda;
pub use cuda::ide_flags as cuda_ide_flags;
pub use cuda::runtime::codemodel_runtime_link_fragments;
pub(crate) mod fortran;
pub use fortran::{fortran_depend_info_json, fortran_make_depend_info};
pub(crate) mod custom;
pub(crate) mod framework;
mod graph;
pub(crate) mod hip;
mod install;
mod install_rpath;
mod launcher;
mod link;
pub(crate) use link::framework_bundle_name;
mod modules;
mod pch;
mod policy_flags;
pub(crate) mod rust;
mod shell;
mod standard;
pub(crate) mod swift;
pub use swift::{swift_compilation_mode, swift_package_name};

#[cfg(test)]
mod property_tests;
#[cfg(test)]
mod tests;

pub use crate::resolve_link::codemodel_frameworks;
pub(crate) use install::exported_object_path;

/// Return whether the target's platform uses Apple framework bundles.
pub fn uses_apple_frameworks(model: &ProjectModel, target: &Target) -> bool {
    is_darwin(model, target.dir)
}

use wefti_base::{BString, path_lex::Lexical};
use wefti_model::{DirId, ProjectModel, Target};

pub(crate) use artifacts::{
    build_relative, compile_object_path, install_object_name_strategy, is_darwin,
};
pub use artifacts::{
    compute_artifacts, file_api_object_path, file_api_object_source, linker_language, object_path,
    source_language,
};
pub(crate) use artifacts::{object_dir, short_object_paths};
pub use compile::{ImplicitIncludes, codemodel_compile_info};
pub(crate) use compile::{language_flags, msvc::debug_options as msvc_debug_options};
pub(crate) use custom::{checked_command_outputs, command_outputs};
pub use graph::lower;
pub(crate) use graph::lower_with_inputs_workers;
pub(crate) use install::lower_install_manifest_with_configs;
pub use install::{
    collect_metadata, install_target_group_options, installs_unnamed_runtime_dependencies,
    lower_install_manifest, unnamed_runtime_dependency_groups,
};
pub use launcher::instrumentation_launcher;
pub use link::{
    ModuleDefinition, codemodel_link_flags, link_warning_as_error_flags, linker_type_flags,
    module_definition_file, parse_link_flags, static_library_options, swift_rule_link_flags,
};
pub(crate) use link::{
    SharedDependencyMode, ide_rpaths, implicit_directories, install_name_dir, install_name_prefix,
    links_shared_dependency, shared_dependency_mode, warn_install_name_policy,
};
pub(crate) use modules::scan_responses;
pub use modules::{bmi_script_path, lower_modules};
pub(crate) use pch::{IdeLowering, Plans as PchPlans};
pub(crate) use policy_flags::warning_as_error_option;
pub(crate) use shell::windows_host;
pub use shell::{
    cmake_posix_quote, custom_shell_operator, rule_command_chain, simple_args as rule_arguments,
    windows_arguments, xcode_flag_escape,
};
pub use standard::LanguageStandard;
pub(crate) use standard::{
    checked_standard_flag, cmp0128_warnings, cxx_standard_mode, required_standard,
    required_standard_for_target,
};

pub(crate) fn definition<'a>(
    model: &'a ProjectModel,
    dir: DirId,
    key: &[u8],
) -> Option<&'a BString> {
    if let Some(value) = model.definition(dir, key) {
        return Some(value);
    }
    // Models without variable snapshots can supply definitions as properties.
    model
        .ancestors(dir)
        .find_map(|ancestor| model.dir(ancestor).props.get(key))
        .or_else(|| model.global.props.get(key))
}

/// Return the frames of a backtrace that a CMake call stack shows.
///
/// Frames of included files have no line and no command. A call stack also
/// ends at the `CMakeLists.txt` file of the directory, so it omits the
/// `add_subdirectory` call of the parent directory.
pub fn listed_backtrace(backtrace: &wefti_diag::Backtrace) -> wefti_diag::Backtrace {
    let frames: Vec<_> = backtrace
        .frames()
        .filter(|frame| frame.line != 0 || frame.name.is_some())
        .take_while(|frame| {
            !frame
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(b"add_subdirectory"))
        })
        .cloned()
        .collect();
    frames
        .into_iter()
        .rev()
        .fold(wefti_diag::Backtrace::default(), |trace, frame| {
            trace.push(frame)
        })
}

pub(crate) fn target_property<'a>(
    model: &'a ProjectModel,
    target: &'a Target,
    key: &[u8],
) -> Option<&'a BString> {
    target
        .props
        .get(key)
        .or_else(|| definition(model, target.dir, &[b"CMAKE_", key].concat()))
}

pub(crate) fn join(base: &[u8], path: &[u8]) -> BString {
    if path.is_empty() {
        base.into()
    } else if Lexical::windows(base).absolute() || Lexical::windows(path).absolute() {
        Lexical::windows(base).append(path)
    } else {
        Lexical::new(base).append(path)
    }
}

/// Resolve `path` against `base` and collapse it (`cmSystemTools::CollapseFullPath`):
/// remove `.` components, resolve `..`, merge separators, and remove a trailing `/`.
pub(crate) fn collapse(base: &[u8], path: &[u8]) -> BString {
    let joined = join(base, path);
    let normalized = artifacts::model_path(&joined).normalize();
    without_trailing_slashes(&normalized).into()
}

pub(crate) fn without_trailing_slashes(path: &[u8]) -> &[u8] {
    let root = Lexical::new(path);
    let root_len = root.root_name().len() + root.root_directory().len();
    let end = path
        .iter()
        .rposition(|&byte| byte != b'/')
        .map_or(0, |i| i + 1);
    path.get(..end.max(root_len)).unwrap_or(path)
}

/// Expand the `<NAME>` placeholders of a rule template with `lookup`. Unknown
/// placeholders stay as written, so a later pass can expand them.
#[must_use]
pub fn expand_rule(template: &[u8], lookup: impl Fn(&[u8]) -> Option<BString>) -> BString {
    expand_rule_pass(template, lookup, false)
}

/// Expand the `<NAME>` placeholders of a rule template in the final pass.
/// `cmRulePlaceholderExpander::ExpandVariable` gives an unknown placeholder its
/// bare name, so `dep-info=<DEP_FILE>` in a link rule becomes `dep-info=DEP_FILE`.
pub(crate) fn expand_rule_final(
    template: &[u8],
    lookup: impl Fn(&[u8]) -> Option<BString>,
) -> BString {
    expand_rule_pass(template, lookup, true)
}

fn expand_rule_pass(
    template: &[u8],
    lookup: impl Fn(&[u8]) -> Option<BString>,
    final_pass: bool,
) -> BString {
    let mut out = Vec::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.iter().position(|&b| b == b'<') {
        out.extend_from_slice(rest.get(..open).unwrap_or_default());
        let tail = rest.get(open + 1..).unwrap_or_default();
        let name_len = tail
            .iter()
            .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
            .unwrap_or(tail.len());
        let name = tail.get(..name_len).unwrap_or_default();
        match (tail.get(name_len), lookup(name)) {
            (Some(b'>'), Some(value)) if !name.is_empty() => {
                out.extend_from_slice(&value);
                rest = tail.get(name_len + 1..).unwrap_or_default();
            }
            // An unexpanded `$<CONFIG>` stays a generator expression.
            (Some(b'>'), None) if final_pass && !name.is_empty() && out.last() != Some(&b'$') => {
                out.extend_from_slice(name);
                rest = tail.get(name_len + 1..).unwrap_or_default();
            }
            _ => {
                out.push(b'<');
                rest = tail;
            }
        }
    }
    out.extend_from_slice(rest);
    out.into()
}

pub(crate) fn output_name_keys(class: &str, config: &[u8]) -> Vec<BString> {
    let class: BString = format!("{class}_OUTPUT_NAME").into();
    let mut keys = Vec::new();
    if !config.is_empty() {
        keys.push([class.as_slice(), b"_", config].concat().into());
    }
    keys.push(class);
    if !config.is_empty() {
        keys.push([b"OUTPUT_NAME_", config].concat().into());
        keys.push([config, b"_OUTPUT_NAME"].concat().into());
    }
    keys.push("OUTPUT_NAME".into());
    keys
}

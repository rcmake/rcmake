//! Link and archive rules.

use std::collections::HashSet;

use indexmap::IndexSet;
use wefti_base::{BString, ByteSlice, list, path_lex::Lexical, shell::quote, truth};
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_genex::{ConfigId, EvalContext, UsageTraversal, evaluate};
use wefti_model::{DirId, GeneratorKind, ProjectModel, Target, TargetId, TargetKind};

use super::artifacts::{build_relative, is_darwin, is_msvc};
use super::compile::{language_flags, msvc};
use super::launcher;
use super::policy_flags::Flags;
use super::shell::{direct, expand_rule_for, join_words, rule_command, simple_args};
use super::{definition, join};
use crate::{
    ArtifactSet, BuildStep, LinkFragmentRole, LinkKind, LinkStep, ResolveError, ResolvedTarget,
    sources::TargetInputs,
    usage::{UsageResolver, link_property_traversal},
};

pub(super) mod driver;
mod frameworks;
mod install_name;
mod linker_type;
pub(crate) use install_name::{install_name_dir, install_name_prefix, warn_install_name_policy};
mod response;
pub(super) mod rpath;
mod rpath_macho;
use driver::{
    LinkerDriver, archive_commands, definition_file, library_file, shared_library,
    target_definition_files, without_empty_output_flags,
};
pub(crate) use frameworks::bundle_name as framework_bundle_name;
pub(crate) use rpath::{SharedDependencyMode, links_shared_dependency, shared_dependency_mode};
pub(crate) use rpath::{ide_rpaths, implicit_directories};

fn creation_flags<'a>(
    model: &'a ProjectModel,
    target: &Target,
    kind: LinkKind,
    language: &[u8],
) -> Option<&'a BString> {
    let key = if kind == LinkKind::Executable
        && target.policies.policies.get(PolicyId::new(210)) != PolicyStatus::New
    {
        BString::from([b"CMAKE_", language, b"_LINK_FLAGS"].concat())
    } else {
        kind.create_flags_key(language)
    };
    definition(model, target.dir, &key).or_else(|| {
        if kind == LinkKind::ModuleLibrary {
            definition(
                model,
                target.dir,
                &LinkKind::SharedLibrary.create_flags_key(language),
            )
        } else {
            None
        }
    })
}

/// Append a flag string using CMake's `cmLocalGenerator::AppendFlags` rules:
/// ignore whitespace-only strings, separate non-empty values with a single
/// space, and preserve any leading/trailing spaces on non-whitespace values.
fn append_flag(out: &mut BString, piece: &[u8]) {
    if piece.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    if !out.is_empty() {
        out.push(b' ');
    }
    out.extend_from_slice(piece);
}

fn join_link_flags(pieces: impl IntoIterator<Item = BString>) -> BString {
    let mut out = BString::default();
    for piece in pieces {
        append_flag(&mut out, &piece);
    }
    out
}

fn win32_executable(
    model: &ProjectModel,
    target_id: Option<TargetId>,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    usage: Option<&mut UsageResolver<'_>>,
) -> Result<bool, ResolveError> {
    let Some(raw) = target.props.get(b"WIN32_EXECUTABLE") else {
        return Ok(false);
    };
    if !raw.windows(2).any(|part| part == b"$<") {
        return Ok(truth::is_on(raw));
    }
    let handle = target_id
        .or_else(|| model.find_target(target.dir, &target.name))
        .map(crate::usage::handle);
    let ctx = EvalContext {
        config: config.clone(),
        head: handle,
        current: handle,
        link_language: Some(language.into()),
        language: Some(language.into()),
        traversal: UsageTraversal::Link,
        ..EvalContext::default()
    };
    let evaluate_prop = |usage: &mut UsageResolver<'_>| {
        let ast = usage.parse_genex(raw)?;
        evaluate(&ast, &ctx, &mut usage.host(target.dir))
            .map(|(value, _)| truth::is_on(&value))
            .map_err(ResolveError::from)
    };
    match usage {
        Some(usage) => evaluate_prop(usage),
        None => evaluate_prop(&mut UsageResolver::new(model)),
    }
}

/// Return the `CMAKE_<LANG>_CREATE_WIN32_EXE` or `CMAKE_<LANG>_CREATE_CONSOLE_EXE`
/// flags of an executable.
///
/// `cmLocalGenerator::GetTargetFlags` keeps these flags in their own link
/// flag entry, before the entry of [`executable_extra_flags`]. The File API
/// codemodel thus shows them as a separate `flags` fragment.
#[expect(
    clippy::too_many_arguments,
    reason = "WIN32_EXECUTABLE is evaluated per target, config, and language."
)]
fn executable_creation_flags(
    model: &ProjectModel,
    target_id: Option<TargetId>,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    wrapper: &LinkerDriver<'_>,
    policy_181_new: bool,
    usage: Option<&mut UsageResolver<'_>>,
) -> Result<BString, ResolveError> {
    let mut flags = BString::default();
    let form = if win32_executable(model, target_id, target, config, language, usage)? {
        b"_CREATE_WIN32_EXE".as_slice()
    } else {
        b"_CREATE_CONSOLE_EXE"
    };
    if let Some(value) = definition(model, target.dir, &[b"CMAKE_", language, form].concat()) {
        let parsed = if policy_181_new {
            wrapper.flag_string(value)?
        } else {
            wrapper.driver_flags(value)
        };
        append_flag(&mut flags, &parsed);
    }
    Ok(flags)
}

/// Return the executable link flags of `cmLocalGenerator::GetTargetFlags`
/// after the creation flags: the export flags, the `BUILD_SHARED_LIBS` flags,
/// and the `LINK_FLAGS[_<CONFIG>]` target properties.
fn executable_extra_flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    wrapper: &LinkerDriver<'_>,
) -> BString {
    let mut extra = BString::default();
    let exports = target
        .props
        .get(b"ENABLE_EXPORTS")
        .is_some_and(|v| truth::is_on(v));
    if exports
        && let Some(value) = definition(
            model,
            target.dir,
            &[b"CMAKE_EXE_EXPORTS_", language, b"_FLAG"].concat(),
        )
    {
        append_flag(&mut extra, &wrapper.driver_flags(value));
    }
    let shared_build =
        definition(model, target.dir, b"BUILD_SHARED_LIBS").is_some_and(|v| truth::is_on(v));
    if shared_build {
        extra.push(b' ');
        if let Some(value) = definition(
            model,
            target.dir,
            &[b"CMAKE_SHARED_BUILD_", language, b"_FLAGS"].concat(),
        ) {
            extra.extend_from_slice(&wrapper.driver_flags(value));
        }
    }
    let shared_exports = exports
        && model
            .global
            .props
            .get(b"TARGET_SUPPORTS_SHARED_LIBS")
            .is_some_and(|v| truth::is_on(v))
        && definition(model, target.dir, b"CMAKE_SYSTEM_NAME").is_none_or(|v| v != b"AIX");
    if shared_exports {
        if let Some(value) = definition(
            model,
            target.dir,
            &[b"CMAKE_SHARED_LIBRARY_LINK_", language, b"_FLAGS"].concat(),
        ) {
            append_flag(&mut extra, &wrapper.driver_flags(value));
        }
        extra.push(b' ');
    }
    if let Some(value) = target.props.get(b"LINK_FLAGS") {
        append_flag(&mut extra, &wrapper.driver_flags(value));
    }
    if let Some(value) = target
        .props
        .get(&[b"LINK_FLAGS_", config.0.to_ascii_uppercase().as_slice()].concat())
    {
        append_flag(&mut extra, &wrapper.driver_flags(value));
    }
    extra
}

/// Return effective `POSITION_INDEPENDENT_CODE` for `target`, checking the
/// target property and transitive compile-usage (`compatibility_targets`)
/// `INTERFACE_POSITION_INDEPENDENT_CODE` entries — excluding `$<LINK_ONLY:...>`.
pub(super) fn effective_position_independent(
    model: &ProjectModel,
    target_id: TargetId,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    usage: Option<&mut UsageResolver<'_>>,
) -> Option<bool> {
    if let Some(value) = target.props.get(b"POSITION_INDEPENDENT_CODE") {
        return Some(truth::is_on(value));
    }
    if let Some(usage) = usage {
        let ctx = EvalContext {
            config: config.clone(),
            traversal: UsageTraversal::Compile,
            link_language: Some(language.into()),
            head: Some(crate::usage::handle(target_id)),
            ..EvalContext::default()
        };
        let deps = usage.compile_targets(target_id, &ctx).unwrap_or_default();
        let mut resolved = None;
        for dep_id in deps {
            if dep_id == target_id {
                continue;
            }
            let Some(dep) = model.target(dep_id) else {
                continue;
            };
            let Some(raw) = dep.props.get(b"INTERFACE_POSITION_INDEPENDENT_CODE") else {
                continue;
            };
            let value = if wefti_genex::find_genex(raw).is_some() {
                let mut host = usage.host(dep.dir);
                wefti_genex::parse(raw)
                    .and_then(|expr| evaluate(&expr, &ctx, &mut host))
                    .map(|(val, _)| val)
                    .unwrap_or_else(|_| raw.clone())
            } else {
                raw.clone()
            };
            if !value.is_empty() {
                resolved = Some(truth::is_on(&value));
            }
        }
        if resolved.is_some() {
            return resolved;
        }
    }
    None
}

/// The module definition (`.def`) file of a linked target, as
/// `cmGeneratorTarget::GetModuleDefinitionInfo` finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDefinition {
    /// `CMAKE_<LANG>_LINK_DEF_FILE_FLAG`, or `CMAKE_LINK_DEF_FILE_FLAG`.
    pub flag: BString,
    /// Absolute path of the `.def` file.
    pub file: BString,
}

/// Return the module definition file of `resolved` and its link flag.
///
/// This is the input of `cmLocalGenerator::AppendModuleDefinitionFlag`. Only
/// a shared library, a module library, or an executable with
/// `ENABLE_EXPORTS` has a module definition file. The `.def` sources come
/// from the IDE facts of `resolved`. Sources with `HEADER_FILE_ONLY`, and
/// sources that the configuration does not build, are not used. With one
/// `.def` source, the file is that source. With more than one `.def` source,
/// or with `WINDOWS_EXPORT_ALL_SYMBOLS`, CMake generates `exports.def` in the
/// object directory of the target. The result is `None` when the target has
/// no file, when the target has no IDE facts, or when no flag variable is
/// defined.
#[must_use]
pub fn module_definition_file(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
) -> Option<ModuleDefinition> {
    let eligible = match target.kind {
        TargetKind::SharedLibrary | TargetKind::ModuleLibrary => true,
        TargetKind::Executable => target
            .props
            .get(b"ENABLE_EXPORTS")
            .is_some_and(|value| truth::is_on(value)),
        _ => false,
    };
    let link = resolved.link.as_ref()?;
    let ide = resolved.ide.as_ref()?;
    if !eligible {
        return None;
    }
    let sources = ide
        .sources
        .iter()
        .filter(|source| {
            matches!(source.kind, crate::ide::IdeSourceKind::Other)
                && source
                    .path
                    .last_chunk::<4>()
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".def"))
                && !source
                    .excluded_configs
                    .iter()
                    .any(|config| config.as_slice() == resolved.config.0.as_slice())
        })
        .map(|source| &source.path)
        .collect::<Vec<_>>();
    let export_all = definition(
        model,
        target.dir,
        b"CMAKE_SUPPORT_WINDOWS_EXPORT_ALL_SYMBOLS",
    )
    .is_some_and(|value| truth::is_on(value))
        && target
            .props
            .get(b"WINDOWS_EXPORT_ALL_SYMBOLS")
            .is_some_and(|value| truth::is_on(value));
    let file = if export_all || sources.len() > 1 {
        let flavor = crate::ide::IdeFlavor::from_model(model)?;
        let dir = crate::ide::object_directory(model, target, &resolved.config, flavor);
        join(&dir, b"exports.def")
    } else {
        (*sources.first()?).clone()
    };
    let language = link.language.as_slice();
    let flag = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_LINK_DEF_FILE_FLAG"].concat(),
    )
    .or_else(|| definition(model, target.dir, b"CMAKE_LINK_DEF_FILE_FLAG"))?;
    Some(ModuleDefinition {
        flag: flag.clone(),
        file,
    })
}

/// Return the untagged flag fragments before link options, post-option flag
/// fragments (such as PIE flags), and IPO status of a codemodel link step.
pub fn codemodel_link_flags(
    model: &ProjectModel,
    target_id: TargetId,
    target: &Target,
    config: &ConfigId,
    link: &LinkStep,
    usage: Option<&mut UsageResolver<'_>>,
) -> Result<(Vec<BString>, Vec<BString>, bool), ResolveError> {
    link_step_flags(
        model,
        target_id,
        target,
        config,
        link,
        usage,
        LanguageFlagText::Codemodel,
    )
}

/// Return the flag fragments before link options and the post-option flag
/// fragments of a Swift link rule.
///
/// These are the [`codemodel_link_flags`] fragments, with two differences for
/// the language flags of an executable. The language flags have the split and
/// quoting of a command line. The MSVC runtime library, runtime check, and debug
/// information format options of the codemodel are not there.
pub fn swift_rule_link_flags(
    model: &ProjectModel,
    target_id: TargetId,
    target: &Target,
    config: &ConfigId,
    link: &LinkStep,
) -> Result<(Vec<BString>, Vec<BString>), ResolveError> {
    let (flags, post_flags, _) = link_step_flags(
        model,
        target_id,
        target,
        config,
        link,
        None,
        LanguageFlagText::CommandLine,
    )?;
    Ok((flags, post_flags))
}

/// The reader of the language flags of an executable link step.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LanguageFlagText {
    /// The File API codemodel.
    Codemodel,
    /// A command line of a build rule.
    CommandLine,
}

fn link_step_flags(
    model: &ProjectModel,
    target_id: TargetId,
    target: &Target,
    config: &ConfigId,
    link: &LinkStep,
    usage: Option<&mut UsageResolver<'_>>,
    text: LanguageFlagText,
) -> Result<(Vec<BString>, Vec<BString>, bool), ResolveError> {
    let kind = link.kind;
    let language = link.language.as_slice();
    let mut flags = Vec::new();
    let mut post_flags = Vec::new();
    let policy = Flags::new(model, target, language);
    let ipo = policy.ipo(config);
    let wrapper = LinkerDriver::new(model, target, language);
    let policy_new =
        |policy| target.policies.policies.get(PolicyId::new(policy)) == PolicyStatus::New;
    let push_non_empty = |flags: &mut Vec<BString>, value: &[u8]| {
        let trimmed = value.trim_ascii();
        if !trimmed.is_empty() {
            flags.push(trimmed.into());
        }
    };
    if kind == LinkKind::StaticArchive {
        if language != b"Swift" {
            let base = b"CMAKE_STATIC_LINKER_FLAGS".to_vec();
            let configured = [base.as_slice(), b"_", &config.0.to_ascii_uppercase()].concat();
            let mut linker_flags = BString::default();
            for key in [&base, &configured] {
                if let Some(value) = definition(model, target.dir, key) {
                    append_flag(&mut linker_flags, &wrapper.driver_flags(value));
                }
            }
            push_non_empty(&mut flags, &linker_flags);
        }
        let mut target_flags = BString::default();
        let raw_key = kind.target_flags_property();
        if let Some(value) = target.props.get(raw_key) {
            append_flag(&mut target_flags, &wrapper.driver_flags(value));
        }
        if let Some(value) = target
            .props
            .get(&[raw_key, b"_", config.0.to_ascii_uppercase().as_slice()].concat())
        {
            append_flag(&mut target_flags, &wrapper.driver_flags(value));
        }
        push_non_empty(&mut flags, &target_flags);
        return Ok((flags, post_flags, ipo));
    }
    let split_swift = super::swift::is_split_build(model, target);
    let mut usage = usage;
    if kind == LinkKind::Executable {
        // `cmLocalGenerator::AddLanguageFlagsForLinking`: the
        // `AddLanguageFlags` flags in their order, and then the IPO options.
        let mut language_flags: Vec<BString> = match text {
            LanguageFlagText::Codemodel => {
                super::compile::language_flag_values(model, target, config, language)
                    .cloned()
                    .collect()
            }
            LanguageFlagText::CommandLine => language_flags(model, target, config, language),
        };
        if language == b"CUDA" {
            language_flags.extend(
                super::cuda::link_flags(model, target, config)
                    .iter()
                    .map(|flag| super::compile::codemodel_flag_quote(model, target, flag)),
            );
        } else if language == b"HIP" {
            language_flags.extend(
                super::hip::link_flags(model, target, config)
                    .iter()
                    .map(|flag| super::compile::codemodel_flag_quote(model, target, flag)),
            );
        } else if language == b"Rust" {
            language_flags.extend(super::rust::target_flags(target));
        } else if language == b"Swift"
            && split_swift
            && let Some((flag, package)) = super::swift::package_flag(model, target)
        {
            language_flags.push(flag);
            language_flags.push(super::compile::codemodel_flag_quote(
                model, target, &package,
            ));
        }
        if text == LanguageFlagText::Codemodel {
            for options in [
                msvc::runtime_library(model, target, config, language, usage.as_deref_mut())?,
                msvc::runtime_checks(model, target, config, language, usage.as_deref_mut())?,
                msvc::debug_options(model, target, config, language, usage.as_deref_mut())?,
            ] {
                language_flags.extend(options.iter().map(|option| quote(option)));
            }
        }
        if ipo {
            // `AppendFeatureOptions` escapes each option with `AppendFlagEscape`,
            // which `cmLocalXCodeGenerator` replaces with the Xcode flag escape.
            let xcode = model.generator == Some(GeneratorKind::Xcode);
            language_flags.extend(
                policy
                    .option(b"COMPILE_OPTIONS_IPO")
                    .into_iter()
                    .flat_map(|value| list::split(value, list::Empty::Drop))
                    .map(|option| {
                        if xcode {
                            super::shell::xcode_flag_escape(&option)
                        } else {
                            option
                        }
                    }),
            );
        }
        // `DumpLinkCommandFragments` trims the language flags and drops them when empty.
        push_non_empty(&mut flags, &join_link_flags(language_flags));
    }
    if let Some(value) = creation_flags(model, target, kind, language) {
        let value = if policy_new(181) {
            wrapper.flag_string(value)?
        } else {
            wrapper.driver_flags(value)
        };
        push_non_empty(&mut flags, &value);
    }
    let include_linker_flags = match kind {
        LinkKind::Executable => language != b"Swift" || (split_swift && policy_new(214)),
        LinkKind::SharedLibrary | LinkKind::ModuleLibrary => language != b"Swift" || split_swift,
        LinkKind::StaticArchive => language != b"Swift",
    };
    // `AddTargetTypeLinkerFlags` and `AddPerLanguageLinkFlags` are two entries.
    let mut linker_flags = BString::default();
    if include_linker_flags {
        let base = [b"CMAKE_", kind.flag_class(), b"_LINKER_FLAGS"].concat();
        let configured = [base.as_slice(), b"_", &config.0.to_ascii_uppercase()].concat();
        for key in [&base, &configured] {
            if let Some(value) = definition(model, target.dir, key) {
                append_flag(&mut linker_flags, &wrapper.driver_flags(value));
            }
        }
    }
    push_non_empty(&mut flags, &linker_flags);
    if policy_new(210) {
        let mut language_link_flags = BString::default();
        let base = [b"CMAKE_", language, b"_LINK_FLAGS"].concat();
        let configured = [base.as_slice(), b"_", &config.0.to_ascii_uppercase()].concat();
        for key in [&base, &configured] {
            if let Some(value) = definition(model, target.dir, key) {
                append_flag(&mut language_link_flags, &wrapper.flag_string(value)?);
            }
        }
        push_non_empty(&mut flags, &language_link_flags);
    }
    if kind == LinkKind::Executable {
        let creation = executable_creation_flags(
            model,
            Some(target_id),
            target,
            config,
            language,
            &wrapper,
            policy_new(181),
            usage.as_deref_mut(),
        )?;
        push_non_empty(&mut flags, &creation);
        let extra = executable_extra_flags(model, target, config, language, &wrapper);
        // CMake checks `!extraFlags.empty()` before trimming, so `BUILD_SHARED_LIBS=ON`
        // with no other extra flags emits `{"fragment": "", "role": "flags"}`.
        if !extra.is_empty() {
            flags.push(extra.trim_ascii().into());
        }
        let pic = effective_position_independent(model, target_id, target, config, language, usage);
        let pie = policy.pie_link(pic);
        if !pie.is_empty() {
            push_non_empty(&mut post_flags, &join_link_flags(pie));
        }
    } else {
        let mut extra = BString::default();
        let raw_key = kind.target_flags_property();
        if let Some(value) = target.props.get(raw_key) {
            append_flag(&mut extra, &wrapper.driver_flags(value));
        }
        if let Some(value) = target
            .props
            .get(&[raw_key, b"_", config.0.to_ascii_uppercase().as_slice()].concat())
        {
            append_flag(&mut extra, &wrapper.driver_flags(value));
        }
        push_non_empty(&mut flags, &extra);
    }
    Ok((flags, post_flags, ipo))
}

pub(super) struct LoweredLink {
    pub(super) step: BuildStep,
    pub(super) install_name_dir: BString,
    pub(super) depfile: Option<BString>,
    pub(super) runtime_paths: Option<crate::LinkRuntimePaths>,
    pub(super) extra_outputs: Vec<BString>,
    pub(super) swift_output_file_map: Option<(BString, BString)>,
    pub(super) target_items: Vec<crate::LinkedTargetItem>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Link lowering uses configured artifacts, objects, and usage requirements."
)]
pub(super) fn link(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    artifacts: &ArtifactSet,
    mut step: LinkStep,
    objects: Vec<BString>,
    (resolved, target_inputs): (&ResolvedTarget, Option<&TargetInputs>),
    position_independent: Option<bool>,
    link_languages: &IndexSet<BString>,
    usage: &mut UsageResolver<'_>,
) -> Result<LoweredLink, ResolveError> {
    let sources = target_inputs.map(|inputs| &inputs.sources);
    if step.output.is_empty()
        && let Some(file) = &artifacts.file
    {
        step.output = build_relative(model, file);
    }
    let language = step.language.as_slice();
    let wrapper = LinkerDriver::new(model, target, language);
    let policy_new =
        |policy| target.policies.policies.get(PolicyId::new(policy)) == PolicyStatus::New;
    let parse_flags = |flags: BString| {
        if policy_new(181) {
            wrapper.flag_string(&flags)
        } else {
            Ok(wrapper.driver_flags(&flags))
        }
    };
    let darwin = is_darwin(model, target.dir);
    let msvc = is_msvc(model, target.dir, language);
    let kind = step.kind;
    let policy = Flags::new(model, target, language);
    let ipo = if language == b"CUDA" {
        super::cuda::arch::ipo_enabled(model, target, config, language)
    } else {
        policy.ipo(config)
    };
    let ninja_posix = model
        .generator
        .is_some_and(wefti_model::GeneratorKind::is_ninja)
        && !super::shell::windows_host(model, target.dir);
    let mut driver = language_flags(model, target, config, language);
    let linker_mode = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_LINK_MODE"].concat(),
    )
    .is_some_and(|mode| mode == b"LINKER");
    if kind != LinkKind::StaticArchive && !msvc && !linker_mode {
        driver.extend(policy.ipo_compile(ipo));
    }
    let arch = if kind == LinkKind::StaticArchive && language != b"Swift" {
        Vec::new()
    } else {
        super::apple::arch::flags(model, target, config, language, None)?
    };
    let language_compile_flags = (ninja_posix && kind != LinkKind::Executable).then(|| {
        let mut lang_flags = driver.clone();
        if language == b"CUDA" {
            lang_flags.extend(
                super::cuda::link_flags(model, target, config)
                    .iter()
                    .map(|flag| quote(flag)),
            );
        } else if language == b"HIP" {
            lang_flags.extend(
                super::hip::link_flags(model, target, config)
                    .iter()
                    .map(|flag| quote(flag)),
            );
        } else if language == b"Rust" {
            lang_flags.extend(super::rust::target_flags(target));
        }
        [
            join_link_flags(lang_flags).trim_ascii(),
            b" ",
            join_words(arch.iter().cloned()).as_slice(),
        ]
        .concat()
        .into()
    });
    let split_swift = super::swift::is_split_build(model, target);
    let one_step_swift = language == b"Swift" && super::compile::is_one_step_swift(model, target);
    let swift_group = one_step_swift
        .then(|| {
            resolved
                .compile_groups
                .iter()
                .find(|group| group.language == b"Swift")
        })
        .flatten();
    let driver = if let Some(group) = swift_group {
        let required_standard = target_inputs.and_then(|inputs| {
            inputs
                .standard_requirements
                .get(b"Swift".as_slice())
                .copied()
        });
        join_words(super::compile::swift_compile_flags(
            model,
            target,
            config,
            group,
            required_standard,
            position_independent,
            usage,
        )?)
    } else {
        if language == b"CUDA" {
            driver.extend(
                super::cuda::link_flags(model, target, config)
                    .iter()
                    .map(|flag| quote(flag)),
            );
        } else if language == b"HIP" {
            driver.extend(
                super::hip::link_flags(model, target, config)
                    .iter()
                    .map(|flag| quote(flag)),
            );
        } else if language == b"Rust" {
            driver.extend(super::rust::target_flags(target));
        }
        if language == b"Swift"
            && split_swift
            && kind == LinkKind::Executable
            && let Some((flag, package)) = super::swift::package_flag(model, target)
        {
            driver.extend([flag, quote(&package)]);
        }
        driver.extend(arch);
        join_words(driver)
    };
    let driver = if ninja_posix {
        BString::from(driver.trim_ascii())
    } else {
        driver
    };
    let option = |key: &[u8]| policy.option(key);
    let cmake = || {
        definition(model, target.dir, b"CMAKE_COMMAND").map_or_else(|| "cmake".into(), Clone::clone)
    };
    let mut flags = Vec::new();
    let language_flags = [b"CMAKE_", language, b"_LINK_FLAGS"].concat();
    // CMake has no built-in default: an unset creation flag variable is empty.
    let create = creation_flags(model, target, step.kind, language)
        .cloned()
        .unwrap_or_default();
    flags.push(parse_flags(create)?);
    let include_linker_flags = match kind {
        LinkKind::Executable => language != b"Swift" || (split_swift && policy_new(214)),
        LinkKind::SharedLibrary | LinkKind::ModuleLibrary => language != b"Swift" || split_swift,
        LinkKind::StaticArchive => language != b"Swift",
    };
    if include_linker_flags {
        let base = if kind == LinkKind::SharedLibrary
            && darwin
            && target
                .props
                .get(b"FRAMEWORK")
                .is_some_and(|value| truth::is_on(value))
            && model.generator == Some(wefti_model::GeneratorKind::UnixMakefiles)
        {
            b"CMAKE_MACOSX_FRAMEWORK_LINKER_FLAGS".to_vec()
        } else {
            [b"CMAKE_", kind.flag_class(), b"_LINKER_FLAGS"].concat()
        };
        let configured = [base.as_slice(), b"_", &config.0.to_ascii_uppercase()].concat();
        for key in [&base, &configured] {
            if let Some(value) = definition(model, target.dir, key) {
                flags.push(parse_flags(value.clone())?);
            }
        }
    }
    if kind != LinkKind::StaticArchive && policy_new(210) {
        let configured = [
            language_flags.as_slice(),
            b"_",
            &config.0.to_ascii_uppercase(),
        ]
        .concat();
        for key in [&language_flags, &configured] {
            if let Some(value) = definition(model, target.dir, key) {
                flags.push(wrapper.flag_string(value)?);
            }
        }
    }
    if kind == LinkKind::Executable {
        flags.push(executable_creation_flags(
            model,
            Some(resolved.id),
            target,
            config,
            language,
            &wrapper,
            policy_new(181),
            Some(usage),
        )?);
        flags.push(executable_extra_flags(
            model, target, config, language, &wrapper,
        ));
    } else {
        let raw_flags = kind.target_flags_property();
        flags.extend(
            target
                .props
                .get(raw_flags)
                .map(|flags| wrapper.driver_flags(flags)),
        );
        flags.extend(
            target
                .props
                .get(&[raw_flags, b"_", &config.0.to_ascii_uppercase()].concat())
                .map(|flags| wrapper.driver_flags(flags)),
        );
    }
    for fragment in step
        .fragments
        .iter()
        .filter(|f| f.role == LinkFragmentRole::Flags)
    {
        let value = &fragment.text.value;
        flags.push(if value.starts_with(b"LINKER:") {
            wrapper.argument(value)?
        } else {
            value.clone()
        });
    }
    // CMake adds the linker type flags after the link options.
    let linker = linker_type::select(model, target, config, language, kind, usage)?;
    for flag in linker.flags {
        flags.push(wrapper.argument(&flag)?);
    }
    if kind != LinkKind::StaticArchive {
        let modes = crate::usage::link_options::warning_as_error_options(model, target)
            .map_err(ResolveError::Message)?;
        for mode in modes {
            let prefix = if mode == "DRIVER" {
                let key = [b"CMAKE_", language, b"_LINK_MODE"].concat();
                if definition(model, target.dir, &key).is_none_or(|mode| mode != "DRIVER") {
                    continue;
                }
                b"_COMPILE".as_slice()
            } else {
                b"_LINK"
            };
            let key = [b"CMAKE_", language, prefix, b"_OPTIONS_WARNING_AS_ERROR"].concat();
            for option in definition(model, target.dir, &key)
                .into_iter()
                .flat_map(|value| list::split(value, list::Empty::Drop))
            {
                flags.push(if mode == "DRIVER" {
                    quote(&option)
                } else {
                    wrapper.argument(&option)?
                });
            }
        }
        flags.extend(policy.pie_link(position_independent));
        flags.extend(policy.link(ipo));
    }
    let depfile = ninja_link_depfile(model, target, config, kind, language);
    if let Some((path, depfile_flags)) = &depfile {
        flags.extend(wrapper.depfile_flags(depfile_flags, path)?);
    }
    let lwyu = super::policy_flags::link_what_you_use(model, target, language);
    if let Some(flag) = lwyu {
        flags.push(wrapper.argument(flag)?);
    }
    if kind == LinkKind::SharedLibrary && darwin {
        flags.extend(darwin_versions(model, target, language));
    }
    let mut inputs = objects.clone();
    // `cmNinjaNormalTargetGenerator::WriteLinkStatement`: a Rust link step links
    // each rlib as a crate and compiles the main crate root, an explicit input.
    let rust_link = (language == b"Rust").then(|| {
        let root = target_inputs
            .and_then(|inputs| inputs.rust_main_crate_root.clone())
            .or_else(|| {
                super::rust::main_crate_root(
                    model,
                    usage.source_paths(),
                    target,
                    target.sources.iter().map(|source| &source.value),
                )
            })
            .map(|root| build_relative(model, &root));
        let (crates, natives) = super::rust::link_arguments(&objects, quote);
        (root, crates, natives)
    });
    if let Some((Some(root), ..)) = &rust_link {
        inputs.push(root.clone());
    }
    let mut implicit_inputs = Vec::new();
    let mut before_link = Vec::new();
    if kind != LinkKind::StaticArchive {
        if super::artifacts::is_dll_platform(model, target.dir) {
            let definitions =
                definition_file(model, target, config, usage, sources, &objects, language)?;
            for path in definitions.inputs {
                if !implicit_inputs.contains(&path) {
                    implicit_inputs.push(path);
                }
            }
            flags.extend(definitions.flag);
            before_link.extend(definitions.invocation);
        } else {
            for path in target_definition_files(model, target, sources, false) {
                if !implicit_inputs.contains(&path) {
                    implicit_inputs.push(path);
                }
            }
        }
    }
    let flags = join_link_flags(flags);
    // Ninja trims each variable binding (`cmGlobalNinjaGenerator::WriteBuild`).
    let flags = if model.generator.is_some_and(GeneratorKind::is_ninja) {
        BString::from(flags.trim_ascii())
    } else {
        flags
    };
    let source_paths = || {
        sources.map_or_else(
            || {
                target
                    .sources
                    .iter()
                    .map(|source| join(&model.dir(target.dir).source_dir, &source.value))
                    .collect()
            },
            |sources| sources.iter().cloned().collect::<Vec<_>>(),
        )
    };
    let manifests = source_paths()
        .into_iter()
        .filter(|path| {
            path.last_chunk::<9>()
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".manifest"))
        })
        .map(|path| build_relative(model, &path))
        .collect::<Vec<_>>();
    // `cmNinjaTargetGenerator::ComputeLinkDeps`: manifests are implicit link
    // dependencies, not explicit inputs.
    for path in &manifests {
        if !implicit_inputs.contains(path) {
            implicit_inputs.push(path.clone());
        }
    }
    let manifests = join_words(manifests.iter().map(|path| quote(path)));
    let runtime =
        super::cuda::runtime::host_args(model, target, config, &step, link_languages, usage)?;
    let (libraries, runtime_paths) = link_libraries(
        model,
        target,
        config,
        &step,
        darwin,
        &mut inputs,
        &mut implicit_inputs,
        &wrapper,
        runtime,
        link_languages,
        usage,
        ninja_posix,
    )?;
    let mut explicit_link_depends = Vec::new();
    if kind != LinkKind::StaticArchive {
        for path in frameworks::imported_framework_files(model, target, config, &step, usage) {
            if !inputs.contains(&path) && !implicit_inputs.contains(&path) {
                implicit_inputs.push(path);
            }
        }
        if let Some(id) = model.find_target(target.dir, &target.name) {
            let context = EvalContext {
                config: config.clone(),
                link_language: Some(step.language.clone()),
                ..EvalContext::default()
            };
            for entry in usage
                .collect_property_with(
                    id,
                    b"LINK_DEPENDS",
                    &context,
                    Some(link_property_traversal(target)),
                )?
                .entries
            {
                let path = join(&model.dir(target.dir).source_dir, &entry.value);
                let path = build_relative(model, &path);
                if !implicit_inputs.contains(&path) {
                    implicit_inputs.push(path.clone());
                }
                explicit_link_depends.push(path);
            }
        }
    }
    // `cmGeneratorTarget::HasSOName`: a defined soname flag gives a DLL
    // platform library its file name as the soname.
    let soname = if kind == LinkKind::SharedLibrary {
        artifacts.soname_file.as_ref().or_else(|| {
            let flag = [b"CMAKE_SHARED_LIBRARY_SONAME_", language, b"_FLAG"].concat();
            (definition(model, target.dir, &flag).is_some()
                && !target
                    .props
                    .get(b"NO_SONAME")
                    .is_some_and(|v| truth::is_on(v)))
            .then_some(artifacts.file.as_ref())
            .flatten()
        })
    } else {
        None
    };
    let soname = soname.map(|name| Lexical::new(name).filename());
    let soname_flag = soname.map_or_else(BString::default, |_| {
        definition(
            model,
            target.dir,
            &[b"CMAKE_SHARED_LIBRARY_SONAME_", language, b"_FLAG"].concat(),
        )
        .or_else(|| definition(model, target.dir, b"CMAKE_SHARED_LIBRARY_SONAME_C_FLAG"))
        .cloned()
        .unwrap_or_else(|| {
            if darwin {
                "-install_name".into()
            } else {
                "-Wl,-soname,".into()
            }
        })
    });
    // Ninja trims each variable binding (`cmGlobalNinjaGenerator::WriteVariable`),
    // so a flag such as `-Xlinker -install_name -Xlinker ` loses its last space.
    let soname_flag = if model.generator.is_some_and(GeneratorKind::is_ninja) {
        BString::from(soname_flag.trim_ascii())
    } else {
        soname_flag
    };
    let has_install_name = definition(model, target.dir, b"CMAKE_PLATFORM_HAS_INSTALLNAME")
        .map_or(darwin, |value| truth::is_on(value));
    let install_name_dir = if has_install_name && soname.is_some() {
        install_name_prefix(model, target, artifacts, config, None, usage)?
    } else {
        BString::default()
    };
    let shared_flags_key = [b"CMAKE_SHARED_LIBRARY_", language, b"_FLAGS"].concat();
    let ninja_posix = model.generator.is_some_and(GeneratorKind::is_ninja)
        && !super::shell::windows_host(model, target.dir);
    let quote_path = |path: &[u8]| {
        if ninja_posix {
            super::shell::cmake_posix_quote(path)
        } else {
            quote(path)
        }
    };
    let output = quote_path(&step.output);
    let output_ext = Lexical::new(&step.output).stem_extension(true).1;
    let output_base = quote_path(step.output.strip_suffix(output_ext).unwrap_or(&step.output));
    let object_dir = super::object_dir(model, target, config);
    let swift_defines = swift_group
        .map(|group| super::compile::formatted_defines(model, target, config, group))
        .unwrap_or_default();
    let swift_includes = match swift_group {
        Some(group) => {
            super::compile::formatted_includes(model, target, config, group, Some(usage))?
        }
        None => BString::default(),
    };
    let mut extra_outputs = Vec::new();
    let mut swift_output_file_map = None;
    let mut driver = driver;
    let swift_sources = one_step_swift.then(|| {
        let source_dir = &model.dir(target.dir).source_dir;
        let mut swift_unit_objects = IndexSet::new();
        let mut emitted_objects = IndexSet::new();
        let mut entries = Vec::new();
        let mut map_entries = std::collections::BTreeMap::new();
        for unit in &resolved.compile_units {
            let is_swift = resolved
                .compile_groups
                .get(unit.group)
                .is_some_and(|group| group.language == b"Swift");
            if is_swift {
                let source_path = join(source_dir, &unit.source.value);
                swift_unit_objects.insert(unit.object.as_slice());
                entries.push(source_path.clone());
                if one_step_swift {
                    let input_path = build_relative(model, &source_path);
                    if !inputs.contains(&input_path) {
                        inputs.push(input_path);
                    }
                    if !unit.object.is_empty() && !extra_outputs.contains(&unit.object) {
                        extra_outputs.push(unit.object.clone());
                    }
                    if !unit.object.is_empty() {
                        let (stem, _) = Lexical::new(&source_path).stem_extension(true);
                        let partial_module = join(
                            &object_dir,
                            &[stem, b".swiftmodule~partial.swiftmodule"].concat(),
                        );
                        let mut per_source = std::collections::BTreeMap::new();
                        per_source.insert(
                            "dependencies".into(),
                            wefti_json::Value::string([unit.object.as_slice(), b".d"].concat()),
                        );
                        per_source.insert(
                            "object".into(),
                            wefti_json::Value::string(unit.object.clone()),
                        );
                        per_source.insert(
                            "swiftmodule".into(),
                            wefti_json::Value::string(partial_module),
                        );
                        per_source.insert(
                            "swift-dependencies".into(),
                            wefti_json::Value::string(
                                [unit.object.as_slice(), b".swiftdeps"].concat(),
                            ),
                        );
                        map_entries.insert(source_path, wefti_json::Value::Object(per_source));
                    }
                }
            } else if emitted_objects.insert(unit.object.as_slice()) {
                entries.push(unit.object.clone());
            }
        }
        for object in &objects {
            if !swift_unit_objects.contains(object.as_slice())
                && emitted_objects.insert(object.as_slice())
            {
                entries.push(object.clone());
            }
        }
        if one_step_swift && !map_entries.is_empty() {
            let map_dir = super::swift::output_map_dir(model, &object_dir, config);
            let swift_deps = target
                .props
                .get(b"Swift_DEPENDENCIES_FILE")
                .filter(|value| !value.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    [map_dir.as_slice(), b"/", &target.name, b".swiftdeps"]
                        .concat()
                        .into()
                });
            let mut global = std::collections::BTreeMap::new();
            global.insert(
                "swift-dependencies".into(),
                wefti_json::Value::string(swift_deps),
            );
            let mut root = std::collections::BTreeMap::new();
            root.insert(BString::default(), wefti_json::Value::Object(global));
            root.extend(map_entries);
            let map_path = BString::from([map_dir.as_slice(), b"/output-file-map.json"].concat());
            let json = wefti_json::write_styled(&wefti_json::Value::Object(root), "  ");
            driver = join_words([driver.clone(), "-output-file-map".into(), quote(&map_path)]);
            swift_output_file_map = Some((map_path, json));
        }
        join_words(entries.iter().map(|path| quote(path)))
    });
    let swift_library_name = if one_step_swift {
        Some(super::swift::library_base_name(
            model, target, config, resolved, usage,
        )?)
    } else {
        None
    };
    let swift_module_name = one_step_swift.then(|| super::swift::module_name(target));
    let swift_module = if one_step_swift {
        Some(super::swift::module_path(
            model,
            target,
            config,
            swift_module_name
                .as_ref()
                .map_or(target.name.as_slice(), |value| value.as_slice()),
            usage,
        )?)
    } else {
        None
    };
    let with_exports = kind == LinkKind::Executable
        && target
            .props
            .get(b"ENABLE_EXPORTS")
            .is_some_and(|value| truth::is_on(value));
    let template = if with_exports {
        option(b"LINK_EXECUTABLE_WITH_EXPORTS")
            .filter(|v| !v.is_empty())
            .or_else(|| option(kind.rule_variable()).filter(|v| !v.is_empty()))
    } else if kind == LinkKind::StaticArchive && ipo {
        option(b"CREATE_STATIC_LIBRARY_IPO")
            .filter(|v| !v.is_empty())
            .or_else(|| option(kind.rule_variable()).filter(|v| !v.is_empty()))
    } else {
        option(kind.rule_variable()).filter(|v| !v.is_empty())
    };
    if one_step_swift
        && let Some(module) = &swift_module
        && template.is_some_and(|tpl| {
            tpl.windows(b"<SWIFT_MODULE>".len())
                .any(|window| window == b"<SWIFT_MODULE>")
        })
        && !extra_outputs.contains(module)
    {
        extra_outputs.push(module.clone());
    }
    let lookup = |key: &[u8]| match key {
        b"CMAKE_LINKER" => linker.executable.as_ref().map(|path| quote(path)),
        b"TARGET" => Some(output.clone()),
        b"TARGET_BASE" => Some(output_base.clone()),
        b"OBJECT_DIR" | b"TARGET_SUPPORT_DIR" => Some(quote(&object_dir)),
        b"DEFINES" if language == b"Swift" => Some(swift_defines.clone()),
        b"INCLUDES" if language == b"Swift" => Some(swift_includes.clone()),
        b"SWIFT_SOURCES" => swift_sources.clone(),
        b"SWIFT_MODULE_NAME" => swift_module_name.as_ref().map(|v| quote(v)),
        b"SWIFT_LIBRARY_NAME" => swift_library_name.as_ref().map(|v| quote(v)),
        b"SWIFT_MODULE" => swift_module.as_ref().map(|v| quote(v)),
        b"MANIFESTS" => Some(manifests.clone()),
        b"RUST_MAIN_CRATE_ROOT" => rust_link.as_ref().map(|(root, ..)| {
            root.as_ref()
                .map_or_else(BString::default, |root| quote(root))
        }),
        b"RUST_LINK_CRATES" => rust_link.as_ref().map(|(_, crates, _)| crates.clone()),
        b"RUST_NATIVE_OBJECTS" => rust_link.as_ref().map(|(.., natives)| natives.clone()),
        b"TARGET_SONAME" => Some(soname.map_or_else(BString::default, quote)),
        b"SONAME_FLAG" => Some(soname_flag.clone()),
        b"TARGET_INSTALLNAME_DIR" => Some(if install_name_dir.is_empty() {
            BString::default()
        } else {
            quote(&install_name_dir)
        }),
        b"TARGET_PDB" | b"TARGET_IMPLIB" => Some({
            let file = if key == b"TARGET_PDB" {
                &artifacts.pdb_file
            } else {
                &artifacts.import_file
            };
            file.as_ref()
                .map_or_else(BString::default, |path| quote(path))
        }),
        b"TARGET_VERSION_MAJOR" | b"TARGET_VERSION_MINOR" => Some(
            target
                .props
                .get(b"VERSION")
                .and_then(|v| {
                    v.split(|&b| b == b'.')
                        .nth(usize::from(key == b"TARGET_VERSION_MINOR"))
                })
                .unwrap_or(b"0")
                .into(),
        ),
        b"FLAGS" => Some(driver.clone()),
        b"LANGUAGE_COMPILE_FLAGS" => {
            Some(language_compile_flags.as_ref().unwrap_or(&driver).clone())
        }
        b"LINK_FLAGS" => Some(flags.clone()),
        b"LINK_LIBRARIES" => Some(libraries.clone()),
        key if key == shared_flags_key => Some(
            definition(model, target.dir, key)
                .cloned()
                .unwrap_or_default(),
        ),
        _ => None,
    };
    let expand = |template: &[u8], objects: &[BString]| {
        let objects = join_words(objects.iter().map(|v| quote(v)));
        let template = without_empty_output_flags(template, artifacts);
        let lookup = |key: &[u8]| {
            if key == b"OBJECTS" {
                Some(objects.clone())
            } else {
                lookup(key)
            }
        };
        response::expand(model, target, &step, msvc, &template, lookup)
    };

    let compiler = [b"<CMAKE_", language, b"_COMPILER>"].concat();
    let soname_template: &[u8] = if darwin {
        b" <SONAME_FLAG> <TARGET_INSTALLNAME_DIR><TARGET_SONAME>"
    } else {
        b" <SONAME_FLAG><TARGET_SONAME>"
    };
    let fallback = [
        compiler.as_slice(),
        b" <FLAGS> <LINK_FLAGS>",
        if kind == LinkKind::SharedLibrary {
            soname_template
        } else {
            b""
        },
        b" <OBJECTS> -o <TARGET> <LINK_LIBRARIES>",
    ]
    .concat();

    let (mut invocations, skip_launcher_prefix) = if kind == LinkKind::StaticArchive {
        let archived = archive_commands(
            &step.output,
            &objects,
            cmake(),
            &policy,
            (
                ipo,
                msvc,
                model.generator.is_some_and(GeneratorKind::is_ninja),
                darwin,
            ),
            template,
            expand,
        );
        (archived.invocations, archived.skip_launcher_prefix)
    } else {
        (
            expand(
                template.map_or(fallback.as_slice(), |v| v.as_slice()),
                &objects,
            ),
            0,
        )
    };
    let nmake = model.generator == Some(GeneratorKind::NMakeMakefiles);
    let rule_launcher = target
        .props
        .get(b"RULE_LAUNCH_LINK")
        .or_else(|| {
            model
                .ancestors(target.dir)
                .find_map(|dir| model.dir(dir).props.get(b"RULE_LAUNCH_LINK"))
        })
        .or_else(|| model.global.props.get(b"RULE_LAUNCH_LINK"))
        .map(|value| {
            if !value.windows(2).any(|part| part == b"$<") {
                return Ok(value.clone());
            }
            let handle = model
                .find_target(target.dir, &target.name)
                .map(crate::usage::handle);
            let ctx = EvalContext {
                config: config.clone(),
                current: handle,
                head: handle,
                link_language: Some(step.language.clone()),
                traversal: UsageTraversal::Link,
                ..EvalContext::default()
            };
            let ast = usage.parse_genex(value)?;
            evaluate(&ast, &ctx, &mut usage.host(target.dir))
                .map(|(text, _)| text)
                .map_err(ResolveError::from)
        })
        .transpose()?
        .filter(|value| !value.is_empty())
        .map(|prefix| {
            expand_rule_for(&prefix, nmake, |key| match key {
                b"LANGUAGE" => Some(step.language.clone()),
                b"TARGET_NAME" => Some(quote(&target.name)),
                b"TARGET_TYPE" => Some(target.kind.as_str().into()),
                b"CMAKE_CURRENT_BINARY_DIR" => Some(quote(&model.dir(target.dir).binary_dir)),
                b"CMAKE_BINARY_DIR" => Some(quote(&model.dir(DirId::ROOT).binary_dir)),
                b"TARGET_SUPPORT_DIR" => Some(quote(&super::object_dir(model, target, config))),
                _ => lookup(key),
            })
        });
    if let Some(program) = rule_launcher
        .as_ref()
        .and_then(|prefix| simple_args(prefix)?.into_iter().next())
    {
        for dep in &target.utility_deps {
            if let Some(dependency) = model
                .find_target(target.dir, &dep.value)
                .and_then(|id| model.target(id))
                && let Some(file) = super::compute_artifacts(model, dependency, config).file
                && (program == file || program == build_relative(model, &file))
            {
                inputs.push(build_relative(model, &file));
            }
        }
    }
    for invocation in invocations.iter_mut().skip(skip_launcher_prefix) {
        let command = launcher::Command {
            role: "link",
            config,
            output: &step.output,
            source: None,
            language: &step.language,
        };
        let mut link = std::mem::take(invocation);
        let annotated = response::detach(&mut link, nmake);
        if kind != LinkKind::StaticArchive {
            link = command.launch_tool(model, target, b"_LINKER_LAUNCHER", link, usage)?;
        }
        if let Some(prefix) = &rule_launcher {
            link = rule_command(join_words([prefix.clone(), link.shell_text()]), nmake);
        }
        *invocation = command.wrap(model, target, link);
        if let Some((original, response)) = annotated {
            response::rebase(invocation, &original, response, nmake);
        }
    }
    if lwyu.is_some()
        && let Some(check) = definition(model, target.dir, b"CMAKE_LINK_WHAT_YOU_USE_CHECK")
            .filter(|check| !check.is_empty())
    {
        let program = cmake();
        let mut invocation = direct(
            vec![
                program.clone(),
                "-E".into(),
                "__run_co_compile".into(),
                [b"--lwyu=".as_slice(), check].concat().into(),
                [b"--source=".as_slice(), &step.output].concat().into(),
            ],
            None,
        );
        if !super::shell::windows_host(model, target.dir) {
            invocation.set_shell(
                [
                    super::shell::cmake_posix_quote(&program).as_slice(),
                    b" -E __run_co_compile --lwyu=",
                    super::shell::cmake_posix_quote(check).as_slice(),
                    b" --source=",
                    super::shell::cmake_posix_quote(&step.output).as_slice(),
                ]
                .concat(),
            );
        }
        invocations.push(invocation);
    }
    if kind == LinkKind::SharedLibrary
        && let (Some(file), Some(soname), Some(linker)) = (
            &artifacts.file,
            &artifacts.soname_file,
            &artifacts.linker_file,
        )
        && (file != soname || soname != linker)
    {
        invocations.push(direct(
            vec![
                cmake(),
                "-E".into(),
                "cmake_symlink_library".into(),
                step.output.clone(),
                build_relative(model, soname),
                build_relative(model, linker),
            ],
            None,
        ));
    }
    if kind == LinkKind::Executable
        && let (Some(file), Some(linker)) = (&artifacts.file, &artifacts.linker_file)
        && file != linker
        && artifacts.import_file.as_ref() != Some(linker)
    {
        invocations.push(direct(
            vec![
                cmake(),
                "-E".into(),
                "cmake_symlink_executable".into(),
                step.output.clone(),
                build_relative(model, linker),
            ],
            None,
        ));
    }
    before_link.append(&mut invocations);
    implicit_inputs.retain(|path| explicit_link_depends.contains(path) || !inputs.contains(path));
    let target_items = if kind == LinkKind::StaticArchive {
        Vec::new()
    } else {
        collect_linked_target_items(model, target, config, &step.language, usage)
    };
    Ok(LoweredLink {
        step: BuildStep::Link {
            implicit_inputs,
            inputs,
            step,
            invocations: before_link,
        },
        install_name_dir,
        depfile: depfile.map(|(path, _)| path),
        runtime_paths,
        extra_outputs,
        swift_output_file_map,
        target_items,
    })
}

fn collect_linked_target_items(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &BString,
    usage: &mut UsageResolver<'_>,
) -> Vec<crate::LinkedTargetItem> {
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return Vec::new();
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(language.clone()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_item = |item: &crate::usage::ResolvedLinkItem| {
        let crate::usage::ResolvedLinkKind::Library(dep_id) = item.kind else {
            return;
        };
        let Some(dep) = model.target(dep_id) else {
            return;
        };
        let is_framework = is_darwin(model, dep.dir)
            && matches!(
                crate::ide::bundle_kind(dep),
                crate::ide::BundleKind::Framework { .. }
            );
        // The Ninja generator reads the paths of shared libraries only. Keep
        // one item for each linked target, because the generator also checks
        // whether a link step has items at all.
        let (full_path, link_artifact) = if dep.kind != TargetKind::SharedLibrary {
            (BString::default(), BString::default())
        } else if dep.is_imported() {
            let arts = super::compute_artifacts(model, dep, config);
            let full = arts
                .file
                .as_ref()
                .or(arts.linker_file.as_ref())
                .map(|path| build_relative(model, path))
                .unwrap_or_default();
            let artifact = arts
                .import_file
                .as_ref()
                .or(arts.linker_file.as_ref())
                .or(arts.file.as_ref())
                .map(|path| build_relative(model, path))
                .unwrap_or_default();
            (full, artifact)
        } else {
            let full = usage
                .artifact(
                    dep_id,
                    wefti_genex::ArtifactKind::LinkerLibraryFile,
                    wefti_genex::ArtifactPart::Full,
                    config,
                )
                .or_else(|| {
                    usage.artifact(
                        dep_id,
                        wefti_genex::ArtifactKind::LinkerFile,
                        wefti_genex::ArtifactPart::Full,
                        config,
                    )
                })
                .or_else(|| {
                    usage.artifact(
                        dep_id,
                        wefti_genex::ArtifactKind::File,
                        wefti_genex::ArtifactPart::Full,
                        config,
                    )
                })
                .map(|path| build_relative(model, &path))
                .unwrap_or_default();
            let artifact = usage
                .artifact(
                    dep_id,
                    wefti_genex::ArtifactKind::ImportFile,
                    wefti_genex::ArtifactPart::Full,
                    config,
                )
                .or_else(|| {
                    usage.artifact(
                        dep_id,
                        wefti_genex::ArtifactKind::File,
                        wefti_genex::ArtifactPart::Full,
                        config,
                    )
                })
                .or_else(|| {
                    usage.artifact(
                        dep_id,
                        wefti_genex::ArtifactKind::LinkerFile,
                        wefti_genex::ArtifactPart::Full,
                        config,
                    )
                })
                .map(|path| build_relative(model, &path))
                .unwrap_or_default();
            (full, artifact)
        };
        out.push(crate::LinkedTargetItem {
            target: dep_id,
            kind: dep.kind,
            is_framework,
            full_path,
            link_artifact,
        });
    };
    for item in &items {
        if let crate::usage::ResolvedLinkKind::Group { members, .. } = &item.kind {
            for member in members {
                push_item(member);
            }
        } else {
            push_item(item.as_ref());
        }
    }
    out
}

fn ninja_link_depfile<'a>(
    model: &'a ProjectModel,
    target: &Target,
    config: &ConfigId,
    kind: LinkKind,
    language: &[u8],
) -> Option<(BString, &'a BString)> {
    let language_setting =
        |suffix: &[u8]| definition(model, target.dir, &[b"CMAKE_", language, suffix].concat());
    if !model
        .generator
        .is_some_and(wefti_model::GeneratorKind::is_ninja)
        || kind == LinkKind::StaticArchive
        || target
            .props
            .get(b"LINK_DEPENDS_NO_SHARED")
            .is_some_and(|value| truth::is_on(value))
        || definition(model, target.dir, b"CMAKE_LINK_DEPENDS_USE_LINKER")
            .is_some_and(|value| !truth::is_on(value))
        || !language_setting(b"_LINK_DEPENDS_USE_LINKER").is_some_and(|value| truth::is_on(value))
        || !language_setting(b"_LINKER_DEPFILE_FORMAT").is_some_and(|value| value == b"gcc")
    {
        return None;
    }
    let flags = language_setting(b"_LINKER_DEPFILE_FLAGS").filter(|value| !value.is_empty())?;
    Some((
        join(&super::object_dir(model, target, config), b"link.d"),
        flags,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Runtime libraries follow explicit link fragments."
)]
fn link_libraries(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    step: &LinkStep,
    darwin: bool,
    inputs: &mut Vec<BString>,
    implicit_inputs: &mut Vec<BString>,
    wrapper: &LinkerDriver<'_>,
    runtime_args: Vec<BString>,
    link_languages: &IndexSet<BString>,
    usage: &mut UsageResolver<'_>,
    ninja_posix: bool,
) -> Result<(BString, Option<crate::LinkRuntimePaths>), ResolveError> {
    if step.kind == LinkKind::StaticArchive {
        return Ok((BString::default(), None));
    }
    let link_fragments = step
        .fragments
        .iter()
        .filter(|f| f.role != LinkFragmentRole::Flags);
    let windows = super::shell::windows_host(model, target.dir);
    let mut libraries = step_libraries(model, target, config, step, usage, windows);
    // A bare spelling such as `other.lib` can be a plain library name, which is no file.
    if libraries
        .iter()
        .any(|path| !path.contains(&b'/') && !path.contains(&b'\\'))
    {
        let names = plain_library_names(model, target, config, step, usage, windows);
        libraries.retain(|path| !names.contains(path));
    }
    let feature_files =
        feature_wrapped_library_files(model, target, config, step, usage, &libraries, windows);
    libraries.extend(feature_files);
    let named = frameworks::named_framework_files(model, target, config, step, &libraries, usage);
    libraries.extend(named);
    let runtime = rpath::runtime_libraries(model, target, config, step, &libraries, usage)?;
    let runtime_flags =
        rpath::link_flags(model, target, config, step, usage, &runtime, link_languages)?;
    let mut rpaths = runtime_flags.rpath;
    if ninja_posix && rpaths.len() > 1 {
        rpaths = vec![join_words(rpaths)];
    }
    let runtime_paths = crate::LinkRuntimePaths {
        rpath: (!rpaths.is_empty()).then(|| join_words(rpaths.iter().cloned())),
        rpath_link: runtime_flags.rpath_link.clone(),
    };
    let link_object_files = if libraries.iter().any(|path| is_object_file_path(path)) {
        crate::resolve_link::link_interface_object_files(
            model,
            target,
            config,
            &step.language,
            usage,
        )
    } else {
        IndexSet::new()
    };
    if link_object_files.is_empty() {
        inputs.extend(libraries);
    } else {
        for path in libraries {
            if link_object_files.contains(&path) {
                if !implicit_inputs.contains(&path) {
                    implicit_inputs.push(path);
                }
            } else {
                inputs.push(path);
            }
        }
    }
    inputs.extend(runtime.link_stubs.iter().cloned());
    for path in loader_files(model, target, step, windows) {
        if !implicit_inputs.contains(&path) {
            implicit_inputs.push(path);
        }
    }
    let (mut arguments, mut rpaths) = if darwin {
        (Vec::new(), Some(rpaths))
    } else {
        (rpaths, None)
    };
    let mut framework_paths = Vec::new();
    let mut library_paths = Vec::new();
    for fragment in link_fragments {
        if ninja_posix {
            let paths = match fragment.role {
                LinkFragmentRole::LibraryPath => Some(&mut library_paths),
                LinkFragmentRole::FrameworkPath => Some(&mut framework_paths),
                _ => None,
            };
            if let Some(paths) = paths {
                paths.push(wrapper.argument(&fragment.text.value)?);
                continue;
            }
        }
        if darwin && fragment.role == LinkFragmentRole::Libraries {
            arguments.extend(rpaths.take().into_iter().flatten());
        }
        arguments.push(wrapper.argument(&fragment.text.value)?);
    }
    arguments.extend(rpaths.into_iter().flatten());
    arguments.extend(runtime.link_stubs.iter().map(|file| quote(file)));
    arguments.extend(runtime_args.iter().map(|arg| quote(arg)));
    arguments.extend(runtime_flags.rpath_link);
    if let Some(standard) = definition(
        model,
        target.dir,
        &[b"CMAKE_", step.language.as_slice(), b"_STANDARD_LIBRARIES"].concat(),
    ) {
        arguments.push(wrapper.driver_flags(standard));
    }
    let runtime_paths = Some(runtime_paths);
    if !ninja_posix {
        return Ok((join_words(arguments), runtime_paths));
    }
    let frameworks = join_words(framework_paths);
    let directories = library_paths.join(b"   ".as_slice());
    let libraries = arguments
        .iter()
        .filter(|arg| !arg.is_empty())
        .map(|argument| argument.as_slice())
        .collect::<Vec<_>>()
        .join(b"  ".as_slice());
    let mut line = frameworks;
    if !line.is_empty() && !directories.is_empty() {
        line.extend_from_slice(b"  ");
    }
    line.extend_from_slice(&directories);
    line.push(b' ');
    line.extend_from_slice(&libraries);
    Ok((line, runtime_paths))
}

fn darwin_versions(model: &ProjectModel, target: &Target, language: &[u8]) -> Vec<BString> {
    let current = target
        .props
        .get(b"MACHO_CURRENT_VERSION")
        .or_else(|| target.props.get(b"VERSION"));
    let compatibility = target
        .props
        .get(b"MACHO_COMPATIBILITY_VERSION")
        .or_else(|| target.props.get(b"SOVERSION"));
    let mut flags = Vec::new();
    for (value, key, fallback) in [
        (
            compatibility,
            b"OSX_COMPATIBILITY_VERSION_FLAG".as_slice(),
            b"-compatibility_version ".as_slice(),
        ),
        (current, b"OSX_CURRENT_VERSION_FLAG", b"-current_version "),
    ] {
        if let Some(value) = value.and_then(|v| macho_version(v)) {
            let flag = Flags::new(model, target, language)
                .option(key)
                .map_or(fallback, |v| v.as_slice());
            if !flag.is_empty() {
                flags.push([flag, quote(&value).as_slice()].concat().into());
            }
        }
    }
    flags
}

fn macho_version(value: &[u8]) -> Option<BString> {
    let mut version = value;
    let mut parts = [0; 3];
    for part in &mut parts {
        let input = version.trim_start_with(|ch| ch.is_ascii_whitespace() || ch == '\u{000b}');
        let (negative, digits) = match input.split_first() {
            Some((b'-', rest)) => (true, rest),
            Some((b'+', rest)) => (false, rest),
            _ => (false, input),
        };
        let end = digits
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let (prefix, rest) = digits.split_at(end);
        if prefix.is_empty() {
            break;
        }
        // Darwin scanf converts the magnitude as an unsigned long, then
        // stores the low bits in the signed int.
        *part = std::str::from_utf8(prefix)
            .ok()
            .and_then(|prefix| prefix.parse::<u64>().ok())
            .map_or(-1, |value| {
                let value = value as i32;
                if negative {
                    value.wrapping_neg()
                } else {
                    value
                }
            });
        let Some(rest) = rest.strip_prefix(b".") else {
            break;
        };
        version = rest;
    }
    let [major, minor, patch] = parts;
    (major > 0 || minor > 0 || patch > 0).then(|| format!("{major}.{minor}.{patch}").into())
}

fn takes_separate_non_file_arg(arg: &[u8]) -> bool {
    matches!(
        arg,
        b"-F"
            | b"-L"
            | b"-l"
            | b"-framework"
            | b"-weak_framework"
            | b"-needed_framework"
            | b"-reexport_framework"
            | b"-lazy_framework"
            | b"-rpath"
            | b"-rpath-link"
            | b"-install_name"
            | b"-syslibroot"
            | b"-isysroot"
            | b"-soname"
            | b"--soname"
            | b"-h"
            | b"-u"
            | b"-e"
            | b"-init"
            | b"-z"
            | b"-T"
            | b"--script"
            | b"-version-script"
            | b"--version-script"
            | b"--dynamic-list"
            | b"-Map"
            | b"-force_load"
            | b"-weak_library"
            | b"-reexport_library"
            | b"-upward_library"
            | b"-needed_library"
            | b"-lazy_library"
            | b"-load_hidden"
            | b"-compatibility_version"
            | b"-current_version"
            | b"-undefined"
            | b"-umbrella"
            | b"-allowable_client"
            | b"-exported_symbols_list"
            | b"-unexported_symbols_list"
            | b"-order_file"
            | b"-alias_list"
            | b"-bundle_loader"
            | b"-segaddr"
            | b"-pagezero_size"
            | b"-stack_size"
    )
}

fn feature_wrapped_library_files(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    step: &LinkStep,
    usage: &mut UsageResolver<'_>,
    existing: &[BString],
    windows: bool,
) -> Vec<BString> {
    let has_wrapped_feature = step.fragments.iter().any(|fragment| {
        fragment.role == LinkFragmentRole::Libraries
            && (fragment.text.value.starts_with(b"-Wl,")
                || fragment.text.value.starts_with(b"LINKER:")
                || fragment.text.value.windows(14).any(|window| {
                    window.eq_ignore_ascii_case(b"/wholearchive:")
                        || window.eq_ignore_ascii_case(b"-wholearchive:")
                })
                || link_fragment_args(&fragment.text.value, windows).is_some_and(|args| {
                    args.iter().any(|arg| {
                        arg.starts_with(b"-Wl,")
                            || takes_separate_non_file_arg(arg)
                            || arg.get(..14).is_some_and(|prefix| {
                                prefix.eq_ignore_ascii_case(b"-wholearchive:")
                                    || prefix.eq_ignore_ascii_case(b"/wholearchive:")
                            })
                    })
                }))
    });
    if !has_wrapped_feature {
        return Vec::new();
    }
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return Vec::new();
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(step.language.clone()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut collect = |item: &crate::usage::ResolvedLinkItem| {
        if item
            .feature
            .as_deref()
            .is_none_or(|feature| feature == b"DEFAULT")
        {
            return;
        }
        let path = match &item.kind {
            crate::usage::ResolvedLinkKind::Raw
                if library_file(&item.text.value)
                    && crate::resolve_link::plain_library_spelling(
                        model,
                        target,
                        &step.language,
                        &item.text.value,
                    )
                    .is_none() =>
            {
                Some(build_relative(model, &item.text.value))
            }
            crate::usage::ResolvedLinkKind::Library(dep) => {
                let producer = model.target(*dep);
                let file = if producer.is_some_and(|producer| {
                    !producer.is_imported()
                        && is_darwin(model, producer.dir)
                        && matches!(
                            crate::ide::bundle_kind(producer),
                            crate::ide::BundleKind::Framework { .. }
                        )
                }) {
                    usage.artifact(
                        *dep,
                        wefti_genex::ArtifactKind::File,
                        wefti_genex::ArtifactPart::Full,
                        config,
                    )
                } else {
                    usage
                        .ide_artifacts(*dep, config)
                        .ok()
                        .and_then(|(artifacts, _)| artifacts.linker_file.or(artifacts.file))
                };
                file.map(|file| build_relative(model, &file))
            }
            _ => None,
        };
        if let Some(path) = path
            && !existing.contains(&path)
            && !files.contains(&path)
        {
            files.push(path);
        }
    };
    for item in &items {
        if let crate::usage::ResolvedLinkKind::Group { members, .. } = &item.kind {
            for member in members {
                collect(member);
            }
        } else {
            collect(item.as_ref());
        }
    }
    files
}

/// Return the link-line spellings of the plain library names that `target` links.
///
/// `cmComputeLinkInformation::AddUserItem` adds no file dependency for a plain name such as
/// `other`, which MSVC spells `other.lib`. A spelling that a full path or an object file also
/// gives, such as `${CMAKE_BINARY_DIR}/other.lib` on a non-Windows Ninja build, is not
/// returned, so that file stays a dependency.
fn plain_library_names(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    step: &LinkStep,
    usage: &mut UsageResolver<'_>,
    windows: bool,
) -> HashSet<BString> {
    let mut names = HashSet::new();
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return names;
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(step.language.clone()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return names;
    };
    let usage: &UsageResolver<'_> = usage;
    let mut files = HashSet::new();
    let mut visit = |item: &crate::usage::ResolvedLinkItem| {
        let value = item.text.value.as_slice();
        match &item.kind {
            crate::usage::ResolvedLinkKind::Raw => {
                if let Some(spelling) = crate::resolve_link::plain_library_spelling(
                    model,
                    target,
                    &step.language,
                    value,
                ) {
                    names.extend(link_fragment_args(&spelling, windows).unwrap_or_default());
                } else if value.contains(&b'/') && !value.starts_with(b"-") {
                    let path = build_relative(model, value);
                    files.insert(BString::from([b"./".as_slice(), &path].concat()));
                    files.insert(path);
                }
            }
            crate::usage::ResolvedLinkKind::ObjectFile => {
                files.insert(crate::resolve_link::object_file_link_path(
                    model, usage, None, config, value,
                ));
            }
            _ => {}
        }
    };
    for item in &items {
        if let crate::usage::ResolvedLinkKind::Group { members, .. } = &item.kind {
            members.iter().for_each(&mut visit);
        } else {
            visit(item.as_ref());
        }
    }
    names.retain(|name| !files.contains(name));
    names
}

/// The executables that a module links with its loader flag. The step depends
/// on them, but they take no part in the runtime path.
fn loader_files(
    model: &ProjectModel,
    target: &Target,
    step: &LinkStep,
    windows: bool,
) -> Vec<BString> {
    let Some(flag) = crate::resolve_link::module_loader_flag(model, target, &step.language) else {
        return Vec::new();
    };
    // A flag of two words, as for Swift, puts the path in the last word.
    let prefix = flag.rsplit(|&byte| byte == b' ').next().unwrap_or_default();
    if prefix.is_empty() {
        return Vec::new();
    }
    step.fragments
        .iter()
        .filter(|fragment| fragment.role == LinkFragmentRole::Libraries)
        .filter_map(|fragment| link_fragment_args(&fragment.text.value, windows))
        .flatten()
        .filter_map(|arg| arg.strip_prefix(prefix).map(BString::from))
        .filter(|path| !path.is_empty())
        .collect()
}

fn is_object_file_path(path: &[u8]) -> bool {
    path.last_chunk::<2>()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".o"))
        || path
            .last_chunk::<4>()
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".obj"))
}

fn link_fragment_args(text: &[u8], windows: bool) -> Option<Vec<BString>> {
    simple_args(text).or_else(|| windows.then(|| super::shell::windows_arguments(text)))
}

/// Return the library files that the link step of `target` depends on, in
/// link order.
///
/// These are the files on the link line, and the files of the libraries that
/// the link line names only as `-l<name>` because they have no SONAME
/// (`cmComputeLinkInformation::AddSharedLibNoSOName`). CMake keeps those files
/// as dependencies and runtime path inputs.
fn step_libraries(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    step: &LinkStep,
    usage: &mut UsageResolver<'_>,
    windows: bool,
) -> Vec<BString> {
    // Each library linked by name has a fragment without a backtrace. An
    // archive step links no library by name.
    let named = if step.kind != LinkKind::StaticArchive
        && step.fragments.iter().any(|fragment| {
            fragment.role == LinkFragmentRole::Libraries && fragment.text.backtrace.is_empty()
        }) {
        crate::resolve_link::no_soname_files(model, target, config, &step.language, usage)
    } else {
        Vec::new()
    };
    linked_libraries(step, windows, &named)
}

/// Return the library files on the link line of `step`. `named` gives the file
/// of each `-l<name>` fragment that links a library without a SONAME. Each
/// such fragment has no backtrace.
fn linked_libraries(step: &LinkStep, windows: bool, named: &[(BString, BString)]) -> Vec<BString> {
    let mut libraries = Vec::new();
    let mut named = named.iter().peekable();
    for fragment in step
        .fragments
        .iter()
        .filter(|f| f.role == LinkFragmentRole::Libraries)
    {
        if fragment.text.backtrace.is_empty()
            && let Some((_, file)) = named.next_if(|(text, _)| *text == fragment.text.value)
        {
            libraries.push(file.clone());
            continue;
        }
        let Some(args) = link_fragment_args(&fragment.text.value, windows) else {
            continue;
        };
        // A raw multi-word `-Wl,...` flag item passed via `target_link_libraries`
        // (for example `"-Wl,--whole-archive /path/libfoo.a"`) is a linker flag,
        // not a Ninja file dependency (`cmComputeLinkInformation::AddItem`).
        if args.len() > 1 && args.first().is_some_and(|arg| arg.starts_with(b"-Wl,")) {
            continue;
        }
        let mut skip_next = false;
        for arg in args {
            if skip_next {
                skip_next = false;
                continue;
            }
            if takes_separate_non_file_arg(&arg) {
                skip_next = true;
                continue;
            }
            if library_file(&arg) {
                libraries.push(arg);
            }
        }
    }
    libraries.extend(named.map(|(_, file)| file.clone()));
    libraries
}

/// Parse `flags` as a Unix command line and replace each `LINKER:` argument
/// with the linker wrapper arguments of `language`.
///
/// This is `cmLocalGenerator::AppendLinkFlagsWithParsing` without its last
/// step: the caller escapes each argument for its build tool. For example,
/// with the Apple Clang wrapper flag `-Xlinker`, `LINKER:-S,-w -Wl,a,b` gives
/// `-Xlinker`, `-S`, `-Xlinker`, `-w`, and `-Wl,a,b`.
///
/// # Errors
///
/// Returns an error when a `LINKER:` argument contains `SHELL:`.
pub fn parse_link_flags(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    flags: &[u8],
) -> Result<Vec<BString>, ResolveError> {
    expand_linker_wrapper(
        model,
        target,
        language,
        wefti_base::cmdline::split_unix(flags),
    )
}

/// Replace each `LINKER:` item of `items` with the linker wrapper arguments of
/// `language` (`cmGeneratorTarget::ResolveLinkerWrapper`).
fn expand_linker_wrapper(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    items: Vec<BString>,
) -> Result<Vec<BString>, ResolveError> {
    let wrapper = crate::usage::link_options::Wrapper::new(model, target, language, b"LINKER");
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.extend(wrapper.expand(&item)?);
    }
    Ok(out)
}

/// The kind of link step that `cmLocalGenerator::AppendLinkerTypeFlags` and
/// `AppendWarningAsErrorLinkerFlags` accept, or `None` for other targets.
fn linker_flag_kind(kind: TargetKind) -> Option<LinkKind> {
    match kind {
        TargetKind::Executable => Some(LinkKind::Executable),
        TargetKind::SharedLibrary => Some(LinkKind::SharedLibrary),
        TargetKind::ModuleLibrary => Some(LinkKind::ModuleLibrary),
        _ => None,
    }
}

/// The flags of `cmLocalGenerator::AppendLinkerTypeFlags`: the value of
/// `CMAKE_<LANG>_USING_LINKER_<TYPE>` for the `LINKER_TYPE` of `target`,
/// with each `LINKER:` item expanded.
///
/// CMake appends these flags without escape. The result is empty for a
/// target that does not link, and when `CMAKE_<LANG>_LINK_MODE` is not
/// `DRIVER`. For example, `LINKER_TYPE` `APPLE_CLASSIC` with Apple Clang
/// gives `-fuse-ld=ld`, `-Xlinker`, and `-ld_classic`.
///
/// # Errors
///
/// Returns an error when the `LINKER_TYPE` generator expression fails, or
/// when no `CMAKE_<LANG>_USING_LINKER_<TYPE>` variable exists for a type
/// other than `DEFAULT`.
pub fn linker_type_flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> Result<Vec<BString>, ResolveError> {
    let Some(kind) = linker_flag_kind(target.kind) else {
        return Ok(Vec::new());
    };
    let mode = [b"CMAKE_", language, b"_LINK_MODE"].concat();
    if definition(model, target.dir, &mode).is_some_and(|mode| mode != "DRIVER") {
        return Ok(Vec::new());
    }
    // Only a `LINKER_TYPE` value needs generator expression evaluation, so
    // make the resolver only for it. Without the property, the type is `DEFAULT`.
    let flags = if target.props.get(b"LINKER_TYPE").is_some() {
        let mut usage = UsageResolver::new(model);
        linker_type::select(model, target, config, language, kind, &mut usage)?.flags
    } else {
        let key = [b"CMAKE_", language, b"_USING_LINKER_DEFAULT"].concat();
        definition(model, target.dir, &key)
            .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop))
    };
    expand_linker_wrapper(model, target, language, flags)
}

/// The flags of `cmLocalGenerator::AppendWarningAsErrorLinkerFlags` for the
/// `LINK_WARNING_AS_ERROR` property of `target`, before escape.
///
/// The `DRIVER` mode adds `CMAKE_<LANG>_COMPILE_OPTIONS_WARNING_AS_ERROR`
/// when `CMAKE_<LANG>_LINK_MODE` is `DRIVER`. The `LINKER` mode adds
/// `CMAKE_<LANG>_LINK_OPTIONS_WARNING_AS_ERROR` with each `LINKER:` item
/// expanded. For example, `ON` with Apple Clang gives `-Werror`, `-Xlinker`,
/// and `-fatal_warnings`.
///
/// # Errors
///
/// Returns an error when `LINK_WARNING_AS_ERROR` has a value other than a
/// boolean, `DRIVER`, or `LINKER`.
pub fn link_warning_as_error_flags(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
) -> Result<Vec<BString>, ResolveError> {
    let modes = crate::usage::link_options::warning_as_error_options(model, target)
        .map_err(ResolveError::Message)?;
    let mut flags = Vec::new();
    for mode in modes {
        let driver = mode == "DRIVER";
        if driver {
            let key = [b"CMAKE_", language, b"_LINK_MODE"].concat();
            if definition(model, target.dir, &key).is_none_or(|mode| mode != "DRIVER") {
                continue;
            }
        }
        let class: &[u8] = if driver { b"_COMPILE" } else { b"_LINK" };
        let key = [b"CMAKE_", language, class, b"_OPTIONS_WARNING_AS_ERROR"].concat();
        let options = definition(model, target.dir, &key)
            .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop));
        if driver {
            flags.extend(options);
        } else {
            flags.extend(expand_linker_wrapper(model, target, language, options)?);
        }
    }
    Ok(flags)
}

/// The `STATIC_LIBRARY_OPTIONS` of `target` for `config`, before escape
/// (`cmGeneratorTarget::GetStaticLibraryLinkOptions`).
///
/// CMake evaluates the property, drops repeated items, splits each `SHELL:`
/// item as a Unix command line, and expands each `ARCHIVER:` item. A static
/// library and an object library both use these options.
///
/// # Errors
///
/// Returns an error when the generator expression evaluation fails, or when
/// an `ARCHIVER:` item contains `SHELL:`.
pub fn static_library_options(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> Result<Vec<BString>, ResolveError> {
    const PROPERTY: &[u8] = b"STATIC_LIBRARY_OPTIONS";
    let Some(value) = target.props.get(PROPERTY) else {
        return Ok(Vec::new());
    };
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return Ok(Vec::new());
    };
    let mut usage = UsageResolver::new(model);
    let value = usage.eval_ide_property(
        id,
        PROPERTY,
        value,
        &EvalContext {
            config: config.clone(),
            head: Some(crate::usage::handle(id)),
            link_language: Some(language.into()),
            ..EvalContext::default()
        },
    )?;
    let wrapper = crate::usage::link_options::Wrapper::new(model, target, language, b"ARCHIVER");
    let mut seen = HashSet::new();
    let mut options = Vec::new();
    for item in list::split(&value, list::Empty::Drop) {
        if !seen.insert(item.clone()) {
            continue;
        }
        let args = item
            .strip_prefix(b"SHELL:")
            .map_or_else(|| vec![item.clone()], wefti_base::cmdline::split_unix);
        for arg in args {
            options.extend(wrapper.expand(&arg)?);
        }
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use wefti_model::{DirId, ProjectModel, Target, TargetKind, TargetOrigin};

    use super::*;

    #[test]
    fn macho_versions_use_signed_decimal_prefixes() {
        for (input, expected) in [
            ("1.11.2-PRE-GIT", Some("1.11.2")),
            ("1.2beta.3", Some("1.2.0")),
            ("alpha.2.3", None),
            ("1", Some("1.0.0")),
            ("0.0.0", None),
            ("", None),
            ("-1.-2.-3", None),
            (" -1. +2.3", Some("-1.2.3")),
            ("\x0b+1.2.3", Some("1.2.3")),
            ("1 .2.3", Some("1.0.0")),
            ("2147483648.2.3", Some("-2147483648.2.3")),
            ("18446744073709551616.2.3", Some("-1.2.3")),
        ] {
            assert_eq!(macho_version(input.as_bytes()), expected.map(BString::from));
        }
        let model = ProjectModel::default();
        let mut target = Target::new(
            "lib".into(),
            TargetKind::SharedLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target.props.set("VERSION".into(), "1.2.3-rc".into());
        assert_eq!(
            darwin_versions(&model, &target, b"C"),
            ["-current_version 1.2.3"]
        );
        target.props.set("SOVERSION".into(), "A".into());
        target.props.set("MACHO_CURRENT_VERSION".into(), "".into());
        assert!(darwin_versions(&model, &target, b"C").is_empty());
        target
            .props
            .set("MACHO_COMPATIBILITY_VERSION".into(), "+2.3".into());
        assert_eq!(
            darwin_versions(&model, &target, b"C"),
            ["-compatibility_version 2.3.0"]
        );
    }

    #[test]
    fn darwin_link_keeps_repeated_flags_from_platform_and_user()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;
        use wefti_host::PureHost;
        use wefti_model::BT;

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.generator = Some(GeneratorKind::Ninja);
        for (name, value) in [
            ("CMAKE_SYSTEM_NAME", "Darwin"),
            (
                "CMAKE_SHARED_LIBRARY_CREATE_C_FLAGS",
                "-dynamiclib -Wl,-headerpad_max_install_names",
            ),
            (
                "CMAKE_SHARED_LINKER_FLAGS",
                "-Wl,-search_paths_first -Wl,-headerpad_max_install_names",
            ),
        ] {
            model.global.props.set(name.into(), value.into());
        }
        for (name, framework) in [("lib", "OFF"), ("fw", "ON")] {
            let mut target = Target::new(
                name.into(),
                TargetKind::SharedLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            );
            target.props.set("FRAMEWORK".into(), framework.into());
            target
                .sources
                .push(BT::new("a.c".into(), Default::default()));
            model.add_target(target)?;
        }
        let host = PureHost::default();
        host.seed_file(Path::new("/src/a.c"), b"")?;
        let result = crate::resolve(&model, &host, &[])?;
        let commands: Vec<_> = result
            .graphs
            .iter()
            .flat_map(|graph| &graph.steps)
            .filter_map(|step| match step {
                crate::BuildStep::Link { invocations, .. } => invocations.first(),
                _ => None,
            })
            .collect();
        assert_eq!(commands.len(), 2);
        for command in commands {
            let flags: Vec<_> = command
                .argv()
                .iter()
                .filter_map(|arg| {
                    matches!(
                        arg.as_slice(),
                        b"-Wl,-headerpad_max_install_names" | b"-Wl,-search_paths_first"
                    )
                    .then_some(arg.as_slice())
                })
                .collect();
            assert_eq!(
                flags,
                [
                    b"-Wl,-headerpad_max_install_names".as_slice(),
                    b"-Wl,-search_paths_first",
                    b"-Wl,-headerpad_max_install_names",
                ]
            );
        }
        Ok(())
    }

    /// Return the file inputs of the `app` link step, with `app` linking `items`.
    fn app_link_files(
        system: &[(&str, &str)],
        items: &[&str],
    ) -> Result<Vec<BString>, Box<dyn std::error::Error>> {
        use wefti_host::PureHost;
        use wefti_model::{BT, LinkItem};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.generator = Some(GeneratorKind::Ninja);
        for &(name, value) in system {
            model.global.props.set(name.into(), value.into());
        }
        let mut app = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        app.sources
            .push(BT::new("main.c".into(), Default::default()));
        app.usage.link_libraries = Some(
            items
                .iter()
                .map(|&item| LinkItem {
                    text: BT::new(item.into(), Default::default()),
                    lookup_dir: DirId::ROOT,
                    opens_lookup_scope: false,
                    closes_lookup_scope: false,
                    scope: None,
                })
                .collect(),
        );
        model.add_target(app)?;
        let host = PureHost::default();
        host.seed_file(
            std::path::Path::new("/src/main.c"),
            b"int main(void){return 0;}\n",
        )?;
        let result = crate::resolve(&model, &host, &[])?;
        let (inputs, implicit_inputs) = result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Link {
                    step,
                    inputs,
                    implicit_inputs,
                    ..
                } if step.output.ends_with(b"app.exe") || step.output == "app" => {
                    Some((inputs, implicit_inputs))
                }
                _ => None,
            })
            .ok_or("missing app link step")?;
        Ok(inputs.iter().chain(implicit_inputs).cloned().collect())
    }

    const MSVC: &[(&str, &str)] = &[
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER", "cl.exe"),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
    ];

    #[test]
    fn msvc_plain_library_names_are_not_ninja_link_inputs_but_build_root_files_are()
    -> Result<(), Box<dyn std::error::Error>> {
        let files = app_link_files(MSVC, &["other", "SLD", "/out/foo.obj", "/out/foo.lib"])?;
        for name in ["other.lib", "SLD.lib"] {
            assert!(
                !files.iter().any(|file| file == name),
                "{name} in {files:?}"
            );
        }
        assert!(files.iter().any(|file| file == "foo.obj"), "{files:?}");
        assert!(
            files
                .iter()
                .any(|file| file == "foo.lib" || file == "./foo.lib"),
            "{files:?}"
        );
        Ok(())
    }

    #[test]
    fn build_root_msvc_named_files_stay_ninja_link_inputs_without_a_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let linux = [
            ("CMAKE_SYSTEM_NAME", "Linux"),
            ("CMAKE_C_COMPILER", "/usr/bin/cc"),
            ("CMAKE_C_COMPILER_ID", "GNU"),
        ];
        // `/out/foo.lib` and `/out/bar.obj` shorten to `foo.lib` and `bar.obj` in the build
        // root. The plain name `foo.lib` has the same spelling, but the full path stays.
        let files = app_link_files(
            &linux,
            &["/out/foo.lib", "/out/bar.obj", "foo.lib", "baz.lib"],
        )?;
        assert!(files.iter().any(|file| file == "foo.lib"), "{files:?}");
        assert!(files.iter().any(|file| file == "bar.obj"), "{files:?}");
        assert!(!files.iter().any(|file| file == "baz.lib"), "{files:?}");
        Ok(())
    }

    #[test]
    fn append_flag_skips_whitespace_only_and_preserves_non_blank_spaces() {
        let mut out = BString::default();
        append_flag(&mut out, b"-Wl,--no-undefined");
        append_flag(&mut out, b"   ");
        append_flag(&mut out, b"-Wl,--dependency-file=foo.d");
        assert_eq!(out, "-Wl,--no-undefined -Wl,--dependency-file=foo.d");

        let mut leading = BString::from("-Wl,--export-dynamic ");
        append_flag(&mut leading, b" -Wl,-rpath-link,/foo");
        assert_eq!(leading, "-Wl,--export-dynamic   -Wl,-rpath-link,/foo");
    }

    #[test]
    fn codemodel_link_flags_matches_executable_extra_flags_and_static_flags() {
        let make_model =
            |shared_build: bool, exports: bool, shared_link: &str, link_flags: &str| {
                let mut model = ProjectModel::default();
                model.set_root_dirs("/src".into(), "/out".into());
                model
                    .global
                    .props
                    .set("TARGET_SUPPORTS_SHARED_LIBS".into(), "TRUE".into());
                let root = model.dir_mut(DirId::ROOT);
                root.vars
                    .insert("CMAKE_EXE_LINKER_FLAGS".into(), "-Wl,--elf".into());
                root.vars.insert(
                    "CMAKE_EXE_EXPORTS_C_FLAG".into(),
                    "-Wl,--export-dynamic".into(),
                );
                root.vars.insert(
                    "CMAKE_SHARED_LIBRARY_LINK_C_FLAGS".into(),
                    shared_link.into(),
                );
                if shared_build {
                    root.vars.insert("BUILD_SHARED_LIBS".into(), "ON".into());
                }
                let mut target = Target::new(
                    "app".into(),
                    TargetKind::Executable,
                    TargetOrigin::Normal,
                    DirId::ROOT,
                    Default::default(),
                    Default::default(),
                );
                if exports {
                    target.props.set("ENABLE_EXPORTS".into(), "ON".into());
                }
                if !link_flags.is_empty() {
                    target.props.set("LINK_FLAGS".into(), link_flags.into());
                }
                (model, target)
            };
        let step = LinkStep {
            kind: LinkKind::Executable,
            language: "C".into(),
            fragments: Vec::new(),
            output: "app".into(),
        };
        let cfg = ConfigId("Release".into());

        // e1: BUILD_SHARED_LIBS=ON, no exports, no LINK_FLAGS -> emits empty "" fragment.
        let (mut m, t) = make_model(true, false, "", "");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, post, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(frags, vec![BString::from("-Wl,--elf"), BString::from("")]);
        assert!(post.is_empty());

        // e2: BUILD_SHARED_LIBS=ON, no exports, LINK_FLAGS="-Wl,--lf" -> trimmed "-Wl,--lf".
        let (mut m, t) = make_model(true, false, "", "-Wl,--lf");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, _, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(
            frags,
            vec![BString::from("-Wl,--elf"), BString::from("-Wl,--lf")]
        );

        // e3: BUILD_SHARED_LIBS=ON, ENABLE_EXPORTS=ON, shared_link="", LINK_FLAGS="-Wl,--lf" -> 3 spaces.
        let (mut m, t) = make_model(true, true, "", "-Wl,--lf");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, _, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(
            frags,
            vec![
                BString::from("-Wl,--elf"),
                BString::from("-Wl,--export-dynamic   -Wl,--lf"),
            ]
        );

        // e4: BUILD_SHARED_LIBS=ON, ENABLE_EXPORTS=ON, shared_link="-rdynamic", LINK_FLAGS="-Wl,--lf".
        let (mut m, t) = make_model(true, true, "-rdynamic", "-Wl,--lf");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, _, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(
            frags,
            vec![
                BString::from("-Wl,--elf"),
                BString::from("-Wl,--export-dynamic  -rdynamic  -Wl,--lf"),
            ]
        );

        // e5: BUILD_SHARED_LIBS=OFF, ENABLE_EXPORTS=ON, shared_link="", LINK_FLAGS="-Wl,--lf".
        let (mut m, t) = make_model(false, true, "", "-Wl,--lf");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, _, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(
            frags,
            vec![
                BString::from("-Wl,--elf"),
                BString::from("-Wl,--export-dynamic  -Wl,--lf"),
            ]
        );

        // e6: BUILD_SHARED_LIBS=OFF, ENABLE_EXPORTS=ON, shared_link="-rdynamic", LINK_FLAGS="-Wl,--lf".
        let (mut m, t) = make_model(false, true, "-rdynamic", "-Wl,--lf");
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (frags, _, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(
            frags,
            vec![
                BString::from("-Wl,--elf"),
                BString::from("-Wl,--export-dynamic -rdynamic  -Wl,--lf"),
            ]
        );

        // e7: CMP0083=NEW + POSITION_INDEPENDENT_CODE=ON emits PIE flags in post_flags.
        let (mut m, mut t) = make_model(false, false, "", "");
        let root = m.dir_mut(DirId::ROOT);
        root.vars
            .insert("CMAKE_C_LINK_PIE_SUPPORTED".into(), "YES".into());
        root.vars
            .insert("CMAKE_C_LINK_OPTIONS_PIE".into(), "-fPIE;-pie".into());
        let _ = t
            .policies
            .policies
            .set(PolicyId::new(83), PolicyStatus::New);
        t.props.set("POSITION_INDEPENDENT_CODE".into(), "ON".into());
        let app_id = m.add_target(t).unwrap();
        let t = m.target(app_id).unwrap();
        let (_, post, _) = codemodel_link_flags(&m, app_id, t, &cfg, &step, None).unwrap();
        assert_eq!(post, vec![BString::from("-fPIE -pie")]);

        // e8: $<LINK_ONLY:pic_lib> must NOT leak INTERFACE_POSITION_INDEPENDENT_CODE
        // into File API PIE flags when the linker omits it.
        let (mut m, mut t) = make_model(false, false, "", "");
        let root = m.dir_mut(DirId::ROOT);
        root.vars
            .insert("CMAKE_C_LINK_PIE_SUPPORTED".into(), "YES".into());
        root.vars
            .insert("CMAKE_C_LINK_OPTIONS_PIE".into(), "-fPIE;-pie".into());
        let _ = t
            .policies
            .policies
            .set(PolicyId::new(83), PolicyStatus::New);
        let mut pic_lib = Target::new(
            "pic_lib".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        pic_lib
            .props
            .set("INTERFACE_POSITION_INDEPENDENT_CODE".into(), "ON".into());
        let _ = m.add_target(pic_lib).unwrap();
        t.usage.link_libraries = Some(vec![wefti_model::LinkItem {
            text: wefti_model::BT::new("$<LINK_ONLY:pic_lib>".into(), Default::default()),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        }]);
        let app_id = m.add_target(t).unwrap();
        let mut usage = UsageResolver::new(&m);
        let t = m.target(app_id).unwrap();
        let (_, post_link_only, _) =
            codemodel_link_flags(&m, app_id, t, &cfg, &step, Some(&mut usage)).unwrap();
        assert!(
            post_link_only.is_empty(),
            "$<LINK_ONLY:...> must not leak PIE flags into codemodel: {post_link_only:?}"
        );

        // Static archive includes STATIC_LIBRARY_FLAGS and STATIC_LIBRARY_FLAGS_<CONFIG>.
        let mut sm = ProjectModel::default();
        sm.set_root_dirs("/src".into(), "/out".into());
        let mut st = Target::new(
            "lib".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        st.props
            .set("STATIC_LIBRARY_FLAGS".into(), "-Wl,--st".into());
        st.props
            .set("STATIC_LIBRARY_FLAGS_RELEASE".into(), "-Wl,--strel".into());
        let sid = sm.add_target(st).unwrap();
        let st = sm.target(sid).unwrap();
        let sstep = LinkStep {
            kind: LinkKind::StaticArchive,
            language: "C".into(),
            fragments: Vec::new(),
            output: "libfoo.a".into(),
        };
        let (sfrags, spost, _) = codemodel_link_flags(&sm, sid, st, &cfg, &sstep, None).unwrap();
        assert_eq!(sfrags, vec![BString::from("-Wl,--st -Wl,--strel")]);
        assert!(spost.is_empty());

        // e9: `AddLanguageFlagsForLinking` keeps the language flags as they are
        // and then adds the MSVC runtime library, runtime checks, and debug
        // information format options, in that order.
        let mut vm = ProjectModel::default();
        vm.generator = Some(GeneratorKind::VisualStudio(wefti_model::VsVersion::Vs17));
        vm.set_root_dirs("/src".into(), "/out".into());
        let root = vm.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_CXX_FLAGS", "/DWIN32 /D_WINDOWS"),
            ("CMAKE_CXX_FLAGS_DEBUG", "/Ob0 /Od /RTC1"),
            ("CMAKE_CXX_COMPILER_ID", "MSVC"),
            (
                "CMAKE_MSVC_RUNTIME_LIBRARY_DEFAULT",
                "MultiThreaded$<$<CONFIG:Debug>:Debug>DLL",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_MSVC_RUNTIME_LIBRARY_MultiThreadedDebugDLL",
                "-MDd",
            ),
            (
                "CMAKE_MSVC_DEBUG_INFORMATION_FORMAT_DEFAULT",
                "$<$<CONFIG:Debug,RelWithDebInfo>:ProgramDatabase>",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_MSVC_DEBUG_INFORMATION_FORMAT_ProgramDatabase",
                "-Zi",
            ),
        ] {
            root.vars.insert(key.into(), value.into());
        }
        let vt = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let vid = vm.add_target(vt).unwrap();
        let vt = vm.target(vid).unwrap();
        let vstep = LinkStep {
            kind: LinkKind::Executable,
            language: "CXX".into(),
            fragments: Vec::new(),
            output: "app.exe".into(),
        };
        let debug = ConfigId("Debug".into());
        let (vfrags, _, _) = codemodel_link_flags(&vm, vid, vt, &debug, &vstep, None).unwrap();
        assert_eq!(
            vfrags.first(),
            Some(&BString::from("/DWIN32 /D_WINDOWS /Ob0 /Od /RTC1 -MDd -Zi"))
        );
        // e10: a Swift link rule does not get the codemodel MSVC options.
        let (rule_flags, _) = swift_rule_link_flags(&vm, vid, vt, &debug, &vstep).unwrap();
        assert_eq!(
            rule_flags.first(),
            Some(&BString::from("/DWIN32 /D_WINDOWS /Ob0 /Od /RTC1"))
        );
    }

    #[test]
    fn ninja_static_archive_direct_rule_skips_rm_and_touch_wrappers()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_host::PureHost;

        let make_model = |direct_rule: bool| -> Result<ProjectModel, Box<dyn std::error::Error>> {
            let mut model = ProjectModel::default();
            model.generator = Some(GeneratorKind::Ninja);
            model.set_root_dirs("/src".into(), "/build".into());
            let root = model.dir_mut(DirId::ROOT);
            root.vars
                .insert("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
            root.vars
                .insert("CMAKE_COMMAND".into(), "/usr/bin/cmake".into());
            root.vars.insert("CMAKE_AR".into(), "/usr/bin/ar".into());
            root.vars
                .insert("CMAKE_RANLIB".into(), "/usr/bin/ranlib".into());
            root.vars
                .insert("CMAKE_C_COMPILER".into(), "/usr/bin/cc".into());
            if direct_rule {
                root.vars.insert(
                    "CMAKE_C_CREATE_STATIC_LIBRARY".into(),
                    "<CMAKE_AR> qc <TARGET> <OBJECTS>".into(),
                );
            } else {
                root.vars.insert(
                    "CMAKE_C_ARCHIVE_CREATE".into(),
                    "<CMAKE_AR> qc <TARGET> <LINK_FLAGS> <OBJECTS>".into(),
                );
                root.vars.insert(
                    "CMAKE_C_ARCHIVE_FINISH".into(),
                    "<CMAKE_RANLIB> <TARGET>".into(),
                );
            }
            let mut lib = Target::new(
                "foo".into(),
                TargetKind::StaticLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            );
            lib.sources
                .push(wefti_model::BT::new("a.c".into(), Default::default()));
            model.add_target(lib)?;
            Ok(model)
        };

        let host = PureHost::default();
        host.seed_file(
            std::path::Path::new("/src/a.c"),
            b"int f(void) { return 0; }\n",
        )?;

        let direct_model = make_model(true)?;
        let direct_result = crate::resolve(&direct_model, &host, &[ConfigId::default()])?;
        let direct_graph = direct_result.graphs.first().ok_or("missing direct graph")?;
        let direct_invocations = direct_graph
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Link { invocations, .. } => Some(invocations),
                _ => None,
            })
            .ok_or("missing direct link step")?;
        assert_eq!(direct_invocations.len(), 1);
        assert!(
            !direct_invocations
                .iter()
                .any(|inv| inv.argv().iter().any(|arg| arg == "rm"))
        );
        assert!(
            !direct_invocations
                .iter()
                .any(|inv| inv.argv().iter().any(|arg| arg == "touch"))
        );

        let fallback_model = make_model(false)?;
        let fallback_result = crate::resolve(&fallback_model, &host, &[ConfigId::default()])?;
        let fallback_graph = fallback_result
            .graphs
            .first()
            .ok_or("missing fallback graph")?;
        let fallback_invocations = fallback_graph
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Link { invocations, .. } => Some(invocations),
                _ => None,
            })
            .ok_or("missing fallback link step")?;
        assert_eq!(fallback_invocations.len(), 4);
        assert!(fallback_invocations[0].argv().iter().any(|arg| arg == "rm"));
        assert!(
            fallback_invocations[3]
                .argv()
                .iter()
                .any(|arg| arg == "touch")
        );
        Ok(())
    }
}

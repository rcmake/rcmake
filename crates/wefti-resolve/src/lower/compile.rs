//! Compile flags and compiler rule expansion.

mod lint;
pub(crate) mod msvc;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexSet;
use wefti_base::{BString, list, path_lex::Lexical, shell::quote, truth};
use wefti_genex::{ConfigId, EvalContext};
use wefti_model::{DirId, GeneratorKind, ProjectModel, Target};

use super::artifacts::{compile_pdb, is_darwin};
use super::launcher;
use super::pch::PchFlags;
use super::policy_flags::Flags;
use super::shell::FlagEscape;
use super::shell::{
    cmd_rule_value, join_words, raw_flags, rule_invocations, rule_invocations_with_flags,
};
use super::standard::{LanguageStandard, codemodel_standard, escaped_standard_flag};
use super::{definition, expand_rule, join, object_path, without_trailing_slashes};
use crate::{
    ArtifactSet, BuildStep, CompileGroup, CompileUnit, InterfaceInclude, ResolveError,
    usage::UsageResolver,
};

/// Return whether `target` uses CMake's bundled one-step Swift compilation mode
/// (`CMAKE_Swift_COMPILE_OBJECT` set to `:` and `CMP0157` not `NEW`), where Swift
/// sources are compiled directly by the link step rather than through grouped compile actions.
pub(super) fn is_one_step_swift(model: &ProjectModel, target: &Target) -> bool {
    !super::swift::is_split_build(model, target)
        && definition(model, target.dir, b"CMAKE_Swift_COMPILE_OBJECT")
            .is_some_and(|value| value.trim_ascii() == b":")
}

pub(crate) fn language_flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> Vec<BString> {
    language_flag_values(model, target, config, language)
        .map(|value| raw_flags(model, target.dir, value))
        .collect()
}

pub(super) fn language_flag_values<'a>(
    model: &'a ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> impl Iterator<Item = &'a BString> + use<'a> {
    let base = [b"CMAKE_", language, b"_FLAGS"].concat();
    let configured = (!config.0.is_empty())
        .then(|| [base.as_slice(), b"_", &config.0.to_ascii_uppercase()].concat());
    [
        definition(model, target.dir, &base),
        configured
            .as_deref()
            .and_then(|key| definition(model, target.dir, key)),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !is_cmake_whitespace_only(value))
}

fn is_cmake_whitespace_only(bytes: &[u8]) -> bool {
    // Matches `cmLocalGenerator::AppendFlags` / `kwsysString_isspace`: ASCII whitespace
    // including vertical tab (`\x0b`) and form feed (`\x0c`).
    bytes
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'\x0b' | b'\x0c'))
}

fn compile_flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    required_standard: Option<&[u8]>,
    position_independent: Option<bool>,
    options: (Option<&[u8]>, Option<&mut UsageResolver<'_>>),
) -> Result<Vec<BString>, ResolveError> {
    let parts = compile_flag_parts(
        model,
        target,
        config,
        group,
        required_standard,
        position_independent,
        options,
        FlagText::Build,
    )?;
    Ok(parts.into_iter().flatten().collect())
}

pub(super) fn codemodel_flag_quote(model: &ProjectModel, target: &Target, flag: &[u8]) -> BString {
    if super::shell::windows_host(model, target.dir) {
        return quote(flag);
    }
    if flag.iter().any(|b| matches!(b, b'[' | b']')) {
        let mut quoted = Vec::with_capacity(flag.len() + 2);
        quoted.push(b'"');
        for &byte in flag {
            if matches!(byte, b'\\' | b'"' | b'`' | b'$') {
                quoted.push(b'\\');
            }
            quoted.push(byte);
        }
        quoted.push(b'"');
        return quoted.into();
    }
    super::shell::cmake_posix_quote(flag)
}

/// The inputs of one [`compile_flag_parts`] result, except the model and the
/// target. One [`FlagPartsCache`] holds the results of one target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FlagPartsKey {
    config: ConfigId,
    /// Index of the compile group in `ResolvedTarget::compile_groups`.
    group: usize,
    required_standard: Option<BString>,
    position_independent: Option<bool>,
    architecture: Option<BString>,
    with_usage: bool,
    text: FlagText,
}

/// The [`compile_flag_parts`] results of one target, for each compile group.
///
/// The flag parts do not depend on the source file. All sources of one
/// compile group thus share one result, and the framework search directory
/// walk (`compile_framework_flag_dirs`) runs once for each group, not once
/// for each source.
#[derive(Debug, Default)]
pub(super) struct FlagPartsCache {
    parts: HashMap<FlagPartsKey, [Vec<BString>; 3]>,
    /// The command words that the compile steps of a group share, for each group index.
    prefixes: HashMap<usize, Option<Arc<[BString]>>>,
    system_includes: HashMap<(ConfigId, BString), Arc<HashSet<BString>>>,
    /// The number of results that came from the cache.
    #[cfg(test)]
    hits: usize,
}

impl FlagPartsCache {
    /// Return the slot for the shared command words of the compile group `group`.
    fn prefix_slot(&mut self, group: usize) -> &mut Option<Arc<[BString]>> {
        self.prefixes.entry(group).or_default()
    }

    /// Return the cached parts for `key`, or compute, keep, and return them.
    /// A failed computation keeps nothing.
    fn get_or_compute(
        &mut self,
        key: FlagPartsKey,
        compute: impl FnOnce() -> Result<[Vec<BString>; 3], ResolveError>,
    ) -> Result<[Vec<BString>; 3], ResolveError> {
        if let Some(parts) = self.parts.get(&key) {
            #[cfg(test)]
            {
                self.hits += 1;
            }
            return Ok(parts.clone());
        }
        let parts = compute()?;
        self.parts.insert(key, parts.clone());
        Ok(parts)
    }

    fn system_include_dirs(
        &mut self,
        model: &ProjectModel,
        target: &Target,
        config: &ConfigId,
        language: &BString,
        usage: &mut UsageResolver<'_>,
    ) -> Result<Arc<HashSet<BString>>, ResolveError> {
        let key = (config.clone(), language.clone());
        if let Some(dirs) = self.system_includes.get(&key) {
            return Ok(Arc::clone(dirs));
        }
        let dirs = Arc::new(resolve_system_include_dirs(
            model, target, config, language, usage,
        )?);
        self.system_includes.insert(key, Arc::clone(&dirs));
        Ok(dirs)
    }
}

fn resolve_system_include_dirs(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &BString,
    usage: &mut UsageResolver<'_>,
) -> Result<HashSet<BString>, ResolveError> {
    let Some(target_id) = model.find_target(target.dir, &target.name) else {
        return Ok(HashSet::new());
    };
    let ctx = EvalContext {
        config: config.clone(),
        language: Some(language.clone()),
        ..Default::default()
    };
    usage.collect_system_include_dirs(target_id, &ctx)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FlagText {
    Build,
    CodeModel,
    NMakeRule,
}

/// The compile flags in three parts: the language and standard flags, the Apple
/// architecture flags, and all later flags.
#[expect(
    clippy::too_many_arguments,
    reason = "Compile flag assembly combines standard, architecture, policy, and language rules."
)]
fn compile_flag_parts(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    required_standard: Option<&[u8]>,
    position_independent: Option<bool>,
    (architecture, usage): (Option<&[u8]>, Option<&mut UsageResolver<'_>>),
    text: FlagText,
) -> Result<[Vec<BString>; 3], ResolveError> {
    let language = group.language.as_slice();
    let nmake = text == FlagText::NMakeRule;
    let for_codemodel = text == FlagText::CodeModel;
    // `cmLocalGenerator::AddConfigVariableFlags` appends the language flags
    // as they are. The File API keeps that text; only a build rule of a
    // Windows host splits it into words again.
    let verbatim = nmake || for_codemodel;
    let mut leading = if verbatim {
        language_flag_values(model, target, config, language)
            .cloned()
            .collect()
    } else {
        language_flags(model, target, config, language)
    };
    let language_count = leading.len();
    // `cmLocalXCodeGenerator::AppendFlagEscape` escapes the toolchain options
    // of the File API fragments with the Xcode flag escape.
    let escape = if for_codemodel {
        FlagEscape::codemodel(model)
    } else {
        FlagEscape::Shell
    };
    let standard = escaped_standard_flag(model, target, language, required_standard, escape)?;
    leading.extend(standard);
    let policy = Flags::new(model, target, language).with_escape(escape);
    let ipo = if language == b"CUDA" {
        super::cuda::arch::ipo_enabled(model, target, config, language)
    } else {
        policy.ipo(config)
    };
    leading.extend(policy.ipo_compile(ipo));
    // `cmLocalXCodeGenerator` turns off `EmitUniversalBinaryFlags`, so the File
    // API compile fragments of an Xcode project have no architecture, sysroot,
    // or deployment target flags. The Xcode project gives them. A compile
    // command that wefti runs itself, such as a `try_compile` check, needs them.
    let mut architectures =
        if for_codemodel && model.generator == Some(wefti_model::GeneratorKind::Xcode) {
            Vec::new()
        } else {
            super::apple::arch::flags(model, target, config, language, architecture)?
        };
    let mut usage = usage;
    let mut flags = Vec::new();
    flags.extend(policy.compile(position_independent));
    let quote_gpu = |flag: &BString| {
        if for_codemodel {
            codemodel_flag_quote(model, target, flag)
        } else {
            quote(flag)
        }
    };
    if language == b"CUDA" {
        let cuda_flags = if for_codemodel {
            super::cuda::compile_flags_for_codemodel(model, target, config)
        } else {
            super::cuda::compile_flags(model, target, config)
        };
        flags.extend(cuda_flags.iter().map(quote_gpu));
    } else if language == b"HIP" {
        flags.extend(
            super::hip::compile_flags(model, target, config)
                .iter()
                .map(quote_gpu),
        );
    } else if language == b"Swift" {
        flags.extend(super::swift::target_flags(
            model,
            target,
            config,
            usage.as_deref_mut(),
        )?);
    } else if language == b"Rust" {
        flags.extend(super::rust::target_flags(target));
    }

    flags.extend(
        msvc::runtime_library(model, target, config, language, usage.as_deref_mut())?
            .iter()
            .map(|option| quote(option)),
    );
    flags.extend(
        msvc::runtime_checks(model, target, config, language, usage.as_deref_mut())?
            .iter()
            .map(|option| quote(option)),
    );
    // `cmLocalGenerator::AddLanguageFlags` adds the runtime library, the
    // Watcom runtime library, the runtime checks, and then the debug
    // information format.
    flags.extend(
        msvc::debug_options(model, target, config, language, usage.as_deref_mut())?
            .iter()
            .map(|option| quote(option)),
    );

    // The target creation copied `CMAKE_<LANG>_VISIBILITY_PRESET`, so a later
    // directory value does not apply (`cmLocalGenerator::AddVisibilityPresetFlags`).
    let preset_key = [language, b"_VISIBILITY_PRESET"].concat();
    if let (Some(option), Some(preset)) = (
        policy.option(b"COMPILE_OPTIONS_VISIBILITY"),
        target.props.get(&preset_key),
    ) {
        flags.push(quote(&[option.as_slice(), preset.as_slice()].concat()));
    }
    if target
        .props
        .get(b"VISIBILITY_INLINES_HIDDEN")
        .is_some_and(|v| truth::is_on(v))
        && let Some(option) = policy.option(b"COMPILE_OPTIONS_VISIBILITY_INLINES_HIDDEN")
    {
        flags.push(option.clone());
    }
    policy.append_color(&mut flags);
    if nmake {
        for piece in leading
            .iter_mut()
            .skip(language_count)
            .chain(&mut architectures)
            .chain(&mut flags)
        {
            *piece = cmd_rule_value(piece);
        }
    }
    let define_flags = &model.dir(target.dir).define_flags;
    if !define_flags.iter().all(u8::is_ascii_whitespace) {
        let mut piece = if verbatim {
            define_flags.clone()
        } else {
            raw_flags(model, target.dir, define_flags)
        };
        piece.insert(0, b' ');
        flags.push(piece);
    }
    if is_darwin(model, target.dir)
        && let Some(usage) = usage
        && let Some(target_id) = model.find_target(target.dir, &target.name)
    {
        let dirs = crate::resolve_link::compile_framework_flag_dirs(
            model, target, target_id, config, usage,
        )?;
        if !dirs.is_empty() {
            let system_dirs =
                resolve_system_include_dirs(model, target, config, &group.language, usage)?;
            let mut framework_flags = BString::default();
            for dir in dirs {
                let normalized = crate::usage::includes::normalize_include_separators(&dir);
                let system = system_dirs.contains(&normalized)
                    || group.includes.iter().any(|include| {
                        include.system
                            && Lexical::new(&dir).equal(Lexical::new(&include.path.value))
                    });
                framework_flags
                    .extend_from_slice(&framework_flag(model, target, language, &dir, system));
                framework_flags.push(b' ');
            }
            flags.push(if nmake {
                cmd_rule_value(&framework_flags)
            } else {
                framework_flags
            });
        }
    }
    Ok([leading, architectures, flags])
}

/// Join compile flags as `cmLocalGenerator::GetTargetCompileFlags` does. Each
/// piece keeps its own spaces, a piece of only spaces is skipped, and pieces are
/// separated by one space. Each architecture flag word gets one leading space,
/// also at the start of the string.
fn codemodel_flag_text([leading, architectures, rest]: [Vec<BString>; 3]) -> BString {
    let mut text = BString::default();
    let append = |text: &mut BString, piece: &[u8]| {
        if piece.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        if !text.is_empty() {
            text.push(b' ');
        }
        text.extend_from_slice(piece);
    };
    for piece in &leading {
        append(&mut text, piece);
    }
    for word in &architectures {
        text.push(b' ');
        text.extend_from_slice(word);
    }
    for piece in &rest {
        append(&mut text, piece);
    }
    text
}

/// Compute the compiler flags and language standard for a File API compile group.
pub fn codemodel_compile_info(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    usage: &mut UsageResolver<'_>,
) -> Result<(BString, Option<LanguageStandard>), ResolveError> {
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return Ok((BString::default(), None));
    };
    let context = EvalContext {
        config: config.clone(),
        language: Some(group.language.clone()),
        ..Default::default()
    };
    let features = usage.collect(id, wefti_model::UsageField::CompileFeatures, &context)?;
    let standard =
        super::required_standard_for_target(model, target, &group.language, &features.entries);
    let position_independent = if usage.has_interface_position_independent_code() {
        let language =
            crate::resolve_link::resolve_target_link_language(model, target, id, config, usage);
        super::link::effective_position_independent(
            model,
            id,
            target,
            config,
            language.as_ref().unwrap_or(&group.language),
            Some(usage),
        )
    } else {
        None
    };
    let flags = compile_flag_parts(
        model,
        target,
        config,
        group,
        standard,
        position_independent,
        (None, Some(usage)),
        FlagText::CodeModel,
    )?;
    let standard = codemodel_standard(model, target, &group.language, &features.entries);
    Ok((codemodel_flag_text(flags), standard))
}

fn compile_argument(model: &ProjectModel, target: &Target, prefix: &[u8], value: &[u8]) -> BString {
    if super::shell::windows_host(model, target.dir) {
        if prefix.ends_with(b" ") {
            return [prefix, &quote(value)].concat().into();
        }
        return quote(&[prefix, value].concat());
    }
    [prefix, &super::shell::cmake_posix_quote(value)]
        .concat()
        .into()
}

/// The include directory rule of `cmLocalGenerator::GetIncludeDirectories`
/// (`GetIncludeDirectoriesImplicit` with `stripImplicitDirs`) for one language
/// in one directory.
///
/// The target include directories drop the implicit include directories. The
/// `CMAKE_<LANG>_STANDARD_INCLUDE_DIRECTORIES` then come at the end, also when
/// they are implicit.
#[derive(Clone, Debug, Default)]
pub struct ImplicitIncludes {
    /// The identities of the dropped include directories: the standard include
    /// directories, then the `CMAKE_<LANG>_IMPLICIT_INCLUDE_DIRECTORIES`
    /// except for Fortran, then the excluded `/usr/include`.
    implicit: IndexSet<BString>,
    /// The `CMAKE_<LANG>_STANDARD_INCLUDE_DIRECTORIES`, with forward slashes.
    standard: Vec<BString>,
}

impl ImplicitIncludes {
    /// Read the rule of `language` in `dir`.
    ///
    /// `/usr/include` is also dropped in two cases. For C, CXX, and CUDA, a
    /// directory ends with `/usr/include` but none is `/usr/include`: on macOS,
    /// the SDK holds `/usr/include` in this way. For HIP, no implicit include
    /// directory is known and no standard include directory is `/usr/include`.
    #[must_use]
    pub fn new(model: &ProjectModel, dir: DirId, language: &[u8]) -> Self {
        let paths = |kind: &[u8]| -> Vec<BString> {
            let key = [b"CMAKE_", language, b"_", kind, b"_INCLUDE_DIRECTORIES"].concat();
            definition(model, dir, &key)
                .into_iter()
                .flat_map(|value| list::split(value, list::Empty::Drop))
                .map(|path| {
                    path.iter()
                        .map(|&byte| if byte == b'\\' { b'/' } else { byte })
                        .collect::<Vec<u8>>()
                        .into()
                })
                .collect()
        };
        let standard = paths(b"STANDARD");
        let mut implicit: IndexSet<BString> =
            standard.iter().map(|path| include_identity(path)).collect();
        let usr_include = b"/usr/include".as_slice();
        let mut exclude = false;
        if language != b"Fortran" {
            let dirs = paths(b"IMPLICIT");
            exclude = language == b"HIP" && dirs.is_empty() && !implicit.contains(usr_include);
            implicit.extend(dirs.iter().map(|path| include_identity(path)));
        }
        exclude |= matches!(language, b"C" | b"CXX" | b"CUDA")
            && !implicit.contains(usr_include)
            && implicit.iter().any(|path| path.ends_with(usr_include));
        if exclude {
            implicit.insert(usr_include.into());
        }
        Self { implicit, standard }
    }

    /// Whether the target include directories drop `path` before the standard
    /// include directories come at the end.
    #[must_use]
    pub fn is_implicit(&self, path: &[u8]) -> bool {
        self.implicit.contains(&include_identity(path))
    }

    /// Drop the implicit include directories from `includes` after its first
    /// `keep` entries, then append each standard include directory that is
    /// not in those entries yet. A standard include directory has no backtrace
    /// (`emitDir`) and is always treated as a system include directory
    /// (`cmGlobalGenerator::FinalizeTargetConfiguration`).
    pub fn strip(&self, includes: &mut Vec<InterfaceInclude>, keep: usize) {
        if self.implicit.is_empty() {
            return;
        }
        let mut dropped: HashMap<BString, InterfaceInclude> = HashMap::new();
        let mut index = 0;
        includes.retain(|include| {
            index += 1;
            let identity = include_identity(&include.path.value);
            if index <= keep || !self.implicit.contains(&identity) {
                return true;
            }
            dropped.entry(identity).or_insert_with(|| include.clone());
            false
        });
        let mut emitted: HashSet<BString> = includes
            .iter()
            .skip(keep)
            .map(|include| include.path.value.clone())
            .collect();
        for path in &self.standard {
            let mut include = dropped
                .get(&include_identity(path))
                .cloned()
                .unwrap_or_else(|| InterfaceInclude {
                    path: wefti_model::BT::new(path.clone(), Default::default()),
                    system: true,
                });
            if emitted.insert(include.path.value.clone()) {
                include.path.backtrace = Default::default();
                include.system = true;
                includes.push(include);
            }
        }
    }

    /// Whether `path` is a standard include directory.
    fn is_standard(&self, path: &[u8]) -> bool {
        let identity = include_identity(path);
        self.standard
            .iter()
            .any(|standard| include_identity(standard) == identity)
    }
}

/// Return the comparison identity of an include directory.
pub(crate) fn include_identity(path: &[u8]) -> BString {
    let normalized = Lexical::new(path).normalize();
    without_trailing_slashes(&normalized).into()
}

fn includes(
    model: &ProjectModel,
    target: &Target,
    group: &CompileGroup,
    system_dirs: Option<&HashSet<BString>>,
) -> BString {
    let darwin = is_darwin(model, target.dir);
    let implicit = ImplicitIncludes::new(model, target.dir, &group.language);
    let configured_include = definition(
        model,
        target.dir,
        &[b"CMAKE_INCLUDE_FLAG_", group.language.as_slice()].concat(),
    );
    let include_flag = configured_include
        .filter(|value| !value.is_empty())
        .map_or(b"-I".as_slice(), |value| value.as_slice());
    // `cmLocalGenerator::GetIncludeFlags` reads the system flag and its warning only when
    // the include flag repeats, that is, when `CMAKE_INCLUDE_FLAG_SEP_<LANG>` is not defined.
    let repeat_flag = definition(
        model,
        target.dir,
        &[b"CMAKE_INCLUDE_FLAG_SEP_", group.language.as_slice()].concat(),
    )
    .is_none();
    let system_key = [b"CMAKE_INCLUDE_SYSTEM_FLAG_", group.language.as_slice()].concat();
    let configured_system = definition(model, target.dir, &system_key).filter(|_| repeat_flag);
    let system_flag = match configured_system {
        Some(value) if !value.is_empty() => value.as_slice(),
        Some(_) => include_flag,
        None => {
            if !repeat_flag
                || super::artifacts::is_msvc(model, target.dir, &group.language)
                || configured_include.is_some()
            {
                include_flag
            } else {
                b"-isystem "
            }
        }
    };
    // CMake appends `CMAKE_INCLUDE_SYSTEM_FLAG_<LANG>_WARNING` (`-external:W0` for MSVC) once,
    // after the last include, when a defined system flag (also an empty one) was used.
    let system_warning = configured_system
        .and_then(|_| {
            definition(
                model,
                target.dir,
                &[system_key.as_slice(), b"_WARNING"].concat(),
            )
        })
        .filter(|value| !value.trim_ascii().is_empty());
    let mut system_flag_used = false;
    let mut paths = IndexSet::new();
    let mut frameworks = implicit_frameworks();
    let mut flags = join_words(group.includes.iter().filter_map(|include| {
        let path = clean_include_path(&include.path.value);
        // The standard include directories come at the end of the stripped
        // target include directories, also when they are implicit.
        if (implicit.is_implicit(&path) && !implicit.is_standard(&path))
            || !paths.insert(path.clone())
        {
            return None;
        }
        if darwin && let Some(directory) = framework_directory(&path) {
            let identity = Lexical::new(directory).normalize();
            return frameworks.insert(identity.clone()).then(|| {
                let is_system = system_dirs.map_or(include.system, |dirs| {
                    let key = crate::usage::includes::normalize_include_separators(&identity);
                    dirs.contains(&key)
                });
                framework_flag(model, target, &group.language, directory, is_system)
            });
        }
        let flag = if include.system {
            system_flag_used = true;
            system_flag
        } else {
            include_flag
        };
        Some(compile_argument(model, target, flag, &path))
    }));
    if system_flag_used && let Some(warning) = system_warning {
        flags.push(b' ');
        flags.extend_from_slice(warning);
        flags = flags.trim_ascii_end().into();
    }
    flags
}

fn clean_include_path(path: &[u8]) -> BString {
    let path = without_trailing_slashes(path);
    let lex = Lexical::new(path);
    let root_end = path.len() - lex.relative_part().len();
    let mut result = BString::from(path.get(..root_end).unwrap_or_default());
    let mut parts = lex.components();
    if let Some(first) = parts.next() {
        result.extend_from_slice(first);
    }
    for part in parts {
        result.push(b'/');
        result.extend_from_slice(part);
    }
    result
}

fn framework_directory(path: &[u8]) -> Option<&[u8]> {
    let path = Lexical::new(path);
    path.filename().ends_with(b".framework").then(|| {
        let parent = path.parent();
        if parent.is_empty() {
            b".".as_slice()
        } else {
            parent
        }
    })
}

fn framework_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    directory: &[u8],
    system: bool,
) -> BString {
    let flag = |suffix| definition(model, target.dir, &[b"CMAKE_", language, suffix].concat());
    let prefix = system
        .then(|| flag(b"_SYSTEM_FRAMEWORK_SEARCH_FLAG"))
        .flatten()
        .filter(|value| !value.is_empty())
        .or_else(|| flag(b"_FRAMEWORK_SEARCH_FLAG"))
        .map_or(b"-F".as_slice(), |value| value.as_slice());
    if prefix.ends_with(b" ") {
        [prefix, &quote(directory)].concat().into()
    } else {
        quote(&[prefix, directory].concat())
    }
}

fn implicit_frameworks() -> IndexSet<BString> {
    // CMake's compile include flags omit only `/System/Library/Frameworks`
    // (not SDK framework directories in `CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES`).
    IndexSet::from([BString::from("/System/Library/Frameworks")])
}

pub(super) fn formatted_defines(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
) -> BString {
    let boundary = group.source_define_start.unwrap_or(group.defines.len());
    let (target_defines, source_defines) = group
        .defines
        .split_at_checked(boundary)
        .unwrap_or((&group.defines, &[]));
    let mut target_defs: Vec<&[u8]> = target_defines
        .iter()
        .map(|define| define.value.as_slice())
        .collect();
    target_defs.sort_unstable();
    target_defs.dedup();
    let intdir_define = (model.generator == Some(GeneratorKind::NinjaMultiConfig))
        .then(|| [b"CMAKE_INTDIR=\"".as_slice(), &config.0, b"\""].concat());
    let mut source_defs: Vec<&[u8]> = source_defines
        .iter()
        .map(|define| define.value.as_slice())
        .collect();
    if let Some(intdir) = intdir_define.as_deref() {
        source_defs.push(intdir);
    }
    source_defs.sort_unstable();
    source_defs.dedup();
    let define_key = [b"CMAKE_".as_slice(), &group.language, b"_DEFINE_FLAG"].concat();
    let prefix = definition(model, target.dir, &define_key)
        .filter(|flag| !flag.is_empty())
        .map_or(b"-D".as_slice(), |flag| flag.as_slice());
    let ninja_posix = model.generator.is_some_and(GeneratorKind::is_ninja)
        && !super::shell::windows_host(model, target.dir);
    let format_define = |define: &[u8]| {
        if ninja_posix && let Some(eq) = define.iter().position(|&byte| byte == b'=') {
            let (name, value) = define.split_at(eq + 1);
            let prefix = compile_argument(model, target, prefix, name);
            return [prefix.as_slice(), &super::shell::cmake_posix_quote(value)]
                .concat()
                .into();
        }
        compile_argument(model, target, prefix, define)
    };
    join_words(
        target_defs
            .into_iter()
            .map(format_define)
            .chain(source_defs.into_iter().map(format_define)),
    )
}

pub(super) fn formatted_includes(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    usage: Option<&mut UsageResolver<'_>>,
) -> Result<BString, ResolveError> {
    let system_dirs = if is_darwin(model, target.dir)
        && let Some(usage) = usage
    {
        Some(resolve_system_include_dirs(
            model,
            target,
            config,
            &group.language,
            usage,
        )?)
    } else {
        None
    };
    Ok(includes(model, target, group, system_dirs.as_ref()))
}

pub(super) fn swift_compile_flags(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    required_standard: Option<&[u8]>,
    position_independent: Option<bool>,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<BString>, ResolveError> {
    let mut flags = compile_flags(
        model,
        target,
        config,
        group,
        required_standard,
        position_independent,
        (None, Some(usage)),
    )?;
    let ninja_posix = model.generator.is_some_and(GeneratorKind::is_ninja)
        && !super::shell::windows_host(model, target.dir);
    let quote_option = |value: &[u8]| {
        if ninja_posix {
            super::shell::cmake_posix_quote(value)
        } else {
            quote(value)
        }
    };
    flags.extend(
        group
            .flags
            .iter()
            .filter(|flag| !flag.value.is_empty() && flag.value.as_slice() != b"SHELL:")
            .map(|flag| {
                flag.value
                    .strip_prefix(b"SHELL:")
                    .map_or_else(|| quote_option(&flag.value), BString::from)
            }),
    );
    Ok(flags)
}

struct CompileArguments {
    base_parts: [Vec<BString>; 3],
    extra_flags: Vec<BString>,
    defines: BString,
    includes: BString,
}

pub(super) fn compile_arguments(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    required_standard: Option<&[u8]>,
    source: &[u8],
    position_independent: Option<bool>,
) -> Result<(Vec<BString>, BString, BString), ResolveError> {
    let CompileArguments {
        base_parts,
        extra_flags,
        defines,
        includes,
    } = compile_arguments_for_arch(
        model,
        target,
        config,
        group,
        required_standard,
        source,
        position_independent,
        (None, None),
        None,
        FlagText::Build,
    )?;
    let mut flags: Vec<BString> = base_parts.into_iter().flatten().collect();
    flags.extend(extra_flags);
    Ok((flags, defines, includes))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Architecture-specific compilation uses the normal flag inputs."
)]
fn compile_arguments_for_arch(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    group: &CompileGroup,
    required_standard: Option<&[u8]>,
    source: &[u8],
    position_independent: Option<bool>,
    architecture_and_usage: (Option<&[u8]>, Option<&mut UsageResolver<'_>>),
    flag_cache: Option<(&mut FlagPartsCache, usize)>,
    text: FlagText,
) -> Result<CompileArguments, ResolveError> {
    let language = group.language.as_slice();
    let (architecture, mut usage) = architecture_and_usage;
    let mut flag_cache = flag_cache;
    let system_dirs = if is_darwin(model, target.dir)
        && let Some(usage) = usage.as_deref_mut()
    {
        match flag_cache.as_mut() {
            Some((cache, _)) => {
                Some(cache.system_include_dirs(model, target, config, &group.language, usage)?)
            }
            None => Some(Arc::new(resolve_system_include_dirs(
                model,
                target,
                config,
                &group.language,
                usage,
            )?)),
        }
    } else {
        None
    };
    let compute = |architecture_and_usage| {
        compile_flag_parts(
            model,
            target,
            config,
            group,
            required_standard,
            position_independent,
            architecture_and_usage,
            text,
        )
    };
    let mut base_parts = match flag_cache {
        Some((cache, group_index)) => {
            let key = FlagPartsKey {
                config: config.clone(),
                group: group_index,
                required_standard: required_standard.map(BString::from),
                position_independent,
                architecture: architecture.map(BString::from),
                with_usage: usage.is_some(),
                text,
            };
            cache.get_or_compute(key, || compute((architecture, usage)))?
        }
        None => compute((architecture, usage))?,
    };
    let ninja_posix = model.generator.is_some_and(GeneratorKind::is_ninja)
        && !super::shell::windows_host(model, target.dir);
    let quote_option = |value: &[u8]| {
        if ninja_posix {
            super::shell::cmake_posix_quote(value)
        } else {
            quote(value)
        }
    };
    let extra_flags: Vec<BString> = group
        .flags
        .iter()
        .filter(|flag| !flag.value.is_empty() && flag.value.as_slice() != b"SHELL:")
        .map(|flag| {
            flag.value
                .strip_prefix(b"SHELL:")
                .map_or_else(|| quote_option(&flag.value), BString::from)
        })
        .collect();
    let defines = formatted_defines(model, target, config, group);
    let includes = includes(model, target, group, system_dirs.as_deref());
    let explicit_language = model
        .dir(target.dir)
        .source_props
        .get(&Lexical::new(source).normalize())
        .and_then(|props| props.get(b"LANGUAGE"))
        .map_or_else(
            || {
                super::source_language(model, target, source)
                    .is_none_or(|natural| natural != language)
            },
            |declared| {
                declared != language
                    || target.policies.policies.get(wefti_diag::PolicyId::new(119))
                        == wefti_diag::PolicyStatus::New
            },
        );
    if explicit_language
        && let Some(options) = definition(
            model,
            target.dir,
            &[b"CMAKE_", language, b"_COMPILE_OPTIONS_EXPLICIT_LANGUAGE"].concat(),
        )
    {
        // `cmNinjaTargetGenerator::ComputeFlagsForObject`: the explicit language
        // flag comes before every other flag so user flags can override it.
        let mut options: Vec<BString> = list::split(options, list::Empty::Drop)
            .into_iter()
            .map(|value| quote_option(&value))
            .collect();
        let [leading, architectures, _] = &mut base_parts;
        // CMake appends all compile flags after this option with one space. The
        // first architecture flag also has a space before it.
        if leading
            .iter()
            .all(|piece| piece.iter().all(u8::is_ascii_whitespace))
            && !architectures.is_empty()
            && let Some(last) = options.last_mut()
        {
            last.push(b' ');
        }
        leading.splice(0..0, options);
    }
    Ok(CompileArguments {
        base_parts,
        extra_flags,
        defines,
        includes,
    })
}

pub(super) struct LoweredCompile {
    pub(super) step: BuildStep,
    pub(super) launcher: Option<BString>,
    pub(super) compile_db_command: Option<BString>,
}

#[derive(Default)]
pub(super) struct Settings<'a> {
    pub(super) standard: Option<&'a [u8]>,
    pub(super) pch: Option<PchFlags<'a>>,
    pub(super) position_independent: Option<bool>,
    pub(super) skip_file_set_linting: Option<bool>,
    pub(super) pch_compile_pdb: Option<&'a BString>,
    pub(super) compile_input: Option<&'a BString>,
    /// Create the compile database command of a Ninja compile step.
    pub(super) compile_db: bool,
    /// The flag cache of the target and the index of `group` in
    /// `ResolvedTarget::compile_groups`. Give `None` when the group is not a
    /// resolved compile group, for example a group changed for one source.
    pub(super) flag_cache: Option<(&'a mut FlagPartsCache, usize)>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compile lowering reuses the caller's usage resolution session."
)]
pub(super) fn compile(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    artifacts: &ArtifactSet,
    unit: &CompileUnit,
    group: &CompileGroup,
    mut settings: Settings<'_>,
    usage: &mut UsageResolver<'_>,
) -> Result<LoweredCompile, ResolveError> {
    let language = group.language.as_slice();
    let nmake = model.generator == Some(GeneratorKind::NMakeMakefiles);
    let source = join(&model.dir(target.dir).source_dir, &unit.source.value);
    let CompileArguments {
        base_parts,
        mut extra_flags,
        defines,
        includes,
    } = compile_arguments_for_arch(
        model,
        target,
        config,
        group,
        settings.standard,
        &source,
        settings.position_independent,
        (settings.pch.and_then(PchFlags::architecture), Some(usage)),
        settings
            .flag_cache
            .as_mut()
            .map(|(cache, index)| (&mut **cache, *index)),
        if nmake {
            FlagText::NMakeRule
        } else {
            FlagText::Build
        },
    )?;
    if let Some(pch) = settings.pch {
        extra_flags.extend(pch.options(model, target, language));
    }
    let object = if unit.object.is_empty() {
        object_path(model, target, config, &source)
    } else {
        unit.object.clone()
    };

    let depfile: BString = [object.as_slice(), b".d"].concat().into();
    let key = [b"CMAKE_", language, b"_COMPILE_OBJECT"].concat();
    let bmi_only = unit.scan && super::modules::is_std_bmi(model, target);
    let gcc = bmi_only
        && super::modules::module_map_format(model, target)? == wefti_cxxmodules::ModmapFormat::Gcc;
    let template = if bmi_only && !gcc {
        definition(model, target.dir, b"CMAKE_CXX_COMPILE_BMI").filter(|v| !v.is_empty())
    } else {
        definition(model, target.dir, &key).filter(|v| !v.is_empty())
    };
    let action: &[u8] = if bmi_only && !gcc {
        b" --precompile"
    } else {
        b" -c"
    };
    let fallback = [
        b"<CMAKE_",
        language,
        b"_COMPILER> <DEFINES> <INCLUDES> <FLAGS> -o <OBJECT>",
        action,
        b" <SOURCE>",
    ]
    .concat();
    if bmi_only {
        if let Some(flag) = definition(model, target.dir, b"CMAKE_CXX_MODULE_BMI_ONLY_FLAG") {
            extra_flags.push(flag.clone());
        } else if gcc {
            extra_flags.push("-fmodule-only".into());
        }
    }
    let modmap = unit.scan.then(|| super::modules::modmap_path(&object));
    if let Some(path) = &modmap {
        extra_flags.push(super::modules::module_map_flag(model, target, path));
    }
    let template_text = template.map_or(fallback.as_slice(), |v| v.as_slice());
    let compile_pdb = if let Some(path) = settings.pch_compile_pdb {
        path.clone()
    } else if has_placeholder(template_text, b"<TARGET_COMPILE_PDB>") {
        compile_pdb(model, target, config, usage)?
    } else {
        BString::default()
    };
    let compiler_depfile = !matches!(language, b"Fortran" | b"Swift");
    let dep_flags = if compiler_depfile {
        definition(
            model,
            target.dir,
            &[b"CMAKE_DEPFILE_FLAGS_", language].concat(),
        )
        .map(|v| v.as_slice())
        .or_else(|| {
            (template.is_none() && matches!(language, b"C" | b"CXX" | b"OBJC" | b"OBJCXX"))
                .then_some(b"-MD -MT <DEP_TARGET> -MF <DEP_FILE>")
        })
    } else {
        None
    };
    let lookup_paths = |key: &[u8]| match key {
        b"SOURCE" => Some(quote(settings.compile_input.unwrap_or(&source))),
        b"CUDA_COMPILE_MODE" => Some(super::cuda::compile_mode(model, target)),
        b"TARGET_NAME" => Some(quote(&target.name)),
        b"LANGUAGE" => Some(quote(language)),
        b"CMAKE_CURRENT_BINARY_DIR" => Some(quote(&model.dir(target.dir).binary_dir)),
        b"CMAKE_BINARY_DIR" => Some(quote(&model.dir(DirId::ROOT).binary_dir)),
        b"CMAKE_CL_SHOWINCLUDES_PREFIX" => Some(quote(
            definition(model, target.dir, b"CMAKE_CL_SHOWINCLUDES_PREFIX")
                .map_or(b"".as_slice(), |value| value.as_slice()),
        )),
        b"TARGET_SUPPORT_DIR" => Some(quote(
            artifacts
                .object_dir
                .as_ref()
                .map_or(b"".as_slice(), |value| value.as_slice()),
        )),
        b"OBJECT" | b"DEP_TARGET" => Some(quote(&object)),
        b"DEP_FILE" => Some(quote(&depfile)),
        b"OBJECT_DIR" | b"OBJECT_FILE_DIR" => Some(quote(if key == b"OBJECT_DIR" {
            artifacts
                .object_dir
                .as_ref()
                .map_or(b"".as_slice(), |v| v.as_slice())
        } else {
            Lexical::new(&object).parent()
        })),
        b"TARGET_COMPILE_PDB" => Some(quote(&compile_pdb)),
        b"RUST_EMIT" if language == b"Rust" => Some(super::rust::emit(model, target, &source)),
        b"TARGET_PDB" => Some(
            artifacts
                .pdb_file
                .as_ref()
                .map_or_else(BString::default, |path| quote(path)),
        ),
        _ => None,
    };
    let ninja = model.generator.is_some_and(GeneratorKind::is_ninja);
    let expanded_dep_flags = dep_flags.map(|dep_flags| expand_rule(dep_flags, lookup_paths));
    let mut all_flags: Vec<BString> = base_parts.iter().flatten().cloned().collect();
    let encode = |flag: &BString| {
        if nmake {
            cmd_rule_value(flag)
        } else {
            flag.clone()
        }
    };
    all_flags.extend(extra_flags.iter().map(encode));
    let flags = if ninja {
        // Ninja trims the `FLAGS` binding; the rule adds the dependency flags after it.
        let flags = BString::from(join_words(all_flags).trim_ascii());
        BString::from(join_words([flags].into_iter().chain(expanded_dep_flags)).trim_ascii())
    } else {
        all_flags.extend(expanded_dep_flags.iter().map(encode));
        join_words(all_flags)
    };
    let invocations = rule_invocations_with_flags(
        model,
        target.dir,
        template_text,
        Some(&flags),
        |key| match key {
            b"DEFINES" => Some(defines.clone()),
            b"INCLUDES" => Some(includes.clone()),
            _ => lookup_paths(key),
        },
    );
    let launch = launcher::Command {
        role: "compile",
        config,
        output: &object,
        source: Some(&source),
        language: &group.language,
    };
    let compiler_index = compiler_command_index(template_text, language);
    let writes_depfile = compiler_depfile
        && (dep_flags.is_some_and(|f| has_placeholder(f, b"<DEP_FILE>"))
            || has_placeholder(template_text, b"<DEP_FILE>"));
    let captures_msvc_depfile = nmake
        && !writes_depfile
        && invocations
            .get(compiler_index)
            .is_some_and(uses_show_includes);
    let (invocation, launcher_prefix, rule_launcher_prefix) = finalize_compile_invocations_inner(
        model,
        target,
        &launch,
        invocations,
        compiler_index,
        lookup_paths,
        settings.skip_file_set_linting,
        captures_msvc_depfile.then_some(&depfile),
        usage,
    )?;
    let mut invocation = invocation;
    // Only the object, depfile, and source words differ between the steps of one group.
    let input = settings.compile_input.unwrap_or(&source);
    let varies = |word: &[u8]| contains_bytes(word, &object) || contains_bytes(word, input);
    if let Some((cache, group_index)) = settings.flag_cache.as_mut() {
        invocation.share_prefix(cache.prefix_slot(*group_index), varies);
    }
    invocation.derive_shell();
    let compile_db_command = (ninja && settings.compile_db).then(|| {
        let mut db_flags = codemodel_flag_text(base_parts);
        for piece in &extra_flags {
            if !piece.iter().all(u8::is_ascii_whitespace) {
                if !db_flags.is_empty() {
                    db_flags.push(b' ');
                }
                db_flags.extend_from_slice(piece);
            }
        }
        if db_flags.iter().all(u8::is_ascii_whitespace) {
            db_flags.clear();
        }
        let db_template = strip_empty_ninja_compile_db_placeholders(
            template_text,
            defines.is_empty(),
            includes.is_empty(),
            db_flags.is_empty(),
        );
        let mut db_invocations =
            rule_invocations(model, target.dir, &db_template, |key| match key {
                b"FLAGS" => Some(db_flags.clone()),
                b"DEFINES" => Some(defines.clone()),
                b"INCLUDES" => Some(includes.clone()),
                _ => lookup_paths(key),
            });
        let slot_index = if compiler_index < db_invocations.len() {
            compiler_index
        } else {
            0
        };
        if let (Some(prefix), Some(inv)) = (&launcher_prefix, db_invocations.get_mut(slot_index)) {
            let shell = join_words([prefix.clone(), inv.take_shell()]);
            inv.set_shell(shell);
        }
        if let Some(prefix) = &rule_launcher_prefix {
            for inv in &mut db_invocations {
                let shell = join_words([prefix.clone(), inv.take_shell()]);
                inv.set_shell(shell);
            }
        }
        let mut line = BString::default();
        for inv in db_invocations {
            if !line.is_empty() {
                line.extend_from_slice(b" && ");
            }
            line.extend_from_slice(&inv.shell());
        }
        line
    });
    let byproducts = match settings.pch {
        Some(PchFlags::Create(plan)) if plan.companion_object.is_some() => {
            vec![plan.artifact.clone()]
        }
        _ => Vec::new(),
    };
    Ok(LoweredCompile {
        step: BuildStep::Compile {
            byproducts,
            compile_input: None,
            object,
            source,
            invocation,
            depfile: (writes_depfile || captures_msvc_depfile).then_some(depfile),
            modmap,
            dyndep: None,
        },
        launcher: launcher_prefix,
        compile_db_command,
    })
}

fn uses_show_includes(invocation: &crate::Invocation) -> bool {
    super::shell::windows_arguments(&invocation.shell())
        .iter()
        .any(|arg| {
            arg.eq_ignore_ascii_case(b"/showIncludes") || arg.eq_ignore_ascii_case(b"-showIncludes")
        })
}

fn wrap_show_includes(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    invocation: &mut crate::Invocation,
    depfile: &[u8],
) {
    let cmake = definition(model, target.dir, b"CMAKE_COMMAND")
        .map_or(b"cmake".as_slice(), |value| value.as_slice());
    let prefix_var = [b"CMAKE_", language, b"_CL_SHOWINCLUDES_PREFIX"].concat();
    let prefix = definition(model, target.dir, &prefix_var)
        .or_else(|| definition(model, target.dir, b"CMAKE_CL_SHOWINCLUDES_PREFIX"))
        .map_or(b"Note: including file: ".as_slice(), |value| {
            value.as_slice()
        });
    let build_dir = &model.dir(DirId::ROOT).binary_dir;
    let mut command = Vec::new();
    wefti_base::shell::windows_argument(cmake, &mut command, true);
    command.extend_from_slice(b" -E cmake_cl_compile_depends");
    for (flag, value) in [
        (b" --dep-file=".as_slice(), depfile),
        (b" --working-dir=", build_dir.as_slice()),
        (b" --filter-prefix=", prefix),
    ] {
        command.extend_from_slice(flag);
        wefti_base::shell::windows_argument(value, &mut command, true);
    }
    command.extend_from_slice(b" -- ");
    command.extend_from_slice(&invocation.shell());
    let working_dir = invocation.working_dir.take();
    *invocation = super::shell::rule_command(command.into(), true);
    invocation.working_dir = working_dir;
}

/// Remove empty `<DEFINES>`, `<INCLUDES>`, and `<FLAGS>` placeholders (along
/// with one adjacent space) from a Ninja compile rule template when building
/// `compile_commands.json` entries (`cmGlobalNinjaGenerator::AddCXXCompileCommand`).
fn strip_empty_ninja_compile_db_placeholders(
    template: &[u8],
    defines_empty: bool,
    includes_empty: bool,
    flags_empty: bool,
) -> BString {
    let mut out = BString::from(template);
    for (empty, placeholder) in [
        (defines_empty, b"<DEFINES>".as_slice()),
        (includes_empty, b"<INCLUDES>"),
        (flags_empty, b"<FLAGS>"),
    ] {
        if !empty {
            continue;
        }
        while let Some(pos) = out
            .windows(placeholder.len())
            .position(|window| window == placeholder)
        {
            let end = pos + placeholder.len();
            if out.get(end) == Some(&b' ') {
                out.drain(pos..=end);
            } else if pos > 0 && out.get(pos - 1) == Some(&b' ') {
                out.drain(pos - 1..end);
            } else {
                out.drain(pos..end);
            }
        }
    }
    out
}

/// Locate the command in a semicolon-delimited compile rule template that invokes
/// `<CMAKE_<LANG>_COMPILER>`, defaulting to the first command when absent.
pub(super) fn compiler_command_index(template: &[u8], language: &[u8]) -> usize {
    let marker = [b"<CMAKE_", language, b"_COMPILER>"].concat();
    list::split(template, list::Empty::Drop)
        .iter()
        .position(|cmd| has_placeholder(cmd, &marker))
        .unwrap_or(0)
}

/// Apply compiler launcher, rule launcher, multi-command chaining, and instrumentation wrapper
/// to the expanded compile rule commands.
#[expect(
    clippy::too_many_arguments,
    reason = "Compile rule finalization wires launchers, rule wrappers, and instrumentation."
)]
pub(super) fn finalize_compile_invocations(
    model: &ProjectModel,
    target: &Target,
    launch: &launcher::Command<'_>,
    invocations: Vec<crate::Invocation>,
    compiler_index: usize,
    lookup_paths: impl Fn(&[u8]) -> Option<BString>,
    skip_file_set_linting: Option<bool>,
    usage: &mut UsageResolver<'_>,
) -> Result<(crate::Invocation, Option<BString>), ResolveError> {
    let (invocation, launcher_prefix, _) = finalize_compile_invocations_inner(
        model,
        target,
        launch,
        invocations,
        compiler_index,
        lookup_paths,
        skip_file_set_linting,
        None,
        usage,
    )?;
    Ok((invocation, launcher_prefix))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compile rule finalization wires launchers, rule wrappers, and instrumentation."
)]
fn finalize_compile_invocations_inner(
    model: &ProjectModel,
    target: &Target,
    launch: &launcher::Command<'_>,
    mut invocations: Vec<crate::Invocation>,
    compiler_index: usize,
    lookup_paths: impl Fn(&[u8]) -> Option<BString>,
    skip_file_set_linting: Option<bool>,
    msvc_depfile: Option<&BString>,
    usage: &mut UsageResolver<'_>,
) -> Result<(crate::Invocation, Option<BString>, Option<BString>), ResolveError> {
    let nmake = model.generator == Some(GeneratorKind::NMakeMakefiles);
    let mut launcher_prefix = None;
    let slot_index = if compiler_index < invocations.len() {
        compiler_index
    } else {
        0
    };
    if let Some(invocation) = invocations.get_mut(slot_index) {
        let (launched, prefix) = lint::launch(
            model,
            target,
            launch,
            std::mem::take(invocation),
            skip_file_set_linting,
            usage,
        )?;
        *invocation = launched;
        if let Some(depfile) = msvc_depfile {
            wrap_show_includes(model, target, launch.language, invocation, depfile);
        }
        launcher_prefix = prefix;
    }
    let mut rule_launcher_prefix = None;
    if let Some(prefix) = lint::rule_launcher(model, target, launch, usage)? {
        let prefix = super::shell::expand_rule_for(&prefix, nmake, lookup_paths);
        let windows = super::shell::windows_host(model, target.dir);
        for invocation in &mut invocations {
            let working_dir = invocation.working_dir.take();
            let body = if windows
                && !nmake
                && !invocation.argv().is_empty()
                && !matches!(
                    &*invocation.argv().as_slice(),
                    [prog, flag, ..] if prog == b"sh" && flag == b"-c"
                ) {
                join_words(invocation.argv().iter().map(|arg| {
                    let mut out = Vec::new();
                    wefti_base::shell::windows_argument(arg, &mut out, false);
                    BString::from(out)
                }))
            } else {
                invocation.take_shell()
            };
            let shell = join_words([prefix.clone(), body]);
            *invocation = super::shell::rule_command(shell, nmake);
            invocation.working_dir = working_dir;
        }
        rule_launcher_prefix = Some(prefix);
    }
    let invocation = match invocations.len() {
        0 => {
            return Err(ResolveError::Message(
                "The compile rule has no commands.".into(),
            ));
        }
        1 => invocations.pop().unwrap_or_default(),
        _ => {
            let mut line = BString::default();
            for invocation in invocations {
                if !line.is_empty() {
                    line.extend_from_slice(b" && ");
                }
                line.extend_from_slice(&invocation.shell());
            }
            super::shell::rule_command(line, nmake)
        }
    };
    let invocation = launch.wrap(model, target, invocation);
    Ok((invocation, launcher_prefix, rule_launcher_prefix))
}

fn contains_bytes(text: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && text.windows(needle.len()).any(|part| part == needle)
}

fn has_placeholder(text: &[u8], key: &[u8]) -> bool {
    text.windows(key.len()).any(|part| part == key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(parts: [&[&str]; 3]) -> BString {
        codemodel_flag_text(parts.map(|part| part.iter().map(|&piece| piece.into()).collect()))
    }

    fn msvc_include_flags(entries: &[(&str, bool)], extra: &[(&str, &str)]) -> BString {
        use wefti_model::{BT, TargetKind, TargetOrigin};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let vars = &mut model.dir_mut(DirId::ROOT).vars;
        for &(key, value) in [
            ("CMAKE_C_COMPILER_ID", "MSVC"),
            ("CMAKE_INCLUDE_FLAG_C", "-I"),
            ("CMAKE_INCLUDE_SYSTEM_FLAG_C", "-external:I"),
            ("CMAKE_INCLUDE_SYSTEM_FLAG_C_WARNING", "-external:W0 "),
        ]
        .iter()
        .chain(extra)
        {
            vars.insert(key.into(), value.into());
        }
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let group = CompileGroup {
            language: "C".into(),
            includes: entries
                .iter()
                .map(|&(path, system)| crate::InterfaceInclude {
                    path: BT::new(path.into(), Default::default()),
                    system,
                })
                .collect(),
            ..CompileGroup::default()
        };
        includes(&model, &target, &group, None)
    }

    #[test]
    fn msvc_system_include_warning_flag_follows_the_last_include_once() {
        let entries = [
            ("/src/user", false),
            ("/src/other", false),
            ("/sys/one", true),
            ("/sys/two", true),
        ];
        assert_eq!(
            msvc_include_flags(&entries, &[]),
            "-I/src/user -I/src/other -external:I/sys/one -external:I/sys/two -external:W0"
        );
    }

    #[test]
    fn msvc_system_include_warning_flag_needs_a_system_include() {
        assert_eq!(
            msvc_include_flags(&[("/src/user", false)], &[]),
            "-I/src/user"
        );
        assert_eq!(
            msvc_include_flags(
                &[("/sys/one", true)],
                &[("CMAKE_INCLUDE_SYSTEM_FLAG_C_WARNING", "")]
            ),
            "-external:I/sys/one"
        );
    }

    #[test]
    fn empty_system_include_flag_still_adds_the_warning_flag() {
        // `cmLocalGenerator::GetIncludeFlags` tests that the flag is defined, not its value.
        assert_eq!(
            msvc_include_flags(
                &[("/sys/one", true)],
                &[("CMAKE_INCLUDE_SYSTEM_FLAG_C", "")]
            ),
            "-I/sys/one -external:W0"
        );
    }

    #[test]
    fn include_flag_separator_disables_the_system_flag_and_its_warning() {
        let flags = msvc_include_flags(
            &[("/src/user", false), ("/sys/one", true)],
            &[("CMAKE_INCLUDE_FLAG_SEP_C", ";")],
        );
        assert!(!flags.to_string().contains("-external:"), "{flags}");
    }

    #[test]
    fn codemodel_flags_follow_the_cmake_append_rules() {
        assert_eq!(
            text([&[], &["-arch", "arm64"], &["-fno-color-diagnostics"]]),
            " -arch arm64 -fno-color-diagnostics"
        );
        assert_eq!(text([&["  ", "-O3"], &[], &["-fPIC"]]), "-O3 -fPIC");
        assert_eq!(text([&[" -Wall", "-g"], &[], &[]]), " -Wall -g");
        assert_eq!(
            text([&["-O2"], &["-arch", "x86_64"], &[]]),
            "-O2 -arch x86_64"
        );
    }

    #[test]
    fn codemodel_compile_flags_keep_language_flags_and_msvc_option_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{TargetKind, TargetOrigin, VsVersion};

        // `cmLocalGenerator::AddLanguageFlags`: the language flags keep their
        // text, then come the runtime library, runtime checks, and debug
        // information format options.
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
        let root = model.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_HOST_SYSTEM_NAME", "Windows"),
            ("CMAKE_CXX_COMPILER_ID", "MSVC"),
            ("CMAKE_CXX_FLAGS", "/DWIN32 /GR  /Zi"),
            ("CMAKE_CXX_FLAGS_DEBUG", "/Ob0"),
            (
                "CMAKE_MSVC_RUNTIME_LIBRARY_DEFAULT",
                "MultiThreaded$<$<CONFIG:Debug>:Debug>DLL",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_MSVC_RUNTIME_LIBRARY_MultiThreadedDebugDLL",
                "-MDd",
            ),
            (
                "CMAKE_MSVC_RUNTIME_CHECKS_DEFAULT",
                "$<$<CONFIG:Debug>:StackFrameErrorCheck;UninitializedVariable>",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_MSVC_RUNTIME_CHECKS_RTCsu",
                "-RTC1",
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
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let id = model
            .add_target(target)
            .map_err(|error| format!("{error:?}"))?;
        let target = model.target(id).ok_or("missing target")?;
        let group = CompileGroup {
            language: "CXX".into(),
            ..CompileGroup::default()
        };
        let mut usage = UsageResolver::new(&model);
        let (flags, _) = codemodel_compile_info(
            &model,
            target,
            &ConfigId("Debug".into()),
            &group,
            &mut usage,
        )?;
        assert_eq!(flags, "/DWIN32 /GR  /Zi /Ob0 -MDd -RTC1 -Zi");
        Ok(())
    }

    #[test]
    fn ninja_posix_compile_options_use_cmake_backslash_escaping()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{TargetKind, TargetOrigin};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.generator = Some(GeneratorKind::Ninja);
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("CMAKE_HOST_SYSTEM_NAME".into(), "Darwin".into());
        let target = Target::new(
            "qt_core".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let group = CompileGroup {
            language: "CXX".into(),
            flags: vec![
                wefti_model::BT::new(r#"-DPCRE2_CODE_UNIT_WIDTH=16"#.into(), Default::default()),
                wefti_model::BT::new(r#"-DQT_BUILD_TAG="foo""#.into(), Default::default()),
                wefti_model::BT::new(r#"-DQT_BUILD_DIR="foo bar""#.into(), Default::default()),
            ],
            ..CompileGroup::default()
        };
        let (flags, _, _) = compile_arguments(
            &model,
            &target,
            &ConfigId::default(),
            &group,
            None,
            b"/src/a.cpp",
            None,
        )?;
        assert!(
            flags
                .iter()
                .any(|flag| flag == br#"-DQT_BUILD_TAG=\"foo\""#.as_slice()),
            "expected CMake POSIX backslash escaping for quoted option without spaces: {flags:?}"
        );
        assert!(
            flags
                .iter()
                .any(|flag| flag == br#""-DQT_BUILD_DIR=\"foo bar\"""#.as_slice()),
            "expected CMake POSIX double-quoted output for option with spaces: {flags:?}"
        );
        Ok(())
    }

    #[test]
    fn flag_cache_gives_the_uncached_parts_to_each_source_of_a_group()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{BT, LinkItem, TargetKind, TargetOrigin, UsageScope};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_SYSTEM_NAME", "Darwin"),
            ("CMAKE_C_SOURCE_FILE_EXTENSIONS", "c"),
            ("CMAKE_CXX_SOURCE_FILE_EXTENSIONS", "cpp"),
            ("CMAKE_CXX_FLAGS", "-Wall"),
            ("CMAKE_CXX_COMPILE_OPTIONS_EXPLICIT_LANGUAGE", "-x;c++"),
        ] {
            root.vars.insert(key.into(), value.into());
        }
        let mut app = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let link_item = |text: &str, scope| LinkItem {
            text: BT::new(text.into(), Default::default()),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
        };
        // A framework that a linked library brings gets a `-F` compile flag.
        let mut base = Target::new(
            "base".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        base.sources
            .push(BT::new("base.cpp".into(), Default::default()));
        base.usage.interface_link_libraries = Some(vec![link_item(
            "/opt/Foo/Foo.framework",
            UsageScope::Interface,
        )]);
        model.add_target(base)?;
        app.sources
            .push(BT::new("a.cpp".into(), Default::default()));
        app.usage.link_libraries = Some(vec![link_item("base", UsageScope::Private)]);
        model.add_target(app.clone())?;
        let group = CompileGroup {
            language: "CXX".into(),
            ..CompileGroup::default()
        };
        let config = ConfigId::default();
        let arguments = |source: &[u8],
                         usage: &mut UsageResolver<'_>,
                         cache: Option<(&mut FlagPartsCache, usize)>| {
            compile_arguments_for_arch(
                &model,
                &app,
                &config,
                &group,
                None,
                source,
                None,
                (None, Some(usage)),
                cache,
                FlagText::Build,
            )
        };
        let fresh = |source: &[u8]| arguments(source, &mut UsageResolver::new(&model), None);

        let mut cache = FlagPartsCache::default();
        let mut usage = UsageResolver::new(&model);
        for source in [b"/src/a.cpp".as_slice(), b"/src/b.c"] {
            let cached = arguments(source, &mut usage, Some((&mut cache, 0)))?;
            let uncached = fresh(source)?;
            assert_eq!(cached.base_parts, uncached.base_parts);
            assert_eq!(cached.extra_flags, uncached.extra_flags);
            assert_eq!(cached.defines, uncached.defines);
            assert_eq!(cached.includes, uncached.includes);
        }
        // The framework directory walk is part of the cached flags.
        let parts = fresh(b"/src/a.cpp")?.base_parts;
        assert!(
            parts[2].iter().any(|flag| flag == "-F/opt/Foo "),
            "{parts:?}"
        );
        // The second source of the group used the cached parts, and the
        // source-specific explicit-language flags stayed outside the cache.
        assert_eq!(cache.hits, 1);
        assert_eq!(cache.parts.len(), 1);
        assert!(!fresh(b"/src/a.cpp")?.base_parts[0].contains(&"-x".into()));
        // The explicit-language flag comes first, before the language flags.
        let explicit = fresh(b"/src/b.c")?.base_parts;
        assert_eq!(explicit[0][..2], ["-x", "c++"], "{explicit:?}");
        assert!(
            explicit[0]
                .iter()
                .any(|flag| flag.windows(5).any(|w| w == b"-Wall"))
        );

        // Another group index is another key.
        arguments(b"/src/a.cpp", &mut usage, Some((&mut cache, 1)))?;
        assert_eq!(cache.hits, 1);
        assert_eq!(cache.parts.len(), 2);
        Ok(())
    }
}
#[test]
fn codemodel_pie_uses_the_configured_interface_requirement()
-> Result<(), Box<dyn std::error::Error>> {
    use wefti_model::{BT, LinkItem, TargetKind, TargetOrigin};

    let mut model = ProjectModel::default();
    for (name, value) in [
        ("CMAKE_C_COMPILE_OPTIONS_PIE", "-fPIE"),
        ("CMAKE_C_COMPILE_OPTIONS_PIC", "-fPIC"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let target = |name: &str, kind| {
        Target::new(
            name.into(),
            kind,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        )
    };
    let mut iface = target("iface", TargetKind::InterfaceLibrary);
    iface
        .props
        .set("INTERFACE_POSITION_INDEPENDENT_CODE".into(), "ON".into());
    model.add_target(iface)?;
    let group = CompileGroup {
        language: "C".into(),
        ..CompileGroup::default()
    };
    for (name, kind, link, expected) in [
        (
            "app",
            TargetKind::Executable,
            "$<$<CONFIG:Debug>:iface>",
            "-fPIE",
        ),
        ("lib", TargetKind::StaticLibrary, "iface", "-fPIC"),
        ("link", TargetKind::Executable, "$<LINK_ONLY:iface>", ""),
    ] {
        let mut raw = target(name, kind);
        raw.usage.link_libraries = Some(vec![LinkItem {
            text: BT::new(link.into(), Default::default()),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        }]);
        let id = model.add_target(raw)?;
        let raw = model.target(id).ok_or("Missing target.")?;
        let mut usage = UsageResolver::new(&model);
        let flags = |config: &str, usage: &mut UsageResolver<'_>| {
            codemodel_compile_info(&model, raw, &ConfigId(config.into()), &group, usage)
                .map(|(flags, _)| flags)
        };
        assert_eq!(flags("Debug", &mut usage)?, expected);
        if name == "app" {
            assert!(flags("Release", &mut usage)?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn language_flag_values_discard_whitespace_only_and_empty_config() -> Result<(), ResolveError> {
    use wefti_model::{TargetKind, TargetOrigin};

    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model.dir_mut(DirId::ROOT).vars.extend([
        (
            "CMAKE_C_FLAGS".into(),
            "-DLEFT=1  -Wno-asm-operand-widths".into(),
        ),
        ("CMAKE_C_FLAGS_DEBUG".into(), " \t\x0b ".into()),
        ("CMAKE_C_FLAGS_".into(), "-DSHOULD_NOT_APPEAR".into()),
    ]);
    let target = Target::new(
        "app".into(),
        TargetKind::Executable,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    let debug_flags: Vec<_> =
        language_flag_values(&model, &target, &ConfigId("Debug".into()), b"C")
            .map(|v| v.to_string())
            .collect();
    assert_eq!(debug_flags, ["-DLEFT=1  -Wno-asm-operand-widths"]);
    let empty_cfg_flags: Vec<_> =
        language_flag_values(&model, &target, &ConfigId(BString::default()), b"C")
            .map(|v| v.to_string())
            .collect();
    assert_eq!(empty_cfg_flags, ["-DLEFT=1  -Wno-asm-operand-widths"]);
    Ok(())
}

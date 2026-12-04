//! Language standards and compile feature requirements.

use wefti_base::{BString, list, truth};
use wefti_diag::{
    Backtrace, Diagnostic, Effect, Location, MessageKind, PolicyId, PolicyStatus, RenderOptions,
    render,
};
use wefti_model::{BT, DirId, ProjectModel, Target, UsageField};

use super::shell::{FlagEscape, join_words};
use super::{definition, target_property};
use crate::ResolveError;

/// A language standard property and the calls that contributed to its value.
pub struct LanguageStandard {
    /// Selected standard, such as `17` for C++17.
    pub value: BString,
    /// Property write or compile feature backtraces in encounter order.
    pub backtraces: Vec<Backtrace>,
}

pub(super) fn codemodel_standard(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    features: &[BT<BString>],
) -> Option<LanguageStandard> {
    let standard = language_standard(model, target, language, features);
    let paired = match language {
        b"OBJC" => b"C".as_slice(),
        b"OBJCXX" | b"CUDA" | b"HIP" => b"CXX".as_slice(),
        _ => return standard,
    };
    standard.or_else(|| {
        let mut standard = language_standard(model, target, paired, features).or_else(|| {
            Some(LanguageStandard {
                value: default_standard(model, target, paired)?.into(),
                backtraces: vec![Backtrace::default()],
            })
        })?;
        if language == b"CUDA" && standard.value == "98" {
            standard.value = "03".into();
        }
        Some(standard)
    })
}

fn language_standard(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    features: &[BT<BString>],
) -> Option<LanguageStandard> {
    let property = if language == b"SYCL" {
        b"SYCL_CXX_STANDARD".to_vec()
    } else {
        [language, b"_STANDARD"].concat()
    };
    let explicit = target
        .props
        .get(&property)
        .filter(|value| !value.is_empty());
    let default = default_standard(model, target, language);
    let mut value = explicit
        .map(|value| value.as_slice())
        .or_else(|| configured_feature_standard(target, language, default));
    let mut backtraces = Vec::new();
    for feature in features {
        let Some(required) = feature_standard(language, &feature.value) else {
            continue;
        };
        if rank(language, required) > value.or(default).and_then(|value| rank(language, value)) {
            value = Some(required);
            backtraces.clear();
        }
        if value.is_some() && !feature.backtrace.is_empty() {
            backtraces.push(feature.backtrace.clone());
        }
    }
    if backtraces.is_empty() && explicit.is_some() {
        let origin = target.standard_origin(&property);
        if !origin.is_empty() {
            backtraces.push(origin.clone());
        }
    }
    Some(LanguageStandard {
        value: value?.into(),
        backtraces,
    })
}

/// Recover the standard set by literal `target_compile_features` calls when
/// the model has no recorded standard. Generation starts at that level.
fn configured_feature_standard(
    target: &Target,
    language: &[u8],
    default: Option<&[u8]>,
) -> Option<&'static [u8]> {
    target
        .usage
        .entries(UsageField::CompileFeatures)
        .iter()
        .filter(|entry| {
            entry
                .backtrace
                .top()
                .and_then(|frame| frame.name.as_deref())
                .is_some_and(|name| name.eq_ignore_ascii_case(b"target_compile_features"))
        })
        .flat_map(|entry| list::iter(&entry.value, list::Empty::Drop))
        .filter_map(|feature| feature_standard(language, &feature))
        .max_by_key(|standard| rank(language, standard))
        .filter(|standard| {
            rank(language, standard) > default.and_then(|value| rank(language, value))
        })
}

fn default_standard<'a>(
    model: &'a ProjectModel,
    target: &Target,
    language: &[u8],
) -> Option<&'a [u8]> {
    definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_STANDARD_DEFAULT"].concat(),
    )
    .map(|value| value.as_slice())
    .filter(|value| !value.is_empty())
}

pub(crate) fn required_standard(
    language: &[u8],
    features: &[BT<BString>],
) -> Option<&'static [u8]> {
    features
        .iter()
        .filter_map(|entry| feature_standard(language, &entry.value))
        .max_by_key(|standard| rank(language, standard))
}

/// Return the compile-feature standard required for `language` on `target`.
///
/// For paired Apple languages (`OBJC` -> `C`, `OBJCXX` -> `CXX`), inherits the
/// paired language's compile-feature standard when the target has no explicit
/// `<LANG>_STANDARD` property of its own.
pub(crate) fn required_standard_for_target(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    features: &[BT<BString>],
) -> Option<&'static [u8]> {
    if let Some(standard) = required_standard(language, features) {
        return Some(standard);
    }
    let paired = paired_language(language)?;
    let own_standard = target_property(model, target, &[language, b"_STANDARD"].concat())
        .filter(|value| !value.is_empty());
    if own_standard.is_some() {
        return None;
    }
    required_standard(paired, features)
}

fn rank(language: &[u8], standard: &[u8]) -> Option<usize> {
    let levels: &[&[u8]] = match language {
        b"C" | b"OBJC" => &[b"90", b"99", b"11", b"17", b"23"],
        b"CXX" | b"OBJCXX" | b"HIP" => CXX_LEVELS,
        b"CUDA" => CUDA_LEVELS,
        _ => return None,
    };
    let standard = if language == b"CUDA" && standard == b"98" {
        b"03".as_slice()
    } else {
        standard
    };
    levels.iter().position(|level| *level == standard)
}

const CXX_LEVELS: &[&[u8]] = &[b"98", b"11", b"14", b"17", b"20", b"23", b"26"];
const CUDA_LEVELS: &[&[u8]] = &[b"03", b"11", b"14", b"17", b"20", b"23", b"26"];

fn feature_standard(language: &[u8], feature: &[u8]) -> Option<&'static [u8]> {
    if language == b"CUDA" {
        return feature
            .strip_prefix(b"cuda_std_")
            .and_then(|standard| rank(language, standard))
            .and_then(|index| CUDA_LEVELS.get(index).copied());
    }
    if language == b"HIP" {
        return feature
            .strip_prefix(b"hip_std_")
            .and_then(|standard| rank(language, standard))
            .and_then(|index| CXX_LEVELS.get(index).copied());
    }
    match (language, feature) {
        (b"C", b"c_std_90" | b"c_function_prototypes") => Some(b"90"),
        (b"C", b"c_std_99" | b"c_restrict" | b"c_variadic_macros") => Some(b"99"),
        (b"C", b"c_std_11" | b"c_static_assert") => Some(b"11"),
        (b"C", b"c_std_17") => Some(b"17"),
        (b"C", b"c_std_23") => Some(b"23"),
        (b"CXX", b"cxx_std_98" | b"cxx_template_template_parameters") => Some(b"98"),
        (
            b"CXX",
            b"cxx_std_11"
            | b"cxx_alias_templates"
            | b"cxx_alignas"
            | b"cxx_alignof"
            | b"cxx_attributes"
            | b"cxx_auto_type"
            | b"cxx_constexpr"
            | b"cxx_decltype"
            | b"cxx_decltype_incomplete_return_types"
            | b"cxx_default_function_template_args"
            | b"cxx_defaulted_functions"
            | b"cxx_defaulted_move_initializers"
            | b"cxx_delegating_constructors"
            | b"cxx_deleted_functions"
            | b"cxx_enum_forward_declarations"
            | b"cxx_explicit_conversions"
            | b"cxx_extended_friend_declarations"
            | b"cxx_extern_templates"
            | b"cxx_final"
            | b"cxx_func_identifier"
            | b"cxx_generalized_initializers"
            | b"cxx_inheriting_constructors"
            | b"cxx_inline_namespaces"
            | b"cxx_lambdas"
            | b"cxx_local_type_template_args"
            | b"cxx_long_long_type"
            | b"cxx_noexcept"
            | b"cxx_nonstatic_member_init"
            | b"cxx_nullptr"
            | b"cxx_override"
            | b"cxx_range_for"
            | b"cxx_raw_string_literals"
            | b"cxx_reference_qualified_functions"
            | b"cxx_right_angle_brackets"
            | b"cxx_rvalue_references"
            | b"cxx_sizeof_member"
            | b"cxx_static_assert"
            | b"cxx_strong_enums"
            | b"cxx_thread_local"
            | b"cxx_trailing_return_types"
            | b"cxx_unicode_literals"
            | b"cxx_uniform_initialization"
            | b"cxx_unrestricted_unions"
            | b"cxx_user_literals"
            | b"cxx_variadic_macros"
            | b"cxx_variadic_templates",
        ) => Some(b"11"),
        (
            b"CXX",
            b"cxx_std_14"
            | b"cxx_aggregate_default_initializers"
            | b"cxx_attribute_deprecated"
            | b"cxx_binary_literals"
            | b"cxx_contextual_conversions"
            | b"cxx_decltype_auto"
            | b"cxx_digit_separators"
            | b"cxx_generic_lambdas"
            | b"cxx_lambda_init_captures"
            | b"cxx_relaxed_constexpr"
            | b"cxx_return_type_deduction"
            | b"cxx_variable_templates",
        ) => Some(b"14"),
        (b"CXX", b"cxx_std_17") => Some(b"17"),
        (b"CXX", b"cxx_std_20") => Some(b"20"),
        (b"CXX", b"cxx_std_23") => Some(b"23"),
        (b"CXX", b"cxx_std_26") => Some(b"26"),
        _ => None,
    }
}

pub(super) fn standard_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
) -> Option<BString> {
    checked_standard_flag(model, target, language, required)
        .ok()
        .flatten()
}

/// Select the standard flag and report invalid standard settings.
pub(crate) fn checked_standard_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
) -> Result<Option<BString>, ResolveError> {
    escaped_standard_flag(model, target, language, required, FlagEscape::Shell)
}

/// Select the standard flag and escape each of its options with `escape`, as
/// `cmLocalGenerator::AddCompilerRequirementFlag` does with `AppendFlagEscape`.
pub(super) fn escaped_standard_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
    escape: FlagEscape,
) -> Result<Option<BString>, ResolveError> {
    let options = standard_option_list(model, target, language, required)?;
    Ok(options.map(|options| standard_options(&options, escape)))
}

/// Return the unescaped option list of the selected standard flag.
fn standard_option_list(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
) -> Result<Option<BString>, ResolveError> {
    let new_policy = target.policies.policies.get(PolicyId::new(128)) == PolicyStatus::New;
    if matches!(language, b"CUDA" | b"HIP") {
        return device_standard_flag(model, target, language, required, new_policy);
    }
    if let Some(flag) = explicit_standard_flag(model, target, language, new_policy)? {
        return Ok((!flag.is_empty()).then(|| flag.clone()));
    }
    Ok(other_standard_flag(
        model, target, language, required, new_policy,
    ))
}

/// Return the explicit compile option for a `<LANG>_STANDARD` value that is not
/// a standard level, or reject the value when no option is defined.
fn explicit_standard_flag<'a>(
    model: &'a ProjectModel,
    target: &'a Target,
    language: &[u8],
    new_policy: bool,
) -> Result<Option<&'a BString>, ResolveError> {
    let name = [language, b"_STANDARD"].concat();
    let Some(value) = target_property(model, target, &name) else {
        return Ok(None);
    };
    if value.is_empty() || value.iter().all(u8::is_ascii_digit) {
        return Ok(None);
    }
    if let Some(flag) = explicit_standard_option(model, target, language, value, new_policy) {
        return Ok(Some(flag));
    }
    let diagnostic = Diagnostic {
        annotations: None,
        kind: MessageKind::Error,
        effect: Effect::None,
        category: None,
        policy: None,
        location: Location::Backtrace(super::listed_backtrace(&target.backtrace)),
        body: format!("{} is set to invalid value '{value}'", BString::from(name)).into(),
    };
    let text = render(
        &diagnostic,
        &RenderOptions {
            relative_base: Some(model.dir(DirId::ROOT).source_dir.clone()),
            ..RenderOptions::default()
        },
    );
    Err(ResolveError::Message(text))
}

/// Return the compile option variable of a required standard that is not a
/// standard level.
///
/// With `<LANG>_STANDARD_REQUIRED` on, a toolchain can define
/// `CMAKE_<LANG><value>_STANDARD_COMPILE_OPTION`, or the `EXTENSION` form when
/// extensions are on, for a value that is not a built-in standard level.
fn explicit_standard_option<'a>(
    model: &'a ProjectModel,
    target: &Target,
    language: &[u8],
    value: &[u8],
    new_policy: bool,
) -> Option<&'a BString> {
    let required = paired_property(model, target, language, b"_STANDARD_REQUIRED")
        .is_some_and(|required| truth::is_on(required));
    if !required {
        return None;
    }
    let (_, extensions) = extension_modes(model, target, language, new_policy);
    definition(
        model,
        target.dir,
        &[
            b"CMAKE_".as_slice(),
            language,
            value,
            compile_option(extensions),
        ]
        .concat(),
    )
}

/// Return the language whose properties apply when a language has no value.
fn paired_language(language: &[u8]) -> Option<&'static [u8]> {
    match language {
        b"OBJC" => Some(b"C"),
        b"OBJCXX" => Some(b"CXX"),
        _ => None,
    }
}

/// Read a language property, or the property of its paired language.
fn paired_property<'a>(
    model: &'a ProjectModel,
    target: &'a Target,
    language: &[u8],
    suffix: &[u8],
) -> Option<&'a BString> {
    target_property(model, target, &[language, suffix].concat()).or_else(|| {
        paired_language(language)
            .and_then(|paired| target_property(model, target, &[paired, suffix].concat()))
    })
}

/// Return the toolchain default extension mode and the selected extension mode.
///
/// A `<LANG>_EXTENSIONS` value has priority. Without one, `CMP0128` `NEW` uses
/// the toolchain default, and `OLD` or `WARN` turns extensions on.
fn extension_modes(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    new_policy: bool,
) -> (bool, bool) {
    let default = definition(
        model,
        target.dir,
        &[b"CMAKE_".as_slice(), language, b"_EXTENSIONS_DEFAULT"].concat(),
    )
    .is_some_and(|value| truth::is_on(value));
    let selected = paired_property(model, target, language, b"_EXTENSIONS")
        .map_or(!new_policy || default, |value| truth::is_on(value));
    (default, selected)
}

/// Return the compile option suffix for an extension mode.
fn compile_option(extensions: bool) -> &'static [u8] {
    if extensions {
        b"_EXTENSION_COMPILE_OPTION"
    } else {
        b"_STANDARD_COMPILE_OPTION"
    }
}

fn other_standard_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
    new_policy: bool,
) -> Option<BString> {
    let paired = paired_language(language);
    let property = |suffix: &[u8]| paired_property(model, target, language, suffix);
    let explicit = property(b"_STANDARD")
        .or_else(|| {
            paired.and_then(|paired| {
                definition(
                    model,
                    target.dir,
                    &[b"CMAKE_", paired, b"_STANDARD_DEFAULT"].concat(),
                )
            })
        })
        .map(|value| value.as_slice())
        .filter(|value| !value.is_empty() && value.iter().all(u8::is_ascii_digit));
    let default = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_STANDARD_DEFAULT"].concat(),
    )
    .map(|value| value.as_slice())
    .filter(|value| rank(language, value).is_some());
    let (default_extensions, extensions) = extension_modes(model, target, language, new_policy);
    let standard = selected_standard(language, explicit, required, default).or_else(|| {
        (new_policy && extensions != default_extensions)
            .then_some(default)
            .flatten()
    })?;
    let standard_required =
        property(b"_STANDARD_REQUIRED").is_some_and(|value| truth::is_on(value));
    if new_policy
        && !standard_required
        && Some(standard) == default
        && extensions == default_extensions
    {
        return None;
    }
    let option = compile_option(extensions);
    let flag = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, standard, option].concat(),
    )
    .or_else(|| {
        definition(
            model,
            target.dir,
            &[b"CMAKE_", language, b"_", standard, option].concat(),
        )
    });
    if let Some(flag) = flag {
        return (!flag.is_empty()).then(|| flag.clone());
    }
    let dialect: &[u8] = match (language, extensions) {
        (b"CXX" | b"OBJCXX", true) => b"gnu++",
        (b"CXX" | b"OBJCXX", false) => b"c++",
        (b"C" | b"OBJC", true) => b"gnu",
        (b"C" | b"OBJC", false) => b"c",
        _ => return None,
    };
    Some([b"-std=", dialect, standard].concat().into())
}

fn selected_standard<'a>(
    language: &[u8],
    explicit: Option<&'a [u8]>,
    required: Option<&'a [u8]>,
    default: Option<&[u8]>,
) -> Option<&'a [u8]> {
    match (explicit, required) {
        (Some(explicit), _)
            if rank(language, explicit) >= required.and_then(|value| rank(language, value)) =>
        {
            Some(explicit)
        }
        (Some(_), Some(required)) => Some(required),
        (None, Some(required))
            if rank(language, required) > default.and_then(|value| rank(language, value)) =>
        {
            Some(required)
        }
        _ => None,
    }
}

pub(crate) fn cxx_standard_mode(
    model: &ProjectModel,
    target: &Target,
    features: &[BT<BString>],
) -> (BString, bool, bool) {
    let property = |name| target_property(model, target, name);
    let default =
        definition(model, target.dir, b"CMAKE_CXX_STANDARD_DEFAULT").map(|value| value.as_slice());
    let explicit = property(b"CXX_STANDARD")
        .map(|value| value.as_slice())
        .filter(|value| rank(b"CXX", value).is_some());
    let standard = selected_standard(
        b"CXX",
        explicit,
        required_standard(b"CXX", features),
        default,
    )
    .or(default)
    .unwrap_or(b"20");
    let extensions = property(b"CXX_EXTENSIONS")
        .or_else(|| definition(model, target.dir, b"CMAKE_CXX_EXTENSIONS_DEFAULT"))
        .is_none_or(|value| truth::is_on(value));
    let required = property(b"CXX_STANDARD_REQUIRED").is_some_and(|value| truth::is_on(value));
    (standard.into(), extensions, required)
}

fn device_standard_flag(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    required: Option<&[u8]>,
    new_policy: bool,
) -> Result<Option<BString>, ResolveError> {
    let definition = |key: &[u8]| definition(model, target.dir, key);
    let levels = if language == b"CUDA" {
        CUDA_LEVELS
    } else {
        CXX_LEVELS
    };
    let lang_name = BString::from(language);
    let default_var = [b"CMAKE_", language, b"_STANDARD_DEFAULT"].concat();
    let Some(default) = definition(&default_var).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let ext_default_var = [b"CMAKE_", language, b"_EXTENSIONS_DEFAULT"].concat();
    let default_extensions = definition(&ext_default_var).is_some_and(|value| truth::is_on(value));
    let ext_prop = [language, b"_EXTENSIONS"].concat();
    let extensions = target
        .props
        .get(&ext_prop)
        .map_or(!new_policy || default_extensions, |value| {
            truth::is_on(value)
        });
    let option: &[u8] = if extensions {
        b"_EXTENSION_COMPILE_OPTION"
    } else {
        b"_STANDARD_COMPILE_OPTION"
    };
    let lang_option =
        |standard: &[u8]| definition(&[b"CMAKE_", language, standard, option].concat());
    let std_prop = [language, b"_STANDARD"].concat();
    let explicit = target
        .props
        .get(&std_prop)
        .map(|value| value.as_slice())
        .filter(|value| !value.is_empty());
    let explicit_rank = explicit
        .map(|value| {
            rank(language, value).ok_or_else(|| {
                ResolveError::Message(
                    format!(
                        "{lang_name}_STANDARD is set to invalid value '{}'",
                        BString::from(value)
                    )
                    .into(),
                )
            })
        })
        .transpose()?;
    let default_rank = rank(language, default);
    let standard = required
        .filter(|value| rank(language, value) > explicit_rank.or(default_rank))
        .or(explicit);
    let Some(standard) = standard else {
        let flag = if new_policy && extensions != default_extensions {
            lang_option(default)
        } else if !new_policy && extensions {
            definition(&[b"CMAKE_", language, b"_EXTENSION_COMPILE_OPTION"].concat())
        } else {
            None
        };
        return Ok(flag.cloned());
    };
    let req_prop = [language, b"_STANDARD_REQUIRED"].concat();
    if target
        .props
        .get(&req_prop)
        .is_some_and(|value| truth::is_on(value))
    {
        let flag = lang_option(standard).ok_or_else(|| {
            let compiler_var = [b"CMAKE_", language, b"_COMPILER_ID"].concat();
            let compiler = definition(&compiler_var).map_or(b"".as_slice(), |id| id.as_slice());
            let extensions = if extensions { "(with compiler extensions)" } else { "" };
            ResolveError::Message(format!(
                "Target \"{}\" requires the language dialect \"{lang_name}{}\" {extensions}. But the current compiler \"{}\" does not support this, or CMake does not know the flags to enable it.",
                target.name, BString::from(standard), BString::from(compiler)
            ).into())
        })?;
        return Ok(Some(flag.clone()));
    }
    let (Some(requested), Some(default_rank)) = (rank(language, standard), default_rank) else {
        return Err(ResolveError::Message(
            format!("CMAKE_{lang_name}_STANDARD_DEFAULT is set to invalid value '{default}'")
                .into(),
        ));
    };
    let flag = if requested < default_rank
        || (new_policy && extensions != default_extensions)
        || (!new_policy && requested == default_rank)
    {
        levels.get(requested).and_then(|level| lang_option(level))
    } else {
        levels
            .iter()
            .take(requested + 1)
            .skip(default_rank + 1)
            .rev()
            .find_map(|level| lang_option(level))
    };
    Ok(flag.cloned())
}

fn standard_options(flag: &[u8], escape: FlagEscape) -> BString {
    join_words(
        list::split(flag, list::Empty::Drop)
            .into_iter()
            .map(|flag| escape.apply(&flag)),
    )
}

/// Write the optional `CMP0128` warnings that `CMAKE_POLICY_WARNING_CMP0128`
/// enables.
///
/// Unless the policy is `NEW`, CMake keeps the old standard flag selection. The
/// warning names the difference: the old behavior adds a flag for the default
/// standard, or it ignores a non-default extension setting when the target has
/// no standard.
pub(crate) fn cmp0128_warnings(
    model: &ProjectModel,
    host: &dyn wefti_host::Host,
    targets: &[crate::ResolvedTarget],
) {
    let mut seen = std::collections::HashSet::new();
    for facts in targets {
        if !seen.insert(facts.id) {
            continue;
        }
        let Some(target) = model.target(facts.id) else {
            continue;
        };
        if target.policies.policies.get(PolicyId::new(128)) == PolicyStatus::New
            || definition(model, target.dir, b"CMAKE_POLICY_WARNING_CMP0128")
                .is_none_or(|value| !truth::is_on(value))
        {
            continue;
        }
        let languages: std::collections::BTreeSet<_> = facts
            .compile_groups
            .iter()
            .map(|group| group.language.as_slice())
            .filter(|language| matches!(*language, b"C" | b"CXX" | b"OBJC" | b"OBJCXX"))
            .collect();
        for language in languages {
            if let Some(message) = cmp0128_message(model, target, language) {
                crate::pipeline::policy_warning(model, host, PolicyId::new(128), target, message);
            }
        }
    }
}

fn cmp0128_message(model: &ProjectModel, target: &Target, language: &[u8]) -> Option<&'static str> {
    let setting = |prefix: &[u8], suffix: &[u8]| {
        definition(model, target.dir, &[prefix, language, suffix].concat())
    };
    let default_extensions =
        setting(b"CMAKE_", b"_EXTENSIONS_DEFAULT").is_none_or(|v| truth::is_on(v));
    let extensions = target_property(model, target, &[language, b"_EXTENSIONS"].concat())
        .map_or(default_extensions, |value| truth::is_on(value));
    let standard = target_property(model, target, &[language, b"_STANDARD"].concat())
        .filter(|value| !value.is_empty());
    match standard {
        None if extensions != default_extensions
            && setting(b"CMAKE_", b"_EXTENSION_COMPILE_OPTION").is_none_or(|v| v.is_empty()) =>
        {
            Some(if extensions {
                "For compatibility with older versions of CMake, compiler extensions won't be enabled."
            } else {
                "For compatibility with older versions of CMake, compiler extensions won't be disabled."
            })
        }
        Some(standard)
            if setting(b"CMAKE_", b"_STANDARD_DEFAULT") == Some(standard)
                && extensions == default_extensions =>
        {
            Some(
                "For compatibility with older versions of CMake, unnecessary flags for language standard or compiler extensions may be added.",
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_diag::{Frame, FrameKind};
    use wefti_model::{TargetKind, TargetOrigin};

    #[test]
    fn standard_retains_lower_feature_traces_and_resets_on_generation_increase()
    -> Result<(), &'static str> {
        let mut model = ProjectModel::default();
        model
            .global
            .props
            .set("CMAKE_CXX_STANDARD_DEFAULT".into(), "14".into());
        let mut target = Target::new(
            "lib".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let trace = |line| {
            Backtrace::default().push(Frame {
                file: b"/src/CMakeLists.txt".as_slice().into(),
                line,
                name: Some(b"target_compile_features".as_slice().into()),
                kind: FrameKind::Command,
            })
        };
        let lower = BT::new("cxx_std_14".into(), trace(1));
        let higher = BT::new("cxx_std_17".into(), trace(2));
        let dynamic = BT::new("cxx_std_20".into(), trace(3));
        let interface = BT::new("cxx_constexpr".into(), trace(4));
        target
            .usage
            .push(UsageField::CompileFeatures, lower.clone());
        assert!(language_standard(&model, &target, b"CXX", std::slice::from_ref(&lower)).is_none());
        target
            .usage
            .push(UsageField::CompileFeatures, higher.clone());
        target.usage.push(
            UsageField::CompileFeatures,
            BT::new("$<$<CONFIG:Debug>:cxx_std_20>".into(), trace(3)),
        );
        let cases = [
            (vec![lower.clone(), higher.clone()], "17", vec![1, 2]),
            (
                vec![
                    lower.clone(),
                    higher.clone(),
                    dynamic.clone(),
                    interface.clone(),
                ],
                "20",
                vec![3, 4],
            ),
        ];
        for (features, expected, traces) in cases {
            let standard =
                language_standard(&model, &target, b"CXX", &features).ok_or("Missing standard.")?;
            assert_eq!(standard.value, expected);
            assert_eq!(
                standard
                    .backtraces
                    .iter()
                    .filter_map(|trace| trace.top().map(|frame| frame.line))
                    .collect::<Vec<_>>(),
                traces
            );
        }
        target.props.set("CXX_STANDARD".into(), "23".into());
        let standard = language_standard(
            &model,
            &target,
            b"CXX",
            &[lower, higher, dynamic, interface],
        )
        .ok_or("Missing explicit standard.")?;
        assert_eq!(standard.value, "23");
        assert_eq!(standard.backtraces.len(), 4);
        Ok(())
    }
}

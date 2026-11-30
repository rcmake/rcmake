use std::collections::BTreeMap;

use wefti_base::{BString, version};
use wefti_diag::{Effect, MessageKind, PolicyId, PolicyStatus};
use wefti_eval::{CmdError, CmdResult, Cx, Flow};
use wefti_expr::ExpandedArg;
use wefti_host::path;
use wefti_model::{CacheEntry, CacheType, DirId, ReservationId};

use super::{quoted, values};

const METADATA: [&str; 5] = [
    "VERSION",
    "COMPAT_VERSION",
    "SPDX_LICENSE",
    "DESCRIPTION",
    "HOMEPAGE_URL",
];

pub(super) fn project(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    cx.begin_replay_setup();
    let result = configure_project(cx, args);
    // A failed `project()` leaves partial state that a snapshot must not keep.
    if result.is_ok() {
        crate::configure::finish_probe_prelude(cx);
    }
    cx.end_replay_project(result.is_ok());
    result
}

fn configure_project(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let Some((name, tail)) = args.split_first() else {
        return Err(CmdError::status(
            "PROJECT called with incorrect number of arguments",
        ));
    };
    // A top-level project without `project()` gets an injected call that carries this marker.
    let tail = match tail {
        [b"__CMAKE_INJECTED_PROJECT_COMMAND__", rest @ ..] => rest,
        _ => tail,
    };
    let top_level = cx.current_dir_id() == DirId::ROOT;
    if name == &b"LANGUAGES".as_slice() || is_metadata(name) {
        crate::author_warning(
            cx,
            quoted(
                "project() called with '",
                name,
                "' as first argument. The first parameter should be the project name, not a keyword argument. See the cmake-commands(7) manual for correct usage of the project() command.",
            ),
        );
    }
    if top_level && !cx.var_defined(b"CMAKE_MINIMUM_REQUIRED_VERSION") {
        crate::author_warning(
            cx,
            "cmake_minimum_required() should be called prior to this top-level project() call. Please see the cmake-commands(7) manual for usage documentation of both commands.",
        );
    }
    crate::configure::project_include_hook(cx, b"CMAKE_PROJECT_INCLUDE_BEFORE")?;
    crate::configure::project_include_hook(
        cx,
        &field(b"CMAKE_PROJECT_", &field(name, b"_INCLUDE_BEFORE")),
    )?;
    let Arguments {
        metadata,
        unparsed,
        languages,
    } = parse_metadata(cx, tail)?;
    let version = metadata.get(b"VERSION".as_slice()).copied();
    let compat = metadata.get(b"COMPAT_VERSION".as_slice()).copied();
    if compat.is_some() && version.is_none() {
        return Err(crate::command_error(
            cx,
            "project with COMPAT_VERSION must also provide VERSION.",
        ));
    }
    for (key, value) in [("VERSION", version), ("COMPAT_VERSION", compat)] {
        if let Some(value) = value
            && !valid_version(value)
        {
            return Err(crate::command_error(
                cx,
                quoted(&format!("{key} \""), value, "\" format invalid."),
            ));
        }
    }
    let normalized;
    let version = if cx.policy(PolicyId::new(96)) == PolicyStatus::New {
        version
    } else {
        normalized = version.map(normalize_version);
        normalized.as_deref()
    };
    if let (Some(version), Some(compat)) = (version, compat)
        && version::compare(compat, version).is_gt()
    {
        return Err(crate::command_error(
            cx,
            "COMPAT_VERSION must be less than or equal to VERSION",
        ));
    }

    let source = path::from_native(&cx.current_source_dir());
    let binary = path::from_native(&cx.current_binary_dir());
    set_top_level(cx, b"CMAKE_PROJECT_NAME", name, top_level)?;
    cx.set_var(b"PROJECT_NAME", (*name).into());
    cx.directory_props()
        .set("_WEFTI_PROJECT_NAME".into(), (*name).into());
    let top_level_value = if top_level { b"ON".as_slice() } else { b"OFF" };
    for (key, value) in [
        (b"_SOURCE_DIR".as_slice(), source.as_slice()),
        (b"_BINARY_DIR", binary.as_slice()),
        (b"_IS_TOP_LEVEL", top_level_value),
    ] {
        // Admit the cache entry before its normal variables change.
        let var = field(name, key);
        if !set_static(cx, &var, value) {
            return Err(CmdError::Reported);
        }
        cx.set_var(&field(b"PROJECT", key), value.into());
        if cx.policy(PolicyId::new(180)) == PolicyStatus::New || cx.var_normal_only(&var).is_some()
        {
            cx.set_var(&var, value.into());
        }
    }

    let mut components = version.unwrap_or_default().split(|byte| *byte == b'.');
    for (key, value) in [
        (b"_VERSION".as_slice(), version.unwrap_or_default()),
        (b"_VERSION_MAJOR", components.next().unwrap_or_default()),
        (b"_VERSION_MINOR", components.next().unwrap_or_default()),
        (b"_VERSION_PATCH", components.next().unwrap_or_default()),
        (b"_VERSION_TWEAK", components.next().unwrap_or_default()),
    ] {
        // CMake writes the aliases first and then publishes the cache entry, which removes
        // a normal binding with the same name (a project named `CMAKE_PROJECT`). The cache
        // limit is checked before the first write.
        let var = field(b"CMAKE_PROJECT", key);
        let plan = if version.is_some() {
            plan_top_level(cx, &var, value, top_level, field(name, key) == var)?
        } else {
            TopLevelPlan::Skip { top_level }
        };
        for prefix in [b"PROJECT".as_slice(), name] {
            let var = field(prefix, key);
            if version.is_some() || !cx.var_or_empty(&var).is_empty() {
                cx.set_var(&var, value.into());
            }
        }
        if version.is_some() {
            publish_top_level(cx, &var, value, plan)?;
        } else if top_level && !cx.var_or_empty(&var).is_empty() {
            cx.set_var(&var, BString::default());
        }
    }

    for key in METADATA.into_iter().filter(|key| *key != "VERSION") {
        let value = metadata.get(key.as_bytes()).copied().unwrap_or_default();
        let suffix = format!("_{key}");
        let var = field(b"CMAKE_PROJECT", suffix.as_bytes());
        let alias = field(name, suffix.as_bytes());
        let plan = plan_top_level(cx, &var, value, top_level, alias == var)?;
        cx.set_var(&field(b"PROJECT", suffix.as_bytes()), value.into());
        cx.set_var(&alias, value.into());
        publish_top_level(cx, &var, value, plan)?;
    }

    if cx.running_deferred() {
        cx.issue(
            MessageKind::Error,
            Effect::SetError,
            None,
            "Languages may not be enabled during deferred execution.".into(),
        );
        return Err(CmdError::Reported);
    }
    for group in language_groups(&unparsed, languages.as_deref()) {
        crate::configure::enable_languages(cx, &group, false)?;
    }

    crate::configure::project_include_hook(cx, b"CMAKE_PROJECT_INCLUDE")?;
    crate::configure::project_include_hook(
        cx,
        &field(b"CMAKE_PROJECT_", &field(name, b"_INCLUDE")),
    )?;
    Ok(Flow::Normal)
}

/// The `enable_languages` calls of `project()`: `C` and `CXX` without language
/// arguments, `NONE` for an empty `LANGUAGES` list, otherwise the legacy language names
/// and then the `LANGUAGES` list.
fn language_groups(unparsed: &[&[u8]], languages: Option<&[&[u8]]>) -> Vec<Vec<BString>> {
    let owned = |list: &[&[u8]]| list.iter().map(|lang| BString::from(*lang)).collect();
    match languages {
        None if unparsed.is_empty() => vec![vec!["C".into(), "CXX".into()]],
        Some([]) if unparsed.is_empty() => vec![vec!["NONE".into()]],
        languages => [unparsed, languages.unwrap_or_default()]
            .into_iter()
            .filter(|list| !list.is_empty())
            .map(owned)
            .collect(),
    }
}

/// Parsed `project()` arguments after the project name.
struct Arguments<'a> {
    metadata: BTreeMap<&'a [u8], &'a [u8]>,
    /// Legacy language names given outside every keyword.
    unparsed: Vec<&'a [u8]>,
    /// The `LANGUAGES` list, when the keyword is present.
    languages: Option<Vec<&'a [u8]>>,
}

fn parse_metadata<'a>(cx: &mut Cx<'_>, args: &[&'a [u8]]) -> Result<Arguments<'a>, CmdError> {
    let mut metadata = BTreeMap::new();
    let mut args = args.iter().copied().peekable();
    let mut seen = std::collections::BTreeSet::new();
    let mut missing = Vec::new();
    let mut languages_seen = false;
    let mut in_languages = false;
    let mut bare_languages = Vec::new();
    let mut languages = Vec::new();
    while let Some(arg) = args.next() {
        if (arg == b"LANGUAGES" || is_metadata(arg)) && !seen.insert(arg) {
            return Err(crate::command_error(
                cx,
                quoted("", arg, " may be specified at most once."),
            ));
        }
        if arg == b"LANGUAGES" {
            languages_seen = true;
            in_languages = true;
        } else if is_metadata(arg) {
            in_languages = false;
            if let Some(value) = args.next_if(|next| *next != b"LANGUAGES" && !is_metadata(next)) {
                metadata.insert(arg, value);
            } else {
                if matches!(arg, b"VERSION" | b"COMPAT_VERSION") {
                    metadata.insert(arg, b"");
                }
                missing.push(arg);
            }
        } else if in_languages {
            languages.push(arg);
        } else {
            bare_languages.push(arg);
        }
    }
    let has_metadata = [b"VERSION".as_slice(), b"DESCRIPTION", b"HOMEPAGE_URL"]
        .iter()
        .any(|key| metadata.contains_key(key));
    for arg in missing {
        warn(
            cx,
            quoted(
                "",
                arg,
                " keyword not followed by a value or was followed by a value that expanded to nothing.",
            ),
        );
    }
    if !bare_languages.is_empty() {
        if languages_seen {
            warn(
                cx,
                quoted(
                    "the following parameters must be specified after LANGUAGES keyword: ",
                    &bare_languages.join(b", ".as_slice()),
                    ".",
                ),
            );
        } else if has_metadata {
            return Err(crate::command_error(
                cx,
                "project with VERSION, DESCRIPTION or HOMEPAGE_URL must use LANGUAGES before language names.",
            ));
        }
    }
    Ok(Arguments {
        metadata,
        unparsed: bare_languages,
        languages: languages_seen.then_some(languages),
    })
}

fn is_metadata(arg: &[u8]) -> bool {
    METADATA.iter().any(|key| key.as_bytes() == arg)
}

fn warn(cx: &mut Cx<'_>, body: BString) {
    cx.issue(MessageKind::Warning, Effect::None, None, body);
}

fn normalize_version(version: &[u8]) -> Vec<u8> {
    if version.is_empty() {
        return Vec::new();
    }
    version
        .split(|&byte| byte == b'.')
        .map(|part| {
            let number = part.iter().fold(0_u32, |value, &digit| {
                value.wrapping_mul(10).wrapping_add(u32::from(digit - b'0'))
            });
            number.to_string()
        })
        .collect::<Vec<_>>()
        .join(".")
        .into_bytes()
}

fn valid_version(version: &[u8]) -> bool {
    let parts = version.split(|byte| *byte == b'.');
    version.is_empty()
        || (parts.clone().count() <= 4
            && parts
                .into_iter()
                .all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit)))
}

fn field(prefix: &[u8], suffix: &[u8]) -> BString {
    [prefix, suffix].concat().into()
}

/// Store a top-level `CMAKE_PROJECT_*` cache entry, then remove a normal variable with
/// the same name. A refused cache entry stops `project()` before the variable changes.
fn set_top_level(
    cx: &mut Cx<'_>,
    name: &[u8],
    value: &[u8],
    top_level: bool,
) -> Result<(), CmdError> {
    if top_level || !cx.var_defined(name) {
        if !set_static(cx, name, value) {
            return Err(CmdError::Reported);
        }
        if cx.var_normal_only(name).is_some() {
            cx.unset_var(name);
        }
    }
    Ok(())
}

/// Decide, before the alias writes, whether `project()` stores the `CMAKE_PROJECT_*`
/// cache entry `name`, and reserve its cache bytes if it does.
///
/// CMake stores the entry at the top level, or when `name` is not defined after the
/// aliases are written. `aliased` is `true` when an alias has the same name (a project
/// named `CMAKE_PROJECT`), which defines it. Only an entry that is stored is checked
/// against the cache byte limit. A refusal stops `project()` before any alias changes.
/// The reservation keeps a `variable_watch()` callback of an alias write from using the
/// bytes.
fn plan_top_level(
    cx: &mut Cx<'_>,
    name: &[u8],
    value: &[u8],
    top_level: bool,
    aliased: bool,
) -> Result<TopLevelPlan, CmdError> {
    if !top_level && (aliased || cx.var_defined(name)) {
        return Ok(TopLevelPlan::Skip { top_level });
    }
    let Some(id) = cx.reserve_cache_entry(name, &static_entry(value)) else {
        return Err(CmdError::Reported);
    };
    Ok(TopLevelPlan::Reserved { top_level, id })
}

/// What [`plan_top_level`] decided before the alias writes.
#[derive(Clone, Copy)]
enum TopLevelPlan {
    /// No entry was planned, because the name was defined in a subdirectory.
    Skip { top_level: bool },
    /// The entry is planned and its cache bytes are reserved by `id`.
    Reserved { top_level: bool, id: ReservationId },
}

/// Store the planned `CMAKE_PROJECT_*` entry after the alias writes, then remove a normal
/// variable with the same name.
///
/// In a subdirectory CMake checks the name again after the alias writes, because a
/// `variable_watch()` callback can define or remove it. A name that is defined now is not
/// stored. A name that was defined at planning but is not defined now is stored with the
/// ordinary cache byte check.
fn publish_top_level(
    cx: &mut Cx<'_>,
    name: &[u8],
    value: &[u8],
    plan: TopLevelPlan,
) -> Result<(), CmdError> {
    let top_level = match plan {
        TopLevelPlan::Skip { top_level } => top_level,
        TopLevelPlan::Reserved { top_level, id } => {
            cx.release_cache_reservation(id);
            top_level
        }
    };
    if !top_level && cx.var_defined(name) {
        return Ok(());
    }
    if !set_static(cx, name, value) {
        return Err(CmdError::Reported);
    }
    if cx.var_normal_only(name).is_some() {
        cx.unset_var(name);
    }
    Ok(())
}

/// Store a `STATIC` cache entry. Return `false` if the cache byte limit refused it.
fn set_static(cx: &mut Cx<'_>, name: &[u8], value: &[u8]) -> bool {
    cx.insert_cache_entry_unrecorded(name.into(), static_entry(value))
}

fn static_entry(value: &[u8]) -> CacheEntry {
    CacheEntry {
        value: value.into(),
        ty: CacheType::Static,
        help: "Value Computed by CMake".into(),
        advanced: false,
        props: Default::default(),
    }
}

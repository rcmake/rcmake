use wefti_base::{BString, list, truth};
use wefti_diag::{Backtrace, Effect, Frame, FrameKind, MessageKind};
use wefti_eval::{CmdError, CmdResult, Cx, Flow};
use wefti_expr::ExpandedArg;
use wefti_model::{AppendMode, CacheType, ModelError, PropOrigin, PropScope, TargetId};

use super::file_set::{file_set_id, file_set_selection, file_set_target, set_file_set};
use super::scope::{
    SourceSelection, check_directory, select_source, source_scopes, test_names, writable_target,
};
use super::{known_features, quoted, values};

pub(in crate::policy_misc) fn set_directory(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let [b"PROPERTIES" | b"PROPERTY", pairs @ ..] = args.as_slice() else {
        return Err(CmdError::status("Wrong number of arguments"));
    };
    let (pairs, extra) = pairs.as_chunks::<2>();
    if !extra.is_empty() {
        return Err(CmdError::status("Wrong number of arguments"));
    }
    let dir = PropScope::Directory(cx.current_dir_id());
    for [name, value] in pairs {
        update_scoped(cx, &dir, name, Some((*value).into()), Update::Set)?;
    }
    Ok(Flow::Normal)
}

pub(in crate::policy_misc) fn set_sources(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    if args.len() < 2 {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    }
    let split = args
        .iter()
        .position(|word| {
            matches!(
                *word,
                b"ABSTRACT"
                    | b"GENERATED"
                    | b"WRAP_EXCLUDE"
                    | b"COMPILE_FLAGS"
                    | b"OBJECT_DEPENDS"
                    | b"PROPERTIES"
            )
        })
        .unwrap_or(args.len());
    let (sources, mut tail) = args.split_at(split);
    let scopes = source_scopes(cx, sources, false)?;
    let mut pairs = Vec::new();
    while let Some((&name, rest)) = tail.split_first() {
        tail = rest;
        match name {
            b"ABSTRACT" | b"GENERATED" | b"WRAP_EXCLUDE" => pairs.push([name, b"1"]),
            b"COMPILE_FLAGS" | b"OBJECT_DEPENDS" => {
                let Some((&value, rest)) = tail.split_first() else {
                    let missing = if name == b"COMPILE_FLAGS" {
                        "COMPILE_FLAGS with no flags"
                    } else {
                        "OBJECT_DEPENDS with no dependencies"
                    };
                    return Err(CmdError::status(format!(
                        "called with incorrect number of arguments {missing}"
                    )));
                };
                pairs.push([name, value]);
                tail = rest;
            }
            b"PROPERTIES" => {
                pairs.extend_from_slice(
                    property_pairs(tail).map_err(|_| {
                        CmdError::status("called with incorrect number of arguments.")
                    })?,
                );
                break;
            }
            _ => {
                return Err(CmdError::status(
                    "called with illegal arguments, maybe missing a PROPERTIES specifier?",
                ));
            }
        }
    }
    for scope in scopes {
        for &[name, value] in &pairs {
            update_source(cx, &scope, name, Some(value.into()), Update::Set)?;
        }
    }
    Ok(Flow::Normal)
}

fn property_pairs<'a, 'b>(args: &'a [&'b [u8]]) -> Result<&'a [[&'b [u8]; 2]], CmdError> {
    let (pairs, extra) = args.as_chunks::<2>();
    if !extra.is_empty() {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    }
    Ok(pairs)
}

#[derive(Clone, Copy)]
pub(super) enum Update {
    Set,
    Append,
    AppendString,
}

impl Update {
    pub(super) fn value(self, old: &[u8], new: &[u8]) -> BString {
        match self {
            Self::Set => new.into(),
            Self::Append if !old.is_empty() && !new.is_empty() => list::join([old, new]),
            _ => [old, new].concat().into(),
        }
    }
}

/// The next ordinary argument has the role selected by the last keyword.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetArgument {
    Name,
    Property,
    Value,
    SourceDirectory,
    SourceTargetDirectory,
    Selector,
    Idle,
}

pub(super) struct PropertyUpdate<'a> {
    pub(super) names: Vec<&'a [u8]>,
    pub(super) name: &'a [u8],
    pub(super) value: Option<BString>,
    pub(super) update: Update,
}

impl<'a> PropertyUpdate<'a> {
    pub(super) fn parse(scope: &[u8], args: &[&'a [u8]]) -> Result<Self, CmdError> {
        use SetArgument::*;

        let mut next = Name;
        let mut names = Vec::new();
        let mut name: &[u8] = b"";
        let mut values = Vec::new();
        let mut update = Update::Set;
        let mut directories = Vec::new();
        let mut target_directories = Vec::new();
        let mut selector = None;
        for &arg in args {
            let before_values = !matches!(next, Property | Value);
            match (arg, scope) {
                (b"PROPERTY", _) => next = Property,
                (b"APPEND" | b"APPEND_STRING", _) => {
                    update = if arg == b"APPEND" {
                        Update::Append
                    } else {
                        Update::AppendString
                    };
                    next = Idle;
                }
                (b"DIRECTORY", b"SOURCE") if before_values => {
                    if directories.is_empty() {
                        directories.push(arg);
                    }
                    next = SourceDirectory;
                }
                (b"TARGET_DIRECTORY", b"SOURCE") if before_values => {
                    if target_directories.is_empty() {
                        target_directories.push(arg);
                    }
                    next = SourceTargetDirectory;
                }
                (b"TARGET", b"FILE_SET") | (b"DIRECTORY", b"TEST") if before_values => {
                    selector.get_or_insert((arg, None));
                    next = Selector;
                }
                _ => match next {
                    Name => names.push(arg),
                    Property => {
                        name = arg;
                        next = Value;
                    }
                    Value => values.push(arg),
                    SourceDirectory => directories.push(arg),
                    SourceTargetDirectory => target_directories.push(arg),
                    Selector => {
                        if let Some((_, value)) = &mut selector {
                            *value = Some(arg);
                        }
                        next = Idle;
                    }
                    Idle => {
                        return Err(CmdError::status(quoted(
                            "given invalid argument \"",
                            arg,
                            "\".",
                        )));
                    }
                },
            }
        }
        if name.is_empty() {
            return Err(CmdError::status("not given a PROPERTY <name> argument."));
        }
        names.sort_unstable();
        names.dedup();
        names.extend(directories);
        names.extend(target_directories);
        if let Some((option, value)) = selector {
            names.push(option);
            names.extend(value);
        }
        Ok(Self {
            names,
            name,
            value: (!values.is_empty()).then(|| list::join(values)),
            update,
        })
    }
}

pub(in crate::policy_misc) fn set(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let Some((scope, rest)) = args.split_first() else {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    };
    let PropertyUpdate {
        names,
        name,
        value,
        update,
    } = PropertyUpdate::parse(scope, rest)?;
    match *scope {
        b"GLOBAL" if names.is_empty() => {
            if !matches!(
                name,
                b"IN_TRY_COMPILE" | b"ENABLED_LANGUAGES" | b"GENERATOR_IS_MULTI_CONFIG"
            ) && known_features(name).is_none()
            {
                update_scoped(cx, &PropScope::Global, name, value, update)?;
            }
        }
        b"GLOBAL" => return Err(CmdError::status("given names for GLOBAL scope.")),
        b"DIRECTORY" => {
            let dir = PropScope::Directory(check_directory(cx, &names)?);
            update_scoped(cx, &dir, name, value, update)?;
        }
        b"SOURCE" => {
            for scope in source_scopes(cx, &names, false)? {
                update_source(cx, &scope, name, value.clone(), update)?;
            }
        }
        b"FILE_SET" => {
            let (sets, target) = file_set_selection(&names)?;
            let target_id = file_set_target(cx, target)?;
            for set in sets {
                let id = file_set_id(cx, target_id, target, set)?;
                set_file_set(cx, id, name, value.clone(), update)?;
            }
        }
        b"TARGET" => {
            let targets = names
                .iter()
                .map(|target| writable_target(cx, target, name))
                .collect::<Result<Vec<_>, _>>()?;
            for target in targets {
                if crate::targets::check_target_property(cx, target, name)
                    || !crate::targets::validate_target_property_value(
                        cx,
                        target,
                        name,
                        value
                            .as_ref()
                            .map_or(b"".as_slice(), |value| value.as_slice()),
                        !matches!(update, Update::Set),
                    )
                {
                    continue;
                }
                if name == b"IMPORTED_GLOBAL" {
                    set_imported_global(cx, target, value.as_ref(), update)?;
                } else {
                    let scope = PropScope::Target(target);
                    update_scoped(cx, &scope, name, value.clone(), update)?;
                    crate::targets::schedule_target_property_validation(cx, name);
                }
            }
        }
        b"TEST" => {
            let (tests, dir) = test_names(cx, &names)?;
            let missing = tests
                .iter()
                .filter(|test| cx.project().find_test(dir, test).is_none())
                .flat_map(|test| [b"\n  ".as_slice(), *test])
                .flatten()
                .copied()
                .collect::<Vec<_>>();
            if !missing.is_empty() {
                return Err(CmdError::status(
                    [
                        b"given TEST names that do not exist:\n".as_slice(),
                        &missing,
                    ]
                    .concat(),
                ));
            }
            for test in tests {
                let scope = PropScope::Test {
                    dir,
                    name: (*test).into(),
                };
                update_scoped(cx, &scope, name, value.clone(), update)?;
            }
        }
        b"INSTALL" => {
            for file in names {
                let scope = PropScope::Install { file: file.into() };
                let value = match update {
                    Update::Set => value.clone(),
                    Update::Append | Update::AppendString => {
                        // An installed-file property stores each argument list
                        // as one expression, even for APPEND_STRING.
                        let item = value
                            .as_ref()
                            .map(|value| value.as_slice())
                            .unwrap_or_default();
                        Some(cx.project().get_prop(&scope, name).map_or_else(
                            || item.into(),
                            |previous| list::join([previous.as_slice(), item]),
                        ))
                    }
                };
                update_scoped(cx, &scope, name, value, Update::Set)?;
            }
        }
        b"CACHE" => {
            for entry_name in names {
                set_cache(cx, entry_name, name, value.clone(), update)?;
            }
        }
        _ => return Err(CmdError::status(quoted("given invalid scope ", scope, "."))),
    }
    Ok(Flow::Normal)
}

fn set_imported_global(
    cx: &mut Cx<'_>,
    id: TargetId,
    value: Option<&BString>,
    update: Update,
) -> Result<(), CmdError> {
    let dir = cx.current_dir_id();
    let project = cx.project();
    let target = project
        .target(id)
        .ok_or_else(|| CmdError::status(ModelError::UnknownObject.to_string()))?;
    let name = target.name.clone();
    let target_dir = target.dir;
    let invalid_directory =
        target.dir != dir && target.is_imported() && matches!(update, Update::Set);
    let error = if !target.is_imported() {
        Some(format!(
            "IMPORTED_GLOBAL property can't be set on non-imported targets(\"{name}\")\n"
        ))
    } else if !matches!(update, Update::Set) {
        Some(format!(
            "IMPORTED_GLOBAL property can't be appended, only set on imported targets (\"{name}\")\n"
        ))
    } else if !value.is_some_and(|value| wefti_base::truth::is_on(value)) {
        Some(format!(
            "IMPORTED_GLOBAL property can't be set to FALSE on targets (\"{name}\")\n"
        ))
    } else {
        project
            .set_imported_global(id)
            .map_err(|err| CmdError::status(err.to_string()))?;
        None
    };
    if let Some(error) = error {
        if invalid_directory {
            cx.issue_directory_error(target_dir, error.into());
        } else {
            cx.issue_in_directory(MessageKind::Error, Effect::SetError, None, error.into());
        }
    }
    if invalid_directory {
        cx.issue_in_directory(MessageKind::Error, Effect::SetError, None, format!(
            "Attempt to promote imported target \"{name}\" to global scope (by setting IMPORTED_GLOBAL) which is not built in this directory."
        ).into());
    }
    Ok(())
}

fn update_source(
    cx: &mut Cx<'_>,
    selection: &SourceSelection<'_>,
    name: &[u8],
    value: Option<BString>,
    update: Update,
) -> Result<(), CmdError> {
    if name == b"GENERATED"
        && super::generated::set(
            cx,
            selection.dir,
            selection.source,
            selection.scoped,
            value
                .as_ref()
                .map_or(b"".as_slice(), |value| value.as_slice()),
            update,
        )
    {
        return Ok(());
    }
    if let Some(scope) = select_source(cx, selection.dir, selection.source, selection.scoped, true)
    {
        update_scoped(cx, &scope, name, value, update)?;
    }
    Ok(())
}

/// Apply `update` to a model-owned property scope.
pub(super) fn update_scoped(
    cx: &mut Cx<'_>,
    scope: &PropScope,
    name: &[u8],
    value: Option<BString>,
    update: Update,
) -> Result<(), CmdError> {
    if matches!(scope, PropScope::Directory(_))
        && matches!(
            name,
            b"SUBDIRECTORIES"
                | b"BUILDSYSTEM_TARGETS"
                | b"IMPORTED_TARGETS"
                | b"PARENT_DIRECTORY"
                | b"SOURCE_DIR"
                | b"BINARY_DIR"
                | b"LISTFILE_STACK"
                | b"TESTS"
        )
    {
        return Ok(());
    }
    if let PropScope::Target(id) = scope
        && matches!(name, b"BINARY_DIR" | b"IMPORTED" | b"SOURCE_DIR")
        && let Some(target) = cx.project().target_mut(*id)
    {
        if let Some(value) = value {
            let previous = target
                .props
                .get(name)
                .map_or(b"".as_slice(), |value| value.as_slice());
            target
                .props
                .set(name.into(), update.value(previous, &value));
        } else if matches!(update, Update::Set) {
            target.props.unset(name);
        }
        return Ok(());
    }
    let value = if matches!(scope, PropScope::Target(_))
        && name == b"SOURCES"
        && !matches!(update, Update::AppendString)
    {
        value.map(|value| list::join(list::split(&value, list::Empty::Drop)))
    } else {
        value
    };
    let backtrace = property_backtrace(cx, scope);
    let origin = PropOrigin {
        dir: cx.current_dir_id(),
        backtrace: &backtrace,
    };
    let project = cx.project();
    let result = match (update, value) {
        (Update::Set, value) => project.set_prop(scope, name, value, origin),
        (Update::Append, Some(value)) => {
            project.append_prop(scope, name, &value, AppendMode::List, origin)
        }
        (Update::AppendString, Some(value)) => {
            project.append_prop(scope, name, &value, AppendMode::String, origin)
        }
        (_, None) => Ok(()),
    };
    match result {
        Ok(()) => {
            if let (PropScope::Test { dir, name: test }, b"WORKING_DIRECTORY") = (scope, name) {
                let value = project.get_prop(scope, name);
                if let Some(id) = project.find_test(*dir, test)
                    && let Some(entry) = project.test_mut(id)
                {
                    entry.working_directory = value;
                }
            }
            Ok(())
        }
        Err(ModelError::ReadOnly) => Err(crate::command_error(
            cx,
            quoted("", name, " property is read-only\n"),
        )),
        Err(other) => Err(CmdError::status(other.to_string())),
    }
}

fn property_backtrace(cx: &mut Cx<'_>, scope: &PropScope) -> Backtrace {
    let current = cx.current_dir_id();
    let owner = {
        let project = cx.project();
        match scope {
            PropScope::Source { dir, .. } => Some(*dir),
            PropScope::FileSet(id) => project
                .file_set(*id)
                .and_then(|set| project.target(set.target))
                .map(|target| target.dir),
            _ => None,
        }
    };
    let Some(owner) = owner.filter(|&dir| dir != current) else {
        return cx.backtrace();
    };
    let project = cx.project();
    let mut cursor = current;
    while let Some(parent) = project.dir(cursor).parent {
        if parent == owner {
            return project.dir(cursor).backtrace.clone();
        }
        cursor = parent;
    }
    let file = wefti_host::path::from_native_cmake(
        &wefti_host::path::to_native(&project.dir(owner).source_dir).join("CMakeLists.txt"),
    );
    Backtrace::default().push(Frame {
        file: file.as_slice().into(),
        line: 0,
        name: None,
        kind: FrameKind::Command,
    })
}

fn set_cache(
    cx: &mut Cx<'_>,
    entry: &[u8],
    name: &[u8],
    value: Option<BString>,
    update: Update,
) -> Result<(), CmdError> {
    let ty = cx.cache().get(entry).map(|entry| entry.ty).ok_or_else(|| {
        CmdError::status(quoted(
            "could not find CACHE variable ",
            entry,
            ".  Perhaps it has not yet been created.",
        ))
    })?;
    match name {
        b"VALUE" | b"HELPSTRING" | b"STRINGS" => {}
        b"TYPE" => {
            let new = value.as_ref().map_or(b"".as_slice(), AsRef::as_ref);
            let new = update.value(ty.as_str().as_bytes(), new);
            if !CacheType::parse(&new).is_some_and(|ty| ty.as_str().as_bytes() == new.as_slice()) {
                return Err(CmdError::status(quoted(
                    "given invalid CACHE entry TYPE \"",
                    &new,
                    "\"",
                )));
            }
        }
        b"ADVANCED" => {
            if let Some(new) = &value
                && !truth::is_on(new)
                && !truth::is_off(new)
            {
                return Err(CmdError::status(quoted(
                    "given non-boolean value \"",
                    new,
                    "\" for CACHE property \"ADVANCED\".",
                )));
            }
        }
        _ => {
            return Err(CmdError::status(quoted(
                "given invalid CACHE property ",
                name,
                ".  Settable CACHE properties are: ADVANCED, HELPSTRING, STRINGS, TYPE, and VALUE.",
            )));
        }
    }
    check_cache_bytes(cx, entry, name, value.as_ref(), update)?;
    update_scoped(cx, &PropScope::Cache(entry.into()), name, value, update)
}

/// Refuse a cache property write that would pass `limits.max_cache_bytes`, before the
/// entry changes.
fn check_cache_bytes(
    cx: &mut Cx<'_>,
    entry: &[u8],
    name: &[u8],
    value: Option<&BString>,
    update: Update,
) -> Result<(), CmdError> {
    let Some(new) = value else {
        return Ok(());
    };
    let limit = cx.limits().max_cache_bytes;
    let cache = cx.cache();
    let (old_len, key_len) = cache.get(entry).map_or((0, 0), |cached| match name {
        b"VALUE" => (cached.value.len(), 0),
        b"HELPSTRING" => (cached.help.len(), 0),
        b"TYPE" => (0, 0),
        _ => cached
            .props
            .get(name)
            .map_or((0, name.len()), |old| (old.len(), 0)),
    });
    let new_len = match update {
        Update::Set => new.len(),
        Update::Append if old_len > 0 && !new.is_empty() => {
            old_len.saturating_add(1).saturating_add(new.len())
        }
        Update::Append | Update::AppendString => old_len.saturating_add(new.len()),
    };
    let projected = cache
        .bytes()
        .saturating_add(cache.reserved_bytes())
        .saturating_sub(old_len)
        .saturating_add(new_len)
        .saturating_add(key_len);
    if projected > limit {
        cx.set_fatal();
        return Err(CmdError::status(format!(
            "Cache storage would exceed the {limit}-byte limit."
        )));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn source_properties_apply_legacy_options_before_modern_pairs() -> crate::test_support::TestResult {
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream, path::to_native};

    let cwd = to_native(if cfg!(windows) { b"C:/work" } else { b"/work" });
    let exe = cwd.join("cmake");
    let src = cwd.join("src");
    let host = Arc::new(PureHost::new(cwd.clone(), exe.clone()));
    host.seed_file(&src.join("CMakeLists.txt"), br#"
cmake_minimum_required(VERSION 4.5)
add_library(target INTERFACE)
set_source_files_properties(input.cpp TARGET_DIRECTORY target
  ABSTRACT WRAP_EXCLUDE GENERATED COMPILE_FLAGS -old OBJECT_DEPENDS deps
  PROPERTIES COMPILE_FLAGS -new)
foreach(pair IN ITEMS "ABSTRACT;1" "WRAP_EXCLUDE;1" "GENERATED;1" "COMPILE_FLAGS;-new" "OBJECT_DEPENDS;deps")
  list(GET pair 0 name)
  list(GET pair 1 expected)
  get_source_file_property(actual input.cpp "${name}")
  if(NOT actual STREQUAL expected)
    message(FATAL_ERROR "Unexpected ${name} value: ${actual}")
  endif()
endforeach()
set_source_files_properties(input.cpp COMPILE_FLAGS)
"#)?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            cwd.join("data"),
            exe,
            cwd.clone(),
        ),
        crate::register_all,
    );
    assert_eq!(
        interp
            .run_configure(&src, &cwd.join("build"), &[])
            .exit_code,
        1
    );
    let diagnostics = host.stream_bytes(Stream::Stderr).to_string();
    assert!(
        diagnostics.contains("COMPILE_FLAGS with no flags"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("Unexpected"), "{diagnostics}");
    Ok(())
}

#[cfg(test)]
#[test]
fn set_directory_properties_accepts_singular_property_keyword() -> crate::test_support::TestResult {
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream, path::to_native};

    let cwd = to_native(if cfg!(windows) { b"C:/work" } else { b"/work" });
    let exe = cwd.join("cmake");
    let src = cwd.join("src");
    let host = Arc::new(PureHost::new(cwd.clone(), exe.clone()));
    host.seed_file(
        &src.join("CMakeLists.txt"),
        br#"
cmake_minimum_required(VERSION 4.5)
project(laszip_like NONE)
set_directory_properties(PROPERTY FOO bar BAZ qux)
get_directory_property(v1 FOO)
get_directory_property(v2 BAZ)
if(NOT v1 STREQUAL "bar" OR NOT v2 STREQUAL "qux")
  message(FATAL_ERROR "Unexpected values: ${v1} / ${v2}")
endif()
set_directory_properties(PROPERTY ODD)
"#,
    )?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            cwd.join("data"),
            exe,
            cwd.clone(),
        ),
        crate::register_all,
    );
    assert_eq!(
        interp
            .run_configure(&src, &cwd.join("build"), &[])
            .exit_code,
        1
    );
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(stderr.contains("Wrong number of arguments"), "{stderr}");
    assert!(!stderr.contains("Unexpected"), "{stderr}");
    Ok(())
}

#[cfg(test)]
#[test]
fn property_modifiers_control_all_scopes_and_end_the_value_list() -> crate::test_support::TestResult
{
    use std::path::Path;
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream};

    let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
    let host = Arc::new(PureHost::new(cwd.into(), cwd.join("cmake")));
    let source = cwd.join("src");
    host.seed_file(
        &source.join("CMakeLists.txt"),
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(p NONE)
        add_library(a STATIC a.c)
        set_property(TARGET a PROPERTY COMPILE_DEFINITIONS ONE)
        set_property(TARGET a PROPERTY COMPILE_DEFINITIONS TWO APPEND)
        get_target_property(definitions a COMPILE_DEFINITIONS)
        set_property(GLOBAL PROPERTY X one)
        set_property(GLOBAL PROPERTY X two APPEND)
        set_property(GLOBAL PROPERTY X three APPEND APPEND_STRING)
        set_property(GLOBAL PROPERTY X four APPEND_STRING APPEND)
        set_property(GLOBAL PROPERTY X APPEND)
        get_property(joined GLOBAL PROPERTY X)
        set_property(GLOBAL PROPERTY Empty "" end)
        get_property(empty GLOBAL PROPERTY Empty)
        set_property(GLOBAL PROPERTY Reset value)
        set_property(GLOBAL PROPERTY Reset)
        get_property(reset GLOBAL PROPERTY Reset SET)
        set_property(GLOBAL PROPERTY Missing APPEND_STRING)
        get_property(missing GLOBAL PROPERTY Missing SET)
        set_property(GLOBAL PROPERTY First x PROPERTY Second y)
        get_property(second GLOBAL PROPERTY Second)
        set_property(SOURCE a.c DIRECTORY . PROPERTY X base)
        set_property(SOURCE a.c PROPERTY X value APPEND TARGET_DIRECTORY a)
        get_source_file_property(scoped a.c DIRECTORY . X)
        set_property(INSTALL a PROPERTY X core)
        set_property(INSTALL a PROPERTY X extra APPEND_STRING)
        set_property(INSTALL a PROPERTY X tail APPEND)
        set_property(INSTALL a PROPERTY X APPEND)
        get_property(installed INSTALL a PROPERTY X)
        set_property(GLOBAL PROPERTY X value APPEND invalid)
    "#,
    )?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            cwd,
            cwd.join("cmake"),
            cwd,
        ),
        crate::register_all,
    );
    assert_eq!(
        interp
            .run_configure(&source, &cwd.join("build"), &[])
            .exit_code,
        1
    );
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(
        stderr.contains("given invalid argument \"invalid\"."),
        "{stderr}"
    );
    let mut cx = interp.cx();
    for (name, value) in [
        (b"definitions".as_slice(), "ONE;TWO"),
        (b"joined", "one;twothree;four"),
        (b"empty", ";end"),
        (b"reset", "0"),
        (b"missing", "0"),
        (b"second", "x;y"),
        (b"scoped", "base;value"),
        (b"installed", "core;extra;tail;"),
    ] {
        assert_eq!(cx.var(name), Some(value.into()), "{}", BString::from(name));
    }
    Ok(())
}

use wefti_base::BString;
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_eval::{CmdError, CmdResult, Cx, Flow};
use wefti_expr::ExpandedArg;
use wefti_host::{Follow, path};
use wefti_model::CacheType;

use super::cat;
use super::search_paths::setting_enabled;
use directories::{
    directories, join_normalized, join_preserving_parent, normalize_owned, strip_trailing_slashes,
};
use options::Options;
use search::Search;

mod architecture;
mod directories;
mod options;
mod search;

#[derive(Clone, Copy)]
enum Kind {
    File,
    Path,
    Program,
    Library,
}

impl Kind {
    fn command(self) -> &'static str {
        match self {
            Self::File => "find_file",
            Self::Path => "find_path",
            Self::Program => "find_program",
            Self::Library => "find_library",
        }
    }

    fn cache_type(self) -> CacheType {
        match self {
            Self::Path => CacheType::Path,
            _ => CacheType::Filepath,
        }
    }

    fn help(self) -> BString {
        match self {
            Self::File | Self::Path => "Path to a file.",
            Self::Program => "Path to a program.",
            Self::Library => "Path to a library.",
        }
        .into()
    }

    fn root_mode_setting(self) -> &'static [u8] {
        match self {
            Self::File | Self::Path => b"CMAKE_FIND_ROOT_PATH_MODE_INCLUDE",
            Self::Program => b"CMAKE_FIND_ROOT_PATH_MODE_PROGRAM",
            Self::Library => b"CMAKE_FIND_ROOT_PATH_MODE_LIBRARY",
        }
    }
}

pub(super) fn find_file(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    find(cx, args, Kind::File)
}

pub(super) fn find_path(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    find(cx, args, Kind::Path)
}

pub(super) fn find_program(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    find(cx, args, Kind::Program)
}

pub(super) fn find_library(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    find(cx, args, Kind::Library)
}

fn find(cx: &mut Cx<'_>, args: &[ExpandedArg], kind: Kind) -> CmdResult {
    let Some((var, rest)) = args.split_first().filter(|(_, rest)| !rest.is_empty()) else {
        return Err(CmdError::Status(
            "called with incorrect number of arguments".into(),
        ));
    };
    let var = &var.value;
    let options = Options::parse(cx, rest)?;
    let previous = cx.cache().get(var).cloned();
    let new = cx.policy(PolicyId::new(125)) == PolicyStatus::New;
    let placeholder = previous
        .as_ref()
        .is_some_and(|entry| entry.props.get(Cx::CACHE_PLACEHOLDER).is_some());
    let existing = cx
        .var(var)
        .filter(|_| !placeholder || cx.var_normal_only(var).is_some());
    let untyped = previous
        .as_ref()
        .is_some_and(|entry| entry.ty == CacheType::Uninitialized);
    let (ty, help) = previous.as_ref().filter(|_| !untyped).map_or_else(
        || {
            (
                kind.cache_type(),
                options.doc.clone().unwrap_or_else(|| kind.help()),
            )
        },
        |entry| (entry.ty, entry.help.clone()),
    );
    if let Some(existing) = existing
        .as_ref()
        .filter(|v| v.as_slice() != b"NOTFOUND" && !v.ends_with(b"-NOTFOUND"))
    {
        if new {
            let normalized = normalize_existing(cx, existing);
            if options.no_cache {
                cx.set_var(var, normalized);
            } else if normalized != *existing || untyped {
                cx.write_cache(var, normalized.clone(), ty, &help);
                update_normal(cx, var, normalized, false);
            }
        } else if options.no_cache {
            cx.set_var(var, existing.clone());
        } else if let Some(entry) = previous.filter(|_| untyped) {
            let value = cx.cache_paths(&entry.value);
            cx.write_cache(var, value.clone(), ty, &help);
            update_normal(cx, var, value, true);
        }
        return Ok(Flow::Normal);
    }

    if options.names_per_dir && matches!(kind, Kind::File | Kind::Path) {
        return Err(CmdError::Status("does not support NAMES_PER_DIR".into()));
    }
    if options.optional && options.required {
        return Err(CmdError::Status(
            "cannot be both REQUIRED and OPTIONAL".into(),
        ));
    }

    let directories = directories(cx, kind, &options)?;
    let mut search = Search::new(cx, kind, &options, var);
    let found = search.run(cx, directories)?;
    search.log(cx, var);
    search.log_event(cx, var, found.as_deref(), existing.is_some());
    let mut value = found
        .as_deref()
        .map_or_else(|| cat(&[var, b"-NOTFOUND"]), path::from_native_cmake);
    if found.is_some() && options.no_cache && matches!(kind, Kind::Path) && !value.ends_with(b"/") {
        value.push(b'/');
    }
    if options.no_cache {
        cx.set_var(var, value);
    } else {
        let mut cached = value.clone();
        if let Some(entry) = previous.filter(|_| untyped && !placeholder) {
            if !new {
                cached = entry.value;
            }
            if matches!(ty, CacheType::Path | CacheType::Filepath) {
                cached = cx.cache_paths(&cached);
            }
        }
        cx.write_cache(var, cached, ty, &help);
        update_normal(cx, var, value, true);
    }
    if found.is_none()
        && (options.required || !options.optional && cx.var_is_on(b"CMAKE_FIND_REQUIRED"))
    {
        let what: &[u8] = match kind {
            Kind::File | Kind::Path => b"files",
            _ => b"names",
        };
        let mut names = Vec::new();
        for (index, name) in options.names.iter().enumerate() {
            names.extend_from_slice(if index == 0 { b" " } else { b", " });
            names.extend_from_slice(name);
        }
        return Err(crate::command_error(
            cx,
            cat(&[
                b"Could not find ",
                var,
                b" using the following ",
                what,
                b":",
                &names,
            ]),
        ));
    }
    Ok(Flow::Normal)
}

fn normalize_existing(cx: &Cx<'_>, value: &BString) -> BString {
    if value.is_empty() {
        return value.clone();
    }
    let absolute = normalize_owned(cx.host().initial_cwd().join(path::to_native(value)));
    if cx.host().metadata(&absolute, Follow::Yes).is_ok() {
        path::from_native_cmake(&absolute)
    } else {
        value.clone()
    }
}

fn update_normal(cx: &mut Cx<'_>, name: &[u8], value: BString, warn: bool) {
    if cx.policy(PolicyId::new(126)) == PolicyStatus::New {
        if cx.var_normal_only(name).is_some() {
            cx.set_var(name, value);
        }
    } else if warn {
        cx.clear_cache_shadow(name);
    } else {
        cx.unset_var(name);
    }
}

fn use_default(cx: &Cx<'_>, disabled: bool, setting: &[u8]) -> bool {
    !disabled && setting_enabled(cx, setting)
}

#[cfg(test)]
#[test]
fn find_ignores_advanced_placeholders_and_keeps_initialized_values()
-> crate::test_support::TestResult {
    use std::path::Path;
    use std::sync::Arc;

    use wefti_eval::{CacheDefine, Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream};

    let work = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
    let host = Arc::new(PureHost::new(work.into(), work.join("cmake")));
    host.seed_file(&work.join("include/found.h"), b"")?;
    let script = work.join("find.cmake");
    host.seed_file(&script, br#"
        cmake_minimum_required(VERSION 4.5)
        cmake_policy(SET CMP0102 OLD)
        cmake_policy(SET CMP0125 OLD)
        mark_as_advanced(program file directory library hit no_cache over_normal)
        find_program(program NAMES missing NO_DEFAULT_PATH)
        find_file(file NAMES missing NO_DEFAULT_PATH)
        find_path(directory NAMES missing NO_DEFAULT_PATH)
        find_library(library NAMES missing NO_DEFAULT_PATH)
        find_file(hit NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        find_file(no_cache NAMES missing NO_DEFAULT_PATH NO_CACHE)
        set(over_normal "")
        find_file(over_normal NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        set(normal "")
        find_file(normal NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        set(typed "" CACHE STRING "Existing")
        find_file(typed NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        find_file(untyped NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        set(retry retry-NOTFOUND CACHE FILEPATH "")
        find_file(retry NAMES found.h PATHS "${CMAKE_CURRENT_LIST_DIR}/include" NO_DEFAULT_PATH)
        cmake_policy(SET CMP0102 NEW)
        mark_as_advanced(new)
        find_file(new NAMES missing NO_DEFAULT_PATH NO_CACHE)
    "#)?;
    let mut config = InterpConfig::new(
        host.clone(),
        RunMode::Script,
        work,
        work.join("cmake"),
        work,
    );
    config.defines.push(CacheDefine {
        name: "untyped".into(),
        ty: None,
        value: "".into(),
    });
    let mut interp = Interp::new(config, crate::register_all);
    assert_eq!(
        interp.run_script(&script).exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let mut cx = interp.cx();
    let found = path::from_native_cmake(&work.join("include/found.h"));
    for (name, ty, value, advanced) in [
        (
            b"program".as_slice(),
            CacheType::Filepath,
            b"program-NOTFOUND".as_slice(),
            true,
        ),
        (b"file", CacheType::Filepath, b"file-NOTFOUND", true),
        (b"directory", CacheType::Path, b"directory-NOTFOUND", true),
        (b"library", CacheType::Filepath, b"library-NOTFOUND", true),
        (b"hit", CacheType::Filepath, found.as_slice(), true),
        (b"no_cache", CacheType::Uninitialized, b"", true),
        (b"over_normal", CacheType::Filepath, b"", true),
        (b"typed", CacheType::String, b"", false),
        (b"untyped", CacheType::Filepath, b"", false),
        (b"retry", CacheType::Filepath, found.as_slice(), false),
    ] {
        let entry = cx
            .cache()
            .get(name)
            .ok_or_else(|| format!("Missing cache entry {}.", BString::from(name)))?;
        assert_eq!(
            (entry.ty, entry.value.as_slice(), entry.advanced),
            (ty, value, advanced),
            "{}",
            BString::from(name)
        );
        assert_eq!(
            entry.props.get(Cx::CACHE_PLACEHOLDER).is_some(),
            name == b"no_cache"
        );
    }
    assert_eq!(cx.var_normal_only(b"normal"), Some("".into()));
    assert!(!cx.cache().contains(b"normal"));
    assert_eq!(
        cx.var_normal_only(b"no_cache"),
        Some("no_cache-NOTFOUND".into())
    );
    assert_eq!(cx.var_normal_only(b"new"), Some("new-NOTFOUND".into()));
    assert!(!cx.cache().contains(b"new"));
    Ok(())
}

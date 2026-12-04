use wefti_base::{BString, list, path_lex::Lexical, truth};
use wefti_diag::{Effect, MessageKind, PolicyId, PolicyStatus};
use wefti_eval::{CmdError, CmdResult, Cx, Flow};
use wefti_expr::ExpandedArg;
use wefti_host::{Follow, path};
use wefti_model::PropScope;

use super::computed::{boolean, directory_value, global_value, source_value};
use super::file_set::{file_set_id, file_set_selection, file_set_target, file_set_value};
use super::scope::{
    RESOLVED_SOURCE_LOCATION, SOURCE_EXTENSIONS, SourceSelection, alias_value, check_directory,
    find_target, select_source, single_name, source_directory, source_file_resolves_path,
    source_paths, source_scopes, test_names,
};
use super::{is_inherited, model_value, quoted, values};
use crate::targets::target_location;

pub(in crate::policy_misc) fn get_directory(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let [out, args @ ..] = args.as_slice() else {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    };
    let (directory, query) = match args {
        [b"DIRECTORY", dir, rest @ ..] => (Some(*dir), rest),
        _ => (None, args),
    };
    let dir = check_directory(cx, directory.as_slice())?;
    let result = match query {
        [b"DEFINITION", name] if dir == cx.current_dir_id() => cx.var(name),
        [b"DEFINITION", name] => cx
            .project()
            .dir(dir)
            .vars
            .get(name)
            .cloned()
            .or_else(|| cx.cache().get(name).map(|entry| entry.value.clone())),
        [b""] => {
            return Err(CmdError::status(
                "given empty string for the property name to get",
            ));
        }
        [name] if *name != b"DIRECTORY" => {
            let inherited = is_inherited(cx, b"DIRECTORY", name);
            directory_value(cx, dir, name, inherited)
        }
        _ => {
            return Err(CmdError::status(
                "called with incorrect number of arguments",
            ));
        }
    };
    cx.set_var(out, result.unwrap_or_default());
    Ok(Flow::Normal)
}

pub(in crate::policy_misc) fn get_source(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let [out, source, options @ ..] = args.as_slice() else {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    };
    let (dir, name, scoped) = match options {
        [option @ (b"DIRECTORY" | b"TARGET_DIRECTORY"), value, name] => {
            (source_directory(cx, option, value)?, *name, true)
        }
        [name] => (cx.current_dir_id(), *name, false),
        _ => {
            return Err(CmdError::status(
                "called with incorrect number of arguments",
            ));
        }
    };
    let inherited = is_inherited(cx, b"SOURCE", name);
    let value = query_source(
        cx,
        SourceSelection {
            dir,
            source,
            scoped,
        },
        name,
        inherited,
        false,
    )
    .unwrap_or_else(|| "NOTFOUND".into());
    cx.set_var(out, value);
    Ok(Flow::Normal)
}

/// Read an explicit or computed source property in the selected directory.
pub(super) fn query_source(
    cx: &mut Cx<'_>,
    selection: SourceSelection<'_>,
    name: &[u8],
    inherited: bool,
    create: bool,
) -> Option<BString> {
    let SourceSelection {
        dir,
        source,
        scoped,
    } = selection;
    if name == b"GENERATED"
        && let Some(value) = super::generated::global_value(cx, dir, source)
    {
        return Some(value);
    }
    let scope = if name == b"LANGUAGE" {
        select_source(cx, dir, source, scoped, false)
            .or_else(|| {
                registered_source(cx, &selection).map(|path| PropScope::Source { dir, path })
            })
            .or_else(|| {
                create
                    .then(|| select_source(cx, dir, source, scoped, true))
                    .flatten()
            })
    } else {
        select_source(cx, dir, source, scoped, create || name == b"LOCATION")
    }?;
    if name == b"LOCATION"
        && let PropScope::Source { path: key, .. } = &scope
    {
        if let Some(path) = cx.project().get_prop(&scope, RESOLVED_SOURCE_LOCATION) {
            return Some(path);
        }
        let path = source_location(cx, &selection, key, true)?;
        cx.project()
            .dir_mut(dir)
            .source_props
            .entry(key.clone())
            .or_default()
            .set(RESOLVED_SOURCE_LOCATION.into(), path.clone());
        return Some(path);
    }
    if name == b"GENERATED"
        && super::generated::is_strict(cx, dir)
        && let PropScope::Source { path, .. } = &scope
    {
        return Some(boolean(
            cx.project().dir(dir).generated_sources.contains(path),
        ));
    }
    source_value(cx, &scope, name, inherited).or_else(|| {
        let PropScope::Source { path, .. } = &scope else {
            return None;
        };
        (name == b"LANGUAGE").then(|| source_language(cx, &selection, path))
    })
}

/// Find a relative source registered by target creation before it has properties.
fn registered_source(cx: &mut Cx<'_>, selection: &SourceSelection<'_>) -> Option<BString> {
    let [source_path, binary_path] = source_paths(cx, selection.source);
    let extension = source_extension(&source_path);
    let allows_extension = !known_source_extension(extension)
        && ambiguous_extension(cx, selection.dir)
        && cx
            .project()
            .languages()
            .language_for_extension(extension)
            .is_none()
        && !source_file_resolves_path(cx, &source_path);
    let matches = |registered: &[u8], query: &[u8]| {
        registered == query
            || allows_extension
                && registered
                    .strip_prefix(query)
                    .and_then(|tail| tail.strip_prefix(b"."))
                    .is_some_and(known_source_extension)
    };
    let dir = cx.project().dir(selection.dir);
    let order = dir.props.get(crate::custom::SOURCE_ORDER_PROP)?;
    let relative = !selection.scoped && !Lexical::new(selection.source).absolute();
    for entry in order.split(|&byte| byte == 0) {
        let [b'R', name @ ..] = entry else {
            continue;
        };
        for base in [&dir.source_dir, &dir.binary_dir] {
            let full = Lexical::new(&Lexical::new(base).append(name)).normalize();
            if matches(&full, &source_path) || relative && matches(&full, &binary_path) {
                return Some(full);
            }
        }
    }
    None
}

/// Look up a source extension in the enabled language registry.
fn source_language(cx: &mut Cx<'_>, selection: &SourceSelection<'_>, source: &BString) -> BString {
    let language = |cx: &mut Cx<'_>, file: &[u8]| {
        cx.project()
            .languages()
            .language_for_extension(source_extension(file))
            .cloned()
    };
    let resolved = cx.project().get_prop(
        &PropScope::Source {
            dir: selection.dir,
            path: source.clone(),
        },
        RESOLVED_SOURCE_LOCATION,
    );
    if let Some(resolved) = resolved {
        return language(cx, &resolved).unwrap_or_default();
    }
    if let Some(language) = language(cx, source) {
        return language;
    }
    if !selection.scoped
        && !Lexical::new(selection.source).absolute()
        && ambiguous_extension(cx, selection.dir)
        && !known_source_extension(source_extension(source))
        && let Some(resolved) = source_location(cx, selection, source, false)
    {
        return language(cx, &resolved).unwrap_or_default();
    }
    BString::default()
}

/// Return whether legacy policies allow omitted source extensions.
fn ambiguous_extension(cx: &mut Cx<'_>, dir: wefti_model::DirId) -> bool {
    [115, 187]
        .into_iter()
        .any(|id| super::generated::policy(cx, dir, PolicyId::new(id)) != PolicyStatus::New)
}

fn source_extension(file: &[u8]) -> &[u8] {
    let name = Lexical::new(file).filename();
    name.iter()
        .rposition(|&byte| byte == b'.')
        .and_then(|dot| name.get(dot + 1..))
        .unwrap_or_default()
}

fn known_source_extension(extension: &[u8]) -> bool {
    SOURCE_EXTENSIONS
        .split_ascii_whitespace()
        .any(|known| known.as_bytes() == extension)
}

fn source_location(
    cx: &mut Cx<'_>,
    selection: &SourceSelection<'_>,
    known: &BString,
    report: bool,
) -> Option<BString> {
    let SourceSelection {
        dir,
        source,
        scoped,
    } = *selection;
    let [source_path, binary_path] = source_paths(cx, source);
    let paths = std::iter::once(&source_path).chain((!scoped).then_some(&binary_path));
    let is_global = super::generated::is_strict(cx, dir);
    let is_generated = |cx: &mut Cx<'_>, path: &BString| {
        let model = cx.project();
        model.dir(dir).generated_sources.contains(path)
            || is_global && model.is_globally_generated(path)
    };
    let source_props = cx.project().dir(dir).source_props.get(known);
    if source_props
        .and_then(|props| props.get(b"GENERATED"))
        .is_some_and(|value| truth::is_on(value))
    {
        return Some(if scoped { source_path } else { binary_path });
    }
    let policy = PolicyId::new(115);
    let status = super::generated::policy(cx, dir, policy);
    let accept = |cx: &mut Cx<'_>, path: &BString| {
        is_generated(cx, path)
            || cx
                .host()
                .metadata(&path::to_native(path), Follow::Yes)
                .is_ok()
    };
    for path in paths {
        if accept(cx, path) {
            return Some(path.clone());
        }
        if status != PolicyStatus::New {
            for extension in SOURCE_EXTENSIONS.split_ascii_whitespace() {
                let candidate: BString = [path.as_slice(), b".", extension.as_bytes()]
                    .concat()
                    .into();
                if accept(cx, &candidate) {
                    if report && status == PolicyStatus::Warn {
                        let detail = [b"File:\n  ", candidate.as_slice()].concat();
                        cx.issue_policy_warning(policy, b"", &detail);
                    }
                    return Some(candidate);
                }
            }
        }
    }
    if !report {
        return None;
    }
    let mut body: BString = [b"Cannot find source file:\n  ", source].concat().into();
    if status != PolicyStatus::New {
        body.extend_from_slice(b"\nTried extensions");
        for extension in SOURCE_EXTENSIONS.split_ascii_whitespace() {
            body.extend_from_slice(b" .");
            body.extend_from_slice(extension.as_bytes());
        }
    }
    cx.issue(MessageKind::Error, Effect::SetError, None, body);
    None
}

#[derive(Clone, Copy)]
enum QueryMode {
    Value,
    Set,
    Defined,
    Brief,
    Full,
}

struct PropertyQuery<'a> {
    definition_scope: &'a [u8],
    name: &'a [u8],
    mode: QueryMode,
    owner: PropertyOwner<'a>,
}

impl<'a> PropertyQuery<'a> {
    fn parse(cx: &mut Cx<'_>, scope: &'a [u8], args: &[&'a [u8]]) -> Result<Self, CmdError> {
        if !matches!(
            scope,
            b"GLOBAL"
                | b"DIRECTORY"
                | b"RULE"
                | b"TARGET"
                | b"FILE_SET"
                | b"SOURCE"
                | b"TEST"
                | b"VARIABLE"
                | b"CACHE"
                | b"INSTALL"
        ) {
            return Err(CmdError::status(quoted(
                "given invalid scope ",
                scope,
                ".  Valid scopes are GLOBAL, DIRECTORY, RULE, TARGET, FILE_SET, SOURCE, TEST, VARIABLE, CACHE, INSTALL.",
            )));
        }
        let mut words = args.splitn(2, |arg| *arg == b"PROPERTY");
        let names = words.next().unwrap_or_default();
        let Some([name, tail @ ..]) = words.next() else {
            return Err(CmdError::status("not given a PROPERTY <name> argument."));
        };
        let mut mode = QueryMode::Value;
        for option in tail {
            mode = match *option {
                b"SET" => QueryMode::Set,
                b"DEFINED" => QueryMode::Defined,
                b"BRIEF_DOCS" => QueryMode::Brief,
                b"FULL_DOCS" => QueryMode::Full,
                other => {
                    return Err(CmdError::status(quoted(
                        "given invalid argument \"",
                        other,
                        "\".",
                    )));
                }
            };
        }
        let owner = PropertyOwner::parse(cx, scope, names)?;
        let definition_scope = if scope == b"CACHE" {
            b"CACHED_VARIABLE"
        } else {
            scope
        };
        Ok(Self {
            definition_scope,
            name,
            mode,
            owner,
        })
    }

    fn value(self, cx: &mut Cx<'_>) -> Result<Option<BString>, CmdError> {
        let definition = cx
            .global()
            .defined_props
            .iter()
            .find(|entry| entry.scope == self.definition_scope && entry.name == self.name);
        let value = match self.mode {
            QueryMode::Defined => Some(boolean(definition.is_some())),
            QueryMode::Brief | QueryMode::Full => {
                let docs = definition.map(|entry| match self.mode {
                    QueryMode::Brief => &entry.brief_docs,
                    _ => &entry.full_docs,
                });
                Some(
                    docs.filter(|doc| !doc.is_empty())
                        .cloned()
                        .unwrap_or_else(|| "NOTFOUND".into()),
                )
            }
            QueryMode::Value | QueryMode::Set => {
                let inherited = definition.is_some_and(|entry| entry.inherited);
                let value = self.owner.value(cx, self.name, inherited)?;
                if matches!(self.mode, QueryMode::Set) {
                    Some(boolean(value.is_some()))
                } else {
                    value
                }
            }
        };
        Ok(value)
    }
}

enum PropertyOwner<'a> {
    Global,
    Variable,
    Target(&'a [u8]),
    Rule(&'a [u8]),
    FileSet { set: &'a [u8], target: &'a [u8] },
    Source(Option<SourceSelection<'a>>),
    Model(PropScope),
}

impl<'a> PropertyOwner<'a> {
    fn parse(cx: &mut Cx<'_>, scope: &[u8], names: &[&'a [u8]]) -> Result<Self, CmdError> {
        Ok(match scope {
            b"GLOBAL" if names.is_empty() => Self::Global,
            b"VARIABLE" if names.is_empty() => Self::Variable,
            b"GLOBAL" | b"VARIABLE" => {
                return Err(CmdError::status(quoted(
                    "given name for ",
                    scope,
                    " scope.",
                )));
            }
            b"TARGET" => Self::Target(single_name(scope, names)?),
            b"RULE" => Self::Rule(single_name(scope, names)?),
            b"CACHE" => Self::Model(PropScope::Cache(single_name(scope, names)?.into())),
            b"INSTALL" => Self::Model(PropScope::Install {
                file: single_name(scope, names)?.into(),
            }),
            b"DIRECTORY" => Self::Model(PropScope::Directory(check_directory(cx, names)?)),
            b"SOURCE" => Self::Source(source_scopes(cx, names, true)?.pop()),
            b"TEST" => {
                let (tests, dir) = test_names(cx, names)?;
                let test = single_name(scope, tests)?;
                Self::Model(PropScope::Test {
                    dir,
                    name: test.into(),
                })
            }
            b"FILE_SET" => {
                let (names, target) = file_set_selection(names)?;
                let set = single_name(scope, names)?;
                if set.is_empty() {
                    return Err(CmdError::status("not given name for FILE_SET scope."));
                }
                Self::FileSet { set, target }
            }
            _ => return Err(CmdError::status(quoted("given invalid scope ", scope, "."))),
        })
    }

    fn value(
        self,
        cx: &mut Cx<'_>,
        name: &[u8],
        inherited: bool,
    ) -> Result<Option<BString>, CmdError> {
        Ok(match self {
            Self::Global => global_value(cx, name),
            Self::Variable => cx.var(name),
            Self::Rule(rule) => {
                let dir = cx.current_dir_id();
                let properties = cx.project().custom_rule(dir, rule).ok_or_else(|| {
                    CmdError::status(format!(
                        "could not find RULE {}.  Perhaps it has not yet been created.",
                        BString::from(rule)
                    ))
                })?;
                if let Some(index) = super::rule::command_index(name) {
                    let index = std::str::from_utf8(index)
                        .ok()
                        .and_then(|index| index.parse::<usize>().ok());
                    Some(
                        index
                            .and_then(|index| properties.get(format!("COMMAND_{index}").as_bytes()))
                            .cloned()
                            .unwrap_or_else(|| "NOTFOUND".into()),
                    )
                } else {
                    properties.get(name).cloned()
                }
            }
            Self::Target(target) => {
                let id = find_target(cx, target)?;
                if let Some(value) = target_location(cx, id, name) {
                    return Ok(value);
                }
                if name == b"MANUALLY_ADDED_DEPENDENCIES" {
                    return Ok(cx.project().target(id).and_then(super::manual_dependencies));
                }
                let scope = PropScope::Target(id);
                alias_value(cx, target, name).or_else(|| model_value(cx, &scope, name, inherited))
            }
            Self::FileSet { set, target } => {
                let target_id = file_set_target(cx, target)?;
                let id = file_set_id(cx, target_id, target, set)?;
                file_set_value(cx, id, name, inherited)
            }
            Self::Source(scope) => {
                scope.and_then(|scope| query_source(cx, scope, name, inherited, true))
            }
            Self::Model(PropScope::Directory(dir)) => directory_value(cx, dir, name, inherited),
            Self::Model(scope @ PropScope::Test { .. }) => {
                if let PropScope::Test { dir, name: test } = &scope
                    && cx.project().find_test(*dir, test).is_none()
                {
                    return Err(CmdError::status(quoted(
                        "given TEST name that does not exist: ",
                        test,
                        "",
                    )));
                }
                model_value(cx, &scope, name, inherited)
            }
            Self::Model(scope) => cx.project().get_prop(&scope, name),
        })
    }
}

pub(in crate::policy_misc) fn get(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let args = values(args);
    let [out, scope, rest @ ..] = args.as_slice() else {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    };
    let query = PropertyQuery::parse(cx, scope, rest)?;
    if let Some(value) = query.value(cx)? {
        cx.set_var(out, value);
    } else {
        cx.unset_var(out);
    }
    Ok(Flow::Normal)
}

pub(in crate::policy_misc) fn get_cmake(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [out, name, ..] = args else {
        return Err(CmdError::status(
            "called with incorrect number of arguments",
        ));
    };
    let dir = cx.current_dir_id();
    let value = match name.value.as_slice() {
        b"VARIABLES" | b"MACROS" | b"CACHE_VARIABLES" => {
            directory_value(cx, dir, &name.value, false)
        }
        b"COMPONENTS" => Some(list::join(crate::install::registered(cx.project()))),
        _ => global_value(cx, &name.value),
    };
    cx.set_var(&out.value, value.unwrap_or_else(|| "NOTFOUND".into()));
    Ok(Flow::Normal)
}

#[cfg(test)]
#[test]
fn source_language_uses_registered_sources_and_enabled_extensions()
-> crate::test_support::TestResult {
    use std::path::Path;
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{PureHost, Stream};

    let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
    let host = Arc::new(PureHost::new(cwd.into(), cwd.join("cmake")));
    let source = cwd.join("src");
    for name in ["a.cpp", "a.h", "a.c", "unused.cpp", "child/b.cpp"] {
        host.seed_file(&source.join(name), b"")?;
    }
    host.seed_file(
        &source.join("child/CMakeLists.txt"),
        b"add_library(child STATIC b.cpp)",
    )?;
    host.seed_file(
        &source.join("CMakeLists.txt"),
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(p NONE)
        get_source_file_property(before a.cpp LANGUAGE)
        add_library(a STATIC a.cpp a.h a.c)
        get_target_property(sources a SOURCES)
        list(GET sources 0 first)
        get_source_file_property(after "${first}" LANGUAGE)
        get_source_file_property(header a.h LANGUAGE)
        get_source_file_property(disabled a.c LANGUAGE)
        get_property(computed SOURCE a.cpp PROPERTY LANGUAGE)
        get_property(computed_set SOURCE a.cpp PROPERTY LANGUAGE SET)
        get_source_file_property(unused unused.cpp LANGUAGE)
        get_property(created SOURCE unused.cpp PROPERTY LANGUAGE)
        get_source_file_property(registered unused.cpp LANGUAGE)
        get_property(unset SOURCE a.cpp PROPERTY UNSPECIFIED)
        get_source_file_property(legacy_unset a.cpp UNSPECIFIED)
        set_source_files_properties(unused.cpp PROPERTIES LANGUAGE C)
        get_source_file_property(explicit unused.cpp LANGUAGE)
        add_subdirectory(child)
        get_source_file_property(local child/b.cpp LANGUAGE)
        get_source_file_property(scoped child/b.cpp DIRECTORY child LANGUAGE)
        get_property(target_scoped SOURCE child/b.cpp TARGET_DIRECTORY child PROPERTY LANGUAGE)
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
    {
        let mut cx = interp.cx();
        let languages = cx.project().languages_mut();
        languages.register_language(b"CXX");
        languages.set_extensions(b"CXX", [b"cpp"], [b"h"]);
    }
    assert_eq!(
        interp
            .run_configure(&source, &cwd.join("build"), &[])
            .exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let mut cx = interp.cx();
    for (name, value) in [
        (b"before".as_slice(), Some("NOTFOUND")),
        (b"after", Some("CXX")),
        (b"header", Some("")),
        (b"disabled", Some("")),
        (b"computed", Some("CXX")),
        (b"computed_set", Some("1")),
        (b"unused", Some("NOTFOUND")),
        (b"created", Some("CXX")),
        (b"registered", Some("CXX")),
        (b"unset", None),
        (b"legacy_unset", Some("NOTFOUND")),
        (b"explicit", Some("C")),
        (b"local", Some("NOTFOUND")),
        (b"scoped", Some("CXX")),
        (b"target_scoped", Some("CXX")),
    ] {
        assert_eq!(
            cx.var(name),
            value.map(BString::from),
            "{}",
            BString::from(name)
        );
    }
    let printed = super::print::print_value(&mut cx, b"SOURCE", b"unused.cpp", b"LANGUAGE")
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(printed, Some(Some("C".into())));
    let printed = super::print::print_value(&mut cx, b"SOURCE", b"a.cpp", b"LANGUAGE")
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(printed, Some(Some("CXX".into())));
    Ok(())
}

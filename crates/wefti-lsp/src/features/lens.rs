use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use wefti_host::{Host, path::to_native};
use wefti_json::Value;
use wefti_language_tools::explain::{
    ConfigureExplainSummary, ExplainError, PackageExplainSummary, PackageOutcome,
    PackageTraceSummary,
};
use wefti_syntax::CommandInvocation;

use crate::{
    SemanticTargetDeclaration,
    analysis::Document,
    catalog::code_span,
    json::{get, object, string},
    position::{Position, PositionEncoding},
};

use super::{
    command_name, declarations,
    definition::{file_identity, package_file},
};

pub(crate) const MAX_LENSES: usize = 1024;
pub(crate) const OPEN_PACKAGE: &str = "wefti.openPackage";

pub(crate) fn is_target(command: &CommandInvocation) -> bool {
    matches!(command.lower.as_slice(), b"add_library" | b"add_executable")
}

pub(crate) fn literal_targets(
    doc: &Document,
) -> impl Iterator<Item = SemanticTargetDeclaration> + '_ {
    declarations(doc).filter_map(|decl| {
        (is_target(decl.command) && !doc.is_unfinished(decl.command)).then(|| {
            SemanticTargetDeclaration {
                offset: decl.command.span.start,
                name: decl.name.to_owned(),
            }
        })
    })
}

pub(crate) fn target_lens(
    doc: &Document,
    uri: &str,
    target: &SemanticTargetDeclaration,
    encoding: PositionEncoding,
) -> Option<Value> {
    let command = doc.command_at(target.offset)?;
    if command.span.start != target.offset || !is_target(command) || doc.is_unfinished(command) {
        return None;
    }
    Some(lens(
        doc.span(command_name(command), encoding),
        "Explain target".to_owned(),
        "wefti.explain",
        object([
            ("sourceUri", Value::string(uri)),
            ("target", Value::string(target.name.as_str())),
        ]),
    ))
}

pub(crate) struct PackageLenses<'a> {
    host: &'a dyn Host,
    calls: BTreeMap<u64, Vec<&'a PackageExplainSummary>>,
}

impl<'a> PackageLenses<'a> {
    pub(crate) fn new(
        host: &'a dyn Host,
        path: &Path,
        doc: &Document,
        trace: &'a PackageTraceSummary,
    ) -> Self {
        let file = file_identity(host, path);
        let mut lines = BTreeMap::new();
        for command in doc
            .commands
            .iter()
            .filter(|cmd| cmd.lower == b"find_package")
        {
            lines
                .entry(u64::from(command.line))
                .and_modify(|entry| *entry = None)
                .or_insert_with(|| (!doc.is_unfinished(command)).then_some(command));
        }
        let mut calls: BTreeMap<u64, Vec<_>> = BTreeMap::new();
        for call in &trace.calls {
            let Some(site) = &call.call_site else {
                continue;
            };
            let Some(Some(command)) = lines.get(&site.line) else {
                continue;
            };
            let source = to_native(&site.file);
            if !source.is_absolute() || file_identity(host, &source) != file {
                continue;
            }
            let Some(arg) = command.args.first() else {
                continue;
            };
            if !arg.text.contains(&b'$') && arg.text != call.name {
                continue;
            }
            calls.entry(site.line).or_default().push(call);
        }
        // A dynamic package name can join to a single recorded result at its site.
        calls.retain(|line, calls| {
            let dynamic = lines
                .get(line)
                .and_then(|cmd| *cmd)
                .and_then(|cmd| cmd.args.first())
                .is_some_and(|arg| arg.text.contains(&b'$'));
            (!dynamic || calls.len() == 1) && !(dynamic && trace.omitted_calls > 0)
        });
        for matches in calls.values_mut() {
            matches.sort_by_key(|call| call.ordinal);
        }
        Self { host, calls }
    }

    pub(crate) fn selections(
        &self,
        command: &CommandInvocation,
    ) -> impl Iterator<Item = (&PackageExplainSummary, PathBuf)> + '_ {
        self.calls
            .get(&u64::from(command.line))
            .into_iter()
            .flatten()
            .filter(|call| call.outcome == PackageOutcome::Found)
            .filter_map(|call| {
                let file = to_native(call.selected_file.as_ref()?);
                Some((*call, package_file(self.host, &file)?))
            })
    }

    pub(crate) fn lenses(
        &self,
        doc: &Document,
        uri: &str,
        command: &CommandInvocation,
        encoding: PositionEncoding,
    ) -> impl Iterator<Item = Value> {
        let mut seen = BTreeSet::new();
        self.selections(command).filter_map(move |(call, file)| {
            if !seen.insert((&call.name, &call.version, file.clone())) {
                return None;
            }
            let name = String::from_utf8_lossy(&call.name);
            let path = file.to_string_lossy();
            let title = call
                .version
                .as_ref()
                .filter(|version| !version.is_empty())
                .map_or_else(
                    || format!("{name} · {path}"),
                    |version| format!("{name} {version} · {path}"),
                );
            let title: String = title
                .chars()
                .take(512)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            Some(lens(
                doc.span(command_name(command), encoding),
                title,
                OPEN_PACKAGE,
                object([
                    ("sourceUri", Value::string(uri)),
                    ("line", Value::Int(i64::from(command.line))),
                    ("ordinal", Value::Int(i64::try_from(call.ordinal).ok()?)),
                    ("selectedUri", Value::string(crate::uri::file(&file))),
                ]),
            ))
        })
    }
}

fn lens(span: Value, title: String, command: &str, argument: Value) -> Value {
    object([
        ("range", span),
        (
            "command",
            object([
                ("title", Value::string(title)),
                ("command", Value::string(command)),
                ("arguments", Value::Array(vec![argument])),
            ]),
        ),
    ])
}

pub(crate) enum TargetSelector<'a> {
    Name(&'a str),
    Position(Position),
}

pub(crate) fn explain_request(params: &Value) -> Option<(&str, TargetSelector<'_>)> {
    let uri = get(params, "sourceUri").and_then(string)?;
    let selector = match (get(params, "target"), get(params, "position")) {
        (Some(value), None) => {
            let name = string(value)?;
            if name.is_empty() || name.len() > 4096 || name.chars().any(char::is_control) {
                return None;
            }
            TargetSelector::Name(name)
        }
        (None, Some(value)) => TargetSelector::Position(Position::parse(value)?),
        _ => return None,
    };
    Some((uri, selector))
}

pub(crate) fn explanation(
    receipt: Result<Option<ConfigureExplainSummary>, ExplainError>,
    target: &str,
    evaluated: Option<String>,
) -> Value {
    let mut text = match receipt {
        Ok(Some(receipt)) => receipt.target(target.as_bytes()).render_markdown(),
        Ok(None) => format!(
            "# Target {}\n\nNo saved configure receipt matches this source directory.\n",
            code_span(target)
        ),
        Err(_) => format!(
            "# Target {}\n\nWefti could not read the saved configure receipt.\n",
            code_span(target)
        ),
    };
    if let Some(evaluated) = evaluated {
        text.push_str("\n## Current evaluation\n\n");
        text.push_str(&evaluated);
        text.push('\n');
    }
    const LIMIT: usize = 64 * 1024;
    if text.len() > LIMIT {
        text.truncate(text.floor_char_boundary(LIMIT - 5));
        text.push_str("\n...\n");
    }
    Value::string(text)
}

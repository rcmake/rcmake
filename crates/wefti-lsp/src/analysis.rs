use std::{collections::BTreeMap, ops::Range, sync::Arc};

use wefti_base::Limits;
use wefti_diag::{
    Diagnostic, Location, MessageKind, SourceId,
    source::{SourceKind, SourceMap},
};
use wefti_json::Value;
use wefti_language_tools::{
    Finding, FormatError, FormatLimits, FormatStyle, Severity, format_bytes,
};
use wefti_syntax::{
    ArgKind, CommandInvocation, PartialCommandInvocation, parse_list_file_with_warnings,
    parse_tolerant,
};

use crate::{
    SemanticDiagnostic,
    annotate::{Annotations, Confidence, Edit, Fix, SourceSpan},
    catalog::{self, DEPRECATED, READONLY, Topic},
    expression::{self, Kind as ExpressionKind},
    features::{command_name, payload},
    json::{object, uint},
    lexical,
    position::{Lines, Position, PositionEncoding, range},
    roles::{Arguments, Role, Variable},
};

pub(crate) struct Document {
    pub(crate) text: String,
    pub(crate) version: i64,
    pub(crate) lines: Lines,
    pub(crate) commands: Arc<[CommandInvocation]>,
    pub(crate) unfinished: Vec<usize>,
    warnings: Vec<SemanticDiagnostic>,
    error: Option<wefti_syntax::ParseError>,
    /// The document is a `*.cmake.in` template with `@NAME@` placeholders.
    pub(crate) template: bool,
    /// The document is a JSON presets file. It has no listfile commands or diagnostics.
    pub(crate) presets: bool,
}

impl Document {
    #[cfg(test)]
    pub(crate) fn new(text: String, version: i64) -> Self {
        Self::build(text, version, false)
    }

    /// Analyze a document with the rules that its URI selects.
    ///
    /// A `*.cmake.in` URI uses template rules. A presets file is not a listfile.
    pub(crate) fn for_uri(text: String, version: i64, uri: &str) -> Self {
        if crate::completion::presets::is_presets_uri(uri) {
            return Self {
                lines: Lines::new(&text),
                text,
                version,
                commands: Arc::default(),
                unfinished: Vec::new(),
                warnings: Vec::new(),
                error: None,
                template: false,
                presets: true,
            };
        }
        Self::build(text, version, crate::template::is_template_uri(uri))
    }

    /// Get the text that the parser and linter read. Template placeholders become spaces.
    pub(crate) fn analysis_text(&self) -> std::borrow::Cow<'_, str> {
        if self.template {
            crate::template::mask_placeholders(&self.text)
        } else {
            std::borrow::Cow::Borrowed(&self.text)
        }
    }

    fn build(text: String, version: i64, template: bool) -> Self {
        let lines = Lines::new(&text);
        let mut sources = SourceMap::default();
        let kind = SourceKind::File;
        let Some(source) = sources.add("".into(), kind, Arc::from(b"".as_slice())) else {
            return Self {
                text,
                version,
                lines,
                commands: Arc::default(),
                unfinished: Vec::new(),
                warnings: Vec::new(),
                error: None,
                template,
                presets: false,
            };
        };
        let limits = Limits::default();
        let syntax = crate::position::syntax_text(&text);
        let syntax = if template {
            std::borrow::Cow::Owned(crate::template::mask_placeholders(&syntax).into_owned())
        } else {
            syntax
        };
        let (commands, unfinished, warnings, error) =
            match parse_list_file_with_warnings(syntax.as_bytes(), source, kind, &limits) {
                Ok(file) => (file.commands, Vec::new(), file.warnings, None),
                Err((error, warnings)) => {
                    let recovered = parse_tolerant(source, syntax.as_bytes());
                    if recovered.commands.is_empty() && recovered.partial_commands.is_empty() {
                        let (commands, unfinished) = lexical::recover(&syntax, &lines);
                        (commands.into(), unfinished, warnings, Some(error))
                    } else {
                        let mut commands = recovered.commands;
                        let mut unfinished = Vec::new();
                        for partial in recovered.partial_commands {
                            if partial.parenthesis_span.is_some() {
                                unfinished.push(partial.span.start);
                                commands.push(recover_partial(partial, &lines));
                            }
                        }
                        wefti_base::sort::sort_unstable_by_key_dyn(&mut commands, |command| {
                            command.span.start
                        });
                        (commands.into(), unfinished, recovered.warnings, Some(error))
                    }
                }
            };
        let warnings = warnings
            .into_iter()
            .take(1024)
            .map(|diagnostic| syntax_warning(diagnostic, source, &text, &lines))
            .collect();
        Self {
            text,
            version,
            lines,
            commands,
            unfinished,
            warnings,
            error,
            template,
            presets: false,
        }
    }

    pub(crate) fn diagnostics(
        &self,
        encoding: PositionEncoding,
        include_parse_error: bool,
        semantic: &[SemanticDiagnostic],
        lint_findings: &[Finding],
    ) -> Vec<Value> {
        let mut diagnostics = Vec::new();
        let mut covered: Vec<(Range<usize>, Option<String>, bool)> = Vec::new();
        for warning in self.warnings.iter().chain(semantic).take(1024) {
            let (value, span) = self.render_diagnostic(warning, encoding);
            let policy_code = warning.diagnostic.policy.map(|p| p.to_string());
            let is_error = matches!(
                warning.diagnostic.kind,
                MessageKind::Error
                    | MessageKind::InternalError
                    | MessageKind::AuthorError
                    | MessageKind::DeprecationError
            );
            covered.push((span, policy_code, is_error));
            diagnostics.push(value);
        }
        for finding in lint_findings {
            if diagnostics.len() >= 1024 {
                break;
            }
            let span = self.clamped_span(finding.primary_span.clone());
            if overlaps_equivalent_semantic(finding, &span, &covered) {
                continue;
            }
            diagnostics.push(self.lint_diagnostic(finding, encoding));
        }
        if include_parse_error && let Some(error) = &self.error {
            let span = point_span(&self.text, &self.lines, error.line, error.column);
            diagnostics.push(object([
                ("range", self.span(span, encoding)),
                ("severity", uint(1)),
                ("source", Value::string("wefti")),
                (
                    "message",
                    Value::string(String::from_utf8_lossy(&error.message).into_owned()),
                ),
            ]));
        }
        diagnostics
    }

    /// Render one lint finding as an LSP diagnostic.
    pub(crate) fn lint_diagnostic(&self, finding: &Finding, encoding: PositionEncoding) -> Value {
        let span = self.clamped_span(finding.primary_span.clone());
        let severity = match finding.severity {
            Severity::Error => 1,
            Severity::Warning => 2,
            Severity::Note => 3,
        };
        let message = match &finding.suggestion {
            Some(suggestion) => format!("{} {suggestion}", finding.message),
            None => finding.message.clone(),
        };
        object([
            ("range", self.span(span, encoding)),
            ("severity", uint(severity)),
            ("code", Value::string(finding.rule)),
            ("source", Value::string(finding.source)),
            ("message", Value::string(message)),
        ])
    }

    /// Render hint diagnostics for `if()` bodies that did not run.
    pub(crate) fn inactive_diagnostics(
        &self,
        ranges: &[Range<usize>],
        encoding: PositionEncoding,
    ) -> Vec<Value> {
        ranges
            .iter()
            .take(1024)
            .filter(|range| self.text.get((*range).clone()).is_some())
            .map(|range| {
                object([
                    ("range", self.span(range.clone(), encoding)),
                    ("severity", uint(4)),
                    ("tags", Value::Array(vec![uint(1)])),
                    ("code", Value::string("inactive-branch")),
                    ("source", Value::string("wefti")),
                    (
                        "message",
                        Value::string("This branch does not run in the current configuration."),
                    ),
                ])
            })
            .collect()
    }

    /// Convert lint fixes whose findings overlap the selection into quick fixes.
    ///
    /// A safe fix is the preferred action. Edits use the negotiated position encoding.
    pub(crate) fn lint_quick_fixes(
        &self,
        uri: &str,
        selection: Range<Position>,
        encoding: PositionEncoding,
        versioned_edits: bool,
        findings: &[Finding],
    ) -> Vec<Value> {
        let (Some(start), Some(end)) = (
            self.lines
                .edit_offset(&self.text, selection.start, encoding),
            self.lines.edit_offset(&self.text, selection.end, encoding),
        ) else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        for finding in findings {
            let Some(fix) = &finding.fix else {
                continue;
            };
            let span = self.clamped_span(finding.primary_span.clone());
            if span.end < start || end < span.start {
                continue;
            }
            let Some(edits) = self.text_edits(&fix.edits, encoding) else {
                continue;
            };
            let edit = if versioned_edits {
                object([(
                    "documentChanges",
                    Value::Array(vec![object([
                        (
                            "textDocument",
                            object([
                                ("uri", Value::string(uri)),
                                ("version", Value::Int(self.version)),
                            ]),
                        ),
                        ("edits", edits),
                    ])]),
                )])
            } else {
                object([("changes", object([(uri, edits)]))])
            };
            actions.push(object([
                ("title", Value::string(fix.title.as_str())),
                ("kind", Value::string("quickfix")),
                (
                    "isPreferred",
                    Value::Bool(fix.safety == wefti_language_tools::FixSafety::Safe),
                ),
                (
                    "diagnostics",
                    Value::Array(vec![self.lint_diagnostic(finding, encoding)]),
                ),
                ("edit", edit),
            ]));
            if actions.len() >= 256 {
                break;
            }
        }
        actions
    }

    /// Validate byte edits against this text and convert them to LSP text edits.
    fn text_edits(
        &self,
        edits: &[wefti_language_tools::TextEdit],
        encoding: PositionEncoding,
    ) -> Option<Value> {
        if edits.is_empty() || edits.len() > 1024 {
            return None;
        }
        // The linter reads `@NAME@` placeholders as spaces. An edit that
        // touches a placeholder would change or remove it.
        let placeholders = if self.template {
            crate::template::placeholder_spans(&self.text)
        } else {
            Vec::new()
        };
        let mut previous_end = 0;
        let mut values = Vec::with_capacity(edits.len());
        for (index, edit) in edits.iter().enumerate() {
            let span = edit.range.clone();
            if span.start > span.end
                || (index > 0 && span.start < previous_end)
                || self.text.get(span.clone()).is_none()
                || placeholders.iter().any(|placeholder| {
                    placeholder.start < span.end.max(span.start + 1)
                        && span.start < placeholder.end
                        && (span.start != span.end || placeholder.start < span.start)
                })
            {
                return None;
            }
            previous_end = span.end;
            let replacement = std::str::from_utf8(edit.replacement.as_slice()).ok()?;
            let start = self
                .lines
                .exact_position(&self.text, span.start, encoding)?;
            let end = self.lines.exact_position(&self.text, span.end, encoding)?;
            values.push(object([
                ("range", range(start, end)),
                ("newText", Value::string(replacement)),
            ]));
        }
        Some(Value::Array(values))
    }

    fn clamped_span(&self, span: Range<usize>) -> Range<usize> {
        let start = self
            .text
            .floor_char_boundary(span.start.min(self.text.len()));
        let end = self
            .text
            .ceil_char_boundary(span.end.min(self.text.len()))
            .max(start);
        start..end
    }

    fn render_diagnostic(
        &self,
        item: &SemanticDiagnostic,
        encoding: PositionEncoding,
    ) -> (Value, Range<usize>) {
        let diagnostic = &item.diagnostic;
        let span = item
            .annotations
            .labels
            .iter()
            .filter(|label| label.span.source == item.source)
            .filter_map(|label| {
                self.checked_span(label.span)
                    .map(|span| (label.primary, span))
            })
            .max_by_key(|(primary, _)| *primary)
            .map_or_else(
                || point_span(&self.text, &self.lines, diagnostic_line(diagnostic), 1),
                |(_, span)| span,
            );
        let severity = match diagnostic.kind {
            MessageKind::Error
            | MessageKind::InternalError
            | MessageKind::AuthorError
            | MessageKind::DeprecationError => 1,
            _ => 2,
        };
        let mut fields = vec![
            ("range", self.span(span.clone(), encoding)),
            ("severity", uint(severity)),
            ("source", Value::string("wefti")),
            (
                "message",
                Value::string(String::from_utf8_lossy(&diagnostic.body).into_owned()),
            ),
        ];
        if let Some(policy) = diagnostic.policy {
            fields.push(("code", Value::string(policy.to_string())));
            let href = format!("{}/policy/{policy}.html", catalog::DOCS);
            fields.push(("codeDescription", object([("href", Value::string(href))])));
        }
        (object(fields), span)
    }

    fn checked_span(&self, span: SourceSpan) -> Option<Range<usize>> {
        let range = span.start as usize..span.end as usize;
        self.text.get(range.clone())?;
        Some(range)
    }

    pub(crate) fn quick_fixes<'docs>(
        &self,
        uri: &str,
        selection: Range<Position>,
        encoding: PositionEncoding,
        versioned_edits: bool,
        semantic: &[SemanticDiagnostic],
        open: impl Fn(&str, i64) -> Option<&'docs Document>,
    ) -> Vec<Value> {
        let Some(start) = self
            .lines
            .edit_offset(&self.text, selection.start, encoding)
        else {
            return Vec::new();
        };
        let Some(end) = self.lines.edit_offset(&self.text, selection.end, encoding) else {
            return Vec::new();
        };
        let mut actions = Vec::new();
        for item in self.warnings.iter().chain(semantic).take(1024) {
            if item.annotations.fixes.is_empty() {
                continue;
            }
            let (diagnostic, span) = self.render_diagnostic(item, encoding);
            if span.end < start || end < span.start {
                continue;
            }
            for fix in &item.annotations.fixes {
                if let Some(edit) = self.fix_edit(fix, item, uri, encoding, versioned_edits, &open)
                {
                    actions.push(object([
                        (
                            "title",
                            Value::string(String::from_utf8_lossy(&fix.message).into_owned()),
                        ),
                        ("kind", Value::string("quickfix")),
                        (
                            "isPreferred",
                            Value::Bool(fix.confidence == Confidence::MachineApplicable),
                        ),
                        ("diagnostics", Value::Array(vec![diagnostic.clone()])),
                        ("edit", edit),
                    ]));
                }
                if actions.len() >= 256 {
                    return actions;
                }
            }
        }
        actions
    }

    fn fix_edit<'docs>(
        &self,
        fix: &Fix,
        item: &SemanticDiagnostic,
        uri: &str,
        encoding: PositionEncoding,
        versioned_edits: bool,
        open: &impl Fn(&str, i64) -> Option<&'docs Document>,
    ) -> Option<Value> {
        if fix.edits.is_empty() || fix.edits.len() > 1024 {
            return None;
        }
        let mut by_uri = BTreeMap::new();
        for edit in &fix.edits {
            let (uri, doc) = if edit.span.source == item.source {
                (uri, self)
            } else {
                let source = item
                    .related_sources
                    .iter()
                    .find(|source| source.source == edit.span.source)?;
                (source.uri.as_str(), open(&source.uri, source.version)?)
            };
            let (span, text) = edit.validate(&doc.text)?;
            for offset in [span.start, span.end] {
                let position = doc.lines.position(&doc.text, offset, encoding);
                if doc.lines.edit_offset(&doc.text, position, encoding) != Some(offset) {
                    return None;
                }
            }
            by_uri
                .entry(uri)
                .or_insert_with(|| (doc, Vec::new()))
                .1
                .push((span, text));
        }
        let mut changes = Vec::new();
        for (uri, (doc, mut edits)) in by_uri {
            wefti_base::sort::sort_unstable_by_key_dyn(&mut edits, |(span, _)| span.start);
            let mut prev: Option<Range<usize>> = None;
            let mut values = Vec::new();
            for (span, text) in edits {
                if prev
                    .as_ref()
                    .is_some_and(|prev| span.start < prev.end || span.start == prev.start)
                {
                    return None;
                }
                values.push(object([
                    ("range", doc.span(span.clone(), encoding)),
                    ("newText", Value::string(text)),
                ]));
                prev = Some(span);
            }
            changes.push((uri, doc.version, Value::Array(values)));
        }
        if versioned_edits {
            let documents = changes
                .into_iter()
                .map(|(uri, version, edits)| {
                    object([
                        (
                            "textDocument",
                            object([
                                ("uri", Value::string(uri)),
                                ("version", Value::Int(version)),
                            ]),
                        ),
                        ("edits", edits),
                    ])
                })
                .collect();
            Some(object([("documentChanges", Value::Array(documents))]))
        } else {
            Some(object([(
                "changes",
                object(changes.into_iter().map(|(uri, _, edits)| (uri, edits))),
            )]))
        }
    }

    pub(crate) fn span(&self, span: Range<usize>, encoding: PositionEncoding) -> Value {
        self.lines.range(&self.text, span, encoding)
    }

    pub(crate) fn command_at(&self, offset: usize) -> Option<&CommandInvocation> {
        let index = self
            .commands
            .partition_point(|command| command.span.start <= offset)
            .checked_sub(1)?;
        self.commands.get(index).filter(|command| {
            command.span.contains(&offset)
                || (offset == command.span.end && self.is_unfinished(command))
        })
    }

    pub(crate) fn is_unfinished(&self, command: &CommandInvocation) -> bool {
        self.unfinished.binary_search(&command.span.start).is_ok()
    }

    pub(crate) fn comments(&self) -> Vec<Range<usize>> {
        let mut found = Vec::new();
        let mut cursor = 0;
        for arg in self.commands.iter().flat_map(|command| &command.args) {
            collect_comments(&self.text, cursor..arg.span.start, &mut found);
            cursor = arg.span.end;
        }
        collect_comments(&self.text, cursor..self.text.len(), &mut found);
        found
    }

    pub(crate) fn formatting(
        &self,
        encoding: PositionEncoding,
        style: &FormatStyle,
    ) -> Option<Value> {
        // A formatter cannot keep `@NAME@` template placeholders intact.
        if self.template {
            return Some(Value::Array(Vec::new()));
        }
        // Parse actual raw buffer bytes (`SourceKind::File`) for strict format equivalence.
        let limits = FormatLimits {
            max_output_bytes: crate::rpc::MAX_MESSAGE_BYTES,
            ..FormatLimits::default()
        };
        let result = match format_bytes(self.text.as_bytes(), style, &limits) {
            Ok(result) => result,
            Err(FormatError::Parse(_) | FormatError::VerificationFailed(_)) => {
                return Some(Value::Array(Vec::new()));
            }
            Err(FormatError::BudgetExceeded(_)) => return None,
        };
        let mut edits = Vec::with_capacity(result.edits.len());
        let mut response_bytes = 1024usize;
        for edit in &result.edits {
            let Some(start) = self
                .lines
                .exact_position(&self.text, edit.range.start, encoding)
            else {
                return Some(Value::Array(Vec::new()));
            };
            let Some(end) = self
                .lines
                .exact_position(&self.text, edit.range.end, encoding)
            else {
                return Some(Value::Array(Vec::new()));
            };
            let Ok(new_text) = std::str::from_utf8(edit.replacement.as_slice()) else {
                return Some(Value::Array(Vec::new()));
            };
            let escaped_len: usize = new_text
                .bytes()
                .map(|b| {
                    if matches!(b, b'\t' | b'\r' | b'\n' | b'"' | b'\\') {
                        2
                    } else {
                        1
                    }
                })
                .sum();
            response_bytes = response_bytes
                .saturating_add(128)
                .saturating_add(escaped_len);
            if response_bytes > crate::rpc::MAX_MESSAGE_BYTES {
                return None;
            }
            edits.push(object([
                ("range", range(start, end)),
                ("newText", Value::string(new_text)),
            ]));
        }
        Some(Value::Array(edits))
    }
}

fn recover_partial(partial: PartialCommandInvocation, lines: &Lines) -> CommandInvocation {
    CommandInvocation {
        name: partial.name,
        lower: partial.lower,
        line: partial.line,
        close_line: u32::try_from(lines.line_at(partial.span.end) + 1).unwrap_or(u32::MAX),
        span: partial.span,
        args: partial.args,
    }
}

fn diagnostic_line(diagnostic: &Diagnostic) -> u32 {
    match &diagnostic.location {
        Location::FileLine { line, .. } => *line,
        Location::Backtrace(trace) => trace.top().map_or(0, |frame| frame.line),
        Location::None => 0,
    }
}

fn point_span(text: &str, lines: &Lines, line: u32, column: u32) -> Range<usize> {
    let line = line.saturating_sub(1) as usize;
    let raw = lines.text(text, line).unwrap_or_default();
    let bom = usize::from(line == 0 && raw.starts_with('\u{feff}')) * 3;
    let offset = raw.floor_char_boundary(
        (column.saturating_sub(1) as usize)
            .saturating_add(bom)
            .min(raw.len()),
    );
    let width = raw
        .get(offset..)
        .and_then(|tail| tail.chars().next())
        .map_or(0, char::len_utf8);
    let start = lines.start(line).unwrap_or(text.len()) + offset;
    start..start + width
}

fn syntax_warning(
    diagnostic: Diagnostic,
    source: SourceId,
    text: &str,
    lines: &Lines,
) -> SemanticDiagnostic {
    let mut annotations = Annotations::default();
    if let Ok(message) = std::str::from_utf8(&diagnostic.body)
        && let Some(column) = message
            .strip_prefix("Syntax Warning in cmake code at column ")
            .and_then(|message| {
                message.strip_suffix("\nArgument not separated from preceding token by whitespace.")
            })
            .and_then(|column| column.parse().ok())
    {
        let range = point_span(text, lines, diagnostic_line(&diagnostic), column);
        if let (Ok(start), Ok(end)) = (u32::try_from(range.start), u32::try_from(range.end))
            && start < end
        {
            annotations =
                Annotations::primary(SourceSpan { source, start, end }, "").with_fix(Fix {
                    message: "Insert a space between arguments.".into(),
                    edits: vec![Edit {
                        span: SourceSpan {
                            source,
                            start,
                            end: start,
                        },
                        replacement: " ".into(),
                    }],
                    confidence: Confidence::MachineApplicable,
                });
        }
    }
    SemanticDiagnostic::new(diagnostic, source, annotations)
}

fn overlaps_equivalent_semantic(
    finding: &Finding,
    span: &Range<usize>,
    covered: &[(Range<usize>, Option<String>, bool)],
) -> bool {
    for (sem_span, policy_code, is_error) in covered {
        let overlaps = sem_span.start <= span.end && span.start <= sem_span.end;
        if !overlaps {
            continue;
        }
        if finding.rule == "old-policy"
            && let Some(code) = policy_code
            && finding.message.contains(code.as_str())
        {
            return true;
        }
        if finding.rule == "obsolete-command" && *is_error {
            return true;
        }
    }
    false
}

fn collect_comments(text: &str, span: Range<usize>, output: &mut Vec<Range<usize>>) {
    let Some(chunk) = text.as_bytes().get(span.clone()) else {
        return;
    };
    let mut cursor = 0;
    while let Some(tail) = chunk.get(cursor..) {
        match tail {
            [] => break,
            [b'\\', _, ..] => cursor += 2,
            [b'"', ..] => cursor = lexical::quoted_end(chunk, cursor).0,
            [b'#', ..] => {
                let end = lexical::comment_end(chunk, cursor);
                output.push(span.start + cursor..span.start + end);
                cursor = end;
            }
            [b'[', ..] => {
                cursor = lexical::bracket(chunk, cursor).map_or(cursor + 1, |(end, _)| end);
            }
            _ => cursor += 1,
        }
    }
}

pub(crate) const TOKEN_TYPES: [&str; 7] = [
    "function", "keyword", "variable", "string", "comment", "class", "operator",
];
pub(crate) const TOKEN_MODIFIERS: [&str; 4] =
    ["defaultLibrary", "deprecated", "readonly", "inactive"];
/// Modifier bit for a token inside an `if()` branch that did not run.
const INACTIVE: usize = 1 << 3;
const DEFAULT_LIBRARY: usize = 1;
const COMMAND: usize = 0;
const KEYWORD: usize = 1;
const VARIABLE: usize = 2;
const STRING: usize = 3;
const COMMENT: usize = 4;
const TARGET: usize = 5;
const GENERATOR: usize = 6;

fn variable_modifiers(name: &str, namespace: Variable) -> usize {
    if namespace == Variable::Environment {
        return 0;
    }
    Topic::Variable
        .lookup(name)
        .map_or(0, |entry| entry.4 & (DEPRECATED | READONLY))
}

pub(crate) fn semantic_tokens(
    doc: &Document,
    encoding: PositionEncoding,
    inactive: &[Range<usize>],
) -> Value {
    let mut comments = doc.comments().into_iter().peekable();
    let mut tokens = Tokens {
        doc,
        encoding,
        data: Vec::new(),
        last: Position::default(),
        last_offset: 0,
        last_end: 0,
        inactive,
    };
    for command in doc.commands.iter() {
        let name = command_name(command);
        tokens.comments_before(&mut comments, name.start);
        let modifiers = std::str::from_utf8(&command.lower)
            .ok()
            .and_then(|name| Topic::Command.lookup(name))
            .map_or(0, |entry| DEFAULT_LIBRARY | (entry.4 & DEPRECATED));
        tokens.push_modified(name, COMMAND, modifiers);
        let arguments = Arguments::new(command);
        for (index, arg) in command.args.iter().enumerate() {
            tokens.comments_before(&mut comments, arg.span.start);
            if arg.kind == ArgKind::Bracket {
                tokens.push(arg.span.clone(), STRING);
                continue;
            }
            let Some(payload) = payload(doc, arg) else {
                continue;
            };
            let Some(text) = doc.text.get(payload.clone()) else {
                continue;
            };
            let style = if arguments.keyword(index, arg).is_some() {
                Some(KEYWORD)
            } else {
                match arguments.role(index) {
                    Role::Variable(_) => Some(VARIABLE),
                    Role::CommandDeclaration => Some(COMMAND),
                    Role::Target | Role::TargetDeclaration if expression::target_name(text) => {
                        Some(TARGET)
                    }
                    _ => None,
                }
            };
            let modifiers = match arguments.role(index) {
                Role::Variable(namespace) if style == Some(VARIABLE) => {
                    variable_modifiers(text, namespace)
                }
                _ => 0,
            };
            let background = (arg.kind == ArgKind::Quoted).then_some(STRING);
            let styled_payload = style.is_some() && background.is_some();
            if styled_payload {
                tokens.push(arg.span.start..payload.start, STRING);
            }
            let body = if styled_payload {
                payload.clone()
            } else {
                arg.span.clone()
            };
            let mut start = body.start;
            for expr in expression::expressions(text) {
                let span = payload.start + expr.span.start..payload.start + expr.span.end;
                if let Some(style) = style.or(background) {
                    tokens.push_modified(start..span.start, style, modifiers);
                }
                start = span.end;
                tokens.push_modified(
                    span,
                    match expr.kind {
                        ExpressionKind::Reference(_) => VARIABLE,
                        ExpressionKind::Generator => GENERATOR,
                        ExpressionKind::Target => TARGET,
                    },
                    match expr.kind {
                        ExpressionKind::Reference(namespace) => text
                            .get(expr.name)
                            .map_or(0, |name| variable_modifiers(name, namespace)),
                        _ => 0,
                    },
                );
            }
            if let Some(style) = style.or(background) {
                tokens.push_modified(start..body.end, style, modifiers);
            }
            if styled_payload {
                tokens.push(payload.end..arg.span.end, STRING);
            }
        }
    }
    tokens.comments_before(&mut comments, usize::MAX);
    object([("data", Value::Array(tokens.data))])
}

struct Tokens<'a> {
    doc: &'a Document,
    encoding: PositionEncoding,
    data: Vec<Value>,
    last: Position,
    last_offset: usize,
    last_end: usize,
    /// Sorted byte ranges of `if()` bodies that did not run.
    inactive: &'a [Range<usize>],
}

impl Tokens<'_> {
    fn comments_before(
        &mut self,
        comments: &mut std::iter::Peekable<impl Iterator<Item = Range<usize>>>,
        offset: usize,
    ) {
        while let Some(comment) = comments.next_if(|comment| comment.start < offset) {
            self.push(comment, COMMENT);
        }
    }

    fn push(&mut self, span: Range<usize>, kind: usize) {
        self.push_modified(span, kind, 0);
    }

    fn push_modified(&mut self, span: Range<usize>, kind: usize, modifiers: usize) {
        let index = self
            .inactive
            .partition_point(|range| range.start <= span.start);
        let modifiers = if index
            .checked_sub(1)
            .and_then(|index| self.inactive.get(index))
            .is_some_and(|range| span.start < range.end)
        {
            modifiers | INACTIVE
        } else {
            modifiers
        };
        let mut cursor = span.start;
        while cursor < span.end && self.data.len() < 500_000 {
            let line = self.doc.lines.line_at(cursor);
            let start = self.doc.lines.start(line).unwrap_or(0);
            let line_end = start
                + self
                    .doc
                    .lines
                    .text(&self.doc.text, line)
                    .map_or(0, str::len);
            let end = span.end.min(line_end);
            if let Some(text) = self
                .doc
                .text
                .get(cursor..end)
                .filter(|text| !text.is_empty())
            {
                let Some(delta_line) = line.checked_sub(self.last.line) else {
                    return;
                };
                if cursor < self.last_end {
                    return;
                }
                let (prior_offset, prior_character) = if delta_line == 0 {
                    (self.last_offset, self.last.character)
                } else {
                    (start, 0)
                };
                let character = self
                    .doc
                    .text
                    .get(prior_offset..cursor)
                    .map_or(prior_character, |prefix| {
                        prior_character + self.encoding.width(prefix)
                    });
                let delta_character = if delta_line == 0 {
                    character.saturating_sub(self.last.character)
                } else {
                    character
                };
                self.data.extend(
                    [
                        delta_line,
                        delta_character,
                        self.encoding.width(text),
                        kind,
                        modifiers,
                    ]
                    .map(uint),
                );
                self.last = Position { line, character };
                self.last_offset = cursor;
                self.last_end = end;
            }
            let Some(next) = self.doc.lines.start(line + 1) else {
                break;
            };
            cursor = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::json::{array, get};
    use crate::position::range;

    use super::*;

    #[test]
    fn partial_edit_keeps_warning_and_its_quick_fix() -> Result<(), &'static str> {
        let doc = Document::new("x(\"é\"y)\nmessage(".into(), 2);
        let encoding = PositionEncoding::Utf16;
        let immediate = doc.diagnostics(encoding, false, &[], &[]);
        assert_eq!(immediate.len(), 1);
        assert_eq!(doc.diagnostics(encoding, true, &[], &[]).len(), 2);
        let start = Position {
            line: 0,
            character: 5,
        };
        let uri = "file:///work/CMakeLists.txt";
        let actions = doc.quick_fixes(uri, start..start, encoding, true, &[], |_, _| None);
        let [action] = actions.as_slice() else {
            return Err("Expected one quick fix.");
        };
        assert_eq!(get(action, "isPreferred"), Some(&Value::Bool(true)));
        let edits = get(action, "edit")
            .and_then(|edit| get(edit, "documentChanges"))
            .and_then(array)
            .and_then(|documents| documents.first())
            .and_then(|document| get(document, "edits"))
            .and_then(array)
            .ok_or("Expected versioned document edits.")?;
        assert_eq!(
            edits,
            &[object([
                ("range", range(start, start)),
                ("newText", Value::string(" ")),
            ])]
        );
        Ok(())
    }

    #[test]
    fn template_quick_fixes_do_not_touch_placeholders() {
        let text = "@PACKAGE_INIT@\nset(X 1)\n";
        let doc = Document::for_uri(text.into(), 1, "file:///work/FooConfig.cmake.in");
        let edit = |range: Range<usize>| {
            doc.text_edits(
                &[wefti_language_tools::TextEdit {
                    range,
                    replacement: "".into(),
                }],
                PositionEncoding::Utf16,
            )
        };
        assert!(edit(0..3).is_none());
        assert!(edit(5..5).is_none());
        assert!(edit(13..15).is_none());
        assert!(edit(0..0).is_some());
        assert!(edit(14..15).is_some());
        let plain = Document::for_uri(text.into(), 1, "file:///work/CMakeLists.txt");
        assert!(
            plain
                .text_edits(
                    &[wefti_language_tools::TextEdit {
                        range: 0..3,
                        replacement: "".into(),
                    }],
                    PositionEncoding::Utf16,
                )
                .is_some()
        );
    }
}

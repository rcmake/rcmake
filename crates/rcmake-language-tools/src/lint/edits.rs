//! Lossless token-level edit builders for lint auto-fixes.
//!
//! Every builder works on the strict [`ConcreteListFile`] of the primary file. A builder
//! returns `None` when it cannot prove that its edits keep all comments and stay valid
//! CMake syntax. The fix engine in [`super::fix`] verifies the result again after it
//! applies the edits.

#![forbid(unsafe_code)]

use core::ops::Range;

use rcmake_base::BString;
use rcmake_syntax::concrete::{ConcreteCommand, ConcreteListFile, Token, TokenKind};
use rcmake_syntax::{ArgKind, CommandInvocation};

use super::{FixSafety, LintFix};
use crate::fmt::TextEdit;

/// One command of the primary file with its lossless token association.
#[derive(Clone, Copy)]
pub(crate) struct CommandView<'a> {
    tokens: &'a [Token],
    concrete: &'a ConcreteCommand,
    cmd: &'a CommandInvocation,
}

impl<'a> CommandView<'a> {
    /// Return the view of command `cmd_idx`, or `None` if the token association is inconsistent.
    pub(crate) fn new(file: &'a ConcreteListFile, cmd_idx: usize) -> Option<Self> {
        let concrete = file
            .commands
            .get(cmd_idx)
            .filter(|c| c.command_index == cmd_idx)?;
        let cmd = file.list_file.commands.get(cmd_idx)?;
        if concrete.args.len() != cmd.args.len() {
            return None;
        }
        Some(Self {
            tokens: &file.tokens,
            concrete,
            cmd,
        })
    }

    fn token(&self, index: usize) -> Option<&'a Token> {
        self.tokens.get(index)
    }

    /// Token index of argument `arg_index`.
    fn arg_token(&self, arg_index: usize) -> Option<usize> {
        let assoc = self
            .concrete
            .args
            .get(arg_index)
            .filter(|a| a.arg_index == arg_index)?;
        Some(assoc.token_index)
    }

    /// Byte span of the command name token.
    fn name_span(&self) -> Option<Range<usize>> {
        self.token(self.concrete.name_token).map(|t| t.span.clone())
    }

    /// Return `true` if a line or bracket comment occurs in token range `start..end`.
    fn has_comment(&self, start: usize, end: usize) -> bool {
        self.tokens
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .any(|t| matches!(t.kind, TokenKind::LineComment | TokenKind::BracketComment))
    }

    /// Return `true` if the command contains a comment between its parentheses.
    fn has_inner_comment(&self) -> bool {
        self.has_comment(
            self.concrete.open_paren_token,
            self.concrete.close_paren_token,
        )
    }
}

fn edit(range: Range<usize>, replacement: &[u8]) -> TextEdit {
    TextEdit {
        range,
        replacement: BString::from(replacement),
    }
}

fn fix(title: String, safety: FixSafety, edits: Vec<TextEdit>) -> LintFix {
    LintFix {
        title,
        safety,
        edits,
    }
}

/// Byte range that removes token `index` and one adjacent whitespace separator.
///
/// The range removes the whole physical line when the token is alone on its line. Otherwise
/// it removes the preceding horizontal space, or the following one if no preceding space exists.
fn removal_range(tokens: &[Token], index: usize) -> Option<Range<usize>> {
    let tok = tokens.get(index)?;
    let prev = index.checked_sub(1).and_then(|i| tokens.get(i));
    let next = tokens.get(index + 1);

    // Find the first non-space token before and after this token.
    let mut before = index;
    while let Some(i) = before.checked_sub(1) {
        match tokens.get(i).map(|t| t.kind) {
            Some(TokenKind::Space) => before = i,
            _ => break,
        }
    }
    let mut after = index + 1;
    while tokens
        .get(after)
        .is_some_and(|t| t.kind == TokenKind::Space)
    {
        after += 1;
    }
    let line_start_ok = before
        .checked_sub(1)
        .and_then(|i| tokens.get(i))
        .is_some_and(|t| t.kind == TokenKind::Newline);
    if line_start_ok
        && let Some(newline) = tokens.get(after).filter(|t| t.kind == TokenKind::Newline)
        && let Some(first) = tokens.get(before)
    {
        return Some(first.span.start..newline.span.end);
    }

    if let Some(p) = prev.filter(|t| t.kind == TokenKind::Space) {
        return Some(p.span.start..tok.span.end);
    }
    if let Some(n) = next.filter(|t| t.kind == TokenKind::Space) {
        return Some(tok.span.start..n.span.end);
    }
    Some(tok.span.clone())
}

/// Safe fix for `legacy-block-end-args`: remove everything between the parentheses.
///
/// Returns `None` if a comment occurs inside the parentheses, because the fix must not delete it.
pub(crate) fn strip_block_end_args(view: CommandView<'_>) -> Option<LintFix> {
    if view.cmd.args.is_empty() || view.has_inner_comment() {
        return None;
    }
    let open = view.token(view.concrete.open_paren_token)?;
    let close = view.token(view.concrete.close_paren_token)?;
    if open.span.end > close.span.start {
        return None;
    }
    let name = String::from_utf8_lossy(view.cmd.name.as_slice());
    Some(fix(
        format!("Remove the arguments of {name}()"),
        FixSafety::Safe,
        vec![edit(open.span.end..close.span.start, b"")],
    ))
}

/// Edits for `deprecated-link-scope`: replace every `LINK_PUBLIC` / `LINK_PRIVATE` keyword of
/// the command. One fix covers all keywords because CMake rejects a call that mixes them.
///
/// Returns `None` if the command also contains `LINK_INTERFACE_LIBRARIES` or a quoted/bracket
/// `LINK_PUBLIC`/`LINK_PRIVATE`, because a partial rewrite would mix legacy and modern
/// keywords in one call (a fatal CMake configure error).
pub(crate) fn replace_link_scopes(view: CommandView<'_>, safety: FixSafety) -> Option<LintFix> {
    let mut edits = Vec::new();
    for (i, arg) in view.cmd.args.iter().enumerate().skip(1) {
        if arg.text.as_slice() == b"LINK_INTERFACE_LIBRARIES" {
            return None;
        }
        let is_legacy = matches!(arg.text.as_slice(), b"LINK_PUBLIC" | b"LINK_PRIVATE");
        if is_legacy && arg.kind != ArgKind::Unquoted {
            return None;
        }
        if arg.kind != ArgKind::Unquoted {
            continue;
        }
        let replacement: &[u8] = match arg.text.as_slice() {
            b"LINK_PUBLIC" => b"PUBLIC",
            b"LINK_PRIVATE" => b"PRIVATE",
            _ => continue,
        };
        let tok = view.token(view.arg_token(i)?)?;
        edits.push(edit(tok.span.clone(), replacement));
    }
    if edits.is_empty() {
        return None;
    }
    Some(fix(
        "Replace LINK_PUBLIC/LINK_PRIVATE with PUBLIC/PRIVATE".into(),
        safety,
        edits,
    ))
}

/// Remove argument `arg_index` with one adjacent whitespace separator.
pub(crate) fn remove_arg(
    view: CommandView<'_>,
    arg_index: usize,
    title: String,
    safety: FixSafety,
) -> Option<LintFix> {
    // The range covers only spaces, the token, and at most one newline, so no comment is lost.
    let range = removal_range(view.tokens, view.arg_token(arg_index)?)?;
    Some(fix(title, safety, vec![edit(range, b"")]))
}

/// Replace the whole token of argument `arg_index` with `replacement`.
pub(crate) fn replace_arg(
    view: CommandView<'_>,
    arg_index: usize,
    replacement: &[u8],
    title: String,
    safety: FixSafety,
) -> Option<LintFix> {
    let tok = view.token(view.arg_token(arg_index)?)?;
    Some(fix(
        title,
        safety,
        vec![edit(tok.span.clone(), replacement)],
    ))
}

/// Insert `text` immediately before argument `arg_index`, prepending a space when needed so
/// adjacent tokens such as `SRCS"*.cpp"` cannot be glued into one identifier.
pub(crate) fn insert_before_arg(
    view: CommandView<'_>,
    arg_index: usize,
    text: &[u8],
    title: String,
) -> Option<LintFix> {
    let tok_idx = view.arg_token(arg_index)?;
    let tok = view.token(tok_idx)?;
    let needs_leading_space = tok_idx
        .checked_sub(1)
        .and_then(|prev| view.token(prev))
        .is_some_and(|prev| {
            !matches!(
                prev.kind,
                TokenKind::Space
                    | TokenKind::Newline
                    | TokenKind::LeftParen
                    | TokenKind::BracketComment
            )
        });
    let inserted = if needs_leading_space {
        let mut buf = Vec::with_capacity(1 + text.len());
        buf.push(b' ');
        buf.extend_from_slice(text);
        buf
    } else {
        text.to_vec()
    };
    Some(fix(
        title,
        FixSafety::Safe,
        vec![edit(tok.span.start..tok.span.start, &inserted)],
    ))
}

/// Safe fix for `glob-without-configure-depends`: insert `CONFIGURE_DEPENDS ` before the
/// first glob expression, after the output variable and leading options.
pub(crate) fn glob_configure_depends(view: CommandView<'_>) -> Option<LintFix> {
    let args = &view.cmd.args;
    if args
        .get(2..)
        .unwrap_or_default()
        .iter()
        .any(|a| a.text.as_slice() == b"CONFIGURE_DEPENDS")
    {
        return None;
    }
    let is_recurse = args.first()?.text.as_slice() == b"GLOB_RECURSE";
    let mut i = 2usize;
    while let Some(arg) = args.get(i) {
        match arg.text.as_slice() {
            b"LIST_DIRECTORIES" | b"RELATIVE" => i += 2,
            b"FOLLOW_SYMLINKS" if is_recurse => i += 1,
            _ => break,
        }
    }
    args.get(i)?;
    insert_before_arg(
        view,
        i,
        b"CONFIGURE_DEPENDS ",
        "Add CONFIGURE_DEPENDS".into(),
    )
}

/// Safe fix for `fragile-if-expansion`: wrap the unquoted operand at `span` in double quotes.
///
/// Returns `None` unless the raw operand bytes contain no `"`, `\`, or `;`, so the quoted
/// text expands to exactly the same characters.
pub(crate) fn quote_operand(src: &[u8], span: Range<usize>) -> Option<LintFix> {
    let raw = src.get(span.clone())?;
    if raw.is_empty() || raw.iter().any(|b| matches!(b, b'"' | b'\\' | b';')) {
        return None;
    }
    let mut quoted = Vec::with_capacity(raw.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(raw);
    quoted.push(b'"');
    Some(fix(
        "Quote the operand".into(),
        FixSafety::Safe,
        vec![edit(span, &quoted)],
    ))
}

/// Unsafe replacement fix for obsolete commands whose modern equivalents have subtle behavioral
/// differences (relative path base, trailing newline, or empty/semicolon list handling).
///
/// - `make_directory(<dir>)` becomes `file(MAKE_DIRECTORY <dir>)`.
/// - `remove(<var> <value>...)` becomes `list(REMOVE_ITEM <var> <value>...)`.
/// - `write_file(<file> <msg>... [APPEND])` becomes `file(WRITE|APPEND <file> <msg>...)`.
pub(crate) fn obsolete_command_replacement(view: CommandView<'_>) -> Option<LintFix> {
    let args = &view.cmd.args;
    let name_span = view.name_span()?;
    if view.has_inner_comment() {
        return None;
    }
    let (new_name, keyword, title): (&[u8], &[u8], &str) = match view.cmd.lower.as_slice() {
        b"make_directory" if args.len() == 1 => (
            b"file",
            b"MAKE_DIRECTORY ",
            "Replace make_directory() with file(MAKE_DIRECTORY)",
        ),
        b"remove" if args.len() >= 2 => (
            b"list",
            b"REMOVE_ITEM ",
            "Replace remove() with list(REMOVE_ITEM)",
        ),
        b"write_file" if args.len() >= 2 => {
            return write_file_replacement(view, name_span);
        }
        _ => return None,
    };
    let first = view.token(view.arg_token(0)?)?;
    Some(fix(
        title.into(),
        FixSafety::Unsafe,
        vec![
            edit(name_span, new_name),
            edit(first.span.start..first.span.start, keyword),
        ],
    ))
}

fn write_file_replacement(view: CommandView<'_>, name_span: Range<usize>) -> Option<LintFix> {
    let args = &view.cmd.args;
    // write_file() treats any message argument equal to APPEND as the mode keyword, after
    // variable expansion. Only fix when that is statically decidable.
    let messages = args.get(1..).unwrap_or_default();
    if messages.iter().any(|a| a.text.as_slice().contains(&b'$')) {
        return None;
    }
    let append_positions: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, a)| a.text.as_slice() == b"APPEND")
        .map(|(i, _)| i + 1)
        .collect();
    let first = view.token(view.arg_token(0)?)?;
    let mut edits = vec![edit(name_span, b"file")];
    match append_positions.as_slice() {
        [] => {
            edits.push(edit(first.span.start..first.span.start, b"WRITE "));
            Some(fix(
                "Replace write_file() with file(WRITE)".into(),
                FixSafety::Unsafe,
                edits,
            ))
        }
        [pos]
            if *pos + 1 == args.len()
                && args.get(*pos).is_some_and(|a| a.kind == ArgKind::Unquoted) =>
        {
            edits.push(edit(first.span.start..first.span.start, b"APPEND "));
            let removal = remove_arg(view, *pos, String::new(), FixSafety::Unsafe)?;
            edits.extend(removal.edits);
            Some(fix(
                "Replace write_file(... APPEND) with file(APPEND)".into(),
                FixSafety::Unsafe,
                edits,
            ))
        }
        _ => None,
    }
}

/// Safe fix for `redundant-policy-pin`: remove the whole command line.
///
/// Returns `None` unless the command is alone on its physical lines, contains no comment,
/// and no `# rcmake-lint:` directive is waiting to attach to it.
pub(crate) fn remove_command_line(
    view: CommandView<'_>,
    src: &[u8],
    prev_close_token: Option<usize>,
) -> Option<LintFix> {
    if view.has_inner_comment() {
        return None;
    }
    let tokens = view.tokens;
    let name_idx = view.concrete.name_token;
    let close_idx = view.concrete.close_paren_token;

    // Leading part of the line: only spaces back to a newline, a BOM, or the file start.
    let mut start_idx = name_idx;
    while let Some(i) = start_idx.checked_sub(1) {
        match tokens.get(i).map(|t| t.kind) {
            Some(TokenKind::Space) => start_idx = i,
            Some(TokenKind::Newline | TokenKind::Bom) | None => break,
            Some(_) => return None,
        }
    }
    // Trailing part of the line: only spaces up to a newline or the file end.
    let mut end_idx = close_idx + 1;
    while tokens
        .get(end_idx)
        .is_some_and(|t| t.kind == TokenKind::Space)
    {
        end_idx += 1;
    }
    let end = match tokens.get(end_idx) {
        Some(t) if t.kind == TokenKind::Newline => t.span.end,
        Some(_) => return None,
        None => src.len(),
    };
    let start = tokens.get(start_idx)?.span.start;

    // A pending standalone directive attaches to the next command. Removing this command
    // would move that directive to a different command.
    let scan_from = prev_close_token.map_or(0, |i| i + 1);
    let pending_directive = tokens
        .get(scan_from..name_idx)
        .unwrap_or_default()
        .iter()
        .any(|t| t.kind == TokenKind::LineComment && contains(t.slice(src), b"rcmake-lint:"));
    if pending_directive {
        return None;
    }
    let text = String::from_utf8_lossy(src.get(view.cmd.span.clone()).unwrap_or_default());
    Some(fix(
        format!("Remove {text}"),
        FixSafety::Safe,
        vec![edit(start..end, b"")],
    ))
}

/// Return the token index of the closing parenthesis of command `cmd_idx - 1`, if any.
pub(crate) fn previous_close_token(file: &ConcreteListFile, cmd_idx: usize) -> Option<usize> {
    let prev = cmd_idx.checked_sub(1)?;
    file.commands.get(prev).map(|c| c.close_paren_token)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Unsafe fix that replaces the `${NAME}` variable name at `ref_span` with `replacement`.
pub(crate) fn replace_variable_name(
    src: &[u8],
    ref_span: Range<usize>,
    name: &[u8],
    replacement: &[u8],
) -> Option<LintFix> {
    let raw = src.get(ref_span.clone())?;
    let inner = raw.strip_prefix(b"${")?.strip_suffix(b"}")?;
    if inner != name
        || replacement.is_empty()
        || !replacement
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b'.' | b'+' | b'-'))
    {
        return None;
    }
    let start = ref_span.start + 2;
    let end = start + inner.len();
    Some(fix(
        format!(
            "Replace '{}' with '{}'",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(replacement)
        ),
        FixSafety::Unsafe,
        vec![edit(start..end, replacement)],
    ))
}

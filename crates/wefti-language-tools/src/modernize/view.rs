use core::ops::Range;

use wefti_base::BString;
use wefti_syntax::concrete::{ConcreteCommand, ConcreteListFile, Token, TokenKind};
use wefti_syntax::{ArgKind, Argument, CommandInvocation};

use crate::fmt::TextEdit;

#[derive(Clone, Copy)]
pub(super) struct View<'a> {
    pub(super) source: &'a [u8],
    pub(super) file: &'a ConcreteListFile,
    pub(super) concrete: &'a ConcreteCommand,
    pub(super) command: &'a CommandInvocation,
}

impl<'a> View<'a> {
    pub(super) fn new(source: &'a [u8], file: &'a ConcreteListFile, index: usize) -> Option<Self> {
        let command = file.list_file.commands.get(index)?;
        let concrete = file.commands.get(index)?;
        let tokens = file.tokens.get(concrete.token_range.clone())?;
        if file
            .attached_warnings
            .binary_search_by_key(&index, |warning| warning.command_index)
            .is_ok()
            || tokens
                .iter()
                .filter(|token| token.kind == TokenKind::LeftParen)
                .count()
                != 1
        {
            return None;
        }
        Some(Self {
            source,
            file,
            concrete,
            command,
        })
    }

    pub(super) fn args(self) -> &'a [Argument] {
        &self.command.args
    }

    pub(super) fn token(self, index: usize) -> Option<&'a Token> {
        self.file.tokens.get(index)
    }

    pub(super) fn name(self) -> Option<Range<usize>> {
        Some(self.token(self.concrete.name_token)?.span.clone())
    }

    pub(super) fn open(self) -> Option<Range<usize>> {
        Some(self.token(self.concrete.open_paren_token)?.span.clone())
    }

    pub(super) fn raw(self, arg: &Argument) -> Option<&'a [u8]> {
        self.source.get(arg.span.clone())
    }

    pub(super) fn content(self, arg: &Argument) -> Option<(usize, &'a [u8])> {
        let raw = self.raw(arg)?;
        match arg.kind {
            ArgKind::Unquoted => Some((arg.span.start, raw)),
            ArgKind::Quoted => Some((
                arg.span.start + 1,
                raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?,
            )),
            ArgKind::Bracket => {
                let rest = raw.strip_prefix(b"[")?;
                let delimiter = rest.iter().position(|&byte| byte == b'[')? + 2;
                let body = raw.get(delimiter..raw.len().checked_sub(delimiter)?)?;
                let text = body
                    .strip_prefix(b"\r\n")
                    .or_else(|| body.strip_prefix(b"\n"))
                    .unwrap_or(body);
                Some((arg.span.start + delimiter + body.len() - text.len(), text))
            }
        }
    }

    pub(super) fn before(self, arg: &Argument, bytes: &[u8]) -> Option<TextEdit> {
        let offset = arg.span.start;
        let index = self
            .concrete
            .args
            .binary_search_by_key(&offset, |arg| arg.span.start)
            .ok()?;
        let token = self.concrete.args.get(index)?.token_index;
        let previous = self.token(token.checked_sub(1)?)?;
        let mut replacement = Vec::new();
        if !previous.kind.is_whitespace()
            && !matches!(
                previous.kind,
                TokenKind::LeftParen | TokenKind::BracketComment
            )
        {
            replacement.push(b' ');
        }
        replacement.extend_from_slice(bytes);
        Some(edit(offset..offset, replacement))
    }

    pub(super) fn remove_arg(self, arg: &Argument) -> TextEdit {
        let start = self
            .source
            .get(..arg.span.start)
            .map_or(arg.span.start, |prefix| {
                prefix.len()
                    - prefix
                        .iter()
                        .rev()
                        .take_while(|&&byte| matches!(byte, b' ' | b'\t'))
                        .count()
            });
        edit(start..arg.span.end, b"")
    }

    /// Copy only the whitespace and comments of a command that is being removed.
    pub(super) fn command_trivia(self) -> Option<Vec<u8>> {
        let tokens = self.file.tokens.get(self.concrete.token_range.clone())?;
        if !tokens.iter().any(|token| token.kind.is_comment()) {
            return Some(Vec::new());
        }
        Some(
            tokens
                .iter()
                .filter(|token| token.kind.is_whitespace() || token.kind.is_comment())
                .flat_map(|token| token.slice(self.source).iter().copied())
                .collect(),
        )
    }

    pub(super) fn line_separator(self, offset: usize) -> Vec<u8> {
        let ending = self.source.get(offset..).and_then(|rest| {
            let index = rest.iter().position(|&byte| byte == b'\n')?;
            Some(rest.get(..index)?.ends_with(b"\r"))
        });
        let crlf = ending.unwrap_or_else(|| {
            self.source
                .get(..offset)
                .and_then(|prefix| {
                    prefix
                        .iter()
                        .rposition(|&byte| byte == b'\n')
                        .and_then(|end| prefix.get(..end))
                })
                .is_some_and(|prefix| prefix.ends_with(b"\r"))
        });
        let mut separator = if crlf {
            b"\r\n".to_vec()
        } else {
            b"\n".to_vec()
        };
        if let Some(prefix) = self.source.get(..self.command.span.start) {
            let line = prefix
                .rsplit(|&byte| byte == b'\n')
                .next()
                .unwrap_or(prefix);
            let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            if line.iter().all(|byte| matches!(byte, b' ' | b'\t')) {
                separator.extend_from_slice(line);
            }
        }
        separator
    }

    /// Find an insertion point after any comment on the command's closing line.
    pub(super) fn after_line(self) -> usize {
        let Some(tail) = self.file.tokens.get(self.concrete.token_range.end..) else {
            return self.command.span.end;
        };
        tail.iter()
            .take_while(|token| {
                matches!(
                    token.kind,
                    TokenKind::Space | TokenKind::LineComment | TokenKind::BracketComment
                )
            })
            .filter(|token| token.kind.is_comment())
            .last()
            .map_or(self.command.span.end, |token| token.span.end)
    }
}

pub(super) fn edit(range: Range<usize>, replacement: impl Into<BString>) -> TextEdit {
    TextEdit {
        range,
        replacement: replacement.into(),
    }
}

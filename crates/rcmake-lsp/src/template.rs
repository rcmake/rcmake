//! Support for `configure_file()` templates such as `FooConfig.cmake.in`.
//!
//! A template can contain `@NAME@` placeholders where CMake syntax expects a
//! command, for example `@PACKAGE_INIT@` from `CMakePackageConfigHelpers`.
//! The parser rejects such a line. Before the server parses a template, it
//! replaces each placeholder at command position with spaces of the same byte
//! length. All byte offsets, lines, and columns stay the same.

use std::borrow::Cow;
use std::ops::Range;

use crate::{lexical, uri};

/// Return whether a document URI names a `*.cmake.in` template (ASCII case-insensitive).
pub(crate) fn is_template_uri(uri: &str) -> bool {
    let name = uri::path(uri).map_or_else(
        || uri.rsplit('/').next().unwrap_or(uri).to_owned(),
        |path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        },
    );
    name.len() > ".cmake.in".len()
        && name
            .get(name.len() - ".cmake.in".len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(".cmake.in"))
}

/// Replace each `@NAME@` placeholder at command position with spaces.
///
/// A placeholder inside command arguments is valid CMake syntax and stays.
/// Comments, quoted arguments, and bracket arguments also stay.
pub(crate) fn mask_placeholders(text: &str) -> Cow<'_, str> {
    let masks = placeholder_spans(text);
    if masks.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut masked = String::with_capacity(text.len());
    let mut start = 0;
    for span in masks {
        masked.push_str(text.get(start..span.start).unwrap_or_default());
        masked.extend(std::iter::repeat_n(' ', span.len()));
        start = span.end;
    }
    masked.push_str(text.get(start..).unwrap_or_default());
    Cow::Owned(masked)
}

/// Get the byte spans of the `@NAME@` placeholders that [mask_placeholders] replaces.
pub(crate) fn placeholder_spans(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut masks = Vec::new();
    let mut depth = 0usize;
    let mut cursor = 0;
    while let Some(&byte) = bytes.get(cursor) {
        match byte {
            b'#' => cursor = lexical::comment_end(bytes, cursor).max(cursor + 1),
            b'"' if depth > 0 => cursor = lexical::quoted_end(bytes, cursor).0,
            // A bracket argument starts only where a new argument starts.
            // In `a[[b`, the `[[` is part of the unquoted argument.
            b'[' if depth > 0
                && cursor
                    .checked_sub(1)
                    .and_then(|previous| bytes.get(previous))
                    .is_some_and(|previous| {
                        matches!(previous, b'(' | b' ' | b'\t' | b'\r' | b'\n')
                    }) =>
            {
                cursor = lexical::bracket(bytes, cursor).map_or(cursor + 1, |(end, _)| end);
            }
            b'\\' if depth > 0 => cursor += 2,
            b'(' => {
                depth += 1;
                cursor += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                cursor += 1;
            }
            b'@' if depth == 0 => {
                let name = bytes
                    .get(cursor + 1..)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
                    .count();
                let close = cursor + 1 + name;
                if name > 0 && bytes.get(close) == Some(&b'@') {
                    masks.push(cursor..close + 1);
                    cursor = close + 1;
                } else {
                    cursor += 1;
                }
            }
            _ => cursor += 1,
        }
    }
    masks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_templates_case_insensitively() {
        assert!(is_template_uri("file:///work/FooConfig.cmake.in"));
        assert!(is_template_uri("file:///work/FooConfig.CMAKE.IN"));
        assert!(!is_template_uri("file:///work/CMakeLists.txt"));
        assert!(!is_template_uri("file:///work/foo.cmake"));
        assert!(!is_template_uri("file:///work/.cmake.in"));
    }

    #[test]
    fn masks_only_placeholders_at_command_position() {
        let text = "@PACKAGE_INIT@\nset(X \"@VAR@\" @OTHER@) # @C@\n  @MORE@ include(x)\n@ not@\n";
        let masked = mask_placeholders(text);
        assert_eq!(masked.len(), text.len());
        assert_eq!(
            masked,
            "              \nset(X \"@VAR@\" @OTHER@) # @C@\n         include(x)\n@ not@\n"
        );
    }

    #[test]
    fn a_bracket_inside_an_unquoted_argument_does_not_hide_the_rest() {
        let text = "set(X a[[b)\n@PACKAGE_INIT@\nset(Y [[c]])\n@MORE@\n";
        assert_eq!(
            mask_placeholders(text),
            "set(X a[[b)\n              \nset(Y [[c]])\n      \n"
        );
    }

    #[test]
    fn keeps_text_without_placeholders_borrowed() {
        assert!(matches!(
            mask_placeholders("project(Demo)\n"),
            Cow::Borrowed(_)
        ));
    }
}

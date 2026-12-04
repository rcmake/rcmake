// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::{NinjaError, invalid};

pub(crate) const MAX_FILE: u64 = 32 * 1024 * 1024;
const MAX_LINE: usize = 1024 * 1024;

pub(crate) struct Line {
    pub(crate) number: usize,
    pub(crate) indented: bool,
    pub(crate) text: String,
}

pub(crate) fn lines(input: &str) -> impl Iterator<Item = Result<Line, NinjaError>> + '_ {
    let mut physical = input.split_inclusive('\n').enumerate();
    std::iter::from_fn(move || {
        loop {
            let (index, first) = physical.next()?;
            let indented = first.starts_with(' ');
            let mut current = first;
            let mut text = String::new();
            loop {
                if !current.ends_with('\n') {
                    return Some(Err(invalid(format!(
                        "Unexpected end of file on line {}",
                        index + 1
                    ))));
                }
                let body = current.strip_suffix('\n').unwrap_or(current);
                let body = body.strip_suffix('\r').unwrap_or(body);
                let body = body.trim_start_matches(' ');
                if text.len() + body.len() > MAX_LINE {
                    return Some(Err(invalid(format!(
                        "Line {} exceeds the size limit",
                        index + 1
                    ))));
                }
                if text.is_empty() && body.starts_with('#') {
                    break;
                }
                let dollars = body.bytes().rev().take_while(|&c| c == b'$').count();
                if current.ends_with('\n') && dollars % 2 == 1 {
                    text.push_str(body.strip_suffix('$').unwrap_or(body));
                    let Some((_, next)) = physical.next() else {
                        return Some(Err(invalid("Incomplete line continuation")));
                    };
                    current = next;
                } else {
                    text.push_str(body);
                    break;
                }
            }
            if !text.trim_matches(' ').is_empty() {
                return Some(Ok(Line {
                    number: index + 1,
                    indented,
                    text,
                }));
            }
        }
    })
}

pub(crate) fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Word<'a> {
    Text(&'a str),
    Colon,
    Pipe,
    OrderOnly,
    Validation,
}

pub(crate) fn words(text: &str) -> Result<Vec<Word<'_>>, NinjaError> {
    let mut rest = text;
    let mut result = Vec::new();
    while !rest.is_empty() {
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            break;
        }
        let (token, width) = if rest.starts_with("||") {
            (Word::OrderOnly, 2)
        } else if rest.starts_with("|@") {
            (Word::Validation, 2)
        } else if rest.starts_with('|') {
            (Word::Pipe, 1)
        } else if rest.starts_with(':') {
            (Word::Colon, 1)
        } else {
            let mut chars = rest.char_indices();
            let mut end = rest.len();
            while let Some((offset, character)) = chars.next() {
                match character {
                    '$' => {
                        chars.next();
                    }
                    ' ' | ':' | '|' => {
                        end = offset;
                        break;
                    }
                    _ => {}
                }
            }
            (
                Word::Text(
                    rest.get(..end)
                        .ok_or_else(|| invalid("Invalid path token"))?,
                ),
                end,
            )
        };
        result.push(token);
        rest = rest
            .get(width..)
            .ok_or_else(|| invalid("Invalid token boundary"))?;
    }
    Ok(result)
}

pub(crate) fn assignment(text: &str) -> Result<(&str, &str), NinjaError> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| invalid("Expected a binding"))?;
    let key = key.trim_end_matches(' ');
    if key.is_empty() || !key.bytes().all(|byte| name_byte(byte) || byte == b'.') {
        return Err(invalid(format!("Invalid binding name '{key}'")));
    }
    Ok((key, value.trim_start_matches(' ')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_and_escaped_delimiters() -> Result<(), NinjaError> {
        let lines = lines("# comment\nbuild a$:b: rule foo$\r\n  $ bar | baz |@ valid\n")
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(lines.len(), 1);
        assert_eq!(
            words(&lines[0].text)?,
            [
                Word::Text("build"),
                Word::Text("a$:b"),
                Word::Colon,
                Word::Text("rule"),
                Word::Text("foo$ bar"),
                Word::Pipe,
                Word::Text("baz"),
                Word::Validation,
                Word::Text("valid")
            ]
        );
        Ok(())
    }
}

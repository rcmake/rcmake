// SPDX-License-Identifier: MIT OR Apache-2.0

//! NMake inline files in Windows build rules.
//!
//! The NMake Makefiles generator sets `CMAKE_START_TEMP_FILE` to `@<<` and a
//! line feed, and `CMAKE_END_TEMP_FILE` to a line feed and `<<`. `nmake` writes
//! the lines between the two markers to a temporary file and puts the file
//! path in place of the block, so `cl @<<` runs as `cl @file`. `cmd.exe` has no
//! such syntax, so the executor writes the files itself.
//!
//! As in `nmake`, a file name can follow the opening `<<` without a space, and
//! the closing `<<` can have a `KEEP` or `NOKEEP` keyword in any case. `KEEP`
//! keeps the file after the command. `NOKEEP` and no keyword remove it.
//!
//! One command line can open more than one inline file, for example
//! `tool @<< @<<`. The blocks then follow in the order of the markers. The
//! text of each block after the first starts on the line after the closing
//! line of the block before it. More command arguments can follow the last
//! marker, for example `tool @<< /quiet`.

use rcmake_base::{BString, shell::windows_argument};

/// One inline file block of a build rule.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Block<'a> {
    /// The lines of the inline file, without the markers.
    pub(super) body: &'a [u8],
    /// The file name after the opening `<<`. Without a name, the executor
    /// selects a unique name.
    pub(super) name: Option<&'a [u8]>,
    /// The closing marker is `<<KEEP`, so the file stays after the command.
    pub(super) keep: bool,
}

/// One part of a build rule.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Piece<'a> {
    /// Rule text that stays in the command line.
    Text(&'a [u8]),
    /// An inline file.
    Body(Block<'a>),
}

/// Split `rule` at its NMake inline file blocks.
///
/// A block starts with `<<` and an optional file name on a line that a line
/// ending follows. Each other `<<` on that line also opens a block, and more
/// command arguments can follow the last marker. The blocks follow in the order of their markers, and each block
/// ends at the next line that starts with `<<`. Text after the closing marker
/// of the last block and its keyword continues the command line. Return
/// `None` when a block is not complete, so that a here document such as
/// `cat <<EOF` stays unchanged.
pub(super) fn pieces(rule: &[u8]) -> Option<Vec<Piece<'_>>> {
    let mut pieces = Vec::new();
    let mut rest = rule;
    while let Some(opening) = open(rest) {
        let mut body = opening.body;
        let mut text_start = 0;
        let mut markers = opening.markers.iter().peekable();
        while let Some(marker) = markers.next() {
            let (content, keep, after) = close(body)?;
            pieces.push(Piece::Text(
                rest.get(text_start..marker.start).unwrap_or_default(),
            ));
            pieces.push(Piece::Body(Block {
                body: content,
                name: marker.name,
                keep,
            }));
            text_start = marker.end;
            body = after;
            if markers.peek().is_some() {
                // The closing line of a block that is not the last one has
                // only the marker and its keyword.
                body = line_break(blanks(body))?;
            }
        }
        // The command text between the markers is in the opening line, and
        // the text after the last closing marker continues the command line.
        if !opening.tail.is_empty() {
            pieces.push(Piece::Text(opening.tail));
        }
        rest = body;
    }
    if pieces.is_empty() {
        return None;
    }
    pieces.push(Piece::Text(rest));
    Some(pieces)
}

/// One `<<` marker on an opening line.
struct Marker<'a> {
    /// The offset of `<<`.
    start: usize,
    /// The offset after the file name.
    end: usize,
    /// The file name after `<<`.
    name: Option<&'a [u8]>,
}

/// The opening line of one or more inline files.
struct Opening<'a> {
    /// The markers of the line, in order.
    markers: Vec<Marker<'a>>,
    /// The command arguments after the last marker, without trailing blanks.
    tail: &'a [u8],
    /// The text after the line ending of the last marker.
    body: &'a [u8],
}

/// Read the marker at `start`, which is the offset of a `<<` in `text`.
fn marker(text: &[u8], start: usize) -> Marker<'_> {
    let after = text.get(start + 2..).unwrap_or_default();
    let length = after
        .iter()
        .position(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'<'))
        .unwrap_or(after.len());
    let name = after.get(..length).unwrap_or_default();
    Marker {
        start,
        end: start + 2 + length,
        name: (!name.is_empty()).then_some(name),
    }
}

/// Remove spaces and tabs from the start of `text`.
fn blanks(text: &[u8]) -> &[u8] {
    let blank = text
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(text.len());
    text.get(blank..).unwrap_or_default()
}

/// Remove a line ending from the start of `text`. Return `None` when `text`
/// does not start with a line ending.
fn line_break(text: &[u8]) -> Option<&[u8]> {
    text.strip_prefix(b"\r\n")
        .or_else(|| text.strip_prefix(b"\n"))
}

/// Find the next opening line.
///
/// As in the generator (`inline_blocks_complete`), the first line that has a
/// `<<` and that a line ending follows opens one block for each `<<` on it.
fn open(text: &[u8]) -> Option<Opening<'_>> {
    let mut line_start = 0;
    loop {
        let line_length = text
            .get(line_start..)?
            .iter()
            .position(|&byte| byte == b'\n')?;
        let line_end = line_start + line_length;
        let mut markers = Vec::new();
        let mut scan = line_start;
        while let Some(found) = text
            .get(scan..line_end)
            .and_then(|line| line.windows(2).position(|pair| pair == b"<<"))
        {
            let found = marker(text, scan + found);
            scan = found.end;
            markers.push(found);
        }
        if let Some(last) = markers.last() {
            let tail = text.get(last.end..line_end).unwrap_or_default();
            let tail = tail.strip_suffix(b"\r").unwrap_or(tail);
            let blank = tail
                .iter()
                .rposition(|byte| !matches!(byte, b' ' | b'\t'))
                .map_or(0, |last| last + 1);
            return Some(Opening {
                markers,
                tail: tail.get(..blank).unwrap_or_default(),
                body: text.get(line_end + 1..).unwrap_or_default(),
            });
        }
        line_start = line_end + 1;
    }
}

/// Find the closing marker. Return the inline file lines, whether the marker
/// has the `KEEP` keyword, and the text after the marker and its keyword.
fn close(body: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    let (content, after) = if let Some(after) = body.strip_prefix(b"<<") {
        (b"".as_slice(), after)
    } else {
        let end = body.windows(3).position(|window| window == b"\n<<")?;
        let content = body.get(..end).unwrap_or_default();
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        (content, body.get(end + 3..).unwrap_or_default())
    };
    let (keep, after) = keyword(after);
    Some((content, keep, after))
}

/// Remove a `KEEP` or `NOKEEP` keyword in any case from the start of `text`.
/// Return `true` for `KEEP` and the text after the keyword.
fn keyword(text: &[u8]) -> (bool, &[u8]) {
    for (word, keep) in [(b"NOKEEP".as_slice(), false), (b"KEEP", true)] {
        let Some(head) = text.get(..word.len()) else {
            continue;
        };
        let rest = text.get(word.len()..).unwrap_or_default();
        let boundary = rest
            .first()
            .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_');
        if head.eq_ignore_ascii_case(word) && boundary {
            return (keep, rest);
        }
    }
    (false, text)
}

/// Write `words` as a Microsoft command line, which is the syntax that `cl`
/// and `link` read from a response file.
pub(super) fn response_file(words: &[BString]) -> Vec<u8> {
    let mut out = Vec::new();
    for word in words {
        if !out.is_empty() {
            out.push(b' ');
        }
        windows_argument(word, &mut out, word.is_empty());
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// Split `text` into words as a POSIX shell does.
///
/// The resolver quotes rule arguments for a POSIX shell, for example
/// `'-DNAME="a b"'`. A response file has no shell, so its words must be
/// split here and quoted again with [`response_file`].
pub(super) fn posix_words(text: &[u8]) -> Vec<BString> {
    let mut words = Vec::new();
    let mut word = Vec::new();
    let mut active = false;
    let mut bytes = text.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' => {
                if active {
                    words.push(std::mem::take(&mut word).into());
                    active = false;
                }
            }
            b'\'' => {
                active = true;
                for quoted in bytes.by_ref() {
                    if quoted == b'\'' {
                        break;
                    }
                    word.push(quoted);
                }
            }
            b'"' => {
                active = true;
                while let Some(quoted) = bytes.next() {
                    match quoted {
                        b'"' => break,
                        b'\\' => match bytes.next() {
                            Some(b'\n') => {}
                            Some(escaped @ (b'$' | b'`' | b'"' | b'\\')) => word.push(escaped),
                            Some(other) => word.extend_from_slice(&[b'\\', other]),
                            None => word.push(b'\\'),
                        },
                        _ => word.push(quoted),
                    }
                }
            }
            b'\\' => match bytes.next() {
                Some(b'\n') => {}
                Some(escaped) => {
                    word.push(escaped);
                    active = true;
                }
                None => {}
            },
            _ => {
                word.push(byte);
                active = true;
            }
        }
    }
    if active {
        words.push(word.into());
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(body: &[u8]) -> Piece<'_> {
        Piece::Body(Block {
            body,
            name: None,
            keep: false,
        })
    }

    #[test]
    fn splits_compile_and_link_blocks() {
        let rule =
            b"cl.exe @<<\n /nologo -c a.c\n<< && link.exe /nologo a.obj @<<\r\n/out:a.exe\r\n<<";
        assert_eq!(
            pieces(rule),
            Some(vec![
                Piece::Text(b"cl.exe @"),
                body(b" /nologo -c a.c"),
                Piece::Text(b" && link.exe /nologo a.obj @"),
                body(b"/out:a.exe"),
                Piece::Text(b""),
            ])
        );
    }

    #[test]
    fn keeps_rules_without_a_complete_block() {
        assert_eq!(pieces(b"cl.exe -c a.c"), None);
        assert_eq!(pieces(b"cat <<EOF > out.txt"), None);
        assert_eq!(pieces(b"cat <<EOF\nline\nEOF"), None);
        assert_eq!(pieces(b"cl.exe @<<\n/nologo -c a.c"), None);
    }

    #[test]
    fn accepts_arguments_after_the_last_marker() {
        assert_eq!(
            pieces(b"cl.exe @<< /nologo \r\n-c a.c\r\n<< && echo done"),
            Some(vec![
                Piece::Text(b"cl.exe @"),
                body(b"-c a.c"),
                Piece::Text(b" /nologo"),
                Piece::Text(b" && echo done"),
            ])
        );
        assert_eq!(
            pieces(b"tool @<<a.rsp @<< /quiet\n/a\n<<\n/b\n<<"),
            Some(vec![
                Piece::Text(b"tool @"),
                Piece::Body(Block {
                    body: b"/a",
                    name: Some(b"a.rsp"),
                    keep: false,
                }),
                Piece::Text(b" @"),
                body(b"/b"),
                Piece::Text(b" /quiet"),
                Piece::Text(b""),
            ])
        );
    }

    #[test]
    fn keeps_an_empty_block_and_multiline_bodies() {
        assert_eq!(
            pieces(b"tool @<<\n<<"),
            Some(vec![Piece::Text(b"tool @"), body(b""), Piece::Text(b"")])
        );
        assert_eq!(
            pieces(b"tool @<<\n/a\n/b\n<<"),
            Some(vec![
                Piece::Text(b"tool @"),
                body(b"/a\n/b"),
                Piece::Text(b"")
            ])
        );
    }

    #[test]
    fn accepts_blanks_after_the_opening_marker() {
        assert_eq!(
            pieces(b"cl.exe @<< \t \r\n/nologo\r\n<<"),
            Some(vec![
                Piece::Text(b"cl.exe @"),
                body(b"/nologo"),
                Piece::Text(b"")
            ])
        );
    }

    #[test]
    fn reads_the_file_name_and_the_keep_keywords() {
        assert_eq!(
            pieces(b"link @<<flags.rsp  \n/out:a.exe\n<<keep && echo @<<\n/x\n<<NoKeep done"),
            Some(vec![
                Piece::Text(b"link @"),
                Piece::Body(Block {
                    body: b"/out:a.exe",
                    name: Some(b"flags.rsp"),
                    keep: true,
                }),
                Piece::Text(b" && echo @"),
                body(b"/x"),
                Piece::Text(b" done"),
            ])
        );
        // A longer word is text after a plain marker, not a keyword.
        assert_eq!(
            pieces(b"tool @<<\n/a\n<<KEEPER"),
            Some(vec![
                Piece::Text(b"tool @"),
                body(b"/a"),
                Piece::Text(b"KEEPER")
            ])
        );
        assert_eq!(
            pieces(b"tool @<<\n<<KEEP"),
            Some(vec![
                Piece::Text(b"tool @"),
                Piece::Body(Block {
                    body: b"",
                    name: None,
                    keep: true,
                }),
                Piece::Text(b"")
            ])
        );
    }

    #[test]
    fn gives_each_marker_of_one_line_its_block_in_order() {
        assert_eq!(
            pieces(b"tool @<< @<<\n/a\n<<\n/b\n<<KEEP done"),
            Some(vec![
                Piece::Text(b"tool @"),
                body(b"/a"),
                Piece::Text(b" @"),
                Piece::Body(Block {
                    body: b"/b",
                    name: None,
                    keep: true,
                }),
                Piece::Text(b" done"),
            ])
        );
        assert_eq!(
            pieces(
                b"link @<<one.rsp /x @<<two.rsp \r\nA\r\n<<KEEP \r\nB\r\n<< && echo @<<\n/c\n<<"
            ),
            Some(vec![
                Piece::Text(b"link @"),
                Piece::Body(Block {
                    body: b"A",
                    name: Some(b"one.rsp"),
                    keep: true,
                }),
                Piece::Text(b" /x @"),
                Piece::Body(Block {
                    body: b"B",
                    name: Some(b"two.rsp"),
                    keep: false,
                }),
                Piece::Text(b" && echo @"),
                body(b"/c"),
                Piece::Text(b""),
            ])
        );
        // Each marker needs its block, and a closing line that is not the
        // last one has no command text.
        assert_eq!(pieces(b"tool @<< @<<\n/a\n<<"), None);
        assert_eq!(pieces(b"tool @<< @<<\n/a\n<< more\n/b\n<<"), None);
    }

    #[test]
    fn requotes_posix_words_for_a_response_file() {
        let body = concat!(
            r#" /nologo '-DCMAKE_INTDIR="Debug"' /DWIN32  -IC:/plain "-IC:/Program Files/x" "#,
            "\n",
            r#"'/FoCMakeFiles/a b.dir/x.obj' -DQ=\"v\" "a\$b" '' -c 'C:\src\a.c'"#,
        );
        assert_eq!(
            String::from_utf8_lossy(&response_file(&posix_words(body.as_bytes()))),
            concat!(
                r#"/nologo "-DCMAKE_INTDIR=\"Debug\"" /DWIN32 -IC:/plain "-IC:/Program Files/x" "#,
                r#""/FoCMakeFiles/a b.dir/x.obj" "-DQ=\"v\"" a$b "" -c C:\src\a.c"#,
                "\r\n",
            )
        );
    }
}

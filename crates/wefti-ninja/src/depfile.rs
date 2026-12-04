// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashSet;
use std::path::Path;

use wefti_host::Host;

use crate::graph::{Edge, Manifest, normalize};
use crate::{NinjaError, invalid, read_optional};

const MAX_PATHS: usize = 131_072;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Default)]
struct Rule {
    outputs: Vec<String>,
    inputs: Vec<String>,
}

fn parse(bytes: &[u8]) -> Result<Vec<Rule>, NinjaError> {
    if bytes.len() as u64 > MAX_BYTES || bytes.contains(&0) {
        return Err(invalid("Invalid depfile bytes or size"));
    }
    let mut rules = Vec::new();
    let mut rule = Rule::default();
    let mut word = Vec::new();
    let mut dependencies = false;
    let mut count = 0;
    let mut bytes = bytes.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                let mut count_slashes = 1;
                while bytes.next_if_eq(&b'\\').is_some() {
                    count_slashes += 1;
                }
                match bytes.peek() {
                    Some(b' ') if count_slashes % 2 != 0 => {
                        word.extend(std::iter::repeat_n(b'\\', count_slashes / 2));
                        word.extend(bytes.next());
                    }
                    Some(b'#') => {
                        word.extend(std::iter::repeat_n(b'\\', count_slashes - 1));
                        word.extend(bytes.next());
                    }
                    Some(b':' | b'\t') if count_slashes == 1 => word.extend(bytes.next()),
                    Some(b'\n' | b'\r') => {
                        word.extend(std::iter::repeat_n(b'\\', count_slashes - 1));
                        if bytes.next() == Some(b'\r') && bytes.peek() == Some(&b'\n') {
                            bytes.next();
                        }
                        push_word(&mut word, &mut rule, dependencies, &mut count)?;
                    }
                    _ => word.extend(std::iter::repeat_n(b'\\', count_slashes)),
                }
            }
            b'$' if bytes.peek() == Some(&b'$') => {
                bytes.next();
                word.push(byte);
            }
            b':' if !dependencies
                && !(matches!(word.as_slice(), [drive] if drive.is_ascii_alphabetic())
                    && matches!(bytes.peek(), Some(b'/' | b'\\'))) =>
            {
                push_word(&mut word, &mut rule, dependencies, &mut count)?;
                dependencies = true;
            }
            b'#' | b'\n' | b'\r' => {
                if byte == b'#' {
                    while bytes.next_if(|&byte| byte != b'\n').is_some() {}
                }
                finish_rule(
                    &mut word,
                    &mut rule,
                    &mut dependencies,
                    &mut count,
                    &mut rules,
                )?;
            }
            b' ' | b'\t' => push_word(&mut word, &mut rule, dependencies, &mut count)?,
            _ => word.push(byte),
        }
    }
    finish_rule(
        &mut word,
        &mut rule,
        &mut dependencies,
        &mut count,
        &mut rules,
    )?;
    Ok(rules)
}

fn push_word(
    word: &mut Vec<u8>,
    rule: &mut Rule,
    dependencies: bool,
    count: &mut usize,
) -> Result<(), NinjaError> {
    if word.is_empty() {
        return Ok(());
    }
    *count += 1;
    if *count > MAX_PATHS {
        return Err(invalid("Depfile path count exceeds the limit"));
    }
    let text = String::from_utf8(std::mem::take(word))
        .map_err(|_| invalid("Depfile path is not UTF-8"))?;
    if dependencies {
        rule.inputs.push(text);
    } else {
        rule.outputs.push(text);
    }
    Ok(())
}

fn finish_rule(
    word: &mut Vec<u8>,
    rule: &mut Rule,
    dependencies: &mut bool,
    count: &mut usize,
    rules: &mut Vec<Rule>,
) -> Result<(), NinjaError> {
    push_word(word, rule, *dependencies, count)?;
    if !*dependencies && rule.outputs.is_empty() {
        return Ok(());
    }
    if !*dependencies || rule.outputs.is_empty() {
        return Err(invalid("Expected targets followed by ':' in depfile"));
    }
    rules.push(std::mem::take(rule));
    *dependencies = false;
    Ok(())
}

pub(crate) fn read(
    host: &dyn Host,
    graph: &Manifest,
    edge: Option<&Edge>,
    path: &Path,
) -> Result<Option<Vec<String>>, NinjaError> {
    let Some(bytes) = read_optional(host, path, MAX_BYTES)? else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let expected = edge
        .and_then(|edge| edge.outputs().next())
        .map(|node| graph.path(node));
    let mut seen = HashSet::new();
    let mut matched = false;
    let mut inputs = Vec::new();
    for rule in parse(&bytes).map_err(|error| invalid(format!("{}: {error}", path.display())))? {
        if expected.is_none_or(|output| {
            rule.outputs
                .iter()
                .any(|out| normalize(out, graph.windows) == output)
        }) {
            matched = true;
            for input in rule.inputs {
                let input = normalize(&input, graph.windows);
                if seen.insert(input.clone()) {
                    inputs.push(input);
                }
            }
        }
    }
    if !matched && let Some(output) = expected {
        return Err(invalid(format!(
            "depfile {} does not mention output {output}",
            path.display()
        )));
    }
    Ok(matched.then_some(inputs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_backslashes_in_unc_paths_and_unescaped_words() -> Result<(), NinjaError> {
        let rules = parse(
            br"out: \\server\share\header.h a\\b three\\\ slashes two\\ words hash\\#header",
        )?;
        assert_eq!(
            rules[0].inputs,
            [
                r"\\server\share\header.h",
                r"a\\b",
                r"three\ slashes",
                r"two\\",
                "words",
                r"hash\#header",
            ]
        );
        Ok(())
    }

    #[test]
    fn parses_escapes_continuations_and_multiple_rules() -> Result<(), NinjaError> {
        let rules = parse(b"a.o a.d: src.c an\\ include.h quoted\\#name.h money$$.h \\\r\n more.h # comment\nmore.h:\nb.o: C:\\work\\file.h")?;
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].outputs, ["a.o", "a.d"]);
        assert_eq!(
            rules[0].inputs,
            [
                "src.c",
                "an include.h",
                "quoted#name.h",
                "money$.h",
                "more.h"
            ]
        );
        assert_eq!(rules[2].inputs, ["C:\\work\\file.h"]);
        assert!(parse(b"no colon\n").is_err());
        Ok(())
    }
}

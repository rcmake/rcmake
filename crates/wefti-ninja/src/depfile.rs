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
            b'\\' => match bytes.peek() {
                Some(b'\n' | b'\r') => {
                    if bytes.next() == Some(b'\r') && bytes.peek() == Some(&b'\n') {
                        bytes.next();
                    }
                    push_word(&mut word, &mut rule, dependencies, &mut count)?;
                }
                Some(b' ' | b'\t' | b'#' | b':' | b'\\') => {
                    word.extend(bytes.next());
                }
                _ => word.push(byte),
            },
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
    let expected = edge.map(|edge| {
        edge.outputs()
            .map(|node| graph.path(node))
            .collect::<HashSet<_>>()
    });
    let mut seen = HashSet::new();
    let mut matched = false;
    let mut inputs = Vec::new();
    for rule in parse(&bytes).map_err(|error| invalid(format!("{}: {error}", path.display())))? {
        if expected.as_ref().is_none_or(|paths| {
            rule.outputs
                .iter()
                .any(|out| paths.contains(normalize(out, graph.windows).as_str()))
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
    Ok(matched.then_some(inputs))
}

#[cfg(test)]
mod tests {
    use super::*;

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

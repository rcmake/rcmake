//! Cache-entry name patterns for `-U` in `try_compile(... CMAKE_FLAGS ...)`.
//!
//! Mirrors CMake's `cmsys::Glob::PatternToRegex` matching semantics: `*` and `?`
//! do not match `/`, bracket expressions support sets, ranges, and `!`/`^`
//! negation, a leading `]` or `-` is literal, an unclosed `[` is literal, and an
//! invalid range matches nothing.

/// One element of a compiled cache glob pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    /// Exact byte match.
    Literal(u8),
    /// `?`: any byte except `/`.
    One,
    /// `*`: zero or more bytes, none of them `/`.
    Run,
    /// `[...]`: inclusive byte ranges.
    Class {
        negated: bool,
        ranges: Vec<(u8, u8)>,
    },
}

/// A compiled `-U` cache glob pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CacheGlob {
    /// `None` when a bracket range is invalid (e.g. `[z-a]`), matching nothing.
    tokens: Option<Vec<Token>>,
}

impl CacheGlob {
    /// Compile a cache glob pattern.
    pub(super) fn new(pattern: &[u8]) -> Self {
        let mut tokens = Vec::with_capacity(pattern.len());
        let mut index = 0;
        while let Some(&byte) = pattern.get(index) {
            index += 1;
            match byte {
                b'*' => {
                    if tokens.last() != Some(&Token::Run) {
                        tokens.push(Token::Run);
                    }
                }
                b'?' => tokens.push(Token::One),
                b'[' => match parse_class(pattern, index) {
                    Some((Some(token), next)) => {
                        tokens.push(token);
                        index = next;
                    }
                    Some((None, _)) => return Self { tokens: None },
                    None => tokens.push(Token::Literal(b'[')),
                },
                _ => tokens.push(Token::Literal(byte)),
            }
        }
        Self {
            tokens: Some(tokens),
        }
    }

    /// Return `true` when the pattern matches the entire cache entry name.
    pub(super) fn matches(&self, name: &[u8]) -> bool {
        let Some(tokens) = &self.tokens else {
            return false;
        };
        let mut row = vec![false; tokens.len() + 1];
        if let Some(first) = row.first_mut() {
            *first = true;
        }
        close_runs(tokens, &mut row);
        for &byte in name {
            let mut next = vec![false; tokens.len() + 1];
            for ((token, states), slot) in tokens
                .iter()
                .zip(row.windows(2))
                .zip(next.iter_mut().skip(1))
            {
                let &[before, after] = states else {
                    continue;
                };
                *slot = match token {
                    Token::Run => byte != b'/' && (after || before),
                    _ => before && token_matches(token, byte),
                };
            }
            close_runs(tokens, &mut next);
            if !next.contains(&true) {
                return false;
            }
            row = next;
        }
        row.last().copied().unwrap_or(false)
    }
}

fn close_runs(tokens: &[Token], row: &mut [bool]) {
    for (index, token) in tokens.iter().enumerate() {
        if *token == Token::Run
            && row.get(index) == Some(&true)
            && let Some(after) = row.get_mut(index + 1)
        {
            *after = true;
        }
    }
}

fn token_matches(token: &Token, byte: u8) -> bool {
    match token {
        Token::Literal(literal) => *literal == byte,
        Token::One | Token::Run => byte != b'/',
        Token::Class { negated, ranges } => {
            ranges
                .iter()
                .any(|&(low, high)| (low..=high).contains(&byte))
                != *negated
        }
    }
}

fn parse_class(pattern: &[u8], start: usize) -> Option<(Option<Token>, usize)> {
    let mut end = start;
    if matches!(pattern.get(end), Some(b'!' | b'^')) {
        end += 1;
    }
    if pattern.get(end) == Some(&b']') {
        end += 1;
    }
    while pattern.get(end).is_some_and(|byte| *byte != b']') {
        end += 1;
    }
    if pattern.get(end) != Some(&b']') {
        return None;
    }
    let mut body = pattern.get(start..end)?;
    let negated = match body.split_first() {
        Some((b'!' | b'^', rest)) => {
            body = rest;
            true
        }
        _ => false,
    };
    Some((
        parse_members(body).map(|ranges| Token::Class { negated, ranges }),
        end + 1,
    ))
}

fn parse_members(body: &[u8]) -> Option<Vec<(u8, u8)>> {
    let mut ranges = Vec::new();
    let mut index = 0;
    if let Some(&first @ (b']' | b'-')) = body.first() {
        ranges.push((first, first));
        index = 1;
    }
    while let Some(&byte) = body.get(index) {
        if byte != b'-' {
            ranges.push((byte, byte));
            index += 1;
            continue;
        }
        let Some(&high) = body.get(index + 1) else {
            ranges.push((b'-', b'-'));
            break;
        };
        let low = index
            .checked_sub(1)
            .and_then(|before| body.get(before))
            .copied()
            .unwrap_or(b'-');
        if low > high {
            return None;
        }
        if low < high {
            ranges.push((low + 1, high));
        }
        index += 2;
    }
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use super::CacheGlob;

    fn matches(pattern: &str, name: &str) -> bool {
        CacheGlob::new(pattern.as_bytes()).matches(name.as_bytes())
    }

    #[test]
    fn matches_bracket_classes_and_wildcards() {
        assert!(matches("FOO_[AB]", "FOO_A"));
        assert!(matches("FOO_[AB]", "FOO_B"));
        assert!(!matches("FOO_[AB]", "FOO_C"));
        assert!(matches("V[!0-9]", "Va"));
        assert!(!matches("V[!0-9]", "V3"));
        assert!(matches("V[^0-9]", "Vb"));
        assert!(!matches("V[^0-9]", "V0"));
        assert!(matches("X[]a]", "X]"));
        assert!(matches("X[B", "X[B"));
        assert!(!matches("[z-a]", "z"));
        assert!(!matches("A*", "A/B"));
        assert!(matches("A*C", "AB_C"));
    }
}

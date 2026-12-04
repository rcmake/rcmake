//! Bounded, verified auto-fix engine for `wefti lint --fix`.
//!
//! [`apply_fixes`] runs a fixpoint loop of at most [`MAX_FIX_PASSES`] passes. Each pass lints
//! the current buffer, selects non-overlapping eligible [`LintFix`] edits, applies them, and
//! verifies that the result parses strictly with no new syntax warnings and keeps every
//! comment. If verification fails, the engine returns [`FixError`] and never returns a
//! partially corrupted buffer.

#![forbid(unsafe_code)]

use core::fmt;
use core::ops::Range;
use std::path::Path;
use std::sync::Arc;

use wefti_base::Limits;
use wefti_diag::source::{SourceKind, SourceMap};
use wefti_syntax::concrete::{ConcreteListFile, TokenKind, parse_concrete_with_budget};

use super::{Finding, FixSafety, LintFix, LintLimits, LintResult, WorkspaceReader, lint_concrete};
use crate::config::LintConfig;
use crate::fmt::{TextEdit, apply_edits};

/// Maximum number of lint-and-fix passes in one [`apply_fixes`] call.
pub const MAX_FIX_PASSES: usize = 4;

/// Selects which fixes [`apply_fixes`] applies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixOptions {
    /// Also apply [`FixSafety::Unsafe`] fixes (`--unsafe-fixes`).
    pub include_unsafe: bool,
}

/// Result of [`apply_fixes`] on one listfile.
#[derive(Clone, Debug, Default)]
pub struct FixResult {
    /// Fixed buffer (equal to the input when `changed` is `false`).
    pub output: Vec<u8>,
    /// Total number of applied fixes.
    pub applied: usize,
    /// Number of applied [`FixSafety::Safe`] fixes.
    pub applied_safe: usize,
    /// Number of applied [`FixSafety::Unsafe`] fixes.
    pub applied_unsafe: usize,
    /// Findings that remain in `output` (sorted and deduplicated).
    pub remaining: Vec<Finding>,
    /// `true` if `output` differs from the input.
    pub changed: bool,
    /// `true` if the final lint pass dropped findings at the per-file limit.
    pub findings_truncated: bool,
    /// `true` if static scope tracking degraded during the final lint pass.
    pub scope_truncated: bool,
}

/// Failure of [`apply_fixes`]. The input buffer must then be left unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FixError {
    /// The input does not parse as a strict CMake listfile.
    Parse(wefti_syntax::ParseError),
    /// A fix produced an edit that is out of bounds or splits a UTF-8 character.
    InvalidEdit(String),
    /// The fixed buffer exceeds the size limit.
    Budget(String),
    /// The fixed buffer failed re-parse or comment-preservation verification.
    Verification(String),
}

impl fmt::Display for FixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "{err}"),
            Self::InvalidEdit(msg) => write!(f, "invalid fix edit: {msg}"),
            Self::Budget(msg) => write!(f, "fix budget exceeded: {msg}"),
            Self::Verification(msg) => {
                write!(f, "fix verification failed, file left unchanged: {msg}")
            }
        }
    }
}

impl std::error::Error for FixError {}

/// Lint `src` and apply eligible fixes until none remain or [`MAX_FIX_PASSES`] is reached.
///
/// Applies [`FixSafety::Safe`] fixes, plus [`FixSafety::Unsafe`] fixes when
/// `options.include_unsafe` is set. When it returns `Ok`, `output` parses strictly with no
/// more syntax warnings than `src` and contains every comment of `src` in the same order.
pub fn apply_fixes(
    path: &Path,
    src: &[u8],
    config: &LintConfig,
    limits: &LintLimits,
    reader: &dyn WorkspaceReader,
    workspace_root: Option<&Path>,
    options: FixOptions,
) -> Result<FixResult, FixError> {
    let original = parse(src, limits).map_err(FixError::Parse)?;
    let baseline = Baseline::new(src, &original);

    let mut current = src.to_vec();
    let mut concrete = original;
    let mut result = FixResult::default();

    for pass in 0..=MAX_FIX_PASSES {
        let lint = lint_concrete(
            path,
            &current,
            &concrete,
            config,
            limits,
            reader,
            workspace_root,
        );
        let selected = if pass < MAX_FIX_PASSES {
            select_fixes(&lint.findings, &current, options)?
        } else {
            Vec::new()
        };
        if selected.is_empty() {
            finish(&mut result, lint);
            break;
        }

        let (next, reparsed) = apply_verified(&current, &selected, limits, &baseline)?;
        for fix in &selected {
            match fix.safety {
                FixSafety::Safe => result.applied_safe += 1,
                FixSafety::Unsafe => result.applied_unsafe += 1,
            }
        }
        result.applied += selected.len();
        current = next;
        concrete = reparsed;
    }

    result.changed = current != src;
    result.output = current;
    Ok(result)
}

/// Comments and syntax-warning count of the original input, which every pass must keep.
pub(crate) struct Baseline<'a> {
    comments: Vec<&'a [u8]>,
    warnings: usize,
}

impl<'a> Baseline<'a> {
    pub(crate) fn new(src: &'a [u8], concrete: &ConcreteListFile) -> Self {
        Self {
            comments: comment_bytes(src, concrete),
            warnings: concrete.list_file.warnings.len(),
        }
    }
}

/// Apply the edits of `selected` to `current` and verify the result against `baseline`.
fn apply_verified(
    current: &[u8],
    selected: &[&LintFix],
    limits: &LintLimits,
    baseline: &Baseline<'_>,
) -> Result<(Vec<u8>, ConcreteListFile), FixError> {
    let mut edits: Vec<TextEdit> = selected
        .iter()
        .flat_map(|fix| fix.edits.iter().cloned())
        .collect();
    wefti_base::sort::sort_by_key_dyn(&mut edits, |e| (e.range.start, e.range.end));
    apply_verified_edits(current, &edits, limits, baseline)
}

pub(crate) fn apply_verified_edits(
    current: &[u8],
    edits: &[TextEdit],
    limits: &LintLimits,
    baseline: &Baseline<'_>,
) -> Result<(Vec<u8>, ConcreteListFile), FixError> {
    let next = apply_edits(current, edits, limits.max_input_bytes)
        .map_err(|err| FixError::Budget(err.to_string()))?;

    let reparsed = parse(&next, limits)
        .map_err(|err| FixError::Verification(format!("fixed buffer does not parse: {err}")))?;
    if reparsed.list_file.warnings.len() > baseline.warnings {
        return Err(FixError::Verification(
            "fixed buffer adds new syntax warnings".into(),
        ));
    }
    let comments = comment_bytes(&next, &reparsed);
    if comments != baseline.comments {
        return Err(FixError::Verification(
            "fixed buffer does not keep every comment".into(),
        ));
    }
    Ok((next, reparsed))
}

fn finish(result: &mut FixResult, lint: LintResult) {
    result.remaining = lint.findings;
    result.findings_truncated = lint.findings_truncated;
    result.scope_truncated = lint.scope_truncated;
}

pub(crate) fn parse(
    src: &[u8],
    limits: &LintLimits,
) -> Result<ConcreteListFile, wefti_syntax::ParseError> {
    if src.len() > limits.max_input_bytes {
        return Err(wefti_syntax::ParseError {
            line: 1,
            column: 0,
            command: None,
            message: "Listfile exceeds the lint input size limit.".into(),
        });
    }
    let mut sources = SourceMap::default();
    let source_id = sources
        .add("".into(), SourceKind::File, Arc::from(b"".as_slice()))
        .ok_or_else(|| wefti_syntax::ParseError {
            line: 0,
            column: 0,
            command: None,
            message: "Source map capacity exhausted.".into(),
        })?;
    let parse_limits = Limits {
        max_file_read: limits.max_input_bytes as u64,
        ..Limits::default()
    };
    parse_concrete_with_budget(
        src,
        source_id,
        SourceKind::File,
        &parse_limits,
        limits.max_tokens,
    )
    .map_err(|(err, _)| err)
}

/// Raw bytes of every line and bracket comment, in source order.
fn comment_bytes<'s>(src: &'s [u8], concrete: &ConcreteListFile) -> Vec<&'s [u8]> {
    concrete
        .tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::LineComment | TokenKind::BracketComment))
        .map(|t| t.slice(src))
        .collect()
}

/// Two edit ranges conflict if they intersect or start at the same offset (two insertions
/// at one offset have no defined order).
fn conflicts(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start == b.start || (a.start < b.end && b.start < a.end)
}

fn validate_edits(fix: &LintFix, src: &[u8]) -> Result<(), FixError> {
    let text = core::str::from_utf8(src).ok();
    for edit in &fix.edits {
        let Range { start, end } = edit.range;
        if start > end || end > src.len() {
            return Err(FixError::InvalidEdit(format!(
                "'{}' edit {start}..{end} is outside the {}-byte buffer",
                fix.title,
                src.len()
            )));
        }
        if let Some(text) = text
            && (!text.is_char_boundary(start) || !text.is_char_boundary(end))
        {
            return Err(FixError::InvalidEdit(format!(
                "'{}' edit {start}..{end} splits a UTF-8 character",
                fix.title
            )));
        }
    }
    let mut ranges: Vec<&Range<usize>> = fix.edits.iter().map(|e| &e.range).collect();
    wefti_base::sort::sort_by_key_dyn(&mut ranges, |r| (r.start, r.end));
    if ranges.windows(2).any(|w| match w {
        [a, b] => conflicts(a, b),
        _ => false,
    }) {
        return Err(FixError::InvalidEdit(format!(
            "'{}' contains overlapping edits",
            fix.title
        )));
    }
    Ok(())
}

/// Select eligible fixes in source order, skipping any fix whose edits conflict with an
/// already selected fix in this pass.
fn select_fixes<'f>(
    findings: &'f [Finding],
    src: &[u8],
    options: FixOptions,
) -> Result<Vec<&'f LintFix>, FixError> {
    let mut candidates: Vec<(Range<usize>, &LintFix)> = Vec::new();
    for fix in findings.iter().filter_map(|f| f.fix.as_ref()) {
        if fix.edits.is_empty() || (fix.safety == FixSafety::Unsafe && !options.include_unsafe) {
            continue;
        }
        validate_edits(fix, src)?;
        let start = fix.edits.iter().map(|e| e.range.start).min().unwrap_or(0);
        let end = fix.edits.iter().map(|e| e.range.end).max().unwrap_or(0);
        candidates.push((start..end, fix));
    }
    wefti_base::sort::sort_by_key_dyn(&mut candidates, |(cover, _)| (cover.start, cover.end));

    let mut taken: Vec<Range<usize>> = Vec::new();
    let mut selected = Vec::new();
    for (_, fix) in candidates {
        let clash = fix
            .edits
            .iter()
            .any(|e| taken.iter().any(|t| conflicts(&e.range, t)));
        if clash {
            continue;
        }
        taken.extend(fix.edits.iter().map(|e| e.range.clone()));
        selected.push(fix);
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use wefti_base::BString;

    use super::*;

    fn crafted(edits: &[(Range<usize>, &str)]) -> LintFix {
        LintFix {
            title: "crafted".into(),
            safety: FixSafety::Safe,
            edits: edits
                .iter()
                .map(|(range, text)| TextEdit {
                    range: range.clone(),
                    replacement: BString::from(text.as_bytes()),
                })
                .collect(),
        }
    }

    fn baseline(src: &[u8]) -> Baseline<'_> {
        let concrete = parse(src, &LintLimits::default()).expect("valid input");
        Baseline::new(src, &concrete)
    }

    #[test]
    fn verification_rejects_unparseable_output_lost_comments_and_new_warnings() {
        let src = b"set(A 1) # keep\nset(B 2)\n";
        let base = baseline(src);
        let limits = LintLimits::default();

        let unbalanced = crafted(&[(4..4, "(")]);
        let err = apply_verified(src, &[&unbalanced], &limits, &base).unwrap_err();
        assert!(
            matches!(err, FixError::Verification(ref m) if m.contains("does not parse")),
            "{err}"
        );

        let drop_comment = crafted(&[(9..15, "")]);
        let err = apply_verified(src, &[&drop_comment], &limits, &base).unwrap_err();
        assert!(
            matches!(err, FixError::Verification(ref m) if m.contains("comment")),
            "{err}"
        );

        let changed_comment = crafted(&[(11..15, "gone")]);
        let err = apply_verified(src, &[&changed_comment], &limits, &base).unwrap_err();
        assert!(
            matches!(err, FixError::Verification(ref m) if m.contains("comment")),
            "{err}"
        );

        // Two quoted arguments without separating whitespace are a syntax warning.
        let warning = crafted(&[(6..7, "\"a\"\"b\"")]);
        let err = apply_verified(src, &[&warning], &limits, &base).unwrap_err();
        assert!(
            matches!(err, FixError::Verification(ref m) if m.contains("warnings")),
            "{err}"
        );

        let ok = crafted(&[(6..7, "10")]);
        let (out, _) = apply_verified(src, &[&ok], &limits, &base).expect("valid edit");
        assert_eq!(out, b"set(A 10) # keep\nset(B 2)\n");
    }

    #[test]
    fn selection_validates_bounds_utf8_and_skips_overlapping_fixes() {
        let src = "set(A \u{e9}t\u{e9})\n".as_bytes();
        let finding = |fix: LintFix| Finding {
            rule: "crafted",
            severity: crate::rules_meta::Severity::Note,
            source: "wefti-lint",
            path: "/work/x.cmake".into(),
            primary_span: 0..1,
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            message: String::new(),
            suggestion: None,
            fix: Some(fix),
        };
        let opts = FixOptions::default();

        let oob = [finding(crafted(&[(0..999, "")]))];
        assert!(matches!(
            select_fixes(&oob, src, opts),
            Err(FixError::InvalidEdit(_))
        ));

        // Byte 7 is inside the two-byte UTF-8 sequence of the first character.
        let split = [finding(crafted(&[(7..8, "")]))];
        assert!(matches!(
            select_fixes(&split, src, opts),
            Err(FixError::InvalidEdit(_))
        ));

        let self_overlap = [finding(crafted(&[(0..3, "x"), (2..4, "y")]))];
        assert!(matches!(
            select_fixes(&self_overlap, src, opts),
            Err(FixError::InvalidEdit(_))
        ));

        let overlapping = [
            finding(crafted(&[(0..3, "SET")])),
            finding(crafted(&[(2..5, "x")])),
            finding(crafted(&[(0..0, "#")])),
            finding(crafted(&[(4..5, "B")])),
        ];
        let picked = select_fixes(&overlapping, src, opts).expect("valid edits");
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[0].edits[0].range, 0..0);
        assert_eq!(picked[1].edits[0].range, 2..5);

        let mut unsafe_fix = crafted(&[(0..3, "SET")]);
        unsafe_fix.safety = FixSafety::Unsafe;
        let gated = [finding(unsafe_fix)];
        assert!(select_fixes(&gated, src, opts).expect("valid").is_empty());
        assert_eq!(
            select_fixes(
                &gated,
                src,
                FixOptions {
                    include_unsafe: true
                }
            )
            .expect("valid")
            .len(),
            1
        );
    }
}

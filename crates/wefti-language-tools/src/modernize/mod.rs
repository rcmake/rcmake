//! Plan and verify lossless CMake modernization edits.
//!
//! Verification checks the listfile syntax and comments. A caller can compare separate
//! configure runs to verify the effect of a rewrite on a project.
//! For example, `execute_process()` can capture different bytes than `exec_program()`.

use core::{fmt, ops::Range};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wefti_base::hash::HashAlgo;
use wefti_syntax::concrete::ConcreteListFile;

use crate::fmt::{FormatLimits, TextEdit};
use crate::lint::LintLimits;
use crate::lint::fix::{Baseline, FixError, apply_verified_edits, parse};

mod directory;
mod flags;
mod rules;
mod view;

use directory::Directory;
use view::View;

/// The expected effect of a rule on the configured project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewriteClass {
    /// The configured output is expected to stay the same.
    Equivalent,
    /// The rule can change the configured output.
    BehaviorChange,
}

/// The stable identifier and description of a modernization rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModernizeRuleMeta {
    /// Rule identifier used in [`ModernizeOptions::selected_rules`].
    pub id: &'static str,
    /// The expected effect of the rule.
    pub class: RewriteClass,
    /// Description of the rewrite.
    pub description: &'static str,
}

use RewriteClass::{BehaviorChange, Equivalent};

const EXEC_PROGRAM: ModernizeRuleMeta = rule("exec-program", Equivalent, "Use execute_process().");
const ADD_DEFINITIONS: ModernizeRuleMeta = rule(
    "add-definitions",
    Equivalent,
    "Use add_compile_definitions() for preprocessor definitions.",
);
const GLOB: ModernizeRuleMeta = rule(
    "glob-configure-depends",
    Equivalent,
    "Run configure again when the glob results change.",
);
const INCLUDE_DIRECTORIES: ModernizeRuleMeta = rule(
    "include-directories",
    BehaviorChange,
    "Set include directories on targets in this file.",
);
const LINK_LIBRARIES: ModernizeRuleMeta = rule(
    "link-libraries",
    BehaviorChange,
    "Link libraries to targets in this file.",
);
const TLL: ModernizeRuleMeta = rule("tll-keyword", BehaviorChange, "Use the PRIVATE link scope.");
const CXX_STD: ModernizeRuleMeta = rule(
    "cxx-std-flag",
    BehaviorChange,
    "Set the required C++ standard with CMAKE_CXX_STANDARD.",
);
const PYTHON: ModernizeRuleMeta = rule(
    "legacy-find-python",
    BehaviorChange,
    "Find a Python3 component.",
);
const MIN_VERSION: ModernizeRuleMeta = rule(
    "min-version",
    BehaviorChange,
    "Set the minimum CMake version to 3.10 and the policy version to 4.5.",
);

const fn rule(
    id: &'static str,
    class: RewriteClass,
    description: &'static str,
) -> ModernizeRuleMeta {
    ModernizeRuleMeta {
        id,
        class,
        description,
    }
}

/// All modernization rules in display order.
pub const ALL_RULES: &[ModernizeRuleMeta] = &[
    EXEC_PROGRAM,
    ADD_DEFINITIONS,
    GLOB,
    INCLUDE_DIRECTORIES,
    LINK_LIBRARIES,
    TLL,
    CXX_STD,
    PYTHON,
    MIN_VERSION,
];

/// Selects which modernization edits a plan can apply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModernizeOptions {
    /// Include edits that can change the configured output.
    pub allow_behavior_change: bool,
    /// Apply only these rule identifiers. An empty list selects all rules.
    pub selected_rules: Vec<String>,
}

impl ModernizeOptions {
    fn selects(&self, rule: ModernizeRuleMeta) -> bool {
        self.selected_rules.is_empty() || self.selected_rules.iter().any(|id| id == rule.id)
    }
}

/// One command that matches a selected rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModernizeFinding {
    /// The rule that matched the command.
    pub rule: ModernizeRuleMeta,
    /// Byte range of the original command.
    pub range: Range<usize>,
    /// One-based line number of the original command.
    pub line: u32,
    /// Whether the plan includes edits for this finding.
    pub applies: bool,
}

/// Edits and findings for one source buffer.
#[derive(Clone, Debug)]
pub struct ModernizePlan {
    /// Path used to identify the listfile in reports.
    pub path: PathBuf,
    /// Selected findings in source order, including gated behavior changes.
    pub findings: Vec<ModernizeFinding>,
    edits: Vec<TextEdit>,
    source_digest: Option<String>,
    error: Option<ModernizeError>,
}

impl ModernizePlan {
    /// Get the ordered, non-overlapping edits against the original source buffer.
    #[must_use]
    pub fn edits(&self) -> &[TextEdit] {
        &self.edits
    }

    /// Get the planning error, if the listfile could not be analyzed.
    #[must_use]
    pub fn error(&self) -> Option<&ModernizeError> {
        self.error.as_ref()
    }
}

/// The output of planning and applying all enabled rewrites.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModernizeResult {
    /// The updated listfile bytes.
    pub output: Vec<u8>,
    /// Number of findings whose edits were applied.
    pub applied: usize,
}

/// A plan could not be created or applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModernizeError {
    /// The source or edit plan exceeded a resource limit.
    Budget,
    /// The source differs from the buffer used to make the plan.
    StalePlan,
    /// Edit ranges overlap.
    OverlappingEdits,
    /// The original source or revised output failed verification.
    Fix(FixError),
}

impl fmt::Display for ModernizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Budget => f.write_str("The modernization plan exceeds the resource limit."),
            Self::StalePlan => {
                f.write_str("The source changed after the modernization plan was made.")
            }
            Self::OverlappingEdits => {
                f.write_str("The modernization plan contains overlapping edits.")
            }
            Self::Fix(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ModernizeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fix(error) => Some(error),
            _ => None,
        }
    }
}

/// Find modernization edits in a single listfile. No files are read or written.
///
/// Inspect [`ModernizePlan::error`] to distinguish a planning error from a plan
/// with no edits. Use [`apply_plan`] to apply and verify the edits.
#[must_use]
pub fn plan_file(source: &[u8], path: &Path, opts: &ModernizeOptions) -> ModernizePlan {
    let mut plan = ModernizePlan {
        path: path.to_path_buf(),
        findings: Vec::new(),
        edits: Vec::new(),
        source_digest: None,
        error: None,
    };
    let limits = LintLimits::default();
    let result = parse(source, &limits)
        .map_err(|error| ModernizeError::Fix(FixError::Parse(error)))
        .and_then(|file| collect(source, &file, opts, &mut plan));
    match result {
        Ok(()) => plan.source_digest = Some(HashAlgo::Sha256.hex_digest(source)),
        Err(error) => {
            plan.edits.clear();
            plan.findings.clear();
            plan.error = Some(error);
        }
    }
    plan
}

fn collect(
    source: &[u8],
    file: &ConcreteListFile,
    opts: &ModernizeOptions,
    plan: &mut ModernizePlan,
) -> Result<(), ModernizeError> {
    let mut directory = Directory::new(source, file, opts);
    let mut insertions = BTreeMap::new();
    for (index, command) in file.list_file.commands.iter().enumerate() {
        let Some(view) = View::new(source, file, index) else {
            continue;
        };
        let (rule, rewrite): (ModernizeRuleMeta, Rewrite) = match command.lower.as_slice() {
            b"exec_program" => (EXEC_PROGRAM, rules::exec_program),
            b"add_definitions" => (ADD_DEFINITIONS, rules::add_definitions),
            b"file" => (GLOB, rules::glob),
            b"target_link_libraries" => (TLL, rules::tll_keyword),
            b"set" | b"string" => (CXX_STD, flags::cxx_standard),
            b"find_package" => (PYTHON, rules::python),
            b"cmake_minimum_required" => (MIN_VERSION, rules::minimum_version),
            b"include_directories" | b"link_libraries" => {
                let rule = if command.lower == b"include_directories" {
                    INCLUDE_DIRECTORIES
                } else {
                    LINK_LIBRARIES
                };
                if opts.selects(rule)
                    && let Some(edits) = directory.rewrite(
                        view,
                        rule == INCLUDE_DIRECTORIES,
                        opts.allow_behavior_change,
                        &mut insertions,
                    )?
                {
                    record(plan, view, rule, opts, edits);
                }
                continue;
            }
            _ => continue,
        };
        if opts.selects(rule)
            && let Some(edits) = rewrite(view)
        {
            record(plan, view, rule, opts, edits);
        }
    }
    plan.edits.extend(
        insertions
            .into_iter()
            .map(|(offset, bytes)| view::edit(offset..offset, bytes)),
    );
    if plan.edits.len() > FormatLimits::default().max_edits {
        return Err(ModernizeError::Budget);
    }
    wefti_base::sort::sort_by_key_dyn(&mut plan.edits, |edit| (edit.range.start, edit.range.end));
    if plan.edits.windows(2).any(|pair| {
        matches!(pair, [a, b] if a.range.end > b.range.start || a.range.start == b.range.start)
    }) {
        return Err(ModernizeError::OverlappingEdits);
    }
    Ok(())
}

type Rewrite = fn(View<'_>) -> Option<Vec<TextEdit>>;

fn record(
    plan: &mut ModernizePlan,
    view: View<'_>,
    rule: ModernizeRuleMeta,
    opts: &ModernizeOptions,
    edits: Vec<TextEdit>,
) {
    let applies = rule.class == Equivalent || opts.allow_behavior_change;
    plan.findings.push(ModernizeFinding {
        rule,
        range: view.command.span.clone(),
        line: view.command.line,
        applies,
    });
    if applies {
        plan.edits.extend(edits);
    }
}

/// Apply a plan to its original source and verify the revised listfile.
///
/// # Errors
///
/// Returns an error if planning failed, the source changed, or the revised
/// buffer fails the size, syntax, or comment checks.
pub fn apply_plan(source: &[u8], plan: &ModernizePlan) -> Result<Vec<u8>, ModernizeError> {
    if let Some(error) = plan.error() {
        return Err(error.clone());
    }
    let limits = LintLimits::default();
    if source.len() > limits.max_input_bytes {
        return Err(ModernizeError::Budget);
    }
    let digest = HashAlgo::Sha256.hex_digest(source);
    if plan.source_digest.as_ref() != Some(&digest) {
        return Err(ModernizeError::StalePlan);
    }
    if plan.edits.is_empty() {
        return Ok(source.to_vec());
    }
    let original =
        parse(source, &limits).map_err(|error| ModernizeError::Fix(FixError::Parse(error)))?;
    let baseline = Baseline::new(source, &original);
    apply_verified_edits(source, &plan.edits, &limits, &baseline)
        .map(|(bytes, _)| bytes)
        .map_err(ModernizeError::Fix)
}

/// Plan, apply, and verify the enabled rules in one call.
///
/// # Errors
///
/// Returns the same errors as [`apply_plan`].
pub fn modernize_file(
    source: &[u8],
    path: &Path,
    opts: &ModernizeOptions,
) -> Result<ModernizeResult, ModernizeError> {
    let plan = plan_file(source, path, opts);
    let output = apply_plan(source, &plan)?;
    let applied = plan
        .findings
        .iter()
        .filter(|finding| finding.applies)
        .count();
    Ok(ModernizeResult { output, applied })
}

/// Render a unified diff with the listfile path in its headers.
#[must_use]
pub fn render_unified_diff(path: &Path, before: &[u8], after: &[u8]) -> String {
    let path = path.to_string_lossy();
    let bytes = crate::unified_diff(&path, before, after, crate::fmt::DEFAULT_MAX_DIFF_BYTES);
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests;

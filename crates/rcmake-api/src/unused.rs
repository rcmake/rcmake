//! Find unused packages, redundant links, and unused variables for `rcmake unused`.
//!
//! The analysis reports only findings that the recorded evaluation proves. It
//! keeps a finding out of the report when any recorded fact, or any reference in
//! the text of a project listfile (for example in a branch that did not run),
//! could show a use.

use core::fmt::Write as _;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rcmake_base::BString;
use rcmake_eval::{PackageEffectRecord, UsageSnapshot};
use rcmake_json::{Value, write_compact};
use rcmake_model::{DirId, LinkItem, ProjectModel, Target, TargetId, TargetKind, UsageScope};

use crate::{ConfigureResult, SourceLocation};

/// Schema identifier of [`render_unused_json`] output.
pub const UNUSED_SCHEMA: &str = "rcmake-unused-v1";
/// Maximum number of bytes read from one project listfile for text references.
pub const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of bytes read from all project listfiles for text references.
pub const MAX_TOTAL_SOURCE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of findings in one report.
pub const MAX_FINDINGS: usize = 10_000;

/// Bounded read of a project listfile: an absolute path and a byte limit. It
/// returns `None` for a file that cannot be read.
pub type SourceReader<'a> = dyn FnMut(&[u8], usize) -> Option<Vec<u8>> + 'a;

/// The kind of an unused item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnusedCategory {
    /// A found package that the project does not use.
    UnusedPackage,
    /// An optional package that was not found.
    OptionalNotFound,
    /// A target that links the same target more than once.
    DuplicateLink,
    /// A link to an in-tree `INTERFACE` library without usage requirements.
    EmptyInterfaceLink,
    /// A project-local variable that no code reads.
    UnusedVariable,
}

impl UnusedCategory {
    /// Return the stable identifier of the category.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnusedPackage => "unused_package",
            Self::OptionalNotFound => "optional_not_found",
            Self::DuplicateLink => "duplicate_link",
            Self::EmptyInterfaceLink => "empty_interface_link",
            Self::UnusedVariable => "unused_variable",
        }
    }

    /// Return the `--only` group of the category.
    #[must_use]
    pub const fn group(self) -> &'static str {
        match self {
            Self::UnusedPackage | Self::OptionalNotFound => "packages",
            Self::DuplicateLink | Self::EmptyInterfaceLink => "links",
            Self::UnusedVariable => "vars",
        }
    }

    /// Return a short label for terminal output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UnusedPackage => "unused package",
            Self::OptionalNotFound => "optional package not found",
            Self::DuplicateLink => "duplicate link",
            Self::EmptyInterfaceLink => "empty interface link",
            Self::UnusedVariable => "unused variable",
        }
    }

    const ALL: [Self; 5] = [
        Self::UnusedPackage,
        Self::OptionalNotFound,
        Self::DuplicateLink,
        Self::EmptyInterfaceLink,
        Self::UnusedVariable,
    ];
}

/// One unused item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnusedFinding {
    /// Kind of item.
    pub category: UnusedCategory,
    /// Package, link item, or variable name.
    pub name: BString,
    /// Target that has the link, for link findings.
    pub target: Option<BString>,
    /// Position of the call that the finding is about.
    pub location: Option<SourceLocation>,
    /// One sentence that describes the finding.
    pub message: String,
    /// Whether denied subprocesses can have changed the result.
    pub provisional: bool,
}

/// Selection of the analyses for [`ConfigureResult::unused`].
#[derive(Clone, Debug)]
pub struct UnusedOptions {
    /// Report unused packages.
    pub packages: bool,
    /// Report redundant links.
    pub links: bool,
    /// Report unused project-local variables.
    pub vars: bool,
    /// Also report optional packages that were not found.
    pub include_optional: bool,
    /// Bundled CMake module directory, for the partial-configure check.
    pub module_root: Option<BString>,
}

impl Default for UnusedOptions {
    fn default() -> Self {
        Self {
            packages: true,
            links: true,
            vars: false,
            include_optional: false,
            module_root: None,
        }
    }
}

/// The result of [`ConfigureResult::unused`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnusedReport {
    /// Findings sorted by category, file, and line.
    pub findings: Vec<UnusedFinding>,
    /// Whether denied subprocesses can have changed the result.
    pub provisional: bool,
    /// Whether the evaluation recorded usage data. Package and variable checks
    /// need it.
    pub tracking_available: bool,
    /// Whether a limit removed data, so that the report can be incomplete.
    pub truncated: bool,
    /// Top-level source directory.
    pub source_dir: BString,
}

impl UnusedReport {
    /// Return the number of findings in an `--only` group.
    #[must_use]
    pub fn group_count(&self, group: &str) -> usize {
        self.findings
            .iter()
            .filter(|finding| finding.category.group() == group)
            .count()
    }
}

/// Words of project listfiles, for references in code that did not run.
#[derive(Default)]
struct TextIndex {
    /// Every name token.
    tokens: HashSet<BString>,
    /// Lowercase prefixes before each `_` of each name token that is not a
    /// `find_package()` search hint.
    prefixes: HashSet<BString>,
    /// Number of occurrences of each token.
    counts: HashMap<BString, usize>,
    /// Number of occurrences of each token as the first argument of `set()` or
    /// `unset()`.
    set_counts: HashMap<BString, usize>,
    /// Whether a limit stopped the scan.
    truncated: bool,
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-' | b'/')
}

/// Call `visit` with the start offset and bytes of each name token of `text`.
/// A `::` pair stays in the token, so `Pkg::lib` is one token.
fn for_each_token<'a>(text: &'a [u8], mut visit: impl FnMut(usize, &'a [u8])) {
    let mut start = None;
    for (position, &byte) in text.iter().enumerate() {
        let colon_pair = byte == b':'
            && (text.get(position + 1) == Some(&b':')
                || position.checked_sub(1).and_then(|index| text.get(index)) == Some(&b':'));
        match (is_word_byte(byte) || colon_pair, start) {
            (true, None) => start = Some(position),
            (false, Some(begin)) => {
                if let Some(token) = text.get(begin..position) {
                    visit(begin, token);
                }
                start = None;
            }
            _ => {}
        }
    }
    if let Some(token) = start.and_then(|begin| text.get(begin..).map(|token| (begin, token))) {
        visit(token.0, token.1);
    }
}

impl TextIndex {
    fn add(&mut self, text: &[u8]) {
        for_each_token(text, |start, token| {
            let token = token.strip_suffix(b"::").unwrap_or(token);
            let token = token.strip_prefix(b"::").unwrap_or(token);
            if token.is_empty() {
                return;
            }
            *self.counts.entry(BString::from(token)).or_default() += 1;
            if is_set_operand(text, start) {
                *self.set_counts.entry(BString::from(token)).or_default() += 1;
            }
            if self.tokens.contains(token) {
                return;
            }
            self.tokens.insert(BString::from(token));
            if is_search_hint(token) {
                return;
            }
            for (position, &byte) in token.iter().enumerate() {
                if byte == b'_'
                    && position > 0
                    && let Some(prefix) = token.get(..position)
                {
                    self.prefixes
                        .insert(BString::from(prefix.to_ascii_lowercase()));
                }
            }
        });
    }

    /// Return whether `name` occurs other than as the first argument of `set()`
    /// or `unset()`.
    fn mentions_besides_set(&self, name: &[u8]) -> bool {
        let total = self.counts.get(name).copied().unwrap_or(0);
        let sets = self.set_counts.get(name).copied().unwrap_or(0);
        total > sets
    }
}

/// Return whether a token is a `find_package()` search hint rather than a use.
fn is_search_hint(token: &[u8]) -> bool {
    token.ends_with(b"_ROOT")
        || token.ends_with(b"_DIR")
        || token.ends_with(b"_USE_STATIC_LIBS")
        || contains(token, b"_FIND_")
}

/// Return whether the token at `start` is the first argument of `set(` or `unset(`.
fn is_set_operand(text: &[u8], start: usize) -> bool {
    let before = text.get(..start).unwrap_or_default().trim_ascii_end();
    let Some(before) = before.strip_suffix(b"(") else {
        return false;
    };
    let before = before.trim_ascii_end();
    let word_start = before
        .iter()
        .rposition(|&byte| !(byte.is_ascii_alphanumeric() || byte == b'_'))
        .map_or(0, |position| position + 1);
    let word = before.get(word_start..).unwrap_or_default();
    word.eq_ignore_ascii_case(b"set") || word.eq_ignore_ascii_case(b"unset")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn is_under(file: &[u8], root: &[u8]) -> bool {
    let root = root.strip_suffix(b"/").unwrap_or(root);
    !root.is_empty()
        && file
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

/// Return whether `file` is a project listfile of `model`.
fn is_project_file(model: &ProjectModel, file: &[u8]) -> bool {
    let root = model.dir(DirId::ROOT);
    if !is_under(file, &root.source_dir) {
        return false;
    }
    let binary = root.binary_dir.as_slice();
    binary == root.source_dir.as_slice()
        || !is_under(binary, &root.source_dir)
        || !is_under(file, binary)
}

fn site_location(site: &rcmake_eval::UsageSite) -> SourceLocation {
    SourceLocation {
        path: site.file.clone(),
        line: site.line,
        byte_offset: None,
        source_id: None,
        range: None,
    }
}

fn link_location(item: &LinkItem) -> Option<SourceLocation> {
    SourceLocation::from_backtrace(&item.text.backtrace)
}

impl ConfigureResult {
    /// Find unused packages, redundant links, and unused variables.
    ///
    /// `read_source` reads a project listfile for the text reference check. It
    /// gets an absolute path and a byte limit. Return `None` for a file that
    /// cannot be read.
    pub fn unused(
        &self,
        options: &UnusedOptions,
        read_source: &mut SourceReader<'_>,
    ) -> UnusedReport {
        let model = &self.model;
        let provisional = self
            .completion
            .provisional_outside(options.module_root.as_deref().map(|root| root.as_slice()));
        let usage = self.facts.usage.as_ref();
        let mut report = UnusedReport {
            provisional,
            tracking_available: usage.is_some(),
            truncated: usage.is_some_and(|usage| {
                usage.truncated || usage.packages.iter().any(|record| record.truncated)
            }),
            source_dir: model.dir(DirId::ROOT).source_dir.clone(),
            findings: Vec::new(),
        };
        let needs_text = usage.is_some() && (options.packages || options.vars);
        let text = if needs_text {
            let index = text_index(model, usage, read_source);
            report.truncated |= index.truncated;
            Some(index)
        } else {
            None
        };
        if let (true, Some(usage), Some(text)) = (options.packages, usage, text.as_ref()) {
            report.truncated |= self.package_findings(usage, text, options, &mut report.findings);
        }
        if options.links {
            link_findings(model, &mut report.findings);
        }
        if let (true, Some(usage), Some(text)) = (options.vars, usage, text.as_ref()) {
            var_findings(usage, text, &mut report.findings);
        }
        for finding in &mut report.findings {
            finding.provisional = provisional;
        }
        report.findings.sort_by(|left, right| {
            let key = |finding: &UnusedFinding| {
                (
                    finding.category,
                    finding
                        .location
                        .as_ref()
                        .map(|location| location.path.clone()),
                    finding.location.as_ref().map(|location| location.line),
                    finding.name.clone(),
                )
            };
            key(left).cmp(&key(right))
        });
        if report.findings.len() > MAX_FINDINGS {
            report.findings.truncate(MAX_FINDINGS);
            report.truncated = true;
        }
        report
    }

    /// Add the package findings. Return whether a limit stopped the link graph.
    fn package_findings(
        &self,
        usage: &UsageSnapshot,
        text: &TextIndex,
        options: &UnusedOptions,
        findings: &mut Vec<UnusedFinding>,
    ) -> bool {
        let model = &self.model;
        let mut referenced = usage.referenced_targets.clone();
        let (linked, truncated) = linked_targets(self);
        referenced.extend(linked);
        let mut used_names = BTreeSet::new();
        for record in &usage.packages {
            if record.found && package_used(model, usage, &referenced, text, record) {
                used_names.insert(record.name.to_ascii_lowercase());
            }
        }
        let mut reported = BTreeSet::new();
        for record in &usage.packages {
            let key = (record.name.to_ascii_lowercase(), record.call_site.clone());
            if !reported.insert(key) {
                continue;
            }
            let name = record.name.to_string();
            if !record.found {
                if options.include_optional && !record.required {
                    findings.push(UnusedFinding {
                        category: UnusedCategory::OptionalNotFound,
                        name: record.name.clone(),
                        target: None,
                        location: Some(site_location(&record.call_site)),
                        message: format!("The optional package {name} was not found."),
                        provisional: false,
                    });
                }
                continue;
            }
            if used_names.contains(&record.name.to_ascii_lowercase()) {
                continue;
            }
            findings.push(UnusedFinding {
                category: UnusedCategory::UnusedPackage,
                name: record.name.clone(),
                target: None,
                location: Some(site_location(&record.call_site)),
                message: format!("find_package({name}) has no effect that the project uses."),
                provisional: false,
            });
        }
        truncated
    }
}

/// Return the targets that the link graph of the project targets reaches, and
/// whether a limit stopped the graph.
fn linked_targets(result: &ConfigureResult) -> (BTreeSet<TargetId>, bool) {
    let model = &result.model;
    let configs: Vec<_> = crate::graph::configurations(model)
        .into_iter()
        .map(rcmake_genex::ConfigId)
        .collect();
    let mut targets = BTreeSet::new();
    let mut truncated = false;
    match crate::graph::collect(model, &configs) {
        Ok(graph) => {
            truncated = graph.truncated;
            for edges in &graph.out {
                for &(to, _) in edges {
                    if let Some(rcmake_resolve::graphviz::Node::Target(id)) = graph.nodes.get(to) {
                        targets.insert(*id);
                    }
                }
            }
        }
        Err(_) => {
            // Without resolved links, count every plain link item as a reference.
            for (_, target) in model.targets() {
                for item in target_links(target) {
                    if let Some(id) = model.find_target(item.lookup_dir, &item.text.value) {
                        targets.insert(id);
                    }
                }
            }
        }
    }
    (targets, truncated)
}

fn target_links(target: &Target) -> impl Iterator<Item = &LinkItem> {
    target
        .usage
        .link_libraries
        .iter()
        .chain(&target.usage.interface_link_libraries)
        .flatten()
}

/// Apply the package rules. Any rule that shows a possible use marks the package
/// as used. A truncated record counts as used, because its sets are incomplete.
fn package_used(
    model: &ProjectModel,
    usage: &UsageSnapshot,
    referenced: &BTreeSet<TargetId>,
    text: &TextIndex,
    record: &PackageEffectRecord,
) -> bool {
    if record.truncated || record.has_side_effects || record.has_recorded_use() {
        return true;
    }
    let target_names: Vec<&BString> = record
        .created_targets
        .iter()
        .filter_map(|id| model.target(*id).map(|target| &target.name))
        .chain(&record.created_aliases)
        .collect();
    if record
        .created_targets
        .iter()
        .any(|id| referenced.contains(id))
        || record
            .created_aliases
            .iter()
            .any(|alias| usage.referenced_target_names.contains(alias))
    {
        return true;
    }
    if record
        .created_callables
        .iter()
        .any(|name| usage.called_callables.contains(name))
        || record
            .created_vars
            .iter()
            .any(|name| usage.read_vars.contains(name))
    {
        return true;
    }
    let lower = BString::from(record.name.to_ascii_lowercase());
    let prefixed = |name: &BString| {
        name.get(lower.len()) == Some(&b'_')
            && name
                .get(..lower.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&lower))
    };
    if usage.read_vars.iter().any(prefixed) {
        return true;
    }
    // Text references cover code paths that did not run in this configuration.
    target_names
        .iter()
        .any(|name| text.tokens.contains(name.as_slice()))
        || record
            .created_vars
            .iter()
            .any(|name| text.tokens.contains(name))
        || record.created_callables.iter().any(|name| {
            text.tokens
                .iter()
                .any(|token| token.eq_ignore_ascii_case(name))
        })
        || text.prefixes.contains(lower.as_slice())
}

/// Read the project listfiles into a text index.
fn text_index(
    model: &ProjectModel,
    usage: Option<&UsageSnapshot>,
    read_source: &mut SourceReader<'_>,
) -> TextIndex {
    let mut files: BTreeSet<BString> = usage
        .map(|usage| usage.project_files.clone())
        .unwrap_or_default();
    // Without recorded project files, use the listfiles of each directory. They
    // can include project-local find modules, which only hides findings.
    if files.is_empty() {
        for (_, directory) in model.dirs() {
            files.extend(
                directory
                    .listfiles
                    .iter()
                    .filter(|file| is_project_file(model, file))
                    .cloned(),
            );
        }
    }
    if let Some(usage) = usage {
        files.extend(
            usage
                .local_var_writes
                .iter()
                .map(|write| write.site.file.clone()),
        );
        files.extend(
            usage
                .packages
                .iter()
                .map(|record| record.call_site.file.clone()),
        );
    }
    let mut index = TextIndex::default();
    let mut total = 0usize;
    for file in files {
        let remaining = MAX_TOTAL_SOURCE_BYTES.saturating_sub(total);
        if remaining == 0 {
            index.truncated = true;
            break;
        }
        let limit = MAX_SOURCE_BYTES.min(remaining);
        if let Some(bytes) = read_source(&file, limit) {
            if bytes.len() >= limit {
                index.truncated = true;
            }
            let bytes = bytes.get(..limit).unwrap_or(&bytes);
            total = total.saturating_add(bytes.len());
            index.add(bytes);
        }
    }
    index
}

/// Return whether an in-tree `INTERFACE` library has no usage requirements.
fn is_empty_interface(target: &Target) -> bool {
    target.kind == TargetKind::InterfaceLibrary
        && !target.is_imported()
        && target.usage.fields.values().all(Vec::is_empty)
        && target_links(target).next().is_none()
        && target.sources.is_empty()
        && target.file_sets.is_empty()
        && target.utility_deps.is_empty()
        && target.event_commands.is_empty()
        && !target.props.names().iter().any(|name| {
            (name.starts_with(b"INTERFACE_")
                || name.starts_with(b"COMPATIBLE_INTERFACE_")
                || name.starts_with(b"TRANSITIVE_")
                || name.starts_with(b"IMPORTED"))
                && target
                    .props
                    .get(name)
                    .is_some_and(|value| !value.is_empty())
        })
}

/// Return the plain target that a link item names.
fn link_target(model: &ProjectModel, item: &LinkItem) -> Option<TargetId> {
    let text = item.text.value.as_slice();
    if text.is_empty() || text.starts_with(b"-") || contains(text, b"$<") {
        return None;
    }
    model.find_target(item.lookup_dir, text)
}

fn scope_name(scope: Option<UsageScope>) -> &'static str {
    match scope {
        Some(UsageScope::Public) => "PUBLIC",
        Some(UsageScope::Private) => "PRIVATE",
        Some(UsageScope::Interface) => "INTERFACE",
        None => "LINK_LIBRARIES",
    }
}

fn link_findings(model: &ProjectModel, findings: &mut Vec<UnusedFinding>) {
    for (_, target) in model.targets() {
        if target.is_imported()
            || target.kind == TargetKind::GlobalTarget
            || target.name.starts_with(b"__cmake_")
            || !target
                .backtrace
                .top()
                .is_some_and(|frame| is_project_file(model, &frame.file))
        {
            continue;
        }
        let mut reported: BTreeSet<(UnusedCategory, TargetId)> = BTreeSet::new();
        for items in [
            target.usage.link_libraries.as_deref(),
            target.usage.interface_link_libraries.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            // The last position and item of each linked target.
            let mut seen: BTreeMap<TargetId, (usize, &LinkItem)> = BTreeMap::new();
            for (position, item) in items.iter().enumerate() {
                let Some(dep) = link_target(model, item) else {
                    continue;
                };
                if let Some((previous_position, previous)) = seen.insert(dep, (position, item)) {
                    // `a b a` repeats a static library on purpose, to resolve
                    // circular references between static libraries.
                    let link_cycle = previous.scope == item.scope
                        && position > previous_position + 1
                        && model
                            .target(dep)
                            .is_some_and(|dep| dep.kind == TargetKind::StaticLibrary);
                    if !link_cycle && reported.insert((UnusedCategory::DuplicateLink, dep)) {
                        findings.push(duplicate_finding(target, previous, item));
                    }
                }
                if let Some(dep_target) = model.target(dep)
                    && is_empty_interface(dep_target)
                    && reported.insert((UnusedCategory::EmptyInterfaceLink, dep))
                {
                    findings.push(UnusedFinding {
                        category: UnusedCategory::EmptyInterfaceLink,
                        name: item.text.value.clone(),
                        target: Some(target.name.clone()),
                        location: link_location(item),
                        message: format!(
                            "{} links the INTERFACE library {}, which has no usage requirements.",
                            target.name, item.text.value
                        ),
                        provisional: false,
                    });
                }
            }
        }
    }
}

/// Describe a second link to the same target. A `PRIVATE` or `INTERFACE` entry
/// next to a `PUBLIC` entry is the redundant one.
fn duplicate_finding(target: &Target, first: &LinkItem, second: &LinkItem) -> UnusedFinding {
    let (redundant, kept) = match (first.scope, second.scope) {
        (Some(UsageScope::Private | UsageScope::Interface), Some(UsageScope::Public)) => {
            (first, second)
        }
        _ => (second, first),
    };
    let message = if matches!(
        redundant.scope,
        Some(UsageScope::Private | UsageScope::Interface)
    ) && kept.scope == Some(UsageScope::Public)
    {
        format!(
            "{}: {} {} is redundant because PUBLIC {} also links it.",
            target.name,
            scope_name(redundant.scope),
            redundant.text.value,
            kept.text.value
        )
    } else if redundant.text.value == kept.text.value {
        format!(
            "{} links {} more than once ({}).",
            target.name,
            redundant.text.value,
            scope_name(redundant.scope)
        )
    } else {
        format!(
            "{} links {} more than once (also as {}).",
            target.name, redundant.text.value, kept.text.value
        )
    };
    UnusedFinding {
        category: UnusedCategory::DuplicateLink,
        name: redundant.text.value.clone(),
        target: Some(target.name.clone()),
        location: link_location(redundant),
        message,
        provisional: false,
    }
}

fn var_findings(usage: &UsageSnapshot, text: &TextIndex, findings: &mut Vec<UnusedFinding>) {
    let mut sites: BTreeMap<(BString, rcmake_eval::UsageSite), bool> = BTreeMap::new();
    for write in &usage.local_var_writes {
        *sites
            .entry((write.name.clone(), write.site.clone()))
            .or_insert(false) |= write.read;
    }
    for ((name, site), read) in sites {
        if read
            || usage.read_vars.contains(&name)
            || usage.files_with_dynamic_var_reads.contains(&site.file)
            || text.mentions_besides_set(&name)
        {
            continue;
        }
        findings.push(UnusedFinding {
            category: UnusedCategory::UnusedVariable,
            message: format!("The variable {name} is set but never read."),
            name,
            target: None,
            location: Some(site_location(&site)),
            provisional: false,
        });
    }
}

/// Return `path` relative to `root`, or `path` when it is not under `root`.
fn relative_bytes<'a>(path: &'a [u8], root: &[u8]) -> &'a [u8] {
    let root = root.strip_suffix(b"/").unwrap_or(root);
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix(b"/"))
        .filter(|_| !root.is_empty())
        .unwrap_or(path)
}

fn relative_path(path: &[u8], root: &[u8]) -> String {
    String::from_utf8_lossy(relative_bytes(path, root)).into_owned()
}

/// Percent-encode a path for a URI. Keep unreserved bytes and `/`, and `:` when
/// `keep_colon` is set. Encode all other bytes, such as spaces, `#`, `?`, and `%`.
fn encode_uri_path(path: &[u8], keep_colon: bool) -> String {
    let mut out = String::new();
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) || (keep_colon && byte == b':')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Terminal rendering options for [`render_unused_terminal`].
#[derive(Clone, Copy, Debug, Default)]
pub struct UnusedRenderOptions {
    /// Use ANSI colors.
    pub color: bool,
    /// Make each location an OSC 8 hyperlink to its file.
    pub hyperlinks: bool,
}

/// Return the `file:` URL of an absolute path. A Windows path such as
/// `C:/src` becomes `file:///C:/src`.
fn file_url(path: &[u8]) -> String {
    let mut url = String::from("file://");
    if !path.starts_with(b"/") {
        url.push('/');
    }
    url.push_str(&encode_uri_path(path, true));
    url
}

/// Render a report for a terminal: one line for each finding and one summary line.
#[must_use]
pub fn render_unused_terminal(report: &UnusedReport, options: UnusedRenderOptions) -> String {
    let mut out = String::new();
    for finding in &report.findings {
        let location = finding.location.as_ref().map(|location| {
            let mut text = relative_path(&location.path, &report.source_dir);
            if location.line > 0 {
                let _ = write!(text, ":{}", location.line);
            }
            if options.hyperlinks {
                format!(
                    "\x1b]8;;{}\x1b\\{text}\x1b]8;;\x1b\\",
                    file_url(&location.path)
                )
            } else {
                text
            }
        });
        let label = if options.color {
            format!("\x1b[33m{}\x1b[0m", finding.category.label())
        } else {
            finding.category.label().to_owned()
        };
        match location {
            Some(location) => {
                let _ = writeln!(out, "{location}: {label}: {}", finding.message);
            }
            None => {
                let _ = writeln!(out, "{label}: {}", finding.message);
            }
        }
    }
    let count = report.findings.len();
    if count == 0 {
        out.push_str("No unused items found.\n");
    } else {
        let plural = if count == 1 { "" } else { "s" };
        let _ = writeln!(out, "{count} finding{plural}.");
    }
    if report.truncated {
        out.push_str("The report can be incomplete because it reached a size limit.\n");
    }
    out
}

fn location_json(location: Option<&SourceLocation>) -> Value {
    location.map_or(Value::Null, |location| {
        Value::object_from([
            ("path", Value::String(location.path.clone())),
            ("line", Value::UInt(u64::from(location.line))),
        ])
    })
}

fn count(value: usize) -> Value {
    Value::UInt(u64::try_from(value).unwrap_or(u64::MAX))
}

/// Render a report as compact JSON in the [`UNUSED_SCHEMA`] schema.
///
/// The top-level object has `schema`, `provisional`, `tracking_available`,
/// `truncated`, `summary` (counts by group), and `findings`. Each finding has
/// `category`, `group`, `name`, `target`, `message`, `location`, and `provisional`.
#[must_use]
pub fn render_unused_json(report: &UnusedReport) -> BString {
    let findings = report.findings.iter().map(|finding| {
        Value::object_from([
            ("category", Value::string(finding.category.as_str())),
            ("group", Value::string(finding.category.group())),
            ("name", Value::String(finding.name.clone())),
            (
                "target",
                finding.target.clone().map_or(Value::Null, Value::String),
            ),
            ("message", Value::string(finding.message.as_str())),
            ("location", location_json(finding.location.as_ref())),
            ("provisional", Value::Bool(finding.provisional)),
        ])
    });
    let document = Value::object_from([
        ("schema", Value::string(UNUSED_SCHEMA)),
        ("provisional", Value::Bool(report.provisional)),
        ("tracking_available", Value::Bool(report.tracking_available)),
        ("truncated", Value::Bool(report.truncated)),
        (
            "summary",
            Value::object_from([
                ("total", count(report.findings.len())),
                ("packages", count(report.group_count("packages"))),
                ("links", count(report.group_count("links"))),
                ("vars", count(report.group_count("vars"))),
            ]),
        ),
        ("findings", Value::array_from(findings)),
    ]);
    write_compact(&document)
}

fn rule_description(category: UnusedCategory) -> &'static str {
    match category {
        UnusedCategory::UnusedPackage => "A found package has no effect that the project uses.",
        UnusedCategory::OptionalNotFound => "An optional package was not found.",
        UnusedCategory::DuplicateLink => "A target links the same target more than once.",
        UnusedCategory::EmptyInterfaceLink => {
            "A target links an INTERFACE library that has no usage requirements."
        }
        UnusedCategory::UnusedVariable => "A project-local variable is set but never read.",
    }
}

/// Render a report as a SARIF 2.1.0 log.
#[must_use]
pub fn render_unused_sarif(report: &UnusedReport) -> BString {
    let rules = UnusedCategory::ALL.iter().map(|category| {
        Value::object_from([
            ("id", Value::string(category.as_str())),
            (
                "shortDescription",
                Value::object_from([("text", Value::string(rule_description(*category)))]),
            ),
            (
                "defaultConfiguration",
                Value::object_from([("level", Value::string("warning"))]),
            ),
        ])
    });
    let results = report.findings.iter().map(|finding| {
        let mut result = vec![
            ("ruleId", Value::string(finding.category.as_str())),
            ("level", Value::string("warning")),
            (
                "message",
                Value::object_from([("text", Value::string(finding.message.as_str()))]),
            ),
        ];
        if let Some(location) = &finding.location {
            let mut region = vec![];
            if location.line > 0 {
                region.push(("startLine", Value::UInt(u64::from(location.line))));
            }
            let under_root = is_under(&location.path, &report.source_dir);
            let mut artifact = vec![(
                "uri",
                Value::string(if under_root {
                    encode_uri_path(relative_bytes(&location.path, &report.source_dir), false)
                } else {
                    file_url(&location.path)
                }),
            )];
            if under_root {
                artifact.push(("uriBaseId", Value::string("SRCROOT")));
            }
            let mut physical = vec![("artifactLocation", Value::object_from(artifact))];
            if !region.is_empty() {
                physical.push(("region", Value::object_from(region)));
            }
            result.push((
                "locations",
                Value::array_from([Value::object_from([(
                    "physicalLocation",
                    Value::object_from(physical),
                )])]),
            ));
        }
        if finding.provisional {
            result.push((
                "properties",
                Value::object_from([("provisional", Value::Bool(true))]),
            ));
        }
        Value::object_from(result)
    });
    let mut root_uri = file_url(&report.source_dir);
    if !root_uri.ends_with('/') {
        root_uri.push('/');
    }
    let run = Value::object_from([
        (
            "tool",
            Value::object_from([(
                "driver",
                Value::object_from([
                    ("name", Value::string("rcmake-unused")),
                    (
                        "informationUri",
                        Value::string("https://github.com/rcmake/rcmake"),
                    ),
                    ("rules", Value::array_from(rules)),
                ]),
            )]),
        ),
        (
            "originalUriBaseIds",
            Value::object_from([(
                "SRCROOT",
                Value::object_from([("uri", Value::string(root_uri))]),
            )]),
        ),
        ("results", Value::array_from(results)),
    ]);
    let document = Value::object_from([
        (
            "$schema",
            Value::string("https://json.schemastore.org/sarif-2.1.0.json"),
        ),
        ("version", Value::string("2.1.0")),
        ("runs", Value::array_from([run])),
    ]);
    write_compact(&document)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use rcmake_host::{Host, PureHost, ReadRange};

    use super::*;
    use crate::{ConfigureRequest, Services, run_configure};

    fn root() -> &'static Path {
        Path::new(if cfg!(windows) { "C:/" } else { "/" })
    }

    pub(crate) fn configure(
        files: &[(&str, &str)],
    ) -> Result<(Arc<PureHost>, ConfigureResult), String> {
        let host = Arc::new(PureHost::new(root().to_owned(), root().join("bin/rcmake")));
        for (path, text) in files {
            host.seed_file(&root().join(path), text.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        let request =
            ConfigureRequest::new("src", "build", "cmake", host.clone()).services(Services {
                track_usage: true,
                ..Services::default()
            });
        let result = run_configure(request).map_err(|error| match error {
            crate::ApiError::ConfigureFailed { diagnostics, .. } => format!(
                "configure failed: {:?}",
                diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.body.to_string())
                    .collect::<Vec<_>>()
            ),
            error => error.to_string(),
        })?;
        Ok((host, result))
    }

    pub(crate) fn reader(host: &PureHost) -> impl FnMut(&[u8], usize) -> Option<Vec<u8>> + '_ {
        move |path, limit| {
            host.read(
                &rcmake_host::path::to_native(path),
                ReadRange::Slice {
                    offset: 0,
                    len: Some(limit as u64),
                },
            )
            .ok()
        }
    }

    fn names(report: &UnusedReport, category: UnusedCategory) -> Vec<String> {
        report
            .findings
            .iter()
            .filter(|finding| finding.category == category)
            .map(|finding| finding.name.to_string())
            .collect()
    }

    const PACKAGES: &[(&str, &str)] = &[
        (
            "pkgs/unused/UnusedConfig.cmake",
            "add_library(Unused::lib INTERFACE IMPORTED)\nset(UNUSED_LIBRARIES Unused::lib)\n",
        ),
        (
            "pkgs/bytarget/ByTargetConfig.cmake",
            "add_library(ByTarget::lib INTERFACE IMPORTED)\n",
        ),
        (
            "pkgs/byalias/ByAliasConfig.cmake",
            "add_library(ByAlias_real INTERFACE IMPORTED)\nadd_library(ByAlias::alias ALIAS ByAlias_real)\n",
        ),
        (
            "pkgs/byfunc/ByFuncConfig.cmake",
            "function(byfunc_helper)\nendfunction()\n",
        ),
        (
            "pkgs/byvar/ByVarConfig.cmake",
            "set(SOMELIB_INCLUDE_DIRS /opt/somelib/include)\n",
        ),
        (
            "pkgs/byfound/ByFoundConfig.cmake",
            "set(BYFOUND_QUIET_STATE 1)\n",
        ),
        (
            "pkgs/effect/EffectConfig.cmake",
            "list(APPEND CMAKE_MODULE_PATH /pkgs/effect/modules)\n",
        ),
        (
            "pkgs/transitive/TransitiveConfig.cmake",
            "add_library(Transitive::lib INTERFACE IMPORTED)\n",
        ),
        (
            "pkgs/wrapper/WrapperConfig.cmake",
            "add_library(Wrapper::lib INTERFACE IMPORTED)\nset_property(TARGET Wrapper::lib PROPERTY INTERFACE_LINK_LIBRARIES Transitive::lib)\n",
        ),
        (
            "pkgs/branch/BranchConfig.cmake",
            "add_library(Branch::lib INTERFACE IMPORTED)\n",
        ),
        (
            "pkgs/legacy/LegacyConfig.cmake",
            "set(LEGACY_INCLUDE_DIRS /opt/legacy/include)\n",
        ),
        (
            "pkgs/inner/InnerConfig.cmake",
            "add_library(Inner::lib INTERFACE IMPORTED)\n",
        ),
        (
            "pkgs/outer/OuterConfig.cmake",
            "find_package(Inner CONFIG PATHS /pkgs/inner NO_DEFAULT_PATH)\n",
        ),
        (
            "src/cmake/FindLocalMod.cmake",
            "add_library(LocalMod::LocalMod INTERFACE IMPORTED)\nset(LocalMod_FOUND TRUE)\n",
        ),
    ];

    const PACKAGE_LISTS: &str = r#"cmake_minimum_required(VERSION 4.5)
project(UnusedPackages LANGUAGES NONE)
foreach(pkg Unused ByTarget ByAlias ByFunc ByVar ByFound Effect Transitive Wrapper Branch)
endforeach()
find_package(Unused CONFIG PATHS /pkgs/unused NO_DEFAULT_PATH)
find_package(ByTarget CONFIG PATHS /pkgs/bytarget NO_DEFAULT_PATH)
find_package(ByAlias CONFIG PATHS /pkgs/byalias NO_DEFAULT_PATH)
find_package(ByFunc CONFIG PATHS /pkgs/byfunc NO_DEFAULT_PATH)
find_package(ByVar CONFIG PATHS /pkgs/byvar NO_DEFAULT_PATH)
find_package(ByFound CONFIG PATHS /pkgs/byfound NO_DEFAULT_PATH)
find_package(Effect CONFIG PATHS /pkgs/effect NO_DEFAULT_PATH)
find_package(Transitive CONFIG PATHS /pkgs/transitive NO_DEFAULT_PATH)
find_package(Wrapper CONFIG PATHS /pkgs/wrapper NO_DEFAULT_PATH)
find_package(Branch CONFIG PATHS /pkgs/branch NO_DEFAULT_PATH)
find_package(Missing CONFIG QUIET PATHS /nowhere NO_DEFAULT_PATH)
find_package(Legacy CONFIG PATHS /pkgs/legacy NO_DEFAULT_PATH)
find_package(Outer CONFIG PATHS /pkgs/outer NO_DEFAULT_PATH)
set(CMAKE_MODULE_PATH ${CMAKE_SOURCE_DIR}/cmake)
find_package(LocalMod MODULE)
add_library(app INTERFACE)
target_link_libraries(app INTERFACE ByTarget::lib Wrapper::lib Inner::lib)
message(STATUS "${LEGACY_INCLUDE_DIRS}")
if(TARGET ByAlias::alias)
endif()
byfunc_helper()
message(STATUS "${SOMELIB_INCLUDE_DIRS}")
if(ByFound_FOUND)
endif()
if(FALSE)
  target_link_libraries(app INTERFACE Branch::lib)
endif()
"#;

    #[test]
    fn package_rules_flag_only_the_unused_package() -> Result<(), String> {
        let mut files = PACKAGES.to_vec();
        files.push(("src/CMakeLists.txt", PACKAGE_LISTS));
        let (host, result) = configure(&files)?;
        let usage = result.facts.usage.as_ref().ok_or("no usage data")?;
        assert_eq!(usage.packages.len(), 14, "{:?}", usage.packages);
        assert!(!usage.packages.iter().any(|record| record.name == "Inner"));
        let effect = usage
            .packages
            .iter()
            .find(|record| record.name == "Effect")
            .ok_or("no Effect record")?;
        assert!(effect.has_side_effects, "{effect:?}");
        assert!(
            effect
                .side_effect_reasons
                .iter()
                .any(|reason| reason == "changes CMAKE_MODULE_PATH"),
            "{effect:?}"
        );
        let unused = usage
            .packages
            .iter()
            .find(|record| record.name == "Unused")
            .ok_or("no Unused record")?;
        assert!(unused.found && !unused.has_side_effects, "{unused:?}");
        assert!(unused.created_vars.contains(b"UNUSED_LIBRARIES".as_slice()));
        assert_eq!(unused.created_targets.len(), 1);

        let report = result.unused(&UnusedOptions::default(), &mut reader(&host));
        assert!(report.tracking_available);
        assert_eq!(
            names(&report, UnusedCategory::UnusedPackage),
            ["Unused", "LocalMod"]
        );
        assert!(names(&report, UnusedCategory::OptionalNotFound).is_empty());
        let finding = &report.findings[0];
        let location = finding.location.as_ref().ok_or("no location")?;
        assert!(location.path.ends_with(b"src/CMakeLists.txt"));
        assert_eq!(location.line, 5);

        let options = UnusedOptions {
            include_optional: true,
            ..UnusedOptions::default()
        };
        let report = result.unused(&options, &mut reader(&host));
        assert_eq!(
            names(&report, UnusedCategory::OptionalNotFound),
            ["Missing"]
        );
        Ok(())
    }

    #[test]
    fn tracking_is_off_by_default() -> Result<(), String> {
        let host = Arc::new(PureHost::new(root().to_owned(), root().join("bin/rcmake")));
        host.seed_file(
            &root().join("src/CMakeLists.txt"),
            b"cmake_minimum_required(VERSION 4.5)\nproject(Off LANGUAGES NONE)\n",
        )
        .map_err(|error| error.to_string())?;
        let result = run_configure(ConfigureRequest::new("src", "build", "cmake", host.clone()))
            .map_err(|error| error.to_string())?;
        assert!(result.facts.usage.is_none());
        let report = result.unused(&UnusedOptions::default(), &mut reader(&host));
        assert!(!report.tracking_available);
        assert!(report.findings.is_empty());
        Ok(())
    }

    #[test]
    fn link_rules_find_duplicates_and_empty_interface_libraries() -> Result<(), String> {
        let lists = r#"cmake_minimum_required(VERSION 4.5)
project(Links LANGUAGES NONE)
add_library(empty INTERFACE)
add_library(core INTERFACE)
target_compile_definitions(core INTERFACE CORE=1)
add_library(core::alias ALIAS core)
add_library(marker INTERFACE)
set_property(TARGET marker PROPERTY INTERFACE_POSITION_INDEPENDENT_CODE ON)
add_library(app INTERFACE)
target_link_libraries(app INTERFACE core)
target_link_libraries(app INTERFACE core::alias)
target_link_libraries(app INTERFACE empty marker)
add_library(tidy INTERFACE)
target_link_libraries(tidy INTERFACE core m m)
"#;
        let (host, result) = configure(&[("src/CMakeLists.txt", lists)])?;
        let report = result.unused(&UnusedOptions::default(), &mut reader(&host));
        assert_eq!(
            names(&report, UnusedCategory::DuplicateLink),
            ["core::alias"]
        );
        assert_eq!(
            names(&report, UnusedCategory::EmptyInterfaceLink),
            ["empty"]
        );
        let duplicate = report
            .findings
            .iter()
            .find(|finding| finding.category == UnusedCategory::DuplicateLink)
            .ok_or("no duplicate")?;
        assert_eq!(duplicate.target, Some(BString::from("app")));
        assert_eq!(
            duplicate.location.as_ref().map(|location| location.line),
            Some(11)
        );
        Ok(())
    }

    fn link(text: &str, scope: UsageScope) -> LinkItem {
        LinkItem {
            text: rcmake_model::BT::new(BString::from(text), rcmake_diag::Backtrace::default()),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
        }
    }

    #[test]
    fn private_entry_shadowed_by_public_entry_is_the_redundant_one() {
        let target = Target::new(
            "lib".into(),
            TargetKind::StaticLibrary,
            rcmake_model::TargetOrigin::Normal,
            DirId::ROOT,
            rcmake_diag::Backtrace::default(),
            rcmake_diag::PolicyMap::default(),
        );
        let private = link("dep", UsageScope::Private);
        let public = link("dep", UsageScope::Public);
        for (first, second) in [(&private, &public), (&public, &private)] {
            let finding = duplicate_finding(&target, first, second);
            assert_eq!(
                finding.message,
                "lib: PRIVATE dep is redundant because PUBLIC dep also links it."
            );
        }
        let finding = duplicate_finding(&target, &public, &public);
        assert_eq!(finding.message, "lib links dep more than once (PUBLIC).");
        let interface = link("dep_i", UsageScope::Interface);
        for (first, second) in [(&interface, &public), (&public, &interface)] {
            let finding = duplicate_finding(&target, first, second);
            assert_eq!(finding.name, "dep_i");
            assert_eq!(
                finding.message,
                "lib: INTERFACE dep_i is redundant because PUBLIC dep also links it."
            );
        }
    }

    #[test]
    fn repeated_static_library_is_a_duplicate_only_when_adjacent() -> Result<(), String> {
        let lists = r#"cmake_minimum_required(VERSION 4.5)
project(Cycle LANGUAGES NONE)
add_library(sa STATIC IMPORTED)
add_library(sb STATIC IMPORTED)
add_library(iface INTERFACE)
target_compile_definitions(iface INTERFACE I=1)
add_library(cycle INTERFACE)
target_link_libraries(cycle INTERFACE sa sb sa)
add_library(twice INTERFACE)
target_link_libraries(twice INTERFACE sb sb)
add_library(spaced INTERFACE)
target_link_libraries(spaced INTERFACE iface sa iface)
"#;
        let (host, result) = configure(&[("src/CMakeLists.txt", lists)])?;
        let report = result.unused(&UnusedOptions::default(), &mut reader(&host));
        let duplicates: Vec<_> = report
            .findings
            .iter()
            .filter(|finding| finding.category == UnusedCategory::DuplicateLink)
            .map(|finding| {
                (
                    finding.target.clone().unwrap_or_default().to_string(),
                    finding.name.to_string(),
                )
            })
            .collect();
        assert_eq!(
            duplicates,
            [
                ("twice".to_owned(), "sb".to_owned()),
                ("spaced".to_owned(), "iface".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn truncated_package_record_counts_as_used_and_truncates_the_report() {
        let mut result = ConfigureResult::default();
        result.model.set_root_dirs("/src".into(), "/build".into());
        result.facts.usage = Some(UsageSnapshot {
            packages: vec![PackageEffectRecord {
                name: "Big".into(),
                found: true,
                truncated: true,
                ..PackageEffectRecord::default()
            }],
            ..UsageSnapshot::default()
        });
        let report = result.unused(&UnusedOptions::default(), &mut |_: &[u8], _: usize| None);
        assert!(report.truncated);
        assert!(names(&report, UnusedCategory::UnusedPackage).is_empty());
    }

    #[test]
    fn usage_tracking_records_project_files_without_branch_tracking() -> Result<(), String> {
        let lists = "cmake_minimum_required(VERSION 4.5)\nproject(Files LANGUAGES NONE)\n";
        let (_, result) = configure(&[("src/CMakeLists.txt", lists)])?;
        let usage = result.facts.usage.as_ref().ok_or("no usage data")?;
        assert!(
            usage
                .project_files
                .iter()
                .any(|file| file.ends_with(b"src/CMakeLists.txt")),
            "{:?}",
            usage.project_files
        );
        let host = Arc::new(PureHost::new(root().to_owned(), root().join("bin/rcmake")));
        host.seed_file(&root().join("src/CMakeLists.txt"), lists.as_bytes())
            .map_err(|error| error.to_string())?;
        let request =
            ConfigureRequest::new("src", "build", "cmake", host.clone()).services(Services {
                track_branches: true,
                ..Services::default()
            });
        let result = run_configure(request).map_err(|error| error.to_string())?;
        assert!(result.facts.usage.is_none());
        Ok(())
    }

    #[test]
    fn variable_rules_flag_unread_writes_and_suppress_possible_reads() -> Result<(), String> {
        let lists = r#"cmake_minimum_required(VERSION 4.5)
project(Vars LANGUAGES NONE)
set(UNUSED_VAR 1)
set(USED_VAR 2)
message(STATUS "${USED_VAR}")
set(BRANCH_VAR 3)
if(FALSE)
  message(STATUS "${BRANCH_VAR}")
endif()
set(CONFIG_VALUE 7)
configure_file(config.h.in config.h @ONLY)
set(CACHED_VAR 1 CACHE STRING "doc")
set(_scratch 1)
set(CMAKE_SKIP_THIS 1)
function(local_helper)
  set(FUNCTION_LOCAL 1)
endfunction()
local_helper()
add_subdirectory(dyn)
"#;
        let dyn_lists = "set(other X)\nset(DYN_UNUSED 1)\nmessage(STATUS \"${${other}}\")\nadd_subdirectory(cond)\nadd_subdirectory(elif)\nadd_subdirectory(loop)\n";
        let (host, result) = configure(&[
            ("src/CMakeLists.txt", lists),
            ("src/config.h.in", "#define VALUE @CONFIG_VALUE@\n"),
            ("src/dyn/CMakeLists.txt", dyn_lists),
            (
                "src/dyn/cond/CMakeLists.txt",
                "set(name X)\nset(IF_UNUSED 1)\nif(${${name}})\nendif()\n",
            ),
            (
                "src/dyn/elif/CMakeLists.txt",
                "set(name X)\nset(ELSEIF_UNUSED 1)\nif(FALSE)\nelseif(${${name}})\nendif()\n",
            ),
            (
                "src/dyn/loop/CMakeLists.txt",
                "set(name X)\nset(LOOP_UNUSED 1)\nforeach(item ${${name}})\nendforeach()\n",
            ),
        ])?;
        let usage = result.facts.usage.as_ref().ok_or("no usage data")?;
        for dir in ["dyn", "dyn/cond", "dyn/elif", "dyn/loop"] {
            let file = format!("{dir}/CMakeLists.txt");
            assert!(
                usage
                    .files_with_dynamic_var_reads
                    .iter()
                    .any(|path| path.ends_with(format!("/{file}").as_bytes())),
                "{file}: {:?}",
                usage.files_with_dynamic_var_reads
            );
        }
        let options = UnusedOptions {
            packages: false,
            links: false,
            vars: true,
            ..UnusedOptions::default()
        };
        let report = result.unused(&options, &mut reader(&host));
        assert_eq!(
            names(&report, UnusedCategory::UnusedVariable),
            ["UNUSED_VAR", "FUNCTION_LOCAL"]
        );
        Ok(())
    }

    #[test]
    fn renderers_produce_schema_sarif_and_terminal_lines() {
        let report = UnusedReport {
            findings: vec![UnusedFinding {
                category: UnusedCategory::UnusedPackage,
                name: "ZLIB".into(),
                target: None,
                location: Some(SourceLocation {
                    path: "/src/CMakeLists.txt".into(),
                    line: 4,
                    byte_offset: None,
                    source_id: None,
                    range: None,
                }),
                message: "find_package(ZLIB) has no effect that the project uses.".into(),
                provisional: false,
            }],
            provisional: false,
            tracking_available: true,
            truncated: false,
            source_dir: "/src".into(),
        };
        let json = render_unused_json(&report);
        let value =
            rcmake_json::parse(&json, &rcmake_json::ReadOptions::default()).expect("valid JSON");
        assert_eq!(
            value.get("schema").and_then(Value::as_str),
            Some(UNUSED_SCHEMA)
        );
        assert_eq!(
            value
                .get("summary")
                .and_then(|summary| summary.get("packages"))
                .and_then(Value::as_u64),
            Some(1)
        );
        let sarif = render_unused_sarif(&report);
        let value = rcmake_json::parse(&sarif, &rcmake_json::ReadOptions::default())
            .expect("valid SARIF JSON");
        assert_eq!(value.get("version").and_then(Value::as_str), Some("2.1.0"));
        let result = value
            .get("runs")
            .and_then(Value::as_array)
            .and_then(|runs| runs.first())
            .and_then(|run| run.get("results"))
            .and_then(Value::as_array)
            .and_then(|results| results.first())
            .expect("one result");
        assert_eq!(
            result.get("ruleId").and_then(Value::as_str),
            Some("unused_package")
        );
        let terminal = render_unused_terminal(&report, UnusedRenderOptions::default());
        assert_eq!(
            terminal,
            "CMakeLists.txt:4: unused package: find_package(ZLIB) has no effect that the project uses.\n1 finding.\n"
        );
        let linked = render_unused_terminal(
            &report,
            UnusedRenderOptions {
                color: true,
                hyperlinks: true,
            },
        );
        assert!(linked.contains("\x1b]8;;file:///src/CMakeLists.txt\x1b\\"));
        assert_eq!(file_url(b"C:/src/a b.txt"), "file:///C:/src/a%20b.txt");
        assert_eq!(file_url(b"/src/x#1?.txt"), "file:///src/x%231%3F.txt");
        let empty =
            render_unused_terminal(&UnusedReport::default(), UnusedRenderOptions::default());
        assert_eq!(empty, "No unused items found.\n");
    }

    #[test]
    fn sarif_relative_uri_is_percent_encoded() {
        let report = UnusedReport {
            findings: vec![UnusedFinding {
                category: UnusedCategory::UnusedVariable,
                name: "X".into(),
                target: None,
                location: Some(SourceLocation {
                    path: "/src/my dir/#1?%.cmake".into(),
                    line: 2,
                    byte_offset: None,
                    source_id: None,
                    range: None,
                }),
                message: "The variable X is set but never read.".into(),
                provisional: false,
            }],
            source_dir: "/src".into(),
            ..UnusedReport::default()
        };
        let sarif = render_unused_sarif(&report);
        let value = rcmake_json::parse(&sarif, &rcmake_json::ReadOptions::default())
            .expect("valid SARIF JSON");
        let artifact = value
            .get("runs")
            .and_then(Value::as_array)
            .and_then(|runs| runs.first())
            .and_then(|run| run.get("results"))
            .and_then(Value::as_array)
            .and_then(|results| results.first())
            .and_then(|result| result.get("locations"))
            .and_then(Value::as_array)
            .and_then(|locations| locations.first())
            .and_then(|location| location.get("physicalLocation"))
            .and_then(|physical| physical.get("artifactLocation"))
            .expect("artifact location");
        assert_eq!(
            artifact.get("uri").and_then(Value::as_str),
            Some("my%20dir/%231%3F%25.cmake")
        );
        assert_eq!(
            artifact.get("uriBaseId").and_then(Value::as_str),
            Some("SRCROOT")
        );
    }

    #[test]
    fn text_index_counts_set_operands() {
        let mut index = TextIndex::default();
        index
            .add(b"set(A 1)\nunset( A )\nset(B ${A})\nmessage(Foo::bar ZLIB_LIBRARIES Pkg_ROOT)\n");
        assert!(index.mentions_besides_set(b"A"));
        assert!(!index.mentions_besides_set(b"B"));
        assert!(index.tokens.contains(b"Foo::bar".as_slice()));
        assert!(index.prefixes.contains(b"zlib".as_slice()));
        assert!(!index.prefixes.contains(b"pkg".as_slice()));
    }
}

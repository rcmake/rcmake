use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use wefti_api::{CompletionKind, ExecutedSymbol, SourceLocation, TargetDefinition, WorkspaceIndex};
use wefti_base::{BString, list};
use wefti_diag::{SourceId, source::SourceKind};
use wefti_genex::{ConfigId, EvalContext, GenexHost, UsageTraversal};
use wefti_host::{
    Host,
    path::{from_native_cmake, to_native},
};
use wefti_json::Value;
use wefti_language_tools::explain::{PackageOutcome, PackageTraceSummary};
use wefti_model::{DirId, Target, TargetOrigin};
use wefti_resolve::usage::{ObjectPaths, UsageResolver};
use wefti_syntax::{ArgKind, Argument, CommandInvocation};

use crate::{
    LinkTarget, LinkTargets, PackageHints, Position, PositionEncoding, SemanticContext,
    SemanticDefinition, SemanticDocument, SemanticLocation, SemanticResult,
    SemanticTargetDeclaration,
    analysis::Document,
    catalog::escape_markdown,
    expression::{self, Kind as ExprKind},
    features::{
        definition::{file_identity, package_file, package_trace},
        lens,
    },
    json::{object, uint},
    lexical,
    position::Lines,
    roles::{Arguments, Role, Variable},
    uri,
};

use super::{
    Buffers, EvalSemanticProvider, Snapshot, SnapshotReply, buffer_path,
    presentation::{Binding, ValueAt, code, preview},
    read_file,
};

const MAX_DEFINITIONS: usize = 32;
const MAX_COMPLETIONS: usize = 256;
const MAX_LINK_TARGETS: usize = 4096;
const MAX_HINT_DIRECTORIES: usize = 256;
const MAX_HOVER_BYTES: usize = 8192;

type HoverText = (String, Option<i64>);
type TargetSites<'a> = Box<dyn Iterator<Item = (usize, DirId, &'a TargetDefinition)> + 'a>;

impl EvalSemanticProvider {
    /// Get a Markdown hover and the version of the buffer that supplied it.
    ///
    /// A provisional result may come from a partial configure or an earlier edit.
    #[must_use]
    pub fn hover_markdown(&self, context: &SemanticContext<'_>) -> Option<(String, Option<i64>)> {
        self.render_hover(context, true)
    }

    pub(super) fn render_hover(
        &self,
        context: &SemanticContext<'_>,
        markdown: bool,
    ) -> Option<(String, Option<i64>)> {
        self.hover_reply(context, markdown)?
            .current(&self.snapshots)?
    }

    /// Compute a hover that can be delivered on another thread.
    #[must_use]
    pub fn hover_reply(
        &self,
        context: &SemanticContext<'_>,
        markdown: bool,
    ) -> Option<SnapshotReply<Option<HoverText>>> {
        self.query_hover(context, markdown, |_, version, text| (text, version))
    }

    pub(super) fn query_hover<T>(
        &self,
        context: &SemanticContext<'_>,
        markdown: bool,
        format: impl FnOnce(&[u8], Option<i64>, String) -> T,
    ) -> Option<SnapshotReply<Option<T>>> {
        self.snapshots.query(|snapshot, buffers| {
            let query = Query::new(self.host(), snapshot, buffers, context)?;
            let label = if !query.fresh || query.index.is_provisional() {
                if markdown {
                    "*(provisional snapshot)*\n\n"
                } else {
                    "Provisional snapshot.\n\n"
                }
            } else {
                ""
            };
            let version = snapshot
                .inputs
                .by_uri
                .get(context.uri)
                .map(|buffer| buffer.document.version);
            if let Some((raw, hover)) = query.generator_hover(markdown) {
                return Some(format(raw.as_bytes(), version, format!("{label}{hover}")));
            }
            let (kind, name) = query.subject()?;
            let separator = if markdown { "\n\n---\n\n" } else { "\n\n" };
            let mut sections = Vec::new();
            let mut used = label.len();
            for binding in query.bindings(kind, name) {
                let section = binding.hover(&snapshot.result, markdown);
                if sections.contains(&section) {
                    continue;
                }
                let gap = if sections.is_empty() {
                    0
                } else {
                    separator.len()
                };
                let next = used + gap + section.len();
                if next > MAX_HOVER_BYTES {
                    break;
                }
                sections.push(section);
                used = next;
                if sections.len() == 8 {
                    break;
                }
            }
            if sections.is_empty() {
                return None;
            }
            Some(format(
                name,
                version,
                format!("{label}{}", sections.join(separator)),
            ))
        })
    }

    /// Get evaluated definitions or file destinations in execution order.
    ///
    /// When a file executes in several scopes, each distinct location appears
    /// once. An empty array lets the server use its lexical resolver.
    #[must_use]
    pub fn definitions(&self, context: &SemanticContext<'_>) -> Vec<SemanticLocation> {
        self.definitions_reply(context)
            .and_then(|reply| reply.current(&self.snapshots))
            .unwrap_or_default()
    }

    /// Compute definitions that can be delivered on another thread.
    #[must_use]
    pub fn definitions_reply(
        &self,
        context: &SemanticContext<'_>,
    ) -> Option<SnapshotReply<Vec<SemanticLocation>>> {
        self.snapshots.query(|snapshot, buffers| {
            let Some(query) =
                Query::new(self.host(), snapshot, buffers, context).filter(|query| query.fresh)
            else {
                return Vec::new();
            };
            Self::query_definitions(&query)
        })
    }

    pub(super) fn versioned_definition(
        &self,
        context: &SemanticContext<'_>,
    ) -> Option<SemanticResult<SemanticDefinition>> {
        let result = self.versioned_definitions(context)?;
        let value = result.value.into_iter().next()?;
        Some(SemanticResult {
            uri: result.uri,
            version: result.version,
            value,
        })
    }

    pub(super) fn versioned_definitions(
        &self,
        context: &SemanticContext<'_>,
    ) -> Option<SemanticResult<Vec<SemanticDefinition>>> {
        self.snapshots
            .query(|snapshot, buffers| {
                let query = Query::new(self.host(), snapshot, buffers, context)?;
                if !query.fresh {
                    return None;
                }
                let value: Vec<_> = Self::query_definitions(&query)
                    .into_iter()
                    .map(|location| {
                        let target_version = buffers
                            .by_uri
                            .get(&location.uri)
                            .map(|buffer| buffer.document.version);
                        SemanticDefinition {
                            location,
                            target_version,
                        }
                    })
                    .collect();
                (!value.is_empty()).then(|| SemanticResult {
                    uri: context.uri.to_owned(),
                    version: context.version,
                    value,
                })
            })?
            .current(&self.snapshots)?
    }

    fn query_definitions(query: &Query<'_>) -> Vec<SemanticLocation> {
        let mut locations = Vec::new();
        if query.on_path_argument() {
            for path in &query.spellings {
                let Some(site) = query.site(path) else {
                    continue;
                };
                for edge in query.index.resolve_file_edges(None, &site) {
                    if !query.source_matches(&edge.site) {
                        continue;
                    }
                    if let Some(uri) = query.file_uri(&edge.destination) {
                        push_location(
                            &mut locations,
                            SemanticLocation {
                                uri,
                                start: Position::default(),
                                end: Position::default(),
                            },
                        );
                        if locations.len() == MAX_DEFINITIONS {
                            return locations;
                        }
                    }
                }
            }
            if !locations.is_empty() {
                return locations;
            }
        }
        if let Some((kind, name)) = query.subject() {
            let mut origins = BTreeSet::new();
            let trace = OnceCell::new();
            for binding in query.bindings(kind, name) {
                if let Some(site) = binding.origin()
                    && origins.insert(site)
                    && let Some(location) = query.location(site)
                {
                    push_location(&mut locations, location);
                }
                if let Binding::Target(definition) = binding
                    && let Some(target) = query.snapshot.result.model.target(definition.id)
                    && target.is_imported()
                {
                    let facts = &query.snapshot.result.facts;
                    if let Some(real) = facts.target_sites.get(&definition.id)
                        && origins.insert(real)
                        && let Some(location) = query.location(real)
                    {
                        push_location(&mut locations, location);
                    }
                    if locations.len() < MAX_DEFINITIONS
                        && let Some(trace) = trace.get_or_init(|| query.package_trace())
                        && let Some(config) = query.imported_config(trace, target)
                        && let Some(config) = package_file(query.host, &to_native(config))
                        && !locations.iter().any(|location| {
                            uri::path(&location.uri)
                                .is_some_and(|path| file_identity(query.host, &path) == config)
                        })
                        && let Some(uri) = query.file_uri(&from_native_cmake(&config))
                    {
                        push_location(
                            &mut locations,
                            SemanticLocation {
                                uri,
                                start: Position::default(),
                                end: Position::default(),
                            },
                        );
                    }
                }
                if locations.len() >= MAX_DEFINITIONS {
                    locations.truncate(MAX_DEFINITIONS);
                    break;
                }
            }
        }
        locations
    }

    pub(super) fn evaluated_declarations(
        &self,
        document: &SemanticDocument<'_>,
    ) -> Option<SemanticResult<Vec<SemanticTargetDeclaration>>> {
        self.query_target_sites(document, |query, sites| {
            let mut declarations = BTreeMap::new();
            for (offset, _, target) in sites {
                declarations
                    .entry(offset)
                    .and_modify(|value| *value = None)
                    .or_insert(Some(target));
            }
            declarations
                .into_iter()
                .filter_map(|(offset, target)| {
                    Some(SemanticTargetDeclaration {
                        offset,
                        name: std::str::from_utf8(&target?.name).ok()?.to_owned(),
                    })
                })
                .take(lens::MAX_LENSES.min(query.doc.commands.len()))
                .collect()
        })
    }

    pub(super) fn evaluated_target_explanation(
        &self,
        document: &SemanticDocument<'_>,
        declaration: &SemanticTargetDeclaration,
    ) -> Option<SemanticResult<String>> {
        let result = self.query_target_sites(document, |query, sites| {
            let mut matches = sites.filter(|(offset, _, target)| {
                *offset == declaration.offset && target.name == declaration.name.as_bytes()
            });
            let (_, dir, target) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            Some(Binding::Target(target).target_hover(&query.snapshot.result, true, dir))
        })?;
        Some(SemanticResult {
            uri: result.uri,
            version: result.version,
            value: result.value?,
        })
    }

    fn query_target_sites<T>(
        &self,
        document: &SemanticDocument<'_>,
        f: impl FnOnce(&Query<'_>, TargetSites<'_>) -> T,
    ) -> Option<SemanticResult<T>> {
        let context = SemanticContext {
            uri: document.uri,
            text: document.text,
            version: document.version,
            encoding: document.encoding,
            offset: 0,
            position: Position::default(),
        };
        self.snapshots
            .query(|snapshot, buffers| {
                let query = Query::new(self.host(), snapshot, buffers, &context)?;
                if !query.fresh || query.index.is_provisional() {
                    return None;
                }
                let sites: TargetSites<'_> = query.target_sites();
                Some(SemanticResult {
                    uri: document.uri.to_owned(),
                    version: document.version,
                    value: f(&query, sites),
                })
            })?
            .current(&self.snapshots)?
    }

    /// Get evaluated LSP completion items for the cursor's syntactic context.
    ///
    /// Each item includes its kind, a detail preview, and the replacement range.
    /// An empty array lets the server use its lexical completion items.
    #[must_use]
    pub fn completions(&self, context: &SemanticContext<'_>) -> Vec<Value> {
        self.completions_reply(context)
            .and_then(|reply| reply.current(&self.snapshots))
            .unwrap_or_default()
    }

    /// Compute completions that can be delivered on another thread.
    #[must_use]
    pub fn completions_reply(
        &self,
        context: &SemanticContext<'_>,
    ) -> Option<SnapshotReply<Vec<Value>>> {
        self.snapshots.query(|snapshot, buffers| {
            let Some(query) =
                Query::new(self.host(), snapshot, buffers, context).filter(|query| query.fresh)
            else {
                return Vec::new();
            };
            Self::query_completions(&query)
        })
    }

    fn query_completions(query: &Query<'_>) -> Vec<Value> {
        let Some((kind, span)) = query.completion_site() else {
            return Vec::new();
        };
        let Some(prefix) = query
            .doc
            .text
            .get(span.start..query.offset)
            .filter(|prefix| prefix.len() <= 4096)
        else {
            return Vec::new();
        };
        let edit = query.doc.span(span, query.encoding);
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        for dir in query
            .spellings
            .iter()
            .flat_map(|path| query.index.scopes_for_file(path))
        {
            for item in query.index.completions_for_scope(*dir, prefix.as_bytes()) {
                let name = item.name.as_slice();
                let binding = match (kind, item.kind) {
                    (Kind::Target, CompletionKind::Target) => {
                        query.index.lookup_target(*dir, name).map(Binding::Target)
                    }
                    (Kind::Callable, CompletionKind::Callable) => {
                        query.index.lookup_callable(name).map(Binding::Callable)
                    }
                    (Kind::Variable(Variable::Normal), CompletionKind::Variable) => {
                        query.index.lookup_variable(*dir, name).map(|var| {
                            Binding::snapshot_variable(
                                name,
                                var,
                                &query.snapshot.result.model.dir(*dir).source_dir,
                            )
                        })
                    }
                    (Kind::Variable(Variable::Cache), CompletionKind::Variable) => {
                        query.cache(name)
                    }
                    _ => None,
                };
                if let Some(binding) = binding
                    && let Ok(label) = std::str::from_utf8(name)
                    && seen.insert(label)
                {
                    let mut detail = binding.detail();
                    if query.index.is_provisional() {
                        detail.push_str(" (provisional snapshot)");
                    }
                    items.push(object([
                        ("label", Value::string(label)),
                        ("kind", uint(binding.completion_kind())),
                        ("detail", Value::string(detail)),
                        (
                            "textEdit",
                            object([("range", edit.clone()), ("newText", Value::string(label))]),
                        ),
                    ]));
                    if items.len() == MAX_COMPLETIONS {
                        return items;
                    }
                }
            }
        }
        items
    }

    /// Get the targets that a link item can name, from the last good snapshot.
    ///
    /// The snapshot can be older than the buffer, because the user is typing.
    pub(super) fn evaluated_link_targets(
        &self,
        context: &SemanticContext<'_>,
    ) -> Option<LinkTargets> {
        let (snapshot, buffers) = self.snapshots.last_good()?;
        Query::new(self.host(), &snapshot, &buffers, context).map(|query| query.link_targets())
    }

    /// Get the package search variables from the cache and each directory.
    pub(super) fn evaluated_package_hints(&self) -> PackageHints {
        let mut hints = PackageHints::default();
        let Some((snapshot, _)) = self.snapshots.last_good() else {
            return hints;
        };
        let result = &snapshot.result;
        for (name, entry) in result.model.cache().iter() {
            if let (Ok(name), Ok(value)) =
                (std::str::from_utf8(name), std::str::from_utf8(&entry.value))
            {
                hints.add(name, value);
            }
        }
        let name = "CMAKE_PREFIX_PATH";
        if let Some(index) = &result.index {
            for (dir, _) in result.model.dirs().take(MAX_HINT_DIRECTORIES) {
                if let Some(variable) = index.lookup_variable(dir, name.as_bytes())
                    && !variable.cached
                    && let Ok(value) = std::str::from_utf8(&variable.value)
                {
                    hints.add(name, value);
                }
            }
        }
        hints
    }

    pub(super) fn host(&self) -> &dyn Host {
        self.snapshots.host.as_ref()
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Target,
    Callable,
    Variable(Variable),
}

fn generator_context(command: &CommandInvocation, index: usize) -> (&[Argument], UsageTraversal) {
    let name = command.lower.as_slice();
    let args = &command.args;
    let first = args
        .first()
        .map_or(b"".as_slice(), |arg| arg.text.as_slice());
    let (names, property) = match name {
        b"set_target_properties" => args
            .iter()
            .position(|arg| arg.text == "PROPERTIES")
            .filter(|&marker| index > marker)
            .map_or((&[][..], None), |marker| {
                let property = marker + 1 + (index - marker - 1) / 2 * 2;
                (args.get(..marker).unwrap_or_default(), args.get(property))
            }),
        b"set_property" if first == b"TARGET" => {
            let end = args.iter().position(|arg| arg.text == "PROPERTY");
            end.filter(|&marker| index > marker)
                .map_or((&[][..], None), |marker| {
                    let names = args.get(1..marker).unwrap_or_default();
                    let end = names
                        .iter()
                        .position(|arg| matches!(arg.text.as_slice(), b"APPEND" | b"APPEND_STRING"))
                        .unwrap_or(names.len());
                    (names.get(..end).unwrap_or_default(), args.get(marker + 1))
                })
        }
        _ if name.starts_with(b"target_")
            || name == b"add_executable"
            || name == b"add_library" =>
        {
            (args.get(..1).unwrap_or_default(), None)
        }
        _ => (&[][..], None),
    };
    let traversal = if name.starts_with(b"target_link_")
        || property.is_some_and(|arg| {
            arg.text
                .strip_prefix(b"INTERFACE_")
                .unwrap_or(&arg.text)
                .starts_with(b"LINK_")
        }) {
        UsageTraversal::Link
    } else {
        UsageTraversal::Compile
    };
    (names, traversal)
}

impl Kind {
    fn expression(kind: ExprKind) -> Option<Self> {
        match kind {
            ExprKind::Target => Some(Self::Target),
            ExprKind::Reference(Variable::Environment) | ExprKind::Generator => None,
            ExprKind::Reference(namespace) => Some(Self::Variable(namespace)),
        }
    }
}

struct Query<'a> {
    host: &'a dyn Host,
    snapshot: &'a Snapshot,
    index: &'a WorkspaceIndex,
    buffers: &'a Buffers,
    spellings: Vec<BString>,
    doc: &'a Document,
    offset: usize,
    encoding: PositionEncoding,
    fresh: bool,
    same_buffer: bool,
    checked_sources: RefCell<BTreeMap<SourceId, bool>>,
}

impl<'a> Query<'a> {
    fn new(
        host: &'a dyn Host,
        snapshot: &'a Snapshot,
        buffers: &'a Buffers,
        context: &SemanticContext<'_>,
    ) -> Option<Self> {
        let uri_path = uri::path(context.uri)?;
        let buffer = buffers.by_uri.get(context.uri)?;
        let path = &buffer.path;
        let doc = &buffer.document;
        if buffer_path(host, &uri_path) != *path
            || doc.version != context.version
            || doc.text != context.text
            || !doc.text.is_char_boundary(context.offset)
        {
            return None;
        }
        let spellings = snapshot.paths.get(path).map_or_else(
            || vec![from_native_cmake(&uri_path)],
            |paths| paths.iter().cloned().collect(),
        );
        let same_buffer = snapshot
            .inputs
            .selected
            .get(path)
            .is_some_and(|buffer| buffer.document.text == doc.text);
        Some(Self {
            host,
            snapshot,
            index: snapshot.result.index.as_ref()?,
            buffers,
            same_buffer,
            spellings,
            doc,
            offset: context.offset,
            encoding: context.encoding,
            fresh: same_buffer && snapshot.fresh(buffers),
            checked_sources: RefCell::default(),
        })
    }

    fn target_sites(&self) -> TargetSites<'_> {
        let facts = &self.snapshot.result.facts;
        let model = &self.snapshot.result.model;
        let mut commands = BTreeMap::<u32, Vec<_>>::new();
        for command in self
            .doc
            .commands
            .iter()
            .filter(|command| lens::is_target(command))
        {
            commands.entry(command.line).or_default().push(command);
        }
        let targets = facts.target_sites.iter().filter_map(|(&id, site)| {
            let target = model.target(id)?;
            Some((site, target.dir, target.name.as_slice()))
        });
        let aliases = facts
            .aliases
            .iter()
            .map(|alias| (&alias.location, alias.dir, alias.name.as_slice()));
        Box::new(targets.chain(aliases).filter_map(move |(site, dir, name)| {
            if !self.spellings.contains(&site.path) || !self.source_matches(site) {
                return None;
            }
            let commands = commands.get(&site.line)?;
            let command = if let Some(range) = site.range {
                commands
                    .iter()
                    .find(|cmd| cmd.span.contains(&(range.start as usize)))?
            } else if let [command] = commands.as_slice() {
                command
            } else {
                return None;
            };
            let argument = command.args.first()?;
            if self.doc.is_unfinished(command)
                || (argument.text != name && !argument.text.contains(&b'$'))
            {
                return None;
            }
            let target = self.index.lookup_target(dir, name)?;
            Some((command.span.start, dir, target))
        }))
    }

    fn package_trace(&self) -> Option<PackageTraceSummary> {
        let root = self.snapshot.result.model.dir(DirId::ROOT);
        package_trace(
            self.host,
            &to_native(&root.binary_dir),
            &to_native(&root.source_dir),
        )
    }

    fn imported_config<'b>(
        &self,
        trace: &'b PackageTraceSummary,
        target: &Target,
    ) -> Option<&'b [u8]> {
        if trace.omitted_calls != 0 {
            return None;
        }
        let identity = |file: &[u8]| file_identity(self.host, &to_native(file));
        let frames: Vec<_> = target.backtrace.frames().collect();
        let site = frames
            .iter()
            .find(|frame| {
                frame
                    .name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(b"find_package"))
            })
            .map(|frame| {
                let path = to_native(&frame.file);
                let name = self.buffers.at(self.host, &path).and_then(|buffer| {
                    let mut commands = buffer.document.commands.iter().filter(|command| {
                        command.line == frame.line && command.lower == b"find_package"
                    });
                    let argument = commands.next()?.args.first()?;
                    (commands.next().is_none()
                        && !argument.text.contains(&b'$')
                        && !argument.text.contains(&b'\\'))
                    .then_some(argument.text.as_slice())
                });
                (identity(&frame.file), u64::from(frame.line), name)
            });
        let stack: BTreeSet<_> = frames.iter().map(|frame| identity(&frame.file)).collect();
        let mut at_site = BTreeMap::new();
        let mut on_stack = BTreeMap::new();
        for call in &trace.calls {
            if call.outcome != PackageOutcome::Found {
                continue;
            }
            let Some(config) = &call.config_file else {
                continue;
            };
            if !to_native(config).is_absolute() {
                continue;
            }
            if let Some((file, line, name)) = &site
                && (!call
                    .call_site
                    .as_ref()
                    .is_some_and(|call| call.line == *line && identity(&call.file) == *file)
                    || name.is_some_and(|name| call.name != name))
            {
                continue;
            }
            let path = identity(config);
            if stack.contains(&path) {
                on_stack.insert(path.clone(), config.as_slice());
            }
            at_site.insert(path, config.as_slice());
        }
        if on_stack.len() == 1 {
            on_stack.into_values().next()
        } else if on_stack.is_empty() && site.is_some() && at_site.len() == 1 {
            at_site.into_values().next()
        } else {
            None
        }
    }

    /// List the targets that are visible in the directories that read this file.
    fn link_targets(&self) -> LinkTargets {
        let mut result = LinkTargets::default();
        let self_name = self
            .doc
            .command_at(self.offset)
            .and_then(|command| command.args.first())
            .map(|arg| arg.text.as_slice());
        let mut seen = BTreeSet::new();
        for dir in self
            .spellings
            .iter()
            .flat_map(|path| self.index.scopes_for_file(path))
        {
            if let Some(name) = self_name.and_then(|name| self.expand(*dir, name)) {
                if let Some(real) = self
                    .index
                    .lookup_target(*dir, &name)
                    .and_then(|target| target.alias_of.as_ref())
                {
                    result.self_names.push(String::from_utf8_lossy(real).into());
                }
                result
                    .self_names
                    .push(String::from_utf8_lossy(&name).into());
            }
            for item in self.index.completions_for_scope(*dir, b"") {
                if result.targets.len() == MAX_LINK_TARGETS {
                    return result;
                }
                if item.kind != CompletionKind::Target {
                    continue;
                }
                let Some(target) = self.index.lookup_target(*dir, item.name) else {
                    continue;
                };
                // A utility target cannot be a link item.
                let kind = target.kind.as_str();
                if !(target.kind.is_library() || kind == "EXECUTABLE") {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(item.name) else {
                    continue;
                };
                if !seen.insert(name) {
                    continue;
                }
                result.targets.push(LinkTarget {
                    name: name.to_owned(),
                    kind,
                    imported: self
                        .snapshot
                        .result
                        .model
                        .target(target.id)
                        .is_some_and(|real| matches!(real.origin, TargetOrigin::Imported(_))),
                    alias_of: target
                        .alias_of
                        .as_ref()
                        .map(|real| String::from_utf8_lossy(real).into_owned()),
                });
            }
        }
        result
    }

    /// Replace `${name}` references with the final values of a directory.
    fn expand(&self, dir: DirId, text: &[u8]) -> Option<Vec<u8>> {
        let mut rest = std::str::from_utf8(text).ok()?;
        let mut result = Vec::new();
        while let Some((head, tail)) = rest.split_once("${") {
            let (name, tail) = tail.split_once('}')?;
            result.extend_from_slice(head.as_bytes());
            result.extend_from_slice(&self.index.lookup_variable(dir, name.as_bytes())?.value);
            if result.len() > MAX_HOVER_BYTES {
                return None;
            }
            rest = tail;
        }
        result.extend_from_slice(rest.as_bytes());
        Some(result)
    }

    fn site(&self, path: &BString) -> Option<SourceLocation> {
        self.same_buffer.then_some(())?;
        Some(SourceLocation {
            path: path.clone(),
            line: u32::try_from(self.doc.lines.line_at(self.offset) + 1).ok()?,
            byte_offset: Some(u32::try_from(self.offset).ok()?),
            source_id: None,
            range: None,
        })
    }

    fn source_matches(&self, site: &SourceLocation) -> bool {
        // Byte offsets refer to raw file bytes, including CRLF line endings.
        let text = self.doc.text.as_bytes();
        if let Some(id) = site.source_id {
            return *self
                .checked_sources
                .borrow_mut()
                .entry(id)
                .or_insert_with(|| {
                    self.index.source(id).is_some_and(|source| {
                        source.path == site.path
                            && source.kind == SourceKind::File
                            && source.text.as_ref() == text
                    })
                })
                && self
                    .index
                    .source(id)
                    .is_some_and(|source| source.path == site.path);
        }
        self.snapshot.matches(&to_native(&site.path), text)
    }

    fn on_path_argument(&self) -> bool {
        self.doc.command_at(self.offset).is_some_and(|command| {
            Arguments::new(command).role(0) == Role::Path
                && command
                    .args
                    .first()
                    .is_some_and(|arg| arg.span.contains(&self.offset))
        })
    }

    fn generator_hover(&self, markdown: bool) -> Option<(&'a str, String)> {
        self.same_buffer.then_some(())?;
        let command = self.doc.command_at(self.offset)?;
        let (index, arg) = command
            .args
            .iter()
            .enumerate()
            .find(|(_, arg)| arg.span.contains(&self.offset))?;
        let span = argument_payload(&self.doc.text, arg)?;
        let payload = self.doc.text.get(span.clone())?;
        let expression = expression::generator_at(payload, self.offset.checked_sub(span.start)?)?;
        let line = self.doc.lines.line_at(span.start + expression.start) + 1;
        let raw = payload.get(expression)?;
        if raw.len() > MAX_HOVER_BYTES / 2 {
            return None;
        }
        let ast = wefti_genex::parse(raw.as_bytes()).ok()?;
        let result = &self.snapshot.result;
        let model = &result.model;
        let configs = result.generation.as_ref().map_or_else(
            || {
                if let Some(generator) = model.generator.filter(|kind| kind.multi_config()) {
                    if let Some(value) = model.definition(DirId::ROOT, b"CMAKE_CONFIGURATION_TYPES")
                    {
                        return list::split(value, list::Empty::Drop)
                            .into_iter()
                            .map(ConfigId)
                            .collect();
                    }
                    return generator
                        .default_configuration_types()
                        .iter()
                        .map(|name| ConfigId((*name).into()))
                        .collect();
                }
                vec![ConfigId(
                    model
                        .definition(DirId::ROOT, b"CMAKE_BUILD_TYPE")
                        .cloned()
                        .unwrap_or_default(),
                )]
            },
            |generation| generation.configs.clone(),
        );
        let (names, traversal) = generator_context(command, index);
        let mut usage = UsageResolver::new(model);
        let objects = result
            .generation
            .as_ref()
            .map(|generation| ObjectPaths::new(&generation.targets));
        let display = |text: &str| {
            if markdown {
                escape_markdown(text)
            } else {
                text.to_owned()
            }
        };
        let mut seen = BTreeSet::new();
        let mut text = code(raw, markdown);
        for path in &self.spellings {
            for &dir in self.index.scopes_for_file(path) {
                if !seen.insert(dir) {
                    continue;
                }
                let mut host = usage.host(dir);
                if let Some(objects) = &objects {
                    host = host.with_object_paths(objects);
                }
                let targets: Vec<_> = if names.is_empty() {
                    vec![(None, None)]
                } else {
                    names
                        .iter()
                        .map(|arg| {
                            let name = arg.text.as_slice();
                            let name = name
                                .strip_prefix(b"${")
                                .and_then(|name| name.strip_suffix(b"}"))
                                .and_then(|name| self.index.lookup_variable(dir, name))
                                .map_or(name, |var| var.value.as_slice());
                            (Some(name), host.find_target(name))
                        })
                        .collect()
                };
                for (name, target) in targets {
                    let name =
                        name.map_or_else(|| "None".to_owned(), |name| display(&preview(name, 160)));
                    text.push_str(&format!(
                        "\n\nTarget: {name}\n\nSource: {}:{line}",
                        display(&preview(path, 320)),
                    ));
                    for config in &configs {
                        let ctx = EvalContext {
                            config: config.clone(),
                            current: target,
                            head: target,
                            traversal,
                            quiet: true,
                            ..EvalContext::default()
                        };
                        let value = match wefti_genex::evaluate(&ast, &ctx, &mut host) {
                            Ok((value, _)) => {
                                if value.is_empty() {
                                    "(empty)".to_owned()
                                } else {
                                    preview(&value, 800)
                                }
                            }
                            Err(error) => format!(
                                "Cannot evaluate. {}",
                                preview(error.to_string().as_bytes(), 800)
                            ),
                        };
                        let config = if config.0.is_empty() {
                            "Default".to_owned()
                        } else {
                            preview(&config.0, 100)
                        };
                        text.push_str(&format!("\n\n{}: {}", display(&config), display(&value)));
                        if text.len() > MAX_HOVER_BYTES - 64 {
                            return Some((raw, preview(text.as_bytes(), MAX_HOVER_BYTES - 64)));
                        }
                    }
                }
            }
        }
        (!seen.is_empty()).then_some((raw, text))
    }

    fn subject(&self) -> Option<(Kind, &'a [u8])> {
        let command = self.doc.command_at(self.offset)?;
        if self.offset <= name_end(command) {
            return Some((Kind::Callable, command.name.as_slice()));
        }
        let (index, arg) = command
            .args
            .iter()
            .enumerate()
            .find(|(_, arg)| arg.span.contains(&self.offset))?;
        let span = argument_payload(&self.doc.text, arg)?;
        let raw = self.doc.text.get(span.clone())?;
        let relative = self.offset.checked_sub(span.start)?;
        if let Some(expr) = expression::expressions(raw)
            .into_iter()
            .find(|expr| expr.span.contains(&relative))
        {
            return Some((Kind::expression(expr.kind)?, raw.get(expr.name)?.as_bytes()));
        }
        if !span.contains(&self.offset) {
            return None;
        }
        let arguments = Arguments::new(command);
        if arguments.keyword(index, arg).is_some() {
            return None;
        }
        match arguments.role(index) {
            Role::Target | Role::TargetDeclaration if expression::target_name(raw) => {
                Some((Kind::Target, raw.as_bytes()))
            }
            Role::CommandDeclaration => Some((Kind::Callable, raw.as_bytes())),
            Role::Variable(Variable::Normal) => {
                Some((Kind::Variable(Variable::Normal), raw.as_bytes()))
            }
            Role::Variable(Variable::Cache) => {
                let name = raw
                    .strip_prefix("CACHE{")
                    .and_then(|name| name.strip_suffix('}'))
                    .unwrap_or(raw);
                Some((Kind::Variable(Variable::Cache), name.as_bytes()))
            }
            _ => None,
        }
    }

    fn bindings(&self, kind: Kind, name: &'a [u8]) -> Vec<Binding<'a>> {
        let mut observed = false;
        let mut bindings = Vec::new();
        for path in &self.spellings {
            let Some(site) = self.site(path) else {
                continue;
            };
            for record in self.index.executed_at(None, &site) {
                let binding = match (kind, &record.symbol) {
                    (
                        Kind::Callable,
                        ExecutedSymbol::Callable {
                            name: actual,
                            definition,
                        },
                    ) if actual.eq_ignore_ascii_case(name) => {
                        Some(definition.as_ref().map(Binding::Callable))
                    }
                    (
                        Kind::Target,
                        ExecutedSymbol::Target {
                            name: actual,
                            definition,
                        },
                    ) if actual.as_slice() == name => {
                        Some(definition.as_ref().map(Binding::Target))
                    }
                    (
                        Kind::Variable(_),
                        ExecutedSymbol::Variable {
                            name: actual,
                            definition,
                        },
                    ) if actual.as_slice() == name => {
                        // The verified cursor syntax supplies the namespace.
                        // An undefined reference still counts as an observation.
                        Some(
                            definition
                                .as_ref()
                                .map(|value| Binding::variable(name, value, ValueAt::WriteSite)),
                        )
                    }
                    _ => None,
                };
                if let Some(binding) = binding
                    && self.source_matches(&record.site)
                {
                    observed = true;
                    bindings.extend(binding);
                }
            }
        }
        // An executed but undefined name also takes precedence over the final state.
        if observed {
            return bindings;
        }
        let mut dirs = self
            .spellings
            .iter()
            .flat_map(|path| self.index.scopes_for_file(path).iter().copied())
            .peekable();
        if dirs.peek().is_none() {
            return Vec::new();
        }
        match kind {
            Kind::Callable => self
                .index
                .lookup_callable(name)
                .map(Binding::Callable)
                .into_iter()
                .collect(),
            Kind::Target => dirs
                .filter_map(|dir| self.index.lookup_target(dir, name).map(Binding::Target))
                .collect(),
            Kind::Variable(Variable::Cache) => self.cache(name).into_iter().collect(),
            Kind::Variable(Variable::Normal) => dirs
                .filter_map(|dir| {
                    self.index.lookup_variable(dir, name).map(|var| {
                        Binding::snapshot_variable(
                            name,
                            var,
                            &self.snapshot.result.model.dir(dir).source_dir,
                        )
                    })
                })
                .collect(),
            Kind::Variable(Variable::Environment) => Vec::new(),
        }
    }

    fn cache(&self, name: &'a [u8]) -> Option<Binding<'a>> {
        let result = &self.snapshot.result;
        let entry = result.model.cache().get(name)?;
        Some(Binding::Variable {
            name,
            value: &entry.value,
            origin: result.facts.cache_sites.get(name),
            cached: true,
            value_at: ValueAt::FinalCache,
        })
    }

    fn file_uri(&self, path: &[u8]) -> Option<String> {
        let path = to_native(path);
        if !path.is_absolute() {
            return None;
        }
        let buffer = self.buffers.at(self.host, &path);
        let disk;
        let text = if let Some(buffer) = buffer {
            buffer.document.text.as_bytes()
        } else {
            disk = read_file(self.host, &path).ok()?;
            &disk
        };
        if self.snapshot.reads.files.contains_key(&path) && !self.snapshot.matches(&path, text) {
            return None;
        }
        Some(buffer.map_or_else(|| uri::file(&path), |buffer| buffer.uri.clone()))
    }

    fn location(&self, site: &SourceLocation) -> Option<SemanticLocation> {
        let path = to_native(&site.path);
        if !path.is_absolute() {
            return None;
        }
        let buffer = self.buffers.at(self.host, &path);
        let owned;
        let disk_lines;
        let (text, lines) = if let Some(buffer) = buffer {
            (buffer.document.text.as_str(), &buffer.document.lines)
        } else {
            owned = read_file(self.host, &path).ok()?;
            let text = std::str::from_utf8(&owned).ok()?;
            disk_lines = Lines::new(text);
            (text, &disk_lines)
        };
        if let Some(id) = site.source_id {
            let source = self.index.source(id)?;
            if source.kind != SourceKind::File
                || source.path != site.path
                || source.text.as_ref() != text.as_bytes()
            {
                return None;
            }
        } else if !self.snapshot.matches(&path, text.as_bytes()) {
            return None;
        }
        let offsets = site
            .range
            .map(|span| (span.start, span.end))
            .or_else(|| site.byte_offset.map(|offset| (offset, offset)));
        let (start, end) = if let Some((start, end)) = offsets {
            let (start, end) = (usize::try_from(start).ok()?, usize::try_from(end).ok()?);
            text.get(start..end)?;
            (
                lines.position(text, start, self.encoding),
                lines.position(text, end, self.encoding),
            )
        } else {
            let line = usize::try_from(site.line.saturating_sub(1)).ok()?;
            lines.start(line)?;
            let position = Position { line, character: 0 };
            (position, position)
        };
        Some(SemanticLocation {
            uri: buffer.map_or_else(|| uri::file(&path), |buffer| buffer.uri.clone()),
            start,
            end,
        })
    }

    fn completion_site(&self) -> Option<(Kind, Range<usize>)> {
        if self
            .doc
            .comments()
            .iter()
            .any(|comment| comment.start <= self.offset && self.offset <= comment.end)
        {
            return None;
        }
        let word = word_at(&self.doc.text, self.offset);
        let Some(command) = self.doc.command_at(self.offset) else {
            let start = self.doc.lines.start(self.doc.lines.line_at(self.offset))?;
            return self
                .doc
                .text
                .get(start..word.start)?
                .trim_start_matches('\u{feff}')
                .trim_ascii()
                .is_empty()
                .then_some((Kind::Callable, word));
        };
        if self.offset <= name_end(command) {
            return Some((Kind::Callable, command.span.start..name_end(command)));
        }
        if !self
            .doc
            .text
            .get(name_end(command)..self.offset)?
            .contains('(')
        {
            return None;
        }
        let index = command
            .args
            .partition_point(|arg| arg.span.end < self.offset);
        let arguments = Arguments::new(command);
        if let Some(arg) = command
            .args
            .get(index)
            .filter(|arg| arg.span.start <= self.offset)
        {
            let span = argument_payload(&self.doc.text, arg)?;
            let relative = self.offset.checked_sub(span.start)?;
            let raw = self.doc.text.get(span.clone())?;
            if let Some(expr) = expression::expressions(raw)
                .into_iter()
                .find(|expr| expr.name.start <= relative && relative <= expr.name.end)
            {
                return Some((
                    Kind::expression(expr.kind)?,
                    span.start + expr.name.start..span.start + expr.name.end,
                ));
            }
            if arguments.keyword(index, arg).is_some() {
                return None;
            }
        }
        (arguments.role(index) == Role::Target).then_some((Kind::Target, word))
    }
}

fn name_end(command: &CommandInvocation) -> usize {
    command.span.start + command.name.len()
}

fn argument_payload(text: &str, arg: &Argument) -> Option<Range<usize>> {
    match arg.kind {
        ArgKind::Unquoted => Some(arg.span.clone()),
        ArgKind::Quoted => {
            let raw = text.as_bytes().get(arg.span.clone())?;
            let (end, closed) = lexical::quoted_end(raw, 0);
            Some(arg.span.start + 1..arg.span.start + end - usize::from(closed))
        }
        ArgKind::Bracket => None,
    }
}

fn word_at(text: &str, offset: usize) -> Range<usize> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.+:".contains(&byte);
    let (before, after) = text.as_bytes().split_at(offset);
    let left = before.iter().rev().take_while(|&&byte| word(byte)).count();
    let right = after.iter().take_while(|&&byte| word(byte)).count();
    offset - left..offset + right
}

fn push_location(locations: &mut Vec<SemanticLocation>, candidate: SemanticLocation) {
    if !locations.iter().any(|prior| {
        prior.uri == candidate.uri && prior.start == candidate.start && prior.end == candidate.end
    }) {
        locations.push(candidate);
    }
}

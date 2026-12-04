//! Synchronous language server and the interface for semantic analysis.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use wefti_host::{Host, discover_cmake_root};
use wefti_json::Value;
use wefti_language_tools::{
    Config, ConfigCache, Finding, FormatStyle, HostWorkspaceReader, LintDependencies, LintLimits,
    ResolvedConfig,
    discovery::{ProjectRootCache, normalize_lexical},
    lint_bytes,
};

use crate::{
    PackageHints,
    analysis::{self, Document},
    catalog::{code_block, code_span, escape_markdown},
    completion::{
        packages::{self, Installed, PackageCache},
        presets, targets,
    },
    features,
    json::{array, get, int, object, string},
    position::{Lines, Position, PositionEncoding, range},
    rpc::{MAX_MESSAGE_BYTES, RequestId, RpcMessage},
    settings::LspSettings,
    uri,
    workspace::{Workspace, WorkspaceCache},
};

#[cfg(all(feature = "eval", feature = "stdio"))]
mod evaluated_stdio;

mod capabilities;
mod editor_views;
mod symbols;
use capabilities::{FORMATTING_METHOD, capabilities};

const MAX_DOCUMENTS: usize = 512;
const MAX_BUFFER_BYTES: usize = MAX_MESSAGE_BYTES;
const MAX_OPEN_BYTES: usize = MAX_BUFFER_BYTES * 4;
const MAX_CHANGES: usize = 1024;
// Limit the estimated bytes that a batch scans or moves.
const MAX_CHANGE_WORK: usize = 2 * 1024 * 1024 * 1024;
const MAX_SYNC_CALLER_REFRESHES: usize = 32;
const WATCH_METHOD: &str = "workspace/didChangeWatchedFiles";
const LINT_WATCH_REGISTRATION_ID: &str = "wefti-watch-lint-includes";
/// Largest number of paths in one dynamic file watch registration.
const MAX_DYNAMIC_WATCHES: usize = 256;

pub(super) struct DynamicWatches {
    registration_id: &'static str,
    request_prefix: &'static str,
    paths: Vec<PathBuf>,
    request: u64,
}

impl DynamicWatches {
    pub(super) const fn new(registration_id: &'static str, request_prefix: &'static str) -> Self {
        Self {
            registration_id,
            request_prefix,
            paths: Vec::new(),
            request: 0,
        }
    }

    /// Replace the registration if the watched paths changed.
    ///
    /// The registration has at most [MAX_DYNAMIC_WATCHES] paths. The
    /// `priority` paths come first, so that the cap never drops them.
    pub(super) fn reconcile(
        &mut self,
        mut priority: Vec<PathBuf>,
        mut paths: Vec<PathBuf>,
        relative: bool,
    ) -> Vec<RpcMessage> {
        priority.sort();
        priority.dedup();
        paths.sort();
        paths.dedup();
        paths.retain(|path| priority.binary_search(path).is_err());
        let (paths, watchers): (Vec<_>, Vec<_>) = priority
            .into_iter()
            .chain(paths)
            .filter_map(|path| {
                let pattern = glob_pattern(&path, relative)?;
                Some((
                    path,
                    object([("globPattern", pattern), ("kind", Value::Int(7))]),
                ))
            })
            .take(MAX_DYNAMIC_WATCHES)
            .unzip();
        if paths == self.paths {
            return Vec::new();
        }
        let mut messages = Vec::new();
        let mut request_id = || {
            self.request += 1;
            RequestId::String(format!("{}{}", self.request_prefix, self.request))
        };
        if !self.paths.is_empty() {
            messages.push(RpcMessage::request(
                request_id(),
                "client/unregisterCapability",
                object([(
                    "unregisterations",
                    Value::Array(vec![object([
                        ("id", Value::string(self.registration_id)),
                        ("method", Value::string(WATCH_METHOD)),
                    ])]),
                )]),
            ));
        }
        if !watchers.is_empty() {
            messages.push(RpcMessage::request(
                request_id(),
                "client/registerCapability",
                object([(
                    "registrations",
                    Value::Array(vec![object([
                        ("id", Value::string(self.registration_id)),
                        ("method", Value::string(WATCH_METHOD)),
                        (
                            "registerOptions",
                            object([("watchers", Value::Array(watchers))]),
                        ),
                    ])]),
                )]),
            ));
        }
        self.paths = paths;
        messages
    }
}

fn glob_pattern(path: &Path, relative: bool) -> Option<Value> {
    let name = path.file_name()?.to_str()?;
    if name == "CMakeLists.txt" || name.ends_with(".cmake") || name == ".wefti.toml" {
        return None;
    }
    let literal = |text: &str| !text.contains(['*', '?', '[', ']', '{', '}', '\\']);
    if relative {
        return literal(name).then(|| {
            object([
                (
                    "baseUri",
                    Value::string(uri::file(path.parent().unwrap_or(path))),
                ),
                ("pattern", Value::string(name)),
            ])
        });
    }
    let path = path.to_str()?.replace('\\', "/");
    literal(&path).then(|| Value::string(path))
}

pub use crate::{
    HoverDoc, SemanticContext, SemanticDefinition, SemanticDiagnostic, SemanticDocument,
    SemanticLocation, SemanticProvider, SemanticResult, SemanticSource, SemanticUpdate,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    New,
    AwaitInitialized,
    Running,
    Shutdown,
    Exited(i32),
}

enum OpenDocument {
    Synced {
        doc: Arc<Document>,
        bytes: Arc<[u8]>,
        show_parse_error: bool,
    },
    Desynced(i64),
}

enum SyncFailure {
    InvalidChange,
    ChangeLimit,
    WorkLimit,
    BufferLimit,
    OpenBufferLimit,
    AwaitingText,
}

impl SyncFailure {
    fn recovery(&self) -> &'static str {
        match self {
            Self::InvalidChange | Self::AwaitingText => {
                "Save the file with full text or reopen it to restore language features."
            }
            Self::ChangeLimit => {
                "The batch exceeds 1024 changes. Save the file with full text or reopen it."
            }
            Self::WorkLimit => {
                "The batch exceeds the edit work limit. Save the file with full text or reopen it."
            }
            Self::BufferLimit => {
                "The file exceeds 16 MiB. Reduce it to the limit before you save it with full text or reopen it."
            }
            Self::OpenBufferLimit => {
                "The open files exceed 64 MiB. Close other files before you save this file with full text or reopen it."
            }
        }
    }
}

impl OpenDocument {
    fn current(&self) -> Option<&Arc<Document>> {
        match self {
            Self::Synced { doc, .. } => Some(doc),
            Self::Desynced(_) => None,
        }
    }

    fn version(&self) -> i64 {
        match self {
            Self::Synced { doc, .. } => doc.version,
            Self::Desynced(version) => *version,
        }
    }

    fn len(&self) -> usize {
        self.current().map_or(0, |doc| doc.text.len())
    }
}

enum Provider<'a> {
    Borrowed(&'a dyn SemanticProvider),
    #[cfg(all(feature = "eval", feature = "stdio"))]
    Shared(Arc<dyn SemanticProvider>),
}

/// Language Server Protocol state for one client. Use [Self::handle] to dispatch messages.
pub struct Server<'a> {
    host: &'a dyn Host,
    semantic: Option<Provider<'a>>,
    state: State,
    encoding: PositionEncoding,
    markdown_hover: bool,
    workspace_roots: Vec<uri::Root>,
    watch_files: bool,
    relative_watch_patterns: bool,
    lint_watches: DynamicWatches,
    #[cfg(all(feature = "eval", feature = "stdio"))]
    disk_watches: evaluated_stdio::DiskWatches,
    versioned_edits: bool,
    /// Register formatting for CMake documents only, after `initialized`.
    register_formatting: bool,
    package_cache: RefCell<PackageCache>,
    bundled_modules: Option<PathBuf>,
    workspace_cache: RefCell<WorkspaceCache>,
    config_cache: RefCell<ConfigCache>,
    root_cache: RefCell<ProjectRootCache>,
    reported_config_errors: RefCell<BTreeSet<String>>,
    pending_warnings: RefCell<Vec<RpcMessage>>,
    lint_deps: RefCell<BTreeMap<String, LintDependencies>>,
    documents: BTreeMap<String, OpenDocument>,
    open_buffers: Arc<BTreeMap<PathBuf, Arc<[u8]>>>,
    open_bytes: usize,
    open_limit_reported: bool,
    settings: LspSettings,
    settings_changed: bool,
    semantic_refresh: bool,
    inlay_refresh: bool,
    lens_refresh: bool,
    show_document: bool,
    pending_show_document: Option<RpcMessage>,
    refresh_requests: u64,
    #[cfg(all(feature = "eval", feature = "stdio"))]
    build_context: Option<crate::build_context::BuildContext>,
}

impl<'a> Server<'a> {
    /// Start a server with lexical analysis and no semantic provider.
    pub fn new(host: &'a dyn Host) -> Self {
        Self {
            host,
            semantic: None,
            state: State::New,
            encoding: PositionEncoding::Utf16,
            markdown_hover: false,
            workspace_roots: Vec::new(),
            watch_files: false,
            relative_watch_patterns: false,
            lint_watches: DynamicWatches::new(LINT_WATCH_REGISTRATION_ID, "wefti-lint-watch-"),
            #[cfg(all(feature = "eval", feature = "stdio"))]
            disk_watches: evaluated_stdio::DiskWatches::default(),
            versioned_edits: false,
            register_formatting: false,
            package_cache: RefCell::default(),
            bundled_modules: None,
            workspace_cache: RefCell::default(),
            config_cache: RefCell::default(),
            root_cache: RefCell::default(),
            reported_config_errors: RefCell::default(),
            pending_warnings: RefCell::default(),
            lint_deps: RefCell::default(),
            documents: BTreeMap::new(),
            open_buffers: Arc::new(BTreeMap::new()),
            open_bytes: 0,
            open_limit_reported: false,
            settings: LspSettings::default(),
            settings_changed: false,
            semantic_refresh: false,
            inlay_refresh: false,
            lens_refresh: false,
            show_document: false,
            pending_show_document: None,
            refresh_requests: 0,
            #[cfg(all(feature = "eval", feature = "stdio"))]
            build_context: None,
        }
    }

    /// Get the client settings from `initializationOptions` and the last configuration change.
    #[must_use]
    pub fn settings(&self) -> &LspSettings {
        &self.settings
    }

    /// Return whether the client settings changed since the last call, and clear the flag.
    pub fn take_settings_changed(&mut self) -> bool {
        std::mem::take(&mut self.settings_changed)
    }

    /// Return whether a URI names a file below a workspace folder.
    #[must_use]
    pub fn is_workspace_uri(&self, uri: &str) -> bool {
        uri::path(uri).is_some_and(|path| self.in_workspace(&path))
    }

    /// Return whether `path` is below a workspace folder after the host
    /// resolves symbolic links in both paths.
    ///
    /// A link inside the workspace that points outside it is not in the
    /// workspace. A path that does not exist yet uses its nearest existing
    /// ancestor.
    fn in_workspace(&self, path: &Path) -> bool {
        let path = self.resolved_path(path);
        self.workspace_roots
            .iter()
            .any(|root| path.starts_with(self.resolved_path(&root.path)))
    }

    /// Resolve the symbolic links in the longest existing ancestor of `path`.
    ///
    /// The components that do not exist stay as they are. If no ancestor
    /// exists, the result is the lexically normalized path.
    fn resolved_path(&self, path: &Path) -> PathBuf {
        let path = normalize_lexical(path);
        let mut missing = Vec::new();
        let mut cursor = path.as_path();
        loop {
            if let Ok(mut resolved) = self.host.canonicalize(cursor) {
                resolved.extend(missing.iter().rev());
                return resolved;
            }
            match (cursor.parent(), cursor.file_name()) {
                (Some(parent), Some(name)) => {
                    missing.push(name);
                    cursor = parent;
                }
                _ => return path.clone(),
            }
        }
    }

    /// Get a `workspace/semanticTokens/refresh` request if the client supports it.
    ///
    /// Call this method after a new snapshot changes the semantic tokens.
    pub fn semantic_tokens_refresh(&mut self) -> Option<RpcMessage> {
        self.refresh_request(self.semantic_refresh, "workspace/semanticTokens/refresh")
    }

    /// Get a refresh request for inlay hints, if the client supports it.
    pub fn inlay_hints_refresh(&mut self) -> Option<RpcMessage> {
        self.refresh_request(self.inlay_refresh, "workspace/inlayHint/refresh")
    }

    /// Get a refresh request for code lenses, if the client supports it.
    pub fn code_lens_refresh(&mut self) -> Option<RpcMessage> {
        self.refresh_request(self.lens_refresh, "workspace/codeLens/refresh")
    }

    fn refresh_request(&mut self, supported: bool, method: &str) -> Option<RpcMessage> {
        (supported && self.state == State::Running)
            .then(|| self.client_request(method, Value::Null))
    }

    fn client_request(&mut self, method: &str, params: Value) -> RpcMessage {
        self.refresh_requests += 1;
        RpcMessage::request(
            RequestId::String(format!("wefti-{method}-{}", self.refresh_requests)),
            method,
            params,
        )
    }

    /// Add a semantic provider to the server.
    pub fn with_semantic_provider(mut self, provider: &'a dyn SemanticProvider) -> Self {
        self.semantic = Some(Provider::Borrowed(provider));
        self
    }

    fn semantic(&self) -> Option<&dyn SemanticProvider> {
        match self.semantic.as_ref()? {
            Provider::Borrowed(provider) => Some(*provider),
            #[cfg(all(feature = "eval", feature = "stdio"))]
            Provider::Shared(provider) => Some(provider.as_ref()),
        }
    }

    /// Return the process status after the client sends `exit`.
    pub fn exit_code(&self) -> Option<i32> {
        match self.state {
            State::Exited(code) => Some(code),
            _ => None,
        }
    }

    /// Process one message and return all outgoing messages in order.
    pub fn handle(&mut self, message: RpcMessage) -> Vec<RpcMessage> {
        let RpcMessage::Call { id, method, params } = message else {
            return Vec::new();
        };
        if self.exit_code().is_some() {
            return Vec::new();
        }
        if let Some(id) = id {
            let response = match self.request(&method, &params) {
                Ok(result) => RpcMessage::Result { id, result },
                Err((code, message)) => RpcMessage::error(id, code, message),
            };
            let mut out = vec![response];
            out.extend(self.pending_show_document.take());
            out.extend(self.drain_pending_warnings());
            out
        } else {
            self.notification(&method, &params).unwrap_or_default()
        }
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Value, (i64, &'static str)> {
        if self.state == State::New {
            if method != "initialize" {
                return Err((-32002, "Server has not been initialized."));
            }
            if !matches!(params, Value::Object(_)) {
                return Err(INVALID_PARAMS);
            }
            self.encoding = get(params, "capabilities")
                .and_then(|caps| get(caps, "general"))
                .and_then(|general| get(general, "positionEncodings"))
                .and_then(array)
                .and_then(|encodings| {
                    encodings
                        .iter()
                        .filter_map(string)
                        .find_map(PositionEncoding::from_name)
                })
                .unwrap_or(PositionEncoding::Utf16);
            self.markdown_hover = get(params, "capabilities")
                .and_then(|caps| get(caps, "textDocument"))
                .and_then(|document| get(document, "hover"))
                .and_then(|hover| get(hover, "contentFormat"))
                .and_then(array)
                .into_iter()
                .flatten()
                .filter_map(string)
                .find(|format| matches!(*format, "markdown" | "plaintext"))
                == Some("markdown");
            let workspace = get(params, "capabilities").and_then(|caps| get(caps, "workspace"));
            self.watch_files = workspace
                .and_then(|caps| get(caps, "didChangeWatchedFiles"))
                .and_then(|caps| get(caps, "dynamicRegistration"))
                == Some(&Value::Bool(true));
            self.relative_watch_patterns = workspace
                .and_then(|caps| get(caps, "didChangeWatchedFiles"))
                .and_then(|caps| get(caps, "relativePatternSupport"))
                == Some(&Value::Bool(true));
            self.versioned_edits = workspace
                .and_then(|caps| get(caps, "workspaceEdit"))
                .and_then(|caps| get(caps, "documentChanges"))
                == Some(&Value::Bool(true));
            self.workspace_roots = workspace_roots(params);
            // A client that also opens JSON presets files asks for this, so that the
            // editor does not offer a CMake formatter for JSON.
            self.register_formatting = get(params, "initializationOptions")
                .and_then(|options| get(options, "listfileFormattingOnly"))
                == Some(&Value::Bool(true))
                && get(params, "capabilities")
                    .and_then(|caps| get(caps, "textDocument"))
                    .and_then(|document| get(document, "formatting"))
                    .and_then(|formatting| get(formatting, "dynamicRegistration"))
                    == Some(&Value::Bool(true));
            let refresh = |feature| {
                workspace
                    .and_then(|caps| get(caps, feature))
                    .and_then(|caps| get(caps, "refreshSupport"))
                    == Some(&Value::Bool(true))
            };
            self.semantic_refresh = refresh("semanticTokens");
            self.inlay_refresh = refresh("inlayHint");
            self.lens_refresh = refresh("codeLens");
            self.show_document = get(params, "capabilities")
                .and_then(|caps| get(caps, "window"))
                .and_then(|caps| get(caps, "showDocument"))
                .and_then(|caps| get(caps, "support"))
                == Some(&Value::Bool(true));
            if let Some(settings) =
                get(params, "initializationOptions").and_then(LspSettings::from_json)
            {
                self.settings = settings;
            }
            self.bundled_modules = discover_cmake_root(self.host, None)
                .1
                .map(|root| root.join("Modules"));
            self.state = State::AwaitInitialized;
            return Ok(capabilities(self.encoding, self.register_formatting));
        }
        if method == "initialize" || self.state == State::Shutdown {
            return Err((-32600, "Request is invalid in the current server state."));
        }
        if method == "shutdown" {
            self.state = State::Shutdown;
            return Ok(Value::Null);
        }
        if self.state != State::Running {
            return Err((-32002, "Server has not received initialized."));
        }
        if let Some(uri) = document_uri(params)
            && let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current)
            && doc.presets
        {
            return self.presets_request(method, params, uri, doc);
        }
        match method {
            "textDocument/documentSymbol" | "textDocument/semanticTokens/full" => {
                let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
                let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
                    return Ok(Value::Null);
                };
                Ok(if method == "textDocument/documentSymbol" {
                    features::symbols(doc, self.encoding)
                } else {
                    let inactive = self.inactive_ranges(uri, doc);
                    analysis::semantic_tokens(doc, self.encoding, &inactive)
                })
            }
            "textDocument/formatting" => {
                let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
                let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
                    return Ok(Value::Null);
                };
                let options = get(params, "options").ok_or(INVALID_PARAMS)?;
                let tab_size = get(options, "tabSize")
                    .and_then(int)
                    .filter(|&size| (1..=32).contains(&size))
                    .ok_or(INVALID_PARAMS)?;
                let insert_spaces = match get(options, "insertSpaces") {
                    Some(Value::Bool(flag)) => *flag,
                    _ => return Err(INVALID_PARAMS),
                };
                let resolved = self.resolve_doc_config(uri);
                let style = FormatStyle::from_config_with_client_fallback(
                    &resolved.config.fmt,
                    tab_size as usize,
                    insert_spaces,
                );
                doc.formatting(self.encoding, &style).ok_or((
                    -32803,
                    "Formatting exceeds the 16 MiB response limit. Format a smaller file.",
                ))
            }
            "textDocument/codeAction" => self.code_actions(params),
            "textDocument/inlayHint" => self.inlay_hints(params),
            "textDocument/codeLens" => self.code_lenses(params),
            "workspace/executeCommand" => self.execute_command(params),
            "wefti/explainTarget" => self.explain_target(params),
            "textDocument/references" | "textDocument/prepareRename" | "textDocument/rename" => {
                self.symbol_request(method, params)
            }
            "textDocument/hover" | "textDocument/definition" | "textDocument/completion" => {
                let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
                let position = get(params, "position")
                    .and_then(Position::parse)
                    .ok_or(INVALID_PARAMS)?;
                let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
                    return Ok(Value::Null);
                };
                let offset = doc
                    .lines
                    .offset(&doc.text, position, self.encoding)
                    .ok_or(INVALID_PARAMS)?;
                let context = SemanticContext {
                    uri,
                    text: &doc.text,
                    version: doc.version,
                    position,
                    offset,
                    encoding: self.encoding,
                };
                Ok(match method {
                    "textDocument/hover" => self.hover(doc, &context),
                    "textDocument/definition" => self.definition(doc, &context),
                    _ => self.completion(doc, &context),
                })
            }
            _ => Err((-32601, "Method not found.")),
        }
    }

    /// Answer a request for a presets file. Only completion has results.
    fn presets_request(
        &self,
        method: &str,
        params: &Value,
        uri: &str,
        doc: &Document,
    ) -> Result<Value, (i64, &'static str)> {
        match method {
            "textDocument/completion" => {
                let position = get(params, "position")
                    .and_then(Position::parse)
                    .ok_or(INVALID_PARAMS)?;
                let offset = doc
                    .lines
                    .offset(&doc.text, position, self.encoding)
                    .ok_or(INVALID_PARAMS)?;
                let files = presets::Files {
                    host: self.host,
                    open: &self.open_buffers,
                };
                Ok(presets::completion(
                    &files,
                    uri,
                    &doc.text,
                    &doc.lines,
                    offset,
                    self.encoding,
                ))
            }
            "textDocument/codeAction" | "textDocument/codeLens" => Ok(Value::Array(Vec::new())),
            "textDocument/inlayHint" => self.inlay_hints(params),
            "textDocument/documentSymbol"
            | "textDocument/semanticTokens/full"
            | "textDocument/formatting"
            | "textDocument/references"
            | "textDocument/prepareRename"
            | "textDocument/rename"
            | "textDocument/hover"
            | "textDocument/definition" => Ok(Value::Null),
            _ => Err((-32601, "Method not found.")),
        }
    }

    fn completion(&self, doc: &Document, context: &SemanticContext<'_>) -> Value {
        // A link item combines listfile and evaluated targets, so that the
        // keywords stay and the configured target is not in the list.
        let link_item = targets::link_item(doc, context.offset).is_some();
        if !link_item
            && let Some(result) = self
                .semantic()
                .and_then(|provider| provider.completions(context))
                .filter(|result| self.current_result(result, context.uri, doc.version))
        {
            return features::completion_items(result.value);
        }
        features::completion(
            doc,
            &features::Sources {
                workspace: &|| self.workspace(context.uri),
                packages: &|| self.installed_packages(context.uri),
                modules: self.bundled_modules.as_deref(),
                link_targets: &|| {
                    self.semantic()
                        .and_then(|provider| provider.link_targets(context))
                },
            },
            context.offset,
            self.encoding,
        )
    }

    /// Get the installed config packages for the project of a document.
    fn installed_packages(&self, uri: &str) -> Arc<Installed> {
        let mut hints = self
            .semantic()
            .map_or_else(PackageHints::default, SemanticProvider::package_hints);
        if let Some(build_dir) = self.package_build_dir(uri) {
            packages::read_cache_hints(self.host, &build_dir, &mut hints);
        }
        let inputs = packages::search_inputs(self.host, &hints);
        self.package_cache.borrow_mut().installed(self.host, inputs)
    }

    fn package_build_dir(&self, uri: &str) -> Option<PathBuf> {
        self.build_paths(uri).map(|(_, build)| build)
    }

    fn notification(&mut self, method: &str, params: &Value) -> Option<Vec<RpcMessage>> {
        if method == "exit" {
            self.state = State::Exited(i32::from(self.state != State::Shutdown));
            return None;
        }
        if self.state == State::AwaitInitialized && method == "initialized" {
            self.state = State::Running;
            let messages: Vec<_> = self
                .watch_files
                .then(register_watchers)
                .into_iter()
                .chain(self.register_formatting.then(register_formatting))
                .collect();
            return (!messages.is_empty()).then_some(messages);
        }
        if self.state != State::Running {
            return None;
        }
        match method {
            "textDocument/didOpen" => {
                let doc = get(params, "textDocument")?;
                let uri = get(doc, "uri").and_then(string)?;
                let version = get(doc, "version").and_then(int)?;
                let text = get(doc, "text").and_then(string)?;
                if uri.is_empty() || uri.len() > 8192 {
                    return None;
                }
                match self.documents.get(uri) {
                    Some(OpenDocument::Synced { .. }) => return None,
                    None if self.documents.len() >= MAX_DOCUMENTS => {
                        if std::mem::replace(&mut self.open_limit_reported, true) {
                            return None;
                        }
                        return Some(vec![show_warning(format!(
                            "wefti supports up to {MAX_DOCUMENTS} open files. Close other files, then reopen this file."
                        ))]);
                    }
                    _ => {}
                }
                Some(self.accept_text(uri, Ok(text.to_owned()), version, true))
            }
            "textDocument/didChange" => {
                let uri = document_uri(params)?;
                let doc = self.documents.get(uri)?;
                let Some(version) = get(get(params, "textDocument")?, "version").and_then(int)
                else {
                    return Some(self.desync(uri, doc.version(), SyncFailure::InvalidChange));
                };
                if version <= doc.version() {
                    return None;
                }
                let changes = get(params, "contentChanges").and_then(array);
                let full_text = changes.is_some_and(|changes| {
                    changes.iter().any(|change| get(change, "range").is_none())
                });
                let text = changes
                    .ok_or(SyncFailure::InvalidChange)
                    .and_then(|changes| self.apply_changes(doc, changes));
                Some(self.accept_text(uri, text, version, full_text))
            }
            "textDocument/didSave" => {
                let uri = document_uri(params)?;
                let doc = self.documents.get_mut(uri)?;
                if let Some(text) = get(params, "text") {
                    let text = string(text)
                        .map(str::to_owned)
                        .ok_or(SyncFailure::InvalidChange);
                    let version = doc.version();
                    Some(self.accept_text(uri, text, version, true))
                } else {
                    if let OpenDocument::Synced {
                        show_parse_error, ..
                    } = doc
                    {
                        *show_parse_error = true;
                    }
                    let mut messages = vec![self.publish(uri)];
                    messages.extend(self.reconcile_lint_watches());
                    messages.extend(self.drain_pending_warnings());
                    Some(messages)
                }
            }
            "textDocument/didClose" => {
                let uri = document_uri(params)?;
                let doc = self.documents.remove(uri)?;
                self.open_bytes -= doc.len();
                self.rebuild_open_buffers();
                self.workspace_cache.get_mut().invalidate_documents();
                self.lint_deps.borrow_mut().remove(uri);
                if doc.current().is_some()
                    && let Some(provider) = self.semantic()
                {
                    provider.update(SemanticUpdate::Closed { uri });
                }
                let mut messages = vec![self.publish(uri)];
                if let Some(path) = uri::path(uri) {
                    for caller in self
                        .affected_callers_for_file(&path, Some(uri))
                        .into_iter()
                        .take(MAX_SYNC_CALLER_REFRESHES)
                    {
                        messages.push(self.publish(&caller));
                    }
                }
                messages.extend(self.reconcile_lint_watches());
                messages.extend(self.drain_pending_warnings());
                Some(messages)
            }
            "workspace/didChangeWatchedFiles" => {
                let changes: Vec<PathBuf> = get(params, "changes")
                    .and_then(array)?
                    .iter()
                    .take(4096)
                    .filter_map(|change| get(change, "uri").and_then(string).and_then(uri::path))
                    .collect();
                self.package_cache.get_mut().clear();
                let refresh_lenses = self.lens_refresh
                    && changes.iter().any(|path| {
                        path.ends_with(features::definition::PACKAGE_TRACE)
                            || path.file_name().is_some_and(|name| {
                                matches!(
                                    name.to_str(),
                                    Some(
                                        "CMakeCache.txt"
                                            | "CMakePresets.json"
                                            | "CMakeUserPresets.json"
                                            | ".wefti.toml"
                                    )
                                )
                            })
                    });
                let mut affected_uris = BTreeSet::new();
                for path in changes {
                    self.workspace_cache
                        .get_mut()
                        .invalidate_file(self.host, &path);
                    self.root_cache.borrow_mut().clear();
                    let is_config = path
                        .file_name()
                        .is_some_and(|name| name == wefti_language_tools::config::CONFIG_FILE_NAME);
                    if is_config {
                        self.config_cache.borrow_mut().clear();
                        self.reported_config_errors.borrow_mut().clear();
                        affected_uris.extend(self.affected_docs_for_config(&path));
                    } else {
                        affected_uris.extend(self.affected_callers_for_file(&path, None));
                    }
                }
                let mut messages: Vec<RpcMessage> = affected_uris
                    .into_iter()
                    .take(MAX_SYNC_CALLER_REFRESHES)
                    .map(|uri| self.publish(&uri))
                    .collect();
                messages.extend(self.reconcile_lint_watches());
                if refresh_lenses {
                    messages.extend(self.code_lens_refresh());
                }
                messages.extend(self.drain_pending_warnings());
                if messages.is_empty() {
                    None
                } else {
                    Some(messages)
                }
            }
            "workspace/didChangeConfiguration" => {
                let settings = get(params, "settings").and_then(LspSettings::from_json)?;
                if settings == self.settings {
                    return None;
                }
                self.settings = settings;
                self.settings_changed = true;
                self.package_cache.get_mut().clear();
                let uris: Vec<String> = self.documents.keys().cloned().collect();
                let mut messages: Vec<RpcMessage> = uris
                    .iter()
                    .filter_map(|uri| self.refresh_diagnostics(uri))
                    .collect();
                messages.extend(self.semantic_tokens_refresh());
                messages.extend(self.code_lens_refresh());
                messages.extend(self.reconcile_lint_watches());
                messages.extend(self.drain_pending_warnings());
                Some(messages)
            }
            "$/cancelRequest" => {
                // Each synchronous request is complete before this notification arrives.
                None
            }
            _ => None,
        }
    }

    fn desync(&mut self, uri: &str, version: i64, failure: SyncFailure) -> Vec<RpcMessage> {
        let previous = self
            .documents
            .insert(uri.to_owned(), OpenDocument::Desynced(version));
        self.open_bytes -= previous.as_ref().map_or(0, OpenDocument::len);
        self.rebuild_open_buffers();
        self.workspace_cache.get_mut().invalidate_documents();
        let was_synced = matches!(previous, Some(OpenDocument::Synced { .. }));
        if was_synced && let Some(provider) = self.semantic() {
            provider.update(SemanticUpdate::Closed { uri });
        }
        let mut messages = vec![self.publish(uri)];
        if was_synced && let Some(path) = uri::path(uri) {
            for caller in self
                .affected_callers_for_file(&path, Some(uri))
                .into_iter()
                .take(MAX_SYNC_CALLER_REFRESHES)
            {
                messages.push(self.publish(&caller));
            }
        }
        messages.extend(self.reconcile_lint_watches());
        messages.extend(self.drain_pending_warnings());
        if !matches!(previous, Some(OpenDocument::Desynced(_))) {
            messages.push(show_warning(format!(
                "wefti lost synchronization with {uri}. {}",
                failure.recovery()
            )));
        }
        messages
    }

    fn apply_changes(&self, doc: &OpenDocument, changes: &[Value]) -> Result<String, SyncFailure> {
        if changes.is_empty() {
            return Err(SyncFailure::InvalidChange);
        }
        if changes.len() > MAX_CHANGES {
            return Err(SyncFailure::ChangeLimit);
        }
        let other_bytes = self.open_bytes - doc.len();
        let (mut text, mut lines, changes) = if let Some(full) = changes
            .iter()
            .rposition(|change| get(change, "range").is_none())
        {
            let (change, tail) = changes
                .get(full..)
                .and_then(<[Value]>::split_first)
                .ok_or(SyncFailure::InvalidChange)?;
            let replacement = change_text(change)?;
            check_buffer_size(replacement.len(), other_bytes)?;
            if tail.is_empty() {
                return Ok(replacement.to_owned());
            }
            (replacement.to_owned(), Lines::new(replacement), tail)
        } else {
            let doc = doc.current().ok_or(SyncFailure::AwaitingText)?;
            (doc.text.clone(), doc.lines.clone(), changes)
        };
        let mut work_left = MAX_CHANGE_WORK;
        for change in changes {
            let replacement = change_text(change)?;
            let span = get(change, "range").ok_or(SyncFailure::InvalidChange)?;
            let start = edit_position(span, "start")?;
            let end = edit_position(span, "end")?;
            if (end.line, end.character) < (start.line, start.character) {
                return Err(SyncFailure::InvalidChange);
            }
            let start = self.edit_offset(&lines, &text, start, &mut work_left)?;
            let end = self.edit_offset(&lines, &text, end, &mut work_left)?;
            check_buffer_size(text.len() - (end - start) + replacement.len(), other_bytes)?;
            if !lines.replace(&mut text, start..end, replacement, &mut work_left) {
                return Err(SyncFailure::WorkLimit);
            }
        }
        Ok(text)
    }

    fn edit_offset(
        &self,
        lines: &Lines,
        text: &str,
        position: Position,
        work_left: &mut usize,
    ) -> Result<usize, SyncFailure> {
        let offset = lines
            .edit_offset(text, position, self.encoding)
            .ok_or(SyncFailure::InvalidChange)?;
        if self.encoding != PositionEncoding::Utf8 {
            let start = lines
                .start(position.line)
                .ok_or(SyncFailure::InvalidChange)?;
            *work_left = work_left
                .checked_sub(offset - start)
                .ok_or(SyncFailure::WorkLimit)?;
        }
        Ok(offset)
    }

    fn accept_text(
        &mut self,
        uri: &str,
        text: Result<String, SyncFailure>,
        version: i64,
        show_parse_error: bool,
    ) -> Vec<RpcMessage> {
        match text.and_then(|text| self.replace(uri, text, version, show_parse_error)) {
            Ok(()) => {
                // Prioritize publishing the edited document first, then refresh a bounded
                // batch of affected open callers synchronously.
                let mut messages = vec![self.publish(uri)];
                if let Some(path) = uri::path(uri) {
                    for caller in self
                        .affected_callers_for_file(&path, Some(uri))
                        .into_iter()
                        .take(MAX_SYNC_CALLER_REFRESHES)
                    {
                        messages.push(self.publish(&caller));
                    }
                }
                messages.extend(self.reconcile_lint_watches());
                messages.extend(self.drain_pending_warnings());
                messages
            }
            Err(failure) => self.desync(uri, version, failure),
        }
    }

    fn drain_pending_warnings(&self) -> Vec<RpcMessage> {
        std::mem::take(&mut *self.pending_warnings.borrow_mut())
    }

    fn rebuild_open_buffers(&mut self) {
        let mut snapshot = BTreeMap::new();
        for (open_uri, open_doc) in &self.documents {
            if let OpenDocument::Synced { bytes, .. } = open_doc
                && let Some(open_path) = uri::path(open_uri)
            {
                snapshot.insert(normalize_lexical(&open_path), Arc::clone(bytes));
            }
        }
        self.open_buffers = Arc::new(snapshot);
    }

    fn reconcile_lint_watches(&mut self) -> Vec<RpcMessage> {
        if !self.watch_files || self.state != State::Running {
            return Vec::new();
        }
        let paths: Vec<PathBuf> = self
            .lint_deps
            .borrow()
            .values()
            .flat_map(|deps| deps.consumed_files.iter().cloned())
            .collect();
        let artifacts = self.package_trace_watch_paths();
        self.lint_watches
            .reconcile(artifacts, paths, self.relative_watch_patterns)
    }

    fn replace(
        &mut self,
        uri: &str,
        text: String,
        version: i64,
        show_parse_error: bool,
    ) -> Result<(), SyncFailure> {
        let old_len = self.documents.get(uri).map_or(0, OpenDocument::len);
        let other_bytes = self.open_bytes - old_len;
        check_buffer_size(text.len(), other_bytes)?;
        self.open_bytes = other_bytes + text.len();
        let bytes: Arc<[u8]> = Arc::from(text.as_bytes());
        let doc = Arc::new(Document::for_uri(text, version, uri));
        if !doc.presets
            && let Some(provider) = self.semantic()
        {
            provider.update(SemanticUpdate::Changed {
                uri,
                text: &doc.text,
                version,
            });
        }
        self.documents.insert(
            uri.to_owned(),
            OpenDocument::Synced {
                doc,
                bytes: Arc::clone(&bytes),
                show_parse_error,
            },
        );
        if let Some(path) = uri::path(uri) {
            Arc::make_mut(&mut self.open_buffers).insert(normalize_lexical(&path), bytes);
        }
        self.workspace_cache.get_mut().invalidate_documents();
        Ok(())
    }

    /// Publish updated diagnostics for an open document after a snapshot becomes available.
    ///
    /// A caller can use this method when its semantic worker finishes.
    pub fn refresh_diagnostics(&self, uri: &str) -> Option<RpcMessage> {
        self.documents.get(uri)?.current()?;
        Some(self.publish(uri))
    }

    fn publish(&self, uri: &str) -> RpcMessage {
        let mut params = vec![("uri", Value::string(uri))];
        let mut diagnostics = Vec::new();
        if let Some(doc) = self.documents.get(uri) {
            params.push(("version", Value::Int(doc.version())));
            if let OpenDocument::Synced {
                doc,
                show_parse_error,
                ..
            } = doc
                && !doc.presets
            {
                let semantic = self.semantic_diagnostics(&self.semantic_document(uri, doc));
                let lint_findings = self.lint_document(uri, doc);
                diagnostics =
                    doc.diagnostics(self.encoding, *show_parse_error, &semantic, &lint_findings);
                let inactive = self.inactive_ranges(uri, doc);
                diagnostics.extend(doc.inactive_diagnostics(&inactive, self.encoding));
            } else {
                self.lint_deps.borrow_mut().remove(uri);
            }
        } else {
            self.lint_deps.borrow_mut().remove(uri);
        }
        params.push(("diagnostics", Value::Array(diagnostics)));
        RpcMessage::notification("textDocument/publishDiagnostics", object(params))
    }

    fn root_for_path(&self, path: &Path) -> Option<PathBuf> {
        let matched = self
            .workspace_roots
            .iter()
            .map(|r| &r.path)
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned();
        matched.or_else(|| {
            let parent = path.parent().unwrap_or(path);
            let cwd = self.host.initial_cwd();
            Some(self.root_cache.borrow_mut().infer(self.host, parent, &cwd))
        })
    }

    fn resolve_doc_config(&self, uri: &str) -> ResolvedConfig {
        let Some(path) = uri::path(uri) else {
            return ResolvedConfig {
                config: Config::default(),
                config_path: None,
                checked_dirs: Vec::new(),
            };
        };
        let dir = path.parent().unwrap_or(&path);
        let boundary = self.root_for_path(&path);
        match self
            .config_cache
            .borrow_mut()
            .resolve(self.host, dir, boundary.as_deref())
        {
            Ok(resolved) => resolved,
            Err(err) => {
                let message =
                    format!("Failed to parse .wefti.toml; falling back to default settings: {err}");
                if self
                    .reported_config_errors
                    .borrow_mut()
                    .insert(message.clone())
                {
                    self.pending_warnings
                        .borrow_mut()
                        .push(show_warning(message));
                }
                // Track checked ancestor directories even when a config file fails to parse so
                // fixing it republishes diagnostics immediately.
                let mut checked_dirs = Vec::new();
                let mut cur = Some(dir);
                let mut depth = 0usize;
                while let Some(d) = cur {
                    if depth >= 64 {
                        break;
                    }
                    depth += 1;
                    checked_dirs.push(d.to_owned());
                    if boundary.as_deref() == Some(d) {
                        break;
                    }
                    cur = d.parent();
                    if let Some(next) = cur
                        && let Some(root) = boundary.as_deref()
                        && !next.starts_with(root)
                    {
                        break;
                    }
                }
                ResolvedConfig {
                    config: Config::default(),
                    config_path: None,
                    checked_dirs,
                }
            }
        }
    }

    fn lint_document(&self, uri: &str, doc: &Document) -> Vec<Finding> {
        let path = uri::path(uri).unwrap_or_else(|| PathBuf::from(uri));
        let root = self.root_for_path(&path);
        let resolved = self.resolve_doc_config(uri);

        let mut readable_roots: Vec<PathBuf> = self
            .workspace_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        if let Some(root_dir) = &root
            && !readable_roots.contains(root_dir)
        {
            readable_roots.push(root_dir.clone());
        }

        let mut reader =
            HostWorkspaceReader::new(self.host, readable_roots, self.bundled_modules.clone());
        reader.set_open_buffers(Arc::clone(&self.open_buffers));

        let mut deps = LintDependencies {
            included_files: BTreeSet::new(),
            consumed_files: BTreeSet::new(),
            incomplete: false,
            config_dirs: resolved
                .checked_dirs
                .into_iter()
                .map(|d| normalize_lexical(&d))
                .collect(),
            config_file: resolved.config_path.map(|p| normalize_lexical(&p)),
        };

        let analysis_text = doc.analysis_text();
        let findings = match lint_bytes(
            &path,
            analysis_text.as_bytes(),
            &resolved.config.lint,
            &LintLimits::default(),
            &reader,
            root.as_deref(),
        ) {
            Ok(result) => {
                deps.included_files = result.dependencies.included_files;
                deps.consumed_files = result.dependencies.consumed_files;
                deps.incomplete = result.dependencies.incomplete;
                result.findings
            }
            Err(_) => Vec::new(),
        };

        self.lint_deps.borrow_mut().insert(uri.to_owned(), deps);
        findings
    }

    fn affected_callers_for_file(
        &self,
        changed_path: &Path,
        exclude_uri: Option<&str>,
    ) -> Vec<String> {
        let norm = normalize_lexical(changed_path);
        let canonical = self.host.canonicalize(&norm).ok();
        let deps = self.lint_deps.borrow();
        let mut affected = Vec::new();
        for (uri, doc_deps) in deps.iter() {
            if exclude_uri == Some(uri.as_str()) {
                continue;
            }
            if !self
                .documents
                .get(uri)
                .is_some_and(|doc| doc.current().is_some())
            {
                continue;
            }
            let matches_include = doc_deps.incomplete
                || doc_deps.included_files.iter().any(|inc| {
                    inc == &norm
                        || canonical.as_ref().is_some_and(|c| inc == c)
                        || canonical
                            .as_ref()
                            .is_some_and(|c| self.host.canonicalize(inc).ok().as_ref() == Some(c))
                });
            if matches_include {
                affected.push(uri.clone());
            }
        }
        affected
    }

    fn affected_docs_for_config(&self, config_path: &Path) -> Vec<String> {
        let norm_cfg = normalize_lexical(config_path);
        let cfg_dir = norm_cfg.parent().map(normalize_lexical);
        let canonical_dir = cfg_dir
            .as_deref()
            .and_then(|d| self.host.canonicalize(d).ok());
        let deps = self.lint_deps.borrow();
        let mut affected = Vec::new();
        for (uri, doc_deps) in deps.iter() {
            if !self
                .documents
                .get(uri)
                .is_some_and(|doc| doc.current().is_some())
            {
                continue;
            }
            let same_file = doc_deps.config_file.as_ref() == Some(&norm_cfg);
            let in_checked_dir = cfg_dir.as_ref().is_some_and(|dir| {
                doc_deps.config_dirs.iter().any(|checked| {
                    checked == dir
                        || canonical_dir.as_ref().is_some_and(|c| checked == c)
                        || canonical_dir.as_ref().is_some_and(|c| {
                            self.host.canonicalize(checked).ok().as_ref() == Some(c)
                        })
                })
            });
            if same_file || in_checked_dir {
                affected.push(uri.clone());
            }
        }
        affected
    }

    fn semantic_document<'b>(&self, uri: &'b str, doc: &'b Document) -> SemanticDocument<'b> {
        SemanticDocument {
            uri,
            text: &doc.text,
            version: doc.version,
            encoding: self.encoding,
        }
    }

    fn semantic_diagnostics(&self, document: &SemanticDocument<'_>) -> Vec<SemanticDiagnostic> {
        self.semantic()
            .and_then(|provider| provider.diagnostics(document))
            .filter(|result| self.current_result(result, document.uri, document.version))
            .map_or_else(Vec::new, |result| result.value)
    }

    fn inlay_hints(&self, params: &Value) -> Result<Value, (i64, &'static str)> {
        let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
        let endpoints = features::inlay::endpoints(params).ok_or(INVALID_PARAMS)?;
        let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
            return Ok(Value::Array(Vec::new()));
        };
        let range =
            features::inlay::byte_range(doc, endpoints, self.encoding).ok_or(INVALID_PARAMS)?;
        let value = (!doc.presets)
            .then(|| {
                self.semantic()?
                    .inlay_hints(&self.semantic_document(uri, doc), range.clone())
                    .filter(|result| self.current_result(result, uri, doc.version))
            })
            .flatten()
            .map_or_else(Vec::new, |result| result.value);
        Ok(features::inlay::render(doc, value, range, self.encoding))
    }

    fn code_actions(&self, params: &Value) -> Result<Value, (i64, &'static str)> {
        let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
        let span = get(params, "range").ok_or(INVALID_PARAMS)?;
        let start = edit_position(span, "start").map_err(|_| INVALID_PARAMS)?;
        let end = edit_position(span, "end").map_err(|_| INVALID_PARAMS)?;
        if (start.line, start.character) > (end.line, end.character) {
            return Err(INVALID_PARAMS);
        }
        let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
            return Ok(Value::Array(Vec::new()));
        };
        let document = self.semantic_document(uri, doc);
        let only = get(params, "context")
            .and_then(|context| get(context, "only"))
            .and_then(array);
        let allows = |kind: &str| {
            only.is_none_or(|only| {
                only.iter().filter_map(string).any(|prefix| {
                    kind == prefix
                        || kind
                            .strip_prefix(prefix)
                            .is_some_and(|tail| tail.starts_with('.'))
                })
            })
        };
        let selection: Range<Position> = start..end;
        let mut actions = if allows("quickfix") {
            let mut actions = doc.quick_fixes(
                uri,
                selection.clone(),
                self.encoding,
                self.versioned_edits,
                &self.semantic_diagnostics(&document),
                |uri, version| {
                    let doc = self.documents.get(uri)?.current()?;
                    (doc.version == version).then_some(doc.as_ref())
                },
            );
            let findings = self.lint_document(uri, doc);
            actions.extend(
                doc.lint_quick_fixes(
                    uri,
                    selection.clone(),
                    self.encoding,
                    self.versioned_edits,
                    &findings,
                )
                .into_iter()
                .take(256usize.saturating_sub(actions.len())),
            );
            actions
        } else {
            Vec::new()
        };
        if let Some(result) = self
            .semantic()
            .and_then(|provider| provider.code_actions(&document, selection))
            .filter(|result| self.current_result(result, uri, doc.version))
        {
            actions.extend(
                result
                    .value
                    .into_iter()
                    .filter(|action| {
                        get(action, "kind")
                            .and_then(string)
                            .map_or(only.is_none(), allows)
                    })
                    .take(256 - actions.len()),
            );
        }
        Ok(Value::Array(actions))
    }

    fn hover(&self, doc: &Document, context: &SemanticContext<'_>) -> Value {
        if let Some(provider) = self.semantic() {
            let content = match provider.hover_doc(context) {
                Some(result)
                    if result.version <= context.version
                        && self.same_uri(&result.uri, context.uri) =>
                {
                    Some((
                        render_hover_doc(result.value, self.markdown_hover),
                        Some(result.version),
                    ))
                }
                Some(_) => None,
                None => provider.hover_with_version(context).map(|(text, version)| {
                    (
                        if self.markdown_hover {
                            escape_markdown(&text)
                        } else {
                            text
                        },
                        version,
                    )
                }),
            };
            if let Some((text, version)) = content
                && version.is_none_or(|version| version <= context.version)
            {
                let text = if let Some(version) =
                    version.filter(|&version| version < context.version)
                {
                    format!("Provisional. This result uses document version {version}.\n\n{text}")
                } else {
                    text
                };
                return object([(
                    "contents",
                    object([
                        (
                            "kind",
                            Value::string(if self.markdown_hover {
                                "markdown"
                            } else {
                                "plaintext"
                            }),
                        ),
                        ("value", Value::string(text)),
                    ]),
                )]);
            }
        }
        features::hover(
            doc,
            context.uri,
            || self.workspace(context.uri),
            context.offset,
            self.encoding,
            self.markdown_hover,
        )
    }

    fn definition(&self, doc: &Document, context: &SemanticContext<'_>) -> Value {
        if let Some(provider) = self.semantic() {
            if let Some(result) = provider
                .definitions_result(context)
                .filter(|result| self.current_result(result, context.uri, doc.version))
            {
                let mut targets: Vec<Value> = Vec::new();
                for definition in &result.value {
                    if let Some(target) = self
                        .semantic_location(&definition.location, Some(definition.target_version))
                        && !targets.contains(&target)
                    {
                        targets.push(target);
                    }
                }
                if targets.len() > 1 {
                    return Value::Array(targets);
                }
                if let Some(target) = targets.pop() {
                    return target;
                }
            }
            let target = match provider.definition_result(context) {
                Some(result) if self.current_result(&result, context.uri, doc.version) => {
                    let definition = result.value;
                    self.semantic_location(&definition.location, Some(definition.target_version))
                }
                Some(_) => None,
                None => provider
                    .definition(context)
                    .and_then(|location| self.semantic_location(&location, None)),
            };
            if let Some(target) = target {
                return target;
            }
        }
        if let Some(recorded) = self.recorded_package_definition(doc, context.uri, context.offset) {
            return recorded;
        }
        let lexical = features::definition(
            doc,
            context.uri,
            || self.workspace(context.uri),
            context.offset,
            self.encoding,
        );
        if lexical != Value::Null {
            return lexical;
        }
        self.supplemental_definition(doc, context.uri, context.offset)
    }

    fn semantic_location(
        &self,
        target: &SemanticLocation,
        version: Option<Option<i64>>,
    ) -> Option<Value> {
        let open = self.documents.get_key_value(&target.uri).or_else(|| {
            self.documents
                .iter()
                .find(|(uri, _)| self.same_uri(uri, &target.uri))
        });
        let uri = if let Some((uri, doc)) = open {
            let doc = doc.current()?;
            if version.is_some_and(|version| version != Some(doc.version)) {
                return None;
            }
            uri.clone()
        } else {
            if matches!(version, Some(Some(_))) {
                return None;
            }
            uri::path(&target.uri).map_or_else(
                || target.uri.clone(),
                |path| uri::client_file(&path, &self.workspace_roots),
            )
        };
        Some(features::location(&uri, range(target.start, target.end)))
    }

    fn same_uri(&self, left: &str, right: &str) -> bool {
        if left == right {
            return true;
        }
        let (Some(left), Some(right)) = (uri::path(left), uri::path(right)) else {
            return false;
        };
        uri::file(&left) == uri::file(&right)
            || self.host.canonicalize(&left).ok().is_some_and(|left| {
                self.host
                    .canonicalize(&right)
                    .is_ok_and(|right| left == right)
            })
    }

    fn current_result<T>(&self, result: &SemanticResult<T>, uri: &str, version: i64) -> bool {
        result.version == version && self.same_uri(&result.uri, uri)
    }

    fn workspace(&self, current: &str) -> Workspace {
        self.workspace_cache.borrow_mut().workspace(
            self.host,
            current,
            &self.workspace_roots,
            self.bundled_modules.as_deref(),
            self.documents
                .iter()
                .map(|(uri, doc)| (uri.as_str(), doc.current())),
        )
    }
}

const INVALID_PARAMS: (i64, &str) = (-32602, "Invalid method parameters.");

fn document_uri(params: &Value) -> Option<&str> {
    string(get(get(params, "textDocument")?, "uri")?)
}

fn workspace_roots(params: &Value) -> Vec<uri::Root> {
    let mut roots: Vec<_> = get(params, "workspaceFolders")
        .and_then(array)
        .into_iter()
        .flatten()
        .filter_map(|folder| get(folder, "uri").and_then(string).and_then(uri::Root::new))
        .take(MAX_DOCUMENTS)
        .collect();
    if roots.is_empty() {
        roots.extend(
            get(params, "rootUri")
                .and_then(string)
                .and_then(uri::Root::new),
        );
    }
    roots
}

fn show_warning(message: String) -> RpcMessage {
    RpcMessage::notification(
        "window/showMessage",
        object([("type", Value::Int(2)), ("message", Value::string(message))]),
    )
}

fn register_formatting() -> RpcMessage {
    let selector = object([
        ("scheme", Value::string("file")),
        ("language", Value::string("cmake")),
    ]);
    RpcMessage::request(
        RequestId::String("wefti-register-formatting".into()),
        "client/registerCapability",
        object([(
            "registrations",
            Value::Array(vec![object([
                ("id", Value::string("wefti-formatting")),
                ("method", Value::string(FORMATTING_METHOD)),
                (
                    "registerOptions",
                    object([("documentSelector", Value::Array(vec![selector]))]),
                ),
            ])]),
        )]),
    )
}

fn register_watchers() -> RpcMessage {
    let watchers = ["**/CMakeLists.txt", "**/*.cmake", "**/.wefti.toml"]
        .map(|pattern| object([("globPattern", Value::string(pattern))]));
    RpcMessage::request(
        RequestId::String("wefti-watch-listfiles".into()),
        "client/registerCapability",
        object([(
            "registrations",
            Value::Array(vec![object([
                ("id", Value::string("wefti-watch-listfiles")),
                ("method", Value::string("workspace/didChangeWatchedFiles")),
                (
                    "registerOptions",
                    object([("watchers", Value::Array(watchers.into()))]),
                ),
            ])]),
        )]),
    )
}

fn render_hover_doc(doc: HoverDoc, markdown: bool) -> String {
    let mut parts = Vec::new();
    if !doc.title.is_empty() {
        parts.push(if markdown {
            code_span(&doc.title)
        } else {
            doc.title
        });
    }
    if !doc.body_md.is_empty() {
        parts.push(doc.body_md);
    }
    if let Some(code) = doc.code {
        parts.push(if markdown { code_block(&code) } else { code });
    }
    parts.join(
        "

",
    )
}

fn check_buffer_size(bytes: usize, other_bytes: usize) -> Result<(), SyncFailure> {
    if bytes > MAX_BUFFER_BYTES {
        return Err(SyncFailure::BufferLimit);
    }
    if bytes + other_bytes > MAX_OPEN_BYTES {
        return Err(SyncFailure::OpenBufferLimit);
    }
    Ok(())
}

fn change_text(change: &Value) -> Result<&str, SyncFailure> {
    get(change, "text")
        .and_then(string)
        .ok_or(SyncFailure::InvalidChange)
}

fn edit_position(span: &Value, endpoint: &str) -> Result<Position, SyncFailure> {
    get(span, endpoint)
        .and_then(Position::parse)
        .ok_or(SyncFailure::InvalidChange)
}

#[cfg(test)]
mod tests {
    use wefti_host::PureHost;

    use super::*;

    fn init_server(host: &PureHost) -> Server<'_> {
        let mut server = Server::new(host);
        let root_uri = uri::file(&host.initial_cwd());
        let init = RpcMessage::Call {
            id: Some(RequestId::Int(1)),
            method: "initialize".to_owned(),
            params: object([
                ("rootUri", Value::string(root_uri)),
                ("capabilities", object([])),
            ]),
        };
        let _ = server.handle(init);
        let initialized = RpcMessage::Call {
            id: None,
            method: "initialized".to_owned(),
            params: object([]),
        };
        let _ = server.handle(initialized);
        server
    }

    fn did_open(uri: &str, version: i64, text: &str) -> RpcMessage {
        RpcMessage::Call {
            id: None,
            method: "textDocument/didOpen".to_owned(),
            params: object([(
                "textDocument",
                object([
                    ("uri", Value::string(uri)),
                    ("languageId", Value::string("cmake")),
                    ("version", Value::Int(version)),
                    ("text", Value::string(text)),
                ]),
            )]),
        }
    }

    fn did_change_full(uri: &str, version: i64, text: &str) -> RpcMessage {
        RpcMessage::Call {
            id: None,
            method: "textDocument/didChange".to_owned(),
            params: object([
                (
                    "textDocument",
                    object([
                        ("uri", Value::string(uri)),
                        ("version", Value::Int(version)),
                    ]),
                ),
                (
                    "contentChanges",
                    Value::Array(vec![object([("text", Value::string(text))])]),
                ),
            ]),
        }
    }

    fn test_host() -> PureHost {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        PureHost::new(root.clone(), root.join("bin/wefti-lsp"))
    }

    #[test]
    fn broken_wefti_toml_emits_show_message_warning_and_re_warns_after_watch_change() {
        let host = test_host();
        let root = host.initial_cwd();
        let toml_path = root.join(".wefti.toml");
        let lists_uri = uri::file(&root.join("CMakeLists.txt"));
        let toml_uri = uri::file(&toml_path);
        host.seed_file(&toml_path, b"[unknown_table]\nfoo = 1\n")
            .unwrap();
        let mut server = init_server(&host);

        let msgs = server.handle(did_open(&lists_uri, 1, "project(Demo)\n"));
        let warnings: Vec<_> = msgs
            .iter()
            .filter(|m| matches!(m, RpcMessage::Call { id: None, method, .. } if method == "window/showMessage"))
            .collect();
        assert_eq!(warnings.len(), 1, "expected 1 config warning: {msgs:?}");
        if let RpcMessage::Call { params, .. } = warnings[0] {
            let text = get(params, "message").and_then(string).unwrap_or("");
            assert!(text.contains(".wefti.toml"), "unexpected warning: {text}");
        }

        // Subsequent edit without changing .wefti.toml does not spam duplicate warnings.
        let msgs2 = server.handle(did_change_full(&lists_uri, 2, "project(Demo2)\n"));
        assert!(
            !msgs2.iter().any(|m| matches!(m, RpcMessage::Call { id: None, method, .. } if method == "window/showMessage")),
            "duplicate warning should be suppressed: {msgs2:?}"
        );

        // Watched change to .wefti.toml clears the dedup set so a new parse error warns again.
        host.seed_file(&toml_path, b"[fmt]\nindent_width = 0\n")
            .unwrap();
        let msgs3 = server.handle(RpcMessage::Call {
            id: None,
            method: "workspace/didChangeWatchedFiles".to_owned(),
            params: object([(
                "changes",
                Value::Array(vec![object([
                    ("uri", Value::string(toml_uri)),
                    ("type", Value::Int(2)),
                ])]),
            )]),
        });
        assert!(
            msgs3.iter().any(|m| matches!(m, RpcMessage::Call { id: None, method, .. } if method == "window/showMessage")),
            "expected fresh warning after .wefti.toml change: {msgs3:?}"
        );
    }

    #[test]
    fn caller_refresh_prioritizes_edited_file_caps_sync_refreshes_and_shares_open_buffers() {
        let host = test_host();
        let root = host.initial_cwd();
        let shared_path = root.join("shared.cmake");
        let caller0_path = root.join("caller_00.cmake");
        host.seed_file(&shared_path, b"set(SHARED_VAR 1)\n")
            .unwrap();
        let mut server = init_server(&host);

        let shared_uri = uri::file(&shared_path);
        let _ = server.handle(did_open(&shared_uri, 1, "set(SHARED_VAR 1)\n"));

        // Open more callers than MAX_SYNC_CALLER_REFRESHES that all include shared.cmake.
        let total_callers = MAX_SYNC_CALLER_REFRESHES + 8;
        for i in 0..total_callers {
            let uri = uri::file(&root.join(format!("caller_{i:02}.cmake")));
            let _ = server.handle(did_open(
                &uri,
                1,
                "include(\"shared.cmake\")\nmessage(STATUS \"${SHARED_VAR}\")\n",
            ));
        }

        // Snapshot Arc entries for unchanged open documents are shared by pointer across edits.
        let caller0_key = uri::path(&uri::file(&caller0_path)).expect("caller0 path");
        let caller0_before = server
            .open_buffers
            .get(&caller0_key)
            .cloned()
            .expect("caller_00 in open_buffers");

        let msgs = server.handle(did_change_full(&shared_uri, 2, "set(OTHER 1)\n"));
        let caller0_after = server
            .open_buffers
            .get(&caller0_key)
            .cloned()
            .expect("caller_00 still in open_buffers");
        assert!(
            Arc::ptr_eq(&caller0_before, &caller0_after),
            "unchanged open buffer must share its Arc allocation without deep copying"
        );

        let published_uris: Vec<&str> = msgs
            .iter()
            .filter_map(|m| match m {
                RpcMessage::Call {
                    id: None,
                    method,
                    params,
                } if method == "textDocument/publishDiagnostics" => {
                    get(params, "uri").and_then(string)
                }
                _ => None,
            })
            .collect();
        assert_eq!(published_uris.first().copied(), Some(shared_uri.as_str()));
        assert_eq!(
            published_uris.len(),
            1 + MAX_SYNC_CALLER_REFRESHES,
            "expected edited file + MAX_SYNC_CALLER_REFRESHES callers, got {}",
            published_uris.len()
        );
    }
}

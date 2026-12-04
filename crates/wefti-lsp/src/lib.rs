//! Language server for CMake listfiles.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod analysis;
pub use wefti_diag::annotate;
#[cfg(feature = "eval")]
pub mod build_context;
mod catalog;
pub mod cli;
#[cfg(all(feature = "eval", feature = "stdio"))]
pub mod compdb_sync;
mod completion;
#[cfg(feature = "eval")]
pub mod eval_provider;
mod expression;
mod features;
#[cfg(test)]
mod generated_catalog;
mod json;
mod lexical;
mod position;
mod references;
mod roles;
pub mod rpc;
pub mod server;
mod settings;
mod template;
mod uri;
mod workspace;

#[cfg(all(any(unix, windows), feature = "eval", feature = "stdio"))]
extern crate self as wefti_lsp;
#[cfg(all(any(unix, windows), feature = "eval", feature = "stdio"))]
mod stdio_eval;

/// Report a panic on stderr and exit with code 1 in an aborting stdio server.
#[cfg(all(any(unix, windows), feature = "stdio", panic = "abort"))]
pub fn install_stdio_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"wefti-lsp: internal error (please report a bug)\n",
        );
        #[expect(
            clippy::disallowed_methods,
            clippy::exit,
            reason = "Preserve exit code 1 when a panic cannot unwind"
        )]
        std::process::exit(1);
    }));
}

/// Run the evaluated language server over standard input and output.
#[cfg(all(any(unix, windows), feature = "eval", feature = "stdio"))]
pub fn run_stdio() -> std::process::ExitCode {
    run_stdio_with_args("wefti-lsp", &[] as &[&[u8]])
}

/// Handle command-line startup flags, then run the evaluated language server over stdio.
#[cfg(all(any(unix, windows), feature = "eval", feature = "stdio"))]
pub fn run_stdio_with_args(program: &str, args: &[impl AsRef<[u8]>]) -> std::process::ExitCode {
    use std::io::{IsTerminal as _, Write as _};

    match cli::startup(program, args) {
        cli::Startup::Exit { stdout, code } => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(stdout.as_bytes());
            let _ = out.flush();
            std::process::ExitCode::from(code)
        }
        cli::Startup::InvalidArgument(message) => {
            let _ = std::io::stderr().lock().write_all(message.as_bytes());
            std::process::ExitCode::from(2)
        }
        cli::Startup::Serve => {
            if std::io::stdin().is_terminal() {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(
                    err,
                    "{program}: waiting for LSP messages on standard input. Run {program} --help for usage."
                );
                let _ = err.flush();
            }
            stdio_eval::serve().unwrap_or(std::process::ExitCode::FAILURE)
        }
    }
}

#[cfg(all(any(unix, windows), feature = "eval", feature = "stdio"))]
fn send(output: &mut impl std::io::Write, message: RpcMessage) -> std::io::Result<()> {
    let body = message.encode();
    if body.len() <= rpc::MAX_MESSAGE_BYTES {
        rpc::write_frame(output, &body)?;
    } else if let RpcMessage::Result { id, .. } = message {
        let error = RpcMessage::error(id, -32603, "Response exceeds the message size limit.");
        rpc::write_frame(output, &error.encode())?;
    }
    output.flush()
}

pub use position::{Position, PositionEncoding};
pub use rpc::{RequestId, RpcMessage};
pub use server::Server;
pub use settings::LspSettings;

use std::ops::Range;

use annotate::Annotations;
use wefti_diag::{Diagnostic, SourceId};
use wefti_json::Value;

/// Current in-memory document and cursor information for a semantic provider.
pub struct SemanticContext<'a> {
    /// Document URI.
    pub uri: &'a str,
    /// Current document text.
    pub text: &'a str,
    /// Document version.
    pub version: i64,
    /// Cursor position in the negotiated encoding.
    pub position: Position,
    /// Cursor byte offset into the text.
    pub offset: usize,
    /// Encoding for the request and response positions.
    pub encoding: PositionEncoding,
}

/// A definition returned by a semantic provider.
pub struct SemanticLocation {
    /// URI of the definition document.
    pub uri: String,
    /// Start position in the negotiated encoding.
    pub start: Position,
    /// End position in the negotiated encoding.
    pub end: Position,
}

/// A change to the documents available to a semantic provider.
pub enum SemanticUpdate<'a> {
    /// A new or changed in-memory document.
    Changed {
        /// Document URI.
        uri: &'a str,
        /// Current document text.
        text: &'a str,
        /// Current document version.
        version: i64,
    },
    /// A document that is no longer open.
    Closed {
        /// Document URI.
        uri: &'a str,
    },
}

/// The document version and URI that a semantic result describes.
pub struct SemanticResult<T> {
    /// URI of the document used to answer the request.
    pub uri: String,
    /// Version of the document used to answer the request.
    pub version: i64,
    /// Data from the semantic snapshot.
    pub value: T,
}

/// A label to display at a byte offset in a CMake document.
pub struct SemanticInlayHint {
    /// Byte offset of the hint.
    pub offset: usize,
    /// Plain text label.
    pub label: String,
    /// Add padding after the label for a hint placed before source text.
    pub before: bool,
}

/// The evaluated name of a target at its declaration in a document.
#[derive(Debug, PartialEq, Eq)]
pub struct SemanticTargetDeclaration {
    /// Byte offset of the declaration's command name.
    pub offset: usize,
    /// Evaluated target name.
    pub name: String,
}

/// A hover message from a semantic snapshot.
pub struct HoverDoc {
    /// Short heading in plain text.
    pub title: String,
    /// Main text with Markdown formatting.
    pub body_md: String,
    /// CMake source to show in a code block.
    pub code: Option<String>,
}

/// An evaluated definition and the version that supplied its positions.
pub struct SemanticDefinition {
    /// Target URI and range.
    pub location: SemanticLocation,
    /// Target document version. Use `None` for a target read from disk.
    pub target_version: Option<i64>,
}

/// Current document information for semantic diagnostics and code actions.
pub struct SemanticDocument<'a> {
    /// Document URI.
    pub uri: &'a str,
    /// Current document text.
    pub text: &'a str,
    /// Current document version.
    pub version: i64,
    /// Position encoding for protocol ranges.
    pub encoding: PositionEncoding,
}

/// A diagnostic and annotations from a semantic snapshot.
pub struct SemanticDiagnostic {
    /// Diagnostic classification, location, and message.
    pub diagnostic: Diagnostic,
    /// Source ID for the document that the provider queried.
    pub source: SourceId,
    /// Source labels and suggested fixes.
    pub annotations: Annotations,
    /// Other open documents that contain edits in these fixes.
    pub related_sources: Vec<SemanticSource>,
}

impl SemanticDiagnostic {
    /// Create a diagnostic with annotations in one document.
    pub fn new(diagnostic: Diagnostic, source: SourceId, annotations: Annotations) -> Self {
        Self {
            diagnostic,
            source,
            annotations,
            related_sources: Vec::new(),
        }
    }
}

/// An open document that contains edits from a semantic snapshot.
pub struct SemanticSource {
    /// Source ID used in the annotations.
    pub source: SourceId,
    /// Client URI of the open document.
    pub uri: String,
    /// Document version that supplied the byte offsets.
    pub version: i64,
}

/// A target that an item of `target_link_libraries()` can name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkTarget {
    /// Target name or alias name.
    pub name: String,
    /// CMake target type, such as `STATIC_LIBRARY`.
    pub kind: &'static str,
    /// The target is an `IMPORTED` target.
    pub imported: bool,
    /// Real target name when this name is an `ALIAS`.
    pub alias_of: Option<String>,
}

/// The evaluated targets that are visible at a `target_link_libraries()` call.
#[derive(Clone, Debug, Default)]
pub struct LinkTargets {
    /// Names of the target that the call configures. It cannot link to itself.
    pub self_names: Vec<String>,
    /// Targets and aliases that the call can see.
    pub targets: Vec<LinkTarget>,
}

/// CMake variables of a project that select where `find_package()` searches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageHints {
    /// Items of `CMAKE_PREFIX_PATH` and `CMAKE_INSTALL_PREFIX`.
    pub prefix_paths: Vec<String>,
    /// Package name and directory of each `<Package>_DIR` value.
    pub package_dirs: Vec<(String, String)>,
}

impl PackageHints {
    /// Add one CMake variable. Ignore a variable that does not select a search location.
    pub fn add(&mut self, name: &str, value: &str) {
        if value.is_empty() || value.ends_with("-NOTFOUND") {
            return;
        }
        if matches!(name, "CMAKE_PREFIX_PATH" | "CMAKE_INSTALL_PREFIX") {
            self.prefix_paths.extend(
                value
                    .split(';')
                    .filter(|part| !part.is_empty())
                    .map(str::to_owned),
            );
        } else if let Some(package) = name.strip_suffix("_DIR")
            && !package.is_empty()
        {
            self.package_dirs
                .push((package.to_owned(), value.to_owned()));
        }
    }
}

/// Read semantic results from an evaluated project.
///
/// Keep query methods fast. A provider can prepare an immutable snapshot on a
/// worker and share it with these methods. Return `None` to use lexical results.
/// The server accepts older hover results with a version note. Other results
/// must match the current document version.
pub trait SemanticProvider: Send + Sync {
    /// Supply an open-document change to the provider.
    fn update(&self, _update: SemanticUpdate<'_>) {}

    /// Return legacy plain text hover content.
    fn hover(&self, _context: &SemanticContext<'_>) -> Option<String> {
        None
    }

    /// Return legacy plain text hover content and its version, if known.
    fn hover_with_version(&self, context: &SemanticContext<'_>) -> Option<(String, Option<i64>)> {
        self.hover(context).map(|text| (text, None))
    }

    /// Return a versioned hover message with Markdown and source code.
    fn hover_doc(&self, _context: &SemanticContext<'_>) -> Option<SemanticResult<HoverDoc>> {
        None
    }

    /// Return a legacy definition. Check the source and target versions before returning it.
    fn definition(&self, _context: &SemanticContext<'_>) -> Option<SemanticLocation> {
        None
    }

    /// Return a versioned definition and the version of its target, if open.
    fn definition_result(
        &self,
        _context: &SemanticContext<'_>,
    ) -> Option<SemanticResult<SemanticDefinition>> {
        None
    }

    /// Return every versioned definition in execution order, with the version of each open target.
    ///
    /// The server shows all locations when a name has several definitions.
    fn definitions_result(
        &self,
        _context: &SemanticContext<'_>,
    ) -> Option<SemanticResult<Vec<SemanticDefinition>>> {
        None
    }

    /// Return evaluated hints whose byte offsets are in the requested range.
    fn inlay_hints(
        &self,
        _document: &SemanticDocument<'_>,
        _range: Range<usize>,
    ) -> Option<SemanticResult<Vec<SemanticInlayHint>>> {
        None
    }

    /// Return target names at declaration sites in the current document.
    fn target_declarations(
        &self,
        _document: &SemanticDocument<'_>,
    ) -> Option<SemanticResult<Vec<SemanticTargetDeclaration>>> {
        None
    }

    /// Return current target details at a verified declaration site.
    fn target_explanation(
        &self,
        _document: &SemanticDocument<'_>,
        _target: &SemanticTargetDeclaration,
    ) -> Option<SemanticResult<String>> {
        None
    }

    /// Return the byte ranges of `if()` branch bodies that did not run in the
    /// evaluated configuration.
    ///
    /// Return `None` when the snapshot is provisional, out of date, or does not
    /// cover the document.
    fn inactive_ranges(
        &self,
        _document: &SemanticDocument<'_>,
    ) -> Option<SemanticResult<Vec<Range<usize>>>> {
        None
    }

    /// Return the absolute paths of the listfiles that the evaluated project read.
    fn project_files(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    /// Return versioned LSP completion items.
    fn completions(&self, _context: &SemanticContext<'_>) -> Option<SemanticResult<Vec<Value>>> {
        None
    }

    /// Return the targets for a link item of `target_link_libraries()`.
    ///
    /// The result can come from an earlier edit, because target names change rarely.
    fn link_targets(&self, _context: &SemanticContext<'_>) -> Option<LinkTargets> {
        None
    }

    /// Return the package search variables of the evaluated project.
    fn package_hints(&self) -> PackageHints {
        PackageHints::default()
    }

    /// Return versioned diagnostics and their source annotations.
    fn diagnostics(
        &self,
        _document: &SemanticDocument<'_>,
    ) -> Option<SemanticResult<Vec<SemanticDiagnostic>>> {
        None
    }

    /// Return versioned LSP code actions for the given range.
    fn code_actions(
        &self,
        _document: &SemanticDocument<'_>,
        _range: Range<Position>,
    ) -> Option<SemanticResult<Vec<Value>>> {
        None
    }
}

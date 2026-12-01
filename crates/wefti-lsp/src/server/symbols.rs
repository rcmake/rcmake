//! References, rename, and inactive-branch requests.

use std::{collections::BTreeSet, ops::Range, path::PathBuf, sync::Arc};

use wefti_host::{FileKind, Follow, ReadRange};
use wefti_json::Value;
use wefti_language_tools::discovery::normalize_lexical;

use super::{INVALID_PARAMS, OpenDocument, Server, document_uri};
use crate::{
    analysis::Document,
    features,
    json::{get, object, string},
    position::Position,
    references::{Input, Search},
    uri,
};

/// Maximum number of files that one references or rename request reads.
const MAX_FILES: usize = 1024;
/// Maximum total bytes of the closed files that one request reads from disk.
const MAX_DISK_BYTES: u64 = 64 * 1024 * 1024;
/// Largest closed file that a request reads from disk.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

type RequestResult = Result<Value, (i64, &'static str)>;

impl Server<'_> {
    /// Get the inactive `if()` body ranges for an open document, if dimming is on.
    pub(super) fn inactive_ranges(&self, uri: &str, doc: &Document) -> Vec<Range<usize>> {
        let Some(provider) = self.semantic() else {
            return Vec::new();
        };
        let enabled = self
            .settings
            .dim_inactive_branches
            .or_else(|| {
                self.resolve_doc_config(uri)
                    .config
                    .lsp
                    .dim_inactive_branches
            })
            .unwrap_or(true);
        if !enabled {
            return Vec::new();
        }
        provider
            .inactive_ranges(&self.semantic_document(uri, doc))
            .filter(|result| self.current_result(result, uri, doc.version))
            .map_or_else(Vec::new, |result| result.value)
    }

    /// Answer `textDocument/references`, `textDocument/prepareRename`, and `textDocument/rename`.
    pub(super) fn symbol_request(&self, method: &str, params: &Value) -> RequestResult {
        let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
        let position = get(params, "position")
            .and_then(Position::parse)
            .ok_or(INVALID_PARAMS)?;
        let new_name = if method == "textDocument/rename" {
            Some(
                get(params, "newName")
                    .and_then(string)
                    .ok_or(INVALID_PARAMS)?,
            )
        } else {
            None
        };
        let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
            return Ok(Value::Null);
        };
        let offset = doc
            .lines
            .offset(&doc.text, position, self.encoding)
            .ok_or(INVALID_PARAMS)?;
        let editable = self.is_workspace_uri(uri);
        if method != "textDocument/references" && !editable {
            return if new_name.is_some() {
                Err((
                    -32803,
                    "Cannot rename a symbol outside the workspace folders.",
                ))
            } else {
                Ok(Value::Null)
            };
        }
        let workspace = self.workspace(uri);
        let mut seen = BTreeSet::new();
        let path_key = |uri: &str| uri::path(uri).map(|path| normalize_lexical(&path));
        seen.extend(path_key(uri));
        let mut open: Vec<(String, Arc<Document>, i64)> = Vec::new();
        for (open_uri, document) in &self.documents {
            let Some(document) = document.current() else {
                continue;
            };
            if open.len() >= MAX_FILES || !self.is_workspace_uri(open_uri) {
                continue;
            }
            if let Some(key) = path_key(open_uri)
                && seen.insert(key)
            {
                open.push((open_uri.clone(), Arc::clone(document), document.version));
            }
        }
        let mut connected: Vec<(String, &Document)> = Vec::new();
        for (other_uri, document, _) in workspace.documents() {
            if connected.len() + open.len() >= MAX_FILES || !self.is_workspace_uri(other_uri) {
                continue;
            }
            if let Some(key) = path_key(other_uri)
                && seen.insert(key)
            {
                connected.push((other_uri.to_owned(), document));
            }
        }
        let disk = self.project_documents(
            &mut seen,
            MAX_FILES.saturating_sub(open.len() + connected.len()),
        );
        let mut inputs = vec![Input {
            uri: uri.to_owned(),
            doc: doc.as_ref(),
            version: Some(doc.version),
        }];
        inputs.extend(open.iter().map(|(uri, document, version)| Input {
            uri: uri.clone(),
            doc: document.as_ref(),
            version: Some(*version),
        }));
        inputs.extend(connected.iter().map(|(uri, document)| Input {
            uri: uri.clone(),
            doc: document,
            version: None,
        }));
        inputs.extend(disk.iter().map(|(uri, document)| Input {
            uri: uri.clone(),
            doc: document,
            version: None,
        }));
        let Some(search) = Search::at(&inputs, 0, offset) else {
            return if new_name.is_some() {
                Err((-32803, "No symbol at this position."))
            } else {
                Ok(Value::Null)
            };
        };
        match (method, new_name) {
            ("textDocument/references", _) => {
                let include = get(params, "context")
                    .and_then(|context| get(context, "includeDeclaration"))
                    == Some(&Value::Bool(true));
                let locations = search
                    .references(include)
                    .into_iter()
                    .filter_map(|(file, span)| {
                        let input = search.files().get(file)?;
                        Some(features::location(
                            &input.uri,
                            input.doc.span(span, self.encoding),
                        ))
                    })
                    .collect();
                Ok(Value::Array(locations))
            }
            (_, None) => Ok(match search.check_renameable() {
                Ok(()) => {
                    let span = search.span();
                    object([
                        ("range", doc.span(span.clone(), self.encoding)),
                        (
                            "placeholder",
                            Value::string(doc.text.get(span).unwrap_or_default()),
                        ),
                    ])
                }
                Err(_) => Value::Null,
            }),
            (_, Some(new_name)) => {
                let edits = search.rename(new_name).map_err(|reason| (-32803, reason))?;
                Ok(self.workspace_edit(&search, edits, new_name))
            }
        }
    }

    fn workspace_edit(
        &self,
        search: &Search<'_>,
        edits: Vec<(usize, Vec<Range<usize>>)>,
        new_name: &str,
    ) -> Value {
        let mut documents = Vec::new();
        let mut changes = Vec::new();
        for (file, mut spans) in edits {
            let Some(input) = search.files().get(file) else {
                continue;
            };
            wefti_base::sort::sort_unstable_by_key_dyn(&mut spans, |span| span.start);
            spans.dedup();
            let values = Value::Array(
                spans
                    .into_iter()
                    .map(|span| {
                        object([
                            ("range", input.doc.span(span, self.encoding)),
                            ("newText", Value::string(new_name)),
                        ])
                    })
                    .collect(),
            );
            if self.versioned_edits {
                documents.push(object([
                    (
                        "textDocument",
                        object([
                            ("uri", Value::string(input.uri.as_str())),
                            ("version", input.version.map_or(Value::Null, Value::Int)),
                        ]),
                    ),
                    ("edits", values),
                ]));
            } else {
                changes.push((input.uri.as_str(), values));
            }
        }
        if self.versioned_edits {
            object([("documentChanges", Value::Array(documents))])
        } else {
            object([("changes", object(changes))])
        }
    }

    /// Read the evaluated project listfiles that are not open and not yet seen.
    fn project_documents(
        &self,
        seen: &mut BTreeSet<PathBuf>,
        limit: usize,
    ) -> Vec<(String, Document)> {
        let Some(provider) = self.semantic() else {
            return Vec::new();
        };
        let mut documents = Vec::new();
        let mut bytes = 0u64;
        for path in provider.project_files() {
            if documents.len() >= limit {
                break;
            }
            let key = normalize_lexical(&path);
            if !self.in_workspace(&key) || seen.contains(&key) {
                continue;
            }
            let Ok(meta) = self.host.metadata(&path, Follow::Yes) else {
                continue;
            };
            if meta.kind != FileKind::File
                || meta.len > MAX_FILE_BYTES
                || bytes.saturating_add(meta.len) > MAX_DISK_BYTES
            {
                continue;
            }
            let Ok(data) = self.host.read(
                &path,
                ReadRange::All {
                    limit: MAX_FILE_BYTES,
                },
            ) else {
                continue;
            };
            let Ok(text) = String::from_utf8(data) else {
                continue;
            };
            bytes = bytes.saturating_add(text.len() as u64);
            let file_uri = uri::client_file(&path, &self.workspace_roots);
            seen.insert(key);
            documents.push((file_uri.clone(), Document::for_uri(text, 0, &file_uri)));
        }
        documents
    }
}

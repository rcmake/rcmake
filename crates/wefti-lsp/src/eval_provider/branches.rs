use std::{ops::Range, path::PathBuf};

use wefti_host::path::to_native;

use crate::{SemanticDocument, SemanticResult, uri};

use super::{EvalSemanticProvider, buffer_path};

/// Maximum number of inactive ranges reported for one document.
const MAX_INACTIVE_RANGES: usize = 4096;
/// Maximum number of project listfiles reported to the server.
const MAX_PROJECT_FILES: usize = 4096;

impl EvalSemanticProvider {
    /// Get the byte ranges of `if()` bodies that did not run in the current snapshot.
    ///
    /// Return `None` if the snapshot is provisional or out of date, or if the
    /// evaluated bytes of the file differ from the open document. Each range
    /// excludes leading and trailing whitespace. Empty bodies are omitted.
    pub(super) fn inactive_branch_ranges(
        &self,
        document: &SemanticDocument<'_>,
    ) -> Option<SemanticResult<Vec<Range<usize>>>> {
        let path = uri::path(document.uri)?;
        self.snapshots
            .query(|snapshot, buffers| {
                let open = buffers.by_uri.get(document.uri)?;
                let index = snapshot.result.index.as_ref()?;
                if !snapshot.fresh(buffers)
                    || index.is_provisional()
                    || open.document.version != document.version
                    || open.document.text != document.text
                    || open.path != buffer_path(self.host(), &path)
                    || !snapshot.matches(&open.path, open.document.text.as_bytes())
                {
                    return None;
                }
                let text = open.document.text.as_str();
                let mut ranges: Vec<Range<usize>> = Vec::new();
                let spellings = snapshot.paths.get(&open.path)?;
                for spelling in spellings {
                    for span in index.inactive_branches(spelling) {
                        let (Ok(start), Ok(end)) =
                            (usize::try_from(span.start), usize::try_from(span.end))
                        else {
                            continue;
                        };
                        let Some(body) = text.get(start..end) else {
                            continue;
                        };
                        let lead = body.len() - body.trim_start().len();
                        let trimmed = body.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let range = start + lead..start + lead + trimmed.len();
                        if !ranges.contains(&range) {
                            ranges.push(range);
                        }
                        if ranges.len() == MAX_INACTIVE_RANGES {
                            break;
                        }
                    }
                }
                wefti_base::sort::sort_unstable_by_key_dyn(&mut ranges, |range| {
                    (range.start, range.end)
                });
                Some(SemanticResult {
                    uri: document.uri.to_owned(),
                    version: document.version,
                    value: ranges,
                })
            })?
            .current(&self.snapshots)?
    }

    /// Get the absolute listfile paths of the last snapshot below the project root.
    pub(super) fn listfiles(&self) -> Vec<PathBuf> {
        let root = buffer_path(self.host(), self.snapshots.project_root());
        self.snapshots
            .with_latest_result(|result, _| {
                let mut paths = Vec::new();
                for file in result
                    .model
                    .dirs()
                    .flat_map(|(_, directory)| &directory.listfiles)
                    .chain(result.facts.file_edges.iter().map(|edge| &edge.destination))
                {
                    let path = to_native(file);
                    if path.is_absolute()
                        && buffer_path(self.host(), &path).starts_with(&root)
                        && !paths.contains(&path)
                    {
                        paths.push(path);
                        if paths.len() == MAX_PROJECT_FILES {
                            break;
                        }
                    }
                }
                paths
            })
            .unwrap_or_default()
    }
}

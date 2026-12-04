use std::{collections::BTreeMap, ops::Range};

use wefti_model::UsageScope;

use crate::{SemanticDocument, SemanticInlayHint, SemanticResult, features::inlay::MAX_HINTS, uri};

use super::{EvalSemanticProvider, buffer_path};

impl EvalSemanticProvider {
    pub(super) fn evaluated_inlay_hints(
        &self,
        document: &SemanticDocument<'_>,
        range: Range<usize>,
    ) -> Option<SemanticResult<Vec<SemanticInlayHint>>> {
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
                    || !snapshot.matches(&open.path, document.text.as_bytes())
                {
                    return None;
                }
                let facts = snapshot.result.facts.inlay.as_ref()?;
                let mut sites = BTreeMap::new();
                for spelling in snapshot.paths.get(&open.path)? {
                    for (span, fact) in facts.for_file(spelling, document.text.as_bytes()) {
                        sites
                            .entry(span)
                            .and_modify(|old| {
                                if *old != fact {
                                    *old = None;
                                }
                            })
                            .or_insert(fact);
                    }
                }
                let mut candidates = Vec::new();
                for fact in sites.into_values().flatten() {
                    let offset = fact.anchor();
                    if range.contains(&offset) {
                        candidates.push((offset, fact));
                    }
                }
                candidates.sort_by_key(|(offset, fact)| (*offset, fact.variable_value().is_none()));
                let value = candidates
                    .into_iter()
                    .take(MAX_HINTS)
                    .filter_map(|(offset, fact)| {
                        let (label, before) = if let Some(value) = fact.variable_value() {
                            let value = if value.is_empty() {
                                "\"\"".into()
                            } else {
                                String::from_utf8_lossy(value)
                            };
                            (format!("= {value}"), false)
                        } else if let Some(scope) = fact.link_scope() {
                            let label = match scope {
                                UsageScope::Public => "PUBLIC",
                                UsageScope::Private => "PRIVATE",
                                UsageScope::Interface => "INTERFACE",
                            };
                            (label.to_owned(), true)
                        } else {
                            let (minimum, effective) = fact.policy_versions()?;
                            let label = if minimum.cmp(effective).is_eq() {
                                format!("Policies {effective}")
                            } else {
                                format!("Policies {minimum}...{effective}")
                            };
                            (label, false)
                        };
                        Some(SemanticInlayHint {
                            offset,
                            label,
                            before,
                        })
                    })
                    .collect();
                Some(SemanticResult {
                    uri: document.uri.to_owned(),
                    version: document.version,
                    value,
                })
            })?
            .current(&self.snapshots)?
    }
}

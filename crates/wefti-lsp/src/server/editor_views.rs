use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use wefti_json::Value;
use wefti_language_tools::explain::ConfigureExplainSummary;

use crate::{
    SemanticTargetDeclaration,
    analysis::Document,
    features::{
        self,
        definition::{self, PACKAGE_TRACE},
        lens::{self, PackageLenses, TargetSelector},
    },
    json::{array, get, int, object, string},
    position::{Position, range},
    uri,
};

use super::{INVALID_PARAMS, OpenDocument, Server, document_uri};

impl Server<'_> {
    pub(super) fn build_paths(&self, uri: &str) -> Option<(PathBuf, PathBuf)> {
        let root = self.root_for_path(&uri::path(uri)?)?;
        #[cfg(all(feature = "eval", feature = "stdio"))]
        if let Some(context) = &self.build_context
            && definition::file_identity(self.host, &root)
                == definition::file_identity(self.host, &context.root)
        {
            return Some((root, context.build_dir.clone()));
        }
        let config = self
            .resolve_doc_config(&uri::file(&root.join("CMakeLists.txt")))
            .config
            .lsp;
        #[cfg(feature = "eval")]
        {
            use crate::build_context::{BuildContext, BuildSource};
            let context = BuildContext::discover(self.host, &root, &self.settings, &config);
            if context.source != BuildSource::Fallback {
                return Some((root, context.build_dir));
            }
        }
        let build = self
            .settings
            .build_directory
            .as_deref()
            .or(config.build_dir.as_deref())
            .unwrap_or("build");
        let build = root.join(wefti_host::path::to_native(build.as_bytes()));
        Some((root, build))
    }

    /// Get the package trace paths for projects with open documents.
    pub fn package_trace_watch_paths(&self) -> Vec<PathBuf> {
        if !self.lens_refresh {
            return Vec::new();
        }
        let mut roots = BTreeSet::new();
        self.documents
            .iter()
            .filter(|(_, doc)| doc.current().is_some_and(|doc| !doc.presets))
            .filter_map(|(uri, _)| {
                let root = self.root_for_path(&uri::path(uri)?)?;
                if !roots.insert(root) {
                    return None;
                }
                self.build_paths(uri)
                    .map(|(_, build)| build.join(PACKAGE_TRACE))
            })
            .collect()
    }

    pub(super) fn code_lenses(&self, params: &Value) -> Result<Value, (i64, &'static str)> {
        let uri = document_uri(params).ok_or(INVALID_PARAMS)?;
        let Some(doc) = self.documents.get(uri).and_then(OpenDocument::current) else {
            return Ok(Value::Array(Vec::new()));
        };
        let targets = self.target_declarations(uri, doc);
        let trace = doc
            .commands
            .iter()
            .any(|command| command.lower == b"find_package")
            .then(|| {
                let (root, build) = self.build_paths(uri)?;
                definition::package_trace(self.host, &build, &root)
            })
            .flatten();
        let path = uri::path(uri);
        let packages = trace
            .as_ref()
            .zip(path.as_ref())
            .map(|(trace, path)| PackageLenses::new(self.host, path, doc, trace));
        let mut lenses = Vec::new();
        for command in doc.commands.iter() {
            if let Some(target) = targets.get(&command.span.start) {
                lenses.extend(lens::target_lens(doc, uri, target, self.encoding));
            } else if command.lower == b"find_package"
                && let Some(packages) = &packages
            {
                lenses.extend(
                    packages
                        .lenses(doc, uri, command, self.encoding)
                        .take(lens::MAX_LENSES - lenses.len()),
                );
            }
            if lenses.len() >= lens::MAX_LENSES {
                break;
            }
        }
        Ok(Value::Array(lenses))
    }

    pub(super) fn explain_target(&self, params: &Value) -> Result<Value, (i64, &'static str)> {
        let (uri, selector) = lens::explain_request(params).ok_or(INVALID_PARAMS)?;
        let doc = self.open_cmake(uri).ok_or(INVALID_PARAMS)?;
        let declarations = self.target_declarations(uri, doc);
        let target = match selector {
            TargetSelector::Name(name) => declarations.values().find(|target| target.name == name),
            TargetSelector::Position(position) => {
                let offset = doc
                    .lines
                    .edit_offset(&doc.text, position, self.encoding)
                    .ok_or(INVALID_PARAMS)?;
                doc.command_at(offset)
                    .and_then(|cmd| declarations.get(&cmd.span.start))
            }
        };
        let Some(target) = target else {
            return Ok(Value::string(
                "Select an add_library or add_executable declaration to explain a target.",
            ));
        };
        let document = self.semantic_document(uri, doc);
        let evaluated = self
            .semantic()
            .and_then(|provider| provider.target_explanation(&document, target))
            .filter(|result| self.current_result(result, uri, doc.version))
            .map(|result| result.value);
        let receipt = self.build_paths(uri).map_or(Ok(None), |(root, build)| {
            ConfigureExplainSummary::read_for_source(self.host, &build, &root)
        });
        Ok(lens::explanation(receipt, &target.name, evaluated))
    }

    pub(super) fn execute_command(&mut self, params: &Value) -> Result<Value, (i64, &'static str)> {
        if get(params, "command").and_then(string) != Some(lens::OPEN_PACKAGE) {
            return Err(INVALID_PARAMS);
        }
        let Some([argument]) = get(params, "arguments").and_then(array) else {
            return Err(INVALID_PARAMS);
        };
        let source = get(argument, "sourceUri")
            .and_then(string)
            .ok_or(INVALID_PARAMS)?;
        let line = get(argument, "line")
            .and_then(int)
            .and_then(|line| u32::try_from(line).ok())
            .ok_or(INVALID_PARAMS)?;
        let ordinal = get(argument, "ordinal")
            .and_then(int)
            .and_then(|ordinal| u64::try_from(ordinal).ok())
            .ok_or(INVALID_PARAMS)?;
        let selected = get(argument, "selectedUri")
            .and_then(string)
            .and_then(uri::path)
            .ok_or(INVALID_PARAMS)?;
        if !self.show_document {
            return Ok(Value::Null);
        }
        let doc = self.open_cmake(source).ok_or(INVALID_PARAMS)?;
        let path = uri::path(source).ok_or(INVALID_PARAMS)?;
        let Some((root, build)) = self.build_paths(source) else {
            return Ok(Value::Null);
        };
        let Some(trace) = definition::package_trace(self.host, &build, &root) else {
            return Ok(Value::Null);
        };
        if let Some(command) = doc
            .commands
            .iter()
            .find(|cmd| cmd.line == line && cmd.lower == b"find_package")
            && let Some((_, file)) = PackageLenses::new(self.host, &path, doc, &trace)
                .selections(command)
                .find(|(call, file)| {
                    call.ordinal == ordinal && uri::file(file) == uri::file(&selected)
                })
        {
            let target = uri::client_file(&file, &self.workspace_roots);
            self.pending_show_document = Some(self.client_request(
                "window/showDocument",
                object([
                    ("uri", Value::string(target)),
                    ("external", Value::Bool(false)),
                ]),
            ));
        }
        Ok(Value::Null)
    }

    pub(super) fn recorded_package_definition(
        &self,
        doc: &Document,
        uri: &str,
        offset: usize,
    ) -> Option<Value> {
        let command = definition::package_at(doc, offset)?;
        let (root, build) = self.build_paths(uri)?;
        let path = uri::path(uri)?;
        let trace = definition::package_trace(self.host, &build, &root)?;
        let packages = PackageLenses::new(self.host, &path, doc, &trace);
        let mut seen = BTreeSet::new();
        let locations: Vec<_> = packages
            .selections(command)
            .filter(|(_, file)| seen.insert(file.clone()))
            .take(32)
            .map(|(_, file)| self.file_start_location(&file))
            .collect();
        (!locations.is_empty()).then(|| features::locations(locations))
    }

    pub(super) fn supplemental_definition(
        &self,
        doc: &Document,
        uri: &str,
        offset: usize,
    ) -> Value {
        let mut paths = Vec::new();
        if let Some(name) = definition::fetch_name(doc, offset)
            && let Some((_, build)) = self.build_paths(uri)
        {
            paths.extend(definition::fetch_file(self.host, &build, name));
        }
        if paths.is_empty()
            && let Some(modules) = self.bundled_modules.as_deref()
        {
            paths.extend(definition::bundled_file(self.host, modules, doc, offset));
        }
        features::locations(
            paths
                .iter()
                .map(|path| self.file_start_location(path))
                .collect(),
        )
    }

    fn file_start_location(&self, path: &Path) -> Value {
        features::location(
            &uri::client_file(path, &self.workspace_roots),
            range(Position::default(), Position::default()),
        )
    }

    fn target_declarations(
        &self,
        uri: &str,
        doc: &Document,
    ) -> BTreeMap<usize, SemanticTargetDeclaration> {
        let mut targets: BTreeMap<_, _> = lens::literal_targets(doc)
            .map(|target| (target.offset, target))
            .collect();
        if let Some(result) = self
            .semantic()
            .and_then(|provider| provider.target_declarations(&self.semantic_document(uri, doc)))
            .filter(|result| self.current_result(result, uri, doc.version))
        {
            for target in result.value {
                if !target.name.is_empty()
                    && target.name.len() <= 4096
                    && !target.name.chars().any(char::is_control)
                    && doc.command_at(target.offset).is_some_and(|command| {
                        command.span.start == target.offset
                            && lens::is_target(command)
                            && !doc.is_unfinished(command)
                    })
                {
                    targets.entry(target.offset).or_insert(target);
                }
            }
        }
        targets
    }

    fn open_cmake(&self, uri: &str) -> Option<&Document> {
        let path = uri::path(uri)?;
        if !cmake_path(&path) {
            return None;
        }
        self.documents
            .get(uri)?
            .current()
            .filter(|doc| !doc.presets)
            .map(AsRef::as_ref)
    }
}

fn cmake_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("CMakeLists.txt")
                || name.ends_with(".cmake")
                || name.ends_with(".cmake.in")
        })
}

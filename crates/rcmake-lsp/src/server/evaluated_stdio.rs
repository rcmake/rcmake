use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcmake_api::ConfigureRequest;
use rcmake_host::{FileKind, Follow, Host, discover_cmake_root};
use rcmake_model::GeneratorKind;

use crate::build_context::{BuildContext, BuildSource};
use crate::eval_provider::EvalSemanticProvider;
use crate::json::{array, get, string};
use crate::uri;

use super::{DynamicWatches, Provider, RpcMessage, Server, State};

impl Server<'_> {
    /// Attach an evaluator for an initialized workspace with a root listfile.
    ///
    /// The evaluator uses the build directory that [BuildContext::discover]
    /// selects. Refresh this provider on a worker. The server can answer
    /// queries from the previous snapshot or use lexical analysis while
    /// configure runs.
    pub fn attach_workspace_evaluator(
        &mut self,
        host: Arc<dyn Host>,
    ) -> Option<Arc<EvalSemanticProvider>> {
        if self.state != State::AwaitInitialized || self.semantic.is_some() {
            return None;
        }
        let root = self
            .workspace_roots
            .iter()
            .find(|root| {
                host.metadata(&root.path.join("CMakeLists.txt"), Follow::Yes)
                    .is_ok_and(|meta| meta.kind == FileKind::File)
            })?
            .path
            .clone();
        let modules = discover_cmake_root(host.as_ref(), None).1?;
        let context = self.discover_build_context(host.as_ref(), &root);
        let request = evaluator_request(&root, &context, modules, host);
        let provider = Arc::new(
            EvalSemanticProvider::new(request, rcmake_api::PreparedConfigure::evaluate)
                .with_explicit_refresh(),
        );
        self.build_context = Some(context);
        self.semantic = Some(Provider::Shared(provider.clone()));
        Some(provider)
    }

    /// Get the build context of the attached evaluator.
    #[must_use]
    pub fn build_context(&self) -> Option<&BuildContext> {
        self.build_context.as_ref()
    }

    /// Select the build context again after a settings or file change.
    ///
    /// If the build directory, its selection rule, its configured state, or
    /// its cache changed, give the evaluator a new request. An editor-only
    /// option such as `dimInactiveBranches` or `syncCompileCommandsOnSave`
    /// changes only the stored context. Return whether the evaluator needs a
    /// refresh.
    pub fn apply_build_settings(&mut self, provider: &EvalSemanticProvider) -> bool {
        let root = provider.snapshots().project_root().to_owned();
        let host = provider.snapshots().request().host;
        let context = self.discover_build_context(host.as_ref(), &root);
        if self
            .build_context
            .as_ref()
            .is_some_and(|current| current.same_request(&context))
        {
            self.build_context = Some(context);
            return false;
        }
        let modules = provider.snapshots().request().cmake_root;
        let accepted = provider
            .snapshots()
            .update_request(evaluator_request(&root, &context, modules, host));
        self.build_context = Some(context);
        accepted
    }

    fn discover_build_context(&self, host: &dyn Host, root: &Path) -> BuildContext {
        let config = self
            .resolve_doc_config(&uri::file(&root.join("CMakeLists.txt")))
            .config
            .lsp;
        BuildContext::discover(host, root, &self.settings, &config)
    }

    /// Get diagnostic notifications for open documents after evaluation.
    pub fn refresh_open_diagnostics(&self) -> impl Iterator<Item = RpcMessage> + '_ {
        self.documents
            .keys()
            .filter(|_| self.state == State::Running)
            .filter_map(|uri| self.refresh_diagnostics(uri))
    }
}

fn evaluator_request(
    root: &Path,
    context: &BuildContext,
    modules: PathBuf,
    host: Arc<dyn Host>,
) -> ConfigureRequest {
    let mut request = ConfigureRequest::new(root, context.build_dir.clone(), modules, host);
    if context.configured && context.source != BuildSource::Fallback {
        if let Some(kind) = context
            .cache
            .get(b"CMAKE_GENERATOR")
            .and_then(|entry| GeneratorKind::from_name(&entry.value))
        {
            request = request.generator(kind);
        }
        request = request.initial_cache(context.cache.clone());
    }
    request
}

const DISK_REGISTRATION_ID: &str = "rcmake-watch-disk-inputs";

pub(super) struct DiskWatches(DynamicWatches);

impl Default for DiskWatches {
    fn default() -> Self {
        Self(DynamicWatches::new(
            DISK_REGISTRATION_ID,
            "rcmake-disk-watch-",
        ))
    }
}

impl Server<'_> {
    /// Replace the separate disk input registration if its paths changed.
    ///
    /// The registration also covers `CMakeCache.txt` of the build directory and
    /// the preset files of the evaluated project root, so that a change selects
    /// the build again. These files come before the other paths, so that the
    /// watch limit never drops them.
    pub fn reconcile_disk_watches(&mut self, paths: Vec<PathBuf>) -> Vec<RpcMessage> {
        if !self.watch_files || self.state != State::Running {
            return Vec::new();
        }
        let priority = self
            .build_context
            .as_ref()
            .map(|context| {
                vec![
                    context.build_dir.join("CMakeCache.txt"),
                    context.root.join("CMakePresets.json"),
                    context.root.join("CMakeUserPresets.json"),
                ]
            })
            .unwrap_or_default();
        self.disk_watches
            .0
            .reconcile(priority, paths, self.relative_watch_patterns)
    }

    /// Return whether a message is a `didSave` notification for a workspace
    /// `CMakeLists.txt` or `*.cmake` file.
    #[must_use]
    pub fn saves_workspace_listfile(&self, message: &RpcMessage) -> bool {
        let RpcMessage::Call {
            method,
            id: None,
            params,
        } = message
        else {
            return false;
        };
        method == "textDocument/didSave"
            && get(params, "textDocument")
                .and_then(|document| get(document, "uri"))
                .and_then(string)
                .is_some_and(|uri| {
                    crate::compdb_sync::is_listfile_uri(uri) && self.is_workspace_uri(uri)
                })
    }

    /// Return whether a `workspace/didChangeWatchedFiles` notification changes
    /// a file that can select another build directory.
    #[must_use]
    pub fn changes_build_input(&self, message: &RpcMessage) -> bool {
        let RpcMessage::Call {
            method,
            id: None,
            params,
        } = message
        else {
            return false;
        };
        method == "workspace/didChangeWatchedFiles"
            && get(params, "changes")
                .and_then(array)
                .unwrap_or_default()
                .iter()
                .take(4096)
                .filter_map(|change| get(change, "uri").and_then(string).and_then(uri::path))
                .any(|path| {
                    matches!(
                        path.file_name().and_then(|name| name.to_str()),
                        Some(
                            "CMakeCache.txt"
                                | "CMakePresets.json"
                                | "CMakeUserPresets.json"
                                | ".rcmake.toml"
                        )
                    )
                })
    }
}

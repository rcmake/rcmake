use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use wefti_base::{BString, list};
use wefti_eval::{Cx, ProbeCacheMode};
use wefti_host::{FileKind, Follow, Host, HostError, HostResult, ReadRange, WriteMode, path};

use crate::configure::lookahead::{
    ExpandedProbeCandidate, ExpandedProbeSpec, ProbeKind, VarLookup, lookahead_expanded,
    lookahead_foreach,
};
use crate::configure::probe_pool::{
    ChildBudget, OwnedWorkerContext, ProbePool, ProbePublisher, ProbeQueue, job_limit,
    physical_memory, reap_scratch,
};

use super::super::args::{Signature, Source};
use super::super::cache::ObservedOutcome;
use super::super::child::{ChildBuild, ChildConfig};
use super::super::journal::{
    CompileIntervals, Journal, JournalHost, JournalMode, ProcessVerifier, speculative_now,
};
use super::super::plan::{ProbeRecipe, Templated, compute_probe_key};
use super::super::project::write_bracket_arg;
use super::super::{ProbeDirs, ProbeResult};
use super::{PreparedProbe, ProbeGeneratorFacts, ProbeRuntime, compiler};

static NEXT_SESSION_SCRATCH: AtomicU64 = AtomicU64::new(0);

/// Isolated per-session scratch namespace kept outside the project source and build trees,
/// removed automatically once all background workers have exited.
struct SessionScratch {
    host: Arc<dyn Host>,
    /// Worker scratch root (`.../s-<pid>-<nonce>-<seq>` or `.../s-.../l/w`).
    path: PathBuf,
    /// Outer private per-session directory removed on drop.
    cleanup: PathBuf,
}

impl SessionScratch {
    fn create(host: Arc<dyn Host>, source: &Path, build: &Path) -> Option<Self> {
        let user_root = isolated_scratch_parent(host.as_ref(), source, build)?;
        reap_scratch(host.as_ref(), &user_root);
        let pid = host.system().pid;
        for _ in 0..16 {
            let seq = NEXT_SESSION_SCRATCH.fetch_add(1, Ordering::Relaxed);
            let nonce = RandomState::new().hash_one((pid, seq));
            let session = user_root.join(format!("s-{pid:x}-{nonce:016x}-{seq:x}"));
            match host.create_private_dir(&session) {
                Ok(()) => {
                    let path = ensure_aliased_scratch_root(host.as_ref(), &session);
                    return Some(Self {
                        host,
                        path,
                        cleanup: session,
                    });
                }
                Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for SessionScratch {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.cleanup);
    }
}

/// Keep the worker scratch root strictly inside the private `session` directory while
/// ensuring `Token::Scratch` (`.../l/w`) and `Token::CanonicalScratch` (`.../r/w`) have
/// distinct spellings on non-Windows hosts even when the user's `TMPDIR` is canonical.
fn ensure_aliased_scratch_root(host: &dyn Host, session: &Path) -> PathBuf {
    if host.system().sysname == b"Windows" {
        return session.to_path_buf();
    }
    if host
        .canonicalize(session)
        .is_ok_and(|canon| canon != session)
    {
        return session.to_path_buf();
    }
    let real = session.join("r");
    let link = session.join("l");
    let work = link.join("w");
    if host.create_private_dir(&real).is_ok()
        && host.symlink(&real, &link).is_ok()
        && host.create_private_dir(&work).is_ok()
        && host
            .metadata(&work, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
        && host.canonicalize(&work).is_ok_and(|canon| canon != work)
    {
        return work;
    }
    let _ = host.remove_dir_all(&work);
    let _ = host.remove_file(&link);
    let _ = host.remove_dir_all(&real);
    session.to_path_buf()
}

/// Active background speculative lookahead pool and its isolated scratch tree.
pub(super) struct ActiveProbePool {
    // Declared before `scratch` so workers are cancelled and joined before the
    // session scratch directory is removed on drop.
    pool: ProbePool,
    scratch: SessionScratch,
}

impl ActiveProbePool {
    pub(super) fn drop_speculative_pending(&self) {
        self.pool.drop_speculative_pending();
    }

    pub(super) fn finish(self, intervals: Option<&CompileIntervals>, build: &Path) {
        let host = Arc::clone(&self.scratch.host);
        self.pool.shutdown();
        drop(self.scratch);
        if let Some(intervals) = intervals {
            let _ = intervals.write(host.as_ref(), build);
        }
    }
}

fn isolated_scratch_parent(host: &dyn Host, source: &Path, build: &Path) -> Option<PathBuf> {
    let uid_tag = host
        .effective_uid()
        .map_or_else(|| "user".to_owned(), |uid| uid.to_string());
    let leaf = format!("wefti-spec-{uid_tag}");
    let canon_source = host.canonicalize(source).ok();
    let canon_build = host.canonicalize(build).ok();

    let mut candidates: Vec<PathBuf> = Vec::new();
    for key in [b"TMPDIR".as_slice(), b"TEMP", b"TMP", b"XDG_RUNTIME_DIR"] {
        if let Some(value) = host.env_get(key).filter(|v| !v.is_empty()) {
            candidates.push(path::to_native(&value));
        }
    }
    if host.system().sysname == b"Windows" {
        if let Some(local) = host.env_get(b"LOCALAPPDATA").filter(|v| !v.is_empty()) {
            candidates.push(path::to_native(&local).join("Temp"));
        }
        candidates.push(PathBuf::from("C:/Temp"));
    } else {
        candidates.push(PathBuf::from("/tmp"));
    }

    for base in candidates {
        if !base.is_absolute() || base.components().any(|part| part == Component::ParentDir) {
            continue;
        }
        let parent = base.join(&leaf);
        if parent.starts_with(build) || parent.starts_with(source) {
            continue;
        }
        if !host
            .metadata(&base, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
            && host.create_dir_all(&base).is_err()
        {
            continue;
        }
        let ready = match host.create_private_dir(&parent) {
            Ok(()) => true,
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => {
                host.metadata(&parent, Follow::No).is_ok_and(|meta| {
                    meta.kind == FileKind::Dir
                        && (host.effective_uid().is_none() || meta.mode & 0o077 == 0)
                })
            }
            Err(_) => false,
        };
        if !ready {
            continue;
        }
        let canon_parent = host
            .canonicalize(&parent)
            .ok()
            .unwrap_or_else(|| parent.clone());
        let overlaps_visible = canon_build
            .as_deref()
            .is_some_and(|dir| canon_parent.starts_with(dir))
            || canon_source
                .as_deref()
                .is_some_and(|dir| canon_parent.starts_with(dir))
            || canon_parent.starts_with(build)
            || canon_parent.starts_with(source);
        if !overlaps_visible {
            return Some(parent);
        }
    }
    None
}

impl ProbeRuntime {
    pub(super) fn start_pool(&self, cx: &Cx<'_>) {
        if matches!(self.mode, ProbeCacheMode::Verify | ProbeCacheMode::ReadOnly)
            || cx.observes_command_execution()
            || self.pool_started.set(()).is_err()
        {
            return;
        }
        let host = self.host.as_ref();
        if host
            .env_get(b"WEFTI_ORACLE_MODE")
            .is_some_and(|value| value == b"1")
        {
            return;
        }
        if job_limit(host, 0, self.probe_jobs).requested <= 1 {
            return;
        }
        let memory = physical_memory(host);
        let limit = job_limit(host, memory, self.probe_jobs);
        let cancel = self.cancel.clone().unwrap_or_default();
        if self.mode == ProbeCacheMode::ReadWrite
            && limit.effective > 1
            && let Some(publisher) = ProbePublisher::spawn(
                Arc::clone(&self.host),
                self.store.clone(),
                Arc::clone(&self.cache),
                cancel.clone(),
                Arc::clone(&self.store_generation),
            )
        {
            let queue = publisher.queue();
            *self
                .publish_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(queue);
            let previous = self
                .publisher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .replace(publisher);
            if let Some(previous) = previous {
                previous.finish(false);
            }
        }
        let Some(scratch) =
            SessionScratch::create(Arc::clone(&self.host), &self.source, &self.build)
        else {
            return;
        };
        let context = Arc::new(OwnedWorkerContext {
            host: Arc::clone(&self.host),
            store: self.store.clone(),
            cache: Arc::clone(&self.cache),
            scratch_root: scratch.path.clone(),
            process_verifier: None,
            store_generation: Arc::clone(&self.store_generation),
        });
        let pool = ProbePool::spawn(context, memory, self.probe_jobs, cancel);
        let previous = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(ActiveProbePool { pool, scratch });
        if let Some(previous) = previous {
            previous.finish(None, &self.build);
        }
    }

    pub(super) fn probe_queue(&self) -> Option<ProbeQueue> {
        Some(self.pool.lock().ok()?.as_ref()?.pool.queue())
    }

    pub(in crate::configure) fn end_configure(&self, ok: bool) {
        if ok {
            self.drop_speculative_pending();
        } else {
            self.finish_pool(false);
        }
    }

    /// Drop the queued speculative jobs. A running job completes, and
    /// [`Self::finish_pool`] joins it.
    pub(in crate::configure) fn drop_speculative_pending(&self) {
        let slot = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pool) = slot.as_ref() {
            pool.drop_speculative_pending();
        }
    }

    pub(in crate::configure) fn finish_pool(&self, complete: bool) {
        // A cold configure never waits for the sandbox: the certifier drops its
        // queue and waits only a short time for the running certification.
        self.certifier().finish(if complete {
            super::super::cache::receipts::DRAIN_LIMIT
        } else {
            std::time::Duration::ZERO
        });
        self.cancel_prefetch();
        if complete && self.mode == ProbeCacheMode::ReadWrite {
            self.cache.memo.save_persistent_digests(self.host.as_ref());
        }
        if !complete {
            // Cancel queued store publication FIRST on failure so writes stop immediately
            // before waiting for speculative lookahead workers to join.
            *self
                .publish_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            let publisher = self
                .publisher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(publisher) = publisher {
                publisher.finish(false);
            }
        }
        let pool = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pool) = pool {
            pool.finish(
                complete.then_some(self.intervals.as_deref()).flatten(),
                &self.build,
            );
        }
        if complete {
            *self
                .publish_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            let publisher = self
                .publisher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(publisher) = publisher {
                publisher.finish(true);
            }
        }
        self.join_prefetch();
        self.report_stats();
    }
}

/// Side-effect-free lookup view anchored at an enclosing caller's variable scope depth so
/// inner module function locals never shadow caller variables during speculative lookahead.
struct CallerLookup<'a> {
    cx: &'a Cx<'a>,
    scope_depth: usize,
}

impl VarLookup for CallerLookup<'_> {
    fn var(&self, name: &[u8]) -> Option<&[u8]> {
        self.cx
            .peek_var_at_depth(self.scope_depth, name)
            .map(|value| value.as_slice())
    }

    fn cache_var(&self, name: &[u8]) -> Option<&[u8]> {
        self.cx.peek_cache_var(name).map(|value| value.as_slice())
    }

    fn is_builtin(&self, name: &[u8]) -> bool {
        self.cx.is_builtin(name)
    }
}

fn collect_caller_candidates(
    cx: &Cx<'_>,
    skip_calls: usize,
    kind: ProbeKind,
) -> Option<(usize, Vec<ExpandedProbeCandidate>)> {
    let (current, remaining, caller_depth, foreach_frame) = cx.caller_lookahead(skip_calls)?;
    let lookup = CallerLookup {
        cx,
        scope_depth: caller_depth,
    };
    let mut upcoming = Vec::new();
    let straight = lookahead_expanded(&lookup, Some(current), remaining, |candidate_kind, _, _| {
        candidate_kind == kind
    });
    upcoming.extend(straight.into_iter().skip(1));
    if let Some(frame) = foreach_frame {
        let loop_upcoming =
            lookahead_foreach(&lookup, caller_depth, &frame, |candidate_kind, _, _| {
                candidate_kind == kind
            });
        upcoming.extend(loop_upcoming);
    }
    Some((caller_depth, upcoming))
}

impl PreparedProbe {
    pub(in crate::configure::try_compile) fn queue(
        &self,
        cx: &Cx<'_>,
        signature: &Signature<'_>,
        target: Option<&[u8]>,
        child: &ChildConfig,
        directory: &Path,
    ) {
        if cx.observes_command_execution() || cx.trace_config().is_some() {
            return;
        }
        let Some(queue) = self.runtime.probe_queue() else {
            return;
        };
        if !queue.has_capacity() {
            return;
        }
        let Signature::Sources { sources, .. } = signature else {
            return;
        };
        let Some(target) = target.and_then(|target| std::str::from_utf8(target).ok()) else {
            return;
        };

        // 1. Stock `check_include_file` (straight-line or active `foreach()`):
        //    `self.recipe` already carries the exact `CMakeLists.txt`, seed, and
        //    compiler evidence; only `CheckIncludeFile.c` changes per header.
        if let [Source::Variable(source_name, var_name)] = sources.as_slice()
            && *source_name == b"CheckIncludeFile.c"
            && *var_name == b"_CIF_SOURCE_CONTENT"
            && let Some((caller_depth, upcoming)) =
                collect_caller_candidates(cx, 1, ProbeKind::IncludeFile)
            && !upcoming.is_empty()
            && is_stock_check_include_file_call(cx, caller_depth)
        {
            self.submit_check_include_file_candidates(
                cx,
                &queue,
                target,
                child,
                directory,
                caller_depth,
                upcoming,
            );
            return;
        }

        // 2. Stock `check_symbol_exists` (straight-line or active `foreach()`):
        //    `self.recipe` already carries the exact `CMakeLists.txt`, seed, and
        //    compiler evidence; only `CheckSymbolExists.c` / `.cxx` changes per symbol.
        if let [Source::Variable(source_name, var_name)] = sources.as_slice()
            && matches!(
                *source_name,
                b"CheckSymbolExists.c" | b"CheckSymbolExists.cxx"
            )
            && *var_name == b"_CSE_SOURCE"
            && let Some((caller_depth, upcoming)) =
                collect_caller_candidates(cx, 2, ProbeKind::SymbolExists)
            && !upcoming.is_empty()
            && is_stock_check_symbol_exists_call(cx, caller_depth)
        {
            self.submit_check_symbol_exists_candidates(
                cx,
                &queue,
                target,
                child,
                directory,
                caller_depth,
                source_name,
                upcoming,
            );
            return;
        }

        // 3. Stock `check_c_compiler_flag` / `check_cxx_compiler_flag` and
        //    `check_c_source_compiles` / `check_cxx_source_compiles`
        //    (straight-line or active `foreach()`): check `CheckCompilerFlag` (`skip_calls = 3`)
        //    before `CheckSourceCompiles` (`skip_calls = 2`) since both use `src.c`/`src.cxx`
        //    with `_source`.
        if let [Source::Variable(source_name, var_name)] = sources.as_slice()
            && matches!(*source_name, b"src.c" | b"src.cxx")
            && *var_name == b"_source"
        {
            let flag_kind = if *source_name == b"src.cxx" {
                ProbeKind::CxxCompilerFlag
            } else {
                ProbeKind::CCompilerFlag
            };
            if let Some((caller_depth, upcoming)) = collect_caller_candidates(cx, 3, flag_kind)
                && !upcoming.is_empty()
                && is_stock_check_compiler_flag_call(cx, caller_depth, flag_kind)
            {
                self.submit_check_compiler_flag_candidates(
                    cx,
                    &queue,
                    target,
                    child,
                    directory,
                    caller_depth,
                    flag_kind,
                    upcoming,
                );
                return;
            }
            let src_kind = if *source_name == b"src.cxx" {
                ProbeKind::CxxSourceCompiles
            } else {
                ProbeKind::CSourceCompiles
            };
            if let Some((caller_depth, upcoming)) = collect_caller_candidates(cx, 2, src_kind)
                && !upcoming.is_empty()
                && is_stock_check_source_compiles_call(cx, caller_depth, src_kind)
            {
                self.submit_check_source_compiles_candidates(
                    cx,
                    &queue,
                    target,
                    child,
                    directory,
                    caller_depth,
                    source_name,
                    src_kind,
                    upcoming,
                );
                return;
            }
        }

        // 3b. Stock `check_function_exists` (straight-line or active `foreach()`):
        //     `CheckFunctionExists.c` / `.cxx` is constant; only
        //     `CHECK_FUNCTION_EXISTS=<fn>` in `target_compile_definitions` changes.
        if let [Source::Copy(source_name, _)] = sources.as_slice()
            && matches!(
                *source_name,
                b"CheckFunctionExists.c" | b"CheckFunctionExists.cxx"
            )
            && let Some((caller_depth, upcoming)) =
                collect_caller_candidates(cx, 1, ProbeKind::FunctionExists)
            && !upcoming.is_empty()
            && is_stock_check_function_exists_call(cx, caller_depth)
        {
            self.submit_check_function_exists_candidates(
                cx,
                &queue,
                target,
                child,
                directory,
                caller_depth,
                source_name,
                upcoming,
            );
            return;
        }

        // 4. Direct `try_compile` (`SOURCE_FROM_CONTENT` or `SOURCE_FROM_VAR`): straight-line
        //    expanded lookahead plus active `foreach()` loop iterations when directly inside
        //    the loop body.
        if matches!(
            sources.as_slice(),
            [Source::Content(..) | Source::Variable(..)]
        ) {
            let mut candidates: Vec<(BString, BString)> = Vec::new();
            if let Some((current, remaining)) = cx.lookahead() {
                let batch = lookahead_expanded(cx, Some(current), remaining, |kind, cmd, _| {
                    kind == ProbeKind::TryCompile && cx.is_builtin(&cmd.lower)
                });
                for candidate in batch.into_iter().skip(1) {
                    if let ExpandedProbeSpec::TryCompile { filename, content } = candidate.spec
                        && compiler::admit_source(&filename, &content)
                    {
                        candidates.push((filename, content));
                    }
                }
            }
            if cx.cur_cmd_in_foreach()
                && let Some(frame) = cx.foreach_lookahead()
            {
                let upcoming =
                    lookahead_foreach(cx, cx.var_scope_depth(), &frame, |kind, cmd, _| {
                        kind == ProbeKind::TryCompile && cx.is_builtin(&cmd.lower)
                    });
                for candidate in upcoming {
                    if let ExpandedProbeSpec::TryCompile { filename, content } = candidate.spec
                        && compiler::admit_source(&filename, &content)
                    {
                        candidates.push((filename, content));
                    }
                }
            }
            if !candidates.is_empty() {
                self.submit_try_compile_candidates(
                    cx, &queue, target, child, directory, candidates,
                );
            }
        }
    }

    fn submit_try_compile_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        candidates: Vec<(BString, BString)>,
    ) {
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let input_bindings = self.recipe.bindings.without_canonical_scratch();
        let template = super::TemplateCapture::new(&input_bindings);
        // `self.recipe` does not change in this loop, so hash it at most once.
        let mut current_key = None;
        for (name, content) in candidates {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let Some((project, language)) = super::super::project::render_literal_probe(
                cx,
                &directory.join(path::to_native(&name)),
                target,
            ) else {
                continue;
            };
            let Some(project) = template.capture(&project) else {
                continue;
            };
            let (defines, enabled_languages) = child.seed_inputs();
            let Some((seed, bound)) = super::seed_digest_peek(
                cx,
                &child.diag_state(),
                defines,
                enabled_languages,
                &[language],
                &template,
                self.runtime.host.as_ref(),
            ) else {
                continue;
            };
            let Some(source) = Templated::literal(&content) else {
                continue;
            };
            let (tools, verifier) = if compiler::source_language(&name) == Some(self.compiler.cxx())
                && !self.compiler.has_external_source()
            {
                if !self.compiler.confines_speculative_writes() {
                    continue;
                }
                (self.recipe.tools.clone(), Arc::clone(&self.compiler))
            } else {
                let Some(selected) = compiler::ProbeCompiler::select_speculative(
                    Arc::clone(&self.runtime.journal_host),
                    cx,
                    &self.runtime.compiler,
                    &name,
                    &self.runtime.cache.memo,
                    &self.compiler,
                    &env_snapshot,
                ) else {
                    continue;
                };
                if !selected.verifier.confines_speculative_writes() {
                    continue;
                }
                (selected.identity, selected.verifier)
            };
            let mut recipe = self.recipe.clone();
            recipe.files = [(BString::from("CMakeLists.txt"), project), (name, source)].into();
            recipe.tools = tools;
            recipe.seed = seed;
            let current = *current_key.get_or_insert_with(|| compute_probe_key(&self.recipe));
            if compute_probe_key(&recipe) == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                verifier,
                target,
                child,
                bound,
                false,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_check_include_file_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        caller_depth: usize,
        upcoming: Vec<ExpandedProbeCandidate>,
    ) {
        if self.compiler.cxx()
            || self.compiler.has_external_source()
            || !self.compiler.confines_speculative_writes()
        {
            return;
        }
        let cmake_root = match cx.peek_var(b"CMAKE_ROOT") {
            Some(root) if !root.is_empty() => path::to_native(root),
            _ => cx.cmake_root().to_path_buf(),
        };
        let template_path = cmake_root.join("Modules/CheckIncludeFile.c.in");
        let Ok(template_bytes) = self
            .runtime
            .host
            .read(&template_path, ReadRange::All { limit: 64 * 1024 })
        else {
            return;
        };
        let placeholder = b"${CHECK_INCLUDE_FILE_VAR}";
        let Some(pos) = template_bytes
            .windows(placeholder.len())
            .position(|window| window == placeholder)
        else {
            return;
        };
        let (Some(prefix), Some(suffix)) = (
            template_bytes.get(..pos),
            template_bytes.get(pos.saturating_add(placeholder.len())..),
        ) else {
            return;
        };
        // Reject unexpected extra variable references or escapes in a modified template.
        if prefix.contains(&b'$')
            || prefix.contains(&b'@')
            || prefix.contains(&b'\\')
            || suffix.contains(&b'$')
            || suffix.contains(&b'@')
            || suffix.contains(&b'\\')
        {
            return;
        }
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let current = compute_probe_key(&self.recipe);
        for candidate in upcoming {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let ExpandedProbeSpec::IncludeFile { header } = candidate.spec else {
                continue;
            };
            // Skip headers whose result variable is already defined (`if(NOT DEFINED ...)`).
            if cx
                .peek_var_at_depth(caller_depth, &candidate.result)
                .is_some()
                || !safe_include_header(&header)
            {
                continue;
            }
            let mut content = Vec::with_capacity(
                prefix
                    .len()
                    .saturating_add(header.len())
                    .saturating_add(suffix.len()),
            );
            content.extend_from_slice(prefix);
            content.extend_from_slice(&header);
            content.extend_from_slice(suffix);
            if !compiler::admit_source(b"CheckIncludeFile.c", &content) {
                continue;
            }
            let Some(source) = Templated::literal(&content) else {
                continue;
            };
            let mut recipe = self.recipe.clone();
            recipe
                .files
                .insert(BString::from("CheckIncludeFile.c"), source);
            let key = compute_probe_key(&recipe);
            if key == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                Arc::clone(&self.compiler),
                target,
                child,
                self.bound.clone(),
                true,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_check_symbol_exists_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        caller_depth: usize,
        source_name: &[u8],
        upcoming: Vec<ExpandedProbeCandidate>,
    ) {
        let expect_cxx = source_name == b"CheckSymbolExists.cxx";
        if self.compiler.cxx() != expect_cxx
            || self.compiler.has_external_source()
            || !self.compiler.confines_speculative_writes()
        {
            return;
        }
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let current = compute_probe_key(&self.recipe);
        for candidate in upcoming {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let ExpandedProbeSpec::SymbolExists { symbol, headers } = candidate.spec else {
                continue;
            };
            // `CheckSymbolExists.cmake` skips when defined and not equal to its own name.
            if cx
                .peek_var_at_depth(caller_depth, &candidate.result)
                .is_some_and(|value| value.as_slice() != candidate.result.as_slice())
            {
                continue;
            }
            let Some(content) = render_check_symbol_exists_source(&symbol, &headers) else {
                continue;
            };
            if !compiler::admit_source(source_name, &content) {
                continue;
            }
            let Some(source) = Templated::literal(&content) else {
                continue;
            };
            let mut recipe = self.recipe.clone();
            recipe.files.insert(BString::from(source_name), source);
            let key = compute_probe_key(&recipe);
            if key == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                Arc::clone(&self.compiler),
                target,
                child,
                self.bound.clone(),
                true,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_check_compiler_flag_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        caller_depth: usize,
        kind: ProbeKind,
        upcoming: Vec<ExpandedProbeCandidate>,
    ) {
        let expect_cxx = kind == ProbeKind::CxxCompilerFlag;
        if self.compiler.cxx() != expect_cxx
            || self.compiler.has_external_source()
            || !self.compiler.confines_speculative_writes()
        {
            return;
        }
        let Some(current_var) = cx.peek_var(b"_var") else {
            return;
        };
        let current_flag = cx
            .peek_var(b"CMAKE_REQUIRED_DEFINITIONS")
            .map_or(&[][..], |value| value.as_slice());
        let Some(current_lists) = self
            .recipe
            .files
            .get(b"CMakeLists.txt".as_slice())
            .and_then(|template| template.render_bounded(&self.recipe.bindings, 1 << 20))
        else {
            return;
        };
        let Some((prefix, suffix)) =
            split_flag_project_lists(&current_lists, target, current_var, current_flag)
        else {
            return;
        };

        let input_bindings = self.recipe.bindings.without_canonical_scratch();
        let template = super::TemplateCapture::new(&input_bindings);
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let current = compute_probe_key(&self.recipe);
        for candidate in upcoming {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let flag = match (&candidate.spec, kind) {
                (ExpandedProbeSpec::CCompilerFlag { flag }, ProbeKind::CCompilerFlag)
                | (ExpandedProbeSpec::CxxCompilerFlag { flag }, ProbeKind::CxxCompilerFlag) => flag,
                _ => continue,
            };
            if cx
                .peek_var_at_depth(caller_depth, &candidate.result)
                .is_some()
            {
                continue;
            }
            let Some(block) = render_flag_compile_block(target, &candidate.result, flag) else {
                continue;
            };
            let mut next_lists = Vec::with_capacity(
                prefix
                    .len()
                    .saturating_add(block.len())
                    .saturating_add(suffix.len()),
            );
            next_lists.extend_from_slice(prefix);
            next_lists.extend_from_slice(&block);
            next_lists.extend_from_slice(suffix);
            let Some(project) = template.capture(&next_lists) else {
                continue;
            };
            let mut recipe = self.recipe.clone();
            recipe
                .files
                .insert(BString::from("CMakeLists.txt"), project);
            let key = compute_probe_key(&recipe);
            if key == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                Arc::clone(&self.compiler),
                target,
                child,
                self.bound.clone(),
                true,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_check_source_compiles_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        caller_depth: usize,
        source_name: &[u8],
        kind: ProbeKind,
        upcoming: Vec<ExpandedProbeCandidate>,
    ) {
        let expect_cxx = kind == ProbeKind::CxxSourceCompiles;
        if self.compiler.cxx() != expect_cxx
            || self.compiler.has_external_source()
            || !self.compiler.confines_speculative_writes()
        {
            return;
        }
        let Some(current_var) = cx.peek_var(b"_var") else {
            return;
        };
        let Some(current_lists) = self
            .recipe
            .files
            .get(b"CMakeLists.txt".as_slice())
            .and_then(|template| template.render_bounded(&self.recipe.bindings, 1 << 20))
        else {
            return;
        };
        let Some((prefix, suffix)) = split_first_compile_def(&current_lists, target, current_var)
        else {
            return;
        };

        let input_bindings = self.recipe.bindings.without_canonical_scratch();
        let template = super::TemplateCapture::new(&input_bindings);
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let current = compute_probe_key(&self.recipe);
        for candidate in upcoming {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let source_body = match (&candidate.spec, kind) {
                (ExpandedProbeSpec::CSourceCompiles { source }, ProbeKind::CSourceCompiles)
                | (ExpandedProbeSpec::CxxSourceCompiles { source }, ProbeKind::CxxSourceCompiles) => {
                    source
                }
                _ => continue,
            };
            if cx
                .peek_var_at_depth(caller_depth, &candidate.result)
                .is_some()
            {
                continue;
            }
            if !valid_compile_def_ident(&candidate.result) {
                continue;
            }
            let mut def_arg = Vec::with_capacity(2 + candidate.result.len());
            def_arg.extend_from_slice(b"-D");
            def_arg.extend_from_slice(&candidate.result);
            if !compiler::admit_definition(&def_arg) {
                continue;
            }
            let mut content = Vec::with_capacity(source_body.len().saturating_add(1));
            content.extend_from_slice(source_body);
            content.push(b'\n');
            if !compiler::admit_source(source_name, &content) {
                continue;
            }
            let Some(source) = Templated::literal(&content) else {
                continue;
            };
            let mut next_lists = BString::default();
            next_lists.extend_from_slice(prefix);
            write_bracket_arg(&mut next_lists, &candidate.result);
            next_lists.extend_from_slice(suffix);
            let Some(project) = template.capture(&next_lists) else {
                continue;
            };
            let mut recipe = self.recipe.clone();
            recipe
                .files
                .insert(BString::from("CMakeLists.txt"), project);
            recipe.files.insert(BString::from(source_name), source);
            let key = compute_probe_key(&recipe);
            if key == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                Arc::clone(&self.compiler),
                target,
                child,
                self.bound.clone(),
                true,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_check_function_exists_candidates(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        target: &str,
        child: &ChildConfig,
        directory: &Path,
        caller_depth: usize,
        source_name: &[u8],
        upcoming: Vec<ExpandedProbeCandidate>,
    ) {
        let expect_cxx = source_name == b"CheckFunctionExists.cxx";
        if self.compiler.cxx() != expect_cxx
            || self.compiler.has_external_source()
            || !self.compiler.confines_speculative_writes()
        {
            return;
        }
        let Some(current_lists) = self
            .recipe
            .files
            .get(b"CMakeLists.txt".as_slice())
            .and_then(|template| template.render_bounded(&self.recipe.bindings, 1 << 20))
        else {
            return;
        };
        let Some((prefix, suffix)) =
            split_first_compile_def_prefix(&current_lists, target, b"CHECK_FUNCTION_EXISTS=")
        else {
            return;
        };

        let input_bindings = self.recipe.bindings.without_canonical_scratch();
        let template = super::TemplateCapture::new(&input_bindings);
        let max_fanout = speculation_fanout_limit(cx);
        let mut submitted = 0usize;
        let env_snapshot = self.runtime.env_snapshot();
        let environment = env_snapshot.raw.to_vec();
        let current = compute_probe_key(&self.recipe);
        for candidate in upcoming {
            if submitted >= max_fanout || !queue.has_capacity() {
                break;
            }
            let ExpandedProbeSpec::FunctionExists { function } = candidate.spec else {
                continue;
            };
            if cx
                .peek_var_at_depth(caller_depth, &candidate.result)
                .is_some_and(|value| value.as_slice() != candidate.result.as_slice())
            {
                continue;
            }
            if !safe_c_function_name(&function) {
                continue;
            }
            let mut def_value =
                Vec::with_capacity(b"CHECK_FUNCTION_EXISTS=".len() + function.len());
            def_value.extend_from_slice(b"CHECK_FUNCTION_EXISTS=");
            def_value.extend_from_slice(&function);
            let mut def_arg = Vec::with_capacity(2 + def_value.len());
            def_arg.extend_from_slice(b"-D");
            def_arg.extend_from_slice(&def_value);
            if !compiler::admit_definition(&def_arg) {
                continue;
            }
            let mut next_lists = BString::default();
            next_lists.extend_from_slice(prefix);
            write_bracket_arg(&mut next_lists, &def_value);
            next_lists.extend_from_slice(suffix);
            let Some(project) = template.capture(&next_lists) else {
                continue;
            };
            let mut recipe = self.recipe.clone();
            recipe
                .files
                .insert(BString::from("CMakeLists.txt"), project);
            let key = compute_probe_key(&recipe);
            if key == current {
                continue;
            }
            self.enqueue_recipe(
                cx,
                queue,
                recipe,
                environment.clone(),
                Arc::clone(&self.compiler),
                target,
                child,
                self.bound.clone(),
                true,
                directory.as_os_str().len(),
            );
            submitted += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_recipe(
        &self,
        cx: &Cx<'_>,
        queue: &ProbeQueue,
        recipe: ProbeRecipe,
        environment: Vec<(BString, BString)>,
        compiler: Arc<compiler::CompilerEvidence>,
        target: &str,
        child: &ChildConfig,
        bound: std::collections::BTreeSet<PathBuf>,
        allow_failure: bool,
        target_dir_len: usize,
    ) {
        enqueue_planned(
            &self.runtime,
            cx,
            queue,
            PlannedJob {
                recipe,
                environment,
                compiler,
                target,
                child,
                bound,
                allow_failure,
                target_dir_len,
                wrapper: false,
            },
        );
    }
}

/// A speculative probe for [`enqueue_planned`].
pub(super) struct PlannedJob<'a> {
    pub(super) recipe: ProbeRecipe,
    /// The complete environment of the test project.
    pub(super) environment: Vec<(BString, BString)>,
    pub(super) compiler: Arc<compiler::CompilerEvidence>,
    pub(super) target: &'a str,
    pub(super) child: &'a ChildConfig,
    /// Platform files whose contents the seed binds.
    pub(super) bound: std::collections::BTreeSet<PathBuf>,
    /// A failed build is a result that the foreground can take.
    pub(super) allow_failure: bool,
    /// The length of the scratch directory of the planned probe.
    pub(super) target_dir_len: usize,
    /// Wrapper speculation planned the job. A rejection of such a job counts in
    /// the wrapper statistics, not in the statistics of the pool.
    pub(super) wrapper: bool,
}

/// Queue `job` on the speculative pool. Return whether the pool queued it.
pub(super) fn enqueue_planned(
    runtime: &ProbeRuntime,
    cx: &Cx<'_>,
    queue: &ProbeQueue,
    job: PlannedJob<'_>,
) -> bool {
    let PlannedJob {
        recipe,
        environment,
        compiler,
        target,
        child,
        bound,
        allow_failure,
        target_dir_len,
        wrapper,
    } = job;
    if !compiler.confines_speculative_writes() {
        return false;
    }
    let host = Arc::clone(&runtime.journal_host);
    let memo = Arc::clone(&runtime.cache.memo);
    let target = BString::from(target);
    let child_bytes = child.retained_bytes();
    let child = child.clone();
    let intervals = runtime.intervals.clone();
    let facts = cx
        .session_data::<Arc<crate::configure::build_tool_facts::BuildToolFacts>>()
        .cloned();
    let submit = if wrapper {
        ProbeQueue::submit_uncounted
    } else {
        ProbeQueue::submit
    };
    submit(
        queue,
        recipe,
        environment,
        Some(Box::new(move |scratch, recipe, environment, budget| {
            let execution = SpeculativeExecution {
                host,
                compiler,
                memo,
                target,
                child,
                bound,
                intervals,
                facts,
                allow_failure,
                target_dir_len,
            };
            execution.run(scratch, recipe, environment, budget)
        })),
        child_bytes,
    )
}

pub(super) fn speculation_fanout_limit(cx: &Cx<'_>) -> usize {
    (cx.host().system().cpu_count as usize)
        .saturating_sub(1)
        .max(1)
}

fn valid_compile_def_ident(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn safe_c_function_name(value: &[u8]) -> bool {
    let Some((&first, rest)) = value.split_first() else {
        return false;
    };
    value.len() <= 256
        && (first.is_ascii_alphabetic() || first == b'_')
        && rest
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_stock_check_source_compiles_call(cx: &Cx<'_>, caller_depth: usize, kind: ProbeKind) -> bool {
    if !is_stock_check_common(cx, caller_depth) {
        return false;
    }
    let (wrapper_mod, wrapper_cmd) = match kind {
        ProbeKind::CSourceCompiles => (
            "CheckCSourceCompiles.cmake",
            b"check_c_source_compiles".as_slice(),
        ),
        ProbeKind::CxxSourceCompiles => (
            "CheckCXXSourceCompiles.cmake",
            b"check_cxx_source_compiles".as_slice(),
        ),
        _ => return false,
    };
    let (Some(wrapper_canon), Some(compiles_canon)) = (
        canonical_module(cx, wrapper_mod),
        canonical_module(cx, "Internal/CheckSourceCompiles.cmake"),
    ) else {
        return false;
    };
    let backtrace = cx.backtrace();
    let mut frames = backtrace.frames();
    let (Some(f0), Some(f1)) = (frames.next(), frames.next()) else {
        return false;
    };
    let host = cx.host();
    if !host
        .canonicalize(&path::to_native(&f0.file))
        .is_ok_and(|canon| canon == compiles_canon)
        || !host
            .canonicalize(&path::to_native(&f1.file))
            .is_ok_and(|canon| canon == wrapper_canon)
    {
        return false;
    }
    command_defined_in(cx, wrapper_cmd, &wrapper_canon)
        && command_defined_in(cx, b"cmake_check_source_compiles", &compiles_canon)
}

fn is_stock_check_function_exists_call(cx: &Cx<'_>, caller_depth: usize) -> bool {
    if !is_stock_check_common(cx, caller_depth) {
        return false;
    }
    let Some(expected_canon) = canonical_module(cx, "CheckFunctionExists.cmake") else {
        return false;
    };
    let backtrace = cx.backtrace();
    let Some(frame) = backtrace.top() else {
        return false;
    };
    cx.host()
        .canonicalize(&path::to_native(&frame.file))
        .is_ok_and(|canon| canon == expected_canon)
        && command_defined_in(cx, b"check_function_exists", &expected_canon)
}

/// Split `lists` around the exact bracket-quoted `expected_value` appearing as the first
/// argument of `target_compile_definitions(<target> PRIVATE ...)`.
fn split_first_compile_def<'a>(
    lists: &'a [u8],
    target: &str,
    expected_value: &[u8],
) -> Option<(&'a [u8], &'a [u8])> {
    let header = format!("target_compile_definitions({target} PRIVATE ");
    let mut expected_arg = BString::default();
    write_bracket_arg(&mut expected_arg, expected_value);
    let mut needle = Vec::with_capacity(header.len() + expected_arg.len());
    needle.extend_from_slice(header.as_bytes());
    needle.extend_from_slice(&expected_arg);
    let mut match_pos = None;
    let mut offset = 0usize;
    while let Some(rel) = lists
        .get(offset..)?
        .windows(needle.len())
        .position(|window| window == needle.as_slice())
    {
        let pos = offset.saturating_add(rel);
        let at_line_start = pos == 0 || lists.get(pos - 1) == Some(&b'\n');
        let after = lists.get(pos + needle.len()).copied();
        if at_line_start && matches!(after, Some(b' ' | b')')) {
            if match_pos.is_some() {
                return None;
            }
            match_pos = Some(pos);
        }
        offset = pos.saturating_add(1);
    }
    let start = match_pos?;
    let arg_start = start.checked_add(header.len())?;
    let arg_end = start.checked_add(needle.len())?;
    Some((lists.get(..arg_start)?, lists.get(arg_end..)?))
}

/// Split `lists` around the first bracket-quoted argument of
/// `target_compile_definitions(<target> PRIVATE ...)` whose decoded value starts with `prefix`.
fn split_first_compile_def_prefix<'a>(
    lists: &'a [u8],
    target: &str,
    prefix: &[u8],
) -> Option<(&'a [u8], &'a [u8])> {
    let header = format!("target_compile_definitions({target} PRIVATE ");
    let header_bytes = header.as_bytes();
    let mut found = None;
    let mut offset = 0usize;
    while let Some(rel) = lists
        .get(offset..)?
        .windows(header_bytes.len())
        .position(|window| window == header_bytes)
    {
        let pos = offset.saturating_add(rel);
        if pos == 0 || lists.get(pos - 1) == Some(&b'\n') {
            if found.is_some() {
                return None;
            }
            found = Some(pos);
        }
        offset = pos.saturating_add(1);
    }
    let arg_start = found?.checked_add(header_bytes.len())?;
    let rest = lists.get(arg_start..)?;
    if rest.first() != Some(&b'[') {
        return None;
    }
    let eq_count = rest
        .get(1..)?
        .iter()
        .take_while(|&&byte| byte == b'=')
        .count();
    let open_len = 1 + eq_count + 1;
    if rest.get(open_len - 1) != Some(&b'[') {
        return None;
    }
    let mut close = Vec::with_capacity(open_len);
    close.push(b']');
    close.extend(std::iter::repeat_n(b'=', eq_count));
    close.push(b']');
    let body = rest.get(open_len..)?;
    let close_rel = body
        .windows(close.len())
        .position(|window| window == close.as_slice())?;
    let value = body.get(..close_rel)?;
    if !value.starts_with(prefix) {
        return None;
    }
    let arg_end = arg_start.checked_add(open_len + close_rel + close.len())?;
    let after = lists.get(arg_end).copied();
    if !matches!(after, Some(b' ' | b')')) {
        return None;
    }
    Some((lists.get(..arg_start)?, lists.get(arg_end..)?))
}

fn canonical_module(cx: &Cx<'_>, rel: &str) -> Option<PathBuf> {
    let host = cx.host();
    host.canonicalize(&cx.cmake_root().join("Modules").join(rel))
        .ok()
}

fn command_defined_in(cx: &Cx<'_>, name: &[u8], expected_canon: &Path) -> bool {
    let Some(def_file) = cx.user_command_file(name) else {
        return false;
    };
    cx.host()
        .canonicalize(&path::to_native(def_file))
        .is_ok_and(|canon| canon == expected_canon)
}

fn is_stock_check_common(cx: &Cx<'_>, caller_depth: usize) -> bool {
    // `Internal/CheckCommon.cmake` mutates `CMAKE_REQUIRED_FLAGS` across invocations when it
    // contains a semicolon (`string(REPLACE "\\;" "\\\\;" ...)` / `list(POP_FRONT ...)`).
    if cx
        .peek_var_at_depth(caller_depth, b"CMAKE_REQUIRED_FLAGS")
        .is_some_and(|value| value.contains(&b';'))
    {
        return false;
    }
    for builtin in [
        b"set".as_slice(),
        b"unset",
        b"file",
        b"string",
        b"list",
        b"message",
        b"cmake_policy",
        b"try_compile",
        b"get_property",
        b"cmake_parse_arguments",
    ] {
        if !cx.is_builtin(builtin) {
            return false;
        }
    }
    let Some(common_canon) = canonical_module(cx, "Internal/CheckCommon.cmake") else {
        return false;
    };
    for helper in [
        b"cmake_check_common_init_args".as_slice(),
        b"cmake_check_common_init_compile_args",
        b"cmake_check_common_init_compile_flags",
        b"cmake_check_common_init_include_directories",
        b"cmake_check_common_init_link_options",
        b"cmake_check_common_init_link_directories",
        b"cmake_check_common_cleanup",
    ] {
        if !command_defined_in(cx, helper, &common_canon) {
            return false;
        }
    }
    true
}

fn is_stock_check_include_file_call(cx: &Cx<'_>, caller_depth: usize) -> bool {
    if !is_stock_check_common(cx, caller_depth) {
        return false;
    }
    let Some(expected_canon) = canonical_module(cx, "CheckIncludeFile.cmake") else {
        return false;
    };
    let backtrace = cx.backtrace();
    let Some(frame) = backtrace.top() else {
        return false;
    };
    cx.host()
        .canonicalize(&path::to_native(&frame.file))
        .is_ok_and(|canon| canon == expected_canon)
        && command_defined_in(cx, b"check_include_file", &expected_canon)
}

fn is_stock_check_symbol_exists_call(cx: &Cx<'_>, caller_depth: usize) -> bool {
    if !is_stock_check_common(cx, caller_depth) {
        return false;
    }
    let Some(expected_canon) = canonical_module(cx, "CheckSymbolExists.cmake") else {
        return false;
    };
    let backtrace = cx.backtrace();
    let mut frames = backtrace.frames();
    let (Some(impl_frame), Some(outer_frame)) = (frames.next(), frames.next()) else {
        return false;
    };
    let host = cx.host();
    if !host
        .canonicalize(&path::to_native(&impl_frame.file))
        .is_ok_and(|canon| canon == expected_canon)
        || !host
            .canonicalize(&path::to_native(&outer_frame.file))
            .is_ok_and(|canon| canon == expected_canon)
    {
        return false;
    }
    for helper in [
        b"check_symbol_exists".as_slice(),
        b"__check_symbol_exists_impl",
        b"__check_symbol_exists_filter_flags",
        b"__check_symbol_exists_restore_flags",
    ] {
        if !command_defined_in(cx, helper, &expected_canon) {
            return false;
        }
    }
    true
}

fn is_stock_check_compiler_flag_call(cx: &Cx<'_>, caller_depth: usize, kind: ProbeKind) -> bool {
    if !is_stock_check_common(cx, caller_depth) {
        return false;
    }
    let (wrapper_mod, wrapper_cmd) = match kind {
        ProbeKind::CCompilerFlag => (
            "CheckCCompilerFlag.cmake",
            b"check_c_compiler_flag".as_slice(),
        ),
        ProbeKind::CxxCompilerFlag => (
            "CheckCXXCompilerFlag.cmake",
            b"check_cxx_compiler_flag".as_slice(),
        ),
        _ => return false,
    };
    let (
        Some(wrapper_canon),
        Some(flag_canon),
        Some(compiles_canon),
        Some(common_cfg_canon),
        Some(patterns_canon),
    ) = (
        canonical_module(cx, wrapper_mod),
        canonical_module(cx, "Internal/CheckCompilerFlag.cmake"),
        canonical_module(cx, "Internal/CheckSourceCompiles.cmake"),
        canonical_module(cx, "Internal/CheckFlagCommonConfig.cmake"),
        canonical_module(cx, "CMakeCheckCompilerFlagCommonPatterns.cmake"),
    )
    else {
        return false;
    };
    let backtrace = cx.backtrace();
    let mut frames = backtrace.frames();
    let (Some(f0), Some(f1), Some(f2)) = (frames.next(), frames.next(), frames.next()) else {
        return false;
    };
    let host = cx.host();
    if !host
        .canonicalize(&path::to_native(&f0.file))
        .is_ok_and(|canon| canon == compiles_canon)
        || !host
            .canonicalize(&path::to_native(&f1.file))
            .is_ok_and(|canon| canon == flag_canon)
        || !host
            .canonicalize(&path::to_native(&f2.file))
            .is_ok_and(|canon| canon == wrapper_canon)
    {
        return false;
    }
    command_defined_in(cx, wrapper_cmd, &wrapper_canon)
        && command_defined_in(cx, b"cmake_check_compiler_flag", &flag_canon)
        && command_defined_in(cx, b"cmake_check_source_compiles", &compiles_canon)
        && command_defined_in(cx, b"cmake_check_flag_common_init", &common_cfg_canon)
        && command_defined_in(cx, b"cmake_check_flag_common_finish", &common_cfg_canon)
        && command_defined_in(cx, b"check_compiler_flag_common_patterns", &patterns_canon)
}

fn safe_include_header(header: &[u8]) -> bool {
    !header.is_empty()
        && header.len() <= 256
        && !header.starts_with(b"/")
        && !header.windows(2).any(|w| w == b"..")
        && header.iter().all(|&byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/' | b'+')
        })
}

fn safe_symbol_name(symbol: &[u8]) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 256
        && symbol
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':'))
}

fn is_c_macro_identifier(symbol: &[u8]) -> bool {
    let Some((&first, rest)) = symbol.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn render_check_symbol_exists_source(symbol: &[u8], headers: &[u8]) -> Option<Vec<u8>> {
    if !safe_symbol_name(symbol) {
        return None;
    }
    let header_list = list::split(headers, list::Empty::Drop);
    if header_list.len() > 64 {
        return None;
    }
    let mut out = Vec::from(b"/* */\n".as_slice());
    for header in &header_list {
        if !safe_include_header(header) {
            return None;
        }
        out.extend_from_slice(b"#include <");
        out.extend_from_slice(header);
        out.extend_from_slice(b">\n");
    }
    out.extend_from_slice(b"\nint main(int argc, char** argv)\n{\n  (void)argv;");
    if is_c_macro_identifier(symbol) {
        out.extend_from_slice(b"\n#ifndef ");
        out.extend_from_slice(symbol);
        out.extend_from_slice(b"\n  return ((int*)(&");
        out.extend_from_slice(symbol);
        out.extend_from_slice(b"))[argc];\n#else\n  (void)argc;\n  return 0;\n#endif");
    } else {
        out.extend_from_slice(b"\n  return ((int*)(&");
        out.extend_from_slice(symbol);
        out.extend_from_slice(b"))[argc];");
    }
    out.extend_from_slice(b"\n}\n");
    Some(out)
}

fn split_simple_flag_words(flag: &[u8]) -> Option<Vec<BString>> {
    if flag.len() > 4096 {
        return None;
    }
    if flag.iter().any(|&byte| {
        matches!(
            byte,
            b'"' | b'\'' | b'\\' | b'$' | b'\n' | b'\r' | b'\t' | b'#' | 0
        )
    }) {
        return None;
    }
    let mut words = Vec::new();
    for item in list::iter(flag, list::Empty::Drop) {
        for word in item
            .split(|&byte| byte == b' ')
            .filter(|word| !word.is_empty())
        {
            if !compiler::admit_definition(word) {
                return None;
            }
            words.push(BString::from(word));
        }
    }
    Some(words)
}

fn escape_definition_list_item(value: &[u8]) -> BString {
    let mut escaped = BString::default();
    for &byte in value {
        if byte == b';' {
            escaped.push(b'\\');
        }
        escaped.push(byte);
    }
    escaped
}

fn render_flag_compile_block(target: &str, result_var: &[u8], flag: &[u8]) -> Option<BString> {
    if result_var.is_empty()
        || !result_var
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    let mut def_arg = Vec::with_capacity(2 + result_var.len());
    def_arg.extend_from_slice(b"-D");
    def_arg.extend_from_slice(result_var);
    if !compiler::admit_definition(&def_arg) {
        return None;
    }
    let mut compile_flags = Vec::with_capacity(4);
    compile_flags.push(BString::from(def_arg));
    compile_flags.extend(split_simple_flag_words(flag)?);

    let mut code = BString::default();
    for (command, definitions) in [
        ("target_compile_definitions", true),
        ("target_compile_options", false),
    ] {
        let values: Vec<_> = compile_flags
            .iter()
            .filter_map(|arg| {
                let arg = arg.as_slice();
                let definition = arg.strip_prefix(b"-D").or_else(|| arg.strip_prefix(b"/D"));
                if definitions {
                    definition
                } else {
                    definition.is_none().then_some(arg)
                }
            })
            .map(escape_definition_list_item)
            .collect();
        if !values.is_empty() {
            code.extend_from_slice(format!("{command}({target} PRIVATE").as_bytes());
            for value in &values {
                code.push(b' ');
                write_bracket_arg(&mut code, value);
            }
            code.extend_from_slice(b")\n");
        }
    }
    Some(code)
}

fn split_flag_project_lists<'a>(
    lists: &'a [u8],
    target: &str,
    current_var: &[u8],
    current_flag: &[u8],
) -> Option<(&'a [u8], &'a [u8])> {
    let expected = render_flag_compile_block(target, current_var, current_flag)?;
    let needle = expected.as_slice();
    if needle.is_empty() {
        return None;
    }
    let mut match_pos = None;
    let mut offset = 0usize;
    while let Some(rel) = lists
        .get(offset..)?
        .windows(needle.len())
        .position(|window| window == needle)
    {
        let pos = offset.saturating_add(rel);
        if pos == 0 || lists.get(pos - 1) == Some(&b'\n') {
            if match_pos.is_some() {
                return None;
            }
            match_pos = Some(pos);
        }
        offset = pos.saturating_add(1);
    }
    let start = match_pos?;
    let end = start.checked_add(needle.len())?;
    let suffix = lists.get(end..)?;
    let valid_next = suffix.starts_with(b"separate_arguments(_probe_link_flags ")
        || suffix.starts_with(
            format!("set_property(TARGET {target} PROPERTY STATIC_LIBRARY_OPTIONS").as_bytes(),
        )
        || suffix.starts_with(format!("target_link_options({target} PRIVATE").as_bytes())
        || suffix.starts_with(format!("target_link_libraries({target}").as_bytes());
    valid_next.then(|| (lists.get(..start).unwrap_or_default(), suffix))
}

struct SpeculativeExecution {
    host: Arc<dyn Host>,
    compiler: Arc<compiler::CompilerEvidence>,
    memo: Arc<wefti_store::TraceMemo>,
    target: BString,
    child: ChildConfig,
    bound: std::collections::BTreeSet<PathBuf>,
    intervals: Option<Arc<CompileIntervals>>,
    facts: Option<Arc<crate::configure::build_tool_facts::BuildToolFacts>>,
    allow_failure: bool,
    target_dir_len: usize,
}

impl SpeculativeExecution {
    fn run(
        mut self,
        scratch: &Path,
        recipe: &ProbeRecipe,
        environment: Vec<(BString, BString)>,
        budget: ChildBudget,
    ) -> HostResult<(ObservedOutcome, Journal)> {
        let fail = || HostError::unsupported("Cannot verify speculative probe execution.");
        self.child.limit_speculation(
            budget.deadline.saturating_duration_since(speculative_now()),
            budget.shutdown.clone(),
        );
        let preverified_ninja = self.compiler.verified_ninja().cloned();
        let compiler = Arc::new(self.compiler.rebind_ninja_for_speculation(scratch))
            as Arc<dyn ProcessVerifier>;
        let journal = Arc::new(
            JournalHost::from_shared(self.host.clone(), scratch, compiler, JournalMode::Speculate)?
                .with_trace_memo(self.memo.clone())
                .with_bound_inputs(self.bound)
                .with_compile_intervals(self.intervals)
                .with_speculation(environment, budget.cancel, budget.shutdown, budget.deadline),
        );
        let mut has_file_macro = false;
        for (name, template) in &recipe.files {
            let file = path::to_native(name);
            if file.components().count() != 1
                || !matches!(
                    file.components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(fail());
            }
            let bytes = template
                .render_bounded(&recipe.bindings, 1 << 20)
                .ok_or_else(fail)?;
            if contains_file_macro(&bytes) {
                has_file_macro = true;
            }
            journal.write(&scratch.join(file), &bytes, WriteMode::CreateNew)?;
        }
        let allow_failure = self.allow_failure
            && (self.target_dir_len == usize::MAX
                || (!has_file_macro
                    && (scratch.as_os_str().len() <= 200
                        || scratch.as_os_str().len() <= self.target_dir_len)));
        let scratch = PathBuf::from(scratch);
        let dirs = ProbeDirs {
            source: scratch.clone(),
            binary: scratch.clone(),
            scratch: Some(scratch),
            fresh_scratch: true,
        };
        let run_host: Arc<dyn Host> = Arc::clone(&journal) as Arc<dyn Host>;
        let (result, recursion_exceeded) = self.child.run(
            run_host,
            &dirs,
            ChildBuild {
                target: Some(&self.target),
                imports: Vec::new(),
                save_cache: false,
                source_signature: true,
                generator_facts: self.facts.map(|facts| {
                    Arc::new(ProbeGeneratorFacts {
                        real: self.host,
                        facts,
                        journal: Some(journal.clone()),
                        memo: self.memo,
                        speculative: true,
                        preverified_ninja,
                    }) as Arc<dyn wefti_resolve::GeneratorFacts>
                }),
                prewarm: None,
                prelude: super::super::prelude::PreludePlan::Bypass,
                journal: None,
            },
            |_, _| {},
        );
        let outcome = read_speculative(&result, journal.as_ref(), &dirs, allow_failure);
        let journal = Arc::try_unwrap(journal).map_err(|_| fail())?.finish();
        if recursion_exceeded || journal.impure().is_some() || !journal.output().is_empty() {
            return Err(fail());
        }
        Ok((outcome.ok_or_else(fail)?, journal))
    }
}

fn contains_file_macro(bytes: &[u8]) -> bool {
    let compact: Vec<u8> = bytes
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace() && *byte != b'\\')
        .collect();
    [
        b"__FILE__".as_slice(),
        b"__BASE_FILE__".as_slice(),
        b"__FILE_NAME__".as_slice(),
    ]
    .iter()
    .any(|needle| {
        compact
            .windows(needle.len())
            .any(|window| window == *needle)
    })
}

fn read_speculative(
    result: &ProbeResult,
    host: &dyn Host,
    dirs: &ProbeDirs,
    allow_failure: bool,
) -> Option<ObservedOutcome> {
    if result.failure.is_some()
        || !result.diagnostics.is_empty()
        || result.output.len() > 4 * 1024 * 1024
        || result.outcome.success != (result.outcome.exit_code == 0)
        || (!allow_failure && !result.outcome.success)
    {
        return None;
    }
    let artifact = if result.outcome.success {
        Some(super::read_artifact(
            host,
            dirs,
            result.artifact.as_deref()?,
        )?)
    } else {
        None
    };
    Some(ObservedOutcome {
        max_start_depth: result.max_start_depth,
        compiled: result.outcome.success,
        exit_code: result.outcome.exit_code,
        output: result.output.to_vec(),
        artifact,
        diagnostics: Vec::new(),
    })
}

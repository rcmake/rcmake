// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use depfile::missing_input_diagnostic;

/// The variables that give a process its temporary directory.
const TEMP_VARIABLES: [&[u8]; 4] = [b"TMPDIR", b"TMP", b"TEMP", b"TEMPDIR"];
/// The name of the temporary directory of confined processes, inside the scratch.
const PRIVATE_TEMP: &str = ".rcmake-tmp";
/// The most scratch entries that a check for escaping links reads.
const MAX_SCOPE_ENTRIES: usize = 1024;
/// The deepest scratch directory that a check for escaping links reads.
const MAX_SCOPE_DEPTH: usize = 16;

/// Return `path` without trailing separators, repeated separators, or `.`
/// components, which all name the same object. Return `None` for a `..`
/// component, because only a resolution can give its object.
///
/// For example, `/var/folders/x/T/` gives `/var/folders/x/T`.
fn scope_path(path: &Path) -> Option<PathBuf> {
    (!path.components().any(|part| part == Component::ParentDir))
        .then(|| path.components().collect())
}

impl JournalHost<'_> {
    pub(super) fn verified_platform_query(
        &self,
        request: &RunRequest,
        max_output: Option<usize>,
    ) -> Option<RunOutput> {
        if !self.private_path(&request.cwd) {
            return None;
        }
        if let Some(spec) = &self.speculation
            && (spec.cancel.is_cancelled()
                || spec.shutdown.is_cancelled()
                || spec.deadline <= speculative_now())
        {
            return None;
        }
        let mut normalized = request.clone();
        super::super::plan::process_environment(&mut normalized.env);
        let allow_live = self.mode == JournalMode::Observe;
        let (output, stamps) = self
            .verify_process
            .as_deref()?
            .platform_query_observation(&normalized, allow_live)?;
        if max_output
            .is_some_and(|limit| output.stdout.len().saturating_add(output.stderr.len()) > limit)
        {
            return None;
        }
        for stamp in &stamps {
            if let InputStamp::FileHash { path, .. } = stamp
                && self.record_dependency(path).is_err()
            {
                return None;
            }
        }
        if !stamps.is_empty() {
            let mut state = self.state();
            for stamp in stamps {
                state.stamp(stamp);
            }
        }
        self.verified_platform_queries
            .fetch_add(1, Ordering::AcqRel);
        Some(output)
    }

    fn limit_speculative_request(&self, request: &mut RunRequest) -> HostResult<()> {
        let Some(spec) = &self.speculation else {
            return Ok(());
        };
        let remaining = spec.deadline.saturating_duration_since(speculative_now());
        if spec.cancel.is_cancelled() || spec.shutdown.is_cancelled() || remaining.is_zero() {
            self.mark_impure(ImpureReason::ProcessFailure);
            return Err(HostError::unsupported(
                "Speculative probe was cancelled or expired.",
            ));
        }
        request.timeout = Some(
            request
                .timeout
                .map_or(remaining, |timeout| timeout.min(remaining)),
        );
        Ok(())
    }

    pub(super) fn process_request<'request>(
        &self,
        request: &'request RunRequest,
    ) -> HostResult<(std::borrow::Cow<'request, RunRequest>, Option<Trace>)> {
        use std::borrow::Cow;

        let original = request;
        let mut request = Cow::Borrowed(original);
        if let Some(spec) = &self.speculation {
            let request = request.to_mut();
            request.env.clone_from(&spec.environment);
            self.limit_speculative_request(request)?;
        }
        if let Some(verifier) = self.verify_process.as_deref() {
            let request = request.to_mut();
            super::super::plan::process_environment(&mut request.env);
            verifier.instrument(request);
        }
        let preflight = match self.before_process(&request) {
            Ok(trace) => trace,
            Err(error) => {
                self.record_request(&request);
                return Err(error);
            }
        };
        if preflight.is_none() && self.mode == JournalMode::Observe {
            request = Cow::Borrowed(original);
        }
        if let Cow::Owned(request) = &mut request {
            self.limit_speculative_request(request)?;
        }
        self.record_request(&request);
        if self.mode == JournalMode::Speculate && self.state().impure.is_some() {
            return Err(HostError::unsupported(
                "Cannot verify speculative probe inputs.",
            ));
        }
        // The recorded request keeps the temporary directory of the caller, so
        // the redirection does not change the probe identity.
        self.redirect_temp(&mut request, preflight.is_some());
        Ok((request, preflight))
    }

    /// Return `true` if the tool of a verified process writes only its outputs
    /// and temporary files, and every output file is private.
    fn confinable(&self, request: &RunRequest, verified: bool) -> bool {
        cfg!(unix)
            && verified
            && self.state().impure.is_none()
            && self
                .verify_process
                .as_deref()
                .is_some_and(|tool| tool.confines_writes(request))
            && [&request.stdout, &request.stderr].into_iter().all(
                |output| !matches!(output, Output::File { path, .. } if !self.private_path(path)),
            )
    }

    fn private_temp(&self) -> PathBuf {
        self.canonical_scratch.join(PRIVATE_TEMP)
    }

    /// Give a confinable process a temporary directory inside the scratch, so
    /// that its write scope does not need the shared temporary directories.
    ///
    /// Only a request that sets `TMPDIR` changes. The other temporary variables
    /// that it sets get the same value. No variable is added, so a request with
    /// a fixed environment keeps it.
    fn redirect_temp(&self, request: &mut std::borrow::Cow<'_, RunRequest>, verified: bool) {
        let sets_temp = request
            .env
            .iter()
            .any(|(key, value)| key == b"TMPDIR" && !value.is_empty());
        if !sets_temp || !self.confinable(request, verified) {
            return;
        }
        let temp = self.private_temp();
        let ready = match self.inner.create_private_dir(&temp) {
            Ok(()) => true,
            Err(error) if error.kind == ErrorKind::AlreadyExists => self
                .inner
                .metadata_fresh(&temp, Follow::No)
                .is_ok_and(|meta| meta.kind == FileKind::Dir),
            Err(_) => false,
        };
        if !ready {
            return;
        }
        let value = path::from_native(&temp);
        for (key, current) in &mut request.to_mut().env {
            if TEMP_VARIABLES.contains(&key.as_slice()) && !current.is_empty() {
                current.clone_from(&value);
            }
        }
    }

    /// Return `true` if the temporary directory of `request` is the private one.
    fn uses_private_temp(&self, request: &RunRequest) -> bool {
        let temp = self.private_temp();
        let mut found = false;
        for (key, value) in &request.env {
            if TEMP_VARIABLES.contains(&key.as_slice()) && !value.is_empty() {
                if scope_path(&request.cwd.join(path::to_native(value))).as_ref() != Some(&temp) {
                    return false;
                }
                found |= key == b"TMPDIR";
            }
        }
        found
    }

    /// Return `true` if no process write in the scratch can reach an object
    /// outside it: the scratch still resolves to the same directory, and holds
    /// no symbolic link, special file, or file with another name.
    fn scratch_confined(&self) -> bool {
        if self.inner.canonicalize_fresh(&self.scratch).ok().as_ref()
            != Some(&self.canonical_scratch)
        {
            return false;
        }
        let mut pending = vec![(self.canonical_scratch.clone(), 0_usize)];
        let mut budget = MAX_SCOPE_ENTRIES;
        while let Some((dir, depth)) = pending.pop() {
            let Ok((entries, truncated)) = self.inner.read_dir_bounded(&dir, budget) else {
                return false;
            };
            if truncated {
                return false;
            }
            budget -= entries.len().min(budget);
            for entry in entries {
                let path = dir.join(path::to_native(&entry.name));
                match entry.kind {
                    FileKind::Dir if depth < MAX_SCOPE_DEPTH => pending.push((path, depth + 1)),
                    FileKind::File => {
                        if !self
                            .inner
                            .metadata_fresh(&path, Follow::No)
                            .is_ok_and(|meta| meta.kind == FileKind::File && meta.nlink == 1)
                        {
                            return false;
                        }
                    }
                    FileKind::Symlink if self.link_stays_inside(&dir, &path) => {}
                    FileKind::Dir | FileKind::Symlink | FileKind::Other => return false,
                }
            }
        }
        true
    }

    /// Return `true` if the target of the link `path` in `dir` is a name below
    /// the scratch. The check of the scratch also checks each link on the way.
    fn link_stays_inside(&self, dir: &Path, path: &Path) -> bool {
        let Ok(target) = self.inner.read_link(path) else {
            return false;
        };
        if target
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::Prefix(_)))
        {
            return false;
        }
        let target = dir.join(target);
        target != self.canonical_scratch
            && target != self.scratch
            && (target.starts_with(&self.canonical_scratch) || target.starts_with(&self.scratch))
    }

    /// Return the paths that a confinable process can write, or no path if it
    /// cannot certify a [`rcmake_host::WriteScope`].
    pub(super) fn write_scope(&self, request: &RunRequest, verified: bool) -> Vec<PathBuf> {
        if !self.confinable(request, verified) || !self.scratch_confined() {
            return Vec::new();
        }
        let (Some(scratch), Some(canonical)) = (
            scope_path(&self.scratch),
            scope_path(&self.canonical_scratch),
        ) else {
            return Vec::new();
        };
        let mut paths = vec![scratch, canonical];
        // A compiler can still write caches below the user directories of the
        // system, for example the module cache of Clang.
        if cfg!(target_os = "macos") {
            paths.push(PathBuf::from("/private/var/folders"));
        }
        if self.uses_private_temp(request) {
            return paths;
        }
        paths.extend(["/tmp", "/var/tmp"].map(PathBuf::from));
        if cfg!(target_os = "macos") {
            paths.extend(["/private/tmp", "/private/var/tmp"].map(PathBuf::from));
        }
        for (key, value) in &request.env {
            if TEMP_VARIABLES.contains(&key.as_slice()) && !value.is_empty() {
                let Some(path) = scope_path(&request.cwd.join(path::to_native(value))) else {
                    return Vec::new();
                };
                paths.push(path);
            }
        }
        paths
    }

    fn before_process(&self, request: &RunRequest) -> HostResult<Option<Trace>> {
        if let Input::File(path) = &request.stdin {
            self.record_dependency(path)
                .or_else(|_| self.guard_effect(ImpureReason::UnverifiableInput))?;
        }
        for output in [&request.stdout, &request.stderr] {
            if let Output::File { path, .. } = output {
                self.guard_write(path)?;
            }
        }

        let bounded = request.timeout.is_some_and(|time| {
            !time.is_zero() && (self.mode == JournalMode::Observe || time <= SPECULATIVE_TIMEOUT)
        });
        let private = self.private_path(&request.cwd)
            && request.stdin != Input::Inherit
            && !request.stdout.is_live()
            && !request.stderr.is_live()
            && (self.mode == JournalMode::Observe || !request.tee);
        if !bounded || !private {
            return self
                .guard_effect(ImpureReason::UnverifiedProcess)
                .map(|()| None);
        }
        let Some(verify) = self.verify_process.as_deref() else {
            return self
                .guard_effect(ImpureReason::UnverifiedProcess)
                .map(|()| None);
        };
        let Some(trace) = verify.preflight(request) else {
            return self
                .guard_effect(ImpureReason::UnverifiedProcess)
                .map(|()| None);
        };
        if self.mode == JournalMode::Speculate && !verify.confines_writes(request) {
            return self
                .guard_effect(ImpureReason::ExternalWrite)
                .map(|()| None);
        }
        // A pipeline needs separate evidence for every stage.
        if request.pipeline.len() != 1 {
            return self
                .guard_effect(ImpureReason::UnverifiedProcess)
                .map(|()| None);
        }
        for command in &request.pipeline {
            let program = path::to_native(&command.program);
            if !is_absolute(&program) || self.record_dependency(&program).is_err() {
                return self
                    .guard_effect(ImpureReason::UnverifiedProcess)
                    .map(|()| None);
            }
        }
        if trace
            .iter()
            .any(|stamp| matches!(stamp, InputStamp::FileStat { .. }))
            || verify_inputs(&*self.inner, &trace, self.memo.as_deref()) != VerifyOutcome::Hit
        {
            return self.guard_effect(ImpureReason::ChangedInput).map(|()| None);
        }
        for stamp in &trace {
            if let InputStamp::FileHash { path, .. } = stamp
                && self.record_dependency(path).is_err()
            {
                return self
                    .guard_effect(ImpureReason::UnverifiedProcess)
                    .map(|()| None);
            }
        }
        let mut state = self.state();
        for stamp in &trace {
            state.stamp(stamp.clone());
        }
        Ok(Some(trace))
    }

    pub(super) fn after_process(
        &self,
        request: &RunRequest,
        spawn: FileTime,
        result: &HostResult<RunOutput>,
        preflight: Option<&[InputStamp]>,
        precomputed: Option<Option<DependencyClosure>>,
    ) {
        let Some(preflight) = preflight else {
            return;
        };
        let Ok(output) = result else {
            self.mark_impure(ImpureReason::ProcessFailure);
            return;
        };
        if output.results.len() != request.pipeline.len()
            || !output
                .results
                .iter()
                .all(|result| matches!(result, ProcessResult::Exited(_)))
        {
            self.mark_impure(ImpureReason::ProcessFailure);
            return;
        }
        let Some(verifier) = self.verify_process.as_deref() else {
            self.mark_impure(ImpureReason::UnverifiedProcess);
            return;
        };
        let closure = match precomputed {
            Some(Some(evidence)) => {
                verifier.finalize_parallel_evidence(request, output, preflight, evidence)
            }
            Some(None) => None,
            None => verifier.dependencies_since(request, output, preflight, spawn),
        };
        let Some(closure) = closure else {
            self.mark_impure(ImpureReason::UnverifiedProcess);
            return;
        };
        let only_tools = closure.files.iter().all(|file| {
            request
                .pipeline
                .iter()
                .any(|command| path::to_native(&command.program) == *file)
        });
        if (only_tools && closure.searches.is_empty())
            || closure.files.len().saturating_add(closure.searches.len()) > MAX_OBSERVATIONS
        {
            self.mark_impure(ImpureReason::UnverifiedProcess);
            return;
        }
        let failed = output
            .results
            .iter()
            .any(|result| matches!(result, ProcessResult::Exited(code) if *code != 0));
        if failed
            && missing_input_diagnostic(output)
            && !closure.searches.iter().any(|search| !search.found)
        {
            self.mark_impure(ImpureReason::UnverifiedProcess);
            return;
        }
        let spawn = time_nanos(spawn);
        let time = Some(ObservationTime {
            spawn,
            cutoff: spawn - verifier.timestamp_granularity().as_nanos() as i128,
        });
        for file in &closure.files {
            if self.record_dependency_since(file, time).is_err() {
                self.mark_impure(ImpureReason::UnverifiableInput);
            }
        }
        for search in &closure.searches {
            if self.record_search_since(&search.root, &search.relative, time) != Ok(search.found) {
                self.mark_impure(ImpureReason::ChangedInput);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use rcmake_host::{CommandSpec, PureHost};

    use super::*;

    /// A tool that writes only its outputs and temporary files.
    struct Confining;

    impl ProcessVerifier for Confining {
        fn confines_writes(&self, _request: &RunRequest) -> bool {
            true
        }

        fn preflight(&self, _request: &RunRequest) -> Option<Trace> {
            Some(Vec::new())
        }

        fn dependencies(
            &self,
            _request: &RunRequest,
            _output: &RunOutput,
            _preflight: &[InputStamp],
        ) -> Option<DependencyClosure> {
            None
        }
    }

    const SCRATCH: &str = "/work/scratch";

    fn fixture() -> HostResult<PureHost> {
        let host = PureHost::default();
        host.create_dir_all(Path::new(SCRATCH))?;
        host.write(Path::new("/work/compiler"), b"cc", WriteMode::Truncate)?;
        Ok(host)
    }

    fn request(env: &[(&str, &str)]) -> RunRequest {
        RunRequest {
            pipeline: vec![CommandSpec {
                program: "/work/compiler".into(),
                args: Vec::new(),
            }],
            cwd: PathBuf::from(SCRATCH),
            env: env
                .iter()
                .map(|(key, value)| (BString::from(*key), BString::from(*value)))
                .collect(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(1)),
            tee: false,
            default_error_mode: false,
        }
    }

    fn shared_temp() -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = ["/tmp", "/var/tmp"].map(PathBuf::from).into();
        if cfg!(target_os = "macos") {
            paths.extend(["/private/tmp", "/private/var/tmp"].map(PathBuf::from));
        }
        paths
    }

    #[test]
    fn scope_paths_lose_trailing_separators_and_reject_parent_components() {
        for (path, expected) in [
            ("/var/folders/x/T/", Some("/var/folders/x/T")),
            ("/var/folders/x/T//", Some("/var/folders/x/T")),
            ("/var//folders/./x/T", Some("/var/folders/x/T")),
            ("/", Some("/")),
            ("/var/folders/../T", None),
        ] {
            assert_eq!(
                scope_path(Path::new(path)),
                expected.map(PathBuf::from),
                "{path}"
            );
        }
    }

    #[test]
    fn a_temporary_directory_with_a_trailing_separator_gives_a_plain_scope() -> HostResult<()> {
        let host = fixture()?;
        let journal = JournalHost::new(
            &host,
            Path::new(SCRATCH),
            JournalMode::Observe,
            Some(&Confining),
        )?;
        let scope = journal.write_scope(&request(&[("TMPDIR", "/var/folders/x/T/")]), true);
        assert!(
            scope.contains(&PathBuf::from("/var/folders/x/T")),
            "{scope:?}"
        );
        assert!(
            scope.iter().all(|path| {
                let raw = path.as_os_str().as_encoded_bytes();
                raw == b"/" || !raw.ends_with(b"/")
            }),
            "{scope:?}"
        );
        // A `..` component needs a resolution, so no scope is certain.
        assert!(
            journal
                .write_scope(&request(&[("TMPDIR", "/var/folders/../T")]), true)
                .is_empty()
        );
        assert!(journal.write_scope(&request(&[]), false).is_empty());
        Ok(())
    }

    #[test]
    fn a_confined_process_gets_a_private_temporary_directory() -> HostResult<()> {
        let host = fixture()?;
        let journal = JournalHost::new(
            &host,
            Path::new(SCRATCH),
            JournalMode::Observe,
            Some(&Confining),
        )?;
        let original = request(&[("TMPDIR", "/var/folders/x/T/"), ("TMP", "/tmp")]);
        let (redirected, preflight) = journal.process_request(&original)?;
        assert!(preflight.is_some());
        let temp = Path::new(SCRATCH).join(PRIVATE_TEMP);
        assert_eq!(host.metadata(&temp, Follow::No)?.kind, FileKind::Dir);
        let value = |key: &[u8]| {
            redirected
                .env
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| path::to_native(value))
        };
        assert_eq!(value(b"TMPDIR").as_deref(), Some(temp.as_path()));
        assert_eq!(value(b"TMP").as_deref(), Some(temp.as_path()));
        let scope = journal.write_scope(&redirected, true);
        assert!(scope.contains(&PathBuf::from(SCRATCH)), "{scope:?}");
        assert!(
            shared_temp().iter().all(|shared| !scope.contains(shared)),
            "{scope:?}"
        );
        // Another process in the same probe reuses the directory.
        let (again, _) = journal.process_request(&original)?;
        assert_eq!(again.env, redirected.env);
        // A fixed environment without `TMPDIR` stays the same.
        let fixed = request(&[("LANG", "C")]);
        let (unchanged, _) = journal.process_request(&fixed)?;
        assert_eq!(unchanged.env, fixed.env);
        // The journal keeps the request of the caller.
        let journal = journal.finish();
        assert_eq!(journal.processes(), &[original.clone(), original, fixed]);
        Ok(())
    }

    #[test]
    fn a_scratch_link_that_can_leave_the_scratch_gives_no_scope() -> HostResult<()> {
        let host = fixture()?;
        let scratch = Path::new(SCRATCH);
        host.create_dir_all(&scratch.join("sub"))?;
        host.write(&scratch.join("sub/out.o"), b"o", WriteMode::Truncate)?;
        let journal = JournalHost::new(&host, scratch, JournalMode::Observe, Some(&Confining))?;
        let scope = |journal: &JournalHost<'_>| journal.write_scope(&request(&[]), true);
        assert!(!scope(&journal).is_empty());
        // A link to a name below the scratch keeps every write inside it.
        host.symlink(Path::new("sub/out.o"), &scratch.join("libout.so"))?;
        assert!(!scope(&journal).is_empty());
        host.symlink(Path::new("/work/outside"), &scratch.join("sub/escape"))?;
        assert!(scope(&journal).is_empty());
        host.remove_file(&scratch.join("sub/escape"))?;
        host.symlink(Path::new("../../outside"), &scratch.join("sub/escape"))?;
        assert!(scope(&journal).is_empty());
        host.remove_file(&scratch.join("sub/escape"))?;
        assert!(!scope(&journal).is_empty());
        // A write in place to a file with another name changes the other name.
        host.hard_link(&scratch.join("sub/out.o"), Path::new("/work/shared.o"))?;
        assert!(scope(&journal).is_empty());
        Ok(())
    }
}

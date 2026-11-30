//! Validate, restore, and publish compile probe outcomes.

#![forbid(unsafe_code)]

use std::fmt;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use rcmake_base::BString;
use rcmake_eval::ProbeCacheMode;
use rcmake_host::{FileKind, Follow, Host, HostError, HostResult, WriteMode, path};
use rcmake_json::{FieldError, FromJson, ToJson, Value, deny_unknown, object, req};
use rcmake_store::{
    Digest, Domain, Entry, InputStamp, Store, StoreConfig, StoreMode, StoreSession, Trace,
    TraceMemo, TreePolicy,
};

use super::journal::{ImpureReason, Journal, JournalChecks};
use super::plan::{
    ArtifactRef, CachedEnv, EnvCache, ProbeDiagnostic, ProbeEligibility, ProbeOutcome, ProbeRecipe,
    ReuseScope, compute_probe_key, process_environment_fingerprint,
};
use super::template::{PathBindings, Templated, round_trip_verify};

mod compare_artifact;
pub(in crate::configure) mod receipts;

const MAX_ARTIFACT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIAGNOSTICS: usize = 16_384;
static NEXT_ARTIFACT: AtomicU64 = AtomicU64::new(0);

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(super) struct CachedProbe {
    pub(super) outcome: ProbeOutcome,
    pub(super) checks: JournalChecks,
}

impl ToJson for CachedProbe {
    fn to_json(&self) -> Value {
        Value::object_from([
            ("outcome", self.outcome.to_json()),
            ("checks", self.checks.to_json()),
        ])
    }
}

impl FromJson for CachedProbe {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(obj, &["outcome", "checks"])?;
        Ok(Self {
            outcome: req(obj, "outcome")?,
            checks: req(obj, "checks")?,
        })
    }
}

/// Compile result for the sequential evaluator, from either execution or lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ObservedOutcome {
    /// Largest caller depth allowed by all recursion checks during the child configure.
    pub(crate) max_start_depth: u32,
    /// Whether the build succeeded.
    pub(crate) compiled: bool,
    /// Build exit status for the configure log.
    pub(crate) exit_code: i32,
    /// Exact compile output for this call.
    pub(crate) output: Vec<u8>,
    /// Artifact data for this call, when available.
    pub(crate) artifact: Option<Artifact>,
    /// Rendered diagnostic bytes in emission order.
    pub(crate) diagnostics: Vec<ProbeDiagnostic<Vec<u8>>>,
}

/// Artifact bytes and permissions, retained through application of a cache hit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Artifact {
    /// Exact executable or archive bytes.
    pub(crate) bytes: Vec<u8>,
    /// Location relative to the scratch directory.
    pub(crate) relative_path: PathBuf,
    /// File permission bits.
    pub(crate) mode: u32,
}

impl Artifact {
    /// Restore the artifact to the same relative path in private scratch space.
    pub(crate) fn materialize(&self, host: &dyn Host, scratch: &Path) -> HostResult<PathBuf> {
        if !scratch.is_absolute()
            || scratch
                .components()
                .any(|part| part == Component::ParentDir)
            || !is_relative_artifact(&self.relative_path)
        {
            return Err(HostError::unsupported("Invalid scratch artifact path."));
        }
        let file = scratch.join(&self.relative_path);
        let mut parent = scratch.to_owned();
        if host.metadata(scratch, Follow::No)?.kind != FileKind::Dir {
            return Err(HostError::unsupported(
                "Expected a private scratch directory.",
            ));
        }
        if let Some(relative_parent) = self.relative_path.parent() {
            for part in relative_parent.components() {
                parent.push(part.as_os_str());
                ensure_directory(host, &parent)?;
            }
        }
        let id = NEXT_ARTIFACT.fetch_add(1, Ordering::Relaxed);
        let staged = parent.join(format!(".rcmake-artifact-{}-{id:x}", host.system().pid));
        host.write(&staged, &self.bytes, WriteMode::CreateNew)?;
        if let Err(error) = host
            .set_permissions(&staged, self.mode)
            .and_then(|()| host.rename(&staged, &file))
        {
            let _ = host.remove_file(&staged);
            return Err(error);
        }
        Ok(file)
    }

    /// Restore the artifact in private scratch space and copy it to the caller's destination.
    #[cfg(all(test, unix))]
    pub(crate) fn copy_to(
        &self,
        host: &dyn Host,
        scratch: &Path,
        destination: &Path,
    ) -> HostResult<()> {
        let file = self.materialize(host, scratch)?;
        super::copy_artifact(host, Some(&file), destination)
    }
}

/// Return whether the path can name a file inside private scratch space.
pub(crate) fn is_relative_artifact(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

/// Cache events counted across all probes that share this cache.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProbeCacheStats {
    /// Valid cached outcomes.
    pub(crate) hits: u64,
    /// Lookups without a complete, valid outcome.
    pub(crate) misses: u64,
    /// Calls that could not use the cache.
    pub(crate) bypassed: u64,
    /// Publication attempts rejected by the purity check.
    pub(crate) impure: u64,
    /// Cache hits that differed from a fresh run in verify mode.
    pub(crate) verify_mismatches: u64,
    /// Number of publication errors from the store.
    pub(crate) store_errors: u64,
    /// Foreground entries that the store committed.
    pub(crate) published: u64,
}

/// Reason the cache skipped a publication attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SkipReason {
    /// The cache policy or the recipe disallowed publication.
    Ineligible,
    /// At least one input changed or an effect could not be verified.
    Inputs(Option<ImpureReason>),
    /// The result exceeded the storage limit or could not be relocated safely.
    Outcome,
    /// Another store operation prevented publication.
    Busy,
    /// The store does not allow writes.
    Disabled,
    /// The host cannot lock the store.
    Unsupported,
    /// The store rejected a stale input trace.
    Stale,
    /// The job was cancelled before publication.
    Cancelled,
}

/// Result of an optional cache write.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ProbePublishOutcome {
    /// The store published and validated this result.
    Published,
    /// The store already had a valid result.
    AlreadyPresent,
    /// The cache skipped the write.
    Skipped(SkipReason),
    /// An error occurred in the store. The probe result is still usable.
    StoreError(String),
}

impl ProbePublishOutcome {
    pub(crate) fn available(&self) -> bool {
        matches!(self, Self::Published | Self::AlreadyPresent)
    }
}

/// Site and caller-visible results for a comparison in verify mode.
pub(crate) struct VerifyContext<'a> {
    /// CMake variable that receives the result.
    pub(crate) variable: &'a [u8],
    /// Call site file.
    pub(crate) file: &'a Path,
    /// One-based call site line.
    pub(crate) line: u32,
    /// Full probe key.
    pub(crate) key: Digest,
    /// Copy status from materializing the cached artifact, without writing the destination.
    pub(crate) cached_copy: Option<&'a [u8]>,
    /// Copy status from the single copy at the original call site.
    pub(crate) fresh_copy: Option<&'a [u8]>,
}

/// Fields that differ from a fresh result, with bounded diagnostic details.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct VerifyMismatchReport {
    /// CMake variable that receives the result.
    pub(crate) variable: String,
    /// Call site file.
    pub(crate) file: PathBuf,
    /// One-based call site line.
    pub(crate) line: u32,
    /// Full probe key.
    pub(crate) key: Digest,
    /// Details for each field that changed.
    pub(crate) differences: Vec<String>,
}

impl fmt::Display for VerifyMismatchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Probe {} at {}:{} differs from cache entry {}.",
            self.variable,
            self.file.display(),
            self.line,
            self.key.to_hex()
        )?;
        for difference in &self.differences {
            writeln!(f, "  {difference}")?;
        }
        write!(
            f,
            "rcmake used the fresh result. Use --no-probe-cache to bypass the cache. If you report this issue, include the probe key, rcmake version, generator, and toolchain."
        )
    }
}

/// Compile probe cache policy and counters. The store owns atomic publication.
pub(crate) struct ProbeCache {
    mode: StoreMode,
    pub(super) memo: Arc<TraceMemo>,
    env: EnvCache,
    store_session: Mutex<Option<(PathBuf, Arc<StoreSession>)>>,
    hits: AtomicU64,
    misses: AtomicU64,
    bypassed: AtomicU64,
    impure: AtomicU64,
    verify_mismatches: AtomicU64,
    store_errors: AtomicU64,
    published: AtomicU64,
}

impl ProbeCache {
    /// Apply the evaluator's probe policy to store access.
    pub(crate) fn for_session(mode: ProbeCacheMode) -> Self {
        Self::new(match mode {
            ProbeCacheMode::Off => StoreMode::Off,
            ProbeCacheMode::ReadWrite => StoreMode::ReadWrite,
            ProbeCacheMode::ReadOnly => StoreMode::ReadOnly,
            ProbeCacheMode::Verify => StoreMode::Verify,
        })
    }

    /// Use the same mode as the backing store.
    pub(crate) fn new(mode: StoreMode) -> Self {
        Self {
            mode,
            memo: Default::default(),
            env: EnvCache::default(),
            store_session: Mutex::new(None),
            hits: AtomicU64::default(),
            misses: AtomicU64::default(),
            bypassed: AtomicU64::default(),
            impure: AtomicU64::default(),
            verify_mismatches: AtomicU64::default(),
            store_errors: AtomicU64::default(),
            published: AtomicU64::default(),
        }
    }

    /// Return a cached snapshot of the host environment keyed by `Host::env_epoch`.
    pub(crate) fn env_snapshot(&self, host: &dyn Host) -> CachedEnv {
        self.env.snapshot(host)
    }

    fn session_for(&self, host: &dyn Host, root: &Path) -> HostResult<Arc<StoreSession>> {
        {
            let guard = self
                .store_session
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((cached_root, session)) = guard.as_ref()
                && cached_root == root
                && session.matches_configured_root(host, root)
            {
                return Ok(Arc::clone(session));
            }
        }
        let session = Arc::new(StoreSession::new(host, root)?);
        let mut guard = self
            .store_session
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_root, existing)) = guard.as_ref()
            && cached_root == root
            && existing.matches_configured_root(host, root)
        {
            return Ok(Arc::clone(existing));
        }
        *guard = Some((root.to_path_buf(), Arc::clone(&session)));
        Ok(session)
    }

    pub(super) fn with_store<R>(
        &self,
        host: &dyn Host,
        config: StoreConfig,
        f: impl FnOnce(&Store<'_>) -> R,
    ) -> HostResult<R> {
        if matches!(config.mode, StoreMode::Off | StoreMode::Verify) {
            let store = Store::new(host, config)?.with_trace_memo(&self.memo);
            return Ok(f(&store));
        }
        let session = self.session_for(host, &config.root)?;
        let store = Store::with_session(host, config, &session).with_trace_memo(&self.memo);
        Ok(f(&store))
    }

    /// Return true when this cache can publish speculative results.
    pub(crate) fn writable(&self) -> bool {
        self.mode == StoreMode::ReadWrite
    }

    /// Look up a reusable result. Store errors and invalid data give a miss.
    ///
    /// Use the probe's filesystem view and a host that reads current inputs.
    /// Keep the verified snapshot stable through use. In verify mode,
    /// the caller executes the probe and applies the fresh result.
    #[cfg(test)]
    pub(crate) fn lookup(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
    ) -> Option<ObservedOutcome> {
        self.lookup_for_probe(host, config, recipe, true)
    }

    /// Look up a reusable result, skipping artifact blob reads when `!need_artifact`.
    pub(crate) fn lookup_for_probe(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
        need_artifact: bool,
    ) -> Option<ObservedOutcome> {
        if self.mode == StoreMode::Off || recipe.eligibility != ProbeEligibility::Eligible {
            self.bypassed.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let need_artifact = need_artifact || self.mode == StoreMode::Verify;
        let outcome = self.lookup_with_mode(host, config, recipe, self.mode, need_artifact);
        let counter = if outcome.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        outcome
    }

    /// Look up an outcome without changing the cache counters or its access time.
    pub(crate) fn lookup_uncounted(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
    ) -> Option<ObservedOutcome> {
        self.lookup_uncounted_for_probe(host, config, recipe, true)
    }

    /// Look up an outcome without updating counters, skipping artifact reads when `!need_artifact`.
    pub(crate) fn lookup_uncounted_for_probe(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
        need_artifact: bool,
    ) -> Option<ObservedOutcome> {
        let mode = if self.mode == StoreMode::Verify {
            StoreMode::Verify
        } else {
            StoreMode::ReadOnly
        };
        let need_artifact = need_artifact || self.mode == StoreMode::Verify;
        self.lookup_with_mode(host, config, recipe, mode, need_artifact)
    }

    fn lookup_with_mode(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
        mode: StoreMode,
        need_artifact: bool,
    ) -> Option<ObservedOutcome> {
        if self.mode == StoreMode::Off
            || config.mode == StoreMode::Off
            || recipe.eligibility != ProbeEligibility::Eligible
            || (recipe.try_run && recipe.scope != ReuseScope::ExactBindings)
            || recipe.environment != self.env.fingerprint(host)
        {
            return None;
        }
        let mut config = config.clone();
        config.mode = match (config.mode, mode) {
            (StoreMode::ReadWrite, mode) | (_, mode @ StoreMode::Verify) => mode,
            (mode, _) => mode,
        };
        self.with_store(host, config, |store| {
            read_outcome(host, store, recipe, need_artifact)
        })
        .ok()?
    }
}

/// Self-contained probe publication payload captured while scratch still exists so
/// framing, compression, and store writes can run off the critical path.
pub(crate) struct PreparedPublish {
    /// Content key for `entries/probe-v1`.
    pub(crate) key: Digest,
    /// Recipe whose environment and bindings are validated on commit.
    pub(crate) recipe: ProbeRecipe,
    /// Canonicalized bindings captured before scratch cleanup.
    pub(crate) bindings: super::template::PathBindings,
    /// Relocatable templated outcome payload.
    pub(crate) payload: ProbeOutcome,
    /// Raw artifact bytes to publish as a blob, if compiled with an artifact.
    pub(crate) artifact_bytes: Option<Vec<u8>>,
    /// Input trace validated authoritatively under the store publication lock.
    pub(crate) trace: Trace,
    /// Supplemental journal checks validated authoritatively under the store lock.
    pub(crate) checks: JournalChecks,
    /// Estimated heap byte footprint for queue admission limits.
    pub(crate) retained_bytes: usize,
    /// Process environment that the probe observed, captured when the entry was prepared.
    ///
    /// The commit validates against this snapshot, so the interpreter can change the
    /// live environment while the entry waits in the queue.
    pub(crate) environment: Arc<[(BString, BString)]>,
}

/// Host view that reads a fixed environment snapshot and all other state live.
///
/// A background commit must validate an entry against the environment that the
/// probe observed. The interpreter can change the process environment before the
/// commit runs, so this view replaces only the environment.
pub(crate) struct SnapshotEnvHost<'a> {
    inner: &'a dyn Host,
    environment: &'a [(BString, BString)],
}

impl<'a> SnapshotEnvHost<'a> {
    /// Read live state from `inner` and the environment from `environment`.
    pub(crate) fn new(inner: &'a dyn Host, environment: &'a [(BString, BString)]) -> Self {
        Self { inner, environment }
    }
}

impl Host for SnapshotEnvHost<'_> {
    rcmake_host::forward_host!(inner, fs, process, services);
    rcmake_host::forward_host!(@method inner, write_access_denied(p: &::std::path::Path) -> bool);

    fn directory_times_track_names(&self) -> bool {
        self.inner.directory_times_track_names()
    }

    fn open_read_with_metadata(
        &self,
        path: &Path,
    ) -> HostResult<(
        Box<dyn rcmake_host::ReadSeek + '_>,
        Option<rcmake_host::Metadata>,
    )> {
        self.inner.open_read_with_metadata(path)
    }

    fn read_dir_bounded(
        &self,
        path: &Path,
        limit: usize,
    ) -> HostResult<(Vec<rcmake_host::DirEntry>, bool)> {
        self.inner.read_dir_bounded(path, limit)
    }

    fn run_bounded_streaming(
        &self,
        request: &rcmake_host::RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(rcmake_host::Stream, &[u8]),
    ) -> HostResult<rcmake_host::RunOutput> {
        self.inner.run_bounded_streaming(request, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        request: &rcmake_host::RunRequest,
        limit: usize,
        scope: rcmake_host::WriteScope<'_>,
        on_output: &mut dyn FnMut(rcmake_host::Stream, &[u8]),
    ) -> HostResult<rcmake_host::RunOutput> {
        self.inner
            .run_bounded_confined_streaming(request, limit, scope, on_output)
    }

    // `env_epoch` keeps the default `None`: the fixed snapshot must not share an
    // epoch value with the live environment of `inner`.

    fn env_get(&self, key: &[u8]) -> Option<BString> {
        let windows = self.inner.system().sysname == b"Windows";
        self.environment.iter().rev().find_map(|(name, value)| {
            (name.as_slice() == key || (windows && name.eq_ignore_ascii_case(key)))
                .then(|| value.clone())
        })
    }

    /// Validation never changes the environment, so the snapshot ignores writes.
    fn env_set(&self, _key: &[u8], _value: Option<&[u8]>) {}

    fn env_all(&self) -> Vec<(BString, BString)> {
        self.environment.to_vec()
    }
}

/// Estimate the heap bytes of an environment snapshot for queue admission limits.
pub(super) fn environment_bytes(environment: &[(BString, BString)]) -> usize {
    environment.iter().fold(0, |total, (name, value)| {
        total.saturating_add(name.len().saturating_add(value.len()).saturating_add(16))
    })
}

impl ProbeCache {
    /// Update foreground counters for a completed publication attempt.
    pub(crate) fn record_publish_outcome(&self, status: &ProbePublishOutcome) {
        match status {
            ProbePublishOutcome::Skipped(SkipReason::Inputs(_)) => {
                self.impure.fetch_add(1, Ordering::Relaxed);
            }
            ProbePublishOutcome::Skipped(SkipReason::Outcome) => {
                self.bypassed.fetch_add(1, Ordering::Relaxed);
            }
            ProbePublishOutcome::StoreError(_) => {
                self.store_errors.fetch_add(1, Ordering::Relaxed);
            }
            ProbePublishOutcome::Published => {
                self.published.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Capture an owned, scratch-independent publication payload for a pure foreground
    /// miss before scratch cleanup. Defers trace/check validation to the authoritative
    /// locked check in [`Self::commit_prepared_publish`].
    pub(crate) fn prepare_publish(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: ProbeRecipe,
        outcome: ObservedOutcome,
        journal: Journal,
    ) -> Result<PreparedPublish, ProbePublishOutcome> {
        if !self.writable()
            || config.mode != StoreMode::ReadWrite
            || recipe.eligibility != ProbeEligibility::Eligible
            || (recipe.try_run && recipe.scope != ReuseScope::ExactBindings)
        {
            return Err(ProbePublishOutcome::Skipped(SkipReason::Ineligible));
        }
        let impure = journal.impure();
        let Some((trace, checks)) = journal.into_pure_inputs() else {
            return Err(ProbePublishOutcome::Skipped(SkipReason::Inputs(impure)));
        };
        let environment = self.env.snapshot(host);
        if recipe.environment != environment.fingerprint {
            return Err(ProbePublishOutcome::Skipped(SkipReason::Inputs(None)));
        }
        let bindings = recipe.bindings.clone().with_canonical(host);
        let Some(payload) = template_outcome(&recipe, &bindings, &outcome) else {
            return Err(ProbePublishOutcome::Skipped(SkipReason::Outcome));
        };
        if !entry_fits(&trace, &checks, &payload) {
            return Err(ProbePublishOutcome::Skipped(SkipReason::Outcome));
        }
        let key = compute_probe_key(&recipe);
        let artifact_bytes = payload
            .artifact
            .as_ref()
            .and_then(|_| outcome.artifact.map(|artifact| artifact.bytes));
        let retained_bytes = recipe
            .queued_bytes()
            .saturating_add(bindings.byte_size())
            .saturating_add(payload.output.encoded_size_bound())
            .saturating_add(checks.encoded_size_bound())
            .saturating_add(trace.len().saturating_mul(128))
            .saturating_add(artifact_bytes.as_ref().map_or(0, Vec::len))
            .saturating_add(environment_bytes(&environment.raw));
        Ok(PreparedPublish {
            key,
            recipe,
            bindings,
            payload,
            artifact_bytes,
            trace,
            checks,
            retained_bytes,
            environment: environment.raw,
        })
    }

    /// Frame, compress, and atomically publish a prepared entry under the store lock,
    /// performing one authoritative validation of `trace`, `checks`, and environment.
    pub(crate) fn commit_prepared_publish(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        prepared: PreparedPublish,
        cancelled: impl Fn() -> bool,
    ) -> ProbePublishOutcome {
        let publish = || -> HostResult<ProbePublishOutcome> {
            if cancelled() {
                return Ok(ProbePublishOutcome::Skipped(SkipReason::Cancelled));
            }
            let PreparedPublish {
                key,
                recipe,
                bindings,
                payload,
                artifact_bytes,
                trace,
                checks,
                environment,
                ..
            } = prepared;
            let snapshot = SnapshotEnvHost::new(host, &environment);
            let host: &dyn Host = &snapshot;
            self.with_store(
                host,
                config.clone(),
                |store| -> HostResult<ProbePublishOutcome> {
                    let blobs = match artifact_bytes.as_deref() {
                        Some(bytes) => vec![store.put_blob(bytes)?],
                        None => Vec::new(),
                    };
                    if cancelled() {
                        return Ok(ProbePublishOutcome::Skipped(SkipReason::Cancelled));
                    }
                    let entry = Entry {
                        trace,
                        blobs,
                        payload: CachedProbe {
                            outcome: payload,
                            checks,
                        },
                    };
                    use rcmake_store::PublishOutcome;
                    let fresh_valid = || {
                        !cancelled()
                            && recipe.environment == process_environment_fingerprint(&environment)
                            && entry.payload.checks.verify(host)
                    };
                    match store.put_entry_checked(
                        Domain::ProbeV1,
                        key,
                        &entry,
                        |previous, reader| {
                            decode_outcome_with_bindings(host, reader, &bindings, previous, true)
                                .is_some()
                        },
                        fresh_valid,
                    )? {
                        PublishOutcome::Published => Ok(ProbePublishOutcome::Published),
                        PublishOutcome::AlreadyPresent => Ok(ProbePublishOutcome::AlreadyPresent),
                        PublishOutcome::Stale if cancelled() => {
                            Ok(ProbePublishOutcome::Skipped(SkipReason::Cancelled))
                        }
                        PublishOutcome::Stale => {
                            Ok(ProbePublishOutcome::Skipped(SkipReason::Stale))
                        }
                        PublishOutcome::SkippedBusy => {
                            Ok(ProbePublishOutcome::Skipped(SkipReason::Busy))
                        }
                        PublishOutcome::Disabled => {
                            Ok(ProbePublishOutcome::Skipped(SkipReason::Disabled))
                        }
                        PublishOutcome::SkippedUnsupported => {
                            Ok(ProbePublishOutcome::Skipped(SkipReason::Unsupported))
                        }
                    }
                },
            )?
        };
        publish().unwrap_or_else(|error| ProbePublishOutcome::StoreError(error.to_string()))
    }

    /// Publish a verified foreground result. Treat cache failures as optional.
    pub(crate) fn publish(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
        outcome: &ObservedOutcome,
        journal: &Journal,
    ) -> ProbePublishOutcome {
        let status = self.publish_uncounted(host, config, recipe, outcome, journal, || false);
        self.record_publish_outcome(&status);
        status
    }

    /// Publish for a worker without changing foreground counters.
    pub(crate) fn publish_uncounted(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
        outcome: &ObservedOutcome,
        journal: &Journal,
        cancelled: impl Fn() -> bool,
    ) -> ProbePublishOutcome {
        if !self.writable()
            || config.mode != StoreMode::ReadWrite
            || recipe.eligibility != ProbeEligibility::Eligible
            || (recipe.try_run && recipe.scope != ReuseScope::ExactBindings)
        {
            return ProbePublishOutcome::Skipped(SkipReason::Ineligible);
        }
        let Some((trace, checks)) = journal.pure_inputs() else {
            return ProbePublishOutcome::Skipped(SkipReason::Inputs(journal.impure()));
        };
        if cancelled() {
            return ProbePublishOutcome::Skipped(SkipReason::Cancelled);
        }
        let environment = self.env.snapshot(host);
        if recipe.environment != environment.fingerprint {
            return ProbePublishOutcome::Skipped(SkipReason::Inputs(None));
        }
        let bindings = recipe.bindings.clone().with_canonical(host);
        let Some(payload) = template_outcome(recipe, &bindings, outcome) else {
            return ProbePublishOutcome::Skipped(SkipReason::Outcome);
        };
        if !entry_fits(trace, checks, &payload) {
            return ProbePublishOutcome::Skipped(SkipReason::Outcome);
        }
        let prepared = PreparedPublish {
            key: compute_probe_key(recipe),
            recipe: recipe.clone(),
            bindings,
            payload,
            artifact_bytes: outcome.artifact.as_ref().map(|a| a.bytes.clone()),
            trace: trace.clone(),
            checks: checks.clone(),
            retained_bytes: 0,
            environment: environment.raw,
        };
        self.commit_prepared_publish(host, config, prepared, cancelled)
    }

    /// Compare a hit with a fresh result in verify mode.
    ///
    /// Apply the fresh result at the original call site even when they match.
    pub(crate) fn verify_mode(
        &self,
        site: VerifyContext<'_>,
        cached: &ObservedOutcome,
        fresh: &ObservedOutcome,
    ) -> Option<VerifyMismatchReport> {
        if self.mode != StoreMode::Verify {
            return None;
        }
        let mut differences = Vec::new();
        if cached.compiled != fresh.compiled {
            differences.push(format!(
                "compiled changed from {} to {}.",
                cached.compiled, fresh.compiled
            ));
        }
        if cached.exit_code != fresh.exit_code {
            differences.push(format!(
                "exit_code changed from {} to {}.",
                cached.exit_code, fresh.exit_code
            ));
        }
        let before = normalized_output(&cached.output);
        let after = normalized_output(&fresh.output);
        if before != after {
            let offset = before
                .iter()
                .zip(&after)
                .take_while(|(left, right)| left == right)
                .count();
            differences.push(format!(
                "output differs at byte {} after normalization ({} cached bytes, {} fresh bytes).",
                offset,
                before.len(),
                after.len()
            ));
        }
        if !compare_artifact::matches(cached.artifact.as_ref(), fresh.artifact.as_ref()) {
            let describe = |artifact: Option<&Artifact>| {
                artifact.map_or_else(
                    || "absent".to_owned(),
                    |artifact| {
                        format!(
                            "{} ({} bytes, mode {:o}, {})",
                            Digest::hash(&artifact.bytes).to_hex(),
                            artifact.bytes.len(),
                            artifact.mode,
                            artifact.relative_path.display()
                        )
                    },
                )
            };
            differences.push(format!(
                "artifact changed from {} to {}.",
                describe(cached.artifact.as_ref()),
                describe(fresh.artifact.as_ref())
            ));
        }
        if site.cached_copy != site.fresh_copy {
            differences.push(format!(
                "COPY_FILE status changed from {:?} to {:?}.",
                site.cached_copy.map(short_preview),
                site.fresh_copy.map(short_preview)
            ));
        }
        if !cached
            .diagnostics
            .iter()
            .map(|diag| (diag.stream, normalized_output(&diag.message)))
            .eq(fresh
                .diagnostics
                .iter()
                .map(|diag| (diag.stream, normalized_output(&diag.message))))
        {
            differences.push(format!(
                "diagnostics differ ({} cached messages, {} fresh messages).",
                cached.diagnostics.len(),
                fresh.diagnostics.len()
            ));
        }
        if differences.is_empty() {
            return None;
        }
        self.verify_mismatches.fetch_add(1, Ordering::Relaxed);
        Some(VerifyMismatchReport {
            variable: short_preview(site.variable),
            file: site.file.to_owned(),
            line: site.line,
            key: site.key,
            differences,
        })
    }

    /// Read the current cache counters.
    pub(crate) fn stats(&self) -> ProbeCacheStats {
        ProbeCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bypassed: self.bypassed.load(Ordering::Relaxed),
            impure: self.impure.load(Ordering::Relaxed),
            verify_mismatches: self.verify_mismatches.load(Ordering::Relaxed),
            store_errors: self.store_errors.load(Ordering::Relaxed),
            published: self.published.load(Ordering::Relaxed),
        }
    }
}

fn ensure_directory(host: &dyn Host, path: &Path) -> HostResult<()> {
    match host.metadata(path, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Dir => Ok(()),
        Err(error) if error.kind == ErrorKind::NotFound => host.create_dir_all(path),
        Ok(_) => Err(HostError::unsupported("Expected a cache directory.")),
        Err(error) => Err(error),
    }
}

fn short_preview(bytes: &[u8]) -> String {
    let prefix = bytes.get(..256).unwrap_or(bytes);
    String::from_utf8_lossy(prefix).into_owned()
}

fn normalized_output(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        // Only normalize known build-tool elapsed time records.
        if line.starts_with(b"Total time: ") || line.starts_with(b"Elapsed time: ") {
            let time = line
                .iter()
                .position(|&byte| byte == b':')
                .and_then(|index| line.get(index + 1..))
                .map(<[u8]>::trim_ascii);
            if time.is_some_and(|time| {
                !time.is_empty()
                    && time.iter().all(|byte| {
                        byte.is_ascii_digit() || matches!(byte, b'.' | b' ' | b's' | b'm')
                    })
            }) {
                continue;
            }
        }
        for (index, word) in line.split_inclusive(u8::is_ascii_whitespace).enumerate() {
            let file = word.trim_ascii_end();
            let name = file
                .rsplit(|byte| matches!(byte, b'/' | b'\\'))
                .next()
                .unwrap_or(file);
            let temp_path = [
                b"/tmp/".as_slice(),
                b"/private/tmp/",
                b"/var/folders/",
                b"/private/var/folders/",
            ]
            .iter()
            .any(|prefix| file.starts_with(prefix));
            let temporary_object = name
                .strip_suffix(b".o")
                .and_then(|name| {
                    name.strip_prefix(b"cc-")
                        .or_else(|| name.strip_prefix(b"cc"))
                })
                .is_some_and(|id| {
                    (6..=16).contains(&id.len()) && id.iter().all(u8::is_ascii_alphanumeric)
                });
            if temp_path && temporary_object {
                output.extend_from_slice(b"<temporary object>");
                output.extend_from_slice(word.get(file.len()..).unwrap_or_default());
            } else if index == 0 && word == b"\r" {
                continue;
            } else {
                output.extend_from_slice(word);
            }
        }
    }
    output
}

fn entry_fits(trace: &[InputStamp], checks: &JournalChecks, outcome: &ProbeOutcome) -> bool {
    if outcome.compiled != (outcome.exit_code == 0)
        || outcome
            .artifact
            .as_ref()
            .is_some_and(|artifact| artifact.mode & !0o777 != 0)
    {
        return false;
    }
    let path_size = |path: &Path| path.as_os_str().as_encoded_bytes().len().saturating_mul(6);
    let bytes = trace
        .iter()
        .fold(checks.encoded_size_bound(), |bytes, stamp| {
            let keys = match stamp {
                InputStamp::TreeListing { path, policy, .. } => match policy {
                    TreePolicy::Excluding(excluded) => {
                        excluded.iter().fold(path_size(path), |bytes, excluded| {
                            bytes.saturating_add(path_size(excluded))
                        })
                    }
                    _ => path_size(path),
                },
                InputStamp::FileStat { path, .. }
                | InputStamp::FileHash { path, .. }
                | InputStamp::DirEntries { path, .. }
                | InputStamp::Missing { path } => path_size(path),
                InputStamp::EnvVar { name, .. } => name.len().saturating_mul(4),
                InputStamp::NegativeLookup {
                    root,
                    relative,
                    deepest,
                    ..
                } => path_size(root)
                    .saturating_add(path_size(relative))
                    .saturating_add(path_size(deepest)),
            };
            bytes.saturating_add(512).saturating_add(keys)
        });
    let bytes = bytes
        .saturating_add(8192)
        .saturating_add(outcome.output.encoded_size_bound());
    let bytes = outcome.diagnostics.iter().fold(bytes, |bytes, diagnostic| {
        bytes
            .saturating_add(64)
            .saturating_add(diagnostic.message.encoded_size_bound())
    });
    let bytes = outcome.artifact.as_ref().map_or(bytes, |artifact| {
        bytes
            .saturating_add(512)
            .saturating_add(artifact.relative_path.encoded_size_bound())
    });
    bytes <= MAX_ENTRY_BYTES
}

pub(super) fn verify_remote_payload(
    host: &dyn Host,
    recipe: &ProbeRecipe,
    entry: &Entry<CachedProbe>,
) -> bool {
    let outcome = &entry.payload.outcome;
    // A remote probe that compiled always carries its artifact.
    outcome.compiled == outcome.artifact.is_some()
        && payload_fits_recipe(host, recipe, entry)
        && entry.payload.checks.verify(host)
}

/// Check the size limits, the excluded subtrees, the artifact role, and the
/// artifact path for `recipe`.
///
/// Only a compiled outcome can keep an artifact, and its blob is the only blob.
fn payload_fits_recipe(host: &dyn Host, recipe: &ProbeRecipe, entry: &Entry<CachedProbe>) -> bool {
    let outcome = &entry.payload.outcome;
    if !entry_fits(&entry.trace, &entry.payload.checks, outcome)
        || !exclusions_fit_scratch(&entry.trace, &recipe.bindings)
    {
        return false;
    }
    match (&outcome.artifact, entry.blobs.as_slice()) {
        (None, []) => true,
        (Some(artifact), [blob]) if outcome.compiled && artifact.blob == *blob => {
            let bindings = recipe.bindings.clone().with_canonical(host);
            artifact
                .relative_path
                .render(&bindings)
                .is_some_and(|bytes| is_relative_artifact(&path::to_native(&bytes)))
        }
        _ => false,
    }
}

/// Check that each [`TreePolicy::Excluding`] stamp leaves out only the scratch
/// directory of this call, or subtrees below it.
///
/// The key binds the content of the private scratch, so only that subtree can
/// stay out of a listing. An entry from another scratch, or an imported entry,
/// could otherwise hide a changed header below a listed root. Each excluded
/// path must be absolute, without `.` or `..` components, and the list must
/// not be empty.
fn exclusions_fit_scratch(trace: &[InputStamp], bindings: &PathBindings) -> bool {
    // Binding a path as scratch gives the same bindings only for the scratch path.
    let expected = bindings.without_canonical_scratch();
    let is_scratch = |path: &Path| {
        bindings
            .clone()
            .with_scratch(path)
            .is_some_and(|bound| bound == expected)
    };
    trace.iter().all(|stamp| match stamp {
        InputStamp::TreeListing {
            policy: TreePolicy::Excluding(excluded),
            ..
        } => {
            !excluded.is_empty()
                && excluded.iter().all(|path| {
                    path.is_absolute()
                        && path.components().all(|part| {
                            matches!(
                                part,
                                Component::Prefix(_) | Component::RootDir | Component::Normal(_)
                            )
                        })
                        && path.ancestors().any(is_scratch)
                })
        }
        _ => true,
    })
}

fn read_outcome(
    host: &dyn Host,
    store: &Store<'_>,
    recipe: &ProbeRecipe,
    need_artifact: bool,
) -> Option<ObservedOutcome> {
    // The recipe check runs before the store restores blobs from an import candidate.
    let accept = |entry: &Entry<CachedProbe>| payload_fits_recipe(host, recipe, entry);
    let entry = store
        .get_entry_accepted::<CachedProbe>(Domain::ProbeV1, compute_probe_key(recipe), &accept)
        .ok()??;
    decode_outcome_with_artifact(host, store, recipe, &entry, need_artifact)
}

pub(super) fn decode_outcome(
    host: &dyn Host,
    store: &Store<'_>,
    recipe: &ProbeRecipe,
    entry: &Entry<CachedProbe>,
) -> Option<ObservedOutcome> {
    decode_outcome_with_artifact(host, store, recipe, entry, true)
}

fn decode_outcome_with_artifact(
    host: &dyn Host,
    store: &Store<'_>,
    recipe: &ProbeRecipe,
    entry: &Entry<CachedProbe>,
    need_artifact: bool,
) -> Option<ObservedOutcome> {
    let bindings = recipe.bindings.clone().with_canonical(host);
    decode_outcome_with_bindings(host, store, &bindings, entry, need_artifact)
}

fn decode_outcome_with_bindings(
    host: &dyn Host,
    store: &Store<'_>,
    bindings: &super::template::PathBindings,
    entry: &Entry<CachedProbe>,
    need_artifact: bool,
) -> Option<ObservedOutcome> {
    if !entry.payload.checks.verify(host) {
        return None;
    }
    let outcome = &entry.payload.outcome;
    if !entry_fits(&entry.trace, &entry.payload.checks, outcome) {
        return None;
    }
    let artifact = match (&outcome.artifact, entry.blobs.as_slice()) {
        (None, []) => None,
        (Some(artifact), [blob]) if outcome.compiled && artifact.blob == *blob => {
            let relative_path = path::to_native(&artifact.relative_path.render(bindings)?);
            if !is_relative_artifact(&relative_path) {
                return None;
            }
            if need_artifact {
                let bytes = store.get_blob(*blob).ok()??;
                if bytes.len() > MAX_ARTIFACT_BYTES {
                    return None;
                }
                Some(Artifact {
                    bytes,
                    relative_path,
                    mode: artifact.mode,
                })
            } else {
                None
            }
        }
        _ => return None,
    };
    render_outcome(outcome, bindings, artifact)
}

pub(super) fn rebind_speculation(
    host: &dyn Host,
    recipe: &ProbeRecipe,
    env_fingerprint: Digest,
    spec: crate::configure::probe_pool::ChildResult,
) -> Option<ObservedOutcome> {
    if compute_probe_key(&spec.recipe) != compute_probe_key(recipe)
        || recipe.environment != env_fingerprint
        || spec.journal.verified_inputs(host).is_none()
    {
        return None;
    }
    let templated = template_outcome(&spec.recipe, &spec.recipe.bindings, &spec.outcome)?;
    let bindings = recipe.bindings.clone().with_canonical(host);
    let artifact = match (&templated.artifact, spec.outcome.artifact) {
        (None, None) => None,
        (Some(reference), Some(mut artifact)) => {
            artifact.relative_path = path::to_native(&reference.relative_path.render(&bindings)?);
            if !is_relative_artifact(&artifact.relative_path) {
                return None;
            }
            Some(artifact)
        }
        _ => return None,
    };
    render_outcome(&templated, &bindings, artifact)
}

/// Rebind a complete speculative child result for a prediction, without a change
/// to the queue and without a check of its inputs.
///
/// A shadow interpreter uses the result only to predict the next probes, so an
/// input that changed only makes a prediction wrong. The foreground checks the
/// inputs when it takes the result.
pub(super) fn rebind_speculation_peek(
    host: &dyn Host,
    recipe: &ProbeRecipe,
    spec_recipe: &ProbeRecipe,
    spec_outcome: &ObservedOutcome,
) -> Option<ObservedOutcome> {
    if compute_probe_key(spec_recipe) != compute_probe_key(recipe) {
        return None;
    }
    let templated = template_outcome(spec_recipe, &spec_recipe.bindings, spec_outcome)?;
    let bindings = recipe.bindings.clone().with_canonical(host);
    render_outcome(&templated, &bindings, None)
}

/// Validate and rebind a speculative child result for immediate foreground reuse,
/// simultaneously producing an owned [`PreparedPublish`] for ordered background
/// store publication without blocking the foreground on disk I/O or Zstd framing.
pub(super) fn rebind_speculation_with_publish(
    host: &dyn Host,
    recipe: &ProbeRecipe,
    environment: &CachedEnv,
    need_artifact: bool,
    spec: crate::configure::probe_pool::ChildResult,
) -> Option<(ObservedOutcome, PreparedPublish)> {
    let key = compute_probe_key(recipe);
    if compute_probe_key(&spec.recipe) != key
        || recipe.environment != environment.fingerprint
        || !spec.journal.output().is_empty()
        || spec.journal.verified_inputs(host).is_none()
    {
        return None;
    }
    let spec_bindings = spec.recipe.bindings.clone();
    let templated = template_outcome(&spec.recipe, &spec_bindings, &spec.outcome)?;
    let (trace, checks) = spec.journal.into_pure_inputs()?;
    if !entry_fits(&trace, &checks, &templated) {
        return None;
    }
    let bindings = recipe.bindings.clone().with_canonical(host);
    let (foreground_artifact, publish_bytes) = match (&templated.artifact, spec.outcome.artifact) {
        (None, None) => (None, None),
        (Some(reference), Some(mut artifact)) => {
            artifact.relative_path = path::to_native(&reference.relative_path.render(&bindings)?);
            if !is_relative_artifact(&artifact.relative_path) {
                return None;
            }
            if need_artifact {
                let bytes = artifact.bytes.clone();
                (Some(artifact), Some(bytes))
            } else {
                (None, Some(artifact.bytes))
            }
        }
        _ => return None,
    };
    let observed = render_outcome(&templated, &bindings, foreground_artifact)?;
    let retained_bytes = spec
        .recipe
        .queued_bytes()
        .saturating_add(spec_bindings.byte_size())
        .saturating_add(templated.output.encoded_size_bound())
        .saturating_add(checks.encoded_size_bound())
        .saturating_add(trace.len().saturating_mul(128))
        .saturating_add(publish_bytes.as_ref().map_or(0, Vec::len))
        .saturating_add(environment_bytes(&environment.raw));
    let prepared = PreparedPublish {
        key,
        recipe: spec.recipe,
        bindings: spec_bindings,
        payload: templated,
        artifact_bytes: publish_bytes,
        trace,
        checks,
        retained_bytes,
        environment: Arc::clone(&environment.raw),
    };
    Some((observed, prepared))
}

fn render_outcome(
    outcome: &ProbeOutcome,
    bindings: &super::template::PathBindings,
    artifact: Option<Artifact>,
) -> Option<ObservedOutcome> {
    if outcome.diagnostics.len() > MAX_DIAGNOSTICS {
        return None;
    }
    let output = outcome.output.render(bindings)?;
    let mut remaining = MAX_ARTIFACT_BYTES.checked_sub(output.len())?;
    let mut diagnostics = Vec::with_capacity(outcome.diagnostics.len());
    for diagnostic in &outcome.diagnostics {
        let message = diagnostic.message.render_bounded(bindings, remaining)?;
        remaining -= message.len();
        diagnostics.push(ProbeDiagnostic {
            stream: diagnostic.stream,
            message,
        });
    }
    Some(ObservedOutcome {
        max_start_depth: outcome.max_start_depth,
        compiled: outcome.compiled,
        exit_code: outcome.exit_code,
        output,
        artifact,
        diagnostics,
    })
}

fn template_outcome(
    recipe: &ProbeRecipe,
    bindings: &super::template::PathBindings,
    outcome: &ObservedOutcome,
) -> Option<ProbeOutcome> {
    if outcome.diagnostics.len() > MAX_DIAGNOSTICS
        || outcome
            .diagnostics
            .iter()
            .fold(outcome.output.len(), |bytes, diagnostic| {
                bytes.saturating_add(diagnostic.message.len())
            })
            > MAX_ARTIFACT_BYTES
    {
        return None;
    }
    if recipe.scope == ReuseScope::VerifiedRelocation && !bindings.can_scan_aliases() {
        return None;
    }
    let template_capture = super::template::TemplateCapture::new(bindings);
    let capture = |bytes: &[u8]| {
        let template = match recipe.scope {
            ReuseScope::ExactBindings => Templated::literal(bytes)?,
            ReuseScope::VerifiedRelocation => {
                let template = template_capture.capture(bytes)?;
                if template.has_leak(bindings) {
                    return None;
                }
                template
            }
        };
        round_trip_verify(&template, bindings, bytes).then_some(template)
    };
    let output = capture(&outcome.output)?;
    let diagnostics = outcome
        .diagnostics
        .iter()
        .map(|diagnostic| {
            Some(ProbeDiagnostic {
                stream: diagnostic.stream,
                message: capture(&diagnostic.message)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let artifact = match &outcome.artifact {
        None => None,
        Some(artifact)
            if outcome.compiled
                && artifact.bytes.len() <= MAX_ARTIFACT_BYTES
                && is_relative_artifact(&artifact.relative_path)
                && (recipe.scope == ReuseScope::ExactBindings
                    || !bindings.has_path_leak(&artifact.bytes)) =>
        {
            Some(ArtifactRef {
                blob: Digest::hash(&artifact.bytes),
                relative_path: capture(&path::from_native(&artifact.relative_path))?,
                mode: artifact.mode,
            })
        }
        Some(_) => return None,
    };
    Some(ProbeOutcome {
        max_start_depth: outcome.max_start_depth,
        compiled: outcome.compiled,
        exit_code: outcome.exit_code,
        output,
        artifact,
        diagnostics,
    })
}

#[cfg(test)]
#[path = "cache_test_support.rs"]
pub(crate) mod test_support;

#[cfg(all(test, unix))]
#[path = "cache_tests.rs"]
/// Test fixtures shared by the cache and the worker pool.
pub(in super::super) mod tests;

#[cfg(all(test, unix))]
mod payload_shape_tests {
    use rcmake_host::PureHost;
    use rcmake_store::probe_payload_valid;

    use super::super::journal::{JournalHost, JournalMode};
    use super::*;

    fn shape(probe: &CachedProbe, blobs: Vec<Digest>) -> bool {
        probe_payload_valid(&Entry {
            trace: Vec::new(),
            blobs,
            payload: probe.to_json(),
        })
    }

    /// The store admits imported probe entries by its payload check. Each typed
    /// record must pass it, and a record with a wrong artifact role must fail it.
    #[test]
    fn typed_probe_records_match_the_store_payload_check() -> Result<(), Box<dyn std::error::Error>>
    {
        let host = PureHost::default();
        let scratch = std::path::Path::new("/work/scratch");
        host.create_dir_all(scratch)?;
        let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?.finish();
        let (_, checks) = journal.verified_inputs(&host).ok_or("checks")?;
        let blob = Digest::from_bytes([0x44; 32]);
        let mut probe = CachedProbe {
            outcome: ProbeOutcome {
                max_start_depth: 3,
                compiled: true,
                exit_code: 0,
                output: Templated::literal(b"ok").ok_or("template")?,
                artifact: Some(ArtifactRef {
                    blob,
                    relative_path: Templated::literal(b"bin/cmTC_1").ok_or("template")?,
                    mode: 0o755,
                }),
                diagnostics: Vec::new(),
            },
            checks: checks.clone(),
        };
        assert!(shape(&probe, vec![blob]));
        assert!(!shape(&probe, Vec::new()));
        assert!(!shape(&probe, vec![Digest::from_bytes([0x45; 32])]));
        assert!(!shape(&probe, vec![blob, Digest::from_bytes([0x45; 32])]));

        probe.outcome.compiled = false;
        assert!(
            !shape(&probe, vec![blob]),
            "a failed outcome has no artifact"
        );
        probe.outcome.artifact = None;
        assert!(shape(&probe, Vec::new()));
        assert!(!shape(&probe, vec![blob]));
        probe.outcome.compiled = true;
        assert!(
            shape(&probe, Vec::new()),
            "a compiled outcome can keep no artifact"
        );
        assert!(!probe_payload_valid(&Entry {
            trace: Vec::new(),
            blobs: Vec::new(),
            payload: Value::string("probe"),
        }));
        Ok(())
    }

    /// The store check and the typed `checks` record accept the same values.
    #[test]
    fn journal_checks_match_the_store_schema() -> Result<(), Box<dyn std::error::Error>> {
        let probe = |checks: Value| -> Result<Value, Box<dyn std::error::Error>> {
            let outcome = ProbeOutcome {
                max_start_depth: 0,
                compiled: false,
                exit_code: 1,
                output: Templated::literal(b"").ok_or("template")?,
                artifact: None,
                diagnostics: Vec::new(),
            };
            Ok(Value::object_from([
                ("outcome", outcome.to_json()),
                ("checks", checks),
            ]))
        };
        let store_accepts = |payload: Value| {
            probe_payload_valid(&Entry {
                trace: Vec::new(),
                blobs: Vec::new(),
                payload,
            })
        };
        let every = JournalChecks::every_variant().to_json();
        let typed_round_trip = JournalChecks::from_json(&every)?;
        assert_eq!(typed_round_trip, JournalChecks::every_variant());
        assert!(store_accepts(probe(every.clone())?));
        let digest = Digest::from_bytes([1; 32]).to_json();
        let pair = |check: Value| Value::array_from([Value::array_from([check, digest.clone()])]);
        let samples = [
            every,
            Value::Array(Vec::new()),
            Value::object(),
            pair(Value::string("Unknown")),
            pair(Value::object_from([("Link", Value::Bool(true))])),
            pair(Value::object_from([("Request", Value::Int(-1))])),
            pair(Value::object_from([(
                "Metadata",
                Value::array_from([Value::string("/a")]),
            )])),
            pair(Value::object_from([(
                "Slice",
                Value::array_from([Value::string("/a"), Value::object()]),
            )])),
            Value::array_from([Value::array_from([Value::string("System")])]),
            Value::array_from([Value::array_from([
                Value::string("System"),
                Value::string("short"),
            ])]),
        ];
        for sample in samples {
            assert_eq!(
                JournalChecks::from_json(&sample).is_ok(),
                store_accepts(probe(sample.clone())?),
                "{sample:?}"
            );
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod exclusion_tests {
    use rcmake_host::PureHost;

    use super::super::journal::{JournalHost, JournalMode};
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn listing(policy: TreePolicy) -> InputStamp {
        InputStamp::TreeListing {
            path: PathBuf::from("/work/root"),
            digest: Digest::from_bytes([7; 32]),
            policy,
        }
    }

    fn entry(
        host: &PureHost,
        trace: Trace,
    ) -> Result<Entry<CachedProbe>, Box<dyn std::error::Error>> {
        let scratch = Path::new("/work/journal");
        host.create_dir_all(scratch)?;
        let journal = JournalHost::new(host, scratch, JournalMode::Observe, None)?.finish();
        let (_, checks) = journal.verified_inputs(host).ok_or("checks")?;
        Ok(Entry {
            trace,
            blobs: Vec::new(),
            payload: CachedProbe {
                outcome: ProbeOutcome {
                    max_start_depth: 0,
                    compiled: false,
                    exit_code: 1,
                    output: Templated::literal(b"").ok_or("template")?,
                    artifact: None,
                    diagnostics: Vec::new(),
                },
                checks: checks.clone(),
            },
        })
    }

    /// An excluded subtree must be the scratch of this call or lie below it.
    #[test]
    fn exclusions_outside_this_scratch_are_rejected() -> TestResult {
        let host = PureHost::default();
        let root = Path::new("/work/root");
        let recipe = test_support::recipe(&host, root)?;
        let scratch = root.join("scratch");
        let fits = |excluded: Vec<PathBuf>| -> Result<bool, Box<dyn std::error::Error>> {
            let entry = entry(&host, vec![listing(TreePolicy::Excluding(excluded))])?;
            Ok(payload_fits_recipe(&host, &recipe, &entry))
        };
        assert!(fits(vec![scratch.clone()])?);
        assert!(fits(vec![scratch.join("CMakeFiles/cmTC_1.dir")])?);
        assert!(payload_fits_recipe(
            &host,
            &recipe,
            &entry(&host, vec![listing(TreePolicy::Ordinary)])?
        ));
        for rejected in [
            // An empty exclusion list has no producer.
            Vec::new(),
            // The scratch of another call can hide a changed header.
            vec![root.join("other-scratch")],
            vec![scratch.clone(), root.join("include")],
            // A parent of the scratch hides more than the scratch.
            vec![root.to_path_buf()],
            vec![PathBuf::from("/")],
            // A `..` can spell a path outside the scratch.
            vec![scratch.join("../include")],
            vec![PathBuf::from("scratch")],
        ] {
            assert!(!fits(rejected.clone())?, "{rejected:?}");
        }
        Ok(())
    }

    /// The size bound counts the excluded paths of a listing.
    #[test]
    fn entry_size_bound_counts_excluded_paths() -> TestResult {
        let host = PureHost::default();
        let long = PathBuf::from(format!("/work/root/{}", "x".repeat(3 * 1024 * 1024)));
        let checks = entry(&host, Vec::new())?.payload.checks;
        let outcome = entry(&host, Vec::new())?.payload.outcome;
        assert!(entry_fits(
            &[listing(TreePolicy::Ordinary)],
            &checks,
            &outcome
        ));
        assert!(!entry_fits(
            &[listing(TreePolicy::Excluding(vec![long]))],
            &checks,
            &outcome
        ));
        Ok(())
    }
}

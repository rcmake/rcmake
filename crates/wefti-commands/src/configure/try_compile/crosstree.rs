// SPDX-License-Identifier: MIT OR Apache-2.0

//! Verified toolchain facts that configures in other build directories reuse.
//!
//! A configure in a new build directory asks the same toolchain and platform
//! questions as an earlier configure: `ninja --version`, `xcrun --find`, the Clang
//! driver queries, the include search list, `ld -v`, and the compiler
//! identification compiles. A [`CrossTree`] keeps each verified answer in the user
//! probe cache as an entry of [`Domain::ConfigureV1`].
//!
//! The store writes each entry atomically in a private directory, frames it with
//! a format version and a SHA-256 checksum, limits its size, and checks its input
//! trace again before each hit. Each key holds the engine identity and the schema
//! version of this module, so a different `wefti` build never reads the facts of
//! another build. The caller checks each fact that the trace cannot hold, for
//! example a live platform state digest, before it uses the fact.
//!
//! Cross-tree facts are active only in the probe cache modes `ReadWrite` and
//! `ReadOnly`. Off, verify, the oracle mode (`WEFTI_ORACLE_MODE=1`), a host that
//! cannot run processes, and a session that traces, profiles, or debugs commands
//! use none.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use wefti_base::BString;
use wefti_eval::Cx;
use wefti_host::{Host, ProcessResult, RunOutput};
use wefti_json::Value;
use wefti_store::{
    Digest, Domain, Entry, KeyHasher, PublishOutcome, StoreConfig, StoreMode, Trace, TraceMemo,
};

use super::active::{ProbeRuntime, RemoteProbe};
use super::cache::ProbeCache;

/// The schema of every cross-tree key and payload. Change it when the meaning
/// of a stored fact changes.
const SCHEMA: &[u8] = b"wefti cross-tree facts v1";

/// The largest output of one stored process. A larger output is not stored.
pub(in crate::configure) const MAX_OUTPUT_BYTES: usize = 1 << 20;

/// The largest number of stamps in one stored trace.
const MAX_TRACE: usize = 4096;

/// A handle to the cross-tree facts of the user probe cache.
#[derive(Clone)]
pub(in crate::configure) struct CrossTree {
    host: Arc<dyn Host>,
    /// The probe cache of the session, which shares one store session. A
    /// detached reader ([`CrossTree::detached_reader`]) has none.
    cache: Option<Arc<ProbeCache>>,
    memo: Arc<TraceMemo>,
    store: StoreConfig,
    engine: Digest,
    remote: Option<Arc<RemoteProbe>>,
}

/// The key of one cross-tree fact. Make it with [`CrossTree::key`].
pub(in crate::configure) struct FactKey {
    digest: Digest,
    kind: &'static str,
}

/// A builder for a [`FactKey`]. Each field has its own tag, so two different
/// field sequences never give the same key.
pub(in crate::configure) struct KeyBuilder {
    hasher: KeyHasher,
    next: u16,
    kind: &'static str,
}

impl KeyBuilder {
    /// Add one byte string.
    pub(in crate::configure) fn bytes(mut self, value: &[u8]) -> Self {
        self.hasher.field(self.next, value);
        self.next = self.next.saturating_add(1);
        self
    }

    /// Add one path.
    pub(in crate::configure) fn path(self, value: &Path) -> Self {
        self.bytes(value.as_os_str().as_encoded_bytes())
    }

    /// Add one digest.
    pub(in crate::configure) fn digest(self, value: Digest) -> Self {
        self.bytes(value.as_bytes())
    }

    /// Add the number of items and then each item.
    pub(in crate::configure) fn list<T: AsRef<[u8]>>(self, items: &[T]) -> Self {
        let count = u64::try_from(items.len()).unwrap_or(u64::MAX);
        let mut builder = self.bytes(&count.to_le_bytes());
        for item in items {
            builder = builder.bytes(item.as_ref());
        }
        builder
    }

    /// Return the key.
    pub(in crate::configure) fn finish(self) -> FactKey {
        FactKey {
            digest: self.hasher.finish(),
            kind: self.kind,
        }
    }
}

impl CrossTree {
    pub(super) fn new(
        host: Arc<dyn Host>,
        cache: Arc<ProbeCache>,
        store: StoreConfig,
        engine: Digest,
        remote: Option<Arc<RemoteProbe>>,
    ) -> Self {
        Self {
            host,
            memo: Arc::clone(&cache.memo),
            cache: Some(cache),
            store,
            engine,
            remote,
        }
    }

    /// Return a read-only handle for work that starts before the probe runtime
    /// exists, such as the session-start platform queries.
    ///
    /// The handle reads the store that the probe runtime of `host` uses. The
    /// probe cache mode is not known yet, so the caller must use a fact only
    /// after [`for_cx`] also gives facts. The handle never writes, and it does
    /// nothing when the environment turns the probe cache off or to verify mode.
    pub(in crate::configure) fn detached_reader(
        host: Arc<dyn Host>,
        memo: Arc<TraceMemo>,
    ) -> Option<Self> {
        let env_is = |name: &[u8], values: &[&[u8]]| {
            host.env_get(name)
                .is_some_and(|value| values.contains(&value.as_slice()))
        };
        if oracle_mode(host.as_ref())
            || env_is(b"WEFTI_PROBE_CACHE", &[b"off", b"0", b"verify"])
            || env_is(b"WEFTI_NO_PROBE_CACHE", &[b"1"])
            || !host.supports_process_execution()
        {
            return None;
        }
        let mut store = StoreConfig::from_host(host.as_ref());
        if let Some(root) = host
            .env_get(b"WEFTI_PROBE_CACHE_DIR")
            .filter(|value| !value.is_empty())
        {
            store.root = host.initial_cwd().join(wefti_host::path::to_native(&root));
        }
        if !store.root.is_absolute() {
            return None;
        }
        store.mode = StoreMode::ReadOnly;
        let engine = engine_identity(host.as_ref(), &memo)?;
        Some(Self {
            host,
            cache: None,
            memo,
            store,
            engine,
            remote: None,
        })
    }

    /// The session memo for file digests.
    pub(in crate::configure) fn memo(&self) -> &TraceMemo {
        &self.memo
    }

    /// Run `f` with a store of `config`, through the store session of the probe
    /// cache if there is one.
    fn with_store<R>(
        &self,
        config: StoreConfig,
        f: impl FnOnce(&wefti_store::Store<'_>) -> R,
    ) -> wefti_host::HostResult<R> {
        match &self.cache {
            Some(cache) => cache.with_store(self.host.as_ref(), config, f),
            None => {
                let store = wefti_store::Store::new(self.host.as_ref(), config)?
                    .with_trace_memo(&self.memo);
                Ok(f(&store))
            }
        }
    }

    /// Return `true` if this session can store new facts.
    pub(in crate::configure) fn writable(&self) -> bool {
        self.cache.is_some() && self.store.mode == StoreMode::ReadWrite
    }

    /// Start the key of a fact of `kind`.
    pub(in crate::configure) fn key(&self, kind: &'static str) -> KeyBuilder {
        let mut hasher = KeyHasher::new(Domain::ConfigureV1);
        hasher.field(0, SCHEMA);
        hasher.field(1, kind.as_bytes());
        hasher.field(2, self.engine.as_bytes());
        KeyBuilder {
            hasher,
            next: 16,
            kind,
        }
    }

    /// Read the body of a stored fact.
    ///
    /// The store checks the frame checksum, the format version, the size limit,
    /// and each stamp of the trace. A fact of another kind, an invalid entry, a
    /// changed input, and a store error all give `None`.
    pub(in crate::configure) fn get(&self, key: &FactKey) -> Option<Value> {
        self.get_verified(key, |_| true)
    }

    /// Read a fact only when its request-specific input stamps and payload match.
    pub(in crate::configure) fn get_verified(
        &self,
        key: &FactKey,
        validate: impl Fn(&Entry<Value>) -> bool,
    ) -> Option<Value> {
        let accept = |entry: &Entry<Value>| {
            entry.trace.len() <= MAX_TRACE
                && envelope_kind(&entry.payload) == Some(key.kind)
                && validate(entry)
        };
        let mut config = self.store.clone();
        config.mode = StoreMode::ReadOnly;
        let entry = self
            .with_store(config, |store| {
                store.get_entry_accepted::<Value>(Domain::ConfigureV1, key.digest, &accept)
            })
            .ok()
            .and_then(Result::ok)
            .flatten()
            .or_else(|| {
                let remote = self.remote.as_ref()?;
                self.with_store(self.store.clone(), |store| {
                    remote.get_configure(self.host.as_ref(), store, key.digest, |entry| {
                        !entry.trace.is_empty() && accept(entry)
                    })
                })
                .ok()?
            })?;
        body(entry.payload)
    }

    /// Store a verified fact. `trace` holds the inputs that must still match
    /// before a later hit, and `blobs` the blobs that the body names.
    ///
    /// Return `true` if the store holds the fact after the call.
    pub(in crate::configure) fn put(
        &self,
        key: &FactKey,
        trace: Trace,
        body: Value,
        blobs: Vec<Digest>,
    ) -> bool {
        if !self.writable() || trace.len() > MAX_TRACE {
            return false;
        }
        let entry = Entry {
            trace,
            blobs,
            payload: Value::object_from([
                ("kind", Value::string(key.kind)),
                ("schema", Value::String(BString::from(SCHEMA))),
                ("body", body),
            ]),
        };
        // A previous entry stays only with the same body. A previous entry whose
        // trace still holds but whose body differs, for example a query result
        // whose live state changed, is replaced.
        let outcome = self
            .with_store(self.store.clone(), |store| {
                store.put_entry_checked(
                    Domain::ConfigureV1,
                    key.digest,
                    &entry,
                    |previous: &Entry<Value>, _| previous.payload == entry.payload,
                    || true,
                )
            })
            .ok()
            .and_then(Result::ok);
        if outcome == Some(PublishOutcome::Published)
            && let Some(remote) = &self.remote
        {
            remote.put_configure(self.host.as_ref(), &self.store, key.digest);
        }
        matches!(
            outcome,
            Some(PublishOutcome::Published | PublishOutcome::AlreadyPresent)
        )
    }

    /// Store `bytes` as a blob and return its digest.
    pub(in crate::configure) fn put_blob(&self, bytes: &[u8]) -> Option<Digest> {
        if !self.writable() {
            return None;
        }
        self.with_store(self.store.clone(), |store| store.put_blob(bytes))
            .ok()?
            .ok()
    }

    /// Read a blob of at most `limit` bytes. The store checks its checksum.
    pub(in crate::configure) fn get_blob(&self, digest: Digest, limit: usize) -> Option<Vec<u8>> {
        let mut config = self.store.clone();
        config.mode = StoreMode::ReadOnly;
        self.with_store(config, |store| store.get_blob_with_limit(digest, limit))
            .ok()?
            .ok()?
    }
}

/// Return the cross-tree facts of the session of `cx`, if they are active.
pub(in crate::configure) fn for_cx(cx: &Cx<'_>) -> Option<CrossTree> {
    if cx.observes_command_execution() || !cx.host().supports_process_execution() {
        return None;
    }
    cx.session_data::<Arc<ProbeRuntime>>()?.crosstree()
}

/// Return `true` if the oracle mode is on in `host`.
pub(super) fn oracle_mode(host: &dyn Host) -> bool {
    host.env_get(b"WEFTI_ORACLE_MODE")
        .is_some_and(|value| value == "1")
}

/// Return the identity of the running engine: the compile-time build identity
/// of the native CLI, or else the digest of the executable.
pub(super) fn engine_identity(host: &dyn Host, memo: &TraceMemo) -> Option<Digest> {
    if let Some(identity) = wefti_base::build_id::build_identity() {
        return Some(Digest::from_bytes(identity));
    }
    let exe = host.current_exe().ok()?;
    memo.file_digest(host, &exe).ok()
}

fn envelope_kind(payload: &Value) -> Option<&str> {
    let schema = payload.get("schema")?.as_bytes()?;
    if schema != SCHEMA {
        return None;
    }
    payload.get("kind")?.as_str()
}

fn body(payload: Value) -> Option<Value> {
    match payload {
        Value::Object(mut object) => object.remove(b"body".as_slice()),
        _ => None,
    }
}

/// Hash the environment of a toolchain query for a cross-tree key.
///
/// Leave out shell and job metadata (see `process_environment`), and a locale
/// variable with an empty value, which POSIX treats as unset. With `locale`
/// false, leave out each locale variable. Sort the pairs, so that the order of
/// the host environment does not change the key.
pub(in crate::configure) fn environment_digest(
    environment: &[(BString, BString)],
    locale: bool,
) -> Digest {
    let mut normalized = environment.to_vec();
    super::plan::process_environment(&mut normalized);
    normalized.retain(|(name, value)| {
        !super::plan::is_locale_variable(name) || (locale && !value.is_empty())
    });
    normalized.sort();
    normalized.dedup_by(|later, earlier| later.0 == earlier.0);
    let mut key = KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"cross-tree environment");
    for (name, value) in &normalized {
        key.field(1, name);
        key.field(2, value);
    }
    key.finish()
}

/// Encode bytes as lowercase hex digits.
pub(in crate::configure) fn hex(bytes: &[u8]) -> Value {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    Value::String(out.into())
}

/// Decode a field written by [`hex`]. Return `None` above `limit` bytes.
pub(in crate::configure) fn unhex(value: &Value, limit: usize) -> Option<Vec<u8>> {
    let text = value.as_bytes()?;
    let (pairs, rest) = text.as_chunks::<2>();
    if !rest.is_empty() || pairs.len() > limit {
        return None;
    }
    let nibble = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|v| u8::try_from(v).ok())
    };
    pairs
        .iter()
        .map(|&[high, low]| Some((nibble(high)? << 4) | nibble(low)?))
        .collect()
}

/// Encode the result of one process that exited with a status.
///
/// Return `None` for another result or an output above [`MAX_OUTPUT_BYTES`].
pub(in crate::configure) fn encode_output(output: &RunOutput) -> Option<Value> {
    let [ProcessResult::Exited(code)] = output.results.as_slice() else {
        return None;
    };
    if output.stdout.len().saturating_add(output.stderr.len()) > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(Value::Object(BTreeMap::from([
        ("code".into(), Value::Int(i64::from(*code))),
        ("stdout".into(), hex(&output.stdout)),
        ("stderr".into(), hex(&output.stderr)),
    ])))
}

/// Decode a result written by [`encode_output`].
pub(in crate::configure) fn decode_output(value: &Value) -> Option<RunOutput> {
    let code = match value.get("code")? {
        Value::Int(code) => i32::try_from(*code).ok()?,
        Value::UInt(code) => i32::try_from(*code).ok()?,
        _ => return None,
    };
    let stdout = unhex(value.get("stdout")?, MAX_OUTPUT_BYTES)?;
    let stderr = unhex(value.get("stderr")?, MAX_OUTPUT_BYTES)?;
    if stdout.len().saturating_add(stderr.len()) > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(RunOutput {
        results: vec![ProcessResult::Exited(code)],
        stdout,
        stderr,
    })
}

#[cfg(all(test, unix))]
pub(in crate::configure) mod test_support {
    //! A Darwin `PureHost` and probe runtimes that share one user probe cache.

    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use wefti_eval::{ProbeCacheMode, Services};
    use wefti_host::{
        Host, HostError, HostResult, Input, ProcessResult, PureHost, RunOutput, SystemInfo, path,
    };

    use super::super::active::ProbeRuntime;

    /// Return a Darwin host with the probe cache in `/store` and an engine
    /// executable to hash.
    pub(in crate::configure) fn darwin_host() -> HostResult<Arc<PureHost>> {
        let host = Arc::new(PureHost::default());
        host.set_system(SystemInfo {
            sysname: "Darwin".into(),
            release: "27.0.0".into(),
            version: "Darwin Kernel Version 27.0.0".into(),
            machine: "arm64".into(),
            hostname: "test".into(),
            cpu_count: 4,
            physical_cpu_count: 0,
            total_memory: 16 << 30,
            pid: 1,
        })?;
        host.seed_file(Path::new("/usr/local/bin/cmake"), b"engine")?;
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(b"/store"));
        host.env_set(b"HOME", Some(b"/home/user"));
        host.env_set(b"PATH", Some(b"/usr/bin:/bin"));
        Ok(host)
    }

    /// Seed an executable file.
    pub(in crate::configure) fn program(
        host: &PureHost,
        file: &str,
        bytes: &[u8],
    ) -> HostResult<()> {
        host.seed_file(Path::new(file), bytes)?;
        host.set_permissions(Path::new(file), 0o755)
    }

    /// Install a signed object cache that keeps uploads in memory.
    pub(in crate::configure) fn signed_remote(host: &PureHost) -> HostResult<Arc<AtomicUsize>> {
        program(host, "/usr/bin/curl", b"curl")?;
        for (name, value) in [
            ("WEFTI_CACHE_REMOTE", "https://cache.example"),
            ("WEFTI_CACHE_REMOTE_TRUST", "signed"),
            ("WEFTI_CACHE_REMOTE_KEY", "fixture signing key"),
            ("WEFTI_CACHE_REMOTE_WRITE", "1"),
            ("WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", "1"),
        ] {
            host.env_set(name.as_bytes(), Some(value.as_bytes()));
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        let objects = Mutex::new(BTreeMap::<String, Vec<u8>>::new());
        host.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .filter(|command| command.program == "/usr/bin/curl")
                .ok_or_else(|| HostError::unsupported("Expected curl."))?;
            let Input::Bytes(stdin) = &request.stdin else {
                return Err(HostError::unsupported("Expected curl settings."));
            };
            let text = std::str::from_utf8(stdin)
                .map_err(|_| HostError::unsupported("Invalid curl settings."))?;
            let url = text
                .lines()
                .find_map(|line| {
                    line.strip_prefix("url = \"https://cache.example/")?
                        .strip_suffix('"')
                })
                .ok_or_else(|| HostError::unsupported("Expected the cache URL."))?;
            count.fetch_add(1, Ordering::Relaxed);
            let mut objects = objects
                .lock()
                .map_err(|_| HostError::unsupported("Cache fixture lock failed."))?;
            let stdout = if let Some(file) = command.args.windows(2).find_map(|pair| match pair {
                [flag, file] if flag == "--upload-file" => Some(file),
                _ => None,
            }) {
                objects.insert(
                    url.to_owned(),
                    host.read_regular(&path::to_native(file), 16 << 20)?,
                );
                b"201".to_vec()
            } else if let Some(bytes) = objects.get(url) {
                [bytes.as_slice(), b"200"].concat()
            } else {
                b"404".to_vec()
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout,
                ..RunOutput::default()
            })
        })?;
        Ok(requests)
    }

    /// Make the probe runtime of a new configure session of `build`.
    pub(in crate::configure) fn runtime(
        host: &Arc<PureHost>,
        build: &str,
        mode: ProbeCacheMode,
    ) -> HostResult<Arc<ProbeRuntime>> {
        let mut services = Services::default();
        services.speed.probe_cache = mode;
        services.speed.probe_jobs = std::num::NonZeroUsize::new(2);
        host.create_dir_all(Path::new(build))?;
        let live: Arc<dyn Host> = host.clone();
        ProbeRuntime::new(
            live,
            Path::new("/work/src"),
            Path::new(build),
            &services,
            None,
        )
        .map(Arc::new)
        .ok_or_else(|| HostError::unsupported("no probe runtime"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use wefti_eval::ProbeCacheMode;
    use wefti_host::HostResult;

    #[test]
    fn facts_are_active_only_in_read_write_and_read_only_modes() -> HostResult<()> {
        let host = test_support::darwin_host()?;
        let active = |mode| -> HostResult<Option<bool>> {
            Ok(test_support::runtime(&host, "/work/b", mode)?
                .crosstree()
                .map(|facts| facts.writable()))
        };
        assert_eq!(active(ProbeCacheMode::ReadWrite)?, Some(true));
        assert_eq!(active(ProbeCacheMode::ReadOnly)?, Some(false));
        assert_eq!(active(ProbeCacheMode::Verify)?, None);
        assert_eq!(active(ProbeCacheMode::Off)?, None);
        host.env_set(b"WEFTI_ORACLE_MODE", Some(b"1"));
        assert_eq!(active(ProbeCacheMode::ReadWrite)?, None);
        Ok(())
    }

    #[test]
    fn a_fact_needs_the_same_engine_kind_and_trace() -> HostResult<()> {
        let host = test_support::darwin_host()?;
        test_support::program(&host, "/tools/input", b"one")?;
        let facts = test_support::runtime(&host, "/work/b1", ProbeCacheMode::ReadWrite)?
            .crosstree()
            .ok_or_else(|| wefti_host::HostError::unsupported("no facts"))?;
        let trace = vec![wefti_store::InputStamp::FileHash {
            path: "/tools/input".into(),
            digest: wefti_store::file_digest(host.as_ref(), Path::new("/tools/input"))?,
        }];
        let key = facts.key("test fact").bytes(b"a").finish();
        assert!(facts.put(&key, trace, Value::string("stored"), Vec::new()));
        // A new session of another build directory reads the fact.
        let later = test_support::runtime(&host, "/work/b2", ProbeCacheMode::ReadOnly)?
            .crosstree()
            .ok_or_else(|| wefti_host::HostError::unsupported("no facts"))?;
        assert_eq!(later.get(&key), Some(Value::string("stored")));
        // A read-only session stores nothing.
        let other = later.key("test fact").bytes(b"b").finish();
        assert!(!later.put(&other, Vec::new(), Value::Null, Vec::new()));
        assert_eq!(later.get(&other), None);
        // Another kind with the same fields is another key.
        assert_eq!(
            later.get(&later.key("other fact").bytes(b"a").finish()),
            None
        );
        // A changed input of the trace gives a miss.
        test_support::program(&host, "/tools/input", b"two")?;
        let fresh = test_support::runtime(&host, "/work/b3", ProbeCacheMode::ReadOnly)?
            .crosstree()
            .ok_or_else(|| wefti_host::HostError::unsupported("no facts"))?;
        assert_eq!(fresh.get(&key), None);
        // Another engine never reads the fact.
        test_support::program(&host, "/usr/local/bin/cmake", b"new engine")?;
        test_support::program(&host, "/tools/input", b"one")?;
        let rebuilt = test_support::runtime(&host, "/work/b4", ProbeCacheMode::ReadOnly)?
            .crosstree()
            .ok_or_else(|| wefti_host::HostError::unsupported("no facts"))?;
        assert_eq!(
            rebuilt.get(&rebuilt.key("test fact").bytes(b"a").finish()),
            None
        );
        Ok(())
    }

    #[test]
    fn remote_facts_without_input_stamps_are_skipped() -> HostResult<()> {
        let host = test_support::darwin_host()?;
        let calls = test_support::signed_remote(&host)?;
        let facts = |build| {
            test_support::runtime(&host, build, ProbeCacheMode::ReadWrite)?
                .crosstree()
                .ok_or_else(|| wefti_host::HostError::unsupported("Expected configure facts."))
        };
        let source = facts("/work/writer")?;
        let key = source.key("toolchain evidence").finish();
        assert!(source.put(
            &key,
            Vec::new(),
            Value::string("unchecked result"),
            Vec::new()
        ));
        assert_eq!(source.get(&key), Some(Value::string("unchecked result")));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(b"/cold"));
        let target = facts("/work/reader")?;
        assert!(target.get(&key).is_none());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 3);
        Ok(())
    }

    #[test]
    fn environment_digest_ignores_order_session_variables_and_empty_locales() {
        let pairs = |items: &[(&str, &str)]| -> Vec<(BString, BString)> {
            items
                .iter()
                .map(|(name, value)| (BString::from(*name), BString::from(*value)))
                .collect()
        };
        let base = environment_digest(&pairs(&[("PATH", "/usr/bin"), ("HOME", "/h")]), true);
        assert_eq!(
            base,
            environment_digest(
                &pairs(&[
                    ("HOME", "/h"),
                    ("LC_ALL", ""),
                    ("ACTIONS_RUNTIME_TOKEN", "runner token"),
                    ("GITHUB_ENV", "/runner/commands/env"),
                    ("GITHUB_SHA", "commit"),
                    ("GITHUB_REF", "refs/heads/main"),
                    ("RUNNER_TRACKING_ID", "runner instance"),
                    ("AWS_SESSION_TOKEN", "AWS session"),
                    ("PWD", "/elsewhere"),
                    ("PATH", "/usr/bin"),
                ]),
                true
            )
        );
        assert_ne!(
            base,
            environment_digest(
                &pairs(&[("PATH", "/usr/bin"), ("HOME", "/h"), ("LC_ALL", "C")]),
                true
            )
        );
        assert_eq!(
            base,
            environment_digest(
                &pairs(&[("PATH", "/usr/bin"), ("HOME", "/h"), ("LC_ALL", "C")]),
                false
            )
        );
        assert_ne!(
            base,
            environment_digest(&pairs(&[("PATH", "/bin"), ("HOME", "/h")]), true)
        );
    }

    #[test]
    fn outputs_round_trip_and_reject_oversized_fields() {
        let output = RunOutput {
            results: vec![ProcessResult::Exited(72)],
            stdout: b"\x00\xffout".to_vec(),
            stderr: b"error\n".to_vec(),
        };
        let encoded = encode_output(&output);
        assert_eq!(encoded.as_ref().and_then(decode_output), Some(output));
        let signaled = RunOutput {
            results: vec![ProcessResult::Signaled(9)],
            ..RunOutput::default()
        };
        assert!(encode_output(&signaled).is_none());
        assert!(unhex(&Value::string("0"), 8).is_none());
        assert!(unhex(&Value::string("zz"), 8).is_none());
        assert!(unhex(&Value::string("0011"), 1).is_none());
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Cross-session persistence for journaled `try_compile` prelude snapshots in
//! [`rcmake_store::Domain::PreludeV1`].
//!
//! Raw environment values are never persisted to disk: every observed environment
//! read is already covered by hashed [`rcmake_store::InputStamp::EnvVar`] stamps in
//! `Entry::trace` and [`JournalChecks`] (`Check::Environment`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_base::secret::{contains_sensitive_value, is_sensitive_name};
use rcmake_fetch::LockEntry;
use rcmake_host::{Follow, Host};
use rcmake_json::{FieldError, FromJson, ToJson, Value, deny_unknown, object, req};
use rcmake_model::{CacheEntry, CacheType, PropertyMap};
use rcmake_store::{
    Digest, Domain, Entry, InputStamp, KeyHasher, StoreConfig, StoreMode, path_from_json,
    path_to_json,
};

use super::super::active::ProbeRuntime;
use super::super::cache::{ProbeCache, SnapshotEnvHost, environment_bytes};
use super::super::journal::{JournalChecks, PreludeJournalSlice};
use super::PreludeSnapshot;

const MAX_PERSISTED_VARS: usize = 16_384;
const MAX_PERSISTED_PROPS: usize = 4_096;
const MAX_PERSISTED_SCRATCH: usize = 4_096;
const MAX_PERSISTED_BYTES: usize = 4 * 1024 * 1024;
const PERSISTED_SCHEMA_VERSION: u32 = 1;

/// Persistent payload stored under [`Domain::PreludeV1`].
pub(super) struct PersistedPrelude {
    pub(super) normal_vars: Vec<(BString, BString)>,
    pub(super) cache_entries: Vec<(BString, CacheEntry)>,
    pub(super) global_props: PropertyMap,
    pub(super) root_dir_props: PropertyMap,
    pub(super) verified_scratch_missing: Vec<(PathBuf, bool)>,
    pub(super) missing_scratch: Vec<(PathBuf, bool)>,
    pub(super) checks: JournalChecks,
    pub(super) peak_depth_delta: usize,
}

impl PersistedPrelude {
    /// Verify every recorded scratch-relative absence still holds in `source_dir` and `binary_dir`.
    fn scratch_valid(&self, host: &dyn Host, source_dir: &Path, binary_dir: &Path) -> bool {
        let missing_in = |dir: &Path| {
            self.verified_scratch_missing
                .iter()
                .chain(self.missing_scratch.iter())
                .all(|(rel, follow_yes)| {
                    let follow = if *follow_yes { Follow::Yes } else { Follow::No };
                    host.metadata_fresh(&dir.join(rel), follow)
                        .is_err_and(|err| err.kind == std::io::ErrorKind::NotFound)
                })
        };
        missing_in(binary_dir) && (source_dir == binary_dir || missing_in(source_dir))
    }
}

/// Derive the store key for `Domain::PreludeV1` from `prelude_key` and the `rcmake` binary digest.
pub(super) fn persistent_key(prelude_key: Digest, executable: Digest) -> Digest {
    let mut hasher = KeyHasher::new(Domain::PreludeV1);
    hasher.field(0, b"try-compile-prelude-store-v1");
    hasher.field(1, prelude_key.as_bytes());
    hasher.field(2, executable.as_bytes());
    hasher.finish()
}

/// Look up and fully verify a persisted journaled prelude in [`Domain::PreludeV1`].
pub(super) fn load(
    runtime: &ProbeRuntime,
    store_key: Digest,
    caller_depth: usize,
    max_depth: usize,
    source_dir: &Path,
    binary_dir: &Path,
    owner: std::sync::Weak<super::PreludeCache>,
) -> Option<PreludeSnapshot> {
    let mut config = runtime.store_config().clone();
    if !matches!(config.mode, StoreMode::ReadWrite | StoreMode::ReadOnly) {
        return None;
    }
    config.mode = StoreMode::ReadOnly;
    let host = runtime.live_host().as_ref();
    let entry = runtime
        .probe_cache()
        .with_store(host, config, |store| {
            store
                .get_entry_accepted::<PersistedPrelude>(Domain::PreludeV1, store_key, &|entry| {
                    caller_depth.saturating_add(entry.payload.peak_depth_delta) <= max_depth
                        && entry.payload.checks.verify_prelude_fresh(host)
                        && entry.payload.scratch_valid(host, source_dir, binary_dir)
                })
                .ok()
                .flatten()
        })
        .ok()
        .flatten()?;
    let payload = entry.payload;
    let journal_slice = PreludeJournalSlice::from_persisted(
        entry.trace,
        payload.checks,
        payload.missing_scratch,
        host,
    );
    let verified_scratch_missing = payload
        .verified_scratch_missing
        .into_iter()
        .map(|(rel, follow_yes)| (rel, if follow_yes { Follow::Yes } else { Follow::No }))
        .collect();
    Some(PreludeSnapshot {
        owner,
        normal_vars: payload.normal_vars,
        cache_entries: payload.cache_entries,
        global_props: payload.global_props,
        root_dir_props: payload.root_dir_props,
        verified_reads: Vec::new(),
        verified_missing: Vec::new(),
        verified_scratch_missing,
        verified_exists: Vec::new(),
        verified_dirs: Vec::new(),
        verified_links: Vec::new(),
        verified_canonical: Vec::new(),
        verified_on_disk: Vec::new(),
        journal_slice: Some(journal_slice),
        peak_depth_delta: payload.peak_depth_delta,
        platform_dir_bound: None,
    })
}

/// Persist a verified journaled prelude snapshot into [`Domain::PreludeV1`].
/// A prelude entry prepared on the interpreter thread for a later store commit.
pub(in crate::configure) struct PreparedPrelude {
    key: Digest,
    entry: Box<Entry<PersistedPrelude>>,
    environment: Arc<[(BString, BString)]>,
    retained_bytes: usize,
}

impl PreparedPrelude {
    /// Return the persistent prelude key, which is unique among the pending entries of the
    /// publish queue.
    pub(in crate::configure) fn key(&self) -> Digest {
        self.key
    }

    /// Return the estimated heap footprint for queue admission limits.
    pub(in crate::configure) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Check every recorded observation again and write the entry under the store lock.
    ///
    /// The checks read the environment that the prelude observed and all other state
    /// live. A changed observation refuses the entry, and so does `cancelled` when it
    /// returns `true` before the write.
    pub(in crate::configure) fn commit(
        self,
        host: &dyn Host,
        config: &StoreConfig,
        cache: &ProbeCache,
        cancelled: impl Fn() -> bool,
    ) {
        if cancelled() {
            return;
        }
        let Self {
            key,
            entry,
            environment,
            ..
        } = self;
        let snapshot = SnapshotEnvHost::new(host, &environment);
        let host: &dyn Host = &snapshot;
        let _ = cache.with_store(host, config.clone(), |store| {
            let _ = store.put_entry_checked::<PersistedPrelude>(
                Domain::PreludeV1,
                key,
                &entry,
                |previous, _| previous.payload.checks.verify_prelude_fresh(host),
                || !cancelled() && entry.payload.checks.verify_prelude_fresh(host),
            );
        });
    }
}

#[cfg(test)]
impl PreparedPrelude {
    /// Build a prelude entry with no variables or properties for publisher tests.
    pub(in crate::configure) fn for_test(
        key: Digest,
        trace: rcmake_store::Trace,
        checks: JournalChecks,
        environment: Vec<(BString, BString)>,
        retained_bytes: usize,
    ) -> Self {
        Self {
            key,
            entry: Box::new(Entry {
                trace,
                blobs: Vec::new(),
                payload: PersistedPrelude {
                    normal_vars: Vec::new(),
                    cache_entries: Vec::new(),
                    global_props: PropertyMap::default(),
                    root_dir_props: PropertyMap::default(),
                    verified_scratch_missing: Vec::new(),
                    missing_scratch: Vec::new(),
                    checks,
                    peak_depth_delta: 0,
                },
            }),
            environment: environment.into(),
            retained_bytes,
        }
    }
}

/// Persist a completed prelude snapshot.
///
/// The interpreter thread prepares the entry. The ordered background publisher
/// commits it when one runs, and this thread commits it otherwise.
pub(super) fn publish(
    runtime: &ProbeRuntime,
    store_key: Digest,
    snapshot: &PreludeSnapshot,
    relocation_needles: &[BString],
) {
    let Some(prepared) = prepare(runtime, store_key, snapshot, relocation_needles) else {
        return;
    };
    if let Err(prepared) = runtime.enqueue_prelude(prepared) {
        prepared.commit(
            runtime.live_host().as_ref(),
            runtime.store_config(),
            runtime.probe_cache(),
            || false,
        );
    }
}

fn prepare(
    runtime: &ProbeRuntime,
    store_key: Digest,
    snapshot: &PreludeSnapshot,
    relocation_needles: &[BString],
) -> Option<PreparedPrelude> {
    if snapshot.platform_dir_bound.is_some() {
        return None;
    }
    if runtime.store_config().mode != StoreMode::ReadWrite {
        return None;
    }
    let slice = snapshot.journal_slice.as_ref()?;
    if slice.has_path_matching(|path| {
        path_contains_any(path, relocation_needles) || path_is_sensitive(path)
    }) {
        return None;
    }
    let (stamps, checks, missing_scratch) = slice.persist_parts()?;
    let mut scratch_paths = missing_scratch
        .iter()
        .map(|(rel, _)| rel)
        .chain(snapshot.verified_scratch_missing.iter().map(|(rel, _)| rel));
    if scratch_paths.any(|rel| path_is_sensitive(rel)) {
        return None;
    }
    // Screen the environment that the commit validates, not a later live read.
    let environment = runtime.env_snapshot().raw;
    let screened = SnapshotEnvHost::new(runtime.live_host().as_ref(), &environment);
    if payload_has_sensitive_data(&screened, &stamps, snapshot) {
        return None;
    }
    let verified_scratch_missing = snapshot
        .verified_scratch_missing
        .iter()
        .map(|(rel, follow)| (rel.clone(), *follow == Follow::Yes))
        .collect();
    let retained_bytes = checks
        .encoded_size_bound()
        .saturating_add(stamps.len().saturating_mul(128))
        .saturating_add(pairs_bytes(&snapshot.normal_vars))
        .saturating_add(
            snapshot
                .cache_entries
                .iter()
                .fold(0, |total, (name, entry)| {
                    total.saturating_add(
                        name.len()
                            .saturating_add(entry.value.len())
                            .saturating_add(entry.help.len())
                            .saturating_add(64),
                    )
                }),
        )
        .saturating_add(environment_bytes(&environment))
        .saturating_add(PROPERTY_BYTES);
    let entry = Entry {
        trace: stamps,
        blobs: Vec::new(),
        payload: PersistedPrelude {
            normal_vars: snapshot.normal_vars.clone(),
            cache_entries: snapshot.cache_entries.clone(),
            global_props: snapshot.global_props.clone(),
            root_dir_props: snapshot.root_dir_props.clone(),
            verified_scratch_missing,
            missing_scratch,
            checks,
            peak_depth_delta: snapshot.peak_depth_delta,
        },
    };
    Some(PreparedPrelude {
        key: store_key,
        entry: Box::new(entry),
        environment,
        retained_bytes,
    })
}

/// Queue-size estimate for the two property maps of a prelude entry.
const PROPERTY_BYTES: usize = 4096;

fn pairs_bytes(pairs: &[(BString, BString)]) -> usize {
    pairs.iter().fold(0, |total, (name, value)| {
        total.saturating_add(name.len().saturating_add(value.len()).saturating_add(16))
    })
}

fn value_is_sensitive(bytes: &[u8]) -> bool {
    if contains_sensitive_value(bytes) {
        return true;
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        for token in text.split(|ch: char| ch.is_ascii_whitespace() || ch == ';') {
            let trimmed = token.trim_matches(|ch| matches!(ch, '"' | '\''));
            if trimmed.contains("://") && LockEntry::source_has_credentials(trimmed) {
                return true;
            }
        }
    }
    false
}

fn prop_map_is_sensitive(props: &PropertyMap) -> bool {
    props.names().iter().any(|name| {
        is_sensitive_name(name) || props.get(name).is_some_and(|val| value_is_sensitive(val))
    })
}

/// Return `true` if any observed environment read or serialized variable, cache entry,
/// or property matches the workspace secret/sensitive filter.
fn payload_has_sensitive_data(
    host: &dyn Host,
    stamps: &[InputStamp],
    snapshot: &PreludeSnapshot,
) -> bool {
    let env_sensitive = stamps.iter().any(|stamp| match stamp {
        InputStamp::EnvVar { name, digest } => {
            is_sensitive_name(name)
                || (digest.is_some()
                    && host
                        .env_get(name)
                        .is_some_and(|val| value_is_sensitive(&val)))
        }
        _ => false,
    });
    if env_sensitive {
        return true;
    }
    if snapshot
        .normal_vars
        .iter()
        .any(|(name, value)| is_sensitive_name(name) || value_is_sensitive(value))
    {
        return true;
    }
    if snapshot.cache_entries.iter().any(|(name, entry)| {
        is_sensitive_name(name)
            || value_is_sensitive(&entry.value)
            || value_is_sensitive(&entry.help)
            || prop_map_is_sensitive(&entry.props)
    }) {
        return true;
    }
    prop_map_is_sensitive(&snapshot.global_props) || prop_map_is_sensitive(&snapshot.root_dir_props)
}

/// Return `true` if `path` or one of its components holds a credential.
///
/// The secret filter checks whole tokens, so a token in a middle component, as in
/// `/src/ghp_0123456789/config.h`, needs the component check.
pub(super) fn path_is_sensitive(path: &Path) -> bool {
    let cmake = rcmake_host::path::from_native_cmake(path);
    value_is_sensitive(&cmake) || cmake.split(|&byte| byte == b'/').any(value_is_sensitive)
}

fn path_contains_any(path: &Path, needles: &[BString]) -> bool {
    let cmake = rcmake_host::path::from_native_cmake(path);
    let raw = path.as_os_str().as_encoded_bytes();
    needles.iter().any(|needle| {
        !needle.is_empty()
            && (cmake.windows(needle.len()).any(|w| w == needle.as_slice())
                || raw.windows(needle.len()).any(|w| w == needle.as_slice()))
    })
}

fn bstring_to_json(value: &BString) -> Value {
    if std::str::from_utf8(value).is_ok() {
        Value::String(value.clone())
    } else {
        Value::array_from(value.iter().map(|&byte| Value::UInt(u64::from(byte))))
    }
}

fn bstring_from_json(value: &Value) -> Result<BString, FieldError> {
    match value {
        Value::String(bytes) => {
            if bytes.len() > MAX_PERSISTED_BYTES {
                return Err(FieldError::invalid("persisted string exceeds size limit"));
            }
            Ok(bytes.clone())
        }
        Value::Array(items) => {
            if items.len() > MAX_PERSISTED_BYTES {
                return Err(FieldError::invalid(
                    "persisted byte array exceeds size limit",
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(u8::from_json(item)?);
            }
            Ok(BString::from(out))
        }
        _ => Err(FieldError::expected("string or byte array", value)),
    }
}

fn prop_map_to_json(props: &PropertyMap) -> Value {
    Value::array_from(props.names().into_iter().filter_map(|name| {
        let value = props.get(&name)?;
        Some(Value::array_from([
            bstring_to_json(&name),
            bstring_to_json(value),
        ]))
    }))
}

fn prop_map_from_json(value: &Value) -> Result<PropertyMap, FieldError> {
    let items = rcmake_json::array(value)?;
    if items.len() > MAX_PERSISTED_PROPS {
        return Err(FieldError::invalid(format!(
            "property count {} exceeds limit of {MAX_PERSISTED_PROPS}",
            items.len()
        )));
    }
    let mut props = PropertyMap::default();
    for item in items {
        let pair = rcmake_json::array(item)?;
        let [name, val]: &[Value; 2] = pair
            .try_into()
            .map_err(|_| FieldError::invalid("expected [name, value] property pair"))?;
        props.set(bstring_from_json(name)?, bstring_from_json(val)?);
    }
    Ok(props)
}

fn cache_entry_to_json(name: &BString, entry: &CacheEntry) -> Value {
    Value::object_from([
        ("name", bstring_to_json(name)),
        ("value", bstring_to_json(&entry.value)),
        ("ty", Value::string(entry.ty.as_str())),
        ("help", bstring_to_json(&entry.help)),
        ("advanced", entry.advanced.to_json()),
        ("props", prop_map_to_json(&entry.props)),
    ])
}

fn cache_entry_from_json(value: &Value) -> Result<(BString, CacheEntry), FieldError> {
    let obj = object(value)?;
    deny_unknown(obj, &["name", "value", "ty", "help", "advanced", "props"])?;
    let name = bstring_from_json(rcmake_json::req_value(obj, "name")?)
        .map_err(|err| err.in_field("name"))?;
    let val = bstring_from_json(rcmake_json::req_value(obj, "value")?)
        .map_err(|err| err.in_field("value"))?;
    let ty_str =
        rcmake_json::str(rcmake_json::req_value(obj, "ty")?).map_err(|err| err.in_field("ty"))?;
    let ty = CacheType::parse(ty_str.as_bytes()).ok_or_else(|| {
        FieldError::invalid(format!("unknown cache type '{ty_str}'")).in_field("ty")
    })?;
    let help = bstring_from_json(rcmake_json::req_value(obj, "help")?)
        .map_err(|err| err.in_field("help"))?;
    let advanced: bool = req(obj, "advanced")?;
    let props = prop_map_from_json(rcmake_json::req_value(obj, "props")?)
        .map_err(|err| err.in_field("props"))?;
    Ok((
        name,
        CacheEntry {
            value: val,
            ty,
            help,
            advanced,
            props,
        },
    ))
}

fn scratch_list_to_json(entries: &[(PathBuf, bool)]) -> Value {
    Value::array_from(
        entries
            .iter()
            .map(|(path, follow)| Value::array_from([path_to_json(path), follow.to_json()])),
    )
}

fn scratch_list_from_json(value: &Value) -> Result<Vec<(PathBuf, bool)>, FieldError> {
    let items = rcmake_json::array(value)?;
    if items.len() > MAX_PERSISTED_SCRATCH {
        return Err(FieldError::invalid(format!(
            "scratch missing count {} exceeds limit of {MAX_PERSISTED_SCRATCH}",
            items.len()
        )));
    }
    items
        .iter()
        .map(|item| {
            let pair = rcmake_json::array(item)?;
            let [path, follow]: &[Value; 2] = pair
                .try_into()
                .map_err(|_| FieldError::invalid("expected [path, follow] scratch pair"))?;
            Ok((path_from_json(path)?, rcmake_json::bool(follow)?))
        })
        .collect()
}

impl ToJson for PersistedPrelude {
    fn to_json(&self) -> Value {
        let normal_vars = Value::array_from(self.normal_vars.iter().map(|(name, value)| {
            Value::array_from([bstring_to_json(name), bstring_to_json(value)])
        }));
        let cache_entries = Value::array_from(
            self.cache_entries
                .iter()
                .map(|(name, entry)| cache_entry_to_json(name, entry)),
        );
        Value::object_from([
            ("schema", PERSISTED_SCHEMA_VERSION.to_json()),
            ("normal_vars", normal_vars),
            ("cache_entries", cache_entries),
            ("global_props", prop_map_to_json(&self.global_props)),
            ("root_dir_props", prop_map_to_json(&self.root_dir_props)),
            (
                "verified_scratch_missing",
                scratch_list_to_json(&self.verified_scratch_missing),
            ),
            (
                "missing_scratch",
                scratch_list_to_json(&self.missing_scratch),
            ),
            ("checks", self.checks.to_json()),
            ("peak_depth_delta", self.peak_depth_delta.to_json()),
        ])
    }
}

impl FromJson for PersistedPrelude {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(
            obj,
            &[
                "schema",
                "normal_vars",
                "cache_entries",
                "global_props",
                "root_dir_props",
                "verified_scratch_missing",
                "missing_scratch",
                "checks",
                "peak_depth_delta",
            ],
        )?;
        let schema: u32 = req(obj, "schema")?;
        if schema != PERSISTED_SCHEMA_VERSION {
            return Err(
                FieldError::invalid(format!("unsupported prelude schema {schema}"))
                    .in_field("schema"),
            );
        }
        let raw_vars = rcmake_json::array(rcmake_json::req_value(obj, "normal_vars")?)
            .map_err(|err| err.in_field("normal_vars"))?;
        if raw_vars.len() > MAX_PERSISTED_VARS {
            return Err(
                FieldError::invalid("normal_vars count exceeds limit").in_field("normal_vars")
            );
        }
        let mut normal_vars = Vec::with_capacity(raw_vars.len());
        for item in raw_vars {
            let pair = rcmake_json::array(item).map_err(|err| err.in_field("normal_vars"))?;
            let [name, val]: &[Value; 2] = pair.try_into().map_err(|_| {
                FieldError::invalid("expected [name, value] normal_vars pair")
                    .in_field("normal_vars")
            })?;
            normal_vars.push((
                bstring_from_json(name).map_err(|err| err.in_field("normal_vars"))?,
                bstring_from_json(val).map_err(|err| err.in_field("normal_vars"))?,
            ));
        }
        let raw_cache = rcmake_json::array(rcmake_json::req_value(obj, "cache_entries")?)
            .map_err(|err| err.in_field("cache_entries"))?;
        if raw_cache.len() > MAX_PERSISTED_VARS {
            return Err(
                FieldError::invalid("cache_entries count exceeds limit").in_field("cache_entries")
            );
        }
        let mut cache_entries = Vec::with_capacity(raw_cache.len());
        for item in raw_cache {
            cache_entries
                .push(cache_entry_from_json(item).map_err(|err| err.in_field("cache_entries"))?);
        }
        let global_props = prop_map_from_json(rcmake_json::req_value(obj, "global_props")?)
            .map_err(|err| err.in_field("global_props"))?;
        let root_dir_props = prop_map_from_json(rcmake_json::req_value(obj, "root_dir_props")?)
            .map_err(|err| err.in_field("root_dir_props"))?;
        let verified_scratch_missing =
            scratch_list_from_json(rcmake_json::req_value(obj, "verified_scratch_missing")?)
                .map_err(|err| err.in_field("verified_scratch_missing"))?;
        let missing_scratch =
            scratch_list_from_json(rcmake_json::req_value(obj, "missing_scratch")?)
                .map_err(|err| err.in_field("missing_scratch"))?;
        let checks: JournalChecks = req(obj, "checks")?;
        let peak_depth_delta: usize = req(obj, "peak_depth_delta")?;
        Ok(Self {
            normal_vars,
            cache_entries,
            global_props,
            root_dir_props,
            verified_scratch_missing,
            missing_scratch,
            checks,
            peak_depth_delta,
        })
    }
}

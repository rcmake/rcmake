mod persistent;
#[cfg(test)]
mod sdk_tests;
mod tree;

pub use tree::{sdk_tree_listing_digest, tree_listing_digest};

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use wefti_base::Limits;
use wefti_host::{FileKind, Follow, Host, HostError, HostResult, Metadata};
use wefti_json::{
    FieldError, FromJson, Object, ToJson, Value, deny_unknown, object, opt, opt_or_else, req,
    req_value,
};

use crate::{Digest, Domain, KeyHasher};

/// The metadata observed for a regular file.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FastStat {
    /// File size in bytes.
    pub len: u64,
    /// Modification time in whole seconds since the Unix epoch.
    pub mtime_secs: i64,
    /// Nanosecond part of the modification time.
    pub mtime_nanos: u32,
    /// File permission bits.
    pub mode: u32,
    /// Device identifier.
    pub dev: u64,
    /// File identifier on the device.
    pub ino: u64,
}

impl ToJson for FastStat {
    fn to_json(&self) -> Value {
        Value::object_from([
            ("len", self.len.to_json()),
            ("mtime_secs", self.mtime_secs.to_json()),
            ("mtime_nanos", self.mtime_nanos.to_json()),
            ("mode", self.mode.to_json()),
            ("dev", self.dev.to_json()),
            ("ino", self.ino.to_json()),
        ])
    }
}

impl FromJson for FastStat {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(
            obj,
            &["len", "mtime_secs", "mtime_nanos", "mode", "dev", "ino"],
        )?;
        Ok(Self {
            len: req(obj, "len")?,
            mtime_secs: req(obj, "mtime_secs")?,
            mtime_nanos: req(obj, "mtime_nanos")?,
            mode: req(obj, "mode")?,
            dev: opt_or_else(obj, "dev", u64::default)?,
            ino: opt_or_else(obj, "ino", u64::default)?,
        })
    }
}

impl FastStat {
    /// Read the metadata for a regular file. Follow symbolic links.
    pub fn read(host: &dyn Host, path: &Path) -> HostResult<Self> {
        let metadata = host.metadata(path, Follow::Yes)?;
        if metadata.kind != FileKind::File {
            return Err(HostError::unsupported("Expected a regular file."));
        }
        Ok(Self::from(&metadata))
    }
}

impl From<&Metadata> for FastStat {
    fn from(metadata: &Metadata) -> Self {
        Self {
            len: metadata.len,
            mtime_secs: metadata.mtime.secs,
            mtime_nanos: metadata.mtime.nanos,
            mode: metadata.mode,
            dev: metadata.dev,
            ino: metadata.ino,
        }
    }
}

/// Select how a search listing handles directory links.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum TreePolicy {
    /// Reject directory links.
    #[default]
    Ordinary,
    /// Traverse SDK directory links in a bounded graph.
    Sdk,
    /// Hash only the target of the directory link at the path. List no entries.
    ///
    /// This stamp verifies a link spelling of a directory. It does not cover
    /// the files below the link.
    RootLink,
    /// Like [`Self::Ordinary`], but leave out the subtrees at these absolute
    /// paths below the root.
    ///
    /// Use it only for private subtrees that the computation key already binds,
    /// such as the scratch directory of a probe.
    Excluding(Vec<PathBuf>),
}

impl TreePolicy {
    fn is_ordinary(&self) -> bool {
        *self == Self::Ordinary
    }

    /// Return whether a listing with this policy covers `file` below `root`.
    ///
    /// A [`Self::RootLink`] stamp covers no file. An [`Self::Excluding`] stamp
    /// does not cover files in its excluded subtrees.
    ///
    /// The test compares path components and does not touch the file system.
    /// Thus callers must pass canonical paths. A `..` component in `root`, in
    /// `file`, or in an excluded path gives `false`, because `..` can lead
    /// out of the listed tree.
    #[must_use]
    pub fn covers(&self, root: &Path, file: &Path) -> bool {
        let below_root = !has_parent_dir(root)
            && file.strip_prefix(root).is_ok_and(|rest| {
                rest.components()
                    .all(|part| matches!(part, Component::Normal(_)))
            });
        match self {
            Self::Ordinary | Self::Sdk => below_root,
            Self::RootLink => false,
            Self::Excluding(excluded) => {
                below_root
                    && !excluded.iter().any(|path| has_parent_dir(path))
                    && !excluded.iter().any(|path| file.starts_with(path))
            }
        }
    }

    /// Hash a link target like the digest of a [`Self::RootLink`] stamp.
    ///
    /// A caller that already read and checked the target of a link can stamp
    /// that same target. A second read of the link could see another target.
    #[must_use]
    pub fn root_link_target_digest(target: &Path) -> Digest {
        tree::root_link_target_digest(target)
    }
}

/// Return whether `path` has a `..` component.
fn has_parent_dir(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::ParentDir))
}

impl ToJson for TreePolicy {
    fn to_json(&self) -> Value {
        match self {
            Self::Ordinary => Value::string("Ordinary"),
            Self::Sdk => Value::string("Sdk"),
            Self::RootLink => Value::string("RootLink"),
            Self::Excluding(paths) => Value::object_from([(
                "Excluding",
                Value::Array(paths.iter().map(|path| path_to_json(path)).collect()),
            )]),
        }
    }
}

impl FromJson for TreePolicy {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        if let Value::Object(fields) = value {
            deny_unknown(fields, &["Excluding"])?;
            let Value::Array(paths) = req_value(fields, "Excluding")? else {
                return Err(FieldError::invalid("expected excluded path array"));
            };
            return paths
                .iter()
                .map(path_from_json)
                .collect::<Result<Vec<_>, _>>()
                .map(Self::Excluding)
                .map_err(|error| error.in_field("Excluding"));
        }
        match wefti_json::str(value)? {
            "Ordinary" => Ok(Self::Ordinary),
            "Sdk" => Ok(Self::Sdk),
            "RootLink" => Ok(Self::RootLink),
            other => Err(FieldError::invalid(format!(
                "unknown tree policy '{other}'"
            ))),
        }
    }
}

/// One input observed during a computation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InputStamp {
    /// A file identified by its permission bits and content digest.
    FileStat {
        /// Absolute file path.
        path: PathBuf,
        /// Observed metadata.
        stat: FastStat,
        /// Observed content digest. Old records without a digest cannot be reused.
        digest: Option<Digest>,
    },
    /// A file identified by SHA-256 of its contents.
    FileHash {
        /// Absolute file path.
        path: PathBuf,
        /// Observed content digest.
        digest: Digest,
    },
    /// A directory identified by its immediate entries.
    DirEntries {
        /// Absolute directory path.
        path: PathBuf,
        /// Observed digest from [directory_digest].
        digest: Digest,
    },
    /// A directory identified by a bounded search listing.
    TreeListing {
        /// Absolute search directory.
        path: PathBuf,
        /// Observed digest from the selected listing policy.
        digest: Digest,
        /// Select whether the listing follows SDK directory links.
        policy: TreePolicy,
    },
    /// A path that did not exist.
    Missing {
        /// Absolute path.
        path: PathBuf,
    },
    /// An environment variable identified by a digest of its raw value.
    EnvVar {
        /// Variable name as bytes.
        name: Vec<u8>,
        /// Observed value digest, or absence.
        digest: Option<Digest>,
    },
    /// A failed search for one candidate under a search root.
    NegativeLookup {
        /// Absolute search root.
        root: PathBuf,
        /// Candidate relative to the search root.
        relative: PathBuf,
        /// Absolute path of the last directory that existed.
        deepest: PathBuf,
        /// Observed digest of that directory's immediate entries.
        listing: Digest,
    },
}

impl ToJson for InputStamp {
    fn to_json(&self) -> Value {
        match self {
            Self::FileStat { path, stat, digest } => Value::object_from([(
                "FileStat",
                Value::object_from([
                    ("path", path_to_json(path)),
                    ("stat", stat.to_json()),
                    ("digest", digest.to_json()),
                ]),
            )]),
            Self::FileHash { path, digest } => Value::object_from([(
                "FileHash",
                Value::object_from([("path", path_to_json(path)), ("digest", digest.to_json())]),
            )]),
            Self::DirEntries { path, digest } => Value::object_from([(
                "DirEntries",
                Value::object_from([("path", path_to_json(path)), ("digest", digest.to_json())]),
            )]),
            Self::TreeListing {
                path,
                digest,
                policy,
            } => {
                let mut fields = vec![("path", path_to_json(path)), ("digest", digest.to_json())];
                if !policy.is_ordinary() {
                    fields.push(("policy", policy.to_json()));
                }
                Value::object_from([("TreeListing", Value::object_from(fields))])
            }
            Self::Missing { path } => Value::object_from([(
                "Missing",
                Value::object_from([("path", path_to_json(path))]),
            )]),
            Self::EnvVar { name, digest } => Value::object_from([(
                "EnvVar",
                Value::object_from([("name", name.to_json()), ("digest", digest.to_json())]),
            )]),
            Self::NegativeLookup {
                root,
                relative,
                deepest,
                listing,
            } => Value::object_from([(
                "NegativeLookup",
                Value::object_from([
                    ("root", path_to_json(root)),
                    ("relative", path_to_json(relative)),
                    ("deepest", path_to_json(deepest)),
                    ("listing", listing.to_json()),
                ]),
            )]),
        }
    }
}

impl FromJson for InputStamp {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        let mut iter = obj.iter();
        let Some((tag, payload)) = iter.next() else {
            return Err(FieldError::invalid("expected input stamp variant"));
        };
        if iter.next().is_some() {
            return Err(FieldError::invalid(
                "expected single-key input stamp object",
            ));
        }
        let tag = core::str::from_utf8(tag.as_slice())
            .map_err(|_| FieldError::invalid("input stamp variant is not valid UTF-8"))?;
        let fields = object(payload).map_err(|err| err.in_field(tag))?;
        let decode = || -> Result<Self, FieldError> {
            match tag {
                "FileStat" => {
                    deny_unknown(fields, &["path", "stat", "digest"])?;
                    Ok(Self::FileStat {
                        path: req_path(fields, "path")?,
                        stat: req(fields, "stat")?,
                        digest: opt(fields, "digest")?,
                    })
                }
                "FileHash" => {
                    deny_unknown(fields, &["path", "digest"])?;
                    Ok(Self::FileHash {
                        path: req_path(fields, "path")?,
                        digest: req(fields, "digest")?,
                    })
                }
                "DirEntries" => {
                    deny_unknown(fields, &["path", "digest"])?;
                    Ok(Self::DirEntries {
                        path: req_path(fields, "path")?,
                        digest: req(fields, "digest")?,
                    })
                }
                "TreeListing" => {
                    deny_unknown(fields, &["path", "digest", "policy"])?;
                    Ok(Self::TreeListing {
                        path: req_path(fields, "path")?,
                        digest: req(fields, "digest")?,
                        policy: opt_or_else(fields, "policy", TreePolicy::default)?,
                    })
                }
                "Missing" => {
                    deny_unknown(fields, &["path"])?;
                    Ok(Self::Missing {
                        path: req_path(fields, "path")?,
                    })
                }
                "EnvVar" => {
                    deny_unknown(fields, &["name", "digest"])?;
                    Ok(Self::EnvVar {
                        name: req(fields, "name")?,
                        digest: req(fields, "digest")?,
                    })
                }
                "NegativeLookup" => {
                    deny_unknown(fields, &["root", "relative", "deepest", "listing"])?;
                    Ok(Self::NegativeLookup {
                        root: req_path(fields, "root")?,
                        relative: req_path(fields, "relative")?,
                        deepest: req_path(fields, "deepest")?,
                        listing: req(fields, "listing")?,
                    })
                }
                other => Err(FieldError::invalid(format!(
                    "unknown input stamp '{other}'"
                ))),
            }
        };
        decode().map_err(|err| err.in_field(tag))
    }
}

/// Encode a native filesystem path as a JSON [`Value`], preserving non-UTF-8
/// Unix byte sequences and unpaired Windows UTF-16 surrogates without loss.
#[must_use]
pub fn path_to_json(path: &Path) -> Value {
    if let Some(text) = path.to_str() {
        return Value::string(text);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Value::object_from([("unix_bytes", path.as_os_str().as_bytes().to_json())])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        Value::object_from([("windows_wide", wide.to_json())])
    }
    #[cfg(not(any(unix, windows)))]
    {
        Value::string(path.to_string_lossy().as_ref())
    }
}

/// Decode a native filesystem path previously encoded by [`path_to_json`].
///
/// # Errors
///
/// Returns a [`FieldError`] if `value` is neither a valid UTF-8 JSON string nor
/// a platform-native non-UTF-8 path object for the current target.
pub fn path_from_json(value: &Value) -> Result<PathBuf, FieldError> {
    match value {
        Value::String(_) => wefti_json::str(value).map(PathBuf::from),
        #[cfg(unix)]
        Value::Object(obj) => {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            deny_unknown(obj, &["unix_bytes"])?;
            let bytes: Vec<u8> = req(obj, "unix_bytes")?;
            Ok(PathBuf::from(OsString::from_vec(bytes)))
        }
        #[cfg(windows)]
        Value::Object(obj) => {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            deny_unknown(obj, &["windows_wide"])?;
            let wide: Vec<u16> = req(obj, "windows_wide")?;
            Ok(PathBuf::from(OsString::from_wide(&wide)))
        }
        _ => Err(FieldError::expected("string", value)),
    }
}

fn req_path(obj: &Object, key: &str) -> Result<PathBuf, FieldError> {
    let value = req_value(obj, key)?;
    path_from_json(value).map_err(|err| err.in_field(key))
}

impl InputStamp {
    /// Record a file input. Use only its digest when its timestamp is within
    /// the host filesystem's timestamp resolution of the current time.
    pub fn record_file(
        host: &dyn Host,
        path: PathBuf,
        timestamp_resolution: Duration,
    ) -> HostResult<Self> {
        let metadata = host.metadata_fresh(&path, Follow::Yes)?;
        let digest = hash_file(host, &path, &metadata)?;
        // The time chooses only the stamp kind that a later check uses.
        if crate::gc::older_than(host.now_for_cache(), metadata.mtime, timestamp_resolution) {
            Ok(Self::FileStat {
                path,
                stat: FastStat::from(&metadata),
                digest: Some(digest),
            })
        } else {
            Ok(Self::FileHash { path, digest })
        }
    }
}

/// The input stamps required to reuse an entry.
pub type Trace = Vec<InputStamp>;

/// The result of checking a trace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifyOutcome {
    /// Every stamp still matches.
    Hit,
    /// The first stamp that could not be verified.
    Miss(MissReason),
}

/// The reason a trace cannot be reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MissReason {
    /// Zero-based position of the stamp in the trace.
    pub stamp: usize,
}

/// Hash a regular file using bounded reads through the host.
///
/// Return an error if the file exceeds the read limit or its metadata changes
/// during the read.
pub fn file_digest(host: &dyn Host, path: &Path) -> HostResult<Digest> {
    let before = host.metadata_fresh(path, Follow::Yes)?;
    hash_file(host, path, &before)
}

/// Hash a regular file using bounded reads, stopping early when `should_cancel` returns `true`.
///
/// Also return the metadata of the hashed object when the host binds metadata to the
/// open file. That metadata then identifies the exact object that the digest covers, so
/// a caller does not need a second metadata read. A host that cannot bind metadata to a
/// handle gives `None`.
///
/// Checks `should_cancel` before opening and between read chunks. Return an error if
/// cancelled, if the file exceeds the read limit, or if its metadata changes during the read.
pub fn bound_file_digest_cancellable(
    host: &dyn Host,
    path: &Path,
    should_cancel: &dyn Fn() -> bool,
) -> HostResult<(Digest, Option<Metadata>)> {
    if should_cancel() {
        return Err(HostError::unsupported("File digest was cancelled."));
    }
    let before = host.metadata_fresh(path, Follow::Yes)?;
    let (digest, bound) = hash_bound_file_cancellable(host, path, &before, Some(should_cancel))?;
    Ok((digest, bound.then_some(before)))
}

type FileKey = (FastStat, wefti_host::FileTime);

#[derive(Default)]
struct FileMemoState {
    done: BTreeMap<FileKey, Digest>,
    inflight: BTreeMap<FileKey, Arc<InflightFile>>,
}

struct InflightFile {
    done: Mutex<Option<Option<Digest>>>,
    ready: Condvar,
    foreground_waiters: AtomicUsize,
}

impl InflightFile {
    fn new(foreground_waiters: usize) -> Self {
        Self {
            done: Mutex::new(None),
            ready: Condvar::new(),
            foreground_waiters: AtomicUsize::new(foreground_waiters),
        }
    }

    fn finish(&self, digest: Option<Digest>) {
        let mut guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(digest);
        self.ready.notify_all();
    }

    fn wait(&self) -> Option<Digest> {
        let mut guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.is_none() {
            guard = self
                .ready
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        (*guard).flatten()
    }
}

struct FileWaiterGuard<'a>(&'a InflightFile);

impl Drop for FileWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.foreground_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FileLeaderGuard<'a> {
    state: &'a Mutex<FileMemoState>,
    key: FileKey,
    inflight: Arc<InflightFile>,
    finished: bool,
}

impl FileLeaderGuard<'_> {
    fn complete(mut self, digest: Digest, bound: bool) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state
                .inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.inflight))
            {
                state.inflight.remove(&self.key);
            }
            if bound && state.done.len() < 32_768 {
                state.done.insert(self.key, digest);
            }
        }
        self.inflight.finish(bound.then_some(digest));
        self.finished = true;
    }
}

impl Drop for FileLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state
                    .inflight
                    .get(&self.key)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.inflight))
                {
                    state.inflight.remove(&self.key);
                }
            }
            self.inflight.finish(None);
        }
    }
}

#[derive(Default)]
struct SdkMemoState {
    done: BTreeMap<PathBuf, Arc<SdkListing>>,
    inflight: BTreeMap<PathBuf, Arc<InflightSdk>>,
}

struct InflightSdk {
    done: Mutex<Option<Option<Arc<SdkListing>>>>,
    ready: Condvar,
    foreground_waiters: AtomicUsize,
}

impl InflightSdk {
    fn new(foreground_waiters: usize) -> Self {
        Self {
            done: Mutex::new(None),
            ready: Condvar::new(),
            foreground_waiters: AtomicUsize::new(foreground_waiters),
        }
    }

    fn finish(&self, listing: Option<Arc<SdkListing>>) {
        let mut guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some(listing);
        self.ready.notify_all();
    }

    fn wait(&self) -> Option<Arc<SdkListing>> {
        let mut guard = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while guard.is_none() {
            guard = self
                .ready
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        guard.clone().flatten()
    }
}

struct SdkWaiterGuard<'a>(&'a InflightSdk);

impl Drop for SdkWaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.foreground_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SdkLeaderGuard<'a> {
    state: &'a Mutex<SdkMemoState>,
    key: PathBuf,
    inflight: Arc<InflightSdk>,
    finished: bool,
}

impl SdkLeaderGuard<'_> {
    fn complete(mut self, listing: Option<Arc<SdkListing>>, insert_if_absent: bool) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state
                .inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.inflight))
            {
                state.inflight.remove(&self.key);
            }
            if let Some(ref entry) = listing {
                if insert_if_absent {
                    if state.done.len() < 128 {
                        state
                            .done
                            .entry(self.key.clone())
                            .or_insert_with(|| Arc::clone(entry));
                    }
                } else if state.done.len() < 128 || state.done.contains_key(&self.key) {
                    state.done.insert(self.key.clone(), Arc::clone(entry));
                }
            }
        }
        self.inflight.finish(listing);
        self.finished = true;
    }
}

impl Drop for SdkLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state
                    .inflight
                    .get(&self.key)
                    .is_some_and(|current| Arc::ptr_eq(current, &self.inflight))
                {
                    state.inflight.remove(&self.key);
                }
            }
            self.inflight.finish(None);
        }
    }
}

/// Reuse file digests within one session while file identity and metadata match.
///
/// Nothing in this memo persists after the session.
#[derive(Default)]
pub struct TraceMemo {
    files: Mutex<FileMemoState>,
    generation_host: Option<Arc<wefti_host::MemoHost<dyn Host>>>,
    /// An uncached host for directory walks that collect stamps.
    live: Option<Arc<dyn Host>>,
    /// Calculate every answer again, for independent verification.
    verify: bool,
    tools: Mutex<BTreeMap<PathBuf, (u64, FastStat, Digest)>>,
    sdk: Mutex<SdkMemoState>,
    ordinary: Mutex<BTreeMap<PathBuf, OrdinaryListing>>,
    sdk_coverage_failures: AtomicU64,
    sdk_graph_hits: AtomicU64,
    /// Digests of immutable files from earlier processes, if attached.
    persistent: std::sync::OnceLock<persistent::PersistentDigests>,
}

struct SdkListing {
    digest: Digest,
    /// The configure generation of the listing, or `None` for a listing that
    /// only fresh stamps can validate.
    generation: Option<u64>,
    protected_generation: Option<u64>,
    links: Vec<tree::SdkLink>,
    target_generations: BTreeMap<PathBuf, u64>,
    /// Fresh stamps of every visited directory, if all of them are usable.
    dirs: Vec<tree::DirStamp>,
}

impl SdkListing {
    fn stat_revalidatable(&self) -> bool {
        !self.dirs.is_empty()
    }
}

struct OrdinaryListing {
    canonical: PathBuf,
    generation: u64,
    root_link: Option<PathBuf>,
    excluded: Vec<PathBuf>,
    digest: Digest,
}

impl TraceMemo {
    /// Use a configure host to invalidate SDK and tool digests after mutations.
    #[must_use]
    pub fn with_generation(host: Arc<wefti_host::MemoHost<dyn Host>>) -> Self {
        Self {
            live: Some(Arc::clone(host.base())),
            generation_host: Some(host),
            ..Self::default()
        }
    }

    /// Calculate every digest and listing again with fresh reads through `live`.
    ///
    /// Use this memo for independent verification. It keeps no answer.
    #[must_use]
    pub fn verifying(live: Arc<dyn Host>) -> Self {
        Self {
            live: Some(live),
            verify: true,
            ..Self::default()
        }
    }

    fn generation(&self, path: &Path) -> Option<u64> {
        self.generation_host.as_ref()?.stable_generation_for(path)
    }

    /// Attach the persistent digests in `file`, so that this memo reuses the
    /// digests of immutable files that earlier processes computed.
    ///
    /// An entry applies only with the same rules as an in-memory entry: the
    /// file is immutable for the user, its change time has nanoseconds and is
    /// older than one second, and its path, identity, and metadata are equal.
    /// A verifying memo attaches nothing.
    pub fn attach_persistent_digests(&self, host: &dyn Host, file: PathBuf) {
        if !self.verify {
            let _ = self
                .persistent
                .set(persistent::PersistentDigests::load(host, file));
        }
    }

    /// Save the digests that this process added to the attached file.
    pub fn save_persistent_digests(&self, host: &dyn Host) {
        if let Some(persistent) = self.persistent.get() {
            persistent.save(host);
        }
    }

    fn protected_generation(&self, path: &Path) -> Option<u64> {
        self.generation_host
            .as_ref()?
            .stable_sdk_generation_for(path)
    }

    /// Return the number of SDK graphs that could not supply input coverage.
    #[must_use]
    pub fn sdk_coverage_failures(&self) -> u64 {
        self.sdk_coverage_failures.load(Ordering::Relaxed)
    }

    /// Return the number of SDK searches that reused a graph.
    #[must_use]
    pub fn sdk_graph_hits(&self) -> u64 {
        self.sdk_graph_hits.load(Ordering::Relaxed)
    }

    /// Hash a compiler executable or compiler library.
    ///
    /// Hosts without change times reuse a digest only while the file identity
    /// and configure generation agree. A rewrite outside the configure host
    /// that preserves both identity and timestamps can require a new session.
    pub fn tool_digest(&self, host: &dyn Host, path: &Path) -> HostResult<Digest> {
        if self.verify {
            return file_digest(host, path);
        }
        let metadata = host.metadata(path, Follow::Yes)?;
        if metadata.ctime.is_some() {
            return self.file_digest(host, path);
        }
        self.tool_digest_with_metadata(host, path, &metadata)
    }

    fn tool_digest_with_metadata(
        &self,
        host: &dyn Host,
        path: &Path,
        metadata: &Metadata,
    ) -> HostResult<Digest> {
        let Some(canonical) = host
            .canonicalize(path)
            .ok()
            .filter(|_| metadata.ino != 0 && metadata.kind == FileKind::File)
        else {
            return hash_file(host, path, metadata);
        };
        let Some(generation) = self.generation(&canonical) else {
            return hash_file(host, path, metadata);
        };
        let stat = FastStat::from(metadata);
        if let Ok(tools) = self.tools.lock()
            && let Some(&(cached_generation, cached_stat, digest)) = tools.get(path)
            && cached_generation == generation
            && cached_stat == stat
        {
            return Ok(digest);
        }
        let digest = hash_file(host, path, metadata)?;
        if self.generation(&canonical) == Some(generation)
            && let Ok(mut tools) = self.tools.lock()
            && (tools.len() < 1024 || tools.contains_key(path))
        {
            tools.insert(path.to_owned(), (generation, stat, digest));
        }
        Ok(digest)
    }

    /// Hash a bounded SDK search graph and retain it for the current host generation.
    pub fn sdk_digest(&self, host: &dyn Host, root: &Path) -> HostResult<Digest> {
        self.sdk_digest_inner(host, root).inspect_err(|_| {
            self.sdk_coverage_failures.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn try_cached_sdk(
        &self,
        host: &dyn Host,
        root: &Path,
        canonical: &Path,
        listing: &SdkListing,
        generation: Option<u64>,
    ) -> HostResult<Option<Digest>> {
        // A child of this user cannot change a protected SDK directory.
        if let Some(protected) = listing.protected_generation
            && let Some(root_stamp) = listing.dirs.first()
            && root_stamp.path() == canonical
            && self.protected_generation(canonical) == Some(protected)
            && root_stamp.matches(host)
            && tree::stamps_match(host, &[], &listing.links)
        {
            let digest = tree::sdk_root_digest_fresh(host, root, listing.digest)?;
            if host.canonicalize_fresh(root)? != canonical {
                return Ok(None);
            }
            if root_stamp.matches(host) && self.protected_generation(canonical) == Some(protected) {
                self.sdk_graph_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(digest));
            }
        }
        // Fast path 1: no change since the listing.
        if let Some(generation) = generation
            && listing.generation == Some(generation)
            && self.sdk_links_match(host, listing)
        {
            let digest = tree::sdk_root_digest(host, root, listing.digest)?;
            if self.generation(canonical) == Some(generation) && self.sdk_targets_unchanged(listing)
            {
                self.sdk_graph_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(digest));
            }
            // An unrelated write can change the generation during validation.
            // Check the directory stamps before reporting a miss.
        }
        // Fast path 2: fresh stamps of every directory and link still match.
        if listing.stat_revalidatable()
            && let Some(digest) = self.revalidate(host, root, canonical, listing, generation)
        {
            self.sdk_graph_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(digest));
        }
        Ok(None)
    }

    fn sdk_digest_inner(&self, host: &dyn Host, root: &Path) -> HostResult<Digest> {
        if self.verify {
            let host = self.live.as_deref().unwrap_or(host);
            let canonical = host.canonicalize_fresh(root)?;
            let graph = tree::sdk_graph_digest(host, &canonical)?;
            return tree::sdk_root_digest_fresh(host, root, graph);
        }
        // Atomically resolve `root`, check cached listing, and join any in-flight walk.
        // Re-resolve `root` on every retry and verify the resolved target after every wait
        // so a retargeted symlink can never pair an outdated graph `A` with symlink target `B`.
        let mut waits = 0u8;
        let (canonical, leader_guard) = loop {
            let canonical = host.canonicalize_fresh(root)?;
            let generation = self.generation(&canonical);
            let (cached, inflight) = {
                let mut state = self.sdk.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(listing) = state.done.get(&canonical).cloned() {
                    (Some(listing), None)
                } else if let Some(entry) = state.inflight.get(&canonical).cloned() {
                    if waits < 2 {
                        entry.foreground_waiters.fetch_add(1, Ordering::AcqRel);
                        (None, Some(entry))
                    } else {
                        // Never overwrite a live in-flight walk; run a standalone walk instead.
                        break (canonical, None);
                    }
                } else {
                    let entry = Arc::new(InflightSdk::new(1));
                    state.inflight.insert(canonical.clone(), Arc::clone(&entry));
                    break (
                        canonical.clone(),
                        Some(SdkLeaderGuard {
                            state: &self.sdk,
                            key: canonical,
                            inflight: entry,
                            finished: false,
                        }),
                    );
                }
            };

            if let Some(listing) = cached {
                if let Some(digest) =
                    self.try_cached_sdk(host, root, &canonical, &listing, generation)?
                    && host.canonicalize_fresh(root)? == canonical
                {
                    return Ok(digest);
                }
                // Cached listing is stale or root retargeted: remove stale entry only if still
                // identical, then re-verify root target before joining/leading a refresh walk.
                if host.canonicalize_fresh(root)? != canonical {
                    continue;
                }
                let refresh_inflight = {
                    let mut state = self.sdk.lock().unwrap_or_else(PoisonError::into_inner);
                    if state
                        .done
                        .get(&canonical)
                        .is_some_and(|current| Arc::ptr_eq(current, &listing))
                    {
                        state.done.remove(&canonical);
                    }
                    if let Some(entry) = state.inflight.get(&canonical).cloned() {
                        if waits < 2 {
                            entry.foreground_waiters.fetch_add(1, Ordering::AcqRel);
                            Some(entry)
                        } else {
                            break (canonical, None);
                        }
                    } else {
                        let entry = Arc::new(InflightSdk::new(1));
                        state.inflight.insert(canonical.clone(), Arc::clone(&entry));
                        break (
                            canonical.clone(),
                            Some(SdkLeaderGuard {
                                state: &self.sdk,
                                key: canonical,
                                inflight: entry,
                                finished: false,
                            }),
                        );
                    }
                };
                if let Some(entry) = refresh_inflight {
                    let _waiter = SdkWaiterGuard(&entry);
                    let waited = entry.wait();
                    drop(_waiter);
                    waits += 1;
                    if let Some(listing) = waited
                        && host.canonicalize_fresh(root)? == canonical
                    {
                        let generation = self.generation(&canonical);
                        if let Some(digest) =
                            self.try_cached_sdk(host, root, &canonical, &listing, generation)?
                            && host.canonicalize_fresh(root)? == canonical
                        {
                            return Ok(digest);
                        }
                    }
                    continue;
                }
            }

            if let Some(entry) = inflight {
                let _waiter = SdkWaiterGuard(&entry);
                let waited = entry.wait();
                drop(_waiter);
                waits += 1;
                if let Some(listing) = waited
                    && host.canonicalize_fresh(root)? == canonical
                {
                    let generation = self.generation(&canonical);
                    if let Some(digest) =
                        self.try_cached_sdk(host, root, &canonical, &listing, generation)?
                        && host.canonicalize_fresh(root)? == canonical
                    {
                        return Ok(digest);
                    }
                }
            }
        };

        let generation = self.generation(&canonical);
        let protected_generation = self.protected_generation(&canonical);
        let stamped = stamps_reliable(host);
        let mut stamps = tree::DirStamps::default();
        let mut links = Vec::new();
        let mut target_generations = BTreeMap::new();
        let mut links_complete = true;
        let mut targets_complete = generation.is_some();
        let graph = tree::sdk_graph(
            host,
            &canonical,
            stamped.then_some(&mut stamps),
            tree::FOREGROUND_WORKERS,
            None,
            |path, resolved| {
                if links.len() >= 512 {
                    links_complete = false;
                    return;
                }
                if let Some((target, _)) = &resolved {
                    if let Some(generation) = generation.and_then(|_| self.generation(target)) {
                        target_generations
                            .entry(target.clone())
                            .or_insert(generation);
                    } else {
                        targets_complete = false;
                    }
                }
                links.push(tree::SdkLink { path, resolved });
            },
        )?;
        let dirs = usable_stamps(host, stamps, links_complete);
        let protected_generation = protected_generation.filter(|&epoch| {
            !dirs.is_empty()
                && tree::protected_stamps_match(host, &canonical, &dirs, &links)
                && self.protected_generation(&canonical) == Some(epoch)
        });
        let digest = tree::sdk_root_digest_fresh(host, root, graph)?;
        if host.canonicalize_fresh(root)? != canonical {
            return Err(HostError::unsupported(
                "The host changed during the SDK listing.",
            ));
        }
        let mut listing = SdkListing {
            digest: graph,
            generation,
            protected_generation,
            links,
            target_generations,
            dirs,
        };
        if let Some(generation) = generation {
            let stable = self.generation(&canonical) == Some(generation)
                && (!links_complete || self.sdk_links_match(host, &listing));
            if !stable
                && (listing.dirs.is_empty()
                    || !tree::stamps_match(host, &listing.dirs, &listing.links)
                    || host.canonicalize_fresh(root)? != canonical)
            {
                return Err(HostError::unsupported(
                    "The host changed during the SDK listing.",
                ));
            }
            if !stable || !links_complete || !targets_complete {
                listing.generation = None;
            }
        }
        let keep = (listing.generation.is_some() || listing.stat_revalidatable())
            .then(|| Arc::new(listing));
        if let Some(guard) = leader_guard {
            guard.complete(keep, false);
        } else if let Some(entry) = keep
            && let Ok(mut sdk) = self.sdk.lock()
            && (sdk.done.len() < 128 || sdk.done.contains_key(&canonical))
        {
            sdk.done.insert(canonical, entry);
        }
        Ok(digest)
    }

    /// Keep a listing that a generation or fresh stamps can validate.
    fn store_sdk(&self, canonical: PathBuf, mut listing: SdkListing, generation_valid: bool) {
        if !generation_valid {
            listing.generation = None;
        }
        if (listing.generation.is_some() || listing.stat_revalidatable())
            && let Ok(mut sdk) = self.sdk.lock()
            && (sdk.done.len() < 128 || sdk.done.contains_key(&canonical))
        {
            sdk.done.insert(canonical, Arc::new(listing));
        }
    }

    /// Check a stamped listing with fresh queries. Return the root digest on a match.
    ///
    /// Fresh stamps detect changes to the names in each directory. Check write
    /// access before retaining the listing for reuse without all these stamps.
    fn revalidate(
        &self,
        host: &dyn Host,
        root: &Path,
        canonical: &Path,
        listing: &SdkListing,
        generation: Option<u64>,
    ) -> Option<Digest> {
        if !stamps_reliable(host) {
            return None;
        }
        // Sample every generation before the checks, so that a change during
        // the checks prevents a refresh.
        let targets = || {
            listing
                .links
                .iter()
                .filter_map(|link| link.resolved.as_ref())
                .map(|(target, _)| Some((target.clone(), self.generation(target)?)))
                .collect::<Option<BTreeMap<_, _>>>()
        };
        let before = generation.and_then(|generation| Some((generation, targets()?)));
        // Bind the requested spelling to the same canonical root again.
        if host.canonicalize_fresh(root).ok()? != canonical {
            return None;
        }
        let protected = self.protected_generation(canonical).filter(|_| {
            tree::protected_stamps_match(host, canonical, &listing.dirs, &listing.links)
        });
        if protected.is_none() && !tree::stamps_match(host, &listing.dirs, &listing.links) {
            return None;
        }
        let digest = tree::sdk_root_digest_fresh(host, root, listing.digest).ok()?;
        if host.canonicalize_fresh(root).ok()? != canonical {
            return None;
        }
        let stable = before.filter(|(generation, target_generations)| {
            self.generation(canonical) == Some(*generation)
                && targets().as_ref() == Some(target_generations)
        });
        let protected_generation =
            protected.filter(|&epoch| self.protected_generation(canonical) == Some(epoch));
        if stable.is_some() || protected_generation.is_some() {
            let generation = stable.as_ref().map(|(generation, _)| *generation);
            self.store_sdk(
                canonical.to_owned(),
                SdkListing {
                    digest: listing.digest,
                    generation,
                    protected_generation,
                    links: listing.links.clone(),
                    target_generations: stable.map(|(_, targets)| targets).unwrap_or_default(),
                    dirs: listing.dirs.clone(),
                },
                generation.is_some(),
            );
        }
        Some(digest)
    }

    /// Walk an SDK search directory before a probe needs it.
    ///
    /// Keep the listing only if fresh stamps can validate it later. Verification
    /// mode and hosts without reliable directory stamps do nothing. When
    /// `cancel` becomes `true` and no foreground caller is waiting on this walk,
    /// stop the walk soon and keep nothing.
    pub fn prefetch_sdk_digest(&self, host: &dyn Host, root: &Path, cancel: &AtomicBool) {
        if self.verify || !stamps_reliable(host) || cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(canonical) = host.canonicalize_fresh(root) else {
            return;
        };
        let inflight = {
            let mut sdk = self.sdk.lock().unwrap_or_else(PoisonError::into_inner);
            if sdk.done.contains_key(&canonical) || sdk.inflight.contains_key(&canonical) {
                return;
            }
            let entry = Arc::new(InflightSdk::new(0));
            sdk.inflight.insert(canonical.clone(), Arc::clone(&entry));
            entry
        };
        let guard = SdkLeaderGuard {
            state: &self.sdk,
            key: canonical.clone(),
            inflight: Arc::clone(&inflight),
            finished: false,
        };
        let check = tree::CancelCheck {
            flag: cancel,
            waiters: &inflight.foreground_waiters,
        };
        let mut stamps = tree::DirStamps::default();
        let mut links = Vec::new();
        let mut links_complete = true;
        let walk = tree::sdk_graph(
            host,
            &canonical,
            Some(&mut stamps),
            tree::BACKGROUND_WORKERS,
            Some(&check),
            |path, resolved| {
                if links.len() >= 512 {
                    links_complete = false;
                } else {
                    links.push(tree::SdkLink { path, resolved });
                }
            },
        );
        let Ok(graph) = walk else {
            return;
        };
        if check.is_cancelled() {
            return;
        }
        let dirs = usable_stamps(host, stamps, links_complete);
        if dirs.is_empty() {
            return;
        }
        let listing = Arc::new(SdkListing {
            digest: graph,
            generation: None,
            protected_generation: None,
            links,
            target_generations: BTreeMap::new(),
            dirs,
        });
        guard.complete(Some(listing), true);
    }

    fn sdk_links_match(&self, host: &dyn Host, listing: &SdkListing) -> bool {
        listing.links.iter().all(|link| link.matches(host)) && self.sdk_targets_unchanged(listing)
    }

    fn sdk_targets_unchanged(&self, listing: &SdkListing) -> bool {
        listing
            .target_generations
            .iter()
            .all(|(path, generation)| self.generation(path) == Some(*generation))
    }

    /// Hash a search tree. Reuse the listing while its generation stays stable.
    pub fn tree_digest(&self, host: &dyn Host, root: &Path) -> HostResult<Digest> {
        self.tree_digest_excluding(host, root, &[])
    }

    /// Hash a search tree without the subtrees at the absolute paths in `exclude`.
    ///
    /// Each excluded path must be strictly below `root`. The digest records the
    /// exclusions. Reuse the listing while its generation stays stable. This is the
    /// digest of a [`TreePolicy::Excluding`] stamp.
    ///
    /// # Errors
    ///
    /// Return an error if an excluded path is not below `root`, or if the listing
    /// fails for the same reasons as [`Self::tree_digest`].
    pub fn tree_digest_excluding(
        &self,
        host: &dyn Host,
        root: &Path,
        exclude: &[PathBuf],
    ) -> HostResult<Digest> {
        if self.verify {
            return tree::ordinary_tree(self.live.as_deref().unwrap_or(host), root, exclude)
                .map(|(digest, _)| digest);
        }
        let canonical = host.canonicalize_fresh(root)?;
        for _ in 0..2 {
            let Some(generation) = self.generation(&canonical) else {
                let (digest, _) = tree::ordinary_tree(host, root, exclude)?;
                if host.canonicalize_fresh(root)? == canonical {
                    return Ok(digest);
                }
                break;
            };
            let root_link = if host.metadata(root, Follow::No)?.kind == FileKind::Symlink {
                Some(host.read_link(root)?)
            } else {
                None
            };
            let mut ordinary = self
                .ordinary
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cached = ordinary.get(root).filter(|listing| {
                listing.canonical == canonical
                    && listing.generation == generation
                    && listing.root_link == root_link
                    && listing.excluded == exclude
            });
            let (digest, confined) = match cached {
                Some(listing) => (listing.digest, true),
                None => tree::ordinary_tree(host, root, exclude)?,
            };
            if host.canonicalize_fresh(root)? != canonical {
                break;
            }
            // An unrelated process can change the generation during the walk.
            // Read the listing again before reporting a cache miss.
            if self.generation(&canonical) != Some(generation) {
                continue;
            }
            if confined && cached.is_none() && (ordinary.len() < 256 || ordinary.contains_key(root))
            {
                ordinary.insert(
                    root.to_owned(),
                    OrdinaryListing {
                        canonical,
                        generation,
                        root_link,
                        excluded: exclude.to_vec(),
                        digest,
                    },
                );
            }
            return Ok(digest);
        }
        Err(HostError::unsupported(
            "The host changed during the search listing.",
        ))
    }

    /// Hash the target of the directory link at `path`. This is the digest of a
    /// [`TreePolicy::RootLink`] stamp.
    ///
    /// # Errors
    ///
    /// Return an error if `path` is not a link or its target cannot be read.
    pub fn root_link_digest(&self, host: &dyn Host, path: &Path) -> HostResult<Digest> {
        tree::root_link_digest(self.live.as_deref().unwrap_or(host), path)
    }

    /// Read the current metadata, then return or calculate the file digest.
    ///
    /// Concurrent callers requesting the same immutable file share one in-flight
    /// handle-bound SHA-256 computation instead of hashing the same bytes twice.
    pub fn file_digest(&self, host: &dyn Host, path: &Path) -> HostResult<Digest> {
        self.file_digest_inner(host, path, None, true)
    }

    fn file_digest_inner(
        &self,
        host: &dyn Host,
        path: &Path,
        cancel: Option<&AtomicBool>,
        is_foreground: bool,
    ) -> HostResult<Digest> {
        for _ in 0..2 {
            let metadata = host.metadata_fresh(path, Follow::Yes)?;
            if self.verify || metadata.kind != FileKind::File || metadata.ino == 0 {
                if !is_foreground {
                    return Err(HostError::unsupported(
                        "File digest cannot be prefetched in this mode.",
                    ));
                }
                return hash_file(host, path, &metadata);
            }
            let Some(ctime) = metadata.ctime else {
                if !is_foreground {
                    return Err(HostError::unsupported(
                        "File digest cannot be prefetched without change times.",
                    ));
                }
                if self
                    .tools
                    .lock()
                    .is_ok_and(|tools| tools.contains_key(path))
                {
                    return self.tool_digest_with_metadata(host, path, &metadata);
                }
                return hash_file(host, path, &metadata);
            };
            // Keep files with recent or second-resolution change times out of the
            // memo. Also keep out files that a process of this user can change,
            // because equal metadata does not prove equal bytes.
            let now = host.now_for_cache();
            if ctime.nanos == 0
                || ctime.secs >= now.secs.saturating_sub(1)
                || !immutable(&metadata, host.effective_uid())
            {
                if !is_foreground {
                    return Err(HostError::unsupported(
                        "Mutable or recent file digest is not memoized.",
                    ));
                }
                return hash_file(host, path, &metadata);
            }
            let stat = (FastStat::from(&metadata), ctime);

            let join_inflight = {
                let mut state = self.files.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(&digest) = state.done.get(&stat) {
                    return Ok(digest);
                }
                if let Some(digest) = self
                    .persistent
                    .get()
                    .and_then(|persistent| persistent.get(path, &stat))
                {
                    if state.done.len() < 32_768 {
                        state.done.insert(stat, digest);
                    }
                    return Ok(digest);
                }
                if let Some(inflight) = state.inflight.get(&stat).cloned() {
                    if !is_foreground {
                        return Err(HostError::unsupported("File digest is already in flight."));
                    }
                    inflight.foreground_waiters.fetch_add(1, Ordering::AcqRel);
                    Some(inflight)
                } else {
                    if !is_foreground && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(HostError::unsupported("File digest prefetch cancelled."));
                    }
                    let inflight = Arc::new(InflightFile::new(usize::from(is_foreground)));
                    state.inflight.insert(stat, Arc::clone(&inflight));
                    drop(state);
                    let guard = FileLeaderGuard {
                        state: &self.files,
                        key: stat,
                        inflight: Arc::clone(&inflight),
                        finished: false,
                    };
                    let should_cancel = || {
                        !is_foreground
                            && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                            && inflight.foreground_waiters.load(Ordering::Acquire) == 0
                    };
                    let (digest, bound) = hash_bound_file_cancellable(
                        host,
                        path,
                        &metadata,
                        (!is_foreground && cancel.is_some())
                            .then_some(&should_cancel as &dyn Fn() -> bool),
                    )?;
                    if should_cancel() {
                        return Err(HostError::unsupported("File digest prefetch cancelled."));
                    }
                    if bound && let Some(persistent) = self.persistent.get() {
                        persistent.add(path, stat, digest);
                    }
                    guard.complete(digest, bound);
                    return Ok(digest);
                }
            };
            if let Some(inflight) = join_inflight {
                let _waiter = FileWaiterGuard(&inflight);
                let waited = inflight.wait();
                drop(_waiter);
                if let Some(digest) = waited {
                    // Re-check this caller's own path identity after waiting: if a symlink
                    // retargeted or the path was replaced during the wait, hash the new target.
                    let after = host.metadata_fresh(path, Follow::Yes)?;
                    if after.kind == FileKind::File
                        && after.ctime == Some(ctime)
                        && FastStat::from(&after) == stat.0
                    {
                        return Ok(digest);
                    }
                    return hash_file(host, path, &after);
                }
            }
        }
        let fresh = host.metadata_fresh(path, Follow::Yes)?;
        hash_file(host, path, &fresh)
    }

    /// Hash a file before a probe needs it, but only if the memo can keep the digest.
    ///
    /// Skip a file that a process of this user can change, because the memo
    /// never reuses its digest. The memo checks a kept digest again with fresh
    /// identity and metadata before each use.
    pub fn prefetch_file_digest(&self, host: &dyn Host, path: &Path) {
        let never = AtomicBool::new(false);
        self.prefetch_file_digest_cancellable(host, path, &never);
    }

    /// Hash an immutable file before a probe needs it, stopping early if `cancel`
    /// becomes `true` while no foreground caller is waiting on the in-flight hash.
    ///
    /// Discards any partial cancelled work. If a foreground caller joins the same
    /// in-flight file hash, the leader finishes computing it so both callers share
    /// one authoritative handle-bound SHA-256 pass.
    pub fn prefetch_file_digest_cancellable(
        &self,
        host: &dyn Host,
        path: &Path,
        cancel: &AtomicBool,
    ) {
        if self.verify || cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.file_digest_inner(host, path, Some(cancel), false);
    }

    /// Verify current inputs and share file digests across checks in this session.
    pub fn verify(&self, host: &dyn Host, trace: &[InputStamp]) -> VerifyOutcome {
        verify_with(host, trace, Some(self))
    }
}

fn hash_file(host: &dyn Host, path: &Path, before: &Metadata) -> HostResult<Digest> {
    hash_bound_file_cancellable(host, path, before, None).map(|(digest, _)| digest)
}

/// Hash a file, stopping early when `should_cancel` returns `true`.
///
/// Also returns `true` if the host bound the metadata to the open file, so that
/// the digest is known to describe the object of `before`.
fn hash_bound_file_cancellable(
    host: &dyn Host,
    path: &Path,
    before: &Metadata,
    should_cancel: Option<&dyn Fn() -> bool>,
) -> HostResult<(Digest, bool)> {
    if should_cancel.is_some_and(|cancel| cancel()) {
        return Err(HostError::unsupported("File digest was cancelled."));
    }
    if before.kind != FileKind::File {
        return Err(HostError::unsupported("Expected a regular file."));
    }
    if before.len > Limits::default().max_file_read {
        return Err(crate::io_at(
            std::io::Error::new(
                ErrorKind::FileTooLarge,
                "Trace file exceeds the read limit.",
            ),
            path,
        ));
    }
    let mut hash = Sha256::new();
    // Read through one handle. Read at most one extra byte to detect growth.
    let (reader, opened) = host.open_read_with_metadata(path)?;
    let bound = opened.is_some();
    if let Some(opened) = opened
        && (opened.kind != FileKind::File
            || opened.ctime != before.ctime
            || FastStat::from(&opened) != FastStat::from(before))
    {
        return Err(crate::io_at(
            std::io::Error::new(
                ErrorKind::InvalidData,
                "Trace file changed before the read.",
            ),
            path,
        ));
    }
    let mut reader = reader.take(before.len + 1);
    with_hash_buffer(|buffer| {
        loop {
            if should_cancel.is_some_and(|cancel| cancel()) {
                return Err(HostError::unsupported("File digest was cancelled."));
            }
            match reader.read(buffer) {
                Ok(0) => return Ok(()),
                Ok(len) => {
                    let bytes = buffer.get(..len).ok_or_else(|| {
                        crate::io_at(std::io::Error::other("Invalid trace read length."), path)
                    })?;
                    hash.update(bytes);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(crate::io_at(error, path)),
            }
        }
    })?;
    if should_cancel.is_some_and(|cancel| cancel()) {
        return Err(HostError::unsupported("File digest was cancelled."));
    }
    let offset = before.len + 1 - reader.limit();
    let after = host.metadata_fresh(path, Follow::Yes)?;
    if offset != before.len
        || after.kind != FileKind::File
        || before.ctime != after.ctime
        || FastStat::from(before) != FastStat::from(&after)
    {
        return Err(crate::io_at(
            std::io::Error::new(
                ErrorKind::InvalidData,
                "Trace file changed during the read.",
            ),
            path,
        ));
    }
    Ok((Digest::from_bytes(hash.finalize().into()), bound))
}

/// The number of bytes that one file hash reads at a time.
const HASH_CHUNK: usize = 64 * 1024;

thread_local! {
    // One buffer for each thread, so that a file hash does not allocate.
    static HASH_BUFFER: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

/// Call `read` with a buffer of [`HASH_CHUNK`] bytes that this thread reuses.
///
/// The call takes the buffer out of its slot. Thus a nested call finds an empty
/// slot and allocates its own buffer.
fn with_hash_buffer<T>(read: impl FnOnce(&mut [u8]) -> T) -> T {
    let mut buffer = HASH_BUFFER.try_with(Cell::take).unwrap_or_default();
    buffer.resize(HASH_CHUNK, 0);
    let result = read(&mut buffer);
    // A thread that is stopping has no slot. The buffer then drops here.
    let _ = HASH_BUFFER.try_with(|slot| slot.set(buffer));
    result
}

/// Hash the sorted byte names and kinds of a directory's immediate entries.
pub fn directory_digest(host: &dyn Host, path: &Path) -> HostResult<Digest> {
    let mut entries = host.read_dir(path)?;
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut hasher = KeyHasher::new(Domain::BlobV1);
    hasher.field(0, b"directory");
    for entry in entries {
        let tag = match entry.kind {
            FileKind::File => 1,
            FileKind::Dir => 2,
            FileKind::Symlink => 3,
            FileKind::Other => 4,
        };
        hasher.field(tag, &entry.name);
    }
    Ok(hasher.finish())
}

/// Smallest trace that verification splits across worker threads.
///
/// Most traces hit the session memo for their file digests, so a check costs
/// less than a thread start. A configure checks thousands of traces, and new
/// threads for each of them only wait on the memo lock.
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_VERIFY_MIN_STAMPS: usize = 512;

/// Check all inputs through the host. A changed, invalid, or unreadable input is a miss.
pub fn verify_trace(host: &dyn Host, trace: &[InputStamp]) -> VerifyOutcome {
    verify_with(host, trace, None)
}

fn verify_with(host: &dyn Host, trace: &[InputStamp], memo: Option<&TraceMemo>) -> VerifyOutcome {
    #[cfg(not(target_arch = "wasm32"))]
    if trace.len() >= PARALLEL_VERIFY_MIN_STAMPS {
        return verify_parallel(host, trace, memo);
    }
    for (stamp, input) in trace.iter().enumerate() {
        if !matches_input(host, input, memo) {
            return VerifyOutcome::Miss(MissReason { stamp });
        }
    }
    VerifyOutcome::Hit
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_parallel(
    host: &dyn Host,
    trace: &[InputStamp],
    memo: Option<&TraceMemo>,
) -> VerifyOutcome {
    let next = AtomicUsize::new(0);
    let first_miss = AtomicUsize::new(usize::MAX);
    let worker_count = trace.len().min(4);
    let work = || loop {
        let idx = next.fetch_add(1, Ordering::Relaxed);
        if idx >= trace.len() || idx >= first_miss.load(Ordering::Relaxed) {
            break;
        }
        if let Some(input) = trace.get(idx)
            && !matches_input(host, input, memo)
        {
            first_miss.fetch_min(idx, Ordering::Relaxed);
            break;
        }
    };
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count.saturating_sub(1));
        for _ in 1..worker_count {
            if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, work) {
                handles.push(handle);
            }
        }
        work();
        for handle in handles {
            let _ = handle.join();
        }
    });
    let miss = first_miss.load(Ordering::Relaxed);
    if miss == usize::MAX {
        VerifyOutcome::Hit
    } else {
        VerifyOutcome::Miss(MissReason { stamp: miss })
    }
}

fn matches_input(host: &dyn Host, input: &InputStamp, memo: Option<&TraceMemo>) -> bool {
    match input {
        InputStamp::FileStat { path, stat, digest } => {
            let Some(digest) = digest else {
                return false;
            };
            let Ok(current) = host.metadata_fresh(path, Follow::Yes) else {
                return false;
            };
            current.mode == stat.mode && hash_file(host, path, &current).as_ref() == Ok(digest)
        }
        InputStamp::FileHash { path, digest } => {
            memo.map_or_else(
                || file_digest(host, path),
                |memo| memo.file_digest(host, path),
            )
            .as_ref()
                == Ok(digest)
        }
        InputStamp::DirEntries { path, digest } => {
            directory_digest(host, path).as_ref() == Ok(digest)
        }
        InputStamp::TreeListing {
            path,
            digest,
            policy,
        } => {
            let current = match policy {
                TreePolicy::Ordinary => memo.map_or_else(
                    || tree_listing_digest(host, path),
                    |memo| memo.tree_digest(host, path),
                ),
                TreePolicy::Sdk => memo.map_or_else(
                    || sdk_tree_listing_digest(host, path),
                    |memo| memo.sdk_digest(host, path),
                ),
                TreePolicy::RootLink => tree::root_link_digest(host, path),
                TreePolicy::Excluding(exclude) => memo.map_or_else(
                    || tree::ordinary_tree(host, path, exclude).map(|(digest, _)| digest),
                    |memo| memo.tree_digest_excluding(host, path, exclude),
                ),
            };
            current.as_ref() == Ok(digest)
        }
        InputStamp::Missing { path } => missing(host, path),
        InputStamp::EnvVar { name, digest } => {
            !name.is_empty()
                && !name.iter().any(|byte| matches!(byte, 0 | b'='))
                && host.env_get(name).map(|value| Digest::hash(&value)) == *digest
        }
        InputStamp::NegativeLookup {
            root,
            relative,
            deepest,
            listing,
        } => {
            if !root.is_absolute() || !missing(host, &root.join(relative)) {
                return false;
            }
            let mut parent = root.to_owned();
            let mut components = relative.components().peekable();
            while let Some(Component::Normal(next)) = components.next() {
                let candidate = parent.join(next);
                if missing(host, &candidate) {
                    return components.all(|part| matches!(part, Component::Normal(_)))
                        && parent == *deepest
                        && host
                            .metadata(&parent, Follow::Yes)
                            .is_ok_and(|meta| meta.kind == FileKind::Dir)
                        && directory_digest(host, &parent).as_ref() == Ok(listing);
                }
                if components.peek().is_none()
                    || !host
                        .metadata(&candidate, Follow::Yes)
                        .is_ok_and(|meta| meta.kind == FileKind::Dir)
                {
                    return false;
                }
                parent = candidate;
            }
            false
        }
    }
}

pub(crate) fn missing(host: &dyn Host, path: &Path) -> bool {
    path.is_absolute()
        && host
            .metadata_fresh(path, Follow::No)
            .is_err_and(|error| error.kind == ErrorKind::NotFound)
}

/// Return `true` if no process of the current user can change the object.
///
/// The object must have an owner that is not the effective user, no group or
/// other write permission, and the effective user must not be the superuser.
/// Access control lists are outside this check.
pub(crate) fn immutable(metadata: &Metadata, effective_uid: Option<u32>) -> bool {
    metadata.immutable_for(effective_uid)
}

/// Return `true` if fresh directory stamps on `host` can detect listing changes.
fn stamps_reliable(host: &dyn Host) -> bool {
    !cfg!(target_arch = "wasm32") && host.directory_times_track_names()
}

/// Return the stamps if a later fresh check of them can validate the listing.
///
/// An empty, incomplete, or truncated walk, or any unusable stamp, gives no stamps.
fn usable_stamps(
    host: &dyn Host,
    stamps: tree::DirStamps,
    links_complete: bool,
) -> Vec<tree::DirStamp> {
    let now = host.now_for_cache();
    let uid = host.effective_uid();
    if links_complete
        && stamps.complete
        && !stamps.dirs.is_empty()
        && stamps.dirs.iter().all(|stamp| stamp.usable(now, uid))
    {
        stamps.dirs
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod hash_buffer_tests {
    use wefti_host::PureHost;

    use super::*;

    #[test]
    fn digests_do_not_depend_on_the_previous_content_of_the_buffer() -> HostResult<()> {
        let host = PureHost::default();
        // Each length is at or near a chunk limit. The long file comes first, so
        // that a short file reads into a buffer that holds other bytes.
        let lengths = [
            3 * HASH_CHUNK + 7,
            0,
            1,
            HASH_CHUNK - 1,
            HASH_CHUNK,
            HASH_CHUNK + 1,
        ];
        for (number, length) in lengths.into_iter().enumerate() {
            let path = host.initial_cwd().join(number.to_string());
            let content: Vec<u8> = (0..=u8::MAX).cycle().skip(number).take(length).collect();
            host.seed_file(&path, &content)?;
            assert_eq!(
                file_digest(&host, &path)?,
                Digest::hash(&content),
                "{length}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_nested_call_gets_its_own_buffer() {
        with_hash_buffer(|outer| {
            outer.fill(1);
            with_hash_buffer(|inner| {
                assert_eq!(inner.len(), HASH_CHUNK);
                inner.fill(2);
            });
            assert!(outer.iter().all(|byte| *byte == 1));
        });
    }
}

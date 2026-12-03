//! Setup spans and setup checkpoints of configure replay.
//!
//! Setup is the part of a configure that loads the toolchain file, the system and
//! compiler modules, the project include hooks, and dependency providers. Setup
//! runs live in each configure. Replay uses no recorded listfile:
//!
//! - while a setup span is open;
//! - before the first outer `project()` call returns successfully;
//! - after a difference in the setup inputs or in a setup checkpoint.
//!
//! A setup checkpoint is a digest of the interpreter state that a later listfile
//! can observe. Replay takes one checkpoint each time an outermost setup span
//! ends. Each checkpoint must equal the checkpoint at the same position in the
//! previous successful configure. A difference disables hits for the remainder
//! of the configure. Hits before the difference stay valid, because the setup
//! that changed had not run yet when those listfiles replayed.
//!
//! Each domain digest is a digest of sorted per-key digests, so the insertion order
//! of a property map or a command table does not change it. A setup span that starts
//! after a listfile region boundary (a "late" span, for example `enable_language()`
//! after `include()`) takes a [`CheckpointKind::Delta`] checkpoint: it digests only
//! the keys that the span itself changed. A listfile that ran between two spans
//! checks its own inputs, so a value that such a listfile stores (for example a
//! `string(TIMESTAMP)` result) does not disable replay at a later span.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_diag::{Backtrace, FrameKind};
use wefti_host::{FileKind, Follow, Host};
use wefti_json::{FieldError, FromJson, Value};
use wefti_model::{
    BT, Cache, CacheEntry, DirId, ImportedVisibility, LinkItem, ProjectModel, PropertyMap,
    SourceGroupDef, TargetBinding, TargetKind, TargetOrigin, UsageField, UsageProps, UsageScope,
};
use wefti_syntax::ArgKind;

use super::codec;
use super::frame::{EncodeError, EncodeJson, JsonSink};
use super::inputs::ReplaySetupInputs;
use super::trace::JournalHasher;
use super::{JournalDigest, file_digest};
use crate::{Command, CommandTable, Cx, Interp, SetupWatch, UserCommandKind};

/// Version of the setup record. A record with another version is not decoded,
/// so a manifest from an older layout gives no replay hits.
const SETUP_VERSION: u64 = 2;

/// Most names in the cache ledger and the setup environment reads.
const MAX_LEDGER: usize = 16384;

/// Longest name in the setup environment reads.
const MAX_ENV_NAME: usize = 4096;

/// Largest setup key sidecar that a measured configure reads or writes.
const MAX_SIDECAR_BYTES: usize = 32 * 1024 * 1024;

/// First bytes of the setup key sidecar.
const SIDECAR_MAGIC: &[u8] = b"WEFTI-SETUP-KEYS 1\n";

/// Path of the setup key sidecar below the build tree.
const SIDECAR_PATH: &str = "CMakeFiles/wefti/setup-keys.v1.bin";

/// Names of the setup domains, in checkpoint order.
const DOMAINS: [&str; 8] = [
    "variables",
    "policies",
    "diagnostics",
    "global",
    "directories",
    "targets",
    "commands",
    "hooks",
];

/// Global property name prefixes of the engine request ledgers. `file(GENERATE)`,
/// `install()`, `export()`, and `install(RUNTIME_DEPENDENCY_SET)` record their
/// requests in these properties for the generator. No listfile reads them, and a
/// request can hold a value that differs in each configure, for example a
/// `string(TIMESTAMP)` result in `file(GENERATE CONTENT)`.
///
/// Each request key is `<prefix>_COUNT` or `<prefix>_<index>...`, so each prefix ends
/// with `_`. A user property such as `_WEFTI_INSTALLER_STAMP` is not a ledger.
const ENGINE_LEDGER_PREFIXES: [&[u8]; 5] = [
    b"_WEFTI_FILE_GENERATE_",
    b"_WEFTI_INSTALL_",
    b"_WEFTI_BUILD_EXPORT_",
    b"_WEFTI_PACKAGE_EXPORT_",
    b"_WEFTI_RUNTIME_DEPENDENCY_SET_",
];

/// Return `true` for a global property of an engine request ledger. Setup
/// checkpoints and listfile entry contexts do not digest these properties.
pub(super) fn is_engine_ledger_prop(name: &[u8]) -> bool {
    ENGINE_LEDGER_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// One named part of a setup digest.
pub(super) type Domain = (String, JournalDigest);

/// Names with value digests. `None` marks an absent value.
pub(super) type Digests = Vec<(Vec<u8>, Option<JournalDigest>)>;

/// Kind of a setup checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CheckpointKind {
    /// The digests cover the complete state of each domain.
    Full,
    /// The digests cover only the keys that the setup span changed: each changed key
    /// with its digests at the start and at the end of the span.
    Delta,
}

impl CheckpointKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Delta => "delta",
        }
    }
}

/// One setup checkpoint: a kind and one digest for each domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Checkpoint {
    /// What the domain digests cover.
    pub(super) kind: CheckpointKind,
    /// One digest for each domain, in [`DOMAINS`] order.
    pub(super) domains: Vec<Domain>,
}

/// The per-key digests of one setup domain, sorted by key.
///
/// It is `pub(crate)` because it is the snapshot type of [`SetupWatch`]. The private
/// `setup` module keeps it out of reach outside `journal`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DomainKeys {
    /// Domain name, one of [`DOMAINS`].
    pub(super) domain: &'static str,
    /// Keys with their digests, sorted by key and then by digest.
    pub(super) keys: Vec<(BString, JournalDigest)>,
}

impl DomainKeys {
    fn new(domain: &'static str, mut keys: Vec<(BString, JournalDigest)>) -> Self {
        keys.sort_unstable();
        Self { domain, keys }
    }

    /// The domain digest: `H(sorted (key, digest))`.
    pub(super) fn digest(&self) -> JournalDigest {
        let mut hash = JournalHasher::new(b"setup-domain");
        hash.field(1, self.domain.as_bytes());
        hash.usize(2, self.keys.len());
        for (key, digest) in &self.keys {
            hash.field(3, key);
            hash.field(4, digest.as_bytes());
        }
        hash.finish()
    }

    /// The keys that differ between `start` and `end`, each with the digest
    /// `H(start digest or none, end digest or none)`. One merge pass over the two
    /// sorted key lists.
    pub(super) fn delta(start: &Self, end: &Self) -> Self {
        let mut keys = Vec::new();
        let mut push = |key: &BString, old: Option<JournalDigest>, new: Option<JournalDigest>| {
            let mut hash = JournalHasher::new(b"setup-delta");
            hash.opt_bytes(1, old.as_ref().map(|digest| digest.as_bytes().as_slice()));
            hash.opt_bytes(2, new.as_ref().map(|digest| digest.as_bytes().as_slice()));
            keys.push((key.clone(), hash.finish()));
        };
        merge_runs(&start.keys, &end.keys, |key, old, new| match (old, new) {
            (Some(old), Some(new)) if old == new => {}
            (old, new) => push(key, old.map(group_digest), new.map(group_digest)),
        });
        Self::new(end.domain, keys)
    }
}

/// The runs of equal keys of a sorted key list. A key normally has one digest; a
/// repeated key (for example two equal property definitions) keeps all of them.
fn runs(
    keys: &[(BString, JournalDigest)],
) -> impl Iterator<Item = (&BString, &[(BString, JournalDigest)])> {
    keys.chunk_by(|a, b| a.0 == b.0)
        .filter_map(|run| Some((&run.first()?.0, run)))
}

/// Merge two sorted key lists in key order. Call `visit` once for each key with its
/// run in `prev` and its run in `now`; `None` marks a key that is not in a list.
/// Stop early when `visit` returns `ControlFlow::Break`.
fn merge_runs_until<'a, B>(
    prev: &'a [(BString, JournalDigest)],
    now: &'a [(BString, JournalDigest)],
    mut visit: impl FnMut(
        &'a BString,
        Option<&'a [(BString, JournalDigest)]>,
        Option<&'a [(BString, JournalDigest)]>,
    ) -> std::ops::ControlFlow<B>,
) -> Option<B> {
    use std::cmp::Ordering;
    use std::ops::ControlFlow;
    let mut prev = runs(prev).peekable();
    let mut now = runs(now).peekable();
    loop {
        let flow = match (prev.peek(), now.peek()) {
            (None, None) => return None,
            (Some(&(key, run)), None) => {
                prev.next();
                visit(key, Some(run), None)
            }
            (None, Some(&(key, run))) => {
                now.next();
                visit(key, None, Some(run))
            }
            (Some(&(a, run_a)), Some(&(b, run_b))) => match a.cmp(b) {
                Ordering::Less => {
                    prev.next();
                    visit(a, Some(run_a), None)
                }
                Ordering::Greater => {
                    now.next();
                    visit(b, None, Some(run_b))
                }
                Ordering::Equal => {
                    prev.next();
                    now.next();
                    visit(a, Some(run_a), Some(run_b))
                }
            },
        };
        if let ControlFlow::Break(value) = flow {
            return Some(value);
        }
    }
}

/// [`merge_runs_until`] over all keys.
fn merge_runs<'a>(
    prev: &'a [(BString, JournalDigest)],
    now: &'a [(BString, JournalDigest)],
    mut visit: impl FnMut(
        &'a BString,
        Option<&'a [(BString, JournalDigest)]>,
        Option<&'a [(BString, JournalDigest)]>,
    ),
) {
    let _: Option<()> = merge_runs_until(prev, now, |key, old, new| {
        visit(key, old, new);
        std::ops::ControlFlow::Continue(())
    });
}

/// The digest of one run of equal keys.
fn group_digest(run: &[(BString, JournalDigest)]) -> JournalDigest {
    match run {
        [(_, one)] => *one,
        many => {
            let mut hash = JournalHasher::new(b"setup-key-group");
            for (_, digest) in many {
                hash.field(1, digest.as_bytes());
            }
            hash.finish()
        }
    }
}

/// How a key differs between two key lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyChange {
    /// The key is only in the new list.
    Added,
    /// The key is only in the previous list.
    Removed,
    /// The key is in both lists with other digests.
    Changed,
}

impl KeyChange {
    fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Changed => "changed",
        }
    }
}

/// The first key, in key order, that differs between two sorted key lists. One
/// merge pass that stops at the first difference.
pub(super) fn first_difference(
    prev: &[(BString, JournalDigest)],
    now: &[(BString, JournalDigest)],
) -> Option<(BString, KeyChange)> {
    use std::ops::ControlFlow;
    merge_runs_until(prev, now, |key, old, new| {
        let change = match (old, new) {
            (Some(old), Some(new)) if old == new => return ControlFlow::Continue(()),
            (Some(_), Some(_)) => KeyChange::Changed,
            (Some(_), None) => KeyChange::Removed,
            (None, _) => KeyChange::Added,
        };
        ControlFlow::Break((key.clone(), change))
    })
}

/// Setup data saved with the replay manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SetupRecord {
    /// Digests of the user-supplied inputs, one for each input label.
    pub(super) inputs: Vec<Domain>,
    /// Cache entries that the first setup checkpoint checks, with their digests.
    /// `None` marks a removed entry.
    pub(super) cache: Digests,
    /// The setup checkpoints, in order.
    pub(super) checkpoints: Vec<Checkpoint>,
    /// For each checkpoint, `true` when its setup ran a system or compiler
    /// determination module.
    pub(super) determined: Vec<bool>,
    /// Environment variables that setup read, with their value digests.
    pub(super) env: Digests,
    /// Setup files and their content digests. Only the replay report uses them.
    pub(super) sources: Vec<(PathBuf, Option<JournalDigest>)>,
    /// Effective command-line and preset cache edits, with value digests. `None`
    /// marks a removal.
    pub(super) edits: Digests,
    /// The digest of each [`Self::cache`] entry at the end of the configure. `None`
    /// marks an entry that the configure removed.
    ///
    /// Example: a project writes `CMAKE_C_FLAGS_RELEASE` with `FORCE` after its
    /// first `project()`. The next configure loads the final value, which differs
    /// from the ledger value at the first checkpoint. The entry is accepted when its
    /// current value is the final value and the loaded cache gave that value.
    pub(super) cache_final: Digests,
}

/// Setup state of one configure attempt.
pub(crate) struct SetupSession {
    host: std::sync::Arc<dyn Host>,
    previous: Option<SetupRecord>,
    record: SetupRecord,
    recorded_env: BTreeSet<Vec<u8>>,
    loaded: BTreeMap<BString, JournalDigest>,
    depth: u32,
    complete: bool,
    gated: bool,
    miss: Option<String>,
    /// The first differing key of the checkpoint miss: `<key> <added|removed|changed>`.
    miss_key: Option<String>,
    env_overflow: bool,
    determined: bool,
    /// A listfile region started after the initial setup ended. Each later setup
    /// span takes a [`CheckpointKind::Delta`] checkpoint.
    late: bool,
    /// The key digests of the eager domains (variables, policies, diagnostics, and
    /// hooks) at the start of the open late setup span. The watched domains take their start keys lazily, before
    /// their first change ([`crate::Watched`]).
    span_start: Option<[DomainKeys; 4]>,
    /// The setup key sidecar, in a measured configure only.
    sidecar: Option<PathBuf>,
    /// The key lists of each checkpoint of the previous measured configure.
    previous_keys: Vec<Vec<DomainKeys>>,
    /// The key lists of each checkpoint of this configure, in a measured configure only.
    keys: Vec<Vec<DomainKeys>>,
}

impl SetupSession {
    /// Start the setup state. `previous` is `None` when there is no previous manifest,
    /// and `Some(None)` when the previous manifest has no setup record. A configure
    /// with a manifest but no setup record uses no recorded listfile. It records
    /// again, so the next configure can replay.
    ///
    /// `sidecar` is the build tree of a measured configure: the session then reads and
    /// writes the setup key sidecar there, and a checkpoint miss names the first key
    /// that differs.
    pub(super) fn start(
        interp: &Interp,
        host: std::sync::Arc<dyn Host>,
        options: JournalDigest,
        preloads: &[PathBuf],
        previous: Option<Option<SetupRecord>>,
        sidecar: Option<&Path>,
    ) -> Self {
        let inputs = interp.session_data::<ReplaySetupInputs>();
        let mut record = SetupRecord::default();
        let mut domain = |label: &str, digest: JournalDigest| {
            record.inputs.push((label.to_owned(), digest));
        };
        domain("options", options);
        let mut files: Vec<(String, PathBuf)> = preloads
            .iter()
            .map(|path| ("preload".to_owned(), path.clone()))
            .collect();
        if let Some(inputs) = inputs {
            for (label, value) in &inputs.fields {
                let mut hash = JournalHasher::new(b"setup-input");
                hash.field(1, label.as_bytes());
                hash.field(2, value);
                domain(label, hash.finish());
            }
            files.extend(inputs.files.iter().cloned());
        }
        for (label, path) in &files {
            let mut hash = JournalHasher::new(b"setup-file");
            hash.field(1, path.as_os_str().as_encoded_bytes());
            match host.metadata(path, Follow::No) {
                Ok(metadata) => {
                    hash.file_kind(2, metadata.kind);
                    if metadata.kind == FileKind::Symlink
                        && let Ok(target) = host.read_link(path)
                    {
                        hash.field(3, target.as_os_str().as_encoded_bytes());
                    }
                }
                Err(_) => hash.u8(2, 0),
            }
            if let Ok(resolved) = host.canonicalize_fresh(path) {
                hash.field(4, resolved.as_os_str().as_encoded_bytes());
            }
            domain(&format!("file:{label}"), hash.finish());
            record
                .sources
                .push((path.clone(), file_digest(host.as_ref(), path).ok()));
        }
        if let Some(inputs) = inputs {
            record.edits = inputs
                .edits
                .iter()
                .map(|(name, value)| {
                    (
                        name.to_vec(),
                        value.as_ref().map(|v| JournalDigest::hash(v)),
                    )
                })
                .collect();
        }
        let loaded = match inputs.and_then(|inputs| inputs.loaded_cache.as_ref()) {
            Some(entries) => entries
                .iter()
                .map(|(name, entry)| (name.clone(), ledger_digest(entry)))
                .collect(),
            None => cache_digests(&interp.project.cache),
        };
        let sidecar = sidecar.map(|build| build.join(SIDECAR_PATH));
        let previous_keys = sidecar
            .as_deref()
            .and_then(|path| read_sidecar(host.as_ref(), path))
            .unwrap_or_default();
        let mut session = Self {
            host,
            previous: None,
            record,
            recorded_env: BTreeSet::new(),
            loaded,
            depth: 0,
            complete: false,
            gated: interp.registry.get_lower(b"project").is_some(),
            miss: None,
            miss_key: None,
            env_overflow: false,
            determined: false,
            late: false,
            span_start: None,
            sidecar,
            previous_keys,
            keys: Vec::new(),
        };
        match previous {
            None => {}
            Some(None) => session.poison("no setup record"),
            Some(Some(previous)) => {
                let changed = session
                    .record
                    .inputs
                    .iter()
                    .zip(&previous.inputs)
                    .find(|(now, before)| now != before)
                    .map(|((label, _), _)| label.clone());
                if let Some(label) = changed {
                    session.poison(&format!("input {label}"));
                } else if previous.inputs.len() != session.record.inputs.len() {
                    session.poison("inputs");
                } else if let Some((name, _)) = previous.env.iter().find(|(name, digest)| {
                    session
                        .host
                        .env_get(name)
                        .map(|value| JournalDigest::hash(&value))
                        != *digest
                }) {
                    let reason = format!("environment {}", String::from_utf8_lossy(name));
                    session.poison(&reason);
                }
                session.previous = Some(previous);
            }
        }
        session
    }

    fn poison(&mut self, reason: &str) {
        if self.miss.is_none() {
            self.miss = Some(reason.to_owned());
        }
    }

    /// `true` when no listfile can replay or record now.
    pub(super) fn blocks(&self) -> bool {
        self.depth > 0 || (self.gated && !self.complete)
    }

    /// `true` when no listfile can replay now.
    pub(super) fn blocks_hits(&self) -> bool {
        self.miss.is_some() || self.blocks()
    }

    /// The reason that replay hits are disabled, if any.
    pub(super) fn miss(&self) -> Option<&str> {
        self.miss.as_deref()
    }

    /// The first differing key of a checkpoint miss in a measured configure:
    /// `<key> <added|removed|changed>`.
    pub(super) fn miss_key(&self) -> Option<&str> {
        self.miss_key.as_deref()
    }

    /// Note that a listfile region starts. After the initial setup, each later setup
    /// span is late.
    pub(super) fn note_region(&mut self) {
        if self.complete && self.depth == 0 {
            self.late = true;
        }
    }

    pub(super) fn record_env(&mut self, name: &[u8], digest: Option<JournalDigest>) {
        if self.depth == 0 || self.recorded_env.contains(name) {
            return;
        }
        if self.record.env.len() >= MAX_LEDGER || name.len() > MAX_ENV_NAME {
            self.env_overflow = true;
        } else {
            let owned = name.to_vec();
            self.recorded_env.insert(owned.clone());
            self.record.env.push((owned, digest));
        }
    }

    /// The setup record to save, or `None` when this configure cannot give one.
    /// `cache` is the cache at the end of the configure.
    pub(super) fn finish(mut self, cache: &Cache) -> Option<SetupRecord> {
        if self.env_overflow || self.depth != 0 {
            return None;
        }
        let current = cache_digests(cache);
        // Only an entry with a present final value that differs from its value at the
        // first checkpoint needs a final digest. The check of the next configure
        // accepts a final value only when it is present.
        self.record.cache_final = self
            .record
            .cache
            .iter()
            .filter_map(|(name, at_checkpoint)| {
                let end = current.get(name.as_slice()).copied()?;
                (Some(end) != *at_checkpoint).then(|| (name.clone(), Some(end)))
            })
            .collect();
        Some(self.record)
    }

    /// The encoded key lists of this configure for the setup key sidecar. `None`
    /// outside a measured configure, and when the sidecar would be larger than
    /// [`MAX_SIDECAR_BYTES`]. The caller publishes the bytes together with the
    /// replay manifest, so the sidecar always describes the published manifest.
    pub(super) fn encoded_keys(&self) -> Option<Vec<u8>> {
        self.sidecar.as_ref()?;
        encode_sidecar(&self.keys)
    }

    /// Compare a checkpoint with the checkpoint at the same position in the
    /// previous configure.
    ///
    /// A cold configure runs the system and compiler determination modules. They
    /// leave reserved variables that a warm configure never sets, for example
    /// `CMAKE_C_COMPILER_ID_TEST_FLAGS`, and they compute some values again, for
    /// example `_CMAKE_C_IMPLICIT_INCLUDE_DIRECTORIES_INIT`. Thus the variable
    /// domains of a cold and a warm checkpoint are compared only between two
    /// checkpoints of the same kind. All other domains and the cache ledger are
    /// always compared. A recorded listfile also checks each variable that it reads.
    ///
    /// A miss names the checkpoint and the first domain that differs, for example
    /// `checkpoint 1 global`. In a measured configure with the key lists of the
    /// previous configure, the miss also names the first key that differs, for
    /// example `checkpoint 1 global prop:QT_STAMP changed`.
    fn checkpoint(&mut self, kind: CheckpointKind, keys: Vec<DomainKeys>, cache: &Cache) {
        let index = self.record.checkpoints.len();
        if index == 0 {
            self.check_cache(cache);
        }
        let domains: Vec<Domain> = keys
            .iter()
            .map(|domain| (domain.domain.to_owned(), domain.digest()))
            .collect();
        let determined = std::mem::take(&mut self.determined);
        let previous = self.previous.as_ref().and_then(|record| {
            Some((
                record.checkpoints.get(index)?,
                *record.determined.get(index)?,
            ))
        });
        match previous {
            None if self.previous.is_none() => {}
            None => self.poison("new setup checkpoint"),
            Some((previous, _)) if previous.kind != kind => {
                self.poison(&format!("checkpoint {index} kind"));
            }
            Some((previous, was_determined)) => {
                if let Some((name, _)) = domains
                    .iter()
                    .zip(&previous.domains)
                    .find(|(now, before)| {
                        now != before && (now.0 != "variables" || was_determined == determined)
                    })
                    .map(|(now, _)| now)
                {
                    let mut reason = format!("checkpoint {index} {name}");
                    let key = self.first_key_difference(index, name, &keys);
                    if self.miss.is_none()
                        && let Some(key) = key
                    {
                        reason.push(' ');
                        reason.push_str(&key);
                        self.miss_key = Some(key);
                    }
                    self.poison(&reason);
                } else if previous.domains.len() != domains.len() {
                    self.poison("checkpoint domains");
                }
            }
        }
        self.record.checkpoints.push(Checkpoint { kind, domains });
        self.record.determined.push(determined);
        if self.sidecar.is_some() {
            self.keys.push(keys);
        }
    }

    /// `<key> <added|removed|changed>` for the first key of `domain` that differs from
    /// the previous measured configure at checkpoint `index`.
    fn first_key_difference(
        &self,
        index: usize,
        domain: &str,
        keys: &[DomainKeys],
    ) -> Option<String> {
        fn find<'a>(
            lists: &'a [DomainKeys],
            domain: &str,
        ) -> Option<&'a [(BString, JournalDigest)]> {
            lists
                .iter()
                .find(|list| list.domain == domain)
                .map(|list| list.keys.as_slice())
        }
        let previous = find(self.previous_keys.get(index)?, domain)?;
        let (key, change) = first_difference(previous, find(keys, domain)?)?;
        Some(format!(
            "{} {}",
            String::from_utf8_lossy(&key),
            change.as_str()
        ))
    }

    /// Check the cache ledger. The ledger holds each entry that differed from the
    /// loaded cache at the first checkpoint of an earlier configure. The current
    /// cache must give the same digest for each ledger entry, and each entry that
    /// now differs from the loaded cache must be in the ledger.
    ///
    /// Example: run 1 starts with no cache, so the ledger holds every entry. Run 2
    /// loads the saved cache, and setup writes the same values again. The ledger
    /// entries keep their digests, and no other entry changed, so run 2 can replay.
    fn check_cache(&mut self, cache: &Cache) {
        let current = cache_digests(cache);
        let mut changed: BTreeMap<Vec<u8>, Option<JournalDigest>> = BTreeMap::new();
        for (name, digest) in &current {
            if self.loaded.get(name) != Some(digest) {
                changed.insert(name.to_vec(), Some(*digest));
            }
        }
        for name in self.loaded.keys() {
            if !current.contains_key(name) {
                changed.insert(name.to_vec(), None);
            }
        }
        let mut ledger = changed.clone();
        if let Some(previous) = &self.previous {
            let known: BTreeMap<_, _> = previous.cache.iter().cloned().collect();
            let edits: BTreeMap<_, _> = self.record.edits.iter().cloned().collect();
            let same_edit = |name: &[u8]| {
                edits
                    .get(name)
                    .is_some_and(|edit| previous.edits.iter().any(|(n, e)| n == name && e == edit))
            };
            let changed: BTreeMap<_, _> = changed
                .iter()
                .filter(|(name, _)| !same_edit(name))
                .collect();
            let finals: BTreeMap<_, _> = previous.cache_final.iter().cloned().collect();
            let loaded = &self.loaded;
            // A value that a later setup or listfile wrote: the loaded cache holds the
            // final value of the previous configure, and nothing changed it since.
            let final_value = |name: &[u8], now: Option<JournalDigest>| {
                now.is_some()
                    && finals.get(name).copied().flatten() == now
                    && loaded.get(name).copied() == now
            };
            if let Some((name, _)) = known.iter().find(|(name, digest)| {
                let now = current.get(name.as_slice()).copied();
                !same_edit(name) && now != **digest && !final_value(name, now)
            }) {
                let reason = format!("cache {}", String::from_utf8_lossy(name));
                self.poison(&reason);
            } else if let Some(name) = changed.keys().find(|name| !known.contains_key(**name)) {
                let reason = format!("cache {}", String::from_utf8_lossy(name));
                self.poison(&reason);
            }
            for name in known.into_keys() {
                let digest = current.get(name.as_slice()).copied();
                ledger.insert(name, digest);
            }
        }
        if ledger.len() > MAX_LEDGER {
            self.env_overflow = true;
        }
        self.record.cache = ledger.into_iter().collect();
    }
}

fn cache_digests(cache: &Cache) -> BTreeMap<BString, JournalDigest> {
    cache
        .iter()
        .map(|(name, entry)| (name.clone(), ledger_digest(entry)))
        .collect()
}

/// Digest the value of a cache entry.
///
/// The type, help text, and properties are not part of the digest. Example: a
/// command-line `-DNAME=value` without a type sets the type of an existing entry
/// to `UNINITIALIZED` and replaces its help text. Only a cold configure runs the
/// module command that sets them again, so a warm configure has another type for
/// the same value. No command that replay admits reads these attributes through
/// setup: a listfile that writes the cache checks the complete entries itself.
fn ledger_digest(entry: &CacheEntry) -> JournalDigest {
    let mut hash = JournalHasher::new(b"setup-cache-value");
    hash.field(1, &entry.value);
    hash.finish()
}

/// Return `true` for a CMake-reserved variable name: `CMAKE_*` or `_CMAKE_*`.
///
/// The setup checkpoint covers only reserved names. Command implementations read
/// variables through the observed accessors of [`Cx`], so a recorded listfile
/// checks each variable that it reads. The checkpoint is a second check for the
/// reserved names that drive implicit command behavior, for example the target
/// property initializer `CMAKE_POSITION_INDEPENDENT_CODE`. Other names are local
/// to scripts. Example: the stock `CMakeDetermineSystem.cmake` leaves `val`,
/// `_uname_result`, and `_INCLUDED_TOOLCHAIN_FILE` only in a cold configure.
fn reserved_name(name: &[u8]) -> bool {
    name.starts_with(b"CMAKE_") || name.starts_with(b"_CMAKE_")
}

impl Interp {
    /// Note that the running setup span determines the system or a compiler.
    pub(crate) fn note_replay_determination(&mut self) {
        self.mark_unit_opaque("system determination");
        if let Some(setup) = &mut self.replay.setup {
            setup.determined = true;
        }
    }

    /// Start a setup span. Each call needs one later call of [`Self::end_replay_setup`].
    ///
    /// A late outermost span saves the key digests of the eager domains at its start,
    /// and arms the watches of the project model and of the command table. Each watch
    /// takes the start keys of its domains only before the first change, so a span
    /// that changes no target and no command digests no target and no command.
    pub(crate) fn begin_replay_setup(&mut self) {
        self.note_unit_setup();
        let Some(setup) = &self.replay.setup else {
            return;
        };
        let late = setup.depth == 0 && setup.complete && setup.late;
        let skip_hashing = setup.env_overflow && setup.miss.is_some();
        let start = (late && !skip_hashing && self.can_replay()).then(|| self.eager_keys());
        if start.is_some() {
            let dirs = self.setup_dirs();
            let modules = self.stock_modules();
            self.project.arm(dirs);
            self.scripted.arm(modules);
        }
        if let Some(setup) = &mut self.replay.setup {
            if setup.depth == 0 {
                setup.span_start = start;
            }
            setup.depth = setup.depth.saturating_add(1);
        }
    }

    /// End a setup span. At the end of the outermost span, take a setup checkpoint.
    /// The first `project()` call (`project` is `true`) that returns successfully
    /// ends the initial setup.
    pub(crate) fn end_replay_setup(&mut self, project: bool, ok: bool) {
        let Some(setup) = &mut self.replay.setup else {
            return;
        };
        setup.depth = setup.depth.saturating_sub(1);
        if setup.depth > 0 {
            return;
        }
        let start = setup.span_start.take();
        // Stop the watches that a late span armed: `Some(None)` for an unchanged
        // state, `Some(Some(keys))` for the start keys of a changed state.
        let project_start = self.project.disarm();
        let commands_start = self.scripted.disarm();
        let Some(setup) = &mut self.replay.setup else {
            return;
        };
        if !ok {
            setup.poison("setup failed");
            return;
        }
        if project {
            setup.complete = true;
        }
        if !setup.complete {
            return;
        }
        let skip_hashing = setup.env_overflow && setup.miss.is_some();
        if skip_hashing || !self.can_replay() {
            return;
        }
        let (kind, keys) = match start {
            Some(start) => match self.late_keys(start, project_start, commands_start) {
                Some(keys) => (CheckpointKind::Delta, keys),
                None => {
                    if let Some(setup) = &mut self.replay.setup {
                        setup.poison("setup watch");
                    }
                    return;
                }
            },
            None => (CheckpointKind::Full, self.setup_keys()),
        };
        if let Some(setup) = &mut self.replay.setup {
            setup.checkpoint(kind, keys, &self.project.cache);
        }
    }

    /// The delta keys of a late setup span, in [`DOMAINS`] order. `start` holds the
    /// start keys of the eager domains. A watched domain with no start keys did not
    /// change, so its delta is empty and its current state is not digested. `None`
    /// when a watch was not armed: then no delta is known.
    fn late_keys(
        &self,
        start: [DomainKeys; 4],
        project_start: WatchStart<Vec<DomainKeys>>,
        commands_start: WatchStart<DomainKeys>,
    ) -> Option<Vec<DomainKeys>> {
        let [variables, policies, diagnostics, hooks] = start;
        let delta = |start: &DomainKeys, end: &DomainKeys| DomainKeys::delta(start, end);
        let mut out = Vec::with_capacity(DOMAINS.len());
        let [variables_end, policies_end, diagnostics_end, hooks_end] = self.eager_keys();
        out.push(delta(&variables, &variables_end));
        out.push(delta(&policies, &policies_end));
        out.push(delta(&diagnostics, &diagnostics_end));
        match project_start? {
            None => out.extend(PROJECT_DOMAINS.map(|name| DomainKeys::new(name, Vec::new()))),
            Some(before) => {
                let end = self.project.snapshot(&self.setup_dirs());
                if before.len() != end.len() {
                    return None;
                }
                out.extend(
                    before
                        .iter()
                        .zip(&end)
                        .map(|(start, end)| delta(start, end)),
                );
            }
        }
        match commands_start? {
            None => out.push(DomainKeys::new(COMMANDS_DOMAIN, Vec::new())),
            Some(before) => {
                let end = self.scripted.snapshot(&self.stock_modules());
                out.push(delta(&before, &end));
            }
        }
        out.push(delta(&hooks, &hooks_end));
        Some(out)
    }

    /// The directories of the directory domain: the top directory, and the current
    /// directory when it is another one.
    fn setup_dirs(&self) -> Vec<DirId> {
        let mut dirs = vec![DirId::ROOT];
        if self.current_dir_id() != DirId::ROOT {
            dirs.push(self.current_dir_id());
        }
        dirs
    }

    /// The `Modules` directory of the stock modules, as path bytes. The command
    /// domain skips the commands that the stock modules define.
    fn stock_modules(&self) -> BString {
        let modules = self.config.cmake_root.join("Modules");
        BString::from(modules.as_os_str().as_encoded_bytes())
    }

    /// Digest each domain of the interpreter state that a listfile can observe after
    /// setup. Each domain digest must change when its state changes.
    #[cfg(test)]
    pub(super) fn setup_domains(&self) -> Vec<Domain> {
        self.setup_keys()
            .iter()
            .map(|domain| (domain.domain.to_owned(), domain.digest()))
            .collect()
    }

    /// Digest each key of each domain of the interpreter state that a listfile can
    /// observe after setup, in [`DOMAINS`] order. Each key digest must change when the
    /// state of its key changes.
    pub(super) fn setup_keys(&self) -> Vec<DomainKeys> {
        let [variables, policies, diagnostics, hooks] = self.eager_keys();
        let mut domains = Vec::with_capacity(DOMAINS.len());
        domains.extend([variables, policies, diagnostics]);
        domains.extend(self.project.snapshot(&self.setup_dirs()));
        domains.push(self.scripted.snapshot(&self.stock_modules()));
        domains.push(hooks);
        domains
    }

    /// The key lists of the eager domains: variables, policies, diagnostics, and hooks.
    /// A late setup span digests them at its start. The variable domain also reads
    /// the cache, so it cannot use the watch of the project model.
    fn eager_keys(&self) -> [DomainKeys; 4] {
        [
            self.variable_keys(),
            self.policy_keys(),
            self.diagnostic_keys(),
            self.hook_keys(),
        ]
    }

    fn variable_keys(&self) -> DomainKeys {
        let mut keys = KeySink::default();
        for name in self.vars.visible_names() {
            let Some(value) = self.vars.get(&name) else {
                continue;
            };
            // A normal binding with the value of its cache entry reads the same as
            // the cache entry. A cold configure of an absolute toolchain path
            // creates such a binding for `CMAKE_TOOLCHAIN_FILE`, and a warm one does
            // not. The cache ledger checks the cache value.
            let shadows_same = self
                .project
                .cache
                .get(&name)
                .is_some_and(|entry| entry.value == *value);
            if !reserved_name(&name) || shadows_same {
                continue;
            }
            let mut hash = JournalHasher::new(b"setup-variable");
            hash.field(1, value);
            keys.add(&[&name], hash);
        }
        keys.finish("variables")
    }

    fn policy_keys(&self) -> DomainKeys {
        let mut keys = KeySink::default();
        let mut hash = JournalHasher::new(b"setup-policies");
        hash.layered_policies(1, &self.policies);
        keys.add(&[b"stack"], hash);
        keys.finish("policies")
    }

    fn diagnostic_keys(&self) -> DomainKeys {
        let mut keys = KeySink::default();
        let mut hash = JournalHasher::new(b"setup-diagnostics");
        hash.layered_diags(1, &self.diags);
        hash.u8(2, self.log_level.map_or(255, |level| level as u8));
        keys.add(&[b"state"], hash);
        keys.finish("diagnostics")
    }

    fn hook_keys(&self) -> DomainKeys {
        let mut keys = KeySink::default();
        for (name, watches) in &self.hooks.watches {
            let mut hash = JournalHasher::new(b"setup-watch");
            hash.usize(1, watches.len());
            for watch in watches {
                hash.debug_stream(2, watch);
            }
            keys.add(&[b"watch:", name], hash);
        }
        let mut hash = JournalHasher::new(b"setup-defer-id");
        hash.u64(1, self.hooks.next_defer_id);
        keys.add(&[b"next_defer_id"], hash);
        for (index, frame) in std::iter::once(&self.root_frame)
            .chain(&self.dir_stack)
            .enumerate()
        {
            let mut hash = JournalHasher::new(b"setup-defer");
            match &frame.defer {
                None => hash.u8(1, 0),
                Some(defer) => {
                    hash.u8(1, 1);
                    hash.debug_stream(2, defer);
                }
            }
            keys.add(&[b"defer:", index.to_string().as_bytes()], hash);
        }
        keys.finish("hooks")
    }
}

/// What a watch gives at the end of a late setup span: `None` when it was not armed,
/// `Some(None)` when its state did not change, and `Some(Some(start))` with the start
/// keys of a changed state.
type WatchStart<T> = Option<Option<T>>;

/// The names of the domains of the project model, in [`DOMAINS`] order.
const PROJECT_DOMAINS: [&str; 3] = ["global", "directories", "targets"];

/// The name of the command domain.
const COMMANDS_DOMAIN: &str = "commands";

/// The project model gives the global, directory, and target domains. The context
/// is the list of directories of the directory domain.
impl SetupWatch for ProjectModel {
    type Context = Vec<DirId>;
    type Snapshot = Vec<DomainKeys>;

    fn snapshot(&self, dirs: &Vec<DirId>) -> Vec<DomainKeys> {
        vec![
            global_keys(self),
            directory_keys(self, dirs),
            target_keys(self),
        ]
    }
}

fn global_keys(project: &ProjectModel) -> DomainKeys {
    let mut keys = KeySink::default();
    let global = &project.global;
    for name in global.props.names() {
        if is_engine_ledger_prop(&name) {
            continue;
        }
        keys.add(&[b"prop:", &name], property_hash(&global.props, &name));
    }
    for prop in &global.defined_props {
        let mut hash = JournalHasher::new(b"setup-defined-property");
        hash.bool(1, prop.inherited);
        hash.field(2, &prop.brief_docs);
        hash.field(3, &prop.full_docs);
        hash.opt_bytes(
            4,
            prop.initialize_from_variable.as_ref().map(|v| v.as_slice()),
        );
        keys.add(&[b"defined:", &prop.scope, b":", &prop.name], hash);
    }
    for (index, req) in global.instrumentation.iter().enumerate() {
        let mut hash = JournalHasher::new(b"setup-instrumentation");
        hash_backtrace(&mut hash, 1, &req.backtrace);
        hash.field(2, &req.api_version);
        hash.field(3, &req.data_version);
        hash.usize(4, req.hooks.len());
        for item in &req.hooks {
            hash.field(5, item);
        }
        hash.usize(6, req.options.len());
        for item in &req.options {
            hash.field(7, item);
        }
        hash.usize(8, req.callbacks.len());
        for item in &req.callbacks {
            hash.field(9, item);
        }
        hash.usize(10, req.custom_content.len());
        for content in &req.custom_content {
            hash.field(11, &content.name);
            hash.field(12, &content.ty);
            hash.field(13, &content.content);
        }
        keys.add(&[b"instrumentation:", index.to_string().as_bytes()], hash);
    }
    keys.finish("global")
}

pub(super) fn target_keys(project: &ProjectModel) -> DomainKeys {
    let mut keys = KeySink::default();
    for (id, target) in project.targets() {
        let mut hash = JournalHasher::new(b"setup-target");
        hash.usize(0, id.index());
        hash_target_kind(&mut hash, 2, target.kind);
        hash_target_origin(&mut hash, 3, target.origin);
        hash.usize(4, target.dir.index());
        hash_backtrace(&mut hash, 5, &target.backtrace);
        hash.policy_map(6, &target.policies.policies);
        hash_property_map(&mut hash, 7, &target.props, None);
        hash_usage_props(&mut hash, 8, &target.usage);
        hash_bt_list(&mut hash, 9, &target.sources);
        hash.usize(10, target.file_sets.len());
        for id in &target.file_sets {
            hash.usize(11, id.index());
        }
        hash_bt_list(&mut hash, 12, &target.utility_deps);
        hash.usize(13, target.event_commands.len());
        for id in &target.event_commands {
            hash.usize(14, id.index());
        }
        keys.add(&[b"target:", &target.name], hash);
    }
    for (name, binding) in project.global_target_bindings() {
        let mut hash = JournalHasher::new(b"setup-target-binding");
        hash_target_binding(&mut hash, 1, binding);
        keys.add(&[b"binding:", name], hash);
    }
    keys.finish("targets")
}

fn directory_keys(project: &ProjectModel, dirs: &[DirId]) -> DomainKeys {
    let mut keys = KeySink::default();
    for (slot, dir) in dirs.iter().copied().enumerate() {
        let prefix = format!("dir{slot}:");
        let prefix = prefix.as_bytes();
        let directory = project.dir(dir);
        let mut hash = JournalHasher::new(b"setup-directory-binary");
        hash.usize(1, dir.index());
        hash.field(2, &directory.binary_dir);
        keys.add(&[prefix, b"binary_dir"], hash);
        for name in directory.props.names() {
            // `MACROS` names each macro definition. The command domain holds
            // the definitions outside the stock modules, and a cold configure
            // defines more stock macros than a warm one.
            if name.as_slice() == b"MACROS" {
                continue;
            }
            keys.add(
                &[prefix, b"prop:", &name],
                property_hash(&directory.props, &name),
            );
        }
        let mut hash = JournalHasher::new(b"setup-directory-usage");
        hash_usage_props(&mut hash, 1, &directory.usage);
        keys.add(&[prefix, b"usage"], hash);
        let mut hash = JournalHasher::new(b"setup-directory-flags");
        hash.field(1, &directory.define_flags);
        keys.add(&[prefix, b"define_flags"], hash);
        let mut hash = JournalHasher::new(b"setup-directory-groups");
        hash_source_groups(&mut hash, 1, &directory.source_groups);
        keys.add(&[prefix, b"source_groups"], hash);
        for (path, props) in &directory.source_props {
            let mut hash = JournalHasher::new(b"setup-directory-source");
            hash_property_map(&mut hash, 1, props, None);
            keys.add(&[prefix, b"source:", path], hash);
        }
        for path in &directory.generated_sources {
            keys.add(
                &[prefix, b"generated:", path],
                JournalHasher::new(b"setup-directory-generated"),
            );
        }
        for (name, binding) in &directory.local_targets {
            let mut hash = JournalHasher::new(b"setup-directory-target");
            hash_target_binding(&mut hash, 1, *binding);
            keys.add(&[prefix, b"local_target:", name], hash);
        }
    }
    keys.finish("directories")
}

/// The command table gives the command domain. The context is the `Modules`
/// directory of the stock modules.
impl SetupWatch for CommandTable {
    type Context = BString;
    type Snapshot = DomainKeys;

    fn snapshot(&self, modules: &BString) -> DomainKeys {
        let mut keys = KeySink::default();
        let modules = modules.as_slice();
        for (name, command) in self {
            match command {
                Command::Builtin(_, flags, raw) => {
                    let mut hash = JournalHasher::new(b"setup-builtin");
                    hash.bool(1, flags.scriptable);
                    hash.bool(2, *raw);
                    keys.add(&[name], hash);
                }
                Command::User(user) => {
                    // Listfile replay rejects every call of a scripted command and
                    // every `if(COMMAND)` query, so a stock module definition cannot
                    // change a replayed listfile. A cold and a warm configure define
                    // different sets of stock commands.
                    let file = &user.body.file;
                    if file.starts_with(modules)
                        && file.get(modules.len()).is_some_and(|byte| *byte == b'/')
                    {
                        continue;
                    }
                    let mut hash = JournalHasher::new(b"setup-user-command");
                    let kind_code = match user.kind {
                        UserCommandKind::Function => 0,
                        UserCommandKind::Macro => 1,
                    };
                    hash.u8(5, kind_code);
                    hash.field(6, &user.name);
                    hash.usize(7, user.params.len());
                    for param in &user.params {
                        hash.field(8, param);
                    }
                    hash.field(9, file);
                    hash.u32(10, user.line);
                    hash.policy_map(11, &user.policies);
                    hash.diag_state(12, &user.diags);
                    hash.usize(13, user.body.cmds.len());
                    for cmd in user.body.cmds.iter() {
                        hash.field(14, &cmd.name);
                        hash.u32(15, cmd.line);
                        hash.usize(16, cmd.args.len());
                        for arg in &cmd.args {
                            let arg_kind = match arg.kind {
                                ArgKind::Unquoted => 0,
                                ArgKind::Quoted => 1,
                                ArgKind::Bracket => 2,
                            };
                            hash.u8(17, arg_kind);
                            hash.field(18, &arg.text);
                            hash.u32(19, arg.line);
                        }
                    }
                    keys.add(&[name], hash);
                }
            }
        }
        keys.finish("commands")
    }
}

fn hash_backtrace(hash: &mut JournalHasher, tag: u8, backtrace: &Backtrace) {
    let mut count = 0_usize;
    for frame in backtrace.frames() {
        count += 1;
        hash.u8(tag, 1);
        hash.field(tag, &frame.file);
        hash.u32(tag, frame.line);
        hash.opt_bytes(tag, frame.name.as_deref());
        let kind = match frame.kind {
            FrameKind::Command => 0,
            FrameKind::Deferred => 1,
            FrameKind::ModuleInclude => 2,
        };
        hash.u8(tag, kind);
    }
    hash.u8(tag, 0);
    hash.usize(tag, count);
}

fn hash_bt_list(hash: &mut JournalHasher, tag: u8, items: &[BT<BString>]) {
    hash.usize(tag, items.len());
    for item in items {
        hash.field(tag, &item.value);
        hash_backtrace(hash, tag, &item.backtrace);
    }
}

/// Collects the key digests of one domain.
#[derive(Default)]
struct KeySink {
    keys: Vec<(BString, JournalDigest)>,
}

impl KeySink {
    fn add(&mut self, parts: &[&[u8]], hash: JournalHasher) {
        self.keys
            .push((BString::from(parts.concat()), hash.finish()));
    }

    fn finish(self, domain: &'static str) -> DomainKeys {
        #[cfg(test)]
        tests::note_digested(domain);
        DomainKeys::new(domain, self.keys)
    }
}

/// Digest of one property: its value (`None` when unset) and its tracked entries.
fn property_hash(props: &PropertyMap, name: &[u8]) -> JournalHasher {
    let mut hash = JournalHasher::new(b"setup-property");
    hash.opt_bytes(1, props.get(name).map(|v| v.as_slice()));
    match props.tracked_entries(name) {
        None => hash.u8(2, 0),
        Some(entries) => {
            hash.u8(2, 1);
            hash_bt_list(&mut hash, 2, entries);
        }
    }
    hash
}

/// Hash a property map in name order, so that the insertion order of the map does
/// not change the digest.
fn hash_property_map(hash: &mut JournalHasher, tag: u8, props: &PropertyMap, skip: Option<&[u8]>) {
    let mut names = props.names();
    names.sort_unstable();
    let mut count = 0_usize;
    for name in names {
        if skip.is_some_and(|ignored| name.as_slice() == ignored) {
            continue;
        }
        count += 1;
        hash.field(tag, &name);
        hash.opt_bytes(tag, props.get(&name).map(|v| v.as_slice()));
        match props.tracked_entries(&name) {
            None => hash.u8(tag, 0),
            Some(entries) => {
                hash.u8(tag, 1);
                hash_bt_list(hash, tag, entries);
            }
        }
    }
    hash.usize(tag, count);
}

fn hash_usage_scope(hash: &mut JournalHasher, tag: u8, scope: Option<UsageScope>) {
    let code = match scope {
        None => 0,
        Some(UsageScope::Private) => 1,
        Some(UsageScope::Public) => 2,
        Some(UsageScope::Interface) => 3,
    };
    hash.u8(tag, code);
}

fn hash_link_items(hash: &mut JournalHasher, tag: u8, items: Option<&[LinkItem]>) {
    match items {
        None => hash.u8(tag, 0),
        Some(items) => {
            hash.u8(tag, 1);
            hash.usize(tag, items.len());
            for item in items {
                hash.field(tag, &item.text.value);
                hash_backtrace(hash, tag, &item.text.backtrace);
                hash.usize(tag, item.lookup_dir.index());
                hash.bool(tag, item.opens_lookup_scope);
                hash.bool(tag, item.closes_lookup_scope);
                hash_usage_scope(hash, tag, item.scope);
            }
        }
    }
}

fn hash_usage_props(hash: &mut JournalHasher, tag: u8, usage: &UsageProps) {
    hash.usize(tag, usage.fields.len());
    for (field, entries) in &usage.fields {
        let code = match field {
            UsageField::IncludeDirectories => 0,
            UsageField::CompileDefinitions => 1,
            UsageField::CompileOptions => 2,
            UsageField::CompileFeatures => 3,
            UsageField::LinkOptions => 4,
            UsageField::LinkDirectories => 5,
            UsageField::PrecompileHeaders => 6,
            UsageField::InterfaceIncludeDirectories => 7,
            UsageField::InterfaceSystemIncludeDirectories => 8,
            UsageField::InterfaceCompileDefinitions => 9,
            UsageField::InterfaceCompileOptions => 10,
            UsageField::InterfaceCompileFeatures => 11,
            UsageField::InterfaceLinkOptions => 12,
            UsageField::InterfaceLinkDirectories => 13,
            UsageField::InterfaceLinkDepends => 14,
            UsageField::InterfacePrecompileHeaders => 15,
            UsageField::InterfaceSources => 16,
        };
        hash.u8(tag, code);
        hash_bt_list(hash, tag, entries);
    }
    hash_link_items(hash, tag, usage.link_libraries.as_deref());
    hash_link_items(hash, tag, usage.interface_link_libraries.as_deref());
}

fn hash_source_groups(hash: &mut JournalHasher, tag: u8, groups: &[SourceGroupDef]) {
    hash.usize(tag, groups.len());
    for group in groups {
        hash.field(tag, &group.name);
        hash.opt_bytes(tag, group.regex.as_ref().map(|v| v.as_slice()));
        hash.usize(tag, group.files.len());
        for file in &group.files {
            hash.field(tag, file);
        }
        hash_source_groups(hash, tag, &group.children);
    }
}

fn hash_target_binding(hash: &mut JournalHasher, tag: u8, binding: TargetBinding) {
    match binding {
        TargetBinding::Target(id) => {
            hash.u8(tag, 0);
            hash.usize(tag, id.index());
        }
        TargetBinding::Alias(id) => {
            hash.u8(tag, 1);
            hash.usize(tag, id.index());
        }
    }
}

fn hash_target_kind(hash: &mut JournalHasher, tag: u8, kind: TargetKind) {
    let code = match kind {
        TargetKind::Executable => 0,
        TargetKind::StaticLibrary => 1,
        TargetKind::SharedLibrary => 2,
        TargetKind::ModuleLibrary => 3,
        TargetKind::ObjectLibrary => 4,
        TargetKind::InterfaceLibrary => 5,
        TargetKind::UnknownLibrary => 6,
        TargetKind::Utility => 7,
        TargetKind::GlobalTarget => 8,
    };
    hash.u8(tag, code);
}

fn hash_target_origin(hash: &mut JournalHasher, tag: u8, origin: TargetOrigin) {
    let code = match origin {
        TargetOrigin::Normal => 0,
        TargetOrigin::Imported(ImportedVisibility::Local) => 1,
        TargetOrigin::Imported(ImportedVisibility::Global) => 2,
    };
    hash.u8(tag, code);
}

impl Cx<'_> {
    /// Start a setup span: `project()`, language setup, or a dependency provider
    /// call. Configure replay uses and records no listfile until the span ends.
    pub fn begin_replay_setup(&mut self) {
        self.interp.begin_replay_setup();
    }

    /// End a language setup span or a dependency provider span that
    /// [`Self::begin_replay_setup`] started. `ok` is `false` when the span failed.
    pub fn end_replay_setup(&mut self, ok: bool) {
        self.interp.end_replay_setup(false, ok);
    }

    /// End the setup span of one `project()` call. `ok` is `false` when the call
    /// failed.
    pub fn end_replay_project(&mut self, ok: bool) {
        self.interp.end_replay_setup(true, ok);
    }

    /// Note that the running setup determines the system or a compiler: it runs
    /// `CMakeDetermineSystem.cmake` or `CMakeDetermine<LANG>Compiler.cmake`.
    pub fn note_replay_determination(&mut self) {
        self.interp.note_replay_determination();
    }
}

fn encode_digests(
    sink: &mut JsonSink<'_>,
    items: &[(Vec<u8>, Option<JournalDigest>)],
) -> Result<(), EncodeError> {
    sink.array(items, |s, (name, digest)| {
        s.pair(|s| s.bytes(name), |s| digest.encode(s))
    })
}

fn decode_digest(item: &Value) -> Result<(Vec<u8>, Option<JournalDigest>), FieldError> {
    let (name, digest) = codec::from_pair(item)?;
    Ok((codec::from_bytes(name)?, Option::from_json(digest)?))
}

fn decode_digests(value: &Value) -> Result<Digests, FieldError> {
    codec::from_list(value, decode_digest)
}

/// Decode a ledger with the limits of its writer: at most [`MAX_LEDGER`] names
/// of at most `max_name` bytes each.
fn decode_ledger(value: &Value, max_name: usize) -> Result<Digests, FieldError> {
    if wefti_json::array(value)?.len() > MAX_LEDGER {
        return Err(FieldError::invalid("Too many setup ledger entries."));
    }
    codec::from_list(value, |item| {
        let entry = decode_digest(item)?;
        if entry.0.len() > max_name {
            return Err(FieldError::invalid("Setup ledger name is too long."));
        }
        Ok(entry)
    })
}

fn encode_domains(sink: &mut JsonSink<'_>, items: &[Domain]) -> Result<(), EncodeError> {
    sink.array(items, |s, (name, digest)| {
        s.pair(|s| s.str(name), |s| digest.encode(s))
    })
}

fn decode_domains(value: &Value) -> Result<Vec<Domain>, FieldError> {
    codec::from_list(value, |item| {
        let (name, digest) = codec::from_pair(item)?;
        Ok((String::from_json(name)?, JournalDigest::from_json(digest)?))
    })
}

impl EncodeJson for SetupRecord {
    fn encode(&self, sink: &mut JsonSink<'_>) -> Result<(), EncodeError> {
        sink.object(|obj| {
            obj.field("cache", |s| encode_digests(s, &self.cache))?;
            obj.field("cache_final", |s| encode_digests(s, &self.cache_final))?;
            obj.field("checkpoints", |s| {
                s.array(&self.checkpoints, |s, checkpoint| {
                    s.pair(
                        |s| s.str(checkpoint.kind.as_str()),
                        |s| encode_domains(s, &checkpoint.domains),
                    )
                })
            })?;
            obj.field("determined", |s| self.determined.encode(s))?;
            obj.field("edits", |s| encode_digests(s, &self.edits))?;
            obj.field("env", |s| encode_digests(s, &self.env))?;
            obj.field("inputs", |s| encode_domains(s, &self.inputs))?;
            obj.field("sources", |s| {
                s.array(&self.sources, |s, (path, digest)| {
                    s.pair(|s| s.path(path), |s| digest.encode(s))
                })
            })?;
            obj.field("version", |s| SETUP_VERSION.encode(s))
        })
    }
}

impl FromJson for SetupRecord {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = codec::fields(
            value,
            &[
                "version",
                "inputs",
                "cache",
                "cache_final",
                "checkpoints",
                "determined",
                "edits",
                "env",
                "sources",
            ],
        )?;
        if codec::field(obj, "version", u64::from_json)? != SETUP_VERSION {
            return Err(FieldError::invalid("Unsupported setup record version."));
        }
        let determined = codec::field(obj, "determined", Vec::<bool>::from_json)?;
        let checkpoints = codec::field(obj, "checkpoints", |value| {
            if wefti_json::array(value)?.len() != determined.len() {
                return Err(FieldError::invalid(
                    "Setup checkpoints differ in number from their determinations.",
                ));
            }
            codec::from_list(value, |item| {
                let (kind, domains) = codec::from_pair(item)?;
                let kind = match String::from_json(kind)?.as_str() {
                    "full" => CheckpointKind::Full,
                    "delta" => CheckpointKind::Delta,
                    _ => return Err(FieldError::invalid("Unknown setup checkpoint kind.")),
                };
                Ok(Checkpoint {
                    kind,
                    domains: decode_domains(domains)?,
                })
            })
        })?;
        Ok(Self {
            inputs: codec::field(obj, "inputs", decode_domains)?,
            cache: codec::field(obj, "cache", |value| decode_ledger(value, usize::MAX))?,
            cache_final: codec::field(obj, "cache_final", |value| {
                decode_ledger(value, usize::MAX)
            })?,
            checkpoints,
            determined,
            edits: codec::field(obj, "edits", decode_digests)?,
            env: codec::field(obj, "env", |value| decode_ledger(value, MAX_ENV_NAME))?,
            sources: codec::field(obj, "sources", |value| {
                codec::from_list(value, |item| {
                    let (path, digest) = codec::from_pair(item)?;
                    Ok((codec::from_path(path)?, Option::from_json(digest)?))
                })
            })?,
        })
    }
}

/// Encode the key lists of each checkpoint. `None` when the sidecar would be larger
/// than [`MAX_SIDECAR_BYTES`].
///
/// Layout: [`SIDECAR_MAGIC`], then a `u32` checkpoint count. Each checkpoint has a
/// `u32` domain count; each domain has its index in [`DOMAINS`] (`u8`) and a `u32`
/// key count; each key has a `u32` length, the key bytes, and its 32-byte digest.
/// All integers are little-endian.
fn encode_sidecar(checkpoints: &[Vec<DomainKeys>]) -> Option<Vec<u8>> {
    let mut out = SIDECAR_MAGIC.to_vec();
    let put = |out: &mut Vec<u8>, value: usize| -> Option<()> {
        out.extend_from_slice(&u32::try_from(value).ok()?.to_le_bytes());
        (out.len() <= MAX_SIDECAR_BYTES).then_some(())
    };
    put(&mut out, checkpoints.len())?;
    for domains in checkpoints {
        put(&mut out, domains.len())?;
        for domain in domains {
            let index = DOMAINS.iter().position(|name| *name == domain.domain)?;
            out.push(u8::try_from(index).ok()?);
            put(&mut out, domain.keys.len())?;
            for (key, digest) in &domain.keys {
                put(&mut out, key.len())?;
                let fits = out
                    .len()
                    .checked_add(key.len())
                    .and_then(|len| len.checked_add(32))
                    .is_some_and(|len| len <= MAX_SIDECAR_BYTES);
                if !fits {
                    return None;
                }
                out.extend_from_slice(key);
                out.extend_from_slice(digest.as_bytes());
            }
        }
    }
    (out.len() <= MAX_SIDECAR_BYTES).then_some(out)
}

/// Decode a sidecar that [`encode_sidecar`] wrote. `None` for any other input.
///
/// Each count must fit in the remaining bytes at the smallest encoded size of its
/// items, so a crafted count cannot make a large allocation.
fn decode_sidecar(bytes: &[u8]) -> Option<Vec<Vec<DomainKeys>>> {
    /// Smallest encoded checkpoint: its domain count.
    const MIN_CHECKPOINT: usize = 4;
    /// Smallest encoded domain: its index and its key count.
    const MIN_DOMAIN: usize = 5;
    /// Smallest encoded key: its length and its digest.
    const MIN_KEY: usize = 36;
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, len: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(len)?;
            self.0 = rest;
            Some(head)
        }
        /// A count of items of at least `min_item` bytes each.
        fn count(&mut self, min_item: usize) -> Option<usize> {
            let bytes: [u8; 4] = self.take(4)?.try_into().ok()?;
            let count = usize::try_from(u32::from_le_bytes(bytes)).ok()?;
            (count <= self.0.len() / min_item.max(1)).then_some(count)
        }
    }
    if bytes.len() > MAX_SIDECAR_BYTES {
        return None;
    }
    let mut reader = Reader(bytes.strip_prefix(SIDECAR_MAGIC)?);
    let checkpoints = reader.count(MIN_CHECKPOINT)?;
    let mut out = Vec::with_capacity(checkpoints);
    for _ in 0..checkpoints {
        let domains = reader.count(MIN_DOMAIN)?;
        if domains > DOMAINS.len() {
            return None;
        }
        let mut lists = Vec::with_capacity(domains);
        for _ in 0..domains {
            let index = usize::from(*reader.take(1)?.first()?);
            let domain = *DOMAINS.get(index)?;
            let count = reader.count(MIN_KEY)?;
            let mut keys = Vec::with_capacity(count);
            for _ in 0..count {
                let len = reader.count(1)?;
                let key = BString::from(reader.take(len)?);
                let digest: [u8; 32] = reader.take(32)?.try_into().ok()?;
                keys.push((key, JournalDigest::from_bytes(digest)));
            }
            lists.push(DomainKeys::new(domain, keys));
        }
        out.push(lists);
    }
    reader.0.is_empty().then_some(out)
}

/// Read the setup key sidecar. `None` when it is missing, too large, or not valid.
fn read_sidecar(host: &dyn Host, path: &Path) -> Option<Vec<Vec<DomainKeys>>> {
    let metadata = host.metadata(path, Follow::No).ok()?;
    if metadata.kind != FileKind::File || metadata.len > MAX_SIDECAR_BYTES as u64 {
        return None;
    }
    let bytes = host
        .read(
            path,
            wefti_host::ReadRange::All {
                limit: MAX_SIDECAR_BYTES as u64,
            },
        )
        .ok()?;
    decode_sidecar(&bytes)
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;

mod binary_codec {
    use super::*;
    use crate::journal::ReplayCodecError::Payload;
    use crate::journal::binary::{Reader, Result, Wire, Writer, wire_enum, wire_struct};

    wire_enum!(CheckpointKind { 0 => Full, 1 => Delta });
    wire_struct!(Checkpoint { kind, domains });

    impl Wire for SetupRecord {
        fn write<'a>(&'a self, out: &mut Writer<'a>) -> Result<()> {
            if self.checkpoints.len() != self.determined.len()
                || self.env.iter().any(|(name, _)| name.len() > MAX_ENV_NAME)
            {
                return Err(Payload);
            }
            self.inputs.write(out)?;
            out.list(&self.cache, MAX_LEDGER)?;
            self.checkpoints.write(out)?;
            self.determined.write(out)?;
            out.list(&self.env, MAX_LEDGER)?;
            self.sources.write(out)?;
            self.edits.write(out)?;
            out.list(&self.cache_final, MAX_LEDGER)
        }

        fn read(input: &mut Reader<'_>) -> Result<Self> {
            let record = Self {
                inputs: Wire::read(input)?,
                cache: input.list(MAX_LEDGER)?,
                checkpoints: Wire::read(input)?,
                determined: Wire::read(input)?,
                env: input.list(MAX_LEDGER)?,
                sources: Wire::read(input)?,
                edits: Wire::read(input)?,
                cache_final: input.list(MAX_LEDGER)?,
            };
            if record.checkpoints.len() != record.determined.len()
                || record.env.iter().any(|(name, _)| name.len() > MAX_ENV_NAME)
            {
                return Err(Payload);
            }
            Ok(record)
        }
    }
}

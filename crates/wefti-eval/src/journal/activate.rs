//! Record and replay listfiles with fully classified commands.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use sha2::{Digest as _, Sha256};
use wefti_base::{BString, Limits};
use wefti_expr::ExpandedArg;
use wefti_host::{FileKind, Follow, Host, Metadata, Stream, path};
use wefti_model::{DirId, ProjectModel};
use wefti_syntax::{ArgKind, Argument};

use super::archive::MAX_ARCHIVE_BYTES;
use super::binary::{self, Reader, Wire, Writer};
use super::frame::{MAX_FRAME_BYTES, encoded_size};
use super::generation::GenerationDomainDigests;
use super::host::{HostLog, RecordingHost};
use super::leaf::{LocalState, Usage, Writes};
use super::receipts::ReplayReceipts;
use super::region::RegionPayload;
use super::setup::{SetupRecord, SetupSession, is_engine_ledger_prop};
use super::trace::JournalHasher;
use super::unit::{OpaqueReasonCount, UnitArchive, UnitEngine, UnitReplayStats, explain_summary};
use super::{
    CacheValue, ConfigureSnapshot, EntryContext, JournalDigest, JournalEffect, JournalFileStat,
    JournalInput, JournalStamp, OpaqueReason, PropertyOrigin, RegionKey, RegionKind, RegionRecord,
    RegionState, StateLookup, VariableScope, VerifiedRegion, file_digest, verify_configure,
    verify_region,
};
use crate::code::Code;
use crate::interp::BodyMode;
use crate::{CmdResult, Flow, HermeticMode, Interp, LedgerLevel, RunMode, RunOutcome};

/// Path of the hierarchical replay unit archive, relative to the build tree.
///
/// The caller publishes the bytes of [`Interp::take_replay_unit_archive`] at this
/// path together with the configure manifest, after generation succeeds.
pub const REPLAY_UNIT_ARCHIVE: &str = "CMakeFiles/wefti/units.v2.bin";

/// Base host used to verify journal inputs without a filesystem query cache.
pub struct ReplayHost(pub Arc<dyn Host>);

/// Source of a digest of the running executable that another component computed.
///
/// The configure journal uses this digest instead of reading the executable again.
/// It accepts the digest only when the file identity that the source read before
/// hashing equals the identity at session start and the identity at use.
pub trait ExecutableDigestSource: Send + Sync {
    /// Return the raw SHA-256 digest of `path` and the metadata read before hashing it.
    fn executable_digest(&self, path: &Path) -> Option<([u8; 32], Metadata)>;
}

/// Session data that offers an [`ExecutableDigestSource`] to the configure journal.
pub struct SharedExecutableDigest(pub Arc<dyn ExecutableDigestSource>);

#[derive(Default)]
pub(crate) struct ReplayObservations {
    pub(crate) vars: BTreeSet<BString>,
    pub(crate) cache: BTreeSet<BString>,
    pub(crate) link_check: Option<PropertyOrigin>,
    variable_reads: Option<RefCell<Option<BTreeMap<BString, JournalDigest>>>>,
    cli_reads: RefCell<BTreeSet<BString>>,
    inputs: Vec<JournalInput>,
    opaque: bool,
}

impl ReplayObservations {
    fn record(&mut self, stamp: JournalStamp) {
        if self.inputs.len() < 4096 {
            self.inputs.push(JournalInput::Host(stamp));
        } else {
            self.opaque = true;
        }
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(super) struct Regions {
    root: Option<LocalState>,
    nested: Vec<(RegionRecord, LocalState)>,
    variable_inputs: Vec<Vec<String>>,
    receipts: Vec<JournalDigest>,
    /// Setup inputs and checkpoints. `None` in a manifest without a setup section.
    pub(super) setup: Option<SetupRecord>,
}

#[cfg(test)]
struct LegacyRegions<'a>(&'a Regions);

#[cfg(test)]
impl super::frame::EncodeJson for LegacyRegions<'_> {
    fn encode(
        &self,
        sink: &mut super::frame::JsonSink<'_>,
    ) -> Result<(), super::frame::EncodeError> {
        sink.object(|obj| {
            obj.field("nested", |s| self.0.nested.encode(s))?;
            if !self.0.receipts.is_empty() {
                obj.field("receipts", |s| self.0.receipts.encode(s))?;
            }
            obj.field("root", |s| self.0.root.encode(s))?;
            if let Some(setup) = &self.0.setup {
                obj.field("setup", |s| setup.encode(s))?;
            }
            if !self.0.variable_inputs.is_empty() {
                obj.field("variable_inputs", |s| self.0.variable_inputs.encode(s))?;
            }
            Ok(())
        })
    }
}

impl Wire for Regions {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> binary::Result<()> {
        self.root.write(out)?;
        out.list(&self.nested, MAX_REGIONS)?;
        out.list(&self.variable_inputs, MAX_REGIONS)?;
        self.receipts.write(out)?;
        self.setup.write(out)
    }

    fn read(input: &mut Reader<'_>) -> binary::Result<Self> {
        Ok(Self {
            root: Wire::read(input)?,
            nested: input.list(MAX_REGIONS)?,
            variable_inputs: input.list(MAX_REGIONS)?,
            receipts: Wire::read(input)?,
            setup: Wire::read(input)?,
        })
    }
}

const MAX_REGIONS: usize = 4096;

type Manifest = ConfigureSnapshot<Regions>;

fn decode_and_digest(
    bytes: &[u8],
    digest: impl FnOnce() -> Option<JournalDigest>,
) -> (Option<JournalDigest>, Option<Manifest>) {
    let decode = || Manifest::decode(bytes).ok();
    #[cfg(not(target_arch = "wasm32"))]
    if bytes.len() >= 256 * 1024 && bytes.len() <= Manifest::frame_limit() {
        return std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .name("wefti-replay-decode".into())
                .spawn_scoped(scope, decode);
            let executable = digest();
            let manifest = match worker {
                Ok(worker) => worker.join().ok().flatten(),
                Err(_) => executable.and_then(|_| decode()),
            };
            (executable, manifest)
        });
    }
    let executable = digest();
    (executable, executable.and_then(|_| decode()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StartupExeIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mode: u32,
    mtime_secs: i64,
    mtime_nanos: u32,
    ctime: Option<(i64, u32)>,
    owner: Option<u32>,
}

impl StartupExeIdentity {
    fn from_metadata(meta: &Metadata) -> Option<Self> {
        if meta.kind != FileKind::File {
            return None;
        }
        Some(Self {
            dev: meta.dev,
            ino: meta.ino,
            len: meta.len,
            mode: meta.mode,
            mtime_secs: meta.mtime.secs,
            mtime_nanos: meta.mtime.nanos,
            ctime: meta.ctime.map(|t| (t.secs, t.nanos)),
            owner: meta.owner,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ExeMemoKey {
    path: PathBuf,
    dev: u64,
    ino: u64,
    len: u64,
    mode: u32,
    mtime_secs: i64,
    mtime_nanos: u32,
    ctime_secs: i64,
    ctime_nanos: u32,
    owner: u32,
}

impl ExeMemoKey {
    /// Admit an executable into the cross-session digest memo only under the same
    /// strict immutability rules as `TraceMemo`: regular file, non-zero inode,
    /// sub-second `ctime` older than one second, non-root caller, and not owned or
    /// writable by the current user.
    fn from_immutable(host: &dyn Host, path: &Path, meta: &Metadata) -> Option<Self> {
        if meta.kind != FileKind::File || meta.ino == 0 {
            return None;
        }
        let ctime = meta.ctime?;
        if ctime.nanos == 0 {
            return None;
        }
        let now = host.now();
        if ctime.secs >= now.secs.saturating_sub(1) {
            return None;
        }
        let uid = host.effective_uid()?;
        if uid == 0 {
            return None;
        }
        let owner = meta.owner?;
        if owner == uid || (meta.mode & 0o022) != 0 {
            return None;
        }
        Some(Self {
            path: path.to_path_buf(),
            dev: meta.dev,
            ino: meta.ino,
            len: meta.len,
            mode: meta.mode,
            mtime_secs: meta.mtime.secs,
            mtime_nanos: meta.mtime.nanos,
            ctime_secs: ctime.secs,
            ctime_nanos: ctime.nanos,
            owner,
        })
    }
}

fn exe_digest_cache() -> &'static Mutex<BTreeMap<ExeMemoKey, JournalDigest>> {
    static CACHE: OnceLock<Mutex<BTreeMap<ExeMemoKey, JournalDigest>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn capture_startup_exe(host: &dyn Host, path: &Path) -> Option<StartupExeIdentity> {
    let before = host.metadata_fresh(path, Follow::Yes).ok()?;
    let before_id = StartupExeIdentity::from_metadata(&before)?;
    match host.open_read_with_metadata(path) {
        Ok((_, Some(opened))) => {
            let opened_id = StartupExeIdentity::from_metadata(&opened)?;
            (opened_id == before_id).then_some(opened_id)
        }
        Ok((_, None)) => Some(before_id),
        Err(error) if error.kind == ErrorKind::Unsupported => Some(before_id),
        Err(_) => None,
    }
}

pub(super) fn executable_digest(host: &dyn Host, path: &Path) -> Option<JournalDigest> {
    executable_digest_pinned(host, path, None)
}

/// The compile-time build identity of the running engine, when `path` names the
/// running executable.
///
/// The native CLI registers the identity at startup
/// ([`wefti_base::build_id::build_identity`]). Then no journal reads or hashes the
/// executable. Without a registered identity (for example in `PureHost` tests), or
/// for another path, return `None`: the caller hashes the file.
fn identity_digest(host: &dyn Host, path: &Path) -> Option<JournalDigest> {
    let identity = wefti_base::build_id::build_identity()?;
    let current = host.current_exe().ok()?;
    let same = current == path
        || host
            .canonicalize(&current)
            .ok()
            .zip(host.canonicalize(path).ok())
            .is_some_and(|(current, path)| current == path);
    same.then(|| JournalDigest::from_bytes(identity))
}

fn executable_digest_pinned(
    host: &dyn Host,
    path: &Path,
    expected: Option<&StartupExeIdentity>,
) -> Option<JournalDigest> {
    if let Some(identity) = identity_digest(host, path) {
        return Some(identity);
    }
    let before = host.metadata_fresh(path, Follow::Yes).ok()?;
    let before_id = StartupExeIdentity::from_metadata(&before)?;
    if expected.is_some_and(|exp| *exp != before_id) {
        return None;
    }
    if before.len > Limits::default().max_file_read {
        return None;
    }
    let (mut reader, opened) = match host.open_read_with_metadata(path) {
        Ok((reader, Some(opened))) => (reader, opened),
        Ok((_, None)) => {
            let digest = file_digest(host, path).ok()?;
            let after = host.metadata_fresh(path, Follow::Yes).ok()?;
            return (StartupExeIdentity::from_metadata(&after).as_ref() == Some(&before_id))
                .then_some(digest);
        }
        Err(error) if error.kind == ErrorKind::Unsupported => {
            let digest = file_digest(host, path).ok()?;
            let after = host.metadata_fresh(path, Follow::Yes).ok()?;
            return (StartupExeIdentity::from_metadata(&after).as_ref() == Some(&before_id))
                .then_some(digest);
        }
        Err(_) => return None,
    };
    let opened_id = StartupExeIdentity::from_metadata(&opened)?;
    if opened_id != before_id {
        return None;
    }
    let memo_key = ExeMemoKey::from_immutable(host, path, &opened);
    if let Some(key) = &memo_key
        && let Some(cached) = exe_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied()
    {
        return Some(cached);
    }
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        total = total.checked_add(n as u64)?;
        if total > opened.len {
            return None;
        }
        hasher.update(buf.get(..n)?);
    }
    drop(reader);
    let after = host.metadata_fresh(path, Follow::Yes).ok()?;
    if total != opened.len || StartupExeIdentity::from_metadata(&after) != Some(opened_id) {
        return None;
    }
    let digest = JournalDigest::from_bytes(hasher.finalize().into());
    if let Some(key) = memo_key {
        let mut cache = exe_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, digest);
    }
    Some(digest)
}

/// The key of the configure region of `source` and `build`, with absolute paths.
fn root_key(interp: &Interp, source: &Path, build: &Path) -> RegionKey {
    let absolute = |p: &Path| {
        path::to_native(&crate::util::collapse_full_path(
            &path::from_native_cmake(p),
            &path::from_native_cmake(&interp.config.cwd),
        ))
    };
    RegionKey {
        source_dir: absolute(source),
        binary_dir: absolute(build),
        kind: RegionKind::Configure,
    }
}

/// The session option digest of a configure of `source` and `build`.
pub(super) fn session_options(interp: &Interp, source: &Path, build: &Path) -> JournalDigest {
    options_hasher(interp, &root_key(interp, source, build)).finish()
}

/// Start the session option digest: the interpreter configuration that every replay
/// record depends on.
fn options_hasher(interp: &Interp, root: &RegionKey) -> JournalHasher {
    let mut h = JournalHasher::new(b"session-options");
    for p in [
        &interp.config.cmake_root,
        &interp.config.cmake_command,
        &interp.config.cwd,
        &root.source_dir,
        &root.binary_dir,
    ] {
        h.field(1, p.as_os_str().as_encoded_bytes());
    }
    for arg in &interp.config.script_args {
        h.field(2, arg);
    }
    for def in &interp.config.defines {
        h.field(3, &def.name);
        h.field(4, def.ty.map_or("", |ty| ty.as_str()).as_bytes());
        h.field(5, &def.value);
    }
    let limits = &interp.config.limits;
    h.u32(6, limits.max_recursion);
    h.u32(7, limits.max_recursion_ceiling);
    h.usize(8, limits.max_value_bytes);
    h.u64(9, limits.max_file_read);
    h.u64(10, limits.regex_steps);
    match limits.wall_budget {
        None => h.u8(11, 0),
        Some(dur) => {
            h.u8(11, 1);
            h.u64(12, dur.as_secs());
            h.u32(13, dur.subsec_nanos());
        }
    }
    h.usize(14, limits.max_command_arguments);
    h.usize(15, limits.max_command_argument_bytes);
    h.usize(16, limits.max_cache_bytes);
    h.usize(17, limits.max_live_variable_bytes);
    h.diag_state(18, &interp.config.diag.initial_state);
    h.bool(19, interp.config.diag.sarif);
    h
}

pub(crate) struct ReplaySession {
    host: Arc<dyn Host>,
    program: PathBuf,
    executable: Option<JournalDigest>,
    startup_exe: Option<StartupExeIdentity>,
    shared_executable: Option<Arc<SharedExecutableDigest>>,
    options: JournalDigest,
    root: RegionKey,
    source: Option<(BString, JournalDigest)>,
    previous: Option<Manifest>,
    nested_index: HashMap<RegionKey, Vec<usize>, crate::util::FxBuildHasher>,
    variable_indices: Vec<Option<usize>>,
    variable_input_index: HashMap<Vec<String>, usize, crate::util::FxBuildHasher>,
    pending: Regions,
    receipts: Option<Arc<ReplayReceipts>>,
    root_record: Option<RegionRecord>,
    bytes_left: usize,
}

struct ReplayPlan {
    writes: Writes,
    key: RegionKey,
    context: EntryContext,
    source: PathBuf,
    digest: JournalDigest,
    tools: Vec<PathBuf>,
}

pub(crate) type ForeachSaved = Option<crate::Binding>;

#[derive(Default)]
pub(crate) struct ReplayState {
    session: Option<ReplaySession>,
    pub(crate) hits: u64,
    pub(crate) replayed_listfiles: BTreeSet<PathBuf>,
    pub(crate) executed_listfiles: Option<BTreeSet<PathBuf>>,
    pub(crate) listfile_digests: Option<BTreeMap<BString, JournalDigest>>,
    pub(crate) observations: Option<ReplayObservations>,
    pub(crate) setup: Option<SetupSession>,
    setup_miss: Option<String>,
    setup_miss_key: Option<String>,
    setup_sources: Vec<PathBuf>,
    /// Measured configure (`WEFTI_MEASURE_REPLAY=1`): keep setup key lists.
    measure: bool,
    /// The encoded setup key sidecar of the last incremental configure, when it
    /// gave a manifest. See [`Interp::take_replay_setup_keys`].
    setup_keys: Option<Vec<u8>>,
    /// The hierarchical replay unit engine while an incremental configure runs.
    pub(crate) units: Option<Box<UnitEngine>>,
    /// Unit counters of the last incremental configure.
    pub(crate) unit_stats: UnitReplayStats,
    /// `WEFTI_REPLAY_SHADOW` mismatches of the last incremental configure.
    pub(crate) shadow_failures: Vec<String>,
    /// Shadow mode override. `None` reads `WEFTI_REPLAY_SHADOW`.
    pub(crate) shadow: Option<bool>,
    /// Opaque reason counting override. `None` reads `WEFTI_REPLAY_EXPLAIN`.
    pub(crate) explain: Option<bool>,
    /// Opaque units by reason of the last incremental configure
    /// (`WEFTI_REPLAY_EXPLAIN=1`).
    pub(crate) opaque_reasons: Vec<OpaqueReasonCount>,
    /// `true` when the caller enabled unit replay for each incremental configure.
    unit_enabled: bool,
    /// Unit archive that the caller gave for the next incremental configure.
    unit_input: Option<Vec<u8>>,
    /// Unit archive of the last incremental configure, when it gave a manifest.
    unit_output: Option<Vec<u8>>,
    /// Generation digests in the unit archive of the previous configure.
    pub(crate) previous_generation: Option<GenerationDomainDigests>,
    /// `true` when the last incremental configure succeeded with a unit archive.
    pub(crate) generation_ready: bool,
    /// Digest of the running executable, known after an incremental configure
    /// that gave a manifest.
    pub(crate) executable: Option<JournalDigest>,
    /// Base host of the last incremental configure (no query cache, no recording).
    base_host: Option<Arc<dyn Host>>,
    /// The no-op record (R0) of the incremental configure.
    pub(crate) noop: super::noop::NoopState,
}

impl ReplayState {
    /// The base host of the last incremental configure.
    pub(crate) fn base_host(&self) -> Option<Arc<dyn Host>> {
        self.base_host.clone()
    }

    /// The setup miss of the last incremental configure.
    pub(crate) fn setup_miss_reason(&self) -> Option<&str> {
        self.setup_miss.as_deref()
    }
}

impl ReplaySession {
    fn start(
        interp: &Interp,
        source: &Path,
        build: &Path,
        preloads: &[PathBuf],
        cached: Option<&[u8]>,
    ) -> Option<(Self, SetupSession)> {
        if !interp.can_replay() {
            return None;
        }
        let host = interp
            .session_data::<ReplayHost>()
            .map_or(&interp.config.host, |h| &h.0)
            .clone();
        let program = host.current_exe().ok()?;
        let (executable, startup_exe, previous) = if let Some(bytes) = cached {
            let (executable, previous) =
                decode_and_digest(bytes, || executable_digest(host.as_ref(), &program));
            (Some(executable?), None, previous)
        } else if let Some(identity) = identity_digest(host.as_ref(), &program) {
            (Some(identity), None, None)
        } else {
            let startup = capture_startup_exe(host.as_ref(), &program);
            (None, startup, None)
        };
        let root = root_key(interp, source, build);
        let h = options_hasher(interp, &root);
        let previous = previous.filter(|s| {
            s.region.key == root
                && s.model.nested.len() <= MAX_REGIONS
                && s.model.variable_inputs.len() <= MAX_REGIONS
        });
        let receipts = interp.session_data::<Arc<ReplayReceipts>>().cloned();
        let shared_executable = interp
            .session_data::<Arc<SharedExecutableDigest>>()
            .cloned();
        if let Some(receipts) = &receipts {
            let recorded = previous
                .as_ref()
                .filter(|frame| Some(frame.region.context.wefti) == executable)
                .map_or(&[][..], |frame| frame.model.receipts.as_slice());
            receipts.restore(recorded);
        }
        let mut nested_index: HashMap<RegionKey, Vec<usize>, crate::util::FxBuildHasher> =
            HashMap::default();
        if let Some(snapshot) = &previous {
            nested_index.reserve(snapshot.model.nested.len());
            for (index, (record, _)) in snapshot.model.nested.iter().enumerate() {
                nested_index
                    .entry(record.key.clone())
                    .or_default()
                    .push(index);
            }
        }
        let variable_indices = vec![
            None;
            previous
                .as_ref()
                .map_or(0, |s| s.model.variable_inputs.len())
        ];
        let options = h.finish();
        let setup = SetupSession::start(
            interp,
            Arc::clone(&host),
            options,
            preloads,
            previous.as_ref().map(|frame| frame.model.setup.clone()),
            interp.replay.measure.then_some(root.binary_dir.as_path()),
        );
        Some((
            Self {
                host,
                program,
                executable,
                startup_exe,
                shared_executable,
                options,
                root,
                previous,
                nested_index,
                variable_indices,
                variable_input_index: HashMap::default(),
                source: None,
                pending: Regions::default(),
                receipts,
                root_record: None,
                bytes_left: MAX_FRAME_BYTES - 4096,
            },
            setup,
        ))
    }

    fn keep(&mut self, record: RegionRecord, state: LocalState) {
        let Some(size) = encoded_size(&(&record, &state), self.bytes_left) else {
            return;
        };
        if record.key.kind == RegionKind::Configure {
            self.root_record = Some(record);
            self.pending.root = Some(state);
        } else if self.pending.nested.len() < MAX_REGIONS {
            self.pending.nested.push((record, state));
        } else {
            return;
        }
        self.bytes_left = self.bytes_left.saturating_sub(size + 1);
    }

    fn intern_variables(&mut self, variables: Vec<String>) -> Option<usize> {
        if let Some(&index) = self.variable_input_index.get(&variables) {
            return Some(index);
        }
        let size = encoded_size(&variables, self.bytes_left)?;
        let index = self.pending.variable_inputs.len();
        self.variable_input_index.insert(variables.clone(), index);
        self.pending.variable_inputs.push(variables);
        self.bytes_left = self.bytes_left.saturating_sub(size + 1);
        Some(index)
    }

    fn retain_variable_inputs(&mut self, previous: usize) -> Option<usize> {
        if let Some(index) = self.variable_indices.get(previous).copied().flatten() {
            return Some(index);
        }
        let variables = self
            .previous
            .as_ref()?
            .model
            .variable_inputs
            .get(previous)?
            .clone();
        let index = self.intern_variables(variables)?;
        *self.variable_indices.get_mut(previous)? = Some(index);
        Some(index)
    }

    /// Return the shared executable digest when it describes the startup executable.
    fn shared_executable_digest(&self, expected: &StartupExeIdentity) -> Option<JournalDigest> {
        let (bytes, hashed) = self
            .shared_executable
            .as_ref()?
            .0
            .executable_digest(&self.program)?;
        if StartupExeIdentity::from_metadata(&hashed).as_ref() != Some(expected) {
            return None;
        }
        let current = self.host.metadata_fresh(&self.program, Follow::Yes).ok()?;
        (StartupExeIdentity::from_metadata(&current).as_ref() == Some(expected))
            .then(|| JournalDigest::from_bytes(bytes))
    }

    /// The digest of the running executable that the records use.
    fn final_executable(&self) -> Option<JournalDigest> {
        if let Some(digest) = self.executable {
            return Some(digest);
        }
        let expected = self.startup_exe.as_ref()?;
        self.shared_executable_digest(expected)
            .or_else(|| executable_digest_pinned(self.host.as_ref(), &self.program, Some(expected)))
    }

    /// Encode the manifest, if the configure has a record to keep. With `units`, also
    /// return the executable digest that the unit records use, also without a
    /// manifest. Without `units`, hash the executable only for a manifest.
    fn finish(
        self,
        setup: Option<SetupRecord>,
        units: bool,
    ) -> (Option<Vec<u8>>, Option<JournalDigest>) {
        if !units {
            return (self.encode(setup, None), None);
        }
        let Some(executable) = self.final_executable() else {
            return (None, None);
        };
        (self.encode(setup, Some(executable)), Some(executable))
    }

    /// Encode the manifest. Compute the executable digest after the checks when
    /// `executable` is `None`.
    fn encode(
        mut self,
        setup: Option<SetupRecord>,
        executable: Option<JournalDigest>,
    ) -> Option<Vec<u8>> {
        let setup = setup?;
        let size = encoded_size(&setup, self.bytes_left)?;
        self.bytes_left = self.bytes_left.saturating_sub(size + 16);
        self.pending.setup = Some(setup);
        let confirmed = self
            .receipts
            .as_ref()
            .map_or_else(Vec::new, |session| session.saved());
        if encoded_size(&confirmed, self.bytes_left).is_some() {
            self.pending.receipts = confirmed;
        }
        if self.root_record.is_none()
            && self.pending.nested.is_empty()
            && self.pending.receipts.is_empty()
        {
            return None;
        }
        let executable = match executable {
            Some(digest) => digest,
            None => self.final_executable()?,
        };
        if let Some(root) = &mut self.root_record {
            root.context.wefti = executable;
        }
        for (record, _) in &mut self.pending.nested {
            record.context.wefti = executable;
        }
        let region = self.root_record.unwrap_or_else(|| {
            let mut opaque = RegionState::default();
            opaque.mark_opaque(OpaqueReason::UnclassifiedCommand);
            opaque.finish(
                self.root,
                EntryContext {
                    wefti: executable,
                    policies: self.options,
                    diag: self.options,
                    flags: self.options,
                    log_level: 0,
                },
            )
        });
        Manifest::from_region(region, self.pending).encode().ok()
    }
}

impl Interp {
    /// Configure a project. Reuse verified regions from a previous successful run.
    /// The caller can publish the returned frame after generation succeeds.
    pub fn configure_incremental(
        &mut self,
        source: &Path,
        build: &Path,
        preloads: &[PathBuf],
        cached: Option<&[u8]>,
    ) -> (RunOutcome, Option<Vec<u8>>) {
        self.replay.hits = 0;
        self.replay.replayed_listfiles.clear();
        self.replay.setup_miss = None;
        self.replay.setup_miss_key = None;
        self.replay.setup_sources.clear();
        self.replay.setup_keys = None;
        self.replay.unit_stats = UnitReplayStats::default();
        self.replay.shadow_failures.clear();
        self.replay.opaque_reasons.clear();
        self.replay.unit_output = None;
        self.replay.previous_generation = None;
        self.replay.generation_ready = false;
        self.replay.executable = None;
        self.replay.base_host = None;
        let unit_input = self.replay.unit_input.take();
        self.begin_noop(source, build);
        let started = ReplaySession::start(self, source, build, preloads, cached);
        let (session, setup) = started.map_or((None, None), |(session, setup)| {
            (Some(session), Some(setup))
        });
        let saved_host = session
            .as_ref()
            .and_then(|session| self.start_units(session, unit_input));
        self.replay.session = session;
        self.replay.setup = setup;
        let result = self.run_configure(source, build, preloads);
        if let Some(host) = saved_host {
            self.config.host = host;
        }
        let units = self.replay.units.take();
        let units_on = units.is_some();
        if let Some(units) = &units {
            self.replay.unit_stats = units.stats();
            self.replay.shadow_failures = units.shadow_failures().to_vec();
            if let Some(reasons) = units.opaque_reasons() {
                let summary = explain_summary(&self.replay.unit_stats, &reasons);
                self.config
                    .host
                    .write_out(Stream::Stderr, summary.as_bytes());
                self.replay.opaque_reasons = reasons;
            }
        }
        // A setup span that did not end (for example after a fatal error) leaves its
        // watches armed. No checkpoint needs them any more.
        let _ = self.project.disarm();
        let _ = self.scripted.disarm();
        let session = self.replay.session.take();
        let setup = self.replay.setup.take();
        let mut keys = None;
        if let Some(setup) = &setup {
            self.replay.setup_miss = setup.miss().map(str::to_owned);
            self.replay.setup_miss_key = setup.miss_key().map(str::to_owned);
            let _span = self.start_eval_phase(crate::EvalPhase::JournalEncode);
            keys = setup.encoded_keys();
        }
        let record = setup.and_then(|setup| setup.finish(&self.project.cache));
        let setup_env: Vec<Vec<u8>> = record
            .as_ref()
            .map(|record| record.env.iter().map(|(name, _)| name.clone()).collect())
            .unwrap_or_default();
        let noop_ok = result.exit_code == 0 && self.can_replay();
        if let Some(record) = &record {
            self.replay.setup_sources = record
                .sources
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
        }
        let (bytes, executable) = match session {
            Some(session)
                if result.exit_code == 0
                    && self.can_replay()
                    && self.replay.shadow_failures.is_empty() =>
            {
                let _span = self.start_eval_phase(crate::EvalPhase::JournalEncode);
                session.finish(record, units_on)
            }
            _ => (None, None),
        };
        self.replay.executable = executable;
        let mut generation = None;
        if let (Some(units), Some(executable)) = (units, executable) {
            let digests = self.compute_generation_digests();
            generation = Some(digests.clone());
            let _span = self.start_eval_phase(crate::EvalPhase::JournalEncode);
            self.replay.unit_output = units.finish(Some(digests), executable);
            self.replay.generation_ready = self.replay.unit_output.is_some();
        }
        self.finish_noop(noop_ok, executable, &setup_env, generation);
        if bytes.is_some() {
            self.replay.setup_keys = keys;
        }
        (result, bytes)
    }

    /// Start the unit engine for an incremental configure, and install the recording
    /// host. Return the host to restore after the configure.
    ///
    /// Unit replay is on only when the caller enabled it
    /// ([`Self::set_unit_replay_enabled`]), gave an archive
    /// ([`Self::set_replay_unit_archive`]), or asked for shadow mode or for the opaque
    /// reason summary, or when the build tree has an archive. Otherwise return `None`: the configure then does no unit
    /// work at all.
    fn start_units(
        &mut self,
        session: &ReplaySession,
        unit_input: Option<Vec<u8>>,
    ) -> Option<Arc<dyn Host>> {
        let base = Arc::clone(&session.host);
        let shadow = self.replay.shadow.unwrap_or_else(|| {
            base.env_get(b"WEFTI_REPLAY_SHADOW")
                .is_some_and(|value| value.as_slice() == b"1")
        });
        let explain = self.replay.explain.unwrap_or_else(|| {
            base.env_get(b"WEFTI_REPLAY_EXPLAIN")
                .is_some_and(|value| value.as_slice() == b"1")
        });
        let requested = self.replay.unit_enabled
            || unit_input.is_some()
            || shadow
            || explain
            || self.replay.noop.key.is_some();
        let bytes = unit_input.or_else(|| {
            let file = session.root.binary_dir.join(REPLAY_UNIT_ARCHIVE);
            let limit = MAX_ARCHIVE_BYTES as u64;
            base.read(&file, wefti_host::ReadRange::All { limit }).ok()
        });
        if !requested && bytes.is_none() {
            return None;
        }
        let previous = bytes.and_then(|bytes| UnitArchive::decode(&bytes).ok());
        // The entry context of each record holds the executable digest. Without a
        // manifest, the session has no digest yet, so compute it for the archive.
        let executable = match (&previous, session.executable) {
            (Some(_), None) => session.final_executable(),
            (_, executable) => executable,
        };
        // Allowlisted commands resolve relative paths against the initial working
        // directory, which no host stamp verifies.
        let mut options = JournalHasher::new(b"unit-options");
        options.field(1, session.options.as_bytes());
        options.field(2, base.initial_cwd().as_os_str().as_encoded_bytes());
        let log = Arc::new(HostLog::default());
        self.attach_noop(&log);
        let mut engine = UnitEngine::new(
            Arc::clone(&base),
            Arc::clone(&log),
            previous,
            options.finish(),
            executable,
            shadow,
        );
        if explain {
            engine.explain();
        }
        self.replay.previous_generation = engine.previous_generation().cloned();
        self.replay.base_host = Some(base);
        self.replay.units = Some(Box::new(engine));
        let inner = Arc::clone(&self.config.host);
        Some(std::mem::replace(
            &mut self.config.host,
            Arc::new(RecordingHost { inner, log }),
        ))
    }

    /// Turn hierarchical unit replay on or off for each later incremental configure.
    /// When it is off, a configure still uses unit replay if the caller gives an
    /// archive, shadow mode is on, or the build tree has an archive.
    pub fn set_unit_replay_enabled(&mut self, enabled: bool) {
        self.replay.unit_enabled = enabled;
    }

    /// Give the unit archive of the previous configure (the bytes at
    /// [`REPLAY_UNIT_ARCHIVE`]) to the next incremental configure. Without it, the
    /// configure reads the archive from the build tree.
    pub fn set_replay_unit_archive(&mut self, bytes: Option<Vec<u8>>) {
        self.replay.unit_input = bytes;
    }

    /// Take the encoded unit archive of the last incremental configure. `Some` only
    /// when the configure succeeded and replay was possible, also without a manifest.
    /// After generation succeeds, the caller publishes the bytes to
    /// [`REPLAY_UNIT_ARCHIVE`] in the same step as the manifest, and removes the old
    /// archive when it has no new one.
    pub fn take_replay_unit_archive(&mut self) -> Option<Vec<u8>> {
        self.replay.unit_output.take()
    }

    /// Take the encoded setup key sidecar of the last incremental configure. `Some`
    /// only for a measured configure ([`Self::set_replay_measure`]) that returned a
    /// manifest. The caller publishes the bytes to
    /// `CMakeFiles/wefti/setup-keys.v1.bin` together with that manifest, and removes
    /// the old sidecar when it publishes a manifest without one, so the sidecar
    /// always describes the published manifest.
    pub fn take_replay_setup_keys(&mut self) -> Option<Vec<u8>> {
        self.replay.setup_keys.take()
    }

    /// The reason that the last incremental configure used no recorded listfile
    /// because of setup, for example `input file:toolchain` or
    /// `checkpoint 0 variables`. `None` when setup allowed replay.
    #[must_use]
    pub fn replay_setup_miss(&self) -> Option<&str> {
        self.replay.setup_miss.as_deref()
    }

    /// The first setup key that differs at the checkpoint miss of the last
    /// incremental configure, as `<key> <added|removed|changed>`. Only a measured
    /// configure ([`Self::set_replay_measure`]) with the key sidecar of an earlier
    /// measured configure names a key.
    #[must_use]
    pub fn replay_setup_miss_key(&self) -> Option<&str> {
        self.replay.setup_miss_key.as_deref()
    }

    /// Measure configure replay (`WEFTI_MEASURE_REPLAY=1`). Each incremental
    /// configure then reads and writes the setup key sidecar
    /// `CMakeFiles/wefti/setup-keys.v1.bin` in the build tree, so that a checkpoint
    /// miss can name the first key that differs.
    pub fn set_replay_measure(&mut self, measure: bool) {
        self.replay.measure = measure;
    }

    /// The setup files of the last incremental configure: preload scripts and the
    /// files that the setup inputs name.
    #[must_use]
    pub fn replay_setup_sources(&self) -> &[PathBuf] {
        &self.replay.setup_sources
    }

    /// Number of listfile bodies restored by the last incremental configure.
    #[must_use]
    pub fn replay_hits(&self) -> u64 {
        self.replay.hits
    }

    /// Absolute paths of the listfiles restored by the last incremental configure.
    #[must_use]
    pub fn replayed_listfiles(&self) -> &std::collections::BTreeSet<PathBuf> {
        &self.replay.replayed_listfiles
    }

    /// Start a new record of listfile bodies that enter the evaluator.
    pub fn track_executed_listfiles(&mut self) {
        self.replay.executed_listfiles = Some(Default::default());
    }

    /// Return the recorded paths, or an empty iterator when tracking is off.
    pub fn executed_listfiles(&self) -> impl Iterator<Item = &Path> {
        self.replay
            .executed_listfiles
            .iter()
            .flatten()
            .map(PathBuf::as_path)
    }

    /// Keep the journal's listfile content digests for the configure receipt.
    pub fn track_listfile_digests(&mut self) {
        self.replay.listfile_digests = Some(BTreeMap::new());
    }

    /// Return the content digests recorded during live and replayed evaluation.
    pub fn listfile_digests(&self) -> Option<&BTreeMap<BString, JournalDigest>> {
        self.replay.listfile_digests.as_ref()
    }

    /// Return the project and listfile digests for the configure receipt.
    pub fn receipt_inputs(&self) -> (&ProjectModel, Option<&BTreeMap<BString, JournalDigest>>) {
        (&self.project, self.listfile_digests())
    }

    pub(super) fn can_replay(&self) -> bool {
        self.config.mode == RunMode::Configure
            && !self.fatal
            && self.exit_override.is_none()
            && !self.engine.error_occurred()
            && self.stop_reason.is_none()
            && self.var_ledger.is_none()
            && self.project.prop_ledger().is_none()
            && matches!(self.config.services.provenance, LedgerLevel::Off)
            && !self.config.services.collect_annotations
            && !self.trace_enabled()
            && self.trace_stack.is_empty()
            && self.config.services.step_budget.is_none()
            && self.config.services.cancel.is_none()
            && self.config.limits.wall_budget.is_none()
            && self.config.services.speed.hermetic == HermeticMode::Off
            && !self.has_command_observers()
            && self.branches.is_none()
    }

    pub(crate) fn note_replay_source(&mut self, abs: &[u8], text: &crate::code::SourceText) {
        self.replay.noop.note_parse(abs);
        if let Some(digests) = &mut self.replay.listfile_digests {
            digests.insert(abs.into(), text.digest());
        }
        if let Some(session) = &mut self.replay.session {
            session.source = (text.bytes.len() <= 1024 * 1024).then(|| (abs.into(), text.digest()));
        }
    }

    pub(crate) fn run_listfile_body(
        &mut self,
        code: &Code,
        abs: &[u8],
        directory: bool,
    ) -> CmdResult {
        self.set_noop_kind_context(false);
        if let Some(setup) = &mut self.replay.setup {
            setup.note_region();
        }
        let Some(mut session) = self.replay.session.take() else {
            return self.run_code(code, 0, code.len(), BodyMode::File);
        };
        // The region bookkeeping reads whole scopes. It is not an input of a replay
        // unit: a region hit makes each active unit opaque instead.
        self.pause_units();
        let plan = self.plan_replay(code, abs, directory, &mut session);
        self.resume_units();
        let Some(plan) = plan else {
            self.replay.session = Some(session);
            return self.run_code(code, 0, code.len(), BodyMode::File);
        };

        // Restored backtraces keep the live nodes of the entry call stack, so that
        // replayed and live values on one caller share the File API backtrace nodes.
        let entry = super::region::EntryScope::enter(&self.bt);
        self.pause_units();
        let candidate = self.find_candidate(&session, &plan);
        self.resume_units();
        if candidate.is_some() {
            self.mark_unit_opaque("listfile region replay");
        }
        let hit = if let Some((record, state, checked)) = candidate
            && state.restore(self, &plan.writes)
        {
            self.note_region_stamps(checked.inputs());
            Some(
                checked
                    .replay_into(&mut self.cx())
                    .map_err(|error| crate::CmdError::status(error.to_string()))
                    .map(|()| (record.clone(), state.clone())),
            )
        } else {
            None
        };
        drop(entry);
        let result = if let Some(hit) = hit {
            hit.map(|(record, mut model)| {
                self.replay.hits += 1;
                self.replay.replayed_listfiles.insert(plan.source);
                if let Some((index, digest)) = model.variable_inputs {
                    if let Some(index) = session.retain_variable_inputs(index) {
                        model.variable_inputs = Some((index, digest));
                        session.keep(record, model);
                    }
                } else {
                    session.keep(record, model);
                }
                Flow::Normal
            })
        } else {
            self.record_region(code, &mut session, plan)
        };
        self.replay.session = Some(session);
        result
    }

    fn plan_replay(
        &self,
        code: &Code,
        abs: &[u8],
        directory: bool,
        session: &mut ReplaySession,
    ) -> Option<ReplayPlan> {
        let (_, digest) = session
            .source
            .take()
            .filter(|(path, _)| path.as_slice() == abs)?;
        if !self.can_replay()
            || self.depth > 128
            || self.unwinding_package
            || self.replay.setup.as_ref().is_none_or(SetupSession::blocks)
        {
            return None;
        }
        let mut writes = Writes::classify(self, code)?;
        let source = path::to_native(abs);
        let key = self.replay_key(&source, directory, &session.root);
        writes.record_variable_reads = match key.kind {
            RegionKind::Subdirectory => writes.record_variable_reads,
            RegionKind::Bootstrap { .. } => Writes::bootstrap_variable_reads(code),
            RegionKind::Include { .. } if self.generated_system_file(&source) => {
                Writes::bootstrap_variable_reads(code)
            }
            _ => false,
        };
        let tools = self.replay_tool_paths(&key.kind, &writes)?;
        let context = self.entry_context(session, &writes, digest)?;
        Some(ReplayPlan {
            writes,
            key,
            context,
            source,
            digest,
            tools,
        })
    }

    fn find_candidate<'a>(
        &self,
        session: &'a ReplaySession,
        plan: &ReplayPlan,
    ) -> Option<(&'a RegionRecord, &'a LocalState, VerifiedRegion<'a>)> {
        let ReplayPlan {
            writes,
            key,
            context,
            source,
            digest,
            tools,
        } = plan;
        let valid_record = |record: &RegionRecord| {
            let RegionPayload::Complete { inputs, effects } = &record.payload else {
                return false;
            };
            let Some((JournalInput::Host(JournalStamp::FileHash { path, digest: sum }), rest)) =
                inputs.split_first()
            else {
                return false;
            };
            let Some((tool_inputs, other_inputs)) = rest.split_at_checked(tools.len()) else {
                return false;
            };
            path == source
                && sum == digest
                && tool_inputs.iter().zip(tools).all(|(input, tool)| {
                    matches!(input,
                    JournalInput::Host(JournalStamp::FileHash { path, .. }) if path == tool)
                })
                && other_inputs.iter().all(|input| {
                    matches!(
                        input,
                        JournalInput::Host(
                            JournalStamp::Metadata { .. }
                                | JournalStamp::Missing { .. }
                                | JournalStamp::EnvVar { .. }
                        )
                    )
                })
                && writes.check_effects(effects, self.config.limits.max_value_bytes)
        };
        if self
            .replay
            .setup
            .as_ref()
            .is_none_or(SetupSession::blocks_hits)
        {
            return None;
        }
        let snapshot = session.previous.as_ref()?;
        if key.kind == RegionKind::Configure {
            if !valid_record(&snapshot.region) {
                return None;
            }
            let checked = verify_configure(session.host.as_ref(), snapshot, key, context, |_| {
                StateLookup::Unavailable
            })
            .ok()?;
            Some((
                &snapshot.region,
                checked.model.root.as_ref()?,
                checked.region,
            ))
        } else {
            let candidates = session.nested_index.get(key)?;
            candidates
                .iter()
                .filter_map(|&idx| snapshot.model.nested.get(idx))
                .filter(|(r, _)| r.context == *context && valid_record(r))
                .find_map(|(r, s)| {
                    match s.variable_inputs {
                        Some((index, digest)) if writes.record_variable_reads => {
                            let variables = snapshot.model.variable_inputs.get(index)?;
                            if self.variable_input_digest(variables) != digest {
                                return None;
                            }
                        }
                        None if !writes.record_variable_reads => {}
                        _ => return None,
                    }
                    let checked = verify_region(session.host.as_ref(), r, key, context, |_| {
                        StateLookup::Unavailable
                    })
                    .ok()?;
                    Some((r, s, checked))
                })
        }
    }

    fn record_region(
        &mut self,
        code: &Code,
        session: &mut ReplaySession,
        plan: ReplayPlan,
    ) -> CmdResult {
        let ReplayPlan {
            writes,
            key,
            context,
            source,
            digest,
            tools,
        } = plan;
        let diagnostics = self.engine.diagnostics().len();
        let log_bytes = self.configure_log.len();
        let unread: Vec<_> = if writes.record_variable_reads {
            Vec::new()
        } else {
            self.unread_variables().map(BString::from).collect()
        };
        let install_start = writes
            .installs
            .then(|| (self.project.installs.len(), self.project.targets().count()));
        let sources = self.project.directory_source_mark(self.current_dir_id());
        self.replay.observations = Some(ReplayObservations {
            variable_reads: writes
                .record_variable_reads
                .then(|| RefCell::new(Some(BTreeMap::new()))),
            ..ReplayObservations::default()
        });
        let result = self.run_code(code, 0, code.len(), BodyMode::File);
        // The region bookkeeping after the body is not an input of a replay unit.
        self.pause_units();
        let observations = self.replay.observations.take().unwrap_or_default();
        let used_cli = if writes.record_variable_reads {
            let mut used = observations.cli_reads.into_inner();
            used.extend(observations.vars.iter().cloned());
            used
        } else {
            let still_unread: BTreeSet<_> = self.unread_variables().collect();
            unread
                .into_iter()
                .filter(|name| !still_unread.contains(name.as_slice()))
                .collect()
        };
        if matches!(result, Ok(Flow::Normal))
            && self.can_replay()
            && diagnostics == self.engine.diagnostics().len()
            && log_bytes == self.configure_log.len()
            && !observations.opaque
            && observations
                .vars
                .iter()
                .all(|name| writes.vars.contains_key(name))
            && observations.cache.is_subset(&writes.cache)
            && let Some(mut state) = LocalState::capture(
                self,
                &writes,
                used_cli,
                install_start,
                observations.link_check,
                &sources,
            )
        {
            let mut journal = RegionState::default();
            journal.record_input(JournalInput::Host(JournalStamp::FileHash {
                path: source,
                digest,
            }));
            for tool in tools {
                match file_digest(session.host.as_ref(), &tool) {
                    Ok(digest) => {
                        journal.record_input(JournalInput::Host(JournalStamp::FileHash {
                            path: tool,
                            digest,
                        }))
                    }
                    Err(_) => {
                        journal.mark_opaque(OpaqueReason::ExternalMutation);
                        break;
                    }
                }
            }
            for input in observations.inputs {
                journal.record_input(input);
            }
            for name in &observations.vars {
                journal.record_effect(JournalEffect::SetVar {
                    scope: VariableScope::Current,
                    name: name.to_vec(),
                    value: self.vars.get(name).map(|value| value.to_vec()),
                });
            }
            for name in &observations.cache {
                journal.record_effect(JournalEffect::SetCache {
                    name: name.to_vec(),
                    entry: self.project.cache.get(name).map(CacheValue::from),
                });
            }
            let complete = match observations.variable_reads {
                Some(reads) => reads
                    .into_inner()
                    .and_then(|reads| {
                        let mut digest = JournalHasher::new(b"leaf-variable-inputs");
                        let mut variables = Vec::with_capacity(reads.len());
                        for (name, value) in reads {
                            digest.field(1, &name);
                            digest.field(2, value.as_bytes());
                            variables.push(String::from_utf8(name.to_vec()).ok()?);
                        }
                        let digest = digest.finish();
                        Some((session.intern_variables(variables)?, digest))
                    })
                    .is_some_and(|inputs| {
                        state.variable_inputs = Some(inputs);
                        true
                    }),
                None => !writes.record_variable_reads,
            };
            if complete && matches!(journal, RegionState::Recording(_)) {
                session.keep(journal.finish(key, context), state);
            }
        }
        self.resume_units();
        result
    }

    pub(crate) fn observe_replay_variable(&self, name: &[u8]) {
        if let Some(observations) = &self.replay.observations
            && !observations.vars.contains(name)
            && let Some(reads) = &observations.variable_reads
        {
            let mut reads = reads.borrow_mut();
            if let Some(names) = reads.as_mut()
                && !names.contains_key(name)
            {
                if name.len() > 8192 || names.len() >= 4096 {
                    *reads = None;
                } else {
                    names.insert(name.into(), self.variable_binding_digest(name));
                }
            }
        }
    }

    pub(crate) fn observe_replay_variable_access(&self, name: &[u8]) {
        self.observe_replay_variable(name);
        if let Some(observations) = &self.replay.observations
            && observations
                .variable_reads
                .as_ref()
                .is_some_and(|reads| reads.borrow().is_some())
        {
            let mut cli_reads = observations.cli_reads.borrow_mut();
            if !cli_reads.contains(name) {
                cli_reads.insert(name.into());
            }
        }
    }

    fn variable_input_digest(&self, names: &[String]) -> JournalDigest {
        let mut hash = JournalHasher::new(b"leaf-variable-inputs");
        for name in names {
            let name = name.as_bytes();
            hash.field(1, name);
            hash.field(2, self.variable_binding_digest(name).as_bytes());
        }
        hash.finish()
    }

    fn variable_binding_digest(&self, name: &[u8]) -> JournalDigest {
        use crate::Binding;

        let binding = self.vars.lookup(name);
        let cached = self.project.cache.get(name);
        let missing = |slot: &'static OnceLock<JournalDigest>, tag| {
            *slot.get_or_init(|| {
                let mut hash = JournalHasher::new(b"variable-binding");
                hash.field(tag, b"");
                hash.finish()
            })
        };
        // Most target initializer variables are absent. Reuse their digest
        // while keeping the normal and cache lookup that tracks each read.
        if cached.is_none() {
            static MISSING: OnceLock<JournalDigest> = OnceLock::new();
            static UNSET: OnceLock<JournalDigest> = OnceLock::new();
            match binding {
                Some(Binding::Unset) => return missing(&UNSET, 2),
                None => return missing(&MISSING, 3),
                Some(Binding::Set(_)) => {}
            }
        }
        let mut hash = JournalHasher::new(b"variable-binding");
        match binding {
            Some(Binding::Set(value)) => hash.field(1, value),
            Some(Binding::Unset) => hash.field(2, b""),
            None => hash.field(3, b""),
        }
        if let Some(entry) = cached {
            hash.field(4, &entry.value);
        }
        hash.finish()
    }

    pub(crate) fn observe_replay_env(&mut self, name: &[u8]) {
        let in_setup = self.replay.setup.as_ref().is_some_and(SetupSession::blocks);
        if self.replay.observations.is_none() && !in_setup {
            return;
        }
        let digest = self
            .config
            .host
            .env_get(name)
            .map(|value| JournalDigest::hash(&value));
        if let Some(setup) = &mut self.replay.setup {
            setup.record_env(name, digest);
        }
        if let Some(observed) = &mut self.replay.observations {
            observed.record(JournalStamp::EnvVar {
                name: name.to_vec(),
                digest,
            });
        }
    }

    pub(crate) fn observe_replay_condition(&mut self, args: &[ExpandedArg]) {
        self.set_noop_kind_context(false);
        if self.replay.observations.is_none() {
            return;
        }
        let base = <Self as wefti_expr::CondEnv>::base_dir(self).to_path_buf();
        let host = self.config.host.as_ref();
        let Some(observed) = &mut self.replay.observations else {
            return;
        };
        if args.iter().any(|arg| {
            matches!(
                arg.value.as_slice(),
                b"COMMAND"
                    | b"TARGET"
                    | b"TEST"
                    | b"RULE"
                    | b"MATCHES"
                    | b"IS_NEWER_THAN"
                    | b"IS_SYMLINK"
                    | b"IS_READABLE"
                    | b"IS_WRITABLE"
                    | b"IS_EXECUTABLE"
            )
        }) {
            observed.opaque = true;
            return;
        }
        for pair in args.windows(2) {
            let [op, operand] = pair else { continue };
            if matches!(op.value.as_slice(), b"EXISTS" | b"IS_DIRECTORY")
                && !operand.value.is_empty()
            {
                let path = base.join(path::to_native(&operand.value));
                match host.metadata(&path, Follow::Yes) {
                    Ok(metadata) => observed.record(JournalStamp::Metadata {
                        path,
                        follow: true,
                        stat: JournalFileStat::from(&metadata),
                    }),
                    Err(error) if error.kind == ErrorKind::NotFound => {
                        observed.record(JournalStamp::Missing { path })
                    }
                    Err(_) => observed.opaque = true,
                }
            }
        }
    }

    pub(crate) fn mark_replay_opaque(&mut self) {
        if let Some(observed) = &mut self.replay.observations {
            observed.opaque = true;
        }
    }

    pub(crate) fn note_replay_var_write(&mut self, name: &[u8]) {
        if let Some(observed) = &mut self.replay.observations {
            observed.vars.insert(name.into());
        }
    }

    pub(crate) fn note_replay_cache_write(&mut self, name: &[u8]) {
        self.note_unit_cache_write(name);
        if let Some(observed) = &mut self.replay.observations {
            observed.cache.insert(name.into());
        }
    }

    pub(crate) fn note_replay_defer(&mut self, dir: DirId, command: &[u8], args: &[Argument]) {
        if self.replay.observations.is_none() {
            return;
        }
        if dir == DirId::ROOT
            && command == b"target_link_libraries"
            && matches!(args, [arg] if arg.kind == ArgKind::Bracket
                && arg.text == super::leaf::REPLAY_LINK_CHECK)
        {
            let origin = PropertyOrigin::new(self.current_binary_dir(), &self.bt);
            if let Some(observed) = &mut self.replay.observations {
                observed.link_check = Some(origin);
            }
        } else {
            self.mark_replay_opaque();
        }
    }

    pub(crate) fn note_replay_expansion(
        &mut self,
        lower: &[u8],
        raw_args: &[Argument],
        args: &[ExpandedArg],
    ) {
        self.set_noop_kind_context(matches!(lower, b"include" | b"add_subdirectory"));
        if self.replay.observations.is_some()
            && !super::leaf::shape::valid_expansion(lower, raw_args, args)
        {
            self.mark_replay_opaque();
        }
    }

    pub(crate) fn note_replay_executed_listfile(&mut self, file: &[u8]) {
        if let Some(paths) = &mut self.replay.executed_listfiles {
            paths.insert(path::to_native(file));
        }
    }

    pub(crate) fn capture_replay_foreach_var(&self, name: Option<&[u8]>) -> ForeachSaved {
        name.filter(|_| self.replay.observations.is_some())
            .and_then(|name| self.vars.lookup(name))
            .cloned()
    }

    pub(crate) fn finish_replay_foreach_var(&mut self, name: Option<&[u8]>, before: ForeachSaved) {
        if let Some(name) = name
            && before.as_ref() != self.vars.lookup(name)
            && let Some(observed) = &mut self.replay.observations
        {
            observed.vars.insert(name.into());
        }
    }

    fn replay_key(&self, source: &Path, directory: bool, root: &RegionKey) -> RegionKey {
        let binary_dir = self.current_binary_dir();
        let source_dir = self.current_source_dir();
        let kind = if directory {
            if self.current_dir_id() == DirId::ROOT
                && source_dir == root.source_dir
                && binary_dir == root.binary_dir
            {
                RegionKind::Configure
            } else {
                RegionKind::Subdirectory
            }
        } else if let Some(language) = self.bootstrap_language(source) {
            RegionKind::Bootstrap { language }
        } else {
            RegionKind::Include {
                file: source.into(),
            }
        };
        RegionKey {
            source_dir,
            binary_dir,
            kind,
        }
    }

    fn bootstrap_language(&self, source: &Path) -> Option<Vec<u8>> {
        let directory = self.vars.get(b"CMAKE_PLATFORM_INFO_DIR")?;
        if source.parent()? != path::to_native(directory) {
            return None;
        }
        let name = source.file_name()?.as_encoded_bytes();
        let language = name
            .strip_prefix(b"CMake")?
            .strip_suffix(b"Compiler.cmake")?;
        (!language.is_empty()
            && language
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_'))
        .then(|| language.to_vec())
    }

    fn generated_system_file(&self, source: &Path) -> bool {
        self.vars
            .get(b"CMAKE_PLATFORM_INFO_DIR")
            .is_some_and(|directory| source == path::to_native(directory).join("CMakeSystem.cmake"))
    }

    fn replay_tool_paths(&self, kind: &RegionKind, writes: &Writes) -> Option<Vec<PathBuf>> {
        // A target-only leaf uses the configured language settings. The bootstrap
        // and the whole listfile additionally bind their selected tools by content.
        if !matches!(kind, RegionKind::Configure | RegionKind::Bootstrap { .. }) {
            return Some(Vec::new());
        }
        let mut names = self.vars.visible_names();
        names.extend(self.project.cache.iter().map(|(name, _)| name.clone()));
        names.extend(writes.vars.keys().cloned());
        names.sort_unstable();
        names.dedup();
        let mut paths = std::collections::BTreeSet::new();
        for name in names {
            if name != b"CMAKE_TOOLCHAIN_FILE"
                && !(name.starts_with(b"CMAKE_") && name.ends_with(b"_COMPILER"))
            {
                continue;
            }
            let initial = self
                .vars
                .get(&name)
                .or_else(|| self.project.cache.get(&name).map(|e| &e.value));
            let assigned = writes.vars.get(&name).and_then(Option::as_ref);
            for value in initial
                .into_iter()
                .chain(assigned)
                .filter(|v| !v.is_empty())
            {
                let tool = path::to_native(value);
                if !tool.is_absolute() || value.contains(&b';') {
                    return None;
                }
                paths.insert(tool);
            }
            if paths.len() > 32 {
                return None;
            }
        }
        Some(paths.into_iter().collect())
    }

    fn entry_context(
        &self,
        session: &ReplaySession,
        writes: &Writes,
        source: JournalDigest,
    ) -> Option<EntryContext> {
        let dir_usage = if writes.directory_usage || !writes.targets.is_empty() {
            let dir = self.current_dir_id();
            let binary = self.current_binary_dir();
            let current = self.project.dir(dir);
            // Target constructors can read every declared property initializer.
            // Skip custom initializers and linked directory usage until recorded.
            if self
                .project
                .global
                .defined_props
                .iter()
                .any(|p| p.scope == b"TARGET" && p.initialize_from_variable.is_some())
                || current.props.get(b"LINK_LIBRARIES").is_some()
            {
                return None;
            }
            Some((dir, Usage::capture(&current.usage, &binary, dir)?))
        } else {
            None
        };
        let mut h = JournalHasher::new(b"listfile-entry");
        h.field(1, session.options.as_bytes());
        h.field(2, source.as_bytes());
        h.u32(3, self.depth);
        h.field(
            4,
            PropertyOrigin::new(self.current_binary_dir(), &self.bt)
                .digest()
                .as_bytes(),
        );
        let scope = self.vars.scope_identity(false);
        match scope {
            None => h.u8(5, 0),
            Some((depth, epoch, directory)) => {
                h.u8(5, 1);
                h.u32(5, depth);
                if !writes.record_variable_reads {
                    h.u64(5, epoch);
                }
                match directory {
                    None => h.u8(5, 0),
                    Some(dir) => {
                        h.u8(5, 1);
                        h.usize(5, dir.index());
                    }
                }
            }
        }
        if !writes.record_variable_reads {
            for (name, state) in &self.variable_access {
                h.field(6, name);
                h.bool(7, state.load(std::sync::atomic::Ordering::Relaxed));
            }
        }
        // Every command frame checks this environment fallback for the recursion limit.
        if let Some(v) = session.host.env_get(b"CMAKE_MAXIMUM_RECURSION_DEPTH") {
            h.field(8, &v);
        }
        if writes.record_variable_reads {
            h.field(30, b"variable-reads");
            let name = b"CMAKE_MAXIMUM_RECURSION_DEPTH";
            if let Some(value) = self
                .vars
                .get(name)
                .or_else(|| self.project.cache.get(name).map(|entry| &entry.value))
            {
                h.field(31, value);
            }
        } else {
            for name in self.vars.visible_names() {
                h.field(10, &name);
                h.field(11, self.vars.get(&name)?);
            }
            let mut cache: Vec<_> = self.project.cache.iter().collect();
            cache.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (name, entry) in cache {
                h.field(12, name);
                h.field(13, CacheValue::from(entry).digest().as_bytes());
            }
        }
        if let Some((dir, usage)) = dir_usage {
            let current = self.project.dir(dir);
            h.field(14, usage.digest().as_bytes());
            h.field(30, &current.define_flags);
            for name in current.props.names() {
                h.field(15, &name);
                h.field(16, current.props.get(&name)?);
            }
            for name in self.project.global.props.names() {
                // No replayed listfile reads an engine request ledger. An install
                // leaf places its own rules after the existing ones.
                if is_engine_ledger_prop(&name) {
                    continue;
                }
                h.field(20, &name);
                h.field(21, self.project.global.props.get(&name)?);
            }
            for id in self.project.ancestors(dir) {
                let ancestor = self.project.dir(id);
                h.field(17, &ancestor.binary_dir);
                if let Some(v) = ancestor.props.get(b"_WEFTI_PROJECT_NAME") {
                    h.field(18, v);
                }
            }
            h.field(
                19,
                self.project.generator.map_or("", |g| g.name()).as_bytes(),
            );
        }
        if writes.links || (!writes.record_variable_reads && !writes.targets.is_empty()) {
            h.u64(22, self.hooks.next_defer_id);
            h.bool(23, self.root_frame.defer.is_some());
        }
        if writes.links {
            for (name, binding) in self.project.global_target_bindings() {
                let target = self.project.target(binding.id())?;
                h.field(24, name);
                h.field(25, target.kind.as_str().as_bytes());
                h.bool(26, target.is_imported());
                h.field(
                    27,
                    target
                        .props
                        .get(b"ENABLE_EXPORTS")
                        .map(|value| value.as_slice())
                        .unwrap_or_default(),
                );
            }
            for ancestor in self.project.ancestors(self.current_dir_id()) {
                for (name, binding) in &self.project.dir(ancestor).local_targets {
                    let target = self.project.target(binding.id())?;
                    h.field(28, name);
                    h.field(29, target.kind.as_str().as_bytes());
                }
            }
        }
        let mut policy_hasher = JournalHasher::new(b"entry-policies");
        policy_hasher.layered_policies(1, &self.policies);
        let mut diag_hasher = JournalHasher::new(b"entry-diags");
        diag_hasher.layered_diags(1, &self.diags);
        Some(EntryContext {
            wefti: session
                .executable
                .unwrap_or_else(|| JournalDigest::from_bytes([0_u8; 32])),
            flags: h.finish(),
            policies: policy_hasher.finish(),
            diag: diag_hasher.finish(),
            log_level: self.log_level.map_or(255, |level| level as u8),
        })
    }
}

#[cfg(test)]
#[path = "activation_tests.rs"]
mod tests;

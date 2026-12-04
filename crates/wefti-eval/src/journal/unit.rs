//! Hierarchical replay units.
//!
//! A unit is a part of a configure that can replay as a whole: a subdirectory body
//! with its deferred calls ([`UnitKind::Directory`]), an included file
//! ([`UnitKind::Include`]), or an outermost user command call ([`UnitKind::Call`]).
//! Units nest. A unit that cannot replay runs live, and each nested unit then gets
//! its own chance to replay.
//!
//! A recorded unit has an entry context, a closure of host stamps, entry reads of
//! interpreter state (see `reads`), and ordered effects (see `effects`). At unit
//! entry in a later configure, the engine looks up the record of the same key, checks
//! the entry context, the host stamps, and the entry reads, and then applies the
//! effects instead of running the unit.
//!
//! Soundness rules:
//!
//! - A unit may run only the built-in commands of the unit allowlist. Each of these
//!   reads interpreter state only through recorded hooks.
//! - Each mutable access to the project model is counted. A unit with an access
//!   that no effect describes is opaque.
//! - A unit that issues a diagnostic, writes the configure log, changes the policy,
//!   diagnostic, or check stack, opens a setup span, or does a host operation that
//!   no stamp verifies is opaque.
//! - With `WEFTI_REPLAY_SHADOW=1`, a unit that would replay runs live, and the
//!   engine compares the live effects and outputs with the record. A difference
//!   is a missed read hook: the configure fails with a clear error.
//! - A file write of `configure_file()` or `file(WRITE|APPEND|CONFIGURE|
//!   MAKE_DIRECTORY)` is an effect (see `host`). Each other host change is opaque.
//! - With `WEFTI_REPLAY_EXPLAIN=1`, the engine counts the opaque units and their
//!   live time by reason, and the configure prints a summary on standard error.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem::size_of;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use wefti_base::BString;
use wefti_expr::ExpandedArg;
use wefti_host::{FileKind, Follow, Host, HostResult, ReadRange, WriteMode, path};
use wefti_model::{Binding, DirId};

use super::archive::{ArchiveError, MAX_DECODED_BYTES, Reader, Writer};
use super::effects::{
    CacheRecord, CommandRecord, DeferRecord, MAX_WRITE_TOTAL_BYTES, STDOUT, UnitEffect, WriteKind,
    body_digest, effect_digest, output_digest, pack_diags, pack_policies, unpack_diags,
    unpack_policies,
};
use super::generation::GenerationDomainDigests;
use super::host::{FileWriteScope, HostFrame, HostLog, WriteScopeGuard};
use super::reads::{ReadKind, UnitRead, present};
use super::trace::JournalHasher;
use super::{EntryContext, JournalDigest, JournalStamp, PropertyOrigin, UnitBoundary};
use crate::{Command, Interp, UserCommand, UserCommandKind};

/// Version of the unit archive layout.
const ARCHIVE_VERSION: u32 = 2;

/// Most active nested units.
const MAX_DEPTH: usize = 64;

/// Most records in one archive.
const MAX_RECORDS: usize = 1 << 18;

/// Most effects in one archive.
const MAX_EFFECTS: usize = 1 << 20;

/// Most host stamps in all records of one archive.
const MAX_STAMPS: usize = 1 << 20;

/// Most entry reads in all records of one archive.
const MAX_READS: usize = 1 << 21;

/// Most entry reads (besides variables) in one unit.
const MAX_FRAME_READS: usize = 1 << 16;

/// Most listfiles of one record.
const MAX_LISTFILES: usize = 1 << 16;

/// Budget for the encoded size of new records, below the archive limit.
const RECORD_BUDGET: usize = super::archive::MAX_ARCHIVE_BYTES - (1 << 20);

/// Budget for the decoded size of new records, below the decoder limit.
const DECODED_BUDGET: usize = MAX_DECODED_BYTES - (1 << 20);

/// Built-in commands that a replay unit may run. Each reads interpreter state only
/// through recorded hooks. `Registry::mark_replay_commands` marks the standard
/// implementations. Some commands also have argument rules (see
/// [`Interp::unit_check_builtin`]).
pub(super) const UNIT_COMMANDS: &[&[u8]] = &[
    b"set",
    b"unset",
    b"option",
    b"mark_as_advanced",
    b"list",
    b"string",
    b"math",
    b"message",
    b"separate_arguments",
    b"cmake_parse_arguments",
    b"get_filename_component",
    b"cmake_path",
    b"include",
    b"include_guard",
    b"return",
    b"break",
    b"continue",
    b"cmake_policy",
    b"cmake_minimum_required",
    b"cmake_language",
    b"file",
    b"configure_file",
];

/// `file()` subcommands that a replay unit may run. All of them only read the host.
const FILE_READS: &[&[u8]] = &[
    b"READ",
    b"STRINGS",
    b"GLOB",
    b"GLOB_RECURSE",
    b"TO_CMAKE_PATH",
    b"TO_NATIVE_PATH",
    b"RELATIVE_PATH",
    b"REAL_PATH",
    b"READ_SYMLINK",
    b"SIZE",
    b"MD5",
    b"SHA1",
    b"SHA224",
    b"SHA256",
    b"SHA384",
    b"SHA512",
    b"SHA3_224",
    b"SHA3_256",
    b"SHA3_384",
    b"SHA3_512",
];

/// `file()` subcommands that write files. A replay unit records their writes as
/// effects (see `host`).
const FILE_WRITES: &[&[u8]] = &[b"WRITE", b"APPEND", b"CONFIGURE", b"MAKE_DIRECTORY"];

/// The call site of a [`UnitKind::Call`] unit.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallSite {
    /// Listfile of the call.
    pub file: PathBuf,
    /// Line of the call.
    pub line: u32,
    /// Digest of the expanded call arguments.
    pub args: JournalDigest,
}

/// Kind of a replay unit.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UnitKind {
    /// An `add_subdirectory()` body together with its directory-end deferred calls.
    Directory,
    /// An `include()`, find module, or package configuration file.
    Include {
        /// Absolute path of the file.
        file: PathBuf,
    },
    /// An outermost user `function()` or `macro()` call inside a live parent.
    Call {
        /// Command name in lowercase.
        name: Vec<u8>,
        /// The call site.
        site: CallSite,
    },
}

/// Identity of a replay unit in a configure.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnitKey {
    /// Current binary directory at unit entry.
    pub binary_dir: PathBuf,
    /// Current source directory at unit entry.
    pub source_dir: PathBuf,
    /// Kind of the unit.
    pub kind: UnitKind,
    /// Number of earlier units with the same directories and kind in the configure.
    pub ordinal: u32,
}

/// A recorded replay unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRecord {
    /// Identity of the unit.
    pub key: UnitKey,
    /// Interpreter context at unit entry.
    pub entry: EntryContext,
    /// Host stamps of the unit and of all nested units, without duplicates.
    pub host: Vec<JournalStamp>,
    /// Entry reads that no write inside the unit satisfies, with their digests.
    pub state: Vec<(UnitRead, Option<JournalDigest>)>,
    /// Effects of the unit (nested effects included) in the archive effect arena.
    pub effects: Range<u32>,
    /// Records of the nested units.
    pub children: Vec<u32>,
    /// Merkle digest of the effects.
    pub effect_digest: JournalDigest,
    /// Digest of the standard output and standard error bytes.
    pub output_digest: JournalDigest,
    /// `true` when an operation of the unit cannot replay. The unit then runs live,
    /// and its nested units can still replay.
    pub opaque: bool,
    /// `true` when the unit ran a setup span (`project()`, `enable_language()`).
    pub has_setup: bool,
    /// Listfile bodies of the unit and of its nested units.
    pub listfiles: Vec<PathBuf>,
    /// Largest growth of the live variable bytes while the unit ran.
    pub peak: u64,
}

/// The opaque units of one reason in the last incremental configure
/// (`WEFTI_REPLAY_EXPLAIN=1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpaqueReasonCount {
    /// Why the units could not replay. A reason for a command names the command,
    /// such as `command without a unit contract: add_library`.
    pub reason: Cow<'static, str>,
    /// Number of opaque units with this reason.
    pub units: u64,
    /// Live run time of these units in nanoseconds. A nested unit counts also in the
    /// time of its parent.
    pub nanos: u64,
}

/// Counters of the hierarchical replay units of the last incremental configure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitReplayStats {
    /// Units that ran live and were recorded.
    pub recorded: u64,
    /// Units that ran live and could not be recorded (opaque).
    pub opaque: u64,
    /// Units that replayed at their entry.
    pub hits: u64,
    /// Units that replayed, nested units of replayed units included.
    pub replayed: u64,
    /// Units with a record that failed a check at entry.
    pub misses: u64,
    /// Units that the shadow mode ran live and confirmed.
    pub shadow_verified: u64,
}

/// The previous and the new unit archive of one configure.
#[derive(Clone, Debug, Default)]
pub(crate) struct UnitArchive {
    pub(super) generation: Option<GenerationDomainDigests>,
    pub(super) records: Vec<UnitRecord>,
    pub(super) effects: Vec<UnitEffect>,
}

fn write_path(out: &mut Writer, path: &std::path::Path) {
    out.str(&path::from_native(path));
}

fn read_path(input: &mut Reader<'_>) -> Result<PathBuf, ArchiveError> {
    Ok(path::to_native(&input.str()?))
}

impl UnitKey {
    fn write(&self, out: &mut Writer) {
        write_path(out, &self.binary_dir);
        write_path(out, &self.source_dir);
        match &self.kind {
            UnitKind::Directory => out.u8(1),
            UnitKind::Include { file } => {
                out.u8(2);
                write_path(out, file);
            }
            UnitKind::Call { name, site } => {
                out.u8(3);
                out.str(name);
                write_path(out, &site.file);
                out.u32(site.line);
                out.digest(site.args.as_bytes());
            }
        }
        out.u32(self.ordinal);
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        let binary_dir = read_path(input)?;
        let source_dir = read_path(input)?;
        let kind = match input.u8()? {
            1 => UnitKind::Directory,
            2 => UnitKind::Include {
                file: read_path(input)?,
            },
            3 => UnitKind::Call {
                name: input.str()?,
                site: CallSite {
                    file: read_path(input)?,
                    line: input.u32()?,
                    args: JournalDigest::from_bytes(input.digest()?),
                },
            },
            _ => return Err(ArchiveError::Malformed),
        };
        Ok(Self {
            binary_dir,
            source_dir,
            kind,
            ordinal: input.u32()?,
        })
    }
}

fn write_entry(out: &mut Writer, entry: &EntryContext) {
    out.digest(entry.wefti.as_bytes());
    out.digest(entry.policies.as_bytes());
    out.digest(entry.diag.as_bytes());
    out.digest(entry.flags.as_bytes());
    out.u8(entry.log_level);
}

fn read_entry(input: &mut Reader<'_>) -> Result<EntryContext, ArchiveError> {
    Ok(EntryContext {
        wefti: JournalDigest::from_bytes(input.digest()?),
        policies: JournalDigest::from_bytes(input.digest()?),
        diag: JournalDigest::from_bytes(input.digest()?),
        flags: JournalDigest::from_bytes(input.digest()?),
        log_level: input.u8()?,
    })
}

/// Write the fields of a record. [`UnitArchive::decode`] reads them.
fn write_record(out: &mut Writer, record: &UnitRecord) {
    record.key.write(out);
    write_entry(out, &record.entry);
    out.len::<JournalStamp>(record.host.len(), MAX_STAMPS);
    for stamp in &record.host {
        stamp.write_v2(out);
    }
    out.len::<(UnitRead, Option<JournalDigest>)>(record.state.len(), MAX_READS);
    for (read, value) in &record.state {
        read.write(out, value.as_ref());
    }
    out.u32(record.effects.start);
    out.u32(record.effects.end);
    out.len::<u32>(record.children.len(), MAX_RECORDS);
    for child in &record.children {
        out.u32(*child);
    }
    out.digest(record.effect_digest.as_bytes());
    out.digest(record.output_digest.as_bytes());
    out.bool(record.opaque);
    out.bool(record.has_setup);
    out.len::<PathBuf>(record.listfiles.len(), MAX_LISTFILES);
    for file in &record.listfiles {
        write_path(out, file);
    }
    out.varint(record.peak);
}

impl UnitArchive {
    /// Encode the archive in the binary codec v2.
    #[cfg(test)]
    pub(super) fn encode(&self) -> Result<Vec<u8>, ArchiveError> {
        self.encode_with(Writer::default())
    }

    /// Encode the archive with `out`, which can hold an interned string table.
    fn encode_with(&self, mut out: Writer) -> Result<Vec<u8>, ArchiveError> {
        out.u32(ARCHIVE_VERSION);
        match &self.generation {
            None => out.u8(0),
            Some(digests) => {
                out.u8(1);
                digests.write(&mut out);
            }
        }
        out.len::<UnitEffect>(self.effects.len(), MAX_EFFECTS);
        for effect in &self.effects {
            effect.write(&mut out);
        }
        out.len::<UnitRecord>(self.records.len(), MAX_RECORDS);
        for record in &self.records {
            write_record(&mut out, record);
        }
        out.finish()
    }

    /// Decode an archive that [`Self::encode`] wrote. Check every index, and check
    /// that the records form a forest: each record has at most one parent, a child
    /// comes before its parent, and no chain of nested records is deeper than
    /// `MAX_DEPTH`.
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, ArchiveError> {
        let mut input = Reader::open(bytes)?;
        if input.u32()? != ARCHIVE_VERSION {
            return Err(ArchiveError::Malformed);
        }
        let generation = match input.u8()? {
            0 => None,
            1 => Some(GenerationDomainDigests::read(&mut input)?),
            _ => return Err(ArchiveError::Malformed),
        };
        let effects = input.list(2, MAX_EFFECTS, UnitEffect::read)?;
        let write_bytes = effects
            .iter()
            .try_fold(0_usize, |sum, effect| sum.checked_add(effect.write_bytes()));
        if write_bytes.is_none_or(|bytes| bytes > MAX_WRITE_TOTAL_BYTES) {
            return Err(ArchiveError::Malformed);
        }
        let (record_count, mut records) = input.reserve::<UnitRecord>(200, MAX_RECORDS)?;
        // Per record: `true` when a parent names it, and the height of its subtree.
        let mut parented = vec![false; record_count];
        let mut heights = vec![0_usize; record_count];
        let (mut stamps, mut reads) = (0_usize, 0_usize);
        for index in 0..record_count {
            let key = UnitKey::read(&mut input)?;
            let entry = read_entry(&mut input)?;
            let host = input.list(2, MAX_STAMPS, JournalStamp::read_v2)?;
            stamps = stamps.saturating_add(host.len());
            if stamps > MAX_STAMPS {
                return Err(ArchiveError::Malformed);
            }
            let state = input.list(2, MAX_READS, UnitRead::read)?;
            reads = reads.saturating_add(state.len());
            if reads > MAX_READS {
                return Err(ArchiveError::Malformed);
            }
            let start = input.u32()?;
            let end = input.u32()?;
            if start > end || end as usize > effects.len() {
                return Err(ArchiveError::Malformed);
            }
            let children = input.list(1, MAX_RECORDS, Reader::u32)?;
            let mut height = 1_usize;
            for child in &children {
                // Children end before their parent, so they have smaller indices.
                let child = *child as usize;
                if child >= index {
                    return Err(ArchiveError::Malformed);
                }
                let (Some(seen), Some(child_height)) =
                    (parented.get_mut(child), heights.get(child))
                else {
                    return Err(ArchiveError::Malformed);
                };
                // A shared child would replay once for each parent.
                if std::mem::replace(seen, true) {
                    return Err(ArchiveError::Malformed);
                }
                height = height.max(child_height.saturating_add(1));
            }
            if height > MAX_DEPTH {
                return Err(ArchiveError::Malformed);
            }
            if let Some(slot) = heights.get_mut(index) {
                *slot = height;
            }
            let effect_digest = JournalDigest::from_bytes(input.digest()?);
            let output_digest = JournalDigest::from_bytes(input.digest()?);
            let opaque = input.bool()?;
            let has_setup = input.bool()?;
            let listfiles = input.list(1, MAX_LISTFILES, read_path)?;
            let peak = input.varint()?;
            records.push(UnitRecord {
                key,
                entry,
                host,
                state,
                effects: start..end,
                children,
                effect_digest,
                output_digest,
                opaque,
                has_setup,
                listfiles,
                peak,
            });
        }
        input.finish()?;
        Ok(Self {
            generation,
            records,
            effects,
        })
    }

    fn effects_of(&self, record: &UnitRecord) -> &[UnitEffect] {
        self.effects
            .get(record.effects.start as usize..record.effects.end as usize)
            .unwrap_or_default()
    }
}

/// How a unit boundary continues after [`Interp::unit_begin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnitStart {
    /// No unit: run the body without a frame.
    Off,
    /// A frame records the body. Call [`Interp::unit_end`] after the body.
    Live,
    /// The unit replayed. Do not run the body.
    Replayed,
}

/// Scopes that [`Interp::unit_check_builtin`] opened for one built-in command. Give
/// it to [`Interp::unit_builtin_done`] after the command.
#[derive(Default)]
#[must_use]
pub(crate) struct UnitBuiltinScope {
    /// The command runs in the cache scope.
    cache: bool,
    /// The file write scope of the command.
    write: Option<WriteScopeGuard>,
    /// For `configure_file()`: the model mutation count and the listfile count of the
    /// current directory before the command.
    listfile: Option<(u64, usize)>,
}

/// One active unit.
struct UnitFrame {
    key: UnitKey,
    entry: EntryContext,
    shadow_of: Option<usize>,
    /// Entry reads besides variables, by [`ReadKind`].
    reads: [BTreeMap<BString, Option<JournalDigest>>; ReadKind::COUNT],
    read_count: usize,
    cache_written: BTreeSet<BString>,
    commands_defined: BTreeSet<BString>,
    events: Vec<UnitEffect>,
    children: Vec<u32>,
    listfiles: Vec<PathBuf>,
    opaque: Option<Cow<'static, str>>,
    has_setup: bool,
    model_mutations: u64,
    diagnostics: usize,
    log_len: usize,
    checks: JournalDigest,
    defer_next: u64,
    deferred_dirs: BTreeSet<Vec<u8>>,
    /// Command-line cache variables that the unit used.
    used: BTreeSet<BString>,
    /// Host monotonic time at unit entry (`WEFTI_REPLAY_EXPLAIN=1` only).
    started: Option<Duration>,
}

impl UnitFrame {
    /// Record an entry read of `kind` and `name`. Allocate only for a new read.
    fn read(&mut self, kind: ReadKind, name: &[u8], value: impl FnOnce() -> Option<JournalDigest>) {
        if self.opaque.is_some() {
            return;
        }
        let Some(reads) = self.reads.get_mut(kind as usize) else {
            return;
        };
        if reads.contains_key(name) {
            return;
        }
        if self.read_count >= MAX_FRAME_READS {
            self.opaque = Some("too many entry reads".into());
            return;
        }
        reads.insert(name.into(), value());
        self.read_count += 1;
    }
}

/// Effects of a validated record, prepared so that applying them cannot fail.
struct Prepared {
    commands: Vec<Arc<UserCommand>>,
    defer_dirs: Vec<DirId>,
}

/// Count and live time of the opaque units of each reason.
type OpaqueReasons = BTreeMap<Cow<'static, str>, (u64, u64)>;

/// The hierarchical replay engine of one incremental configure.
pub(crate) struct UnitEngine {
    log: Arc<HostLog>,
    base: Arc<dyn Host>,
    previous: Option<Arc<UnitArchive>>,
    index: HashMap<UnitKey, usize>,
    pending: UnitArchive,
    /// Per new record: `true` when a stored parent names it.
    parented: Vec<bool>,
    /// Per new record: the height of its subtree.
    heights: Vec<usize>,
    /// Interned string table of the new records. Each stored record was written once
    /// with it, so that the final archive has the measured size.
    sizer: Writer,
    /// Encoded body bytes of the new records.
    encoded: usize,
    /// Decoded bytes of the new records, without the string table.
    decoded: usize,
    /// Host stamps of the new records.
    stamps: usize,
    /// Entry reads of the new records.
    reads: usize,
    retained: HashMap<usize, u32>,
    frames: RefCell<Vec<UnitFrame>>,
    ordinals: HashMap<(PathBuf, PathBuf, UnitKind), u32>,
    shadow: bool,
    shadow_failures: Vec<String>,
    stats: UnitReplayStats,
    memo: RefCell<HashMap<JournalDigest, (u64, bool)>>,
    command_memo: RefCell<HashMap<usize, (Arc<UserCommand>, JournalDigest)>>,
    paused: Cell<u32>,
    cache_scope: Cell<u32>,
    options: JournalDigest,
    executable: JournalDigest,
    /// Bytes of the [`UnitEffect::WriteFile`] effects of the new records.
    write_bytes: usize,
    /// Opaque units by reason, when `WEFTI_REPLAY_EXPLAIN=1` is on.
    explain: Option<OpaqueReasons>,
}

impl UnitEngine {
    pub(super) fn new(
        base: Arc<dyn Host>,
        log: Arc<HostLog>,
        previous: Option<UnitArchive>,
        options: JournalDigest,
        executable: Option<JournalDigest>,
        shadow: bool,
    ) -> Self {
        let mut index = HashMap::default();
        if let Some(archive) = &previous {
            for (position, record) in archive.records.iter().enumerate() {
                index.entry(record.key.clone()).or_insert(position);
            }
        }
        Self {
            log,
            base,
            previous: previous.map(Arc::new),
            index,
            pending: UnitArchive::default(),
            parented: Vec::new(),
            heights: Vec::new(),
            sizer: Writer::default(),
            encoded: 0,
            decoded: 0,
            stamps: 0,
            reads: 0,
            retained: HashMap::default(),
            frames: RefCell::default(),
            ordinals: HashMap::default(),
            shadow,
            shadow_failures: Vec::new(),
            stats: UnitReplayStats::default(),
            memo: RefCell::default(),
            command_memo: RefCell::default(),
            paused: Cell::new(0),
            cache_scope: Cell::new(0),
            options,
            executable: executable.unwrap_or_else(|| JournalDigest::from_bytes([0_u8; 32])),
            write_bytes: 0,
            explain: None,
        }
    }

    /// Count the opaque units by reason (`WEFTI_REPLAY_EXPLAIN=1`).
    pub(super) fn explain(&mut self) {
        self.explain.get_or_insert_default();
    }

    /// The opaque units by reason, most units first. `None` when the engine does not
    /// count them.
    pub(super) fn opaque_reasons(&self) -> Option<Vec<OpaqueReasonCount>> {
        let explain = self.explain.as_ref()?;
        let mut reasons: Vec<OpaqueReasonCount> = explain
            .iter()
            .map(|(reason, (units, nanos))| OpaqueReasonCount {
                reason: reason.clone(),
                units: *units,
                nanos: *nanos,
            })
            .collect();
        reasons.sort_by(|a, b| {
            b.units
                .cmp(&a.units)
                .then(b.nanos.cmp(&a.nanos))
                .then(a.reason.cmp(&b.reason))
        });
        Some(reasons)
    }

    /// Count an opaque unit that started at `started`.
    fn note_opaque(&mut self, reason: Cow<'static, str>, started: Option<Duration>) {
        let now = started.map(|_| self.base.monotonic());
        let Some(explain) = &mut self.explain else {
            return;
        };
        let nanos = now
            .zip(started)
            .map_or(0, |(now, started)| now.saturating_sub(started).as_nanos());
        let entry = explain.entry(reason).or_default();
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry
            .1
            .saturating_add(u64::try_from(nanos).unwrap_or(u64::MAX));
    }

    /// The previous generation digests, if the previous archive had them.
    pub(super) fn previous_generation(&self) -> Option<&GenerationDomainDigests> {
        self.previous.as_ref()?.generation.as_ref()
    }

    pub(super) fn stats(&self) -> UnitReplayStats {
        self.stats
    }

    pub(super) fn shadow_failures(&self) -> &[String] {
        &self.shadow_failures
    }

    /// Finish the engine: the new archive with `generation`, or `None` if the engine
    /// has nothing to keep.
    pub(super) fn finish(
        mut self,
        generation: Option<GenerationDomainDigests>,
        executable: JournalDigest,
    ) -> Option<Vec<u8>> {
        for record in &mut self.pending.records {
            record.entry.wefti = executable;
        }
        self.pending.generation = generation;
        if self.pending.records.is_empty() && self.pending.generation.is_none() {
            return None;
        }
        // The table holds each string of the stored records, so the body has the size
        // that `store` measured.
        let out = Writer::with_table(std::mem::take(&mut self.sizer));
        self.pending.encode_with(out).ok()
    }

    fn active(&self) -> bool {
        self.paused.get() == 0
            && self
                .frames
                .try_borrow()
                .is_ok_and(|frames| !frames.is_empty())
    }

    fn each_frame(&self, mut f: impl FnMut(&mut UnitFrame)) {
        if self.paused.get() > 0 {
            return;
        }
        if let Ok(mut frames) = self.frames.try_borrow_mut() {
            for frame in frames.iter_mut() {
                f(frame);
            }
        }
    }

    fn mark_opaque(&self, reason: Cow<'static, str>) {
        self.each_frame(|frame| {
            frame.opaque.get_or_insert_with(|| reason.clone());
        });
    }

    /// The opaque `reason` of a command. In explain mode, the reason also names the
    /// command with `detail`, so that the summary counts each command. Otherwise
    /// it is `reason` alone and allocates nothing.
    fn command_reason(
        &self,
        reason: &'static str,
        detail: impl FnOnce() -> String,
    ) -> Cow<'static, str> {
        if self.explain.is_none() {
            return Cow::Borrowed(reason);
        }
        Cow::Owned(format!("{reason}: {}", detail()))
    }

    /// Check a host stamp against the base host, with a memo that expires when the
    /// host changes.
    fn stamp_holds(&self, stamp: &JournalStamp) -> bool {
        let mut hash = JournalHasher::new(b"unit-stamp-memo");
        hash.debug_stream(1, stamp);
        let key = hash.finish();
        let epoch = self.log.epoch();
        if let Ok(memo) = self.memo.try_borrow()
            && let Some((at, holds)) = memo.get(&key)
            && *at == epoch
        {
            return *holds;
        }
        let holds = stamp.matches(self.base.as_ref());
        if let Ok(mut memo) = self.memo.try_borrow_mut() {
            if memo.len() >= 1 << 18 {
                memo.clear();
            }
            memo.insert(key, (epoch, holds));
        }
        holds
    }

    /// Copy a previous record and its nested records into the new archive.
    fn retain(&mut self, index: usize) -> Option<u32> {
        if let Some(&kept) = self.retained.get(&index) {
            return Some(kept);
        }
        let previous = Arc::clone(self.previous.as_ref()?);
        let record = previous.records.get(index)?;
        let mut children = Vec::with_capacity(record.children.len());
        for child in &record.children {
            children.push(self.retain(*child as usize)?);
        }
        let effects = previous.effects_of(record).to_vec();
        let kept = self.store(record.clone(), children, effects)?;
        self.retained.insert(index, kept);
        Some(kept)
    }

    /// Add a record with its effects to the new archive. Return `None` when the record
    /// does not fit: the archive limits, a child that already has a parent, or a
    /// nesting depth above `MAX_DEPTH`. The decoder accepts each archive that this
    /// function builds.
    fn store(
        &mut self,
        mut record: UnitRecord,
        children: Vec<u32>,
        effects: Vec<UnitEffect>,
    ) -> Option<u32> {
        if self.pending.records.len() >= MAX_RECORDS
            || self.pending.effects.len().saturating_add(effects.len()) > MAX_EFFECTS
            || record.listfiles.len() > MAX_LISTFILES
        {
            return None;
        }
        let stamps = self.stamps.saturating_add(record.host.len());
        let reads = self.reads.saturating_add(record.state.len());
        let write_bytes = effects.iter().fold(self.write_bytes, |sum, effect| {
            sum.saturating_add(effect.write_bytes())
        });
        if stamps > MAX_STAMPS || reads > MAX_READS || write_bytes > MAX_WRITE_TOTAL_BYTES {
            return None;
        }
        let mut height = 1_usize;
        for child in &children {
            let child = *child as usize;
            if self.parented.get(child) != Some(&false) {
                return None;
            }
            height = height.max(self.heights.get(child)?.saturating_add(1));
        }
        if height > MAX_DEPTH {
            return None;
        }
        let start = u32::try_from(self.pending.effects.len()).ok()?;
        let end = u32::try_from(self.pending.effects.len().saturating_add(effects.len())).ok()?;
        let index = u32::try_from(self.pending.records.len()).ok()?;
        record.effects = start..end;
        record.children = children;
        // Measure the record as the final encode writes it.
        self.sizer.reset_body();
        write_record(&mut self.sizer, &record);
        for effect in &effects {
            effect.write(&mut self.sizer);
        }
        let encoded = self.encoded.saturating_add(self.sizer.body_len());
        let decoded = self
            .decoded
            .saturating_add(self.sizer.decoded())
            .saturating_add(size_of::<UnitRecord>())
            .saturating_add(effects.len().saturating_mul(size_of::<UnitEffect>()));
        let failed = self.sizer.reset_body();
        if failed
            || encoded.saturating_add(self.sizer.table_bytes()) > RECORD_BUDGET
            || decoded.saturating_add(self.sizer.table_decoded()) > DECODED_BUDGET
        {
            return None;
        }
        for child in &record.children {
            if let Some(slot) = self.parented.get_mut(*child as usize) {
                *slot = true;
            }
        }
        self.parented.push(false);
        self.heights.push(height);
        self.encoded = encoded;
        self.decoded = decoded;
        self.stamps = stamps;
        self.reads = reads;
        self.write_bytes = write_bytes;
        self.pending.effects.extend(effects);
        self.pending.records.push(record);
        Some(index)
    }
}

impl Interp {
    fn units(&self) -> Option<&UnitEngine> {
        self.replay.units.as_deref()
    }

    /// Stop recording reads while replay bookkeeping runs. Each call needs one
    /// [`Self::resume_units`].
    pub(crate) fn pause_units(&self) {
        self.vars.pause_tracking();
        if let Some(units) = self.units() {
            units.paused.set(units.paused.get().saturating_add(1));
        }
    }

    /// Resume recording after [`Self::pause_units`].
    pub(crate) fn resume_units(&self) {
        self.vars.resume_tracking();
        if let Some(units) = self.units() {
            units.paused.set(units.paused.get().saturating_sub(1));
        }
    }

    /// Make each active unit opaque.
    pub(crate) fn mark_unit_opaque(&self, reason: &'static str) {
        if let Some(units) = self.units() {
            units.mark_opaque(reason.into());
        }
    }

    /// A setup span starts: each active unit runs setup and cannot replay.
    pub(crate) fn note_unit_setup(&self) {
        if let Some(units) = self.units() {
            units.each_frame(|frame| {
                frame.has_setup = true;
                frame.opaque.get_or_insert("setup span".into());
            });
        }
    }

    /// Record a cache lookup of `name`.
    pub(crate) fn note_unit_cache_read(&self, name: &[u8]) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let value = || self.project.cache.get(name).map(CacheRecord::digest_of);
        units.each_frame(|frame| {
            if !frame.cache_written.contains(name) {
                frame.read(ReadKind::Cache, name, value);
            }
        });
    }

    /// `true` when an active unit records the command-line cache variables that it
    /// uses.
    pub(crate) fn unit_tracks_variable_use(&self) -> bool {
        self.units().is_some_and(UnitEngine::active)
    }

    /// Record a use of the tracked command-line cache variable `name`. The unit
    /// records it also when an earlier user already marked it used, so that a replay
    /// marks it used without that user.
    pub(crate) fn note_unit_variable_use(&self, name: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                if !frame.used.contains(name) {
                    frame.used.insert(name.into());
                }
            });
        }
    }

    /// Record a cache write of `name`.
    pub(crate) fn note_unit_cache_write(&self, name: &[u8]) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        if units.cache_scope.get() == 0 {
            units.mark_opaque("cache write outside a cache command".into());
        }
        units.each_frame(|frame| {
            if !frame.cache_written.contains(name) {
                frame.cache_written.insert(name.into());
            }
        });
    }

    /// Guard a raw mutable cache access (`Cx::cache`).
    pub(crate) fn note_unit_cache_access(&self) {
        if let Some(units) = self.units().filter(|units| units.active())
            && units.cache_scope.get() == 0
        {
            units.mark_opaque("raw cache access".into());
        }
    }

    /// The digest of the binding of command `lower`.
    fn command_digest(&self, lower: &[u8]) -> Option<JournalDigest> {
        match self.lookup_command(lower)? {
            Command::Builtin(_, flags, raw) => {
                let mut hash = JournalHasher::new(b"unit-builtin");
                hash.field(1, lower);
                hash.bool(2, flags.scriptable);
                hash.bool(3, raw);
                hash.bool(4, self.registry.unit_safe(lower));
                Some(hash.finish())
            }
            Command::User(user) => Some(self.user_command_digest(&user)),
        }
    }

    fn user_command_digest(&self, user: &Arc<UserCommand>) -> JournalDigest {
        let key = Arc::as_ptr(user) as usize;
        if let Some(units) = self.units()
            && let Ok(memo) = units.command_memo.try_borrow()
            && let Some((_, digest)) = memo.get(&key)
        {
            return *digest;
        }
        let mut hash = JournalHasher::new(b"unit-user-command");
        hash.bool(1, user.kind == UserCommandKind::Macro);
        hash.field(2, &user.name);
        hash.usize(3, user.params.len());
        for param in &user.params {
            hash.field(4, param);
        }
        hash.field(5, &user.body.file);
        hash.u32(6, user.line);
        hash.field(7, body_digest(&user.body.cmds).as_bytes());
        hash.field(8, &pack_policies(&user.policies));
        hash.field(9, &pack_diags(&user.diags));
        let digest = hash.finish();
        if let Some(units) = self.units()
            && let Ok(mut memo) = units.command_memo.try_borrow_mut()
        {
            if memo.len() >= 1 << 16 {
                memo.clear();
            }
            memo.insert(key, (Arc::clone(user), digest));
        }
        digest
    }

    /// Record a lookup of command `name` (dispatch or `if(COMMAND)`).
    pub(crate) fn note_unit_command(&self, name: &[u8]) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let folded;
        let lower = if name.iter().any(u8::is_ascii_uppercase) {
            folded = wefti_base::fold_command_name(name);
            folded.as_slice()
        } else {
            name
        };
        units.each_frame(|frame| {
            if !frame.commands_defined.contains(lower) {
                frame.read(ReadKind::Command, lower, || self.command_digest(lower));
            }
        });
    }

    /// Record an `if(TARGET)` lookup.
    pub(crate) fn note_unit_target(&self, name: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                frame.read(ReadKind::Target, name, || self.unit_target(name));
            });
        }
    }

    /// Record a read of global property `name`.
    pub(crate) fn note_unit_global_property(&self, name: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                frame.read(ReadKind::GlobalProperty, name, || {
                    self.unit_global_property(name)
                });
            });
        }
    }

    fn unit_global_property(&self, name: &[u8]) -> Option<JournalDigest> {
        self.project
            .global
            .props
            .get(name)
            .map(|value| JournalDigest::hash(value))
    }

    /// Record an `if(TEST)` lookup.
    pub(crate) fn note_unit_test(&self, name: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                frame.read(ReadKind::Test, name, || self.unit_test(name));
            });
        }
    }

    fn unit_target(&self, name: &[u8]) -> Option<JournalDigest> {
        self.project
            .find_target(self.current_dir_id(), name)
            .map(|_| present())
    }

    fn unit_test(&self, name: &[u8]) -> Option<JournalDigest> {
        self.project
            .find_test(self.current_dir_id(), name)
            .map(|_| present())
    }

    fn dir_binary(&self, dir: DirId) -> Vec<u8> {
        self.project.dir(dir).binary_dir.to_vec()
    }

    fn defer_queue_digest(&self, binary: &[u8]) -> Option<JournalDigest> {
        let dir = self.frame_dir(binary)?;
        let queue = self.deferred_queue_ref(dir)?;
        let mut hash = JournalHasher::new(b"unit-defer-queue");
        hash.debug_stream(1, &queue);
        Some(hash.finish())
    }

    /// The directory of an active directory frame with binary directory `binary`.
    fn frame_dir(&self, binary: &[u8]) -> Option<DirId> {
        std::iter::once(&self.root_frame)
            .chain(&self.dir_stack)
            .map(|frame| frame.id)
            .find(|id| self.project.dir(*id).binary_dir.as_slice() == binary)
    }

    /// Record a query of the deferred-call queue of `dir`.
    pub(crate) fn note_unit_defer_queue(&self, dir: DirId) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let binary = self.dir_binary(dir);
        units.each_frame(|frame| {
            if frame.deferred_dirs.contains(&binary) {
                frame
                    .opaque
                    .get_or_insert("deferred-call query after a deferred call".into());
            } else {
                frame.read(ReadKind::DeferQueue, &binary, || {
                    self.defer_queue_digest(&binary)
                });
            }
        });
    }

    /// Record a use of the deferred-call identifier counter.
    pub(crate) fn note_unit_defer_counter(&self) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            let next = self.hooks.next_defer_id;
            units.each_frame(|frame| {
                frame.read(ReadKind::DeferCounter, &[], || {
                    Some(JournalDigest::hash(&next.to_le_bytes()))
                });
            });
        }
    }

    /// Record the call that was just queued for directory `dir`.
    pub(crate) fn note_unit_defer(&self, dir: DirId) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let binary = self.dir_binary(dir);
        let Some(call) = self.last_deferred(dir) else {
            units.mark_opaque("deferred call lost".into());
            return;
        };
        let (id, file, cmd) = call.parts();
        let record = DeferRecord::capture(&binary, id, file, cmd);
        units.each_frame(|frame| {
            frame.deferred_dirs.insert(binary.clone());
            frame.events.push(UnitEffect::Defer(record.clone()));
        });
    }

    /// Record a user command definition under table key `lower`, before it is added.
    pub(crate) fn note_unit_define_before(&self, lower: &[u8]) {
        self.note_unit_command(lower);
    }

    /// Record a user command definition after it was added. `renamed` is `true` when
    /// the definition moved an old binding of `lower` to `_<lower>`.
    pub(crate) fn note_unit_define(&self, lower: &[u8], user: &UserCommand, renamed: bool) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let record = CommandRecord {
            macro_kind: user.kind == UserCommandKind::Macro,
            name: user.name.to_vec(),
            params: user.params.iter().map(|param| param.to_vec()).collect(),
            file: user.body.file.to_vec(),
            line: user.line,
            body: body_digest(&user.body.cmds),
            policies: pack_policies(&user.policies),
            diags: pack_diags(&user.diags),
        };
        // Without an old binding, the definition does not bind `_<lower>`: a later
        // lookup of that name reads the state at unit entry.
        let renamed = renamed.then(|| wefti_base::fold_command_name(&[b"_", lower].concat()));
        units.each_frame(|frame| {
            frame.commands_defined.insert(lower.into());
            if let Some(renamed) = &renamed {
                frame.commands_defined.insert(renamed.clone());
            }
            frame.events.push(UnitEffect::Command(record.clone()));
        });
    }

    /// Record a listfile appended to the listfiles of the current directory.
    pub(crate) fn note_unit_listfile_effect(&self, file: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                frame.events.push(UnitEffect::Listfile {
                    path: file.to_vec(),
                });
            });
        }
    }

    /// Run `body` as a replay unit at `boundary`. `body` returns its value and `true`
    /// when it ended normally. A unit that replays returns `replayed` without running
    /// `body`.
    pub(crate) fn run_unit<R>(
        &mut self,
        boundary: UnitBoundary<'_>,
        replayed: R,
        body: impl FnOnce(&mut Self) -> (R, bool),
    ) -> R {
        match self.unit_begin(boundary) {
            UnitStart::Off => body(self).0,
            UnitStart::Replayed => replayed,
            UnitStart::Live => {
                let (value, ok) = body(self);
                self.unit_end(ok);
                value
            }
        }
    }

    /// Record a macro name appended to the `MACROS` directory property.
    pub(crate) fn note_unit_macro(&self, name: &[u8]) {
        if let Some(units) = self.units().filter(|units| units.active()) {
            units.each_frame(|frame| {
                frame.events.push(UnitEffect::DirectoryMacro {
                    name: name.to_vec(),
                });
            });
        }
    }

    /// Check a built-in command that an active unit is about to run, record the cache
    /// entries that it reads, and open the scopes that the command needs: the cache
    /// scope, or a file write scope. Give the result to [`Self::unit_builtin_done`]
    /// after the command.
    pub(crate) fn unit_check_builtin(
        &self,
        lower: &[u8],
        args: &[ExpandedArg],
    ) -> UnitBuiltinScope {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return self.noop_root_write_scope(lower, args);
        };
        self.note_unit_command(lower);
        if !self.registry.unit_safe(lower) {
            units.mark_opaque(units.command_reason("command without a unit contract", || {
                String::from_utf8_lossy(lower).into_owned()
            }));
            return UnitBuiltinScope::default();
        }
        let first = args.first().map(|arg| arg.value.as_slice());
        let has = |word: &[u8]| args.iter().any(|arg| arg.value.as_slice() == word);
        let allowed = match lower {
            b"string" => !matches!(first, Some(b"TIMESTAMP" | b"RANDOM")),
            b"file" => {
                first.is_some_and(|sub| FILE_READS.contains(&sub) || FILE_WRITES.contains(&sub))
                    && !has(b"CONFIGURE_DEPENDS")
            }
            b"include_guard" => !has(b"DIRECTORY") && !has(b"GLOBAL"),
            b"get_filename_component" => !has(b"CACHE"),
            b"cmake_language" => self.unit_language_allowed(),
            _ => true,
        };
        if !allowed {
            units.mark_opaque(
                units.command_reason("command form without a unit contract", || {
                    command_form(lower, args)
                }),
            );
            return UnitBuiltinScope::default();
        }
        let write = match (lower, first) {
            (b"configure_file", _) | (b"file", Some(b"CONFIGURE")) => {
                Some(FileWriteScope::IfDifferent)
            }
            (b"file", Some(b"WRITE" | b"APPEND")) => Some(FileWriteScope::Always),
            (b"file", Some(b"MAKE_DIRECTORY")) => Some(FileWriteScope::MakeDir),
            _ => None,
        };
        if lower == b"configure_file" && self.unit_configures_in_place(args) {
            // The scope drops the stamps of the output, and the output is also the
            // template, so no stamp would check the template.
            units.mark_opaque("configure_file() output is its input".into());
            return UnitBuiltinScope::default();
        }
        if let Some(kind) = write {
            let listfile = (lower == b"configure_file").then(|| {
                let dir = self.project.dir(self.current_dir_id());
                (self.project.mutations(), dir.listfiles.len())
            });
            return UnitBuiltinScope {
                cache: false,
                write: Some(units.log.begin_write_scope(kind)),
                listfile,
            };
        }
        let names: Vec<&[u8]> = match lower {
            b"set" if has(b"CACHE") => first.into_iter().collect(),
            b"unset" if has(b"CACHE") => first.into_iter().collect(),
            b"option" => first.into_iter().collect(),
            b"mark_as_advanced" => args
                .iter()
                .map(|arg| arg.value.as_slice())
                .filter(|name| !matches!(*name, b"CLEAR" | b"FORCE"))
                .collect(),
            _ => return UnitBuiltinScope::default(),
        };
        for name in &names {
            self.note_unit_cache_read(name);
        }
        // The command can change each named entry through any cache access, so the
        // unit records the final state of each one.
        units.each_frame(|frame| {
            for name in &names {
                if !frame.cache_written.contains(*name) {
                    frame.cache_written.insert((*name).into());
                }
            }
        });
        units
            .cache_scope
            .set(units.cache_scope.get().saturating_add(1));
        UnitBuiltinScope {
            cache: true,
            write: None,
            listfile: None,
        }
    }

    /// End the scopes that [`Self::unit_check_builtin`] opened.
    /// Open the file write scope of a built-in command that runs outside each unit,
    /// for the root frame of the no-op record. The root frame then holds the write
    /// as an effect, as a unit frame does, and a no-op hit writes it again.
    fn noop_root_write_scope(&self, lower: &[u8], args: &[ExpandedArg]) -> UnitBuiltinScope {
        let Some(log) = self.replay.noop.log.as_ref() else {
            return UnitBuiltinScope::default();
        };
        if self.units().is_some_and(|units| units.paused.get() > 0) {
            return UnitBuiltinScope::default();
        }
        let first = args.first().map(|arg| arg.value.as_slice());
        let kind = match (lower, first) {
            (b"configure_file", _) | (b"file", Some(b"CONFIGURE")) => FileWriteScope::IfDifferent,
            (b"file", Some(b"WRITE" | b"APPEND")) => FileWriteScope::Always,
            (b"file", Some(b"MAKE_DIRECTORY")) => FileWriteScope::MakeDir,
            _ => return UnitBuiltinScope::default(),
        };
        if lower == b"configure_file" && self.unit_configures_in_place(args) {
            return UnitBuiltinScope::default();
        }
        UnitBuiltinScope {
            cache: false,
            write: Some(log.begin_write_scope(kind)),
            listfile: None,
        }
    }

    pub(crate) fn unit_builtin_done(&self, scope: UnitBuiltinScope) {
        let UnitBuiltinScope {
            cache,
            write,
            listfile,
        } = scope;
        // Dropping the guard ends the file write scope in the innermost frame.
        drop(write);
        if cache {
            self.unit_cache_scope_end();
        }
        if let Some((mutations, listfiles)) = listfile {
            self.unit_note_configured_template(mutations, listfiles);
        }
    }

    fn unit_cache_scope_end(&self) {
        if let Some(units) = self.units() {
            units
                .cache_scope
                .set(units.cache_scope.get().saturating_sub(1));
        }
    }

    /// `configure_file()` appends its template to the listfiles of the current
    /// directory through one counted model access. When that access is the only
    /// model change of the command, a [`UnitEffect::Listfile`] effect describes it,
    /// so the access does not make the units opaque.
    fn unit_note_configured_template(&self, mutations: u64, listfiles: usize) {
        let Some(units) = self.units().filter(|units| units.active()) else {
            return;
        };
        let dir = self.project.dir(self.current_dir_id());
        if self.project.mutations() != mutations.wrapping_add(1)
            || dir.listfiles.len() != listfiles.saturating_add(1)
        {
            return;
        }
        let Some(template) = dir.listfiles.last().cloned() else {
            return;
        };
        self.note_unit_listfile_effect(&template);
        units.each_frame(|frame| {
            frame.model_mutations = frame.model_mutations.wrapping_add(1);
        });
    }

    /// Check that `configure_file(<input> <output>)` writes its own input. The paths
    /// resolve as in `configure_file()`: the input against the current source
    /// directory, the output against the current binary directory, and an output
    /// that is an existing directory gets the file name of the input.
    fn unit_configures_in_place(&self, args: &[ExpandedArg]) -> bool {
        let ([input, output, ..], Some(units)) = (args, self.units()) else {
            return false;
        };
        let input = path::to_native(&input.value);
        let source = normalize(&if input.is_absolute() {
            input
        } else {
            self.current_source_dir().join(input)
        });
        let mut dest = normalize(
            &self
                .current_binary_dir()
                .join(path::to_native(&output.value)),
        );
        if units
            .base
            .metadata(&dest, Follow::Yes)
            .is_ok_and(|metadata| metadata.kind == FileKind::Dir)
            && let Some(name) = source.file_name()
        {
            dest.push(name);
        }
        source == dest
    }

    /// Check that a file effect can apply: its path is absolute, and the entry at the
    /// path is missing or has the `kind` that the effect writes.
    fn unit_file_target_ok(&self, path: &[u8], kind: FileKind) -> bool {
        let Some(units) = self.units() else {
            return false;
        };
        let native = path::to_native(path);
        if !native.is_absolute() {
            return false;
        }
        match units.base.metadata(&native, Follow::Yes) {
            Ok(metadata) => metadata.kind == kind,
            Err(error) => error.kind == std::io::ErrorKind::NotFound,
        }
    }

    /// Check that the replay can write a `configure_file()` output (an effect with a
    /// `mode`) in place. A live `configure_file()` writes a temporary file and
    /// renames it, so it replaces a symbolic link or a read-only file. The replay
    /// writes the file in place, so the unit runs live when the entry at the path is
    /// a symbolic link, or a read-only file that the replay must write.
    fn unit_replace_target_ok(&self, path: &[u8], kind: WriteKind, bytes: &[u8]) -> bool {
        let Some(units) = self.units() else {
            return false;
        };
        let native = path::to_native(path);
        match units.base.metadata(&native, Follow::No) {
            Ok(metadata) if metadata.kind != FileKind::File => false,
            Ok(metadata) if metadata.mode & 0o200 == 0 => {
                kind == WriteKind::IfDifferent
                    && units
                        .base
                        .read(
                            &native,
                            ReadRange::All {
                                limit: bytes.len() as u64,
                            },
                        )
                        .is_ok_and(|old| old == bytes)
            }
            Ok(_) => true,
            Err(error) => error.kind == std::io::ErrorKind::NotFound,
        }
    }

    /// Apply a file effect through the interpreter host, and give it to the parent
    /// units. A failed write is a configure error, as in a live run.
    fn unit_apply_file(&mut self, effect: &UnitEffect) {
        let Some(log) = self.units().map(|units| Arc::clone(&units.log)) else {
            return;
        };
        let host = Arc::clone(&self.config.host);
        let result = {
            let _scope = log.begin_write_scope(FileWriteScope::Replay);
            apply_file_effect(host.as_ref(), effect)
        };
        log.with_top(|frame| frame.add_writes(std::iter::once(effect)));
        if let Err(error) = result {
            let path = match effect {
                UnitEffect::WriteFile { path, .. } | UnitEffect::MakeDir { path } => {
                    path.as_slice()
                }
                _ => b"",
            };
            self.error_no_location(
                format!(
                    "Cannot replay the file write of {}: {error}",
                    String::from_utf8_lossy(path)
                )
                .into(),
            );
        }
    }

    /// `cmake_language()` expands its own arguments, so check the raw first argument.
    fn unit_language_allowed(&self) -> bool {
        let Some((cmds, index)) = &self.cur_cmd else {
            return false;
        };
        let Some(cmd) = cmds.get(*index) else {
            return false;
        };
        let words: Vec<&[u8]> = cmd.args.iter().map(|arg| arg.text.as_slice()).collect();
        if words.iter().any(|word| word.contains(&b'$')) {
            return false;
        }
        match words.first() {
            Some(&(b"CALL" | b"EVAL" | b"GET_MESSAGE_LOG_LEVEL")) => true,
            Some(&b"DEFER") => !words
                .iter()
                .any(|word| matches!(*word, b"DIRECTORY" | b"CANCEL_CALL")),
            _ => false,
        }
    }

    /// `true` when a unit can start here.
    fn unit_eligible(&self) -> bool {
        let Some(units) = self.units() else {
            return false;
        };
        units.paused.get() == 0
            && units
                .frames
                .try_borrow()
                .is_ok_and(|frames| frames.len() < MAX_DEPTH)
            && self.can_replay()
            && !self.debug_attached
            && self.usage.is_none()
            && self.dry_run.is_none()
            && self.command_profiler.is_none()
            && self.non_stock_var_guard.is_none()
            && !self.unwinding_package
            && !self.hooks.running_deferred
            && self
                .replay
                .setup
                .as_ref()
                .is_some_and(|setup| !setup.blocks())
    }

    fn unit_entry_context(
        &self,
        kind: &UnitKind,
        callee: Option<&Arc<UserCommand>>,
    ) -> EntryContext {
        let units = self.units();
        let mut h = JournalHasher::new(b"unit-entry");
        h.field(
            1,
            units.map_or([0; 32], |u| *u.options.as_bytes()).as_slice(),
        );
        if let Some(callee) = callee {
            h.field(2, self.user_command_digest(callee).as_bytes());
        }
        h.u32(3, self.depth);
        h.u32(4, self.block_depth);
        h.u32(5, self.recursion_limit());
        h.field(6, self.vars.shape_digest().as_bytes());
        h.usize(7, self.current_dir_id().index());
        h.usize(8, self.dir_stack.len());
        h.bool(9, self.dir_frame().defer.is_some());
        h.bool(10, self.root_frame.defer.is_some());
        h.usize(11, self.listfiles.len());
        for file in &self.listfiles {
            h.field(12, file);
        }
        h.field(
            13,
            PropertyOrigin::new(self.current_binary_dir(), &self.bt)
                .digest()
                .as_bytes(),
        );
        for (name, watches) in &self.hooks.watches {
            h.field(14, name);
            h.debug_stream(15, watches);
        }
        h.usize(16, self.checks.len());
        for check in &self.checks {
            h.field(17, check);
        }
        for callee in &self.warned_cmp0219 {
            h.field(18, callee);
        }
        h.usize(19, self.package_file_depth);
        h.u32(20, self.loop_blocks.last().copied().unwrap_or(0));
        h.usize(21, self.call_frames.len());
        h.bool(22, matches!(kind, UnitKind::Directory));
        h.bool(23, self.show_log_context);
        let (policies, diag) = self.unit_policy_digests();
        EntryContext {
            wefti: units.map_or_else(|| JournalDigest::from_bytes([0; 32]), |u| u.executable),
            policies,
            diag,
            flags: h.finish(),
            log_level: self.log_level.map_or(255, |level| level as u8),
        }
    }

    /// The digests of the policy stack and of the diagnostic stack.
    fn unit_policy_digests(&self) -> (JournalDigest, JournalDigest) {
        let mut policies = JournalHasher::new(b"unit-entry-policies");
        policies.layered_policies(1, &self.policies);
        let mut diags = JournalHasher::new(b"unit-entry-diags");
        diags.layered_diags(1, &self.diags);
        (policies.finish(), diags.finish())
    }

    fn checks_digest(&self) -> JournalDigest {
        let mut hash = JournalHasher::new(b"unit-checks");
        for check in &self.checks {
            hash.field(1, check);
        }
        hash.finish()
    }

    /// The live digest of an entry read.
    fn unit_read_value(&self, read: &UnitRead) -> Option<JournalDigest> {
        match read {
            UnitRead::Variable(name) => self.vars.unit_read_digest(name),
            UnitRead::Cache(name) => self.project.cache.get(name).map(CacheRecord::digest_of),
            UnitRead::Command(name) => self.command_digest(name),
            UnitRead::Target(name) => self.unit_target(name),
            UnitRead::Test(name) => self.unit_test(name),
            UnitRead::DeferQueue(binary) => self.defer_queue_digest(binary),
            UnitRead::DeferCounter => {
                Some(JournalDigest::hash(&self.hooks.next_defer_id.to_le_bytes()))
            }
            UnitRead::GlobalProperty(name) => self.unit_global_property(name),
        }
    }

    /// Start a unit at a boundary.
    pub(crate) fn unit_begin(&mut self, boundary: UnitBoundary<'_>) -> UnitStart {
        if !self.unit_eligible() {
            return UnitStart::Off;
        }
        let (kind, callee) = match boundary {
            UnitBoundary::Directory => (UnitKind::Directory, None),
            UnitBoundary::Include(file) => (
                UnitKind::Include {
                    file: path::to_native(file),
                },
                None,
            ),
            UnitBoundary::Call(user, args) => {
                let is_nested_call = self.units().is_some_and(|units| {
                    units.frames.try_borrow().is_ok_and(|frames| {
                        frames
                            .iter()
                            .any(|frame| matches!(frame.key.kind, UnitKind::Call { .. }))
                    })
                });
                if is_nested_call {
                    return UnitStart::Off;
                }
                let mut hash = JournalHasher::new(b"unit-call-args");
                hash.usize(1, args.len());
                for arg in args {
                    hash.field(2, &arg.value);
                }
                let file = self
                    .bt
                    .top()
                    .map(|frame| path::to_native(&frame.file))
                    .unwrap_or_default();
                (
                    UnitKind::Call {
                        name: wefti_base::fold_command_name(&user.name).to_vec(),
                        site: CallSite {
                            file,
                            line: self.cur_line,
                            args: hash.finish(),
                        },
                    },
                    Some(user),
                )
            }
        };
        self.pause_units();
        let entry = self.unit_entry_context(&kind, callee);
        let binary_dir = self.current_binary_dir();
        let source_dir = self.current_source_dir();
        self.resume_units();
        let Some(units) = self.replay.units.as_deref_mut() else {
            return UnitStart::Off;
        };
        let counter = units
            .ordinals
            .entry((binary_dir.clone(), source_dir.clone(), kind.clone()))
            .or_insert(0);
        let ordinal = *counter;
        *counter = counter.saturating_add(1);
        let key = UnitKey {
            binary_dir,
            source_dir,
            kind,
            ordinal,
        };
        let hits_allowed = self
            .replay
            .setup
            .as_ref()
            .is_some_and(|setup| !setup.blocks_hits());
        let candidate = if hits_allowed {
            self.unit_candidate(&key, &entry)
        } else {
            None
        };
        let mut shadow_of = None;
        if let Some((index, prepared)) = candidate {
            if self.units().is_some_and(|units| units.shadow) {
                shadow_of = Some(index);
            } else {
                self.unit_replay(index, prepared);
                return UnitStart::Replayed;
            }
        } else if self
            .units()
            .is_some_and(|units| units.index.contains_key(&key))
            && let Some(units) = self.replay.units.as_deref_mut()
        {
            units.stats.misses += 1;
        }
        self.unit_push(key, entry, shadow_of);
        UnitStart::Live
    }

    fn unit_push(&mut self, key: UnitKey, entry: EntryContext, shadow_of: Option<usize>) {
        let started = self
            .units()
            .filter(|units| units.explain.is_some())
            .map(|units| units.base.monotonic());
        let listfiles = match &key.kind {
            UnitKind::Include { file } => vec![file.clone()],
            UnitKind::Directory => Vec::new(),
            UnitKind::Call { .. } => Vec::new(),
        };
        let frame = UnitFrame {
            key,
            entry,
            shadow_of,
            reads: Default::default(),
            read_count: 0,
            cache_written: BTreeSet::new(),
            commands_defined: BTreeSet::new(),
            events: Vec::new(),
            children: Vec::new(),
            listfiles,
            opaque: None,
            has_setup: false,
            model_mutations: self.project.mutations(),
            diagnostics: self.engine.diagnostics().len(),
            log_len: self.configure_log.len(),
            checks: self.checks_digest(),
            defer_next: self.hooks.next_defer_id,
            deferred_dirs: BTreeSet::new(),
            used: BTreeSet::new(),
            started,
        };
        let Some(units) = self.replay.units.as_deref() else {
            return;
        };
        if let Ok(mut frames) = units.frames.try_borrow_mut() {
            frames.push(frame);
        }
        units.log.push();
        self.vars.begin_unit();
    }

    /// Record the listfile of a directory unit after its key is known.
    pub(crate) fn note_unit_listfile(&self, file: &[u8]) {
        if let Some(units) = self.units()
            && let Ok(mut frames) = units.frames.try_borrow_mut()
            && let Some(frame) = frames.last_mut()
            && matches!(frame.key.kind, UnitKind::Directory)
            && frame.listfiles.is_empty()
        {
            frame.listfiles.push(path::to_native(file));
        }
    }

    /// Find a previous record for `key` and check it at this entry.
    fn unit_candidate(&mut self, key: &UnitKey, entry: &EntryContext) -> Option<(usize, Prepared)> {
        let units = self.units()?;
        let index = *units.index.get(key)?;
        let archive = Arc::clone(units.previous.as_ref()?);
        let record = archive.records.get(index)?;
        if record.opaque || record.has_setup || record.entry != *entry {
            return None;
        }
        if !record.host.iter().all(|stamp| units.stamp_holds(stamp)) {
            return None;
        }
        self.pause_units();
        let reads_hold = record
            .state
            .iter()
            .all(|(read, value)| self.unit_read_value(read) == *value);
        let budget_holds = usize::try_from(record.peak)
            .is_ok_and(|peak| self.vars.live_bytes().saturating_add(peak) <= self.live_limit());
        self.resume_units();
        if !reads_hold || !budget_holds {
            return None;
        }
        let prepared = self.unit_prepare(archive.effects_of(record))?;
        Some((index, prepared))
    }

    /// Check that each effect can apply, and rebuild the command definitions.
    fn unit_prepare(&mut self, effects: &[UnitEffect]) -> Option<Prepared> {
        let mut prepared = Prepared {
            commands: Vec::new(),
            defer_dirs: Vec::new(),
        };
        let limit = self.config.limits.max_value_bytes;
        let mut cache_growth = 0_usize;
        for effect in effects {
            match effect {
                UnitEffect::Variable { scope, value, .. } => {
                    if *scope as usize >= self.vars.depth()
                        || value.as_ref().is_some_and(|value| value.len() > limit)
                    {
                        return None;
                    }
                }
                UnitEffect::Cache { name, entry } => {
                    let entry = match entry {
                        Some(record) => Some(record.restore()?),
                        None => None,
                    };
                    if let Some(entry) = entry {
                        let cache = &mut self.project.untracked_mut().cache;
                        let before = cache.bytes();
                        let after = cache.bytes_after_insert(name, &entry);
                        cache_growth = cache_growth.saturating_add(after.saturating_sub(before));
                        if before.saturating_add(cache_growth) > self.config.limits.max_cache_bytes
                        {
                            return None;
                        }
                    }
                }
                UnitEffect::Command(record) => {
                    prepared.commands.push(self.unit_rebuild_command(record)?);
                }
                UnitEffect::Defer(record) => {
                    record.arguments()?;
                    prepared.defer_dirs.push(self.frame_dir(&record.dir)?);
                }
                UnitEffect::WriteFile {
                    path,
                    kind,
                    mode,
                    bytes,
                    ..
                } => {
                    if !self.unit_file_target_ok(path, FileKind::File)
                        || (mode.is_some() && !self.unit_replace_target_ok(path, *kind, bytes))
                    {
                        return None;
                    }
                }
                UnitEffect::MakeDir { path } => {
                    if !self.unit_file_target_ok(path, FileKind::Dir) {
                        return None;
                    }
                }
                UnitEffect::DirectoryMacro { .. }
                | UnitEffect::DeferCounter { .. }
                | UnitEffect::Output { .. }
                | UnitEffect::MarkUsed { .. }
                | UnitEffect::Listfile { .. } => {}
            }
        }
        Some(prepared)
    }

    /// Rebuild a user command from its defining file.
    fn unit_rebuild_command(&mut self, record: &CommandRecord) -> Option<Arc<UserCommand>> {
        let policies = unpack_policies(&record.policies)?;
        let diags = unpack_diags(&record.diags)?;
        let code = self.parse_file(&record.file)?;
        let opener = if record.macro_kind {
            b"macro".as_slice()
        } else {
            b"function".as_slice()
        };
        let body = code.cmds.iter().enumerate().find_map(|(index, cmd)| {
            if cmd.lower.as_slice() != opener || cmd.line != record.line {
                return None;
            }
            let body = code.slice(index + 1, code.end_of(index));
            (body_digest(&body.cmds) == record.body && *body.file == *record.file).then_some(body)
        })?;
        let params: Vec<BString> = record
            .params
            .iter()
            .map(|param| BString::from(param.as_slice()))
            .collect();
        let formal_patterns = if record.macro_kind {
            params
                .iter()
                .map(|param| crate::util::cat(&[b"${", param, b"}"]))
                .collect()
        } else {
            Vec::new()
        };
        let file_dir = crate::util::filename_path(&body.file);
        Some(Arc::new(UserCommand {
            kind: if record.macro_kind {
                UserCommandKind::Macro
            } else {
                UserCommandKind::Function
            },
            name: BString::from(record.name.as_slice()),
            params,
            formal_patterns,
            body,
            file_dir,
            line: record.line,
            line_str: record.line.to_string().into(),
            policies,
            diags,
        }))
    }

    /// Replay a checked record: give its reads and stamps to the parent units, apply
    /// its effects, and keep it in the new archive.
    fn unit_replay(&mut self, index: usize, prepared: Prepared) {
        // The previous archive is shared: the record and its effects are not copied.
        let Some(archive) = self
            .units()
            .and_then(|units| units.previous.as_ref().map(Arc::clone))
        else {
            return;
        };
        let Some(record) = archive.records.get(index) else {
            return;
        };
        let effects = archive.effects_of(record);
        // The parents read what the unit read, in the state at its entry.
        for (read, _) in &record.state {
            match read {
                UnitRead::Variable(name) => self.vars.observe(name),
                UnitRead::Cache(name) => self.note_unit_cache_read(name),
                UnitRead::Command(name) => self.note_unit_command(name),
                UnitRead::Target(name) => self.note_unit_target(name),
                UnitRead::Test(name) => self.note_unit_test(name),
                UnitRead::DeferQueue(binary) => {
                    if let Some(dir) = self.frame_dir(binary) {
                        self.note_unit_defer_queue(dir);
                    }
                }
                UnitRead::DeferCounter => self.note_unit_defer_counter(),
                UnitRead::GlobalProperty(name) => self.note_unit_global_property(name),
            }
        }
        if let Some(units) = self.units() {
            units.log.with_top(|frame| frame.add_stamps(&record.host));
        }
        if let Some(digests) = &mut self.replay.listfile_digests {
            for stamp in &record.host {
                if let JournalStamp::FileHash { path: file, digest } = stamp
                    && record.listfiles.contains(file)
                {
                    digests.insert(wefti_host::path::from_native_cmake(file), *digest);
                }
            }
        }
        self.unit_apply(effects, prepared);
        let kept = self
            .replay
            .units
            .as_deref_mut()
            .and_then(|units| units.retain(index));
        let replayed = 1 + count_nested(&archive, record);
        if let Some(units) = self.replay.units.as_deref_mut() {
            units.stats.hits += 1;
            units.stats.replayed += replayed;
            if let Ok(mut frames) = units.frames.try_borrow_mut()
                && let Some(parent) = frames.last_mut()
            {
                match kept {
                    Some(kept) => parent.children.push(kept),
                    None => {
                        parent.opaque.get_or_insert("archive budget".into());
                    }
                }
                parent.listfiles.extend(record.listfiles.iter().cloned());
            }
        }
        self.replay.hits += record.listfiles.len() as u64;
        self.replay
            .replayed_listfiles
            .extend(record.listfiles.iter().cloned());
    }

    fn unit_apply(&mut self, effects: &[UnitEffect], prepared: Prepared) {
        let mut commands = prepared.commands.into_iter();
        let mut defer_dirs = prepared.defer_dirs.into_iter();
        let limit = self.live_limit();
        for effect in effects {
            match effect {
                UnitEffect::Variable { scope, name, value } => {
                    let binding = match value {
                        Some(value) => Binding::Set(value.as_slice().into()),
                        None => Binding::Unset,
                    };
                    if self
                        .vars
                        .bind_at(*scope as usize, name, binding, limit)
                        .is_err()
                    {
                        self.report_variable_budget();
                        return;
                    }
                }
                UnitEffect::Cache { name, entry } => {
                    if let Some(units) = self.units() {
                        units
                            .cache_scope
                            .set(units.cache_scope.get().saturating_add(1));
                    }
                    self.note_unit_cache_write(name);
                    match entry.as_ref().and_then(CacheRecord::restore) {
                        Some(entry) => {
                            self.project
                                .untracked_mut()
                                .cache
                                .insert(name.as_slice().into(), entry);
                        }
                        None => {
                            self.project.untracked_mut().cache.remove(name);
                        }
                    }
                    self.unit_cache_scope_end();
                }
                UnitEffect::Command(_) => {
                    if let Some(user) = commands.next() {
                        self.add_scripted_command(user);
                    }
                }
                UnitEffect::DirectoryMacro { name } => {
                    let dir = self.current_dir_id();
                    self.project
                        .untracked_mut()
                        .dir_mut(dir)
                        .props
                        .append(BString::from("MACROS"), name);
                    self.note_unit_macro(name);
                }
                UnitEffect::Defer(record) => {
                    let (Some(dir), Some(args)) = (defer_dirs.next(), record.arguments()) else {
                        continue;
                    };
                    let saved_line = std::mem::replace(&mut self.cur_line, record.line);
                    self.push_deferred_call(
                        dir,
                        record.id.as_slice().into(),
                        Arc::from(record.file.as_slice()),
                        &record.command,
                        args,
                        record.line,
                    );
                    self.cur_line = saved_line;
                    self.note_unit_defer(dir);
                }
                UnitEffect::DeferCounter { next } => self.hooks.next_defer_id = *next,
                UnitEffect::Output { stream, bytes } => {
                    let stream = if *stream == STDOUT {
                        wefti_host::Stream::Stdout
                    } else {
                        wefti_host::Stream::Stderr
                    };
                    self.config.host.write_out(stream, bytes);
                }
                UnitEffect::MarkUsed { name } => self.record_variable_access(name),
                UnitEffect::Listfile { path } => self.record_list_file(path),
                UnitEffect::WriteFile { .. } | UnitEffect::MakeDir { .. } => {
                    self.unit_apply_file(effect);
                }
            }
        }
    }

    /// End the innermost unit after its body ran live. `ok` is `false` after an error
    /// or an unusual flow result.
    pub(crate) fn unit_end(&mut self, ok: bool) {
        let Some(units) = self.replay.units.as_deref() else {
            return;
        };
        let Some(mut frame) = units.frames.try_borrow_mut().ok().and_then(|mut f| f.pop()) else {
            return;
        };
        let host = units.log.pop();
        let vars = self.vars.end_unit();
        if !ok || self.fatal || self.cmd_failed {
            frame.opaque.get_or_insert("unit failed".into());
        }
        if !self.can_replay() {
            frame.opaque.get_or_insert("replay disabled".into());
        }
        if let Some(reason) = vars.opaque {
            frame.opaque.get_or_insert(reason.into());
        }
        if let Some(reason) = host.opaque.or(host.unit_opaque) {
            frame.opaque.get_or_insert(reason.into());
        }
        if self.project.mutations() != frame.model_mutations {
            frame
                .opaque
                .get_or_insert("untracked project model change".into());
        }
        if self.engine.diagnostics().len() != frame.diagnostics {
            frame.opaque.get_or_insert("diagnostic".into());
        }
        if self.configure_log.len() != frame.log_len {
            frame.opaque.get_or_insert("configure log".into());
        }
        if self.checks_digest() != frame.checks {
            frame.opaque.get_or_insert("check stack changed".into());
        }
        let (policies, diag) = self.unit_policy_digests();
        let log_level = self.log_level.map_or(255, |level| level as u8);
        if policies != frame.entry.policies {
            frame.opaque.get_or_insert("policy stack changed".into());
        }
        if diag != frame.entry.diag || log_level != frame.entry.log_level {
            frame
                .opaque
                .get_or_insert("diagnostic state changed".into());
        }
        let mut effects = std::mem::take(&mut frame.events);
        for (stream, bytes) in &host.output {
            effects.push(UnitEffect::Output {
                stream: *stream,
                bytes: bytes.clone(),
            });
        }
        effects.extend(host.write_effects());
        for (scope, name, binding) in &vars.writes {
            effects.push(UnitEffect::Variable {
                scope: *scope,
                name: name.to_vec(),
                value: match binding {
                    Binding::Set(value) => Some(value.to_vec()),
                    Binding::Unset => None,
                },
            });
        }
        for name in &frame.cache_written {
            effects.push(UnitEffect::Cache {
                name: name.to_vec(),
                entry: self.project.cache.get(name).map(CacheRecord::capture),
            });
        }
        if self.hooks.next_defer_id != frame.defer_next {
            effects.push(UnitEffect::DeferCounter {
                next: self.hooks.next_defer_id,
            });
        }
        for name in &frame.used {
            effects.push(UnitEffect::MarkUsed {
                name: name.to_vec(),
            });
        }
        let mut state: Vec<(UnitRead, Option<JournalDigest>)> =
            Vec::with_capacity(vars.reads.len().saturating_add(frame.read_count));
        state.extend(
            vars.reads
                .into_iter()
                .map(|(name, value)| (UnitRead::Variable(name.to_vec()), value)),
        );
        for (kind, reads) in ReadKind::ALL.into_iter().zip(frame.reads) {
            state.extend(
                reads
                    .into_iter()
                    .map(|(name, value)| (kind.read(name.to_vec()), value)),
            );
        }
        let record = UnitRecord {
            key: frame.key,
            entry: frame.entry,
            host: host.stamps.values().cloned().collect(),
            state,
            effects: 0..0,
            children: Vec::new(),
            effect_digest: effect_digest(&effects),
            output_digest: output_digest(&effects),
            opaque: frame.opaque.is_some(),
            has_setup: frame.has_setup,
            listfiles: frame.listfiles,
            peak: vars.peak as u64,
        };
        let opaque = frame.opaque.take();
        self.unit_shadow_check(frame.shadow_of, &record, opaque.as_deref());
        let Some(units) = self.replay.units.as_deref_mut() else {
            return;
        };
        let parent_absorb = |units: &UnitEngine, host: HostFrame| {
            units.log.with_top(|parent| parent.absorb(host));
        };
        let listfiles = record.listfiles.clone();
        let stored = match &opaque {
            None => {
                units.stats.recorded += 1;
                units.store(record, frame.children, effects)
            }
            Some(reason) => {
                units.stats.opaque += 1;
                units.note_opaque(reason.clone(), frame.started);
                None
            }
        };
        parent_absorb(units, host);
        if let Ok(mut frames) = units.frames.try_borrow_mut()
            && let Some(parent) = frames.last_mut()
        {
            match (opaque, stored) {
                (Some(reason), _) => {
                    parent.opaque.get_or_insert(reason);
                }
                (None, Some(index)) => parent.children.push(index),
                (None, None) => {
                    parent.opaque.get_or_insert("archive budget".into());
                }
            }
            parent.listfiles.extend(listfiles);
        }
    }

    /// Compare a shadow run with the record that would have replayed.
    fn unit_shadow_check(
        &mut self,
        shadow_of: Option<usize>,
        live: &UnitRecord,
        opaque: Option<&str>,
    ) {
        let Some(index) = shadow_of else {
            return;
        };
        let Some(units) = self.replay.units.as_deref_mut() else {
            return;
        };
        let Some(archived) = units
            .previous
            .as_ref()
            .and_then(|archive| archive.records.get(index))
        else {
            return;
        };
        let mismatch = if let Some(reason) = opaque {
            Some(format!("the live run is opaque ({reason})"))
        } else if archived.effect_digest != live.effect_digest {
            Some("the effects differ".to_owned())
        } else if archived.output_digest != live.output_digest {
            Some("the output differs".to_owned())
        } else {
            None
        };
        match mismatch {
            None => units.stats.shadow_verified += 1,
            Some(detail) => {
                let message = format!(
                    "WEFTI_REPLAY_SHADOW mismatch in unit {}: {detail}. A replay read hook \
                     missed an input of this unit.",
                    describe_key(&live.key)
                );
                units.shadow_failures.push(message.clone());
                self.error_no_location(message.into());
            }
        }
    }

    /// Statistics of the hierarchical replay units of the last incremental configure.
    #[must_use]
    pub fn replay_unit_stats(&self) -> UnitReplayStats {
        self.replay.unit_stats
    }

    /// The `WEFTI_REPLAY_SHADOW` mismatches of the last incremental configure.
    #[must_use]
    pub fn replay_shadow_mismatches(&self) -> &[String] {
        &self.replay.shadow_failures
    }

    /// Run each replayable unit live and compare it with its record
    /// (`WEFTI_REPLAY_SHADOW=1`). `None` reads the environment variable.
    pub fn set_replay_shadow(&mut self, shadow: Option<bool>) {
        self.replay.shadow = shadow;
    }

    /// Count the opaque units of each incremental configure by reason, and print a
    /// summary on standard error at the end of the configure
    /// (`WEFTI_REPLAY_EXPLAIN=1`). `None` reads the environment variable.
    pub fn set_replay_explain(&mut self, explain: Option<bool>) {
        self.replay.explain = explain;
    }

    /// The opaque units of the last incremental configure by reason, most units
    /// first. Empty unless `WEFTI_REPLAY_EXPLAIN=1` (or
    /// [`Self::set_replay_explain`]) was on.
    #[must_use]
    pub fn replay_opaque_reasons(&self) -> &[OpaqueReasonCount] {
        &self.replay.opaque_reasons
    }
}

/// Apply a [`UnitEffect::WriteFile`] or [`UnitEffect::MakeDir`] effect to `host`.
///
/// A [`WriteKind::IfDifferent`] write leaves a file with the same content untouched,
/// so that the file keeps its modification time. A [`WriteKind::Always`] write
/// always writes. A write creates the parent directory when it is missing.
fn apply_file_effect(host: &dyn Host, effect: &UnitEffect) -> HostResult<()> {
    match effect {
        UnitEffect::WriteFile {
            path,
            kind,
            mode,
            bytes,
            ..
        } => {
            let native = path::to_native(path);
            let limit = bytes.len() as u64;
            let same = *kind == WriteKind::IfDifferent
                && host
                    .read(&native, ReadRange::All { limit })
                    .is_ok_and(|old| old == *bytes);
            if !same {
                if let Some(parent) = native.parent()
                    && !parent.as_os_str().is_empty()
                {
                    host.create_dir_all(parent)?;
                }
                host.write(&native, bytes, WriteMode::Truncate)?;
            }
            if let Some(mode) = *mode
                && host.metadata(&native, Follow::Yes)?.mode & 0o7777 != mode
            {
                host.set_permissions(&native, mode)?;
            }
            Ok(())
        }
        UnitEffect::MakeDir { path } => host.create_dir_all(&path::to_native(path)),
        _ => Ok(()),
    }
}

/// Remove `.` components and resolve `..` components lexically, as
/// `configure_file()` does with its input and output paths.
fn normalize(input: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let mut path = PathBuf::new();
    for part in input.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => match path.components().next_back() {
                Some(Component::Normal(_)) => {
                    path.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => path.push(part),
            },
            _ => path.push(part),
        }
    }
    path
}

/// Name the form of a command call that has no unit contract, such as
/// `file(GLOB CONFIGURE_DEPENDS)` or `string(TIMESTAMP)`.
///
/// The form keeps the subcommand of `string()`, `file()`, and `cmake_language()`,
/// and the keywords that make a form opaque. It never names a variable or a path,
/// so the explain summary has one line for each form.
fn command_form(lower: &[u8], args: &[ExpandedArg]) -> String {
    const FLAGS: [&[u8]; 4] = [b"CONFIGURE_DEPENDS", b"DIRECTORY", b"GLOBAL", b"CACHE"];
    let keyword = |word: &[u8]| {
        !word.is_empty()
            && word.len() <= 32
            && word
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
    };
    let mut words: Vec<&[u8]> = Vec::new();
    if matches!(lower, b"string" | b"file" | b"cmake_language") {
        words.push(match args.first() {
            Some(first) if keyword(&first.value) => first.value.as_slice(),
            Some(_) => b"?",
            None => b"",
        });
    }
    for flag in FLAGS {
        if args.iter().any(|arg| arg.value.as_slice() == flag) {
            words.push(flag);
        }
    }
    let words: Vec<&[u8]> = words.into_iter().filter(|word| !word.is_empty()).collect();
    format!(
        "{}({})",
        String::from_utf8_lossy(lower),
        String::from_utf8_lossy(&words.join(&b' '))
    )
}

/// The summary that `WEFTI_REPLAY_EXPLAIN=1` prints: one line for each opaque reason
/// with the unit count and the live time.
pub(super) fn explain_summary(stats: &UnitReplayStats, reasons: &[OpaqueReasonCount]) -> String {
    use std::fmt::Write as _;
    let mut out = format!(
        "-- WEFTI_REPLAY_EXPLAIN: {} opaque units, {} recorded, {} hits, {} misses\n",
        stats.opaque, stats.recorded, stats.hits, stats.misses
    );
    for reason in reasons {
        let millis = reason.nanos as f64 / 1e6;
        let _ = writeln!(
            out,
            "--   {:>8} units {:>12.1} ms  {}",
            reason.units, millis, reason.reason
        );
    }
    out
}

fn count_nested(archive: &UnitArchive, record: &UnitRecord) -> u64 {
    let mut count = 0_u64;
    let mut stack: Vec<u32> = record.children.clone();
    while let Some(child) = stack.pop() {
        count += 1;
        if let Some(child) = archive.records.get(child as usize) {
            stack.extend(child.children.iter().copied());
        }
        if count > MAX_RECORDS as u64 {
            break;
        }
    }
    count
}

fn describe_key(key: &UnitKey) -> String {
    let kind = match &key.kind {
        UnitKind::Directory => "directory".to_owned(),
        UnitKind::Include { file } => format!("include {}", file.display()),
        UnitKind::Call { name, site } => format!(
            "call {} at {}:{}",
            String::from_utf8_lossy(name),
            site.file.display(),
            site.line
        ),
    };
    format!(
        "{kind} (binary directory {}, ordinal {})",
        key.binary_dir.display(),
        key.ordinal
    )
}

#[cfg(test)]
#[path = "unit_tests.rs"]
mod tests;

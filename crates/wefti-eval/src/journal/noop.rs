//! R0: the no-op configure check before evaluation.
//!
//! After an incremental configure that succeeds, the journal can encode a no-op
//! record ([`NOOP_FILE`]). The record holds:
//!
//! - a key: the engine identity, the session options, the replay setup inputs, the
//!   initial cache, and the initial variables,
//! - a stamp of each host observation of the complete run, also of the replayed
//!   units, the setup environment, and the setup input files,
//! - the text that the run wrote to the standard streams,
//! - the files and directories that the run wrote,
//! - the generation digests (F0) of the final configure state.
//!
//! A later configure with the same key checks each stamp before evaluation
//! ([`Interp::check_noop_configure`]). When all stamps hold, the configure has the
//! same result as the recorded one, and [`Interp::apply_noop_hit`] writes the
//! the recorded text again and restores files when necessary.
//!
//! A listfile that the run only parsed (it read the file once for each parse) keeps
//! its metadata and a digest of its parsed commands. When its metadata changed, the
//! check reads and parses the file again, and compares the command digest. An edit
//! of a comment or of whitespace between arguments that keeps the line of each
//! command and argument keeps the digest. A file that the run also read as data
//! (`file(READ)`, `configure_file()`, and others) needs the same content.
//!
//! The record is written only when the configure is a fixed point: its final cache
//! equals its initial cache. A configure that reads the clock, runs a process,
//! replays a listfile region, or does another host operation that no stamp can
//! check writes no record. A clock read that gives only formatted text
//! (`string(TIMESTAMP)`) is not such a read: the check formats the clock again and
//! compares the text.
//!
//! A listfile region or a unit that replays gives its host stamps to the root
//! frame. A replayed unit also gives its file writes and its text, as a unit that
//! runs does. The record checks these stamps, and checks each file that a replay
//! stamped by content: the replay can have read the file as data. When the run
//! also parsed the file, the record keeps the metadata from before that read, so
//! the check reads the file only when the metadata changed.
//!
//! A process receipt replaces a system query with a result that is a function of
//! the host system fields, of files that the receipt check reads through the
//! recording host, and of the query arguments. The key holds the system fields,
//! and the root frame holds the file stamps, so a receipt does not stop the
//! record. A process that runs live makes the root frame opaque, except a
//! version query (`<program> --version` with no input): the check runs the same
//! request again and compares the result, and it runs only the make program of
//! the cache. A read of the whole environment gives a digest of the whole
//! environment. A unit with a version query or a whole environment read does not
//! replay, because a unit replay checks no process result.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use wefti_base::{BString, Limits};
use wefti_diag::source::SourceKind;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, HostError, Input, Metadata, Output, ReadRange, RunRequest,
    Stream, WriteMode, path,
};

use super::archive::{ArchiveError, Reader, Writer};
use super::effects::{CacheRecord, STDERR, STDOUT, UnitEffect};
use super::generation::GenerationDomainDigests;
use super::host::{
    FormattedTime, HostFrame, HostLog, RunTrack, VERSION_OUTPUT_LIMIT, VERSION_TIMEOUT,
    empty_redirects, environment_digest, run_output_digest,
};
use super::inputs::ReplaySetupInputs;
use super::trace::JournalHasher;
use super::{JournalDigest, JournalStamp, ReplayHost};
use crate::Interp;

/// The no-op record file, relative to the build directory.
pub const NOOP_FILE: &str = "CMakeFiles/wefti/noop.v1.bin";

/// First field of the record body.
const FORMAT: &[u8] = b"wefti-noop.v3";

/// Most stamps in one record.
const MAX_STAMPS: usize = 1 << 17;

/// Most output chunks in one record.
const MAX_OUTPUTS: usize = 1 << 16;

/// Most file effects in one record.
const MAX_WRITES: usize = 1 << 16;

/// A file time this close to the record time can hide a later edit with the same
/// time on a coarse file system. Such a file needs a content check.
const RACY_SECS: i64 = 2;

/// A nanosecond file time this close to the record time can hide a later edit in
/// the same clock tick. The file system clock ticks at most every 16 ms (Windows),
/// and can lag the wall clock by one tick (Linux): the margin covers both.
const RACY_FINE_NANOS: i64 = 100_000_000;

/// Why the last configure wrote no no-op record, or why a check missed.
pub type NoopReason = &'static str;

/// Exact metadata of a listfile, with the change time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NoopStat {
    kind: u8,
    len: u64,
    mtime: (i64, u32),
    ctime: Option<(i64, u32)>,
    mode: u32,
    dev: u64,
    ino: u64,
}

impl NoopStat {
    fn of(metadata: &Metadata) -> Self {
        Self {
            kind: match metadata.kind {
                FileKind::File => 1,
                FileKind::Dir => 2,
                FileKind::Symlink => 3,
                FileKind::Other => 4,
            },
            len: metadata.len,
            mtime: (metadata.mtime.secs, metadata.mtime.nanos),
            ctime: metadata.ctime.map(|time| (time.secs, time.nanos)),
            mode: metadata.mode,
            dev: metadata.dev,
            ino: metadata.ino,
        }
    }

    /// `true` when a file time is too close to `recorded_at` to prove that the
    /// content did not change after the stat. Each stat of the record occurred
    /// after `recorded_at`.
    ///
    /// A later edit gets a later file time, except in the same clock tick. A file
    /// time with zero nanoseconds can come from a file system that keeps whole
    /// seconds: then each time in the last [`RACY_SECS`] is racy. Else each time in
    /// the last [`RACY_FINE_NANOS`] is racy. A time after `recorded_at` is always
    /// racy.
    fn racy(&self, recorded_at: (i64, u32)) -> bool {
        let newest = self.ctime.map_or(self.mtime, |ctime| ctime.max(self.mtime));
        let coarse = self.mtime.1 == 0 || self.ctime.is_some_and(|time| time.1 == 0);
        if coarse || recorded_at.1 == 0 {
            return newest.0 >= recorded_at.0.saturating_sub(RACY_SECS);
        }
        nanos_since_epoch(newest)
            >= nanos_since_epoch(recorded_at).saturating_sub(i128::from(RACY_FINE_NANOS))
    }

    fn write(&self, out: &mut Writer) {
        out.u8(self.kind);
        out.varint(self.len);
        out.i64(self.mtime.0);
        out.u32(self.mtime.1);
        match self.ctime {
            None => out.u8(0),
            Some((secs, nanos)) => {
                out.u8(1);
                out.i64(secs);
                out.u32(nanos);
            }
        }
        out.u32(self.mode);
        out.varint(self.dev);
        out.varint(self.ino);
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        Ok(Self {
            kind: input.u8()?,
            len: input.varint()?,
            mtime: (input.i64()?, input.u32()?),
            ctime: match input.u8()? {
                0 => None,
                1 => Some((input.i64()?, input.u32()?)),
                _ => return Err(ArchiveError::Malformed),
            },
            mode: input.u32()?,
            dev: input.varint()?,
            ino: input.varint()?,
        })
    }
}

/// A file time as nanoseconds since the epoch.
fn nanos_since_epoch((secs, nanos): (i64, u32)) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(nanos)
}

/// A listfile as the run parsed it: the metadata before the read, the content
/// digest, and the command digest ([`token_digest`]).
pub(super) struct ParsedListfile {
    /// `None` when the run could not stat the file before the read.
    stat: Option<NoopStat>,
    content: JournalDigest,
    tokens: Option<JournalDigest>,
}

/// One observation that a later configure checks.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NoopStamp {
    /// A host observation with its own check.
    Host(JournalStamp),
    /// A listfile that the run only parsed.
    Listfile {
        path: PathBuf,
        stat: NoopStat,
        content: JournalDigest,
        /// Digest of the parsed commands. `None` when the parse gave warnings or
        /// failed: then only the same content holds.
        tokens: Option<JournalDigest>,
    },
    /// The entry kind of a path whose metadata the run used only for its kind.
    /// `None` marks a missing path.
    Kind {
        path: PathBuf,
        follow: bool,
        kind: Option<u8>,
    },
    /// The whole environment ([`environment_digest`]).
    Environment(JournalDigest),
    /// The digest of the make program's version response.
    Query(JournalDigest),
    /// A formatted clock read ([`FormattedTime`]). The check formats the clock
    /// again, and compares the text.
    FormattedTime(FormattedTime),
}

fn kind_code(kind: FileKind) -> u8 {
    match kind {
        FileKind::File => 1,
        FileKind::Dir => 2,
        FileKind::Symlink => 3,
        FileKind::Other => 4,
    }
}

fn read_write(input: &mut Reader<'_>) -> Result<UnitEffect, ArchiveError> {
    match UnitEffect::read(input)? {
        effect @ (UnitEffect::WriteFile { .. } | UnitEffect::MakeDir { .. }) => Ok(effect),
        _ => Err(ArchiveError::Malformed),
    }
}

impl NoopStamp {
    fn write(&self, out: &mut Writer) {
        match self {
            Self::Host(stamp) => {
                out.u8(1);
                stamp.write_v2(out);
            }
            Self::Listfile {
                path: file,
                stat,
                content,
                tokens,
            } => {
                out.u8(2);
                out.str(&path::from_native(file));
                stat.write(out);
                out.digest(content.as_bytes());
                match tokens {
                    None => out.u8(0),
                    Some(tokens) => {
                        out.u8(1);
                        out.digest(tokens.as_bytes());
                    }
                }
            }
            Self::Kind {
                path: file,
                follow,
                kind,
            } => {
                out.u8(3);
                out.str(&path::from_native(file));
                out.bool(*follow);
                out.u8(kind.unwrap_or(0));
            }
            Self::Environment(digest) => {
                out.u8(4);
                out.digest(digest.as_bytes());
            }
            Self::Query(query) => {
                out.u8(5);
                out.digest(query.as_bytes());
            }
            Self::FormattedTime(time) => {
                out.u8(6);
                out.bytes(&time.format);
                out.bool(time.utc);
                match &time.formatted {
                    None => out.u8(0),
                    Some(text) => {
                        out.u8(1);
                        out.bytes(text);
                    }
                }
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        match input.u8()? {
            1 => Ok(Self::Host(JournalStamp::read_v2(input)?)),
            2 => Ok(Self::Listfile {
                path: path::to_native(&input.str()?),
                stat: NoopStat::read(input)?,
                content: JournalDigest::from_bytes(input.digest()?),
                tokens: match input.u8()? {
                    0 => None,
                    1 => Some(JournalDigest::from_bytes(input.digest()?)),
                    _ => return Err(ArchiveError::Malformed),
                },
            }),
            3 => Ok(Self::Kind {
                path: path::to_native(&input.str()?),
                follow: input.bool()?,
                kind: match input.u8()? {
                    0 => None,
                    code @ 1..=4 => Some(code),
                    _ => return Err(ArchiveError::Malformed),
                },
            }),
            4 => Ok(Self::Environment(JournalDigest::from_bytes(
                input.digest()?,
            ))),
            5 => Ok(Self::Query(JournalDigest::from_bytes(input.digest()?))),
            6 => Ok(Self::FormattedTime(FormattedTime {
                format: BString::from(input.bytes()?),
                utc: input.bool()?,
                formatted: match input.u8()? {
                    0 => None,
                    1 => Some(BString::from(input.bytes()?)),
                    _ => return Err(ArchiveError::Malformed),
                },
            })),
            _ => Err(ArchiveError::Malformed),
        }
    }
}

/// A decoded no-op record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NoopRecord {
    key: JournalDigest,
    recorded_at: (i64, u32),
    stamps: Vec<NoopStamp>,
    output: Vec<(u8, Vec<u8>)>,
    writes: Vec<UnitEffect>,
    generation: Option<GenerationDomainDigests>,
}

impl NoopRecord {
    /// Encode the record with the binary archive framing.
    fn encode(&self) -> Option<Vec<u8>> {
        let mut out = Writer::default();
        out.bytes(FORMAT);
        out.digest(self.key.as_bytes());
        out.i64(self.recorded_at.0);
        out.u32(self.recorded_at.1);
        out.len::<NoopStamp>(self.stamps.len(), MAX_STAMPS);
        for stamp in &self.stamps {
            stamp.write(&mut out);
        }
        out.len::<(u8, Vec<u8>)>(self.output.len(), MAX_OUTPUTS);
        for (stream, bytes) in &self.output {
            out.u8(*stream);
            out.bytes(bytes);
        }
        out.len::<UnitEffect>(self.writes.len(), MAX_WRITES);
        for write in &self.writes {
            write.write(&mut out);
        }
        match &self.generation {
            None => out.u8(0),
            Some(generation) => {
                out.u8(1);
                generation.write(&mut out);
            }
        }
        out.finish().ok()
    }

    /// Decode a record. Return `None` for a damaged or foreign file.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let mut input = Reader::open(bytes).ok()?;
        Self::read(&mut input)
            .ok()
            .filter(|_| input.finish().is_ok())
    }

    fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        if input.bytes()? != FORMAT {
            return Err(ArchiveError::Malformed);
        }
        let key = JournalDigest::from_bytes(input.digest()?);
        let recorded_at = (input.i64()?, input.u32()?);
        let stamps = input.list(2, MAX_STAMPS, NoopStamp::read)?;
        if stamps
            .iter()
            .filter(|stamp| matches!(stamp, NoopStamp::Query(_)))
            .count()
            > 1
        {
            return Err(ArchiveError::Malformed);
        }
        let output = input.list(2, MAX_OUTPUTS, |input| {
            let stream = input.u8()?;
            if stream != STDOUT && stream != STDERR {
                return Err(ArchiveError::Malformed);
            }
            Ok((stream, input.bytes()?))
        })?;
        let writes = input.list(2, MAX_WRITES, read_write)?;
        let generation = match input.u8()? {
            0 => None,
            1 => Some(GenerationDomainDigests::read(input)?),
            _ => return Err(ArchiveError::Malformed),
        };
        Ok(Self {
            key,
            recorded_at,
            stamps,
            output,
            writes,
            generation,
        })
    }
}

/// A no-op check that holds: the configure would give the recorded result.
#[derive(Clone, Debug)]
pub struct NoopHit {
    record: NoopRecord,
    build: PathBuf,
    canonical_build: PathBuf,
}

impl NoopHit {
    /// The generation digests (F0) of the recorded configure.
    #[must_use]
    pub fn generation(&self) -> Option<&GenerationDomainDigests> {
        self.record.generation.as_ref()
    }

    /// The recorded text of the standard streams, in order. `true` marks the
    /// standard error stream.
    pub fn output(&self) -> impl Iterator<Item = (bool, &[u8])> {
        self.record
            .output
            .iter()
            .map(|(stream, bytes)| (*stream == STDERR, bytes.as_slice()))
    }
}

/// The result of [`Interp::check_noop_configure`].
#[derive(Clone, Debug)]
pub enum NoopCheck {
    /// Every stamp holds.
    Hit(Box<NoopHit>),
    /// The configure must run. The reason names the first failed check.
    Miss(NoopReason),
}

/// No-op record state of an incremental configure.
#[derive(Default)]
pub(crate) struct NoopState {
    /// `true` when each incremental configure records a no-op record.
    pub(crate) requested: bool,
    /// The host log of the running configure, with its root frame.
    pub(super) log: Option<Arc<HostLog>>,
    /// The key of the running configure, without the engine identity.
    pub(super) key: Option<JournalDigest>,
    /// The cache digest at the start of the running configure.
    pub(super) initial_cache: Option<JournalDigest>,
    /// Parses of each listfile in the running configure.
    pub(super) parses: BTreeMap<PathBuf, u32>,
    /// The first parse of each listfile in the running configure. The record
    /// takes the listfile stamp from it, without a second read and parse.
    pub(super) parsed: BTreeMap<PathBuf, ParsedListfile>,
    /// The metadata of the listfile that the run reads now, from before the read:
    /// the absolute path and the metadata.
    pending: Option<(Vec<u8>, NoopStat)>,
    /// The time when the running configure started ([`NoopRecord::recorded_at`]).
    started_at: Option<(i64, u32)>,
    /// The build directory of the running configure.
    build: PathBuf,
    /// The encoded record of the last configure.
    pub(super) output: Option<Vec<u8>>,
    /// Why the last configure wrote no record.
    pub(super) skipped: Option<NoopReason>,
}

impl NoopState {
    /// Note one parse of the listfile `abs` in the running configure.
    pub(super) fn note_parse(&mut self, abs: &[u8]) {
        let Some(log) = &self.log else {
            return;
        };
        if self.parses.is_empty() {
            log.end_root_setup();
        }
        let count = self.parses.entry(path::to_native(abs)).or_insert(0);
        *count = count.saturating_add(1);
    }
}

impl Interp {
    /// Stat the listfile `abs` before the run reads it to parse it, for the no-op
    /// record. The stat goes to the base host: it is not a host observation of the
    /// run.
    pub(crate) fn note_noop_listfile_read(&mut self, abs: &[u8]) {
        self.replay.noop.pending = None;
        if self.replay.noop.log.is_none() {
            return;
        }
        let Some(host) = self.replay.base_host() else {
            return;
        };
        if let Ok(metadata) = host.metadata_fresh(&path::to_native(abs), Follow::Yes) {
            self.replay.noop.pending = Some((abs.to_vec(), NoopStat::of(&metadata)));
        }
    }

    /// Keep the first parse of the listfile `abs` for the no-op record: the
    /// metadata from [`Self::note_noop_listfile_read`], the content digest, and
    /// the digest of `commands`. `commands` is `None` when the parse failed or gave
    /// a warning.
    pub(crate) fn note_noop_listfile_parse(
        &mut self,
        abs: &[u8],
        text: &crate::code::SourceText,
        commands: Option<&[wefti_syntax::CommandInvocation]>,
    ) {
        let noop = &mut self.replay.noop;
        let pending = noop.pending.take();
        if noop.log.is_none() {
            return;
        }
        let file = path::to_native(abs);
        if noop.parsed.contains_key(&file) {
            return;
        }
        let stat = pending
            .filter(|(read, _)| read.as_slice() == abs)
            .map(|(_, stat)| stat);
        noop.parsed.insert(
            file,
            ParsedListfile {
                stat,
                content: text.digest(),
                tokens: commands.map(commands_digest),
            },
        );
    }
}

/// Digest of all cache entries.
fn cache_digest(interp: &Interp) -> JournalDigest {
    let mut entries: Vec<_> = interp.project.cache.iter().collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut hash = JournalHasher::new(b"noop-cache");
    hash.usize(1, entries.len());
    for (name, entry) in entries {
        hash.field(2, name);
        hash.field(3, CacheRecord::digest_of(entry).as_bytes());
    }
    hash.finish()
}

/// Digest of the parsed commands of a listfile: names, line numbers, and argument
/// kinds, bytes, and lines. `None` when the parse fails or gives a warning.
fn token_digest(bytes: &[u8], limits: &Limits) -> Option<JournalDigest> {
    let mut sources = wefti_diag::SourceMap::default();
    let id = sources.add("noop".into(), SourceKind::File, Arc::from([]))?;
    let list =
        wefti_syntax::parse_list_file_with_warnings(bytes, id, SourceKind::File, limits).ok()?;
    if !list.warnings.is_empty() {
        return None;
    }
    Some(commands_digest(&list.commands))
}

/// Digest of parsed commands, for [`token_digest`].
fn commands_digest(commands: &[wefti_syntax::CommandInvocation]) -> JournalDigest {
    let mut hash = JournalHasher::new(b"noop-tokens");
    hash.usize(1, commands.len());
    for command in commands {
        hash.field(2, &command.name);
        hash.u32(3, command.line);
        hash.u32(4, command.close_line);
        hash.usize(5, command.args.len());
        for arg in &command.args {
            hash.u8(
                6,
                match arg.kind {
                    wefti_syntax::ArgKind::Unquoted => 1,
                    wefti_syntax::ArgKind::Quoted => 2,
                    wefti_syntax::ArgKind::Bracket => 3,
                },
            );
            hash.field(7, &arg.text);
            hash.u32(8, arg.line);
        }
    }
    hash.finish()
}

/// The host that checks stamps: the base host without a query cache or recording.
fn base_host(interp: &Interp) -> Arc<dyn Host> {
    interp.session_data::<ReplayHost>().map_or_else(
        || Arc::clone(&interp.config.host),
        |host| Arc::clone(&host.0),
    )
}

/// The engine identity for the key.
fn engine_digest(host: &dyn Host) -> Option<JournalDigest> {
    let program = host.current_exe().ok()?;
    super::activate::executable_digest(host, &program)
}

/// The key of a configure that starts now, without the engine identity.
fn start_key(interp: &Interp, host: &dyn Host, source: &Path, build: &Path) -> JournalDigest {
    let mut hash = JournalHasher::new(b"noop-key");
    hash.field(
        1,
        super::activate::session_options(interp, source, build).as_bytes(),
    );
    hash.field(2, host.initial_cwd().as_os_str().as_encoded_bytes());
    hash.field(3, &interp.list_file_name);
    // A process receipt gives a result from these fields.
    let system = host.system();
    for field in [
        &system.sysname,
        &system.release,
        &system.version,
        &system.machine,
    ] {
        hash.field(10, field);
    }
    match interp.session_data::<ReplaySetupInputs>() {
        None => hash.u8(4, 0),
        Some(inputs) => {
            hash.u8(4, 1);
            hash.usize(5, inputs.fields.len());
            for (label, value) in &inputs.fields {
                hash.field(5, label.as_bytes());
                hash.field(5, value);
            }
            // A setup file runs before the configure, so no stamp of the run holds it.
            hash.usize(6, inputs.files.len());
            for (label, file) in &inputs.files {
                hash.field(6, label.as_bytes());
                hash.field(6, file.as_os_str().as_encoded_bytes());
                match super::trace::file_digest(host, file) {
                    Ok(digest) => hash.field(6, digest.as_bytes()),
                    Err(_) => hash.u8(6, 0),
                }
            }
            hash.usize(7, inputs.edits.len());
            for (name, value) in &inputs.edits {
                hash.field(7, name);
                hash.opt_bytes(7, value.as_ref().map(|value| value.as_slice()));
            }
        }
    }
    hash.field(8, cache_digest(interp).as_bytes());
    let mut names = interp.vars.visible_names();
    names.sort_unstable();
    hash.usize(9, names.len());
    for name in &names {
        hash.field(9, name);
        hash.opt_bytes(9, interp.vars.get(name).map(|value| value.as_slice()));
    }
    hash.finish()
}

fn full_key(start: JournalDigest, engine: JournalDigest) -> JournalDigest {
    let mut hash = JournalHasher::new(b"noop-full-key");
    hash.field(1, start.as_bytes());
    hash.field(2, engine.as_bytes());
    hash.finish()
}

/// Check a recorded path and its existing ancestors against the build directory.
fn write_is_confined(host: &dyn Host, build: &Path, canonical: &Path, effect: &UnitEffect) -> bool {
    let (file, kind) = match effect {
        UnitEffect::WriteFile { path, .. } => (path, FileKind::File),
        UnitEffect::MakeDir { path } => (path, FileKind::Dir),
        _ => return false,
    };
    let file = path::to_native(file);
    let Ok(relative) = file.strip_prefix(build) else {
        return false;
    };
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return false;
    }
    let mut entry = canonical.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        entry.push(part);
        let expected = if parts.peek().is_none() {
            kind
        } else {
            FileKind::Dir
        };
        match host.metadata_fresh(&entry, Follow::No) {
            Ok(metadata)
                if metadata.kind == expected
                    && (expected != FileKind::File || metadata.nlink <= 1) => {}
            Err(error) if error.kind == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    true
}

/// Apply one recorded host change.
fn apply_write(host: &dyn Host, file: &Path, effect: &UnitEffect) -> wefti_host::HostResult<()> {
    match effect {
        UnitEffect::WriteFile { mode, bytes, .. } => {
            let current_mode = match host.metadata_fresh(file, Follow::No) {
                Ok(metadata) if metadata.kind == FileKind::File && metadata.nlink <= 1 => {
                    Some(metadata.mode & 0o7777)
                }
                Err(error) if error.kind == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
                Ok(_) => return Err(HostError::unsupported("Invalid no-op write target")),
            };
            if current_mode.is_some()
                && host
                    .read_regular(file, bytes.len() as u64)
                    .is_ok_and(|old| old == *bytes)
            {
                if let Some(mode) = *mode
                    && current_mode != Some(mode)
                {
                    host.set_permissions(file, mode)?;
                }
                return Ok(());
            }
            replace_write(host, file, bytes, mode.or(current_mode))
        }
        UnitEffect::MakeDir { .. } => {
            // An existing directory needs no change, and a caching host then needs
            // no invalidation.
            if host
                .metadata_fresh(file, Follow::No)
                .is_ok_and(|metadata| metadata.kind == FileKind::Dir)
            {
                return Ok(());
            }
            host.create_dir_all(file)
        }
        _ => Ok(()),
    }
}

/// Write to an exclusive temporary file before replacing the destination.
fn replace_write(
    host: &dyn Host,
    file: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> wefti_host::HostResult<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = file
        .parent()
        .ok_or_else(|| HostError::unsupported("No-op write needs a parent directory"))?;
    host.create_dir_all(parent)?;
    let pid = host.system().pid;
    let stamp = host.monotonic().as_nanos();
    for _ in 0..16 {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".wefti-noop-{pid}-{stamp}-{id}.tmp"));
        match host.write(&temp, b"", WriteMode::CreateNew) {
            Ok(()) => {}
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
        let result = (|| {
            let initial_mode = host.metadata_fresh(&temp, Follow::No)?.mode & 0o7777;
            host.set_permissions(&temp, 0o600)?;
            host.write(&temp, bytes, WriteMode::TruncateRegular)?;
            host.set_permissions(&temp, mode.unwrap_or(initial_mode))?;
            host.rename(&temp, file)
        })();
        if result.is_err() {
            let _ = host.remove_file(&temp);
        }
        return result;
    }
    Err(HostError::unsupported(
        "Cannot create a no-op temporary file",
    ))
}

/// Check one listfile stamp.
fn listfile_holds(
    host: &dyn Host,
    limits: &Limits,
    recorded_at: (i64, u32),
    (file, metadata): (&Path, &Metadata),
    stat: &NoopStat,
    content: JournalDigest,
    tokens: Option<JournalDigest>,
) -> bool {
    if metadata.kind != FileKind::File {
        return false;
    }
    let current = NoopStat::of(metadata);
    if stat.ctime.is_some()
        && current.ctime.is_some()
        && current == *stat
        && !stat.racy(recorded_at)
    {
        return true;
    }
    let Ok(bytes) = host.read(
        file,
        ReadRange::All {
            limit: limits.max_file_read,
        },
    ) else {
        return false;
    };
    if JournalDigest::hash(&bytes) == content {
        return true;
    }
    tokens.is_some_and(|tokens| token_digest(&bytes, limits) == Some(tokens))
}

impl Interp {
    /// Record a no-op record ([`NOOP_FILE`]) in each later incremental configure.
    /// The record also turns the unit engine on.
    pub fn set_noop_record(&mut self, enabled: bool) {
        self.replay.noop.requested = enabled;
    }

    /// Take the encoded no-op record of the last incremental configure. `Some`
    /// only when the configure succeeded, was a fixed point, and did nothing that a
    /// stamp cannot check. The caller publishes it at [`NOOP_FILE`] after the
    /// configure completes.
    pub fn take_noop_record(&mut self) -> Option<Vec<u8>> {
        self.replay.noop.output.take()
    }

    /// Why the last incremental configure gave no no-op record, if it gave none.
    #[must_use]
    pub fn noop_record_skipped(&self) -> Option<NoopReason> {
        self.replay.noop.skipped
    }

    /// Check a no-op record before an incremental configure of `source` into
    /// `build`. Call it at the point where the configure would start: the key holds
    /// the cache and the variables at that point.
    ///
    /// The check changes nothing. On a hit, the caller gives the hit to
    /// [`Self::apply_noop_hit`] instead of the configure.
    pub fn check_noop_configure(&self, source: &Path, build: &Path, bytes: &[u8]) -> NoopCheck {
        match self.check_noop_configure_stamps(source, build, bytes) {
            NoopCheck::Hit(hit) if !self.noop_queries_hold(&hit) => NoopCheck::Miss("stamp"),
            result => result,
        }
    }

    /// Check a no-op record without running its recorded version query.
    ///
    /// Check other required artifacts before calling [`Self::noop_queries_hold`].
    pub fn check_noop_configure_stamps(
        &self,
        source: &Path,
        build: &Path,
        bytes: &[u8],
    ) -> NoopCheck {
        if !self.can_replay() {
            return NoopCheck::Miss("replay disabled");
        }
        let Some(record) = NoopRecord::decode(bytes) else {
            return NoopCheck::Miss("damaged record");
        };
        let host = base_host(self);
        let Some(engine) = engine_digest(host.as_ref()) else {
            return NoopCheck::Miss("engine identity");
        };
        let key = full_key(start_key(self, host.as_ref(), source, build), engine);
        if key != record.key {
            return NoopCheck::Miss("key");
        }
        let Ok(canonical_build) = host.canonicalize_fresh(build) else {
            return NoopCheck::Miss("build directory");
        };
        if !record
            .writes
            .iter()
            .all(|effect| write_is_confined(host.as_ref(), build, &canonical_build, effect))
        {
            return NoopCheck::Miss("write outside build directory");
        }
        if !empty_redirects(host.as_ref(), &build.join("CMakeFiles/pkgRedirects")) {
            return NoopCheck::Miss("package redirects");
        }
        let limits = &self.config.limits;
        for stamp in &record.stamps {
            let holds = match stamp {
                NoopStamp::Environment(digest) => environment_digest(&host.env_all()) == *digest,
                NoopStamp::Query(_) => continue,
                NoopStamp::FormattedTime(time) => {
                    host.format_now(&time.format, time.utc) == time.formatted
                }
                NoopStamp::Host(stamp) => stamp.matches(host.as_ref()),
                NoopStamp::Listfile {
                    path: file,
                    stat,
                    content,
                    tokens,
                } => host.metadata(file, Follow::Yes).is_ok_and(|metadata| {
                    listfile_holds(
                        host.as_ref(),
                        limits,
                        record.recorded_at,
                        (file, &metadata),
                        stat,
                        *content,
                        *tokens,
                    )
                }),
                NoopStamp::Kind {
                    path: file,
                    follow,
                    kind,
                } => {
                    let follow = if *follow { Follow::Yes } else { Follow::No };
                    let current = match host.metadata(file, follow) {
                        Ok(metadata) => Some(kind_code(metadata.kind)),
                        Err(error) if error.kind == std::io::ErrorKind::NotFound => None,
                        Err(_) => return NoopCheck::Miss("stamp"),
                    };
                    current == *kind
                }
            };
            if !holds {
                return NoopCheck::Miss("stamp");
            }
        }
        // A missing or changed output means that the build tree changed: the
        // configure runs again.
        for effect in &record.writes {
            let holds = match effect {
                UnitEffect::WriteFile {
                    path: file, bytes, ..
                } => host
                    .read_regular(&path::to_native(file), bytes.len() as u64)
                    .is_ok_and(|current| current == *bytes),
                UnitEffect::MakeDir { path: dir } => host
                    .metadata_fresh(&path::to_native(dir), Follow::No)
                    .is_ok_and(|metadata| metadata.kind == FileKind::Dir),
                _ => false,
            };
            if !holds {
                return NoopCheck::Miss("output");
            }
        }
        NoopCheck::Hit(Box::new(NoopHit {
            record,
            build: build.to_path_buf(),
            canonical_build,
        }))
    }

    /// Run the recorded version query, if any, and check its result.
    #[must_use]
    pub fn noop_queries_hold(&self, hit: &NoopHit) -> bool {
        let host = base_host(self);
        hit.record.stamps.iter().all(|stamp| match stamp {
            NoopStamp::Query(query) => self.noop_query_holds(host.as_ref(), &hit.build, *query),
            _ => true,
        })
    }

    /// Run a recorded version query again, and compare its result. The program
    /// must be the make program of the cache: the record is a file in the build
    /// tree, so it cannot choose a program to run.
    fn noop_query_holds(&self, host: &dyn Host, build: &Path, expected: JournalDigest) -> bool {
        let Some(entry) = self.project.cache.get(b"CMAKE_MAKE_PROGRAM") else {
            return false;
        };
        if !path::to_native(&entry.value).is_absolute() || !host.supports_process_execution() {
            return false;
        }
        let env = if cfg!(windows) {
            host.env_get(b"SystemRoot")
                .map(|value| (BString::from("SystemRoot"), value))
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: entry.value.clone(),
                args: vec!["--version".into()],
            }],
            cwd: build.to_path_buf(),
            env,
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(VERSION_TIMEOUT),
            tee: false,
            default_error_mode: false,
        };
        host.run_bounded(&request, VERSION_OUTPUT_LIMIT)
            .is_ok_and(|output| run_output_digest(&output) == expected)
    }

    /// Replay a no-op hit. Apply the recorded file effects, then write the
    /// recorded text to the standard streams.
    ///
    /// # Errors
    ///
    /// Return the first host error of a file write.
    pub fn apply_noop_hit(&self, hit: &NoopHit) -> wefti_host::HostResult<()> {
        self.apply_noop_writes(hit)?;
        self.write_noop_output(hit);
        Ok(())
    }

    /// Write the recorded files of a no-op hit, as the first part of
    /// [`Self::apply_noop_hit`]. Each write gives the bytes that the configure
    /// would write, so a caller that stops after this call and runs the configure
    /// gets the same files.
    ///
    /// # Errors
    ///
    /// Return the first host error of a file write.
    pub fn apply_noop_writes(&self, hit: &NoopHit) -> wefti_host::HostResult<()> {
        let host = base_host(self);
        let confined =
            |effect| write_is_confined(host.as_ref(), &hit.build, &hit.canonical_build, effect);
        if host.canonicalize_fresh(&hit.build)? != hit.canonical_build
            || !hit.record.writes.iter().all(confined)
        {
            return Err(HostError::unsupported(
                "No-op write outside the build directory",
            ));
        }
        for effect in &hit.record.writes {
            if !confined(effect) {
                return Err(HostError::unsupported(
                    "No-op write outside the build directory",
                ));
            }
            let file = match effect {
                UnitEffect::WriteFile { path, .. } | UnitEffect::MakeDir { path } => {
                    path::to_native(path)
                }
                _ => continue,
            };
            let relative = file
                .strip_prefix(&hit.build)
                .map_err(|_| HostError::unsupported("No-op write outside the build directory"))?;
            apply_write(host.as_ref(), &hit.canonical_build.join(relative), effect)?;
        }
        Ok(())
    }

    /// Write the recorded text of a no-op hit to the standard streams, as the last
    /// part of [`Self::apply_noop_hit`].
    pub fn write_noop_output(&self, hit: &NoopHit) {
        let host = Arc::clone(&self.config.host);
        for (stream, bytes) in &hit.record.output {
            let stream = if *stream == STDERR {
                Stream::Stderr
            } else {
                Stream::Stdout
            };
            host.write_out(stream, bytes);
        }
    }

    /// Give the host inputs of a listfile region hit to the no-op record. The region
    /// check reads them below the recording host, so the root frame does not hold
    /// them otherwise.
    pub(super) fn note_region_stamps(&self, inputs: &[super::trace::JournalInput]) {
        let Some(log) = &self.replay.noop.log else {
            return;
        };
        log.with_top(|frame| {
            frame.add_stamps(inputs.iter().filter_map(|input| match input {
                super::trace::JournalInput::Host(stamp) => Some(stamp),
                super::trace::JournalInput::State { .. } => None,
            }));
        });
    }

    /// Mark whether the command that runs now only asks for the entry kinds of
    /// the paths that it stats.
    pub(super) fn set_noop_kind_context(&self, kind_only: bool) {
        if let Some(log) = &self.replay.noop.log {
            log.set_kind_context(kind_only);
        }
    }

    /// Start the no-op record of an incremental configure, before the run.
    pub(super) fn begin_noop(&mut self, source: &Path, build: &Path) {
        let noop = &mut self.replay.noop;
        noop.output = None;
        noop.skipped = None;
        noop.log = None;
        noop.key = None;
        noop.initial_cache = None;
        noop.parses.clear();
        noop.parsed.clear();
        noop.pending = None;
        noop.started_at = None;
        noop.build = build.to_path_buf();
        if !noop.requested {
            return;
        }
        let host = base_host(self);
        // Each stat of the record occurs after this time ([`NoopStat::racy`]). The
        // time decides only which files the check reads, never a result.
        let now = host.now_for_cache();
        let key = start_key(self, host.as_ref(), source, build);
        let cache = cache_digest(self);
        self.replay.noop.key = Some(key);
        self.replay.noop.initial_cache = Some(cache);
        self.replay.noop.started_at = Some((now.secs, now.nanos));
    }

    /// Attach the no-op record to the host log of the unit engine: a root frame
    /// collects each host observation of the run.
    pub(super) fn attach_noop(&mut self, log: &Arc<HostLog>) {
        if self.replay.noop.key.is_some() && log.start_run(&self.replay.noop.build) {
            self.replay.noop.log = Some(Arc::clone(log));
        }
    }

    /// End the no-op record after the run, and encode it when the run allows it.
    pub(super) fn finish_noop(
        &mut self,
        ok: bool,
        executable: Option<JournalDigest>,
        setup_env: &[Vec<u8>],
        generation: Option<GenerationDomainDigests>,
    ) {
        let Some(log) = self.replay.noop.log.take() else {
            if self.replay.noop.requested {
                self.replay.noop.skipped = Some("no recording host");
            }
            return;
        };
        let root = log.finish_run();
        let parses = std::mem::take(&mut self.replay.noop.parses);
        let parsed = std::mem::take(&mut self.replay.noop.parsed);
        self.replay.noop.pending = None;
        let result = root
            .ok_or("unbalanced host frames")
            .and_then(|(frame, track)| {
                self.noop_record(
                    ok,
                    executable,
                    setup_env,
                    generation,
                    frame,
                    &track,
                    (&parses, &parsed),
                )
            });
        match result {
            Ok(bytes) => self.replay.noop.output = Some(bytes),
            Err(reason) => self.replay.noop.skipped = Some(reason),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn noop_record(
        &self,
        ok: bool,
        executable: Option<JournalDigest>,
        setup_env: &[Vec<u8>],
        generation: Option<GenerationDomainDigests>,
        frame: HostFrame,
        track: &RunTrack,
        (parses, parsed): (&BTreeMap<PathBuf, u32>, &BTreeMap<PathBuf, ParsedListfile>),
    ) -> Result<Vec<u8>, NoopReason> {
        if !ok {
            return Err("configure failed");
        }
        if let Some(reason) = frame.opaque {
            return Err(reason);
        }
        if !self.replay.shadow_failures.is_empty() {
            return Err("shadow failure");
        }
        let start = self.replay.noop.key.ok_or("no key")?;
        let engine = executable.ok_or("engine identity")?;
        if self.replay.noop.initial_cache != Some(cache_digest(self)) {
            return Err("cache changed");
        }
        let host = base_host(self);
        let recorded_at = self.replay.noop.started_at.ok_or("no start time")?;
        let limits = &self.config.limits;
        let replayed: BTreeSet<&PathBuf> = frame.replayed.iter().collect();
        let mut stamps = Vec::with_capacity(frame.stamps.len().saturating_add(setup_env.len()));
        for stamp in frame.stamps.values() {
            if let JournalStamp::Metadata {
                path: file,
                follow,
                stat,
            } = stamp
                && !replayed.contains(file)
                && track.kind_only(file, *follow)
            {
                stamps.push(NoopStamp::Kind {
                    path: file.clone(),
                    follow: *follow,
                    kind: Some(kind_code(stat.kind())),
                });
                continue;
            }
            let JournalStamp::FileHash { path: file, digest } = stamp else {
                stamps.push(NoopStamp::Host(stamp.clone()));
                continue;
            };
            let content = *digest;
            let parsed_count = parses.get(file).copied().unwrap_or(0);
            let only_parsed = parsed_count > 0
                && track.reads.get(file).copied().unwrap_or(0) == parsed_count
                && !replayed.contains(file);
            // The parse kept the metadata from before its read: the stamp needs no
            // second read and parse. A file that the run also read as data, or that
            // a replay stamped, needs the same content: it keeps no command digest.
            if let Some(ParsedListfile {
                stat: Some(stat),
                content: parsed_content,
                tokens,
            }) = parsed.get(file)
                && *parsed_content == content
            {
                stamps.push(NoopStamp::Listfile {
                    path: file.clone(),
                    stat: stat.clone(),
                    content,
                    tokens: if only_parsed { *tokens } else { None },
                });
                continue;
            }
            if !only_parsed {
                stamps.push(NoopStamp::Host(stamp.clone()));
                continue;
            }
            let metadata = host
                .metadata(file, Follow::Yes)
                .map_err(|_| "listfile changed")?;
            let bytes = host
                .read(
                    file,
                    ReadRange::All {
                        limit: limits.max_file_read,
                    },
                )
                .map_err(|_| "listfile changed")?;
            if JournalDigest::hash(&bytes) != content {
                return Err("listfile changed");
            }
            stamps.push(NoopStamp::Listfile {
                path: file.clone(),
                stat: NoopStat::of(&metadata),
                content,
                tokens: token_digest(&bytes, limits),
            });
        }
        if let Some(digest) = frame.environment {
            stamps.push(NoopStamp::Environment(digest));
        }
        let build = &self.replay.noop.build;
        match frame.queries.as_slice() {
            [] => {}
            [query]
                if query.cwd == *build
                    && self
                        .project
                        .cache
                        .get(b"CMAKE_MAKE_PROGRAM")
                        .is_some_and(|entry| {
                            path::to_native(&entry.value) == path::to_native(&query.program)
                        }) =>
            {
                stamps.push(NoopStamp::Query(query.output))
            }
            _ => return Err("process query"),
        }
        stamps.extend(frame.times.iter().cloned().map(NoopStamp::FormattedTime));
        for name in setup_env {
            stamps.push(NoopStamp::Host(JournalStamp::EnvVar {
                name: name.clone(),
                digest: host.env_get(name).map(|value| JournalDigest::hash(&value)),
            }));
        }
        let canonical = host
            .canonicalize_fresh(build)
            .map_err(|_| "build directory")?;
        if !empty_redirects(host.as_ref(), &build.join("CMakeFiles/pkgRedirects")) {
            return Err("package redirects");
        }
        // The build directory must exist for the check. No replay effect creates it.
        let writes: Vec<_> = frame.write_effects().filter(|effect| {
            !matches!(effect, UnitEffect::MakeDir { path: dir } if path::to_native(dir) == *build)
        }).collect();
        if !writes
            .iter()
            .all(|effect| write_is_confined(host.as_ref(), build, &canonical, effect))
        {
            return Err("write outside build directory");
        }
        let record = NoopRecord {
            key: full_key(start, engine),
            recorded_at,
            stamps,
            output: frame.output.clone(),
            writes,
            generation,
        };
        record.encode().ok_or("record too large")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use wefti_base::{BString, list};
    use wefti_expr::ExpandedArg;
    use wefti_host::{Host, PureHost, ReadRange, Stream, WriteMode, path};
    use wefti_model::CacheType;

    use super::{NoopCheck, NoopReason, NoopRecord};
    use crate::{CmdError, CmdFlags, CmdResult, Cx, Flow, Interp, InterpConfig, Registry, RunMode};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// The root of the fixture tree. It has a drive letter on Windows.
    const ROOT: &str = if cfg!(windows) { "C:/work" } else { "/work" };

    /// `set(NAME VALUE...)` or `set(NAME VALUE CACHE)`.
    fn set(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [name, rest @ ..] = args else {
            return Err(CmdError::status("Missing variable name."));
        };
        let words: Vec<&[u8]> = rest.iter().map(|arg| arg.value.as_slice()).collect();
        if let Some(at) = words.iter().position(|word| *word == b"CACHE") {
            let value = list::join(words.iter().take(at).copied());
            cx.write_cache(&name.value, value, CacheType::String, b"");
            return Ok(Flow::Normal);
        }
        cx.set_var(&name.value, list::join(words.iter().copied()));
        Ok(Flow::Normal)
    }

    /// `file(READ <path> <var>)` or `file(WRITE <path> <content>...)`.
    fn file(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let words: Vec<&[u8]> = args.iter().map(|arg| arg.value.as_slice()).collect();
        let host_error = |error: wefti_host::HostError| CmdError::status(error.to_string());
        match words.as_slice() {
            [b"WRITE", file, content @ ..] => {
                let file = path::to_native(file);
                if let Some(parent) = file.parent() {
                    cx.host().create_dir_all(parent).map_err(host_error)?;
                }
                cx.host()
                    .write(&file, &content.concat(), WriteMode::Truncate)
                    .map_err(host_error)?;
                Ok(Flow::Normal)
            }
            [operation @ (b"REMOVE" | b"REMOVE_RECURSE"), file] => {
                let file = path::to_native(file);
                if *operation == b"REMOVE" {
                    cx.host().remove_file(&file)
                } else {
                    cx.host().remove_dir_all(&file)
                }
                .map_err(host_error)?;
                Ok(Flow::Normal)
            }
            [b"READ", file, var] => {
                let bytes = cx
                    .host()
                    .read(&path::to_native(file), ReadRange::All { limit: 1 << 20 })
                    .map_err(host_error)?;
                cx.set_var(var, BString::from(bytes));
                Ok(Flow::Normal)
            }
            _ => Err(CmdError::status("Unsupported form.")),
        }
    }

    /// `timestamp(<var>)`: read the clock, as `string(TIMESTAMP)` does.
    fn timestamp(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [name] = args else {
            return Err(CmdError::status("Missing variable name."));
        };
        let now = cx.host().now();
        cx.set_var(&name.value, now.secs.to_string().into());
        Ok(Flow::Normal)
    }

    /// `format(<var> <format>)`: format the UTC clock, as `string(TIMESTAMP)` does.
    fn format(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [name, format] = args else {
            return Err(CmdError::status("Expected <var> <format>."));
        };
        let text = cx
            .host()
            .format_now(&format.value, true)
            .unwrap_or_default();
        cx.set_var(&name.value, text);
        Ok(Flow::Normal)
    }

    /// `mtime(<path> <var>)`: store the modification time, as `file(TIMESTAMP)`
    /// does.
    fn mtime(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [file, name] = args else {
            return Err(CmdError::status("Expected <path> <var>."));
        };
        let metadata = cx
            .host()
            .metadata(&path::to_native(&file.value), wefti_host::Follow::Yes)
            .map_err(|error| CmdError::status(error.to_string()))?;
        cx.set_var(&name.value, metadata.mtime.nanos.to_string().into());
        Ok(Flow::Normal)
    }

    /// `envcount(<var>)`: read the whole environment and store its size.
    fn envcount(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [name] = args else {
            return Err(CmdError::status("Missing variable name."));
        };
        let count = cx.host().env_all().len();
        cx.set_var(&name.value, count.to_string().into());
        Ok(Flow::Normal)
    }

    /// `version(<program> <var>)`: run `<program> --version` and store its output.
    fn version(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
        let [program, name] = args else {
            return Err(CmdError::status("Expected <program> <var>."));
        };
        let request = wefti_host::RunRequest {
            pipeline: vec![wefti_host::CommandSpec {
                program: program.value.clone(),
                args: vec!["--version".into()],
            }],
            cwd: cx.current_binary_dir(),
            env: cx.host().env_all(),
            stdin: wefti_host::Input::Null,
            stdout: wefti_host::Output::Capture,
            stderr: wefti_host::Output::Capture,
            timeout: Some(crate::VERSION_QUERY_TIMEOUT),
            tee: false,
            default_error_mode: false,
        };
        let output = cx
            .host()
            .run_bounded(&request, crate::VERSION_QUERY_OUTPUT_LIMIT)
            .map_err(|error| CmdError::status(error.to_string()))?;
        cx.set_var(&name.value, BString::from(output.stdout));
        Ok(Flow::Normal)
    }

    fn register(registry: &mut Registry) {
        let flags = CmdFlags { scriptable: true };
        registry.add("envcount", envcount, flags);
        registry.add("version", version, flags);
        registry.add("mtime", mtime, flags);
        registry.add("set", set, flags);
        registry.add("file", file, flags);
        registry.add("timestamp", timestamp, flags);
        registry.add("format", format, flags);
        registry.mark_replay_commands();
    }

    /// One configure: the record, the reason for no record, the new text of the
    /// standard streams, and the interpreter.
    struct Run {
        record: Option<Vec<u8>>,
        skipped: Option<NoopReason>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        interp: Interp,
    }

    struct Fixture {
        host: Arc<PureHost>,
        root: PathBuf,
        /// The cache that [`Self::record`] loaded, for later checks.
        cache: std::sync::Mutex<Option<wefti_model::Cache>>,
    }

    impl Fixture {
        fn new(lists: &str) -> Result<Self, Box<dyn std::error::Error>> {
            let root = PathBuf::from(ROOT);
            let host = Arc::new(PureHost::new(root.clone(), root.join("wefti")));
            host.seed_file(&root.join("wefti"), b"executable identity")?;
            let fixture = Self {
                host,
                root,
                cache: std::sync::Mutex::new(None),
            };
            fixture.file("src/CMakeLists.txt", lists)?;
            Ok(fixture)
        }

        /// Write a fixture file. `/work` in `text` becomes [`ROOT`].
        fn file(&self, name: &str, text: &str) -> TestResult {
            self.host.seed_file(
                &self.root.join(name),
                text.replace("/work", ROOT).as_bytes(),
            )?;
            Ok(())
        }

        fn interp(&self, cache: Option<&wefti_model::Cache>) -> Interp {
            let mut interp = Interp::new(
                InterpConfig::new(
                    self.host.clone(),
                    RunMode::Configure,
                    self.root.join("share"),
                    self.root.join("wefti"),
                    &self.root,
                ),
                register,
            );
            interp.set_unit_replay_enabled(true);
            interp.set_noop_record(true);
            if let Some(cache) = cache {
                *interp.cx().cache() = cache.clone();
            }
            interp
        }

        fn configure(&self, cache: Option<&wefti_model::Cache>) -> Run {
            self.configure_with(cache, None).0
        }

        /// Configure with the replay manifest of an earlier configure, so that the
        /// units of that configure can replay. Return the new manifest too.
        fn configure_with(
            &self,
            cache: Option<&wefti_model::Cache>,
            manifest: Option<&[u8]>,
        ) -> (Run, Option<Vec<u8>>) {
            let mut interp = self.interp(cache);
            let out = self.host.stream_bytes(Stream::Stdout).len();
            let err = self.host.stream_bytes(Stream::Stderr).len();
            let (outcome, manifest) = interp.configure_incremental(
                &self.root.join("src"),
                &self.root.join("build"),
                &[],
                manifest,
            );
            assert_eq!(outcome.exit_code, 0);
            let run = Run {
                record: interp.take_noop_record(),
                skipped: interp.noop_record_skipped(),
                stdout: self.new_bytes(Stream::Stdout, out),
                stderr: self.new_bytes(Stream::Stderr, err),
                interp,
            };
            (run, manifest)
        }

        fn new_bytes(&self, stream: Stream, from: usize) -> Vec<u8> {
            self.host
                .stream_bytes(stream)
                .get(from..)
                .unwrap_or_default()
                .to_vec()
        }

        fn loaded(&self) -> Option<wefti_model::Cache> {
            self.cache.lock().ok().and_then(|cache| cache.clone())
        }

        fn check(&self, record: &[u8]) -> NoopCheck {
            self.interp(self.loaded().as_ref()).check_noop_configure(
                &self.root.join("src"),
                &self.root.join("build"),
                record,
            )
        }

        /// Configure twice, the second time with the cache of the first, as a
        /// reconfigure loads `CMakeCache.txt`. Return the record of the second run,
        /// and keep its cache for later checks. Fail when the run gave no record.
        fn record(&self) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            Ok(self.record_run()?.0)
        }

        fn record_run(&self) -> Result<(Vec<u8>, Run), Box<dyn std::error::Error>> {
            let mut first = self.configure(None);
            let cache = first.interp.cx().cache().clone();
            let mut run = self.configure(Some(&cache));
            if let Ok(mut loaded) = self.cache.lock() {
                *loaded = Some(cache);
            }
            let record = run
                .record
                .take()
                .ok_or_else(|| format!("no record: {:?}", run.skipped))?;
            Ok((record, run))
        }
    }

    fn is_hit(check: &NoopCheck) -> bool {
        matches!(check, NoopCheck::Hit(_))
    }

    fn miss(check: &NoopCheck) -> Option<NoopReason> {
        match check {
            NoopCheck::Hit(_) => None,
            NoopCheck::Miss(reason) => Some(reason),
        }
    }

    const LISTS: &str = "set(G 1)\ninclude(/work/src/a.cmake)\nmessage(STATUS \"G=${G}\")\n";
    const A: &str = "set(A \"x y\") # note\nmessage(STATUS \"A=${A}\")\n";

    fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
        let fixture = Fixture::new(LISTS)?;
        fixture.file("src/a.cmake", A)?;
        Ok(fixture)
    }

    #[test]
    fn an_unchanged_tree_hits() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        Ok(())
    }

    #[test]
    fn the_record_round_trips_and_rejects_damage() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        let decoded = NoopRecord::decode(&record).ok_or("decode failed")?;
        assert_eq!(decoded.encode().as_deref(), Some(record.as_slice()));
        let mut damaged = record.clone();
        if let Some(byte) = damaged.get_mut(20) {
            *byte ^= 1;
        }
        assert_eq!(miss(&fixture.check(&damaged)), Some("damaged record"));
        assert_eq!(miss(&fixture.check(b"")), Some("damaged record"));
        Ok(())
    }

    #[test]
    fn a_comment_edit_on_the_same_line_hits() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        fixture.file(
            "src/a.cmake",
            "set(A  \"x y\")   # another note\nmessage(STATUS \"A=${A}\") # more\n",
        )?;
        assert!(is_hit(&fixture.check(&record)));
        Ok(())
    }

    #[test]
    fn a_listfile_that_the_run_also_read_as_data_needs_the_same_content() -> TestResult {
        let fixture = Fixture::new(
            "include(/work/src/a.cmake)\nfile(READ /work/src/a.cmake T)\nmessage(STATUS \"${T}\")\n",
        )?;
        fixture.file("src/a.cmake", A)?;
        let record = fixture.record()?;
        let decoded = NoopRecord::decode(&record).ok_or("decode failed")?;
        assert!(decoded.stamps.iter().any(|stamp| matches!(
            stamp,
            super::NoopStamp::Listfile { path, tokens: None, .. } if path.ends_with("a.cmake")
        )));
        assert!(is_hit(&fixture.check(&record)));
        // The comment edit keeps the commands, but it changes the text that
        // `file(READ)` gave.
        fixture.file(
            "src/a.cmake",
            "set(A  \"x y\")   # another note\nmessage(STATUS \"A=${A}\") # more\n",
        )?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_metadata_read_of_another_command_keeps_the_full_stamp() -> TestResult {
        let fixture = Fixture::new(
            "include(/work/src/a.cmake)\nmtime(/work/src/a.cmake M)\nmessage(STATUS \"${M}\")\n",
        )?;
        fixture.file("src/a.cmake", A)?;
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        // The comment edit keeps the commands, but it changes the time that `mtime`
        // printed.
        fixture.file(
            "src/a.cmake",
            "set(A \"x y\") # other\nmessage(STATUS \"A=${A}\")\n",
        )?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_comment_that_moves_lines_misses() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        fixture.file("src/a.cmake", &format!("# new first line\n{A}"))?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn quoted_whitespace_misses() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        fixture.file(
            "src/a.cmake",
            "set(A \"x  y\") # note\nmessage(STATUS \"A=${A}\")\n",
        )?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_bracket_argument_edit_misses() -> TestResult {
        let fixture = Fixture::new("include(/work/src/b.cmake)\n")?;
        fixture.file("src/b.cmake", "set(B [=[a b]=])\n")?;
        let record = fixture.record()?;
        fixture.file("src/b.cmake", "set(B [=[a  b]=])\n")?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_listfile_that_is_also_read_as_data_needs_the_same_content() -> TestResult {
        let fixture = Fixture::new("include(/work/src/a.cmake)\n")?;
        fixture.file(
            "src/a.cmake",
            "file(READ /work/src/a.cmake TEXT) # note\nmessage(STATUS \"read\")\n",
        )?;
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        // The same comment edit hits for a listfile that is only parsed.
        fixture.file(
            "src/a.cmake",
            "file(READ /work/src/a.cmake TEXT) # other\nmessage(STATUS \"read\")\n",
        )?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_deleted_output_misses_and_a_hit_writes_it_again() -> TestResult {
        let fixture = Fixture::new("include(/work/src/w.cmake)\n")?;
        fixture.file("src/w.cmake", "file(WRITE /work/build/out.txt hello)\n")?;
        let record = fixture.record()?;
        let out = fixture.root.join("build/out.txt");
        let NoopCheck::Hit(hit) = fixture.check(&record) else {
            return Err("expected a hit".into());
        };
        let before = fixture.host.metadata(&out, wefti_host::Follow::No)?.mtime;
        fixture.host.sleep(std::time::Duration::from_secs(1));
        fixture
            .interp(fixture.loaded().as_ref())
            .apply_noop_hit(&hit)?;
        assert_eq!(
            fixture
                .host
                .read(&out, ReadRange::All { limit: 64 })?
                .as_slice(),
            b"hello"
        );
        assert_eq!(
            fixture.host.metadata(&out, wefti_host::Follow::No)?.mtime,
            before
        );
        fixture.host.remove_file(&out)?;
        assert_eq!(miss(&fixture.check(&record)), Some("output"));
        fixture.file("build/out.txt", "changed")?;
        assert_eq!(miss(&fixture.check(&record)), Some("output"));
        Ok(())
    }

    #[test]
    fn an_environment_change_misses() -> TestResult {
        let fixture = Fixture::new("message(STATUS \"E=$ENV{WEFTI_NOOP_TEST}\")\n")?;
        fixture.host.env_set(b"WEFTI_NOOP_TEST", Some(b"one"));
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        fixture.host.env_set(b"WEFTI_NOOP_TEST", Some(b"two"));
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        fixture.host.env_set(b"WEFTI_NOOP_TEST", None);
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_clock_read_writes_no_record() -> TestResult {
        let fixture = Fixture::new("timestamp(NOW)\nmessage(STATUS \"${NOW}\")\n")?;
        let run = fixture.configure(None);
        assert!(run.record.is_none());
        assert_eq!(run.skipped, Some("clock read"));
        let nested = Fixture::new("include(/work/src/t.cmake)\n")?;
        nested.file("src/t.cmake", "timestamp(NOW)\n")?;
        let run = nested.configure(None);
        assert!(run.record.is_none());
        assert_eq!(run.skipped, Some("clock read"));
        Ok(())
    }

    #[test]
    fn only_a_file_time_near_the_record_time_is_racy() {
        let stat = |mtime: (i64, u32), ctime: (i64, u32)| super::NoopStat {
            kind: 1,
            len: 1,
            mtime,
            ctime: Some(ctime),
            mode: 0o644,
            dev: 1,
            ino: 1,
        };
        let recorded_at = (1_000, 500_000_000);
        // Nanosecond times: only the last 100 ms, or a later time, is racy.
        assert!(!stat((900, 1), (900, 1)).racy(recorded_at));
        assert!(!stat((1_000, 300_000_000), (1_000, 399_999_999)).racy(recorded_at));
        assert!(stat((1_000, 300_000_000), (1_000, 400_000_000)).racy(recorded_at));
        assert!(stat((1_000, 600_000_000), (1_000, 600_000_000)).racy(recorded_at));
        assert!(stat((1_001, 1), (1_001, 1)).racy(recorded_at));
        // Whole-second times: the last two seconds are racy.
        assert!(stat((998, 0), (998, 0)).racy(recorded_at));
        assert!(stat((990, 5), (998, 0)).racy(recorded_at));
        assert!(!stat((997, 0), (997, 0)).racy(recorded_at));
        assert!(stat((999, 5), (999, 5)).racy((1_000, 0)));
    }

    #[test]
    fn an_out_of_build_write_writes_no_record() -> TestResult {
        let fixture = Fixture::new(
            "include(/work/src/a.cmake)\nfile(WRITE /work/src/a.cmake \"set(A 2)\")\n",
        )?;
        fixture.file("src/a.cmake", "set(A 1)\n")?;
        let mut first = fixture.configure(None);
        let cache = first.interp.cx().cache().clone();
        fixture.file("src/a.cmake", "set(A 1)\n")?;
        let run = fixture.configure(Some(&cache));
        assert!(run.record.is_none());
        assert_eq!(run.skipped, Some("write outside build directory"));
        Ok(())
    }

    #[test]
    fn top_level_removals_write_no_record() -> TestResult {
        for (command, input) in [("REMOVE", "old"), ("REMOVE_RECURSE", "old/file")] {
            let fixture = Fixture::new(&format!("file({command} /work/build/old)\n"))?;
            fixture.file(&format!("build/{input}"), "old")?;
            let run = fixture.configure(None);
            assert!(run.record.is_none());
            assert_eq!(run.skipped, Some("host write"));
        }
        Ok(())
    }

    #[test]
    fn a_nonempty_package_redirects_directory_misses_and_prevents_recording() -> TestResult {
        let fixture = Fixture::new("set(X 1)\n")?;
        let record = fixture.record()?;
        fixture.file("build/CMakeFiles/pkgRedirects/stale.cmake", "set(X 2)")?;
        assert_eq!(miss(&fixture.check(&record)), Some("package redirects"));
        let run = fixture.configure(fixture.loaded().as_ref());
        assert_eq!(run.skipped, Some("host write"));
        assert!(run.record.is_none());
        assert!(is_hit(&fixture.check(&fixture.record()?)));
        Ok(())
    }

    #[test]
    fn tampered_writes_outside_the_build_directory_are_rejected() -> TestResult {
        let fixture = Fixture::new("file(WRITE /work/build/out.txt hello)\n")?;
        let encoded = fixture.record()?;
        let mut record = NoopRecord::decode(&encoded).ok_or("no record")?;
        let outside = fixture.root.join("outside/out.txt");
        fixture.file("outside/out.txt", "hello")?;
        fixture.host.symlink(
            &fixture.root.join("outside"),
            &fixture.root.join("build/link"),
        )?;
        let before = fixture.host.metadata(&outside, wefti_host::Follow::Yes)?;
        fixture.host.sleep(std::time::Duration::from_secs(1));
        for target in [
            outside.clone(),
            fixture.root.join("build/link/out.txt"),
            fixture.root.join("build/../outside/out.txt"),
        ] {
            let effect = record.writes.last_mut().ok_or("no writes")?;
            let super::UnitEffect::WriteFile { path, .. } = effect else {
                return Err("expected a file write".into());
            };
            *path = super::path::from_native(&target).to_vec();
            let encoded = record.encode().ok_or("cannot encode")?;
            assert_eq!(
                miss(&fixture.check(&encoded)),
                Some("write outside build directory")
            );
            assert_eq!(
                fixture
                    .host
                    .metadata(&outside, wefti_host::Follow::Yes)?
                    .mtime,
                before.mtime
            );
        }
        let mut record = NoopRecord::decode(&encoded).ok_or("no record")?;
        record.writes.push(super::UnitEffect::MakeDir {
            path: super::path::from_native(&fixture.root.join("build/link/new")).to_vec(),
        });
        let encoded = record.encode().ok_or("cannot encode")?;
        assert_eq!(
            miss(&fixture.check(&encoded)),
            Some("write outside build directory")
        );
        assert!(
            fixture
                .host
                .metadata(&fixture.root.join("outside/new"), wefti_host::Follow::No)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn replay_rechecks_the_paths_before_writing_files_or_output() -> TestResult {
        let fixture = Fixture::new(
            "file(WRITE /work/build/first.txt first)\nfile(WRITE /work/build/inside/out.txt hello)\nmessage(STATUS ready)\n",
        )?;
        let encoded = fixture.record()?;
        let NoopCheck::Hit(hit) = fixture.check(&encoded) else {
            return Err("expected a hit".into());
        };
        fixture.file("outside/out.txt", "hello")?;
        let changed = fixture.root.join("build/inside");
        fixture.host.remove_dir_all(&changed)?;
        fixture
            .host
            .symlink(&fixture.root.join("outside"), &changed)?;
        let first = fixture.root.join("build/first.txt");
        let before = fixture.host.metadata(&first, wefti_host::Follow::Yes)?;
        let events = fixture.host.events().len();
        fixture.host.sleep(std::time::Duration::from_secs(1));
        assert!(
            fixture
                .interp(fixture.loaded().as_ref())
                .apply_noop_hit(&hit)
                .is_err()
        );
        assert_eq!(
            fixture
                .host
                .metadata(&first, wefti_host::Follow::Yes)?
                .mtime,
            before.mtime
        );
        assert_eq!(fixture.host.events().len(), events);
        Ok(())
    }

    #[test]
    fn a_same_size_same_mtime_edit_without_ctime_misses() -> TestResult {
        let fixture = Fixture::new("set(X 1)\n")?;
        let file = fixture.root.join("src/CMakeLists.txt");
        let mut metadata = fixture.host.metadata(&file, wefti_host::Follow::Yes)?;
        metadata.ctime = None;
        let stat = super::NoopStat::of(&metadata);
        let old = b"set(X 1)\n";
        let limits = wefti_base::Limits::default();
        let tokens = super::token_digest(old, &limits);
        let holds = |metadata: &wefti_host::Metadata| {
            super::listfile_holds(
                fixture.host.as_ref(),
                &limits,
                (metadata.mtime.secs + 10, 0),
                (&file, metadata),
                &stat,
                super::JournalDigest::hash(old),
                tokens,
            )
        };
        assert!(holds(&metadata));
        fixture
            .host
            .write(&file, b"set(X 2)\n", WriteMode::Truncate)?;
        fixture.host.set_times(&file, None, Some(metadata.mtime))?;
        let mut current = fixture.host.metadata(&file, wefti_host::Follow::Yes)?;
        current.ctime = None;
        assert_eq!(super::NoopStat::of(&current), stat);
        assert!(!holds(&current));
        Ok(())
    }

    #[test]
    fn a_formatted_clock_read_holds_while_its_text_holds() -> TestResult {
        let year = Fixture::new("format(Y \"%Y\")\nmessage(STATUS \"${Y}\")\n")?;
        let record = year.record()?;
        assert!(is_hit(&year.check(&record)));
        year.host.sleep(std::time::Duration::from_secs(1));
        assert!(is_hit(&year.check(&record)));
        year.host
            .sleep(std::time::Duration::from_secs(400 * 24 * 3600));
        assert_eq!(miss(&year.check(&record)), Some("stamp"));

        let second = Fixture::new("include(/work/src/t.cmake)\n")?;
        second.file("src/t.cmake", "format(S \"%Y-%m-%d %H:%M:%S\")\n")?;
        let record = second.record()?;
        assert!(is_hit(&second.check(&record)));
        second.host.sleep(std::time::Duration::from_secs(1));
        assert_eq!(miss(&second.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_changed_cache_writes_no_record_until_the_fixed_point() -> TestResult {
        let fixture = Fixture::new("set(C 1 CACHE)\nmessage(STATUS \"C\")\n")?;
        let first = fixture.configure(None);
        assert!(first.record.is_none());
        assert_eq!(first.skipped, Some("cache changed"));
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        // Another initial cache is another key.
        let other = fixture.interp(None).check_noop_configure(
            &fixture.root.join("src"),
            &fixture.root.join("build"),
            &record,
        );
        assert_eq!(miss(&other), Some("key"));
        Ok(())
    }

    #[test]
    fn a_hit_replays_the_standard_streams_exactly() -> TestResult {
        let fixture = Fixture::new(
            "message(STATUS \"to stdout\")\nmessage(\"to stderr\")\ninclude(/work/src/a.cmake)\n",
        )?;
        fixture.file("src/a.cmake", A)?;
        let (record, run) = fixture.record_run()?;
        assert!(!run.stdout.is_empty());
        assert!(!run.stderr.is_empty());
        let NoopCheck::Hit(hit) = fixture.check(&record) else {
            return Err("expected a hit".into());
        };
        let out = fixture.host.stream_bytes(Stream::Stdout).len();
        let err = fixture.host.stream_bytes(Stream::Stderr).len();
        fixture
            .interp(fixture.loaded().as_ref())
            .apply_noop_hit(&hit)?;
        assert_eq!(fixture.new_bytes(Stream::Stdout, out), run.stdout);
        assert_eq!(fixture.new_bytes(Stream::Stderr, err), run.stderr);
        Ok(())
    }

    #[test]
    fn a_new_engine_misses() -> TestResult {
        let fixture = fixture()?;
        let record = fixture.record()?;
        fixture.file("wefti", "another executable")?;
        assert_eq!(miss(&fixture.check(&record)), Some("key"));
        Ok(())
    }

    #[test]
    fn a_new_listfile_in_a_searched_place_misses() -> TestResult {
        let fixture = Fixture::new(
            "if(EXISTS /work/src/opt.cmake)\ninclude(/work/src/opt.cmake)\nendif()\n",
        )?;
        let record = fixture.record()?;
        fixture.file("src/opt.cmake", "message(STATUS \"opt\")\n")?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    /// Configure three times with the manifest of each earlier configure, so that
    /// the last two configures replay listfiles. Return the record and the run of the
    /// last configure.
    fn record_with_replay(fixture: &Fixture) -> Result<(Vec<u8>, Run), Box<dyn std::error::Error>> {
        let (mut first, manifest) = fixture.configure_with(None, None);
        let cache = first.interp.cx().cache().clone();
        let (_, manifest) = fixture.configure_with(Some(&cache), manifest.as_deref());
        let (mut run, _) = fixture.configure_with(Some(&cache), manifest.as_deref());
        if let Ok(mut loaded) = fixture.cache.lock() {
            *loaded = Some(cache);
        }
        let record = run
            .record
            .take()
            .ok_or_else(|| format!("no record: {:?}", run.skipped))?;
        Ok((record, run))
    }

    /// A listfile without text output, so that the whole configure can replay.
    const QUIET: &str = "set(A one)\nset(B \"$ENV{WEFTI_NOOP_DATA}\")\n";

    fn quiet_fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
        let fixture = Fixture::new(QUIET)?;
        fixture.host.env_set(b"WEFTI_NOOP_DATA", Some(b"one"));
        Ok(fixture)
    }

    #[test]
    fn a_configure_with_replay_hits_still_records() -> TestResult {
        let fixture = quiet_fixture()?;
        let (record, run) = record_with_replay(&fixture)?;
        assert!(run.interp.replay_hits() > 0, "expected replay hits");
        assert!(is_hit(&fixture.check(&record)));
        Ok(())
    }

    #[test]
    fn a_semantic_edit_of_a_replayed_listfile_misses() -> TestResult {
        let fixture = quiet_fixture()?;
        let (record, run) = record_with_replay(&fixture)?;
        assert!(run.interp.replay_hits() > 0, "expected replay hits");
        fixture.file("src/CMakeLists.txt", &QUIET.replace("one", "three"))?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_comment_edit_of_a_replayed_listfile_needs_the_same_content() -> TestResult {
        // A replay can have read its file as data, so the record checks the file by
        // content.
        let fixture = quiet_fixture()?;
        let (record, run) = record_with_replay(&fixture)?;
        assert!(run.interp.replay_hits() > 0, "expected replay hits");
        fixture.file("src/CMakeLists.txt", &format!("{QUIET}# note\n"))?;
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn an_input_of_a_replayed_region_misses_when_it_changes() -> TestResult {
        // The region check reads the variable below the recording host. The record
        // still holds it.
        let fixture = quiet_fixture()?;
        let (record, run) = record_with_replay(&fixture)?;
        assert!(run.interp.replay_hits() > 0, "expected replay hits");
        fixture.host.env_set(b"WEFTI_NOOP_DATA", Some(b"two"));
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_new_system_misses() -> TestResult {
        // A process receipt gives a result from the system fields.
        let fixture = fixture()?;
        let record = fixture.record()?;
        let mut system = fixture.host.system();
        system.release = "999.0".into();
        fixture.host.set_system(system)?;
        assert_eq!(miss(&fixture.check(&record)), Some("key"));
        Ok(())
    }

    #[test]
    fn a_top_level_file_write_is_an_effect_of_the_record() -> TestResult {
        let fixture = Fixture::new("file(WRITE /work/build/out.txt hello)\n")?;
        let (record, _) = fixture.record_run()?;
        let NoopCheck::Hit(hit) = fixture.check(&record) else {
            return Err("expected a hit".into());
        };
        fixture
            .host
            .remove_file(&fixture.root.join("build/out.txt"))?;
        assert_eq!(miss(&fixture.check(&record)), Some("output"));
        fixture
            .interp(fixture.loaded().as_ref())
            .apply_noop_hit(&hit)?;
        assert_eq!(
            fixture.host.read(
                &fixture.root.join("build/out.txt"),
                ReadRange::All { limit: 64 }
            )?,
            b"hello"
        );
        assert!(is_hit(&fixture.check(&record)));
        Ok(())
    }

    #[test]
    fn a_whole_environment_read_misses_when_any_variable_changes() -> TestResult {
        let fixture = Fixture::new("envcount(N)\nset(M \"${N}\")\n")?;
        fixture.host.env_set(b"WEFTI_NOOP_ANY", Some(b"one"));
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        fixture.host.env_set(b"WEFTI_NOOP_OTHER", Some(b"new"));
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        fixture.host.env_set(b"WEFTI_NOOP_OTHER", None);
        assert!(is_hit(&fixture.check(&record)));
        fixture.host.env_set(b"WEFTI_NOOP_ANY", Some(b"two"));
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    /// A fixture whose listfile runs `<make program> --version`. The handler gives
    /// the text of `version`.
    fn version_fixture(
        program: &str,
        version: &'static std::sync::Mutex<&'static str>,
    ) -> Result<Fixture, Box<dyn std::error::Error>> {
        let fixture = Fixture::new(&format!(
            "set(CMAKE_MAKE_PROGRAM /work/tools/ninja CACHE)\nversion({program} V)\n"
        ))?;
        fixture.host.set_command_handler(move |_, _, _| {
            let text = version.lock().map(|text| *text).unwrap_or_default();
            Ok(wefti_host::RunOutput {
                stdout: text.as_bytes().to_vec(),
                results: vec![wefti_host::ProcessResult::Exited(0)],
                ..wefti_host::RunOutput::default()
            })
        })?;
        Ok(fixture)
    }

    #[test]
    fn a_version_query_runs_again_and_misses_on_new_text() -> TestResult {
        static VERSION: std::sync::Mutex<&str> = std::sync::Mutex::new("1.12.1\n");
        let fixture = version_fixture("/work/tools/ninja", &VERSION)?;
        let record = fixture.record()?;
        assert!(is_hit(&fixture.check(&record)));
        *VERSION.lock().map_err(|_| "poisoned")? = "1.13.0\n";
        assert_eq!(miss(&fixture.check(&record)), Some("stamp"));
        Ok(())
    }

    #[test]
    fn a_record_cannot_supply_version_arguments() -> TestResult {
        static VERSION: std::sync::Mutex<&str> = std::sync::Mutex::new("1.12.1\n");
        let fixture = version_fixture("/work/tools/ninja", &VERSION)?;
        let encoded = fixture.record()?;
        let record = NoopRecord::decode(&encoded).ok_or("no record")?;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let called = calls.clone();
        fixture.host.set_command_handler(move |host, request, _| {
            use std::sync::atomic::Ordering;
            called.fetch_add(1, Ordering::Relaxed);
            let command = request
                .pipeline
                .first()
                .ok_or("no command")
                .map_err(wefti_host::HostError::unsupported)?;
            assert_eq!(command.args, [BString::from("--version")]);
            assert_eq!(request.cwd, host.initial_cwd().join("build"));
            assert!(request.env.is_empty());
            assert_eq!(request.timeout, Some(super::VERSION_TIMEOUT));
            Ok(wefti_host::RunOutput {
                stdout: b"1.12.1\n".to_vec(),
                results: vec![wefti_host::ProcessResult::Exited(0)],
                ..wefti_host::RunOutput::default()
            })
        })?;
        assert!(is_hit(&fixture.check(&encoded)));
        let response = record
            .stamps
            .iter()
            .find_map(|stamp| match stamp {
                super::NoopStamp::Query(digest) => Some(digest),
                _ => None,
            })
            .ok_or("no version response")?;
        let mut tampered = super::Writer::default();
        tampered.bytes(super::FORMAT);
        tampered.digest(record.key.as_bytes());
        tampered.i64(record.recorded_at.0);
        tampered.u32(record.recorded_at.1);
        tampered.usize(1);
        tampered.u8(5);
        tampered.digest(response.as_bytes());
        tampered.bytes(b"--custom-argument");
        tampered.usize(0); // No stream chunks.
        tampered.usize(0); // No writes.
        tampered.u8(0); // No generation digests.
        let tampered = tampered.finish().map_err(|_| "cannot encode")?;
        assert_eq!(miss(&fixture.check(&tampered)), Some("damaged record"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn a_version_query_of_another_program_does_not_hit() -> TestResult {
        // The record is a file in the build tree: the check runs only the make
        // program of the cache.
        static VERSION: std::sync::Mutex<&str> = std::sync::Mutex::new("1.0\n");
        let fixture = version_fixture("/work/tools/other", &VERSION)?;
        let mut first = fixture.configure(None);
        let run = fixture.configure(Some(first.interp.cx().cache()));
        assert!(run.record.is_none());
        assert_eq!(run.skipped, Some("process query"));
        Ok(())
    }

    #[test]
    fn a_process_that_is_not_a_version_query_writes_no_record() -> TestResult {
        let fixture = Fixture::new("version(/work/tools/ninja V)\n")?;
        // Without a handler, the run fails: the configure stops with an error. A
        // run that the record cannot check makes the root frame opaque.
        fixture
            .host
            .set_command_handler(|_, _, _| Err(wefti_host::HostError::unsupported("no process")))?;
        let mut interp = fixture.interp(None);
        let (outcome, _) = interp.configure_incremental(
            &fixture.root.join("src"),
            &fixture.root.join("build"),
            &[],
            None,
        );
        assert_ne!(outcome.exit_code, 0);
        assert!(interp.take_noop_record().is_none());
        Ok(())
    }
}

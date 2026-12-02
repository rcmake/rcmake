//! Host wrapper that records the host reads and outputs of active replay units.
//!
//! During an incremental configure, the interpreter host is a [`RecordingHost`]. When
//! no unit records, each operation goes to the inner host after one atomic load. When
//! a unit records, each read adds a [`JournalStamp`] to the innermost unit frame, and
//! each output adds its bytes. An operation that changes the host, starts a process,
//! reads the clock, or reads state that no stamp can verify makes the frame opaque.
//!
//! A frame gives its stamps, outputs, and opaque reason to its parent frame when it
//! ends, so that an outer unit checks the complete host closure of its children.
//!
//! A built-in command that writes files (`configure_file()`, `file(WRITE)`, and
//! others) runs in a [`FileWriteScope`]. Inside a scope, a file write or a directory
//! creation does not make the frame opaque. The frame records it as a
//! [`UnitEffect::WriteFile`] or [`UnitEffect::MakeDir`] effect instead.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use wefti_base::BString;
use wefti_base::hash::Sha256Hasher;
use wefti_host::{
    CommandSpec, ControlledOutput, CopyOptions, DeadlineUpdate, DirEntry, FileKind, FileLockGuard,
    FileTime, Follow, GracefulTimeout, Host, HostResult, Input, JobServerPipe, Metadata, Output,
    ReadRange, ReadSeek, RegistryRoot, RegistryView, RunOutput, RunRequest, ScratchFile, Stream,
    SystemInfo, TimeZone, WriteMode, WriteScope,
};

use super::effects::{
    MAX_WRITE_FILE_BYTES, MAX_WRITE_TOTAL_BYTES, STDERR, STDOUT, UnitEffect, WriteKind,
};
use super::trace::entries_digest;
use super::{JournalDigest, JournalFileStat, JournalStamp};

/// Most stamps in one frame. A frame with more stamps is opaque.
const MAX_STAMPS: usize = 1 << 16;

/// Most output bytes in one frame. A frame with more output is opaque.
const MAX_OUTPUT: usize = 16 << 20;

/// Largest file that a partial read stamps by a whole-file digest. A partial read
/// of a larger file makes the frame opaque.
const MAX_SLICE_STAMP_BYTES: u64 = 16 << 20;

/// The opaque reason of a streamed read that did not end in the frame that opened it.
const STREAM_ACROSS_END: &str = "streamed host read across a unit end";

/// The buffer size that completes the digest of a stream that its reader left.
const STREAM_DRAIN_BYTES: usize = 64 << 10;

/// The file write scope of the built-in command that runs now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileWriteScope {
    /// No scope: each host change makes the unit opaque.
    None = 0,
    /// `configure_file()` and `file(CONFIGURE)`: the command reads the output to
    /// compare it, and writes it only when it differs.
    IfDifferent = 1,
    /// `file(WRITE)` and `file(APPEND)`.
    Always = 2,
    /// `file(MAKE_DIRECTORY)`.
    MakeDir = 3,
    /// A replay applies file effects. The host records no stamp and no effect.
    Replay = 4,
}

impl FileWriteScope {
    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::IfDifferent,
            2 => Self::Always,
            3 => Self::MakeDir,
            4 => Self::Replay,
            _ => Self::None,
        }
    }
}

/// A host write of a unit, before it becomes a [`UnitEffect`].
#[derive(Clone)]
enum HostWrite {
    File {
        path: Vec<u8>,
        kind: WriteKind,
        mode: Option<u32>,
        bytes: Vec<u8>,
    },
    Dir {
        path: Vec<u8>,
    },
    /// A tree removal at the root level of a run. Only the root frame has it.
    RemoveTree {
        path: Vec<u8>,
    },
    /// A file removal at the root level of a run. Only the root frame has it.
    RemoveFile {
        path: Vec<u8>,
    },
}

/// One host change of a whole run, in order, for the no-op record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RunWrite {
    /// A file write or a directory creation.
    Effect(UnitEffect),
    /// `remove_dir_all` of an absolute path, with `/` separators.
    RemoveTree(Vec<u8>),
    /// `remove_file` of an absolute path, with `/` separators.
    RemoveFile(Vec<u8>),
}

/// `true` when `path` is `root` or below it (paths with `/` separators).
fn under(path: &[u8], root: &[u8]) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.first() == Some(&b'/'))
}

/// The entry kind that a stamp observed: `Some(None)` for a missing path.
fn stamp_kind(stamp: &JournalStamp) -> Option<Option<FileKind>> {
    match stamp {
        JournalStamp::Missing { .. } => Some(None),
        JournalStamp::FileHash { .. } | JournalStamp::FileStat { .. } => Some(Some(FileKind::File)),
        JournalStamp::DirEntries { .. } => Some(Some(FileKind::Dir)),
        JournalStamp::Metadata { stat, .. } => Some(Some(stat.kind())),
        _ => None,
    }
}

/// A file that the command of the open scope wrote and did not finish yet. For
/// example, `configure_file()` writes a temporary file and renames it.
struct Pending {
    path: PathBuf,
    mode: Option<u32>,
    bytes: Vec<u8>,
}

/// The open file write scope of a frame.
struct OpenScope {
    kind: FileWriteScope,
    pending: Vec<Pending>,
    /// Stamps of an [`FileWriteScope::IfDifferent`] scope. At the end of the scope,
    /// the stamps of each written file are dropped: they are only the compare check.
    stamps: Vec<JournalStamp>,
    /// Paths of an [`FileWriteScope::IfDifferent`] scope whose read failed because
    /// the file is larger than the read limit. For example, `file(CONFIGURE)` reads
    /// its output with the length of the new content as the limit. At the end of
    /// the scope, each path that the command did not write makes the frame opaque.
    too_large: Vec<PathBuf>,
}

/// The path of a stamp that observes one file system entry.
fn stamp_path(stamp: &JournalStamp) -> Option<&Path> {
    match stamp {
        JournalStamp::FileStat { path, .. }
        | JournalStamp::FileHash { path, .. }
        | JournalStamp::DirEntries { path, .. }
        | JournalStamp::Missing { path }
        | JournalStamp::Link { path, .. }
        | JournalStamp::Canonical { path, .. }
        | JournalStamp::Metadata { path, .. } => Some(path),
        JournalStamp::EnvVar { .. } | JournalStamp::NegativeLookup { .. } => None,
    }
}

/// Host observations of one active unit.
#[derive(Default)]
pub(super) struct HostFrame {
    /// Stamps by observation key. The first observation of each key is kept.
    pub(super) stamps: BTreeMap<Vec<u8>, JournalStamp>,
    /// Outputs in order. Adjacent outputs to one stream are joined.
    pub(super) output: Vec<(u8, Vec<u8>)>,
    output_bytes: usize,
    /// Why the unit cannot replay, if it cannot.
    pub(super) opaque: Option<&'static str>,
    /// File writes and directory creations in order.
    writes: Vec<HostWrite>,
    /// Index in `writes` of the file write of each path.
    files: BTreeMap<Vec<u8>, usize>,
    /// Paths of the directory creations in `writes`.
    dirs: std::collections::BTreeSet<Vec<u8>>,
    /// Bytes of all file writes in `writes`.
    write_bytes: usize,
    scope: Option<OpenScope>,
    /// Paths of the file stamps that replayed units added. The no-op record checks
    /// each of these files by content: the replayed unit can have read it as data.
    pub(super) replayed: BTreeSet<PathBuf>,
    /// Root frame only: the entry kind that the run saw at each path before it
    /// removed the path at the root level. `None` marks a missing path. The run
    /// chose the removal by this kind, so the no-op record checks only the kind.
    pub(super) removed_kinds: BTreeMap<PathBuf, Option<FileKind>>,
    /// The digest of the whole environment, when the frame read it
    /// ([`environment_digest`]).
    pub(super) environment: Option<JournalDigest>,
    /// The version queries that the frame ran ([`RunQuery`]), in order.
    pub(super) queries: Vec<RunQuery>,
    /// The formatted clock reads of the frame ([`FormattedTime`]), in order.
    pub(super) times: Vec<FormattedTime>,
    /// Why the unit cannot replay although the no-op record can check the
    /// observation: a unit replays its effects without a check of its own, but the
    /// no-op record checks each stamp before a whole run.
    pub(super) unit_opaque: Option<&'static str>,
    /// The identity of the frame, for the streamed reads that it opened.
    id: u64,
    /// Streamed reads that the frame opened and that did not end yet. A frame that
    /// ends with an open stream is opaque: the rest of the stream is not stamped.
    open_streams: usize,
}

/// The most version queries that one frame keeps.
const MAX_QUERIES: usize = 64;

/// The most formatted clock reads that one frame keeps.
const MAX_TIMES: usize = 64;

/// A read of the wall clock that gave only formatted text
/// ([`Host::format_now`], `string(TIMESTAMP)`).
///
/// The no-op record formats the clock again with the same format, and compares the
/// text: a `%Y` format holds for a year, and a `%S` format holds for at most one
/// second. A unit replay checks no clock, so a unit with a formatted clock read does
/// not replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FormattedTime {
    /// The format argument, as the command gave it.
    pub(super) format: BString,
    /// `true` for a UTC time, else a local time.
    pub(super) utc: bool,
    /// The formatted text, or `None` when the time could not be represented.
    pub(super) formatted: Option<BString>,
}

/// A bounded process that a configure ran only for its version text:
/// `<program> --version` with no input. The no-op record runs the same request
/// again and compares the result, as a configure that does not skip does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RunQuery {
    /// The absolute program path.
    pub(super) program: BString,
    /// The arguments: `--version`.
    pub(super) args: Vec<BString>,
    /// The absolute working directory.
    pub(super) cwd: PathBuf,
    /// The names of the child environment in order, each with the digest of its
    /// value. The record does not keep the values.
    pub(super) env: Vec<(BString, JournalDigest)>,
    /// `true` when the request discards the standard error.
    pub(super) discard_stderr: bool,
    /// The timeout in milliseconds.
    pub(super) timeout_ms: u64,
    /// The capture limit in bytes.
    pub(super) limit: u64,
    /// The digest of the results and the output.
    pub(super) output: JournalDigest,
}

impl RunQuery {
    /// Return the query of `request`, or `None` when the request is not a version
    /// query.
    fn of(request: &RunRequest, limit: usize, output: &RunOutput) -> Option<Self> {
        let [stage] = request.pipeline.as_slice() else {
            return None;
        };
        let discard_stderr = match request.stderr {
            Output::Capture => false,
            Output::Null => true,
            _ => return None,
        };
        let admitted = stage.args.as_slice() == [BString::from("--version")]
            && wefti_host::path::to_native(&stage.program).is_absolute()
            && request.cwd.is_absolute()
            && matches!(request.stdin, Input::Null)
            && matches!(request.stdout, Output::Capture)
            && !request.tee
            && !request.default_error_mode;
        if !admitted {
            return None;
        }
        let timeout = request.timeout?;
        Some(Self {
            program: stage.program.clone(),
            args: stage.args.clone(),
            cwd: request.cwd.clone(),
            env: request
                .env
                .iter()
                .map(|(name, value)| (name.clone(), JournalDigest::hash(value)))
                .collect(),
            discard_stderr,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            limit: limit as u64,
            output: run_output_digest(output),
        })
    }

    /// Rebuild the request with the values of the live environment `env`. Return
    /// `None` when a value is missing or has another digest.
    pub(super) fn request(&self, env: &[(BString, BString)]) -> Option<RunRequest> {
        let live: BTreeMap<&[u8], &BString> = env
            .iter()
            .map(|(name, value)| (name.as_slice(), value))
            .collect();
        let mut child = Vec::with_capacity(self.env.len());
        for (name, digest) in &self.env {
            let value = live.get(name.as_slice())?;
            if JournalDigest::hash(value) != *digest {
                return None;
            }
            child.push((name.clone(), (*value).clone()));
        }
        Some(RunRequest {
            pipeline: vec![CommandSpec {
                program: self.program.clone(),
                args: self.args.clone(),
            }],
            cwd: self.cwd.clone(),
            env: child,
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: if self.discard_stderr {
                Output::Null
            } else {
                Output::Capture
            },
            timeout: Some(Duration::from_millis(self.timeout_ms)),
            tee: false,
            default_error_mode: false,
        })
    }
}

/// The digest of the results and the output of a process.
pub(super) fn run_output_digest(output: &RunOutput) -> JournalDigest {
    let mut hash = super::trace::JournalHasher::new(b"run-query-output");
    hash.field(1, format!("{:?}", output.results).as_bytes());
    hash.field(2, &output.stdout);
    hash.field(3, &output.stderr);
    hash.finish()
}

/// The digest of a whole environment, independent of the order of the entries.
pub(super) fn environment_digest(env: &[(BString, BString)]) -> JournalDigest {
    let mut entries: Vec<&(BString, BString)> = env.iter().collect();
    entries.sort_unstable();
    let mut hash = super::trace::JournalHasher::new(b"whole-environment");
    hash.usize(1, entries.len());
    for (name, value) in entries {
        hash.field(2, name);
        hash.field(3, value);
    }
    hash.finish()
}

impl HostFrame {
    fn stamp(&mut self, stamp: JournalStamp) {
        let key = stamp.observation_key();
        match self.stamps.get(&key) {
            Some(existing) if *existing != stamp => {
                self.opaque.get_or_insert("conflicting host observations");
            }
            Some(_) => {}
            None if self.stamps.len() >= MAX_STAMPS => {
                self.opaque.get_or_insert("too many host observations");
            }
            None => {
                self.stamps.insert(key, stamp);
            }
        }
    }

    fn output(&mut self, stream: u8, bytes: &[u8]) {
        self.output_bytes = self.output_bytes.saturating_add(bytes.len());
        if self.output_bytes > MAX_OUTPUT {
            self.opaque.get_or_insert("too much output");
            return;
        }
        match self.output.last_mut() {
            Some((last, buffer)) if *last == stream => buffer.extend_from_slice(bytes),
            _ => self.output.push((stream, bytes.to_vec())),
        }
    }

    /// Note a read of the whole environment with this digest.
    fn environment_read(&mut self, digest: JournalDigest) {
        match self.environment {
            Some(existing) if existing != digest => {
                self.opaque.get_or_insert("conflicting host observations");
            }
            _ => self.environment = Some(digest),
        }
        self.unit_opaque.get_or_insert("whole environment read");
    }

    /// Note a formatted clock read.
    fn formatted_time(&mut self, time: FormattedTime) {
        if self.times.len() >= MAX_TIMES {
            self.opaque.get_or_insert("too many clock reads");
            return;
        }
        if !self.times.contains(&time) {
            self.times.push(time);
        }
        self.unit_opaque.get_or_insert("clock read");
    }

    /// Note a version query.
    fn query(&mut self, query: RunQuery) {
        if self.queries.len() >= MAX_QUERIES {
            self.opaque.get_or_insert("too many process queries");
            return;
        }
        if !self.queries.contains(&query) {
            self.queries.push(query);
        }
        self.unit_opaque.get_or_insert("process query");
    }

    /// Add the observations of an ended child frame.
    pub(super) fn absorb(&mut self, child: HostFrame) {
        if let Some(reason) = child.opaque {
            self.opaque.get_or_insert(reason);
        }
        if let Some(reason) = child.unit_opaque {
            self.unit_opaque.get_or_insert(reason);
        }
        if let Some(digest) = child.environment {
            self.environment_read(digest);
        }
        for query in child.queries {
            self.query(query);
        }
        for time in child.times {
            self.formatted_time(time);
        }
        for stamp in child.stamps.into_values() {
            self.stamp(stamp);
        }
        for (stream, bytes) in child.output {
            self.output(stream, &bytes);
        }
        if child.scope.is_some() {
            self.opaque("file write scope across a unit end");
        }
        self.replayed.extend(child.replayed);
        for write in child.writes {
            match write {
                HostWrite::File {
                    path,
                    kind,
                    mode,
                    bytes,
                } => self.add_file(path, kind, mode, bytes),
                HostWrite::Dir { path } => self.add_dir(path),
                HostWrite::RemoveTree { .. } | HostWrite::RemoveFile { .. } => {
                    self.opaque("root removal in a unit frame");
                }
            }
        }
    }

    /// Add stamps of a replayed unit.
    pub(super) fn add_stamps<'a>(&mut self, stamps: impl IntoIterator<Item = &'a JournalStamp>) {
        for stamp in stamps {
            if let Some(path) = stamp_path(stamp) {
                self.replayed.insert(path.to_path_buf());
            }
            self.stamp(stamp.clone());
        }
    }

    /// Add the file effects of a replayed unit.
    pub(super) fn add_writes<'a>(&mut self, effects: impl IntoIterator<Item = &'a UnitEffect>) {
        for effect in effects {
            match effect {
                UnitEffect::WriteFile {
                    path,
                    kind,
                    mode,
                    bytes,
                    ..
                } => self.add_file(path.clone(), *kind, *mode, bytes.clone()),
                UnitEffect::MakeDir { path } => self.add_dir(path.clone()),
                _ => {}
            }
        }
    }

    /// The file effects of the frame, in order.
    pub(super) fn write_effects(&self) -> impl Iterator<Item = UnitEffect> + '_ {
        self.run_writes().filter_map(|write| match write {
            RunWrite::Effect(effect) => Some(effect),
            RunWrite::RemoveTree(_) | RunWrite::RemoveFile(_) => None,
        })
    }

    /// The host changes of the frame, in order, with the root-level removals.
    pub(super) fn run_writes(&self) -> impl Iterator<Item = RunWrite> + '_ {
        self.writes.iter().map(|write| match write {
            HostWrite::File {
                path,
                kind,
                mode,
                bytes,
            } => RunWrite::Effect(UnitEffect::WriteFile {
                path: path.clone(),
                digest: JournalDigest::hash(bytes),
                kind: *kind,
                mode: *mode,
                bytes: bytes.clone(),
            }),
            HostWrite::Dir { path } => RunWrite::Effect(UnitEffect::MakeDir { path: path.clone() }),
            HostWrite::RemoveTree { path } => RunWrite::RemoveTree(path.clone()),
            HostWrite::RemoveFile { path } => RunWrite::RemoveFile(path.clone()),
        })
    }

    /// Record a removal of `path` at the root level of the run. Keep the entry kind
    /// of the first observation of `path`, and drop the stamps of `path`: the run
    /// observes the new state after the removal again.
    fn root_removal(&mut self, path: &Path, tree: bool) {
        let cmake = wefti_host::path::from_native(path).to_vec();
        if self.files.keys().any(|file| under(file, &cmake)) {
            self.opaque("root removal of a written file");
            return;
        }
        self.dirs.retain(|dir| !under(dir, &cmake));
        let mut kind = None;
        self.stamps.retain(|_, stamp| {
            if stamp_path(stamp) != Some(path) {
                return true;
            }
            if kind.is_none() {
                kind = stamp_kind(stamp);
            }
            false
        });
        if let Some(kind) = kind {
            self.removed_kinds.entry(path.to_path_buf()).or_insert(kind);
        }
        self.writes.push(if tree {
            HostWrite::RemoveTree { path: cmake }
        } else {
            HostWrite::RemoveFile { path: cmake }
        });
    }

    /// Record a host read. Inside a [`FileWriteScope::IfDifferent`] scope, keep the
    /// stamp aside until the scope ends.
    fn observe(&mut self, stamp: JournalStamp) {
        match &mut self.scope {
            Some(scope) if scope.kind == FileWriteScope::IfDifferent => {
                if scope.stamps.len() >= MAX_STAMPS {
                    self.opaque.get_or_insert("too many host observations");
                } else {
                    scope.stamps.push(stamp);
                }
            }
            _ => self.stamp(stamp),
        }
    }

    fn opaque(&mut self, reason: &'static str) {
        self.opaque.get_or_insert(reason);
    }

    /// Add a directory creation once for each path.
    fn add_dir(&mut self, path: Vec<u8>) {
        if !self.dirs.contains(&path) {
            self.dirs.insert(path.clone());
            self.writes.push(HostWrite::Dir { path });
        }
    }

    /// Add the final content of a file. A later write of the same path replaces the
    /// earlier write and moves it to the end, so that the replay keeps the order of
    /// the last writes when two paths name the same file. When the two contents
    /// differ, a live run always changes the file, so the replay must always write
    /// it too.
    fn add_file(&mut self, path: Vec<u8>, kind: WriteKind, mode: Option<u32>, bytes: Vec<u8>) {
        if self.opaque.is_some() {
            return;
        }
        if bytes.len() > MAX_WRITE_FILE_BYTES {
            self.opaque("file write above the replay budget");
            return;
        }
        let earlier = self.files.remove(&path).and_then(|index| {
            if index >= self.writes.len() {
                return None;
            }
            for slot in self.files.values_mut() {
                if *slot > index {
                    *slot -= 1;
                }
            }
            match self.writes.remove(index) {
                HostWrite::File {
                    kind, mode, bytes, ..
                } => Some((kind, mode, bytes)),
                HostWrite::Dir { .. }
                | HostWrite::RemoveTree { .. }
                | HostWrite::RemoveFile { .. } => None,
            }
        });
        let added = bytes.len();
        let (kind, mode, removed) = match earlier {
            Some((old_kind, old_mode, old_bytes)) => {
                let kind = if old_bytes != bytes || old_kind == WriteKind::Always {
                    WriteKind::Always
                } else {
                    kind
                };
                (kind, mode.or(old_mode), old_bytes.len())
            }
            None => (kind, mode, 0),
        };
        self.files.insert(path.clone(), self.writes.len());
        self.writes.push(HostWrite::File {
            path,
            kind,
            mode,
            bytes,
        });
        self.charge_write(added, removed);
    }

    /// Append to a file that the unit wrote before.
    fn append_file(&mut self, path: &[u8], data: &[u8]) {
        let entry = self
            .files
            .get(path)
            .and_then(|index| match self.writes.get_mut(*index) {
                Some(HostWrite::File { kind, bytes, .. }) => Some((kind, bytes)),
                _ => None,
            });
        let Some((kind, bytes)) = entry else {
            self.opaque("append to a file that the unit did not write");
            return;
        };
        if bytes.len().saturating_add(data.len()) > MAX_WRITE_FILE_BYTES {
            self.opaque("file write above the replay budget");
            return;
        }
        *kind = WriteKind::Always;
        bytes.extend_from_slice(data);
        self.charge_write(data.len(), 0);
    }

    fn charge_write(&mut self, added: usize, removed: usize) {
        self.write_bytes = self
            .write_bytes
            .saturating_sub(removed)
            .saturating_add(added);
        if self.write_bytes > MAX_WRITE_TOTAL_BYTES {
            self.opaque("file writes above the replay budget");
            self.writes.clear();
            self.files.clear();
            self.dirs.clear();
            self.write_bytes = 0;
        }
    }

    fn begin_scope(&mut self, kind: FileWriteScope) {
        if self.scope.is_some() {
            self.opaque("nested file write scope");
            return;
        }
        self.scope = Some(OpenScope {
            kind,
            pending: Vec::new(),
            stamps: Vec::new(),
            too_large: Vec::new(),
        });
    }

    /// End the open scope: record its finished files, and keep each stamp that does
    /// not observe one of them.
    fn end_scope(&mut self) {
        let Some(scope) = self.scope.take() else {
            return;
        };
        let kind = match scope.kind {
            FileWriteScope::IfDifferent => WriteKind::IfDifferent,
            _ => WriteKind::Always,
        };
        let written: Vec<PathBuf> = scope.pending.iter().map(|file| file.path.clone()).collect();
        for file in scope.pending {
            self.add_file(
                wefti_host::path::from_native(&file.path).to_vec(),
                kind,
                file.mode,
                file.bytes,
            );
        }
        for stamp in scope.stamps {
            if !stamp_path(&stamp).is_some_and(|path| written.iter().any(|file| file == path)) {
                self.stamp(stamp);
            }
        }
        if scope
            .too_large
            .iter()
            .any(|path| !written.iter().any(|file| file == path))
        {
            self.opaque("unverifiable host read");
        }
    }

    /// A read inside a scope failed because the file is larger than the read limit.
    /// Inside a [`FileWriteScope::IfDifferent`] scope, this is the compare check of
    /// an output that is longer than the new content, if the command then writes it.
    fn read_too_large(&mut self, path: &Path) {
        match &mut self.scope {
            Some(scope) if scope.kind == FileWriteScope::IfDifferent && path.is_absolute() => {
                if scope.too_large.len() >= MAX_STAMPS {
                    self.opaque.get_or_insert("too many host observations");
                } else {
                    scope.too_large.push(path.to_path_buf());
                }
            }
            _ => self.opaque("unverifiable host read"),
        }
    }

    fn pending(&mut self, path: &Path) -> Option<&mut Pending> {
        self.scope
            .as_mut()?
            .pending
            .iter_mut()
            .find(|file| file.path == path)
    }

    /// A file write inside a scope succeeded.
    fn file_written(&mut self, path: &Path, data: &[u8], mode: WriteMode) {
        let kind = self
            .scope
            .as_ref()
            .map_or(FileWriteScope::None, |scope| scope.kind);
        if !matches!(kind, FileWriteScope::IfDifferent | FileWriteScope::Always)
            || !path.is_absolute()
        {
            self.opaque("host write");
            return;
        }
        match mode {
            WriteMode::Truncate | WriteMode::CreateNew => {
                if data.len() > MAX_WRITE_FILE_BYTES {
                    self.opaque("file write above the replay budget");
                    if let Some(scope) = &mut self.scope {
                        scope.pending.retain(|file| file.path != path);
                    }
                    return;
                }
                match self.pending(path) {
                    Some(file) => data.clone_into(&mut file.bytes),
                    None => {
                        if let Some(scope) = &mut self.scope {
                            scope.pending.push(Pending {
                                path: path.to_path_buf(),
                                mode: None,
                                bytes: data.to_vec(),
                            });
                        }
                    }
                }
            }
            WriteMode::Append => {
                if let Some(file) = self.pending(path) {
                    if file.bytes.len().saturating_add(data.len()) > MAX_WRITE_FILE_BYTES {
                        self.opaque("file write above the replay budget");
                    } else {
                        file.bytes.extend_from_slice(data);
                    }
                } else if kind == FileWriteScope::Always {
                    self.append_file(&wefti_host::path::from_native(path), data);
                } else {
                    self.opaque("host write");
                }
            }
            WriteMode::TruncateRegular | WriteMode::AppendRegular => self.opaque("host write"),
        }
    }

    /// A directory creation inside a scope succeeded.
    fn dir_created(&mut self, path: &Path) {
        if self.scope.is_none() || !path.is_absolute() {
            self.opaque("host write");
            return;
        }
        self.add_dir(wefti_host::path::from_native(path).to_vec());
    }

    /// A permission change inside a scope succeeded.
    fn permissions_set(&mut self, path: &Path, mode: u32) {
        match self.pending(path) {
            Some(file) => file.mode = Some(mode & 0o7777),
            None => self.opaque("host write"),
        }
    }

    /// A rename inside a scope succeeded.
    fn renamed(&mut self, from: &Path, to: &Path) {
        if !to.is_absolute() || self.pending(from).is_none() {
            self.opaque("host write");
            return;
        }
        if let Some(scope) = &mut self.scope {
            scope.pending.retain(|file| file.path != to);
            if let Some(file) = scope.pending.iter_mut().find(|file| file.path == from) {
                file.path = to.to_path_buf();
            }
        }
    }

    /// A file removal inside a scope succeeded.
    fn removed(&mut self, path: &Path) {
        if self.pending(path).is_none() {
            self.opaque("host write");
            return;
        }
        if let Some(scope) = &mut self.scope {
            scope.pending.retain(|file| file.path != path);
        }
    }
}

/// Frames shared between the interpreter and its [`RecordingHost`].
#[derive(Default)]
pub(crate) struct HostLog {
    depth: AtomicUsize,
    /// The identity of the last frame that started.
    last_frame: AtomicU64,
    /// Incremented by each host change, so that a verified stamp memo can expire.
    epoch: AtomicU64,
    frames: Mutex<Vec<HostFrame>>,
    /// The [`FileWriteScope`] of the built-in command that runs now.
    write_scope: AtomicU8,
    /// `true` while a root frame collects the whole run for the no-op record.
    run_on: AtomicBool,
    /// What the run observed beyond the stamps, while `run_on` is set.
    run_track: Mutex<RunTrack>,
    /// `true` while the running command only asks for the entry kind of the
    /// paths that it stats (`include()`, `add_subdirectory()`, or the engine before
    /// the first command).
    kind_context: AtomicBool,
}

/// What a whole run observed beyond the stamps of its root frame.
#[derive(Default)]
pub(super) struct RunTrack {
    /// Whole-file reads of each absolute path.
    pub(super) reads: BTreeMap<PathBuf, u32>,
    /// Metadata queries (path, follow) in a kind-only context.
    pub(super) kind_queries: BTreeSet<(PathBuf, bool)>,
    /// Metadata queries (path, follow) in another context.
    pub(super) full_queries: BTreeSet<(PathBuf, bool)>,
}

impl RunTrack {
    /// `true` when the run used only the entry kind of `path` with `follow`.
    pub(super) fn kind_only(&self, path: &Path, follow: bool) -> bool {
        let key = (path.to_path_buf(), follow);
        self.kind_queries.contains(&key) && !self.full_queries.contains(&key)
    }
}

/// Restores the previous [`FileWriteScope`] when it is dropped, and ends the scope
/// in the innermost frame.
pub(crate) struct WriteScopeGuard {
    log: Arc<HostLog>,
    kind: FileWriteScope,
    previous: u8,
}

impl Drop for WriteScopeGuard {
    fn drop(&mut self) {
        self.log.write_scope.store(self.previous, Ordering::Release);
        if self.kind != FileWriteScope::Replay {
            self.log.with_top(HostFrame::end_scope);
        }
    }
}

impl HostLog {
    fn frames(&self) -> MutexGuard<'_, Vec<HostFrame>> {
        self.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a host read now adds a stamp to a recording unit.
    fn records(&self) -> bool {
        self.active() && self.write_scope() != FileWriteScope::Replay
    }

    fn active(&self) -> bool {
        self.depth.load(Ordering::Acquire) > 0
    }

    /// The number of host changes so far.
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn write_scope(&self) -> FileWriteScope {
        FileWriteScope::from_code(self.write_scope.load(Ordering::Acquire))
    }

    /// Open a file write scope until the guard drops. In a scope other than
    /// [`FileWriteScope::Replay`], the innermost frame records the file writes.
    pub(super) fn begin_write_scope(self: &Arc<Self>, kind: FileWriteScope) -> WriteScopeGuard {
        let previous = self.write_scope.swap(kind as u8, Ordering::AcqRel);
        if kind != FileWriteScope::Replay {
            self.with_top(|frame| frame.begin_scope(kind));
        }
        WriteScopeGuard {
            log: Arc::clone(self),
            kind,
            previous,
        }
    }

    /// Record a host change of a scoped write operation. `record` runs on the
    /// innermost frame when the operation succeeded.
    fn scoped_change<T>(
        &self,
        scope: FileWriteScope,
        result: &HostResult<T>,
        record: impl FnOnce(&mut HostFrame),
    ) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        if scope == FileWriteScope::Replay {
            return;
        }
        match result {
            Ok(_) => self.with_top(record),
            Err(_) => self.opaque("host write failed"),
        }
    }

    /// Start a root frame that collects each host observation of the run, below
    /// all unit frames, and start to count whole-file reads. Return `false` when a
    /// frame is already open.
    pub(super) fn start_run(&self) -> bool {
        let mut frames = self.frames();
        if !frames.is_empty() {
            return false;
        }
        frames.push(self.new_frame());
        self.depth.store(frames.len(), Ordering::Release);
        *self
            .run_track
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = RunTrack::default();
        self.kind_context.store(true, Ordering::Release);
        self.run_on.store(true, Ordering::Release);
        true
    }

    /// Mark whether the command that runs now only asks for entry kinds.
    pub(super) fn set_kind_context(&self, kind_only: bool) {
        self.kind_context.store(kind_only, Ordering::Release);
    }

    /// Note a metadata query for the root frame. `kind_only` marks a query that
    /// asks only for the entry kind.
    fn note_metadata(&self, path: &Path, follow: Follow, kind_only: bool) {
        if !self.run_on.load(Ordering::Acquire) || !path.is_absolute() {
            return;
        }
        let key = (path.to_path_buf(), matches!(follow, Follow::Yes));
        let mut track = self
            .run_track
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if kind_only || self.kind_context.load(Ordering::Acquire) {
            track.kind_queries.insert(key);
        } else {
            track.full_queries.insert(key);
        }
    }

    /// End the root frame of [`Self::start_run`]. Return it with the read counts,
    /// or `None` when other frames are still open.
    pub(super) fn finish_run(&self) -> Option<(HostFrame, RunTrack)> {
        if !self.run_on.swap(false, Ordering::AcqRel) {
            return None;
        }
        let track = std::mem::take(
            &mut *self
                .run_track
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut frames = self.frames();
        if frames.len() != 1 {
            return None;
        }
        let root = frames.pop()?;
        self.depth.store(frames.len(), Ordering::Release);
        Some((root, track))
    }

    /// `true` when only the root frame of [`Self::start_run`] is open: no unit
    /// records, and a host change belongs to the run itself.
    fn root_level(&self) -> bool {
        self.run_on.load(Ordering::Acquire) && self.depth.load(Ordering::Acquire) == 1
    }

    /// Record a host change at the root level of the run: a directory creation or a
    /// removal. A failed change or a relative path makes the root frame opaque.
    fn root_change(&self, path: &Path, result: &HostResult<()>, change: RootChange) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let mut frames = self.frames();
        let Some(root) = frames.first_mut() else {
            return;
        };
        if result.is_err() || !path.is_absolute() {
            root.opaque("host write failed");
            return;
        }
        match change {
            RootChange::MakeDir => root.add_dir(wefti_host::path::from_native(path).to_vec()),
            RootChange::RemoveTree => root.root_removal(path, true),
            RootChange::RemoveFile => root.root_removal(path, false),
        }
    }

    /// Count one whole-file read of `path` for the root frame.
    fn count_read(&self, path: &Path) {
        if !self.run_on.load(Ordering::Acquire) || !path.is_absolute() {
            return;
        }
        let mut track = self
            .run_track
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = track.reads.get_mut(path) {
            *count = count.saturating_add(1);
        } else {
            track.reads.insert(path.to_path_buf(), 1);
        }
    }

    /// Start a frame for a unit that starts to record.
    pub(super) fn push(&self) {
        let frame = self.new_frame();
        let mut frames = self.frames();
        frames.push(frame);
        self.depth.store(frames.len(), Ordering::Release);
    }

    fn new_frame(&self) -> HostFrame {
        HostFrame {
            id: self
                .last_frame
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1),
            ..HostFrame::default()
        }
    }

    /// End the innermost frame and return it.
    pub(super) fn pop(&self) -> HostFrame {
        let mut frames = self.frames();
        let mut frame = frames.pop().unwrap_or_default();
        self.depth.store(frames.len(), Ordering::Release);
        if frame.open_streams > 0 {
            frame.opaque.get_or_insert(STREAM_ACROSS_END);
        }
        frame
    }

    /// Note a streamed read that starts in the innermost frame. Return the identity
    /// of that frame, or `None` when no frame records.
    fn open_stream(&self) -> Option<u64> {
        if !self.records() {
            return None;
        }
        let mut frames = self.frames();
        let frame = frames.last_mut()?;
        frame.open_streams = frame.open_streams.saturating_add(1);
        Some(frame.id)
    }

    /// End a streamed read that started in the frame `id`. The innermost frame gets
    /// `stamp`, or becomes opaque when `stamp` is `None`. When another frame is the
    /// innermost frame now, the stream crossed a frame boundary: the innermost frame
    /// becomes opaque, and the frame `id` stays opaque by its open stream.
    fn close_stream(&self, id: u64, stamp: Option<JournalStamp>) {
        let mut frames = self.frames();
        let Some(frame) = frames.last_mut() else {
            return;
        };
        if frame.id != id {
            frame.opaque.get_or_insert(STREAM_ACROSS_END);
            return;
        }
        frame.open_streams = frame.open_streams.saturating_sub(1);
        match stamp {
            Some(stamp) => frame.observe(stamp),
            None => {
                frame.opaque.get_or_insert("streamed host read");
            }
        }
    }

    /// End a streamed read of the frame `id` that gave no byte, without a stamp.
    fn close_stream_unused(&self, id: u64) {
        let mut frames = self.frames();
        let Some(frame) = frames.last_mut() else {
            return;
        };
        if frame.id == id {
            frame.open_streams = frame.open_streams.saturating_sub(1);
        } else {
            frame.opaque.get_or_insert(STREAM_ACROSS_END);
        }
    }

    /// Run `f` on the innermost frame, if a unit records.
    pub(super) fn with_top(&self, f: impl FnOnce(&mut HostFrame)) {
        if !self.active() {
            return;
        }
        if let Some(frame) = self.frames().last_mut() {
            f(frame);
        }
    }

    fn opaque(&self, reason: &'static str) {
        self.with_top(|frame| {
            frame.opaque.get_or_insert(reason);
        });
    }

    fn changed(&self, reason: &'static str) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.opaque(reason);
    }

    fn stamp(&self, stamp: impl FnOnce() -> Option<JournalStamp>) {
        if !self.active() || self.write_scope() == FileWriteScope::Replay {
            return;
        }
        match stamp() {
            Some(stamp) => self.with_top(|frame| frame.observe(stamp)),
            None => self.opaque("unverifiable host read"),
        }
    }

    /// Record a whole-file read. A read that fails because the file is larger than
    /// the limit inside a [`FileWriteScope::IfDifferent`] scope stays aside until
    /// the scope ends.
    fn stamp_read(&self, path: &Path, range: ReadRange, result: &HostResult<Vec<u8>>) {
        if result.is_ok() {
            self.count_read(path);
        }
        if let Err(error) = result
            && error.kind == ErrorKind::FileTooLarge
            && self.active()
            && self.write_scope() == FileWriteScope::IfDifferent
        {
            self.with_top(|frame| frame.read_too_large(path));
            return;
        }
        self.stamp(|| read_stamp(path, range, result));
    }
}

/// A host change that the root frame records at the root level of a run.
#[derive(Clone, Copy)]
enum RootChange {
    MakeDir,
    RemoveTree,
    RemoveFile,
}

/// Host that records the host reads and outputs of active replay units.
pub(crate) struct RecordingHost {
    pub(super) inner: Arc<dyn Host>,
    pub(super) log: Arc<HostLog>,
}

fn absolute(path: &Path) -> Option<PathBuf> {
    path.is_absolute().then(|| path.to_path_buf())
}

fn missing_or_opaque(path: &Path, error: &wefti_host::HostError) -> Option<JournalStamp> {
    (error.kind == ErrorKind::NotFound)
        .then(|| absolute(path).map(|path| JournalStamp::Missing { path }))
        .flatten()
}

fn metadata_stamp(
    path: &Path,
    follow: Follow,
    result: &HostResult<Metadata>,
) -> Option<JournalStamp> {
    match result {
        Ok(metadata) => Some(JournalStamp::Metadata {
            path: absolute(path)?,
            follow: matches!(follow, Follow::Yes),
            stat: JournalFileStat::from(metadata),
        }),
        Err(error) => missing_or_opaque(path, error),
    }
}

fn read_stamp(path: &Path, range: ReadRange, result: &HostResult<Vec<u8>>) -> Option<JournalStamp> {
    match (result, range) {
        (Ok(bytes), ReadRange::All { .. }) => Some(JournalStamp::FileHash {
            path: absolute(path)?,
            digest: JournalDigest::hash(bytes),
        }),
        (Ok(_), _) => None,
        (Err(error), _) => missing_or_opaque(path, error),
    }
}

impl RecordingHost {
    /// Read a part of a file while a unit records. The journal has no partial-read
    /// stamp, so stamp the digest of the whole file. The partial result must be the
    /// same part of the whole content, else the file changed between the reads and
    /// the frame is opaque.
    fn read_slice(
        &self,
        p: &Path,
        offset: u64,
        len: Option<u64>,
        read: impl Fn(ReadRange) -> HostResult<Vec<u8>>,
    ) -> HostResult<Vec<u8>> {
        let whole = read(ReadRange::All {
            limit: MAX_SLICE_STAMP_BYTES,
        });
        let result = read(ReadRange::Slice { offset, len });
        match (&whole, &result) {
            (Ok(content), Ok(part)) if slice_of(content, offset, len) == Some(part.as_slice()) => {
                self.log.stamp_read(
                    p,
                    ReadRange::All {
                        limit: MAX_SLICE_STAMP_BYTES,
                    },
                    &whole,
                );
            }
            (Err(error), Err(_)) if error.kind == ErrorKind::NotFound => {
                self.log
                    .stamp_read(p, ReadRange::Slice { offset, len }, &result);
            }
            _ => self.log.opaque("unverifiable host read"),
        }
        result
    }

    /// Prepare a streamed read while a unit records. The reader hashes the bytes
    /// as they pass, so a stream of any size uses no buffer. The frame gets the
    /// whole-file digest when the stream ends ([`StampedStream`]).
    ///
    /// `len` is the size of the opened file, when the host knows it. A file above
    /// [`MAX_SLICE_STAMP_BYTES`] makes the frame opaque, so it needs no hashing.
    fn stamp_stream<'a>(
        &'a self,
        path: &Path,
        reader: Box<dyn ReadSeek + 'a>,
        len: Option<u64>,
    ) -> Box<dyn ReadSeek + 'a> {
        let Some(frame) = self.log.open_stream() else {
            return reader;
        };
        Box::new(StampedStream {
            inner: reader,
            log: &self.log,
            path: path.to_path_buf(),
            frame,
            hasher: Some(Sha256Hasher::new()),
            position: 0,
            whole: len.is_none_or(|len| len <= MAX_SLICE_STAMP_BYTES),
            touched: false,
        })
    }

    /// Stamp a streamed open that failed.
    fn stamp_open_error(&self, path: &Path, error: &wefti_host::HostError) {
        if self.log.records() {
            self.log.stamp(|| missing_or_opaque(path, error));
        }
    }
}

/// A streamed read of a recording unit.
///
/// The reader hashes each byte that it gives, from the start of the file to its end.
/// When the stream ends, the frame that opened it gets a whole-file digest stamp.
/// The stream ends when a read gives no more bytes, or when the reader drops: then
/// the reader reads and hashes the rest of the file, because the bytes that it gave
/// are the start of that content.
///
/// A seek to another position, a read error, or a file above
/// [`MAX_SLICE_STAMP_BYTES`] makes the frame opaque. A reader that drops before it
/// gives a byte observed no content, and adds no stamp.
struct StampedStream<'a> {
    inner: Box<dyn ReadSeek + 'a>,
    log: &'a HostLog,
    path: PathBuf,
    /// The frame that opened the stream.
    frame: u64,
    /// The digest of the bytes from the start to `position`. `None` after the
    /// stream ended.
    hasher: Option<Sha256Hasher>,
    position: u64,
    /// `false` after a seek or an error: the hashed bytes are not the whole file.
    whole: bool,
    /// `true` after the reader got a byte, an error, or a new position.
    touched: bool,
}

impl StampedStream<'_> {
    /// Hash the bytes that a read gave. A stream that is not whole needs no more
    /// hashing: its frame becomes opaque.
    fn hashed(&mut self, bytes: &[u8]) {
        self.position = self.position.saturating_add(bytes.len() as u64);
        if self.position > MAX_SLICE_STAMP_BYTES {
            self.whole = false;
        }
        if self.whole
            && let Some(hasher) = &mut self.hasher
        {
            hasher.update(bytes);
        }
    }

    /// End the stream: give the frame the digest, or make it opaque.
    fn finish(&mut self) {
        let Some(hasher) = self.hasher.take() else {
            return;
        };
        let stamp = if self.whole {
            self.log.count_read(&self.path);
            absolute(&self.path).map(|path| JournalStamp::FileHash {
                path,
                digest: JournalDigest::from_bytes(hasher.finalize_bytes()),
            })
        } else {
            None
        };
        self.log.close_stream(self.frame, stamp);
    }
}

impl std::io::Read for StampedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let result = self.inner.read(buf);
        match &result {
            Ok(0) if !buf.is_empty() => self.finish(),
            Ok(len) => {
                self.touched |= *len > 0;
                if self.hasher.is_none() {
                    // A read after the end gave bytes: the file grew.
                    if *len > 0 {
                        self.log.opaque("streamed host read");
                    }
                } else if let Some(bytes) = buf.get(..*len) {
                    self.hashed(bytes);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => {
                self.whole = false;
                self.touched = true;
            }
        }
        result
    }
}

impl std::io::Seek for StampedStream<'_> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let result = self.inner.seek(pos);
        if !matches!(&result, Ok(position) if *position == self.position) {
            // The reader moved, or learned the size: the next bytes are not the
            // next part of the hashed content.
            self.whole = false;
            self.touched = true;
            if let Ok(position) = &result {
                self.position = *position;
            }
        }
        result
    }
}

impl Drop for StampedStream<'_> {
    fn drop(&mut self) {
        if self.hasher.is_none() {
            return;
        }
        if !self.touched {
            // The reader observed no content.
            self.hasher = None;
            self.log.close_stream_unused(self.frame);
            return;
        }
        let mut buffer = vec![0; STREAM_DRAIN_BYTES];
        while self.whole && self.hasher.is_some() {
            match self.inner.read(&mut buffer) {
                Ok(0) => break,
                Ok(len) => match buffer.get(..len) {
                    Some(bytes) => self.hashed(bytes),
                    None => self.whole = false,
                },
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => self.whole = false,
            }
        }
        self.finish();
    }
}

/// The part of `content` that a [`ReadRange::Slice`] read returns.
fn slice_of(content: &[u8], offset: u64, len: Option<u64>) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?.min(content.len());
    let rest = content.get(start..)?;
    let take = len.map_or(rest.len(), |len| {
        usize::try_from(len).map_or(rest.len(), |len| len.min(rest.len()))
    });
    rest.get(..take)
}

impl Host for RecordingHost {
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        let result = self.inner.metadata(p, follow);
        self.log.note_metadata(p, follow, false);
        self.log.stamp(|| metadata_stamp(p, follow, &result));
        result
    }

    fn entry_kind(&self, p: &Path, follow: Follow) -> HostResult<FileKind> {
        if !self.log.active() {
            return self.inner.entry_kind(p, follow);
        }
        let result = self.inner.metadata(p, follow);
        self.log.note_metadata(p, follow, true);
        self.log.stamp(|| metadata_stamp(p, follow, &result));
        result.map(|metadata| metadata.kind)
    }

    fn release_cache(&self) {
        self.inner.release_cache();
    }

    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        let result = self.inner.metadata_fresh(p, follow);
        self.log.note_metadata(p, follow, false);
        self.log.stamp(|| metadata_stamp(p, follow, &result));
        result
    }

    fn write_access_denied(&self, p: &Path) -> bool {
        self.log.opaque("host write access query");
        self.inner.write_access_denied(p)
    }

    fn directory_times_track_names(&self) -> bool {
        self.inner.directory_times_track_names()
    }

    fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>> {
        if let ReadRange::Slice { offset, len } = range
            && self.log.records()
        {
            return self.read_slice(p, offset, len, |range| self.inner.read(p, range));
        }
        let result = self.inner.read(p, range);
        self.log.stamp_read(p, range, &result);
        result
    }

    fn read_with_origin(&self, p: &Path, range: ReadRange, origin: &Path) -> HostResult<Vec<u8>> {
        if let ReadRange::Slice { offset, len } = range
            && self.log.records()
        {
            return self.read_slice(p, offset, len, |range| {
                self.inner.read_with_origin(p, range, origin)
            });
        }
        let result = self.inner.read_with_origin(p, range, origin);
        self.log.stamp_read(p, range, &result);
        result
    }

    fn read_regular(&self, p: &Path, limit: u64) -> HostResult<Vec<u8>> {
        let result = self.inner.read_regular(p, limit);
        self.log.stamp_read(p, ReadRange::All { limit }, &result);
        result
    }

    fn read_chunks(&self, p: &Path, consume: &mut dyn FnMut(&[u8])) -> HostResult<()> {
        if !self.log.active() {
            return self.inner.read_chunks(p, consume);
        }
        let mut hasher = Sha256::new();
        let result = self.inner.read_chunks(p, &mut |chunk| {
            hasher.update(chunk);
            consume(chunk);
        });
        let digest = JournalDigest::from_bytes(hasher.finalize().into());
        if result.is_ok() {
            self.log.count_read(p);
        }
        self.log.stamp(|| match &result {
            Ok(()) => Some(JournalStamp::FileHash {
                path: absolute(p)?,
                digest,
            }),
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()> {
        let scope = self.log.write_scope();
        if scope == FileWriteScope::None {
            self.log.changed("host write");
            return self.inner.write(p, data, mode);
        }
        let result = self.inner.write(p, data, mode);
        // A failed exclusive creation changes nothing: `configure_file()` then tries
        // the next temporary name.
        let exists = matches!(&result, Err(error) if error.kind == ErrorKind::AlreadyExists)
            && matches!(mode, WriteMode::CreateNew);
        if !exists {
            self.log
                .scoped_change(scope, &result, |frame| frame.file_written(p, data, mode));
        }
        result
    }

    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
        let result = self.inner.read_dir(p);
        self.log.stamp(|| match &result {
            Ok(entries) => Some(JournalStamp::DirEntries {
                path: absolute(p)?,
                digest: entries_digest(entries.clone()),
            }),
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        let result = self.inner.read_dir_bounded(p, limit);
        self.log.stamp(|| match &result {
            Ok((entries, false)) => Some(JournalStamp::DirEntries {
                path: absolute(p)?,
                digest: entries_digest(entries.clone()),
            }),
            Ok((_, true)) => None,
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn create_dir_all(&self, p: &Path) -> HostResult<()> {
        let scope = self.log.write_scope();
        if scope == FileWriteScope::None && self.log.root_level() {
            let result = self.inner.create_dir_all(p);
            self.log.root_change(p, &result, RootChange::MakeDir);
            return result;
        }
        if scope == FileWriteScope::None {
            self.log.changed("host write");
            return self.inner.create_dir_all(p);
        }
        let result = self.inner.create_dir_all(p);
        self.log
            .scoped_change(scope, &result, |frame| frame.dir_created(p));
        result
    }

    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.create_private_dir(p)
    }

    fn remove_file(&self, p: &Path) -> HostResult<()> {
        let scope = self.log.write_scope();
        if scope == FileWriteScope::None && self.log.root_level() {
            let result = self.inner.remove_file(p);
            self.log.root_change(p, &result, RootChange::RemoveFile);
            return result;
        }
        if scope == FileWriteScope::None {
            self.log.changed("host write");
            return self.inner.remove_file(p);
        }
        let result = self.inner.remove_file(p);
        self.log
            .scoped_change(scope, &result, |frame| frame.removed(p));
        result
    }

    fn remove_dir(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.remove_dir(p)
    }

    fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
        if self.log.write_scope() == FileWriteScope::None && self.log.root_level() {
            let result = self.inner.remove_dir_all(p);
            self.log.root_change(p, &result, RootChange::RemoveTree);
            return result;
        }
        self.log.changed("host write");
        self.inner.remove_dir_all(p)
    }

    fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
        let scope = self.log.write_scope();
        if scope == FileWriteScope::None {
            self.log.changed("host write");
            return self.inner.rename(from, to);
        }
        let result = self.inner.rename(from, to);
        self.log
            .scoped_change(scope, &result, |frame| frame.renamed(from, to));
        result
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.rename_noreplace(from, to)
    }

    fn lock_file(
        &self,
        path: &Path,
        timeout: Option<Duration>,
    ) -> HostResult<Box<dyn FileLockGuard>> {
        self.log.changed("host file lock");
        self.inner.lock_file(path, timeout)
    }

    fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.copy_file(from, to, opts)
    }

    fn symlink(&self, target: &Path, link: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.symlink(target, link)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.hard_link(src, dst)
    }

    fn read_link(&self, p: &Path) -> HostResult<PathBuf> {
        let result = self.inner.read_link(p);
        self.log.stamp(|| match &result {
            Ok(target) => Some(JournalStamp::Link {
                path: absolute(p)?,
                target: target.clone(),
            }),
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
        let result = self.inner.canonicalize(p);
        self.log.stamp(|| match &result {
            Ok(target) => Some(JournalStamp::Canonical {
                path: absolute(p)?,
                target: target.clone(),
            }),
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn canonicalize_fresh(&self, p: &Path) -> HostResult<PathBuf> {
        let result = self.inner.canonicalize_fresh(p);
        self.log.stamp(|| match &result {
            Ok(target) => Some(JournalStamp::Canonical {
                path: absolute(p)?,
                target: target.clone(),
            }),
            Err(error) => missing_or_opaque(p, error),
        });
        result
    }

    fn path_on_disk(&self, p: &Path) -> PathBuf {
        self.log.opaque("host path spelling query");
        self.inner.path_on_disk(p)
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()> {
        let scope = self.log.write_scope();
        if scope == FileWriteScope::None {
            self.log.changed("host write");
            return self.inner.set_permissions(p, mode);
        }
        let result = self.inner.set_permissions(p, mode);
        self.log
            .scoped_change(scope, &result, |frame| frame.permissions_set(p, mode));
        result
    }

    fn set_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.set_times(p, atime, mtime)
    }

    fn set_symlink_times(
        &self,
        path: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.set_symlink_times(path, atime, mtime)
    }

    fn env_get(&self, key: &[u8]) -> Option<BString> {
        let value = self.inner.env_get(key);
        self.log.stamp(|| {
            Some(JournalStamp::EnvVar {
                name: key.to_vec(),
                digest: value.as_ref().map(|value| JournalDigest::hash(value)),
            })
        });
        value
    }

    fn env_set(&self, key: &[u8], value: Option<&[u8]>) {
        self.log.changed("environment write");
        self.inner.env_set(key, value);
    }

    fn env_all(&self) -> Vec<(BString, BString)> {
        let env = self.inner.env_all();
        if self.log.active() && self.log.write_scope() != FileWriteScope::Replay {
            let digest = environment_digest(&env);
            self.log.with_top(|frame| frame.environment_read(digest));
        }
        env
    }

    fn env_epoch(&self) -> Option<u64> {
        self.inner.env_epoch()
    }

    fn open_jobserver(&self, auth: &[u8]) -> Option<JobServerPipe> {
        self.log.changed("job server");
        self.inner.open_jobserver(auth)
    }

    fn supports_process_execution(&self) -> bool {
        self.inner.supports_process_execution()
    }

    fn open_read_with_metadata(
        &self,
        path: &Path,
    ) -> HostResult<(Box<dyn ReadSeek + '_>, Option<Metadata>)> {
        match self.inner.open_read_with_metadata(path) {
            Ok((reader, metadata)) => {
                let len = metadata.as_ref().map(|metadata| metadata.len);
                Ok((self.stamp_stream(path, reader, len), metadata))
            }
            Err(error) => {
                self.stamp_open_error(path, &error);
                Err(error)
            }
        }
    }

    fn open_read(&self, path: &Path) -> HostResult<Box<dyn ReadSeek + '_>> {
        match self.inner.open_read(path) {
            Ok(reader) => Ok(self.stamp_stream(path, reader, None)),
            Err(error) => {
                self.stamp_open_error(path, &error);
                Err(error)
            }
        }
    }

    fn scratch_file(&self) -> HostResult<Box<dyn ScratchFile + '_>> {
        self.log.changed("scratch file");
        self.inner.scratch_file()
    }

    fn scratch_file_in(&self, dir: &Path) -> HostResult<Box<dyn ScratchFile + '_>> {
        self.log.changed("scratch file");
        self.inner.scratch_file_in(dir)
    }

    fn write_from(
        &self,
        path: &Path,
        mode: WriteMode,
        input: &mut dyn std::io::Read,
        len: u64,
    ) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.write_from(path, mode, input, len)
    }

    fn registry_host_view(&self) -> Option<RegistryView> {
        self.inner.registry_host_view()
    }

    fn registry_value(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: RegistryView,
    ) -> HostResult<Option<BString>> {
        self.log.opaque("registry read");
        self.inner.registry_value(root, subkey, name, view)
    }

    fn registry_value_with_separator(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: RegistryView,
        separator: Option<&[u8]>,
    ) -> HostResult<Option<BString>> {
        self.log.opaque("registry read");
        self.inner
            .registry_value_with_separator(root, subkey, name, view, separator)
    }

    fn registry_value_names(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        self.log.opaque("registry read");
        self.inner.registry_value_names(root, subkey, view)
    }

    fn registry_subkeys(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        self.log.opaque("registry read");
        self.inner.registry_subkeys(root, subkey, view)
    }

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner.run(req, on_output)
    }

    fn run_confined(
        &self,
        req: &RunRequest,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner.run_confined(req, scope, on_output)
    }

    fn run_bounded_confined(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner.run_bounded_confined(req, limit, scope)
    }

    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner.run_with_timeout_signal(req, timeout, on_output)
    }

    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut DeadlineUpdate<'_>,
    ) -> HostResult<ControlledOutput> {
        self.log.changed("process");
        self.inner.run_controlled(req, graceful, hard_limit, update)
    }

    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        if self.log.active() && self.log.write_scope() != FileWriteScope::Replay {
            let output = self.inner.run_bounded(req, limit);
            match output
                .as_ref()
                .ok()
                .and_then(|output| RunQuery::of(req, limit, output))
            {
                Some(query) => self.log.with_top(|frame| frame.query(query)),
                None => self.log.changed("process"),
            }
            return output;
        }
        self.log.changed("process");
        self.inner.run_bounded(req, limit)
    }

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner.run_bounded_streaming(req, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.log.changed("process");
        self.inner
            .run_bounded_confined_streaming(req, limit, scope, on_output)
    }

    fn write_out(&self, stream: Stream, bytes: &[u8]) {
        let code = match stream {
            Stream::Stdout => STDOUT,
            Stream::Stderr => STDERR,
        };
        self.log.with_top(|frame| frame.output(code, bytes));
        self.inner.write_out(stream, bytes);
    }

    fn read_stdin(&self, limit: u64) -> HostResult<Vec<u8>> {
        self.log.changed("standard input");
        self.inner.read_stdin(limit)
    }

    fn is_terminal(&self, stream: Stream) -> bool {
        self.log.opaque("terminal query");
        self.inner.is_terminal(stream)
    }

    fn terminal_width(&self, stream: Stream) -> Option<usize> {
        self.log.opaque("terminal query");
        self.inner.terminal_width(stream)
    }

    fn now(&self) -> FileTime {
        self.log.opaque("clock read");
        self.inner.now()
    }

    fn now_for_cache(&self) -> FileTime {
        self.inner.now_for_cache()
    }

    fn format_now(&self, format: &[u8], utc: bool) -> Option<BString> {
        let formatted = self.inner.format_now(format, utc);
        if self.log.records() {
            let time = FormattedTime {
                format: BString::from(format),
                utc,
                formatted: formatted.clone(),
            };
            self.log.with_top(|frame| frame.formatted_time(time));
        }
        formatted
    }

    fn note_clock_content(&self) {
        self.inner.note_clock_content();
    }

    fn monotonic(&self) -> Duration {
        self.inner.monotonic()
    }

    fn sleep(&self, duration: Duration) {
        self.inner.sleep(duration);
    }

    fn time_zone(&self) -> TimeZone {
        self.log.opaque("time zone read");
        self.inner.time_zone()
    }

    fn current_exe(&self) -> HostResult<PathBuf> {
        self.inner.current_exe()
    }

    fn initial_cwd(&self) -> PathBuf {
        self.inner.initial_cwd()
    }

    fn system(&self) -> SystemInfo {
        self.inner.system()
    }

    fn effective_uid(&self) -> Option<u32> {
        self.inner.effective_uid()
    }
}

#[cfg(test)]
mod tests {

    use std::io::Seek as _;

    use wefti_host::PureHost;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn recording(path: &Path, bytes: &[u8]) -> Result<RecordingHost, Box<dyn std::error::Error>> {
        let inner = PureHost::default();
        inner.seed_file(path, bytes)?;
        let log = Arc::new(HostLog::default());
        log.push();
        Ok(RecordingHost {
            inner: Arc::new(inner),
            log,
        })
    }

    fn whole_file_stamp(frame: &HostFrame, path: &Path, bytes: &[u8]) -> bool {
        frame.stamps.values().any(|stamp| {
            matches!(stamp, JournalStamp::FileHash { path: stamped, digest }
                if stamped == path && *digest == JournalDigest::hash(bytes))
        })
    }

    #[test]
    fn partial_read_stamps_the_whole_file() -> TestResult {
        let path = Path::new("/tools/ninja");
        let bytes = b"\xcf\xfa\xed\xfe rest of the binary";
        let host = recording(path, bytes)?;
        let head = host.read(
            path,
            ReadRange::Slice {
                offset: 0,
                len: Some(4),
            },
        )?;
        assert_eq!(head, b"\xcf\xfa\xed\xfe");
        let tail = host.read(
            path,
            ReadRange::Slice {
                offset: 5,
                len: None,
            },
        )?;
        assert_eq!(tail, b"rest of the binary");
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(whole_file_stamp(&frame, path, bytes));
        Ok(())
    }

    #[test]
    fn partial_read_past_the_end_matches_the_host() -> TestResult {
        let path = Path::new("/data/short");
        let host = recording(path, b"abc")?;
        let part = host.read(
            path,
            ReadRange::Slice {
                offset: 10,
                len: Some(4),
            },
        )?;
        assert!(part.is_empty());
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(whole_file_stamp(&frame, path, b"abc"));
        Ok(())
    }

    #[test]
    fn partial_read_of_a_missing_file_stamps_the_absence() -> TestResult {
        let host = recording(Path::new("/data/other"), b"x")?;
        let path = Path::new("/data/missing");
        assert!(
            host.read(
                path,
                ReadRange::Slice {
                    offset: 0,
                    len: Some(4)
                }
            )
            .is_err()
        );
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(frame.stamps.values().any(
            |stamp| matches!(stamp, JournalStamp::Missing { path: stamped } if stamped == path)
        ));
        Ok(())
    }

    #[test]
    fn streamed_read_stamps_the_whole_file() -> TestResult {
        let path = Path::new("/tools/cc");
        let bytes = b"compiler bytes";
        let host = recording(path, bytes)?;
        let (mut reader, _) = host.open_read_with_metadata(path)?;
        let mut read = Vec::new();
        reader.read_to_end(&mut read)?;
        drop(reader);
        assert_eq!(read, bytes);
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(whole_file_stamp(&frame, path, bytes));
        Ok(())
    }

    #[test]
    fn streamed_read_hashes_in_chunks_and_misses_after_an_edit() -> TestResult {
        let path = Path::new("/data/big.bin");
        let bytes: Vec<u8> = (0..(3 << 20) + 17)
            .map(|index| (index % 251) as u8)
            .collect();
        let host = recording(path, &bytes)?;
        let mut reader = host.open_read(path)?;
        let mut chunk = vec![0; 4096];
        let mut total = 0;
        loop {
            let len = reader.read(&mut chunk)?;
            if len == 0 {
                break;
            }
            total += len;
        }
        drop(reader);
        assert_eq!(total, bytes.len());
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(whole_file_stamp(&frame, path, &bytes));
        let stamp = frame
            .stamps
            .values()
            .find(|stamp| matches!(stamp, JournalStamp::FileHash { .. }))
            .cloned()
            .ok_or("no file stamp")?;
        assert!(stamp.matches(host.inner.as_ref()));
        host.inner
            .write(path, b"changed", WriteMode::TruncateRegular)?;
        assert!(!stamp.matches(host.inner.as_ref()));
        Ok(())
    }

    #[test]
    fn dropped_partial_stream_stamps_the_whole_file() -> TestResult {
        let path = Path::new("/tools/cc");
        let bytes = b"compiler bytes and more";
        let host = recording(path, bytes)?;
        let mut reader = host.open_read(path)?;
        let mut head = [0; 4];
        reader.read_exact(&mut head)?;
        drop(reader);
        assert_eq!(&head, b"comp");
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(whole_file_stamp(&frame, path, bytes));
        Ok(())
    }

    #[test]
    fn unread_stream_adds_no_stamp() -> TestResult {
        let path = Path::new("/tools/cc");
        let host = recording(path, b"compiler bytes")?;
        let (reader, _) = host.open_read_with_metadata(path)?;
        drop(reader);
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(frame.stamps.is_empty());
        Ok(())
    }

    #[test]
    fn stream_seek_makes_the_frame_opaque() -> TestResult {
        let path = Path::new("/data/file");
        let host = recording(path, b"0123456789")?;
        let mut reader = host.open_read(path)?;
        reader.seek(SeekFrom::End(0))?;
        drop(reader);
        assert_eq!(host.log.pop().opaque, Some("streamed host read"));
        Ok(())
    }

    #[test]
    fn stream_across_a_frame_end_makes_both_frames_opaque() -> TestResult {
        let path = Path::new("/data/file");
        let host = recording(path, b"0123456789")?;
        let mut reader = host.open_read(path)?;
        host.log.push();
        let mut all = Vec::new();
        reader.read_to_end(&mut all)?;
        drop(reader);
        assert_eq!(host.log.pop().opaque, Some(STREAM_ACROSS_END));
        assert_eq!(host.log.pop().opaque, Some(STREAM_ACROSS_END));
        Ok(())
    }

    #[test]
    fn oversized_stream_makes_the_frame_opaque() -> TestResult {
        let path = Path::new("/tools/clang");
        let len = usize::try_from(MAX_SLICE_STAMP_BYTES)? + 1;
        let host = recording(path, &vec![7; len])?;
        let mut reader = host.open_read(path)?;
        let mut all = Vec::new();
        reader.read_to_end(&mut all)?;
        drop(reader);
        assert_eq!(all.len(), len);
        let frame = host.log.pop();
        assert_eq!(frame.opaque, Some("streamed host read"));
        assert!(frame.stamps.is_empty());
        Ok(())
    }

    #[test]
    fn missing_stream_stamps_the_missing_path() -> TestResult {
        let host = recording(Path::new("/data/file"), b"x")?;
        let path = Path::new("/data/absent");
        assert!(host.open_read(path).is_err());
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert!(frame.stamps.values().any(
            |stamp| matches!(stamp, JournalStamp::Missing { path: stamped } if stamped == path)
        ));
        Ok(())
    }

    #[test]
    fn cache_clock_read_does_not_make_the_frame_opaque() -> TestResult {
        let host = recording(Path::new("/data/file"), b"x")?;
        let _ = host.now_for_cache();
        assert_eq!(host.log.pop().opaque, None);
        let host = recording(Path::new("/data/file"), b"x")?;
        let _ = host.now();
        assert_eq!(host.log.pop().opaque, Some("clock read"));
        Ok(())
    }

    #[test]
    fn formatted_clock_read_is_checkable_but_stops_a_unit_replay() -> TestResult {
        let host = recording(Path::new("/data/file"), b"x")?;
        let year = host.format_now(b"%Y", true);
        assert!(year.is_some());
        let frame = host.log.pop();
        assert_eq!(frame.opaque, None);
        assert_eq!(frame.unit_opaque, Some("clock read"));
        assert_eq!(
            frame.times,
            [FormattedTime {
                format: BString::from("%Y"),
                utc: true,
                formatted: year,
            }]
        );
        Ok(())
    }
}

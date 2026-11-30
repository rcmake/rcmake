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

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_host::{
    ControlledOutput, CopyOptions, DeadlineUpdate, DirEntry, FileKind, FileLockGuard, FileTime,
    Follow, GracefulTimeout, Host, HostResult, JobServerPipe, Metadata, ReadRange, ReadSeek,
    RegistryRoot, RegistryView, RunOutput, RunRequest, ScratchFile, Stream, SystemInfo, TimeZone,
    WriteMode, WriteScope,
};
use sha2::{Digest as _, Sha256};

use super::effects::{STDERR, STDOUT};
use super::trace::entries_digest;
use super::{JournalDigest, JournalFileStat, JournalStamp};

/// Most stamps in one frame. A frame with more stamps is opaque.
const MAX_STAMPS: usize = 1 << 16;

/// Most output bytes in one frame. A frame with more output is opaque.
const MAX_OUTPUT: usize = 16 << 20;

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

    /// Add the observations of an ended child frame.
    pub(super) fn absorb(&mut self, child: HostFrame) {
        if let Some(reason) = child.opaque {
            self.opaque.get_or_insert(reason);
        }
        for stamp in child.stamps.into_values() {
            self.stamp(stamp);
        }
        for (stream, bytes) in child.output {
            self.output(stream, &bytes);
        }
    }

    /// Add stamps of a replayed unit.
    pub(super) fn add_stamps<'a>(&mut self, stamps: impl IntoIterator<Item = &'a JournalStamp>) {
        for stamp in stamps {
            self.stamp(stamp.clone());
        }
    }
}

/// Frames shared between the interpreter and its [`RecordingHost`].
#[derive(Default)]
pub(crate) struct HostLog {
    depth: AtomicUsize,
    /// Incremented by each host change, so that a verified stamp memo can expire.
    epoch: AtomicU64,
    frames: Mutex<Vec<HostFrame>>,
}

impl HostLog {
    fn frames(&self) -> MutexGuard<'_, Vec<HostFrame>> {
        self.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn active(&self) -> bool {
        self.depth.load(Ordering::Acquire) > 0
    }

    /// The number of host changes so far.
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Start a frame for a unit that starts to record.
    pub(super) fn push(&self) {
        let mut frames = self.frames();
        frames.push(HostFrame::default());
        self.depth.store(frames.len(), Ordering::Release);
    }

    /// End the innermost frame and return it.
    pub(super) fn pop(&self) -> HostFrame {
        let mut frames = self.frames();
        let frame = frames.pop().unwrap_or_default();
        self.depth.store(frames.len(), Ordering::Release);
        frame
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
        if !self.active() {
            return;
        }
        match stamp() {
            Some(stamp) => self.with_top(|frame| frame.stamp(stamp)),
            None => self.opaque("unverifiable host read"),
        }
    }
}

/// Host that records the host reads and outputs of active replay units.
pub(crate) struct RecordingHost {
    pub(super) inner: Arc<dyn Host>,
    pub(super) log: Arc<HostLog>,
}

fn absolute(path: &Path) -> Option<PathBuf> {
    path.is_absolute().then(|| path.to_path_buf())
}

fn missing_or_opaque(path: &Path, error: &rcmake_host::HostError) -> Option<JournalStamp> {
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

impl Host for RecordingHost {
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        let result = self.inner.metadata(p, follow);
        self.log.stamp(|| metadata_stamp(p, follow, &result));
        result
    }

    fn entry_kind(&self, p: &Path, follow: Follow) -> HostResult<FileKind> {
        if !self.log.active() {
            return self.inner.entry_kind(p, follow);
        }
        let result = self.inner.metadata(p, follow);
        self.log.stamp(|| metadata_stamp(p, follow, &result));
        result.map(|metadata| metadata.kind)
    }

    fn release_cache(&self) {
        self.inner.release_cache();
    }

    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        let result = self.inner.metadata_fresh(p, follow);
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
        let result = self.inner.read(p, range);
        self.log.stamp(|| read_stamp(p, range, &result));
        result
    }

    fn read_with_origin(&self, p: &Path, range: ReadRange, origin: &Path) -> HostResult<Vec<u8>> {
        let result = self.inner.read_with_origin(p, range, origin);
        self.log.stamp(|| read_stamp(p, range, &result));
        result
    }

    fn read_regular(&self, p: &Path, limit: u64) -> HostResult<Vec<u8>> {
        let result = self.inner.read_regular(p, limit);
        self.log
            .stamp(|| read_stamp(p, ReadRange::All { limit }, &result));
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
        self.log.changed("host write");
        self.inner.write(p, data, mode)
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
        self.log.changed("host write");
        self.inner.create_dir_all(p)
    }

    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.create_private_dir(p)
    }

    fn remove_file(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.remove_file(p)
    }

    fn remove_dir(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.remove_dir(p)
    }

    fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.remove_dir_all(p)
    }

    fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
        self.log.changed("host write");
        self.inner.rename(from, to)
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
        self.log.changed("host write");
        self.inner.set_permissions(p, mode)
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
        self.log.opaque("whole environment read");
        self.inner.env_all()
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
        self.log.opaque("streamed host read");
        self.inner.open_read_with_metadata(path)
    }

    fn open_read(&self, path: &Path) -> HostResult<Box<dyn ReadSeek + '_>> {
        self.log.opaque("streamed host read");
        self.inner.open_read(path)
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

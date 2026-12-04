//! The host wrapper that records what a full generation observes.
//!
//! The generation is a function of the configure state and of the host state that
//! it observes. [`Observer`] records each observation as a [`Probe`]. After the
//! generation, [`observe`] gives the [`Stamp`] of each probe. A later configure
//! compares the stamps with the current host state.
//!
//! A metadata query records only the entry kind: the generation uses it to find
//! files, and a source edit must not force a new generation. A content read and a
//! write record the size, the modification time, the inode, and the mode.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, ControlledOutput, CopyOptions, DeadlineUpdate, DirEntry, FileKind, FileLockGuard,
    FileTime, Follow, GracefulTimeout, Host, HostResult, Input, JobServerPipe, Metadata, Output,
    ReadRange, ReadSeek, RegistryRoot, RegistryView, RunOutput, RunRequest, ScratchFile, Stream,
    SystemInfo, TimeZone, WriteMode, WriteScope, path,
};

use super::codec::{Reader, Writer, sha256};

/// The most probes that one generation records. A larger generation gets no sidecar.
const MAX_PROBES: usize = 1 << 18;

/// The most bytes of standard stream output that one generation records.
const MAX_OUTPUT_BYTES: usize = 1 << 20;

/// One host observation of a generation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Probe {
    /// The entry kind of a path, with or without the final link.
    Kind(PathBuf, bool),
    /// A file that the generation read or wrote.
    File(PathBuf),
    /// The names and kinds in a directory.
    Listing(PathBuf),
    /// The canonical form of a path.
    Canonical(PathBuf),
    /// The target of a symbolic link.
    Link(PathBuf),
    /// The on-disk spelling of a path.
    OnDisk(PathBuf),
    /// An environment variable.
    Env(BString),
    /// The path and the file state of the running executable.
    Exe,
    /// The initial working directory.
    Cwd,
    /// Whether a standard stream is a terminal, and its width.
    Terminal(bool),
    /// The output of a query process ([`Query`]).
    Query(Box<Query>),
}

/// A bounded process that the generation runs only for its output, such as the
/// `strip -u -r` syntax query of the install rules.
///
/// The process reads no standard input and writes all output to the generation.
/// Its environment is the session environment. The stamp is the digest of the
/// results and the output, and a later configure runs the process again to compare.
///
/// A later configure runs the process of a sidecar again, so only the read-only
/// queries of the generation are queries ([`Query::allowed`]). Each must have a
/// timeout and an output limit of at most [`MAX_QUERY_LIMIT`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Query {
    program: BString,
    args: Vec<BString>,
    cwd: PathBuf,
    /// The standard error mode: 0 capture, 1 null, 2 shared with the standard output.
    stderr: u8,
    timeout: Option<Duration>,
    limit: u64,
}

/// Largest output limit of a [`Query`].
const MAX_QUERY_LIMIT: u64 = 16 * 1024 * 1024;

impl Query {
    /// Return `true` if the query is one of the read-only queries that the
    /// generation runs, with a timeout and a bounded output:
    ///
    /// - `<strip> -u -r`: the Apple `strip` syntax check of the install rules.
    /// - `<ninja> --version`: the C++ module dependency check.
    /// - `<moc> --version`: the Qt version check of `AUTOMOC`.
    /// - `<rcc> -h`, and `<rcc> --list <file>` or `<rcc> -list <file>`: the
    ///   resource listing of `AUTORCC`.
    ///
    /// The file name of the program (without `.exe`, in lowercase) must name the
    /// tool, so a sidecar cannot run another program with these arguments.
    fn allowed(&self) -> bool {
        if self.timeout.is_none() || self.limit > MAX_QUERY_LIMIT {
            return false;
        }
        let Some(tool) = tool_name(&self.program) else {
            return false;
        };
        let args: Vec<&[u8]> = self.args.iter().map(|arg| arg.as_slice()).collect();
        match args.as_slice() {
            [b"-u", b"-r"] => tool.ends_with("strip"),
            [b"--version"] => {
                tool.starts_with("ninja") || tool == "samu" || tool.starts_with("moc")
            }
            [b"-h"] => tool.starts_with("rcc"),
            [b"--list" | b"-list", file] => {
                tool.starts_with("rcc")
                    && !file.is_empty()
                    && !file.starts_with(b"-")
                    && !file.iter().any(|byte| matches!(byte, b'/' | b'\\'))
            }
            _ => false,
        }
    }

    /// Return the query of `req`, or `None` if `req` is not a query process.
    fn admit(host: &dyn Host, req: &RunRequest, limit: usize) -> Option<Self> {
        let [command] = req.pipeline.as_slice() else {
            return None;
        };
        let stderr = match req.stderr {
            Output::Capture => 0,
            Output::Null => 1,
            Output::SharedWithStdout => 2,
            _ => return None,
        };
        let admitted = req.stdin == Input::Null
            && req.stdout == Output::Capture
            && !req.tee
            && !req.default_error_mode
            && req.env == host.env_all();
        let query = Self {
            program: command.program.clone(),
            args: command.args.clone(),
            cwd: req.cwd.clone(),
            stderr,
            timeout: req.timeout,
            limit: u64::try_from(limit).unwrap_or(u64::MAX),
        };
        (admitted && query.allowed()).then_some(query)
    }

    /// The program of the query.
    pub(super) fn program(&self) -> &[u8] {
        &self.program
    }

    /// The working directory of the query.
    pub(super) fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Run the query again on `host`, with the current session environment.
    fn run(&self, host: &dyn Host) -> Stamp {
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: self.program.clone(),
                args: self.args.clone(),
            }],
            cwd: self.cwd.clone(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: match self.stderr {
                0 => Output::Capture,
                1 => Output::Null,
                _ => Output::SharedWithStdout,
            },
            timeout: self.timeout,
            tee: false,
            default_error_mode: false,
        };
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        query_stamp(&host.run_bounded(&request, limit))
    }
}

#[cfg(test)]
impl Query {
    /// Return a query with the session working directory and captured standard
    /// error. The query can be one that [`Query::allowed`] refuses.
    pub(super) fn for_test(
        program: &str,
        args: &[&str],
        timeout: Option<Duration>,
        limit: u64,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|arg| BString::from(*arg)).collect(),
            cwd: "/work".into(),
            stderr: 0,
            timeout,
            limit,
        }
    }

    /// Return this query with the working directory `cwd`.
    pub(super) fn in_dir(mut self, cwd: &str) -> Self {
        self.cwd = cwd.into();
        self
    }
}

/// Return the file name of `program` in lowercase, without a final `.exe`.
fn tool_name(program: &[u8]) -> Option<String> {
    let name = program
        .rsplit(|byte| matches!(byte, b'/' | b'\\'))
        .next()
        .filter(|name| !name.is_empty())?;
    let name = std::str::from_utf8(name).ok()?.to_ascii_lowercase();
    Some(
        name.strip_suffix(".exe")
            .map_or_else(|| name.clone(), str::to_owned),
    )
}

/// Return the stamp of the result of a query process.
fn query_stamp(result: &HostResult<RunOutput>) -> Stamp {
    let Ok(output) = result else {
        return Stamp::Missing;
    };
    let mut data = format!("{:?}", output.results).into_bytes();
    for stream in [&output.stdout, &output.stderr] {
        data.push(0);
        data.extend_from_slice(&(stream.len() as u64).to_le_bytes());
        data.extend_from_slice(stream);
    }
    Stamp::Bytes(sha256(&data).to_vec())
}

/// The state of a [`Probe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stamp {
    /// The entry, variable, or value does not exist, or the query failed.
    Missing,
    /// The entry kind.
    Kind(u8),
    /// The state of a file.
    File {
        len: u64,
        mtime: i128,
        ino: u64,
        mode: u32,
    },
    /// A value.
    Bytes(Vec<u8>),
}

fn kind_tag(kind: FileKind) -> u8 {
    match kind {
        FileKind::File => 1,
        FileKind::Dir => 2,
        FileKind::Symlink => 3,
        FileKind::Other => 4,
    }
}

fn follow(yes: bool) -> Follow {
    if yes { Follow::Yes } else { Follow::No }
}

fn nanos(time: FileTime) -> i128 {
    i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos)
}

fn path_bytes(path: &Path) -> Vec<u8> {
    path::from_native(path).into()
}

/// Return the current state of `probe` on `host`.
pub(crate) fn observe(host: &dyn Host, probe: &Probe) -> Stamp {
    let value = |result: HostResult<PathBuf>| {
        result.map_or(Stamp::Missing, |path| Stamp::Bytes(path_bytes(&path)))
    };
    match probe {
        Probe::Kind(path, yes) => host
            .metadata_fresh(path, follow(*yes))
            .map_or(Stamp::Missing, |meta| Stamp::Kind(kind_tag(meta.kind))),
        Probe::File(path) => file_state(host, path),
        Probe::Listing(path) => match host.read_dir(path) {
            Ok(mut entries) => {
                wefti_base::sort::sort_unstable_by_dyn(&mut entries, &mut |left, right| {
                    left.name.cmp(&right.name)
                });
                let mut data = Vec::new();
                for entry in entries {
                    data.extend_from_slice(&entry.name);
                    data.push(0);
                    data.push(kind_tag(entry.kind));
                }
                Stamp::Bytes(sha256(&data).to_vec())
            }
            Err(_) => Stamp::Missing,
        },
        Probe::Canonical(path) => value(host.canonicalize_fresh(path)),
        Probe::Link(path) => value(host.read_link(path)),
        Probe::OnDisk(path) => Stamp::Bytes(path_bytes(&host.path_on_disk(path))),
        Probe::Env(key) => host
            .env_get(key)
            .map_or(Stamp::Missing, |value| Stamp::Bytes(value.into())),
        Probe::Exe => match host.current_exe() {
            Ok(exe) => {
                let mut data = path_bytes(&exe);
                data.push(0);
                if let Ok(meta) = host.metadata_fresh(&exe, Follow::Yes) {
                    data.extend_from_slice(&meta.len.to_le_bytes());
                    data.extend_from_slice(&nanos(meta.mtime).to_le_bytes());
                    data.extend_from_slice(&meta.ino.to_le_bytes());
                }
                Stamp::Bytes(data)
            }
            Err(_) => Stamp::Missing,
        },
        Probe::Cwd => Stamp::Bytes(path_bytes(&host.initial_cwd())),
        Probe::Terminal(stderr) => {
            let stream = if *stderr {
                Stream::Stderr
            } else {
                Stream::Stdout
            };
            let mut data = vec![u8::from(host.is_terminal(stream))];
            let width = host
                .terminal_width(stream)
                .map_or(u64::MAX, |width| u64::try_from(width).unwrap_or(u64::MAX));
            data.extend_from_slice(&width.to_le_bytes());
            Stamp::Bytes(data)
        }
        Probe::Query(query) => query.run(host),
    }
}

/// Return the stamp of [`Probe::File`] for `path` on `host`.
fn file_state(host: &dyn Host, path: &Path) -> Stamp {
    match host.metadata_fresh(path, Follow::Yes) {
        // A build adds files to a directory: only the kind of a directory counts.
        Ok(meta) if meta.kind == FileKind::Dir => Stamp::Kind(kind_tag(meta.kind)),
        Ok(meta) => file_stamp(&meta),
        Err(_) => Stamp::Missing,
    }
}

fn file_stamp(meta: &Metadata) -> Stamp {
    Stamp::File {
        len: meta.len,
        mtime: nanos(meta.mtime),
        ino: meta.ino,
        mode: meta.mode,
    }
}

impl Probe {
    /// Return the path of the probe, if it has one.
    pub(super) fn path(&self) -> Option<&Path> {
        match self {
            Self::Kind(path, _)
            | Self::File(path)
            | Self::Listing(path)
            | Self::Canonical(path)
            | Self::Link(path)
            | Self::OnDisk(path) => Some(path),
            Self::Env(_) | Self::Exe | Self::Cwd | Self::Terminal(_) | Self::Query(_) => None,
        }
    }

    pub(super) fn encode(&self, out: &mut Writer) -> Option<()> {
        let path = |out: &mut Writer, tag: u8, path: &Path| {
            out.u8(tag);
            out.path(&path_bytes(path))
        };
        match self {
            Self::Kind(file, yes) => {
                path(out, 1, file)?;
                out.u8(u8::from(*yes));
                Some(())
            }
            Self::File(file) => path(out, 2, file),
            Self::Listing(dir) => path(out, 3, dir),
            Self::Canonical(file) => path(out, 4, file),
            Self::Link(file) => path(out, 5, file),
            Self::OnDisk(file) => path(out, 6, file),
            Self::Env(key) => {
                out.u8(7);
                out.bytes(key)
            }
            Self::Exe => {
                out.u8(8);
                Some(())
            }
            Self::Cwd => {
                out.u8(9);
                Some(())
            }
            Self::Terminal(stderr) => {
                out.u8(10);
                out.u8(u8::from(*stderr));
                Some(())
            }
            Self::Query(query) => {
                out.u8(11);
                out.path(&query.program)?;
                out.len(query.args.len())?;
                for arg in &query.args {
                    out.bytes(arg)?;
                }
                out.path(&path_bytes(&query.cwd))?;
                out.u8(query.stderr);
                match query.timeout {
                    None => out.u8(0),
                    Some(timeout) => {
                        out.u8(1);
                        out.u64(u64::try_from(timeout.as_nanos()).ok()?);
                    }
                }
                out.u64(query.limit);
                Some(())
            }
        }
    }

    pub(super) fn decode(input: &mut Reader<'_>) -> Result<Self, &'static str> {
        let tag = input.u8()?;
        let mut path = || input.path().map(|bytes| path::to_native(&bytes));
        Ok(match tag {
            1 => {
                let file = path()?;
                Self::Kind(file, input.bool()?)
            }
            2 => Self::File(path()?),
            3 => Self::Listing(path()?),
            4 => Self::Canonical(path()?),
            5 => Self::Link(path()?),
            6 => Self::OnDisk(path()?),
            7 => Self::Env(input.bytes()?.into()),
            8 => Self::Exe,
            9 => Self::Cwd,
            10 => Self::Terminal(input.bool()?),
            11 => {
                let program = input.path()?;
                let count = input.count()?;
                let mut args = super::codec::list_for(count);
                for _ in 0..count {
                    args.push(input.bytes()?.into());
                }
                let cwd = path::to_native(&input.path()?);
                let stderr = input.u8()?;
                if stderr > 2 {
                    return Err("sidecar-corrupt");
                }
                let timeout = if input.bool()? {
                    Some(Duration::from_nanos(input.u64()?))
                } else {
                    None
                };
                let query = Query {
                    program,
                    args,
                    cwd,
                    stderr,
                    timeout,
                    limit: input.u64()?,
                };
                // A changed sidecar must not run another process.
                if !query.allowed() {
                    return Err("sidecar-corrupt");
                }
                Self::Query(Box::new(query))
            }
            _ => return Err("sidecar-corrupt"),
        })
    }
}

impl Stamp {
    pub(super) fn encode(&self, out: &mut Writer) -> Option<()> {
        match self {
            Self::Missing => out.u8(0),
            Self::Kind(kind) => {
                out.u8(1);
                out.u8(*kind);
            }
            Self::File {
                len,
                mtime,
                ino,
                mode,
            } => {
                out.u8(2);
                out.u64(*len);
                out.i128(*mtime);
                out.u64(*ino);
                out.u32(*mode);
            }
            Self::Bytes(bytes) => {
                if let Ok(digest) = <&[u8; 32]>::try_from(bytes.as_slice()) {
                    out.u8(4);
                    out.digest(digest);
                } else {
                    out.u8(3);
                    out.bytes(bytes)?;
                }
            }
        }
        Some(())
    }

    pub(super) fn decode(input: &mut Reader<'_>) -> Result<Self, &'static str> {
        Ok(match input.u8()? {
            0 => Self::Missing,
            1 => Self::Kind(input.u8()?),
            2 => Self::File {
                len: input.u64()?,
                mtime: input.i128()?,
                ino: input.u64()?,
                mode: input.u32()?,
            },
            3 => Self::Bytes(input.bytes()?.to_vec()),
            4 => Self::Bytes(input.digest()?.to_vec()),
            _ => return Err("sidecar-corrupt"),
        })
    }
}

/// What a generation observed.
#[derive(Default)]
pub(crate) struct Log {
    /// Each probe, in a fixed order. A [`Probe::File`] of a file that the generation
    /// read and did not change also has the stamp of the file before the first read.
    pub(crate) probes: Vec<(Probe, Option<Stamp>)>,
    /// Files read by any generation step other than `commit_generated_files`'s own
    /// copy-if-different check.
    pub(crate) external_reads: BTreeSet<PathBuf>,
    pub(crate) output: Vec<(Stream, Vec<u8>)>,
    /// Why the observations cannot hold all inputs of the generation.
    pub(crate) volatile: Option<&'static str>,
}

/// The [`Probe`] bits of [`Seen::probes`]. The order of the list is the order of the
/// probes of one path in [`Log::probes`].
const PATH_PROBES: [u8; 7] = [
    KIND_FOLLOW,
    KIND_NO_FOLLOW,
    FILE,
    LISTING,
    CANONICAL,
    LINK,
    ON_DISK,
];
const KIND_FOLLOW: u8 = 1 << 0;
const KIND_NO_FOLLOW: u8 = 1 << 1;
const FILE: u8 = 1 << 2;
const LISTING: u8 = 1 << 3;
const CANONICAL: u8 = 1 << 4;
const LINK: u8 = 1 << 5;
const ON_DISK: u8 = 1 << 6;

/// The [`Probe`] bits of [`State::other`].
const EXE: u8 = 1 << 0;
const CWD: u8 = 1 << 1;
const TERMINAL_STDOUT: u8 = 1 << 2;
const TERMINAL_STDERR: u8 = 1 << 3;

/// The observations of one path.
#[derive(Default)]
struct Seen {
    /// The probes of the path, as bits.
    probes: u8,
    /// Whether the generation changed the file.
    written: bool,
    /// Whether a step outside `commit_generated_files` read the file content.
    external_read: bool,
    /// The stamp of the file before the first content read, if no write came first.
    before: Option<Stamp>,
}

/// The observations while the generation runs.
#[derive(Default)]
struct State {
    paths: BTreeMap<PathBuf, Seen>,
    env: BTreeSet<BString>,
    other: u8,
    /// The number of probes.
    count: usize,
    output: Vec<(Stream, Vec<u8>)>,
    output_len: usize,
    /// Each query process, with the stamp of the output that the generation got.
    queries: BTreeMap<Query, Stamp>,
    volatile: Option<&'static str>,
}

impl State {
    /// Return `false` and make the state volatile if no new probe fits.
    fn room(&mut self) -> bool {
        if self.count < MAX_PROBES {
            self.count += 1;
            return true;
        }
        self.make_volatile("probe-limit");
        false
    }

    /// Keep the first reason and release the memory of all observations.
    fn make_volatile(&mut self, reason: &'static str) {
        self.volatile.get_or_insert(reason);
        self.paths = BTreeMap::new();
        self.env = BTreeSet::new();
        self.output = Vec::new();
        self.output_len = 0;
        self.queries = BTreeMap::new();
    }

    /// Add `bits` to the probes of `path`, and mark the file changed if `written`.
    fn add(&mut self, path: &Path, bits: u8, written: bool) {
        if let Some(seen) = self.paths.get_mut(path) {
            seen.written |= written;
            if seen.probes & bits != bits {
                seen.probes |= bits;
                self.room();
            }
            return;
        }
        if self.room() {
            self.paths.insert(
                path.to_path_buf(),
                Seen {
                    probes: bits,
                    written,
                    external_read: false,
                    before: None,
                },
            );
        }
    }

    fn into_log(self) -> Log {
        if self.volatile.is_some() {
            return Log {
                volatile: self.volatile,
                ..Log::default()
            };
        }
        let mut probes = Vec::with_capacity(self.count);
        let mut external_reads = BTreeSet::new();
        for (path, seen) in self.paths {
            if seen.external_read {
                external_reads.insert(path.clone());
            }
            let mut left = seen.probes.count_ones();
            let mut path = Some(path);
            for bit in PATH_PROBES {
                if seen.probes & bit == 0 {
                    continue;
                }
                // The last probe of the path takes the path, and the others clone it.
                left -= 1;
                let file = if left == 0 {
                    path.take().unwrap_or_default()
                } else {
                    path.clone().unwrap_or_default()
                };
                let (probe, before) = match bit {
                    KIND_FOLLOW => (Probe::Kind(file, true), None),
                    KIND_NO_FOLLOW => (Probe::Kind(file, false), None),
                    FILE => (
                        Probe::File(file),
                        seen.before.clone().filter(|_| !seen.written),
                    ),
                    LISTING => (Probe::Listing(file), None),
                    CANONICAL => (Probe::Canonical(file), None),
                    LINK => (Probe::Link(file), None),
                    _ => (Probe::OnDisk(file), None),
                };
                probes.push((probe, before));
            }
        }
        probes.extend(self.env.into_iter().map(|key| (Probe::Env(key), None)));
        for (bit, probe) in [
            (EXE, Probe::Exe),
            (CWD, Probe::Cwd),
            (TERMINAL_STDOUT, Probe::Terminal(false)),
            (TERMINAL_STDERR, Probe::Terminal(true)),
        ] {
            if self.other & bit != 0 {
                probes.push((probe, None));
            }
        }
        // Each query runs again when its stamp is taken, so it comes last: a skip
        // compares the cheaper stamps first.
        probes.extend(
            self.queries
                .into_iter()
                .map(|(query, stamp)| (Probe::Query(Box::new(query)), Some(stamp))),
        );
        Log {
            probes,
            external_reads,
            output: self.output,
            volatile: None,
        }
    }
}

/// How [`Observer`] records a path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Do not record the path.
    Ignore,
    /// Record only the entry kind.
    KindOnly,
    /// Record all observations.
    Normal,
}

/// A host that records the observations of a generation and forwards each call.
///
/// When the observations become volatile, the observer releases them and records
/// nothing more: each later call reads only an atomic flag before it forwards.
pub(crate) struct Observer<'a> {
    inner: &'a dyn Host,
    build: PathBuf,
    volatile: AtomicBool,
    in_filegen_commit: AtomicBool,
    read_only: bool,
    state: Mutex<State>,
}

impl<'a> Observer<'a> {
    pub(crate) fn new(inner: &'a dyn Host, build: &Path) -> Self {
        Self {
            inner,
            build: build.to_path_buf(),
            volatile: AtomicBool::new(false),
            in_filegen_commit: AtomicBool::new(false),
            read_only: false,
            state: Mutex::new(State::default()),
        }
    }

    /// Capture diagnostics and refuse changes during speculative resolution.
    pub(super) fn read_only(inner: &'a dyn Host, build: &Path) -> Self {
        Self {
            read_only: true,
            ..Self::new(inner, build)
        }
    }

    fn allow_write(&self) -> HostResult<()> {
        if self.read_only {
            self.mark_volatile("partial-side-effect");
            Err(wefti_host::HostError::unsupported(
                "Partial resolution requires a read-only host.",
            ))
        } else {
            Ok(())
        }
    }

    /// Mark whether `commit_generated_files` is currently performing its
    /// copy-if-different read/write loop.
    pub(crate) fn set_filegen_commit(&self, active: bool) {
        self.in_filegen_commit.store(active, Ordering::Release);
    }

    /// Return the observations.
    /// The host below the observer. A read or write through it is not observed.
    pub(crate) fn inner(&self) -> &'a dyn Host {
        self.inner
    }

    pub(crate) fn into_log(self) -> Log {
        self.state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .into_log()
    }

    fn is_volatile(&self) -> bool {
        self.volatile.load(Ordering::Acquire)
    }

    /// Run `update` on the state unless the observations are volatile.
    fn with_state(&self, update: impl FnOnce(&mut State)) {
        if self.is_volatile() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.volatile.is_none() {
            update(&mut state);
        }
        if state.volatile.is_some() {
            self.volatile.store(true, Ordering::Release);
        }
    }

    fn mark_volatile(&self, reason: &'static str) {
        self.with_state(|state| state.make_volatile(reason));
    }

    /// Return how to record `file`. The build tool and Wefti itself change some
    /// files of the build tree, and the writers create temporary files.
    fn class(&self, file: &Path) -> Class {
        let name = file.file_name().map(|name| name.as_encoded_bytes());
        if name.is_some_and(|name| name.starts_with(b".") && name.ends_with(b".tmp")) {
            return Class::Ignore;
        }
        let Ok(relative) = file.strip_prefix(&self.build) else {
            return Class::Normal;
        };
        if [
            ".ninja_log",
            ".ninja_deps",
            "CMakeCache.txt",
            "CMakeFiles/cmake.verify_globs",
        ]
        .iter()
        .any(|name| relative == Path::new(name))
            || relative.starts_with("CMakeFiles/wefti")
        {
            Class::Ignore
        } else if relative == Path::new("CMakeFiles/CMakeConfigureLog.yaml") {
            // Configure appends to the log. The generation writes it only when it is
            // missing.
            Class::KindOnly
        } else {
            Class::Normal
        }
    }

    fn path(&self, file: &Path, bits: u8) {
        if !self.is_volatile() {
            self.with_state(|state| state.add(file, bits, false));
        }
    }

    fn kind(&self, file: &Path, follow: Follow) {
        if !self.is_volatile() && self.class(file) != Class::Ignore {
            let bit = if follow == Follow::Yes {
                KIND_FOLLOW
            } else {
                KIND_NO_FOLLOW
            };
            self.path(file, bit);
        }
    }

    /// Record a write, a removal, or a change of the file state of `file`.
    fn note_write(&self, file: &Path) {
        if self.is_volatile() {
            return;
        }
        match self.class(file) {
            Class::Ignore => {}
            Class::KindOnly => self.path(file, KIND_FOLLOW),
            Class::Normal => self.with_state(|state| state.add(file, FILE, true)),
        }
    }

    /// Record a content read of `file`. Call it before the read: the first read of a
    /// file that the generation did not change stamps the file, so that [`publish`]
    /// can find a change while the generation runs.
    ///
    /// [`publish`]: super::publish
    fn note_read(&self, file: &Path) {
        if self.is_volatile() {
            return;
        }
        match self.class(file) {
            Class::Ignore => {}
            Class::KindOnly => self.path(file, KIND_FOLLOW),
            Class::Normal => {
                let external = !self.in_filegen_commit.load(Ordering::Acquire);
                let mut first = false;
                self.with_state(|state| {
                    state.add(file, FILE, false);
                    if let Some(seen) = state.paths.get_mut(file) {
                        seen.external_read |= external;
                        first = !seen.written && seen.before.is_none();
                    }
                });
                if !first {
                    return;
                }
                let stamp = file_state(self.inner, file);
                self.with_state(|state| {
                    if let Some(seen) = state.paths.get_mut(file)
                        && !seen.written
                    {
                        seen.before.get_or_insert(stamp);
                    }
                });
            }
        }
    }

    fn other(&self, file: &Path, bit: u8) {
        if !self.is_volatile() && self.class(file) == Class::Normal {
            self.path(file, bit);
        }
    }

    fn global(&self, bit: u8) {
        self.with_state(|state| {
            if state.other & bit == 0 && state.room() {
                state.other |= bit;
            }
        });
    }

    /// Mark the observations volatile unless `req` records the manifest times in
    /// `.ninja_log` (`<make program> -C <dir> -t restat`). That run does not change
    /// the generated files.
    fn process(&self, req: &RunRequest) {
        if self.is_volatile() {
            return;
        }
        if !is_restat(req) {
            self.mark_volatile("process");
        }
    }

    /// Run a bounded process. Record a query process ([`Query`]) as a probe, and
    /// mark the observations volatile for each other process but the restat run.
    fn bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        let query = (!self.is_volatile() && !is_restat(req))
            .then(|| Query::admit(self.inner, req, limit))
            .flatten();
        let Some(query) = query else {
            self.process(req);
            return self.inner.run_bounded(req, limit);
        };
        let result = self.inner.run_bounded(req, limit);
        let stamp = query_stamp(&result);
        self.with_state(|state| {
            if let Some(old) = state.queries.get(&query) {
                // The same query gave another output: no stamp can hold it.
                if *old != stamp {
                    state.make_volatile("query-output");
                }
            } else if state.room() {
                state.queries.insert(query, stamp);
            }
        });
        result
    }
}

/// Return `true` for the run that records the manifest times in `.ninja_log`
/// (`<make program> -C <dir> -t restat`). That run does not change the generated
/// files.
fn is_restat(req: &RunRequest) -> bool {
    matches!(req.pipeline.as_slice(), [command]
        if command.args.get(2).is_some_and(|arg| arg == "-t")
            && command.args.get(3).is_some_and(|arg| arg == "restat"))
}

impl Host for Observer<'_> {
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.kind(p, follow);
        self.inner.metadata(p, follow)
    }

    fn entry_kind(&self, p: &Path, follow: Follow) -> HostResult<FileKind> {
        self.kind(p, follow);
        self.inner.entry_kind(p, follow)
    }

    fn release_cache(&self) {
        self.inner.release_cache();
    }

    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.kind(p, follow);
        self.inner.metadata_fresh(p, follow)
    }

    fn write_access_denied(&self, p: &Path) -> bool {
        self.inner.write_access_denied(p)
    }

    fn directory_times_track_names(&self) -> bool {
        self.inner.directory_times_track_names()
    }

    fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>> {
        self.note_read(p);
        self.inner.read(p, range)
    }

    fn read_with_origin(&self, p: &Path, range: ReadRange, origin: &Path) -> HostResult<Vec<u8>> {
        self.note_read(p);
        self.inner.read_with_origin(p, range, origin)
    }

    fn read_regular(&self, p: &Path, limit: u64) -> HostResult<Vec<u8>> {
        self.note_read(p);
        self.inner.read_regular(p, limit)
    }

    fn read_chunks(&self, p: &Path, consume: &mut dyn FnMut(&[u8])) -> HostResult<()> {
        self.note_read(p);
        self.inner.read_chunks(p, consume)
    }

    fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(p);
        self.inner.write(p, data, mode)
    }

    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
        self.other(p, LISTING);
        self.inner.read_dir(p)
    }

    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        // The stamp holds the whole listing, so it also finds a change after `limit`.
        self.other(p, LISTING);
        self.inner.read_dir_bounded(p, limit)
    }

    fn create_dir_all(&self, p: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.kind(p, Follow::Yes);
        self.inner.create_dir_all(p)
    }

    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.kind(p, Follow::Yes);
        self.inner.create_private_dir(p)
    }

    fn remove_file(&self, p: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(p);
        self.inner.remove_file(p)
    }

    fn remove_dir(&self, p: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.kind(p, Follow::No);
        self.inner.remove_dir(p)
    }

    fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.kind(p, Follow::No);
        self.inner.remove_dir_all(p)
    }

    fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(from);
        self.note_write(to);
        self.inner.rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(from);
        self.note_write(to);
        self.inner.rename_noreplace(from, to)
    }

    fn lock_file(
        &self,
        path: &Path,
        timeout: Option<Duration>,
    ) -> HostResult<Box<dyn FileLockGuard>> {
        self.allow_write()?;
        self.inner.lock_file(path, timeout)
    }

    fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()> {
        self.allow_write()?;
        self.note_read(from);
        self.note_write(to);
        self.inner.copy_file(from, to, opts)
    }

    fn symlink(&self, target: &Path, link: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.kind(link, Follow::No);
        self.other(link, LINK);
        self.inner.symlink(target, link)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()> {
        self.allow_write()?;
        self.note_read(src);
        self.note_write(dst);
        self.inner.hard_link(src, dst)
    }

    fn read_link(&self, p: &Path) -> HostResult<PathBuf> {
        self.other(p, LINK);
        self.inner.read_link(p)
    }

    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
        self.other(p, CANONICAL);
        self.inner.canonicalize(p)
    }

    fn canonicalize_fresh(&self, p: &Path) -> HostResult<PathBuf> {
        self.other(p, CANONICAL);
        self.inner.canonicalize_fresh(p)
    }

    fn path_on_disk(&self, p: &Path) -> PathBuf {
        self.other(p, ON_DISK);
        self.inner.path_on_disk(p)
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(p);
        self.inner.set_permissions(p, mode)
    }

    fn set_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(p);
        self.inner.set_times(p, atime, mtime)
    }

    fn set_symlink_times(
        &self,
        path: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.allow_write()?;
        self.kind(path, Follow::No);
        self.inner.set_symlink_times(path, atime, mtime)
    }

    fn env_get(&self, key: &[u8]) -> Option<BString> {
        self.with_state(|state| {
            if !state.env.contains(key) && state.room() {
                state.env.insert(key.into());
            }
        });
        self.inner.env_get(key)
    }

    fn env_set(&self, key: &[u8], value: Option<&[u8]>) {
        if self.allow_write().is_ok() {
            self.mark_volatile("environment");
            self.inner.env_set(key, value);
        }
    }

    fn env_all(&self) -> Vec<(BString, BString)> {
        // Only child processes use the whole environment, and each process run other
        // than the restat run makes the observations volatile.
        self.inner.env_all()
    }

    fn env_epoch(&self) -> Option<u64> {
        self.inner.env_epoch()
    }

    fn open_jobserver(&self, auth: &[u8]) -> Option<JobServerPipe> {
        self.inner.open_jobserver(auth)
    }

    fn supports_process_execution(&self) -> bool {
        self.inner.supports_process_execution()
    }

    fn open_read_with_metadata(
        &self,
        path: &Path,
    ) -> HostResult<(Box<dyn ReadSeek + '_>, Option<Metadata>)> {
        self.note_read(path);
        self.inner.open_read_with_metadata(path)
    }

    fn open_read(&self, path: &Path) -> HostResult<Box<dyn ReadSeek + '_>> {
        self.note_read(path);
        self.inner.open_read(path)
    }

    fn scratch_file(&self) -> HostResult<Box<dyn ScratchFile + '_>> {
        self.allow_write()?;
        self.inner.scratch_file()
    }

    fn scratch_file_in(&self, dir: &Path) -> HostResult<Box<dyn ScratchFile + '_>> {
        self.allow_write()?;
        self.inner.scratch_file_in(dir)
    }

    fn write_from(
        &self,
        path: &Path,
        mode: WriteMode,
        input: &mut dyn std::io::Read,
        len: u64,
    ) -> HostResult<()> {
        self.allow_write()?;
        self.note_write(path);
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
        self.mark_volatile("registry");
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
        self.mark_volatile("registry");
        self.inner
            .registry_value_with_separator(root, subkey, name, view, separator)
    }

    fn registry_value_names(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        self.mark_volatile("registry");
        self.inner.registry_value_names(root, subkey, view)
    }

    fn registry_subkeys(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        self.mark_volatile("registry");
        self.inner.registry_subkeys(root, subkey, view)
    }

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run(req, on_output)
    }

    fn run_confined(
        &self,
        req: &RunRequest,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run_confined(req, scope, on_output)
    }

    fn run_bounded_confined(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run_bounded_confined(req, limit, scope)
    }

    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run_with_timeout_signal(req, timeout, on_output)
    }

    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut DeadlineUpdate<'_>,
    ) -> HostResult<ControlledOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run_controlled(req, graceful, hard_limit, update)
    }

    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.bounded(req, limit)
    }

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner.run_bounded_streaming(req, limit, on_output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.allow_write()?;
        self.process(req);
        self.inner
            .run_bounded_confined_streaming(req, limit, scope, on_output)
    }

    fn write_out(&self, stream: Stream, bytes: &[u8]) {
        self.with_state(|state| {
            if state.output_len.saturating_add(bytes.len()) > MAX_OUTPUT_BYTES {
                state.make_volatile("output-limit");
                return;
            }
            state.output_len += bytes.len();
            match state.output.last_mut() {
                Some((last, text)) if *last == stream => text.extend_from_slice(bytes),
                _ => state.output.push((stream, bytes.to_vec())),
            }
        });
        if !self.read_only {
            self.inner.write_out(stream, bytes);
        }
    }

    fn read_stdin(&self, limit: u64) -> HostResult<Vec<u8>> {
        self.allow_write()?;
        self.mark_volatile("stdin");
        self.inner.read_stdin(limit)
    }

    fn is_terminal(&self, stream: Stream) -> bool {
        self.global(terminal_bit(stream));
        self.inner.is_terminal(stream)
    }

    fn terminal_width(&self, stream: Stream) -> Option<usize> {
        self.global(terminal_bit(stream));
        self.inner.terminal_width(stream)
    }

    fn now(&self) -> FileTime {
        // The File API writer uses the time only for the name of the reply index. A
        // caller that writes the time into the content calls `note_clock_content`.
        self.inner.now()
    }

    fn note_clock_content(&self) {
        self.mark_volatile("clock");
        self.inner.note_clock_content();
    }

    fn monotonic(&self) -> Duration {
        self.inner.monotonic()
    }

    fn sleep(&self, duration: Duration) {
        self.inner.sleep(duration);
    }

    fn time_zone(&self) -> TimeZone {
        self.inner.time_zone()
    }

    fn format_now(&self, format: &[u8], utc: bool) -> Option<wefti_base::BString> {
        self.inner.format_now(format, utc)
    }

    fn current_exe(&self) -> HostResult<PathBuf> {
        self.global(EXE);
        self.inner.current_exe()
    }

    fn initial_cwd(&self) -> PathBuf {
        self.global(CWD);
        self.inner.initial_cwd()
    }

    fn system(&self) -> SystemInfo {
        self.inner.system()
    }

    fn effective_uid(&self) -> Option<u32> {
        self.inner.effective_uid()
    }
}

fn terminal_bit(stream: Stream) -> u8 {
    if stream == Stream::Stderr {
        TERMINAL_STDERR
    } else {
        TERMINAL_STDOUT
    }
}

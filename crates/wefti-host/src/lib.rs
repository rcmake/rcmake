//! The [`Host`] trait provides a common interface for system operations.
//! [`PureHost`] works in memory. `NativeHost` uses the operating system on Unix and Windows.
//! Both use the shared [`conformance`] suite.
//!
//! All engine crates interact with the filesystem, environment, child processes, stdio,
//! clock, and system identity exclusively through [`Host`] (mechanically enforced via
//! `clippy.toml` `disallowed-methods`).

#![forbid(unsafe_code)]

mod cmake_root;
pub mod codepage;
pub mod conformance;
pub mod error;
mod forward;
pub mod memo;
#[cfg(any(unix, windows))]
pub mod native;
pub mod no_process;
pub mod overlay;
pub mod path;
pub mod pure;
pub mod sandbox;
pub mod timestamp;

use core::time::Duration;
use std::path::{Path, PathBuf};

pub use jiff::tz::TimeZone;
#[doc(hidden)]
pub use wefti_base::BString;

pub use cmake_root::{discover_cmake_root, register_embedded_root};
pub use error::{HostError, HostResult};
pub use memo::{MemoHost, MemoStats};
#[cfg(any(unix, windows))]
pub use native::NativeHost;
mod stream;
pub use stream::{ReadSeek, ScratchFile};
mod registry;
pub use no_process::{DeniedCommand, DeniedLog, DeniedMethod, NoProcessHost};
pub use overlay::{OverlayAudit, OverlayHost, OverlayPathPolicy, OverlayPathStyle};
pub use pure::PureHost;
pub use registry::{RegistryRoot, RegistryView, decode_multi_sz_utf16le, format_multi_sz};

/// Windows `CreateProcessW` flag that resets the child process error mode to default (`0`).
pub const WINDOWS_CREATE_DEFAULT_ERROR_MODE: u32 = 0x0400_0000;

/// Compute Windows `CreateProcessW` creation flags for a child process.
///
/// When `default_error_mode` is `true` (set per-[`RunRequest`] exclusively by CTest
/// interactive debug launches), returns [`WINDOWS_CREATE_DEFAULT_ERROR_MODE`] so the
/// child does not inherit an outer runner's `SEM_NOGPFAULTERRORBOX` suppression bit.
/// Ordinary `execute_process` and custom-command launches keep `default_error_mode == false`
/// and inherit the parent error mode.
#[must_use]
pub const fn windows_child_creation_flags(default_error_mode: bool) -> u32 {
    if default_error_mode {
        WINDOWS_CREATE_DEFAULT_ERROR_MODE
    } else {
        0
    }
}

/// Whether a metadata query follows symbolic links (`stat` vs `lstat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    /// Follow symlinks (`stat`).
    Yes,
    /// Do not follow symlinks (`lstat`).
    No,
}

/// Byte range requested from [`Host::read`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadRange {
    /// Read the entire file up to `limit` bytes.
    All {
        /// Maximum allowed bytes to read.
        limit: u64,
    },
    /// Read starting at `offset` for at most `len` bytes.
    Slice {
        /// Starting byte offset.
        offset: u64,
        /// Optional maximum length to read.
        len: Option<u64>,
    },
}

/// Absolute paths that a process can write, as certified by its caller.
///
/// An empty scope requests full invalidation.
///
/// # Contract
///
/// The caller certifies that the process changes only objects that are inside
/// the declared subtrees. A cache uses this scope to keep every query outside
/// the subtrees, so a wrong certificate gives stale answers. The caller must
/// make sure that:
///
/// - the process does not write through a symbolic link that leads out of a
///   subtree;
/// - no regular file in a subtree has a hard link outside the subtree;
/// - every temporary or output path of the process is inside a subtree.
///
/// If the caller cannot prove all three conditions, it must give an empty scope.
#[derive(Clone, Copy)]
pub struct WriteScope<'a>(pub &'a [&'a Path]);

/// Write mode for [`Host::write`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMode {
    /// Create or truncate existing file.
    Truncate,
    /// Create or append to existing file.
    Append,
    /// Create only if the path does not already exist.
    CreateNew,
    /// Create or truncate a regular file without following a link at the final component.
    TruncateRegular,
    /// Create or append to a regular file without following a link at the final component.
    AppendRegular,
}

impl WriteMode {
    fn follows_final_link(self) -> bool {
        matches!(self, Self::Truncate | Self::Append)
    }

    fn appends(self) -> bool {
        matches!(self, Self::Append | Self::AppendRegular)
    }
}

/// Options for [`Host::copy_file`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyOptions {
    /// Preserve file permission bits (e.g., execute bit).
    pub preserve_permissions: bool,
    /// Preserve modification timestamp.
    pub preserve_mtime: bool,
}

/// Kind of filesystem entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
    /// Special file (FIFO, socket, device).
    Other,
}

/// High-resolution timestamp (seconds since Unix epoch + nanoseconds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileTime {
    /// Whole seconds since `1970-01-01T00:00:00Z`.
    pub secs: i64,
    /// Sub-second nanoseconds (`0..1_000_000_000`).
    pub nanos: u32,
}

/// File metadata returned by [`Host::metadata`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    /// Entry kind.
    pub kind: FileKind,
    /// File length in bytes.
    pub len: u64,
    /// POSIX permission mode bits.
    pub mode: u32,
    /// Modification timestamp.
    pub mtime: FileTime,
    /// Time of the last inode or content change, if the host can establish it.
    pub ctime: Option<FileTime>,
    /// Access timestamp.
    pub atime: FileTime,
    /// Device ID (for symlink cycle detection in glob walks).
    pub dev: u64,
    /// Inode number (for symlink cycle detection in glob walks).
    pub ino: u64,
    /// Hard-link count.
    pub nlink: u64,
    /// User ID of the owner, or `None` if the host has no POSIX user IDs.
    pub owner: Option<u32>,
}

impl Metadata {
    /// Check that Unix ownership and mode do not grant write access to the effective user.
    ///
    /// A missing owner, unknown user, superuser, or group or other write bit
    /// gives `false`. This check does not inspect access control lists.
    #[must_use]
    pub fn immutable_for(&self, effective_uid: Option<u32>) -> bool {
        effective_uid.is_some_and(|uid| uid != 0)
            && self.owner.is_some_and(|owner| Some(owner) != effective_uid)
            && self.mode & 0o022 == 0
    }
}

/// One entry returned by [`Host::read_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Entry file name (single path component).
    pub name: BString,
    /// Entry kind (without following symlinks).
    pub kind: FileKind,
}

/// Standard I/O stream selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Standard input configuration for a child process or pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// Inherit parent stdin.
    Inherit,
    /// Connect to null device (`/dev/null`).
    Null,
    /// Read from an absolute file path.
    File(PathBuf),
    /// Feed fixed byte slice.
    Bytes(Vec<u8>),
}

/// Signals that a test can receive when it reaches its time limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutSignal {
    /// SIGINT.
    Interrupt,
    /// SIGQUIT.
    Quit,
    /// SIGTERM.
    Terminate,
    /// SIGUSR1.
    User1,
    /// SIGUSR2.
    User2,
}

/// A signal to send before forcibly terminating a timed-out process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GracefulTimeout {
    /// Signal to send when the time limit expires.
    pub signal: TimeoutSignal,
    /// Additional time before forceful termination.
    pub grace: Duration,
}

/// Return a replacement timeout measured from receipt of an output chunk.
pub type DeadlineUpdate<'a> = dyn FnMut(Stream, &[u8]) -> Option<Duration> + 'a;

/// Output from a process with an adjustable deadline.
#[derive(Debug, Default)]
pub struct ControlledOutput {
    /// Process status and captured output.
    pub output: RunOutput,
    /// Signal sent on timeout if the child completed during the grace period.
    pub timeout_signal: Option<TimeoutSignal>,
}

/// Standard output/error configuration for a child process or pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Capture into [`RunOutput`].
    Capture,
    /// Inherit parent stream.
    Inherit,
    /// Redirect to an absolute file path.
    File {
        /// Destination absolute file path.
        path: PathBuf,
        /// Append instead of truncating.
        append: bool,
    },
    /// Discard to null device.
    Null,
    /// Share the same pipe with stdout (valid for stderr only, preserving interleaving).
    SharedWithStdout,
    /// Pass each chunk to the output callback as it arrives, and keep none of it in
    /// [`RunOutput`]. The chunks do not count toward a capture limit, and they reach the
    /// callback when [`RunRequest::tee`] is `false`.
    Stream,
}

impl Output {
    /// Return whether the output reaches the caller as it arrives, as
    /// [`Output::Inherit`] and [`Output::Stream`] do.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Inherit | Self::Stream)
    }
}

/// Single command stage inside a [`RunRequest`] pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Program name or absolute path.
    pub program: BString,
    /// Command arguments (excluding argv0).
    pub args: Vec<BString>,
}

/// Specification for running a command or pipeline via [`Host::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRequest {
    /// Ordered pipeline stages (1 stage for ordinary execution, N stages piped stdout->stdin).
    pub pipeline: Vec<CommandSpec>,
    /// Explicit absolute working directory.
    pub cwd: PathBuf,
    /// Explicit complete child environment (`KEY`, `VALUE`).
    pub env: Vec<(BString, BString)>,
    /// Standard input for the first pipeline stage.
    pub stdin: Input,
    /// Standard output for the last pipeline stage.
    pub stdout: Output,
    /// Standard error for pipeline stages.
    pub stderr: Output,
    /// Optional wall-clock timeout (kills entire process group on expiry).
    pub timeout: Option<Duration>,
    /// Whether to stream captured output chunks to `on_output` as they arrive.
    pub tee: bool,
    /// On Windows, pass `CREATE_DEFAULT_ERROR_MODE` to `CreateProcessW` so the child
    /// resets its error mode instead of inheriting the parent's (used exclusively by
    /// CTest interactive debug test launches; defaults to `false`).
    pub default_error_mode: bool,
}

/// Completion outcome of one stage in a [`RunRequest`] pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessResult {
    /// Process exited normally with status code.
    Exited(i32),
    /// Process was terminated by POSIX signal number.
    Signaled(i32),
    /// Process exceeded [`RunRequest::timeout`] and was terminated.
    TimedOut,
    /// Failed to spawn process.
    SpawnFailed(HostError),
}

/// Output captured from [`Host::run`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutput {
    /// Result of each pipeline stage in order.
    pub results: Vec<ProcessResult>,
    /// Captured stdout bytes (when [`Output::Capture`]).
    pub stdout: Vec<u8>,
    /// Captured stderr bytes (when [`Output::Capture`]).
    pub stderr: Vec<u8>,
}

/// Static host OS & hardware identity (used by `CMAKE_HOST_*` and `cmake_host_system_information`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemInfo {
    /// OS kernel name (e.g., `Darwin`, `Linux`).
    pub sysname: BString,
    /// Kernel release string.
    pub release: BString,
    /// Kernel version string.
    pub version: BString,
    /// Machine architecture (e.g., `arm64`, `x86_64`).
    pub machine: BString,
    /// Hostname.
    pub hostname: BString,
    /// Logical CPU count.
    pub cpu_count: u32,
    /// Physical CPU core count. Zero means unknown, and the logical count
    /// applies.
    pub physical_cpu_count: u32,
    /// Total physical memory in bytes. Zero means unknown.
    pub total_memory: u64,
    /// Current process ID.
    pub pid: u32,
}

/// An exclusive advisory lock on a file, returned by [`Host::lock_file`].
///
/// The lock stays held while the guard exists. Drop the guard to release the lock.
pub trait FileLockGuard: Send + core::fmt::Debug {
    /// Absolute path of the locked file.
    fn path(&self) -> &Path;
}

const FILE_CHUNK_SIZE: usize = 256 * 1024;

/// Reader and writer for GNU make jobserver tokens.
pub struct JobServerPipe {
    /// Read one byte for each token.
    pub reader: Box<dyn std::io::Read + Send>,
    /// Write each token back when it is no longer in use.
    pub writer: Box<dyn std::io::Write + Send>,
}

/// Core OS abstraction trait for Wefti (ADR-004).
///
/// Every filesystem path argument MUST be absolute; relative paths return
/// [`HostError::not_absolute`]. All methods take `&self` so hosts can be shared via `Arc`.
pub trait Host: Send + Sync {
    /// Query filesystem metadata (following or not following symlinks).
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata>;

    /// Return the kind of the object at `p`, as [`Host::metadata`] gives it.
    ///
    /// The result is the same as `self.metadata(p, follow).map(|m| m.kind)`, which
    /// the default uses. A caching host can override it to answer from a directory
    /// listing without a `stat` call. A wrapper host must forward it only when it
    /// also forwards [`Host::metadata`].
    fn entry_kind(&self, p: &Path, follow: Follow) -> HostResult<FileKind> {
        self.metadata(p, follow).map(|meta| meta.kind)
    }

    /// Drop cached query results to release their memory.
    ///
    /// Later queries read the filesystem again. Call it when the remaining work
    /// mostly writes files, for example before a generator writes its build files.
    /// The default does nothing. Wrapper hosts using `forward_host!(..., fs)` forward it.
    fn release_cache(&self) {}

    /// Read metadata like [`Host::metadata`], but never from a cache.
    ///
    /// Security checks use this method, so that an earlier result cannot hide a later
    /// change. A host that caches metadata must override it. A wrapper host must forward it.
    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.metadata(p, follow)
    }

    /// Check that the system denies write access to the effective user.
    ///
    /// This check includes access control lists. Return `false` if the host
    /// cannot confirm that the system denies write access.
    fn write_access_denied(&self, _p: &Path) -> bool {
        false
    }

    /// Return `true` if each change to the names in a directory sets the
    /// modification and change times of that directory, as POSIX requires.
    ///
    /// Callers can then compare fresh directory metadata to detect changes to
    /// a listing. The default returns `false`. A wrapper host need not forward it.
    fn directory_times_track_names(&self) -> bool {
        false
    }

    /// Read bytes from an absolute file path.
    fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>>;

    /// Read a file and preserve the caller's path when an overlay resolves it.
    fn read_with_origin(&self, p: &Path, range: ReadRange, _origin: &Path) -> HostResult<Vec<u8>> {
        self.read(p, range)
    }

    /// Read up to `limit` bytes from a regular file without following a link at the final component.
    ///
    /// Return an error if the file exceeds the limit or the host cannot open it with these rules.
    fn read_regular(&self, _p: &Path, _limit: u64) -> HostResult<Vec<u8>> {
        Err(HostError::unsupported(
            "This host cannot read a file without following the final link.",
        ))
    }

    /// Read a file in order and pass each chunk to `consume`.
    fn read_chunks(&self, p: &Path, consume: &mut dyn FnMut(&[u8])) -> HostResult<()> {
        let mut offset = 0;
        loop {
            let bytes = self.read(
                p,
                ReadRange::Slice {
                    offset,
                    len: Some(FILE_CHUNK_SIZE as u64),
                },
            )?;
            if !bytes.is_empty() {
                consume(&bytes);
            }
            if bytes.len() < FILE_CHUNK_SIZE {
                return Ok(());
            }
            offset = offset
                .checked_add(FILE_CHUNK_SIZE as u64)
                .ok_or_else(|| error::SyntheticError::FileTooLarge.at(Some(p)))?;
        }
    }

    /// Write bytes to an absolute file path.
    fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()>;

    /// List entries of an absolute directory path (order unspecified; callers sort bytewise).
    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>>;

    /// List up to `limit` entries of an absolute directory path, returning `(entries, truncated)`.
    ///
    /// When the directory contains more than `limit` entries, `truncated` is `true` and
    /// `entries.len() == limit`. Native hosts override this to stop reading without
    /// allocating the full directory listing.
    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        let mut entries = self.read_dir(p)?;
        let truncated = entries.len() > limit;
        entries.truncate(limit);
        Ok((entries, truncated))
    }

    /// Recursively create directory `p` and missing parents.
    fn create_dir_all(&self, p: &Path) -> HostResult<()>;

    /// Create the one directory `p` so that only the current user can use it.
    ///
    /// On POSIX hosts the directory has mode `0o700` or less. The call fails with
    /// [`ErrorKind::AlreadyExists`](std::io::ErrorKind::AlreadyExists) if `p` exists.
    ///
    /// The default implementation creates the directory with [`Host::create_dir_all`] and then
    /// sets mode `0o700` with [`Host::set_permissions`]. A host that can create the directory
    /// with the final mode in one step must override this method. A wrapper host must forward it.
    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        match self.metadata(p, Follow::No) {
            Ok(_) => return Err(error::SyntheticError::AlreadyExists.at(Some(p))),
            Err(error) if error.kind == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = p.parent() {
            self.metadata(parent, Follow::Yes)?;
        }
        self.create_dir_all(p)?;
        self.set_permissions(p, 0o700)
    }

    /// Remove a regular file or symlink.
    fn remove_file(&self, p: &Path) -> HostResult<()>;

    /// Remove an empty directory.
    fn remove_dir(&self, p: &Path) -> HostResult<()>;

    /// Recursively remove a directory tree without following symlinks.
    fn remove_dir_all(&self, p: &Path) -> HostResult<()>;

    /// Rename/move a filesystem entry.
    fn rename(&self, from: &Path, to: &Path) -> HostResult<()>;

    /// Rename `from` to `to` atomically, but only if `to` does not exist.
    ///
    /// If `to` exists, the operation fails with [`std::io::ErrorKind::AlreadyExists`].
    /// If the host or the filesystem cannot do an atomic no-replace rename, the
    /// operation fails with [`std::io::ErrorKind::Unsupported`]
    /// ([`HostError::unsupported`]). The default implementation always fails with
    /// [`std::io::ErrorKind::Unsupported`].
    fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
        HostError::require_absolute(from)?;
        HostError::require_absolute(to)?;
        Err(HostError::unsupported(
            "atomic no-replace rename is not supported",
        ))
    }

    /// Get an exclusive advisory lock on the file `path` (`file(LOCK)`).
    ///
    /// The file is created if it does not exist. Its content does not change.
    ///
    /// - `timeout` = `None`: wait until the lock is free.
    /// - `timeout` = `Some(Duration::ZERO)`: try one time and do not wait.
    /// - `timeout` = `Some(d)`: wait at most `d`.
    ///
    /// If the lock is not free before the timeout, the operation fails with
    /// [`std::io::ErrorKind::TimedOut`]. The default implementation always fails with
    /// [`std::io::ErrorKind::Unsupported`].
    fn lock_file(
        &self,
        path: &Path,
        timeout: Option<Duration>,
    ) -> HostResult<Box<dyn FileLockGuard>> {
        HostError::require_absolute(path)?;
        let _ = timeout;
        Err(HostError::unsupported("file locks are not supported"))
    }

    /// Copy a file with optional permission and mtime preservation.
    fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()>;

    /// Create a symbolic link at `link` pointing to `target`.
    fn symlink(&self, target: &Path, link: &Path) -> HostResult<()>;

    /// Create a hard link at `dst` pointing to `src`.
    fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()>;

    /// Read the raw target of a symbolic link.
    fn read_link(&self, p: &Path) -> HostResult<PathBuf>;

    /// Resolve all symlinks and `.`/`..` components to a canonical absolute path.
    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf>;

    /// Resolve a path like [`Host::canonicalize`], but never from a cache.
    ///
    /// Security checks use this method. A host that caches results must override it. A
    /// wrapper host must forward it.
    fn canonicalize_fresh(&self, p: &Path) -> HostResult<PathBuf> {
        self.canonicalize(p)
    }

    /// Recover the on-disk spelling (case) of an absolute path without dereferencing symlinks.
    ///
    /// Hosts on case-sensitive filesystems keep the caller-supplied spelling without issuing
    /// directory scans; case-insensitive hosts (such as Windows) walk ancestor directories to
    /// recover on-disk casing.
    fn path_on_disk(&self, p: &Path) -> PathBuf {
        p.to_path_buf()
    }

    /// Set POSIX permission bits on `p`.
    fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()>;

    /// Set access and/or modification timestamps on `p`.
    fn set_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()>;

    /// Set the same access and/or modification timestamps on each of `paths`, as
    /// [`Host::set_times`] does for one path. Return one result for each path, in
    /// order.
    ///
    /// The default calls [`Host::set_times`] for each path. A caching host can
    /// invalidate its state one time for the whole batch.
    fn set_times_each(
        &self,
        paths: &[&Path],
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> Vec<HostResult<()>> {
        paths
            .iter()
            .map(|path| self.set_times(path, atime, mtime))
            .collect()
    }

    /// Set access and modification times on the entry at `path`.
    ///
    /// Set the times on the link itself if the final path component is a symbolic link.
    /// Each `None` value preserves the corresponding timestamp.
    /// The default returns [`std::io::ErrorKind::Unsupported`] for absolute paths.
    fn set_symlink_times(
        &self,
        path: &Path,
        _atime: Option<FileTime>,
        _mtime: Option<FileTime>,
    ) -> HostResult<()> {
        HostError::require_absolute(path)?;
        Err(HostError::unsupported(
            "This host cannot set symbolic link timestamps",
        ))
    }

    /// Read an environment variable from the host snapshot + overlay.
    fn env_get(&self, key: &[u8]) -> Option<BString>;

    /// Set (`Some`) or unset (`None`) an environment variable in the host overlay.
    fn env_set(&self, key: &[u8], value: Option<&[u8]>);

    /// Return all active environment variables as sorted `(key, value)` pairs.
    fn env_all(&self) -> Vec<(BString, BString)>;

    /// Monotonically increasing counter that changes on every [`Host::env_set`] mutation.
    ///
    /// Returns `None` when the host does not track environment mutations. Callers that
    /// cache [`Host::env_all`] must read `env_epoch()` before and after `env_all()` and
    /// only cache the snapshot when both reads return the same `Some(epoch)`.
    fn env_epoch(&self) -> Option<u64> {
        None
    }

    /// Open a GNU make jobserver FIFO or pair of inherited pipe descriptors.
    fn open_jobserver(&self, _auth: &[u8]) -> Option<JobServerPipe> {
        None
    }

    /// Return `false` if the host always rejects process requests.
    ///
    /// This query does not run a command. The default returns `true`.
    fn supports_process_execution(&self) -> bool {
        true
    }

    /// Open a regular file for reads, and return fresh metadata of the open file.
    ///
    /// The metadata describes the opened object, so a later change of the path
    /// cannot change it. A host that cannot bind metadata to the handle returns
    /// `None` for the metadata. The default does that.
    fn open_read_with_metadata(
        &self,
        path: &Path,
    ) -> HostResult<(Box<dyn ReadSeek + '_>, Option<Metadata>)> {
        Ok((self.open_read(path)?, None))
    }

    /// Open a regular file for bounded streaming reads.
    fn open_read(&self, path: &Path) -> HostResult<Box<dyn ReadSeek + '_>> {
        stream::open_read(self, path)
    }

    /// Create an anonymous temporary file for internal data.
    fn scratch_file(&self) -> HostResult<Box<dyn ScratchFile + '_>> {
        Ok(stream::scratch())
    }

    /// Create an anonymous temporary file on the filesystem that contains `dir`.
    /// In-memory hosts can use their default scratch storage.
    fn scratch_file_in(&self, _dir: &Path) -> HostResult<Box<dyn ScratchFile + '_>> {
        self.scratch_file()
    }

    /// Write exactly `len` bytes from a stream.
    fn write_from(
        &self,
        path: &Path,
        mode: WriteMode,
        input: &mut dyn std::io::Read,
        len: u64,
    ) -> HostResult<()> {
        stream::write_from(self, path, mode, input, len)
    }

    /// Return the native Windows registry view, if available.
    fn registry_host_view(&self) -> Option<RegistryView> {
        None
    }

    /// Read a Windows registry value. An absent or unsupported value is a miss.
    fn registry_value(
        &self,
        _root: RegistryRoot,
        _subkey: &[u8],
        _name: Option<&[u8]>,
        _view: RegistryView,
    ) -> HostResult<Option<BString>> {
        Ok(None)
    }

    /// Read a Windows registry value with an optional `REG_MULTI_SZ` separator override.
    ///
    /// When `separator` is `None`, matches [`Host::registry_value`]. For `REG_MULTI_SZ`
    /// values, replaces `separator` (or `\0` when omitted) with `;`.
    fn registry_value_with_separator(
        &self,
        root: RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: RegistryView,
        _separator: Option<&[u8]>,
    ) -> HostResult<Option<BString>> {
        self.registry_value(root, subkey, name, view)
    }

    /// Enumerate value names defined directly under a Windows registry key in `view`.
    ///
    /// Returns `Ok(None)` when the key does not exist or `view` is unavailable.
    /// A defined default value is represented as `"(default)"`.
    fn registry_value_names(
        &self,
        _root: RegistryRoot,
        _subkey: &[u8],
        _view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        Ok(None)
    }

    /// Enumerate immediate child subkey names under a Windows registry key in `view`.
    ///
    /// Returns `Ok(None)` when the key does not exist or `view` is unavailable.
    fn registry_subkeys(
        &self,
        _root: RegistryRoot,
        _subkey: &[u8],
        _view: RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        Ok(None)
    }

    /// Run a command or pipeline with explicit cwd, env, stdio, and optional timeout.
    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput>;

    /// Run a process with a caller-certified write scope.
    fn run_confined(
        &self,
        req: &RunRequest,
        _scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.run(req, on_output)
    }

    /// Run a process with a caller-certified write scope and output limit.
    fn run_bounded_confined(
        &self,
        req: &RunRequest,
        limit: usize,
        _scope: WriteScope<'_>,
    ) -> HostResult<RunOutput> {
        self.run_bounded(req, limit)
    }

    /// Run a process and allow it time to handle its timeout signal.
    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let _ = timeout;
        self.run(req, on_output)
    }

    /// Run a process with a deadline that can change when captured output arrives.
    ///
    /// The callback can replace the relative timeout. The separate hard limit,
    /// measured from launch, still applies. An update does not change signal grace.
    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut DeadlineUpdate<'_>,
    ) -> HostResult<ControlledOutput> {
        let mut request = req.clone();
        request.timeout = match (request.timeout, hard_limit) {
            (Some(base), Some(hard)) => Some(base.min(hard)),
            (base, hard) => base.or(hard),
        };
        request.tee = true;
        let mut observe = |stream, bytes: &[u8]| {
            let _ = update(stream, bytes);
        };
        let output = match graceful {
            Some(timeout) => self.run_with_timeout_signal(&request, timeout, &mut observe),
            None => self.run(&request, &mut observe),
        }?;
        Ok(ControlledOutput {
            output,
            timeout_signal: None,
        })
    }

    /// Run a process with a byte limit for all captured output.
    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        let output = self.run(req, &mut |_, _| {})?;
        check_limit(output, limit)
    }

    /// Run a single Windows command with verbatim argument text (`CreateProcess` raw args).
    ///
    /// On Windows, passes `raw_args` verbatim after `req.pipeline[0].program` via
    /// `CommandExt::raw_arg` instead of re-quoting `spec.args`, preserving nested quotes
    /// required by `cmd.exe /C` and Ninja rules. On non-Windows hosts (and wrappers that
    /// do not override this), falls back to [`Host::run_bounded`].
    fn run_windows_raw_bounded(
        &self,
        req: &RunRequest,
        raw_args: &[u8],
        limit: usize,
    ) -> HostResult<RunOutput> {
        let _ = raw_args;
        self.run_bounded(req, limit)
    }

    /// Run a process with a byte limit for the [`Output::Capture`] output, and pass the
    /// chunks of each [`Output::Stream`] stream to `on_output`. Streamed chunks do not
    /// count toward `limit`.
    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let output = self.run(req, on_output)?;
        check_limit(output, limit)
    }

    /// [`Host::run_bounded_streaming`] with a caller-certified write scope.
    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        let output = self.run_confined(req, scope, on_output)?;
        check_limit(output, limit)
    }

    /// Write bytes directly to stdout or stderr.
    fn write_out(&self, stream: Stream, bytes: &[u8]);

    /// Read up to `limit` bytes from stdin.
    fn read_stdin(&self, limit: u64) -> HostResult<Vec<u8>>;

    /// Return `true` if `stream` is attached to an interactive terminal.
    fn is_terminal(&self, stream: Stream) -> bool;

    /// Return the column width of `stream` when attached to a terminal.
    fn terminal_width(&self, _stream: Stream) -> Option<usize> {
        None
    }

    /// Current wall-clock timestamp.
    fn now(&self) -> FileTime;

    /// Current wall-clock timestamp for a caller that uses it only to decide
    /// whether to keep a result in a cache, never in a result or in output.
    ///
    /// Example: a digest memo does not keep the digest of a file that changed in
    /// the last second. The digest is the same with or without the memo. A host
    /// that records the inputs of a unit thus does not record this read.
    ///
    /// The default calls [`Host::now`]. Wrapper hosts using
    /// `forward_host!(..., services)` forward it.
    fn now_for_cache(&self) -> FileTime {
        self.now()
    }

    /// Report that the caller writes a value of the wall clock into generated content.
    ///
    /// Call it, for example, when `$<STRING:TIMESTAMP>` formats the current time
    /// without `SOURCE_DATE_EPOCH`, or when `$<STRING:RANDOM>` takes its seed from the
    /// clock. A host that records the inputs of a generation then knows that a later
    /// run with the same inputs can produce different content. A plain
    /// [`Host::now`] call does not mean this, because a caller can use the time
    /// only for a file name or a measurement.
    ///
    /// The default does nothing. Wrapper hosts using `forward_host!(..., services)`
    /// forward it.
    fn note_clock_content(&self) {}

    /// Format the current wall-clock time as `string(TIMESTAMP)` does, with
    /// [`timestamp::format_cmake_timestamp`]. `utc` formats in UTC, else in the
    /// local time zone. Return `None` if the time cannot be represented.
    ///
    /// The result depends on the clock only through the formatted text. A host that
    /// records the inputs of a configure can thus check the text again later, in
    /// place of the exact time: a `%Y` format gives the same text for a year.
    ///
    /// The default reads [`Host::now`] and [`Host::time_zone`]. Wrapper hosts using
    /// `forward_host!(..., services)` forward it.
    fn format_now(&self, format: &[u8], utc: bool) -> Option<BString> {
        let now = self.now();
        let zone = if utc { TimeZone::UTC } else { self.time_zone() };
        timestamp::format_cmake_timestamp(now.secs, now.nanos, zone, utc, format)
    }

    /// Monotonic elapsed duration since host creation.
    fn monotonic(&self) -> Duration;

    /// Sleep for `duration` (advances virtual clock on [`PureHost`]).
    fn sleep(&self, duration: Duration);

    /// Active local time zone.
    fn time_zone(&self) -> TimeZone;

    /// Absolute path of the currently executing binary.
    fn current_exe(&self) -> HostResult<PathBuf>;

    /// Initial working directory captured at startup.
    fn initial_cwd(&self) -> PathBuf;

    /// Static host OS and hardware identity.
    fn system(&self) -> SystemInfo;

    /// Effective user ID of this process, or `None` if the host has no POSIX user IDs.
    ///
    /// A wrapper host must forward this method. With the default `None`, a POSIX host
    /// refuses private cache directories, because their owners cannot be checked.
    fn effective_uid(&self) -> Option<u32> {
        None
    }
}

/// Fail if the captured output of `output` is over `limit` bytes.
fn check_limit(output: RunOutput, limit: usize) -> HostResult<RunOutput> {
    if output.stdout.len().saturating_add(output.stderr.len()) > limit {
        return Err(HostError::unsupported(
            "Process output exceeds the size limit",
        ));
    }
    Ok(output)
}

/// Return whether the chunks of `stream` go to the output callback and not to
/// [`RunOutput`] ([`Output::Stream`]).
pub(crate) fn is_streamed(req: &RunRequest, stream: Stream) -> bool {
    match stream {
        Stream::Stdout => req.stdout == Output::Stream,
        Stream::Stderr => req.stderr == Output::Stream,
    }
}

fn validate_run(req: &RunRequest, require_absolute: fn(&Path) -> HostResult<()>) -> HostResult<()> {
    require_absolute(&req.cwd)?;
    if let Input::File(path) = &req.stdin {
        require_absolute(path)?;
    }
    for output in [&req.stdout, &req.stderr] {
        if let Output::File { path, .. } = output {
            require_absolute(path)?;
        }
    }
    if req.pipeline.is_empty() || req.stdout == Output::SharedWithStdout {
        return Err(error::SyntheticError::InvalidInput.at(None));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_capability_reports_the_host_policy_without_logging_a_denial() {
        assert!(PureHost::default().supports_process_execution());
        assert!(MemoHost::new(PureHost::default()).supports_process_execution());
        assert!(!OverlayHost::new(PureHost::default()).supports_process_execution());

        let disabled = std::sync::Arc::new(NoProcessHost::new(PureHost::default()));
        assert!(!disabled.supports_process_execution());
        let memo = MemoHost::from_shared(std::sync::Arc::clone(&disabled));
        assert!(!memo.supports_process_execution());
        assert!(disabled.denied_commands().is_empty());
    }

    #[test]
    fn windows_raw_bounded_forwards_through_memo_and_denies_in_no_process() {
        let req = RunRequest {
            pipeline: vec![CommandSpec {
                program: "cmd.exe".into(),
                args: vec!["/C".into(), "echo hi".into()],
            }],
            cwd: PathBuf::from("/work"),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::SharedWithStdout,
            timeout: None,
            tee: false,
            default_error_mode: false,
        };
        let denied = NoProcessHost::new(PureHost::default());
        assert!(
            denied
                .run_windows_raw_bounded(&req, b"/C echo hi", 1024)
                .is_err()
        );

        let base = PureHost::default();
        let _ = base.set_command_handler(|_, req, _| {
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: req
                    .pipeline
                    .first()
                    .map(|spec| spec.program.as_slice().to_vec())
                    .unwrap_or_default(),
                stderr: Vec::new(),
            })
        });
        let memo = MemoHost::new(base);
        let out = memo
            .run_windows_raw_bounded(
                &req,
                b"/C \"cd /D C:\\build && \"C:\\Program Files\\cmake.exe\"\"",
                1024,
            )
            .ok();
        assert_eq!(out.map(|o| o.stdout), Some(b"cmd.exe".to_vec()));
    }
}

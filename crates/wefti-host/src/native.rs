//! Real OS [`Host`] implementation backed by `std::fs`, `std::process`, and `rustix`.
//!
#![allow(clippy::disallowed_methods)]

use core::time::Duration;
use std::collections::BTreeMap;
use std::fs::{self, File, FileType, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use jiff::tz::TimeZone;
use wefti_base::BString;

use crate::error::{HostError, HostResult, SyntheticError};
use crate::{
    CopyOptions, DirEntry, FILE_CHUNK_SIZE, FileKind, FileLockGuard, FileTime, Follow,
    GracefulTimeout, Host, Metadata, ReadRange, RunOutput, RunRequest, Stream, SystemInfo,
    WriteMode, WriteScope, validate_run,
};

#[cfg(unix)]
mod cwd;
#[cfg(unix)]
#[path = "native/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "native/windows.rs"]
mod platform;
mod process;

/// Production [`Host`] backed by the operating system with an edition-2024-safe
/// interior-mutable environment overlay.
#[derive(Debug)]
pub struct NativeHost {
    env: RwLock<BTreeMap<BString, BString>>,
    env_epoch: AtomicU64,
    initial_cwd: PathBuf,
    start: Instant,
}

impl NativeHost {
    /// Capture the current process environment and working directory into a new [`NativeHost`].
    pub fn new() -> HostResult<Self> {
        let mut map = BTreeMap::new();
        for (k, v) in std::env::vars_os() {
            map.insert(
                env_key(&crate::path::from_native(Path::new(&k))),
                crate::path::from_native(Path::new(&v)),
            );
        }
        let physical_cwd = std::env::current_dir().map_err(|e| HostError::from_io(e, None))?;
        let pwd = map
            .get(b"PWD".as_slice())
            .map(|path| crate::path::to_native(path));
        let initial_cwd = platform::logical_cwd(&physical_cwd, pwd.as_deref());
        Ok(Self {
            env: RwLock::new(map),
            env_epoch: AtomicU64::new(0),
            initial_cwd,
            start: Instant::now(),
        })
    }

    /// Open a regular output file and truncate it. A link at the final component is an error.
    ///
    /// Use this for an output handle that a child process needs to inherit.
    pub fn open_regular_output(path: &Path) -> HostResult<File> {
        HostError::require_absolute(path)?;
        open_output(path, WriteMode::TruncateRegular)
    }

    fn set_entry_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
        follow: Follow,
    ) -> HostResult<()> {
        HostError::require_absolute(p)?;
        if atime
            .into_iter()
            .chain(mtime)
            .any(|time| time.nanos >= 1_000_000_000)
        {
            return Err(SyntheticError::InvalidInput.at(Some(p)));
        }
        if atime.is_none() && mtime.is_none() {
            return self.metadata(p, follow).map(|_| ());
        }
        io_at(platform::set_times(p, atime, mtime, follow), p)
    }
}

fn env_key(key: &[u8]) -> BString {
    let mut name = BString::from(key);
    if cfg!(windows) {
        name.make_ascii_uppercase();
    }
    name
}

fn io_at<T>(result: io::Result<T>, path: &Path) -> HostResult<T> {
    result.map_err(|err| HostError::from_io(err, Some(path.to_path_buf())))
}

/// Return the kind of a directory entry. Only an error builds the entry path.
fn entry_kind(entry: &fs::DirEntry) -> HostResult<FileKind> {
    entry
        .file_type()
        .map(file_kind)
        .map_err(|err| HostError::from_io(err, Some(entry.path())))
}

fn file_kind(kind: FileType) -> FileKind {
    if kind.is_file() {
        FileKind::File
    } else if kind.is_dir() {
        FileKind::Dir
    } else if kind.is_symlink() {
        FileKind::Symlink
    } else {
        FileKind::Other
    }
}

fn open_output(path: &Path, mode: WriteMode) -> HostResult<File> {
    let mut options = OpenOptions::new();
    options.write(mode != WriteMode::AppendRegular);
    match mode {
        WriteMode::Truncate => options.create(true).truncate(true),
        WriteMode::Append => options.create(true).append(true),
        WriteMode::CreateNew => options.create_new(true),
        WriteMode::TruncateRegular => {
            let file = open_regular(path, options.create(true))?;
            io_at(file.set_len(0), path)?;
            return Ok(file);
        }
        WriteMode::AppendRegular => return open_regular(path, options.create(true).append(true)),
    };
    io_at(options.open(path), path)
}

fn open_regular(path: &Path, options: &mut OpenOptions) -> HostResult<File> {
    platform::no_follow_regular(options);
    let file = io_at(options.open(path), path)?;
    let metadata = io_at(file.metadata(), path)?;
    if !metadata.is_file() || platform::is_reparse_point(&metadata) {
        return io_at(
            Err(io::Error::new(
                ErrorKind::InvalidInput,
                "The path is not a regular file.",
            )),
            path,
        );
    }
    Ok(file)
}

/// Interval between two lock attempts while [`Host::lock_file`] waits with a timeout.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Exclusive lock held by [`NativeHost::lock_file`]. Drop releases the lock.
#[derive(Debug)]
struct NativeFileLock {
    file: File,
    path: PathBuf,
}

impl FileLockGuard for NativeFileLock {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for NativeFileLock {
    fn drop(&mut self) {
        // Closing the file also releases the lock. The explicit unlock releases it
        // at once, also when another handle to the same open file exists.
        let _ = self.file.unlock();
    }
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
fn rename_noreplace_with_link(from: &Path, to: &Path) -> HostResult<()> {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    match fs::hard_link(from, to) {
        Ok(()) => io_at(fs::remove_file(from), from),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::Unsupported | ErrorKind::CrossesDevices
            ) || cfg!(windows)
                && matches!(
                    err.raw_os_error(),
                    Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
                ) =>
        {
            Err(HostError::unsupported(
                "hard links are not supported for these paths",
            ))
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => io_at(Err(err), to),
        Err(err) => io_at(Err(err), from),
    }
}

impl Host for NativeHost {
    fn directory_times_track_names(&self) -> bool {
        cfg!(unix)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn write_access_denied(&self, p: &Path) -> bool {
        use rustix::fs::{Access, AtFlags, CWD, accessat};
        use rustix::io::Errno;

        if !p.is_absolute() {
            return false;
        }
        match accessat(CWD, p, Access::WRITE_OK, AtFlags::EACCESS) {
            Err(Errno::ROFS) => true,
            #[cfg(target_os = "linux")]
            Err(Errno::ACCESS) => true,
            #[cfg(target_os = "macos")]
            Err(Errno::ACCESS) => platform::acl_is_empty(p),
            _ => false,
        }
    }

    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        HostError::require_absolute(p)?;
        platform::metadata(p, follow)
    }

    fn open_read_with_metadata(
        &self,
        p: &Path,
    ) -> HostResult<(Box<dyn crate::ReadSeek + '_>, Option<Metadata>)> {
        HostError::require_absolute(p)?;
        let file = io_at(platform::open_input(p), p)?;
        let opened = io_at(file.metadata(), p)?;
        if !opened.is_file() {
            return Err(HostError::unsupported(
                "Streaming reads require a regular file.",
            ));
        }
        #[cfg(unix)]
        let metadata = Some(platform::from_std(&opened));
        #[cfg(not(unix))]
        let metadata = None;
        Ok((Box::new(file), metadata))
    }

    fn open_read(&self, p: &Path) -> HostResult<Box<dyn crate::ReadSeek + '_>> {
        HostError::require_absolute(p)?;
        let file = io_at(platform::open_input(p), p)?;
        if !io_at(file.metadata(), p)?.is_file() {
            return Err(HostError::unsupported(
                "Streaming reads require a regular file.",
            ));
        }
        Ok(Box::new(file))
    }

    fn scratch_file(&self) -> HostResult<Box<dyn crate::ScratchFile + '_>> {
        let file = tempfile::tempfile().map_err(|error| HostError::from_io(error, None))?;
        Ok(Box::new(file))
    }

    fn scratch_file_in(&self, dir: &Path) -> HostResult<Box<dyn crate::ScratchFile + '_>> {
        HostError::require_absolute(dir)?;
        let file = io_at(tempfile::tempfile_in(dir), dir)?;
        Ok(Box::new(file))
    }

    fn write_from(
        &self,
        p: &Path,
        mode: WriteMode,
        input: &mut dyn Read,
        len: u64,
    ) -> HostResult<()> {
        HostError::require_absolute(p)?;
        let mut file = open_output(p, mode)?;
        let result = io_at(crate::stream::copy_exact(input, &mut file, len), p);
        drop(file);
        if result.is_err() && mode == WriteMode::CreateNew {
            let _ = self.remove_file(p);
        }
        result
    }

    fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>> {
        HostError::require_absolute(p)?;
        let mut file = io_at(platform::open_input(p), p)?;
        let metadata = io_at(file.metadata(), p)?;
        if metadata.is_dir() {
            return Err(SyntheticError::IsADirectory.at(Some(p)));
        }
        let mut bytes = Vec::new();
        match range {
            ReadRange::All { limit } => {
                if metadata.is_file() && metadata.len() > limit {
                    return Err(SyntheticError::FileTooLarge.at(Some(p)));
                }
                let mut reader = (&mut file).take(limit);
                io_at(reader.read_to_end(&mut bytes), p)?;
                if reader.limit() == 0 {
                    match file.read_exact(&mut [0]) {
                        Ok(()) => return Err(SyntheticError::FileTooLarge.at(Some(p))),
                        Err(err) if err.kind() == ErrorKind::UnexpectedEof => {}
                        Err(err) => return io_at(Err(err), p),
                    }
                }
            }
            ReadRange::Slice { offset, len } => {
                if offset != 0 {
                    if metadata.is_file() && i64::try_from(offset).is_err() {
                        return Ok(bytes);
                    }
                    io_at(file.seek(SeekFrom::Start(offset)), p)?;
                }
                io_at(
                    file.take(len.unwrap_or(u64::MAX)).read_to_end(&mut bytes),
                    p,
                )?;
            }
        }
        Ok(bytes)
    }

    fn read_regular(&self, p: &Path, limit: u64) -> HostResult<Vec<u8>> {
        HostError::require_absolute(p)?;
        let file = open_regular(p, OpenOptions::new().read(true))?;
        let mut bytes = Vec::new();
        io_at(
            file.take(limit.saturating_add(1)).read_to_end(&mut bytes),
            p,
        )?;
        if bytes.len() as u64 > limit {
            return Err(SyntheticError::FileTooLarge.at(Some(p)));
        }
        Ok(bytes)
    }

    fn read_chunks(&self, p: &Path, consume: &mut dyn FnMut(&[u8])) -> HostResult<()> {
        HostError::require_absolute(p)?;
        let mut file = io_at(platform::open_input(p), p)?;
        let mut buffer = vec![0; FILE_CHUNK_SIZE];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(len) => {
                    let bytes = buffer.get(..len).ok_or_else(|| {
                        HostError::from_io(
                            io::Error::other("Invalid file read length"),
                            Some(p.to_path_buf()),
                        )
                    })?;
                    consume(bytes);
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return io_at(Err(err), p),
            }
        }
    }

    fn write(&self, p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()> {
        HostError::require_absolute(p)?;
        io_at(open_output(p, mode)?.write_all(data), p)
    }

    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
        HostError::require_absolute(p)?;
        io_at(fs::read_dir(p), p)?
            .map(|entry| {
                let entry = io_at(entry, p)?;
                Ok(DirEntry {
                    name: crate::path::from_native(Path::new(&entry.file_name())),
                    kind: entry_kind(&entry)?,
                })
            })
            .collect()
    }

    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        HostError::require_absolute(p)?;
        let iter = io_at(fs::read_dir(p), p)?;
        let mut entries = Vec::new();
        for entry in iter {
            if entries.len() == limit {
                let _ = io_at(entry, p)?;
                return Ok((entries, true));
            }
            let entry = io_at(entry, p)?;
            entries.push(DirEntry {
                name: crate::path::from_native(Path::new(&entry.file_name())),
                kind: entry_kind(&entry)?,
            });
        }
        Ok((entries, false))
    }

    fn create_dir_all(&self, p: &Path) -> HostResult<()> {
        HostError::require_absolute(p)?;
        // `fs::create_dir_all` fails for a missing parent when the path ends in `/.`.
        let clean: PathBuf = p.components().collect();
        io_at(fs::create_dir_all(clean), p)
    }

    fn create_private_dir(&self, p: &Path) -> HostResult<()> {
        HostError::require_absolute(p)?;
        io_at(platform::create_private_dir(p), p)
    }

    fn remove_file(&self, p: &Path) -> HostResult<()> {
        HostError::require_absolute(p)?;
        // macOS reports EPERM when unlinking a directory.
        if io_at(fs::symlink_metadata(p), p)?.is_dir() {
            return Err(SyntheticError::IsADirectory.at(Some(p)));
        }
        io_at(platform::remove_file(p), p)
    }

    fn remove_dir(&self, p: &Path) -> HostResult<()> {
        let path =
            crate::path::directory_removal_path(p, HostError::require_absolute, cfg!(windows))?;
        if !io_at(fs::symlink_metadata(&path), p)?.is_dir() {
            return Err(SyntheticError::NotADirectory.at(Some(p)));
        }
        io_at(fs::remove_dir(path), p)
    }

    fn remove_dir_all(&self, p: &Path) -> HostResult<()> {
        let path =
            crate::path::directory_removal_path(p, HostError::require_absolute, cfg!(windows))?;
        io_at(platform::remove_dir_all(&path), p)
    }

    fn rename(&self, from: &Path, to: &Path) -> HostResult<()> {
        HostError::require_absolute(from)?;
        HostError::require_absolute(to)?;
        io_at(fs::rename(from, to), from)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> HostResult<()> {
        HostError::require_absolute(from)?;
        HostError::require_absolute(to)?;
        platform::rename_noreplace(from, to)
    }

    fn lock_file(
        &self,
        path: &Path,
        timeout: Option<Duration>,
    ) -> HostResult<Box<dyn FileLockGuard>> {
        HostError::require_absolute(path)?;
        let file = io_at(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path),
            path,
        )?;
        match timeout {
            None => io_at(file.lock(), path)?,
            Some(limit) => {
                let deadline = Instant::now().checked_add(limit);
                loop {
                    match file.try_lock() {
                        Ok(()) => break,
                        Err(fs::TryLockError::Error(err)) => return io_at(Err(err), path),
                        Err(fs::TryLockError::WouldBlock) => {}
                    }
                    let now = Instant::now();
                    let remaining = match deadline {
                        Some(deadline) if now < deadline => deadline.duration_since(now),
                        Some(_) => {
                            return Err(HostError::timed_out(
                                "Timeout reached",
                                Some(path.to_path_buf()),
                            ));
                        }
                        None => LOCK_POLL_INTERVAL,
                    };
                    std::thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
                }
            }
        }
        Ok(Box::new(NativeFileLock {
            file,
            path: path.to_path_buf(),
        }))
    }

    fn copy_file(&self, from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()> {
        HostError::require_absolute(from)?;
        HostError::require_absolute(to)?;
        let mut src = io_at(platform::open_input(from), from)?;
        let metadata = io_at(src.metadata(), from)?;
        if !metadata.is_file() {
            return Err(SyntheticError::InvalidInput.at(Some(from)));
        }
        let mut dst = io_at(
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(to),
            to,
        )?;
        if io_at(platform::same_file(&src, &dst), to)? {
            return Err(SyntheticError::InvalidInput.at(Some(to)));
        }
        io_at(dst.set_len(0), to)?;
        io_at(io::copy(&mut src, &mut dst), to)?;
        if opts.preserve_permissions {
            io_at(dst.set_permissions(metadata.permissions()), to)?;
        }
        if opts.preserve_mtime {
            io_at(platform::preserve_mtime(&dst, &metadata), to)?;
        }
        Ok(())
    }

    fn symlink(&self, target: &Path, link: &Path) -> HostResult<()> {
        HostError::require_absolute(link)?;
        io_at(platform::symlink(target, link), link)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> HostResult<()> {
        HostError::require_absolute(src)?;
        HostError::require_absolute(dst)?;
        io_at(platform::hard_link(src, dst), dst)
    }

    fn read_link(&self, p: &Path) -> HostResult<PathBuf> {
        HostError::require_absolute(p)?;
        io_at(fs::read_link(p), p).map(platform::normalize_path)
    }

    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
        HostError::require_absolute(p)?;
        #[cfg(windows)]
        {
            use std::path::Component;

            // Resolve a symlink before applying its parent component.
            if p.components().any(|part| part == Component::ParentDir) {
                let mut resolved = PathBuf::new();
                for part in p.components() {
                    match part {
                        Component::ParentDir => {
                            let directory = io_at(fs::canonicalize(&resolved), p)?;
                            if !io_at(fs::metadata(&directory), p)?.is_dir() {
                                return Err(SyntheticError::NotADirectory.at(Some(p)));
                            }
                            resolved = directory;
                            resolved.pop();
                        }
                        Component::CurDir => {}
                        other => resolved.push(other.as_os_str()),
                    }
                }
                return io_at(fs::canonicalize(&resolved), p).map(platform::normalize_path);
            }
        }
        // macOS realpath can simplify ".." after an entry that is not a directory.
        io_at(fs::metadata(p), p)?;
        io_at(fs::canonicalize(p), p).map(platform::normalize_path)
    }

    fn set_permissions(&self, p: &Path, mode: u32) -> HostResult<()> {
        HostError::require_absolute(p)?;
        io_at(platform::set_permissions(p, mode), p)
    }

    fn set_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.set_entry_times(p, atime, mtime, Follow::Yes)
    }

    fn set_symlink_times(
        &self,
        p: &Path,
        atime: Option<FileTime>,
        mtime: Option<FileTime>,
    ) -> HostResult<()> {
        self.set_entry_times(p, atime, mtime, Follow::No)
    }

    #[cfg(windows)]
    fn path_on_disk(&self, p: &Path) -> PathBuf {
        platform::path_on_disk(p)
    }

    #[cfg(windows)]
    fn registry_host_view(&self) -> Option<crate::RegistryView> {
        Some(platform::registry::host_view(self))
    }

    #[cfg(windows)]
    fn registry_value(
        &self,
        root: crate::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: crate::RegistryView,
    ) -> HostResult<Option<BString>> {
        platform::registry::value(self, root, subkey, name, view)
    }

    #[cfg(windows)]
    fn registry_value_with_separator(
        &self,
        root: crate::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: crate::RegistryView,
        separator: Option<&[u8]>,
    ) -> HostResult<Option<BString>> {
        platform::registry::value_with_separator(self, root, subkey, name, view, separator)
    }

    #[cfg(windows)]
    fn registry_value_names(
        &self,
        root: crate::RegistryRoot,
        subkey: &[u8],
        view: crate::RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        platform::registry::value_names(self, root, subkey, view)
    }

    #[cfg(windows)]
    fn registry_subkeys(
        &self,
        root: crate::RegistryRoot,
        subkey: &[u8],
        view: crate::RegistryView,
    ) -> HostResult<Option<Vec<BString>>> {
        platform::registry::subkeys(self, root, subkey, view)
    }

    fn env_get(&self, key: &[u8]) -> Option<BString> {
        let guard = self.env.read().ok()?;
        guard.get(&env_key(key)).cloned()
    }

    fn env_set(&self, key: &[u8], value: Option<&[u8]>) {
        if let Ok(mut guard) = self.env.write() {
            self.env_epoch.fetch_add(1, Ordering::AcqRel);
            match value {
                Some(v) => {
                    guard.insert(env_key(key), BString::from(v));
                }
                None => {
                    guard.remove(&env_key(key));
                }
            }
        }
    }

    fn env_all(&self) -> Vec<(BString, BString)> {
        self.env
            .read()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    fn env_epoch(&self) -> Option<u64> {
        Some(self.env_epoch.load(Ordering::Acquire))
    }

    #[cfg(unix)]
    fn open_jobserver(&self, auth: &[u8]) -> Option<crate::JobServerPipe> {
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

        let is_fifo = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.file_type().is_fifo());
        let nonblocking = rustix::fs::OFlags::NONBLOCK.bits().cast_signed();
        let (reader, writer) = if let Some(name) = auth.strip_prefix(b"fifo:") {
            let path = self.initial_cwd.join(crate::path::to_native(name));
            if !is_fifo(&path) {
                return None;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(nonblocking)
                .open(path)
                .ok()?;
            let writer = file.try_clone().ok()?;
            (file, writer)
        } else {
            let (read, write) = std::str::from_utf8(auth).ok()?.split_once(',')?;
            let prefix = if cfg!(target_os = "linux") {
                "/proc/self/fd"
            } else {
                "/dev/fd"
            };
            let read = PathBuf::from(format!("{prefix}/{}", read.parse::<u32>().ok()?));
            let write = PathBuf::from(format!("{prefix}/{}", write.parse::<u32>().ok()?));
            if !is_fifo(&read) || !is_fifo(&write) {
                return None;
            }
            let reader = OpenOptions::new()
                .read(true)
                .custom_flags(nonblocking)
                .open(read)
                .ok()?;
            let writer = OpenOptions::new()
                .write(true)
                .custom_flags(nonblocking)
                .open(write)
                .ok()?;
            (reader, writer)
        };
        let read_meta = reader.metadata().ok()?;
        let write_meta = writer.metadata().ok()?;
        if !read_meta.file_type().is_fifo() || !write_meta.file_type().is_fifo() {
            return None;
        }
        Some(crate::JobServerPipe {
            reader: Box::new(reader),
            writer: Box::new(writer),
        })
    }

    fn run(
        &self,
        req: &RunRequest,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        validate_run(req, HostError::require_absolute)?;
        process::run_pipeline(req, None, usize::MAX, on_output, None, None)
            .map(|result| result.output)
    }

    fn run_with_timeout_signal(
        &self,
        req: &RunRequest,
        timeout: GracefulTimeout,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        validate_run(req, HostError::require_absolute)?;
        process::run_pipeline(req, Some(timeout), usize::MAX, on_output, None, None)
            .map(|result| result.output)
    }

    fn run_controlled(
        &self,
        req: &RunRequest,
        graceful: Option<GracefulTimeout>,
        hard_limit: Option<Duration>,
        update: &mut crate::DeadlineUpdate<'_>,
    ) -> HostResult<crate::ControlledOutput> {
        validate_run(req, HostError::require_absolute)?;
        process::run_pipeline(
            req,
            graceful,
            usize::MAX,
            &mut |_, _| {},
            hard_limit,
            Some(update),
        )
    }

    fn run_bounded(&self, req: &RunRequest, limit: usize) -> HostResult<RunOutput> {
        self.run_bounded_streaming(req, limit, &mut |_, _| {})
    }

    #[cfg(windows)]
    fn run_windows_raw_bounded(
        &self,
        req: &RunRequest,
        raw_args: &[u8],
        limit: usize,
    ) -> HostResult<RunOutput> {
        validate_run(req, HostError::require_absolute)?;
        process::run_pipeline_raw(req, raw_args, limit)
    }

    fn run_bounded_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        validate_run(req, HostError::require_absolute)?;
        process::run_pipeline(req, None, limit, on_output, None, None).map(|result| result.output)
    }

    fn run_bounded_confined_streaming(
        &self,
        req: &RunRequest,
        limit: usize,
        _scope: WriteScope<'_>,
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> HostResult<RunOutput> {
        self.run_bounded_streaming(req, limit, on_output)
    }

    fn write_out(&self, stream: Stream, bytes: &[u8]) {
        match stream {
            Stream::Stdout => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            Stream::Stderr => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(bytes);
                let _ = err.flush();
            }
        }
    }

    fn read_stdin(&self, limit: u64) -> HostResult<Vec<u8>> {
        let mut buf = Vec::new();
        std::io::stdin()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| HostError::from_io(e, None))?;
        Ok(buf)
    }

    fn is_terminal(&self, stream: Stream) -> bool {
        match stream {
            Stream::Stdout => std::io::stdout().is_terminal(),
            Stream::Stderr => std::io::stderr().is_terminal(),
        }
    }

    fn terminal_width(&self, stream: Stream) -> Option<usize> {
        #[cfg(unix)]
        {
            let size = match stream {
                Stream::Stdout => rustix::termios::tcgetwinsize(std::io::stdout()).ok(),
                Stream::Stderr => rustix::termios::tcgetwinsize(std::io::stderr()).ok(),
            }?;
            let cols = usize::from(size.ws_col);
            (cols > 0).then_some(cols)
        }
        #[cfg(not(unix))]
        {
            let _ = stream;
            None
        }
    }

    fn now(&self) -> FileTime {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => FileTime {
                secs: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                nanos: d.subsec_nanos(),
            },
            Err(_) => FileTime::default(),
        }
    }

    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn time_zone(&self) -> TimeZone {
        TimeZone::system()
    }

    fn current_exe(&self) -> HostResult<PathBuf> {
        std::env::current_exe().map_err(|e| HostError::from_io(e, None))
    }

    fn initial_cwd(&self) -> PathBuf {
        self.initial_cwd.clone()
    }

    fn system(&self) -> SystemInfo {
        let mut system = platform::system();
        system.cpu_count = std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(1))
            .unwrap_or(1);
        system.pid = std::process::id();
        system
    }

    fn effective_uid(&self) -> Option<u32> {
        platform::effective_uid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn directory_acl_can_grant_file_creation_when_write_access_fails() -> HostResult<()> {
        use crate::{CommandSpec, Input, Output, ProcessResult};

        let host = NativeHost::new()?;
        if host.effective_uid() == Some(0) {
            return Ok(());
        }
        let temp = tempfile::tempdir().map_err(|err| HostError::from_io(err, None))?;
        let dir = temp.path().join("include");
        host.create_dir_all(&dir)?;
        host.set_permissions(&dir, 0o555)?;
        assert!(host.write_access_denied(&dir));
        let output = host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: "/bin/chmod".into(),
                    args: vec![
                        "+a".into(),
                        "everyone allow add_file".into(),
                        crate::path::from_native(&dir),
                    ],
                }],
                cwd: temp.path().into(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(5)),
                tee: false,
                default_error_mode: false,
            },
            4096,
        )?;
        assert_eq!(output.results, [ProcessResult::Exited(0)], "{output:?}");
        let denied = host.write_access_denied(&dir);
        let created = host.write(&dir.join("new.h"), b"\n", WriteMode::CreateNew);
        host.set_permissions(&dir, 0o755)?;
        created?;
        assert!(!denied);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_operations_reject_a_fifo_without_waiting_for_a_peer() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("fifo");
        create_fifo(&fifo)?;
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || -> HostResult<()> {
            let host = NativeHost::new()?;
            assert!(NativeHost::open_regular_output(&fifo).is_err());
            assert!(host.read_regular(&fifo, 64).is_err());
            assert!(
                host.write(&fifo, b"write", WriteMode::TruncateRegular)
                    .is_err()
            );
            assert!(
                host.write(&fifo, b"write", WriteMode::AppendRegular)
                    .is_err()
            );
            let _ = send.send(());
            Ok(())
        });
        receive
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        worker
            .join()
            .map_err(|_| io::Error::other("The FIFO check failed."))?
            .map_err(io::Error::other)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn process_deadlines_allow_dev_null_and_reject_a_writerless_fifo() -> io::Result<()> {
        use crate::{CommandSpec, Input, Output, ProcessResult};

        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("fifo");
        create_fifo(&fifo)?;
        let limit = Some(Duration::from_secs(1));
        for (timeout, hard_limit) in [(limit, None), (None, limit)] {
            for (input, is_fifo) in [(PathBuf::from("/dev/null"), false), (fifo.clone(), true)] {
                let req = RunRequest {
                    pipeline: vec![CommandSpec {
                        program: "/bin/cat".into(),
                        args: Vec::new(),
                    }],
                    cwd: dir.path().to_path_buf(),
                    env: Vec::new(),
                    stdin: Input::File(input.clone()),
                    stdout: Output::Capture,
                    stderr: Output::Capture,
                    timeout,
                    tee: false,
                    default_error_mode: false,
                };
                let host = NativeHost::new().map_err(io::Error::other)?;
                let (send, receive) = std::sync::mpsc::channel();
                let worker = std::thread::spawn(move || {
                    let result = host.run_controlled(&req, None, hard_limit, &mut |_, _| None);
                    let _ = send.send(result);
                });
                let result = receive
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                worker
                    .join()
                    .map_err(|_| io::Error::other("The process input check failed."))?;
                if is_fifo {
                    let error = result.expect_err("The process must reject a FIFO as input.");
                    assert_eq!(error.kind, ErrorKind::InvalidInput);
                    assert_eq!(error.path, Some(input));
                } else {
                    let output = result.map_err(io::Error::other)?.output;
                    assert_eq!(output.results, [ProcessResult::Exited(0)]);
                    assert!(output.stdout.is_empty());
                }
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn jobserver_opens_a_fifo_and_rejects_other_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("make fifo");
        create_fifo(&fifo)?;
        let host = NativeHost::new().map_err(io::Error::other)?;
        let auth = |path: &Path| [b"fifo:".as_slice(), &crate::path::from_native(path)].concat();
        let mut pipe = host
            .open_jobserver(&auth(&fifo))
            .ok_or_else(|| io::Error::other("Cannot open test FIFO"))?;
        pipe.writer.write_all(b"+")?;
        let mut byte = [0];
        pipe.reader.read_exact(&mut byte)?;
        assert_eq!(byte, *b"+");
        let file = dir.path().join("file");
        fs::write(&file, b"file")?;
        assert!(host.open_jobserver(&auth(&file)).is_none());
        assert!(host.open_jobserver(b"2147483647,2147483646").is_none());
        Ok(())
    }

    #[cfg(unix)]
    fn create_fifo(fifo: &Path) -> io::Result<()> {
        if !std::process::Command::new("mkfifo")
            .arg(fifo)
            .status()?
            .success()
        {
            return Err(io::Error::other("Cannot create test FIFO"));
        }
        Ok(())
    }

    #[test]
    fn sets_link_times_without_changing_the_target() -> HostResult<()> {
        #[cfg(windows)]
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

        let dir = tempfile::tempdir().map_err(|err| HostError::from_io(err, None))?;
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        let host = NativeHost::new()?;
        host.write(&target, b"file", WriteMode::CreateNew)?;
        match host.symlink(&target, &link) {
            #[cfg(windows)]
            Err(err) if err.errno == Some(ERROR_PRIVILEGE_NOT_HELD) => return Ok(()),
            result => result?,
        }
        let target_before = host.metadata(&target, Follow::No)?;
        let link_before = host.metadata(&link, Follow::No)?;

        let mtime = FileTime {
            secs: 1_700_000_000,
            nanos: 0,
        };
        host.set_symlink_times(&link, None, Some(mtime))?;
        let updated = host.metadata(&link, Follow::No)?;
        assert_eq!(updated.mtime, mtime);
        assert_eq!(updated.atime, link_before.atime);
        assert_eq!(host.metadata(&target, Follow::No)?, target_before);

        host.remove_file(&target)?;
        host.set_symlink_times(&link, Some(mtime), None)?;
        assert_eq!(host.metadata(&link, Follow::No)?.atime, mtime);
        assert_eq!(host.metadata(&link, Follow::No)?.mtime, mtime);
        Ok(())
    }

    #[test]
    fn hard_link_rename_preserves_an_existing_destination() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("wefti-link-rename-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let result = (|| -> io::Result<()> {
            let from = dir.join("from");
            let to = dir.join("to");
            fs::write(&from, b"source")?;
            fs::write(&to, b"destination")?;
            let result = rename_noreplace_with_link(&from, &to);
            assert!(matches!(result, Err(err) if err.kind == ErrorKind::AlreadyExists));
            assert_eq!(fs::read(&from)?, b"source");
            assert_eq!(fs::read(&to)?, b"destination");

            fs::remove_file(&to)?;
            assert!(rename_noreplace_with_link(&from, &to).is_ok());
            assert!(!from.exists());
            assert_eq!(fs::read(&to)?, b"source");
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&dir);
        result.and(cleanup)
    }

    #[test]
    fn creates_missing_parents_for_a_path_that_ends_in_a_dot() -> HostResult<()> {
        let dir = tempfile::tempdir().map_err(|err| HostError::from_io(err, None))?;
        let host = NativeHost::new()?;
        let target = dir.path().join("prefix").join("nested").join(".");
        host.create_dir_all(&target)?;
        let created = host.metadata(&dir.path().join("prefix").join("nested"), Follow::No)?;
        assert_eq!(created.kind, FileKind::Dir);
        Ok(())
    }

    #[test]
    fn read_dir_bounded_stops_at_limit_and_reports_truncation() -> HostResult<()> {
        let dir = tempfile::tempdir().map_err(|err| HostError::from_io(err, None))?;
        let host = NativeHost::new()?;
        for i in 0..5 {
            host.write(
                &dir.path().join(format!("file_{i}.txt")),
                b"x",
                WriteMode::CreateNew,
            )?;
        }

        let (zero, trunc_zero) = host.read_dir_bounded(dir.path(), 0)?;
        assert!(zero.is_empty());
        assert!(trunc_zero);

        let (subset, trunc_sub) = host.read_dir_bounded(dir.path(), 3)?;
        assert_eq!(subset.len(), 3);
        assert!(trunc_sub);

        let (exact, trunc_exact) = host.read_dir_bounded(dir.path(), 5)?;
        assert_eq!(exact.len(), 5);
        assert!(!trunc_exact);

        let (more, trunc_more) = host.read_dir_bounded(dir.path(), 10)?;
        assert_eq!(more.len(), 5);
        assert!(!trunc_more);
        Ok(())
    }
}

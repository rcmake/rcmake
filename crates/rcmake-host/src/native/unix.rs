use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rcmake_base::BString;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use rustix::io::Errno;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use super::rename_noreplace_with_link;
use super::{file_kind, io_at};
use crate::error::HostResult;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::error::{HostError, from_errno};
use crate::{FileTime, Follow, Metadata, SystemInfo};

pub(super) use super::cwd::logical_cwd;
pub(super) use std::os::unix::fs::symlink;

#[cfg(target_os = "macos")]
pub(super) fn acl_is_empty(path: &Path) -> bool {
    use std::os::fd::AsFd;

    use rustix::fs::{Mode, OFlags, open};

    // WRITE_OK can fail on macOS when an ACL grants a specific write action.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    open(path, flags, Mode::empty()).is_ok_and(|directory| {
        calcifer_macos_acl::read_acl(directory.as_fd()).is_ok_and(|acl| acl.is_empty())
    })
}

pub(super) fn metadata(p: &Path, follow: Follow) -> HostResult<Metadata> {
    let m = io_at(
        match follow {
            Follow::Yes => fs::metadata(p),
            Follow::No => fs::symlink_metadata(p),
        },
        p,
    )?;
    Ok(from_std(&m))
}

/// Convert standard metadata, for example of an open file.
pub(super) fn from_std(m: &fs::Metadata) -> Metadata {
    Metadata {
        kind: file_kind(m.file_type()),
        len: m.len(),
        mode: m.mode() & 0o7777,
        mtime: FileTime {
            secs: m.mtime(),
            nanos: u32::try_from(m.mtime_nsec()).unwrap_or_default(),
        },
        ctime: u32::try_from(m.ctime_nsec())
            .ok()
            .filter(|&nanos| nanos < 1_000_000_000)
            .map(|nanos| FileTime {
                secs: m.ctime(),
                nanos,
            }),
        atime: FileTime {
            secs: m.atime(),
            nanos: u32::try_from(m.atime_nsec()).unwrap_or_default(),
        },
        dev: m.dev(),
        ino: m.ino(),
        nlink: m.nlink(),
        owner: Some(m.uid()),
    }
}

pub(super) fn open_input(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub(super) fn no_follow_regular(options: &mut OpenOptions) {
    use rustix::fs::OFlags;
    options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed());
}

pub(super) fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

pub(super) fn remove_file(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

pub(super) fn remove_dir_all(path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)
}

pub(super) fn same_file(a: &File, b: &File) -> io::Result<bool> {
    let a = a.metadata()?;
    let b = b.metadata()?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

pub(super) fn preserve_mtime(dst: &File, metadata: &fs::Metadata) -> io::Result<()> {
    rustix::fs::futimens(
        dst,
        &Timestamps {
            last_access: timestamp(None),
            last_modification: Timespec {
                tv_sec: metadata.mtime(),
                tv_nsec: metadata.mtime_nsec(),
            },
        },
    )
    .map_err(Into::into)
}

pub(super) fn hard_link(src: &Path, dst: &Path) -> io::Result<()> {
    rustix::fs::linkat(CWD, src, CWD, dst, AtFlags::empty()).map_err(Into::into)
}

pub(super) fn set_permissions(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
}

/// Set each supplied timestamp using the requested link behavior.
pub(super) fn set_times(
    p: &Path,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow: Follow,
) -> io::Result<()> {
    let flags = match follow {
        Follow::Yes => AtFlags::empty(),
        Follow::No => AtFlags::SYMLINK_NOFOLLOW,
    };
    rustix::fs::utimensat(
        CWD,
        p,
        &Timestamps {
            last_access: timestamp(atime),
            last_modification: timestamp(mtime),
        },
        flags,
    )
    .map_err(Into::into)
}

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    // The umask can only remove mode bits, so the new directory is never wider than `0o700`.
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub(super) fn effective_uid() -> Option<u32> {
    Some(rustix::process::geteuid().as_raw())
}

pub(super) fn system() -> SystemInfo {
    let u = rustix::system::uname();
    SystemInfo {
        sysname: BString::from(u.sysname().to_bytes()),
        release: BString::from(u.release().to_bytes()),
        version: BString::from(u.version().to_bytes()),
        machine: BString::from(u.machine().to_bytes()),
        hostname: BString::from(u.nodename().to_bytes()),
        cpu_count: 0,
        physical_cpu_count: 0,
        total_memory: 0,
        pid: 0,
    }
}

fn timestamp(time: Option<FileTime>) -> Timespec {
    match time {
        Some(time) => Timespec {
            tv_sec: time.secs,
            tv_nsec: time.nanos.into(),
        },
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
    }
}

pub(super) fn normalize_path(path: PathBuf) -> PathBuf {
    path
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn rename_noreplace(from: &Path, to: &Path) -> HostResult<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(errno)
            if errno == Errno::NOSYS || errno == Errno::NOTSUP || errno == Errno::OPNOTSUPP =>
        {
            Err(HostError::unsupported(
                "atomic no-replace rename is not supported on this filesystem",
            ))
        }
        Err(errno) if errno == Errno::EXIST => Err(from_errno(errno, Some(to))),
        Err(errno) => Err(from_errno(errno, Some(from))),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn rename_noreplace(from: &Path, to: &Path) -> HostResult<()> {
    rename_noreplace_with_link(from, to)
}

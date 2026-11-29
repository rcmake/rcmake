//! Run Windows build commands and prepare their side output paths.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rcmake_base::{
    BString, ByteSlice,
    shell::{quote, windows_argument},
};
use rcmake_host::{CommandSpec, FileKind, Follow, Host, HostError, WriteMode, path};
use rcmake_resolve::{Invocation, lower::windows_arguments};

use crate::create_dir_cached;

mod batch;
mod inline;

pub(super) fn absolute(base: &Path, value: &[u8]) -> PathBuf {
    // PureHost accepts drive and UNC paths on all platforms.
    let value = value.replace(b"\\", b"/");
    if value.starts_with(b"//")
        || matches!(value.as_slice(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
    {
        path::to_native(&value)
    } else {
        base.join(path::to_native(&value))
    }
}

pub(super) fn prepare_outputs(
    host: &dyn Host,
    cwd: &Path,
    args: &[BString],
    created_dirs: &mut HashSet<PathBuf>,
) -> Result<(), HostError> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(option) = arg.strip_prefix(b"/").or_else(|| arg.strip_prefix(b"-")) else {
            continue;
        };
        let upper = option.to_ascii_uppercase();
        let value = if upper.starts_with(b"PDB:") {
            option.get(4..).unwrap_or_default()
        } else if upper.starts_with(b"IMPLIB:") {
            option.get(7..).unwrap_or_default()
        } else if let Some(value) = option.strip_prefix(b"Fd") {
            if value.is_empty() {
                args.next().map_or(b"".as_slice(), |arg| arg.as_slice())
            } else {
                value
            }
        } else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let path = absolute(cwd, value);
        if value.ends_with(b"/") || value.ends_with(b"\\") {
            create_dir_cached(host, &path, created_dirs)?;
        } else if let Some(parent) = path.parent() {
            create_dir_cached(host, parent, created_dirs)?;
        }
    }
    Ok(())
}

/// Files that one build command uses and that go away after it runs.
///
/// The files are removed when the value drops, also when an error or a panic
/// stops the command early. [`TempFiles::remove`] removes them and reports
/// the first error.
pub(super) struct TempFiles<'a> {
    host: &'a dyn Host,
    cwd: PathBuf,
    files: Vec<TempFile>,
}

enum TempFile {
    Unique(PathBuf),
    NamedInline(PathBuf),
}

impl<'a> TempFiles<'a> {
    fn new(host: &'a dyn Host, cwd: &Path) -> Self {
        Self {
            host,
            cwd: cwd.to_path_buf(),
            files: Vec::new(),
        }
    }

    /// Remove the files now. Return the first error.
    pub(super) fn remove(mut self) -> Result<(), HostError> {
        std::mem::take(&mut self.files)
            .iter()
            .map(|file| remove_written(self.host, &self.cwd, file))
            .fold(Ok(()), Result::and)
    }
}

impl Drop for TempFiles<'_> {
    fn drop(&mut self) {
        for file in &self.files {
            // An earlier error or panic explains the failure. A file left
            // behind does not.
            let _ = remove_written(self.host, &self.cwd, file);
        }
    }
}

/// Remove a file that the executor wrote. Leave the entry when the command
/// replaced it with a link, a directory, or another special file.
fn remove_written(host: &dyn Host, cwd: &Path, file: &TempFile) -> Result<(), HostError> {
    let file = match file {
        TempFile::Unique(file) => file,
        TempFile::NamedInline(file) => {
            check_inline_parents(host, cwd, file)?;
            file
        }
    };
    match host.metadata_fresh(file, Follow::No) {
        Ok(entry) if entry.kind == FileKind::File => match host.remove_file(file) {
            Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
            result => result,
        },
        Ok(_) => Ok(()),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn check_inline_parents(host: &dyn Host, cwd: &Path, file: &Path) -> Result<(), HostError> {
    // Trust the working directory as given. Check all parents if `..` goes above it.
    let in_cwd = file.strip_prefix(cwd).is_ok_and(|relative| {
        relative
            .components()
            .try_fold(0usize, |depth, component| match component {
                Component::Normal(_) => Some(depth + 1),
                Component::ParentDir => depth.checked_sub(1),
                _ => Some(depth),
            })
            .is_some()
    });
    let parents: Vec<_> = file
        .ancestors()
        .skip(1)
        .take_while(|parent| !in_cwd || *parent != cwd)
        .filter(|parent| {
            parent
                .parent()
                .is_some_and(|path| !path.as_os_str().is_empty())
        })
        .collect();
    for parent in parents.into_iter().rev() {
        let error = match host.metadata_fresh(parent, Follow::No) {
            Ok(entry) if entry.kind == FileKind::Dir => continue,
            Ok(entry) if entry.kind == FileKind::Symlink => std::io::Error::new(
                ErrorKind::InvalidInput,
                "A named inline file cannot have a symbolic link in its parent path.",
            ),
            Ok(_) => ErrorKind::NotADirectory.into(),
            Err(error) if error.kind == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        return Err(HostError::from_io(error, Some(parent.to_path_buf())));
    }
    Ok(())
}

/// Write the batch script of `command`, and the NMake inline files that it
/// uses, to `cwd`.
///
/// Return the `cmd.exe` command and the files to remove after it runs. The
/// result does not include the inline files that a `<<KEEP` marker keeps.
pub(super) fn shell_command<'a>(
    host: &'a dyn Host,
    cwd: &Path,
    base_env: &[(BString, BString)],
    command: BatchRule<'_>,
    created_dirs: &mut HashSet<PathBuf>,
) -> Result<(CommandSpec, TempFiles<'a>), HostError> {
    let mut files = TempFiles::new(host, cwd);
    let command = write_command(host, cwd, base_env, command, created_dirs, &mut files)?;
    Ok((command, files))
}

fn write_command(
    host: &dyn Host,
    cwd: &Path,
    base_env: &[(BString, BString)],
    command: BatchRule<'_>,
    created_dirs: &mut HashSet<PathBuf>,
    files: &mut TempFiles<'_>,
) -> Result<CommandSpec, HostError> {
    let (rule, lowered) = match command {
        BatchRule::Native(rule) => {
            if rule.contains(&0) {
                return Err(HostError::unsupported(
                    "The Windows build rule contains a null byte.",
                ));
            }
            (rule, false)
        }
        BatchRule::Lowered(rule) => (rule, true),
    };
    let substituted;
    let rule = match inline::pieces(rule) {
        Some(pieces) => {
            substituted = with_inline_files(host, cwd, &pieces, lowered, created_dirs, files)?;
            substituted.as_slice()
        }
        None => rule,
    };
    // cmd.exe uses its own parser for /C. Put the script in a file so that the
    // native process adapter only needs to pass simple arguments.
    let mut contents = Vec::from(b"@echo off\r\n".as_slice());
    if lowered {
        contents.extend(batch::render(rule, |args| {
            prepare_outputs(host, cwd, args, created_dirs)
        })?);
    } else {
        contents.extend_from_slice(rule);
    }
    contents.extend_from_slice(b"\r\n");
    let program = base_env
        .iter()
        .find_map(|(name, value)| {
            (name.eq_ignore_ascii_case(b"COMSPEC") && !value.is_empty()).then(|| value.clone())
        })
        .unwrap_or_else(|| "cmd.exe".into());
    let (file, name) = create_unique(host, cwd, "cmd", &contents)?;
    files.files.push(TempFile::Unique(file));
    let args = vec![
        "/D".into(),
        "/V:OFF".into(),
        "/C".into(),
        format!(".\\{name}").into(),
    ];
    Ok(CommandSpec { program, args })
}

/// Write each inline file block of a rule to a response file, as `nmake`
/// does, and return the rule with the file paths in place of the blocks.
///
/// A block with a file name writes that file in `cwd` and puts the name as
/// written in the rule. A block without a name gets a unique file.
fn with_inline_files(
    host: &dyn Host,
    cwd: &Path,
    pieces: &[inline::Piece<'_>],
    lowered: bool,
    created_dirs: &mut HashSet<PathBuf>,
    files: &mut TempFiles<'_>,
) -> Result<Vec<u8>, HostError> {
    let mut rule = Vec::new();
    for piece in pieces {
        match piece {
            inline::Piece::Text(text) => rule.extend_from_slice(text),
            inline::Piece::Body(block) => {
                let contents = if lowered {
                    let words = inline::posix_words(block.body);
                    prepare_outputs(host, cwd, &words, created_dirs)?;
                    inline::response_file(&words)
                } else {
                    let words = windows_arguments(block.body);
                    prepare_outputs(host, cwd, &words, created_dirs)?;
                    [block.body, b"\r\n".as_slice()].concat()
                };
                let (file, spelling) = if let Some(name) = block.name {
                    let file = absolute(cwd, name);
                    check_inline_parents(host, cwd, &file)?;
                    host.write(&file, &contents, WriteMode::TruncateRegular)?;
                    (TempFile::NamedInline(file), BString::from(name))
                } else {
                    let (file, _) = create_unique(host, cwd, "rsp", &contents)?;
                    let spelling = path::from_native_cmake(&file);
                    (TempFile::Unique(file), spelling)
                };
                if !block.keep {
                    files.files.push(file);
                }
                if lowered {
                    rule.extend_from_slice(&quote(&spelling));
                } else {
                    windows_argument(&spelling, &mut rule, false);
                }
            }
        }
    }
    Ok(rule)
}

/// Create a new file in `cwd` with a name that no other build step uses.
fn create_unique(
    host: &dyn Host,
    cwd: &Path,
    extension: &str,
    contents: &[u8],
) -> Result<(PathBuf, String), HostError> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let pid = host.system().pid;
    for _ in 0..64 {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!("rcmake-build-{pid}-{sequence}.{extension}");
        let file = cwd.join(&name);
        match host.write(&file, contents, WriteMode::CreateNew) {
            Ok(()) => return Ok((file, name)),
            Err(error) if error.kind == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(HostError::unsupported(
        "Cannot reserve a file for the Windows build command.",
    ))
}

pub(super) enum BatchRule<'a> {
    Native(&'a [u8]),
    Lowered(&'a [u8]),
}

pub(super) fn batch_rule(invocation: &Invocation) -> Option<(&[BString], BatchRule<'_>)> {
    match invocation.argv.as_slice() {
        [] => Some((&[], BatchRule::Native(&invocation.shell))),
        [launcher @ .., program, option, command]
            if program == b"sh"
                && option == b"-c"
                && (invocation.shell == *command
                    || (!launcher.is_empty()
                        && (invocation.shell.ends_with(command)
                            || invocation.shell.ends_with(&quote(command))))) =>
        {
            Some((launcher, BatchRule::Lowered(command)))
        }
        _ => None,
    }
}

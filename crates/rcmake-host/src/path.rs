//! Byte-preserving conversions between CMake byte paths and native [`Path`]/[`PathBuf`].

use std::path::{Path, PathBuf};

use rcmake_base::BString;

/// Convert CMake byte path to a native [`PathBuf`] without requiring UTF-8 on Unix.
#[must_use]
pub fn to_native(p: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(p))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(p).into_owned())
    }
}

/// Convert a native [`Path`] to a CMake [`BString`] without losing non-UTF-8 bytes on Unix.
#[must_use]
pub fn from_native(p: &Path) -> BString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        BString::from(p.as_os_str().as_bytes())
    }
    #[cfg(not(unix))]
    {
        BString::from(p.to_string_lossy().as_bytes())
    }
}

/// Convert a native path to the forward-slash spelling used by CMake.
#[must_use]
pub fn from_native_cmake(p: &Path) -> BString {
    rcmake_base::path_lex::cmake_style(&from_native(p))
}

pub(crate) fn directory_removal_path(
    p: &Path,
    require_absolute: fn(&Path) -> crate::HostResult<()>,
    windows_separators: bool,
) -> crate::HostResult<PathBuf> {
    use crate::error::SyntheticError;

    require_absolute(p)?;
    let bytes = from_native(p);
    let bytes = bytes.as_slice();
    let separator = |byte: &u8| *byte == b'/' || (windows_separators && *byte == b'\\');
    if p.parent().is_none() {
        return Err(SyntheticError::ResourceBusy.at(Some(p)));
    }
    let end = bytes
        .iter()
        .rposition(|byte| !separator(byte))
        .map(|index| index + 1)
        .ok_or_else(|| SyntheticError::ResourceBusy.at(Some(p)))?;
    let trimmed = bytes.get(..end).unwrap_or_default();
    if matches!(trimmed.rsplit(separator).next(), Some(b"." | b"..")) {
        return Err(SyntheticError::InvalidInput.at(Some(p)));
    }
    Ok(to_native(trimmed))
}

/// Find an executable in an absolute directory from the host's PATH.
#[must_use]
pub fn executable_on_absolute_path(host: &dyn crate::Host, name: &str) -> Option<PathBuf> {
    let mut components = Path::new(name).components();
    if !matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) {
        return None;
    }
    #[cfg(any(unix, windows))]
    const EXE_SUFFIX: &str = std::env::consts::EXE_SUFFIX;
    #[cfg(not(any(unix, windows)))]
    const EXE_SUFFIX: &str = "";

    let name = format!("{name}{EXE_SUFFIX}");
    let value = host.env_get(b"PATH")?;
    #[cfg(any(unix, windows))]
    let native_value = to_native(&value);
    #[cfg(any(unix, windows))]
    let directories = std::env::split_paths(&native_value);
    #[cfg(not(any(unix, windows)))]
    let directories = value.split(|&byte| byte == b':').map(to_native);

    directories
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&name))
        .find(|file| {
            host.metadata(file, crate::Follow::Yes).is_ok_and(|meta| {
                meta.kind == crate::FileKind::File && (cfg!(windows) || meta.mode & 0o111 != 0)
            })
        })
}

/// Hash a regular file with bounded reads.
pub fn hash_file(
    host: &dyn crate::Host,
    file: &Path,
    algorithm: rcmake_base::hash::HashAlgo,
) -> crate::HostResult<String> {
    let metadata = host.metadata(file, crate::Follow::Yes)?;
    if metadata.kind != crate::FileKind::File {
        return Err(crate::HostError::unsupported(
            "The path is not a regular file.",
        ));
    }
    let mut hash = algorithm.hasher();
    host.read_chunks(file, &mut |chunk| hash.update(chunk))?;
    Ok(hash.finish_hex())
}

/// Recover the on-disk spelling (case) of an absolute path without dereferencing symlinks.
#[must_use]
pub fn path_on_disk(host: &dyn crate::Host, path: &Path) -> PathBuf {
    path_on_disk_with(path, |dir| host.read_dir(dir))
}

/// Return the Windows program spelling that the native spawner passes to Rust.
///
/// Resolve paths with a directory against `cwd`. Give an existing file without
/// an extension a trailing dot. Rust then checks `tool..exe` instead of
/// `tool.exe`, and Windows removes the trailing dot when it opens `tool.`.
pub fn windows_exact_program(
    cwd: &Path,
    program: &[u8],
    is_file: impl FnOnce(&Path) -> bool,
) -> PathBuf {
    let native = to_native(program);
    let Some(name) = program
        .iter()
        .rposition(|&byte| matches!(byte, b'/' | b'\\'))
        .and_then(|separator| program.get(separator + 1..))
    else {
        return native;
    };
    let path = cwd.join(native);
    if !name.is_empty() && !name.contains(&b'.') && is_file(&path) {
        let mut marked = path.into_os_string();
        marked.push(".");
        return marked.into();
    }
    path
}

/// Split a backslash-form (`\\server\share\...`) or slash-form (`//server/share/...`)
/// UNC prefix into `(root_prefix, trailing_bytes, component_separator)`.
fn split_unc_root(raw: &[u8]) -> Option<(BString, &[u8], u8)> {
    let (prefix, tail, sep_out) = if let Some(tail) = raw.strip_prefix(b"\\\\") {
        (b"\\\\".as_slice(), tail, b'\\')
    } else {
        let tail = raw.strip_prefix(b"//")?;
        (b"//".as_slice(), tail, b'/')
    };
    let sep_pos = tail.iter().position(|&b| b == b'/' || b == b'\\')?;
    let server = tail.get(..sep_pos)?;
    if server.is_empty() {
        return None;
    }
    let after_server = tail.get(sep_pos + 1..)?;
    let (share, rest) = match after_server.iter().position(|&b| b == b'/' || b == b'\\') {
        Some(pos) => (
            after_server.get(..pos)?,
            after_server.get(pos + 1..).unwrap_or_default(),
        ),
        None => (after_server, b"".as_slice()),
    };
    if share.is_empty() {
        return None;
    }
    let mut root = Vec::with_capacity(prefix.len() + server.len() + 1 + share.len());
    root.extend_from_slice(prefix);
    root.extend_from_slice(server);
    root.push(sep_out);
    root.extend_from_slice(share);
    Some((BString::from(root), rest, sep_out))
}

/// Recover the on-disk spelling (case) of `path` using `read_dir` for directory lookups.
///
/// Handles POSIX root paths (`/a/b`), Windows drive-letter paths (`c:/a/b` or `c:\a\b`),
/// and both backslash-form (`\\server\share\...`) and slash-form (`//server/share/...`) UNC
/// paths. Uppercases ASCII Windows drive letters (`c:` -> `C:`) and matches each normal
/// component against directory entries (exact match first, then ASCII case-insensitive match,
/// falling back to Unicode `to_lowercase()` folding for non-ASCII filenames).
#[must_use]
pub fn path_on_disk_with<F>(path: &Path, read_dir: F) -> PathBuf
where
    F: FnMut(&Path) -> crate::HostResult<Vec<crate::DirEntry>>,
{
    path_on_disk_with_fallback(path, read_dir, |_, _, _| None)
}

/// Recover the on-disk spelling of `path` as [`path_on_disk_with`] does, and ask `fallback`
/// for the name of a component that no entry of its directory matches by name.
///
/// `fallback` receives the directory, the component, and the directory entries. Windows
/// uses it to expand an 8.3 short name such as `PROGRA~1` (see `same_file_entry`).
/// A component that `fallback` also cannot name stays as written.
pub(crate) fn path_on_disk_with_fallback<F, G>(
    path: &Path,
    mut read_dir: F,
    mut fallback: G,
) -> PathBuf
where
    F: FnMut(&Path) -> crate::HostResult<Vec<crate::DirEntry>>,
    G: FnMut(&Path, &[u8], &[crate::DirEntry]) -> Option<BString>,
{
    let raw = from_native(path);
    let raw = raw.as_slice();
    let (mut current, rest, sep_out) = if let Some(unc) = split_unc_root(raw) {
        unc
    } else {
        match raw {
            [drive, b':', b'/' | b'\\', tail @ ..] if drive.is_ascii_alphabetic() => {
                let root = [drive.to_ascii_uppercase(), b':', b'/'];
                (BString::from(root.as_slice()), tail, b'/')
            }
            [b'/', tail @ ..] => (BString::from("/"), tail, b'/'),
            _ => return path.to_path_buf(),
        }
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in rest
        .split(|&byte| byte == b'/' || byte == b'\\')
        .filter(|part| !part.is_empty())
    {
        match part {
            b"." => {}
            b".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    for part in parts {
        let dir_path = to_native(&current);
        let matched = read_dir(&dir_path).ok().and_then(|entries| {
            let mut folded = None;
            let mut part_lower: Option<Option<String>> = None;
            for entry in &entries {
                if entry.name.as_slice() == part {
                    return Some(entry.name.clone());
                }
                if folded.is_none() {
                    if entry.name.eq_ignore_ascii_case(part) {
                        folded = Some(entry.name.clone());
                    } else if (!part.is_ascii() || !entry.name.is_ascii())
                        && let Some(lower) = part_lower
                            .get_or_insert_with(|| {
                                std::str::from_utf8(part).ok().map(str::to_lowercase)
                            })
                            .as_deref()
                        && std::str::from_utf8(entry.name.as_slice())
                            .is_ok_and(|name| name.to_lowercase() == lower)
                    {
                        folded = Some(entry.name.clone());
                    }
                }
            }
            folded.or_else(|| fallback(&dir_path, part, &entries))
        });
        if !current.ends_with(&[sep_out]) {
            current.push(sep_out);
        }
        match matched {
            Some(name) => current.extend_from_slice(&name),
            None => current.extend_from_slice(part),
        }
    }
    to_native(&current)
}

/// Expand the 8.3 short name `part` to the name of the entry of `dir` that is the same file.
///
/// `identity` gives a file identity, for example the volume serial number and file index on
/// Windows. A short name such as `PROGRA~1` has the identity of its long name `Program
/// Files`. Hard links in `dir` share one identity, so then the short name must fit exactly
/// one of them (see [`ShortName::fits`]). The result is `None` when `part` is not a short
/// name, `dir/part` is missing, or the entry stays ambiguous. A lookup then keeps the
/// component as written.
#[cfg(any(windows, test))]
pub(crate) fn same_file_entry<I>(
    dir: &Path,
    part: &[u8],
    entries: &[crate::DirEntry],
    mut identity: I,
) -> Option<BString>
where
    I: FnMut(&Path) -> Option<(u64, u64)>,
{
    let short = ShortName::parse(part)?;
    let target = identity(&dir.join(to_native(part)))?;
    let links: Vec<&crate::DirEntry> = entries
        .iter()
        .filter(|entry| identity(&dir.join(to_native(&entry.name))) == Some(target))
        .collect();
    if let [only] = links.as_slice() {
        return Some(only.name.clone());
    }
    let mut fitting = links.into_iter().filter(|entry| short.fits(&entry.name));
    let found = fitting.next()?;
    fitting.next().is_none().then(|| found.name.clone())
}

/// A Windows 8.3 short name such as `MICROS~2.NET`: a basis (`MICROS`), `~`, a decimal
/// number, and an optional extension (`NET`).
#[cfg(any(windows, test))]
struct ShortName<'a> {
    basis: &'a [u8],
    extension: &'a [u8],
}

#[cfg(any(windows, test))]
impl<'a> ShortName<'a> {
    /// Parse `part` as a short name: a stem of at most 8 bytes that ends in `~` and ASCII
    /// digits, and an extension of at most 3 bytes.
    fn parse(part: &'a [u8]) -> Option<Self> {
        let (stem, extension) = match part.iter().rposition(|&byte| byte == b'.') {
            Some(dot) => (part.get(..dot)?, part.get(dot + 1..)?),
            None => (part, &[][..]),
        };
        let tilde = stem.iter().rposition(|&byte| byte == b'~')?;
        let number = stem.get(tilde + 1..)?;
        let valid = stem.len() <= 8
            && extension.len() <= 3
            && !stem.contains(&b'.')
            && !number.is_empty()
            && number.iter().all(u8::is_ascii_digit);
        valid.then_some(Self {
            basis: stem.get(..tilde)?,
            extension,
        })
    }

    /// Whether Windows can make this short name from the long name `long`: the folded stem
    /// of `long` starts with the basis, and the first 3 folded bytes of its extension are
    /// the extension. Folding drops spaces and dots, changes ASCII letters to uppercase, and
    /// changes other characters that an 8.3 name cannot hold to `_`.
    fn fits(&self, long: &[u8]) -> bool {
        let long = long.get(long.iter().take_while(|&&byte| byte == b'.').count()..);
        let Some(long) = long else { return false };
        let (stem, extension) = match long.iter().rposition(|&byte| byte == b'.') {
            Some(dot) => (long.get(..dot), long.get(dot + 1..)),
            None => (Some(long), Some(&[][..])),
        };
        let (Some(stem), Some(extension)) = (stem, extension) else {
            return false;
        };
        let mut extension = fold_short_name(extension);
        extension.truncate(3);
        fold_short_name(stem).starts_with(&self.basis.to_ascii_uppercase())
            && extension == self.extension.to_ascii_uppercase()
    }
}

#[cfg(any(windows, test))]
fn fold_short_name(name: &[u8]) -> Vec<u8> {
    use rcmake_base::ByteSlice as _;
    name.chars()
        .filter(|&ch| ch != ' ' && ch != '.')
        .map(|ch| match u8::try_from(ch) {
            Ok(byte) if byte.is_ascii_graphic() && !b"+,;=[]".contains(&byte) => {
                byte.to_ascii_uppercase()
            }
            _ => b'_',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        from_native, from_native_cmake, path_on_disk_with, path_on_disk_with_fallback,
        same_file_entry,
    };
    use crate::{DirEntry, FileKind};

    /// A fake volume: `C:/Program Files` (short name `PROGRA~1`) holds `CMake`. `C:/bin`
    /// holds three pairs of hard links: `alpha.txt` and `beta.txt`, `report1.txt` and
    /// `report2.txt`, and `notes.md` and `notes.txt`.
    fn fake_volume(dir: &Path) -> crate::HostResult<Vec<DirEntry>> {
        let names: &[&str] = match from_native(dir).as_slice() {
            b"C:/" => &["Program Files", "Windows", "bin"],
            b"C:/Program Files" => &["CMake"],
            b"C:/bin" => &[
                "alpha.txt",
                "beta.txt",
                "report1.txt",
                "report2.txt",
                "notes.md",
                "notes.txt",
            ],
            _ => &[],
        };
        Ok(names
            .iter()
            .map(|&name| DirEntry {
                name: name.into(),
                kind: FileKind::Dir,
            })
            .collect())
    }

    fn fake_identity(path: &Path) -> Option<(u64, u64)> {
        // On Windows, `Path::join` adds `\`, so `C:/bin` joined with a name is `C:/bin\<name>`.
        match from_native_cmake(path).as_slice() {
            b"C:/Program Files" | b"C:/PROGRA~1" => Some((7, 1)),
            b"C:/Windows" => Some((7, 2)),
            b"C:/Program Files/CMake" => Some((7, 3)),
            b"C:/bin" => Some((7, 4)),
            b"C:/bin/alpha.txt"
            | b"C:/bin/beta.txt"
            | b"C:/bin/ALPHA~1.TXT"
            | b"C:/bin/alpha~1.txt"
            | b"C:/bin/gamma.txt" => Some((7, 10)),
            b"C:/bin/report1.txt" | b"C:/bin/report2.txt" | b"C:/bin/REPORT~1.TXT" => Some((7, 11)),
            b"C:/bin/notes.md" | b"C:/bin/notes.txt" | b"C:/bin/NOTES~1.MD" => Some((7, 12)),
            b"C:/bin/LONGSTEM~1" => Some((7, 10)),
            _ => None,
        }
    }

    fn expand_in(dir: &str, part: &[u8]) -> Option<String> {
        let entries = fake_volume(Path::new(dir)).expect("entries");
        same_file_entry(Path::new(dir), part, &entries, fake_identity).map(|name| name.to_string())
    }

    #[test]
    fn short_names_expand_to_the_entry_with_the_same_file_identity() {
        assert_eq!(
            expand_in("C:/", b"PROGRA~1").as_deref(),
            Some("Program Files")
        );
        assert_eq!(expand_in("C:/", b"MISSIN~1"), None);
    }

    #[test]
    fn hard_links_expand_only_when_the_short_name_fits_one_of_them() {
        assert_eq!(
            expand_in("C:/bin", b"ALPHA~1.TXT").as_deref(),
            Some("alpha.txt")
        );
        assert_eq!(
            expand_in("C:/bin", b"alpha~1.txt").as_deref(),
            Some("alpha.txt")
        );
        assert_eq!(
            expand_in("C:/bin", b"NOTES~1.MD").as_deref(),
            Some("notes.md")
        );
        assert_eq!(expand_in("C:/bin", b"REPORT~1.TXT"), None);
    }

    #[test]
    fn names_that_are_not_short_names_never_take_a_hard_link_name() {
        assert_eq!(expand_in("C:/bin", b"gamma.txt"), None);
        assert_eq!(expand_in("C:/bin", b"LONGSTEM~1"), None);
    }

    #[test]
    fn path_on_disk_expands_short_names_and_keeps_missing_components() {
        let expand = |path: &str| {
            path_on_disk_with_fallback(Path::new(path), fake_volume, |dir, part, entries| {
                same_file_entry(dir, part, entries, fake_identity)
            })
        };
        assert_eq!(
            expand("c:/PROGRA~1/cmake"),
            PathBuf::from("C:/Program Files/CMake")
        );
        assert_eq!(
            expand("c:/PROGRA~1/DoesNotExist"),
            PathBuf::from("C:/Program Files/DoesNotExist")
        );
        // Without the fallback the short name stays as written.
        assert_eq!(
            path_on_disk_with(Path::new("c:/PROGRA~1/cmake"), fake_volume),
            PathBuf::from("C:/PROGRA~1/cmake")
        );
    }

    #[test]
    fn path_on_disk_preserves_backslash_and_slash_unc_prefixes() {
        let backslash = path_on_disk_with(
            Path::new(r"\\server\share\sub\..\SubDir\script.cmake"),
            |dir| {
                let s = from_native(dir);
                let name = match s.as_slice() {
                    br"\\server\share" => "SubDir",
                    br"\\server\share\SubDir" => "Script.cmake",
                    _ => return Ok(Vec::new()),
                };
                Ok(vec![DirEntry {
                    name: name.into(),
                    kind: FileKind::File,
                }])
            },
        );
        assert_eq!(
            backslash,
            PathBuf::from(r"\\server\share\SubDir\Script.cmake")
        );

        let slash = path_on_disk_with(
            Path::new("//server/share/a/../subdir/script.cmake"),
            |dir| {
                let s = from_native(dir);
                let name = match s.as_slice() {
                    b"//server/share" => "SubDir",
                    b"//server/share/SubDir" => "Script.cmake",
                    _ => return Ok(Vec::new()),
                };
                Ok(vec![DirEntry {
                    name: name.into(),
                    kind: FileKind::File,
                }])
            },
        );
        assert_eq!(slash, PathBuf::from("//server/share/SubDir/Script.cmake"));

        // Bare UNC roots without trailing components are preserved verbatim.
        assert_eq!(
            path_on_disk_with(Path::new(r"\\server\share"), |_| Ok(Vec::new())),
            PathBuf::from(r"\\server\share")
        );
        assert_eq!(
            path_on_disk_with(Path::new("//server/share"), |_| Ok(Vec::new())),
            PathBuf::from("//server/share")
        );
        // `..` cannot pop above the UNC share root.
        assert_eq!(
            path_on_disk_with(Path::new("//server/share/../../leaf"), |_| Ok(Vec::new())),
            PathBuf::from("//server/share/leaf")
        );
        // Three leading slashes are POSIX root, not UNC.
        assert_eq!(
            path_on_disk_with(Path::new("///foo/bar"), |_| Ok(Vec::new())),
            PathBuf::from("/foo/bar")
        );
    }

    #[test]
    fn path_on_disk_matches_unicode_case_folded_components() {
        let resolved = path_on_disk_with(Path::new("c:/work/étage/étage.cmake"), |dir| {
            let s = from_native(dir);
            let name = match s.as_slice() {
                b"C:/" => "Work",
                b"C:/Work" => "Étage",
                b"C:/Work/\xc3\x89tage" => "Étage.cmake",
                _ => return Ok(Vec::new()),
            };
            Ok(vec![DirEntry {
                name: name.into(),
                kind: FileKind::File,
            }])
        });
        assert_eq!(resolved, PathBuf::from("C:/Work/Étage/Étage.cmake"));

        let upper = path_on_disk_with(Path::new("/work/ÉTAGE.CMAKE"), |dir| {
            let s = from_native(dir);
            let name = match s.as_slice() {
                b"/" => "work",
                b"/work" => "Étage.cmake",
                _ => return Ok(Vec::new()),
            };
            Ok(vec![DirEntry {
                name: name.into(),
                kind: FileKind::File,
            }])
        });
        assert_eq!(upper, PathBuf::from("/work/Étage.cmake"));
    }
}

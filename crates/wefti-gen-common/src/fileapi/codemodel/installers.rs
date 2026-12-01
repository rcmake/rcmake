use wefti_base::{
    BString,
    path_lex::{Lexical, cmake_style},
};
use wefti_resolve::{NamelinkMode, TargetFileInstaller, TargetInstaller};

use super::super::{Bool, Members, Value, array, members, object, relative};
use super::{number, targets::TargetRef};

pub(super) fn target(
    installer: &TargetInstaller,
    reference: &TargetRef<'_>,
    build: &[u8],
) -> Members {
    let mut row = members([
        ("type", Value::string("target")),
        ("targetId", Value::string(reference.id.as_str())),
        ("targetIndex", number(reference.index)),
        ("destination", Value::string(installer.destination.clone())),
        ("component", Value::string(installer.component.clone())),
        (
            "paths",
            array(
                installer
                    .paths
                    .iter()
                    .map(|(from, to)| path(build, from, to)),
            ),
        ),
    ]);
    for (key, flag) in [
        ("isOptional", installer.optional),
        ("isExcludeFromAll", installer.exclude_from_all),
        ("targetIsImportLibrary", installer.import_library),
    ] {
        if flag {
            row.insert(key.into(), Bool(true));
        }
    }
    let mode = match installer.namelink {
        NamelinkMode::None => return row,
        NamelinkMode::Only => "only",
        NamelinkMode::Skip => "skip",
    };
    row.insert("targetInstallNamelink".into(), Value::string(mode));
    row
}

pub(super) fn target_file(installer: &TargetFileInstaller, source: &[u8]) -> Members {
    let dest_norm = cmake_style(&installer.destination);
    let mut dest = dest_norm.as_slice();
    while dest.len() > 1 && !dest.ends_with(b":/") {
        let Some(trimmed) = dest.strip_suffix(b"/") else {
            break;
        };
        dest = trimmed;
    }
    let mut row = members([
        ("type", Value::string("file")),
        ("destination", Value::string(dest)),
        ("component", Value::string(installer.component.clone())),
        (
            "paths",
            array(
                installer
                    .files
                    .iter()
                    .map(|file| Value::string(relative(file, source))),
            ),
        ),
    ]);
    if installer.optional {
        row.insert("isOptional".into(), Bool(true));
    }
    if installer.exclude_from_all {
        row.insert("isExcludeFromAll".into(), Bool(true));
    }
    row
}

/// Convert `CMAKE_INSTALL_PREFIX` to the `install.prefix` path of a target, as
/// CMake 4.5.1 does (`cmSystemTools::ConvertToUnixSlashes`).
///
/// Backslashes become slashes. Repeated slashes merge, except exactly two leading
/// slashes. A leading `~` alone or before `/` becomes the value of `home`. One
/// trailing slash goes, except in `/`, `//`, and `c:/`. The `~user` form needs an
/// account lookup that `Host` does not offer, so it stays as it is.
pub(super) fn prefix_path(value: &[u8], home: impl FnOnce() -> Option<BString>) -> BString {
    let keep_double = matches!(value, [b'/' | b'\\', b'/' | b'\\', rest @ ..]
        if !matches!(rest.first(), Some(b'/' | b'\\')));
    let mut out = BString::default();
    for (index, &byte) in value.iter().enumerate() {
        let byte = if byte == b'\\' { b'/' } else { byte };
        if byte == b'/' && out.last() == Some(&b'/') && !(keep_double && index == 1) {
            continue;
        }
        out.push(byte);
    }
    if let Some(rest) = out.strip_prefix(b"~")
        && (rest.is_empty() || rest.starts_with(b"/"))
        && let Some(home) = home()
    {
        out = [home.as_slice(), rest].concat().into();
    }
    let drive_root = out.len() == 3 && out.get(1) == Some(&b':');
    if out != b"//".as_slice() && out.len() > 1 && out.last() == Some(&b'/') && !drive_root {
        out.pop();
    }
    out
}

pub(super) fn path(root: &[u8], from: &[u8], to: &[u8]) -> Value {
    let from = relative(from, root);
    if Lexical::new(&from).filename() == to {
        return Value::string(from);
    }
    object([("from", Value::string(from)), ("to", Value::string(to))])
}

pub(super) fn export_path(dir_rel: &[u8], destination: &[u8], file: &BString) -> BString {
    let digest = wefti_base::hash::HashAlgo::Md5.hex_digest(destination);
    if dir_rel.is_empty() || dir_rel == b"." {
        format!("CMakeFiles/Export/{digest}/{file}").into()
    } else {
        let dir_rel = BString::from(dir_rel);
        format!("{dir_rel}/CMakeFiles/Export/{digest}/{file}").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each pair is a `CMAKE_INSTALL_PREFIX` value and the `install.prefix` path
    /// that CMake 4.5.1 writes for it with `HOME=/home/u`.
    #[test]
    fn prefix_path_matches_cmake_451() {
        for (value, expected) in [
            ("/usr/local", "/usr/local"),
            ("a//", "a"),
            ("a///b//", "a/b"),
            ("/", "/"),
            ("//", "//"),
            ("///", "/"),
            ("///a///", "/a"),
            ("//net/share/", "//net/share"),
            ("//a//b", "//a/b"),
            ("C:/", "C:/"),
            ("C://", "C:/"),
            ("c:\\x\\", "c:/x"),
            ("\\\\srv\\x", "//srv/x"),
            ("/a/./", "/a/."),
            ("rel/./x/..", "rel/./x/.."),
            ("~", "/home/u"),
            ("~/", "/home/u"),
            ("~\\w", "/home/u/w"),
            ("a/~/b", "a/~/b"),
            ("~other/x", "~other/x"),
            ("/g/$<CONFIG>", "/g/$<CONFIG>"),
        ] {
            let actual = prefix_path(value.as_bytes(), || Some("/home/u".into()));
            assert_eq!(actual, expected.as_bytes(), "{value:?}");
        }
        assert_eq!(prefix_path(b"~/x", || None), b"~/x".as_slice());
        assert_eq!(
            prefix_path(b"~/x", || Some(BString::default())),
            b"/x".as_slice()
        );
    }
}

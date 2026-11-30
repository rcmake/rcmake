//! Ninja `ninja_dyndep_version = 1.0` writer and the `cmake -E cmake_ninja_dyndep`
//! request.

use rcmake_base::{BString, path_lex::Lexical};

use crate::collate::{CollationInput, collate};
use crate::json::invalid;
use crate::{ModmapFormat, ModulesError, P1689File, TargetDependInfo};

/// File header that identifies Ninja dyndep version 1.0.
pub const HEADER: &[u8] = b"ninja_dyndep_version = 1.0\n";

/// Arguments of `cmake -E cmake_ninja_dyndep --tdi=<file> --lang=<lang> --dd=<file>
/// [--modmapfmt=<fmt>] [<file.ddi>...]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DyndepRequest {
    /// `--tdi=`: path of `CXXDependInfo.json`.
    pub tdi: BString,
    /// `--lang=`: language (`CXX`).
    pub lang: BString,
    /// `--dd=`: path of the dyndep file to write.
    pub dd: BString,
    /// `--modmapfmt=`.
    pub modmap_format: Option<ModmapFormat>,
    /// `.ddi` file paths.
    pub ddis: Vec<BString>,
}

/// Write a dyndep file for the scan results with no linked targets.
///
/// # Errors
/// Returns an error for invalid scan results or conflicting module providers.
pub fn write_dyndep(ddis: &[P1689File], module_dir: &[u8]) -> Result<BString, ModulesError> {
    let output = collate(&CollationInput {
        tdi: TargetDependInfo {
            module_dir: module_dir.into(),
            ..TargetDependInfo::default()
        },
        ddis: ddis.to_vec(),
        ..CollationInput::default()
    })?;
    Ok(output.dyndep)
}

/// Write `path` relative to the top build directory when it is below it.
///
/// This is the rule of CMake's `ConvertToNinjaPath`. A compiler can report
/// a Windows path with `\` separators and a different letter case. MSVC
/// does this for `primary-output`. For a Windows path, compare with `/`
/// separators and without letter case, as `cmSystemTools::IsSubDirectory`
/// does on Windows. Ninja then finds the same node as the compile edge.
pub(crate) fn ninja_path(path: &[u8], top: &[u8]) -> BString {
    if top.is_empty() {
        return path.into();
    }
    let windows = windows_path(path) || windows_path(top);
    let (path, top): (BString, BString) = if windows {
        (forward_slashes(path), forward_slashes(top))
    } else {
        (path.into(), top.into())
    };
    let top = trim_trailing_slashes(&top);
    let (Some(prefix), Some(rest)) = (path.get(..top.len()), path.get(top.len()..)) else {
        return path;
    };
    let same = if windows {
        prefix.eq_ignore_ascii_case(top)
    } else {
        prefix == top
    };
    // The root `/` already ends with a separator. Every other `top` must be
    // followed by one, so that `/build` does not match `/build2/foo.o`.
    let boundary = top.ends_with(b"/") || rest.starts_with(b"/");
    let relative = trim_leading_slashes(rest);
    if same && boundary && !relative.is_empty() {
        return relative.into();
    }
    path
}

/// Return `true` for a path that uses Windows syntax.
///
/// This is a path with a drive (`C:`), a UNC path (`\\server\share` or
/// `//server/share`), or a path with a `\` separator.
fn windows_path(path: &[u8]) -> bool {
    matches!(path, [letter, b':', ..] if letter.is_ascii_alphabetic())
        || path.starts_with(b"//")
        || path.contains(&b'\\')
}

/// Remove all trailing `/` from `path`, but keep a root `/`.
fn trim_trailing_slashes(mut path: &[u8]) -> &[u8] {
    while path.len() > 1
        && let Some(rest) = path.strip_suffix(b"/")
    {
        path = rest;
    }
    path
}

/// Remove all leading `/` from `path`.
fn trim_leading_slashes(mut path: &[u8]) -> &[u8] {
    while let Some(rest) = path.strip_prefix(b"/") {
        path = rest;
    }
    path
}

fn forward_slashes(path: &[u8]) -> BString {
    path.iter()
        .map(|&byte| if byte == b'\\' { b'/' } else { byte })
        .collect::<Vec<_>>()
        .into()
}

pub(crate) fn rule_path(path: &[u8], directory: Option<&BString>) -> BString {
    directory
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| path.into(), |dir| Lexical::new(dir).append(path))
}

pub(crate) fn edge<'a>(
    out: &mut BString,
    primary: &[u8],
    provided: impl Iterator<Item = &'a [u8]>,
    required: impl Iterator<Item = &'a [u8]>,
    restat: bool,
) -> Result<(), ModulesError> {
    out.extend_from_slice(b"build ");
    escape(out, primary)?;
    implicit(out, provided.filter(|path| *path != primary))?;
    out.extend_from_slice(b": dyndep");
    implicit(out, required)?;
    out.push(b'\n');
    if restat {
        out.extend_from_slice(b"  restat = 1\n");
    }
    out.push(b'\n');
    Ok(())
}

fn implicit<'a>(
    out: &mut BString,
    mut paths: impl Iterator<Item = &'a [u8]>,
) -> Result<(), ModulesError> {
    if let Some(path) = paths.next() {
        out.extend_from_slice(b" | ");
        escape(out, path)?;
        for path in paths {
            out.push(b' ');
            escape(out, path)?;
        }
    }
    Ok(())
}

fn escape(out: &mut BString, path: &[u8]) -> Result<(), ModulesError> {
    for &byte in path {
        match byte {
            b'\r' | b'\n' | 0 => return Err(invalid("Invalid character in a Ninja path")),
            b'$' | b' ' | b':' => out.push(b'$'),
            _ => {}
        }
        out.push(byte);
    }
    Ok(())
}

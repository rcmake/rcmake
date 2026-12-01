//! Response files for compiler drivers, linkers, and archivers.

use std::path::Path;

use wefti_base::{
    BString,
    hash::HashAlgo,
    shell::{cmd_argument, quote},
};
use wefti_host::{Host, path};
use wefti_resolve::lower::windows_arguments;
use wefti_resolve::{Invocation, ResponseQuoting, ResponseRole, ResponseSpan};

use crate::{GenError, write_output};

/// Command-line limit before a generator switches to files or scripts.
#[must_use]
pub fn command_line_limit(system: &[u8]) -> usize {
    match system {
        b"Darwin" => 1024 * 1024 - 1000,
        b"Linux" => 128 * 1024,
        b"Windows" => 8191,
        _ => 120 * 1024,
    }
}

/// Select the argument spans that need response files for a Makefiles rule.
pub fn make_policy(
    invocation: &Invocation,
    limit: usize,
) -> impl Fn(ResponseRole, usize, Option<bool>) -> bool {
    let inline_prefix_over_limit = invocation.argv().is_empty()
        && invocation
            .shell()
            .split(|&byte| byte == b'\n')
            .next()
            .and_then(|line| line.windows(3).position(|bytes| bytes == b"@<<"))
            .is_some_and(|prefix_len| prefix_len > limit);
    move |role, length, setting| {
        setting.unwrap_or(
            role == ResponseRole::Objects && (length > limit / 2 || inline_prefix_over_limit),
        )
    }
}

/// A generated link input file with a build-relative path.
pub struct File {
    /// Path from the build directory.
    pub path: BString,
    /// Arguments encoded for the tool that reads the file.
    pub contents: BString,
}

impl File {
    /// Write the argument file if its contents changed.
    pub fn write(&self, host: &dyn Host, build: &Path) -> Result<(), GenError> {
        let mut bytes = self.contents.clone();
        bytes.push(b'\n');
        let file = build.join(path::to_native(&self.path));
        write_output(host, &file, &bytes)
    }
}

/// Rewrite selected, possibly adjacent expansions in one invocation.
pub fn rewrite(
    invocation: &Invocation,
    (output, config, index): (&[u8], &[u8], usize),
    build: &Path,
    select: impl Fn(ResponseRole, usize, Option<bool>) -> bool,
) -> Option<(Invocation, Vec<File>)> {
    let id = HashAlgo::Sha256.hex_digest(&[output, b"\0", config].concat());
    rewrite_named(invocation, build, true, select, |_, ordinal| {
        format!("CMakeFiles/wefti-link-{id}-{index}-{ordinal}.rsp").into()
    })
}

/// Rewrite selected, possibly adjacent expansions in one link invocation of
/// `target` and name the response files as the Ninja generator of CMake does
/// (`cmNinjaNormalTargetGenerator`): `CMakeFiles/<target>.rsp`, or
/// `CMakeFiles/<target>.<config>.rsp` for a multi-config generator. The path is
/// relative to the top build directory.
///
/// CMake writes one response file for each link edge. `previous` is the number of
/// response files that the edge already has. A second or later file gets the
/// suffix `-<number>.<hash>` before `.rsp`, so that it cannot have the name of the
/// first file of a target that is named `<target>-<number>`.
///
/// When `target` or `config` is not a safe file name component, the name is
/// `CMakeFiles/wefti-link-<hash>-<number>.rsp`. The hash is of the target, the
/// configuration, and the number.
pub fn rewrite_for_target(
    invocation: &Invocation,
    (target, config, previous): (&[u8], Option<&[u8]>, usize),
    build: &Path,
    select: impl Fn(ResponseRole, usize, Option<bool>) -> bool,
) -> Option<(Invocation, Vec<File>)> {
    rewrite_named(invocation, build, true, select, |_, ordinal| {
        target_response_name(target, config, previous.saturating_add(ordinal))
    })
}

/// Return `true` when `name` can be one file name component on every host: it is
/// not empty, `.`, or `..`, and it has no path separator, drive separator, space,
/// control byte, or byte that Windows forbids in a file name.
fn safe_component(name: &[u8]) -> bool {
    !matches!(name, b"" | b"." | b"..")
        && !name.iter().any(|&byte| {
            byte.is_ascii_control()
                || matches!(
                    byte,
                    b'/' | b'\\' | b':' | b' ' | b'"' | b'<' | b'>' | b'|' | b'*' | b'?'
                )
        })
}

fn target_response_name(target: &[u8], config: Option<&[u8]>, number: usize) -> BString {
    let number_text = number.to_string();
    let hash = || {
        HashAlgo::Sha256.hex_digest(
            &[
                target,
                b"\0",
                config.unwrap_or_default(),
                b"\0",
                number_text.as_bytes(),
            ]
            .concat(),
        )
    };
    if !safe_component(target) || !config.is_none_or(safe_component) {
        return format!("CMakeFiles/wefti-link-{}-{number}.rsp", hash()).into();
    }
    let mut name = BString::from("CMakeFiles/");
    name.extend_from_slice(target);
    if let Some(config) = config {
        name.push(b'.');
        name.extend_from_slice(config);
    }
    if number > 0 {
        let hash = hash();
        let short = hash.get(..16).unwrap_or(&hash);
        name.extend_from_slice(format!("-{number}.{short}").as_bytes());
    }
    name.extend_from_slice(b".rsp");
    name
}

/// Rewrite selected expansions and name each response file with `name`.
pub fn rewrite_named(
    invocation: &Invocation,
    build: &Path,
    merge: bool,
    select: impl Fn(ResponseRole, usize, Option<bool>) -> bool,
    name: impl Fn(ResponseRole, usize) -> BString,
) -> Option<(Invocation, Vec<File>)> {
    let settings = invocation.link_response.as_ref()?;
    let flag = settings.flag.trim_ascii_end();
    if flag.is_empty() {
        return None;
    }
    let mut spans: Vec<ResponseSpan> = Vec::new();
    for span in &settings.spans {
        let setting = match span.role {
            ResponseRole::Objects => settings.objects,
            ResponseRole::Libraries => settings.libraries,
        };
        if !select(span.role, span.shell.len(), setting) {
            continue;
        }
        if merge
            && let Some(previous) = spans
                .last_mut()
                .filter(|previous| previous.argv.end == span.argv.start)
        {
            previous.argv.end = span.argv.end;
            previous.shell.end = span.shell.end;
        } else {
            spans.push(span.clone());
        }
    }
    if spans.is_empty() {
        return None;
    }
    let mut revised = invocation.clone();
    let mut files = Vec::with_capacity(spans.len());
    let inline = invocation.argv().is_empty();
    for (ordinal, span) in spans.into_iter().enumerate().rev() {
        let contents = if inline {
            // NMake inline rules keep their arguments in the shell text.
            let shell = invocation.shell();
            let text = shell.get(span.shell.clone())?;
            let args = windows_arguments(text);
            if args.len() != span.argv.len() {
                return None;
            }
            encode(&args, settings.quoting)
        } else {
            encode(
                invocation.argv().as_slice().get(span.argv.clone())?,
                settings.quoting,
            )
        };
        let path = name(span.role, ordinal);
        let reference_path = if invocation
            .working_dir
            .as_ref()
            .is_some_and(|dir| path::to_native(dir) != build)
        {
            path::from_native(&build.join(path::to_native(&path)))
        } else {
            path.clone()
        };
        let references = if flag.len() == settings.flag.len() {
            vec![[flag, reference_path.as_slice()].concat().into()]
        } else {
            vec![flag.into(), reference_path]
        };
        let shell = references
            .iter()
            .map(|argument| match (inline, settings.quoting) {
                (true, _) => {
                    let mut out = Vec::new();
                    cmd_argument(argument, &mut out);
                    out.into()
                }
                (false, ResponseQuoting::Gnu) => quote(argument),
                (false, ResponseQuoting::Msvc) => {
                    let mut out = Vec::new();
                    windows_argument(argument, &mut out, false);
                    out.into()
                }
            })
            .collect::<Vec<_>>();
        if !inline {
            revised.argv_mut().splice(span.argv.clone(), references);
        }
        let mut text = revised.take_shell();
        text.splice(span.shell.clone(), shell.join(&b' '));
        revised.set_shell(text);
        files.push(File { path, contents });
    }
    revised.link_response = None;
    files.reverse();
    Some((revised, files))
}

fn encode(arguments: &[BString], quoting: ResponseQuoting) -> BString {
    let mut out = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if index != 0 {
            out.push(b' ');
        }
        match quoting {
            ResponseQuoting::Gnu => {
                out.push(b'"');
                for &byte in argument.as_slice() {
                    if matches!(byte, b'"' | b'\\') {
                        out.push(b'\\');
                    }
                    out.push(byte);
                }
                out.push(b'"');
            }
            ResponseQuoting::Msvc => windows_argument(argument, &mut out, false),
        }
    }
    out.into()
}

pub use wefti_base::shell::windows_argument;

#[cfg(test)]
mod tests {
    use super::target_response_name;

    #[test]
    fn names_follow_the_ninja_link_response_file() {
        assert_eq!(target_response_name(b"L", None, 0), "CMakeFiles/L.rsp");
        assert_eq!(
            target_response_name(b"L", Some(b"Debug"), 0),
            "CMakeFiles/L.Debug.rsp"
        );
    }

    #[test]
    fn a_later_response_file_cannot_take_the_name_of_another_target() {
        let later = target_response_name(b"L", None, 1);
        assert_ne!(later, target_response_name(b"L-1", None, 0));
        assert!(later.starts_with(b"CMakeFiles/L-1."));
        assert!(later.ends_with(b".rsp"));
        assert_ne!(later, target_response_name(b"L", None, 2));
        assert_eq!(later, target_response_name(b"L", None, 1));
        assert_ne!(
            target_response_name(b"L", Some(b"Debug"), 1),
            target_response_name(b"L", Some(b"Release"), 1)
        );
    }

    #[test]
    fn an_unsafe_target_or_config_gets_a_hashed_name() {
        let unsafe_names: [(&[u8], Option<&[u8]>); 9] = [
            (b"../escape", None),
            (b"a/b", None),
            (b"a\\b", None),
            (b"C:x", None),
            (b"a b", None),
            (b"..", None),
            (b".", None),
            (b"", None),
            (b"L", Some(b"../Debug")),
        ];
        for (target, config) in unsafe_names {
            let name = target_response_name(target, config, 0);
            let file = name.strip_prefix(b"CMakeFiles/").unwrap_or_default();
            assert!(file.starts_with(b"wefti-link-"), "{name}");
            assert!(file.ends_with(b"-0.rsp"), "{name}");
            assert!(
                !file
                    .iter()
                    .any(|byte| matches!(byte, b'/' | b'\\' | b':' | b' ')),
                "{name}"
            );
        }
        assert_ne!(
            target_response_name(b"a/b", None, 0),
            target_response_name(b"a/c", None, 0)
        );
    }
}

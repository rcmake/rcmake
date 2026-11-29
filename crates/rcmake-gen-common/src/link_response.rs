//! Response files for compiler drivers, linkers, and archivers.

use std::path::Path;

use rcmake_base::{
    BString,
    hash::HashAlgo,
    shell::{cmd_argument, quote},
};
use rcmake_host::{Host, path};
use rcmake_resolve::lower::windows_arguments;
use rcmake_resolve::{Invocation, ResponseQuoting, ResponseRole, ResponseSpan};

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
    let inline_prefix_over_limit = invocation.argv.is_empty()
        && invocation
            .shell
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
        format!("CMakeFiles/rcmake-link-{id}-{index}-{ordinal}.rsp").into()
    })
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
    let inline = invocation.argv.is_empty();
    for (ordinal, span) in spans.into_iter().enumerate().rev() {
        let contents = if inline {
            // NMake inline rules keep their arguments in the shell text.
            let text = invocation.shell.get(span.shell.clone())?;
            let args = windows_arguments(text);
            if args.len() != span.argv.len() {
                return None;
            }
            encode(&args, settings.quoting)
        } else {
            encode(invocation.argv.get(span.argv.clone())?, settings.quoting)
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
            revised.argv.splice(span.argv, references);
        }
        revised.shell.splice(span.shell, shell.join(&b' '));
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

pub use rcmake_base::shell::windows_argument;

//! The `file()` and `cmake_path()` commands.

#![forbid(unsafe_code)]

use wefti_base::BString;
use wefti_eval::{CmdError, CmdFlags, Cx, Flow, Registry};

#[cfg(feature = "archive")]
mod archive;
mod configure;
mod copy;
mod download;
mod elf_rpath;
mod file;
mod generate;
mod glob;
mod install_cmd;
mod lock;
mod macho;
mod macho_rpath;
mod mutation;
mod path_cmd;
mod path_hash;
mod reading;
mod runtime_dependencies;
mod strings;
mod upload;

pub(crate) use mutation::permission;

#[cfg(test)]
mod tests;

pub(crate) fn register(registry: &mut Registry) {
    let flags = CmdFlags { scriptable: true };
    registry.add("file", file::run, flags);
    registry.add("cmake_path", path_cmd::run, flags);
}

type Result<T = Flow> = core::result::Result<T, CmdError>;

fn error(message: impl Into<BString>) -> CmdError {
    CmdError::Status(message.into())
}

fn warning(cx: &mut Cx<'_>, message: impl Into<BString>) {
    crate::author_warning(cx, message);
}

fn arg<'a>(args: &mut impl Iterator<Item = &'a [u8]>, option: &[u8]) -> Result<&'a [u8]> {
    args.next().ok_or_else(|| {
        error(format!(
            "{} requires a value",
            String::from_utf8_lossy(option)
        ))
    })
}

fn unknown(subcommand: &[u8]) -> CmdError {
    error([b"does not recognize sub-command ", subcommand].concat())
}

fn set(cx: &mut Cx<'_>, name: &[u8], value: impl Into<BString>) -> Result {
    let value = value.into();
    if value.len() > cx.limits().max_value_bytes {
        return Err(error("output exceeds the variable size limit"));
    }
    cx.set_var(name, value);
    Ok(Flow::Normal)
}

fn status(cx: &Cx<'_>, message: &[u8]) {
    if cx.log_level() >= wefti_eval::LogLevel::Status {
        cx.host().write_out(
            wefti_host::Stream::Stdout,
            &[b"-- ".as_slice(), message, b"\n"].concat(),
        );
    }
}

fn curl_compat_file_url(url: &[u8]) -> BString {
    if !url.starts_with(b"file://") {
        return url.into();
    }
    let mut encoded = BString::default();
    for &byte in url {
        if byte == b' ' {
            encoded.extend_from_slice(b"%20");
        } else {
            encoded.push(byte);
        }
    }
    encoded
}

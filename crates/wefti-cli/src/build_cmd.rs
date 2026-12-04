// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native and Ninja-compatible frontends for the built-in Ninja executor.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{FileKind, Follow, Host, Stream, path};
use wefti_ninja::{BuildOptions, NINJA_COMPAT_VERSION, run_build, run_tool};

const HELP: &str = "\
Usage: wefti build [<dir>] [<targets>...] [options]
  -j N                Run at most N jobs at a time. Use 0 for the maximum.
  -k N                Stop after N failures. Use 0 to run all available jobs.
  -n                  Print commands without running them.
  -v                  Print full command lines.
  --config <config>    Select a configuration in a Ninja Multi-Config build.
  --profile[=<dir>]    Write a build trace and summary to the build or given directory.
  -t <tool> [args...]  Run a Ninja tool.
  -h, --help           Show this help.
";

pub(crate) const NINJA_HELP: &str = "\
usage: ninja [options] [targets...]
  --version            Print the Ninja compatibility version.
  -C <dir>             Run in the given directory.
  -f <file>            Use this manifest. Default is build.ninja.
  -j N                 Run at most N jobs at a time. Use 0 for the maximum.
  -k N                 Stop after N failures. Use 0 to run all available jobs.
  -n                   Print commands without running them.
  -v                   Print full command lines.
  -t <tool> [args...]   Run a Ninja tool.
  -h, --help           Show this help.
";

enum Action<'a> {
    Build,
    Tool(&'a str, Vec<String>),
    Help,
    Version,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frontend {
    Native,
    Ninja,
    Fallback,
}

pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    invoke(
        args,
        host.as_ref(),
        Frontend::Native,
        BuildOptions::default(),
    )
}

pub(crate) fn ninja(args: &[BString], host: &dyn Host) -> i32 {
    invoke(args, host, Frontend::Ninja, BuildOptions::default())
}

pub(crate) fn fallback(
    dir: &Path,
    args: &[BString],
    host: &dyn Host,
    env: Vec<(BString, BString)>,
) -> i32 {
    invoke(
        args,
        host,
        Frontend::Fallback,
        BuildOptions {
            dir: dir.to_owned(),
            env: Some(env),
            ..BuildOptions::default()
        },
    )
}

fn invoke(args: &[BString], host: &dyn Host, mode: Frontend, mut options: BuildOptions) -> i32 {
    let program = if mode == Frontend::Ninja {
        "ninja"
    } else {
        "wefti build"
    };
    let action = match parse(host, mode, args, &mut options) {
        Ok(action) => action,
        Err(error) => {
            host.write_out(Stream::Stderr, format!("{program}: {error}\n").as_bytes());
            return 1;
        }
    };
    let tool = |name, args: &[String]| {
        run_tool(&options.dir, options.manifest.as_deref(), name, args, host)
    };
    let result = match action {
        Action::Help => {
            if mode == Frontend::Ninja {
                host.write_out(Stream::Stderr, NINJA_HELP.as_bytes());
                return 1;
            }
            host.write_out(Stream::Stdout, HELP.as_bytes());
            return 0;
        }
        Action::Version => {
            host.write_out(
                Stream::Stdout,
                format!("{NINJA_COMPAT_VERSION}\n").as_bytes(),
            );
            return 0;
        }
        Action::Tool("list", _) => {
            host.write_out(Stream::Stdout, b"ninja subtools:\n  clean\n  cleandead\n  commands\n  compdb\n  deps\n  inputs\n  query\n  recompact\n  restat\n  targets\n");
            return 0;
        }
        Action::Tool(name, args) => tool(name, &args),
        Action::Build if mode == Frontend::Fallback && options.targets == ["clean"] => {
            if options.dry_run {
                return 0;
            }
            tool("clean", &[])
        }
        Action::Build => {
            options.cancel = Some(Arc::new(wefti_instrument::interrupt::is_interrupted));
            let guarded = wefti_instrument::interrupt::guard(true, || run_build(&options, host));
            if guarded.signal.is_some() {
                return 130;
            }
            guarded.value.map(|outcome| {
                if outcome.interrupted {
                    130
                } else {
                    i32::from(outcome.failed != 0)
                }
            })
        }
    };
    result.unwrap_or_else(|error| {
        host.write_out(Stream::Stderr, format!("{program}: {error}\n").as_bytes());
        1
    })
}

fn parse<'a>(
    host: &dyn Host,
    mode: Frontend,
    args: &'a [BString],
    options: &mut BuildOptions,
) -> Result<Action<'a>, String> {
    let mut dir = None;
    let mut config = None;
    let mut operands = false;
    let mut args = args.iter();
    let mut action = Action::Build;
    while let Some(arg) = args.next() {
        let raw = arg.as_slice();
        match raw {
            b"--" if !operands => operands = true,
            b"-h" | b"--help" if !operands => return Ok(Action::Help),
            b"--version" if !operands && mode == Frontend::Ninja => return Ok(Action::Version),
            b"-n" if !operands => options.dry_run = true,
            b"-v" | b"--verbose" if !operands => options.verbose = true,
            raw if !operands
                && mode != Frontend::Native
                && (raw.starts_with(b"-C") || raw.starts_with(b"-f")) =>
            {
                let (flag, attached) = raw.split_at(2);
                let value = if attached.is_empty() {
                    next_value(&mut args, flag)?
                } else {
                    attached
                };
                if flag == b"-C" {
                    options.dir = path::to_native(value);
                } else {
                    options.manifest = Some(path::to_native(value));
                }
            }
            raw if !operands
                && (raw == b"-t" || (mode != Frontend::Native && raw.starts_with(b"-t"))) =>
            {
                let (_, attached) = raw.split_at(2);
                let tool = utf8(if attached.is_empty() {
                    next_value(&mut args, b"-t")?
                } else {
                    attached
                })?;
                action = if tool == "list" {
                    Action::Tool("list", Vec::new())
                } else {
                    let values = args
                        .map(|arg| utf8(arg).map(str::to_owned))
                        .collect::<Result<_, _>>()?;
                    Action::Tool(tool, values)
                };
                break;
            }
            b"--config" if !operands && mode == Frontend::Native => {
                config = Some(utf8(next_value(&mut args, raw)?)?);
            }
            b"--profile" if !operands && mode == Frontend::Native => {
                options.profile_dir = Some(PathBuf::new());
            }
            raw if !operands && mode == Frontend::Native && raw.starts_with(b"--profile=") => {
                options.profile_dir = Some(path::to_native(
                    raw.strip_prefix(b"--profile=").unwrap_or_default(),
                ));
            }
            raw if !operands && (raw.starts_with(b"-j") || raw.starts_with(b"-k")) => {
                let (flag, attached) = raw.split_at(2);
                let value = if attached.is_empty() {
                    next_value(&mut args, flag)?
                } else {
                    attached
                };
                let value = utf8(value)?.parse::<usize>().map_err(|_| {
                    format!(
                        "{} needs a nonnegative integer.",
                        String::from_utf8_lossy(flag)
                    )
                })?;
                if flag == b"-j" {
                    options.jobs = Some(value);
                } else {
                    options.keep_going = value;
                }
            }
            raw if !operands && raw.starts_with(b"-") => {
                return Err(format!("Unknown option {}.", String::from_utf8_lossy(raw)));
            }
            _ => {
                if mode == Frontend::Native && dir.is_none() && options.targets.is_empty() {
                    let candidate = path::to_native(raw);
                    if candidate.is_absolute()
                        || host
                            .metadata(&host.initial_cwd().join(&candidate), Follow::Yes)
                            .is_ok_and(|info| info.kind == FileKind::Dir)
                    {
                        dir = Some(candidate);
                        continue;
                    }
                }
                options.targets.push(utf8(raw)?.to_owned());
            }
        }
    }
    if mode == Frontend::Native {
        options.dir = dir.unwrap_or_else(|| default_dir(host));
        options.manifest = configured_manifest(host, &options.dir, config)?;
    }
    Ok(action)
}

fn next_value<'a>(
    args: &mut std::slice::Iter<'a, BString>,
    flag: &[u8],
) -> Result<&'a [u8], String> {
    args.next()
        .map(|arg| arg.as_slice())
        .ok_or_else(|| format!("{} needs a value.", String::from_utf8_lossy(flag)))
}

fn utf8(raw: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(raw).map_err(|_| "The argument must use UTF-8.".to_owned())
}

fn default_dir(host: &dyn Host) -> PathBuf {
    let build = host.initial_cwd().join("build");
    if ["CMakeCache.txt", "build.ninja"].iter().any(|file| {
        host.metadata(&build.join(file), Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    }) {
        "build".into()
    } else {
        PathBuf::new()
    }
}

fn configured_manifest(
    host: &dyn Host,
    dir: &Path,
    requested: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let dir = host.initial_cwd().join(dir);
    let cache = crate::cache::load(host, &dir).ok();
    let cached = |key: &[u8]| cache.as_ref().and_then(|cache| cache.get(key));
    if cached(b"CMAKE_GENERATOR").is_some_and(|entry| entry.value != "Ninja Multi-Config") {
        return Ok(None);
    }
    let default = cached(b"CMAKE_DEFAULT_BUILD_TYPE")
        .and_then(|entry| std::str::from_utf8(entry.value.as_slice()).ok())
        .filter(|config| !config.is_empty())
        .or_else(|| {
            // Generated projects use build.ninja for their default configuration.
            // A cache can also describe a build directory with only specific manifests.
            if host.metadata(&dir.join("build.ninja"), Follow::Yes).is_ok() {
                return None;
            }
            let configs = cached(b"CMAKE_CONFIGURATION_TYPES")?;
            std::str::from_utf8(configs.value.as_slice())
                .ok()?
                .split(';')
                .find(|config| !config.is_empty())
        });
    let Some(config) = requested.or(default).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if config.contains(['/', '\\', ':', '\0']) {
        return Err("The configuration name must be one path component.".into());
    }
    Ok(Some(format!("build-{config}.ninja").into()))
}

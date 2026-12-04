// SPDX-License-Identifier: MIT OR Apache-2.0

//! `wefti shim enable | disable | status` native subcommand.
//!
//! A shim directory holds small links named `cmake`, `ctest`, `cpack`, and `ccmake`.
//! Each link runs the Wefti engine. A JSON manifest in the directory records what
//! Wefti created, so `disable` never removes a file that belongs to someone else.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_base::hash::HashAlgo;
use wefti_host::{CopyOptions, FileKind, Follow, Host, ReadRange, Stream, WriteMode, path};
use wefti_json::{ParseBudget, ReadOptions, Value};

use crate::resolve_cli_path;
use crate::unused_cmd::option_value;

const HELP: &str = "\
Usage: wefti shim <enable|disable|status> [--dir <path>] [--write-rc] [--help]
       wefti shim <install|uninstall> ninja [--dir <path>]

Make cmake, ctest, cpack, and ccmake run Wefti.
Wefti puts small links in one shim directory. Put that directory early in PATH.

  enable      Create the shims and print the PATH command.
  disable     Remove only the shims that Wefti created.
  status      Show the shims and the first cmake on PATH.
  install ninja    Create the optional Ninja shim.
  uninstall ninja  Remove the optional Ninja shim.

Options
  --dir <path>  Use this shim directory.
                Default is ~/.local/share/wefti/shims on Linux and macOS.
                Default is %LOCALAPPDATA%\\wefti\\shims on Windows.
  --write-rc    Add the PATH block to your shell startup file.
                The disable command always removes the block when it finds one.
  -h, --help    Show this help.

Exit status
  0  The command finished.
  1  A shim could not be changed, or a file in the way belongs to someone else.
  2  The arguments are not valid.
";

/// Names of the tools that a shim directory provides.
const TOOLS: [&str; 4] = ["cmake", "ctest", "cpack", "ccmake"];
/// Name of the manifest file in the shim directory.
const MANIFEST_NAME: &str = ".wefti-shims.json";
/// Name of the Windows sidecar file. It holds the absolute path of the engine.
const SIDECAR_NAME: &str = "wefti.target";
/// Name of the Windows launcher that sits beside `wefti.exe`.
const LAUNCHER_NAME: &str = "wefti-shim.exe";
/// Schema name of the manifest.
const SCHEMA: &str = "wefti-shims-v1";
/// First line of the shell startup block.
const RC_BEGIN: &str = "# >>> wefti shim >>>";
/// Last line of the shell startup block.
const RC_END: &str = "# <<< wefti shim <<<";
/// Largest manifest that the command reads.
const MANIFEST_LIMIT: u64 = 1 << 20;
/// Largest shell startup file that the command reads.
const RC_LIMIT: u64 = 16 << 20;
/// Largest sidecar file that the command reads.
const SIDECAR_LIMIT: u64 = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Enable,
    Disable,
    Status,
    InstallNinja,
    UninstallNinja,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    action: Action,
    dir: Option<BString>,
    write_rc: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

fn parse(args: &[BString]) -> Result<Invocation, String> {
    let mut action = None;
    let mut dir = None;
    let mut write_rc = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_slice() {
            b"-h" | b"--help" => return Ok(Invocation::Help),
            b"--write-rc" => write_rc = true,
            b"enable" if action.is_none() => action = Some(Action::Enable),
            b"disable" if action.is_none() => action = Some(Action::Disable),
            b"status" if action.is_none() => action = Some(Action::Status),
            b"install" | b"uninstall" if action.is_none() => {
                if !rest.next().is_some_and(|tool| tool == "ninja") {
                    return Err("Specify ninja after install or uninstall.".to_owned());
                }
                action = Some(if arg == "install" {
                    Action::InstallNinja
                } else {
                    Action::UninstallNinja
                });
            }
            other => {
                if let Some(value) = option_value(other, &[b"--dir"], &mut rest) {
                    dir = Some(value?);
                } else {
                    return Err(format!(
                        "Unknown argument {}.",
                        String::from_utf8_lossy(other)
                    ));
                }
            }
        }
    }
    let action = action.ok_or_else(|| {
        "Choose enable, disable, or status. Use install ninja or uninstall ninja for the Ninja shim.".to_owned()
    })?;
    if write_rc && matches!(action, Action::InstallNinja | Action::UninstallNinja) {
        return Err("Use --write-rc with enable.".to_owned());
    }
    Ok(Invocation::Run(Options {
        action,
        dir,
        write_rc,
    }))
}

/// Run `wefti shim`.
pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: &dyn Host) -> i32 {
    let options = match parse(args) {
        Ok(Invocation::Help) => {
            out(host, HELP);
            return 0;
        }
        Ok(Invocation::Run(options)) => options,
        Err(message) => {
            err(
                host,
                &format!("wefti shim: {message}\nRun wefti shim --help for usage.\n"),
            );
            return 2;
        }
    };
    let windows = is_windows(host);
    let dir = match &options.dir {
        Some(dir) => Some(resolve_cli_path(host, dir.as_slice())),
        None => default_dir(host, windows),
    };
    let Some(dir) = dir else {
        err(
            host,
            "wefti shim: Cannot find your home directory. Pass --dir <path>.\n",
        );
        return 2;
    };
    let ctx = Ctx {
        host,
        windows,
        dir,
        home: home_dir(host, windows),
    };
    match options.action {
        Action::Enable => enable(&ctx, options.write_rc),
        Action::Disable => disable(&ctx),
        Action::Status => status(&ctx),
        Action::InstallNinja | Action::UninstallNinja => {
            change_ninja(&ctx, options.action == Action::InstallNinja).map_or_else(
                |message| {
                    err(host, &format!("wefti shim: {message}\n"));
                    1
                },
                |message| {
                    out(host, &message);
                    0
                },
            )
        }
    }
}

struct Ctx<'a> {
    host: &'a dyn Host,
    windows: bool,
    dir: PathBuf,
    home: Option<PathBuf>,
}

fn out(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stdout, text.as_bytes());
}

fn err(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stderr, text.as_bytes());
}

fn show(path: &Path) -> String {
    String::from_utf8_lossy(path::from_native(path).as_slice()).into_owned()
}

fn is_windows(host: &dyn Host) -> bool {
    host.system()
        .sysname
        .as_slice()
        .eq_ignore_ascii_case(b"windows")
}

fn env_path(host: &dyn Host, key: &[u8]) -> Option<PathBuf> {
    host.env_get(key)
        .filter(|value| !value.is_empty())
        .map(|value| path::to_native(value.as_slice()))
        .filter(|path| path.is_absolute())
}

fn home_dir(host: &dyn Host, windows: bool) -> Option<PathBuf> {
    env_path(host, if windows { b"USERPROFILE" } else { b"HOME" })
}

fn default_dir(host: &dyn Host, windows: bool) -> Option<PathBuf> {
    if windows {
        let base = env_path(host, b"LOCALAPPDATA")
            .or_else(|| home_dir(host, true).map(|home| home.join("AppData").join("Local")))?;
        Some(base.join("wefti").join("shims"))
    } else {
        let home = home_dir(host, false)?;
        Some(
            home.join(".local")
                .join("share")
                .join("wefti")
                .join("shims"),
        )
    }
}

fn ninja_name(windows: bool) -> &'static str {
    if windows { "ninja.exe" } else { "ninja" }
}

/// File names that a shim directory creates during enable.
fn shim_names(windows: bool) -> Vec<String> {
    let mut names: Vec<String> = TOOLS
        .iter()
        .map(|tool| {
            if windows {
                format!("{tool}.exe")
            } else {
                (*tool).to_owned()
            }
        })
        .collect();
    if windows {
        names.push(SIDECAR_NAME.to_owned());
    }
    names
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Link,
    Copy,
    Sidecar,
}

impl Kind {
    const fn label(self) -> &'static str {
        match self {
            Self::Link => "link",
            Self::Copy => "copy",
            Self::Sidecar => "sidecar",
        }
    }

    fn parse(label: &str) -> Option<Self> {
        match label {
            "link" => Some(Self::Link),
            "copy" => Some(Self::Copy),
            "sidecar" => Some(Self::Sidecar),
            _ => None,
        }
    }
}

/// One file that Wefti created in the shim directory.
///
/// `detail` is the link target for a link, the SHA-256 digest for a copy, and the
/// exact file content for a sidecar.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    file: String,
    kind: Kind,
    detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Manifest {
    target: PathBuf,
    entries: Vec<Entry>,
}

impl Manifest {
    fn to_json(&self) -> Value {
        let entries = self.entries.iter().map(|entry| {
            Value::object_from([
                ("file", Value::string(entry.file.as_str())),
                ("kind", Value::string(entry.kind.label())),
                ("detail", Value::string(entry.detail.as_str())),
            ])
        });
        Value::object_from([
            ("schema", Value::string(SCHEMA)),
            ("target", Value::string(path::from_native(&self.target))),
            ("entries", Value::array_from(entries)),
        ])
    }

    /// Read a manifest. A name outside the managed set is dropped, so a
    /// hand-edited manifest cannot make `disable` remove another file.
    fn from_json(value: &Value, windows: bool) -> Option<Self> {
        if value.get("schema")?.as_str()? != SCHEMA {
            return None;
        }
        let allowed = shim_names(windows);
        let target = path::to_native(value.get("target")?.as_bytes()?);
        let entries = value
            .get("entries")?
            .as_array()?
            .iter()
            .filter_map(|item| {
                let file = item.get("file")?.as_str()?.to_owned();
                if !allowed.contains(&file) && file != ninja_name(windows) {
                    return None;
                }
                Some(Entry {
                    file,
                    kind: Kind::parse(item.get("kind")?.as_str()?)?,
                    detail: item.get("detail")?.as_str()?.to_owned(),
                })
            })
            .collect();
        Some(Self { target, entries })
    }
}

fn load_manifest(ctx: &Ctx<'_>) -> Option<Manifest> {
    let bytes = ctx
        .host
        .read(
            &ctx.dir.join(MANIFEST_NAME),
            ReadRange::All {
                limit: MANIFEST_LIMIT,
            },
        )
        .ok()?;
    let budget = ParseBudget::artifact(usize::try_from(MANIFEST_LIMIT).ok()?);
    let value = wefti_json::parse_bounded(&bytes, &ReadOptions::default(), &budget).ok()?;
    Manifest::from_json(&value, ctx.windows)
}

/// Return `true` when the file of `entry` is still exactly what Wefti created.
fn is_owned(ctx: &Ctx<'_>, entry: &Entry) -> bool {
    let file = ctx.dir.join(&entry.file);
    match entry.kind {
        Kind::Link => ctx
            .host
            .read_link(&file)
            .is_ok_and(|target| path::from_native(&target).as_slice() == entry.detail.as_bytes()),
        Kind::Copy => path::hash_file(ctx.host, &file, HashAlgo::Sha256)
            .is_ok_and(|digest| digest == entry.detail),
        Kind::Sidecar => ctx
            .host
            .read(
                &file,
                ReadRange::All {
                    limit: SIDECAR_LIMIT,
                },
            )
            .is_ok_and(|content| content == entry.detail.as_bytes()),
    }
}

fn exists(host: &dyn Host, file: &Path) -> bool {
    host.metadata(file, Follow::No).is_ok()
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Return the stable Homebrew path for a Cellar path, if that path exists.
fn homebrew_stable(host: &dyn Host, exe: &Path) -> Option<PathBuf> {
    let text = path::from_native_cmake(exe);
    let marker = b"/Cellar/wefti/";
    let at = find_sub(text.as_slice(), marker)?;
    let prefix = text.as_slice().get(..at)?;
    let mut stable = path::to_native(prefix);
    stable.push("opt");
    stable.push("wefti");
    stable.push("bin");
    stable.push("wefti");
    host.metadata(&stable, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
        .then_some(stable)
}

/// Return the engine path that the shims must name.
fn stable_engine(host: &dyn Host) -> Result<PathBuf, String> {
    let exe = host
        .current_exe()
        .map_err(|_| "Cannot find the path of the running wefti binary.".to_owned())?;
    let exe = host.canonicalize(&exe).unwrap_or(exe);
    Ok(homebrew_stable(host, &exe).unwrap_or(exe))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    Zsh,
    Bash,
    Fish,
    PowerShell,
    Other,
}

fn detect_shell(host: &dyn Host, windows: bool) -> ShellKind {
    if windows {
        return ShellKind::PowerShell;
    }
    let shell = host.env_get(b"SHELL").unwrap_or_default();
    let name = shell
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    match name {
        b"zsh" => ShellKind::Zsh,
        b"bash" => ShellKind::Bash,
        b"fish" => ShellKind::Fish,
        _ => ShellKind::Other,
    }
}

fn escape_with(text: &str, special: &[char], escape: char) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if special.contains(&ch) {
            escaped.push(escape);
        }
        escaped.push(ch);
    }
    escaped
}

fn posix_quote(text: &str) -> String {
    format!("\"{}\"", escape_with(text, &['\\', '"', '$', '`'], '\\'))
}

fn powershell_quote(text: &str) -> String {
    format!("\"{}\"", escape_with(text, &['`', '"', '$'], '`'))
}

/// Return the command that puts `dir` first in PATH for `shell`.
fn path_command(shell: ShellKind, dir: &str) -> String {
    match shell {
        ShellKind::Fish => format!("set -gx PATH {} $PATH", posix_quote(dir)),
        ShellKind::PowerShell => format!("$env:Path = {} + \";$env:Path\"", powershell_quote(dir)),
        ShellKind::Zsh | ShellKind::Bash | ShellKind::Other => format!(
            "export PATH=\"{}:$PATH\"",
            escape_with(dir, &['\\', '"', '$', '`'], '\\')
        ),
    }
}

fn rc_file(shell: ShellKind, home: &Path) -> Option<PathBuf> {
    match shell {
        ShellKind::Zsh => Some(home.join(".zshrc")),
        ShellKind::Bash => Some(home.join(".bashrc")),
        ShellKind::Fish => Some(home.join(".config").join("fish").join("config.fish")),
        ShellKind::PowerShell | ShellKind::Other => None,
    }
}

/// Startup files that `disable` cleans.
fn rc_candidates(home: &Path) -> [PathBuf; 3] {
    [
        home.join(".zshrc"),
        home.join(".bashrc"),
        home.join(".config").join("fish").join("config.fish"),
    ]
}

/// Remove every complete block from `content`. A begin marker without an end
/// marker leaves the content unchanged. Returns the new content and whether it changed.
fn strip_block(content: &[u8]) -> (Vec<u8>, bool) {
    let mut lines: Vec<&[u8]> = content.split_inclusive(|byte| *byte == b'\n').collect();
    let mut changed = false;
    while let Some(begin) = lines
        .iter()
        .position(|line| line.trim_ascii() == RC_BEGIN.as_bytes())
    {
        let Some(end) = lines
            .iter()
            .skip(begin)
            .position(|line| line.trim_ascii() == RC_END.as_bytes())
            .map(|offset| begin + offset)
        else {
            break;
        };
        let mut from = begin;
        if from > 0
            && lines
                .get(from - 1)
                .is_some_and(|line| line.trim_ascii().is_empty())
        {
            from -= 1;
        }
        lines.drain(from..=end);
        changed = true;
    }
    (lines.concat(), changed)
}

/// Return `content` with one fresh block at the end.
fn add_block(content: &[u8], block: &str) -> Vec<u8> {
    let (mut text, _) = strip_block(content);
    if !text.is_empty() {
        if !text.ends_with(b"\n") {
            text.push(b'\n');
        }
        text.push(b'\n');
    }
    text.extend_from_slice(RC_BEGIN.as_bytes());
    text.push(b'\n');
    text.extend_from_slice(block.as_bytes());
    text.push(b'\n');
    text.extend_from_slice(RC_END.as_bytes());
    text.push(b'\n');
    text
}

fn read_rc(host: &dyn Host, file: &Path) -> wefti_host::HostResult<(PathBuf, Vec<u8>)> {
    let resolved = match host.metadata_fresh(file, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Symlink => host.canonicalize_fresh(file)?,
        Ok(_) => file.to_path_buf(),
        Err(error) if error.kind == std::io::ErrorKind::NotFound => {
            return Ok((file.to_path_buf(), Vec::new()));
        }
        Err(error) => return Err(error),
    };
    match host.read_regular(&resolved, RC_LIMIT) {
        Ok(bytes) => Ok((resolved, bytes)),
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Ok((resolved, Vec::new())),
        Err(error) => Err(error),
    }
}

fn write_rc_atomically(host: &dyn Host, file: &Path, content: &[u8]) -> wefti_host::HostResult<()> {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = file.parent().ok_or_else(|| {
        wefti_host::HostError::unsupported("Startup file needs a parent directory")
    })?;
    host.create_dir_all(parent)?;
    let mode = match host.metadata_fresh(file, Follow::No) {
        Ok(meta) if meta.kind == FileKind::File => Some(meta.mode & 0o7777),
        Ok(_) => {
            return Err(wefti_host::HostError::unsupported(
                "Startup file must be a regular file",
            ));
        }
        Err(error) if error.kind == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let temp = parent.join(format!(
        ".wefti-rc.{}-{}.tmp",
        host.system().pid,
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let protect_before_write = cfg!(unix) && mode.is_some();
    let initial = if protect_before_write {
        b"".as_slice()
    } else {
        content
    };
    host.write(&temp, initial, WriteMode::CreateNew)?;
    let result = (|| {
        if let Some(mode) = mode {
            host.set_permissions(&temp, mode)?;
        }
        if protect_before_write {
            host.write(&temp, content, WriteMode::Truncate)?;
        }
        host.rename(&temp, file)
    })();
    if result.is_err() {
        let _ = host.remove_file(&temp);
    }
    result
}

fn write_rc_block(ctx: &Ctx<'_>, shell: ShellKind, command: &str) -> Result<PathBuf, String> {
    let home = ctx
        .home
        .as_deref()
        .ok_or_else(|| "Cannot find your home directory for --write-rc.".to_owned())?;
    let file = rc_file(shell, home).ok_or_else(|| {
        if shell == ShellKind::PowerShell {
            "--write-rc does not support PowerShell. Run the PATH command above instead."
        } else {
            "--write-rc needs zsh, bash, or fish. Set SHELL or add the PATH command yourself."
        }
        .to_owned()
    })?;
    let (resolved, current) = read_rc(ctx.host, &file)
        .map_err(|error| format!("Cannot read {}. {error}", show(&file)))?;
    let updated = add_block(&current, command);
    write_rc_atomically(ctx.host, &resolved, &updated)
        .map_err(|error| format!("Cannot write {}. {error}", show(&file)))?;
    Ok(file)
}

fn enable(ctx: &Ctx<'_>, write_rc: bool) -> i32 {
    let host = ctx.host;
    let engine = match stable_engine(host) {
        Ok(engine) => engine,
        Err(message) => {
            err(host, &format!("wefti shim: {message}\n"));
            return 1;
        }
    };
    let launcher = if ctx.windows {
        match engine.parent().map(|dir| dir.join(LAUNCHER_NAME)) {
            Some(launcher) if exists(host, &launcher) => Some(launcher),
            _ => {
                err(
                    host,
                    &format!(
                        "wefti shim: Cannot find {LAUNCHER_NAME} next to {}.\n",
                        show(&engine)
                    ),
                );
                return 1;
            }
        }
    } else {
        None
    };

    let previous = load_manifest(ctx);
    let conflicts: Vec<String> = shim_names(ctx.windows)
        .into_iter()
        .filter(|name| exists(host, &ctx.dir.join(name)))
        .filter(|name| {
            !previous
                .as_ref()
                .and_then(|manifest| manifest.entries.iter().find(|entry| entry.file == *name))
                .is_some_and(|entry| is_owned(ctx, entry))
        })
        .map(|name| show(&ctx.dir.join(name)))
        .collect();
    if !conflicts.is_empty() {
        err(
            host,
            "wefti shim: These files are in the way and Wefti did not create them.\n",
        );
        for conflict in &conflicts {
            err(host, &format!("  {conflict}\n"));
        }
        err(
            host,
            "Move them, or choose another directory with --dir. Wefti changed nothing.\n",
        );
        return 1;
    }

    if host.create_dir_all(&ctx.dir).is_err() {
        err(
            host,
            &format!("wefti shim: Cannot create {}.\n", show(&ctx.dir)),
        );
        return 1;
    }
    let mut created: Vec<Entry> = Vec::new();
    if let Err(message) = install(ctx, &engine, launcher.as_deref(), &mut created) {
        for entry in &created {
            let _ = host.remove_file(&ctx.dir.join(&entry.file));
        }
        err(host, &format!("wefti shim: {message}\n"));
        return 1;
    }
    let mut entries = created.clone();
    if let Some(entry) = previous.and_then(|manifest| {
        manifest
            .entries
            .into_iter()
            .find(|entry| entry.file == ninja_name(ctx.windows))
    }) {
        if is_owned(ctx, &entry) {
            match write_ninja_shim(ctx, &engine, true) {
                Ok(updated) => entries.push(updated),
                Err(message) => {
                    err(host, &format!("wefti shim: {message}\n"));
                    return 1;
                }
            }
        } else {
            entries.push(entry);
        }
    }
    let manifest = Manifest {
        target: engine.clone(),
        entries,
    };
    let json = wefti_json::write_pretty_utf8(&manifest.to_json()).map(|text| {
        let mut bytes = text.to_vec();
        bytes.push(b'\n');
        bytes
    });
    let manifest_path = ctx.dir.join(MANIFEST_NAME);
    let written = json.ok().is_some_and(|bytes| {
        host.write(&manifest_path, &bytes, WriteMode::TruncateRegular)
            .is_ok()
    });
    if !written {
        for entry in &created {
            let _ = host.remove_file(&ctx.dir.join(&entry.file));
        }
        err(
            host,
            &format!("wefti shim: Cannot write {}.\n", show(&manifest_path)),
        );
        return 1;
    }

    let dir_text = show(&ctx.dir);
    let shell = detect_shell(host, ctx.windows);
    let command = path_command(shell, &dir_text);
    out(
        host,
        &format!(
            "Enabled {} shims in {dir_text}.\nThey run {}.\n",
            TOOLS.len()
                + usize::from(
                    manifest
                        .entries
                        .iter()
                        .any(|entry| entry.file == ninja_name(ctx.windows) && is_owned(ctx, entry))
                ),
            show(&engine)
        ),
    );
    if write_rc {
        match write_rc_block(ctx, shell, &command) {
            Ok(file) => out(
                host,
                &format!(
                    "Added the PATH block to {}.\nOpen a new shell to use it.\n",
                    show(&file)
                ),
            ),
            Err(message) => {
                err(host, &format!("wefti shim: {message}\n"));
                out(
                    host,
                    &format!("Run this command to use the shims.\n{command}\n"),
                );
                return 1;
            }
        }
    } else {
        out(
            host,
            &format!("Run this command to use the shims.\n{command}\n"),
        );
    }
    0
}

/// Create the shim files and record each one in `created`.
fn install(
    ctx: &Ctx<'_>,
    engine: &Path,
    launcher: Option<&Path>,
    created: &mut Vec<Entry>,
) -> Result<(), String> {
    let host = ctx.host;
    let engine_text = show(engine);
    for name in shim_names(ctx.windows) {
        let file = ctx.dir.join(&name);
        if exists(host, &file) {
            host.remove_file(&file)
                .map_err(|_| format!("Cannot replace {}.", show(&file)))?;
        }
        let entry = match launcher {
            None => {
                host.symlink(engine, &file)
                    .map_err(|_| format!("Cannot create the link {}.", show(&file)))?;
                Entry {
                    file: name,
                    kind: Kind::Link,
                    detail: engine_text.clone(),
                }
            }
            Some(_) if name == SIDECAR_NAME => {
                let content = format!("{engine_text}\n");
                host.write(&file, content.as_bytes(), WriteMode::CreateNew)
                    .map_err(|_| format!("Cannot write {}.", show(&file)))?;
                Entry {
                    file: name,
                    kind: Kind::Sidecar,
                    detail: content,
                }
            }
            Some(launcher) => {
                host.copy_file(
                    launcher,
                    &file,
                    CopyOptions {
                        preserve_permissions: true,
                        preserve_mtime: false,
                    },
                )
                .map_err(|_| format!("Cannot copy {LAUNCHER_NAME} to {}.", show(&file)))?;
                let digest = path::hash_file(host, &file, HashAlgo::Sha256)
                    .map_err(|_| format!("Cannot read {}.", show(&file)))?;
                Entry {
                    file: name,
                    kind: Kind::Copy,
                    detail: digest,
                }
            }
        };
        created.push(entry);
    }
    Ok(())
}

fn save_manifest(ctx: &Ctx<'_>, manifest: &Manifest) -> Result<(), String> {
    let file = ctx.dir.join(MANIFEST_NAME);
    let mut bytes = wefti_json::write_pretty_utf8(&manifest.to_json())
        .map_err(|error| error.to_string())?
        .to_vec();
    bytes.push(b'\n');
    write_rc_atomically(ctx.host, &file, &bytes).map_err(|error| error.to_string())
}

fn change_ninja(ctx: &Ctx<'_>, install: bool) -> Result<String, String> {
    let host = ctx.host;
    let name = ninja_name(ctx.windows);
    let file = ctx.dir.join(name);
    if !install {
        let Some(mut manifest) = load_manifest(ctx) else {
            return Ok(format!("No Wefti Ninja shim in {}.\n", show(&ctx.dir)));
        };
        let Some(entry) = manifest.entries.iter().find(|entry| entry.file == name) else {
            return Ok(format!("No Wefti Ninja shim in {}.\n", show(&ctx.dir)));
        };
        if exists(host, &file) {
            if !is_owned(ctx, entry) {
                return Err(format!("Wefti did not create {}.", show(&file)));
            }
            host.remove_file(&file).map_err(|error| error.to_string())?;
        }
        manifest.entries.retain(|entry| entry.file != name);
        if manifest.entries.is_empty() {
            host.remove_file(&ctx.dir.join(MANIFEST_NAME))
                .map_err(|error| error.to_string())?;
            let _ = host.remove_dir(&ctx.dir);
        } else {
            save_manifest(ctx, &manifest)?;
        }
        return Ok(format!("Removed {}.\n", show(&file)));
    }

    let engine = stable_engine(host)?;
    host.create_dir_all(&ctx.dir)
        .map_err(|error| error.to_string())?;
    let mut manifest = load_manifest(ctx).unwrap_or_else(|| Manifest {
        target: engine.clone(),
        entries: Vec::new(),
    });
    warn_existing_ninja(ctx, &engine, &file);
    if exists(host, &file) {
        if manifest
            .entries
            .iter()
            .find(|entry| entry.file == name)
            .is_some_and(|entry| is_owned(ctx, entry))
        {
            return Ok(format!(
                "The Ninja shim is already installed in {}.\n",
                show(&ctx.dir)
            ));
        }
        return Err(format!("Wefti did not create {}.", show(&file)));
    }
    let entry = write_ninja_shim(ctx, &engine, false)?;
    manifest.entries.retain(|entry| entry.file != name);
    manifest.entries.push(entry);
    if let Err(error) = save_manifest(ctx, &manifest) {
        let _ = host.remove_file(&file);
        return Err(error);
    }
    Ok(format!("Installed {}.\n", show(&file)))
}

fn warn_existing_ninja(ctx: &Ctx<'_>, engine: &Path, shim: &Path) {
    let host = ctx.host;
    let engine = host
        .canonicalize_fresh(engine)
        .unwrap_or_else(|_| engine.to_owned());
    let existing = path_dirs(host)
        .into_iter()
        .map(|dir| dir.join(ninja_name(ctx.windows)))
        .find(|file| {
            file != shim
                && host.metadata_fresh(file, Follow::Yes).is_ok_and(|meta| {
                    meta.kind == FileKind::File && (ctx.windows || meta.mode & 0o111 != 0)
                })
                && !host
                    .canonicalize_fresh(file)
                    .is_ok_and(|path| path == engine)
                && !(ctx.windows
                    && path::hash_file(host, file, HashAlgo::Sha256)
                        .ok()
                        .is_some_and(|digest| {
                            path::hash_file(host, &engine, HashAlgo::Sha256)
                                .is_ok_and(|actual| actual == digest)
                        }))
        });
    if let Some(file) = existing {
        err(
            host,
            &format!(
                "wefti shim: Warning: PATH already contains a non-Wefti Ninja at {}. The order of PATH directories selects the Ninja executable.\n",
                show(&file)
            ),
        );
    }
}

fn write_ninja_shim(ctx: &Ctx<'_>, engine: &Path, replace: bool) -> Result<Entry, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let host = ctx.host;
    let name = ninja_name(ctx.windows);
    let file = ctx.dir.join(name);
    let temp = file.with_extension(format!(
        "wefti-{}-{}.tmp",
        host.system().pid,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if ctx.windows {
        host.write(&temp, b"", WriteMode::CreateNew)
            .map_err(|error| error.to_string())?;
    } else {
        host.symlink(engine, &temp)
            .map_err(|error| error.to_string())?;
    }
    let result = (|| {
        let (kind, detail) = if ctx.windows {
            host.copy_file(
                engine,
                &temp,
                CopyOptions {
                    preserve_permissions: true,
                    preserve_mtime: false,
                },
            )?;
            (Kind::Copy, path::hash_file(host, &temp, HashAlgo::Sha256)?)
        } else {
            (Kind::Link, show(engine))
        };
        if replace {
            host.rename(&temp, &file)?;
        } else {
            host.rename_noreplace(&temp, &file)?;
        }
        Ok::<_, wefti_host::HostError>(Entry {
            file: name.into(),
            kind,
            detail,
        })
    })();
    if result.is_err() {
        let _ = host.remove_file(&temp);
    }
    result.map_err(|error| error.to_string())
}

fn disable(ctx: &Ctx<'_>) -> i32 {
    let host = ctx.host;
    let dir_text = show(&ctx.dir);
    let mut failed = false;
    match load_manifest(ctx) {
        None => out(
            host,
            &format!("No Wefti shims are enabled in {dir_text}.\n"),
        ),
        Some(manifest) => {
            let mut removed = 0usize;
            for entry in &manifest.entries {
                let file = ctx.dir.join(&entry.file);
                if !exists(host, &file) {
                    continue;
                }
                if !is_owned(ctx, entry) {
                    out(
                        host,
                        &format!(
                            "Kept {}. Wefti did not create the file that is there now.\n",
                            show(&file)
                        ),
                    );
                } else if host.remove_file(&file).is_ok() {
                    removed += 1;
                } else {
                    failed = true;
                    err(
                        host,
                        &format!("wefti shim: Cannot remove {}.\n", show(&file)),
                    );
                }
            }
            if host.remove_file(&ctx.dir.join(MANIFEST_NAME)).is_err() {
                failed = true;
            }
            let _ = host.remove_dir(&ctx.dir);
            out(host, &format!("Removed {removed} shims from {dir_text}.\n"));
        }
    }
    if let Some(home) = ctx.home.as_deref() {
        for file in rc_candidates(home) {
            let (resolved, content) = match read_rc(host, &file) {
                Ok(rc) => rc,
                Err(error) => {
                    failed = true;
                    err(
                        host,
                        &format!("wefti shim: Cannot read {}. {error}\n", show(&file)),
                    );
                    continue;
                }
            };
            let (updated, changed) = strip_block(&content);
            if !changed {
                continue;
            }
            if write_rc_atomically(host, &resolved, &updated).is_ok() {
                out(
                    host,
                    &format!("Removed the PATH block from {}.\n", show(&file)),
                );
            } else {
                failed = true;
                err(
                    host,
                    &format!("wefti shim: Cannot write {}.\n", show(&file)),
                );
            }
        }
    }
    i32::from(failed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryState {
    Ok,
    Missing,
    Changed,
}

impl EntryState {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::Changed => "changed by someone else",
        }
    }
}

fn entry_state(ctx: &Ctx<'_>, entry: &Entry) -> EntryState {
    if !exists(ctx.host, &ctx.dir.join(&entry.file)) {
        EntryState::Missing
    } else if is_owned(ctx, entry) {
        EntryState::Ok
    } else {
        EntryState::Changed
    }
}

fn path_dirs(host: &dyn Host) -> Vec<PathBuf> {
    let Some(value) = host.env_get(b"PATH") else {
        return Vec::new();
    };
    let native = path::to_native(value.as_slice());
    std::env::split_paths(&native)
        .filter(|dir| dir.is_absolute())
        .collect()
}

/// Return the first `cmake` that PATH finds.
fn first_cmake(ctx: &Ctx<'_>, dirs: &[PathBuf]) -> Option<PathBuf> {
    let name = if ctx.windows { "cmake.exe" } else { "cmake" };
    dirs.iter().map(|dir| dir.join(name)).find(|file| {
        ctx.host.metadata(file, Follow::Yes).is_ok_and(|meta| {
            meta.kind == FileKind::File && (ctx.windows || meta.mode & 0o111 != 0)
        })
    })
}

fn status(ctx: &Ctx<'_>) -> i32 {
    let host = ctx.host;
    let manifest = load_manifest(ctx);
    out(host, &format!("Shim directory  {}\n", show(&ctx.dir)));
    let mut enabled = false;
    match &manifest {
        None => out(host, "State           disabled\n"),
        Some(manifest) => {
            let states: Vec<(&Entry, EntryState)> = manifest
                .entries
                .iter()
                .map(|entry| (entry, entry_state(ctx, entry)))
                .collect();
            enabled =
                !states.is_empty() && states.iter().all(|(_, state)| *state == EntryState::Ok);
            out(
                host,
                &format!(
                    "State           {}\nEngine          {}\n",
                    if enabled { "enabled" } else { "damaged" },
                    show(&manifest.target)
                ),
            );
            for (entry, state) in states {
                out(host, &format!("  {:<14}{}\n", entry.file, state.label()));
            }
        }
    }
    let dirs = path_dirs(host);
    let in_path = dirs.contains(&ctx.dir);
    match first_cmake(ctx, &dirs) {
        None => out(host, "First cmake     none on PATH\n"),
        Some(found) => {
            let shim = found.parent().is_some_and(|dir| dir == ctx.dir);
            let engine_match = manifest.as_ref().is_some_and(|manifest| {
                host.canonicalize(&found)
                    .ok()
                    .zip(host.canonicalize(&manifest.target).ok())
                    .is_some_and(|(first, engine)| first == engine)
            });
            let note = if shim {
                "Wefti shim"
            } else if engine_match {
                "Wefti"
            } else {
                "not Wefti"
            };
            out(
                host,
                &format!("First cmake     {} ({note})\n", show(&found)),
            );
            if !shim && !engine_match && manifest.is_some() {
                out(
                    host,
                    "This cmake comes before the shim directory and shadows the shims.\n",
                );
            }
        }
    }
    if manifest.is_some() && !in_path {
        let command = path_command(detect_shell(host, ctx.windows), &show(&ctx.dir));
        out(
            host,
            &format!("The shim directory is not in PATH. Run this command.\n{command}\n"),
        );
    } else if manifest.is_some() && enabled {
        out(host, "The shims are ready.\n");
    }
    0
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    const HOME: &str = "/home/u";
    const SHIMS: &str = "/home/u/.local/share/wefti/shims";

    fn unix_host(exe: &str) -> PureHost {
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from(exe));
        host.seed_file(Path::new(exe), b"engine").unwrap();
        host.set_permissions(Path::new(exe), 0o755).unwrap();
        host.env_set(b"HOME", Some(HOME.as_bytes()));
        host.env_set(b"SHELL", Some(b"/bin/zsh"));
        host
    }

    fn invoke(host: &PureHost, args: &[&str]) -> i32 {
        let args: Vec<BString> = args.iter().map(|arg| BString::from(*arg)).collect();
        run(None, &args, host)
    }

    fn stdout(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stdout).as_slice()).into_owned()
    }

    fn stderr(host: &PureHost) -> String {
        String::from_utf8_lossy(host.stream_bytes(Stream::Stderr).as_slice()).into_owned()
    }

    fn read(host: &PureHost, file: &str) -> Vec<u8> {
        host.read(Path::new(file), ReadRange::All { limit: 1 << 20 })
            .unwrap()
    }

    fn fake_cmake(host: &PureHost, dir: &str) {
        let file = format!("{dir}/cmake");
        host.seed_file(Path::new(&file), b"other").unwrap();
        host.set_permissions(Path::new(&file), 0o755).unwrap();
    }

    #[test]
    fn enable_refreshes_an_owned_ninja_link_after_the_engine_moves() {
        let first = unix_host("/old/bin/wefti");
        assert_eq!(invoke(&first, &["enable"]), 0);
        assert_eq!(invoke(&first, &["install", "ninja"]), 0);
        let moved = unix_host("/new/bin/wefti");
        for name in ["cmake", "ctest", "cpack", "ccmake", "ninja"] {
            moved.create_dir_all(Path::new(SHIMS)).unwrap();
            moved
                .symlink(Path::new("/old/bin/wefti"), &Path::new(SHIMS).join(name))
                .unwrap();
        }
        let manifest = format!("{SHIMS}/{MANIFEST_NAME}");
        moved
            .seed_file(Path::new(&manifest), &read(&first, &manifest))
            .unwrap();
        assert_eq!(invoke(&moved, &["enable"]), 0, "{}", stderr(&moved));
        assert_eq!(
            moved.read_link(&Path::new(SHIMS).join("ninja")).unwrap(),
            Path::new("/new/bin/wefti")
        );
        assert_eq!(invoke(&moved, &["uninstall", "ninja"]), 0);
    }

    #[test]
    fn install_warns_when_path_contains_an_external_ninja() {
        let host = unix_host("/opt/wefti/bin/wefti");
        let external = Path::new("/local/bin/ninja");
        host.seed_file(external, b"external").unwrap();
        host.set_permissions(external, 0o755).unwrap();
        host.env_set(b"PATH", Some(b"/local/bin"));
        assert_eq!(invoke(&host, &["install", "ninja"]), 0);
        assert!(stderr(&host).contains("a non-Wefti Ninja at /local/bin/ninja"));
    }

    #[test]
    fn enabling_shims_keeps_ninja_opt_in_and_disable_removes_it() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0);
        let ninja = Path::new(SHIMS).join("ninja");
        assert!(!exists(&host, &ninja));
        assert_eq!(invoke(&host, &["install", "ninja"]), 0);
        assert_eq!(invoke(&host, &["enable"]), 0);
        assert_eq!(
            host.read_link(&ninja).unwrap(),
            Path::new("/opt/wefti/bin/wefti")
        );
        assert_eq!(invoke(&host, &["disable"]), 0);
        assert!(!exists(&host, &ninja));
    }

    #[test]
    fn help_and_bad_arguments_use_the_documented_exit_codes() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["--help"]), 0);
        assert!(stdout(&host).starts_with("Usage: wefti shim"));
        assert_eq!(invoke(&host, &[]), 2);
        assert_eq!(invoke(&host, &["frobnicate"]), 2);
        assert_eq!(invoke(&host, &["enable", "--dir"]), 2);
        assert!(stderr(&host).contains("Choose enable, disable, or status."));
    }

    #[test]
    fn enable_links_every_tool_to_the_engine_and_prints_the_path_command() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0, "{}", stderr(&host));
        for tool in TOOLS {
            let link = host
                .read_link(Path::new(&format!("{SHIMS}/{tool}")))
                .unwrap();
            assert_eq!(link, Path::new("/opt/wefti/bin/wefti"));
        }
        let manifest = String::from_utf8(read(&host, &format!("{SHIMS}/{MANIFEST_NAME}"))).unwrap();
        assert!(manifest.contains(SCHEMA));
        assert!(manifest.contains("/opt/wefti/bin/wefti"));
        let text = stdout(&host);
        assert!(
            text.contains(&format!("export PATH=\"{SHIMS}:$PATH\"")),
            "{text}"
        );
        assert!(
            host.metadata(Path::new("/home/u/.zshrc"), Follow::No)
                .is_err()
        );
    }

    #[test]
    fn enable_prefers_the_stable_homebrew_path() {
        let exe = "/opt/homebrew/Cellar/wefti/0.3.1/bin/wefti";
        let host = unix_host(exe);
        let stable = "/opt/homebrew/opt/wefti/bin/wefti";
        host.seed_file(Path::new(stable), b"engine").unwrap();
        assert_eq!(invoke(&host, &["enable"]), 0, "{}", stderr(&host));
        let link = host
            .read_link(Path::new(&format!("{SHIMS}/cmake")))
            .unwrap();
        assert_eq!(link, Path::new(stable));
    }

    #[test]
    fn enable_keeps_the_cellar_path_when_no_stable_path_exists() {
        let exe = "/opt/homebrew/Cellar/wefti/0.3.1/bin/wefti";
        let host = unix_host(exe);
        assert_eq!(invoke(&host, &["enable"]), 0, "{}", stderr(&host));
        let link = host
            .read_link(Path::new(&format!("{SHIMS}/cmake")))
            .unwrap();
        assert_eq!(link, Path::new(exe));
    }

    #[test]
    fn enable_uses_the_dir_option() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable", "--dir", "/tmp/shims"]), 0);
        assert!(host.read_link(Path::new("/tmp/shims/ccmake")).is_ok());
        assert!(stdout(&host).contains("/tmp/shims"));
    }

    #[test]
    fn enable_refuses_to_replace_files_that_wefti_did_not_create() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.seed_file(Path::new(&format!("{SHIMS}/cmake")), b"mine")
            .unwrap();
        assert_eq!(invoke(&host, &["enable"]), 1);
        assert_eq!(read(&host, &format!("{SHIMS}/cmake")), b"mine");
        assert!(stderr(&host).contains(&format!("{SHIMS}/cmake")));
        assert!(
            host.metadata(Path::new(&format!("{SHIMS}/ctest")), Follow::No)
                .is_err()
        );
        assert!(
            host.metadata(Path::new(&format!("{SHIMS}/{MANIFEST_NAME}")), Follow::No)
                .is_err()
        );
    }

    #[test]
    fn enable_twice_replaces_its_own_shims() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0);
        assert_eq!(invoke(&host, &["enable"]), 0, "{}", stderr(&host));
    }

    #[test]
    fn status_reports_disabled_active_and_shadowed() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.env_set(b"PATH", Some(b"/usr/bin"));
        fake_cmake(&host, "/usr/bin");
        assert_eq!(invoke(&host, &["status"]), 0);
        let text = stdout(&host);
        assert!(text.contains("disabled"), "{text}");
        assert!(text.contains("/usr/bin/cmake (not Wefti)"), "{text}");

        assert_eq!(invoke(&host, &["enable"]), 0);
        let before = stdout(&host).len();

        host.env_set(b"PATH", Some(format!("{SHIMS}:/usr/bin").as_bytes()));
        assert_eq!(invoke(&host, &["status"]), 0);
        let text = stdout(&host);
        let text = text.get(before..).unwrap_or_default();
        assert!(text.contains("enabled"), "{text}");
        assert!(
            text.contains(&format!("{SHIMS}/cmake (Wefti shim)")),
            "{text}"
        );
        assert!(text.contains("The shims are ready."), "{text}");
        let before = stdout(&host).len();

        host.env_set(b"PATH", Some(format!("/usr/bin:{SHIMS}").as_bytes()));
        assert_eq!(invoke(&host, &["status"]), 0);
        let text = stdout(&host);
        let text = text.get(before..).unwrap_or_default();
        assert!(text.contains("/usr/bin/cmake (not Wefti)"), "{text}");
        assert!(text.contains("shadows the shims"), "{text}");
    }

    #[test]
    fn status_asks_for_a_path_change_when_the_directory_is_missing_from_path() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.env_set(b"PATH", Some(b"/usr/bin"));
        assert_eq!(invoke(&host, &["enable"]), 0);
        assert_eq!(invoke(&host, &["status"]), 0);
        assert!(stdout(&host).contains("The shim directory is not in PATH."));
    }

    #[test]
    fn status_flags_a_shim_that_someone_replaced() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0);
        let ctest = format!("{SHIMS}/ctest");
        host.remove_file(Path::new(&ctest)).unwrap();
        host.write(Path::new(&ctest), b"mine", WriteMode::CreateNew)
            .unwrap();
        assert_eq!(invoke(&host, &["status"]), 0);
        let text = stdout(&host);
        assert!(text.contains("damaged"), "{text}");
        assert!(text.contains("changed by someone else"), "{text}");
    }

    #[test]
    fn disable_removes_the_shims_the_manifest_and_the_empty_directory() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0);
        assert_eq!(invoke(&host, &["disable"]), 0, "{}", stderr(&host));
        assert!(host.metadata(Path::new(SHIMS), Follow::No).is_err());
        assert!(stdout(&host).contains("Removed 4 shims"));
    }

    #[test]
    fn disable_keeps_files_that_wefti_did_not_create() {
        let host = unix_host("/opt/wefti/bin/wefti");
        assert_eq!(invoke(&host, &["enable"]), 0);
        let ctest = format!("{SHIMS}/ctest");
        host.remove_file(Path::new(&ctest)).unwrap();
        host.write(Path::new(&ctest), b"mine", WriteMode::CreateNew)
            .unwrap();
        host.seed_file(Path::new(&format!("{SHIMS}/notes.txt")), b"notes")
            .unwrap();
        assert_eq!(invoke(&host, &["disable"]), 0, "{}", stderr(&host));
        assert_eq!(read(&host, &ctest), b"mine");
        assert_eq!(read(&host, &format!("{SHIMS}/notes.txt")), b"notes");
        assert!(
            host.metadata(Path::new(&format!("{SHIMS}/cmake")), Follow::No)
                .is_err()
        );
        assert!(
            host.metadata(Path::new(&format!("{SHIMS}/{MANIFEST_NAME}")), Follow::No)
                .is_err()
        );
        let text = stdout(&host);
        assert!(text.contains(&format!("Kept {ctest}")), "{text}");
        assert!(text.contains("Removed 3 shims"), "{text}");
    }

    #[test]
    fn disable_without_a_manifest_changes_nothing() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.seed_file(Path::new(&format!("{SHIMS}/cmake")), b"mine")
            .unwrap();
        assert_eq!(invoke(&host, &["disable"]), 0);
        assert_eq!(read(&host, &format!("{SHIMS}/cmake")), b"mine");
        assert!(stdout(&host).contains("No Wefti shims are enabled"));
    }

    #[test]
    fn a_hand_edited_manifest_cannot_name_other_files() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.seed_file(Path::new("/home/u/precious"), b"keep")
            .unwrap();
        let manifest = format!(
            "{{\"schema\":\"{SCHEMA}\",\"target\":\"/x\",\"entries\":[{{\"file\":\"../../../../precious\",\"kind\":\"copy\",\"detail\":\"\"}}]}}"
        );
        host.seed_file(
            Path::new(&format!("{SHIMS}/{MANIFEST_NAME}")),
            manifest.as_bytes(),
        )
        .unwrap();
        assert_eq!(invoke(&host, &["disable"]), 0);
        assert_eq!(read(&host, "/home/u/precious"), b"keep");
    }

    #[test]
    fn write_rc_adds_one_block_and_disable_removes_it_cleanly() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.seed_file(Path::new("/home/u/.zshrc"), b"export A=1\n")
            .unwrap();
        assert_eq!(
            invoke(&host, &["enable", "--write-rc"]),
            0,
            "{}",
            stderr(&host)
        );
        assert_eq!(
            invoke(&host, &["enable", "--write-rc"]),
            0,
            "{}",
            stderr(&host)
        );
        let rc = String::from_utf8(read(&host, "/home/u/.zshrc")).unwrap();
        assert_eq!(rc.matches(RC_BEGIN).count(), 1, "{rc}");
        assert!(
            rc.starts_with("export A=1\n\n# >>> wefti shim >>>\n"),
            "{rc}"
        );
        assert!(
            rc.contains(&format!("export PATH=\"{SHIMS}:$PATH\"")),
            "{rc}"
        );
        assert!(rc.ends_with("# <<< wefti shim <<<\n"), "{rc}");
        assert_eq!(invoke(&host, &["disable"]), 0, "{}", stderr(&host));
        assert_eq!(read(&host, "/home/u/.zshrc"), b"export A=1\n");
        assert!(stdout(&host).contains("Removed the PATH block"));
    }

    #[test]
    fn an_existing_startup_file_gets_its_permissions_before_content() -> wefti_host::HostResult<()>
    {
        use wefti_host::{CopyOptions, DirEntry, FileTime, HostResult, Metadata, forward_host};

        struct PermissionCheck {
            base: PureHost,
        }

        impl Host for PermissionCheck {
            forward_host!(base, env, process, services);
            forward_host!(@method base, metadata(p: &Path, follow: Follow) -> HostResult<Metadata>);
            forward_host!(@method base, read(p: &Path, range: ReadRange) -> HostResult<Vec<u8>>);
            forward_host!(@method base, write(p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()>);
            forward_host!(@method base, read_dir(p: &Path) -> HostResult<Vec<DirEntry>>);
            forward_host!(@method base, create_dir_all(p: &Path) -> HostResult<()>);
            forward_host!(@method base, remove_file(p: &Path) -> HostResult<()>);
            forward_host!(@method base, remove_dir(p: &Path) -> HostResult<()>);
            forward_host!(@method base, remove_dir_all(p: &Path) -> HostResult<()>);
            forward_host!(@method base, rename(from: &Path, to: &Path) -> HostResult<()>);
            forward_host!(@method base, copy_file(from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()>);
            forward_host!(@method base, symlink(target: &Path, link: &Path) -> HostResult<()>);
            forward_host!(@method base, hard_link(src: &Path, dst: &Path) -> HostResult<()>);
            forward_host!(@method base, read_link(p: &Path) -> HostResult<PathBuf>);
            forward_host!(@method base, canonicalize(p: &Path) -> HostResult<PathBuf>);
            forward_host!(@method base, set_times(p: &Path, atime: Option<FileTime>, mtime: Option<FileTime>) -> HostResult<()>);

            fn set_permissions(&self, file: &Path, mode: u32) -> HostResult<()> {
                assert_eq!(self.base.metadata(file, Follow::No)?.len, 0);
                assert_eq!(mode, 0o600);
                self.base.set_permissions(file, mode)
            }
        }

        let base = unix_host("/opt/wefti/bin/wefti");
        let file = Path::new("/home/u/.zshrc");
        base.seed_file(file, b"export SECRET=private\n")?;
        base.set_permissions(file, 0o600)?;
        let host = PermissionCheck { base };
        write_rc_atomically(&host, file, b"updated\n")?;
        assert_eq!(host.metadata(file, Follow::No)?.mode & 0o7777, 0o600);
        assert_eq!(host.base.read_regular(file, 50)?, b"updated\n");
        Ok(())
    }

    #[test]
    fn write_rc_leaves_an_oversized_startup_file_untouched() {
        let host = unix_host("/opt/wefti/bin/wefti");
        let file = Path::new("/home/u/.zshrc");
        let bytes = vec![b'#'; RC_LIMIT as usize + 1];
        host.seed_file(file, &bytes).unwrap();
        let old = host.metadata(file, Follow::No).unwrap();
        assert_eq!(invoke(&host, &["enable", "--write-rc"]), 1);
        assert!(stderr(&host).contains("Cannot read /home/u/.zshrc"));
        assert_eq!(host.metadata(file, Follow::No).unwrap().ino, old.ino);
        assert_eq!(
            host.read(
                file,
                ReadRange::All {
                    limit: RC_LIMIT + 1
                }
            )
            .unwrap(),
            bytes
        );
    }

    #[test]
    fn write_rc_follows_the_shell() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.env_set(b"SHELL", Some(b"/usr/bin/fish"));
        assert_eq!(
            invoke(&host, &["enable", "--write-rc"]),
            0,
            "{}",
            stderr(&host)
        );
        let rc = String::from_utf8(read(&host, "/home/u/.config/fish/config.fish")).unwrap();
        assert!(
            rc.contains(&format!("set -gx PATH \"{SHIMS}\" $PATH")),
            "{rc}"
        );
    }

    #[test]
    fn write_rc_with_an_unknown_shell_reports_the_command() {
        let host = unix_host("/opt/wefti/bin/wefti");
        host.env_set(b"SHELL", Some(b"/bin/tcsh"));
        assert_eq!(invoke(&host, &["enable", "--write-rc"]), 1);
        assert!(stderr(&host).contains("--write-rc needs zsh, bash, or fish"));
        assert!(stdout(&host).contains("export PATH="));
    }

    #[test]
    fn disable_leaves_other_rc_content_when_the_end_marker_is_missing() {
        let host = unix_host("/opt/wefti/bin/wefti");
        let rc = b"a\n# >>> wefti shim >>>\nexport PATH=x\nimportant\n";
        host.seed_file(Path::new("/home/u/.bashrc"), rc).unwrap();
        assert_eq!(invoke(&host, &["disable"]), 0);
        assert_eq!(read(&host, "/home/u/.bashrc"), rc);
    }

    #[test]
    fn strip_block_removes_every_block_and_the_blank_line_before_it() {
        let text = b"a\n\n# >>> wefti shim >>>\nx\n# <<< wefti shim <<<\nb\n# >>> wefti shim >>>\ny\n# <<< wefti shim <<<\n";
        let (stripped, changed) = strip_block(text);
        assert!(changed);
        assert_eq!(stripped, b"a\nb\n");
        let (same, changed) = strip_block(b"nothing\n");
        assert!(!changed);
        assert_eq!(same, b"nothing\n");
    }

    #[test]
    fn windows_enable_copies_the_launcher_and_writes_the_sidecar() {
        let exe = "/Users/u/wefti/bin/wefti.exe";
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from(exe));
        let mut system = host.system();
        system.sysname = BString::from("Windows");
        host.set_system(system).unwrap();
        host.seed_file(Path::new(exe), b"engine").unwrap();
        host.seed_file(Path::new("/Users/u/wefti/bin/wefti-shim.exe"), b"launcher")
            .unwrap();
        host.env_set(b"LOCALAPPDATA", Some(b"/Users/u/AppData/Local"));
        host.env_set(b"USERPROFILE", Some(b"/Users/u"));
        assert_eq!(invoke(&host, &["enable"]), 0, "{}", stderr(&host));
        let dir = "/Users/u/AppData/Local/wefti/shims";
        for tool in TOOLS {
            assert_eq!(read(&host, &format!("{dir}/{tool}.exe")), b"launcher");
        }
        assert_eq!(
            read(&host, &format!("{dir}/{SIDECAR_NAME}")),
            b"/Users/u/wefti/bin/wefti.exe\n"
        );
        let text = stdout(&host);
        assert!(
            text.contains("$env:Path = \"/Users/u/AppData/Local/wefti/shims\" + \";$env:Path\""),
            "{text}"
        );

        assert_eq!(invoke(&host, &["status"]), 0);
        assert!(stdout(&host).contains("enabled"));
        assert_eq!(invoke(&host, &["disable"]), 0, "{}", stderr(&host));
        assert!(host.metadata(Path::new(dir), Follow::No).is_err());
    }

    #[test]
    fn windows_enable_needs_the_launcher_next_to_the_engine() {
        let exe = "/Users/u/wefti/bin/wefti.exe";
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from(exe));
        let mut system = host.system();
        system.sysname = BString::from("Windows");
        host.set_system(system).unwrap();
        host.seed_file(Path::new(exe), b"engine").unwrap();
        host.env_set(b"USERPROFILE", Some(b"/Users/u"));
        assert_eq!(invoke(&host, &["enable"]), 1);
        assert!(stderr(&host).contains("Cannot find wefti-shim.exe"));
    }

    #[test]
    fn windows_write_rc_is_refused_with_the_command() {
        let exe = "/Users/u/wefti/bin/wefti.exe";
        let host = PureHost::new(PathBuf::from("/work"), PathBuf::from(exe));
        let mut system = host.system();
        system.sysname = BString::from("Windows");
        host.set_system(system).unwrap();
        host.seed_file(Path::new(exe), b"engine").unwrap();
        host.seed_file(Path::new("/Users/u/wefti/bin/wefti-shim.exe"), b"launcher")
            .unwrap();
        host.env_set(b"USERPROFILE", Some(b"/Users/u"));
        assert_eq!(invoke(&host, &["enable", "--write-rc"]), 1);
        assert!(stderr(&host).contains("does not support PowerShell"));
    }

    #[test]
    fn quoting_escapes_shell_metacharacters() {
        assert_eq!(posix_quote("/a b/$c"), "\"/a b/\\$c\"");
        assert_eq!(powershell_quote("/a\"b$"), "\"/a`\"b`$\"");
        assert_eq!(
            path_command(ShellKind::Bash, "/x y"),
            "export PATH=\"/x y:$PATH\""
        );
    }
}

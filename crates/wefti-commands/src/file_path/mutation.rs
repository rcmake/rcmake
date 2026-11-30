use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use wefti_base::BString;
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_eval::args::{KeywordParser, Slot};
use wefti_eval::{Cx, Flow};
use wefti_host::{
    CopyOptions, FileKind, Follow, HostError, ReadRange, WriteMode,
    path::{from_native, from_native_cmake, to_native},
};

use super::{Result, arg, error, set, warning};

pub(super) fn run(cx: &mut Cx<'_>, command: &[u8], args: &[&[u8]]) -> Result {
    match command {
        b"WRITE" | b"APPEND" => write(cx, command == b"APPEND", args),
        b"TOUCH" | b"TOUCH_NOCREATE" => touch(cx, command == b"TOUCH", args),
        b"MAKE_DIRECTORY" => make_directory(cx, args),
        b"REMOVE" | b"REMOVE_RECURSE" => remove(cx, command, args),
        b"RENAME" | b"COPY_FILE" => pair(cx, command, args),
        b"CREATE_LINK" => create_link(cx, args),
        b"COPY" => super::copy::run(cx, args),
        b"CHMOD" | b"CHMOD_RECURSE" => chmod(cx, command == b"CHMOD_RECURSE", args),
        _ => Err(super::unknown(command)),
    }
}

pub(super) fn status(
    cx: &mut Cx<'_>,
    variable: Option<&[u8]>,
    result: core::result::Result<(), BString>,
) -> Result {
    match result {
        Ok(()) => match variable {
            Some(name) => set(cx, name, "0"),
            None => Ok(Flow::Normal),
        },
        Err(message) => match variable {
            Some(name) => set(cx, name, message),
            None => Err(error(message)),
        },
    }
}

fn write(cx: &Cx<'_>, append: bool, args: &[&[u8]]) -> Result {
    let [input, content @ ..] = args else {
        return Err(error(if append {
            "APPEND must be called with at least one additional argument."
        } else {
            "WRITE must be called with at least one additional argument."
        }));
    };
    let path = cx.resolve_path(input);
    let windows_crlf = cx.host().system().sysname.starts_with(b"Windows");
    let Some(bytes) = encode_text_write(content, windows_crlf, cx.limits().max_value_bytes) else {
        return Err(error("write content exceeds the size limit"));
    };
    let mode = if append {
        WriteMode::Append
    } else {
        WriteMode::Truncate
    };
    let operation = || {
        if let Some(parent) = path.parent() {
            cx.host().create_dir_all(parent)?;
        }
        cx.host().write(&path, &bytes, mode)
    };
    operation().map_err(|e| {
        error(format!(
            "failed to open for writing ({}):\n  {}\n",
            e.os_message,
            path.display()
        ))
    })?;
    Ok(Flow::Normal)
}

/// Concatenate `file(WRITE)` / `file(APPEND)` chunks, applying Windows text-stream
/// `\n` -> `\r\n` translation (matching CMake's `std::ofstream`) when `windows_crlf` is set.
fn encode_text_write(content: &[&[u8]], windows_crlf: bool, limit: usize) -> Option<Vec<u8>> {
    let total = content.iter().try_fold(0_usize, |size, part| {
        let extra = if windows_crlf {
            part.iter().filter(|&&byte| byte == b'\n').count()
        } else {
            0
        };
        size.checked_add(part.len())?.checked_add(extra)
    })?;
    if total > limit {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    if windows_crlf {
        for part in content {
            for &byte in *part {
                if byte == b'\n' {
                    out.push(b'\r');
                }
                out.push(byte);
            }
        }
    } else {
        for part in content {
            out.extend_from_slice(part);
        }
    }
    Some(out)
}

fn touch(cx: &mut Cx<'_>, create: bool, args: &[&[u8]]) -> Result {
    for &input in args {
        if input.is_empty() {
            continue;
        }
        let path = cx.resolve_path(input);
        if !crate::compat::can_write_project_file(cx, &path) {
            cx.set_fatal();
            return Err(error(
                [
                    b"attempted to touch a file: ".as_slice(),
                    &from_native(&path),
                    b" in a source directory.",
                ]
                .concat(),
            ));
        }
        let now = cx.host().now();
        let result = match cx.host().set_times(&path, Some(now), Some(now)) {
            Err(e) if e.kind == ErrorKind::NotFound && create => {
                cx.host().write(&path, b"", WriteMode::Append)
            }
            Err(e) if e.kind == ErrorKind::NotFound => Ok(()),
            result => result,
        };
        result.map_err(|_| error(format!("problem touching file: {}", path.display())))?;
    }
    Ok(Flow::Normal)
}

fn make_directory(cx: &mut Cx<'_>, args: &[&[u8]]) -> Result {
    let mut paths = args;
    let parsed;
    let mut variable = None;
    if let Some(index) = args.iter().position(|arg| *arg == b"RESULT") {
        let (directories, options) = args.split_at(index);
        parsed = KeywordParser::new()
            .keyword("RESULT", Slot::SingleMaybe)
            .parse(options);
        if !parsed.unparsed().is_empty() {
            let unexpected = parsed
                .unparsed()
                .iter()
                .map(|argument| argument.as_slice())
                .collect::<Vec<_>>()
                .join(&b'\n');
            let message = [
                b"MAKE_DIRECTORY called with unexpected\narguments:\n  ".as_slice(),
                &unexpected,
            ]
            .concat();
            return Err(error(message));
        }
        paths = directories;
        variable = parsed
            .single("RESULT")
            .filter(|name| !name.is_empty())
            .map(|name| name.as_slice());
    }
    for input in paths {
        let path = cx.resolve_path(input);
        let name = from_native_cmake(&path);
        if !crate::compat::can_write_project_file(cx, &path) {
            if variable.is_none() {
                cx.set_fatal();
            }
            return status(
                cx,
                variable,
                Err([
                    b"attempted to create a directory: ".as_slice(),
                    &name,
                    b" into a source directory.",
                ]
                .concat()
                .into()),
            );
        }
        if let Err(err) = cx.host().create_dir_all(&path) {
            let reason = err.os_message.as_bytes();
            let message = if variable.is_some() {
                [
                    b"Failed to create directory: ".as_slice(),
                    &name,
                    b" Error: ",
                    reason,
                ]
                .concat()
            } else {
                [
                    b"failed to create directory:\n  ".as_slice(),
                    &name,
                    b"\nbecause: ",
                    reason,
                ]
                .concat()
            };
            return status(cx, variable, Err(message.into()));
        }
    }
    status(cx, variable, Ok(()))
}

fn remove(cx: &mut Cx<'_>, command: &[u8], args: &[&[u8]]) -> Result {
    for &input in args {
        if input.is_empty() {
            warning(
                cx,
                [b"Ignoring empty file name in ", command, b"."].concat(),
            );
            continue;
        }
        // A trailing separator makes lstat follow a symbolic link.
        let end = input
            .iter()
            .rposition(|&byte| byte != b'/')
            .map_or(input.len(), |index| index + 1);
        let path = cx.resolve_path(input.get(..end).unwrap_or(input));
        if let Ok(meta) = cx.host().metadata(&path, Follow::No) {
            if meta.kind != FileKind::Dir {
                let _ = cx.host().remove_file(&path);
            } else if command == b"REMOVE_RECURSE" {
                let _ = cx.host().remove_dir_all(&path);
            }
        }
    }
    Ok(Flow::Normal)
}

fn pair(cx: &mut Cx<'_>, command: &[u8], args: &[&[u8]]) -> Result {
    let [input, output, rest @ ..] = args else {
        return Err(error(
            [
                command,
                b" must be called with at least two additional arguments",
            ]
            .concat(),
        ));
    };
    let rename_file = command == b"RENAME";
    let parser = KeywordParser::new().keyword("RESULT", Slot::SingleMaybe);
    let args = if rename_file {
        parser.keyword("NO_REPLACE", Slot::Flag)
    } else {
        parser
            .keyword("ONLY_IF_DIFFERENT", Slot::Flag)
            .keyword("INPUT_MAY_BE_RECENT", Slot::Flag)
    }
    .parse(rest);
    if let Some(option) = args.unparsed().first() {
        return Err(error([command, b" unknown argument:\n  ", option].concat()));
    }

    let source = cx.resolve_path(input);
    let target = cx.resolve_path(output);
    let result = if rename_file {
        rename(cx, &source, &target, args.flag("NO_REPLACE"))
    } else {
        copy_file(
            cx,
            &source,
            &target,
            args.flag("ONLY_IF_DIFFERENT"),
            args.flag("INPUT_MAY_BE_RECENT"),
        )
    };
    let variable = args.single("RESULT").filter(|name| !name.is_empty());
    if let Some(name) = variable {
        return status(cx, Some(name), result);
    }
    match result {
        Ok(()) => Ok(Flow::Normal),
        Err(msg) => {
            let source = from_native_cmake(&source);
            let target = from_native_cmake(&target);
            let detail = match (command, msg.as_slice()) {
                (b"COPY_FILE", b"cannot copy a directory") => {
                    [msg.as_slice(), b"\n  ", source.as_slice()].concat()
                }
                (b"COPY_FILE", b"cannot copy to a directory") => {
                    [msg.as_slice(), b"\n  ", target.as_slice()].concat()
                }
                _ => {
                    let operation = if rename_file {
                        b"rename".as_slice()
                    } else {
                        b"copy"
                    };
                    let reason = if rename_file && msg.as_slice() == b"NO_REPLACE" {
                        b"path not replaced"
                    } else {
                        msg.as_slice()
                    };
                    [
                        b"failed to ",
                        operation,
                        b"\n  ",
                        source.as_slice(),
                        b"\nto\n  ",
                        target.as_slice(),
                        b"\nbecause: ",
                        reason,
                    ]
                    .concat()
                }
            };
            Err(error([command, b" ", &detail].concat()))
        }
    }
}

fn create_link(cx: &mut Cx<'_>, args: &[&[u8]]) -> Result {
    let [input, output, rest @ ..] = args else {
        return Err(error(
            "CREATE_LINK must be called with at least two additional arguments",
        ));
    };
    let mut rest = rest.iter().copied();
    let mut variable = None;
    let mut symbolic = false;
    let mut fallback = false;
    while let Some(option) = rest.next() {
        match option {
            b"RESULT" => variable = Some(arg(&mut rest, option)?),
            b"SYMBOLIC" => symbolic = true,
            b"COPY_ON_ERROR" => fallback = true,
            _ => return Err(error([b"unknown argument: \"", option, b"\""].concat())),
        }
    }
    let result = link(cx, input, output, symbolic, fallback);
    status(cx, variable, result)
}

type Operation = core::result::Result<(), BString>;

fn rename(cx: &Cx<'_>, source: &Path, target: &Path, no_replace: bool) -> Operation {
    if no_replace {
        cx.host().metadata(source, Follow::No).map_err(os_message)?;
        match cx.host().metadata(target, Follow::No) {
            Ok(_) => return Err("NO_REPLACE".into()),
            Err(err) if err.kind == ErrorKind::NotFound => {}
            Err(err) => return Err(os_message(err)),
        }
    }
    cx.host().rename(source, target).map_err(os_message)
}

fn copy_file(
    cx: &Cx<'_>,
    source: &Path,
    target: &Path,
    different: bool,
    recent: bool,
) -> Operation {
    let mut attempt = 0;
    loop {
        let result = copy_file_once(cx, source, target, different);
        match result {
            Err((ErrorKind::PermissionDenied, _)) if cfg!(windows) && recent && attempt < 5 => {
                attempt += 1;
                cx.host().sleep(std::time::Duration::from_millis(20));
            }
            _ => return result.map_err(|(_, message)| message),
        }
    }
}

fn copy_file_once(
    cx: &Cx<'_>,
    source: &Path,
    target: &Path,
    different: bool,
) -> core::result::Result<(), (ErrorKind, BString)> {
    let host = cx.host();
    let from = host.metadata(source, Follow::Yes);
    if from.as_ref().is_ok_and(|meta| meta.kind == FileKind::Dir) {
        return Err((ErrorKind::IsADirectory, "cannot copy a directory".into()));
    }
    let to = host.metadata(target, Follow::Yes);
    if to.as_ref().is_ok_and(|meta| meta.kind == FileKind::Dir) {
        return Err((ErrorKind::IsADirectory, "cannot copy to a directory".into()));
    }
    let from = from.map_err(|e| copy_error(&e, true))?;
    if let Ok(to) = to
        && ((from.dev, from.ino) == (to.dev, to.ino)
            || (different && from.len == to.len && files_equal(cx, source, target, from.len)))
    {
        return Ok(());
    }
    copy_replace(
        cx,
        source,
        target,
        CopyOptions {
            preserve_permissions: true,
            preserve_mtime: false,
        },
    )
    .map_err(|e| copy_error(&e, e.path.as_deref() == Some(source)))
}

pub(super) fn copy_replace(
    cx: &Cx<'_>,
    source: &Path,
    target: &Path,
    options: CopyOptions,
) -> wefti_host::HostResult<()> {
    static NEXT_COPY: AtomicU64 = AtomicU64::new(0);
    let host = cx.host();
    let parent = target.parent().unwrap_or(target);
    let mut attempts = 0;
    let temporary = loop {
        let id = NEXT_COPY.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".wefti-copy-{}-{id:016x}", host.system().pid));
        match host.write(&path, b"", WriteMode::CreateNew) {
            Ok(()) => break path,
            Err(e) if e.kind == ErrorKind::AlreadyExists && attempts < 64 => attempts += 1,
            Err(e) => return Err(e),
        }
    };
    let result = host
        .copy_file(source, &temporary, options)
        .and_then(|()| host.rename(&temporary, target));
    if result.is_err() {
        let _ = host.remove_file(&temporary);
    }
    result
}

pub(super) fn files_equal(cx: &Cx<'_>, a: &Path, b: &Path, size: u64) -> bool {
    let chunk = 64 * 1024;
    let mut offset = 0;
    while offset < size {
        let range = ReadRange::Slice {
            offset,
            len: Some(chunk),
        };
        match (cx.host().read(a, range), cx.host().read(b, range)) {
            (Ok(a), Ok(b)) if !a.is_empty() && a == b => offset += a.len() as u64,
            _ => return false,
        }
    }
    true
}

fn copy_error(err: &HostError, input: bool) -> (ErrorKind, BString) {
    let end = if input { "input" } else { "output" };
    (err.kind, format!("{} ({end})", err.os_message).into())
}

fn link(cx: &mut Cx<'_>, input: &[u8], output: &[u8], symbolic: bool, fallback: bool) -> Operation {
    let host = cx.host();
    let cwd = host.initial_cwd();
    let source = cwd.join(to_native(input));
    let target = cwd.join(to_native(output));
    if source == target || input == output {
        return Err("CREATE_LINK cannot use same file and newfile".into());
    }
    if !symbolic && host.metadata(&source, Follow::Yes).is_err() {
        return Err([b"Cannot hard link '", input, b"' as it does not exist."]
            .concat()
            .into());
    }
    let policy = PolicyId::new(205);
    let policy_status = cx.policy(policy);
    if let Ok(existing) = host.metadata(&target, Follow::No) {
        if !symbolic
            && host
                .metadata(&source, Follow::No)
                .is_ok_and(|meta| (meta.dev, meta.ino) == (existing.dev, existing.ino))
        {
            return Ok(());
        }
        let removed =
            if existing.kind == FileKind::Dir && fallback && policy_status == PolicyStatus::New {
                host.remove_dir_all(&target)
            } else {
                host.remove_file(&target)
            };
        removed.map_err(|err| -> BString {
            [
                b"Failed to create link '".as_slice(),
                output,
                b"' because existing path cannot be removed: ",
                err.os_message.as_bytes(),
                b"\n",
            ]
            .concat()
            .into()
        })?;
    }
    let directory = host
        .metadata(&source, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::Dir);
    let warn_directory = directory && fallback && policy_status == PolicyStatus::Warn;
    let warn = |cx: &mut Cx<'_>, detail: &[u8]| {
        cx.issue_policy_warning(
            policy,
            &[b"Path\n  ".as_slice(), input, b"\nis a directory. ", detail].concat(),
            b"",
        );
    };
    if warn_directory && !symbolic {
        warn(cx, b"Hard link creation is not supported for directories.");
    }
    let linked = if symbolic {
        cx.host().symlink(&to_native(input), &target)
    } else if directory && policy_status == PolicyStatus::New {
        Err(HostError::unsupported("not supported"))
    } else {
        cx.host().hard_link(&source, &target)
    };
    if warn_directory {
        warn(
            cx,
            b"It will be copied recursively when CMP0205 is set to NEW.",
        );
    }
    match linked {
        Ok(()) => Ok(()),
        Err(_) if fallback => {
            let host = cx.host();
            let meta = host.metadata(&source, Follow::Yes).map_err(os_message)?;
            if meta.kind == FileKind::Dir {
                if policy_status == PolicyStatus::New {
                    super::copy::copy_directory(cx, &source, &target).map_err(|e| match e {
                        wefti_eval::CmdError::Status(message) => message,
                        wefti_eval::CmdError::Reported => "failed to copy directory".into(),
                    })
                } else {
                    host.create_dir_all(&target).map_err(os_message)
                }
            } else {
                copy_file(cx, &source, &target, false, false)
            }
        }
        Err(e) => Err([
            b"failed to create link '",
            output,
            b"': ",
            e.os_message.as_bytes(),
        ]
        .concat()
        .into()),
    }
}

fn os_message(err: HostError) -> BString {
    err.os_message.into()
}

#[derive(Clone, Copy, Default)]
pub(super) struct Modes {
    pub(super) default: Option<u32>,
    pub(super) files: Option<u32>,
    pub(super) directories: Option<u32>,
}

impl Modes {
    pub(super) fn get(self, directory: bool) -> Option<u32> {
        if directory {
            self.directories
        } else {
            self.files
        }
        .or(self.default)
    }
}

pub(crate) fn permission(value: &[u8]) -> Option<u32> {
    Some(match value {
        b"SETUID" => 0o4000,
        b"SETGID" => 0o2000,
        b"OWNER_READ" => 0o400,
        b"OWNER_WRITE" => 0o200,
        b"OWNER_EXECUTE" => 0o100,
        b"GROUP_READ" => 0o040,
        b"GROUP_WRITE" => 0o020,
        b"GROUP_EXECUTE" => 0o010,
        b"WORLD_READ" => 0o004,
        b"WORLD_WRITE" => 0o002,
        b"WORLD_EXECUTE" => 0o001,
        _ => return None,
    })
}

fn chmod(cx: &mut Cx<'_>, recurse: bool, args: &[&[u8]]) -> Result {
    let parsed = KeywordParser::new()
        .keyword("PERMISSIONS", Slot::MultiNonEmpty)
        .keyword("FILE_PERMISSIONS", Slot::MultiNonEmpty)
        .keyword("DIRECTORY_PERMISSIONS", Slot::MultiNonEmpty)
        .parse(args);
    let seen =
        ["PERMISSIONS", "FILE_PERMISSIONS", "DIRECTORY_PERMISSIONS"].map(|key| parsed.seen(key));
    if seen == [false; 3] {
        cx.set_fatal();
        return Err(error("No permissions given"));
    }
    if seen == [true; 3] {
        cx.set_fatal();
        return Err(error(
            "Remove either PERMISSIONS or FILE_PERMISSIONS or DIRECTORY_PERMISSIONS from the invocation",
        ));
    }
    if let Some(message) = parsed.report_error_text() {
        return Err(crate::command_error(cx, message));
    }
    let mode = |key| {
        parsed
            .seen(key)
            .then(|| {
                parsed.multi(key).iter().try_fold(0, |mode, option| {
                    permission(option).map(|flag| mode | flag).ok_or_else(|| {
                        error([option.as_slice(), b" is an invalid permission specifier"].concat())
                    })
                })
            })
            .transpose()
    };
    let modes = Modes {
        default: mode("PERMISSIONS")?,
        files: mode("FILE_PERMISSIONS")?,
        directories: mode("DIRECTORY_PERMISSIONS")?,
    };
    let cwd = cx.host().initial_cwd();
    for input in parsed.unparsed() {
        let mut pending = vec![(to_native(input), 0_u32, None)];
        while let Some((operand, depth, post_order_mode)) = pending.pop() {
            let path = cwd.join(&operand);
            let host = cx.host();
            if let Some(mode) = post_order_mode {
                host.set_permissions(&path, mode)
                    .map_err(|e| error(e.os_message))?;
                continue;
            }
            if depth > cx.limits().max_recursion.min(256) {
                return Err(error("CHMOD_RECURSE exceeds the directory depth limit"));
            }
            let metadata = host.metadata(&path, Follow::No).and_then(|meta| {
                let symlink = meta.kind == FileKind::Symlink;
                if symlink {
                    host.metadata(&path, Follow::Yes)
                        .map(|target| (target, symlink))
                } else {
                    Ok((meta, symlink))
                }
            });
            let Ok((metadata, symlink)) = metadata else {
                cx.set_fatal();
                let spelling = if depth == 0 {
                    input.clone()
                } else {
                    from_native(&operand)
                };
                return Err(error(
                    [b"does not exist:\n  ", spelling.as_slice()].concat(),
                ));
            };
            let directory = metadata.kind == FileKind::Dir;
            let mode = modes.get(directory);
            if let Some(mode) = mode {
                pending.push((operand.clone(), depth, Some(mode)));
            }
            if recurse && directory && !symlink {
                let children = host.read_dir(&path).map_err(|e| error(e.os_message))?;
                pending.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|entry| (operand.join(to_native(&entry.name)), depth + 1, None)),
                );
            }
        }
    }
    Ok(Flow::Normal)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use wefti_eval::{Interp, InterpConfig, RunMode};
    use wefti_host::{Host, PureHost, ReadRange};

    use super::encode_text_write;

    #[test]
    fn text_write_converts_lf_to_crlf_on_windows_and_respects_limit() {
        assert_eq!(
            encode_text_write(&[b"a\nb\n", b"c"], true, 32),
            Some(b"a\r\nb\r\nc".to_vec())
        );
        assert_eq!(
            encode_text_write(&[b"a\nb\n", b"c"], false, 32),
            Some(b"a\nb\nc".to_vec())
        );
        // Converted byte count (4 bytes: "a\r\nb") exceeds limit 3 even though raw len is 3.
        assert_eq!(encode_text_write(&[b"a\nb"], true, 3), None);
        assert_eq!(
            encode_text_write(&[b"a\nb"], false, 3),
            Some(b"a\nb".to_vec())
        );
    }

    #[test]
    fn file_write_and_append_match_host_text_mode() -> Result<(), Box<dyn std::error::Error>> {
        let run_case = |sysname: &str| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            let host = Arc::new(PureHost::default());
            let mut system = host.system();
            system.sysname = sysname.into();
            host.set_system(system)?;
            let script = Path::new("/work/write.cmake");
            host.seed_file(
                script,
                b"file(WRITE /work/out.txt \"line1\\nline2\")\nfile(APPEND /work/out.txt \"\\nline3\\n\")\n",
            )?;
            let mut interp = Interp::new(
                InterpConfig {
                    host: host.clone(),
                    mode: RunMode::Script,
                    cmake_root: "/cmake".into(),
                    cmake_command: "/cmake/bin/cmake".into(),
                    cwd: "/work".into(),
                    limits: Default::default(),
                    diag: Default::default(),
                    services: Default::default(),
                    defines: Vec::new(),
                    script_args: Vec::new(),
                },
                crate::register_all,
            );
            assert_eq!(interp.run_script(script).exit_code, 0);
            Ok(host.read(Path::new("/work/out.txt"), ReadRange::All { limit: 1024 })?)
        };

        assert_eq!(run_case("Windows")?, b"line1\r\nline2\r\nline3\r\n");
        assert_eq!(run_case("Linux")?, b"line1\nline2\nline3\n");
        Ok(())
    }
}

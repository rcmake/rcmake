// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti env` toolchain environment discovery command (ADR-070).

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use wefti_base::BString;
use wefti_commands::vs::{select_vs_instance, vswhere_instances};
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, ReadRange, RunRequest,
    Stream, path,
};
use wefti_json::{ToJson, Value, write_compact};
use wefti_model::VsVersion;
use wefti_store::{Digest, Domain, Entry, KeyHasher, Store, StoreConfig};

const HELP: &str = "\
Usage: wefti env [--arch x64|arm64|x86] [--vs <version>]
                 [--json | --shell pwsh|cmd|bash|zsh|sh] [-- <command>...]

Show the detected toolchain environment or run a command with it.
Use --arch and --vs to select the target architecture and Visual Studio version
on Windows. Use --json to report removed variables as null. Shell output for cmd
uses a command prompt with delayed expansion disabled (cmd /V:OFF).
";

const DUMP_ENV: &str = "--internal-dump-env";

type Environment = BTreeMap<BString, BString>;
type Changes = BTreeMap<BString, Option<BString>>;

#[derive(Clone, Copy)]
enum Format {
    Json,
    Posix,
    Pwsh,
    Cmd,
}

#[derive(Default)]
struct Options<'a> {
    arch: Option<&'a str>,
    vs: Option<&'a str>,
    format: Option<Format>,
    command: Option<(&'a BString, &'a [BString])>,
    help: bool,
}

fn parse(args: &[BString]) -> Result<Options<'_>, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|value| !value.is_empty() && !value.starts_with(b"-"))
                .and_then(|value| std::str::from_utf8(value).ok())
                .ok_or_else(|| format!("Supply a value for {arg}."))
        };
        let format = match arg.as_slice() {
            b"-h" | b"--help" => {
                options.help = true;
                break;
            }
            b"--arch" => {
                let arch = value()?;
                if !matches!(arch, "x64" | "arm64" | "x86") {
                    return Err("Use --arch x64, arm64, or x86.".into());
                }
                options.arch = Some(arch);
                continue;
            }
            b"--vs" => {
                options.vs = Some(value()?);
                continue;
            }
            b"--json" => Format::Json,
            b"--shell" => match value()? {
                "bash" | "zsh" | "sh" => Format::Posix,
                "pwsh" => Format::Pwsh,
                "cmd" => Format::Cmd,
                _ => return Err("Use --shell pwsh, cmd, bash, zsh, or sh.".into()),
            },
            b"--" => {
                options.command = Some(
                    args.as_slice()
                        .split_first()
                        .ok_or("Supply a command after --.")?,
                );
                break;
            }
            _ => return Err(format!("Unknown option {arg:?}.")),
        };
        if options.format.replace(format).is_some() {
            return Err("Use one output format.".into());
        }
    }
    if options.command.is_some() && options.format.is_some() {
        return Err("Select a command or an output format.".into());
    }
    Ok(options)
}

/// Display the toolchain environment or run a command with that environment.
pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let host = host.as_ref();
    if matches!(args, [flag] if flag == DUMP_ENV) {
        let mut bytes = write_compact(&Value::object_from(
            host.env_all()
                .into_iter()
                .map(|(key, value)| (key, Value::string(value))),
        ));
        bytes.push(b'\n');
        host.write_out(Stream::Stdout, &bytes);
        return 0;
    }
    let fail = |code, message: &str| {
        host.write_out(Stream::Stderr, format!("wefti env: {message}\n").as_bytes());
        code
    };
    let options = match parse(args) {
        Ok(options) => options,
        Err(message) => return fail(2, &message),
    };
    if options.help {
        host.write_out(Stream::Stdout, HELP.as_bytes());
        return 0;
    }
    let system = host.system();
    let windows = system.sysname.starts_with(b"Windows");
    if !windows && (options.arch.is_some() || options.vs.is_some()) {
        return fail(2, "Use --arch and --vs on Windows.");
    }
    let base = host
        .env_all()
        .into_iter()
        .filter(|(name, _)| !windows || !name.starts_with(b"="))
        .map(|(name, value)| {
            (
                if windows {
                    name.to_ascii_uppercase().into()
                } else {
                    name
                },
                value,
            )
        })
        .collect::<Environment>();
    let changes = if windows {
        match discover_windows(host, &base, &system.machine, &options) {
            Ok(changes) => changes,
            Err(message) => return fail(1, &message),
        }
    } else {
        discover_unix(host, &base, system.sysname == "Darwin")
    };
    if let Some((program, args)) = options.command {
        return run_command(host, base, changes, program, args, windows)
            .unwrap_or_else(|message| fail(1, &message));
    }
    match render(&changes, options.format) {
        Ok(output) => {
            host.write_out(Stream::Stdout, &output);
            0
        }
        Err(message) => fail(1, &message),
    }
}

fn request(host: &dyn Host, env: &Environment, program: BString, args: Vec<BString>) -> RunRequest {
    RunRequest {
        pipeline: vec![CommandSpec { program, args }],
        cwd: host.initial_cwd(),
        env: env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(Duration::from_secs(10)),
        tee: false,
        default_error_mode: false,
    }
}

fn run_command(
    host: &dyn Host,
    mut base: Environment,
    changes: Changes,
    program: &BString,
    args: &[BString],
    windows: bool,
) -> Result<i32, String> {
    for (key, update) in changes {
        if let Some(value) = update {
            base.insert(key, value);
        } else {
            base.remove(&key);
        }
    }
    // Resolve executable names against the captured PATH on Windows.
    let resolved = if windows && !program.iter().any(|byte| b"/\\:".contains(byte)) {
        let mut exe = program.clone();
        if !exe.contains(&b'.') {
            exe.extend_from_slice(b".exe");
        }
        find_on_path(host, &base, &[&exe], true).unwrap_or_else(|| program.clone())
    } else {
        program.clone()
    };
    let mut request = request(host, &base, resolved, args.to_vec());
    request.stdin = Input::Inherit;
    request.stdout = Output::Inherit;
    request.stderr = Output::Inherit;
    request.timeout = None;
    let output = host
        .run(&request, &mut |_, _| {})
        .map_err(|error| error.to_string())?;
    match output.results.as_slice() {
        [ProcessResult::Exited(code)] => Ok(*code),
        [ProcessResult::Signaled(signal)] => Ok(128 + signal),
        [ProcessResult::SpawnFailed(error)] => Err(error.to_string()),
        _ => Err(format!("Cannot get the exit status of {program}.")),
    }
}

fn find_on_path(
    host: &dyn Host,
    env: &Environment,
    names: &[&[u8]],
    windows: bool,
) -> Option<BString> {
    let separator = if windows { b';' } else { b':' };
    let paths = env.get(b"PATH".as_slice())?;
    names.iter().find_map(|name| {
        paths.split(|&byte| byte == separator).find_map(|dir| {
            let path = host
                .initial_cwd()
                .join(path::to_native(dir))
                .join(path::to_native(name));
            host.metadata(&path, Follow::Yes)
                .is_ok_and(|meta| {
                    meta.kind == FileKind::File && (windows || meta.mode & 0o111 != 0)
                })
                .then(|| path::from_native(&path))
        })
    })
}

fn discover_unix(host: &dyn Host, base: &Environment, darwin: bool) -> Changes {
    let mut changes = Changes::new();
    let mut probe_env = base.clone();
    let query = |env: &Environment, program: &str, args: &[&str]| {
        let req = request(
            host,
            env,
            program.into(),
            args.iter().copied().map(BString::from).collect(),
        );
        let output = host.run_bounded(&req, 64 * 1024).ok()?;
        let value = output.stdout.trim_ascii();
        (output.results == [ProcessResult::Exited(0)] && !value.is_empty())
            .then(|| BString::from(value))
    };
    if darwin {
        let developer = base
            .get(b"DEVELOPER_DIR".as_slice())
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| query(base, "xcode-select", &["-p"]));
        if let Some(developer) = developer {
            probe_env.insert("DEVELOPER_DIR".into(), developer.clone());
            changes.insert("DEVELOPER_DIR".into(), Some(developer));
        }
        let sdk = base
            .get(b"SDKROOT".as_slice())
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| query(&probe_env, "xcrun", &["--show-sdk-path"]));
        if let Some(sdk) = sdk {
            changes.insert("SDKROOT".into(), Some(sdk));
        }
    }

    for (key, clang, names) in [
        ("CC", "clang", [b"cc".as_slice(), b"clang", b"gcc"]),
        ("CXX", "clang++", [b"c++".as_slice(), b"clang++", b"g++"]),
    ] {
        let compiler = base
            .get(key.as_bytes())
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| {
                if darwin {
                    query(&probe_env, "xcrun", &["--find", clang])
                } else {
                    None
                }
            })
            .or_else(|| find_on_path(host, base, &names, false));
        if let Some(compiler) = compiler {
            changes.insert(key.into(), Some(compiler));
        }
    }
    for key in ["PKG_CONFIG_PATH", "CMAKE_PREFIX_PATH"] {
        if let Some(value) = base.get(key.as_bytes()) {
            changes.insert(key.into(), Some(value.clone()));
        }
    }
    for (key, names) in [
        ("NINJA", [b"ninja".as_slice(), b"ninja-build"]),
        ("MAKE", [b"make".as_slice(), b"gmake"]),
    ] {
        if let Some(value) = find_on_path(host, base, &names, false) {
            changes.insert(key.into(), Some(value));
        }
    }
    changes
}

fn vcvars_path(host: &dyn Host, version: Option<&str>) -> Result<BString, String> {
    let version = match version {
        Some("2022") => Some("17"),
        Some("2026") => Some("18"),
        other => other,
    };
    let script = |root: &[u8]| {
        let file = path::to_native(root).join("VC/Auxiliary/Build/vcvarsall.bat");
        host.metadata(&file, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
            .then(|| path::from_native(&file))
    };
    let major = match version {
        Some("17") => Some(VsVersion::Vs17),
        Some("18") => Some(VsVersion::Vs18),
        _ => None,
    };
    if let Some(major) = major
        && let Some(file) = select_vs_instance(host, major).and_then(|(root, _)| script(&root))
    {
        return Ok(file);
    }
    // Use numeric ordering for complete versions and for the default selection.
    let mut best = None;
    for instance in vswhere_instances(host) {
        let full = instance.version.to_string();
        if let Some(prefix) = version
            && full != prefix
            && !full
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('.'))
        {
            continue;
        }
        let Some(file) = script(&instance.location) else {
            continue;
        };
        let Ok(numbers) = full
            .split('.')
            .map(str::parse::<u32>)
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        let candidate = (numbers, instance.win10_sdk, instance.win81_sdk, file);
        if best.as_ref().is_none_or(|current| candidate > *current) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, _, file)| file)
        .ok_or_else(|| "Cannot find vcvarsall.bat. Install the Visual Studio C++ build tools or select an installed version with --vs.".into())
}

fn discover_windows(
    host: &dyn Host,
    base: &Environment,
    machine: &[u8],
    options: &Options<'_>,
) -> Result<Changes, String> {
    let file = vcvars_path(host, options.vs)?;
    let exe = host.current_exe().map_err(|error| error.to_string())?;
    let executable = path::from_native(&exe);
    let script = cmd_path(&file)?;
    let executable = cmd_path(&executable)?;
    let (target, arch) = vcvars_arch(machine, options.arch);
    let batch = host
        .read(
            &path::to_native(&file),
            ReadRange::All { limit: 1024 * 1024 },
        )
        .map_err(|error| error.to_string())?;
    let cmd = base
        .get(b"COMSPEC".as_slice())
        .cloned()
        .unwrap_or_else(|| "cmd.exe".into());
    let command = format!("call \"{script}\" {arch} >nul && \"{executable}\" env {DUMP_ENV}");
    let raw = format!("/D /V:OFF /S /C \"{command}\"");
    let mut key = KeyHasher::new(Domain::ConfigureV1);
    key.field(1, b"vcvarsall-env-v2");
    key.field(2, &file);
    key.field(3, arch.as_bytes());
    key.field(4, Digest::hash(&batch).to_hex().as_bytes());
    key.field(5, &path::from_native(&host.initial_cwd()));
    for (name, value) in base {
        key.field(6, name);
        key.field(7, value);
    }
    let key = key.finish();
    let store = Store::new(host, StoreConfig::from_host(host)).ok();
    if let Some(changes) = store
        .as_ref()
        .and_then(|store| {
            store
                .get_entry::<Value>(Domain::ConfigureV1, key)
                .ok()
                .flatten()
        })
        .and_then(|entry| decode_changes(&entry.payload))
    {
        return Ok(changes);
    }

    let mut req = request(
        host,
        base,
        cmd,
        vec![
            "/D".into(),
            "/V:OFF".into(),
            "/S".into(),
            "/C".into(),
            command.into(),
        ],
    );
    req.timeout = Some(Duration::from_secs(60));
    let output = host
        .run_windows_raw_bounded(&req, raw.as_bytes(), 4 * 1024 * 1024)
        .map_err(|error| error.to_string())?;
    if output.results != [ProcessResult::Exited(0)] {
        return Err(format!(
            "Cannot run vcvarsall.bat for {target}. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let captured = parse_windows_environment(&output.stdout)?;
    let mut changes = Changes::new();
    for (name, value) in &captured {
        if base.get(name) != Some(value) {
            changes.insert(name.clone(), Some(value.clone()));
        }
    }
    for name in base.keys() {
        if !captured.contains_key(name) {
            changes.insert(name.clone(), None);
        }
    }
    if let Some(store) = store {
        let _ = store.put_entry(
            Domain::ConfigureV1,
            key,
            &Entry {
                trace: Vec::new(),
                blobs: Vec::new(),
                payload: changes_json(&changes),
            },
        );
    }
    Ok(changes)
}

fn vcvars_arch<'a>(machine: &[u8], requested: Option<&'a str>) -> (&'a str, &'a str) {
    let native = match machine.to_ascii_lowercase().as_slice() {
        b"arm64" | b"aarch64" => "arm64",
        b"x86" | b"i386" | b"i686" => "x86",
        _ => "x64",
    };
    let target = requested.unwrap_or(native);
    let arch = match (native, target) {
        ("x64", "arm64") => "x64_arm64",
        ("x86", "arm64") => "x86_arm64",
        ("x86", "x64") => "x86_x64",
        ("x64", "x86") => "x64_x86",
        _ => target,
    };
    (target, arch)
}

fn cmd_path(bytes: &[u8]) -> Result<&str, String> {
    let path = std::str::from_utf8(bytes).map_err(|_| "cmd requires a UTF-8 path.")?;
    if path.contains(['"', '%']) || path.chars().any(char::is_control) {
        return Err("A tool path contains characters that cmd cannot pass safely.".into());
    }
    Ok(path)
}

fn parse_windows_environment(bytes: &[u8]) -> Result<Environment, String> {
    let value = wefti_json::parse(bytes, &wefti_json::ReadOptions::default())
        .map_err(|error| format!("Cannot read the toolchain environment. {error}"))?;
    let entries = value.as_object().ok_or("Invalid toolchain environment.")?;
    entries
        .iter()
        .filter(|(key, _)| !key.starts_with(b"="))
        .map(|(key, value)| {
            let value = value
                .as_bytes()
                .filter(|value| !value.contains(&0))
                .ok_or("Invalid toolchain environment value.")?;
            if key.is_empty() || key.contains(&b'=') || key.contains(&0) {
                return Err("Invalid toolchain environment name.".into());
            }
            Ok((key.to_ascii_uppercase().into(), value.into()))
        })
        .collect()
}

fn changes_json(changes: &Changes) -> Value {
    Value::object_from(
        changes
            .iter()
            .map(|(key, value)| (key.clone(), value.to_json())),
    )
}

fn decode_changes(payload: &Value) -> Option<Changes> {
    payload
        .as_object()?
        .iter()
        .map(|(key, value)| {
            if key.is_empty() || key.contains(&b'=') || key.contains(&0) {
                return None;
            }
            let update = match value {
                Value::Null => None,
                Value::String(text) if !text.contains(&0) => Some(text.clone()),
                _ => return None,
            };
            Some((key.clone(), update))
        })
        .collect()
}

fn render(changes: &Changes, format: Option<Format>) -> Result<BString, String> {
    if matches!(format, Some(Format::Json)) {
        let mut output = write_compact(&changes_json(changes));
        output.push(b'\n');
        return Ok(output);
    }
    let mut output = BString::default();
    for (name, value) in changes {
        let text = value
            .as_ref()
            .map(|value| value.as_slice())
            .unwrap_or_default();
        let valid_identifier = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
        if format.is_some()
            && (!name.iter().all(valid_identifier)
                || !name.first().is_some_and(|first| !first.is_ascii_digit()))
        {
            return Err(format!(
                "Cannot export the environment variable {name:?}. Use --json."
            ));
        }
        match format {
            Some(Format::Posix) => {
                if value.is_some() {
                    output.extend_from_slice(format!("export {name}='").as_bytes());
                    for byte in text {
                        if *byte == b'\'' {
                            output.extend_from_slice(b"'\\''");
                        } else {
                            output.push(*byte);
                        }
                    }
                    output.push(b'\'');
                } else {
                    output.extend_from_slice(format!("unset {name}").as_bytes());
                }
            }
            Some(Format::Pwsh) => {
                let text = std::str::from_utf8(text)
                    .map_err(|_| format!("Cannot export {name} as UTF-8."))?;
                if value.is_some() {
                    let mut literal = String::with_capacity(text.len());
                    for character in text.chars() {
                        if matches!(character, '\'' | '‘' | '’' | '‚' | '‛') {
                            literal.push(character);
                        }
                        literal.push(character);
                    }
                    output.extend_from_slice(format!("$env:{name} = '{literal}'").as_bytes());
                } else {
                    output.extend_from_slice(
                        format!("Remove-Item Env:{name} -ErrorAction SilentlyContinue").as_bytes(),
                    );
                }
            }
            Some(Format::Cmd) => {
                if text
                    .iter()
                    .any(|byte| matches!(byte, b'\r' | b'\n' | b'"' | b'%'))
                {
                    return Err(format!("Cannot export {name} safely in cmd. Use --json."));
                }
                output.extend_from_slice(format!("set \"{name}=").as_bytes());
                output.extend_from_slice(text);
                output.push(b'"');
            }
            None => {
                if value.is_some() {
                    output.extend_from_slice(format!("{name}=").as_bytes());
                    output.extend_from_slice(text);
                } else {
                    output.extend_from_slice(format!("unset {name}").as_bytes());
                }
            }
            Some(Format::Json) => {}
        }
        output.push(b'\n');
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wefti_host::{HostResult, PureHost, RunOutput};

    fn fixture(system: &str) -> HostResult<Arc<PureHost>> {
        let work = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = Arc::new(PureHost::new(work.to_path_buf(), work.join("wefti")));
        let mut identity = host.system();
        identity.sysname = system.into();
        identity.machine = "x86_64".into();
        host.set_system(identity)?;
        Ok(host)
    }

    fn invoke(host: &Arc<PureHost>, args: &[&str]) -> i32 {
        run(
            None,
            &args.iter().copied().map(BString::from).collect::<Vec<_>>(),
            Arc::clone(host) as Arc<dyn Host>,
        )
    }

    fn json(host: &PureHost) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(wefti_json::parse(
            &host.stream_bytes(Stream::Stdout),
            &wefti_json::ReadOptions::default(),
        )?)
    }

    #[test]
    fn linux_detects_tools_and_preserves_search_paths() -> Result<(), Box<dyn std::error::Error>> {
        let host = fixture("Linux")?;
        let tools = host.initial_cwd().join("tools");
        host.env_set(b"PATH", Some(&path::from_native(&tools)));
        host.env_set(b"CXX", Some(b"custom-c++ -flag"));
        host.env_set(b"PKG_CONFIG_PATH", Some(b"/packages"));
        host.env_set(b"CMAKE_PREFIX_PATH", Some(b"/prefix"));
        for tool in ["clang", "gcc", "ninja", "make"] {
            host.seed_file(&tools.join(tool), b"")?;
            host.set_permissions(&tools.join(tool), 0o755)?;
        }
        assert_eq!(invoke(&host, &["--json"]), 0);
        let env = json(&host)?;
        for (key, file) in [("CC", "clang"), ("NINJA", "ninja"), ("MAKE", "make")] {
            assert_eq!(
                env.get(key).and_then(Value::as_bytes),
                Some(path::from_native(&tools.join(file)).as_slice())
            );
        }
        assert_eq!(
            env.get("CXX").and_then(Value::as_str),
            Some("custom-c++ -flag")
        );
        assert_eq!(
            env.get("PKG_CONFIG_PATH").and_then(Value::as_str),
            Some("/packages")
        );
        assert_eq!(
            env.get("CMAKE_PREFIX_PATH").and_then(Value::as_str),
            Some("/prefix")
        );
        Ok(())
    }

    #[test]
    fn macos_detects_sdk_developer_directory_and_compilers()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = fixture("Darwin")?;
        host.env_set(b"CC", Some(b"preferred-clang"));
        host.set_command_handler(|_, request, _| {
            let [cmd] = request.pipeline.as_slice() else {
                return Err(wefti_host::HostError::unsupported("Expected one command."));
            };
            let request_args = cmd
                .args
                .iter()
                .map(|value| value.as_slice())
                .collect::<Vec<_>>();
            let stdout: &[u8] = match (cmd.program.as_slice(), request_args.as_slice()) {
                (b"xcode-select", [b"-p"]) => b"/Xcode/Developer\n",
                (b"xcrun", [b"--show-sdk-path"]) => {
                    assert!(
                        request
                            .env
                            .contains(&("DEVELOPER_DIR".into(), "/Xcode/Developer".into()))
                    );
                    b"/Xcode/MacOSX.sdk\n"
                }
                (b"xcrun", [b"--find", b"clang++"]) => b"/Xcode/clang++\n",
                _ => return Err(wefti_host::HostError::unsupported("Unexpected command.")),
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: stdout.to_vec(),
                stderr: Vec::new(),
            })
        })?;
        assert_eq!(invoke(&host, &["--json"]), 0);
        let env = json(&host)?;
        for (key, value) in [
            ("SDKROOT", "/Xcode/MacOSX.sdk"),
            ("DEVELOPER_DIR", "/Xcode/Developer"),
            ("CC", "preferred-clang"),
            ("CXX", "/Xcode/clang++"),
        ] {
            assert_eq!(env.get(key).and_then(Value::as_str), Some(value));
        }
        Ok(())
    }

    #[test]
    fn windows_diffs_case_insensitively_and_invalidates_the_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = fixture("Windows")?;
        let root = host.initial_cwd();
        let install = root.join("Visual Studio");
        let batch = install.join("VC/Auxiliary/Build/vcvarsall.bat");
        host.seed_file(&batch, b"first")?;
        let profile = root.join("profile");
        host.create_dir_all(&profile)?;
        host.env_set(b"LOCALAPPDATA", Some(&path::from_native(&profile)));
        host.env_set(b"Path", Some(b"base-path"));
        host.env_set(b"Remove", Some(b"value"));
        host.env_set(b"KeEP", Some(b"base"));
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        host.set_command_handler(move |_, req, _| {
            let [cmd] = req.pipeline.as_slice() else {
                return Err(wefti_host::HostError::unsupported("Expected one command."));
            };
            let stdout = if cmd.program == "vswhere.exe" {
                write_compact(&Value::array_from([Value::object_from([
                    (
                        "installationPath",
                        Value::string(path::from_native_cmake(&install)),
                    ),
                    ("installationVersion", Value::string("17.14.2")),
                ])]))
                .into()
            } else {
                assert_eq!(cmd.program, "cmd.exe");
                assert!(
                    cmd.args
                        .iter()
                        .any(|arg| arg.to_string().contains("x64_arm64 >nul &&")
                            && arg.to_string().ends_with(DUMP_ENV))
                );
                handler_calls.fetch_add(1, Ordering::Relaxed);
                write_compact(&Value::object_from([
                    ("Path", Value::string("tool-path;base-path")),
                    ("KEEP", Value::string("base")),
                    ("INCLUDE", Value::string(r"C:\SDK & tools\include")),
                    ("LOCALAPPDATA", Value::string(path::from_native(&profile))),
                    ("MULTILINE", Value::string("FOO=bar\nFAKE=baz")),
                ]))
                .into()
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout,
                stderr: Vec::new(),
            })
        })?;
        let args = ["--arch", "arm64", "--vs", "17.14", "--json"];
        assert_eq!(
            invoke(&host, &args),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        let env = json(&host)?;
        assert_eq!(
            env.get("PATH").and_then(Value::as_str),
            Some("tool-path;base-path")
        );
        assert_eq!(env.get("REMOVE"), Some(&Value::Null));
        assert_eq!(
            env.get("MULTILINE").and_then(Value::as_str),
            Some("FOO=bar\nFAKE=baz")
        );
        assert!(env.get("FAKE").is_none());
        assert!(env.get("KEEP").is_none());
        assert_eq!(
            env.get("INCLUDE").and_then(Value::as_str),
            Some("C:\\SDK & tools\\include")
        );
        assert_eq!(invoke(&host, &args), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        host.seed_file(&batch, b"new digest")?;
        assert_eq!(invoke(&host, &args), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        host.env_set(b"Path", Some(b"changed base path"));
        assert_eq!(invoke(&host, &args), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        Ok(())
    }

    #[test]
    fn windows_defaults_to_native_arm64_for_uppercase_machine_name() {
        assert_eq!(vcvars_arch(b"ARM64", None), ("arm64", "arm64"));
        assert_eq!(vcvars_arch(b"AMD64", Some("arm64")), ("arm64", "x64_arm64"));
        assert_eq!(vcvars_arch(b"i686", None), ("x86", "x86"));
    }

    #[test]
    fn internal_dump_preserves_multiline_values() -> Result<(), Box<dyn std::error::Error>> {
        let host = fixture("Windows")?;
        host.env_set(b"MULTILINE", Some(b"FOO=bar\r\nFAKE=baz\n"));
        assert_eq!(invoke(&host, &[DUMP_ENV]), 0);
        let value = json(&host)?;
        assert_eq!(
            value.get("MULTILINE").and_then(Value::as_str),
            Some("FOO=bar\r\nFAKE=baz\n")
        );
        assert!(value.get("FAKE").is_none());
        Ok(())
    }

    #[test]
    fn shell_exports_quote_values_and_remove_variables() -> HostResult<()> {
        for (shell, expected) in [
            ("bash", "export CC='a'\\''b & c'\n"),
            ("zsh", "export CC='a'\\''b & c'\n"),
            ("sh", "export CC='a'\\''b & c'\n"),
            ("pwsh", "$env:CC = 'a''b & c'\n"),
            ("cmd", "set \"CC=a'b & c\"\n"),
        ] {
            let host = fixture("Linux")?;
            host.env_set(b"CC", Some(b"a'b & c"));
            assert_eq!(invoke(&host, &["--shell", shell]), 0);
            assert_eq!(host.stream_bytes(Stream::Stdout), expected);
        }
        let quoted = Changes::from([("CC".into(), Some("curly ’quote’".into()))]);
        assert_eq!(
            render(&quoted, Some(Format::Pwsh)).ok(),
            Some("$env:CC = 'curly ’’quote’’'\n".into())
        );
        let removed = Changes::from([("REMOVED".into(), None)]);
        assert_eq!(
            render(&removed, Some(Format::Posix)).ok(),
            Some("unset REMOVED\n".into())
        );
        assert_eq!(
            render(&removed, Some(Format::Cmd)).ok(),
            Some("set \"REMOVED=\"\n".into())
        );
        assert!(
            render(
                &Changes::from([("X".into(), Some("%X%".into()))]),
                Some(Format::Cmd)
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn command_inherits_streams_and_returns_exact_exit_code() -> HostResult<()> {
        let host = fixture("Linux")?;
        host.env_set(b"CC", Some(b"custom-compiler"));
        host.env_set(b"KEEP", Some(b"yes"));
        host.set_command_handler(|_, req, _| {
            assert_eq!(
                req.pipeline,
                [CommandSpec {
                    program: "child".into(),
                    args: vec!["--help".into()]
                }]
            );
            assert_eq!(req.stdin, Input::Inherit);
            assert_eq!(req.stdout, Output::Inherit);
            assert_eq!(req.stderr, Output::Inherit);
            assert!(req.env.contains(&("CC".into(), "custom-compiler".into())));
            assert!(req.env.contains(&("KEEP".into(), "yes".into())));
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(37)],
                ..RunOutput::default()
            })
        })?;
        assert_eq!(invoke(&host, &["--", "child", "--help"]), 37);
        assert!(host.stream_bytes(Stream::Stdout).is_empty());
        Ok(())
    }

    #[test]
    fn rejects_invalid_arguments() -> HostResult<()> {
        let host = fixture("Linux")?;
        for args in [
            &["--arch", "invalid"][..],
            &["--arch", "x64"],
            &["--vs"],
            &["--shell", "fish"],
            &["--json", "--shell", "bash"],
            &["--"],
        ] {
            assert_eq!(invoke(&host, args), 2, "{args:?}");
        }
        assert_eq!(invoke(&host, &["--help"]), 0);
        Ok(())
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! `wefti self-update` native subcommand.
//!
//! The command finds the newest release from the `SHA256SUMS.txt` file of the
//! release, so it needs no GitHub API. It downloads the archive for this platform
//! with the system `curl`, checks the SHA-256 digest, extracts the archive into a
//! private staging directory, runs the new binary, and only then swaps the files.
//! If a step fails, the command tries to restore the old files. It keeps backups
//! that it cannot restore.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;

use wefti_archive::{ExtractOptions, extract_archive};
use wefti_base::BString;
use wefti_base::curl::{CurlConfig, CurlOption};
use wefti_base::hash::HashAlgo;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, RunRequest, Stream,
    WriteMode, path,
};

use crate::unused_cmd::option_value;

#[cfg(test)]
mod tests;

const HELP: &str = "\
Usage: wefti self-update [--check] [--version <v>] [--force] [--help]

Update this copy of Wefti to the newest release.
Wefti downloads the release archive for this platform and checks its SHA-256 digest.
It then runs the new binary and replaces the installed files. If a step fails,
Wefti tries to restore the old files and keeps any backups it cannot restore.

  --check          Show the current and the latest version and change nothing.
  --version <v>    Install this release, for example 0.3.1 or v0.3.1.
  --force          Install again when the version is the same,
                   install an older latest release,
                   or replace share/cmake-4.5 data that Wefti did not create.
  -h, --help       Show this help.

If a package manager installed Wefti, use that package manager instead.

Exit status
  0  The install is up to date, or the update finished.
  1  The update failed.
  2  The arguments are not valid.
";

/// Version of this binary.
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Base URL of the GitHub releases.
const RELEASES_URL: &str = "https://github.com/wefti/wefti/releases";
/// Name of the digest file of a release.
const SUMS_NAME: &str = "SHA256SUMS.txt";
/// Largest digest file that the command reads, in bytes.
const SUMS_LIMIT: usize = 1 << 20;
/// Largest archive that the command downloads, in bytes.
const ARCHIVE_LIMIT: u64 = 512 << 20;
/// Seconds that curl waits to connect.
const CONNECT_TIMEOUT_SECS: u64 = 20;
/// Seconds that curl takes for the digest file.
const SUMS_TIMEOUT_SECS: u64 = 120;
/// Seconds that curl takes for the archive.
const ARCHIVE_TIMEOUT_SECS: u64 = 900;
/// Time that a version check of a binary can take.
const SMOKE_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest output that a version check reads, in bytes.
const SMOKE_OUTPUT_LIMIT: usize = 64 * 1024;
/// Directory in the prefix where the update works.
const STAGING_NAME: &str = ".wefti-update";
/// Lock file in the prefix.
const LOCK_NAME: &str = ".wefti-update.lock";
/// File that marks data that Wefti manages.
const MARKER_NAME: &str = ".wefti-managed";
/// Environment variables that curl needs.
const CURL_ENV: [&str; 8] = [
    "SystemRoot",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
];
/// Files outside `bin` and `share/cmake-4.5` that a release can replace.
const EXTRA_FILES: [&str; 6] = [
    "share/man/man1/wefti.1",
    "share/man/man1/ccmake.1",
    "share/bash-completion/completions/wefti",
    "share/zsh/site-functions/_wefti",
    "share/fish/vendor_completions.d/wefti.fish",
    "share/wefti/completions/wefti.ps1",
];
/// Data directory of the bundled CMake files, relative to the prefix.
const DATA_DIR: &str = "share/cmake-4.5";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    check: bool,
    force: bool,
    version: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

fn parse(args: &[BString]) -> Result<Invocation, String> {
    let mut options = Options {
        check: false,
        force: false,
        version: None,
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_slice() {
            b"-h" | b"--help" => return Ok(Invocation::Help),
            b"--check" => options.check = true,
            b"--force" => options.force = true,
            other => {
                if let Some(value) = option_value(other, &[b"--version"], &mut rest) {
                    let text = String::from_utf8_lossy(value?.as_slice()).into_owned();
                    options.version = Some(normalize_version(&text).ok_or_else(|| {
                        format!("{text} is not a release version. Use a version such as 0.3.1.")
                    })?);
                } else {
                    return Err(format!(
                        "Unknown argument {}.",
                        String::from_utf8_lossy(other)
                    ));
                }
            }
        }
    }
    Ok(Invocation::Run(options))
}

/// Return a release version without its leading `v`, or `None` if the text is not a version.
///
/// The accepted form is `MAJOR.MINOR.PATCH`, optionally followed by `-` or `+` and
/// letters, digits, dots, plus signs, or hyphens.
fn normalize_version(text: &str) -> Option<String> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let (numbers, tail) = match text.find(['-', '+']) {
        Some(at) => (text.get(..at)?, text.get(at + 1..)?),
        None => (text, "x"),
    };
    let parts: Vec<&str> = numbers.split('.').collect();
    let numeric = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    let tail_ok = !tail.is_empty()
        && tail
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte));
    (numeric && tail_ok && text.len() <= 64).then(|| text.to_owned())
}

/// Compare two release versions. A pre-release sorts before its release.
fn compare_versions(left: &str, right: &str) -> Ordering {
    fn split(text: &str) -> (Vec<u64>, Option<&str>) {
        let core_end = text.find(['-', '+']).unwrap_or(text.len());
        let core = text.get(..core_end).unwrap_or_default();
        let pre = text
            .get(core_end..)
            .and_then(|tail| tail.strip_prefix('-'))
            .map(|tail| tail.split('+').next().unwrap_or_default());
        let numbers = core
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect();
        (numbers, pre)
    }
    let (left_numbers, left_pre) = split(left);
    let (right_numbers, right_pre) = split(right);
    left_numbers
        .cmp(&right_numbers)
        .then_with(|| match (left_pre, right_pre) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => a.cmp(b),
        })
}

fn out(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stdout, text.as_bytes());
}

fn err(host: &dyn Host, text: &str) {
    host.write_out(Stream::Stderr, text.as_bytes());
}

fn fail(host: &dyn Host, message: &str) -> i32 {
    err(host, &format!("wefti self-update: {message}\n"));
    1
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

/// Release platform of this host.
struct Platform {
    target: &'static str,
    extension: &'static str,
}

fn platform(host: &dyn Host) -> Result<Platform, String> {
    let system = host.system();
    let sysname = system.sysname.to_ascii_lowercase();
    let machine = system.machine.to_ascii_lowercase();
    let arm = matches!(machine.as_slice(), b"arm64" | b"aarch64");
    let x86 = matches!(machine.as_slice(), b"x86_64" | b"amd64" | b"x64");
    let (target, extension) = match (sysname.as_slice(), arm, x86) {
        (b"darwin", true, _) => ("aarch64-apple-darwin", "tar.gz"),
        (b"darwin", _, true) => ("x86_64-apple-darwin", "tar.gz"),
        (b"linux", true, _) => ("aarch64-unknown-linux-gnu", "tar.gz"),
        (b"linux", _, true) => ("x86_64-unknown-linux-gnu", "tar.gz"),
        (b"windows", true, _) => ("aarch64-pc-windows-msvc", "zip"),
        (b"windows", _, true) => ("x86_64-pc-windows-msvc", "zip"),
        _ => {
            return Err(format!(
                "No release archive exists for {} on {}.",
                String::from_utf8_lossy(system.sysname.as_slice()),
                String::from_utf8_lossy(system.machine.as_slice())
            ));
        }
    };
    Ok(Platform { target, extension })
}

/// Return the package manager that owns a path and its upgrade command.
fn package_manager(path_text: &[u8]) -> Option<(&'static str, &'static str)> {
    let text: Vec<u8> = path_text
        .iter()
        .map(|byte| {
            if *byte == b'\\' {
                b'/'
            } else {
                byte.to_ascii_lowercase()
            }
        })
        .collect();
    let has = |needle: &[u8]| text.windows(needle.len()).any(|window| window == needle);
    if has(b"/cellar/") || has(b"/homebrew/") {
        Some(("Homebrew", "brew upgrade wefti"))
    } else if has(b"scoop/apps") {
        Some(("Scoop", "scoop update wefti"))
    } else if has(b"winget/packages") {
        Some(("WinGet", "winget upgrade Wefti.Wefti"))
    } else if has(b"/nix/store/") {
        Some(("Nix", "nix profile upgrade wefti"))
    } else if has(b"site-packages") {
        Some(("pip", "pip install -U wefti"))
    } else {
        None
    }
}

/// Return the resolved path of the running binary.
fn running_exe(host: &dyn Host) -> Result<PathBuf, String> {
    let exe = host
        .current_exe()
        .map_err(|_| "Cannot find the path of the running wefti binary.".to_owned())?;
    Ok(host.canonicalize(&exe).unwrap_or(exe))
}

/// Return the refusal text if a package manager owns the running binary.
fn refusal(host: &dyn Host) -> Option<String> {
    let raw = host.current_exe().ok()?;
    let resolved = host.canonicalize(&raw).ok();
    [Some(raw), resolved]
        .into_iter()
        .flatten()
        .find_map(|candidate| package_manager(path::from_native(&candidate).as_slice()))
        .map(|(name, command)| {
            format!(
                "This copy of Wefti belongs to {name}.\nUpdate it with this command.\n  {command}\n"
            )
        })
}

/// Where Wefti is installed.
struct Install {
    prefix: PathBuf,
    exe: PathBuf,
    engine_name: &'static str,
    windows: bool,
}

fn locate_install(host: &dyn Host) -> Result<Install, String> {
    let windows = is_windows(host);
    let engine_name = if windows { "wefti.exe" } else { "wefti" };
    let exe = running_exe(host)?;
    let bin_dir = exe
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "bin"))
        .ok_or_else(|| {
            "Wefti is not in a bin directory, so it cannot find its install prefix.".to_owned()
        })?
        .to_path_buf();
    if exe.file_name().is_none_or(|name| name != engine_name) {
        return Err(format!(
            "Run self-update from {engine_name} in {}.",
            show(&bin_dir)
        ));
    }
    let prefix = bin_dir
        .parent()
        .ok_or_else(|| "Wefti is not in a bin directory.".to_owned())?
        .to_path_buf();
    Ok(Install {
        prefix,
        exe,
        engine_name,
        windows,
    })
}

/// Run `wefti self-update`.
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
                &format!("wefti self-update: {message}\nRun wefti self-update --help for usage.\n"),
            );
            return 2;
        }
    };
    if let Some(text) = refusal(host) {
        err(host, &format!("wefti self-update: {text}"));
        return 1;
    }
    match update(host, &options) {
        Ok(()) => 0,
        Err(message) => fail(host, &message),
    }
}

/// One release archive that `SHA256SUMS.txt` lists.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Release {
    version: String,
    archive: String,
    sha256: String,
}

impl Release {
    fn package_dir(&self, platform: &Platform) -> String {
        format!("wefti-{}-{}", self.version, platform.target)
    }
}

/// Find the archive of `platform` in the text of a `SHA256SUMS.txt` file.
///
/// Each line holds a 64-digit hex digest and a file name, as `sha256sum` writes them.
/// Without `wanted`, all matching lines must name one version and one digest.
fn parse_sums(text: &str, platform: &Platform, wanted: Option<&str>) -> Result<Release, String> {
    let suffix = format!("-{}.{}", platform.target, platform.extension);
    let mut found: Vec<Release> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        let Some(version) = name
            .strip_prefix("wefti-")
            .and_then(|rest| rest.strip_suffix(suffix.as_str()))
        else {
            continue;
        };
        let digest_ok = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !digest_ok || normalize_version(version).as_deref() != Some(version) {
            continue;
        }
        if wanted.is_some_and(|wanted| wanted != version) {
            continue;
        }
        found.push(Release {
            version: version.to_owned(),
            archive: name.to_owned(),
            sha256: digest.to_ascii_lowercase(),
        });
    }
    let mut found = found.into_iter();
    let first = found.next().ok_or_else(|| match wanted {
        Some(version) => format!("Release {version} has no archive for {}.", platform.target),
        None => format!("The release has no archive for {}.", platform.target),
    })?;
    if found.any(|other| other != first) {
        return Err(format!(
            "{SUMS_NAME} lists more than one archive for {}.",
            platform.target
        ));
    }
    Ok(first)
}

fn find_curl(host: &dyn Host) -> Option<PathBuf> {
    let default = if is_windows(host) {
        "C:/Windows/System32/curl.exe"
    } else {
        "/usr/bin/curl"
    };
    let default = path::to_native(default.as_bytes());
    if host
        .metadata(&default, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
    {
        return Some(default);
    }
    path::executable_on_absolute_path(host, "curl")
}

fn curl_failure(code: Option<i32>) -> String {
    match code {
        Some(6) => "Curl could not find the server. Check your network.",
        Some(7) => "Curl could not connect. Check your network and proxy settings.",
        Some(22) => "The server has no such file. Check the version and your network.",
        Some(28) => "The request timed out.",
        Some(35 | 51 | 58..=60 | 77 | 83 | 90 | 91) => "Curl could not verify the TLS connection.",
        Some(63) => "The file is larger than the size limit.",
        _ => "Curl could not finish the download.",
    }
    .to_owned()
}

/// Download `url`. The bytes go to the file `output`, or to the return value when `output` is `None`.
fn download(
    host: &dyn Host,
    curl: &Path,
    url: &str,
    output: Option<&Path>,
    limit: u64,
    seconds: u64,
) -> Result<Vec<u8>, String> {
    let mut config = CurlConfig::default();
    config
        .push(CurlOption::Url, &[url.as_bytes()])
        .map_err(|_| "The download address is not valid.".to_owned())?;
    let mut args: Vec<BString> = [
        "--disable",
        "--globoff",
        "--silent",
        "--fail",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
    ]
    .into_iter()
    .map(BString::from)
    .collect();
    args.extend([
        BString::from(CONNECT_TIMEOUT_SECS.to_string()),
        BString::from("--max-time"),
        BString::from(seconds.to_string()),
        BString::from("--max-filesize"),
        BString::from(limit.to_string()),
    ]);
    if let Some(output) = output {
        args.extend([BString::from("--output"), path::from_native(output)]);
    }
    args.extend([BString::from("--config"), BString::from("-")]);
    let env = CURL_ENV
        .iter()
        .filter_map(|key| {
            host.env_get(key.as_bytes())
                .map(|value| (BString::from(*key), value))
        })
        .collect();
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: path::from_native(curl),
            args,
        }],
        cwd: curl
            .parent()
            .map_or_else(|| host.initial_cwd(), Path::to_path_buf),
        env,
        stdin: Input::Bytes(config.into_bytes()),
        stdout: if output.is_none() {
            Output::Capture
        } else {
            Output::Null
        },
        stderr: Output::Null,
        timeout: Some(Duration::from_secs(seconds + 10)),
        tee: false,
        default_error_mode: false,
    };
    let capture_limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let result = host
        .run_bounded(&request, capture_limit)
        .map_err(|_| "Wefti could not run curl.".to_owned())?;
    match result.results.as_slice() {
        [ProcessResult::Exited(0)] => Ok(result.stdout),
        [ProcessResult::Exited(code)] => Err(curl_failure(Some(*code))),
        [ProcessResult::TimedOut] => Err(curl_failure(Some(28))),
        [ProcessResult::SpawnFailed(_)] => Err("Wefti cannot start curl.".to_owned()),
        _ => Err(curl_failure(None)),
    }
}

/// Check that a version command reports the expected version.
fn smoke(host: &dyn Host, binary: &Path, version: &str) -> Result<(), String> {
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program: path::from_native(binary),
            args: vec![BString::from("--version")],
        }],
        cwd: binary
            .parent()
            .map_or_else(|| host.initial_cwd(), Path::to_path_buf),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(SMOKE_TIMEOUT),
        tee: false,
        default_error_mode: false,
    };
    let result = host
        .run_bounded(&request, SMOKE_OUTPUT_LIMIT)
        .map_err(|_| "The new binary did not run.".to_owned())?;
    if result.results.as_slice() != [ProcessResult::Exited(0)] {
        return Err("The new binary failed to run.".to_owned());
    }
    if reports_version(&result.stdout, version) {
        Ok(())
    } else {
        Err(format!("The new binary does not report version {version}."))
    }
}

fn reports_version(output: &[u8], version: &str) -> bool {
    let wanted = format!("wefti {version}");
    String::from_utf8_lossy(output).lines().any(|line| {
        let line = line.trim();
        line == wanted
            || line
                .strip_prefix(wanted.as_str())
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

fn update(host: &dyn Host, options: &Options) -> Result<(), String> {
    let platform = platform(host)?;
    let curl =
        find_curl(host).ok_or_else(|| "Wefti needs curl, and curl was not found.".to_owned())?;
    let sums_url = match &options.version {
        Some(version) => format!("{RELEASES_URL}/download/v{version}/{SUMS_NAME}"),
        None => format!("{RELEASES_URL}/latest/download/{SUMS_NAME}"),
    };
    let sums = download(
        host,
        &curl,
        &sums_url,
        None,
        SUMS_LIMIT as u64,
        SUMS_TIMEOUT_SECS,
    )?;
    let sums = String::from_utf8(sums).map_err(|_| format!("{SUMS_NAME} is not text."))?;
    let release = parse_sums(&sums, &platform, options.version.as_deref())?;

    let order = compare_versions(&release.version, CURRENT_VERSION);
    if options.check {
        out(
            host,
            &format!(
                "Current version  {CURRENT_VERSION}\nLatest version   {}\n{}\n",
                release.version,
                match order {
                    Ordering::Greater =>
                        "An update is available. Run wefti self-update to install it.",
                    Ordering::Equal => "Wefti is up to date.",
                    Ordering::Less => "Your version is newer than the latest release.",
                }
            ),
        );
        return Ok(());
    }
    let explicit = options.version.is_some();
    if !options.force {
        match order {
            Ordering::Equal => {
                out(host, &format!("Wefti {CURRENT_VERSION} is up to date.\n"));
                return Ok(());
            }
            Ordering::Less if !explicit => {
                out(
                    host,
                    &format!(
                        "The latest release is {}, which is older than your version {CURRENT_VERSION}.\nWefti changed nothing. Use --version or --force to install it.\n",
                        release.version
                    ),
                );
                return Ok(());
            }
            _ => {}
        }
    }

    let install = locate_install(host)?;
    out(
        host,
        &format!(
            "Updating Wefti from {CURRENT_VERSION} to {}.\n",
            release.version
        ),
    );
    let lock_path = install.prefix.join(LOCK_NAME);
    let _lock = host
        .lock_file(&lock_path, Some(Duration::ZERO))
        .map_err(|error| {
            if error.kind == std::io::ErrorKind::TimedOut {
                "Another self-update is running.".to_owned()
            } else {
                format!(
                    "Cannot write to {}. Check the permissions of the install directory.",
                    show(&install.prefix)
                )
            }
        })?;
    let staging = install.prefix.join(STAGING_NAME);
    let result = stage_and_swap(
        host,
        &install,
        &platform,
        &release,
        &curl,
        &staging,
        options.force,
    );
    result?;
    out(
        host,
        &format!(
            "Updated Wefti from {CURRENT_VERSION} to {}.\nTo check where this build came from, download {} and run\n  gh attestation verify {} --repo wefti/wefti\n",
            release.version, release.archive, release.archive
        ),
    );
    Ok(())
}

fn exists(host: &dyn Host, file: &Path) -> bool {
    host.metadata(file, Follow::No).is_ok()
}

fn checked_exists(host: &dyn Host, file: &Path) -> wefti_host::HostResult<bool> {
    match host.metadata_fresh(file, Follow::No) {
        Ok(_) => Ok(true),
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn kind_of(host: &dyn Host, file: &Path) -> Option<FileKind> {
    host.metadata(file, Follow::No).ok().map(|meta| meta.kind)
}

fn remove_any(host: &dyn Host, file: &Path) -> wefti_host::HostResult<()> {
    let result = match host.metadata(file, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Dir => host.remove_dir_all(file),
        Ok(_) => host.remove_file(file),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// A failed update. `backups_needed` is `true` when the staging directory holds the
/// only copy of an old file, so the command must keep it.
struct Failure {
    message: String,
    backups_needed: bool,
}

impl Failure {
    fn after_rollback(host: &dyn Host, message: String, placed: &[Placed]) -> Self {
        if rollback(host, placed) {
            Self {
                message: format!("{message} Wefti restored the old files."),
                backups_needed: false,
            }
        } else {
            Self {
                message,
                backups_needed: true,
            }
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            backups_needed: false,
        }
    }
}

/// Download, check, extract, and swap.
///
/// The staging directory goes away at the end, unless it holds backups that
/// the command could not put back.
fn stage_and_swap(
    host: &dyn Host,
    install: &Install,
    platform: &Platform,
    release: &Release,
    curl: &Path,
    staging: &Path,
    force: bool,
) -> Result<(), String> {
    prepare_staging(host, staging)?;
    let result = stage_inner(host, install, platform, release, curl, staging, force);
    finish_staging(host, staging, result)
}

fn finish_staging(
    host: &dyn Host,
    staging: &Path,
    result: Result<(), Failure>,
) -> Result<(), String> {
    match result {
        Err(failure) if failure.backups_needed => Err(format!(
            "{} Wefti could not restore every file. The old files are in {} and in .old files next to the binaries.",
            failure.message,
            show(&staging.join("backup"))
        )),
        other => {
            let _ = host.remove_dir_all(staging);
            other.map_err(|failure| failure.message)
        }
    }
}

fn stage_inner(
    host: &dyn Host,
    install: &Install,
    platform: &Platform,
    release: &Release,
    curl: &Path,
    staging: &Path,
    force: bool,
) -> Result<(), Failure> {
    let archive = staging.join(&release.archive);
    let url = format!(
        "{RELEASES_URL}/download/v{}/{}",
        release.version, release.archive
    );
    out(host, &format!("Downloading {}.\n", release.archive));
    download(
        host,
        curl,
        &url,
        Some(&archive),
        ARCHIVE_LIMIT,
        ARCHIVE_TIMEOUT_SECS,
    )?;
    let size = host
        .metadata(&archive, Follow::No)
        .map_err(|_| "The download left no file.".to_owned())?
        .len;
    if size > ARCHIVE_LIMIT {
        return Err("The archive is larger than the size limit."
            .to_owned()
            .into());
    }
    let digest = path::hash_file(host, &archive, HashAlgo::Sha256)
        .map_err(|_| "Cannot read the downloaded archive.".to_owned())?;
    if digest != release.sha256 {
        return Err(format!(
            "The SHA-256 digest of the archive does not match {SUMS_NAME}. Wefti did not change your install."
        )
        .into());
    }
    out(host, "The SHA-256 digest matches.\n");

    let extract_dir = staging.join("extract");
    host.create_dir_all(&extract_dir)
        .map_err(|_| "Cannot create the staging directory.".to_owned())?;
    let options = ExtractOptions {
        destination: extract_dir.clone(),
        ..ExtractOptions::default()
    };
    extract_archive(
        host,
        &archive,
        options.with_confined_links().without_names(),
    )
    .map_err(|error| format!("Cannot extract the archive. {}", error.message))?;
    let package = extract_dir.join(release.package_dir(platform));
    let staged_engine = package.join("bin").join(install.engine_name);
    if kind_of(host, &package) != Some(FileKind::Dir)
        || kind_of(host, &staged_engine) != Some(FileKind::File)
    {
        return Err(format!(
            "The archive has an unexpected layout. It needs {}/bin/{}.",
            release.package_dir(platform),
            install.engine_name
        )
        .into());
    }
    smoke(host, &staged_engine, &release.version)?;
    out(host, "The new binary runs and reports the right version.\n");

    let items = plan_items(host, install, &package, staging, force)?;
    // Keep a recovery marker even when Windows places every backup next to its binary.
    host.create_dir_all(&staging.join("backup"))
        .map_err(|_| "Cannot create the backup directory.".to_owned())?;
    let placed = swap_all(host, &items)?;
    if let Err(message) = smoke(host, &install.exe, &release.version) {
        return Err(Failure::after_rollback(host, message, &placed));
    }
    for item in &placed {
        if let Some(backup) = &item.backup {
            let _ = remove_any(host, backup);
        }
    }
    Ok(())
}

fn prepare_staging(host: &dyn Host, staging: &Path) -> Result<(), String> {
    let check = |file: &Path| {
        checked_exists(host, file).map_err(|error| format!("Cannot check {}. {error}", show(file)))
    };
    if check(staging)? {
        let backup = staging.join("backup");
        if check(&backup)? {
            return Err(format!(
                "An earlier update stopped early. Its backups are in {}. Restore or remove that directory, then run the update again.",
                show(staging)
            ));
        }
        host.remove_dir_all(staging)
            .map_err(|_| format!("Cannot remove the old staging directory {}.", show(staging)))?;
    }
    host.create_private_dir(staging)
        .map_err(|_| format!("Cannot create {}.", show(staging)))
}

/// One path that the update replaces.
struct Item {
    /// Replacement inside the extracted package.
    source: PathBuf,
    /// Installed path.
    target: PathBuf,
    /// Where the old content goes while the update runs.
    backup: PathBuf,
}

fn plan_items(
    host: &dyn Host,
    install: &Install,
    package: &Path,
    staging: &Path,
    force: bool,
) -> Result<Vec<Item>, String> {
    let backups = staging.join("backup");
    let mut items = Vec::new();
    let mut add = |relative: &Path, source: PathBuf, sibling_backup: bool| {
        let target = install.prefix.join(relative);
        let backup = if sibling_backup {
            let mut name = target.clone().into_os_string();
            name.push(".old");
            PathBuf::from(name)
        } else {
            backups.join(relative)
        };
        items.push(Item {
            source,
            target,
            backup,
        });
    };

    let old_data = install.prefix.join(DATA_DIR);
    let old_bin = install.prefix.join("bin");
    let marker_shim = marker_shim_digest(host, &old_data);
    let old_shim = install
        .windows
        .then(|| file_digest(host, &old_bin.join("wefti-shim.exe")))
        .flatten();
    let new_bin = package.join("bin");
    let mut names: Vec<_> = host
        .read_dir(&new_bin)
        .map_err(|_| "Cannot read the bin directory of the archive.".to_owned())?
        .into_iter()
        .filter(|entry| entry.kind == FileKind::File)
        .map(|entry| path::to_native(entry.name.as_slice()))
        .collect();
    names.sort();
    // The main binary moves last, so every helper is in place first.
    wefti_base::sort::sort_by_key_dyn(&mut names, |name| name == Path::new(install.engine_name));
    for name in names {
        if is_alias(&name)
            && (!install.windows
                || !owned_windows_alias(
                    host,
                    &old_bin.join(&name),
                    marker_shim.as_deref(),
                    old_shim.as_deref(),
                ))
        {
            // POSIX aliases are symlinks to the engine. Replacing the engine updates them.
            continue;
        }
        add(
            &Path::new("bin").join(&name),
            new_bin.join(&name),
            install.windows,
        );
    }

    let data = Path::new(DATA_DIR);
    let new_data = package.join(data);
    if kind_of(host, &new_data) == Some(FileKind::Dir) && exists(host, &old_data) {
        let marked = kind_of(host, &old_data.join(MARKER_NAME)) == Some(FileKind::File)
            && kind_of(host, &old_data) == Some(FileKind::Dir);
        if marked || force {
            write_marker(
                host,
                package,
                &new_data,
                install.windows,
                marker_shim.as_deref(),
            )?;
            add(data, new_data, false);
        } else {
            out(
                host,
                &format!(
                    "Kept {DATA_DIR} because Wefti did not create it. Use --force to replace it.\n"
                ),
            );
        }
    }

    for extra in EXTRA_FILES {
        let relative = Path::new(extra);
        let new_file = package.join(relative);
        if kind_of(host, &new_file) == Some(FileKind::File)
            && kind_of(host, &install.prefix.join(relative)) == Some(FileKind::File)
        {
            add(relative, new_file, false);
        }
    }
    Ok(items)
}

fn is_alias(name: &Path) -> bool {
    name.to_str()
        .map(str::to_ascii_lowercase)
        .is_some_and(|name| {
            matches!(
                name.strip_suffix(".exe").unwrap_or(&name),
                "cmake" | "ctest" | "cpack" | "ccmake" | "wefti-lsp"
            )
        })
}

fn file_digest(host: &dyn Host, file: &Path) -> Option<String> {
    (kind_of(host, file) == Some(FileKind::File))
        .then(|| path::hash_file(host, file, HashAlgo::Sha256).ok())
        .flatten()
}

fn marker_shim_digest(host: &dyn Host, data: &Path) -> Option<String> {
    let marker = host.read_regular(&data.join(MARKER_NAME), 4096).ok()?;
    let mut lines = std::str::from_utf8(&marker).ok()?.lines();
    if lines.next()? != "Managed by wefti." {
        return None;
    }
    lines
        .find_map(|line| line.strip_prefix("shim_sha256="))
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

fn owned_windows_alias(
    host: &dyn Host,
    file: &Path,
    marker_shim: Option<&str>,
    old_shim: Option<&str>,
) -> bool {
    file_digest(host, file).is_some_and(|digest| {
        marker_shim == Some(digest.as_str()) || old_shim == Some(digest.as_str())
    })
}

/// Write the ownership marker that the installer writes into managed data.
fn write_marker(
    host: &dyn Host,
    package: &Path,
    data: &Path,
    windows: bool,
    old_shim: Option<&str>,
) -> Result<(), String> {
    let verify = package.join("bin").join(if windows {
        "wefti-verify.exe"
    } else {
        "wefti-verify"
    });
    let mut text = String::from("Managed by wefti.\n");
    if kind_of(host, &verify) == Some(FileKind::File) {
        let digest = path::hash_file(host, &verify, HashAlgo::Sha256)
            .map_err(|_| "Cannot read wefti-verify in the archive.".to_owned())?;
        text.push_str(&format!("verify_sha256={digest}\n"));
    }
    if windows {
        let shim = package.join("bin/wefti-shim.exe");
        let digest = if kind_of(host, &shim) == Some(FileKind::File) {
            Some(
                path::hash_file(host, &shim, HashAlgo::Sha256)
                    .map_err(|_| "Cannot read wefti-shim.exe in the archive.".to_owned())?,
            )
        } else {
            old_shim.map(str::to_owned)
        };
        if let Some(digest) = digest {
            text.push_str(&format!("shim_sha256={digest}\n"));
        }
    }
    host.write(
        &data.join(MARKER_NAME),
        text.as_bytes(),
        WriteMode::Truncate,
    )
    .map_err(|_| "Cannot write the data marker.".to_owned())
}

/// A path that the update changed, with the information needed to restore it.
struct Placed {
    target: PathBuf,
    backup: Option<PathBuf>,
    installed: bool,
}

/// Move every replacement into place. On failure, undo the moves already done.
fn swap_all(host: &dyn Host, items: &[Item]) -> Result<Vec<Placed>, Failure> {
    let mut placed = Vec::new();
    for item in items {
        if let Err(message) = swap_item(host, item, &mut placed) {
            return Err(Failure::after_rollback(host, message, &placed));
        }
    }
    Ok(placed)
}

fn swap_item(host: &dyn Host, item: &Item, placed: &mut Vec<Placed>) -> Result<(), String> {
    let had_old = match host.metadata_fresh(&item.target, Follow::No) {
        Ok(_) => true,
        Err(error) if error.kind == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("Cannot inspect {}. {error}", show(&item.target))),
    };
    if let Some(parent) = item.target.parent() {
        host.create_dir_all(parent)
            .map_err(|_| format!("Cannot create {}.", show(parent)))?;
    }
    if had_old {
        if let Some(parent) = item.backup.parent() {
            host.create_dir_all(parent)
                .map_err(|_| format!("Cannot create {}.", show(parent)))?;
        }
        remove_any(host, &item.backup)
            .map_err(|_| format!("Cannot clear {}.", show(&item.backup)))?;
        host.rename(&item.target, &item.backup)
            .map_err(|_| format!("Cannot move {} aside.", show(&item.target)))?;
    }
    placed.push(Placed {
        target: item.target.clone(),
        backup: had_old.then(|| item.backup.clone()),
        installed: false,
    });
    host.rename(&item.source, &item.target)
        .map_err(|_| format!("Cannot install {}.", show(&item.target)))?;
    if let Some(current) = placed.last_mut() {
        current.installed = true;
    }
    Ok(())
}

/// Restore the old paths and remove newly installed paths.
fn rollback(host: &dyn Host, placed: &[Placed]) -> bool {
    let mut restored = true;
    for done in placed.iter().rev() {
        if done.installed && remove_any(host, &done.target).is_err() {
            restored = false;
            continue;
        }
        if let Some(backup) = &done.backup {
            restored &= host.rename(backup, &done.target).is_ok();
        }
    }
    restored
}

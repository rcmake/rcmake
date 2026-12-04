// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti audit` supply-chain integrity command.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wefti_base::{BString, Limits, list};
use wefti_diag::{SourceMap, source::SourceKind};
use wefti_fetch::{
    ArchiveCache, ContentHash, DeclaredEntry, GitEntry, LockEntry, LockFile, UrlEntry,
};
use wefti_gen_common::sbom::project::FoundPackage;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, RunRequest, Stream, path,
};
use wefti_json::{ParseBudget, Value, parse_bounded, write_styled};
use wefti_store::{Digest, Store, StoreConfig, StoreMode};
use wefti_syntax::{Argument, CommandInvocation, concrete::parse_concrete};

use super::sbom_cmd::{
    JSON_OPTIONS, ProjectTree, TreeOptions, load_lock, lock_names, option_value, read_optional,
};

const USAGE: &str =
    "Usage: wefti audit [<dir>] [--source <src_dir>] [--json] [--osv] [-h|--help]\n";
const MAX_DEPTH: usize = 16;
const MAX_FILES: usize = 256;
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_SOURCE_BYTES: u64 = 8 << 20;
const MAX_MODULE_DIRS: usize = 64;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(15);
const OSV_LIMIT: usize = 4 << 20;
const OSV_BATCH: usize = 100;
const MAX_OSV_QUERIES: usize = 1000;
const MAX_OSV_PAGES: usize = 4;

#[derive(Default)]
struct Options {
    tree: TreeOptions,
    json: bool,
    osv: bool,
}

impl Options {
    fn parse(args: &[BString]) -> Result<Option<Self>, &'static str> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_slice() {
                b"-h" | b"--help" => return Ok(None),
                b"--json" => options.json = true,
                b"--osv" => options.osv = true,
                b"--source" => {
                    options.tree.source = Some(
                        option_value(&mut args, "Specify a source directory after --source.")?
                            .clone(),
                    );
                }
                arg if !arg.starts_with(b"-")
                    && !arg.is_empty()
                    && options.tree.build.is_none() =>
                {
                    options.tree.build = Some(arg.into());
                }
                _ => return Err("Specify one build directory and use the options shown below."),
            }
        }
        Ok(Some(options))
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Severity {
    Error,
    Warning,
}

impl Severity {
    fn name(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warning => "Warning",
        }
    }
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Finding {
    severity: Severity,
    file: PathBuf,
    line: u32,
    code: &'static str,
    message: String,
    hint: &'static str,
}

type Findings = BTreeSet<Finding>;

struct Location<'a> {
    file: &'a Path,
    line: u32,
}

impl<'a> Location<'a> {
    fn file(file: &'a Path) -> Self {
        Self { file, line: 0 }
    }

    fn report(
        &self,
        findings: &mut Findings,
        severity: Severity,
        code: &'static str,
        message: impl Into<String>,
        hint: &'static str,
    ) {
        findings.insert(Finding {
            severity,
            file: self.file.to_path_buf(),
            line: self.line,
            code,
            message: message.into(),
            hint,
        });
    }

    fn error(
        &self,
        findings: &mut Findings,
        code: &'static str,
        message: impl Into<String>,
        hint: &'static str,
    ) {
        self.report(findings, Severity::Error, code, message, hint);
    }
}

pub(crate) fn run(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    let options = match Options::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            host.write_out(Stream::Stdout, USAGE.as_bytes());
            return 0;
        }
        Err(error) => {
            host.write_out(
                Stream::Stderr,
                format!("wefti audit: {error}\n{USAGE}").as_bytes(),
            );
            return 2;
        }
    };
    let mut findings = Findings::new();
    let offline = [b"WEFTI_OFFLINE".as_slice(), b"WEFTI_FETCH_OFFLINE"]
        .into_iter()
        .any(|name| host.env_get(name).is_some_and(|value| value == "1"));
    if options.osv && offline {
        Location::file(&host.initial_cwd()).error(
            &mut findings,
            "osv-offline",
            "--osv requires network access. WEFTI_OFFLINE=1 or WEFTI_FETCH_OFFLINE=1 disables access.",
            "Remove --osv for an offline audit.",
        );
    } else {
        match ProjectTree::load(host.as_ref(), &options.tree) {
            Ok(tree) => audit(host.as_ref(), &tree, options.osv, &mut findings),
            Err(error) => Location::file(&host.initial_cwd()).error(
                &mut findings,
                "project-read",
                error,
                "Check the build and source directory paths.",
            ),
        }
    }
    report(host.as_ref(), &findings, options.json)
}

fn report(host: &dyn Host, findings: &Findings, json: bool) -> i32 {
    use std::fmt::Write as _;

    let errors = findings
        .iter()
        .filter(|finding| finding.severity == Severity::Error)
        .count();
    let warnings = findings.len() - errors;
    if json {
        let items = findings
            .iter()
            .map(|finding| {
                Value::object_from([
                    (
                        "severity",
                        Value::string(finding.severity.name().to_ascii_lowercase()),
                    ),
                    ("file", Value::string(path::from_native(&finding.file))),
                    (
                        "line",
                        if finding.line == 0 {
                            Value::Null
                        } else {
                            Value::UInt(u64::from(finding.line))
                        },
                    ),
                    ("code", Value::string(finding.code)),
                    ("message", Value::string(finding.message.as_str())),
                    ("hint", Value::string(finding.hint)),
                ])
            })
            .collect();
        let mut output = write_styled(
            &Value::object_from([
                ("version", Value::UInt(1)),
                ("errors", Value::UInt(errors as u64)),
                ("warnings", Value::UInt(warnings as u64)),
                ("findings", Value::Array(items)),
            ]),
            "  ",
        );
        output.push(b'\n');
        host.write_out(Stream::Stdout, &output);
    } else {
        let mut output = String::new();
        let mut previous = None;
        for finding in findings {
            if previous != Some(finding.severity) {
                let _ = writeln!(output, "{} findings", finding.severity.name());
                previous = Some(finding.severity);
            }
            let line = if finding.line == 0 {
                String::new()
            } else {
                format!(":{}", finding.line)
            };
            let _ = writeln!(
                output,
                "  {}{line} [{}] {}\n    {}",
                finding.file.display(),
                finding.code,
                finding.message,
                finding.hint,
            );
        }
        let _ = writeln!(
            output,
            "Audit found {errors} errors and {warnings} warnings."
        );
        host.write_out(Stream::Stdout, output.as_bytes());
    }
    i32::from(errors != 0)
}

fn audit(host: &dyn Host, tree: &ProjectTree, osv: bool, findings: &mut Findings) {
    let mut config = StoreConfig::from_host(host);
    if let Some(dir) = host
        .env_get(b"WEFTI_FETCH_CACHE_DIR")
        .filter(|dir| !dir.is_empty())
    {
        config.root = super::resolve_cli_path(host, &dir);
        config.mode = StoreMode::ReadOnly;
    } else if config.mode != StoreMode::Off {
        config.mode = StoreMode::ReadOnly;
    }
    let store = match Store::new(host, config) {
        Ok(store) => store,
        Err(error) => {
            Location::file(&tree.build).error(
                findings,
                "cache-unavailable",
                error.to_string(),
                "Check the fetch cache directory path.",
            );
            return;
        }
    };
    let mut primary = None;
    let mut queries = BTreeSet::new();
    for file in tree.lock_paths() {
        match load_lock(host, &file) {
            Ok(Some(lock)) => {
                audit_lock(host, &store, &tree.build, &file, &lock, findings);
                if primary.is_none() {
                    if osv {
                        lock_queries(&lock, &file, &mut queries);
                    }
                    primary = Some(lock);
                }
            }
            Ok(None) => {}
            Err(error) => Location::file(&file).error(
                findings,
                "lock-invalid",
                error,
                "Regenerate the lockfile with valid Git commits and SHA-256 digests.",
            ),
        }
    }

    scan_project(host, tree, primary.as_ref(), findings);

    if osv {
        let trace = tree.build.join(wefti_api::FIND_TRACE_PATH);
        match tree.packages(host) {
            Ok(packages) => {
                let (_, cmake_root) = wefti_host::discover_cmake_root(host, None);
                let modules = cmake_root.map(|root| root.join("Modules"));
                for package in packages.into_iter().filter(|package| package.found) {
                    if let Some(query) = modules
                        .as_deref()
                        .and_then(|modules| package_query(&package, modules, &trace))
                    {
                        queries.insert(query);
                    }
                }
            }
            Err(error) => Location::file(&trace).error(
                findings,
                "trace-invalid",
                error,
                "Configure the project again to update the package trace.",
            ),
        }
        query_osv(host, queries, findings);
    }
}

fn http(value: &[u8]) -> bool {
    value
        .windows(7)
        .any(|part| part.eq_ignore_ascii_case(b"http://"))
}

fn check_http(location: &Location<'_>, plaintext: bool, findings: &mut Findings) {
    if plaintext {
        location.error(
            findings,
            "plaintext-url",
            "The source uses a plaintext HTTP URL.",
            "Use an HTTPS URL for this source.",
        );
    }
}

fn commit_sha(value: &[u8]) -> bool {
    value.len() == 40 && value.iter().all(u8::is_ascii_hexdigit)
}

fn after_keyword<'a>(args: &'a [Argument], keyword: &[u8]) -> Option<&'a [u8]> {
    let index = args.iter().position(|arg| arg.text.as_slice() == keyword)?;
    args.get(index + 1)
        .map(|arg| arg.text.as_slice())
        .filter(|value| !value.is_empty())
}

fn has_hash(value: &[u8]) -> bool {
    std::str::from_utf8(value).is_ok_and(|text| ContentHash::parse(text).is_ok())
}

fn valid_md5(value: &[u8]) -> bool {
    value.len() == 32 && value.iter().all(u8::is_ascii_hexdigit)
}

fn weak_hash(value: &[u8]) -> bool {
    let algorithm = value.split(|&byte| byte == b'=').next().unwrap_or_default();
    algorithm.eq_ignore_ascii_case(b"MD5") || algorithm.eq_ignore_ascii_case(b"SHA1")
}

fn source_options(args: &[Argument], fetch_content: bool) -> BTreeMap<&[u8], Vec<&[u8]>> {
    // Use the option names from the bundled ExternalProject parser.
    const KEYWORDS: &str = "
        PREFIX TMP_DIR STAMP_DIR LOG_DIR DOWNLOAD_DIR SOURCE_DIR BINARY_DIR INSTALL_DIR
        DOWNLOAD_COMMAND URL URL_HASH URL_MD5 DOWNLOAD_NAME DOWNLOAD_EXTRACT_TIMESTAMP
        DOWNLOAD_NO_EXTRACT DOWNLOAD_NO_PROGRESS TIMEOUT INACTIVITY_TIMEOUT HTTP_USERNAME
        HTTP_PASSWORD HTTP_HEADER TLS_VERSION TLS_VERIFY TLS_CAINFO NETRC NETRC_FILE
        GIT_REPOSITORY GIT_TAG GIT_REMOTE_NAME GIT_SUBMODULES GIT_SUBMODULES_RECURSE
        GIT_SHALLOW GIT_PROGRESS GIT_CONFIG GIT_REMOTE_UPDATE_STRATEGY SVN_REPOSITORY
        SVN_REVISION SVN_USERNAME SVN_PASSWORD SVN_TRUST_CERT HG_REPOSITORY HG_TAG
        CVS_REPOSITORY CVS_MODULE CVS_TAG UPDATE_COMMAND UPDATE_DISCONNECTED PATCH_COMMAND
        CONFIGURE_COMMAND CONFIGURE_ENVIRONMENT_MODIFICATION CMAKE_COMMAND CMAKE_GENERATOR
        CMAKE_GENERATOR_PLATFORM CMAKE_GENERATOR_TOOLSET CMAKE_GENERATOR_INSTANCE CMAKE_ARGS
        CMAKE_CACHE_ARGS CMAKE_CACHE_DEFAULT_ARGS SOURCE_SUBDIR CONFIGURE_HANDLED_BY_BUILD
        BUILD_COMMAND BUILD_ENVIRONMENT_MODIFICATION BUILD_IN_SOURCE BUILD_ALWAYS BUILD_BYPRODUCTS
        BUILD_JOB_SERVER_AWARE INSTALL_COMMAND INSTALL_ENVIRONMENT_MODIFICATION INSTALL_BYPRODUCTS
        INSTALL_JOB_SERVER_AWARE TEST_COMMAND TEST_ENVIRONMENT_MODIFICATION TEST_BEFORE_INSTALL
        TEST_AFTER_INSTALL TEST_EXCLUDE_FROM_MAIN LOG_DOWNLOAD LOG_UPDATE LOG_PATCH LOG_CONFIGURE
        LOG_BUILD LOG_INSTALL LOG_TEST LOG_MERGED_STDOUTERR LOG_OUTPUT_ON_FAILURE
        USES_TERMINAL_DOWNLOAD USES_TERMINAL_UPDATE USES_TERMINAL_PATCH USES_TERMINAL_CONFIGURE
        USES_TERMINAL_BUILD USES_TERMINAL_INSTALL USES_TERMINAL_TEST DEPENDS EXCLUDE_FROM_ALL
        STEP_TARGETS INDEPENDENT_STEP_TARGETS LIST_SEPARATOR EXTERNALPROJECT_INTERNAL_ARGUMENT_SEPARATOR
    ";
    let mut options = BTreeMap::<&[u8], Vec<&[u8]>>::new();
    let mut key = None;
    for value in args.iter().map(|arg| arg.text.as_slice()) {
        if fetch_content && value == b"FIND_PACKAGE_ARGS" {
            break;
        }
        if KEYWORDS
            .split_ascii_whitespace()
            .any(|word| word.as_bytes() == value)
            || (fetch_content
                && matches!(
                    value,
                    b"SYSTEM" | b"OVERRIDE_FIND_PACKAGE" | b"SUBBUILD_DIR"
                ))
        {
            key = Some(value);
            options.entry(value).or_default();
        } else if let Some(key) = key {
            options.entry(key).or_default().push(value);
        }
    }
    options
}

fn locked_archive(
    urls: &[std::borrow::Cow<'_, [u8]>],
    entry: Option<&LockEntry>,
    declared: Option<&DeclaredEntry>,
) -> bool {
    if let Some(LockEntry::Url(locked)) = entry {
        return urls
            .iter()
            .map(AsRef::as_ref)
            .eq(locked.urls.iter().map(|url| url.as_bytes()));
    }
    declared.is_some_and(|entry| {
        entry.sha256.as_deref().and_then(Digest::from_hex).is_some()
            && urls.iter().map(AsRef::as_ref).eq([entry.spec.as_bytes()])
    })
}

fn check_command(
    file: &Path,
    command: &CommandInvocation,
    lock: Option<&LockFile>,
    findings: &mut Findings,
) {
    let location = Location {
        file,
        line: command.line,
    };
    match command.lower.as_slice() {
        b"fetchcontent_declare" | b"externalproject_add" => {
            let Some((name, args)) = command.args.split_first() else {
                return;
            };
            let options = source_options(args, command.lower == "fetchcontent_declare");
            let has = |key: &[u8]| options.contains_key(key);
            let values = |key: &[u8]| options.get(key).map_or(&[][..], Vec::as_slice);
            let one = |key: &[u8]| match values(key) {
                [value] => Some(*value),
                _ => None,
            };
            check_http(
                &location,
                [
                    b"URL".as_slice(),
                    b"GIT_REPOSITORY",
                    b"SVN_REPOSITORY",
                    b"HG_REPOSITORY",
                ]
                .iter()
                .any(|key| values(key).iter().any(|url| http(url))),
                findings,
            );
            if (has(b"GIT_REPOSITORY") || has(b"GIT_TAG"))
                && !one(b"GIT_TAG").is_some_and(commit_sha)
            {
                location.error(
                    findings, "unpinned-git", "GIT_TAG must contain a literal full Git commit ID.",
                    "Set GIT_TAG to the 40-digit commit ID in wefti.lock. Use frozen mode to enforce the lock during configure.",
                );
            }
            if has(b"URL") {
                let urls: Vec<_> = values(b"URL")
                    .iter()
                    .flat_map(|url| list::iter(url, list::Empty::Drop))
                    .collect();
                let name = std::str::from_utf8(&name.text).ok();
                let entry = lock.and_then(|lock| lock.get(name?));
                let declared = lock.and_then(|lock| lock.declared.get(&name?.to_ascii_lowercase()));
                let hash = one(b"URL_HASH").filter(|value| has_hash(value));
                let md5 = one(b"URL_MD5").filter(|value| valid_md5(value));
                if has(b"URL_HASH") && hash.is_none()
                    || has(b"URL_MD5") && md5.is_none()
                    || hash.is_none() && md5.is_none() && !locked_archive(&urls, entry, declared)
                {
                    location.error(
                        findings, "unpinned-archive",
                        "The archive needs a literal hash or an exact match to the locked URL list.",
                        "Set URL_HASH to a literal SHA256=<digest>. If you use the lockfile, keep the same URLs in the same order.",
                    );
                } else if hash.map_or(md5.is_some(), weak_hash) {
                    location.report(
                        findings,
                        Severity::Warning,
                        "archive-weak-hash",
                        "The archive uses MD5 or SHA-1.",
                        "Set URL_HASH to SHA256=<digest>.",
                    );
                }
            }
        }
        b"file"
            if command
                .args
                .first()
                .is_some_and(|arg| arg.text == "DOWNLOAD") =>
        {
            check_http(
                &location,
                command.args.get(1).is_some_and(|arg| http(&arg.text)),
                findings,
            );
            let args = command.args.get(2..).unwrap_or_default();
            let expected_hash = after_keyword(args, b"EXPECTED_HASH");
            let hash = expected_hash.filter(|value| has_hash(value));
            let expected_md5 = after_keyword(args, b"EXPECTED_MD5");
            let md5 = expected_md5.filter(|value| valid_md5(value));
            if hash.is_none() && (md5.is_none() || expected_hash.is_some()) {
                location.error(
                    findings,
                    "download-no-hash",
                    "file(DOWNLOAD) needs a valid literal hash.",
                    "Set EXPECTED_HASH to SHA256=<digest>.",
                );
            } else if hash.map_or(md5.is_some(), weak_hash) {
                location.report(
                    findings,
                    Severity::Warning,
                    "download-weak-hash",
                    "file(DOWNLOAD) uses MD5 or SHA-1.",
                    "Use SHA-256 or a stronger hash.",
                );
            }
        }
        _ => {}
    }
}

struct ListFile {
    path: PathBuf,
    source_dir: PathBuf,
    depth: usize,
    module_dirs: Arc<[PathBuf]>,
}

fn within_project(host: &dyn Host, root: &Path, build: &Path, file: &Path) -> Result<bool, String> {
    let Ok(relative) = file.strip_prefix(root) else {
        return Ok(false);
    };
    if (root != build && file.starts_with(build))
        || relative.components().any(|part| {
            !matches!(part, Component::Normal(_))
                || part.as_os_str().to_str().is_some_and(|name| {
                    ["build", "_deps", ".git", "CMakeFiles"]
                        .iter()
                        .any(|excluded| name.eq_ignore_ascii_case(excluded))
                })
        })
    {
        return Ok(false);
    }
    match host.metadata_fresh(root, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Dir => {}
        Ok(_) => return Ok(false),
        Err(error) => return Err(format!("Cannot inspect {}. {error}", root.display())),
    }
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(part) = components.next() {
        current.push(part);
        let expected = if components.peek().is_some() {
            FileKind::Dir
        } else {
            FileKind::File
        };
        match host.metadata_fresh(&current, Follow::No) {
            Ok(meta) if meta.kind == expected => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("Cannot inspect {}. {error}", current.display())),
        }
    }
    Ok(true)
}

fn listfile_path(root: &Path, file: &ListFile, raw: &[u8]) -> Option<PathBuf> {
    let parent = file.path.parent()?;
    let mut arg = path::to_native(raw);
    for (prefix, value) in [
        (b"${CMAKE_CURRENT_LIST_DIR}".as_slice(), parent),
        (b"${CMAKE_CURRENT_SOURCE_DIR}", file.source_dir.as_path()),
        (b"${CMAKE_SOURCE_DIR}", root),
        (b"${PROJECT_SOURCE_DIR}", root),
    ] {
        if let Some(suffix) = raw
            .strip_prefix(prefix)
            .and_then(|suffix| suffix.strip_prefix(b"/"))
        {
            arg = value.join(path::to_native(suffix));
            break;
        }
    }
    let native = path::from_native(&arg);
    if [b"${".as_slice(), b"$<", b"$ENV{", b"$CACHE{"]
        .into_iter()
        .any(|marker| native.windows(marker.len()).any(|chunk| chunk == marker))
    {
        return None;
    }
    let mut result = PathBuf::new();
    for part in file.source_dir.join(arg).components() {
        match part {
            Component::ParentDir if result.parent().is_some() => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    Some(result)
}

fn referenced_listfiles(
    root: &Path,
    file: &ListFile,
    command: &CommandInvocation,
    module_dirs: &[PathBuf],
) -> Option<Vec<(PathBuf, PathBuf)>> {
    let Some(raw) = command.args.first().map(|arg| arg.text.as_slice()) else {
        return Some(Vec::new());
    };
    let path = listfile_path(root, file, raw)?;
    Some(match command.lower.as_slice() {
        b"add_subdirectory" => vec![(path.join("CMakeLists.txt"), path)],
        b"include" => {
            let mut candidates = vec![path];
            if !raw.contains(&b'/') && !raw.contains(&b'\\') && !raw.ends_with(b".cmake") {
                let module = path::to_native(&[raw, b".cmake"].concat());
                candidates.splice(0..0, module_dirs.iter().map(|dir| dir.join(&module)));
            }
            candidates
                .into_iter()
                .map(|path| (path, file.source_dir.clone()))
                .collect()
        }
        _ => Vec::new(),
    })
}

fn update_module_dirs(
    root: &Path,
    file: &ListFile,
    command: &CommandInvocation,
    dirs: &mut Vec<PathBuf>,
) -> bool {
    let args = match command.args.as_slice() {
        [name, args @ ..] if command.lower == "set" && name.text == "CMAKE_MODULE_PATH" => {
            dirs.clear();
            args
        }
        [op, name, args @ ..]
            if command.lower == "list"
                && name.text == "CMAKE_MODULE_PATH"
                && matches!(op.text.as_slice(), b"APPEND" | b"PREPEND") =>
        {
            args
        }
        _ => return true,
    };
    let new = args
        .iter()
        .take_while(|arg| !matches!(arg.text.as_slice(), b"CACHE" | b"PARENT_SCOPE"))
        .flat_map(|arg| list::iter(&arg.text, list::Empty::Drop))
        .filter_map(|arg| listfile_path(root, file, &arg));
    let mut new = new.take(MAX_MODULE_DIRS + 1).collect::<Vec<_>>();
    if new.len() + dirs.len() > MAX_MODULE_DIRS {
        return false;
    }
    if command
        .args
        .first()
        .is_some_and(|arg| arg.text == "PREPEND")
    {
        new.append(dirs);
        *dirs = new;
    } else {
        dirs.extend(new);
    }
    true
}

fn scan_project(
    host: &dyn Host,
    tree: &ProjectTree,
    lock: Option<&LockFile>,
    findings: &mut Findings,
) {
    let Ok(root) = host.canonicalize(&tree.source) else {
        Location::file(&tree.source).error(
            findings,
            "source-unavailable",
            "Cannot locate the project source directory.",
            "Specify the source directory with --source.",
        );
        return;
    };
    let build = host
        .canonicalize(&tree.build)
        .unwrap_or_else(|_| tree.build.clone());
    let root_file = root.join("CMakeLists.txt");
    let mut pending = VecDeque::from([ListFile {
        path: root_file.clone(),
        source_dir: root.clone(),
        depth: 0,
        module_dirs: Arc::from([]),
    }]);
    let mut visited = BTreeSet::new();
    let mut bytes_left = MAX_SOURCE_BYTES;
    while let Some(file) = pending.pop_front() {
        let location = Location::file(&file.path);
        if !visited.insert(file.path.clone()) {
            continue;
        }
        if visited.len() > MAX_FILES {
            location.error(
                findings,
                "source-limit",
                "The source file count exceeds the audit limit.",
                "Audit a smaller source tree.",
            );
            break;
        }
        match within_project(host, &root, &build, &file.path) {
            Ok(true) => {}
            Ok(false) if file.path != root_file => continue,
            Ok(false) => {
                location.error(
                    findings,
                    "source-unavailable",
                    "The source directory has no regular CMakeLists.txt file.",
                    "Specify the source directory with --source.",
                );
                continue;
            }
            Err(error) => {
                location.error(
                    findings,
                    "source-read",
                    error,
                    "Check the file permissions.",
                );
                continue;
            }
        }
        if file.depth > MAX_DEPTH || bytes_left == 0 {
            location.error(
                findings,
                "source-limit",
                "The source depth or size exceeds the audit limit.",
                "Audit a smaller source tree.",
            );
            continue;
        }
        let bytes = match read_optional(host, &file.path, MAX_FILE_BYTES.min(bytes_left)) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(error) => {
                location.error(
                    findings,
                    "source-read",
                    error,
                    "Check the file permissions and size.",
                );
                continue;
            }
        };
        bytes_left -= bytes.len() as u64;
        let bytes: Arc<[u8]> = bytes.into();
        let mut sources = SourceMap::default();
        let Some(source) = sources.add(
            path::from_native(&file.path),
            SourceKind::File,
            Arc::clone(&bytes),
        ) else {
            continue;
        };
        let parsed = match parse_concrete(&bytes, source, SourceKind::File, &Limits::fuzz()) {
            Ok(parsed) => parsed,
            Err((error, _)) => {
                Location {
                    file: &file.path,
                    line: error.line,
                }
                .error(
                    findings,
                    "source-syntax",
                    "Cannot parse the CMake listfile.",
                    "Correct the CMake syntax.",
                );
                continue;
            }
        };
        let mut module_dirs = file.module_dirs.to_vec();
        for command in parsed.list_file.commands.iter() {
            check_command(&file.path, command, lock, findings);
            if !update_module_dirs(&root, &file, command, &mut module_dirs) {
                location.error(
                    findings,
                    "source-limit",
                    "The module directory count exceeds the audit limit.",
                    "Reduce the number of module directories.",
                );
                return;
            }
            if matches!(command.lower.as_slice(), b"include" | b"add_subdirectory") {
                let Some(references) = referenced_listfiles(&root, &file, command, &module_dirs)
                else {
                    Location {
                        file: &file.path,
                        line: command.line,
                    }
                    .report(
                        findings,
                        Severity::Warning,
                        "source-unresolved-include",
                        "Static audit cannot resolve the path to this listfile.",
                        "Use a literal path or audit the referenced listfile separately.",
                    );
                    continue;
                };
                for (path, source_dir) in references {
                    match within_project(host, &root, &build, &path) {
                        Ok(true) => {
                            if !visited.contains(&path)
                                && !pending.iter().any(|queued| queued.path == path)
                            {
                                pending.push_back(ListFile {
                                    path,
                                    source_dir,
                                    depth: file.depth + 1,
                                    module_dirs: module_dirs.clone().into(),
                                });
                            }
                            break;
                        }
                        Ok(false) => {}
                        Err(error) => Location::file(&path).error(
                            findings,
                            "source-read",
                            error,
                            "Check the file permissions.",
                        ),
                    }
                }
                if pending.len() > MAX_FILES {
                    location.error(
                        findings,
                        "source-limit",
                        "The source file count exceeds the audit limit.",
                        "Audit a smaller source tree.",
                    );
                    return;
                }
            }
        }
    }
}

fn audit_lock(
    host: &dyn Host,
    store: &Store<'_>,
    build: &Path,
    file: &Path,
    lock: &LockFile,
    findings: &mut Findings,
) {
    let location = Location::file(file);
    let build_cache = build.join("CMakeFiles/wefti");
    for name in lock_names(lock) {
        if let Some(declared) = lock.declared.get(&name) {
            check_http(&location, http(declared.spec.as_bytes()), findings);
        }
        match lock.get(&name) {
            Some(LockEntry::Git(git)) => {
                check_http(&location, http(git.repository.as_bytes()), findings);
                if !commit_sha(git.commit.as_bytes()) {
                    location.error(
                        findings,
                        "lock-invalid",
                        "The lockfile has an invalid Git commit ID.",
                        "Regenerate the lockfile with full Git commit IDs.",
                    );
                } else if [store.root(), &build_cache]
                    .into_iter()
                    .filter(|root| root.is_absolute())
                    .find_map(|root| verify_mirror(host, root, git))
                    == Some(false)
                {
                    location.error(
                        findings,
                        "cache-git-integrity",
                        format!("The cached Git mirror for {name} failed verification."),
                        "Replace the damaged mirror with a verified copy.",
                    );
                }
            }
            Some(LockEntry::Url(archive)) => {
                check_http(
                    &location,
                    archive.urls.iter().any(|url| http(url.as_bytes())),
                    findings,
                );
                if !verify_archive(host, store, archive) {
                    location.error(
                        findings,
                        "cache-digest-mismatch",
                        format!(
                            "The cached archive for {name} failed SHA-256 or size verification."
                        ),
                        "Replace the damaged archive with a verified copy.",
                    );
                }
            }
            None => {}
        }
    }
}

fn verify_archive(host: &dyn Host, store: &Store<'_>, archive: &UrlEntry) -> bool {
    let cache = ArchiveCache::new(host, store).cache_only();
    let hash = ContentHash::sha256(archive.sha256);
    for url in &archive.urls {
        match cache.lookup(url, &hash) {
            Ok(Some(bytes)) => return bytes.len() as u64 == archive.size,
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    true
}

fn child_env(host: &dyn Host) -> Vec<(BString, BString)> {
    [b"PATH".as_slice(), b"SystemRoot", b"WINDIR", b"PATHEXT"]
        .into_iter()
        .filter_map(|name| Some((name.into(), host.env_get(name)?)))
        .collect()
}

fn process(
    program: &str,
    args: Vec<BString>,
    cwd: PathBuf,
    env: Vec<(BString, BString)>,
    stdin: Input,
) -> RunRequest {
    RunRequest {
        pipeline: vec![CommandSpec {
            program: program.into(),
            args,
        }],
        cwd,
        env,
        stdin,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(PROCESS_TIMEOUT),
        tee: false,
        default_error_mode: false,
    }
}

fn verify_mirror(host: &dyn Host, cache: &Path, entry: &GitEntry) -> Option<bool> {
    let digest = Digest::hash(entry.repository.as_bytes());
    let mirror = cache.join("git").join(format!("{digest}.git"));
    match host.metadata(&mirror, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Dir => {}
        Err(error) if error.kind == ErrorKind::NotFound => return None,
        Ok(_) | Err(_) => return Some(false),
    }
    let env = child_env(host)
        .into_iter()
        .chain([
            ("GIT_ALLOW_PROTOCOL".into(), "".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                if cfg!(windows) { "NUL" } else { "/dev/null" }.into(),
            ),
            ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ])
        .collect::<Vec<_>>();
    let commit = BString::from(entry.commit.to_ascii_lowercase());
    let run = |args: Vec<BString>| {
        let args = [
            "--no-replace-objects".into(),
            "--git-dir".into(),
            path::from_native(&mirror),
        ]
        .into_iter()
        .chain(args)
        .collect();
        host.run_bounded(
            &process("git", args, cache.to_owned(), env.clone(), Input::Null),
            64 << 10,
        )
        .ok()
        .filter(|output| output.results == [ProcessResult::Exited(0)])
    };
    Some(
        run(vec!["cat-file".into(), "-t".into(), commit.clone()])
            .is_some_and(|output| output.stdout.trim_ascii() == b"commit")
            && run(vec![
                "fsck".into(),
                "--strict".into(),
                "--no-reflogs".into(),
                "--no-dangling".into(),
                commit,
            ])
            .is_some(),
    )
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum OsvKey {
    Commit(String),
    Package { name: &'static str, version: String },
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Query {
    key: OsvKey,
    file: PathBuf,
}

impl Query {
    fn json(&self) -> Value {
        match &self.key {
            OsvKey::Commit(commit) => {
                Value::object_from([("commit", Value::string(commit.as_str()))])
            }
            OsvKey::Package { name, version } => Value::object_from([
                (
                    "package",
                    Value::object_from([
                        ("ecosystem", Value::string("OSS-Fuzz")),
                        ("name", Value::string(*name)),
                    ]),
                ),
                ("version", Value::string(version.as_str())),
            ]),
        }
    }

    fn subject(&self) -> String {
        match &self.key {
            OsvKey::Commit(commit) => format!("Git commit {commit}"),
            OsvKey::Package { name, version } => format!("{name} {version}"),
        }
    }
}

fn package_query(package: &FoundPackage, modules: &Path, file: &Path) -> Option<Query> {
    // The bundled find modules identify these OSS-Fuzz projects.
    let (module, name) = match package.name.as_str() {
        "CURL" => ("FindCURL.cmake", "curl"),
        "PNG" => ("FindPNG.cmake", "libpng"),
        "OpenSSL" => ("FindOpenSSL.cmake", "openssl"),
        "ZLIB" => ("FindZLIB.cmake", "zlib"),
        _ => return None,
    };
    if package.mode.as_deref() != Some("module")
        || path::to_native(package.config_file.as_deref()?.as_bytes()) != modules.join(module)
    {
        return None;
    }
    let version = package.version.as_deref()?;
    if version.is_empty()
        || version.len() > 128
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b".-+".contains(&byte))
    {
        return None;
    }
    Some(Query {
        key: OsvKey::Package {
            name,
            version: version.into(),
        },
        file: file.into(),
    })
}

fn lock_queries(lock: &LockFile, file: &Path, queries: &mut BTreeSet<Query>) {
    for name in lock_names(lock) {
        let declared = lock.declared.get(&name);
        let git = match lock.get(&name) {
            Some(LockEntry::Git(git)) => Some(git),
            _ => None,
        };
        let commit = git
            .map(|git| git.commit.as_str())
            .or_else(|| declared.and_then(|entry| entry.pinned_commit.as_deref()));
        if let Some(commit) = commit.filter(|value| commit_sha(value.as_bytes())) {
            queries.insert(Query {
                key: OsvKey::Commit(commit.to_ascii_lowercase()),
                file: file.into(),
            });
        }
    }
}

fn query_osv(host: &dyn Host, queries: BTreeSet<Query>, findings: &mut Findings) {
    let queries = queries.into_iter().collect::<Vec<_>>();
    if queries.len() > MAX_OSV_QUERIES {
        Location::file(&host.initial_cwd()).error(
            findings,
            "osv-limit",
            "The project exceeds the OSV query limit.",
            "Audit a smaller dependency set.",
        );
        return;
    }
    for batch in queries.chunks(OSV_BATCH) {
        if let Err(message) = check_osv_batch(host, batch, findings) {
            Location::file(&host.initial_cwd()).error(
                findings,
                "osv-query-failed",
                message,
                "Check HTTPS access to api.osv.dev and run the audit again.",
            );
            return;
        }
    }
}

fn check_osv_batch(
    host: &dyn Host,
    batch: &[Query],
    findings: &mut Findings,
) -> Result<(), &'static str> {
    let mut pending: Vec<_> = batch.iter().map(|query| (query, None)).collect();
    for _ in 0..MAX_OSV_PAGES {
        let queries = pending
            .iter()
            .map(|(query, token): &(&Query, Option<String>)| {
                let mut value = query.json();
                if let (Value::Object(fields), Some(token)) = (&mut value, token) {
                    fields.insert("page_token".into(), Value::string(token.as_str()));
                }
                value
            })
            .collect();
        let response = request_osv(host, Value::Array(queries));
        let results = response
            .as_ref()
            .and_then(|value| value.get("results"))
            .and_then(Value::as_array)
            .filter(|results| {
                results.len() == pending.len() && results.iter().all(valid_osv_result)
            })
            .ok_or("OSV did not return a valid response.")?;
        let mut next = Vec::new();
        for ((query, previous_token), result) in pending.into_iter().zip(results) {
            if let Some(vulns) = result.get("vulns").and_then(Value::as_array) {
                for id in vulns.iter().filter_map(|vuln| vuln.get("id")?.as_str()) {
                    Location::file(&query.file).error(
                        findings, "osv-vulnerability", format!("OSV reports vulnerability {id} for {}.", query.subject()),
                        "Update the affected dependency and regenerate the lockfile or configure the project again.",
                    );
                }
            }
            if let Some(token) = result
                .get("next_page_token")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
            {
                if previous_token.as_deref() == Some(token) {
                    return Err("OSV repeated a page token.");
                }
                next.push((query, Some(token.to_owned())));
            }
        }
        if next.is_empty() {
            return Ok(());
        }
        pending = next;
    }
    Err("The OSV response exceeds the page limit.")
}

fn request_osv(host: &dyn Host, queries: Value) -> Option<Value> {
    let request = Value::object_from([("queries", queries)]);
    let args = [
        "--disable",
        "--silent",
        "--fail",
        "--proto",
        "=https",
        "--max-time",
        "15",
        "--max-filesize",
        "4194304",
        "--header",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
        "https://api.osv.dev/v1/querybatch",
    ]
    .into_iter()
    .map(BString::from)
    .collect();
    let process = process(
        "curl",
        args,
        host.initial_cwd(),
        child_env(host),
        Input::Bytes(write_styled(&request, "").into()),
    );
    let output = host
        .run_bounded(&process, OSV_LIMIT)
        .ok()
        .filter(|output| output.results == [ProcessResult::Exited(0)])?;
    parse_bounded(
        &output.stdout,
        &JSON_OPTIONS,
        &ParseBudget::artifact(OSV_LIMIT),
    )
    .ok()
}

fn valid_osv_result(result: &Value) -> bool {
    result.as_object().is_some()
        && result
            .get("next_page_token")
            .is_none_or(|token| token.as_str().is_some_and(|token| token.len() <= 4096))
        && result.get("vulns").is_none_or(|vulns| {
            vulns.as_array().is_some_and(|vulns| {
                vulns.iter().all(|vuln| {
                    vuln.get("id").and_then(Value::as_str).is_some_and(|id| {
                        !id.is_empty()
                            && id.len() <= 128
                            && id
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
                    })
                })
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;
    use wefti_json::parse;

    const COMMIT: &str = "c109f9ac6c4cba4cb3f76a5d711d7ceffa05a56a";

    #[test]
    fn git_pins_must_be_literal_full_commit_ids() {
        assert!(commit_sha(COMMIT.as_bytes()));
        for value in [b"HEAD".as_slice(), b"origin/main", b"v1.0", b"${VERSION}"] {
            assert!(!commit_sha(value));
        }
    }

    #[test]
    fn offline_mode_does_not_run_curl() {
        for var in [b"WEFTI_OFFLINE".as_slice(), b"WEFTI_FETCH_OFFLINE"] {
            let host = Arc::new(PureHost::default());
            host.env_set(var, Some(b"1"));
            assert_eq!(
                run(None, &["--osv".into(), "--json".into()], host.clone()),
                1
            );
            assert!(format!("{:?}", host.events()).contains("osv-offline"));
        }
    }

    #[test]
    fn osv_accepts_ids_and_rejects_malformed_results() {
        let valid = parse(
            br#"{"vulns":[{"id":"GHSA-1234-5678-abcd"}]}"#,
            &JSON_OPTIONS,
        )
        .expect("JSON");
        assert!(valid_osv_result(&valid));
        for value in [
            br#"{"vulns":"GHSA-1234-5678-abcd"}"#.as_slice(),
            br#"{"vulns":[{"id":"bad\u001b"}]}"#,
            br#"{"next_page_token":42}"#,
            b"null",
        ] {
            assert!(!valid_osv_result(
                &parse(value, &JSON_OPTIONS).expect("JSON")
            ));
        }
    }

    #[test]
    fn only_known_packages_and_usable_versions_are_sent_to_osv() {
        let path = Path::new("find-trace.v1.json");
        let modules = Path::new("Modules");
        let mut found = FoundPackage {
            name: "OpenSSL".into(),
            version: Some("3.0.4".into()),
            config_file: Some(path::from_native(&modules.join("FindOpenSSL.cmake")).to_string()),
            mode: Some("module".into()),
            found: true,
        };
        let query = package_query(&found, modules, path)
            .expect("known package")
            .json();
        let package = query.get("package").expect("package");
        assert_eq!(
            package.get("ecosystem").and_then(Value::as_str),
            Some("OSS-Fuzz")
        );
        assert_eq!(package.get("name").and_then(Value::as_str), Some("openssl"));
        found.config_file = Some("unverified/FindOpenSSL.cmake".into());
        assert!(package_query(&found, modules, path).is_none());
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Receipt adapters for read-only `execute_process` queries.
//!
//! Only two adapters can get a receipt. No other program, script, or shell
//! gets one:
//!
//! - [`Family::Python`]: `python -c <snippet>` and `python -V`. The snippet
//!   must not name a function or module that reads files, the clock, standard
//!   input, or the process state. The stamps add `pyvenv.cfg`, the working
//!   directory, every file below each changing module directory (`PYTHONPATH`,
//!   `site-packages`, and `.pth` targets), and the `.pth` files.
//! - [`Family::Git`]: read-only `git` subcommands. The stamps add `HEAD` and the
//!   other `*_HEAD` files, every reference, `packed-refs`, and the
//!   configuration files. The sandbox allows reads of only these files and of
//!   the object database, so `git` cannot read the index, the logs, or an
//!   unstamped configuration file.
//!
//! The installation tree of each program must name one installed version, such
//! as `/opt/homebrew/Cellar/git/2.55.0`. The sandbox allows reads in that tree,
//! less any `site-packages` directory in it.
//!
//! The key of every adapter binds the program, its arguments, the environment,
//! the output modes, the timeout, and the operating system build. The environment
//! leaves out the variables that only name the shell session, such as `PWD` and
//! `SHLVL` ([`process_environment_fingerprint`]), unless a Python snippet can read
//! the environment. Then the key binds the exact environment.
//!
//! The `git` key binds the working directory, and `PWD` when it names that
//! directory, because `git` prints paths below it. A Python snippet that cannot
//! name the working directory gets a key that binds the entries of the working
//! directory that Python can import (`sys.path[0]`). If no such entry can change
//! an import, the key leaves out the directory: the snippet names no package
//! directory there, and no module file is there. Then the certifying run starts
//! in a new empty directory with a path of another length, and with other values
//! of the shell session variables. Output that depends on the directory or on
//! these variables in any way differs between the two runs, so its receipt is
//! declined. So two build directories without such entries share a receipt, and
//! a new `sys.py` in either of them gives another key that binds the directory.
//! An adapter never accepts `cmake`, `rcmake`, `ctest`,
//! or `cpack`, a request with an input or output file, or a request that echoes
//! its output. The live run always uses the request of the caller unchanged.
//! Only the certifying sandboxed run captures an inherited standard error.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_eval::Cx;
use rcmake_host::sandbox::{SeatbeltProfile, linked_libraries, path_links};
use rcmake_host::{
    FileKind, Follow, Host, HostResult, Input, Output, ReadRange, RunOutput, RunRequest, path,
};
use rcmake_store::{Digest, Domain, InputStamp, KeyHasher, Trace, TraceMemo, TreePolicy};

use super::super::try_compile::active::ProbeRuntime;
use super::super::try_compile::cache::receipts::{
    self, KeyCheck, ReceiptPlan, ReceiptUse, Staged, entries_or_missing, file_or_missing,
};
use super::super::try_compile::plan::{SESSION_VARIABLES, process_environment_fingerprint};

/// Largest number of stamps for the references of one repository.
const MAX_REFERENCE_STAMPS: usize = 512;
/// Largest number of `.pth` files, `.pth` path lines, or `PYTHONPATH` entries
/// that a Python query can have.
const MAX_PTH_FILES: usize = 64;
/// Largest number of files and directories that a Python query stamps below
/// its changing module directories.
const MAX_MODULE_ENTRIES: usize = 2048;
/// Largest number of bytes that a Python query hashes below its changing
/// module directories.
const MAX_MODULE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest depth of a changing module directory that a Python query stamps.
const MAX_MODULE_DEPTH: usize = 16;
/// Largest number of parent directories that a repository search visits.
const MAX_DISCOVERY_DEPTH: usize = 64;
/// Largest `.git` file or `commondir` file that a repository search reads.
const MAX_LINK_FILE: u64 = 4096;

/// Programs that run CMake code, tests, or packaging. They never get a receipt.
const CMAKE_TOOLS: &[&str] = &["cmake", "rcmake", "ctest", "cpack"];

/// Python names that read files, the clock, standard input, the network, or the
/// process state, or that run text as code. A snippet that names one of them
/// does not get a receipt.
const PYTHON_DENIED_NAMES: &[&str] = &[
    "open",
    "exec",
    "eval",
    "compile",
    "getattr",
    "setattr",
    "delattr",
    "globals",
    "locals",
    "vars",
    "builtins",
    "importlib",
    "ctypes",
    "shutil",
    "tempfile",
    "pathlib",
    "io",
    "codecs",
    "fileinput",
    "stdin",
    "input",
    "read",
    "fdopen",
    "time",
    "datetime",
    "calendar",
    "zoneinfo",
    "random",
    "secrets",
    "uuid",
    "socket",
    "ssl",
    "urllib",
    "http",
    "subprocess",
    "system",
    "glob",
    "scandir",
    "listdir",
    "walk",
    "fwalk",
    "getpid",
    "getppid",
    "getloadavg",
    "urandom",
    "exists",
    "lexists",
    "isfile",
    "isdir",
    "islink",
    "ismount",
    "getsize",
    "getmtime",
    "getatime",
    "getctime",
    "stat",
    "lstat",
    "fstat",
    "access",
    "readlink",
    "realpath",
    "samefile",
    "operator",
    "attrgetter",
    "methodcaller",
    "breakpoint",
    "help",
    "pdb",
    "inspect",
    "linecache",
    "runpy",
    "pkgutil",
    "zipimport",
    "zipfile",
    "tarfile",
    "sqlite3",
    "pickle",
    "marshal",
    "shelve",
    "dbm",
    "mmap",
    "fcntl",
    "select",
    "selectors",
    "signal",
    "resource",
    "getpass",
    "pty",
    "tty",
    "termios",
    "multiprocessing",
    "threading",
    "concurrent",
    "asyncio",
    "posix",
    "nt",
    "uname",
    "node",
    "gethostname",
    "getlogin",
    "getuser",
    "cpu_count",
];

/// Prefixes and parts of Python names that start processes or run code.
const PYTHON_DENIED_PREFIXES: &[&str] = &["exec", "spawn", "popen", "posix_spawn"];
const PYTHON_DENIED_PARTS: &[&str] = &["popen", "fork", "spawn"];

/// Dotted Python names that read files or the process state.
const PYTHON_DENIED_DOTTED: &[(&str, &str)] = &[
    ("os", "read"),
    ("os", "access"),
    ("os", "readlink"),
    ("os", "stat"),
    ("os", "lstat"),
    ("os", "path"),
    ("os", "getppid"),
    ("os", "getloadavg"),
    ("sys", "modules"),
];

/// Python names that read the working directory or the environment. A snippet
/// that names one of them gets a key with the working directory and the exact
/// environment.
const PYTHON_LOCATION_NAMES: &[&str] = &[
    "getcwd",
    "getcwdb",
    "abspath",
    "relpath",
    "commonpath",
    "posixpath",
    "ntpath",
    "genericpath",
    "environ",
    "environb",
    "getenv",
    "getenvb",
    "putenv",
    "unsetenv",
    "expanduser",
    "expandvars",
    "chdir",
    "fchdir",
];

/// File name extensions of the entries that Python can import from a directory on
/// `sys.path`, or that `site` reads there.
///
/// `pkg_resources` reads the distribution metadata (`.dist-info`, `.egg-info`)
/// and the eggs (`.egg`) of each `sys.path` directory.
const PYTHON_IMPORT_EXTENSIONS: &[&[u8]] = &[
    b".py",
    b".pyc",
    b".pyo",
    b".pyw",
    b".pyd",
    b".so",
    b".dylib",
    b".pth",
    b".zip",
    b".dist-info",
    b".egg-info",
    b".egg",
];

/// Double-underscore names that a snippet can use. Every other one can reach
/// the built-in functions or the import system.
const PYTHON_ALLOWED_DUNDERS: &[&str] = &["__version__", "__name__", "__doc__"];

/// Environment variables that make Python read files that the stamps do not
/// cover, or that load other code into the process.
const PYTHON_DENIED_VARIABLES: &[&[u8]] = &[b"PYTHONHOME", b"PYTHONUSERBASE", b"PYTHONSTARTUP"];

/// `git` arguments that read the clock, the working tree, the index, the
/// reflog, or standard input.
const GIT_DENIED_WORDS: &[&str] = &[
    "--broken",
    "--parseopt",
    "--stdin",
    "--exclude-existing",
    "@{",
    "relative",
    "human",
    "auto:",
    "local",
    "%ar",
    "%cr",
    "%aR",
    "%cR",
    "%ah",
    "%ch",
    "--since",
    "--until",
    "--after",
    "--before",
    "--max-age",
    "--min-age",
    "--show-toplevel-relative",
];

/// Date formats that print the same text at any time, for any user.
const GIT_DATE_FORMATS: &[&str] = &[
    "default",
    "iso",
    "iso8601",
    "iso-strict",
    "iso8601-strict",
    "rfc",
    "rfc2822",
    "short",
    "raw",
    "unix",
];

/// Named `git log` formats that print a date.
const GIT_DATED_FORMATS: &[&str] = &["medium", "fuller", "email", "mboxrd", "reference"];

/// Placeholders of a `git log` format that print a date.
const GIT_DATE_PLACEHOLDERS: &[&str] = &[
    "%ad", "%aD", "%at", "%ai", "%aI", "%as", "%cd", "%cD", "%ct", "%ci", "%cI", "%cs",
];

/// `GIT_*` variables that change only interactive behavior.
const GIT_INTERACTIVE_VARIABLES: &[&[u8]] = &[
    b"GIT_EDITOR",
    b"GIT_SEQUENCE_EDITOR",
    b"GIT_PAGER",
    b"GIT_ASKPASS",
    b"GIT_SSH",
    b"GIT_SSH_COMMAND",
    b"GIT_SSH_VARIANT",
    b"GIT_TERMINAL_PROMPT",
    b"GIT_MERGE_AUTOEDIT",
];

/// Repository files that `git` reads by name, relative to the shared directory.
const GIT_COMMON_FILES: &[&str] = &[
    "config",
    "config.worktree",
    "packed-refs",
    "shallow",
    "info/grafts",
    "info/refs",
    "objects/info/alternates",
];

/// Repository files that `git` reads by name, relative to the per-worktree directory.
const GIT_WORKTREE_FILES: &[&str] = &["commondir", "config.worktree"];

/// A query program found through `PATH` or by its absolute path.
struct Program {
    /// The path that `PATH` gave, before symbolic links resolve.
    found: PathBuf,
    /// The canonical path of the program file.
    canonical: PathBuf,
    /// Earlier `PATH` candidates that do not exist.
    missing: Vec<PathBuf>,
}

/// A receipt adapter of a query.
enum Family {
    Python,
    Git,
}

/// How the key of a query binds the working directory and the environment.
enum Location {
    /// The exact working directory and the exact environment.
    Exact,
    /// A Python query that cannot name its working directory. The key binds the
    /// digest of the importable entries of the working directory (`None` if it
    /// cannot be listed).
    ///
    /// If `relocated`, no entry there can change an import: the snippet names no
    /// importable directory, and no module file is there. The key then leaves out
    /// the directory, and the certifying run starts in a new empty directory
    /// with a path of another length. Otherwise the key binds the directory.
    Imports {
        cwd: PathBuf,
        imports: Option<Digest>,
        relocated: bool,
    },
    /// A `git` query: the working directory, and `PWD` when it names that directory.
    Repository { pwd: Option<BString> },
}

impl Location {
    fn of(host: &dyn Host, family: &Family, request: &RunRequest, args: &[BString]) -> Self {
        match family {
            Family::Python => {
                let Some(names) = python_location_names(args) else {
                    return Self::Exact;
                };
                let imports = python_imports(host, &request.cwd);
                // A package directory without `__init__.py` needs a name in the
                // snippet. Every other importable entry can change an import.
                let relocated = imports.as_ref().is_some_and(|(_, entries)| {
                    entries.iter().all(|entry| {
                        python_identifier_dir(entry)
                            && std::str::from_utf8(&entry.name)
                                .is_ok_and(|name| !names.contains(name))
                    })
                });
                Self::Imports {
                    cwd: request.cwd.clone(),
                    imports: imports.map(|(digest, _)| digest),
                    relocated,
                }
            }
            Family::Git => {
                // `git` prints a path below `PWD` when `PWD` names the working
                // directory, so that it keeps the spelling of a linked directory.
                let pwd = request
                    .env
                    .iter()
                    .find(|(name, _)| name == "PWD")
                    .map(|(_, value)| value.clone())
                    .filter(|pwd| {
                        let canonical = |path: &Path| host.canonicalize(path).ok();
                        canonical(&path::to_native(pwd))
                            .is_some_and(|pwd| canonical(&request.cwd) == Some(pwd))
                    });
                Self::Repository { pwd }
            }
        }
    }

    /// The check that the importable entries of the working directory still
    /// match the key.
    fn key_check(&self) -> Option<KeyCheck> {
        let Self::Imports {
            cwd,
            imports: Some(digest),
            ..
        } = self
        else {
            return None;
        };
        let (cwd, digest) = (cwd.clone(), *digest);
        Some(Box::new(move |host: &dyn Host| {
            python_imports(host, &cwd).is_some_and(|(current, _)| current == digest)
        }))
    }
}

impl Family {
    fn tag(&self) -> &'static [u8] {
        match self {
            Self::Python => b"python",
            Self::Git => b"git",
        }
    }
}

/// Run an admitted `execute_process` query through the receipt store.
///
/// Return `None` if no adapter admits the query or receipts are not active, so
/// the caller runs the query in its usual way.
pub(super) fn run(
    cx: &Cx<'_>,
    request: &RunRequest,
) -> Option<(HostResult<RunOutput>, ReceiptUse)> {
    let [command] = request.pipeline.as_slice() else {
        return None;
    };
    if !receipts::active(cx) {
        return None;
    }
    let host = cx.host();
    let admitted_io = !request.tee
        && matches!(request.stdin, Input::Inherit | Input::Null)
        && request.stdout == Output::Capture
        && matches!(
            request.stderr,
            Output::Capture | Output::SharedWithStdout | Output::Null | Output::Inherit
        );
    if !admitted_io {
        return None;
    }
    let program = find_program(host, request, &command.program)?;
    let family = family(&program, &command.args, &request.env)?;
    // Only the certifying run captures an inherited standard error. The live
    // run sends it to the caller's stream, so its captured standard error is
    // empty, and a certified receipt has an empty standard error too.
    let mut certifying = request.clone();
    if certifying.stderr == Output::Inherit {
        certifying.stderr = Output::Capture;
    }
    let digest = receipts::content_digest(cx, &program.canonical)?;
    let location = Location::of(host, &family, request, &command.args);
    let key = key(host, &family, &program, digest, request, &location);
    // The key of an `Imports` query leaves out the shell session variables, and
    // a relocated key leaves out the working directory. The certifying run gets
    // other values for them, so output that depends on them is declined.
    let mut staged = None;
    if let Location::Imports { relocated, .. } = &location {
        if *relocated {
            let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
            staged = Some(Staged {
                dir: probe_cwd(host, runtime.store_config(), request),
                program: None,
                bytes: Vec::new(),
            });
        }
        let pwd = staged.as_ref().map(|staged| staged.dir.as_path());
        session_sentinels(&mut certifying.env, pwd);
    }
    let probe = staged.as_ref().map(|staged| staged.dir.clone());
    let mut live = || host.run(request, &mut |_, _| {});
    let request = request.clone();
    receipts::run(
        cx,
        key,
        &certifying,
        Box::new(move |live_host, memo| {
            let mut plan = match family {
                Family::Python => python_plan(
                    live_host,
                    memo,
                    &program,
                    &request,
                    &location,
                    probe.as_deref(),
                ),
                Family::Git => git_plan(live_host, memo, &program, &request),
            }?;
            plan.key_check = location.key_check();
            Some(plan)
        }),
        staged,
        &mut live,
    )
}

/// Return a new path for the empty working directory of a relocated certifying
/// run. Its length differs from the length of each spelling of the working
/// directory of `request`, so even output that only measures the directory
/// differs.
fn probe_cwd(host: &dyn Host, config: &rcmake_store::StoreConfig, request: &RunRequest) -> PathBuf {
    let mut dir = receipts::stage_dir(host, config, "cwd-");
    let lengths = [
        Some(request.cwd.as_os_str().len()),
        host.canonicalize(&request.cwd)
            .ok()
            .map(|cwd| cwd.as_os_str().len()),
    ];
    while lengths.contains(&Some(dir.as_os_str().len())) {
        dir.as_mut_os_string().push("-x");
    }
    dir
}

/// Give each shell session variable ([`SESSION_VARIABLES`]) of the certifying
/// environment `env` another value than the live run: `PWD` names `pwd` if
/// given, and each other variable gets a suffix, or a value if it is absent.
fn session_sentinels(env: &mut Vec<(BString, BString)>, pwd: Option<&Path>) {
    for name in SESSION_VARIABLES {
        let current = env.iter().position(|(key, _)| key == *name);
        let value: BString = match (*name, pwd) {
            (b"PWD", Some(dir)) => path::from_native(dir),
            _ => {
                let mut value = current
                    .and_then(|index| env.get(index))
                    .map(|(_, value)| value.to_vec())
                    .unwrap_or_default();
                value.extend_from_slice(b"-rcmake-probe");
                value.into()
            }
        };
        match current.and_then(|index| env.get_mut(index)) {
            Some(entry) => entry.1 = value,
            None => env.push(((*name).into(), value)),
        }
    }
}

fn key(
    host: &dyn Host,
    family: &Family,
    program: &Program,
    digest: Digest,
    request: &RunRequest,
    location: &Location,
) -> Digest {
    let mut key = KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"execute_process receipt v3");
    key.field(1, family.tag());
    for command in &request.pipeline {
        key.field(2, &command.program);
        for arg in &command.args {
            key.field(7, arg);
        }
    }
    key.field(3, path::from_native(&program.found).as_slice());
    key.field(4, path::from_native(&program.canonical).as_slice());
    key.field(5, digest.as_bytes());
    for missing in &program.missing {
        key.field(6, path::from_native(missing).as_slice());
    }
    let cwd = path::from_native(&request.cwd);
    match location {
        Location::Exact => {
            key.field(8, cwd.as_slice());
            key.field(9, receipts::environment_digest(&request.env).as_bytes());
        }
        Location::Imports {
            imports, relocated, ..
        } => {
            if let Some(digest) = imports {
                key.field(12, digest.as_bytes());
            }
            if !relocated {
                key.field(8, cwd.as_slice());
            }
            key.field(13, process_environment_fingerprint(&request.env).as_bytes());
        }
        Location::Repository { pwd } => {
            key.field(8, cwd.as_slice());
            key.field(13, process_environment_fingerprint(&request.env).as_bytes());
            if let Some(pwd) = pwd {
                key.field(14, pwd);
            }
        }
    }
    let stdin = u8::from(request.stdin == Input::Null);
    let stderr = match request.stderr {
        Output::Capture => 1,
        Output::SharedWithStdout => 2,
        Output::Null => 3,
        Output::Inherit => 4,
        _ => 5,
    };
    key.field(10, &[stdin, stderr]);
    key.field(11, &receipts::timeout_field(request.timeout));
    receipts::add_system(&mut key, host);
    key.finish()
}

/// Find the program of a query: an absolute path, or a plain name on `PATH`.
fn find_program(host: &dyn Host, request: &RunRequest, spelling: &[u8]) -> Option<Program> {
    let requested = path::to_native(spelling);
    let (found, missing) = if requested.is_absolute() {
        if !super::is_executable(host, &requested) {
            return None;
        }
        (requested, Vec::new())
    } else {
        let name = requested.to_str()?;
        if name.contains(['/', '\\']) || name.is_empty() {
            return None;
        }
        let value = &request.env.iter().find(|(key, _)| key == "PATH")?.1;
        let (found, missing) = super::search_query_path(host, name, None, value).ok()?;
        if found.as_os_str().is_empty() {
            return None;
        }
        (found, missing)
    };
    let canonical = host.canonicalize(&found).ok()?;
    let name = |path: &Path| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_ascii_lowercase)
    };
    let current = host
        .current_exe()
        .ok()
        .and_then(|exe| host.canonicalize(&exe).ok());
    if [&found, &canonical]
        .iter()
        .filter_map(|path| name(path))
        .any(|stem| CMAKE_TOOLS.contains(&stem.as_str()))
        || current.as_ref() == Some(&canonical)
    {
        return None;
    }
    Some(Program {
        found,
        canonical,
        missing,
    })
}

/// Return the adapter of a query, or `None` for every program other than
/// `python` and `git`.
fn family(program: &Program, args: &[BString], env: &[(BString, BString)]) -> Option<Family> {
    // A variable of the dynamic loader can load other code into the program.
    if env.iter().any(|(name, value)| {
        !value.is_empty() && (name.starts_with(b"DYLD_") || name.starts_with(b"LD_"))
    }) {
        return None;
    }
    let names: Vec<String> = [&program.found, &program.canonical]
        .iter()
        .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
        .collect();
    if names.iter().any(|name| name == "git") {
        return git_arguments_admitted(args, env).then_some(Family::Git);
    }
    if names.iter().any(|name| is_python_name(name)) {
        return (python_environment_admitted(env) && python_arguments_admitted(args))
            .then_some(Family::Python);
    }
    None
}

fn program_stamps(program: &Program) -> Trace {
    program
        .missing
        .iter()
        .map(|path| InputStamp::Missing { path: path.clone() })
        .collect()
}

/// Allow attribute reads of the symbolic links that lead to the program.
///
/// These are the links on the found program path, which an interpreter
/// resolves to find its prefix, and the Homebrew `opt` link of the installation
/// tree, such as `/opt/homebrew/opt/git`, through which a program finds its own
/// files. The key binds the found and canonical paths.
fn allow_program_links(
    host: &dyn Host,
    program: &Program,
    prefix: &Path,
    profile: &mut SeatbeltProfile,
) -> Option<()> {
    for link in path_links(host, &program.found)? {
        profile.allow_metadata(&link).ok()?;
    }
    for brew in ["/opt/homebrew", "/usr/local"] {
        let Ok(keg) = prefix.strip_prefix(Path::new(brew).join("Cellar")) else {
            continue;
        };
        let mut parts = keg.components();
        let (Some(name), Some(version)) = (parts.next(), parts.next()) else {
            continue;
        };
        let link = Path::new(brew).join("opt").join(name);
        let root = Path::new(brew).join("Cellar").join(name).join(version);
        if host.canonicalize(&link).is_ok_and(|target| target == root) {
            for link in path_links(host, &link)? {
                profile.allow_metadata(&link).ok()?;
            }
        }
    }
    Some(())
}

/// Allow and stamp the libraries that `binary` loads, other than system libraries.
///
/// A library below `trusted` gets no stamp: the canonical path of that tree
/// names one installed version, and the profile allows reads in it.
fn allow_libraries(
    host: &dyn Host,
    memo: &TraceMemo,
    binary: &Path,
    profile: &mut SeatbeltProfile,
    stamps: &mut Trace,
    trusted: Option<&Path>,
) -> Option<()> {
    let machine = host.system().machine;
    let linked = linked_libraries(host, binary, &machine)?;
    for link in &linked.links {
        profile.allow_metadata(link).ok()?;
    }
    for library in linked.files {
        profile.allow_read(&library).ok()?;
        if trusted.is_some_and(|tree| library.starts_with(tree)) {
            continue;
        }
        stamps.push(file_or_missing(host, memo, &library)?);
    }
    Some(())
}

/// Return the installation prefix of a program at `<prefix>/bin/<name>`.
///
/// The profile allows reads and program starts in the whole prefix. A shared
/// prefix such as `/usr` or `/opt/homebrew` holds many other programs, so it
/// gives `None`. A prefix must also name one installed version: one of its
/// directory names is a version such as `3.14` or `2.55.0`.
fn installation_prefix(program: &Path) -> Option<PathBuf> {
    let bin = program.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let prefix = bin.parent()?;
    let shared = [
        "/",
        "/usr",
        "/usr/local",
        "/opt",
        "/opt/homebrew",
        "/opt/local",
    ]
    .iter()
    .any(|shared| prefix == Path::new(shared));
    let versioned = prefix.components().any(|part| {
        part.as_os_str().to_str().is_some_and(|name| {
            name.contains('.')
                && name
                    .split('.')
                    .all(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        })
    });
    (!shared && versioned && prefix.components().count() > 2).then(|| prefix.to_path_buf())
}

// ---------------------------------------------------------------------------
// Python family.

/// Return the `X.Y` version of an interpreter name such as `python3.14`.
fn python_version(name: &str) -> Option<&str> {
    let version = name.strip_prefix("python")?;
    let (major, minor) = version.split_once('.')?;
    let digits = |text: &str| {
        !text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit())
    };
    (digits(major) && digits(minor)).then_some(version)
}

/// Return `true` for `python`, `python3`, and `python3.14`.
fn is_python_name(name: &str) -> bool {
    name.strip_prefix("python").is_some_and(|version| {
        version.is_empty()
            || (version.starts_with(|c: char| c.is_ascii_digit())
                && version.len() <= 8
                && version
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.'))
    })
}

/// Return `false` for an environment that makes Python read unstamped files.
fn python_environment_admitted(env: &[(BString, BString)]) -> bool {
    !env.iter().any(|(name, value)| {
        !value.is_empty() && PYTHON_DENIED_VARIABLES.contains(&name.as_slice())
    })
}

fn python_arguments_admitted(args: &[BString]) -> bool {
    if matches!(args, [flag] if flag == "-V" || flag == "--version") {
        return true;
    }
    let mut rest = args;
    while let [flag, tail @ ..] = rest {
        if !matches!(
            flag.as_slice(),
            b"-E" | b"-I" | b"-s" | b"-S" | b"-B" | b"-u"
        ) {
            break;
        }
        rest = tail;
    }
    let [flag, snippet, extra @ ..] = rest else {
        return false;
    };
    flag == "-c"
        && extra.len() <= 16
        && std::str::from_utf8(snippet).is_ok_and(python_snippet_admitted)
}

/// Return `true` if a Python snippet names no denied function or module.
///
/// The check reads every name in the snippet, also in strings and comments,
/// so it can refuse a snippet that is safe but never admits one that names a
/// denied function. Whitespace around a `.` does not hide a dotted name, and
/// `from os import path` is the dotted name `os.path`. A snippet with a
/// character outside ASCII is refused, because Python normalizes other letters
/// in names.
fn python_snippet_admitted(text: &str) -> bool {
    if !text.is_ascii() {
        return false;
    }
    let chains = python_name_chains(text);
    let denied_name = |name: &str| {
        PYTHON_DENIED_NAMES.contains(&name)
            || PYTHON_DENIED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || PYTHON_DENIED_PARTS.iter().any(|part| name.contains(part))
            || (name.len() > 4
                && name.starts_with("__")
                && name.ends_with("__")
                && !PYTHON_ALLOWED_DUNDERS.contains(&name))
    };
    !chains.iter().any(|chain| {
        chain.iter().any(|name| denied_name(name))
            || chain.windows(2).any(|pair| {
                matches!(pair, [first, second]
                    if PYTHON_DENIED_DOTTED.contains(&(first.as_str(), second.as_str())))
            })
    })
}

/// Return the dotted names of a Python snippet, such as `["os", "path", "join"]`.
///
/// A `from <module> import <names>` statement also gives `<module>.<name>` for
/// each imported name.
fn python_name_chains(text: &str) -> Vec<Vec<String>> {
    #[derive(PartialEq)]
    enum Token {
        Name(String),
        Dot,
        Comma,
        Other,
    }
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_ascii_alphanumeric() || character == '_' {
            let mut name = String::from(character);
            while let Some(next) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
                name.push(next);
            }
            tokens.push(Token::Name(name));
        } else if character == '.' {
            tokens.push(Token::Dot);
        } else if character == ',' {
            tokens.push(Token::Comma);
        } else if character.is_ascii_whitespace() || matches!(character, '\\' | '(' | ')') {
            // A line continuation or parentheses can split a dotted name.
        } else {
            tokens.push(Token::Other);
        }
    }
    let mut chains: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut after_dot = false;
    for token in &tokens {
        match token {
            Token::Name(name) if after_dot || current.is_empty() => {
                current.push(name.clone());
                after_dot = false;
            }
            Token::Name(name) => {
                chains.push(std::mem::take(&mut current));
                current.push(name.clone());
            }
            Token::Dot => after_dot = true,
            Token::Comma | Token::Other => {
                if !current.is_empty() {
                    chains.push(std::mem::take(&mut current));
                }
                after_dot = false;
            }
        }
    }
    if !current.is_empty() {
        chains.push(current);
    }
    // `from <module> import <name>, <name> as <alias>`.
    let mut imported = Vec::new();
    for (index, chain) in chains.iter().enumerate() {
        let mut rest = chains.iter().skip(index.saturating_add(1));
        let (Some(module), Some(keyword)) = (rest.next(), rest.next()) else {
            continue;
        };
        if chain.as_slice() != ["from"] || keyword.as_slice() != ["import"] {
            continue;
        }
        for name in rest {
            let [name] = name.as_slice() else { break };
            if matches!(name.as_str(), "from" | "import" | "as") {
                continue;
            }
            let mut full = module.clone();
            full.push(name.clone());
            imported.push(full);
        }
    }
    chains.extend(imported);
    chains
}

/// Changing files below module directories that one Python query may stamp.
struct ModuleBudget {
    entries: usize,
    bytes: u64,
}

impl ModuleBudget {
    fn take(&mut self, bytes: u64) -> Option<()> {
        self.entries = self.entries.checked_sub(1)?;
        self.bytes = self.bytes.checked_sub(bytes)?;
        Some(())
    }
}

/// A read that a fully stamped module directory needs outside its own tree.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ExtraRead {
    File(PathBuf),
    Tree(PathBuf),
    /// A versioned Homebrew keg ([`versioned_keg`]) that a link leads into.
    Keg(PathBuf),
}

fn python_plan(
    host: &dyn Host,
    memo: &TraceMemo,
    program: &Program,
    request: &RunRequest,
    location: &Location,
    probe_cwd: Option<&Path>,
) -> Option<ReceiptPlan> {
    // A working directory that cannot be listed has no stamp and no key digest,
    // so a new module in it would not miss.
    if matches!(location, Location::Imports { imports: None, .. }) {
        return None;
    }
    let canonical = &program.canonical;
    let prefix = installation_prefix(canonical)?;
    let name = canonical.file_name()?.to_str()?;
    let version = match python_version(name) {
        Some(version) => version.to_owned(),
        None => single_lib_version(host, &prefix)?,
    };
    let mut stamps = program_stamps(program);
    let mut profile = SeatbeltProfile::new();
    // The prefix names one installed version, so its standard library does
    // not change. Its `site-packages` directories can change; see below.
    profile.allow_exec_tree(&prefix).ok()?;
    profile.allow_read_tree(&prefix).ok()?;
    allow_program_links(host, program, &prefix, &mut profile)?;
    allow_libraries(
        host,
        memo,
        canonical,
        &mut profile,
        &mut stamps,
        Some(&prefix),
    )?;
    let mut budget = ModuleBudget {
        entries: MAX_MODULE_ENTRIES,
        bytes: MAX_MODULE_BYTES,
    };

    // CPython looks for `pyvenv.cfg` beside the program it starts as and in
    // the parent directory. A virtual environment gets no read tree: only its
    // configuration file, its directory listings, and its `site-packages`.
    let mut venv: Option<PathBuf> = None;
    for start in [program.found.as_path(), canonical.as_path()] {
        let Some(dir) = start.parent() else { continue };
        for candidate in [Some(dir), dir.parent()].into_iter().flatten() {
            let config = candidate.join("pyvenv.cfg");
            let stamp = file_or_missing(host, memo, &config)?;
            if matches!(stamp, InputStamp::FileHash { .. }) && venv.is_none() {
                let root = host.canonicalize(candidate).ok()?;
                profile.allow_read(&host.canonicalize(&config).ok()?).ok()?;
                venv = Some(root);
            }
            stamps.push(stamp);
        }
    }
    if let Some(venv) = &venv {
        let lib = venv.join("lib");
        for dir in [
            venv.clone(),
            lib.clone(),
            lib.join(format!("python{version}")),
        ] {
            let stamp = entries_or_missing(host, &dir)?;
            if matches!(stamp, InputStamp::DirEntries { .. }) {
                profile.allow_list(&host.canonicalize(&dir).ok()?).ok()?;
            }
            stamps.push(stamp);
        }
    }
    // With `-c`, the first `sys.path` entry is the working directory, so a
    // new module there changes imports. The key binds its importable entries,
    // or the stamps bind its listing.
    let cwd = host.canonicalize(&request.cwd).ok()?;
    // A relocated certifying run starts in a new empty directory instead.
    profile.allow_list(probe_cwd.unwrap_or(&cwd)).ok()?;
    // The key of a relocated `Imports` query does not bind the working
    // directory, so a receipt can replace a run in another directory. The
    // snippet can still print the directory without a location name, for
    // example through `site.makepath('.')`. Such output must not replay.
    let mut forbidden = Vec::new();
    match location {
        Location::Exact => stamps.push(entries_or_missing(host, &cwd)?),
        Location::Imports { .. } => {
            forbidden.push(path::from_native(&request.cwd).to_vec());
            if cwd != request.cwd {
                forbidden.push(path::from_native(&cwd).to_vec());
            }
        }
        Location::Repository { .. } => {}
    }
    // `PYTHONPATH` directories come first in `sys.path`. The key binds the
    // variable, and the stamps bind every file below each directory.
    if let Some((_, value)) = request
        .env
        .iter()
        .find(|(key, value)| key == "PYTHONPATH" && !value.is_empty())
    {
        let dirs: Vec<PathBuf> = std::env::split_paths(&path::to_native(value)).collect();
        if dirs.len() > MAX_PTH_FILES {
            return None;
        }
        for dir in dirs {
            if !dir.is_absolute() {
                return None;
            }
            allow_module_tree(
                host,
                memo,
                &dir,
                &prefix,
                &mut profile,
                &mut stamps,
                &mut budget,
            )?;
        }
    }
    // The C library reads the time zone at start-up.
    profile
        .allow_read_tree(Path::new("/private/var/db/timezone"))
        .ok()?;
    profile
        .allow_metadata(Path::new("/private/etc/localtime"))
        .ok()?;
    stamps.push(file_or_missing(host, memo, Path::new("/etc/localtime"))?);
    stamps.push(entries_or_missing(host, &prefix)?);
    // `sys.path` also names `lib/pythonXY.zip`, which is normally missing.
    stamps.push(entries_or_missing(host, &prefix.join("lib"))?);
    let lib = prefix.join("lib").join(format!("python{version}"));
    stamps.push(entries_or_missing(host, &lib)?);
    let mut site_dirs = vec![lib.join("site-packages")];
    // Homebrew Python also adds `<brew prefix>/lib/pythonX.Y/site-packages`.
    for brew in ["/opt/homebrew", "/usr/local"] {
        if canonical.starts_with(Path::new(brew).join("Cellar")) {
            site_dirs.push(
                Path::new(brew)
                    .join("lib")
                    .join(format!("python{version}"))
                    .join("site-packages"),
            );
        }
    }
    if let Some(venv) = &venv {
        site_dirs.push(
            venv.join("lib")
                .join(format!("python{version}"))
                .join("site-packages"),
        );
    }
    if let Some(home) = request
        .env
        .iter()
        .find(|(key, _)| key == "HOME")
        .map(|(_, value)| path::to_native(value))
        && home.is_absolute()
    {
        site_dirs.push(
            home.join("Library/Python")
                .join(&version)
                .join("lib/python/site-packages"),
        );
        site_dirs.push(
            home.join(".local/lib")
                .join(format!("python{version}"))
                .join("site-packages"),
        );
    }
    let mut seen = BTreeSet::new();
    let mut pth_files = 0_usize;
    for dir in site_dirs {
        let Some(canonical_dir) = allow_module_tree(
            host,
            memo,
            &dir,
            &prefix,
            &mut profile,
            &mut stamps,
            &mut budget,
        )?
        else {
            continue;
        };
        if !seen.insert(canonical_dir.clone()) {
            continue;
        }
        // A `.pth` file adds paths and runs code at start-up.
        for entry in host.read_dir(&canonical_dir).ok()? {
            if !entry.name.ends_with(b".pth") {
                continue;
            }
            pth_files = pth_files.saturating_add(1);
            if pth_files > MAX_PTH_FILES {
                return None;
            }
            let pth = canonical_dir.join(path::to_native(&entry.name));
            stamps.push(file_or_missing(host, memo, &pth)?);
            // `site` reads the attributes of the entry itself. Homebrew links a
            // `.pth` file from another keg.
            profile.allow_metadata(&pth).ok()?;
            profile.allow_read(&host.canonicalize(&pth).ok()?).ok()?;
            allow_pth_paths(
                host,
                memo,
                &pth,
                &canonical_dir,
                &prefix,
                &mut profile,
                &mut stamps,
                &mut budget,
            )?;
        }
    }
    Some(ReceiptPlan {
        stamps,
        checks: Vec::new(),
        profile,
        forbidden,
        key_check: None,
    })
}

/// Allow and stamp a module directory whose files can change.
///
/// If every file and directory below `dir` fits in `budget`, stamp each of
/// them and allow reads in the tree. Otherwise stamp and allow only the
/// directory listing: Python can then find a module name in it, but a read of
/// a module file stops the certifying run. A directory in the installation
/// tree `prefix` leaves that tree, so its files need these stamps too.
///
/// Return the canonical directory, `Some(None)` for a missing directory, and
/// `None` for a path that the profile cannot hold.
fn allow_module_tree(
    host: &dyn Host,
    memo: &TraceMemo,
    dir: &Path,
    prefix: &Path,
    profile: &mut SeatbeltProfile,
    stamps: &mut Trace,
    budget: &mut ModuleBudget,
) -> Option<Option<PathBuf>> {
    let stamp = entries_or_missing(host, dir)?;
    if !matches!(stamp, InputStamp::DirEntries { .. }) {
        stamps.push(stamp);
        return Some(None);
    }
    let canonical = host.canonicalize(dir).ok()?;
    if canonical.starts_with(prefix) && canonical != prefix {
        profile.exclude_tree(&canonical).ok()?;
    }
    let mut tree = Vec::new();
    let mut extra = BTreeSet::new();
    let mut trial = ModuleBudget { ..*budget };
    if stamp_module_tree(host, memo, &canonical, &mut tree, &mut extra, &mut trial, 0).is_some() {
        *budget = trial;
        profile.allow_read_tree(&canonical).ok()?;
        stamps.push(stamp);
        for read in extra {
            match read {
                ExtraRead::File(file) => {
                    profile.allow_read(&file).ok()?;
                }
                ExtraRead::Tree(tree) => {
                    profile.allow_read_tree(&tree).ok()?;
                }
                ExtraRead::Keg(keg) => {
                    // A keg does not change while it exists: one listing stamp
                    // holds all files in it. `brew reinstall` of the same
                    // version writes a new `INSTALL_RECEIPT.json`.
                    profile.allow_read_tree(&keg).ok()?;
                    stamps.push(entries_or_missing(host, &keg)?);
                    stamps.push(file_or_missing(
                        host,
                        memo,
                        &keg.join("INSTALL_RECEIPT.json"),
                    )?);
                }
            }
        }
        stamps.extend(tree);
    } else {
        profile.allow_list(&canonical).ok()?;
        stamps.push(stamp);
    }
    Some(Some(canonical))
}

/// Stamp `dir` and every file and directory below it within `budget`.
///
/// A link to a file stamps the target content. A link to a directory stamps
/// the target tree. `extra` gets each link target, because the sandbox checks
/// the resolved path of a read.
///
/// A link straight into a versioned Homebrew keg ([`keg_link`]) stamps only its
/// target path: the keg does not change while it exists, so `extra` gets the keg
/// as one read tree and one listing stamp, not each file below it.
fn stamp_module_tree(
    host: &dyn Host,
    memo: &TraceMemo,
    dir: &Path,
    stamps: &mut Trace,
    extra: &mut BTreeSet<ExtraRead>,
    budget: &mut ModuleBudget,
    depth: usize,
) -> Option<()> {
    if depth > MAX_MODULE_DEPTH {
        return None;
    }
    budget.take(0)?;
    stamps.push(entries_or_missing(host, dir)?);
    for entry in host.read_dir(dir).ok()? {
        let child = dir.join(path::to_native(&entry.name));
        let kind = match entry.kind {
            FileKind::Symlink => {
                let target = host.canonicalize(&child).ok()?;
                if let Some((keg, stamp)) = keg_link(host, &child, &target) {
                    budget.take(0)?;
                    stamps.push(stamp);
                    extra.insert(ExtraRead::Keg(keg));
                    continue;
                }
                let kind = host.metadata(&target, Follow::No).ok()?.kind;
                extra.insert(match kind {
                    FileKind::Dir => ExtraRead::Tree(target),
                    _ => ExtraRead::File(target),
                });
                kind
            }
            kind => kind,
        };
        match kind {
            FileKind::Dir => {
                let target = host.canonicalize(&child).ok()?;
                stamp_module_tree(
                    host,
                    memo,
                    &target,
                    stamps,
                    extra,
                    budget,
                    depth.saturating_add(1),
                )?;
            }
            FileKind::File => {
                let len = host.metadata(&child, Follow::Yes).ok()?.len;
                budget.take(len)?;
                stamps.push(file_or_missing(host, memo, &child)?);
            }
            FileKind::Symlink | FileKind::Other => return None,
        }
    }
    Some(())
}

/// Return the versioned Homebrew keg of a canonical path, such as
/// `/opt/homebrew/Cellar/numpy/2.3.4` for a file below it.
///
/// A keg version starts with a digit. Homebrew installs a new version in a new
/// keg and never changes the files of a version in place, so the tree of a keg
/// does not change while it exists. The installation prefix of a query program
/// uses the same rule ([`installation_prefix`]).
fn versioned_keg(canonical: &Path) -> Option<PathBuf> {
    ["/opt/homebrew/Cellar", "/usr/local/Cellar"]
        .into_iter()
        .find_map(|cellar| {
            let rest = canonical.strip_prefix(cellar).ok()?;
            let mut parts = rest.components();
            let (Some(Component::Normal(name)), Some(Component::Normal(version)), Some(_)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            let version = version.to_str()?;
            let valid = version.starts_with(|c: char| c.is_ascii_digit())
                && version.len() <= 64
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
            valid.then(|| Path::new(cellar).join(name).join(version))
        })
}

/// Return the keg and the link stamp of a link at `link` that leads straight into
/// a versioned keg ([`versioned_keg`]) at its canonical `target`.
///
/// The stamp holds the text of the link, so a new target misses. The link must
/// name its target without another link on the way: its text, put after the
/// canonical directory of the link, must give `target` with only leading `..`
/// parts. Otherwise a change of another link could move the target.
fn keg_link(host: &dyn Host, link: &Path, target: &Path) -> Option<(PathBuf, InputStamp)> {
    let keg = versioned_keg(target)?;
    let text = host.read_link(link).ok()?;
    let mut resolved = if text.is_absolute() {
        PathBuf::new()
    } else {
        link.parent()?.to_path_buf()
    };
    let mut leading = true;
    for part in text.components() {
        match part {
            Component::ParentDir if leading => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::RootDir => resolved.push("/"),
            Component::Normal(name) => {
                leading = false;
                resolved.push(name);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    (resolved == target).then(|| {
        let stamp = InputStamp::TreeListing {
            path: link.to_path_buf(),
            digest: TreePolicy::root_link_target_digest(&text),
            policy: TreePolicy::RootLink,
        };
        (keg, stamp)
    })
}

/// Return the names of a Python query that cannot name its working directory or
/// read its environment: `-V`, or a `-c` snippet that names no
/// [`PYTHON_LOCATION_NAMES`] entry. Return `None` for every other query.
fn python_location_names(args: &[BString]) -> Option<BTreeSet<String>> {
    let Some(snippet) = args
        .iter()
        .position(|arg| arg == "-c")
        .and_then(|index| args.get(index.saturating_add(1)))
    else {
        return matches!(args, [flag] if flag == "-V" || flag == "--version").then(BTreeSet::new);
    };
    let names: BTreeSet<String> = python_name_chains(std::str::from_utf8(snippet).ok()?)
        .into_iter()
        .flatten()
        .collect();
    (!names
        .iter()
        .any(|name| PYTHON_LOCATION_NAMES.contains(&name.as_str())))
    .then_some(names)
}

/// Return `true` for a directory entry that Python can import from a directory on
/// `sys.path`: a module or extension file, `__pycache__`, or a package or link
/// with the name of a Python identifier.
fn python_importable(entry: &rcmake_host::DirEntry) -> bool {
    let name = entry.name.as_slice();
    if PYTHON_IMPORT_EXTENSIONS
        .iter()
        .any(|extension| name.ends_with(extension))
        || name == b"__pycache__"
    {
        return true;
    }
    python_identifier_dir(entry)
}

/// Return `true` for a directory entry that is not a file and has the name of a
/// Python identifier: a package, or a link to one.
fn python_identifier_dir(entry: &rcmake_host::DirEntry) -> bool {
    let name = entry.name.as_slice();
    entry.kind != FileKind::File
        && name != b"__pycache__"
        && name
            .first()
            .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// Return the digest and the list of the importable entries
/// ([`python_importable`]) of `cwd`. Return `None` if `cwd` cannot be listed.
fn python_imports(host: &dyn Host, cwd: &Path) -> Option<(Digest, Vec<rcmake_host::DirEntry>)> {
    let mut entries: Vec<rcmake_host::DirEntry> = host
        .read_dir(cwd)
        .ok()?
        .into_iter()
        .filter(python_importable)
        .collect();
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut key = KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"python importable entries v1");
    for entry in &entries {
        key.field(1, &entry.name);
        let kind: u8 = match entry.kind {
            FileKind::File => 1,
            FileKind::Dir => 2,
            FileKind::Symlink => 3,
            FileKind::Other => 4,
        };
        key.field(2, &[kind]);
    }
    Some((key.finish(), entries))
}

/// Allow and stamp the directories that the plain path lines of a `.pth` file add.
///
/// Python ignores comment lines and runs lines that start with `import`. The
/// sandbox still checks every file that an `import` line reads.
#[expect(
    clippy::too_many_arguments,
    reason = "The module tree walk shares the host, the memo, and the plan state."
)]
fn allow_pth_paths(
    host: &dyn Host,
    memo: &TraceMemo,
    pth: &Path,
    site_dir: &Path,
    prefix: &Path,
    profile: &mut SeatbeltProfile,
    stamps: &mut Trace,
    budget: &mut ModuleBudget,
) -> Option<()> {
    let text = host.read(pth, ReadRange::All { limit: 64 * 1024 }).ok()?;
    let mut paths = 0_usize;
    for line in text.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty()
            || line.starts_with(b"#")
            || line.starts_with(b"import ")
            || line.starts_with(b"import\t")
        {
            continue;
        }
        paths = paths.saturating_add(1);
        if paths > MAX_PTH_FILES {
            return None;
        }
        let added = site_dir.join(path::to_native(line));
        allow_module_tree(host, memo, &added, prefix, profile, stamps, budget)?;
    }
    Some(())
}

/// Return the version of the one `lib/pythonX.Y` directory below `prefix`.
fn single_lib_version(host: &dyn Host, prefix: &Path) -> Option<String> {
    let mut versions = host
        .read_dir(&prefix.join("lib"))
        .ok()?
        .into_iter()
        .filter(|entry| entry.kind == FileKind::Dir)
        .filter_map(|entry| {
            let name = std::str::from_utf8(&entry.name).ok()?;
            python_version(name).map(str::to_owned)
        });
    let version = versions.next()?;
    versions.next().is_none().then_some(version)
}

// ---------------------------------------------------------------------------
// Git family.

/// Return the format string of a `--format=` or `--pretty=` argument.
fn git_format_value(arg: &str) -> Option<&str> {
    arg.strip_prefix("--format=")
        .or_else(|| arg.strip_prefix("--pretty="))
}

fn git_arguments_admitted(args: &[BString], env: &[(BString, BString)]) -> bool {
    // Most `GIT_*` variables select another repository, configuration, or
    // trace output. Only the interactive ones are accepted. The key binds
    // their values through the environment digest.
    if env.iter().any(|(name, value)| {
        name.starts_with(b"GIT_")
            && !value.is_empty()
            && !GIT_INTERACTIVE_VARIABLES.contains(&name.as_slice())
    }) {
        return false;
    }
    let Some((subcommand, rest)) = args.split_first() else {
        return false;
    };
    let text: Vec<&str> = match rest
        .iter()
        .map(|arg| std::str::from_utf8(arg).ok())
        .collect::<Option<Vec<_>>>()
    {
        Some(text) => text,
        None => return false,
    };
    if text.iter().any(|arg| {
        GIT_DENIED_WORDS.iter().any(|word| arg.contains(word))
            || arg.to_ascii_lowercase().contains("dirty")
            // `:<path>` and `<rev>:<path>` name the index or a tree entry.
            // Only a format string can hold a colon.
            || (arg.contains(':') && git_format_value(arg).is_none())
            || (arg.starts_with("--date") && !arg.strip_prefix("--date=").is_some_and(|format| GIT_DATE_FORMATS.contains(&format)))
    }) {
        return false;
    }
    let positional = text.iter().filter(|arg| !arg.starts_with('-')).count();
    match subcommand.as_slice() {
        b"rev-parse" | b"describe" | b"show-ref" => true,
        // `symbolic-ref <name> <ref>` writes a reference.
        b"symbolic-ref" => {
            positional <= 1
                && !text
                    .iter()
                    .any(|arg| matches!(*arg, "-d" | "--delete" | "-m"))
        }
        b"log" => {
            let one = text
                .iter()
                .zip(text.iter().skip(1).chain([&""]))
                .any(|(arg, next)| {
                    matches!(*arg, "-1" | "-n1" | "--max-count=1") || (*arg == "-n" && *next == "1")
                });
            // A date follows the configuration (`log.date`) unless the
            // arguments name a fixed date format.
            let format = text.iter().rev().find_map(|arg| git_format_value(arg));
            let oneline = text.contains(&"--oneline");
            let dated = match format {
                None => !oneline,
                Some(format) => {
                    GIT_DATED_FORMATS.contains(&format)
                        || GIT_DATE_PLACEHOLDERS
                            .iter()
                            .any(|placeholder| format.contains(placeholder))
                }
            };
            let fixed_date = text.iter().any(|arg| arg.starts_with("--date="));
            one && (!dated || fixed_date)
        }
        _ => false,
    }
}

/// The directories of one repository.
struct Repository {
    /// The directory that holds `.git`.
    root: PathBuf,
    /// The per-worktree repository directory.
    git_dir: PathBuf,
    /// The shared repository directory.
    common_dir: PathBuf,
}

fn git_plan(
    host: &dyn Host,
    memo: &TraceMemo,
    program: &Program,
    request: &RunRequest,
) -> Option<ReceiptPlan> {
    let canonical = &program.canonical;
    let prefix = installation_prefix(canonical)?;
    let mut stamps = program_stamps(program);
    let mut profile = SeatbeltProfile::new();
    profile.allow_exec_tree(&prefix).ok()?;
    profile.allow_read_tree(&prefix).ok()?;
    allow_program_links(host, program, &prefix, &mut profile)?;
    allow_libraries(
        host,
        memo,
        canonical,
        &mut profile,
        &mut stamps,
        Some(&prefix),
    )?;

    let cwd = host.canonicalize(&request.cwd).ok()?;
    let repository = discover(host, memo, &cwd, &mut stamps)?;
    // `git` opens the working directory and each parent up to the root of
    // the working tree.
    for dir in cwd.ancestors() {
        profile.allow_list(dir).ok()?;
        stamps.push(entries_or_missing(host, dir)?);
        if dir == repository.root {
            break;
        }
    }
    // The repository directories: listings only, and reads of named files.
    // A read of the index, the logs, or another file stops the certifying run.
    for dir in [&repository.git_dir, &repository.common_dir] {
        profile.allow_list(dir).ok()?;
        stamps.push(entries_or_missing(host, dir)?);
    }
    // A reference table holds the references in another format. Its absence
    // is stamped, so a migration to it misses.
    let reftable = repository.common_dir.join("reftable");
    match entries_or_missing(host, &reftable)? {
        missing @ InputStamp::Missing { .. } => stamps.push(missing),
        _ => return None,
    }
    // `HEAD` and the other top-level `*_HEAD` files, also as links.
    for entry in host.read_dir(&repository.git_dir).ok()? {
        if entry.name.ends_with(b"HEAD") && matches!(entry.kind, FileKind::File | FileKind::Symlink)
        {
            let file = repository.git_dir.join(path::to_native(&entry.name));
            allow_stamped_file(host, memo, &file, &mut profile, &mut stamps)?;
        }
    }
    for relative in GIT_COMMON_FILES {
        allow_stamped_file(
            host,
            memo,
            &repository.common_dir.join(relative),
            &mut profile,
            &mut stamps,
        )?;
    }
    for relative in GIT_WORKTREE_FILES {
        allow_stamped_file(
            host,
            memo,
            &repository.git_dir.join(relative),
            &mut profile,
            &mut stamps,
        )?;
    }
    // Every reference file is stamped. Objects are named by their content, and
    // the stamped references select the objects that a query reads.
    let mut budget = MAX_REFERENCE_STAMPS;
    let mut reference_dirs = vec![repository.common_dir.join("refs")];
    if repository.git_dir != repository.common_dir {
        reference_dirs.push(repository.git_dir.join("refs"));
    }
    for refs in reference_dirs {
        stamp_tree(host, memo, &refs, &mut stamps, &mut budget, 0)?;
        if host
            .metadata(&refs, Follow::No)
            .is_ok_and(|metadata| metadata.kind == FileKind::Dir)
        {
            profile.allow_read_tree(&refs).ok()?;
        }
    }
    let objects = repository.common_dir.join("objects");
    if host
        .metadata(&objects, Follow::No)
        .is_ok_and(|metadata| metadata.kind == FileKind::Dir)
    {
        profile.allow_read_tree(&objects).ok()?;
    }

    // User and system configuration files.
    let env_value = |name: &str| {
        request
            .env
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| path::to_native(value))
            .filter(|value| value.is_absolute())
    };
    let mut configs = vec![
        prefix.join("etc/gitconfig"),
        PathBuf::from("/etc/gitconfig"),
        PathBuf::from("/opt/homebrew/etc/gitconfig"),
        PathBuf::from("/usr/local/etc/gitconfig"),
    ];
    if let Some(home) = env_value("HOME") {
        configs.push(home.join(".gitconfig"));
        if env_value("XDG_CONFIG_HOME").is_none() {
            configs.push(home.join(".config/git/config"));
        }
    }
    if let Some(xdg) = env_value("XDG_CONFIG_HOME") {
        configs.push(xdg.join("git/config"));
    }
    for config in configs {
        allow_stamped_file(host, memo, &config, &mut profile, &mut stamps)?;
    }
    Some(ReceiptPlan {
        stamps,
        checks: Vec::new(),
        profile,
        forbidden: Vec::new(),
        key_check: None,
    })
}

/// Stamp the file at `file`, or its absence, and allow reads of the file.
///
/// A link is stamped by the content of its target. The profile allows reads
/// of the target and attribute reads of the link, because `git` reads the
/// link with `lstat` first.
fn allow_stamped_file(
    host: &dyn Host,
    memo: &TraceMemo,
    file: &Path,
    profile: &mut SeatbeltProfile,
    stamps: &mut Trace,
) -> Option<()> {
    let stamp = file_or_missing(host, memo, file)?;
    if matches!(stamp, InputStamp::FileHash { .. }) {
        for link in path_links(host, file)? {
            profile.allow_metadata(&link).ok()?;
        }
        profile.allow_read(&host.canonicalize(file).ok()?).ok()?;
    }
    stamps.push(stamp);
    Some(())
}

/// Find the repository of `cwd` the way `git` does, and stamp each directory
/// without `.git` on the way.
fn discover(
    host: &dyn Host,
    memo: &TraceMemo,
    cwd: &Path,
    stamps: &mut Trace,
) -> Option<Repository> {
    for dir in cwd.ancestors().take(MAX_DISCOVERY_DEPTH) {
        let dot_git = dir.join(".git");
        match host.metadata(&dot_git, Follow::Yes) {
            Ok(metadata) if metadata.kind == FileKind::Dir => {
                let git_dir = host.canonicalize(&dot_git).ok()?;
                let common_dir = common_dir(host, memo, &git_dir, stamps)?;
                return Some(Repository {
                    root: dir.to_path_buf(),
                    git_dir,
                    common_dir,
                });
            }
            Ok(metadata) if metadata.kind == FileKind::File => {
                // A worktree or submodule names its repository in a `.git` file.
                stamps.push(file_or_missing(host, memo, &dot_git)?);
                let text = read_small(host, &dot_git)?;
                let target = text.strip_prefix("gitdir:")?.trim();
                let git_dir = host.canonicalize(&dir.join(target)).ok()?;
                let common_dir = common_dir(host, memo, &git_dir, stamps)?;
                return Some(Repository {
                    root: dir.to_path_buf(),
                    git_dir,
                    common_dir,
                });
            }
            Ok(_) => return None,
            Err(error) if error.kind == std::io::ErrorKind::NotFound => {
                stamps.push(InputStamp::Missing { path: dot_git });
            }
            Err(_) => return None,
        }
    }
    None
}

fn common_dir(
    host: &dyn Host,
    memo: &TraceMemo,
    git_dir: &Path,
    stamps: &mut Trace,
) -> Option<PathBuf> {
    let link = git_dir.join("commondir");
    let stamp = file_or_missing(host, memo, &link)?;
    let common = if matches!(stamp, InputStamp::FileHash { .. }) {
        let text = read_small(host, &link)?;
        host.canonicalize(&git_dir.join(text.trim())).ok()?
    } else {
        git_dir.to_path_buf()
    };
    stamps.push(stamp);
    Some(common)
}

fn read_small(host: &dyn Host, file: &Path) -> Option<String> {
    let bytes = host
        .read(
            file,
            ReadRange::All {
                limit: MAX_LINK_FILE,
            },
        )
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Stamp the entries of `dir` and every file below it, within `budget` stamps.
fn stamp_tree(
    host: &dyn Host,
    memo: &TraceMemo,
    dir: &Path,
    stamps: &mut Trace,
    budget: &mut usize,
    depth: usize,
) -> Option<()> {
    if depth > 16 {
        return None;
    }
    let stamp = entries_or_missing(host, dir)?;
    let present = matches!(stamp, InputStamp::DirEntries { .. });
    *budget = budget.checked_sub(1)?;
    stamps.push(stamp);
    if !present {
        return Some(());
    }
    for entry in host.read_dir(dir).ok()? {
        let child = dir.join(path::to_native(&entry.name));
        match entry.kind {
            FileKind::Dir => {
                stamp_tree(host, memo, &child, stamps, budget, depth.saturating_add(1))?
            }
            FileKind::File => {
                *budget = budget.checked_sub(1)?;
                stamps.push(file_or_missing(host, memo, &child)?);
            }
            FileKind::Symlink | FileKind::Other => return None,
        }
    }
    Some(())
}

#[cfg(all(test, unix))]
mod tests;

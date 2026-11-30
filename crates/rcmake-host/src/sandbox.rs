//! macOS Seatbelt profiles that run a process query without side effects.
//!
//! A [`SeatbeltProfile`] denies every operation by default. It allows the reads,
//! program starts, and writes that a caller names, plus the small set of system
//! operations that a process needs to start. A denied operation stops the process
//! with `SIGKILL`, so the process cannot hide the denial and exit normally.
//!
//! Seatbelt checks only paths that exist. A lookup of a missing file returns
//! `ENOENT` and no denial. Also, a parent process can hide the termination of a
//! child process. A caller must therefore compare a sandboxed result with a live
//! result before it trusts the sandboxed result.
//!
//! The launcher is `/usr/bin/sandbox-exec`. [`availability`] reports
//! [`SandboxAvailability::Unavailable`] on hosts that are not Darwin, on hosts
//! that cannot run processes, and on hosts without the launcher.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use rcmake_base::BString;

use crate::{CommandSpec, FileKind, Follow, Host, Input, ReadRange, RunRequest, path};

/// Absolute path of the Seatbelt launcher on macOS.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Read-only roots on the sealed system volume.
///
/// The operating system build identifies the contents of these roots. Every
/// profile allows reads below them.
pub const SYSTEM_READ_ROOTS: &[&str] = &[
    "/usr/lib",
    "/usr/share",
    "/System/Library",
    "/Library/Apple",
    "/private/var/db/dyld",
    "/System/Volumes/Preboot/Cryptexes",
];

/// Program roots on the sealed system volume.
///
/// A profile that allows child processes allows them to start programs below
/// these roots.
pub const SYSTEM_EXEC_ROOTS: &[&str] = &["/bin", "/usr/bin", "/usr/sbin", "/usr/libexec"];

/// Device files that the process start-up code opens.
const DEVICES: &[&str] = &["/dev/null", "/dev/dtracehelper"];

/// Paths on the sealed system volume whose attributes the dynamic loader and
/// the kernel read when a process starts. The first start of a new program also
/// reads the `/var` link. A profile allows only attribute reads of these paths.
const STARTUP_METADATA: &[&str] = &[
    "/etc",
    "/tmp",
    "/var",
    "/System",
    "/System/Volumes",
    "/System/Volumes/Data",
    "/System/Cryptexes",
    "/System/Cryptexes/App",
    "/System/Cryptexes/ExclaveOS",
    "/System/Cryptexes/OS",
    "/System/Cryptexes/Rosetta",
];

/// Largest Mach-O header that [`linked_libraries`] reads.
const MAX_MACHO_HEADER: u64 = 256 * 1024;

/// Largest number of libraries that [`linked_libraries`] follows.
const MAX_LINKED_LIBRARIES: usize = 64;

/// Whether this host can run a process under a Seatbelt profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxAvailability {
    /// The host is Darwin, can run processes, and has the launcher at this path.
    Available(PathBuf),
    /// The host cannot run a sandboxed process.
    Unavailable,
}

/// Report whether `host` can run a process under a Seatbelt profile.
///
/// The host must report the `Darwin` kernel, support process execution, and
/// have a regular file at [`SANDBOX_EXEC`]. A test can satisfy these conditions
/// with a `PureHost`.
#[must_use]
pub fn availability(host: &dyn Host) -> SandboxAvailability {
    let launcher = PathBuf::from(SANDBOX_EXEC);
    let darwin = host.system().sysname == "Darwin";
    let present = host
        .metadata(&launcher, Follow::Yes)
        .is_ok_and(|metadata| metadata.kind == FileKind::File);
    if darwin && present && host.supports_process_execution() {
        SandboxAvailability::Available(launcher)
    } else {
        SandboxAvailability::Unavailable
    }
}

/// A path that a Seatbelt profile cannot contain.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProfileError {
    /// The path is not absolute.
    #[error("The sandbox path is not absolute: {0}")]
    Relative(PathBuf),
    /// The path has an empty, `.`, or `..` component.
    #[error("The sandbox path is not canonical: {0}")]
    NotCanonical(PathBuf),
    /// The path is not valid UTF-8.
    #[error("The sandbox path is not UTF-8: {0}")]
    NotUtf8(PathBuf),
    /// The path has a NUL byte.
    #[error("The sandbox path has a NUL byte: {0}")]
    Nul(PathBuf),
    /// The path has a control character other than NUL.
    #[error("The sandbox path has a control character: {0}")]
    Control(PathBuf),
    /// The path is the root directory, which a tree rule cannot name.
    #[error("The sandbox tree is the root directory: {0}")]
    Root(PathBuf),
}

/// A deny-by-default Seatbelt profile for one process query.
///
/// Every path must be absolute and canonical. Use the canonical path of a file,
/// because Seatbelt compares the resolved path of each file operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatbeltProfile {
    exec_files: BTreeSet<String>,
    exec_trees: BTreeSet<String>,
    read_files: BTreeSet<String>,
    read_trees: BTreeSet<String>,
    excluded_trees: BTreeSet<String>,
    list_dirs: BTreeSet<String>,
    metadata: BTreeSet<String>,
    writable_tree: Option<String>,
    child_processes: bool,
}

impl SeatbeltProfile {
    /// Make a profile that allows only the operations a process needs to start.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow the process to start, read, and map the program file at `file`.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `file` is not an absolute canonical UTF-8 path.
    pub fn allow_exec(&mut self, file: &Path) -> Result<&mut Self, ProfileError> {
        self.exec_files.insert(validate(file)?);
        Ok(self)
    }

    /// Allow the process to start, read, and map every program below `dir`.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `dir` is not an absolute canonical UTF-8 path,
    /// or if `dir` is the root directory.
    pub fn allow_exec_tree(&mut self, dir: &Path) -> Result<&mut Self, ProfileError> {
        self.exec_trees.insert(validate_tree(dir)?);
        Ok(self)
    }

    /// Allow the process to read and map the file at `file`.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `file` is not an absolute canonical UTF-8 path.
    pub fn allow_read(&mut self, file: &Path) -> Result<&mut Self, ProfileError> {
        self.read_files.insert(validate(file)?);
        Ok(self)
    }

    /// Allow the process to read and map every file below `dir`.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `dir` is not an absolute canonical UTF-8 path,
    /// or if `dir` is the root directory.
    pub fn allow_read_tree(&mut self, dir: &Path) -> Result<&mut Self, ProfileError> {
        self.read_trees.insert(validate_tree(dir)?);
        Ok(self)
    }

    /// Remove the subtree at `dir` from every read tree and program tree that
    /// contains it.
    ///
    /// Rules that name `dir` or a path below it, such as [`Self::allow_read`],
    /// [`Self::allow_list`], or a read tree at `dir`, still apply. A caller uses
    /// this rule for a changing directory, such as `site-packages`, below an
    /// installation tree that does not change.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `dir` is not an absolute canonical UTF-8 path,
    /// or if `dir` is the root directory.
    pub fn exclude_tree(&mut self, dir: &Path) -> Result<&mut Self, ProfileError> {
        self.excluded_trees.insert(validate_tree(dir)?);
        Ok(self)
    }

    /// Allow the process to read the entries and attributes of the directory at `dir`.
    ///
    /// This rule does not allow reads of the files in `dir`. A caller that uses
    /// it must stamp the entries of `dir`.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `dir` is not an absolute canonical UTF-8 path.
    pub fn allow_list(&mut self, dir: &Path) -> Result<&mut Self, ProfileError> {
        self.list_dirs.insert(validate(dir)?);
        Ok(self)
    }

    /// Allow the process to read the attributes of `path`, also with `lstat` and
    /// `readlink`.
    ///
    /// This rule does not allow reads of the content of `path`. Use it for a
    /// symbolic link that the process resolves itself, such as the link that
    /// starts an interpreter.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `path` is not an absolute canonical UTF-8 path.
    pub fn allow_metadata(&mut self, path: &Path) -> Result<&mut Self, ProfileError> {
        self.metadata.insert(validate(path)?);
        Ok(self)
    }

    /// Allow the process to read and write below `dir`, its private temporary directory.
    ///
    /// # Errors
    ///
    /// Return [`ProfileError`] if `dir` is not an absolute canonical UTF-8 path,
    /// or if `dir` is the root directory.
    pub fn allow_writes_in(&mut self, dir: &Path) -> Result<&mut Self, ProfileError> {
        self.writable_tree = Some(validate_tree(dir)?);
        Ok(self)
    }

    /// Allow child processes that start programs below [`SYSTEM_EXEC_ROOTS`].
    ///
    /// A shell needs this rule. A shell also opens `/dev/tty`, so the rule
    /// allows that device.
    pub fn allow_child_processes(&mut self) -> &mut Self {
        self.child_processes = true;
        self
    }

    /// Return `true` if the profile allows child processes.
    #[must_use]
    pub const fn allows_child_processes(&self) -> bool {
        self.child_processes
    }

    /// Write the profile in the Seatbelt profile language.
    ///
    /// Attribute reads, such as `stat`, `lstat`, `access`, and `readlink`, are
    /// allowed only for the allowed paths, for each parent directory of an
    /// allowed path, and for the system paths that process start-up reads.
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::from("(version 1)\n(deny default (with send-signal SIGKILL))\n");
        let mut exec = filters("literal", &self.exec_files);
        exec.extend(self.tree_filters(&self.exec_trees));
        if self.child_processes {
            exec.extend(filters("subpath", SYSTEM_EXEC_ROOTS));
            text.push_str("(allow process-fork)\n");
        }
        rule(&mut text, "process-exec", &exec);

        let mut mapped = filters("literal", &self.exec_files);
        mapped.extend(filters("literal", &self.read_files));
        mapped.extend(self.tree_filters(&self.exec_trees));
        mapped.extend(self.tree_filters(&self.read_trees));
        mapped.extend(filters("subpath", SYSTEM_READ_ROOTS));
        if self.child_processes {
            mapped.extend(filters("subpath", SYSTEM_EXEC_ROOTS));
        }
        rule(&mut text, "file-read* file-map-executable", &mapped);

        // The start-up code of every process reads the root directory entries.
        rule(&mut text, "file-read-data", &filters("literal", ["/"]));
        rule(
            &mut text,
            "file-read*",
            &filters("literal", &self.list_dirs),
        );

        let mut devices = filters("literal", DEVICES);
        if self.child_processes {
            devices.extend(filters("literal", ["/dev/tty"]));
        }
        rule(&mut text, "file-read* file-write-data file-ioctl", &devices);

        if let Some(dir) = &self.writable_tree {
            rule(
                &mut text,
                "file-read* file-write*",
                &filters("subpath", [dir]),
            );
        }
        rule(
            &mut text,
            "file-read-metadata",
            &filters("literal", self.metadata_paths()),
        );
        text.push_str(
            "(allow sysctl-read)\n\
             (allow system-info)\n\
             (allow ipc-posix-shm-read*)\n\
             (allow process-codesigning*)\n\
             (allow mach-priv-host-port)\n\
             (allow mach-lookup (global-name \"com.apple.system.notification_center\"))\n",
        );
        text
    }

    /// Return the filters for `trees`, less the excluded subtrees below each tree.
    fn tree_filters(&self, trees: &BTreeSet<String>) -> Vec<String> {
        trees
            .iter()
            .map(|tree| {
                let excluded: Vec<String> = self
                    .excluded_trees
                    .iter()
                    .filter(|excluded| is_below(excluded, tree))
                    .map(|excluded| format!("(require-not (subpath {}))", quote(excluded)))
                    .collect();
                if excluded.is_empty() {
                    format!("(subpath {})", quote(tree))
                } else {
                    format!(
                        "(require-all (subpath {}) {})",
                        quote(tree),
                        excluded.join(" ")
                    )
                }
            })
            .collect()
    }

    /// Return the paths whose attributes the process can read without a wider
    /// rule: the start-up paths, the metadata paths, and every parent
    /// directory of an allowed path.
    fn metadata_paths(&self) -> BTreeSet<String> {
        let mut allowed: Vec<&str> = Vec::new();
        allowed.extend(self.exec_files.iter().map(String::as_str));
        allowed.extend(self.exec_trees.iter().map(String::as_str));
        allowed.extend(self.read_files.iter().map(String::as_str));
        allowed.extend(self.read_trees.iter().map(String::as_str));
        allowed.extend(self.list_dirs.iter().map(String::as_str));
        allowed.extend(self.metadata.iter().map(String::as_str));
        allowed.extend(self.writable_tree.as_deref());
        allowed.extend(SYSTEM_READ_ROOTS);
        allowed.extend(DEVICES);
        if self.child_processes {
            allowed.extend(SYSTEM_EXEC_ROOTS);
        }
        let mut paths: BTreeSet<String> = STARTUP_METADATA
            .iter()
            .map(|path| (*path).to_owned())
            .collect();
        paths.extend(self.metadata.iter().cloned());
        paths.insert(String::from("/"));
        for path in allowed {
            paths.extend(
                Path::new(path)
                    .ancestors()
                    .skip(1)
                    .filter_map(Path::to_str)
                    .map(str::to_owned),
            );
        }
        paths
    }

    /// Return a request that runs the one command of `request` under this profile.
    ///
    /// The new request starts `launcher`, normally [`SANDBOX_EXEC`]. The command
    /// keeps its program spelling, so the launcher finds it through the same
    /// `PATH` and the command gets the same `argv[0]`. The sandboxed command reads
    /// no standard input. Return `None` for a pipeline with more than one command.
    #[must_use]
    pub fn wrap(&self, launcher: &Path, request: &RunRequest) -> Option<RunRequest> {
        let [command] = request.pipeline.as_slice() else {
            return None;
        };
        let mut args: Vec<BString> = Vec::with_capacity(command.args.len().saturating_add(4));
        args.push("-p".into());
        args.push(self.render().into());
        args.push("--".into());
        args.push(command.program.clone());
        args.extend(command.args.iter().cloned());
        Some(RunRequest {
            pipeline: vec![CommandSpec {
                program: path::from_native(launcher),
                args,
            }],
            stdin: Input::Null,
            tee: false,
            ..request.clone()
        })
    }
}

/// Check that `path` can appear in a profile and return its text.
fn validate(path: &Path) -> Result<String, ProfileError> {
    let text = path
        .to_str()
        .ok_or_else(|| ProfileError::NotUtf8(path.to_path_buf()))?;
    if text.contains('\0') {
        return Err(ProfileError::Nul(path.to_path_buf()));
    }
    if text.chars().any(char::is_control) {
        return Err(ProfileError::Control(path.to_path_buf()));
    }
    if text == "/" {
        return Ok(String::from("/"));
    }
    let Some(relative) = text.strip_prefix('/') else {
        return Err(ProfileError::Relative(path.to_path_buf()));
    };
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    if relative
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(ProfileError::NotCanonical(path.to_path_buf()));
    }
    Ok(format!("/{relative}"))
}

/// Check that `dir` can be a tree rule: a valid path other than the root directory.
fn validate_tree(dir: &Path) -> Result<String, ProfileError> {
    let text = validate(dir)?;
    if text == "/" {
        return Err(ProfileError::Root(dir.to_path_buf()));
    }
    Ok(text)
}

/// Return `true` if the canonical path `path` is strictly below the canonical path `dir`.
fn is_below(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
}

/// Write `value` as a string literal of the profile language.
fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len().saturating_add(2));
    quoted.push('"');
    for character in value.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn filters<I>(kind: &str, paths: I) -> Vec<String>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    paths
        .into_iter()
        .map(|path| format!("({kind} {})", quote(path.as_ref())))
        .collect()
}

fn rule(text: &mut String, operations: &str, filters: &[String]) {
    if filters.is_empty() {
        return;
    }
    text.push_str("(allow ");
    text.push_str(operations);
    for filter in filters {
        text.push(' ');
        text.push_str(filter);
    }
    text.push_str(")\n");
}

/// The libraries that a Mach-O program loads, other than system libraries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkedLibraries {
    /// The canonical path of each library, in sorted order.
    pub files: Vec<PathBuf>,
    /// The symbolic links that the loader crosses to find the libraries, in
    /// sorted order. A profile must allow attribute reads of each of them.
    pub links: Vec<PathBuf>,
}

/// Return the libraries that the Mach-O program at `program` loads, other
/// than libraries on the sealed system volume.
///
/// The search follows the load commands of each library, also weak and
/// re-exported libraries, and resolves `@executable_path`, `@loader_path`, and
/// `@rpath`. A file that is not Mach-O, such as a script, loads no library.
/// A universal file uses the slice for `machine` (`arm64` or `x86_64`).
///
/// Return `None` if a header is not valid, if a library cannot be found, or if
/// the program loads more than 64 libraries. The caller must then not trust a
/// sandboxed run of the program.
#[must_use]
pub fn linked_libraries(
    host: &dyn Host,
    program: &Path,
    machine: &[u8],
) -> Option<LinkedLibraries> {
    let program = host.canonicalize(program).ok()?;
    let executable_dir = program.parent()?.to_path_buf();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut links: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending: Vec<(PathBuf, Vec<String>)> = vec![(program, Vec::new())];
    while let Some((image, inherited_rpaths)) = pending.pop() {
        let Some(commands) = read_load_commands(host, &image, machine)? else {
            continue;
        };
        let loader_dir = image.parent()?.to_path_buf();
        let mut rpaths = commands.rpaths.clone();
        rpaths.extend(inherited_rpaths);
        for name in &commands.libraries {
            let resolved = resolve_install_name(host, name, &loader_dir, &executable_dir, &rpaths)?;
            let Some((candidate, resolved)) = resolved else {
                continue;
            };
            if on_system_volume(&resolved) || found.contains(&resolved) {
                continue;
            }
            links.extend(path_links(host, &candidate)?);
            if found.len() >= MAX_LINKED_LIBRARIES {
                return None;
            }
            found.push(resolved.clone());
            // `@rpath` entries of a loading image also apply to the libraries it loads.
            let mut forwarded: Vec<String> = commands
                .rpaths
                .iter()
                .filter_map(|rpath| expand_loader_path(rpath, &loader_dir, &executable_dir))
                .collect();
            forwarded.extend(
                rpaths
                    .iter()
                    .filter(|rpath| !rpath.starts_with('@'))
                    .cloned(),
            );
            pending.push((resolved, forwarded));
        }
    }
    found.sort();
    Some(LinkedLibraries {
        files: found,
        links: links.into_iter().collect(),
    })
}

/// Return the symbolic links that a lookup of the absolute path `path` crosses.
///
/// Seatbelt checks an attribute read of each link that a path lookup crosses,
/// also a link in the middle of the path, such as `/opt/homebrew/opt/pcre2` in
/// `/opt/homebrew/opt/pcre2/lib/libpcre2-8.0.dylib`. Each returned path is a
/// link whose parent directory is canonical, in the order of the lookup. The
/// lookup stops at the first missing component. Return `None` for a relative
/// path, for an error other than a missing component, and for a lookup that
/// crosses more than 32 links.
#[must_use]
pub fn path_links(host: &dyn Host, path: &Path) -> Option<Vec<PathBuf>> {
    /// Push the parts of `path` so that the first part is popped first.
    /// `None` stands for a `..` part.
    fn push_parts(pending: &mut Vec<Option<std::ffi::OsString>>, path: &Path) {
        let parts: Vec<Option<std::ffi::OsString>> = path
            .components()
            .filter_map(|part| match part {
                Component::Normal(name) => Some(Some(name.to_os_string())),
                Component::ParentDir => Some(None),
                Component::CurDir | Component::RootDir | Component::Prefix(_) => None,
            })
            .collect();
        pending.extend(parts.into_iter().rev());
    }
    if !path.is_absolute() {
        return None;
    }
    let mut pending = Vec::new();
    push_parts(&mut pending, path);
    let mut current = PathBuf::from("/");
    let mut links = Vec::new();
    while let Some(part) = pending.pop() {
        let Some(name) = part else {
            current.pop();
            continue;
        };
        let next = current.join(name);
        match host.metadata(&next, Follow::No) {
            Ok(metadata) if metadata.kind == FileKind::Symlink => {
                if links.len() >= 32 {
                    return None;
                }
                let target = host.read_link(&next).ok()?;
                links.push(next);
                if target.is_absolute() {
                    current = PathBuf::from("/");
                }
                push_parts(&mut pending, &target);
            }
            Ok(_) => current = next,
            Err(error) if error.kind == std::io::ErrorKind::NotFound => return Some(links),
            Err(_) => return None,
        }
    }
    Some(links)
}

/// Return `true` if `path` is below a root on the sealed system volume.
///
/// A path with a `..` component can lead out of a root, so it is never on the
/// system volume.
fn on_system_volume(path: &Path) -> bool {
    !path
        .components()
        .any(|component| component == Component::ParentDir)
        && SYSTEM_READ_ROOTS
            .iter()
            .chain(SYSTEM_EXEC_ROOTS)
            .any(|root| path.starts_with(root))
}

fn expand_loader_path(rpath: &str, loader_dir: &Path, executable_dir: &Path) -> Option<String> {
    let expanded = if let Some(rest) = rpath.strip_prefix("@loader_path") {
        format!("{}{rest}", loader_dir.to_str()?)
    } else if let Some(rest) = rpath.strip_prefix("@executable_path") {
        format!("{}{rest}", executable_dir.to_str()?)
    } else {
        rpath.to_owned()
    };
    Some(expanded)
}

/// Resolve one install name to the matching candidate path and its canonical
/// path. Return `Some(None)` for a library that the shared cache holds, and
/// `None` if no file matches.
fn resolve_install_name(
    host: &dyn Host,
    name: &str,
    loader_dir: &Path,
    executable_dir: &Path,
    rpaths: &[String],
) -> Option<Option<(PathBuf, PathBuf)>> {
    let candidates: Vec<String> = if let Some(rest) = name.strip_prefix("@rpath") {
        rpaths
            .iter()
            .filter_map(|rpath| expand_loader_path(rpath, loader_dir, executable_dir))
            .map(|rpath| format!("{rpath}{rest}"))
            .collect()
    } else {
        vec![expand_loader_path(name, loader_dir, executable_dir)?]
    };
    for candidate in &candidates {
        let candidate = Path::new(candidate);
        if !candidate.is_absolute() {
            continue;
        }
        if on_system_volume(candidate) {
            return Some(None);
        }
        if let Ok(resolved) = host.canonicalize(candidate) {
            return Some(Some((candidate.to_path_buf(), resolved)));
        }
    }
    None
}

struct LoadCommands {
    libraries: Vec<String>,
    rpaths: Vec<String>,
}

const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const LC_REQ_DYLD: u32 = 0x8000_0000;
const LC_LOAD_DYLIB: u32 = 0xc;
const LC_LOAD_WEAK_DYLIB: u32 = 0x18 | LC_REQ_DYLD;
const LC_RPATH: u32 = 0x1c | LC_REQ_DYLD;
const LC_REEXPORT_DYLIB: u32 = 0x1f | LC_REQ_DYLD;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x23 | LC_REQ_DYLD;

/// Read the library and `@rpath` load commands of the Mach-O file at `image`.
///
/// Return `Some(None)` for a file that is not Mach-O, and `None` for a Mach-O
/// file that this reader cannot parse.
fn read_load_commands(
    host: &dyn Host,
    image: &Path,
    machine: &[u8],
) -> Option<Option<LoadCommands>> {
    let bytes = host
        .read(
            image,
            ReadRange::Slice {
                offset: 0,
                len: Some(4096),
            },
        )
        .ok()?;
    let Some(magic) = be_u32(&bytes, 0) else {
        return Some(None);
    };
    let offset = match magic {
        FAT_MAGIC | FAT_MAGIC_64 => fat_slice_offset(&bytes, magic == FAT_MAGIC_64, machine)?,
        _ if le_u32(&bytes, 0) == Some(MH_MAGIC_64) => 0,
        _ => return Some(None),
    };
    let header = host
        .read(
            image,
            ReadRange::Slice {
                offset,
                len: Some(MAX_MACHO_HEADER),
            },
        )
        .ok()?;
    if le_u32(&header, 0)? != MH_MAGIC_64 {
        return None;
    }
    let count = usize::try_from(le_u32(&header, 16)?).ok()?;
    let size = usize::try_from(le_u32(&header, 20)?).ok()?;
    let commands = header.get(32..32_usize.checked_add(size)?)?;
    let mut position = 0_usize;
    let mut found = LoadCommands {
        libraries: Vec::new(),
        rpaths: Vec::new(),
    };
    for _ in 0..count {
        let command = le_u32(commands, position)?;
        let length = usize::try_from(le_u32(commands, position.checked_add(4)?)?).ok()?;
        if length < 12 {
            return None;
        }
        let body = commands.get(position..position.checked_add(length)?)?;
        let target = match command {
            LC_LOAD_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB | LC_LOAD_UPWARD_DYLIB => {
                Some(&mut found.libraries)
            }
            LC_RPATH => Some(&mut found.rpaths),
            _ => None,
        };
        if let Some(target) = target {
            let start = usize::try_from(le_u32(body, 8)?).ok()?;
            let text = body.get(start..)?;
            let end = text
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(text.len());
            target.push(std::str::from_utf8(text.get(..end)?).ok()?.to_owned());
        }
        position = position.checked_add(length)?;
    }
    Some(Some(found))
}

fn fat_slice_offset(bytes: &[u8], wide: bool, machine: &[u8]) -> Option<u64> {
    let wanted = match machine {
        b"arm64" | b"arm64e" => CPU_TYPE_ARM64,
        b"x86_64" => CPU_TYPE_X86_64,
        _ => return None,
    };
    let count = usize::try_from(be_u32(bytes, 4)?).ok()?;
    let entry = if wide { 32 } else { 20 };
    for index in 0..count.min(32) {
        let base = index.checked_mul(entry)?.checked_add(8)?;
        if be_u32(bytes, base)? != wanted {
            continue;
        }
        return if wide {
            let high = u64::from(be_u32(bytes, base.checked_add(8)?)?);
            let low = u64::from(be_u32(bytes, base.checked_add(12)?)?);
            Some((high << 32) | low)
        } else {
            Some(u64::from(be_u32(bytes, base.checked_add(8)?)?))
        };
    }
    None
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let slice = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Output;
    #[cfg(unix)]
    use crate::{PureHost, SystemInfo};

    fn request(program: &str, args: &[&str]) -> RunRequest {
        RunRequest {
            pipeline: vec![CommandSpec {
                program: program.into(),
                args: args.iter().map(|arg| BString::from(*arg)).collect(),
            }],
            cwd: "/".into(),
            env: Vec::new(),
            stdin: Input::Inherit,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: true,
            default_error_mode: false,
        }
    }

    #[test]
    fn profile_paths_reject_nul_relative_and_noncanonical_paths() {
        let mut profile = SeatbeltProfile::new();
        assert!(matches!(
            profile.allow_read(Path::new("relative/file")),
            Err(ProfileError::Relative(_))
        ));
        assert!(matches!(
            profile.allow_read(Path::new("/a/../etc/passwd")),
            Err(ProfileError::NotCanonical(_))
        ));
        assert!(matches!(
            profile.allow_read(Path::new("/a/./b")),
            Err(ProfileError::NotCanonical(_))
        ));
        assert!(matches!(
            profile.allow_read(Path::new("/a/b\0c")),
            Err(ProfileError::Nul(_))
        ));
        assert_eq!(profile, SeatbeltProfile::new());
    }

    #[test]
    fn profile_paths_reject_double_slashes_control_characters_and_root_trees()
    -> Result<(), ProfileError> {
        let mut profile = SeatbeltProfile::new();
        for path in ["//", "///", "/a//", "/a//b"] {
            assert!(
                matches!(
                    profile.allow_read(Path::new(path)),
                    Err(ProfileError::NotCanonical(_))
                ),
                "{path}"
            );
        }
        for path in ["/a\nb", "/a\tb", "/a\u{7f}b", "/a\u{85}b"] {
            assert!(
                matches!(
                    profile.allow_list(Path::new(path)),
                    Err(ProfileError::Control(_))
                ),
                "{path:?}"
            );
        }
        assert!(matches!(
            profile.allow_read_tree(Path::new("/")),
            Err(ProfileError::Root(_))
        ));
        assert!(matches!(
            profile.allow_exec_tree(Path::new("/")),
            Err(ProfileError::Root(_))
        ));
        assert!(matches!(
            profile.allow_writes_in(Path::new("/")),
            Err(ProfileError::Root(_))
        ));
        assert!(matches!(
            profile.exclude_tree(Path::new("/")),
            Err(ProfileError::Root(_))
        ));
        assert_eq!(profile, SeatbeltProfile::new());
        // The root directory is still a valid single path, and a trailing slash
        // of another path is removed.
        profile
            .allow_list(Path::new("/"))?
            .allow_read(Path::new("/a/"))?;
        let text = profile.render();
        assert!(text.contains("(allow file-read* (literal \"/\"))"));
        assert!(text.contains("(literal \"/a\")"));
        Ok(())
    }

    #[test]
    fn metadata_reads_name_only_allowed_paths_and_their_parents() -> Result<(), ProfileError> {
        let mut profile = SeatbeltProfile::new();
        profile
            .allow_exec(Path::new("/opt/tool/bin/tool"))?
            .allow_read_tree(Path::new("/opt/py/3.12"))?
            .allow_metadata(Path::new("/opt/homebrew/bin/python3"))?;
        let text = profile.render();
        // No rule allows attribute reads of every path.
        assert!(!text.contains("(allow file-read-metadata)"));
        let line = text
            .lines()
            .find(|line| line.starts_with("(allow file-read-metadata "))
            .unwrap_or_default();
        for parent in [
            "/",
            "/opt",
            "/opt/tool",
            "/opt/tool/bin",
            "/opt/py",
            "/opt/homebrew",
            "/opt/homebrew/bin",
            "/opt/homebrew/bin/python3",
            "/usr",
            "/System/Volumes/Data",
            "/System/Cryptexes/OS",
        ] {
            assert!(
                line.contains(&format!("(literal \"{parent}\")")),
                "{parent}"
            );
        }
        // Parents are literals, never subpaths, so a sibling stays hidden.
        assert!(!line.contains("subpath"));
        assert!(!line.contains("\"/opt/other\""));
        assert!(!line.contains("\"/Users\""));
        Ok(())
    }

    #[test]
    fn an_excluded_subtree_leaves_the_enclosing_trees() -> Result<(), ProfileError> {
        let mut profile = SeatbeltProfile::new();
        profile
            .allow_read_tree(Path::new("/opt/py/3.12"))?
            .allow_exec_tree(Path::new("/opt/py/3.12"))?
            .allow_read_tree(Path::new("/opt/other"))?
            .exclude_tree(Path::new("/opt/py/3.12/lib/site-packages"))?
            .allow_list(Path::new("/opt/py/3.12/lib/site-packages"))?;
        let text = profile.render();
        let filter = "(require-all (subpath \"/opt/py/3.12\") \
                      (require-not (subpath \"/opt/py/3.12/lib/site-packages\")))";
        assert!(text.contains(&format!("(allow process-exec {filter})")));
        assert!(text.contains(filter));
        assert!(text.contains("(subpath \"/opt/other\")"));
        assert!(text.contains("(allow file-read* (literal \"/opt/py/3.12/lib/site-packages\"))"));
        assert!(is_below("/a/b", "/a"));
        assert!(!is_below("/ab", "/a"));
        assert!(!is_below("/a", "/a"));
        Ok(())
    }

    #[test]
    fn the_system_volume_excludes_the_data_volume_and_parent_components() {
        for system in [
            "/usr/lib/libSystem.B.dylib",
            "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
            "/System/Volumes/Preboot/Cryptexes/OS/usr/lib/libc++.1.dylib",
            "/usr/bin/true",
        ] {
            assert!(on_system_volume(Path::new(system)), "{system}");
        }
        for other in [
            "/System/Volumes/Data/Users/me/libevil.dylib",
            "/System/Volumes/Data/opt/homebrew/lib/libz.dylib",
            "/System/libother.dylib",
            "/usr/lib/../../opt/evil/libevil.dylib",
            "/usr/lib/../local/lib/libz.dylib",
            "/opt/homebrew/lib/libz.dylib",
        ] {
            assert!(!on_system_volume(Path::new(other)), "{other}");
        }
    }

    #[test]
    fn profile_literals_escape_quotes_and_backslashes() -> Result<(), ProfileError> {
        let mut profile = SeatbeltProfile::new();
        profile.allow_read(Path::new("/tmp/we\"ird\\dir/x\")) (allow default"))?;
        let text = profile.render();
        assert!(text.contains(r#"(literal "/tmp/we\"ird\\dir/x\")) (allow default")"#));
        // The only `allow default` text is inside the escaped literal.
        assert!(!text.lines().any(|line| line.starts_with("(allow default")));
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        Ok(())
    }

    #[test]
    fn profile_denies_by_default_and_lists_only_named_paths() -> Result<(), ProfileError> {
        let mut profile = SeatbeltProfile::new();
        profile
            .allow_exec(Path::new("/build/cmTC_1"))?
            .allow_list(Path::new("/build"))?
            .allow_read_tree(Path::new("/opt/py/"))?;
        let text = profile.render();
        assert!(text.starts_with("(version 1)\n(deny default (with send-signal SIGKILL))\n"));
        assert!(text.contains("(allow process-exec (literal \"/build/cmTC_1\"))"));
        assert!(text.contains("(subpath \"/opt/py\")"));
        assert!(text.contains("(allow file-read-data (literal \"/\"))"));
        assert!(text.contains("(allow file-read* (literal \"/build\"))"));
        assert!(!text.contains("process-fork"));
        assert!(!text.contains("file-write*"));
        assert!(!text.contains("network"));
        assert!(!profile.allows_child_processes());

        profile
            .allow_child_processes()
            .allow_writes_in(Path::new("/tmp/private"))?;
        let text = profile.render();
        assert!(text.contains("(allow process-fork)"));
        assert!(text.contains("(subpath \"/usr/bin\")"));
        assert!(text.contains("(literal \"/dev/tty\")"));
        assert!(text.contains("(allow file-read* file-write* (subpath \"/tmp/private\"))"));
        Ok(())
    }

    #[test]
    fn wrap_keeps_the_program_spelling_and_reads_no_input() {
        let profile = SeatbeltProfile::new();
        let original = request("python3", &["-c", "print(1)"]);
        let wrapped = profile
            .wrap(Path::new(SANDBOX_EXEC), &original)
            .unwrap_or_else(|| request("missing", &[]));
        let [command] = wrapped.pipeline.as_slice() else {
            panic!("one command expected");
        };
        assert_eq!(command.program, SANDBOX_EXEC);
        assert_eq!(command.args.first().map(|arg| &arg[..]), Some(&b"-p"[..]));
        assert_eq!(
            command.args.get(2..).map(<[BString]>::to_vec),
            Some(vec![
                BString::from("--"),
                BString::from("python3"),
                BString::from("-c"),
                BString::from("print(1)"),
            ])
        );
        assert_eq!(wrapped.stdin, Input::Null);
        assert!(!wrapped.tee);
        assert_eq!(wrapped.env, original.env);
        let mut pipeline = original;
        pipeline.pipeline.push(CommandSpec {
            program: "cat".into(),
            args: Vec::new(),
        });
        assert!(profile.wrap(Path::new(SANDBOX_EXEC), &pipeline).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn availability_needs_darwin_the_launcher_and_processes() -> crate::HostResult<()> {
        let host = PureHost::default();
        assert_eq!(availability(&host), SandboxAvailability::Unavailable);
        host.set_command_handler(|_, _, _| Ok(crate::RunOutput::default()))?;
        host.seed_file(Path::new(SANDBOX_EXEC), b"")?;
        assert_eq!(availability(&host), SandboxAvailability::Unavailable);
        host.set_system(SystemInfo {
            sysname: "Darwin".into(),
            release: "27.0.0".into(),
            version: "test".into(),
            machine: "arm64".into(),
            hostname: "test".into(),
            cpu_count: 1,
            physical_cpu_count: 0,
            total_memory: 0,
            pid: 1,
        })?;
        assert_eq!(
            availability(&host),
            SandboxAvailability::Available(PathBuf::from(SANDBOX_EXEC))
        );
        Ok(())
    }

    #[cfg(unix)]
    fn macho(commands: &[(u32, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (command, name) in commands {
            let mut text = name.as_bytes().to_vec();
            text.push(0);
            while (12 + text.len()) % 8 != 0 {
                text.push(0);
            }
            let size = u32::try_from(12 + text.len()).unwrap_or(0);
            body.extend_from_slice(&command.to_le_bytes());
            body.extend_from_slice(&size.to_le_bytes());
            body.extend_from_slice(&12_u32.to_le_bytes());
            body.extend_from_slice(&text);
        }
        let mut file = Vec::new();
        file.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        file.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        file.extend_from_slice(&[0; 8]);
        let count = u32::try_from(commands.len()).unwrap_or(0);
        file.extend_from_slice(&count.to_le_bytes());
        file.extend_from_slice(&u32::try_from(body.len()).unwrap_or(0).to_le_bytes());
        file.extend_from_slice(&[0; 8]);
        file.extend_from_slice(&body);
        file
    }

    #[cfg(unix)]
    #[test]
    fn linked_libraries_follow_rpaths_and_skip_the_system_volume() -> crate::HostResult<()> {
        let host = PureHost::default();
        host.seed_file(
            Path::new("/opt/tool/bin/tool"),
            &macho(&[
                (LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"),
                (LC_LOAD_DYLIB, "@rpath/libone.dylib"),
                (LC_RPATH, "@loader_path/../lib"),
                (LC_LOAD_WEAK_DYLIB, "/opt/dep/lib/libtwo.dylib"),
            ]),
        )?;
        host.seed_file(
            Path::new("/opt/tool/lib/libone.dylib"),
            &macho(&[(LC_REEXPORT_DYLIB, "@loader_path/libthree.dylib")]),
        )?;
        host.seed_file(Path::new("/opt/tool/lib/libthree.dylib"), &macho(&[]))?;
        host.seed_file(Path::new("/opt/dep/lib/libtwo.dylib"), &macho(&[]))?;
        host.seed_file(Path::new("/opt/tool/bin/script"), b"#!/bin/sh\necho hi\n")?;
        assert_eq!(
            linked_libraries(&host, Path::new("/opt/tool/bin/tool"), b"arm64")
                .map(|linked| linked.files),
            Some(vec![
                PathBuf::from("/opt/dep/lib/libtwo.dylib"),
                PathBuf::from("/opt/tool/lib/libone.dylib"),
                PathBuf::from("/opt/tool/lib/libthree.dylib"),
            ])
        );
        assert_eq!(
            linked_libraries(&host, Path::new("/opt/tool/bin/script"), b"arm64"),
            Some(LinkedLibraries::default())
        );
        host.seed_file(
            Path::new("/opt/tool/bin/broken"),
            &macho(&[(LC_LOAD_DYLIB, "@rpath/libmissing.dylib")]),
        )?;
        assert_eq!(
            linked_libraries(&host, Path::new("/opt/tool/bin/broken"), b"arm64"),
            None
        );
        // The loader crosses a link to find a library. The profile needs it.
        host.symlink(Path::new("/opt/dep"), Path::new("/opt/optlink"))?;
        host.seed_file(
            Path::new("/opt/tool/bin/viaopt"),
            &macho(&[(LC_LOAD_DYLIB, "/opt/optlink/lib/libtwo.dylib")]),
        )?;
        assert_eq!(
            linked_libraries(&host, Path::new("/opt/tool/bin/viaopt"), b"arm64"),
            Some(LinkedLibraries {
                files: vec![PathBuf::from("/opt/dep/lib/libtwo.dylib")],
                links: vec![PathBuf::from("/opt/optlink")],
            })
        );
        // A `..` name that leaves the system volume is not a shared-cache library.
        host.create_dir_all(Path::new("/usr/lib"))?;
        host.seed_file(
            Path::new("/opt/tool/bin/escape"),
            &macho(&[(LC_LOAD_DYLIB, "/usr/lib/../../opt/dep/lib/libtwo.dylib")]),
        )?;
        assert_eq!(
            linked_libraries(&host, Path::new("/opt/tool/bin/escape"), b"arm64")
                .map(|linked| linked.files),
            Some(vec![PathBuf::from("/opt/dep/lib/libtwo.dylib")])
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn path_links_list_every_link_that_a_lookup_crosses() -> crate::HostResult<()> {
        let host = PureHost::default();
        host.seed_file(Path::new("/opt/cellar/py/3.12/bin/python3.12"), b"")?;
        host.create_dir_all(Path::new("/opt/brew/bin"))?;
        host.create_dir_all(Path::new("/opt/brew/opt"))?;
        host.create_dir_all(Path::new("/opt/cellar/py/3.12/libexec"))?;
        host.symlink(
            Path::new("../../cellar/py/3.12/libexec/python3"),
            Path::new("/opt/brew/bin/python3"),
        )?;
        host.symlink(
            Path::new("/opt/cellar/py/3.12/bin/python3.12"),
            Path::new("/opt/cellar/py/3.12/libexec/python3"),
        )?;
        host.symlink(
            Path::new("../../cellar/py/3.12"),
            Path::new("/opt/brew/opt/py"),
        )?;
        assert_eq!(
            path_links(&host, Path::new("/opt/brew/bin/python3")),
            Some(vec![
                PathBuf::from("/opt/brew/bin/python3"),
                PathBuf::from("/opt/cellar/py/3.12/libexec/python3"),
            ])
        );
        // A link in the middle of the path counts too.
        assert_eq!(
            path_links(&host, Path::new("/opt/brew/opt/py/bin/python3.12")),
            Some(vec![PathBuf::from("/opt/brew/opt/py")])
        );
        assert_eq!(
            path_links(&host, Path::new("/opt/cellar/py/3.12/bin/python3.12")),
            Some(Vec::new())
        );
        assert_eq!(
            path_links(&host, Path::new("/opt/brew/opt/py/missing/file")),
            Some(vec![PathBuf::from("/opt/brew/opt/py")])
        );
        assert_eq!(path_links(&host, Path::new("relative")), None);
        host.symlink(Path::new("loop"), Path::new("/opt/brew/bin/loop"))?;
        assert_eq!(path_links(&host, Path::new("/opt/brew/bin/loop")), None);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    mod native {
        use super::*;
        use crate::{NativeHost, ProcessResult};

        type TestResult = Result<(), Box<dyn std::error::Error>>;

        fn compile(host: &NativeHost, dir: &Path, name: &str, source: &str) -> Option<PathBuf> {
            let source_file = dir.join(format!("{name}.c"));
            host.write(&source_file, source.as_bytes(), crate::WriteMode::Truncate)
                .ok()?;
            let program = dir.join(name);
            let mut build = request(
                "/usr/bin/cc",
                &["-O2", "-o", program.to_str()?, source_file.to_str()?],
            );
            build.env = host.env_all();
            build.tee = false;
            let output = host.run_bounded(&build, 1 << 20).ok()?;
            (output.results == [ProcessResult::Exited(0)]).then_some(program)
        }

        fn sandboxed(host: &NativeHost, program: &Path, args: &[&str]) -> Option<crate::RunOutput> {
            let SandboxAvailability::Available(launcher) = availability(host) else {
                return None;
            };
            let program = host.canonicalize(program).ok()?;
            let mut profile = SeatbeltProfile::new();
            profile.allow_exec(&program).ok()?;
            profile.allow_list(program.parent()?).ok()?;
            let mut original = request(program.to_str()?, args);
            original.tee = false;
            let wrapped = profile.wrap(&launcher, &original)?;
            host.run_bounded(&wrapped, 1 << 20).ok()
        }

        #[test]
        fn seatbelt_runs_a_pure_binary_and_kills_a_reader_of_another_file() -> TestResult {
            let host = NativeHost::new()?;
            if availability(&host) == SandboxAvailability::Unavailable {
                return Ok(());
            }
            let scratch = tempfile_dir(&host, "sandbox-native")?;
            let Some(pure) = compile(
                &host,
                &scratch,
                "pure",
                "#include <stdio.h>\n#include <string.h>\nint main(void){printf(\"%s\", strerror(2));return 0;}\n",
            ) else {
                return Ok(());
            };
            let reader = compile(
                &host,
                &scratch,
                "reader",
                "#include <stdio.h>\nint main(int c,char**v){FILE*f=fopen(v[1],\"r\");\
                 if(!f){puts(\"absent\");return 0;}char b[64];size_t n=fread(b,1,63,f);\
                 b[n]=0;fputs(b,stdout);return 0;}\n",
            )
            .ok_or("cannot compile the reader")?;
            let outside = scratch.join("outside.txt");
            host.write(&outside, b"secret", crate::WriteMode::Truncate)?;

            let result = sandboxed(&host, &pure, &[]).ok_or("no sandboxed result")?;
            assert_eq!(result.results, [ProcessResult::Exited(0)]);
            assert_eq!(result.stdout, b"No such file or directory");

            let outside_text = outside.to_str().ok_or("path")?;
            let denied = sandboxed(&host, &reader, &[outside_text]).ok_or("no result")?;
            assert_eq!(denied.results, [ProcessResult::Signaled(9)]);
            assert!(denied.stdout.is_empty());

            // Seatbelt does not see a lookup of a missing file. This is why a
            // caller compares a sandboxed result with a live result.
            let missing = scratch.join("missing.txt");
            let missing =
                sandboxed(&host, &reader, &[missing.to_str().ok_or("path")?]).ok_or("no result")?;
            assert_eq!(missing.results, [ProcessResult::Exited(0)]);
            assert_eq!(missing.stdout, b"absent\n");
            host.remove_dir_all(&scratch)?;
            Ok(())
        }

        #[test]
        fn seatbelt_kills_attribute_reads_of_an_unlisted_file() -> TestResult {
            let host = NativeHost::new()?;
            if availability(&host) == SandboxAvailability::Unavailable {
                return Ok(());
            }
            let scratch = tempfile_dir(&host, "sandbox-native-stat")?;
            let Some(prober) = compile(
                &host,
                &scratch,
                "prober",
                "#include <stdio.h>\n#include <sys/stat.h>\n#include <unistd.h>\n\
                 int main(int c,char**v){struct stat s;int r=v[1][0]=='a'?access(v[2],R_OK):\
                 v[1][0]=='l'?lstat(v[2],&s):stat(v[2],&s);printf(\"%d\",r);return 0;}\n",
            ) else {
                return Ok(());
            };
            let tree = scratch.join("tree");
            host.create_dir_all(&tree.join("hidden"))?;
            host.write(&tree.join("open.txt"), b"x", crate::WriteMode::Truncate)?;
            host.write(&tree.join("hidden/h.txt"), b"x", crate::WriteMode::Truncate)?;
            let unlisted = scratch.join("unlisted.txt");
            host.write(&unlisted, b"x", crate::WriteMode::Truncate)?;

            let run = |mode: &str, target: &Path| -> Option<crate::RunOutput> {
                let SandboxAvailability::Available(launcher) = availability(&host) else {
                    return None;
                };
                let program = host.canonicalize(&prober).ok()?;
                let mut profile = SeatbeltProfile::new();
                profile.allow_exec(&program).ok()?;
                profile.allow_list(program.parent()?).ok()?;
                profile.allow_read_tree(&tree).ok()?;
                profile.exclude_tree(&tree.join("hidden")).ok()?;
                let mut original = request(program.to_str()?, &[mode, target.to_str()?]);
                original.tee = false;
                host.run_bounded(&profile.wrap(&launcher, &original)?, 1 << 20)
                    .ok()
            };
            for mode in ["s", "l", "a"] {
                let allowed = run(mode, &tree.join("open.txt")).ok_or("no result")?;
                assert_eq!(allowed.results, [ProcessResult::Exited(0)], "{mode}");
                assert_eq!(allowed.stdout, b"0", "{mode}");
                // A parent directory of an allowed tree is visible.
                let parent = run(mode, &scratch).ok_or("no result")?;
                assert_eq!(parent.stdout, b"0", "{mode}");
                // A sibling of an allowed path and an excluded subtree are not.
                for hidden in [unlisted.clone(), tree.join("hidden/h.txt")] {
                    let denied = run(mode, &hidden).ok_or("no result")?;
                    assert_eq!(denied.results, [ProcessResult::Signaled(9)], "{mode}");
                    assert!(denied.stdout.is_empty());
                }
            }
            host.remove_dir_all(&scratch)?;
            Ok(())
        }

        #[test]
        fn seatbelt_kills_a_child_process_and_a_write() -> TestResult {
            let host = NativeHost::new()?;
            if availability(&host) == SandboxAvailability::Unavailable {
                return Ok(());
            }
            let scratch = tempfile_dir(&host, "sandbox-native-spawn")?;
            let Some(spawner) = compile(
                &host,
                &scratch,
                "spawner",
                "#include <spawn.h>\n#include <stdio.h>\nextern char**environ;\
                 int main(void){pid_t p;char*a[]={\"/usr/bin/true\",0};\
                 int r=posix_spawn(&p,\"/usr/bin/true\",0,0,a,environ);printf(\"%d\",r);return 0;}\n",
            ) else {
                return Ok(());
            };
            let writer = compile(
                &host,
                &scratch,
                "writer",
                "#include <stdio.h>\nint main(int c,char**v){FILE*f=fopen(v[1],\"w\");\
                 printf(\"%d\",f!=0);return 0;}\n",
            )
            .ok_or("cannot compile the writer")?;
            let spawned = sandboxed(&host, &spawner, &[]).ok_or("no result")?;
            assert_eq!(spawned.results, [ProcessResult::Signaled(9)]);
            let target = scratch.join("written.txt");
            let written =
                sandboxed(&host, &writer, &[target.to_str().ok_or("path")?]).ok_or("no result")?;
            assert_eq!(written.results, [ProcessResult::Signaled(9)]);
            assert!(host.metadata(&target, Follow::No).is_err());
            let machine = host.system().machine;
            let libraries = linked_libraries(&host, &spawner, &machine).unwrap_or_default();
            assert!(libraries.files.is_empty(), "{libraries:?}");
            host.remove_dir_all(&scratch)?;
            Ok(())
        }

        fn tempfile_dir(host: &NativeHost, name: &str) -> crate::HostResult<PathBuf> {
            let base = host.canonicalize(&std::env::temp_dir())?;
            let dir = base.join(format!("rcmake-{name}-{}", host.system().pid));
            let _ = host.remove_dir_all(&dir);
            host.create_dir_all(&dir)?;
            host.canonicalize(&dir)
        }
    }
}

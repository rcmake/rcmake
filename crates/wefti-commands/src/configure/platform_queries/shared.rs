// SPDX-License-Identifier: MIT OR Apache-2.0

//! Platform queries that configures in other build directories reuse.
//!
//! A verified query result goes into the cross-tree facts of the user probe
//! cache. The key holds the program, its arguments, its environment, its error
//! stream mode, the earlier `PATH` misses, and the program digest. The trace
//! holds the program digest and each earlier `PATH` miss. Before a hit, the
//! live platform state digest of the query must equal the stored one, as for a
//! result of this session.
//!
//! Two query shapes can reuse a result with any exit status, because their
//! result depends only on stamped inputs:
//!
//! - `ld -v` of `Internal/CMakeDetermineLinkerId.cmake`, which merges the error
//!   stream into the output stream. Its state holds the linker libraries.
//! - `xcrun -find <tool>` and `xcrun --find <tool>`, also from a project
//!   listfile. A miss (for example exit status 72) has a state that holds each
//!   directory that `xcrun` searches, so a new tool in one of them changes it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_host::{FileKind, Follow, Host, Output, ProcessResult, RunOutput, RunRequest, path};
use wefti_json::Value;
use wefti_store::{Digest, Domain, KeyHasher};

use super::{Query, is_executable, stamp_input_state};
use crate::configure::try_compile::crosstree::{self, CrossTree, FactKey};

/// The developer directories of Xcode and the Command Line Tools.
const XCODE_DEVELOPER: &str = "/Applications/Xcode.app/Contents/Developer";
const CLT_DEVELOPER: &str = "/Library/Developer/CommandLineTools";

/// The links that `xcode-select` reads, in its order.
const SELECT_LINKS: [&str; 3] = [
    "/var/select/developer_dir",
    "/var/db/xcode_select_link",
    "/usr/share/xcode-select/xcode_dir_link",
];

/// The most `PATH` directories that a miss state holds. A longer `PATH` gives
/// no state, so the miss is not reused.
const MAX_SEARCH_DIRS: usize = 128;

impl Query {
    /// `xcrun -find <tool>` or `xcrun --find <tool>`.
    pub(super) fn is_xcrun_find(&self) -> bool {
        self.program == Path::new("/usr/bin/xcrun")
            && matches!(self.args.as_slice(), [flag, _] if flag == "-find" || flag == "--find")
    }

    /// `ld -v` of an admitted Apple linker.
    pub(super) fn is_linker_version(&self) -> bool {
        is_linker_version(&self.program, &self.args)
    }

    /// Return `true` if a result with any exit status depends only on the
    /// stamped inputs, so that it can be reused.
    pub(super) fn any_exit(&self) -> bool {
        self.is_xcrun_find() || self.is_linker_version()
    }
}

pub(super) fn is_linker_version(program: &Path, args: &[BString]) -> bool {
    program.file_name().is_some_and(|name| name == "ld")
        && matches!(args, [flag] if flag == "-v")
        && admitted_linker(program)
}

/// Return `true` for the Apple linker shim and the linkers of the Xcode and
/// Command Line Tools toolchains.
pub(super) fn admitted_linker(program: &Path) -> bool {
    program == Path::new("/usr/bin/ld")
        || program
            == Path::new(XCODE_DEVELOPER).join("Toolchains/XcodeDefault.xctoolchain/usr/bin/ld")
        || program == Path::new(CLT_DEVELOPER).join("usr/bin/ld")
}

/// Return `true` if a query can reuse `result`: exit status 0, or any exit
/// status for a query shape whose result depends only on stamped inputs.
pub(super) fn reusable(key: &Query, result: &RunOutput) -> bool {
    match result.results.as_slice() {
        [ProcessResult::Exited(0)] => true,
        [ProcessResult::Exited(_)] => key.any_exit(),
        _ => false,
    }
}

/// Return the live platform state digest that binds `result` of `key`.
pub(super) fn live_state(
    host: &dyn Host,
    key: &Query,
    env: &[(BString, BString)],
    result: &RunOutput,
) -> Option<Digest> {
    match result.results.as_slice() {
        [ProcessResult::Exited(0)] => {
            super::compute_live_state_digest(host, &key.program, &key.args, env, &result.stdout)
        }
        [ProcessResult::Exited(code)] if key.any_exit() => {
            failure_state(host, key, env, *code, &result.stdout)
        }
        _ => None,
    }
}

/// Return the state digest of a query that exited with a status other than 0.
fn failure_state(
    host: &dyn Host,
    key: &Query,
    env: &[(BString, BString)],
    code: i32,
    stdout: &[u8],
) -> Option<Digest> {
    let mut hasher = KeyHasher::new(Domain::ConfigureV1);
    stamp_input_state(&mut hasher, host, &key.program, &key.args, env)?;
    hasher.field(50, b"failed query");
    hasher.field(51, &code.to_le_bytes());
    hasher.field(52, Digest::hash(stdout).as_bytes());
    if key.is_xcrun_find() {
        let tool = key.args.get(1)?;
        for dir in xcrun_search_dirs(host, env)? {
            stamp_search_dir(&mut hasher, host, &dir, tool)?;
        }
    }
    Some(hasher.finish())
}

/// Return each directory that `xcrun --find` can search: the tool directories
/// of each possible developer directory and SDK, then each `PATH` directory.
fn xcrun_search_dirs(host: &dyn Host, env: &[(BString, BString)]) -> Option<Vec<PathBuf>> {
    let mut developers: Vec<PathBuf> = Vec::new();
    if let Some((_, dir)) = env.iter().find(|(name, _)| name == "DEVELOPER_DIR")
        && !dir.is_empty()
    {
        let dir = path::to_native(dir);
        if !dir.is_absolute() {
            return None;
        }
        developers.push(dir);
    }
    for link in SELECT_LINKS {
        if let Ok(target) = host.canonicalize(Path::new(link)) {
            developers.push(target);
        }
    }
    developers.extend([PathBuf::from(XCODE_DEVELOPER), PathBuf::from(CLT_DEVELOPER)]);
    let mut dirs = Vec::new();
    for developer in &developers {
        for relative in [
            "Toolchains/XcodeDefault.xctoolchain/usr/bin",
            "usr/bin",
            "Platforms/MacOSX.platform/Developer/usr/bin",
            "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/bin",
            "SDKs/MacOSX.sdk/usr/bin",
        ] {
            dirs.push(developer.join(relative));
        }
    }
    if let Some((_, value)) = env.iter().find(|(name, _)| name == "PATH") {
        let value = path::to_native(value);
        let mut entries = std::env::split_paths(&value);
        for dir in entries.by_ref().take(MAX_SEARCH_DIRS) {
            if !dir.is_absolute() {
                return None;
            }
            dirs.push(dir);
        }
        if entries.next().is_some() {
            return None;
        }
    }
    dirs.dedup();
    Some(dirs)
}

/// Stamp one search directory: whether it exists, its identity and change
/// times, and whether it holds `tool`. A new entry changes the modification
/// time of the directory, and a new `tool` changes the last field.
fn stamp_search_dir(
    hasher: &mut KeyHasher,
    host: &dyn Host,
    dir: &Path,
    tool: &[u8],
) -> Option<()> {
    hasher.field(60, dir.as_os_str().as_encoded_bytes());
    match host.metadata_fresh(dir, Follow::Yes) {
        Ok(meta) => {
            hasher.field(61, kind_tag(meta.kind));
            hasher.field(62, &meta.ino.to_le_bytes());
            hasher.field(63, &meta.mtime.secs.to_le_bytes());
            hasher.field(64, &meta.mtime.nanos.to_le_bytes());
            if let Some(ctime) = meta.ctime {
                hasher.field(65, &ctime.secs.to_le_bytes());
                hasher.field(66, &ctime.nanos.to_le_bytes());
            }
        }
        Err(error) if error.kind == ErrorKind::NotFound => hasher.field(61, b"missing"),
        Err(_) => return None,
    }
    let candidate = dir.join(path::to_native(tool));
    match host.metadata_fresh(&candidate, Follow::No) {
        Ok(meta) => hasher.field(67, kind_tag(meta.kind)),
        Err(error) if error.kind == ErrorKind::NotFound => hasher.field(67, b"missing"),
        Err(error) if error.kind == ErrorKind::NotADirectory => hasher.field(67, b"no directory"),
        Err(_) => return None,
    }
    Some(())
}

fn kind_tag(kind: FileKind) -> &'static [u8] {
    match kind {
        FileKind::File => b"file",
        FileKind::Dir => b"dir",
        FileKind::Symlink => b"symlink",
        FileKind::Other => b"other",
    }
}

/// Stamp the inputs of `ld -v` other than the linker digest: the LTO and TAPI
/// libraries that it reports, and for the `/usr/bin/ld` shim the developer
/// directory selection and the linker of each toolchain.
pub(super) fn stamp_linker(
    hasher: &mut KeyHasher,
    host: &dyn Host,
    program: &Path,
    env: &[(BString, BString)],
) -> Option<()> {
    let mut toolchains = Vec::new();
    if program == Path::new("/usr/bin/ld") {
        super::stamp_xcode_selection(hasher, host)?;
        if let Some((_, dir)) = env.iter().find(|(name, _)| name == "DEVELOPER_DIR")
            && !dir.is_empty()
        {
            let dir = path::to_native(dir);
            if !dir.is_absolute() {
                return None;
            }
            super::stamp_dir_and_plists(hasher, host, &dir)?;
            toolchains.push(dir.join("Toolchains/XcodeDefault.xctoolchain/usr"));
            toolchains.push(dir.join("usr"));
        }
        toolchains.push(Path::new(XCODE_DEVELOPER).join("Toolchains/XcodeDefault.xctoolchain/usr"));
        toolchains.push(Path::new(CLT_DEVELOPER).join("usr"));
    } else {
        toolchains.push(program.parent()?.parent()?.to_path_buf());
    }
    for usr in toolchains {
        for file in ["bin/ld", "lib/libLTO.dylib", "lib/libtapi.dylib"] {
            super::stamp_file_or_missing(hasher, host, &usr.join(file))?;
        }
    }
    Some(())
}

/// Return `true` if the developer directory that `xcrun` uses is the one of
/// Xcode or of the Command Line Tools, without a `xcode-select` sample.
///
/// Read the directory in the order of `xcode-select`: `DEVELOPER_DIR`, then
/// the first selection link, then Xcode, then the Command Line Tools.
pub(super) fn standard_developer_dir(host: &dyn Host, env: &[(BString, BString)]) -> bool {
    let standard = |dir: &Path| {
        host.canonicalize(dir)
            .is_ok_and(|dir| dir == Path::new(XCODE_DEVELOPER) || dir == Path::new(CLT_DEVELOPER))
    };
    if let Some((_, dir)) = env.iter().find(|(name, _)| name == "DEVELOPER_DIR")
        && !dir.is_empty()
    {
        return standard(&path::to_native(dir));
    }
    for link in SELECT_LINKS {
        match host.metadata(Path::new(link), Follow::No) {
            Ok(_) => return standard(Path::new(link)),
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    [XCODE_DEVELOPER, CLT_DEVELOPER].into_iter().any(|dir| {
        host.metadata(Path::new(dir), Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
    })
}

/// Return the cross-tree key of `key` with the program digest `executable`.
fn fact_key(
    facts: &CrossTree,
    key: &Query,
    executable: Digest,
    env: &[(BString, BString)],
) -> FactKey {
    let missing: Vec<&[u8]> = key
        .missing_programs
        .iter()
        .map(|path| path.as_os_str().as_encoded_bytes())
        .collect();
    facts
        .key("platform query")
        .path(&key.program)
        .list(&key.args)
        .bytes(&[key.stderr])
        .list(&missing)
        .digest(executable)
        .digest(fact_environment_digest(key, env))
        .finish()
}

/// The environment part of the fact key of `key`. A fixed system program ignores
/// the locale, the exported compiler variables (see
/// [`super::is_compiler_export`]), and the flag variables. A Homebrew launcher
/// ignores the compiler and flag variables.
fn fact_environment_digest(key: &Query, env: &[(BString, BString)]) -> Digest {
    if !key.fixed_path && !key.homebrew {
        return crosstree::environment_digest(env, true);
    }
    let filtered: Vec<_> = env
        .iter()
        .filter(|(name, _)| !super::is_compiler_export(name) && !super::is_build_flag(name))
        .cloned()
        .collect();
    crosstree::environment_digest(&filtered, key.homebrew)
}

/// Return the stored result of `key` from another build directory, with its
/// verified live state digest.
///
/// The store checks the program digest and each earlier `PATH` miss. This
/// function checks the live platform state digest and the error stream rules
/// of `request`.
pub(super) fn stored(
    facts: &CrossTree,
    host: &dyn Host,
    key: &Query,
    executable: Digest,
    request: &RunRequest,
) -> Option<(RunOutput, Digest)> {
    if key.is_absent() {
        return None;
    }
    let trace = super::query_stamps(key, executable);
    let verified = std::cell::Cell::new(None);
    facts.get_verified(&fact_key(facts, key, executable, &request.env), |entry| {
        if entry.trace != trace || !entry.blobs.is_empty() {
            return false;
        }
        let sample = entry
            .payload
            .get("body")
            .and_then(|body| verified_sample(host, key, request, body));
        let valid = sample.is_some();
        verified.set(sample);
        valid
    })?;
    verified.into_inner()
}

fn verified_sample(
    host: &dyn Host,
    key: &Query,
    request: &RunRequest,
    body: &Value,
) -> Option<(RunOutput, Digest)> {
    let output = crosstree::decode_output(body.get("output")?)?;
    let state = Digest::from_hex(body.get("state")?.as_str()?)?;
    if !reusable(key, &output)
        || output.stdout.len().saturating_add(output.stderr.len()) > 64 * 1024
        || (request.stderr == Output::Inherit && !output.stderr.is_empty())
        || (request.stderr == Output::SharedWithStdout && !output.stderr.is_empty())
        || !key
            .missing_programs
            .iter()
            .all(|file| super::is_missing(host, file))
        || live_state(host, key, &request.env, &output) != Some(state)
    {
        return None;
    }
    Some((output, state))
}

/// Store a verified result of `key` in the cross-tree facts.
pub(super) fn store(
    facts: &CrossTree,
    key: &Query,
    executable: Digest,
    request: &RunRequest,
    result: &RunOutput,
    state: Digest,
) {
    if key.is_absent()
        || !reusable(key, result)
        || (request.stderr == Output::Inherit && !result.stderr.is_empty())
    {
        return;
    }
    let Some(output) = crosstree::encode_output(result) else {
        return;
    };
    facts.put(
        &fact_key(facts, key, executable, &request.env),
        super::query_stamps(key, executable),
        Value::object_from([("output", output), ("state", Value::string(state.to_hex()))]),
        Vec::new(),
    );
}

/// Return `true` if `program` is an executable file, for an admitted linker.
pub(super) fn executable_linker(host: &dyn Host, program: &Path) -> bool {
    admitted_linker(program) && is_executable(host, program)
}

#[cfg(all(test, target_os = "macos"))]
mod tests;

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Replay of the compiler identification compiles in a new build directory.
//!
//! `CMakeDetermineCompilerId.cmake` compiles the identification source of each
//! language in `CMakeFiles/<version>/CompilerId<LANG>/`, and on Apple platforms
//! it also preprocesses `apple-sdk.<ext>` there. Each configure of a new build
//! directory runs these compiles again with the same inputs.
//!
//! This module replaces one such compile with its recorded effect: the files
//! that the compiler wrote in the identification directory, its output, and its
//! exit status. The bundled module itself still runs, so the variables, the
//! cache entries, the functions, the environment changes, the messages, and the
//! `CMakeConfigureLog.yaml` events stay those of CMake byte for byte. Only the
//! process does not start.
//!
//! A compile is replayed only if all of these are true:
//!
//! - The cross-tree facts of the session are active (see
//!   [`crosstree`](super::try_compile::crosstree)).
//! - The request comes from the bundled `CMakeDetermineCompilerId.cmake` of
//!   `CMAKE_ROOT`, outside a try-compile child, without `CMAKE_TOOLCHAIN_FILE`.
//! - The host is Darwin and the compiler is an Apple compiler shim in `/usr/bin`
//!   or a compiler of the Xcode or Command Line Tools toolchain.
//! - The arguments name no search path, response file, or other outside file
//!   except a vendor SDK through `-isysroot`.
//! - The key matches: engine identity, compiler path and digest, arguments,
//!   output modes, environment, Xcode selection state, and the name, kinds,
//!   modes, and digests of every entry of the identification directory.
//! - The trace matches: compiler, `xcrun`, toolchain driver and linker, SDK
//!   settings, `/usr/local/include`, `/usr/local/lib`, and each header that a
//!   preprocessed output names.
//!
//! Only a compile that exited with status 0 is recorded. A compile whose output
//! or written files contain the build or source directory is not recorded, so a
//! replay never writes the path of another build directory.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use wefti_base::BString;
use wefti_eval::Cx;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, HostResult, Input, Output, ProcessResult, ReadRange,
    RunOutput, RunRequest, WriteMode, path,
};
use wefti_json::Value;
use wefti_store::{Digest, InputStamp, Trace, directory_digest};

use super::try_compile::crosstree::{self, CrossTree, FactKey};

/// The most entries of the identification directory.
const MAX_ENTRIES: usize = 64;
/// The deepest entry below the identification directory.
const MAX_DEPTH: usize = 2;
/// The largest file of the identification directory.
const MAX_FILE_BYTES: u64 = 8 << 20;
/// The largest total size of the files of the identification directory.
const MAX_TOTAL_BYTES: u64 = 32 << 20;
/// The most headers that one preprocessed output can name.
const MAX_HEADERS: usize = 512;

const XCODE_DEVELOPER: &str = "/Applications/Xcode.app/Contents/Developer";
const CLT_DEVELOPER: &str = "/Library/Developer/CommandLineTools";
const XCODE_TOOLS: &str =
    "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin";
const CLT_TOOLS: &str = "/Library/Developer/CommandLineTools/usr/bin";

/// Environment variables that add search paths or change the driver. A
/// request with one of them set is not replayed.
const REFUSED_ENVIRONMENT: &[&[u8]] = &[
    b"CPATH",
    b"C_INCLUDE_PATH",
    b"CPLUS_INCLUDE_PATH",
    b"OBJC_INCLUDE_PATH",
    b"OBJCPLUS_INCLUDE_PATH",
    b"LIBRARY_PATH",
    b"COMPILER_PATH",
    b"CCC_OVERRIDE_OPTIONS",
    b"TOOLCHAINS",
    b"RC_DEBUG_OPTIONS",
];

/// One entry of the identification directory.
#[derive(Clone, PartialEq, Eq)]
struct Entry {
    relative: PathBuf,
    kind: FileKind,
    mode: u32,
    /// The content digest of a file.
    digest: Option<Digest>,
}

/// An admitted identification compile.
struct Plan {
    cwd: PathBuf,
    before: Vec<Entry>,
    fact: FactKey,
    trace: Trace,
    /// Byte strings that a recorded output must not hold: the build and source
    /// directories, also in their canonical spelling.
    forbidden: Vec<Vec<u8>>,
}

/// Run an identification compile of `CMakeDetermineCompilerId.cmake` through
/// the cross-tree facts.
///
/// Return `None` if the request is not an admitted identification compile, so
/// that the caller runs it in its usual way. Otherwise replay a recorded
/// compile, or run the compile and record it.
pub(crate) fn run(cx: &Cx<'_>, request: &RunRequest) -> Option<HostResult<RunOutput>> {
    let host = cx.host();
    let facts = crosstree::for_cx(cx);
    let plan = facts
        .as_ref()
        .and_then(|facts| Plan::admit(cx, facts, request).map(|plan| (plan, facts)));
    if let Some((plan, facts)) = &plan
        && let Some(output) = plan.replay(host, facts)
    {
        return Some(Ok(output));
    }
    let predicted = if let Some(ready) = cx.session_data::<ReadyCompilerId>()
        && let Ok(mut result) = ready.0.lock()
        && let Some(identified) = result.as_ref()
        && identified.request == *request
        && from_bundled_module(cx)
    {
        result.take()?.apply(host, request)
    } else {
        None
    };
    let output = match predicted {
        Some(output) => Ok(output),
        None if plan.is_some() => host.run(request, &mut |_, _| {}),
        None => return None,
    };
    if let (Ok(result), Some((plan, facts))) = (&output, plan) {
        plan.record(host, facts, result);
    }
    Some(output)
}

#[derive(Default)]
struct ReadyCompilerId(Mutex<Option<Identified>>);

/// Discard a prediction after the module finishes or chooses another invocation.
pub(super) fn clear_prediction(cx: &mut Cx<'_>) {
    if let Some(ready) = cx.session_data_mut_or_init::<ReadyCompilerId>()
        && let Ok(slot) = ready.0.get_mut()
    {
        *slot = None;
    }
}

/// A compiler-ID job that must release its directory before foreground use.
pub(super) struct PendingId(Option<mpsc::Receiver<Option<Identified>>>);

impl PendingId {
    /// Make its result available to the bundled module in this language's turn.
    pub(super) fn collect(&mut self, cx: &mut Cx<'_>) {
        let Some(receiver) = self.0.take() else {
            return;
        };
        let Some(result) = receiver.recv().ok().flatten() else {
            return;
        };
        if let Some(ready) = cx.session_data_mut_or_init::<ReadyCompilerId>()
            && let Ok(slot) = ready.0.get_mut()
        {
            *slot = Some(result);
        }
    }
}

impl Drop for PendingId {
    fn drop(&mut self) {
        if let Some(receiver) = self.0.take() {
            let _ = receiver.recv();
        }
    }
}

/// Start the default C++ identification compile while the C module runs.
pub(super) fn prelaunch_cxx(cx: &Cx<'_>, platform: &Path, export_c: bool) -> Option<PendingId> {
    if cx.host().system().sysname != b"Darwin"
        || cx.var_is_on(b"CMAKE_CROSSCOMPILING")
        || cx.observes_commands()
        || [
            b"CMAKE_TOOLCHAIN_FILE".as_slice(),
            b"CMAKE_MODULE_PATH",
            b"CMAKE_C_COMPILER_ID_RUN",
            b"CMAKE_CXX_COMPILER_ID_RUN",
            b"CMAKE_CXX_COMPILER_ARG1",
            b"CMAKE_CXX_COMPILER_ID_FLAGS_ALWAYS",
            b"CMAKE_CXX_COMPILER_TARGET",
            b"CMAKE_CXX_FLAGS",
            b"CMAKE_CXX_FLAGS_INIT",
            b"CMAKE_GENERATOR_CXX",
        ]
        .iter()
        .any(|name| !cx.var_or_empty(name).is_empty())
        || [
            b"execute_process".as_slice(),
            b"file",
            b"include",
            b"find_file",
            b"string",
            b"cmake_parse_arguments",
        ]
        .iter()
        .any(|name| cx.user_command_kind(name).is_some())
    {
        return None;
    }
    let runtime = cx.session_data::<Arc<super::try_compile::active::ProbeRuntime>>()?;
    let memo = Arc::clone(runtime.trace_memo());
    let host = cx.host();
    let mut env: std::collections::BTreeMap<_, _> = host.env_all().into_iter().collect();
    if env.iter().any(|(key, value)| {
        !value.is_empty()
            && (REFUSED_ENVIRONMENT.contains(&key.as_slice())
                || key.starts_with(b"DYLD_")
                || key.starts_with(b"LD_")
                || key == b"CXXFLAGS")
    }) {
        return None;
    }
    let program =
        predicted_apple_compiler(cx, &env, b"CMAKE_CXX_COMPILER", b"CXX", "/usr/bin/c++")?;
    let c = predicted_apple_compiler(cx, &env, b"CMAKE_C_COMPILER", b"CC", "/usr/bin/cc")?;
    if export_c {
        env.insert("CC".into(), c);
    }
    let cwd = platform.join("CompilerIdCXX");
    let build = host.canonicalize(runtime.build_dir()).ok()?;
    if !host
        .canonicalize(platform)
        .is_ok_and(|path| path.starts_with(build))
    {
        return None;
    }
    let request = RunRequest {
        pipeline: vec![CommandSpec {
            program,
            args: vec!["CMakeCXXCompilerId.cpp".into()],
        }],
        cwd,
        env: env.into_iter().collect(),
        stdin: Input::Inherit,
        stdout: Output::Capture,
        stderr: Output::SharedWithStdout,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    let developer = selected_developer_dir(host, &request.env)?;
    let developer = host.canonicalize(&developer).ok()?;
    if ![Path::new(XCODE_DEVELOPER), Path::new(CLT_DEVELOPER)].contains(&developer.as_path())
        || !super::platform_queries::sdk_is_standard(host, &request)
    {
        return None;
    }
    let (host, queue) = runtime.compiler_id_queue(cx)?;
    let root = cx.cmake_root().to_owned();
    let cache = runtime.crosstree().map(|facts| {
        let source = path::to_native(&cx.var_or_empty(b"CMAKE_SOURCE_DIR"));
        (facts, runtime.build_dir().to_owned(), source)
    });
    let (sender, receiver) = mpsc::sync_channel(1);
    queue
        .submit_compiler_id(move || {
            let result = Identified::run(host, memo, &root, request, cache.as_ref());
            let _ = sender.send(result);
        })
        .then_some(PendingId(Some(receiver)))
}

fn predicted_apple_compiler(
    cx: &Cx<'_>,
    env: &std::collections::BTreeMap<BString, BString>,
    variable: &[u8],
    environment: &[u8],
    default: &str,
) -> Option<BString> {
    let configured = cx.var_or_empty(variable);
    let value = if !wefti_base::truth::is_off(&configured) {
        configured
    } else if let Some(value) = env.get(environment).filter(|value| !value.is_empty()) {
        value.clone()
    } else {
        let name = Path::new(default).file_name()?;
        let path = env.get(b"PATH".as_slice())?;
        let mut found_default = false;
        for directory in path.split(|&byte| byte == b':') {
            let directory = path::to_native(directory);
            if !directory.is_absolute() {
                return None;
            }
            let found = directory.join(name);
            match cx.host().metadata(&found, Follow::No) {
                Ok(_) if found == Path::new(default) => {
                    found_default = true;
                    break;
                }
                Ok(_) => return None,
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        if !found_default {
            return None;
        }
        default.into()
    };
    let program = path::to_native(&value);
    let canonical = cx.host().canonicalize(&program).ok()?;
    admitted_compiler(&program, &canonical).then_some(value)
}

struct Identified {
    request: RunRequest,
    memo: Arc<wefti_store::TraceMemo>,
    signature: Digest,
    sample: CompilerIdSample,
}

struct CompilerIdSample {
    before: Vec<Entry>,
    output: RunOutput,
    executable_mode: u32,
    executable: Vec<u8>,
}

impl Identified {
    fn run(
        host: Arc<dyn Host>,
        memo: Arc<wefti_store::TraceMemo>,
        root: &Path,
        request: RunRequest,
        cache: Option<&(CrossTree, PathBuf, PathBuf)>,
    ) -> Option<Self> {
        let source = identification_source(Arc::clone(&host), root, &request.cwd)?;
        let signature = compiler_signature(host.as_ref(), &memo, &request)?;
        host.create_private_dir(&request.cwd).ok()?;
        let result = Self::compile(host.as_ref(), &memo, &request, signature, &source, cache);
        // The bundled module recreates this directory before it uses the result.
        host.remove_dir_all(&request.cwd).ok()?;
        Some(Self {
            request,
            memo,
            signature,
            sample: result?,
        })
    }

    fn compile(
        host: &dyn Host,
        memo: &wefti_store::TraceMemo,
        request: &RunRequest,
        signature: Digest,
        source: &[u8],
        cache: Option<&(CrossTree, PathBuf, PathBuf)>,
    ) -> Option<CompilerIdSample> {
        let cwd = &request.cwd;
        host.create_dir_all(&cwd.join("tmp")).ok()?;
        host.write(
            &cwd.join("CMakeCXXCompilerId.cpp"),
            source,
            WriteMode::CreateNew,
        )
        .ok()?;
        let before = snapshot(host, cwd)?;
        let bounded = RunRequest {
            timeout: Some(Duration::from_secs(10)),
            ..request.clone()
        };
        let cached = cache.and_then(|(facts, binary, source)| {
            Plan::for_request(host, facts, request, binary, source)?.replay(host, facts)
        });
        let output = match cached {
            Some(output) => output,
            None => host.run_bounded(&bounded, 64 * 1024).ok()?,
        };
        if output.results != [ProcessResult::Exited(0)]
            || compiler_signature(host, memo, request) != Some(signature)
        {
            return None;
        }
        let after = snapshot(host, cwd)?;
        if !before.iter().all(|entry| after.contains(entry)) {
            return None;
        }
        let mut added = after.iter().filter(|entry| !before.contains(entry));
        let artifact = added.next()?;
        if added.next().is_some() || artifact.relative != Path::new("a.out") {
            return None;
        }
        let bytes = host
            .read_regular(&cwd.join(&artifact.relative), MAX_FILE_BYTES)
            .ok()?;
        (Some(Digest::hash(&bytes)) == artifact.digest).then_some(CompilerIdSample {
            before,
            output,
            executable_mode: artifact.mode,
            executable: bytes,
        })
    }

    fn apply(self, host: &dyn Host, request: &RunRequest) -> Option<RunOutput> {
        if self.request != *request
            || compiler_signature(host, &self.memo, request) != Some(self.signature)
            || snapshot(host, &request.cwd)? != self.sample.before
        {
            return None;
        }
        let path = request.cwd.join("a.out");
        host.write(&path, &self.sample.executable, WriteMode::CreateNew)
            .ok()?;
        if host
            .set_permissions(&path, self.sample.executable_mode)
            .is_err()
        {
            let _ = host.remove_file(&path);
            return None;
        }
        Some(self.sample.output)
    }
}

fn compiler_signature(
    host: &dyn Host,
    memo: &wefti_store::TraceMemo,
    request: &RunRequest,
) -> Option<Digest> {
    let program = path::to_native(&request.pipeline.first()?.program);
    let mut key = wefti_store::KeyHasher::new(wefti_store::Domain::ConfigureV1);
    key.field(0, memo.file_digest(host, &program).ok()?.as_bytes());
    let state = super::platform_queries::compute_input_state_digest(
        host,
        Path::new("/usr/bin/xcrun"),
        &["--show-sdk-path".into()],
        &request.env,
    )?;
    key.field(1, state.as_bytes());
    let developer = selected_developer_dir(host, &request.env)?;
    for tools in [
        developer.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"),
        developer.join("usr/bin"),
    ] {
        for (tag, tool) in [(2, "clang"), (3, "ld")] {
            match memo.file_digest(host, &tools.join(tool)) {
                Ok(digest) => key.field(tag, digest.as_bytes()),
                Err(error) if error.kind == ErrorKind::NotFound => key.field(tag, b"missing"),
                Err(_) => return None,
            }
        }
    }
    Some(key.finish())
}

fn identification_source(host: Arc<dyn Host>, root: &Path, cwd: &Path) -> Option<Vec<u8>> {
    let overlay = Arc::new(wefti_host::OverlayHost::dry_run(host, 2 << 20));
    overlay.create_dir_all(cwd).ok()?;
    let script = cwd.join("wefti-id.cmake");
    overlay
        .write(
            &script,
            br#"
cmake_minimum_required(VERSION 4.5)
include("${CMAKE_ROOT}/Modules/CMakeDetermineCompilerId.cmake")
set(CMAKE_CXX_COMPILER_ID_DIR "${CMAKE_ARGV0}")
file(READ "${CMAKE_ROOT}/Modules/CMakePlatformId.h.in" CMAKE_CXX_COMPILER_ID_PLATFORM_CONTENT)
CMAKE_DETERMINE_COMPILER_ID_WRITE(CXX CMakeCXXCompilerId.cpp)
"#,
            WriteMode::CreateNew,
        )
        .ok()?;
    let mut config = wefti_eval::InterpConfig::new(
        overlay.clone(),
        wefti_eval::RunMode::Script,
        root,
        PathBuf::new(),
        cwd,
    );
    config.script_args.push(path::from_native_cmake(cwd));
    config.services = Arc::new(wefti_eval::Services {
        step_budget: Some(10_000),
        ..Default::default()
    });
    let registry = wefti_eval::Interp::build_registry(crate::register_all);
    let mut interp = wefti_eval::Interp::with_registry(config, registry);
    if interp.run_embedded_script(&script).exit_code != 0 {
        return None;
    }
    overlay
        .read_regular(&cwd.join("CMakeCXXCompilerId.cpp"), MAX_FILE_BYTES)
        .ok()
}

impl Plan {
    fn admit(cx: &Cx<'_>, facts: &CrossTree, request: &RunRequest) -> Option<Self> {
        let host = cx.host();
        if host.system().sysname != "Darwin"
            || !cx.var_or_empty(b"CMAKE_TOOLCHAIN_FILE").is_empty()
            || !from_bundled_module(cx)
        {
            return None;
        }
        let info = path::to_native(&cx.var_or_empty(b"CMAKE_PLATFORM_INFO_DIR"));
        let binary = path::to_native(&cx.var_or_empty(b"CMAKE_BINARY_DIR"));
        if request.cwd.parent() != Some(info.as_path())
            || !binary.is_absolute()
            || !info.starts_with(&binary)
            || in_try_compile(cx, &binary)
        {
            return None;
        }
        let source = path::to_native(&cx.var_or_empty(b"CMAKE_SOURCE_DIR"));
        Self::for_request(host, facts, request, &binary, &source)
    }

    fn for_request(
        host: &dyn Host,
        facts: &CrossTree,
        request: &RunRequest,
        binary: &Path,
        source: &Path,
    ) -> Option<Self> {
        let [command] = request.pipeline.as_slice() else {
            return None;
        };
        let stdin: u8 = match request.stdin {
            Input::Inherit => 1,
            Input::Null => 2,
            _ => return None,
        };
        let stderr: u8 = match request.stderr {
            Output::SharedWithStdout => 1,
            Output::Capture => 2,
            _ => return None,
        };
        if request.stdout != Output::Capture || request.tee {
            return None;
        }
        let program = path::to_native(&command.program);
        let canonical = host.canonicalize(&program).ok()?;
        if !program.is_absolute() || !admitted_compiler(&program, &canonical) {
            return None;
        }
        let cwd = request.cwd.clone();
        let name = cwd.file_name()?.to_str()?;
        if !name.starts_with("CompilerId") {
            return None;
        }
        let environment = &request.env;
        if environment.iter().any(|(key, value)| {
            !value.is_empty()
                && (REFUSED_ENVIRONMENT.contains(&key.as_slice())
                    || key.starts_with(b"DYLD_")
                    || key.starts_with(b"LD_"))
        }) {
            return None;
        }
        let before = snapshot(host, &cwd)?;
        let mut trace = Trace::new();
        let sdk = admit_arguments(host, &command.args, &before, &mut trace)?;
        let sdk_env = environment
            .iter()
            .find(|(key, _)| key == "SDKROOT")
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty());
        if let Some(value) = &sdk_env
            && value != "macosx"
        {
            stamp_sdk(host, &path::to_native(value), &mut trace)?;
        }
        let memo = facts.memo();
        for file in [
            program.as_path(),
            canonical.as_path(),
            Path::new("/usr/bin/xcrun"),
        ] {
            let stamp = InputStamp::FileHash {
                path: file.to_path_buf(),
                digest: memo.file_digest(host, file).ok()?,
            };
            if !trace.contains(&stamp) {
                trace.push(stamp);
            }
        }
        let developer = selected_developer_dir(host, environment)?;
        for tools in [
            developer.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"),
            developer.join("usr/bin"),
        ] {
            for tool in ["clang", "ld"] {
                trace.push(file_or_missing(host, memo, &tools.join(tool))?);
            }
        }
        for dir in ["/usr/local/include", "/usr/local/lib"] {
            trace.push(dir_or_missing(host, Path::new(dir))?);
        }
        let state = super::platform_queries::compute_input_state_digest(
            host,
            Path::new("/usr/bin/xcrun"),
            &["--show-sdk-path".into()],
            environment,
        )?;
        let fact = facts
            .key("compiler id")
            .path(&program)
            .path(&canonical)
            .list(&command.args)
            .bytes(&[stdin, stderr])
            .bytes(name.as_bytes())
            .digest(snapshot_digest(&before))
            .digest(crosstree::environment_digest(environment, true))
            .digest(state)
            .path(sdk.as_deref().unwrap_or(Path::new("")))
            .bytes(
                sdk_env
                    .as_deref()
                    .map_or(b"".as_slice(), |value| value.as_slice()),
            )
            .finish();
        let mut forbidden = Vec::new();
        for dir in [binary, source, &cwd] {
            if dir.as_os_str().is_empty() {
                continue;
            }
            forbidden.push(dir.as_os_str().as_encoded_bytes().to_vec());
            if let Ok(canonical) = host.canonicalize(dir) {
                forbidden.push(canonical.as_os_str().as_encoded_bytes().to_vec());
            }
        }
        forbidden.sort();
        forbidden.dedup();
        Some(Self {
            cwd,
            before,
            fact,
            trace,
            forbidden,
        })
    }

    /// Restore a recorded compile. Return `None` on a miss or any error.
    fn replay(&self, host: &dyn Host, facts: &CrossTree) -> Option<RunOutput> {
        let sample = std::cell::Cell::new(None);
        facts.get_verified(&self.fact, |entry| {
            let Some((output, files)) = entry.payload.get("body").and_then(read_compile) else {
                return false;
            };
            if output.results != [ProcessResult::Exited(0)]
                || self.leaks(&output.stdout)
                || self.leaks(&output.stderr)
                || files.iter().any(|(_, _, blob)| !entry.blobs.contains(blob))
                || entry
                    .blobs
                    .iter()
                    .any(|blob| !files.iter().any(|(_, _, file)| file == blob))
            {
                return false;
            }
            let mut expected = self.trace.clone();
            let verified = self
                .headers(host, facts, &output.stdout, &mut expected)
                .is_some()
                && entry.trace == expected;
            if verified {
                sample.set(Some((output, files)));
            }
            verified
        })?;
        let (output, expected) = sample.into_inner()?;
        let mut files = Vec::new();
        let mut total = 0u64;
        for (relative, mode, blob) in expected {
            let limit = usize::try_from(MAX_FILE_BYTES).ok()?;
            let bytes = facts.get_blob(blob, limit)?;
            total = total.checked_add(u64::try_from(bytes.len()).ok()?)?;
            if total > MAX_TOTAL_BYTES || self.leaks(&bytes) {
                return None;
            }
            files.push((relative, mode, bytes));
        }
        // Read every blob before the first write, so that a miss writes nothing.
        for (relative, mode, bytes) in &files {
            let file = self.cwd.join(relative);
            host.write(&file, bytes, WriteMode::TruncateRegular).ok()?;
            host.set_permissions(&file, *mode).ok()?;
        }
        Some(output)
    }

    /// Record a compile that exited with status 0 and wrote only files below
    /// the identification directory.
    fn record(&self, host: &dyn Host, facts: &CrossTree, result: &RunOutput) {
        if !facts.writable()
            || result.results != [ProcessResult::Exited(0)]
            || self.leaks(&result.stdout)
            || self.leaks(&result.stderr)
        {
            return;
        }
        let Some(after) = snapshot(host, &self.cwd) else {
            return;
        };
        // The compile may change and add files. A removed entry or a new
        // directory is not recorded.
        if self.before.iter().any(|entry| {
            !after
                .iter()
                .any(|later| later.relative == entry.relative && later.kind == entry.kind)
        }) {
            return;
        }
        let mut trace = self.trace.clone();
        if self
            .headers(host, facts, &result.stdout, &mut trace)
            .is_none()
        {
            return;
        }
        let mut files = Vec::new();
        let mut blobs = Vec::new();
        for entry in &after {
            if self.before.contains(entry) {
                continue;
            }
            if entry.kind != FileKind::File {
                return;
            }
            let file = self.cwd.join(&entry.relative);
            let Ok(bytes) = host.read(
                &file,
                ReadRange::All {
                    limit: MAX_FILE_BYTES,
                },
            ) else {
                return;
            };
            if Some(Digest::hash(&bytes)) != entry.digest || self.leaks(&bytes) {
                return;
            }
            let Some(blob) = facts.put_blob(&bytes) else {
                return;
            };
            let Some(relative) = entry.relative.to_str() else {
                return;
            };
            blobs.push(blob);
            files.push(Value::object_from([
                ("path", Value::string(relative)),
                ("mode", Value::UInt(u64::from(entry.mode))),
                ("blob", Value::string(blob.to_hex())),
            ]));
        }
        // A compiler that changed while it ran gives no record.
        let memo = facts.memo();
        if !self.trace.iter().all(|stamp| match stamp {
            InputStamp::FileHash { path, digest } => {
                memo.file_digest(host, path).ok() == Some(*digest)
            }
            _ => true,
        }) || snapshot(host, &self.cwd).as_ref() != Some(&after)
        {
            return;
        }
        let Some(output) = crosstree::encode_output(result) else {
            return;
        };
        facts.put(
            &self.fact,
            trace,
            Value::object_from([("output", output), ("files", Value::Array(files))]),
            blobs,
        );
    }

    /// Return `true` if `bytes` hold the build or source directory.
    fn leaks(&self, bytes: &[u8]) -> bool {
        self.forbidden.iter().any(|needle| {
            !needle.is_empty() && bytes.windows(needle.len()).any(|window| window == needle)
        })
    }

    /// Stamp each absolute header that a preprocessed output names in a line
    /// marker (`# <line> "<file>"`). Return `None` for a header that cannot be
    /// hashed or for too many headers.
    fn headers(
        &self,
        host: &dyn Host,
        facts: &CrossTree,
        output: &[u8],
        trace: &mut Trace,
    ) -> Option<()> {
        let mut count = 0usize;
        for line in output.split(|&byte| byte == b'\n') {
            let Some(rest) = line.strip_prefix(b"# ") else {
                continue;
            };
            let Some(start) = rest.iter().position(|&byte| byte == b'"') else {
                continue;
            };
            if !rest
                .get(..start)
                .is_some_and(|number| number.trim_ascii().iter().all(u8::is_ascii_digit))
            {
                continue;
            }
            let quoted = rest.get(start.checked_add(1)?..)?;
            let end = quoted.iter().position(|&byte| byte == b'"')?;
            let file = path::to_native(quoted.get(..end)?);
            if !file.is_absolute() {
                continue;
            }
            let stamp = InputStamp::FileHash {
                digest: facts.memo().file_digest(host, &file).ok()?,
                path: file,
            };
            if !trace.contains(&stamp) {
                count = count.checked_add(1)?;
                if count > MAX_HEADERS {
                    return None;
                }
                trace.push(stamp);
            }
        }
        Some(())
    }
}

type CompileFile = (PathBuf, u32, Digest);

fn read_compile(body: &Value) -> Option<(RunOutput, Vec<CompileFile>)> {
    let output = crosstree::decode_output(body.get("output")?)?;
    let items = body.get("files")?.as_array()?;
    if items.len() > MAX_ENTRIES {
        return None;
    }
    let mut files = Vec::with_capacity(items.len());
    for item in items {
        let relative = safe_relative(item.get("path")?.as_bytes()?)?;
        if files.iter().any(|(previous, _, _)| previous == &relative) {
            return None;
        }
        let mode = u32::try_from(match item.get("mode")? {
            Value::UInt(mode) => *mode,
            Value::Int(mode) => u64::try_from(*mode).ok()?,
            _ => return None,
        })
        .ok()?;
        let blob = Digest::from_hex(item.get("blob")?.as_str()?)?;
        files.push((relative, mode & 0o777, blob));
    }
    Some((output, files))
}

/// Return `true` if the current command runs in the bundled
/// `CMakeDetermineCompilerId.cmake` of `CMAKE_ROOT`.
fn from_bundled_module(cx: &Cx<'_>) -> bool {
    let host = cx.host();
    let backtrace = cx.backtrace();
    let Some(frame) = backtrace.top() else {
        return false;
    };
    let Ok(file) = host.canonicalize(&path::to_native(&frame.file)) else {
        return false;
    };
    host.canonicalize(
        &cx.cmake_root()
            .join("Modules/CMakeDetermineCompilerId.cmake"),
    )
    .is_ok_and(|bundled| bundled == file)
}

/// Return `true` if the evaluation runs in a try-compile child: its build
/// directory is not the one of the configure session.
fn in_try_compile(cx: &Cx<'_>, binary: &Path) -> bool {
    let host = cx.host();
    let canonical = |dir: &Path| host.canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    cx.session_data::<std::sync::Arc<super::try_compile::active::ProbeRuntime>>()
        .is_none_or(|runtime| canonical(runtime.build_dir()) != canonical(binary))
}

/// Return `true` for an Apple compiler shim in `/usr/bin` or a compiler of the
/// Xcode or Command Line Tools toolchain.
fn admitted_compiler(program: &Path, canonical: &Path) -> bool {
    let names = ["cc", "c++", "clang", "clang++", "gcc", "g++"];
    let shim = program.parent() == Some(Path::new("/usr/bin"))
        && program
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| names.contains(&name))
        && canonical == program;
    let toolchain = (canonical.starts_with(XCODE_TOOLS) || canonical.starts_with(CLT_TOOLS))
        && canonical
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| names.contains(&name));
    shim || toolchain
}

/// Check the arguments of an identification compile. Return the SDK of an
/// `-isysroot` pair, and stamp it in `trace`.
fn admit_arguments(
    host: &dyn Host,
    args: &[BString],
    entries: &[Entry],
    trace: &mut Trace,
) -> Option<Option<PathBuf>> {
    let refused: &[&[u8]] = &[
        b"@",
        b"-I",
        b"-F",
        b"-L",
        b"-B",
        b"-l",
        b"-o",
        b"-T",
        b"-include",
        b"-imacros",
        b"-iquote",
        b"-isystem",
        b"-idirafter",
        b"-iframework",
        b"-iprefix",
        b"-iwithprefix",
        b"-ivfsoverlay",
        b"--sysroot",
        b"--config",
        b"-X",
        b"-Wl,",
        b"-Wa,",
        b"-Wp,",
        b"-fuse-ld",
        b"-fplugin",
        b"-fprofile",
        b"-fmodules",
        b"-fsanitize",
        b"-specs",
        b"-save-temps",
    ];
    let mut sdk = None;
    let mut sources = 0usize;
    let mut words = args.iter();
    while let Some(arg) = words.next() {
        if arg == "-isysroot" {
            let value = path::to_native(words.next()?);
            stamp_sdk(host, &value, trace)?;
            sdk = Some(value);
            continue;
        }
        if arg.starts_with(b"-") {
            if refused.iter().any(|prefix| arg.starts_with(prefix)) || arg.contains(&b'/') {
                return None;
            }
            continue;
        }
        if arg.contains(&b'/') || arg.starts_with(b"@") {
            return None;
        }
        let name = path::to_native(arg);
        if !entries
            .iter()
            .any(|entry| entry.relative == name && entry.kind == FileKind::File)
        {
            return None;
        }
        sources = sources.checked_add(1)?;
    }
    (sources == 1).then_some(sdk)
}

/// Stamp an SDK of Xcode or of the Command Line Tools by its settings file.
fn stamp_sdk(host: &dyn Host, sdk: &Path, trace: &mut Trace) -> Option<()> {
    let canonical = host.canonicalize(sdk).ok()?;
    if !sdk.is_absolute()
        || !(canonical.starts_with(Path::new(CLT_DEVELOPER).join("SDKs"))
            || canonical.starts_with(Path::new(XCODE_DEVELOPER).join("Platforms")))
    {
        return None;
    }
    for file in [
        sdk.join("SDKSettings.json"),
        canonical.join("SDKSettings.json"),
    ] {
        let stamp = InputStamp::FileHash {
            digest: wefti_store::file_digest(host, &file).ok()?,
            path: file,
        };
        if !trace.contains(&stamp) {
            trace.push(stamp);
        }
    }
    Some(())
}

/// Return the developer directory that the Apple compiler shims use: the one
/// of `DEVELOPER_DIR`, the first selection link, Xcode, or the Command Line
/// Tools. The key also holds the selection state.
fn selected_developer_dir(host: &dyn Host, env: &[(BString, BString)]) -> Option<PathBuf> {
    if let Some((_, dir)) = env.iter().find(|(key, _)| key == "DEVELOPER_DIR")
        && !dir.is_empty()
    {
        let dir = path::to_native(dir);
        return dir.is_absolute().then_some(dir);
    }
    for link in [
        "/var/select/developer_dir",
        "/var/db/xcode_select_link",
        "/usr/share/xcode-select/xcode_dir_link",
    ] {
        match host.metadata(Path::new(link), Follow::No) {
            Ok(_) => return host.canonicalize(Path::new(link)).ok(),
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    let xcode = Path::new(XCODE_DEVELOPER);
    if host
        .metadata(xcode, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::Dir)
    {
        return Some(xcode.to_path_buf());
    }
    Some(PathBuf::from(CLT_DEVELOPER))
}

fn file_or_missing(
    host: &dyn Host,
    memo: &wefti_store::TraceMemo,
    file: &Path,
) -> Option<InputStamp> {
    match memo.file_digest(host, file) {
        Ok(digest) => Some(InputStamp::FileHash {
            path: file.to_path_buf(),
            digest,
        }),
        Err(error)
            if error.kind == ErrorKind::NotFound
                && host
                    .metadata(file, Follow::No)
                    .is_err_and(|error| error.kind == ErrorKind::NotFound) =>
        {
            Some(InputStamp::Missing {
                path: file.to_path_buf(),
            })
        }
        Err(_) => None,
    }
}

fn dir_or_missing(host: &dyn Host, dir: &Path) -> Option<InputStamp> {
    match host.metadata(dir, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Dir => Some(InputStamp::DirEntries {
            path: dir.to_path_buf(),
            digest: directory_digest(host, dir).ok()?,
        }),
        Err(error) if error.kind == ErrorKind::NotFound => Some(InputStamp::Missing {
            path: dir.to_path_buf(),
        }),
        _ => None,
    }
}

/// List the identification directory, with a digest of each file. Return
/// `None` for a link, a special file, or a directory above the limits.
fn snapshot(host: &dyn Host, root: &Path) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut pending = vec![(PathBuf::new(), 0usize)];
    while let Some((relative, depth)) = pending.pop() {
        let dir = root.join(&relative);
        let (mut children, truncated) = host.read_dir_bounded(&dir, MAX_ENTRIES).ok()?;
        if truncated {
            return None;
        }
        children.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        for child in children {
            let name = path::to_native(&child.name);
            let child_relative = relative.join(&name);
            let meta = host
                .metadata(&root.join(&child_relative), Follow::No)
                .ok()?;
            let digest = match meta.kind {
                FileKind::File => {
                    total = total.checked_add(meta.len)?;
                    if meta.len > MAX_FILE_BYTES || total > MAX_TOTAL_BYTES {
                        return None;
                    }
                    let bytes = host
                        .read(
                            &root.join(&child_relative),
                            ReadRange::All {
                                limit: MAX_FILE_BYTES,
                            },
                        )
                        .ok()?;
                    Some(Digest::hash(&bytes))
                }
                FileKind::Dir if depth < MAX_DEPTH => {
                    pending.push((child_relative.clone(), depth.checked_add(1)?));
                    None
                }
                _ => return None,
            };
            entries.push(Entry {
                relative: child_relative,
                kind: meta.kind,
                mode: meta.mode & 0o777,
                digest,
            });
            if entries.len() > MAX_ENTRIES {
                return None;
            }
        }
    }
    entries.sort_unstable_by(|left, right| left.relative.cmp(&right.relative));
    Some(entries)
}

fn snapshot_digest(entries: &[Entry]) -> Digest {
    let mut key = wefti_store::KeyHasher::new(wefti_store::Domain::ConfigureV1);
    key.field(0, b"compiler id directory");
    for entry in entries {
        key.field(1, entry.relative.as_os_str().as_encoded_bytes());
        key.field(
            2,
            match entry.kind {
                FileKind::File => b"file",
                FileKind::Dir => b"dir",
                FileKind::Symlink => b"symlink",
                FileKind::Other => b"other",
            },
        );
        key.field(3, &entry.mode.to_le_bytes());
        if let Some(digest) = entry.digest {
            key.field(4, digest.as_bytes());
        }
    }
    key.finish()
}

/// Return a relative path with only normal components.
fn safe_relative(bytes: &[u8]) -> Option<PathBuf> {
    let relative = path::to_native(bytes);
    (!relative.as_os_str().is_empty()
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))))
    .then_some(relative)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod prediction_tests {
    use super::*;
    use crate::configure::try_compile::crosstree::test_support::{
        darwin_host, program, runtime, signed_remote,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wefti_host::Stream;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_remote_compiler_id_requires_current_inputs_and_a_pin_in_pinned_mode() -> TestResult {
        use wefti_eval::ProbeCacheMode;

        let host = darwin_host()?;
        let requests = signed_remote(&host)?;
        let program_file = Path::new("/usr/bin/cc");
        program(&host, "/usr/bin/cc", b"compiler")?;
        let live = RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        };
        let make_plan = |build: &str, facts: &CrossTree| -> HostResult<Plan> {
            let cwd = Path::new(build).join("CompilerIdC");
            host.create_dir_all(&cwd)?;
            Ok(Plan {
                cwd,
                before: Vec::new(),
                fact: facts.key("compiler id").bytes(b"fixture").finish(),
                trace: vec![InputStamp::FileHash {
                    path: program_file.into(),
                    digest: wefti_store::file_digest(host.as_ref(), program_file)?,
                }],
                forbidden: vec![build.as_bytes().to_vec()],
            })
        };
        let writer = runtime(&host, "/work/writer", ProbeCacheMode::ReadWrite)?;
        let facts = writer.crosstree().ok_or("Expected writer facts.")?;
        let plan = make_plan("/work/writer", &facts)?;
        host.seed_file(&plan.cwd.join("a.out"), b"INFO:compiler[AppleClang]")?;
        plan.record(host.as_ref(), &facts, &live);
        assert_eq!(requests.load(Ordering::Relaxed), 3);

        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(b"/cold"));
        let reader = runtime(&host, "/work/reader", ProbeCacheMode::ReadWrite)?;
        let facts = reader.crosstree().ok_or("Expected reader facts.")?;
        let plan = make_plan("/work/reader", &facts)?;
        assert_eq!(plan.replay(host.as_ref(), &facts), Some(live));
        assert_eq!(
            host.read_regular(&plan.cwd.join("a.out"), 1024)?,
            b"INFO:compiler[AppleClang]"
        );

        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(b"/changed"));
        program(&host, "/usr/bin/cc", b"changed compiler")?;
        let reader = runtime(&host, "/work/changed", ProbeCacheMode::ReadWrite)?;
        let facts = reader.crosstree().ok_or("Expected reader facts.")?;
        assert!(
            make_plan("/work/changed", &facts)?
                .replay(host.as_ref(), &facts)
                .is_none()
        );

        program(&host, "/usr/bin/cc", b"compiler")?;
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(b"/unpinned"));
        host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"pinned"));
        let reader = runtime(&host, "/work/unpinned", ProbeCacheMode::ReadWrite)?;
        let facts = reader.crosstree().ok_or("Expected reader facts.")?;
        let before = requests.load(Ordering::Relaxed);
        assert!(
            make_plan("/work/unpinned", &facts)?
                .replay(host.as_ref(), &facts)
                .is_none()
        );
        assert_eq!(requests.load(Ordering::Relaxed), before);
        Ok(())
    }

    #[test]
    fn predicted_cpp_compile_is_applied_only_at_the_matching_request() -> TestResult {
        let host = darwin_host()?;
        let root = Path::new("/share/cmake");
        let cwd = Path::new("/work/build/CMakeFiles/4.5.1/CompilerIdCXX");
        let source = b"int main() { return 0; }\n";
        host.create_dir_all(cwd.parent().ok_or("Expected the platform directory.")?)?;
        host.seed_file(&root.join("Modules/CMakePlatformId.h.in"), b"")?;
        host.seed_file(
            &root.join("Modules/CMakeDetermineCompilerId.cmake"),
            br#"
    function(CMAKE_DETERMINE_COMPILER_ID_WRITE lang src)
      file(WRITE "${CMAKE_CXX_COMPILER_ID_DIR}/${src}" "int main() { return 0; }\n")
    endfunction()
    "#,
        )?;
        program(&host, "/usr/bin/c++", b"compiler")?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        host.set_command_handler(move |host, request, _| {
            count.fetch_add(1, Ordering::SeqCst);
            let output = request.cwd.join("a.out");
            host.write(&output, b"INFO:compiler[AppleClang]", WriteMode::CreateNew)?;
            host.set_permissions(&output, 0o755)?;
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: b"compiler output\n".to_vec(),
                stderr: Vec::new(),
            })
        })?;
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "/usr/bin/c++".into(),
                args: vec!["CMakeCXXCompilerId.cpp".into()],
            }],
            cwd: cwd.to_owned(),
            env: host.env_all(),
            stdin: Input::Inherit,
            stdout: Output::Capture,
            stderr: Output::SharedWithStdout,
            timeout: None,
            tee: false,
            default_error_mode: false,
        };
        let memo = Arc::new(wefti_store::TraceMemo::default());
        let prelaunch = || {
            Identified::run(host.clone(), Arc::clone(&memo), root, request.clone(), None)
                .ok_or("Expected the speculative compile to succeed.")
        };
        let prepare_foreground = || -> HostResult<()> {
            host.create_dir_all(&cwd.join("tmp"))?;
            host.write(
                &cwd.join("CMakeCXXCompilerId.cpp"),
                source,
                WriteMode::CreateNew,
            )
        };
        let mut changed_env = request.clone();
        changed_env.env.push(("SDKROOT".into(), "/other".into()));
        let changed_cwd = RunRequest {
            cwd: cwd.with_file_name("other"),
            ..request.clone()
        };
        let changed_argv = RunRequest {
            pipeline: vec![CommandSpec {
                program: "/usr/bin/c++".into(),
                args: vec!["different.cpp".into()],
            }],
            ..request.clone()
        };
        for changed in [&changed_env, &changed_cwd, &changed_argv] {
            let result = prelaunch()?;
            prepare_foreground()?;
            assert!(result.apply(host.as_ref(), changed).is_none());
            assert!(
                host.metadata(&cwd.join("a.out"), wefti_host::Follow::No)
                    .is_err()
            );
            host.remove_dir_all(cwd)?;
        }
        let result = prelaunch()?;
        assert!(host.stream_bytes(Stream::Stdout).is_empty());
        assert!(host.metadata(cwd, wefti_host::Follow::No).is_err());
        host.write_out(Stream::Stdout, b"C compiler identified\n");
        prepare_foreground()?;
        let replayed = result
            .apply(host.as_ref(), &request)
            .ok_or("Expected a match.")?;
        host.write_out(Stream::Stdout, &replayed.stdout);
        assert_eq!(
            host.stream_bytes(Stream::Stdout),
            b"C compiler identified\ncompiler output\n"
        );
        let replayed_files =
            super::snapshot(host.as_ref(), cwd).ok_or("Expected compiler-ID files.")?;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        host.remove_dir_all(cwd)?;
        prepare_foreground()?;
        let serial = host.run(&request, &mut |_, _| {})?;
        assert_eq!(replayed, serial);
        assert!(super::snapshot(host.as_ref(), cwd).as_ref() == Some(&replayed_files));
        Ok(())
    }
}

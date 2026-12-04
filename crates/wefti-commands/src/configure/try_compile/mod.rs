use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wefti_base::BString;
use wefti_build::BuildOutcome;
use wefti_diag::{DiagCategory, Effect, MessageKind};
use wefti_eval::{CmdError, CmdResult, Cx, Flow};
use wefti_expr::ExpandedArg;
use wefti_host::{CopyOptions, Host, HostError, Input, Output, RunRequest, path};
use wefti_model::{CacheEntry, CacheType};

use args::{Options, Signature, parse};
#[cfg(all(feature = "native", any(unix, windows)))]
pub(super) use child::begin_probe_prelude;
pub(crate) use child::finish_probe_prelude;
use child::{ChildBuild, ChildConfig};
pub use ide::{IdeProbeBackend, IdeProbeHook, IdeProbeRequest};
use log::log_probe;
use project::write_project;
use run::run_executable;
use seed::TryCompileSeed;

#[cfg(all(feature = "native", any(unix, windows)))]
pub(in crate::configure) mod active;
mod args;
#[cfg(all(feature = "native", any(unix, windows)))]
pub(super) mod cache;
mod cache_glob;
mod capture;
mod child;
#[cfg(all(feature = "native", any(unix, windows)))]
pub(in crate::configure) mod crosstree;
mod ide;
mod imports;
#[cfg(all(feature = "native", any(unix, windows)))]
pub(super) mod journal;
mod log;
#[cfg(all(feature = "native", any(unix, windows)))]
pub(super) mod plan;
#[cfg(all(feature = "native", any(unix, windows)))]
pub(super) mod prelude;
mod project;
mod run;
mod seed;
#[cfg(all(feature = "native", any(unix, windows)))]
mod template;
#[cfg(test)]
mod tests;

const TIMEOUT: Duration = Duration::from_secs(120);

pub(super) fn try_compile(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    probe(cx, args, false)
}

pub(super) fn try_run(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    probe(cx, args, true)
}

fn error_text(error: impl std::fmt::Display) -> CmdError {
    CmdError::status(error.to_string())
}

fn probe_error(cx: &mut Cx<'_>, message: impl Into<BString>) -> CmdError {
    probe_error_owned(cx, message.into())
}

#[cold]
#[inline(never)]
fn probe_error_owned(cx: &mut Cx<'_>, message: BString) -> CmdError {
    cx.issue(MessageKind::Error, Effect::SetError, None, message);
    CmdError::Reported
}

struct ProbeDirs {
    source: PathBuf,
    binary: PathBuf,
    scratch: Option<PathBuf>,
    /// The scratch directory held nothing before the probe other than its own source
    /// files, so the test project cannot read stale state from it.
    #[cfg_attr(not(all(feature = "native", any(unix, windows))), allow(dead_code))]
    fresh_scratch: bool,
}

/// Return the configuration that a queued `try_compile` job of `interp` holds.
#[cfg(test)]
pub(in crate::configure) fn queued_child_config(
    interp: &mut wefti_eval::Interp,
) -> Box<dyn std::any::Any> {
    let dirs = ProbeDirs {
        source: PathBuf::new(),
        binary: PathBuf::new(),
        scratch: None,
        fresh_scratch: false,
    };
    let seed = TryCompileSeed {
        defines: Vec::new(),
        cache_ops: Vec::new(),
        diag: wefti_diag::DiagState::default(),
        enabled_languages: BString::default(),
        probe_languages: Vec::new(),
        explicit_config: None,
        caller_config: BString::default(),
    };
    Box::new(ChildConfig::new(&mut interp.cx(), &dirs, seed))
}

impl ProbeDirs {
    fn create(cx: &mut Cx<'_>, signature: &Signature<'_>) -> Result<Self, CmdError> {
        match signature {
            Signature::Project {
                source,
                binary: Some(binary),
                ..
            } => {
                let binary = explicit_binary_dir(cx, binary)?;
                let source = absolute(&binary, source);
                if binary == path::to_native(&cx.var_or_empty(b"CMAKE_BINARY_DIR")) {
                    return Err(CmdError::status(
                        "The test project cannot use the parent build directory.",
                    ));
                }
                Ok(Self {
                    source,
                    binary,
                    scratch: None,
                    fresh_scratch: false,
                })
            }
            Signature::Sources {
                base: Some(base),
                sources,
            } => {
                let dir = explicit_binary_dir(cx, base)?.join("CMakeFiles/CMakeTmp");
                make_scratch(cx.host(), &dir)?;
                let fresh_scratch = only_source_files(cx.host(), &dir, sources);
                Ok(Self {
                    source: dir.clone(),
                    binary: dir.clone(),
                    scratch: Some(dir),
                    fresh_scratch,
                })
            }
            _ => {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let root = path::to_native(&cx.var_or_empty(b"CMAKE_BINARY_DIR"));
                let parent = root.join("CMakeFiles/CMakeScratch");
                let pid = cx.host().system().pid;
                let dir = allocate_scratch_dir(cx.host(), &parent, || {
                    let index = NEXT.fetch_add(1, Ordering::Relaxed);
                    let nanos = cx.host().monotonic().as_nanos();
                    let nonce = RandomState::new().hash_one((pid, index, nanos));
                    scratch_tag(pid, index, nonce)
                })?;
                let source = match signature {
                    Signature::Project { source, .. } => absolute(&dir, source),
                    Signature::Sources { .. } => dir.clone(),
                };
                Ok(Self {
                    source,
                    binary: dir.clone(),
                    scratch: Some(dir),
                    fresh_scratch: true,
                })
            }
        }
    }
}

/// Return whether every entry of `dir` is a regular file that `sources` names.
///
/// The `<bindir>` signature reuses `<bindir>/CMakeFiles/CMakeTmp`. Projects often
/// write the probe source there first, but any other entry can change the test
/// project and is not an input of the probe cache key.
fn only_source_files(host: &dyn Host, dir: &Path, sources: &[args::Source<'_>]) -> bool {
    const MAX_ENTRIES: usize = 64;
    let Ok((entries, truncated)) = host.read_dir_bounded(dir, MAX_ENTRIES) else {
        return false;
    };
    !truncated
        && entries.iter().all(|entry| {
            entry.kind == wefti_host::FileKind::File
                && entry.name != "CMakeLists.txt"
                && sources.iter().any(|source| {
                    matches!(source, args::Source::File(file)
                        if path::to_native(file).is_absolute()
                            && absolute(dir, file) == dir.join(path::to_native(&entry.name)))
                })
        })
}

fn allocate_scratch_dir(
    host: &dyn Host,
    parent: &Path,
    mut next_tag: impl FnMut() -> String,
) -> Result<PathBuf, CmdError> {
    make_scratch(host, parent)?;
    for _ in 0..64 {
        let tag = next_tag();
        let dir = parent.join(format!("TryCompile-{tag}"));
        match host.create_private_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error_text(error)),
        }
    }
    Err(CmdError::status(
        "Cannot allocate a scratch directory for the test build.",
    ))
}

fn make_scratch(host: &dyn Host, dir: &Path) -> Result<(), CmdError> {
    host.create_dir_all(dir).map_err(error_text)?;
    if host
        .metadata(dir, wefti_host::Follow::No)
        .map_err(error_text)?
        .kind
        != wefti_host::FileKind::Dir
    {
        return Err(CmdError::status("The scratch path must be a directory."));
    }
    Ok(())
}

/// Format a 6-character alphanumeric (`[0-9A-Za-z]`) scratch tag matching
/// CMake's `TryCompile-XXXXXX` directory naming convention.
fn scratch_tag(pid: u32, index: u64, nonce: u64) -> String {
    const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut value =
        (u64::from(pid) << 32) ^ index.wrapping_add(0x9e37_79b9_7f4a_7c15) ^ nonce.rotate_left(17);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^= value >> 31;
    let mut out = String::with_capacity(6);
    for _ in 0..6 {
        let idx = (value % 62) as usize;
        out.push(char::from(*ALPHABET.get(idx).unwrap_or(&b'0')));
        value /= 62;
    }
    out
}

fn explicit_binary_dir(cx: &mut Cx<'_>, value: &[u8]) -> Result<PathBuf, CmdError> {
    if value.is_empty() {
        return Err(probe_error(cx, "No <bindir> specified."));
    }
    let dir = path::to_native(value);
    if !dir.is_absolute() {
        return Err(probe_error(
            cx,
            [b"<bindir> is not an absolute path:\n '", value, b"'"].concat(),
        ));
    }
    Ok(absolute(Path::new("/"), value))
}

fn absolute(base: &Path, value: &[u8]) -> PathBuf {
    let joined = path::from_native_cmake(&base.join(path::to_native(value)));
    path::to_native(&wefti_base::path_lex::Lexical::new(&joined).normalize())
}

fn probe(cx: &mut Cx<'_>, args: &[ExpandedArg], run: bool) -> CmdResult {
    let (run_var, build_var, first, rest) = match (run, args) {
        (true, [run_var, build_var, first, next, rest @ ..]) => {
            (Some(run_var), build_var, first, (next, rest))
        }
        (false, [build_var, first, next, rest @ ..]) => (None, build_var, first, (next, rest)),
        (true, _) => {
            return Err(probe_error(
                cx,
                "The try_run() command requires at least 4 arguments.",
            ));
        }
        (false, _) => {
            return Err(probe_error(
                cx,
                "The try_compile() command requires at least 3 arguments.",
            ));
        }
    };
    let args = std::iter::once(rest.0)
        .chain(rest.1)
        .map(|arg| arg.value.as_slice());
    let build_var = build_var.value.as_slice();
    let run_var = run_var.map(|arg| arg.value.as_slice());
    let (signature, options) =
        parse(&first.value, args, run).map_err(|message| probe_error(cx, message))?;
    if !options.unknown.is_empty() {
        let mut message = BString::from("Unknown arguments:");
        for arg in &options.unknown {
            message.extend_from_slice(b"\n  \"");
            message.extend_from_slice(arg);
            message.push(b'"');
        }
        cx.issue(
            MessageKind::AuthorWarning,
            Effect::None,
            Some(DiagCategory::Author),
            message,
        );
    }
    if cx.is_dry_run() {
        return plan_only(cx, &signature, &options, build_var, run_var);
    }
    cx.note_probe();
    if let Some(denial) = process_denial(cx.host()) {
        set_build_result(cx, build_var, &options, false, &denial);
        if let Some(var) = run_var {
            run_executable(cx, &options, None, var, &denial, None);
        }
        if let Some(var) = options.one(b"COPY_FILE_ERROR") {
            cx.set_var(var, BString::default());
        }
        let command = if run { "try_run" } else { "try_compile" };
        cx.issue(
            MessageKind::Warning,
            Effect::None,
            None,
            format!("{command} skipped the test build. {denial}").into(),
        );
        return Ok(Flow::Normal);
    }
    let dirs = ProbeDirs::create(cx, &signature)?;
    if cx.var_is_on(b"CMAKE_DEBUG_TRY_COMPILE") {
        let command = if run { "try_run" } else { "try_compile" };
        cx.issue(
            MessageKind::Log,
            Effect::None,
            None,
            format!(
                "Executing {command} ({}) in:\n  {}",
                BString::from(build_var),
                path::from_native_cmake(&dirs.binary)
            )
            .into(),
        );
    }
    let result = build_probe(cx, &signature, &options, &dirs, build_var, run_var);
    if let Some(scratch) = &dirs.scratch
        && !cx.var_is_on(b"CMAKE_DEBUG_TRY_COMPILE")
    {
        let cleanup = cx.host().remove_dir_all(scratch).map_err(error_text);
        result?;
        cleanup?;
    } else {
        result?;
    }
    Ok(Flow::Normal)
}

/// Plan a probe in a shadow interpreter of wrapper speculation, without a build.
///
/// The shadow stops at a probe that it cannot plan: `try_run()`, `COPY_FILE`, and
/// the project signature. The scratch directory is in the overlay host of the
/// shadow, and the same cleanup as for a build removes it.
fn plan_only(
    cx: &mut Cx<'_>,
    signature: &Signature<'_>,
    options: &Options<'_>,
    build_var: &[u8],
    run_var: Option<&[u8]>,
) -> CmdResult {
    let plannable = run_var.is_none()
        && !options.has(b"COPY_FILE")
        && !options.has(b"COPY_FILE_ERROR")
        && matches!(signature, Signature::Sources { .. });
    #[cfg(all(feature = "native", any(unix, windows)))]
    if plannable {
        let dirs = ProbeDirs::create(cx, signature)?;
        let result = active::wrapper::plan(cx, signature, options, &dirs, build_var);
        if let Some(scratch) = &dirs.scratch
            && !cx.var_is_on(b"CMAKE_DEBUG_TRY_COMPILE")
        {
            let cleanup = cx.host().remove_dir_all(scratch).map_err(error_text);
            result?;
            cleanup?;
        } else {
            result?;
        }
        return Ok(Flow::Normal);
    }
    let _ = (plannable, build_var);
    cx.set_fatal();
    Err(CmdError::Reported)
}

fn process_denial(host: &dyn Host) -> Option<BString> {
    if host.supports_process_execution() {
        return None;
    }
    // An empty pipeline cannot start a process. Denying hosts reject the request
    // before pipeline validation.
    let request = RunRequest {
        pipeline: Vec::new(),
        cwd: host.initial_cwd(),
        env: Vec::new(),
        stdin: Input::Null,
        stdout: Output::Null,
        stderr: Output::Null,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    if let Err(error) = host.run_bounded(&request, 0)
        && error.kind == std::io::ErrorKind::Unsupported
    {
        return Some(error.os_message.into());
    }
    Some("The host does not support the test build.".into())
}

fn initialize_probe(
    cx: &Cx<'_>,
    child: &mut wefti_eval::Interp,
    journaled: bool,
    capture: &std::sync::Arc<capture::CapturingHost>,
) {
    crate::hermetic::inherit(cx, child);
    // A journaled child can also build a C# probe, so it gets the hook too.
    if let Some(hook) = cx.session_data::<IdeProbeHook>() {
        child.add_session_data(hook.clone());
    }
    #[cfg(all(feature = "native", any(unix, windows)))]
    if !journaled {
        super::platform_queries::inherit(cx, child);
        // Inherited standard error of a platform query belongs to the probe output.
        let capture = std::sync::Arc::clone(capture);
        child.add_session_data(std::sync::Arc::new(
            super::platform_queries::ChildStderr::new(move |bytes| {
                capture.capture_inherited_stderr(bytes)
            }),
        ));
        if let Some(facts) =
            cx.session_data::<std::sync::Arc<super::build_tool_facts::BuildToolFacts>>()
        {
            child.add_session_data(facts.clone());
        }
    }
    #[cfg(not(all(feature = "native", any(unix, windows))))]
    let _ = (journaled, capture);
}

/// The inputs of one test project, before the build.
struct ProbeInputs {
    /// The target that the build makes: `cmTC_<n>` for a source signature.
    target: Option<BString>,
    seed: TryCompileSeed,
    imports: Vec<(wefti_model::Target, Vec<BString>)>,
    /// The variables that the configure log records.
    variables: Vec<(BString, BString)>,
    /// The languages of the sources of a source signature.
    probe_languages: Option<Vec<BString>>,
}

/// Write the test project of a source signature and collect the inputs of the
/// build. `Ok(None)` when the seed is not valid: then this function applied the
/// failed result already.
fn probe_inputs(
    cx: &mut Cx<'_>,
    signature: &Signature<'_>,
    options: &Options<'_>,
    dirs: &ProbeDirs,
    build_var: &[u8],
    run_var: Option<&[u8]>,
) -> Result<Option<ProbeInputs>, CmdError> {
    let source_signature = matches!(signature, Signature::Sources { .. });
    if source_signature {
        imports::validate_direct_links(cx, options)?;
    }
    let mut probe_languages = None;
    let target: Option<BString> = match signature {
        Signature::Sources { sources, .. } => {
            static NEXT_TARGET: AtomicU64 = AtomicU64::new(0);
            // A shadow interpreter must not change the target names of the
            // foreground probes. The cache keys do not contain the name.
            let suffix = if cx.is_dry_run() {
                NEXT_TARGET.load(Ordering::Relaxed)
            } else {
                NEXT_TARGET.fetch_add(1, Ordering::Relaxed)
            };
            let probe_target = format!("cmTC_{suffix:05x}");
            probe_languages = Some(write_project(
                cx,
                options,
                sources,
                &dirs.source,
                &probe_target,
                run_var.is_some(),
            )?);
            Some(probe_target.into())
        }
        Signature::Project { target, .. } => target.map(BString::from),
    };
    let mut seed = match TryCompileSeed::new(cx, options, source_signature) {
        Ok(seed) => seed,
        Err(message) => {
            let variables = seed::logged_variables(cx, probe_languages.as_deref());
            let diagnostics: BString = format!("CMake Error: {message}\n").into();
            cx.host()
                .write_out(wefti_host::Stream::Stderr, &diagnostics);
            let result = ProbeResult {
                max_start_depth: u32::MAX,
                outcome: BuildOutcome {
                    exit_code: 1,
                    ..Default::default()
                },
                output: BString::default(),
                diagnostics,
                artifact: None,
                failure: Some("Failed to configure test project build system."),
            };
            apply_probe(
                cx,
                options,
                dirs,
                (build_var, run_var),
                (&variables, first_source(signature)),
                result,
            )?;
            return Ok(None);
        }
    };
    inherit_ignored_diagnostics(cx.diag_state(), &mut seed.diag);
    let imports = match (probe_languages.as_deref(), target.as_deref()) {
        (Some(languages), Some(target)) => {
            imports::discover(cx, options, &seed, languages, target, run_var.is_some())?
        }
        _ => Vec::new(),
    };
    let variables = seed::logged_variables(cx, probe_languages.as_deref());
    let limit = b"CMAKE_MAXIMUM_RECURSION_DEPTH";
    if let Some(value) = cx.var(limit)
        && !seed
            .defines
            .iter()
            .any(|define| define.name.as_slice() == limit)
    {
        seed.defines.push(wefti_eval::CacheDefine {
            name: limit.as_slice().into(),
            ty: Some(wefti_model::CacheType::String),
            value,
        });
    }
    if let Some(languages) = &probe_languages {
        seed.probe_languages.clone_from(languages);
    }
    Ok(Some(ProbeInputs {
        target,
        seed,
        imports,
        variables,
        probe_languages,
    }))
}

fn build_probe(
    cx: &mut Cx<'_>,
    signature: &Signature<'_>,
    options: &Options<'_>,
    dirs: &ProbeDirs,
    build_var: &[u8],
    run_var: Option<&[u8]>,
) -> Result<(), CmdError> {
    let source_signature = matches!(signature, Signature::Sources { .. });
    let Some(ProbeInputs {
        target,
        seed,
        imports,
        variables,
        #[cfg_attr(
            not(all(feature = "native", any(unix, windows))),
            allow(unused_variables)
        )]
        probe_languages,
    }) = probe_inputs(cx, signature, options, dirs, build_var, run_var)?
    else {
        return Ok(());
    };
    let target = target.as_ref().map(|target| target.as_slice());
    let save_cache = dirs.scratch.is_none() || cx.var_is_on(b"CMAKE_DEBUG_TRY_COMPILE");
    #[cfg(all(feature = "native", any(unix, windows)))]
    let mut cached_probe = if run_var.is_none() && seed.cache_ops.is_empty() {
        active::PreparedProbe::prepare(cx, signature, options, dirs, target, &seed, &imports)
    } else {
        None
    };
    let child = ChildConfig::new(cx, dirs, seed);
    #[cfg(all(feature = "native", any(unix, windows)))]
    if let Some(probe) = &cached_probe
        && imports.is_empty()
    {
        probe.queue(cx, signature, target, &child, &dirs.source);
    }
    #[cfg(all(feature = "native", any(unix, windows)))]
    if let Some(probe) = &mut cached_probe
        && let Some(hit) = probe.hit(cx, dirs, options)
    {
        return apply_probe(
            cx,
            options,
            dirs,
            (build_var, run_var),
            (&variables, None),
            hit,
        );
    }

    let parent = cx.host_arc();
    #[cfg(all(feature = "native", any(unix, windows)))]
    let journal = cached_probe.as_ref().and_then(|probe| probe.journal(dirs));
    #[cfg(all(feature = "native", any(unix, windows)))]
    let generator_facts = cx
        .session_data::<std::sync::Arc<super::build_tool_facts::BuildToolFacts>>()
        .map(|facts| {
            std::sync::Arc::new(active::ProbeGeneratorFacts {
                real: parent.clone(),
                facts: facts.clone(),
                journal: journal.clone(),
                memo: cached_probe
                    .as_ref()
                    .map_or_else(Default::default, active::PreparedProbe::trace_memo),
                speculative: false,
                preverified_ninja: None,
            }) as std::sync::Arc<dyn wefti_resolve::GeneratorFacts>
        });
    #[cfg(not(all(feature = "native", any(unix, windows))))]
    let generator_facts = None;
    #[cfg(all(feature = "native", any(unix, windows)))]
    let parent = journal.as_ref().map_or(parent, |host| {
        std::sync::Arc::clone(host) as std::sync::Arc<dyn Host>
    });

    #[cfg(all(feature = "native", any(unix, windows)))]
    let journaled = journal.is_some();
    #[cfg(not(all(feature = "native", any(unix, windows))))]
    let journaled = false;
    #[cfg(all(feature = "native", any(unix, windows)))]
    let (prewarm, prelude) = if child.bypasses_prelude_cache() {
        (None, prelude::PreludePlan::Bypass)
    } else {
        let (defines, enabled_languages) = child.seed_inputs();
        prelude::prepare(
            cx,
            child.diag_state(),
            defines,
            enabled_languages,
            probe_languages.as_deref().unwrap_or(&[]),
            &dirs.source,
            &dirs.binary,
            source_signature,
            save_cache,
            journaled,
        )
    };
    let (result, recursion_exceeded) = child.run(
        parent,
        dirs,
        ChildBuild {
            target,
            imports,
            save_cache,
            source_signature,
            generator_facts,
            #[cfg(all(feature = "native", any(unix, windows)))]
            prewarm,
            #[cfg(all(feature = "native", any(unix, windows)))]
            prelude,
            #[cfg(all(feature = "native", any(unix, windows)))]
            journal: journal.as_ref(),
        },
        |child, capture| initialize_probe(cx, child, journaled, capture),
    );
    cx.note_nested_recursion_limit(result.max_start_depth);
    if recursion_exceeded {
        cx.host()
            .write_out(wefti_host::Stream::Stderr, &result.output);
        cx.fail_nested_recursion();
        return Err(CmdError::Reported);
    }
    cx.host()
        .write_out(wefti_host::Stream::Stderr, &result.diagnostics);
    // A cache hit does not configure the test project, so only silent probes are kept.
    #[cfg(all(feature = "native", any(unix, windows)))]
    if let Some(probe) = cached_probe {
        let eligible = result.failure.is_none() && result.diagnostics.is_empty();
        if let Some(journal) = journal.and_then(|host| std::sync::Arc::try_unwrap(host).ok()) {
            probe.record(cx, dirs, build_var, &result, journal.finish(), eligible);
        }
    }
    apply_probe(
        cx,
        options,
        dirs,
        (build_var, run_var),
        (&variables, first_source(signature)),
        result,
    )
}

fn first_source<'a>(signature: &Signature<'a>) -> Option<&'a [u8]> {
    match signature {
        Signature::Sources { sources, .. } => sources.first().map(|source| match source {
            args::Source::File(file)
            | args::Source::Content(file, _)
            | args::Source::Variable(file, _)
            | args::Source::Copy(file, _) => *file,
        }),
        Signature::Project { .. } => None,
    }
}

struct ProbeResult {
    max_start_depth: u32,
    outcome: BuildOutcome,
    output: BString,
    /// Standard error of the test project configure, which CMake shows to the user.
    diagnostics: BString,
    artifact: Option<PathBuf>,
    failure: Option<&'static str>,
}

fn apply_probe(
    cx: &mut Cx<'_>,
    options: &Options<'_>,
    dirs: &ProbeDirs,
    (build_var, run_var): (&[u8], Option<&[u8]>),
    (variables, source): (&[(BString, BString)], Option<&[u8]>),
    result: ProbeResult,
) -> Result<(), CmdError> {
    let ProbeResult {
        outcome,
        output,
        artifact,
        failure,
        ..
    } = result;
    set_build_result(cx, build_var, options, outcome.success, &output);
    let mut missing = None;
    let run_result = if outcome.success
        && let Some(var) = run_var
    {
        if let Some(artifact) = artifact.as_deref()
            && cx.var_is_on(b"CMAKE_CROSSCOMPILING")
            && !cx.var_defined(b"CMAKE_CROSSCOMPILING_EMULATOR")
        {
            let cross =
                run::cross::resolve(cx, options, artifact, (build_var, var), source, &output)?;
            missing = cross.missing;
            Some(cross.result)
        } else {
            Some(run_executable(
                cx,
                options,
                artifact.as_deref(),
                var,
                &output,
                Some(&dirs.binary),
            ))
        }
    } else {
        None
    };
    if !options.has(b"NO_LOG") {
        log_probe(
            cx,
            dirs,
            options,
            variables,
            build_var,
            outcome.exit_code,
            &output,
            run_var.map(|var| (var, run_result.as_ref())),
        )?;
    }
    if let Some(message) = failure {
        let error = probe_error(cx, message);
        cx.set_fatal();
        return Err(error);
    }
    if let Some(message) = missing {
        cx.error_no_location(message);
    }
    if let Some(destination) = options.one(b"COPY_FILE") {
        let destination = absolute(&cx.host().initial_cwd(), destination);
        let result = if outcome.success {
            copy_artifact(cx.host(), artifact.as_deref(), &destination)
        } else {
            Ok(())
        };
        let message = result.err().map_or_else(BString::default, |error| {
            format!(
                "Cannot copy the test artifact to {}: {error}",
                destination.display()
            )
            .into()
        });
        if let Some(var) = options.one(b"COPY_FILE_ERROR") {
            cx.set_var(var, message);
        } else if !message.is_empty() {
            return Err(CmdError::status(message));
        }
    }
    Ok(())
}

fn probe_cache(child: &mut Cx<'_>) -> BString {
    let mut data = BString::default();
    let entries: std::collections::BTreeMap<_, _> = child.cache().iter().collect();
    for (name, entry) in entries {
        if name.iter().any(|byte| matches!(byte, b'\n' | b'\r' | b'"')) {
            continue;
        }
        let quote_name = name.contains(&b':') || name.starts_with(b"#") || name.starts_with(b"//");
        if quote_name {
            data.push(b'"');
        }
        data.extend_from_slice(name);
        if quote_name {
            data.push(b'"');
        }
        data.push(b':');
        data.extend_from_slice(entry.ty.as_str().as_bytes());
        data.push(b'=');
        let value = entry
            .value
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap_or_default();
        let quote_value = value.starts_with(b"'") || value != value.trim_ascii_end();
        if quote_value {
            data.push(b'\'');
        }
        data.extend_from_slice(value);
        if quote_value {
            data.push(b'\'');
        }
        data.push(b'\n');
    }
    data
}

/// Ignore in the test project each diagnostic category that the caller ignores.
///
/// CMake applies this after the `CMAKE_FLAGS` warning options, so a caller
/// with `-Wno-deprecated` sees no deprecation warning from a test project,
/// such as one that a toolchain file gives.
fn inherit_ignored_diagnostics(parent: &wefti_diag::DiagState, child: &mut wefti_diag::DiagState) {
    for category in DiagCategory::ALL {
        if parent.get(category) == wefti_diag::DiagAction::Ignore {
            child.set(category, wefti_diag::DiagAction::Ignore, false);
        }
    }
}

/// Return the file that `COPY_FILE` copies for the built `artifact`.
///
/// Emscripten writes a `.js` loader beside a `.wasm` file with the same stem,
/// which holds the compiled code. CMake copies the `.wasm` file, because the
/// clients of `COPY_FILE` read the `INFO:` strings in the compiled code.
fn copy_source(host: &dyn Host, artifact: &Path) -> PathBuf {
    let bytes = path::from_native(artifact);
    if let Some(stem) = bytes.strip_suffix(b".js") {
        let mut wasm = stem.to_vec();
        wasm.extend_from_slice(b".wasm");
        let wasm = path::to_native(&wasm);
        if host.metadata(&wasm, wefti_host::Follow::Yes).is_ok() {
            return wasm;
        }
    }
    artifact.to_path_buf()
}

fn copy_artifact(
    host: &dyn Host,
    artifact: Option<&Path>,
    destination: &Path,
) -> Result<(), HostError> {
    let artifact =
        artifact.ok_or_else(|| HostError::unsupported("The build produced no artifact."))?;
    let file = copy_source(host, artifact);
    let file = file.as_path();
    if let Some(parent) = destination.parent() {
        host.create_dir_all(parent)?;
    }
    host.copy_file(
        file,
        destination,
        CopyOptions {
            preserve_permissions: true,
            preserve_mtime: false,
        },
    )
}

fn set_build_result(
    cx: &mut Cx<'_>,
    name: &[u8],
    options: &Options<'_>,
    success: bool,
    output: &[u8],
) {
    let value = if success { "TRUE" } else { "FALSE" };
    set_result(cx, name, value.into(), options.has(b"NO_CACHE"));
    if let Some(var) = options
        .one(b"COMPILE_OUTPUT_VARIABLE")
        .or_else(|| options.one(b"OUTPUT_VARIABLE"))
    {
        cx.set_var(var, output.into());
    }
}

fn set_result(cx: &mut Cx<'_>, name: &[u8], value: BString, no_cache: bool) {
    if no_cache {
        cx.set_var(name, value);
    } else {
        cx.insert_cache_entry_unrecorded(
            name.into(),
            CacheEntry {
                value,
                ty: CacheType::Internal,
                help: "Result of the test build or run".into(),
                advanced: false,
                props: Default::default(),
            },
        );
    }
}

fn split_byte(bytes: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let mut parts = bytes.splitn(2, |&value| value == byte);
    Some((parts.next()?, parts.next()?))
}

#[cfg(all(test, unix))]
mod copy_and_diagnostic_tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use wefti_diag::{DiagAction, DiagCategory, DiagState};
    use wefti_host::{Host, ProcessResult, PureHost, ReadRange, RunOutput, Stream};

    use super::{copy_artifact, inherit_ignored_diagnostics};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn copy_file_takes_the_wasm_module_beside_an_emscripten_loader() -> TestResult {
        let host = PureHost::default();
        let dir = Path::new("/work/build/CMakeFiles/CMakeScratch/TryCompile-abc123");
        host.seed_file(&dir.join("cmTC_foo.js"), b"loader")?;
        host.seed_file(&dir.join("cmTC_foo.wasm"), b"\0asmINFO:size[4]")?;
        let destination = Path::new("/work/build/out/copy.bin");
        copy_artifact(&host, Some(&dir.join("cmTC_foo.js")), destination)?;
        assert_eq!(
            host.read(destination, ReadRange::All { limit: 64 })?,
            b"\0asmINFO:size[4]"
        );
        // Without a sibling module, the loader itself is copied.
        host.seed_file(&dir.join("cmTC_bar.js"), b"only loader")?;
        copy_artifact(&host, Some(&dir.join("cmTC_bar.js")), destination)?;
        assert_eq!(
            host.read(destination, ReadRange::All { limit: 64 })?,
            b"only loader"
        );
        // Only the exact `.js` suffix selects the module, as in CMake.
        host.seed_file(&dir.join("cmTC_baz.JS"), b"upper")?;
        host.seed_file(&dir.join("cmTC_baz.wasm"), b"module")?;
        copy_artifact(&host, Some(&dir.join("cmTC_baz.JS")), destination)?;
        assert_eq!(
            host.read(destination, ReadRange::All { limit: 64 })?,
            b"upper"
        );
        host.seed_file(&dir.join("cmTC_exe"), b"native")?;
        copy_artifact(&host, Some(&dir.join("cmTC_exe")), destination)?;
        assert_eq!(
            host.read(destination, ReadRange::All { limit: 64 })?,
            b"native"
        );
        Ok(())
    }

    #[test]
    fn the_test_project_ignores_each_category_that_the_caller_ignores() {
        let mut parent = DiagState::default();
        parent.set(DiagCategory::Deprecated, DiagAction::Ignore, false);
        // A `CMAKE_FLAGS` option that enables a category the caller ignores
        // loses to the caller.
        let mut child = DiagState::default();
        child.set(DiagCategory::Deprecated, DiagAction::SendError, false);
        child.set(DiagCategory::Policy, DiagAction::SendError, false);
        inherit_ignored_diagnostics(&parent, &mut child);
        assert_eq!(child.get(DiagCategory::Deprecated), DiagAction::Ignore);
        assert_eq!(child.get(DiagCategory::Policy), DiagAction::SendError);
        assert_eq!(child.get(DiagCategory::Author), DiagAction::Warn);
        // A caller with the default state changes nothing.
        let mut unchanged = DiagState::default();
        inherit_ignored_diagnostics(&DiagState::default(), &mut unchanged);
        assert_eq!(unchanged, DiagState::default());
    }

    fn deprecation_warnings(ignore: bool) -> Result<usize, Box<dyn std::error::Error>> {
        let host = Arc::new(PureHost::default());
        let root = PathBuf::from("/work");
        host.seed_file(
            &root.join("sub/CMakeLists.txt"),
            b"cmake_minimum_required(VERSION 3.5)\nproject(Old NONE)\n",
        )?;
        let ignore = if ignore {
            "cmake_diagnostic(SET CMD_DEPRECATED IGNORE)\n"
        } else {
            ""
        };
        host.seed_file(
            &root.join("CMakeLists.txt"),
            format!(
                "cmake_minimum_required(VERSION 4.5)\n\
                 project(Parent NONE)\n\
                 {ignore}\
                 try_compile(OLD_OK PROJECT Old SOURCE_DIR /work/sub BINARY_DIR /work/build/old \
                 NO_CACHE NO_LOG)\n"
            )
            .as_bytes(),
        )?;
        host.set_command_handler(|_, _, _| {
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        let mut interp = super::tests::interpreter(host.clone(), &root)?;
        let outcome = interp.run_configure(&root, &root.join("build"), &[]);
        let stderr = host.stream_bytes(Stream::Stderr).to_string();
        assert_eq!(outcome.exit_code, 0, "{stderr}");
        Ok(stderr.matches("Compatibility with CMake < 3.10").count())
    }

    #[test]
    fn a_caller_that_ignores_deprecation_hides_it_in_the_test_project() -> TestResult {
        assert_eq!(deprecation_warnings(false)?, 1);
        assert_eq!(deprecation_warnings(true)?, 0);
        Ok(())
    }
}

#[cfg(test)]
mod scratch_tag_tests {
    use std::path::Path;

    use wefti_host::{FileKind, Follow, Host, PureHost};

    use super::{allocate_scratch_dir, scratch_tag};

    #[test]
    fn scratch_tag_matches_cmake_six_char_alphanumeric_format() {
        let mut seen = std::collections::BTreeSet::new();
        for pid in [1_u32, 42, 56, 77_602, 99_999] {
            for index in 0..16_u64 {
                let nonce = u64::from(pid).wrapping_mul(0x517c_c1b7_2722_0a95)
                    ^ index.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let tag = scratch_tag(pid, index, nonce);
                assert_eq!(tag.len(), 6);
                assert!(tag.bytes().all(|b| b.is_ascii_alphanumeric()));
                assert!(seen.insert(tag));
            }
        }
        assert_ne!(scratch_tag(56, 0, 1), scratch_tag(77_602, 0, 2));
    }

    #[test]
    fn allocate_scratch_dir_uses_exclusive_create_and_retries_on_collision() {
        let host = PureHost::default();
        let parent = Path::new("/work/build/CMakeFiles/CMakeScratch");
        host.create_dir_all(&parent.join("TryCompile-A1B2C3"))
            .unwrap();
        let mut tags = ["A1B2C3", "A1B2C3", "D4E5F6"].into_iter();
        let allocated =
            allocate_scratch_dir(&host, parent, || tags.next().unwrap_or("ZZZZZZ").to_owned())
                .expect("should skip colliding existing directory and claim exclusive directory");
        assert_eq!(allocated, parent.join("TryCompile-D4E5F6"));
        let meta = host.metadata(&allocated, Follow::No).unwrap();
        assert_eq!(meta.kind, FileKind::Dir);
        assert_eq!(meta.mode & 0o777, 0o700);
    }
}

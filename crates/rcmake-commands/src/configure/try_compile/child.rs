use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_build::BuildOutcome;
use rcmake_eval::{
    CacheDefine, CommandProfiler, CommandSample, Cx, Interp, InterpConfig, Registry, RunMode,
    SampleKind, Services, TraceConfig,
};
use rcmake_host::{FileKind, Follow, Host, ReadRange, Stream, WriteMode, path};
use rcmake_model::{Cache, CacheEntry, CacheType, DirId, GeneratorKind, GeneratorSpec, Target};

use super::cache_glob::CacheGlob;
use super::capture::CapturingHost;
use super::run::{ChildError, build_child};
use super::seed::{CacheArg, TryCompileSeed};
use super::{ProbeDirs, ProbeResult, probe_cache};

/// Shared read-only command registry reused across all `try_compile` child interpreters.
pub(super) fn child_registry() -> Arc<Registry> {
    static REGISTRY: OnceLock<Arc<Registry>> = OnceLock::new();
    Arc::clone(REGISTRY.get_or_init(|| Interp::build_registry(crate::register_all)))
}

#[derive(Clone)]
pub(super) struct ChildConfig {
    config: InterpConfig,
    cache_ops: Vec<CacheArg>,
    generator: Option<GeneratorKind>,
    generator_spec: GeneratorSpec,
    enabled_languages: BString,
    explicit_config: Option<BString>,
    depth: u32,
    trace: Option<TraceConfig>,
    profile: Option<Arc<CommandProfiler>>,
    /// The parse cache of the session. A queued speculative job holds the
    /// configuration, so it must not keep the cache alive after
    /// [`ConfigureRuntime::release_evaluation_state`]: a run after the release
    /// parses without the cache.
    ///
    /// [`ConfigureRuntime::release_evaluation_state`]: crate::configure::ConfigureRuntime::release_evaluation_state
    parse_cache: Option<Weak<rcmake_eval::SharedParseCache>>,
}

impl ChildConfig {
    pub(super) fn new(cx: &mut Cx<'_>, dirs: &ProbeDirs, seed: TryCompileSeed) -> Self {
        let config = InterpConfig {
            services: Arc::new(Services {
                cancel: cx.services().cancel.clone(),
                ..Default::default()
            }),
            host: cx.host_arc(),
            mode: RunMode::Configure,
            cmake_root: path::to_native(&cx.var_or_empty(b"CMAKE_ROOT")),
            cmake_command: path::to_native(&cx.var_or_empty(b"CMAKE_COMMAND")),
            cwd: dirs.binary.clone(),
            limits: cx.limits().clone(),
            diag: rcmake_diag::DiagOptions {
                initial_state: seed.diag,
                ..Default::default()
            },
            defines: seed.defines,
            script_args: Vec::new(),
        };
        let depth = cx.recursion_depth();
        let trace = cx.trace_config().cloned();
        let profile = cx.command_profiler().cloned();
        let project = cx.project();
        Self {
            config,
            cache_ops: seed.cache_ops,
            generator: project.generator,
            generator_spec: project.generator_spec.clone(),
            enabled_languages: seed.enabled_languages,
            explicit_config: seed.explicit_config,
            depth,
            trace,
            profile,
            parse_cache: cx.parse_cache().map(Arc::downgrade),
        }
    }

    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn seed_inputs(&self) -> (&[rcmake_eval::CacheDefine], &[u8]) {
        (&self.config.defines, &self.enabled_languages)
    }

    /// The initial diagnostic state of the test project. The probe and prelude
    /// cache keys contain it.
    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn diag_state(&self) -> rcmake_diag::DiagState {
        self.config.diag.initial_state
    }

    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn bypasses_prelude_cache(&self) -> bool {
        !self.cache_ops.is_empty()
    }

    /// Use `host` and `limits` for the test project. A probe that a shadow
    /// interpreter plans gets the limits of the foreground, and its queued job
    /// does not keep the host of the shadow alive.
    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn rehost(&mut self, host: Arc<dyn Host>, limits: rcmake_base::Limits) {
        self.config.host = host;
        self.config.limits = limits;
    }

    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn retained_bytes(&self) -> usize {
        self.config.defines.iter().fold(4096, |size, define| {
            size.saturating_add(96)
                .saturating_add(define.name.len())
                .saturating_add(define.value.len())
        })
    }

    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) fn limit_speculation(
        &mut self,
        duration: std::time::Duration,
        shutdown: rcmake_eval::CancelToken,
    ) {
        self.config.limits.wall_budget = Some(
            self.config
                .limits
                .wall_budget
                .map_or(duration, |budget| budget.min(duration)),
        );
        Arc::make_mut(&mut self.config.services).cancel = Some(shutdown);
    }

    pub(super) fn run(
        self,
        host: Arc<dyn Host>,
        dirs: &ProbeDirs,
        build: ChildBuild<'_>,
        initialize: impl FnOnce(&mut Interp, &Arc<CapturingHost>),
    ) -> (ProbeResult, bool) {
        let ChildBuild {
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
            journal,
        } = build;
        let mut recursion_exceeded = false;
        let mut failure = None;
        let mut max_start_depth = u32::MAX;
        let (built, stdout, diagnostics) = CapturingHost::capture(host, &dirs.binary, |host| {
            let profile = self.profile.map(|record| {
                let host: Arc<dyn Host> = host.clone();
                Arc::new(ProbeProfile {
                    host,
                    depth: self.depth.saturating_add(1),
                    record,
                    prelude_end: OnceLock::new(),
                })
            });
            let configure_start = profile.as_deref().map(ProbeProfile::now);
            let mut config = self.config;
            config.cwd = dirs.binary.clone();
            config.host = host.clone();
            let preload_config = self
                .cache_ops
                .iter()
                .any(|op| matches!(op, CacheArg::Preload(_)))
                .then(|| InterpConfig {
                    defines: Vec::new(),
                    ..config.clone()
                });
            let parse_cache = self.parse_cache.as_ref().and_then(Weak::upgrade);
            let build_interp = || {
                let mut child = Interp::with_registry(config, child_registry());
                initialize(&mut child, &host);
                if let Some(cache) = &parse_cache {
                    child.set_parse_cache(Arc::clone(cache));
                }
                if let Some(profile) = &profile {
                    child.add_session_data(profile.clone());
                }
                child.set_project_injection(!source_signature);
                child.inherit_recursion_depth(self.depth);
                if let Some(mut trace) = self.trace {
                    let redirect = trace.redirect.replace(PathBuf::new());
                    child.set_trace_config(Some(trace));
                    let _ = host.trace_output.set(redirect);
                }
                child
            };
            #[cfg(all(feature = "native", any(unix, windows)))]
            let (ninja_verified, mut child) = if let Some(prewarm) = prewarm {
                let (verified, child) =
                    crate::configure::concurrent::join(|| prewarm.run(&dirs.binary), build_interp);
                (verified.unwrap_or(false), child)
            } else {
                let verified = journal.is_some()
                    || !matches!(
                        self.generator,
                        Some(GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig)
                    );
                (verified, build_interp())
            };
            #[cfg(not(all(feature = "native", any(unix, windows))))]
            let mut child = build_interp();
            #[cfg(all(feature = "native", any(unix, windows)))]
            let mut prelude_applied_delta: Option<usize> = None;
            #[cfg(all(feature = "native", any(unix, windows)))]
            let mut capture_handle: Option<Arc<super::prelude::PreludeCapture>> = None;
            {
                let mut context = child.cx();
                let model = context.project();
                model.generator = self.generator;
                model.generator_spec = self.generator_spec;
                model.global.props.set("IN_TRY_COMPILE".into(), "1".into());
                if !self.enabled_languages.is_empty() {
                    model
                        .global
                        .props
                        .set("ENABLED_LANGUAGES".into(), self.enabled_languages);
                }
                for (imported, aliases) in imports {
                    let id = model
                        .add_target(imported)
                        .map_err(|error| ChildError::Build(error.to_string()))?;
                    for alias in aliases {
                        model
                            .add_alias(DirId::ROOT, alias, id)
                            .map_err(|error| ChildError::Build(error.to_string()))?;
                    }
                }
                #[cfg(all(feature = "native", any(unix, windows)))]
                match &prelude {
                    super::prelude::PreludePlan::Hit(snapshot) if ninja_verified => {
                        let depth_ok = (self.depth as usize)
                            .saturating_add(snapshot.peak_depth_delta())
                            <= (context.recursion_limit() as usize);
                        if depth_ok {
                            let journal_ok = match journal {
                                Some(journal) => snapshot
                                    .journal_slice()
                                    .is_some_and(|slice| journal.splice_prelude_slice(slice)),
                                None => true,
                            };
                            if journal_ok {
                                snapshot.apply(&mut context);
                                snapshot.note_applied();
                                prelude_applied_delta = Some(snapshot.peak_depth_delta());
                            }
                        }
                    }
                    super::prelude::PreludePlan::Capture(capture) => {
                        capture.defer_publish();
                        capture.record_initial_state(&context);
                        capture_handle = Some(Arc::clone(capture));
                    }
                    _ => {}
                }
            }
            #[cfg(all(feature = "native", any(unix, windows)))]
            if let Some(journal) = journal {
                host.attach_verified_query_counter(journal.verified_platform_queries_counter());
            }
            #[cfg(all(feature = "native", any(unix, windows)))]
            if let Some(capture) = &capture_handle {
                capture.attach_host(&host);
                if let Some(journal) = journal {
                    capture.attach_journal(journal);
                }
                child.add_session_data(Arc::clone(capture));
            }
            if !self.cache_ops.is_empty() {
                if dirs.scratch.is_none()
                    && let Err(message) =
                        load_existing_cache(host.as_ref(), &dirs.binary, child.cx().cache())
                {
                    host.write_out(
                        Stream::Stderr,
                        format!("CMake Error: {message}\n").as_bytes(),
                    );
                    failure = Some("Failed to configure test project build system.");
                    return Ok((
                        BuildOutcome {
                            exit_code: 1,
                            ..Default::default()
                        },
                        None,
                        BString::default(),
                    ));
                }
                if !apply_cache_ops(
                    &mut child,
                    host.as_ref(),
                    dirs,
                    &self.cache_ops,
                    preload_config.as_ref(),
                    parse_cache.as_ref(),
                    self.depth,
                ) {
                    recursion_exceeded = child.recursion_exceeded();
                    failure = Some("Failed to configure test project build system.");
                    return Ok((
                        BuildOutcome {
                            exit_code: 1,
                            ..Default::default()
                        },
                        None,
                        BString::default(),
                    ));
                }
            }
            let configure = child.run_configure(&dirs.source, &dirs.binary, &[]);
            max_start_depth = child.max_inherited_recursion_depth();
            #[cfg(all(feature = "native", any(unix, windows)))]
            if let Some(capture) = capture_handle {
                capture.finalize_and_publish(
                    configure.exit_code == 0,
                    child.recursion_exceeded(),
                    max_start_depth,
                );
            }
            #[cfg(all(feature = "native", any(unix, windows)))]
            if let Some(delta) = prelude_applied_delta {
                let child_limit = child.cx().recursion_limit();
                let delta_u32 = u32::try_from(delta).unwrap_or(u32::MAX);
                max_start_depth = max_start_depth.min(child_limit.saturating_sub(delta_u32));
            }
            if save_cache {
                let data = probe_cache(&mut child.cx());
                host.write(
                    &dirs.binary.join("CMakeCache.txt"),
                    &data,
                    WriteMode::Truncate,
                )
                .map_err(|error| ChildError::Build(error.to_string()))?;
            }
            if let (Some(profile), Some(start)) = (&profile, configure_start) {
                let end = profile.now();
                let prelude_end = profile.prelude_end.get().copied().unwrap_or(end);
                profile.record(b"probe.prelude", start, prelude_end);
                profile.record(b"probe.body", prelude_end, end);
            }
            if configure.exit_code != 0 {
                recursion_exceeded = child.recursion_exceeded();
                failure = Some("Failed to configure test project build system.");
                return Ok((
                    BuildOutcome {
                        exit_code: configure.exit_code,
                        ..Default::default()
                    },
                    None,
                    BString::default(),
                ));
            }
            build_child(
                &mut child.cx(),
                &dirs.binary,
                self.explicit_config.as_ref(),
                target,
                source_signature,
                generator_facts,
                profile.as_deref(),
            )
        });
        let (outcome, artifact, header) = match built {
            Ok(values) => values,
            Err(error) => {
                let output = match error {
                    ChildError::Build(output) => output,
                    ChildError::Generate(output) => {
                        failure = Some("Failed to generate test project build system.");
                        output
                    }
                };
                (
                    BuildOutcome {
                        exit_code: 1,
                        output: output.into(),
                        ..Default::default()
                    },
                    None,
                    BString::default(),
                )
            }
        };
        let built = !header.is_empty();
        let mut output = header;
        output.extend_from_slice(&stdout);
        output.extend_from_slice(&outcome.output);
        if built {
            output.push(b'\n');
        }
        (
            ProbeResult {
                max_start_depth,
                output,
                diagnostics,
                outcome,
                artifact,
                failure,
            },
            recursion_exceeded,
        )
    }
}

#[cfg(all(feature = "native", any(unix, windows)))]
pub(in crate::configure) fn begin_probe_prelude(cx: &mut Cx<'_>) {
    if cx.current_dir_id() == DirId::ROOT
        && let Some(capture) = cx
            .session_data::<Arc<super::prelude::PreludeCapture>>()
            .cloned()
    {
        capture.begin_body(cx);
    }
}

pub(crate) fn finish_probe_prelude(cx: &mut Cx<'_>) {
    if cx.current_dir_id() == DirId::ROOT {
        #[cfg(all(feature = "native", any(unix, windows)))]
        if let Some(capture) = cx
            .session_data::<Arc<super::prelude::PreludeCapture>>()
            .cloned()
        {
            capture.finish(cx);
        }
        if let Some(profile) = cx.session_data::<Arc<ProbeProfile>>() {
            profile.prelude_end.get_or_init(|| profile.now());
        }
    }
}

pub(super) struct ProbeProfile {
    host: Arc<dyn Host>,
    depth: u32,
    record: Arc<CommandProfiler>,
    prelude_end: OnceLock<Duration>,
}

impl ProbeProfile {
    pub(super) fn now(&self) -> Duration {
        self.host.monotonic()
    }

    fn record(&self, name: &[u8], start: Duration, end: Duration) {
        (self.record)(&CommandSample {
            name,
            file: b"",
            line: 0,
            depth: self.depth,
            start,
            elapsed: end.saturating_sub(start),
            kind: SampleKind::ProbePhase,
        });
    }

    pub(super) fn span(&self, name: &[u8], start: Duration) {
        self.record(name, start, self.now());
    }
}

pub(super) struct ChildBuild<'a> {
    pub(super) target: Option<&'a [u8]>,
    pub(super) imports: Vec<(Target, Vec<BString>)>,
    pub(super) save_cache: bool,
    pub(super) source_signature: bool,
    pub(super) generator_facts: Option<Arc<dyn rcmake_resolve::GeneratorFacts>>,
    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) prewarm: Option<super::prelude::PrewarmContext>,
    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) prelude: super::prelude::PreludePlan,
    #[cfg(all(feature = "native", any(unix, windows)))]
    pub(super) journal: Option<&'a Arc<super::journal::JournalHost<'static>>>,
}

const MAX_CHILD_CACHE_BYTES: u64 = 16 * 1024 * 1024;

/// Load pre-existing `CMakeCache.txt` entries from an explicit `BINARY_DIR`
/// without overwriting already-seeded entries.
///
/// Only `NotFound` is treated as "no prior cache"; any other metadata, file-kind,
/// or read error is propagated so an unreadable cache is never silently overwritten.
fn load_existing_cache(
    host: &dyn Host,
    binary_dir: &Path,
    cache: &mut Cache,
) -> Result<(), String> {
    let cache_path = binary_dir.join("CMakeCache.txt");
    match host.metadata(&cache_path, Follow::Yes) {
        Ok(meta) if meta.kind == FileKind::File => {}
        Ok(_) => {
            return Err(format!(
                "CMakeCache.txt is not a regular file: {}",
                path::from_native_cmake(&cache_path)
            ));
        }
        Err(err) if err.kind == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "Failed to inspect {}: {err}",
                path::from_native_cmake(&cache_path)
            ));
        }
    }
    let bytes = host
        .read(
            &cache_path,
            ReadRange::All {
                limit: MAX_CHILD_CACHE_BYTES,
            },
        )
        .map_err(|err| {
            format!(
                "Failed to read {}: {err}",
                path::from_native_cmake(&cache_path)
            )
        })?;
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some((name, ty, value)) = parse_cache_entry(line) else {
            continue;
        };
        if name.is_empty() || cache.contains(name) {
            continue;
        }
        cache.insert(
            name.into(),
            CacheEntry {
                value: value.into(),
                ty,
                help: BString::default(),
                advanced: false,
                props: Default::default(),
            },
        );
    }
    Ok(())
}

/// Parse one `CMakeCache.txt` entry following `cmState::ParseCacheEntry` rules,
/// including quoted names containing `:` or `=` (such as `"A:B":STATIC=value`).
fn parse_cache_entry(line: &[u8]) -> Option<(&[u8], CacheType, &[u8])> {
    if line.is_empty() || line.starts_with(b"#") || line.starts_with(b"//") {
        return None;
    }
    let (name, ty, value) = parse_typed_entry(line).or_else(|| parse_untyped_entry(line))?;
    let ty = ty.map_or(CacheType::Uninitialized, |text| {
        CacheType::parse(text).unwrap_or(CacheType::String)
    });
    Some((name, ty, value))
}

type RawCacheEntry<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);

fn parse_typed_entry(entry: &[u8]) -> Option<RawCacheEntry<'_>> {
    let quoted = quoted_cache_name(entry).and_then(|(name, rest)| {
        let typed = rest.strip_prefix(b":")?;
        typed.contains(&b'=').then_some((name, typed))
    });
    let (name, typed) = match quoted {
        Some(found) => found,
        None => {
            let end = entry.iter().position(|b| matches!(b, b'=' | b':'))?;
            if entry.get(end) != Some(&b':') {
                return None;
            }
            (entry.get(..end)?, entry.get(end + 1..)?)
        }
    };
    let eq = typed.iter().position(|b| *b == b'=')?;
    Some((
        name,
        Some(typed.get(..eq)?),
        clean_cache_value(typed.get(eq + 1..)?),
    ))
}

fn parse_untyped_entry(entry: &[u8]) -> Option<RawCacheEntry<'_>> {
    let (name, value) = match quoted_cache_name(entry)
        .and_then(|(name, rest)| Some((name, rest.strip_prefix(b"=")?)))
    {
        Some(found) => found,
        None => {
            let eq = entry.iter().position(|b| *b == b'=')?;
            (entry.get(..eq)?, entry.get(eq + 1..)?)
        }
    };
    Some((name, None, clean_cache_value(value)))
}

fn quoted_cache_name(entry: &[u8]) -> Option<(&[u8], &[u8])> {
    let inner = entry.strip_prefix(b"\"")?;
    let end = inner.iter().position(|b| *b == b'"')?;
    Some((inner.get(..end)?, inner.get(end + 1..)?))
}

fn clean_cache_value(value: &[u8]) -> &[u8] {
    let trimmed = value
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r'))
        .and_then(|last| value.get(..=last))
        .unwrap_or(value);
    match trimmed {
        [b'\'', inner @ .., b'\''] => inner,
        _ => trimmed,
    }
}

/// Apply `-D`, `-U`, and `-C` operations from `CMAKE_FLAGS` in exact left-to-right order.
fn apply_cache_ops(
    child: &mut Interp,
    host: &dyn Host,
    dirs: &ProbeDirs,
    ops: &[CacheArg],
    preload_config: Option<&InterpConfig>,
    parse_cache: Option<&Arc<rcmake_eval::SharedParseCache>>,
    depth: u32,
) -> bool {
    for op in ops {
        match op {
            CacheArg::Define(def) => apply_cache_define(child.cx().cache(), def),
            CacheArg::Undefine(pattern) => remove_cache_glob(child.cx().cache(), pattern),
            CacheArg::Preload(script) => {
                let abs = if script.is_absolute() {
                    script.clone()
                } else {
                    dirs.binary.join(script)
                };
                if !host
                    .metadata(&abs, Follow::Yes)
                    .is_ok_and(|meta| meta.kind == FileKind::File)
                {
                    let abs_cmake = path::from_native_cmake(&abs);
                    host.write_out(
                        Stream::Stdout,
                        format!("loading initial cache file {}\n", script.display()).as_bytes(),
                    );
                    host.write_out(
                        Stream::Stderr,
                        format!(
                            "CMake Error: Not a file: {abs_cmake}\nCMake Error: Error processing file: {abs_cmake}\n"
                        )
                        .as_bytes(),
                    );
                    return false;
                }
                let Some(base_config) = preload_config else {
                    return false;
                };
                let mut preload = Interp::with_registry(base_config.clone(), child_registry());
                if let Some(cache) = parse_cache {
                    preload.set_parse_cache(Arc::clone(cache));
                }
                preload.inherit_recursion_depth(depth);
                {
                    let mut cx = preload.cx();
                    cx.project()
                        .global
                        .props
                        .set("IN_TRY_COMPILE".into(), "1".into());
                    let src = path::from_native_cmake(&dirs.source);
                    let bin = path::from_native_cmake(&dirs.binary);
                    cx.set_var(b"CMAKE_SOURCE_DIR", src.clone());
                    cx.set_var(b"CMAKE_CURRENT_SOURCE_DIR", src);
                    cx.set_var(b"CMAKE_BINARY_DIR", bin.clone());
                    cx.set_var(b"CMAKE_CURRENT_BINARY_DIR", bin);
                    *cx.cache() = std::mem::take(child.cx().cache());
                }
                let ok = preload.run_preload_script(script);
                *child.cx().cache() = std::mem::take(preload.cx().cache());
                if !ok || preload.exit_code() != 0 || preload.fatal_occurred() {
                    return false;
                }
            }
        }
    }
    true
}

fn apply_cache_define(cache: &mut Cache, def: &CacheDefine) {
    if let Some(entry) = cache.get_mut(&def.name) {
        entry.value = def.value.clone();
        if let Some(ty) = def.ty {
            entry.ty = ty;
        }
    } else {
        cache.insert(
            def.name.clone(),
            CacheEntry {
                value: def.value.clone(),
                ty: def.ty.unwrap_or(CacheType::Uninitialized),
                help: BString::default(),
                advanced: false,
                props: Default::default(),
            },
        );
    }
}

fn remove_cache_glob(cache: &mut Cache, pattern: &[u8]) {
    let glob = CacheGlob::new(pattern);
    let names: Vec<BString> = cache
        .iter()
        .filter(|(name, entry)| entry.ty != CacheType::Static && glob.matches(name))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &names {
        cache.remove(name);
    }
}

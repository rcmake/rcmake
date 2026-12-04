use std::path::Path;
use std::sync::Arc;

use wefti_base::{
    BString,
    list::{Empty, split},
    path_lex::Lexical,
};
use wefti_diag::{
    DiagAction, DiagCategory, Diagnostic, Effect, Location, MessageKind, RenderOptions, render,
};
use wefti_eval::Interp;
use wefti_gen_common::{self as common, GenError};
use wefti_genex::ConfigId;
use wefti_host::{Host, Stream, path};
use wefti_instrument::snippet::{self, ContentTarget};
use wefti_instrument::{
    CustomContent, CustomContentType, InstrumentError, InstrumentOption, Query,
};
use wefti_model::{FileSetId, GeneratorKind, ProjectModel, TargetOrigin};
use wefti_resolve::ide::IdeFlavor;
use wefti_resolve::{GenerationResult, InstallActionKind, InstallManifest, ResolveOptions};

use crate::profile::{PhaseTimer, ProfilePhase};

mod checks;
mod file_generate;
mod install_index;
mod instrument;
pub(crate) mod skip;

type FilegenOutputs = Vec<(usize, std::path::PathBuf)>;

struct FullGenerationResult {
    outcome: Outcome,
    rerun: Option<wefti_gen_ninja::RerunManifestInfo>,
    /// The configure inputs of the build graph, when a rerun-only skip can rebuild
    /// the listfile list from them ([`skip::rerun_listfiles`]).
    rerun_patch: Option<Vec<BString>>,
    filegen_outputs: FilegenOutputs,
    leaf: Option<skip::LeafBaseline>,
}

pub(crate) enum Outcome {
    Unsupported,
    /// The generation wrote all files. Publish the sidecar, if any, after the cache
    /// is saved ([`skip::publish`]).
    Complete(Option<Box<skip::Pending>>),
    /// The inputs of the generation did not change, so the generation did not run
    /// ([`skip`]).
    Skipped(skip::SkipKind),
    DeferredError,
}

pub(crate) enum Failure {
    Reported,
    Message(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

pub(crate) fn run(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    queries: &[Query],
    persona: crate::persona::Persona,
    prior_compdb: Option<&common::compile_commands_native::OwnedSnapshot>,
    (gate, phases): (skip::Gate, PhaseTimer<'_>),
) -> Result<Outcome, Failure> {
    let outcome = generate(
        interp,
        host,
        bin,
        queries,
        persona,
        prior_compdb,
        (gate, phases),
    );
    if matches!(outcome, Err(_) | Ok(Outcome::DeferredError))
        && let Err(error) = phases.measure(host, ProfilePhase::FileApi, || {
            common::fileapi::write_error_replies(interp.cx().project(), host, bin)
        })
    {
        crate::emit_cli_error(host, error.to_string());
    }
    outcome
}

enum CompileDbMode {
    /// Compat mode or single-config generator: existing `write_common` writer owns
    /// root `compile_commands.json` and IDE generators emit nothing.
    CompatOrSingleConfig,
    /// Native multi-config mode with export enabled: backend supplies per-config rows,
    /// published after common generation, backend generation, and File API succeed.
    NativeMultiConfigPublish(std::collections::HashSet<wefti_model::TargetId>),
    /// Native multi-config mode with export disabled: retire only unmodified owned files
    /// after generation and File API succeed.
    NativeMultiConfigRetire,
}

fn select_compile_db_mode(
    interp: &mut Interp,
    kind: GeneratorKind,
    persona: crate::persona::Persona,
) -> CompileDbMode {
    if persona != crate::persona::Persona::Native || !kind.multi_config() {
        return CompileDbMode::CompatOrSingleConfig;
    }
    let selected = export_compile_commands_targets(interp.cx().project());
    let global_on = interp.cx().var_is_on(b"CMAKE_EXPORT_COMPILE_COMMANDS");
    if global_on || !selected.is_empty() {
        CompileDbMode::NativeMultiConfigPublish(selected)
    } else {
        CompileDbMode::NativeMultiConfigRetire
    }
}

/// Return the targets whose `EXPORT_COMPILE_COMMANDS` property is true. The
/// compatible `compile_commands.json` writer exports only these targets.
fn export_compile_commands_targets(
    model: &ProjectModel,
) -> std::collections::HashSet<wefti_model::TargetId> {
    model
        .targets()
        .filter_map(|(id, target)| {
            target
                .props
                .get(b"EXPORT_COMPILE_COMMANDS")
                .is_some_and(|value| wefti_base::truth::is_on(value))
                .then_some(id)
        })
        .collect()
}

/// Return the targets that need `compile_db_command` strings from the resolver.
///
/// Only the compatible `compile_commands.json` writer of the Ninja generators reads
/// the strings, and it writes only the targets of
/// [`export_compile_commands_targets`]. A target gets this property from
/// `CMAKE_EXPORT_COMPILE_COMMANDS` when it is created, so the set also holds the
/// targets of a global export.
fn compile_db_selection(
    model: &ProjectModel,
    kind: GeneratorKind,
    mode: &CompileDbMode,
) -> wefti_resolve::CompileDbSelection {
    use wefti_resolve::CompileDbSelection;
    if !matches!(mode, CompileDbMode::CompatOrSingleConfig)
        || !matches!(kind, GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig)
    {
        return CompileDbSelection::None;
    }
    let targets = export_compile_commands_targets(model);
    if targets.is_empty() {
        CompileDbSelection::None
    } else {
        CompileDbSelection::Only(targets)
    }
}

/// Return the configurations to generate.
fn generation_configs(interp: &mut Interp, kind: GeneratorKind) -> Vec<ConfigId> {
    if matches!(kind, GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig) {
        interp.cx().var(b"CMAKE_NINJA_OUTPUT_PATH_PREFIX");
    }
    if kind == GeneratorKind::NinjaMultiConfig {
        // The generator reads these variables, so they are used.
        for name in [
            b"CMAKE_CROSS_CONFIGS".as_slice(),
            b"CMAKE_DEFAULT_BUILD_TYPE",
            b"CMAKE_DEFAULT_CONFIGS",
        ] {
            interp.cx().var(name);
        }
    }
    if kind.multi_config() {
        match interp.cx().var(b"CMAKE_CONFIGURATION_TYPES") {
            Some(value) => {
                let mut configs: Vec<_> = split(&value, Empty::Drop)
                    .into_iter()
                    .map(ConfigId)
                    .collect();
                if configs.is_empty() {
                    configs.push(ConfigId(BString::default()));
                }
                configs
            }
            None => kind
                .default_configuration_types()
                .iter()
                .map(|name| ConfigId((*name).into()))
                .collect(),
        }
    } else {
        vec![ConfigId(interp.cx().var_or_empty(b"CMAKE_BUILD_TYPE"))]
    }
}

/// Read the variables that a complete generation reads after
/// [`generation_configs`], with the same accessors. A skipped generation then
/// marks the same variables as used, for the unused variable warnings.
fn read_generation_variables(
    interp: &mut Interp,
    kind: GeneratorKind,
    persona: crate::persona::Persona,
) {
    let _ = select_compile_db_mode(interp, kind, persona);
    let mut cx = interp.cx();
    cx.var(b"CMAKE_INSTALL_PREFIX");
    cx.var(b"CMAKE_STAGING_PREFIX");
    let _ = cx.var_or_empty(b"CMAKE_BUILD_TYPE");
    for name in [
        b"CMAKE_SKIP_INSTALL_RULES".as_slice(),
        b"CMAKE_INSTALL_SO_NO_EXE",
        b"CMAKE_CROSSCOMPILING",
        b"CMAKE_TESTING_ENABLED",
    ] {
        let _ = cx.var_is_on(name);
    }
    if cx.var_is_on(b"CTEST_USE_LAUNCHERS") {
        let _ = cx.var_or_empty(b"CMAKE_PROJECT_NAME");
    }
}

fn generate(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    queries: &[Query],
    persona: crate::persona::Persona,
    prior_compdb: Option<&common::compile_commands_native::OwnedSnapshot>,
    (gate, phases): (skip::Gate, PhaseTimer<'_>),
) -> Result<Outcome, Failure> {
    let Some(kind) = interp.cx().project().generator else {
        return Ok(Outcome::Unsupported);
    };
    let configs = generation_configs(interp, kind);
    let mut verification = None;
    let recording = match skip::plan(interp, host, bin, kind, gate, &configs) {
        skip::Plan::Skip(candidate) => {
            read_generation_variables(interp, kind, persona);
            match skip::apply(interp, host, bin, &configs, *candidate) {
                Ok(kind) => return Ok(Outcome::Skipped(kind)),
                Err(recording) => Some(recording),
            }
        }
        skip::Plan::Partial(partial) => {
            read_generation_variables(interp, kind, persona);
            let (applied, verify, recording) = partial.apply(interp, host, bin, &configs, phases);
            if applied {
                return Ok(Outcome::Skipped(skip::SkipKind::PartialLeaf));
            }
            verification = verify;
            recording
        }
        skip::Plan::Record(recording) => Some(recording),
        skip::Plan::Off => None,
    };
    let full = |interp: &mut Interp, host: &dyn Host, observer: Option<&skip::Observer<'_>>| {
        generate_full(
            interp,
            host,
            observer,
            bin,
            queries,
            persona,
            prior_compdb,
            kind,
            configs,
            phases,
        )
    };
    let Some(recording) = recording else {
        return full(interp, host, None).map(|done| done.outcome);
    };
    let observer = skip::Observer::new(host, bin);
    let done = full(interp, &observer, Some(&observer))?;
    if let Some(verification) = &verification {
        verification.check(host, bin)?;
    }
    if !matches!(done.outcome, Outcome::Complete(_)) {
        return Ok(done.outcome);
    }
    let pending = phases.measure(host, ProfilePhase::F0Record, || {
        recording.finish(
            host,
            bin,
            observer,
            (done.rerun, done.rerun_patch, done.leaf),
            done.filegen_outputs,
        )
    });
    if verification.is_some() {
        crate::cache::save(host, bin, interp.cx().cache()).map_err(|error| error.to_string())?;
        if let Some(pending) = pending {
            phases.measure(host, ProfilePhase::F0Record, || {
                skip::publish(host, bin, *pending)
            });
        }
        return Ok(Outcome::Skipped(skip::SkipKind::PartialLeaf));
    }
    Ok(Outcome::Complete(pending))
}

/// Run the complete generation. Return the rerun edge data of a Ninja generation
/// and the `(request_index, path)` outputs written by `file(GENERATE)`.
#[expect(
    clippy::too_many_arguments,
    reason = "The generation step gets the session state of the configure."
)]
fn generate_full(
    interp: &mut Interp,
    host: &dyn Host,
    observer: Option<&skip::Observer<'_>>,
    bin: &Path,
    queries: &[Query],
    persona: crate::persona::Persona,
    prior_compdb: Option<&common::compile_commands_native::OwnedSnapshot>,
    kind: GeneratorKind,
    configs: Vec<ConfigId>,
    phases: PhaseTimer<'_>,
) -> Result<FullGenerationResult, Failure> {
    let options = ResolveOptions {
        provenance: false,
        generator_facts: None,
        ide: match kind {
            GeneratorKind::Xcode => Some(IdeFlavor::Xcode),
            GeneratorKind::VisualStudio(_) => Some(IdeFlavor::VisualStudio),
            GeneratorKind::Ninja
            | GeneratorKind::NinjaMultiConfig
            | GeneratorKind::UnixMakefiles
            | GeneratorKind::NMakeMakefiles => None,
        },
    };
    configure_rules(interp)?;
    wefti_resolve::finalize_current_dir_interfaces(interp.cx().project());
    let rich = interp.diag_engine().rich_options();
    let rich_sources = rich.map(|_| interp.diagnostic_sources().clone());
    // No listfile code runs after the rule configurators. Rich diagnostics and the
    // annotations of later diagnostics read the listfile text, so keep it for them.
    let keep_sources = rich.is_some() || interp.cx().services().collect_annotations;
    interp.release_evaluation_state(keep_sources);
    let compdb_mode = select_compile_db_mode(interp, kind, persona);
    let compile_db = compile_db_selection(interp.cx().project(), kind, &compdb_mode);
    let cmake_root = interp.cx().cmake_root().to_path_buf();
    let source_dir = path::to_native(
        &interp
            .cx()
            .project()
            .dir(wefti_model::DirId::ROOT)
            .source_dir,
    );
    let rich_host = rich.zip(rich_sources.as_ref()).map(|(opts, sources)| {
        crate::configure::RichGenerateHost::new(
            host,
            sources,
            source_dir.clone(),
            cmake_root.clone(),
            opts,
        )
    });
    let resolve_host: &dyn Host = match &rich_host {
        Some(wrapped) => wrapped,
        None => host,
    };
    let resolved = {
        let mut cx = interp.cx();
        let model = cx.project();
        let key = b"_WEFTI_INSTRUMENTATION_QUERIES";
        let resolve = |model: &ProjectModel| {
            let Some(recorder) = phases.0 else {
                return wefti_resolve::resolve_with_compile_db(
                    model,
                    resolve_host,
                    &configs,
                    &options,
                    &compile_db,
                );
            };
            let checkpoint = std::cell::Cell::new(host.monotonic());
            let result = wefti_resolve::resolve_with_lower_timing(
                model,
                resolve_host,
                &configs,
                &options,
                &compile_db,
                &|start, end| {
                    recorder.record_phase(ProfilePhase::Resolve, checkpoint.replace(end), start);
                    recorder.record_phase(ProfilePhase::Lower, start, end);
                },
            );
            recorder.record_phase(ProfilePhase::Resolve, checkpoint.get(), host.monotonic());
            result
        };
        if queries.is_empty() || !model.global.instrumentation.is_empty() {
            resolve(model)
        } else {
            let previous = model.global.props.get(key).cloned();
            model.global.props.set(key.as_slice().into(), "1".into());
            let resolved = resolve(model);
            if let Some(previous) = previous {
                model.global.props.set(key.as_slice().into(), previous);
            } else {
                model.global.props.unset(key);
            }
            resolved
        }
    };
    let mut result = match resolved {
        Ok(result) => result,
        Err(wefti_resolve::ResolveError::Reported(_)) => return Err(Failure::Reported),
        Err(err) => {
            if matches!(err, wefti_resolve::ResolveError::Genex(_)) {
                file_generate::report_errors(interp.cx().project(), &configs, resolve_host);
            }
            let message = err
                .with_export_linker_language(interp.cx().project())
                .to_string();
            // CMake words the missing linker language this way.
            let message = match message.strip_prefix("Cannot determine link language for target ") {
                Some(name) => format!("CMake can not determine linker language for target: {name}"),
                None => message,
            };
            if let (Some(opts), Some(sources)) = (rich, rich_sources.as_ref()) {
                if let Some(rendered) = crate::configure::render_rich_cmake_diagnostic(
                    message.as_bytes(),
                    sources,
                    &source_dir,
                    &cmake_root,
                    opts,
                ) {
                    host.write_out(Stream::Stderr, &rendered);
                    return Err(Failure::Reported);
                }
                let diag = Diagnostic {
                    kind: MessageKind::Error,
                    effect: Effect::Fatal,
                    category: None,
                    policy: None,
                    location: Location::None,
                    body: message.into(),
                    annotations: None,
                };
                let lookup =
                    crate::configure::MapSourceLookup::new(sources, &source_dir, &cmake_root);
                host.write_out(
                    Stream::Stderr,
                    &wefti_diag::rich::render_rich(&diag, None, &lookup, opts),
                );
                return Err(Failure::Reported);
            }
            return Err(message.into());
        }
    };
    if result.graphs.iter().flat_map(|graph| &graph.steps).any(|step| {
        matches!(step, wefti_resolve::BuildStep::Collate { depend_info, .. } if matches!(depend_info.as_ref(), wefti_resolve::DependInfo::Cxx(info) if info.database_info.is_some()))
    }) {
        let category = DiagCategory::Experimental;
        let action = interp.cx().diag_state().get(category);
        if action != DiagAction::Ignore {
            let failure = action > DiagAction::Warn;
            let diagnostic = Diagnostic { annotations: None,
                kind: if failure { MessageKind::AuthorError } else { MessageKind::AuthorWarning },
                effect: if failure { Effect::SetError } else { Effect::None },
                category: Some(category),
                policy: None,
                location: Location::FileLine { file: Arc::from(b"CMakeLists.txt".as_slice()), line: 0 },
                body: format!("{}  It is meant only for experimentation and feedback to CMake developers.",
                    wefti_diag::EXPORT_BUILD_DATABASE_DESCRIPTION).into(),
            };
            host.write_out(Stream::Stderr, &render(&diagnostic, &RenderOptions::default()));
            if failure {
                return Err(Failure::Reported);
            }
        }
    }
    let deferred = checks::report(interp.cx().project(), &result, kind, resolve_host);
    // A recorded single-configuration Ninja generation keeps the configure inputs,
    // so that a later skip can write the rerun edge for new listfiles.
    let rerun_patch = (observer.is_some() && kind == GeneratorKind::Ninja)
        .then(|| {
            let inputs: Vec<BString> = result
                .graphs
                .iter()
                .flat_map(|graph| graph.configure_inputs.iter().cloned())
                .collect();
            (skip::rerun_listfiles(interp.cx().project(), host, &inputs)
                == result.metadata.listfiles)
                .then_some(inputs)
        })
        .flatten();
    // The generators mostly write files. Cached queries would only add to their
    // peak memory and to the cost of each write.
    host.release_cache();
    if !queries.is_empty() && !kind.is_ide() {
        instrument::wrap_custom_commands(&mut result, interp.cx().project(), host, bin);
    }
    let native_export_targets = match &compdb_mode {
        CompileDbMode::NativeMultiConfigPublish(targets) => Some(targets),
        CompileDbMode::CompatOrSingleConfig | CompileDbMode::NativeMultiConfigRetire => None,
    };
    let mut native_compdb: Option<common::compile_commands_native::MultiConfigCompileDatabase> =
        None;
    let ide_result: Option<Result<(), GenError>> = match kind {
        #[cfg(any(target_os = "macos", feature = "xcode-cross"))]
        GeneratorKind::Xcode => {
            let generated = wefti_gen_xcode::generate_with_compile_db(
                &result,
                interp.cx().project(),
                host,
                bin,
                native_export_targets,
            );
            match generated {
                Ok(db) => {
                    native_compdb = db;
                    wefti_gen_xcode::populate_guid_cache(&result, interp.cx().project(), host);
                    Some(Ok(()))
                }
                Err(err) => Some(Err(err)),
            }
        }
        #[cfg(any(windows, feature = "vs-cross"))]
        GeneratorKind::VisualStudio(version) => {
            let generated = wefti_gen_vs::generate_with_compile_db(
                version,
                &result,
                interp.cx().project(),
                host,
                bin,
                native_export_targets,
            );
            Some(generated.map(|(names, db)| {
                native_compdb = db;
                record_package_restore(interp.cx().cache(), &names);
            }))
        }
        #[cfg(not(any(target_os = "macos", feature = "xcode-cross")))]
        GeneratorKind::Xcode => {
            return Err(format!("Could not create named generator {}", kind.name()).into());
        }
        #[cfg(not(any(windows, feature = "vs-cross")))]
        GeneratorKind::VisualStudio(_) => {
            return Err(format!("Could not create named generator {}", kind.name()).into());
        }
        GeneratorKind::Ninja
        | GeneratorKind::NinjaMultiConfig
        | GeneratorKind::UnixMakefiles
        | GeneratorKind::NMakeMakefiles => None,
    };
    if let Some(Err(err)) = ide_result {
        return Err(err.to_string().into());
    }
    let write_compat_compdb = matches!(compdb_mode, CompileDbMode::CompatOrSingleConfig);
    let filegen_outputs = write_common(
        interp,
        host,
        observer,
        bin,
        &result,
        kind,
        (write_compat_compdb, phases),
    )
    .map_err(|err| match err {
        GenError::Invalid(message) if message.starts_with(b"\nCMake Error") => {
            host.write_out(
                Stream::Stderr,
                message.strip_prefix(b"\n").unwrap_or(&message),
            );
            Failure::Reported
        }
        error => Failure::Message(error.to_string()),
    })?;
    let generated = match kind {
        GeneratorKind::Ninja => {
            let cache_host = observer.map_or(host, skip::Observer::inner);
            generate_ninja_single(
                &result,
                (host, cache_host),
                bin,
                interp.cx().project(),
                persona,
                phases,
            )
            .map(Some)
        }
        GeneratorKind::NinjaMultiConfig => phases
            .measure(host, ProfilePhase::NinjaRender, || {
                wefti_gen_ninja::generate_multi_config_with_manifest_info(
                    &result,
                    host,
                    bin,
                    interp.cx().project(),
                    native_export_targets,
                )
            })
            .map(|(db, rerun)| {
                native_compdb = db;
                Some(rerun)
            }),
        GeneratorKind::UnixMakefiles => {
            wefti_gen_make::generate_with_model(&result, host, bin, interp.cx().project())
                .map(|()| None)
        }
        GeneratorKind::NMakeMakefiles => {
            wefti_gen_make::generate_nmake_with_model(&result, host, bin, interp.cx().project())
                .map(|()| None)
        }
        GeneratorKind::Xcode | GeneratorKind::VisualStudio(_) => Ok(None),
    };
    match generated {
        Ok(_) if deferred => Ok(FullGenerationResult {
            outcome: Outcome::DeferredError,
            rerun: None,
            rerun_patch: None,
            filegen_outputs: Vec::new(),
            leaf: None,
        }),
        Ok(rerun) => {
            if !queries.is_empty() || interp.cx().var_is_on(b"CTEST_USE_LAUNCHERS") {
                let project_name = interp.cx().var_or_empty(b"CMAKE_PROJECT_NAME");
                write_instrumentation_content(
                    host,
                    bin,
                    interp.cx().project(),
                    &project_name,
                    queries,
                )
                .map_err(|err| err.to_string())?;
            }
            phases
                .measure(host, ProfilePhase::FileApi, || {
                    common::fileapi::write_replies(interp.cx().project(), &result, host, bin)
                })
                .map_err(|err| err.to_string())?;
            match compdb_mode {
                CompileDbMode::CompatOrSingleConfig => {}
                CompileDbMode::NativeMultiConfigPublish(_) => {
                    if let Some(db) = native_compdb {
                        for notice in &db.diagnostics {
                            let warning = Diagnostic {
                                annotations: None,
                                kind: MessageKind::Warning,
                                effect: Effect::None,
                                category: None,
                                policy: None,
                                location: Location::None,
                                body: format!(
                                    "Incomplete compile_commands.json export for target '{}' (configuration '{}'): {}",
                                    notice.target, notice.config, notice.reason
                                )
                                .into(),
                            };
                            host.write_out(
                                Stream::Stderr,
                                &render(&warning, &RenderOptions::default()),
                            );
                        }
                        common::compile_commands_native::publish_with_prior(
                            host,
                            bin,
                            &db,
                            prior_compdb,
                        )
                        .map_err(|err| err.to_string())?;
                    }
                }
                CompileDbMode::NativeMultiConfigRetire => {
                    common::compile_commands_native::retire_with_prior(host, bin, prior_compdb)
                        .map_err(|err| err.to_string())?;
                }
            }
            let leaf = observer
                .filter(|_| kind == GeneratorKind::Ninja)
                .and_then(|observer| {
                    skip::LeafBaseline::record(interp, observer.inner(), bin, &result, persona)
                });
            Ok(FullGenerationResult {
                outcome: Outcome::Complete(None),
                rerun,
                rerun_patch,
                filegen_outputs,
                leaf,
            })
        }
        Err(GenError::Unimplemented(_)) => Ok(FullGenerationResult {
            outcome: Outcome::Unsupported,
            rerun: None,
            rerun_patch: None,
            filegen_outputs: Vec::new(),
            leaf: None,
        }),
        Err(err) => Err(err.to_string().into()),
    }
}

/// Return `true` if the host environment sets `name` to `1`.
fn env_flag(host: &dyn Host, name: &[u8]) -> bool {
    host.env_get(name).is_some_and(|value| value == "1")
}

/// Microseconds from `start` to `end` on the host clock (zero for a clock that goes back).
fn elapsed_micros(start: wefti_host::FileTime, end: wefti_host::FileTime) -> u64 {
    let nanos =
        |time: wefti_host::FileTime| i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos);
    u64::try_from((nanos(end) - nanos(start)) / 1_000).unwrap_or(0)
}

/// Generate a single-configuration Ninja build, with the per-target fragment
/// cache of wave F3.
///
/// Native mode enables the cache by default.
/// `WEFTI_VERIFY_INCREMENTAL_GEN=1` or `WEFTI_VERIFY_INCREMENTAL=1` compares the
/// generated bytes with a full render. `WEFTI_INCREMENTAL_NINJA=0` overrides
/// verification.
/// The compatible persona, `WEFTI_NO_INCREMENTAL=1`, and `WEFTI_ORACLE_MODE=1`
/// disable the cache.
/// `WEFTI_MEASURE_REPLAY=1` writes `CMakeFiles/wefti/f3-result.v1.json`.
/// Without the cache and the measurement, the generator does not compute keys
/// and does not read or write the cache.
///
/// The cache file goes through `cache_host`, the host below the F0 observer: the
/// cache is a hint, not an input of the generated files.
fn generate_ninja_single(
    result: &GenerationResult,
    (host, cache_host): (&dyn Host, &dyn Host),
    bin: &Path,
    model: &ProjectModel,
    persona: crate::persona::Persona,
    phases: PhaseTimer<'_>,
) -> Result<wefti_gen_ninja::RerunManifestInfo, GenError> {
    let profile = |phase, start, end| {
        if let Some(recorder) = phases.0 {
            let phase = match phase {
                wefti_gen_ninja::NinjaPhase::FragmentCache => ProfilePhase::FragmentCache,
                wefti_gen_ninja::NinjaPhase::Render => ProfilePhase::NinjaRender,
            };
            recorder.record_phase(phase, start, end);
        }
    };
    let measure = env_flag(host, b"WEFTI_MEASURE_REPLAY");
    let verify = env_flag(host, b"WEFTI_VERIFY_INCREMENTAL_GEN")
        || env_flag(host, b"WEFTI_VERIFY_INCREMENTAL");
    let setting = host.env_get(b"WEFTI_INCREMENTAL_NINJA");
    let opted_out = setting.as_ref().is_some_and(|value| value == "0");
    let excluded = if persona != crate::persona::Persona::Native {
        Some("persona")
    } else if opted_out {
        Some("not-enabled")
    } else if env_flag(host, b"WEFTI_NO_INCREMENTAL") {
        Some("disabled")
    } else if env_flag(host, b"WEFTI_ORACLE_MODE") {
        Some("oracle-mode")
    } else {
        None
    };
    let opt_in = excluded.is_none();
    if !opt_in && !measure {
        if phases.0.is_some() {
            return wefti_gen_ninja::generate_single_config_profiled(
                result, host, bin, model, None, &profile,
            )
            .map(|(_, rerun)| rerun);
        }
        return wefti_gen_ninja::generate_single_config_with_manifest_info(
            result, host, bin, model,
        );
    }
    let start = host.now();
    let keys = match excluded {
        Some(reason) => Err(reason),
        None => phases.measure(host, ProfilePhase::FragmentCache, || {
            wefti_resolve::incremental::compute_keys(model, result)
                .map_err(wefti_resolve::incremental::Fallback::as_str)
        }),
    };
    let keyed = host.now();
    let input = match &keys {
        Ok(keys) => wefti_gen_ninja::IncrementalInput::Enabled(keys),
        Err(reason) => wefti_gen_ninja::IncrementalInput::Disabled(reason),
    };
    let options = wefti_gen_ninja::IncrementalOptions {
        input,
        verify,
        cache_host: Some(cache_host),
    };
    let (report, rerun) = if phases.0.is_some() {
        wefti_gen_ninja::generate_single_config_profiled(
            result,
            host,
            bin,
            model,
            Some(options),
            &profile,
        )
    } else {
        wefti_gen_ninja::generate_single_config_incremental_with_manifest_info(
            result, host, bin, model, options,
        )
    }?;
    if measure {
        let done = host.now();
        let fallback = report
            .fallback
            .map_or_else(|| "null".to_owned(), |reason| format!("\"{reason}\""));
        let json = format!(
            "{{\"version\":1,\"f3_targets_total\":{},\"f3_targets_reused\":{},\
             \"f3_targets_rebuilt\":{},\"f3_steps_total\":{},\"f3_steps_reused\":{},\
             \"f3_fallback_reason\":{fallback},\"f3_verified\":{},\"f3_cache_written\":{},\
             \"f3_key_us\":{},\"f3_generate_us\":{}}}\n",
            report.targets_total,
            report.targets_reused,
            report.targets_rebuilt,
            report.steps_total,
            report.steps_reused,
            report.verified,
            report.cache_written,
            elapsed_micros(start, keyed),
            elapsed_micros(keyed, done),
        );
        let dir = bin.join("CMakeFiles").join("wefti");
        // The measurement is only a report, so a write error does not fail the generation.
        if host.create_dir_all(&dir).is_ok() {
            let _ = host.write(
                &dir.join("f3-result.v1.json"),
                json.as_bytes(),
                wefti_host::WriteMode::TruncateRegular,
            );
        }
    }
    Ok(rerun)
}

/// Store `<project>_REQUIRES_VS_PACKAGE_RESTORE` for the projects that need a
/// NuGet restore, as `cmVisualStudio10TargetGenerator::UpdateCache` does.
/// CMake only sets these entries. It does not remove an entry when the
/// package references go away.
#[cfg(any(windows, feature = "vs-cross"))]
fn record_package_restore(cache: &mut wefti_model::Cache, names: &[String]) {
    for name in names {
        let key = format!("{name}{}", wefti_gen_vs::build::RESTORE_SUFFIX);
        crate::cache::insert(
            cache,
            key.as_bytes(),
            "ON".into(),
            Some(wefti_model::CacheType::Static),
        );
        if let Some(entry) = cache.get_mut(key.as_bytes()) {
            entry.help = "Value Computed by CMake".into();
        }
    }
}

fn configure_rules(interp: &mut Interp) -> Result<(), Failure> {
    struct RuleCall {
        set: FileSetId,
        dir: wefti_model::DirId,
        name: BString,
        target: BString,
        file_set: BString,
        output_set: BString,
        files: Vec<BString>,
        file_set_configurators: Vec<BString>,
        source_configurators: Vec<BString>,
    }
    let calls = {
        let mut cx = interp.cx();
        let model: &ProjectModel = cx.project();
        model
            .targets()
            .flat_map(|(_, target)| {
                target.file_sets.iter().filter_map(move |&id| {
                    let set = model.file_set(id)?;
                    let name = set.props.get(b"_WEFTI_RULE")?;
                    let dir = model.file_set_rule_dir(id).unwrap_or(target.dir);
                    let rule = model.custom_rule(dir, name)?;
                    let list = |key: &[u8]| {
                        rule.get(key)
                            .map_or_else(Vec::new, |value| split(value, Empty::Drop))
                    };
                    let file_set_configurators = list(b"FILE_SET_CONFIGURATORS");
                    let source_configurators = list(b"SOURCE_CONFIGURATORS");
                    if file_set_configurators.is_empty() && source_configurators.is_empty() {
                        return None;
                    }
                    let output_set = list(b"OUTPUT_FILE_SET")
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                    use wefti_base::ByteSlice;
                    let output_set = output_set
                        .replace(b"<RULE>", name)
                        .replace(b"<TARGET>", &target.name)
                        .replace(b"<FILE_SET>", &set.name)
                        .into();
                    Some(RuleCall {
                        set: id,
                        dir,
                        name: name.clone(),
                        target: target.name.clone(),
                        file_set: set.name.clone(),
                        output_set,
                        files: set.files.iter().map(|file| file.value.clone()).collect(),
                        file_set_configurators,
                        source_configurators,
                    })
                })
            })
            .collect::<Vec<_>>()
    };
    let mut failed = false;
    for call in calls {
        let mut cx = interp.cx();
        let mut invoke = |commands: &[BString], source: Option<&BString>| {
            let mut args = vec![
                call.name.clone(),
                call.target.clone(),
                call.file_set.clone(),
                call.output_set.clone(),
            ];
            args.extend(source.cloned());
            let variable = b"_CMAKE_RULE_PATTERNS";
            args.push(variable.as_slice().into());
            let args = args
                .into_iter()
                .map(|text| wefti_syntax::Argument {
                    kind: wefti_syntax::ArgKind::Bracket,
                    text,
                    line: 0,
                    span: 0..0,
                })
                .collect::<Vec<_>>();
            cx.with_directory_scope(call.dir, |cx| {
                cx.set_var(variable, BString::default());
                cx.global().props.set(
                    b"\0WEFTI_IN_RULE_CONFIGURATOR".as_slice().into(),
                    "1".into(),
                );
                for command in commands {
                    let result = cx
                        .expand_raw_args(&args)
                        .and_then(|args| cx.call_command_in_current_frame(command, args));
                    if result.is_err() {
                        failed = true;
                        cx.issue(
                            MessageKind::Error,
                            Effect::SetError,
                            None,
                            format!(
                                "Erroneous execution of the CONFIGURATOR \"{}\", from the RULE \"{}\", for the FILE_SET \"{}\" of TARGET \"{}\".",
                                BString::from(command.as_slice()),
                                call.name,
                                call.file_set,
                                call.target,
                            )
                            .into(),
                        );
                    }
                }
                cx.global().props.unset(b"\0WEFTI_IN_RULE_CONFIGURATOR");
                cx.var_or_empty(variable)
            })
        };
        let file_set = invoke(&call.file_set_configurators, None);
        let sources = call
            .files
            .iter()
            .filter(|_| !call.source_configurators.is_empty())
            .map(|file| (file, invoke(&call.source_configurators, Some(file))))
            .collect::<Vec<_>>();
        if let Some(set) = cx.project().file_set_mut(call.set) {
            if !file_set.is_empty() {
                set.props
                    .set("_WEFTI_RULE_FILE_SET_PATTERNS".into(), file_set);
            }
            for (source, value) in sources {
                if !value.is_empty() {
                    set.props.set(
                        [b"_WEFTI_RULE_PATTERNS_".as_slice(), source]
                            .concat()
                            .into(),
                        value,
                    );
                }
            }
        }
    }
    if failed || interp.cx().diag_engine().error_occurred() {
        return Err(Failure::Reported);
    }
    Ok(())
}

fn write_instrumentation_content(
    host: &dyn Host,
    bin: &Path,
    model: &ProjectModel,
    project_name: &[u8],
    queries: &[Query],
) -> Result<(), InstrumentError> {
    let entries = model
        .global
        .instrumentation
        .iter()
        .flat_map(|request| &request.custom_content)
        .filter_map(|entry| {
            Some(CustomContent {
                name: entry.name.clone(),
                ty: CustomContentType::from_name(&entry.ty)?,
                content: entry.content.clone(),
            })
        })
        .collect::<Vec<_>>();
    let targets = model
        .targets()
        .filter(|(_, target)| target.origin == TargetOrigin::Normal)
        .map(|(_, target)| ContentTarget {
            name: target.name.clone(),
            kind: target.kind.as_str().into(),
            labels: target
                .props
                .get(b"LABELS")
                .into_iter()
                .chain(model.dir(target.dir).props.get(b"LABELS"))
                .chain(model.definition(target.dir, b"CMAKE_DIRECTORY_LABELS"))
                .flat_map(|value| split(value, Empty::Drop))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
        })
        .collect::<Vec<_>>();
    let include_static = queries.iter().any(|query| {
        query
            .options
            .contains(&InstrumentOption::StaticSystemInformation)
    });
    snippet::write_content(host, bin, project_name, &entries, &targets, include_static)?;
    Ok(())
}

fn write_common(
    interp: &mut Interp,
    host: &dyn Host,
    observer: Option<&skip::Observer<'_>>,
    bin: &Path,
    result: &GenerationResult,
    generator: GeneratorKind,
    (write_compat_compdb, phases): (bool, PhaseTimer<'_>),
) -> Result<Vec<(usize, std::path::PathBuf)>, GenError> {
    let binary_dir = path::from_native_cmake(bin);
    let prefix = interp.cx().var(b"CMAKE_INSTALL_PREFIX");
    let prefix = prefix
        .as_ref()
        .map_or(b"/usr/local".as_slice(), |value| value.as_slice());
    let staging = interp.cx().var(b"CMAKE_STAGING_PREFIX");
    let install_prefix = staging.as_ref().map_or(prefix, |value| value.as_slice());
    let configuration = interp.cx().var_or_empty(b"CMAKE_BUILD_TYPE");
    let configuration = if configuration.is_empty()
        && interp
            .cx()
            .project()
            .generator
            .is_some_and(|kind| kind.multi_config())
    {
        [
            b"Release".as_slice(),
            b"MinSizeRel",
            b"RelWithDebInfo",
            b"Debug",
        ]
        .iter()
        .find_map(|name| result.configs.iter().find(|config| config.matches(name)))
        .or_else(|| result.configs.first())
        .map_or(configuration.as_slice(), |config| config.0.as_slice())
    } else {
        configuration.as_slice()
    };
    let supplementary =
        common::write_supplementary_outputs(interp.cx().project(), result, host, bin)?;
    let (mut manifest, export_files) = write_exports(result, bin, prefix, host)?;
    manifest.actions.extend(supplementary.actions);
    if interp.cx().var_is_on(b"CMAKE_SKIP_INSTALL_RULES") {
        let has_install_rules = !manifest.actions.is_empty()
            || !interp.cx().project().installs.is_empty()
            || !interp.cx().project().runtime_dependency_installs.is_empty();
        if has_install_rules {
            let warning = Diagnostic { annotations: None,
                kind: MessageKind::Warning,
                effect: Effect::None,
                category: None,
                policy: None,
                location: Location::FileLine {
                    file: Arc::from(b"CMakeLists.txt".as_slice()),
                    line: 0,
                },
                body: "CMAKE_SKIP_INSTALL_RULES was enabled even though installation rules have been specified".into(),
            };
            host.write_out(Stream::Stderr, &render(&warning, &RenderOptions::default()));
        }
    }
    let options = common::install_script::InstallScriptOptions {
        prefix: install_prefix,
        configuration,
        shared_libraries_without_execute: interp.cx().var_is_on(b"CMAKE_INSTALL_SO_NO_EXE"),
        cross_compiling: interp.cx().var_is_on(b"CMAKE_CROSSCOMPILING"),
        export_files: &export_files,
        ..Default::default()
    };
    phases.measure(host, ProfilePhase::InstallScripts, || {
        install_index::write(host, bin, interp.cx().project(), &manifest, options)
    })?;
    let cmake_files = bin.join("CMakeFiles");
    let log_path = cmake_files.join("CMakeConfigureLog.yaml");
    if host.metadata(&log_path, wefti_host::Follow::Yes).is_err() {
        let content = common::configure_log::render(&result.metadata)?;
        host.create_dir_all(&cmake_files)
            .map_err(|err| GenError::Write {
                path: wefti_base::path_lex::cmake_style(&path::from_native(&cmake_files)),
                message: err.to_string().into(),
            })?;
        common::write_if_changed(host, &log_path, &content)?;
    }

    if write_compat_compdb {
        let export_commands = export_compile_commands_targets(interp.cx().project());
        if result
            .targets
            .iter()
            .any(|target| export_commands.contains(&target.id) && !target.compile_units.is_empty())
            && !generator.is_ide()
            && let Some(graph) = result.graphs.first()
        {
            common::compile_commands::write_selected(
                host,
                &bin.join("compile_commands.json"),
                result,
                graph,
                &binary_dir,
                generator,
                Some(&export_commands),
            )?;
        }
    }
    let root_testing = interp.cx().var_is_on(b"CMAKE_TESTING_ENABLED");
    {
        let mut cx = interp.cx();
        let model = cx.project();
        for (id, dir) in model.dirs() {
            let testing_enabled = model
                .definition(id, b"CMAKE_TESTING_ENABLED")
                .is_some_and(|value| wefti_base::truth::is_on(value))
                || (dir.vars.is_empty() && root_testing)
                || dir
                    .props
                    .get(b"CMAKE_TESTING_ENABLED")
                    .is_some_and(|value| wefti_base::truth::is_on(value));
            if !testing_enabled {
                continue;
            }
            let test_file = path::to_native(&dir.binary_dir).join("CTestTestfile.cmake");
            write(
                host,
                &test_file,
                common::ctest_file::render_resolved_with_host(model, id, result, host),
            )?;
        }
    }
    file_generate::write(interp.cx().project(), result, host, observer)
}

fn write_exports(
    result: &GenerationResult,
    bin: &Path,
    prefix: &[u8],
    host: &dyn Host,
) -> Result<(InstallManifest, Vec<BString>), GenError> {
    let mut destinations = vec![None; result.exports.len()];
    for action in &result.install.actions {
        if let InstallActionKind::Export { plan } = action.kind {
            *destinations
                .get_mut(plan)
                .ok_or(GenError::MissingExport(plan))? = Some(action.destination.as_slice());
        }
    }
    let mut staged = Vec::with_capacity(result.exports.len());
    for (index, (plan, destination)) in result.exports.iter().zip(destinations).enumerate() {
        let files = if plan.install {
            let destination = destination.ok_or(GenError::MissingExport(index))?;
            if plan.file.iter().any(|byte| matches!(byte, b'/' | b'\\')) {
                return Err(GenError::Write {
                    path: plan.file.clone(),
                    message: "Specify an install export file name without a directory.".into(),
                });
            }
            common::export::write_export_plan_with_prefix(
                plan,
                &bin.join("CMakeFiles/Export").join(index.to_string()),
                Some(destination),
                Some(prefix),
                host,
            )?
        } else {
            if !plan.file.is_empty() {
                common::export::write_export_plan(plan, bin, None, host)?;
            }
            Vec::new()
        };
        staged.push(files);
    }

    let mut manifest = InstallManifest::default();
    let mut export_files = staged
        .iter()
        .map(|files| {
            files
                .first()
                .map_or_else(BString::default, |file| path::from_native_cmake(file))
        })
        .collect::<Vec<_>>();
    let mut offsets = Vec::with_capacity(result.install.actions.len() + 1);
    for action in &result.install.actions {
        offsets.push(manifest.actions.len());
        manifest.actions.push(action.clone());
        if let InstallActionKind::Export { plan } = action.kind {
            let (main, configurations) = staged
                .get(plan)
                .and_then(|files| files.split_first())
                .ok_or(GenError::MissingExport(plan))?;
            // The script writer accepts one file per export action.
            let main = path::from_native_cmake(main);
            let filename = Lexical::new(&main).filename();
            let stem = filename.strip_suffix(b".cmake").unwrap_or(filename);
            let filename_prefix = [stem, b"-"].concat();
            for file in configurations {
                let file = path::from_native_cmake(file);
                let config = Lexical::new(&file)
                    .filename()
                    .strip_prefix(filename_prefix.as_slice())
                    .and_then(|name| name.strip_suffix(b".cmake"))
                    .unwrap_or_default();
                let mut action = action.clone();
                if result.configs.len() > 1 {
                    action.configurations = vec![config.into()];
                }
                let plan = export_files.len();
                export_files.push(file);
                action.kind = InstallActionKind::Export { plan };
                manifest.actions.push(action);
            }
        }
    }
    offsets.push(manifest.actions.len());
    manifest.directories = result.install.directories.clone();
    for entry in manifest.directories.values_mut().flatten() {
        if let wefti_resolve::InstallEntry::Actions(range) = entry {
            let Some((&start, &end)) = offsets.get(range.start).zip(offsets.get(range.end)) else {
                return Err(GenError::Invalid(
                    "Invalid range of install actions.".into(),
                ));
            };
            *range = start..end;
        }
    }
    Ok((manifest, export_files))
}

fn write(host: &dyn Host, path: &Path, content: Result<BString, GenError>) -> Result<(), GenError> {
    common::write_if_changed(host, path, &content?)
}

#[cfg(test)]
mod tests {
    use wefti_host::{Follow, HostError, ProcessResult, ReadRange, RunOutput, Stream};

    use super::*;

    #[test]
    fn file_generate_reads_the_current_directory_interface_includes()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = crate::driver_tests::project_host();
        host.seed_file(
            Path::new("/work/CMakeLists.txt"),
            br#"cmake_minimum_required(VERSION 4.5)
project(example LANGUAGES NONE)
set(CMAKE_INCLUDE_CURRENT_DIR_IN_INTERFACE ON)
add_library(lib INTERFACE)
file(GENERATE OUTPUT includes.txt CONTENT "$<TARGET_PROPERTY:lib,INTERFACE_INCLUDE_DIRECTORIES>")
"#,
        )?;
        let argv = ["cmake", "-S", ".", "-B", "out", "-G", "Ninja"].map(BString::from);
        assert_eq!(
            crate::run(&argv, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        assert_eq!(
            host.read(
                Path::new("/work/out/includes.txt"),
                ReadRange::All { limit: 1024 }
            )?,
            b"/work/out;/work"
        );
        Ok(())
    }

    #[test]
    fn compile_commands_export_only_the_selected_targets() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::driver_tests::fixture_path;

        let compiler = fixture_path!("/tools/cc");
        let project = format!(
            "cmake_minimum_required(VERSION 4.5)\nset(CMAKE_C_COMPILER {compiler})\nproject(example LANGUAGES C)\nadd_executable(a a.c)\nadd_executable(b b.c)\n"
        );
        /// Extra listfile code, configure arguments, and the exported sources.
        type Case<'a> = (&'a str, &'a [&'a str], Option<&'a [&'a str]>);
        let source_dir = Path::new(fixture_path!("/work"));
        let cases: [Case<'_>; 4] = [
            (
                "",
                &["-DCMAKE_EXPORT_COMPILE_COMMANDS=ON"],
                Some(&["a.c", "b.c"]),
            ),
            (
                "set_property(TARGET b PROPERTY EXPORT_COMPILE_COMMANDS OFF)\n",
                &["-DCMAKE_EXPORT_COMPILE_COMMANDS=ON"],
                Some(&["a.c"]),
            ),
            (
                "set_property(TARGET a PROPERTY EXPORT_COMPILE_COMMANDS ON)\n",
                &[],
                Some(&["a.c"]),
            ),
            ("", &["-DCMAKE_EXPORT_COMPILE_COMMANDS=OFF"], None),
        ];
        for (extra, args, expected) in cases {
            let host = skip::tests::c_host(&format!("{project}{extra}"))?;
            for source in ["a.c", "b.c"] {
                host.seed_file(&source_dir.join(source), b"int main(void) { return 0; }\n")?;
            }
            let argv: Vec<BString> = ["wefti", "-S", ".", "-B", "out", "-G", "Ninja"]
                .iter()
                .chain(args)
                .map(|arg| BString::from(*arg))
                .collect();
            assert_eq!(
                crate::run(&argv, host.clone()),
                0,
                "{}",
                host.stream_bytes(Stream::Stderr)
            );
            let database = host
                .read(
                    Path::new(fixture_path!("/work/out/compile_commands.json")),
                    ReadRange::All { limit: 1 << 20 },
                )
                .ok();
            let Some(expected) = expected else {
                assert_eq!(database, None, "{extra}{args:?}");
                continue;
            };
            let database = database.ok_or("no compile_commands.json")?;
            let entries = wefti_json::parse(&database, &wefti_json::ReadOptions::default())?;
            let mut sources = entries
                .as_array()
                .ok_or("expected a compile command array")?
                .iter()
                .map(|entry| {
                    entry
                        .get("file")
                        .and_then(wefti_json::Value::as_str)
                        .map(Path::new)
                        .ok_or("missing source file")
                })
                .collect::<Result<Vec<_>, _>>()?;
            sources.sort_unstable();
            let expected: Vec<_> = expected.iter().map(|file| source_dir.join(file)).collect();
            assert_eq!(sources, expected, "{extra}{args:?}");
        }
        Ok(())
    }

    #[test]
    fn compile_db_selection_covers_only_the_compatible_ninja_writer() {
        use wefti_resolve::CompileDbSelection;
        let model = ProjectModel::default();
        assert_eq!(
            compile_db_selection(
                &model,
                GeneratorKind::Ninja,
                &CompileDbMode::CompatOrSingleConfig
            ),
            CompileDbSelection::None
        );
        for (kind, mode) in [
            (
                GeneratorKind::UnixMakefiles,
                CompileDbMode::CompatOrSingleConfig,
            ),
            (
                GeneratorKind::NinjaMultiConfig,
                CompileDbMode::NativeMultiConfigRetire,
            ),
            (
                GeneratorKind::NinjaMultiConfig,
                CompileDbMode::NativeMultiConfigPublish(Default::default()),
            ),
        ] {
            assert_eq!(
                compile_db_selection(&model, kind, &mode),
                CompileDbSelection::None
            );
        }
    }

    #[test]
    fn configure_and_build_collect_instrumentation() -> Result<(), Box<dyn std::error::Error>> {
        let host = crate::driver_tests::project_host();
        for (module, content) in [
            (
                "CMakeDetermineCCompiler.cmake",
                "file(WRITE \"${CMAKE_PLATFORM_INFO_DIR}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER_LOADED 1)\\n\")\n",
            ),
            ("CMakeCInformation.cmake", ""),
            ("CMakeTestCCompiler.cmake", ""),
        ] {
            host.seed_file(
                &Path::new("/usr/local/share/cmake-4.5/Modules").join(module),
                content.as_bytes(),
            )?;
        }
        host.seed_file(Path::new("/tools/cc"), b"")?;
        let source = Path::new("/work/CMakeLists.txt");
        let bin = Path::new("/work/out");
        let api = bin.join(".cmake/instrumentation/v1");
        let data = api.join("data");
        let project = br#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
project(example LANGUAGES C)
add_executable(app main.c)
"#;
        host.seed_file(source, project)?;
        host.seed_file(Path::new("/work/main.c"), b"int main(void) { return 0; }\n")?;

        let invoke = |args: &[&str]| {
            let argv: Vec<_> = args.iter().copied().map(BString::from).collect();
            assert_eq!(
                crate::run(&argv, host.clone()),
                0,
                "{}",
                host.stream_bytes(Stream::Stderr)
            );
        };
        let configure = || {
            invoke(&[
                "cmake",
                "-S",
                ".",
                "-B",
                "out",
                "-G",
                "Ninja",
                "-DCMAKE_MAKE_PROGRAM=ninja",
                "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
            ]);
        };
        let read = |name: &str| {
            host.read(&bin.join(name), ReadRange::All { limit: 65536 })
                .map(BString::from)
        };
        configure();
        let manifest = read("build.ninja")?;
        let commands = read("compile_commands.json")?;
        assert!(!manifest.to_string().contains("--instrument"));
        assert!(!commands.to_string().contains("--instrument"));
        assert!(host.metadata(&api, Follow::Yes).is_err());

        let mut instrumented = project.to_vec();
        instrumented.extend_from_slice(
            br#"
cmake_instrumentation(API_VERSION 1 DATA_VERSION 1.2
  HOOKS postGenerate preCMakeBuild postCMakeBuild postCMakeInstall
  CALLBACK record)
"#,
        );
        host.seed_file(source, &instrumented)?;
        let callback_dir = data.clone();
        host.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Missing command."))?;
            if command.program == "record" {
                let argument = command
                    .args
                    .first()
                    .ok_or_else(|| HostError::unsupported("Missing index argument."))?;
                let index = path::to_native(argument);
                assert!(index.starts_with(callback_dir.join("index")));
                assert!(
                    host.metadata(Path::new("/work/out/CMakeCache.txt"), Follow::Yes)
                        .is_ok()
                );
                let index = host.read(&index, ReadRange::All { limit: 65536 })?;
                let index = wefti_json::parse(&index, &wefti_json::ReadOptions::default())
                    .map_err(|error| HostError::unsupported(error.to_string()))?;
                let wefti_json::Value::Object(fields) = index else {
                    panic!("Expected an index object.");
                };
                let Some(wefti_json::Value::String(hook)) = fields.get(b"hook".as_slice()) else {
                    panic!("Expected the hook name.");
                };
                let Some(wefti_json::Value::Array(snippets)) = fields.get(b"snippets".as_slice())
                else {
                    panic!("Expected a list of snippet files.");
                };
                let roles: Vec<_> = snippets
                    .iter()
                    .map(|snippet| {
                        let wefti_json::Value::String(name) = snippet else {
                            panic!("Expected a snippet file name.");
                        };
                        assert!(
                            host.metadata(&callback_dir.join(path::to_native(name)), Follow::Yes)
                                .is_ok()
                        );
                        name.split(|byte| *byte == b'-').next().unwrap_or_default()
                    })
                    .collect();
                let expected: &[&[u8]] = match hook.as_slice() {
                    b"postGenerate" => &[b"configure", b"generate"],
                    b"preCMakeBuild" => &[],
                    b"postCMakeBuild" => &[b"cmakeBuild"],
                    b"postCMakeInstall" => &[b"cmakeInstall"],
                    _ => panic!("Unexpected hook {hook}."),
                };
                assert_eq!(roles, expected);
                host.write_out(Stream::Stdout, hook);
            } else {
                assert_eq!(command.program, "ninja");
                if command.args.as_slice() == [BString::from("--version")] {
                    return Ok(RunOutput {
                        stdout: b"1.12.1\n".to_vec(),
                        results: vec![ProcessResult::Exited(0)],
                        ..RunOutput::default()
                    });
                }
                if command.args.iter().any(|arg| arg == "interrupted") {
                    return Ok(RunOutput {
                        results: vec![ProcessResult::Signaled(2)],
                        ..RunOutput::default()
                    });
                }
            }
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        configure();
        let rules = read("CMakeFiles/rules.ninja")?
            .to_string()
            .replace("$ ", " ");
        let wrapped = read("build.ninja")?.to_string().replace("$ ", " ");
        assert!(rules.contains("--instrument $COMMAND"));
        assert!(
            wrapped.contains("COMPILE_INSTRUMENTED")
                || wrapped.contains("COMPILE_DEPFILE_INSTRUMENTED")
        );
        assert!(wrapped.contains("--command-type compile"));
        assert!(wrapped.contains("--instrument --command-type link"));
        assert!(
            host.read_dir(&api.join("query/generated"))?
                .iter()
                .any(|entry| entry.name.starts_with(b"query-"))
        );
        assert!(
            host.read_dir(&data.join("content"))?
                .iter()
                .any(|entry| entry.name.starts_with(b"cmake-"))
        );
        invoke(&["cmake", "--build", "out"]);
        invoke(&["cmake", "--install", "out"]);
        let stdout = host.stream_bytes(Stream::Stdout).to_string();
        for hook in [
            "postGenerate",
            "preCMakeBuild",
            "postCMakeBuild",
            "postCMakeInstall",
        ] {
            assert!(stdout.contains(hook));
        }

        assert!(stdout.contains("postGenerate-- Build files have been written to: /work/out\n"));

        let interrupted = ["cmake", "--build", "out", "--target", "interrupted"].map(BString::from);
        assert_eq!(crate::run(&interrupted, host.clone()), 130);
        let after_interrupt = host.stream_bytes(Stream::Stdout).to_string();
        assert_eq!(after_interrupt.strip_prefix(&stdout), Some("preCMakeBuild"));
        let snippet = host
            .read_dir(&data)?
            .into_iter()
            .find(|entry| entry.name.starts_with(b"cmakeBuild-"))
            .ok_or("Missing build snippet.")?;
        let snippet = host.read(
            &data.join(path::to_native(&snippet.name)),
            ReadRange::All { limit: 65536 },
        )?;
        let snippet = wefti_json::parse(&snippet, &wefti_json::ReadOptions::default())?;
        let wefti_json::Value::Object(fields) = snippet else {
            panic!("Expected a snippet object.");
        };
        assert_eq!(
            fields.get(b"result".as_slice()),
            Some(&wefti_json::Value::Null)
        );
        assert_eq!(
            fields.get(b"interruptSignal".as_slice()),
            Some(&wefti_json::Value::Int(2))
        );

        host.seed_file(source, project)?;
        configure();
        assert_eq!(read("build.ninja")?, manifest);
        assert_eq!(read("compile_commands.json")?, commands);
        assert!(
            host.metadata(&api.join("query/generated"), Follow::Yes)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn write_common_failure_preserves_existing_build_ninja_sentinel()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = crate::driver_tests::project_host();
        let sentinel = b"# SENTINEL build.ninja MUST SURVIVE\n";
        host.seed_file(Path::new("/work/out/build.ninja"), sentinel)?;
        host.seed_file(
            Path::new("/work/CMakeLists.txt"),
            br#"cmake_minimum_required(VERSION 4.5)
project(example LANGUAGES NONE)
file(GENERATE OUTPUT conflict.txt CONTENT "first")
file(GENERATE OUTPUT conflict.txt CONTENT "second")
"#,
        )?;
        let argv = ["cmake", "-S", ".", "-B", "out", "-G", "Ninja"].map(BString::from);
        assert_ne!(crate::run(&argv, host.clone()), 0);
        assert_eq!(
            host.read(
                Path::new("/work/out/build.ninja"),
                ReadRange::All { limit: 1024 }
            )?,
            sentinel
        );
        Ok(())
    }

    fn seed_c_toolchain_host() -> Result<Arc<wefti_host::PureHost>, Box<dyn std::error::Error>> {
        let host = crate::driver_tests::project_host();
        for (module, content) in [
            (
                "CMakeDetermineCCompiler.cmake",
                concat!(
                    "file(WRITE \"${CMAKE_PLATFORM_INFO_DIR}/CMakeCCompiler.cmake\" \"",
                    "set(CMAKE_C_COMPILER /tools/cc)\\n",
                    "set(CMAKE_C_COMPILER_ID Clang)\\n",
                    "set(CMAKE_C_COMPILER_LOADED 1)\\n",
                    "set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\\n",
                    "set(CMAKE_C_OUTPUT_EXTENSION .o)\\n",
                    "\")\n",
                ),
            ),
            (
                "CMakeCInformation.cmake",
                concat!(
                    "set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <INCLUDES> <FLAGS> -o <OBJECT> -c <SOURCE>\")\n",
                    "set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> <OBJECTS> -o <TARGET>\")\n",
                ),
            ),
            ("CMakeTestCCompiler.cmake", ""),
        ] {
            host.seed_file(
                &Path::new("/usr/local/share/cmake-4.5/Modules").join(module),
                content.as_bytes(),
            )?;
        }
        host.seed_file(Path::new("/tools/cc"), b"")?;
        host.set_command_handler(|_, request, _| {
            let Some(command) = request.pipeline.first() else {
                return Err(HostError::unsupported("Missing command."));
            };
            if command.args.as_slice() == [BString::from("--version")] {
                return Ok(RunOutput {
                    stdout: b"1.12.1\n".to_vec(),
                    results: vec![ProcessResult::Exited(0)],
                    ..RunOutput::default()
                });
            }
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        Ok(host)
    }

    #[test]
    fn native_ninja_multi_config_compile_commands_lifecycle()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = seed_c_toolchain_host()?;
        let source = Path::new("/work/CMakeLists.txt");
        let bin = Path::new("/work/out");
        let project = br#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
project(multi LANGUAGES C)
add_executable(app "sub dir/main.c")
target_compile_definitions(app PRIVATE $<$<CONFIG:Debug>:MODE_DBG> $<$<CONFIG:Release>:MODE_REL>)
set_source_files_properties("sub dir/main.c" PROPERTIES COMPILE_DEFINITIONS PER_FILE_DEF=1)
add_executable(muted muted.c)
set_target_properties(muted PROPERTIES EXPORT_COMPILE_COMMANDS OFF)
"#;
        host.seed_file(source, project)?;
        host.seed_file(
            Path::new("/work/sub dir/main.c"),
            b"int main(void) { return 0; }\n",
        )?;
        host.seed_file(
            Path::new("/work/muted.c"),
            b"int main(void) { return 0; }\n",
        )?;

        let run_ok = |args: &[&str]| {
            let argv: Vec<_> = args.iter().copied().map(BString::from).collect();
            assert_eq!(
                crate::run(&argv, host.clone()),
                0,
                "stderr={}",
                host.stream_bytes(Stream::Stderr)
            );
        };
        let read_str = |name: &str| -> Result<String, Box<dyn std::error::Error>> {
            let bytes = host.read(&bin.join(name), ReadRange::All { limit: 256 * 1024 })?;
            Ok(String::from_utf8(bytes)?)
        };

        // 1. Native --export-compile-commands with CMAKE_DEFAULT_BUILD_TYPE=Release.
        run_ok(&[
            "wefti",
            "--export-compile-commands",
            "-S",
            ".",
            "-B",
            "out",
            "-G",
            "Ninja Multi-Config",
            "-DCMAKE_MAKE_PROGRAM=ninja",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
            "-DCMAKE_DEFAULT_BUILD_TYPE=Release",
        ]);
        let dbg = read_str("compile_commands_Debug.json")?;
        let rel = read_str("compile_commands_Release.json")?;
        let root = read_str("compile_commands.json")?;
        assert_eq!(root, rel, "root must match selected default config Release");
        assert!(
            dbg.contains("MODE_DBG") && !dbg.contains("MODE_REL"),
            "{dbg}"
        );
        assert!(
            rel.contains("MODE_REL") && !rel.contains("MODE_DBG"),
            "{rel}"
        );
        assert!(dbg.contains("PER_FILE_DEF=1"), "{dbg}");
        assert!(dbg.contains("sub dir/main.c"), "{dbg}");
        assert!(dbg.contains("\"arguments\""), "{dbg}");
        assert!(
            !dbg.contains("muted.c"),
            "explicit OFF target must be omitted: {dbg}"
        );
        assert!(
            !rel.contains("muted.c"),
            "explicit OFF target must be omitted: {rel}"
        );

        // 2. Switch default config to Debug -> root updates to Debug bytes.
        run_ok(&[
            "wefti",
            "-S",
            ".",
            "-B",
            "out",
            "-DCMAKE_DEFAULT_BUILD_TYPE=Debug",
        ]);
        let root_dbg = read_str("compile_commands.json")?;
        let dbg2 = read_str("compile_commands_Debug.json")?;
        assert_eq!(root_dbg, dbg2, "root must switch to Debug");

        // 3. Remove Release config -> unmodified owned compile_commands_Release.json is retired.
        run_ok(&[
            "wefti",
            "-S",
            ".",
            "-B",
            "out",
            "-DCMAKE_CONFIGURATION_TYPES=Debug",
        ]);
        assert!(
            host.metadata(&bin.join("compile_commands_Release.json"), Follow::No)
                .is_err(),
            "removed unmodified config file should be retired"
        );
        assert!(
            host.metadata(&bin.join("compile_commands_Debug.json"), Follow::No)
                .is_ok()
        );

        // 4. Generation failure preserves prior published compile_commands files.
        let mut failing = project.to_vec();
        failing.extend_from_slice(
            b"\nfile(GENERATE OUTPUT conflict.txt CONTENT \"a\")\nfile(GENERATE OUTPUT conflict.txt CONTENT \"b\")\n",
        );
        host.seed_file(source, &failing)?;
        let fail_argv = ["wefti", "-S", ".", "-B", "out"].map(BString::from);
        assert_ne!(crate::run(&fail_argv, host.clone()), 0);
        assert_eq!(read_str("compile_commands.json")?, root_dbg);

        // Restore valid CMakeLists.txt, then explicitly disable export -> retires owned files.
        host.seed_file(source, project)?;
        run_ok(&[
            "wefti",
            "-S",
            ".",
            "-B",
            "out",
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=OFF",
        ]);
        assert!(
            host.metadata(&bin.join("compile_commands.json"), Follow::No)
                .is_err()
        );
        assert!(
            host.metadata(&bin.join("compile_commands_Debug.json"), Follow::No)
                .is_err()
        );

        // 5. Compat reconfigure with Debug;Release writes aggregate root compile_commands.json.
        run_ok(&[
            "cmake",
            "-S",
            ".",
            "-B",
            "out",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
        ]);
        let compat_root = read_str("compile_commands.json")?;
        assert!(
            compat_root.contains("MODE_DBG") && compat_root.contains("MODE_REL"),
            "compat Ninja Multi-Config must keep aggregate compile_commands.json: {compat_root}"
        );
        assert!(
            host.metadata(&bin.join("compile_commands_Debug.json"), Follow::No)
                .is_err(),
            "compat mode must not emit native per-config files"
        );
        Ok(())
    }

    #[cfg(any(target_os = "macos", feature = "xcode-cross"))]
    #[test]
    fn native_vs_compat_xcode_compile_commands() -> Result<(), Box<dyn std::error::Error>> {
        let host = seed_c_toolchain_host()?;
        let bin = Path::new("/work/out-xcode");
        host.seed_file(
            Path::new("/work/CMakeLists.txt"),
            br#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
set(CMAKE_SYSTEM_NAME Darwin)
set(CMAKE_OSX_ARCHITECTURES "arm64;x86_64")
set(CMAKE_OSX_SYSROOT /SDKs/MacOSX.sdk)
project(xc LANGUAGES C)
add_executable(app main.c)
target_compile_definitions(app PRIVATE $<$<CONFIG:Debug>:XC_DBG> $<$<CONFIG:Release>:XC_REL>)
set_source_files_properties(main.c PROPERTIES COMPILE_FLAGS "-Wall")
"#,
        )?;
        host.seed_file(Path::new("/work/main.c"), b"int main(void) { return 0; }\n")?;

        // Compat Xcode must NOT emit compile_commands*.json.
        let compat = [
            "cmake",
            "-S",
            ".",
            "-B",
            "out-xcode",
            "-G",
            "Xcode",
            "-DCMAKE_MAKE_PROGRAM=xcodebuild",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
        ]
        .map(BString::from);
        assert_eq!(
            crate::run(&compat, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        assert!(
            host.metadata(&bin.join("compile_commands.json"), Follow::No)
                .is_err()
        );
        assert!(
            host.metadata(&bin.join("compile_commands_Debug.json"), Follow::No)
                .is_err()
        );

        // Native Xcode exports per-config files with -arch, -isysroot, per-source flag, and root=Debug.
        let native = [
            "wefti",
            "--export-compile-commands",
            "-S",
            ".",
            "-B",
            "out-xcode",
            "-G",
            "Xcode",
            "-DCMAKE_MAKE_PROGRAM=xcodebuild",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
        ]
        .map(BString::from);
        assert_eq!(
            crate::run(&native, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        let dbg = String::from_utf8(host.read(
            &bin.join("compile_commands_Debug.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        let rel = String::from_utf8(host.read(
            &bin.join("compile_commands_Release.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        let root = String::from_utf8(host.read(
            &bin.join("compile_commands.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        assert_eq!(
            root, dbg,
            "Xcode root compile_commands.json must equal Debug"
        );
        assert!(dbg.contains("XC_DBG") && !dbg.contains("XC_REL"), "{dbg}");
        assert!(rel.contains("XC_REL") && !rel.contains("XC_DBG"), "{rel}");
        assert!(
            dbg.contains("-isysroot") && dbg.contains("/SDKs/MacOSX.sdk"),
            "{dbg}"
        );
        assert!(dbg.contains("arm64") && dbg.contains("x86_64"), "{dbg}");
        assert!(dbg.contains("-Wall"), "{dbg}");
        Ok(())
    }

    #[cfg(any(windows, feature = "vs-cross"))]
    #[test]
    fn native_vs_compat_vs_compile_commands() -> Result<(), Box<dyn std::error::Error>> {
        let host = seed_c_toolchain_host()?;
        let bin = Path::new("/work/out-vs");
        host.seed_file(
            Path::new("/work/CMakeLists.txt"),
            br#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
set(CMAKE_C_COMPILER_ID MSVC)
project(vsdemo LANGUAGES C)
add_executable(app main.c)
target_compile_definitions(app PRIVATE $<$<CONFIG:Debug>:VS_DBG> $<$<CONFIG:Release>:VS_REL>)
set_source_files_properties(main.c PROPERTIES COMPILE_DEFINITIONS SRC_ONLY=1)
"#,
        )?;
        host.seed_file(Path::new("/work/main.c"), b"int main(void) { return 0; }\n")?;

        // Compat VS must NOT emit compile_commands*.json.
        let compat = [
            "cmake",
            "-S",
            ".",
            "-B",
            "out-vs",
            "-G",
            "Visual Studio 17 2022",
            "-DCMAKE_MAKE_PROGRAM=MSBuild.exe",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
        ]
        .map(BString::from);
        assert_eq!(
            crate::run(&compat, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        assert!(
            host.metadata(&bin.join("compile_commands.json"), Follow::No)
                .is_err()
        );

        // Native VS exports per-config files and root=Debug.
        let native = [
            "wefti",
            "--export-compile-commands",
            "-S",
            ".",
            "-B",
            "out-vs",
            "-G",
            "Visual Studio 17 2022",
            "-DCMAKE_MAKE_PROGRAM=MSBuild.exe",
            "-DCMAKE_CONFIGURATION_TYPES=Debug;Release",
        ]
        .map(BString::from);
        assert_eq!(
            crate::run(&native, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        let dbg = String::from_utf8(host.read(
            &bin.join("compile_commands_Debug.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        let rel = String::from_utf8(host.read(
            &bin.join("compile_commands_Release.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        let root = String::from_utf8(host.read(
            &bin.join("compile_commands.json"),
            ReadRange::All { limit: 256 * 1024 },
        )?)?;
        assert_eq!(root, dbg, "VS root compile_commands.json must equal Debug");
        assert!(dbg.contains("VS_DBG") && !dbg.contains("VS_REL"), "{dbg}");
        assert!(rel.contains("VS_REL") && !rel.contains("VS_DBG"), "{rel}");
        assert!(dbg.contains("SRC_ONLY=1"), "{dbg}");
        assert!(dbg.contains("CMAKE_INTDIR"), "{dbg}");
        Ok(())
    }

    #[test]
    fn compat_compile_commands_spell_the_build_root_with_forward_slashes()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = crate::driver_tests::project_host();
        for (module, content) in [
            (
                "CMakeDetermineCCompiler.cmake",
                "file(WRITE \"${CMAKE_PLATFORM_INFO_DIR}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER_LOADED 1)\\n\")\n",
            ),
            ("CMakeCInformation.cmake", ""),
            ("CMakeTestCCompiler.cmake", ""),
        ] {
            host.seed_file(
                &Path::new("/usr/local/share/cmake-4.5/Modules").join(module),
                content.as_bytes(),
            )?;
        }
        host.seed_file(Path::new("/tools/cc"), b"")?;
        host.seed_file(
            Path::new("/work/CMakeLists.txt"),
            b"cmake_minimum_required(VERSION 4.5)\nset(CMAKE_C_COMPILER /tools/cc)\nproject(example LANGUAGES C)\nadd_executable(app main.c)\n",
        )?;
        host.seed_file(Path::new("/work/main.c"), b"int main(void) { return 0; }\n")?;
        let argv = [
            "cmake",
            "-S",
            ".",
            "-B",
            "out",
            "-G",
            "Ninja",
            "-DCMAKE_MAKE_PROGRAM=ninja",
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
        ]
        .map(BString::from);
        assert_eq!(
            crate::run(&argv, host.clone()),
            0,
            "{}",
            host.stream_bytes(Stream::Stderr)
        );
        let commands = String::from_utf8(host.read(
            Path::new("/work/out/compile_commands.json"),
            ReadRange::All { limit: 65536 },
        )?)?;
        assert!(
            commands.contains("\"directory\": \"/work/out\""),
            "{commands}"
        );
        assert!(
            commands.contains("\"output\": \"/work/out/CMakeFiles/app.dir/main.c"),
            "{commands}"
        );
        assert!(!commands.contains('\\'), "{commands}");
        Ok(())
    }
}

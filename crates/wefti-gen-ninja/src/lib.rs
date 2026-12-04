//! Ninja and Ninja Multi-Config manifest generation from the ADR-009 build graph.

#![forbid(unsafe_code)]

mod build;
mod clean;
mod commands;
mod compile_db;
mod cuda;
mod fortran;
mod fragment_cache;
mod graph;
mod install;

use install::emit_utilities;
mod instrumented;
mod modules;
mod multi;
mod prep;
mod regenerate;
mod rerun;
mod response;
mod restat;
mod stream;
use regenerate::{
    cache_setting, configuration_setting, configure_command, emit_regeneration, read_cache,
};
mod syntax;

pub use build::build_commands;
pub use fragment_cache::{IncrementalInput, IncrementalOptions, IncrementalReport};
pub use fragment_cache::{LeafCompile, LeafManifest, manifest_digest, splice_leaf_compiles};
pub use rerun::{
    RerunManifestInfo, is_relative_manifest_node, refresh_after_manifest_replace,
    refresh_after_skip, rewrite_rerun_inputs, validate_skip_manifests,
};

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_gen_common::compile_commands_native::MultiConfigCompileDatabase;
use wefti_gen_common::export::write_module_exports;
use wefti_gen_common::{GenError, write_if_changed};
use wefti_host::{FileKind, Follow, Host, WriteMode, path};
use wefti_model::{DirId, ProjectModel, TargetId};
use wefti_resolve::{ArtifactSet, BuildGraph, BuildStep, GenerationResult};

use commands::Commands;
use graph::{Graph, qualified};
use prep::PrepTargets;
use syntax::{Edge, Ninja};

const RULES_PATH: &str = "CMakeFiles/rules.ninja";
const RULES: &str = "\
ninja_required_version = 1.7
ninja_pipe = |

rule COMPILE
  command = $COMMAND
  description = $DESC

rule COMPILE_DEPFILE
  command = $COMMAND
  description = $DESC
  depfile = $DEP_FILE
  deps = gcc

rule LINK_EXECUTABLE
  command = $COMMAND
  description = $DESC

rule LINK_SHARED_LIBRARY
  command = $COMMAND
  description = $DESC

rule LINK_MODULE_LIBRARY
  command = $COMMAND
  description = $DESC

rule LINK_DEPFILE
  command = $COMMAND
  description = $DESC
  depfile = $DEP_FILE
  deps = gcc

rule STATIC_ARCHIVE
  command = $COMMAND
  description = $DESC

rule CUSTOM_COMMAND
  command = $COMMAND
  description = $DESC

rule VERIFY_GLOBS
  command = $COMMAND
  description = Re-checking globbed directories...
  generator = 1
  restat = 1

rule CMAKE_SYMLINK_LIBRARY
  command = $COMMAND
  description = $DESC

rule CMAKE_SYMLINK_EXECUTABLE
  command = $COMMAND
  description = $DESC

rule COPY_OSX_CONTENT
  command = $COMMAND
  description = $DESC

rule RERUN_CMAKE
  command = $COMMAND
  description = Re-running CMake...
  generator = 1
";

/// Write `build.ninja` and its rule file for the single configuration of `result`.
///
/// # Errors
///
/// Returns an error if the graph is invalid or the host cannot write a manifest.
pub fn generate_single_config(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
) -> Result<(), GenError> {
    generate_single(result, host, build_dir, None, Commands::new(host))
}

/// Write a single-configuration Ninja manifest with test preparation targets
/// from the configure-time project model.
///
/// # Errors
///
/// Returns an error if input resolution fails or the host cannot write a file.
pub fn generate_single_config_with_model(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
) -> Result<(), GenError> {
    generate_single(result, host, build_dir, Some(model), Commands::new(host))
}

/// Write a single-configuration Ninja manifest like
/// [`generate_single_config_with_model`], and reuse the cached text of each
/// build step whose inputs did not change since the last generation.
///
/// The cache is `CMakeFiles/wefti/target-cache.v1.bin`. Each step key in
/// `options` covers the step payload. The generator adds a key of all other
/// render inputs. The bytes of `build.ninja` are the bytes of a full
/// generation. With [`IncrementalOptions::verify`], the generator renders all
/// steps a second time and compares the bytes.
///
/// # Errors
///
/// Returns an error if input resolution fails, the host cannot write a file,
/// or the verification finds a different byte.
pub fn generate_single_config_incremental(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
    options: IncrementalOptions<'_>,
) -> Result<IncrementalReport, GenError> {
    generate_single_with(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        Some(options),
        None,
    )
    .map(|(report, _)| report)
}

/// Write the manifest of [`generate_single_config_with_model`], and return the
/// rerun edge data for [`refresh_after_skip`].
///
/// # Errors
///
/// Returns an error if input resolution fails or the host cannot write a file.
pub fn generate_single_config_with_manifest_info(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
) -> Result<RerunManifestInfo, GenError> {
    generate_single_with(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        None,
        None,
    )
    .map(|(_, info)| info)
}

/// Write the manifest of [`generate_single_config_incremental`], and also return
/// the rerun edge data for [`refresh_after_skip`].
///
/// # Errors
///
/// Returns the errors of [`generate_single_config_incremental`].
pub fn generate_single_config_incremental_with_manifest_info(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
    options: IncrementalOptions<'_>,
) -> Result<(IncrementalReport, RerunManifestInfo), GenError> {
    generate_single_with(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        Some(options),
        None,
    )
}

/// A measured operation of single-configuration Ninja generation.
#[derive(Clone, Copy, Debug)]
pub enum NinjaPhase {
    /// Read or write cached Ninja fragments.
    FragmentCache,
    /// Render and write the Ninja manifests.
    Render,
}

/// Callback for a completed Ninja generation operation.
pub type NinjaPhaseProfiler<'a> = dyn Fn(NinjaPhase, std::time::Duration, std::time::Duration) + 'a;

/// Write the single-configuration Ninja manifests and report phase timing.
///
/// # Errors
///
/// Returns the errors of [`generate_single_config_incremental`].
pub fn generate_single_config_profiled(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
    options: Option<IncrementalOptions<'_>>,
    profile: &NinjaPhaseProfiler<'_>,
) -> Result<(IncrementalReport, RerunManifestInfo), GenError> {
    generate_single_with(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        options,
        Some(profile),
    )
}

fn output_prefix(model: Option<&ProjectModel>, commands: &Commands) -> BString {
    model
        .and_then(|model| model.definition(DirId::ROOT, b"CMAKE_NINJA_OUTPUT_PATH_PREFIX"))
        .map_or_else(BString::default, |prefix| commands.path(prefix))
}

pub(crate) fn write_swift_output_maps(
    graphs: &[&BuildGraph],
    host: &dyn Host,
    build_dir: &Path,
) -> Result<(), GenError> {
    for graph in graphs {
        for (relative, contents) in &graph.swift_output_file_maps {
            let full = build_dir.join(path::to_native(relative));
            if let Some(parent) = full.parent() {
                host.create_dir_all(parent)
                    .map_err(|error| GenError::Write {
                        path: path::from_native(parent),
                        message: error.to_string().into(),
                    })?;
            }
            write_if_changed(host, &full, contents.as_slice())?;
        }
    }
    Ok(())
}

fn generate_single(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: Option<&ProjectModel>,
    commands: Commands,
) -> Result<(), GenError> {
    generate_single_with(result, host, build_dir, model, commands, None, None).map(drop)
}

#[expect(
    clippy::too_many_lines,
    reason = "The single-configuration generator runs its passes in one order."
)]
fn generate_single_with(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: Option<&ProjectModel>,
    commands: Commands,
    incremental: Option<IncrementalOptions<'_>>,
    profile: Option<&NinjaPhaseProfiler<'_>>,
) -> Result<(IncrementalReport, RerunManifestInfo), GenError> {
    let prefix = output_prefix(model, &commands);
    let empty = BuildGraph::default();
    let input = result.graphs.first().unwrap_or(&empty);
    let artifacts = config_artifacts(result, input);
    let mut graph = Graph::with_context(
        input,
        &artifacts,
        build_dir,
        None,
        &prefix,
        commands.clone(),
        model,
        Some(result),
    )?;
    graph.add_aliases(&artifacts, model, result);
    graph.resolve_custom_inputs(model, host);
    graph.set_compile_metadata(result);
    graph.set_command_settings(model, host);
    graph.set_clean_files(model, &result.metadata.clean_files)?;
    let prep = PrepTargets::new(&graph, result, model, host)?;
    prep::warn_install_prep_components(&[&graph], model, host);
    let programs = Programs::new(result, host, build_dir, model, &commands);
    let uses_modules = modules::uses_modules(input);
    let module_flag = if uses_modules {
        modules::modmap_flag(result, build_dir)?
    } else {
        BString::default()
    };
    prepare_directory(host, build_dir)?;
    write_swift_output_maps(&[input], host, build_dir)?;
    graph.prepare_custom_scripts(host)?;
    let verify_globs = wefti_gen_common::glob::write_verification(model, build_dir, host)?;
    let exports = model
        .map(|model| write_module_exports(result, model, host, build_dir, false))
        .transpose()?
        .unwrap_or_default();
    let mut manifests = vec![graph.node(b"build.ninja")];
    manifests.extend(exports.iter().map(|job| graph.node(&job.script)));
    manifests.extend(
        result
            .metadata
            .generated_files
            .iter()
            .map(|file| graph.node(file)),
    );
    add_install_scripts(&mut manifests, &graph, result, model);
    add_ctest_files(&mut manifests, &graph, model);
    if uses_modules || fortran::uses_fortran(input) {
        manifests.extend(
            modules::write_metadata(result, model, &[input], host, build_dir, false)?
                .iter()
                .map(|file| graph.node(file)),
        );
    }
    let has_cache = host
        .metadata(&build_dir.join("CMakeCache.txt"), Follow::Yes)
        .is_ok();
    let regenerate = configure_command(result, build_dir, &programs.cmake, &commands, true);
    let custom_inputs = graph.single_custom_inputs();
    let mut report = IncrementalReport::default();
    // The cache file is a hint: its reads and writes go to the cache host.
    let cache_host = incremental
        .and_then(|options| options.cache_host)
        .unwrap_or(host);
    let cache_start = incremental.and(profile).map(|_| host.monotonic());
    let session = match incremental.map(|options| options.input) {
        Some(IncrementalInput::Enabled(keys)) => match fragment_cache::Session::prepare(
            &graph,
            input,
            result,
            model,
            (host, cache_host),
            build_dir,
            (&programs.cmake, &module_flag, exports.is_empty()),
            &custom_inputs,
            keys,
        ) {
            Ok(session) => Some((session, keys)),
            Err(reason) => {
                report.fallback = Some(reason);
                fragment_cache::remove_cache(cache_host, build_dir);
                None
            }
        },
        Some(IncrementalInput::Disabled(reason)) => {
            report.fallback = Some(reason);
            fragment_cache::remove_cache(cache_host, build_dir);
            None
        }
        None => None,
    };
    if let Some((profile, start)) = profile.zip(cache_start) {
        profile(NinjaPhase::FragmentCache, start, host.monotonic());
    }
    let mut step_cache = session
        .as_ref()
        .map(|(session, keys)| session.step_cache(keys));
    let render_body = |ninja: &mut Ninja,
                       cache: Option<&mut fragment_cache::StepCache<'_>>|
     -> Result<Vec<BString>, GenError> {
        ninja.include(&graph.node(RULES_PATH.as_bytes()));
        graph.emit_cached(
            ninja,
            &programs.cmake,
            &module_flag,
            &exports,
            &custom_inputs,
            cache,
        )?;
        ninja.spill();
        graph.emit_entry_aliases(ninja);
        graph.emit_assumed_sources(ninja, model);
        prep.emit(ninja, &graph);
        ninja.spill();
        // The rerun edge offset stays valid because nothing spills after this point.
        let regen_pos = ninja.0.len();
        let rerun_inputs = emit_regeneration(
            ninja,
            &graph,
            host,
            &manifests,
            result,
            &regenerate,
            verify_globs.then_some(programs.cmake.as_slice()),
            has_cache,
        );
        emit_start_instrument_edges(ninja, &graph, regen_pos, result, model, host, build_dir);
        emit_utilities(
            ninja,
            &graph,
            b"build.ninja",
            &programs,
            &regenerate,
            install::Scope::Single,
        );
        if graph.prefix.is_empty() {
            ninja.0.extend_from_slice(b"default all\n");
        }
        Ok(rerun_inputs)
    };
    let manifest = build_dir.join("build.ninja");
    let render_start = profile.map(|_| host.monotonic());
    let rerun_inputs = stream::write_manifest_hashed(
        host,
        &manifest,
        graph.manifest_capacity(),
        step_cache.is_some(),
        |ninja| {
            let rerun_inputs = render_body(ninja, step_cache.as_mut())?;
            if !graph.clean_files.is_empty() {
                clean::write_clean_additional_script(host, build_dir, &[&graph])?;
            }
            write_rules(
                result,
                host,
                build_dir,
                uses_modules,
                false,
                model,
                &commands,
                &programs.cmake,
                &programs.ninja,
                !graph.clean_files.is_empty(),
                graph.uses_msvc_deps(),
            )?;
            Ok(rerun_inputs)
        },
    );
    if let Some((profile, start)) = profile.zip(render_start) {
        profile(NinjaPhase::Render, start, host.monotonic());
    }
    let (rerun_inputs, manifest_digest) = rerun_inputs?;
    if let (Some((session, keys)), Some(cache)) = (&session, &step_cache) {
        report = session.report(input, keys, cache);
        if incremental.is_some_and(|options| options.verify) {
            let written = host
                .read_regular(&manifest, fragment_cache::MAX_CACHE_BYTES)
                .map_err(|error| generation_error(&manifest, error.to_string()))?;
            let mut full = Ninja::from_bytes(Vec::with_capacity(written.len()));
            render_body(&mut full, None)?;
            if let Err(error) = fragment_cache::compare(&written, &full.0) {
                // Keep a correct manifest and drop the cache that gave the wrong text.
                write_always(host, &manifest, &full.0)?;
                fragment_cache::remove_cache(cache_host, build_dir);
                return Err(error);
            }
            report.verified = true;
        }
        let cache_start = profile.map(|_| host.monotonic());
        report.cache_written = manifest_digest
            .is_some_and(|digest| session.write(cache_host, build_dir, cache, digest));
        if let Some((profile, start)) = profile.zip(cache_start) {
            profile(NinjaPhase::FragmentCache, start, host.monotonic());
        }
    }
    drop(step_cache);
    let written = [graph.node(b"build.ninja")];
    // Free the generator graph before the time refresh and the Ninja run.
    drop(prep);
    drop(graph);
    let info = RerunManifestInfo {
        manifests,
        inputs: rerun_inputs,
        programs: programs.make_program.into_iter().collect(),
        output_prefix: prefix,
    };
    info.record_generation(host, build_dir, &written);
    Ok((report, info))
}

pub(crate) fn write_always(host: &dyn Host, target: &Path, content: &[u8]) -> Result<(), GenError> {
    host.write(target, content, WriteMode::Truncate)
        .map_err(|error| GenError::Write {
            path: path::from_native(target),
            message: error.to_string().into(),
        })
}

/// Write a Ninja entry file and implementation file for each configuration.
///
/// The generator reads `CMAKE_DEFAULT_BUILD_TYPE` from the host environment or
/// `CMakeCache.txt`. Otherwise, it uses the first configuration in `result`.
/// Each entry file exposes the aliases for its configuration.
///
/// # Errors
///
/// Returns an error if a configuration has no valid graph or the host cannot write
/// a manifest.
pub fn generate_multi_config(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
) -> Result<(), GenError> {
    multi::generate_multi(result, host, build_dir, None, Commands::new(host), None).map(drop)
}

/// Write Ninja Multi-Config manifests with test preparation targets from the
/// configure-time project model.
///
/// # Errors
///
/// Returns an error if input resolution fails or the host cannot write a file.
pub fn generate_multi_config_with_model(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
) -> Result<(), GenError> {
    multi::generate_multi(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        None,
    )
    .map(drop)
}

/// Write Ninja Multi-Config manifests and, when `export_targets` is `Some`, collect
/// per-configuration native compile database rows using the generator's selected default
/// configuration.
///
/// # Errors
///
/// Returns an error if input resolution fails or the host cannot write a file.
pub fn generate_multi_config_with_compile_db(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
    export_targets: Option<&HashSet<TargetId>>,
) -> Result<Option<MultiConfigCompileDatabase>, GenError> {
    multi::generate_multi(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        export_targets,
    )
    .map(|(db, _)| db)
}

/// Write the manifests of [`generate_multi_config_with_compile_db`], and also
/// return the rerun edge data for [`refresh_after_skip`].
///
/// # Errors
///
/// Returns an error if input resolution fails or the host cannot write a file.
pub fn generate_multi_config_with_manifest_info(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    model: &ProjectModel,
    export_targets: Option<&HashSet<TargetId>>,
) -> Result<(Option<MultiConfigCompileDatabase>, RerunManifestInfo), GenError> {
    multi::generate_multi(
        result,
        host,
        build_dir,
        Some(model),
        Commands::new(host),
        export_targets,
    )
}

fn config_artifacts<'a>(
    result: &'a GenerationResult,
    input: &BuildGraph,
) -> BTreeMap<&'a [u8], &'a ArtifactSet> {
    result
        .targets
        .iter()
        .filter(|target| target.config == input.config)
        .map(|target| (target.metadata.name.as_slice(), &target.artifacts))
        .collect()
}

fn prepare_directory(host: &dyn Host, build_dir: &Path) -> Result<(), GenError> {
    let directory = build_dir.join("CMakeFiles");
    host.create_dir_all(&directory)
        .map_err(|error| generation_error(&directory, error.to_string()))
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_arguments,
    reason = "Rule generation gathers generator metadata, programs, and clean settings."
)]
fn write_rules(
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    uses_modules: bool,
    multi_config: bool,
    model: Option<&ProjectModel>,
    commands: &Commands,
    cmake_cmd: &[u8],
    ninja_cmd: &[u8],
    custom_clean: bool,
    msvc_deps: bool,
) -> Result<(), GenError> {
    let uses_fortran = result.graphs.iter().any(fortran::uses_fortran);
    let mut ninja = if uses_modules || uses_fortran {
        let mut rules = RULES.replacen(
            "ninja_required_version = 1.7",
            "ninja_required_version = 1.10",
            1,
        );
        if uses_modules {
            rules.push_str(modules::RULES);
        }
        if uses_fortran {
            rules.push_str(fortran::RULES);
        }
        Ninja::from_bytes(rules.into_bytes())
    } else {
        Ninja::from_bytes(RULES.as_bytes().to_vec())
    };
    ninja.0.extend_from_slice(b"\nrule CLEAN\n");
    let mut clean_cmd = ninja_cmd.to_vec();
    clean_cmd.extend_from_slice(b" $FILE_ARG -t clean $TARGETS");
    ninja.0.extend_from_slice(b"  command = ");
    ninja.0.extend_from_slice(&clean_cmd);
    ninja
        .0
        .extend_from_slice(b"\n  description = Cleaning all built files...\n");
    let prefix = output_prefix(model, commands);
    if custom_clean {
        let script = if prefix.is_empty() {
            BString::from("CMakeFiles/clean_additional.cmake")
        } else {
            commands.path(&[prefix.as_slice(), b"/CMakeFiles/clean_additional.cmake"].concat())
        };
        let mut quoted_script = Vec::new();
        commands.word(&script, &mut quoted_script);
        ninja
            .0
            .extend_from_slice(b"\nrule CLEAN_ADDITIONAL\n  command = ");
        ninja.0.extend_from_slice(cmake_cmd);
        ninja.0.extend_from_slice(b" -DCONFIG=$CONFIG -P ");
        for &byte in &quoted_script {
            if byte == b'$' {
                ninja.0.push(b'$');
            }
            ninja.0.push(byte);
        }
        ninja
            .0
            .extend_from_slice(b"\n  description = Cleaning additional files...\n");
    }
    ninja.0.extend_from_slice(b"\nrule HELP\n");
    ninja.0.extend_from_slice(b"  command = ");
    ninja.0.extend_from_slice(ninja_cmd);
    ninja
        .0
        .extend_from_slice(b" -t targets\n  description = All primary targets available:\n");
    if result
        .graphs
        .iter()
        .flat_map(|graph| &graph.steps)
        .any(|step| matches!(step, wefti_resolve::BuildStep::DeviceLink { .. }))
    {
        ninja.0.extend_from_slice(cuda::RULES.as_bytes());
    }
    response::emit_rules(&mut ninja);
    response::emit_swift_rules(&mut ninja, result, !commands.windows() && prefix.is_empty());
    instrumented::emit_rules(
        &mut ninja,
        result,
        build_dir,
        !prefix.is_empty(),
        commands,
        msvc_deps,
    );
    if has_instrumentation(result, model, host, build_dir) {
        emit_start_instrument_rule(&mut ninja, result, host, build_dir, commands, cmake_cmd);
    }
    modules::emit_synthetic_rules(&mut ninja, result, model, multi_config, commands.windows());
    if let Some(prefix) = model
        .and_then(|model| model.definition(DirId::ROOT, b"CMAKE_CL_SHOWINCLUDES_PREFIX"))
        .cloned()
        .or_else(|| configuration_setting(host, build_dir, b"CMAKE_CL_SHOWINCLUDES_PREFIX"))
        .filter(|prefix| !prefix.is_empty())
    {
        let console = console_output_bytes(host, &prefix);
        ninja.global_binding(b"msvc_deps_prefix", console.as_deref().unwrap_or(&prefix));
    }
    let mut pools = BTreeMap::new();
    let specs = if let Some(model) = model {
        model
            .global
            .props
            .get(b"JOB_POOLS")
            .or_else(|| model.definition(DirId::ROOT, b"CMAKE_JOB_POOLS"))
            .cloned()
    } else {
        configuration_setting(host, build_dir, b"CMAKE_JOB_POOLS")
    };
    if let Some(specs) = specs {
        for spec in wefti_base::list::split(&specs, wefti_base::list::Empty::Drop) {
            let invalid = || {
                generation_error(
                    build_dir,
                    format!("Invalid pool defined by property 'JOB_POOLS': {spec}"),
                )
            };
            let mut fields = spec.splitn(2, |&byte| byte == b'=');
            let name = fields
                .next()
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .iter()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(byte))
                })
                .ok_or_else(invalid)?;
            let depth = fields
                .next()
                .and_then(|depth| std::str::from_utf8(depth).ok())
                .and_then(|depth| depth.parse::<u32>().ok())
                .filter(|&depth| depth > 0)
                .ok_or_else(invalid)?;
            pools.insert(BString::from(name), depth);
        }
    }
    if model.is_none() {
        for step in result.graphs.iter().flat_map(|graph| &graph.steps) {
            if let BuildStep::Custom(custom) = step
                && !custom.uses_terminal
                && let Some(name) = custom
                    .job_pool
                    .as_ref()
                    .filter(|name| !name.is_empty() && *name != "console")
            {
                pools.entry(name.clone()).or_insert(1);
            }
        }
    }
    for (name, depth) in pools {
        ninja.0.extend_from_slice(b"\npool ");
        ninja.0.extend_from_slice(&name);
        ninja.0.push(b'\n');
        ninja.binding(b"depth", depth.to_string().as_bytes());
    }
    write_if_changed(host, &build_dir.join(RULES_PATH), &ninja.0)
}

fn add_install_scripts(
    outputs: &mut Vec<BString>,
    graph: &Graph<'_>,
    result: &GenerationResult,
    model: Option<&ProjectModel>,
) {
    let Some(model) = model.filter(|model| {
        !model
            .definition(DirId::ROOT, b"CMAKE_SKIP_INSTALL_RULES")
            .is_some_and(|value| wefti_base::truth::is_on(value))
    }) else {
        return;
    };
    let mut seen: HashSet<_> = outputs.iter().cloned().collect();
    for &id in result.install.directories.keys() {
        if model
            .definition(id, b"CMAKE_SKIP_INSTALL_RULES")
            .is_some_and(|value| wefti_base::truth::is_on(value))
        {
            continue;
        }
        let dir = wefti_base::path_lex::Lexical::new(&model.dir(id).binary_dir);
        let script = graph.node(&dir.append(b"cmake_install.cmake"));
        if seen.insert(script.clone()) {
            outputs.push(script);
        }
    }
}

fn add_ctest_files(outputs: &mut Vec<BString>, graph: &Graph<'_>, model: Option<&ProjectModel>) {
    let Some(model) = model else {
        return;
    };
    let root_testing = model
        .definition(DirId::ROOT, b"CMAKE_TESTING_ENABLED")
        .is_some_and(|value| wefti_base::truth::is_on(value));
    let mut seen: HashSet<_> = outputs.iter().cloned().collect();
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
        let dir_lex = wefti_base::path_lex::Lexical::new(&dir.binary_dir);
        let file = graph.node(&dir_lex.append(b"CTestTestfile.cmake"));
        if seen.insert(file.clone()) {
            outputs.push(file);
        }
    }
}

struct Programs {
    cmake: Vec<u8>,
    install_cmake: Vec<u8>,
    install_uses_target: bool,
    ctest: Vec<u8>,
    ctest_arguments: Vec<BString>,
    cpack: Vec<u8>,
    ninja: Vec<u8>,
    /// The unquoted `CMAKE_MAKE_PROGRAM` path, when one is set.
    make_program: Option<BString>,
    package: bool,
    package_source: bool,
    package_inputs: Vec<BString>,
    testing: bool,
    test_depends_all: bool,
    install: bool,
    /// The `install` utilities depend on `all`.
    install_depends_all: bool,
    strip: bool,
    parallel_install: bool,
    directories: Vec<(DirId, BString)>,
    edit_cache: Option<Vec<u8>>,
    source_dir: Option<BString>,
    install_directories: Vec<BString>,
}

impl Programs {
    fn new(
        result: &GenerationResult,
        host: &dyn Host,
        build_dir: &Path,
        model: Option<&ProjectModel>,
        commands: &Commands,
    ) -> Self {
        let cache = read_cache(host, build_dir);
        let definition = |key: &[u8]| model.and_then(|model| model.definition(DirId::ROOT, key));
        let setting = |configured: Option<&BString>, key: &[u8]| {
            let saved = || cache_setting(cache.as_deref()?, key).filter(|value| !value.is_empty());
            configured
                .filter(|value| !value.is_empty())
                .cloned()
                .or_else(saved)
                .or_else(|| host.env_get(key).filter(|value| !value.is_empty()))
        };
        let program = |resolved: Option<BString>, fallback: &[u8]| {
            let mut command = Vec::new();
            commands.word(
                resolved.as_ref().map_or(fallback, |value| value.as_slice()),
                &mut command,
            );
            command
        };
        let cmake = setting(result.metadata.cmake_command.as_ref(), b"CMAKE_COMMAND");
        // Prefer the generating executable recorded in `CMakeCache.txt` over `current_exe()`,
        // because Linux `/proc/self/exe` and Windows shims resolve `bin/cmake` back to `wefti`.
        let cached_cmake = cache
            .as_deref()
            .and_then(|text| cache_setting(text, b"CMAKE_COMMAND"))
            .filter(|value| !value.is_empty())
            .map(|value| path::to_native(&value));
        let generating_exe = cached_cmake.or_else(|| host.current_exe().ok());
        let utility_exe = if model.is_some() {
            generating_exe.clone()
        } else {
            cmake.as_ref().map(|path| path::to_native(path))
        };
        let sibling = |name: &str| {
            let executable = utility_exe
                .as_ref()
                .filter(|path| path.components().count() > 1)
                .or(generating_exe.as_ref())?;
            let name = if commands.windows() {
                format!("{name}.exe")
            } else {
                name.to_owned()
            };
            Some(path::from_native_cmake(&executable.with_file_name(name)))
        };
        let ctest = if model.is_some() {
            sibling("ctest")
        } else {
            setting(
                result.metadata.ctest_command.as_ref(),
                b"CMAKE_CTEST_COMMAND",
            )
        };
        let cpack = if model.is_some() {
            sibling("cpack")
        } else {
            setting(None, b"CMAKE_CPACK_COMMAND").or_else(|| sibling("cpack"))
        };
        let has_config = |name| {
            host.metadata(&build_dir.join(name), Follow::Yes)
                .is_ok_and(|metadata| metadata.kind == FileKind::File)
        };
        let skip_all = setting(
            definition(b"CMAKE_SKIP_PACKAGE_ALL_DEPENDENCY"),
            b"CMAKE_SKIP_PACKAGE_ALL_DEPENDENCY",
        )
        .is_some_and(|value| wefti_base::truth::is_on(&value));
        let make_program = setting(definition(b"CMAKE_MAKE_PROGRAM"), b"CMAKE_MAKE_PROGRAM");
        Self {
            cmake: program(cmake, b"cmake"),
            install_cmake: program(
                utility_exe.as_deref().map(path::from_native_cmake),
                b"cmake",
            ),
            install_uses_target: definition(b"CMake_BINARY_DIR").is_some()
                && !definition(b"CMAKE_CROSSCOMPILING")
                    .is_some_and(|value| wefti_base::truth::is_on(value)),
            ctest: program(ctest, b"ctest"),
            ctest_arguments: result.metadata.ctest_arguments.clone(),
            cpack: program(cpack, b"cpack"),
            ninja: program(make_program.clone(), b"ninja"),
            // A `NOTFOUND` value names no program, so `restat` must not run it.
            make_program: make_program
                .filter(|value| value != b"NOTFOUND" && !value.ends_with(b"-NOTFOUND")),
            package: has_config("CPackConfig.cmake"),
            package_source: has_config("CPackSourceConfig.cmake"),
            testing: model.is_none()
                || definition(b"CMAKE_TESTING_ENABLED")
                    .is_some_and(|value| wefti_base::truth::is_on(value)),
            test_depends_all: definition(b"CMAKE_SKIP_TEST_ALL_DEPENDENCY")
                .is_some_and(|value| wefti_base::truth::is_off(value)),
            install: model.is_none()
                || (!result.install.actions.is_empty()
                    && !definition(b"CMAKE_SKIP_INSTALL_RULES")
                        .is_some_and(|value| wefti_base::truth::is_on(value))),
            // CMake keeps the dependency only for an unset or "off" value.
            install_depends_all: definition(b"CMAKE_SKIP_INSTALL_ALL_DEPENDENCY")
                .is_none_or(|value| wefti_base::truth::is_off(value)),
            strip: definition(b"CMAKE_STRIP")
                .is_some_and(|value| !value.is_empty() && !value.ends_with(b"-NOTFOUND")),
            parallel_install: model
                .and_then(|model| model.global.props.get(b"INSTALL_PARALLEL"))
                .is_some_and(|value| wefti_base::truth::is_on(value)),
            directories: model
                .into_iter()
                .flat_map(|model| model.dirs())
                .filter(|(id, _)| *id != DirId::ROOT)
                .map(|(id, dir)| (id, dir.binary_dir.clone()))
                .collect(),
            edit_cache: setting(definition(b"CMAKE_EDIT_COMMAND"), b"CMAKE_EDIT_COMMAND")
                .map(|editor| program(Some(editor), b"")),
            source_dir: model.map(|model| model.dir(DirId::ROOT).source_dir.clone()),
            install_directories: model.map_or_else(Vec::new, |model| {
                model
                    .dirs()
                    .filter_map(|(id, dir)| {
                        (result.install.directories.contains_key(&id)
                            && !model
                                .definition(id, b"CMAKE_SKIP_INSTALL_RULES")
                                .is_some_and(|value| wefti_base::truth::is_on(value)))
                        .then_some(dir.binary_dir.clone())
                    })
                    .collect()
            }),
            package_inputs: if skip_all {
                Vec::new()
            } else {
                vec!["all".into()]
            },
        }
    }
}

fn generation_error(path: &Path, message: impl Into<BString>) -> GenError {
    GenError::Write {
        path: path::from_native(path),
        message: message.into(),
    }
}

fn is_instrumented_invocation(invocation: &wefti_resolve::Invocation) -> bool {
    invocation
        .argv()
        .get(1)
        .is_some_and(|arg| arg == b"--instrument")
        || (invocation.argv().get(1).is_some_and(|arg| arg == b"-E")
            && invocation
                .argv()
                .get(2)
                .is_some_and(|arg| arg == b"__instrument"))
}

/// Encode `text` in the console output code page of a Windows host.
///
/// `cl /showIncludes` prints in that code page, and Ninja compares `msvc_deps_prefix` with
/// the raw bytes. CMake writes the prefix with `WriteAltEncoding(Encoding::ConsoleOutput)`.
/// `None` keeps the UTF-8 text: the host is not Windows, the code page is UTF-8, or a
/// character has no mapping in the code page.
fn console_output_bytes(host: &dyn Host, text: &[u8]) -> Option<Vec<u8>> {
    if !matches!(host.system().sysname.as_slice(), b"Windows" | b"Windows_NT") {
        return None;
    }
    let code_page = wefti_host::codepage::console_output_code_page(host)
        .filter(|&code_page| code_page != wefti_base::codepage::UTF8)?;
    wefti_base::codepage::encode(std::str::from_utf8(text).ok()?, code_page)
}

fn has_json_query_files(host: &dyn Host, dir: &Path) -> bool {
    let Ok(entries) = host.read_dir(dir) else {
        return false;
    };
    entries.into_iter().any(|entry| {
        matches!(entry.kind, FileKind::File | FileKind::Symlink)
            && !entry.name.starts_with(b".")
            && entry.name.ends_with(b".json")
    })
}

fn user_instrumentation_query_dir(host: &dyn Host) -> Option<PathBuf> {
    let env = |name: &[u8]| {
        host.env_get(name)
            .filter(|value| !value.is_empty())
            .map(|value| path::to_native(&value))
    };
    let config = env(b"CMAKE_CONFIG_DIR").or_else(|| match host.system().sysname.as_slice() {
        b"Windows" | b"Windows_NT" => env(b"LOCALAPPDATA").map(|dir| dir.join("CMake")),
        b"Darwin" | b"macOS" => env(b"XDG_CONFIG_HOME")
            .or_else(|| env(b"HOME").map(|dir| dir.join("Library/Application Support")))
            .map(|dir| dir.join("CMake")),
        _ => env(b"XDG_CONFIG_HOME")
            .or_else(|| env(b"HOME").map(|dir| dir.join(".config")))
            .map(|dir| dir.join("cmake")),
    })?;
    let abs = if config.is_absolute() {
        config
    } else {
        host.initial_cwd().join(config)
    };
    Some(abs.join("instrumentation/v1/query"))
}

pub(crate) fn has_instrumentation(
    result: &GenerationResult,
    model: Option<&ProjectModel>,
    host: &dyn Host,
    build_dir: &Path,
) -> bool {
    if model.is_some_and(|model| {
        !model.global.instrumentation.is_empty()
            || model
                .global
                .props
                .get(b"_WEFTI_INSTRUMENTATION_QUERIES")
                .is_some()
    }) {
        return true;
    }
    let query_dir = build_dir.join(".cmake/instrumentation/v1/query");
    if has_json_query_files(host, &query_dir)
        || has_json_query_files(host, &query_dir.join("generated"))
        || user_instrumentation_query_dir(host).is_some_and(|dir| has_json_query_files(host, &dir))
    {
        return true;
    }
    result
        .graphs
        .iter()
        .flat_map(|graph| &graph.steps)
        .any(|step| match step {
            BuildStep::Compile { invocation, .. } => is_instrumented_invocation(invocation),
            BuildStep::Link { invocations, .. } => {
                invocations.iter().any(is_instrumented_invocation)
            }
            BuildStep::Custom(custom) => custom.invocations.iter().any(is_instrumented_invocation),
            _ => false,
        })
}

pub(crate) fn emit_start_instrument_edges(
    ninja: &mut Ninja,
    graph: &Graph<'_>,
    regen_pos: usize,
    result: &GenerationResult,
    model: Option<&ProjectModel>,
    host: &dyn Host,
    build_dir: &Path,
) {
    if !has_instrumentation(result, model, host, build_dir) {
        return;
    }
    let phony_node = graph.node(b"CMakeFiles/instrument");
    let start_node = graph.node(b"start_instrument");
    insert_rerun_input(&mut ninja.0, regen_pos, &start_node);
    ninja.phony(&phony_node, &[]);
    ninja.edge(
        b"START_INSTRUMENT",
        Edge {
            outputs: std::slice::from_ref(&start_node),
            inputs: std::slice::from_ref(&phony_node),
            ..Edge::default()
        },
    );
}

fn escape_ninja_command_arg(commands: &Commands, word: &[u8], out: &mut Vec<u8>) {
    let mut quoted = Vec::new();
    commands.word(word, &mut quoted);
    for byte in quoted {
        if byte == b'$' {
            out.push(b'$');
        }
        out.push(byte);
    }
}

fn emit_start_instrument_rule(
    ninja: &mut Ninja,
    result: &GenerationResult,
    host: &dyn Host,
    build_dir: &Path,
    commands: &Commands,
    cmake_cmd: &[u8],
) {
    ninja
        .0
        .extend_from_slice(b"\nrule START_INSTRUMENT\n  command = ");
    if !commands.windows() {
        ninja.0.extend_from_slice(b"exec ");
    }
    let ctest = result.metadata.ctest_command.as_ref().filter(|ctest| {
        host.metadata(&path::to_native(ctest), Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::File)
    });
    if let Some(ctest) = ctest {
        escape_ninja_command_arg(commands, ctest, &mut ninja.0);
        ninja
            .0
            .extend_from_slice(b" --instrument --start-instrumentation ");
    } else {
        for &byte in cmake_cmd {
            if byte == b'$' {
                ninja.0.push(b'$');
            }
            ninja.0.push(byte);
        }
        ninja
            .0
            .extend_from_slice(b" -E __instrument --start-instrumentation ");
    }
    let build = path::from_native_cmake(build_dir);
    escape_ninja_command_arg(commands, &build, &mut ninja.0);
    ninja
        .0
        .extend_from_slice(b"\n  description = Collecting build metrics\n  restat = 1\n");
}

fn insert_rerun_input(buf: &mut Vec<u8>, start: usize, node: &BString) {
    const MARKER: &[u8] = b": RERUN_CMAKE";
    let Some(tail) = buf.get(start..) else {
        return;
    };
    let Some(offset) = tail
        .windows(MARKER.len())
        .position(|window| window == MARKER)
    else {
        return;
    };
    let insert_at = start + offset + MARKER.len();
    let mut encoded = Vec::with_capacity(node.len() + 1);
    encoded.push(b' ');
    for &byte in node.as_slice() {
        match byte {
            b'$' | b' ' | b':' | b'\n' => encoded.extend_from_slice(&[b'$', byte]),
            b'|' => encoded.extend_from_slice(b"${ninja_pipe}"),
            _ => encoded.push(byte),
        }
    }
    buf.splice(insert_at..insert_at, encoded);
}

#[cfg(test)]
mod manifest_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod windows_tests;

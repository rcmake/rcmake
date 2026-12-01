//! Lower custom commands and attach target events to build recipes.

use std::cell::RefCell;

use indexmap::{IndexMap, IndexSet};
use wefti_base::{BString, ByteSlice, list, path_lex::Lexical, truth};
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_genex::{ConfigId, EvalContext, EvalSite, evaluate_diagnostics, parse};
use wefti_model::{
    BT, CommandId, CustomCommand, CustomCommandKind, DirId, GeneratorKind, ProjectModel, Target,
    TargetEvent, TargetId, TargetKind,
};

use super::graph::push;
use super::shell::{direct, make_custom};
use super::{build_relative, compute_artifacts, definition, join};
use crate::ide::{IdeCustomPhase, IdeCustomStep};
use crate::sources::{self, SourcePaths, absolute_path};
use crate::usage::{ModelGenexHost, ObjectPaths, UsageResolver, handle};
use crate::{ArtifactSet, BuildStep, CrossConfiguration, CustomStep, ResolveError, ResolvedTarget};

mod attachments;
mod depfile;
mod outputs;

pub(crate) use outputs::checked_command_outputs;

pub(super) struct Commands<'a> {
    model: &'a ProjectModel,
    targets: &'a IndexMap<TargetId, &'a ResolvedTarget>,
    objects: ObjectPaths<'a>,
    config: &'a ConfigId,
    cross: Option<CrossConfiguration<'a>>,
    /// Steps by every path they write: `OUTPUT` and `BYPRODUCTS`.
    outputs: IndexMap<BString, usize>,
    /// Steps by the `OUTPUT` paths only. The dependency trace follows these paths and
    /// no byproduct (`cmSourceFile` lookup by output kind).
    real_outputs: IndexMap<BString, usize>,
    file_outputs: IndexMap<BString, usize>,
    dir_outputs: IndexMap<DirId, IndexSet<BString>>,
    /// Targets that own a byproduct of a utility or build event command, by the directory of
    /// the command and the build-relative path.
    pub(super) byproduct_owners: IndexMap<(DirId, BString), TargetId>,
    attachments: attachments::Attachments,
    trace_inputs: Vec<Vec<(BString, Option<BString>)>>,
    pub(super) codegen: IndexSet<usize>,
    pub(super) native_steps: IndexSet<usize>,
    pub(super) owners: IndexMap<usize, crate::CustomOutputOwners>,
    dependencies: Vec<IndexSet<TargetId>>,
    command_steps: IndexMap<CommandId, usize>,
    step_has_output: IndexSet<usize>,
    /// Targets that each command names (`cmCustomCommandGenerator::GetUtilities`
    /// and target `DEPENDS`), imported targets and the owning target included.
    pub(super) utilities: std::sync::Mutex<IndexMap<CommandId, crate::CommandUtilities>>,
}

/// Combine the errors of several commands into one error, in order.
pub(crate) fn combine_errors(errors: Vec<ResolveError>) -> Result<(), ResolveError> {
    command_result((), errors)
}

/// Evaluate generator expressions in custom commands and custom targets before
/// reporting missing target sources (`cmGlobalGenerator::TraceDependencies` vs
/// `CheckTargetsForMissingSources`).
pub(crate) fn validate_custom_commands(
    model: &ProjectModel,
    paths: &SourcePaths<'_>,
    resolved: &IndexMap<TargetId, ResolvedTarget>,
    config: &ConfigId,
) -> Result<(), ResolveError> {
    let target_refs: IndexMap<TargetId, &ResolvedTarget> =
        resolved.iter().map(|(&id, target)| (id, target)).collect();
    let mut usage = UsageResolver::with_source_paths(model, paths);
    let mut errors = Vec::new();
    let commands = Commands {
        model,
        targets: &target_refs,
        objects: ObjectPaths::new(target_refs.values().copied()),
        config,
        cross: None,
        outputs: IndexMap::new(),
        real_outputs: IndexMap::new(),
        file_outputs: IndexMap::new(),
        dir_outputs: IndexMap::new(),
        byproduct_owners: IndexMap::new(),
        attachments: attachments::Attachments::default(),
        trace_inputs: Vec::new(),
        codegen: IndexSet::new(),
        native_steps: IndexSet::new(),
        owners: IndexMap::new(),
        dependencies: Vec::new(),
        command_steps: IndexMap::new(),
        step_has_output: IndexSet::new(),
        utilities: std::sync::Mutex::default(),
    };
    for (id, command) in model.commands() {
        if let Err(error) = commands.lower_command(id, command, &mut usage) {
            errors.push(error);
        }
    }
    combine_errors(errors)
}

fn command_result<T>(result: T, errors: Vec<ResolveError>) -> Result<T, ResolveError> {
    combine(errors).map_or(Ok(result), Err)
}

/// Join errors in order. Return `None` when there is no error.
fn combine(errors: Vec<ResolveError>) -> Option<ResolveError> {
    let mut errors = errors.into_iter();
    let first = errors.next()?;
    if errors.len() == 0 {
        return Some(first);
    }
    let mut diagnostics = first.to_string();
    for error in errors {
        if !diagnostics.ends_with('\n') {
            diagnostics.push('\n');
        }
        diagnostics.push_str(&error.to_string());
    }
    Some(ResolveError::Message(diagnostics.into()))
}

/// One lowered custom command: its step, the targets that it depends on, and
/// its trace inputs. Each trace input is a file dependency and, for a relative
/// name, the binary-directory path that the dependency trace tries next.
type LoweredCommand = (
    CustomStep,
    IndexSet<TargetId>,
    Vec<(BString, Option<BString>)>,
);

impl<'a> Commands<'a> {
    pub(super) fn new(
        model: &'a ProjectModel,
        targets: &'a IndexMap<TargetId, &'a ResolvedTarget>,
        config: &'a ConfigId,
        cross: Option<CrossConfiguration<'a>>,
        usage: &mut UsageResolver<'_>,
        steps: &mut Vec<BuildStep>,
    ) -> Result<Self, ResolveError> {
        let mut commands = Self {
            model,
            targets,
            objects: ObjectPaths::new(targets.values().copied()),
            config,
            cross,
            outputs: IndexMap::new(),
            real_outputs: IndexMap::new(),
            file_outputs: IndexMap::new(),
            dir_outputs: IndexMap::new(),
            byproduct_owners: attachments::byproduct_owners(model, config, usage)?,
            attachments: attachments::Attachments::default(),
            trace_inputs: Vec::new(),
            codegen: IndexSet::new(),
            native_steps: IndexSet::new(),
            owners: IndexMap::new(),
            dependencies: Vec::new(),
            command_steps: IndexMap::new(),
            step_has_output: IndexSet::new(),
            utilities: std::sync::Mutex::default(),
        };
        let mut errors = Vec::new();
        for (id, command) in model
            .commands()
            .filter(|(_, command)| command.kind == CustomCommandKind::Output)
        {
            // CMake reports the errors of every command, not only of the first one.
            let (step, dependencies, trace_inputs) =
                match commands.lower_command(id, command, usage) {
                    Ok(lowered) => lowered,
                    Err(error) => {
                        errors.push(error);
                        continue;
                    }
                };
            let index = steps.len();
            if !commands
                .attachments
                .register(model, (id, command), usage.source_paths(), index)
            {
                continue;
            }
            commands.command_steps.insert(id, index);
            if !step.outputs.is_empty() || !step.byproducts.is_empty() {
                commands.step_has_output.insert(index);
            }
            let shared_output = commands.shared_output(id);
            let key = format!("_WEFTI_CUSTOM_COMMAND_{}_DEPENDS_EXPLICIT_ONLY", id.index());
            let explicit_only = model
                .dir(command.dir)
                .props
                .get(key.as_bytes())
                .is_some_and(|value| truth::is_on(value));
            commands.owners.insert(
                index,
                crate::CustomOutputOwners {
                    command: id,
                    targets: IndexSet::new(),
                    explicit_only,
                    shared_output,
                },
            );
            if shared_output && commands.is_cross() {
                commands.native_steps.insert(index);
            }
            if command.codegen {
                commands.codegen.insert(index);
            }
            let dir_entry = commands.dir_outputs.entry(command.dir).or_default();
            for path in step.outputs.iter().chain(&step.byproducts) {
                commands.outputs.entry(path.clone()).or_insert(index);
                dir_entry.insert(absolute_path(&model.dir(DirId::ROOT).binary_dir, path));
            }
            for path in &step.outputs {
                commands.real_outputs.entry(path.clone()).or_insert(index);
                commands.file_outputs.entry(path.clone()).or_insert(index);
            }
            commands.trace_inputs.push(trace_inputs);
            commands.dependencies.push(dependencies);
            push(steps, BuildStep::Custom(step));
        }
        command_result(commands, errors)
    }

    /// The step that writes `path` as an `OUTPUT` or as a `BYPRODUCT`.
    pub(super) fn producer(&self, path: &BString) -> Option<usize> {
        self.outputs.get(path).copied()
    }

    /// The step that writes `path` as an `OUTPUT`. A byproduct has no producer here.
    pub(super) fn output_producer(&self, path: &BString) -> Option<usize> {
        self.real_outputs.get(path).copied()
    }

    pub(super) fn file_producer(&self, path: &BString) -> Option<usize> {
        self.file_outputs.get(path).copied()
    }

    pub(super) fn main_source(
        &self,
        index: usize,
        paths: Option<&SourcePaths<'_>>,
    ) -> Option<BString> {
        let command = self.model.command(self.owners.get(&index)?.command)?;
        let main = command.main_dependency.as_ref()?;
        let dir = self.model.dir(command.dir);
        let source = paths
            .and_then(|paths| paths.find(dir, main))
            .unwrap_or_else(|| absolute_path(&dir.source_dir, main));
        let path = build_relative(self.model, &Lexical::new(&source).normalize());
        (self.source_attachment(command.dir, &path) == Some(index)).then_some(source)
    }

    pub(super) fn source_attachment(&self, dir: DirId, path: &BString) -> Option<usize> {
        self.attachments.get(dir, path)
    }

    fn shared_output(&self, id: CommandId) -> bool {
        self.cross
            .as_ref()
            .is_some_and(|cross| cross.shared_outputs.contains(&id))
    }

    fn is_cross(&self) -> bool {
        self.cross
            .as_ref()
            .is_some_and(|cross| cross.command != self.config)
    }

    fn lower_command(
        &self,
        id: CommandId,
        command: &CustomCommand,
        usage: &mut UsageResolver<'_>,
    ) -> Result<LoweredCommand, ResolveError> {
        let binary = &self.model.dir(command.dir).binary_dir;
        let artifact_dependencies = RefCell::new(IndexSet::new());
        let paths = usage.source_paths();
        let command_config = self
            .cross
            .as_ref()
            .map_or(self.config, |cross| cross.command);
        let argument_config = if self.shared_output(id) {
            command_config
        } else {
            self.config
        };
        let mut eval =
            CommandEvaluation::new(self.model, command, command_config, self.config, usage);
        eval.host = eval.host.with_object_paths(&self.objects);
        let outputs = eval.paths(binary, &command.outputs)?;
        let byproducts = eval.paths(binary, &command.byproducts)?;
        eval.context.config = argument_config.clone();
        let working_dir = eval.optional(&command.working_directory)?.map_or_else(
            || binary.clone(),
            |dir| {
                if dir.is_empty() {
                    binary.clone()
                } else {
                    super::collapse(binary, &dir)
                }
            },
        );
        let ninja_posix = self.model.generator.is_some_and(GeneratorKind::is_ninja)
            && !super::shell::windows_host(self.model, command.dir);
        let working_dir = (!working_dir.is_empty()
            && (ninja_posix || working_dir != self.model.dir(DirId::ROOT).binary_dir))
            .then_some(working_dir);
        let comment = eval.optional(&command.comment)?;
        let depfile = eval
            .optional(&command.depfile)?
            .filter(|path| !path.is_empty());
        let mut dependencies = IndexSet::new();
        let mut depends = Vec::new();
        eval.host.artifact_dependencies = Some(&artifact_dependencies);
        eval.host.warning_site = Some(command.backtrace.clone());

        let cmp0212 = command.policies.get(PolicyId::new(212));
        let mut target_dependencies = IndexSet::new();
        let mut depends_cross = IndexSet::new();
        let mut depends_local = IndexSet::new();
        let mut trace_map: std::collections::BTreeMap<BString, (BString, Option<BString>)> =
            std::collections::BTreeMap::new();
        // `cmCustomCommand::SetMainDependency` prepends `MAIN_DEPENDENCY` before
        // explicit `DEPENDS`, preserving list order and multiplicity for Ninja
        // inputs while feeding the trace queue sorted, unique evaluated spellings
        // (`cmTargetTraceDependencies::CheckCustomCommand`).
        if let Some(main_dep) = &command.main_dependency {
            for dep in list::split(&eval.value(main_dep)?, list::Empty::Drop) {
                depends.push(self.resolve_file_dependency(
                    command.dir,
                    &dep,
                    paths,
                    &outputs,
                    &mut trace_map,
                ));
            }
        }
        for dep in command.depends.iter().map(|entry| &entry.value) {
            for dep in list::split(&eval.value(dep)?, list::Empty::Drop) {
                if let Some(path) = self.dependency_path(
                    command.dir,
                    &dep,
                    cmp0212,
                    paths,
                    command_config,
                    &outputs,
                    &mut target_dependencies,
                    (&mut depends_cross, &mut depends_local),
                    &mut trace_map,
                    command_target(command),
                ) {
                    depends.push(path);
                }
            }
        }
        for dep in command.implicit_depends.iter().map(|(_, file)| file) {
            for dep in list::split(&eval.value(dep)?, list::Empty::Drop) {
                let path = self.resolve_file_dependency(
                    command.dir,
                    &dep,
                    paths,
                    &outputs,
                    &mut trace_map,
                );
                if !depends.contains(&path) {
                    depends.push(path);
                }
            }
        }
        let trace_inputs: Vec<(BString, Option<BString>)> = trace_map.into_values().collect();
        let mut invocations = Vec::new();
        // Errors and warnings of the arguments, in evaluation order, as CMake reports them.
        let mut errors = Vec::new();
        let mut failed = false;
        let warnings = std::rc::Rc::new(RefCell::new(Vec::new()));
        eval.host.deferred_warnings = Some(warnings.clone());
        let take_warnings = |errors: &mut Vec<ResolveError>| {
            errors.extend(warnings.borrow_mut().drain(..).map(ResolveError::Message));
        };
        for line in &command.command_lines {
            let mut argv = Vec::new();
            for (index, arg) in line.iter().enumerate() {
                eval.context.config = if index == 0 {
                    command_config
                } else {
                    argument_config
                }
                .clone();
                let value = eval.value(arg);
                take_warnings(&mut errors);
                let mut value = match value {
                    Ok(value) => value,
                    Err(error) => {
                        errors.push(error);
                        failed = true;
                        continue;
                    }
                };
                if self.model.generator == Some(GeneratorKind::NinjaMultiConfig) {
                    // `CMAKE_CFG_INTDIR` is `${CONFIGURATION}` with this generator.
                    value = expand_cfg_intdir(&value, &eval.context.config);
                }
                if command.command_expand_lists {
                    argv.extend(list::split(&value, list::Empty::Drop));
                } else {
                    argv.push(value);
                }
            }
            if failed {
                continue;
            }
            let Some(program) = argv.first_mut().filter(|program| !program.is_empty()) else {
                continue;
            };
            if let Some(id) = self.model.find_target(command.dir, program)
                && let Some(target) = self
                    .model
                    .target(id)
                    .filter(|target| target.kind == TargetKind::Executable)
                && let Some(file) = self.artifact(id, target, command_config)
            {
                artifact_dependencies
                    .borrow_mut()
                    .insert((id, command_config.clone()));
                let crosscompiling = definition(self.model, command.dir, b"CMAKE_CROSSCOMPILING")
                    .is_some_and(|value| truth::is_on(value));
                let emulator = target.props.get(b"CROSSCOMPILING_EMULATOR");
                if target.is_imported() || emulator.is_some() || !crosscompiling {
                    *program = file;
                }
                if !target.is_imported()
                    && crosscompiling
                    && let Some(emulator) = emulator
                {
                    eval.context.config = command_config.clone();
                    let emulator = eval.value(emulator)?;
                    argv.splice(0..0, list::split(&emulator, list::Empty::Drop));
                }
            }
            let invocation = if ninja_posix {
                super::shell::ninja_custom(argv, working_dir.clone(), command.verbatim)
            } else if self.model.generator == Some(GeneratorKind::UnixMakefiles) {
                make_custom(argv, working_dir.clone(), command.verbatim)
            } else if self.model.generator == Some(GeneratorKind::NMakeMakefiles) {
                super::shell::nmake_custom(argv, working_dir.clone())
            } else {
                direct(argv, working_dir.clone())
            };
            invocations.push(invocation);
        }
        take_warnings(&mut errors);
        if failed {
            return Err(
                combine(errors).unwrap_or_else(|| ResolveError::Message(BString::default()))
            );
        }
        eval.host
            .write_warnings(errors.into_iter().map(|warning| warning.to_string().into()));
        eval.host.deferred_warnings = None;
        let mut artifact_dependencies = artifact_dependencies.into_inner();
        {
            let mut utilities = self
                .utilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let utilities = utilities.entry(id).or_default();
            utilities
                .commands
                .extend(artifact_dependencies.iter().map(|(target, _)| *target));
            utilities.depends.extend(depends_cross.iter().cloned());
            utilities
                .depends_local
                .extend(depends_local.iter().copied());
        }
        let mut next = 0;
        while let Some((id, config)) = artifact_dependencies.get_index(next).cloned() {
            next += 1;
            let Some(target) = self
                .model
                .target(id)
                .filter(|_| Some(id) != command_target(command) || &config != self.config)
            else {
                continue;
            };
            if target.is_imported() {
                artifact_dependencies.extend(target.utility_deps.iter().filter_map(|entry| {
                    let dependency = self.model.find_target(target.dir, &entry.value)?;
                    Some((dependency, config.clone()))
                }));
                continue;
            }
            target_dependencies.insert((id, config.clone()));
        }
        dependencies.extend(
            target_dependencies
                .iter()
                .filter(|(_, config)| config == self.config)
                .map(|(id, _)| *id),
        );
        let relative = |paths: Vec<BString>| {
            paths
                .into_iter()
                .map(|path| build_relative(self.model, &path))
                .collect::<IndexSet<_>>()
                .into_iter()
                .collect()
        };
        let symbolic = |output: &BString| {
            let dir = self.model.dir(command.dir);
            paths
                .map_or_else(
                    || sources::properties(dir, output),
                    |paths| paths.properties(dir, output),
                )
                .get(b"SYMBOLIC")
                .is_some_and(|value| truth::is_on(value))
        };
        let symbolic_outputs = relative(
            outputs
                .iter()
                .filter(|output| symbolic(output))
                .cloned()
                .collect(),
        );
        let symbolic = outputs.first().is_some_and(symbolic);
        let depfile = depfile.map(|path| self.depfile(command, &path, &outputs, &mut invocations));
        if let Some(path) = depfile
            .as_ref()
            .filter(|path| path.starts_with(b"CMakeFiles/d/"))
            && let Some(paths) = paths
        {
            let parent = join(
                &self.model.dir(DirId::ROOT).binary_dir,
                Lexical::new(path).parent(),
            );
            paths
                .host
                .create_dir_all(&wefti_host::path::to_native(&parent))
                .map_err(|error| {
                    ResolveError::Message(
                        format!("Cannot create depfile directory {parent}: {error}").into(),
                    )
                })?;
        }
        let mut step = CustomStep {
            outputs: relative(outputs),
            byproducts: relative(byproducts),
            depends: depends.into_iter().collect(),
            invocations,
            comment,
            depfile,
            uses_terminal: command.uses_terminal,
            job_pool: command.job_pool.clone(),
            symbolic,
            symbolic_outputs,
            target_dependencies: target_dependencies.into_iter().collect(),
        };
        step.byproducts.retain(|path| !step.outputs.contains(path));
        Ok((step, dependencies, trace_inputs))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Custom dependency resolution carries directory, policy, config, and output context."
    )]
    fn dependency_path(
        &self,
        dir: DirId,
        dep: &BString,
        cmp0212: PolicyStatus,
        paths: Option<&SourcePaths<'_>>,
        command_config: &ConfigId,
        own_outputs: &[BString],
        dependencies: &mut IndexSet<(TargetId, ConfigId)>,
        (depends_cross, depends_local): (
            &mut IndexSet<(TargetId, BString)>,
            &mut IndexSet<TargetId>,
        ),
        trace_map: &mut std::collections::BTreeMap<BString, (BString, Option<BString>)>,
        own_target: Option<TargetId>,
    ) -> Option<BString> {
        let name = Lexical::new(dep).filename();
        let is_full = paths.map_or_else(
            || crate::usage::paths::full_path_for_model(self.model, dir, dep),
            |paths| crate::usage::paths::full_path_for_host(self.model, dir, paths.host, dep),
        );
        if !name.is_empty() {
            let mut found = self.model.find_target(dir, name);
            if found.is_none() && (is_full || cmp0212 != PolicyStatus::New) {
                let exe_suffix = definition(self.model, dir, b"CMAKE_EXECUTABLE_SUFFIX")
                    .filter(|suffix| !suffix.is_empty())
                    .map(|suffix| suffix.as_slice());
                if let Some(stripped) = exe_suffix
                    .and_then(|suffix| name.strip_suffix(suffix))
                    .or_else(|| name.strip_suffix(b".exe"))
                {
                    found = self.model.find_target(dir, stripped);
                }
            }
            if let Some(id) = found
                && let Some(target) = self.model.target(id)
            {
                let full_path_mismatch = if is_full {
                    let target_dir = if matches!(
                        target.kind,
                        TargetKind::Executable
                            | TargetKind::StaticLibrary
                            | TargetKind::SharedLibrary
                            | TargetKind::ModuleLibrary
                            | TargetKind::UnknownLibrary
                    ) {
                        self.artifact(id, target, command_config)
                            .map(|path| super::collapse(b"", Lexical::new(&path).parent()))
                            .unwrap_or_default()
                    } else {
                        BString::default()
                    };
                    let dep_dir = super::collapse(b"", Lexical::new(dep).parent());
                    target_dir.is_empty() || dep_dir != target_dir
                } else {
                    false
                };
                if !full_path_mismatch {
                    dependencies.insert((id, command_config.clone()));
                    if is_full {
                        depends_local.insert(id);
                    } else {
                        depends_cross.insert((id, dep.clone()));
                    }
                    // `cmLocalGenerator::GetRealDependency`: an INTERFACE library
                    // has no file on which to depend. Without a build-system
                    // presence it also has no target node, so it contributes the
                    // target-level dependency only.
                    if target.kind == TargetKind::InterfaceLibrary
                        && !self.model.is_in_build_system(target)
                    {
                        return None;
                    }
                    return Some(self.artifact(id, target, command_config).map_or_else(
                        || {
                            if command_config == self.config {
                                target.name.clone()
                            } else {
                                [target.name.as_slice(), b":", &command_config.0]
                                    .concat()
                                    .into()
                            }
                        },
                        |path| build_relative(self.model, &path),
                    ));
                }
            }
        }
        let input = self.resolve_file_dependency(dir, dep, paths, own_outputs, trace_map);
        // A full path of a byproduct of a utility or event command in this directory names
        // the owner of the byproduct as a utility. A relative name does not.
        if is_full
            && let Some(&owner) = self
                .byproduct_owners
                .get(&(dir, input.clone()))
                .filter(|&&owner| Some(owner) != own_target)
        {
            dependencies.insert((owner, command_config.clone()));
            depends_local.insert(owner);
        }
        Some(input)
    }

    fn resolve_file_dependency(
        &self,
        dir_id: DirId,
        dep: &BString,
        paths: Option<&SourcePaths<'_>>,
        own_outputs: &[BString],
        trace_map: &mut std::collections::BTreeMap<BString, (BString, Option<BString>)>,
    ) -> BString {
        let file_input = self.file_dependency(dir_id, dep, paths, own_outputs);
        // `cmTargetTraceDependencies::FollowName` checks the raw name first and
        // only falls back to the current binary directory if the first lookup
        // finds no producer.
        let fallback = if !crate::file_is_full_path(dep) && !Lexical::new(dep).absolute() {
            let binary = absolute_path(&self.model.dir(dir_id).binary_dir, dep);
            let binary_rel = build_relative(self.model, &binary);
            (binary_rel != file_input).then_some(binary_rel)
        } else {
            None
        };
        trace_map
            .entry(dep.clone())
            .or_insert_with(|| (file_input.clone(), fallback));
        file_input
    }

    fn file_dependency(
        &self,
        dir_id: DirId,
        dep: &BString,
        paths: Option<&SourcePaths<'_>>,
        own_outputs: &[BString],
    ) -> BString {
        if crate::file_is_full_path(dep) || Lexical::new(dep).absolute() {
            return build_relative(self.model, &Lexical::new(dep).normalize());
        }
        let dir = self.model.dir(dir_id);
        let source = absolute_path(&dir.source_dir, dep);
        let binary = absolute_path(&dir.binary_dir, dep);
        let source_exists = paths.is_some_and(|paths| {
            paths
                .host
                .metadata(
                    &wefti_host::path::to_native(&source),
                    wefti_host::Follow::Yes,
                )
                .is_ok()
        });
        let known_extension =
            sources::is_known_extension(self.model, dir_id, Lexical::new(dep).filename());
        let src_entry = dir.source_props.get_full(&source);
        // `cmSourceFileLocation::UpdateExtension` resolves unknown extensions
        // that exist in the source tree to `source_dir` before matching against
        // registered directory sources (`cmLocalGenerator::GetRealFileDependency`).
        if !known_extension && source_exists {
            if let Some((_, _, src_props)) = src_entry
                && let Some(location) = src_props.get(b"\0wefti-source-location")
            {
                return build_relative(self.model, location);
            }
            return build_relative(self.model, &source);
        }
        let bin_entry = dir.source_props.get_full(&binary);
        let binary_registered_output = !own_outputs.iter().any(|output| output == &binary)
            && (bin_entry.is_some()
                || dir.generated_sources.contains(&binary)
                || paths.is_some_and(|paths| paths.is_custom_output_in_dir(dir_id, &binary))
                || self
                    .dir_outputs
                    .get(&dir_id)
                    .is_some_and(|outputs| outputs.contains(&binary)));
        if let Some((src_idx, _, src_props)) = src_entry
            && bin_entry.is_none_or(|(bin_idx, _, _)| src_idx <= bin_idx)
        {
            if let Some(location) = src_props.get(b"\0wefti-source-location") {
                return build_relative(self.model, location);
            }
            if src_props
                .get(b"\0wefti-source-binary-alternative")
                .is_none()
            {
                return build_relative(self.model, &source);
            }
            if src_props
                .get(b"GENERATED")
                .is_some_and(|value| truth::is_on(value))
                || binary_registered_output
            {
                return build_relative(self.model, &binary);
            }
            return build_relative(self.model, if source_exists { &source } else { &binary });
        }
        let source_rel = build_relative(self.model, &source);
        if self.source_attachment(dir_id, &source_rel).is_some() {
            return source_rel;
        }
        if binary_registered_output {
            return build_relative(self.model, &binary);
        }
        if source_exists {
            return source_rel;
        }
        build_relative(self.model, &binary)
    }

    fn artifact(&self, id: TargetId, target: &Target, config: &ConfigId) -> Option<BString> {
        self.targets
            .get(&id)
            .filter(|resolved| resolved.config == *config)
            .and_then(|resolved| resolved.artifacts.file.clone())
            .or_else(|| compute_artifacts(self.model, target, config).file)
            .map(|path| join(&self.model.dir(DirId::ROOT).binary_dir, &path))
    }

    pub(super) fn events(
        &self,
        id: TargetId,
        events: &[Option<TargetEvent>],
        usage: &mut UsageResolver<'_>,
        (steps, dependencies, roots): (
            &mut IndexSet<usize>,
            &mut IndexSet<TargetId>,
            &mut TraceRoots,
        ),
        mut ide_steps: Option<&mut Vec<IdeCustomStep>>,
    ) -> Result<CustomStep, ResolveError> {
        let mut recipe = CustomStep::default();
        for &event in events {
            let kind = event.map_or(CustomCommandKind::Utility(id), |event| {
                CustomCommandKind::TargetEvent { target: id, event }
            });
            for (command_id, command) in self
                .model
                .commands()
                .filter(|(_, command)| command.kind == kind)
            {
                let shared = self.shared_output(command_id);
                if event.is_some() && shared && self.is_cross() {
                    continue;
                }
                let (mut step, command_deps, trace_inputs) =
                    self.lower_command(command_id, command, usage)?;
                // Target events can become link invocations, which allow inline files.
                if event.is_some()
                    && self.model.generator == Some(GeneratorKind::NMakeMakefiles)
                    && step.invocations.iter().any(|invocation| {
                        invocation.shell().contains(&b'\n')
                            || invocation
                                .working_dir
                                .as_ref()
                                .is_some_and(|dir| dir.contains(&b'\n'))
                    })
                {
                    return Err(ResolveError::Message(
                        "A custom command in an NMake recipe contains a line feed.".into(),
                    ));
                }
                if event.is_none()
                    && self.model.generator.is_some_and(GeneratorKind::is_ninja)
                    && let Some(target) = self.model.target(id)
                {
                    // The utility command writes the symbolic `<dir>/CMakeFiles/<name>`.
                    let binary = &self.model.dir(command.dir).binary_dir;
                    let name = [b"CMakeFiles/", target.name.as_slice()].concat();
                    let mut output = command_path(self.model, binary, &name);
                    if self.model.generator == Some(GeneratorKind::NinjaMultiConfig) && !shared {
                        output.push(b'-');
                        output.extend_from_slice(&self.config.0);
                    }
                    step.outputs.push(output);
                }
                dependencies.extend(command_deps);
                let producers: Vec<_> = trace_inputs
                    .iter()
                    .filter_map(|(primary, fallback)| {
                        self.output_producer(primary)
                            .or_else(|| fallback.as_ref().and_then(|alt| self.output_producer(alt)))
                    })
                    .collect();
                if event.is_some() {
                    roots.events.extend(producers.iter().copied());
                } else {
                    roots.utility.extend(producers.iter().copied());
                }
                self.add_producers(producers, steps, dependencies)?;
                if let Some(steps) = &mut ide_steps {
                    let phase = match event {
                        None => IdeCustomPhase::Rule,
                        Some(TargetEvent::PreBuild) => IdeCustomPhase::PreBuild,
                        Some(TargetEvent::PreLink) => IdeCustomPhase::PreLink,
                        Some(TargetEvent::PostBuild) => IdeCustomPhase::PostBuild,
                    };
                    steps.push(ide_custom_step(self.model, &step, phase, event.is_none()));
                }
                if event.is_some()
                    && let (Some(existing), Some(comment)) = (&mut recipe.comment, &step.comment)
                {
                    existing.extend_from_slice(b"; ");
                    existing.extend_from_slice(comment);
                }
                if event.is_some()
                    && self.model.generator.is_some_and(GeneratorKind::is_ninja)
                    && !super::shell::windows_host(self.model, command.dir)
                    && let [first, rest @ ..] = step.invocations.as_slice()
                    && !rest.is_empty()
                    && rest.iter().all(|cmd| cmd.working_dir == first.working_dir)
                {
                    let shells: Vec<_> = step.invocations.iter().map(|cmd| cmd.shell()).collect();
                    let shell = shells
                        .iter()
                        .map(|shell| shell.as_ref())
                        .collect::<Vec<&[u8]>>()
                        .join(b" && ".as_slice());
                    let mut invocation = super::shell::command(shell.into());
                    invocation.working_dir.clone_from(&first.working_dir);
                    step.invocations = vec![invocation];
                }
                merge(&mut recipe, step);
            }
        }
        Ok(recipe)
    }

    pub(super) fn add_producers(
        &self,
        producers: impl IntoIterator<Item = usize>,
        steps: &mut IndexSet<usize>,
        dependencies: &mut IndexSet<TargetId>,
    ) -> Result<(), ResolveError> {
        for index in producers {
            let mut pending = vec![(index, false)];
            let mut visiting = IndexSet::new();
            while let Some((step, traversed)) = pending.pop() {
                if steps.contains(&step) {
                    continue;
                }
                if traversed {
                    visiting.shift_remove(&step);
                    steps.insert(step);
                    dependencies.extend(self.dependencies.get(step).into_iter().flatten().copied());
                    continue;
                }
                if !visiting.insert(step) {
                    return Err(ResolveError::Message(
                        "Cycle in custom command outputs.".into(),
                    ));
                }
                pending.push((step, true));
                pending.extend(
                    self.input_producers(step)
                        .rev()
                        .map(|producer| (producer, false)),
                );
            }
        }
        Ok(())
    }

    fn input_producers(&self, step: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.trace_inputs
            .get(step)
            .into_iter()
            .flatten()
            .filter_map(move |(primary, fallback)| {
                self.output_producer(primary)
                    .or_else(|| fallback.as_ref().and_then(|alt| self.output_producer(alt)))
                    .filter(|&producer| producer != step)
            })
    }

    /// The custom command steps that the dependency trace of one target
    /// reaches, in the order of the `cmTargetTraceDependencies` queue.
    ///
    /// The queue starts with the producers of the `DEPENDS` of the target
    /// event commands, then the commands of the target sources. The utility
    /// command of a custom target is held by `CMakeFiles/<name>.rule`, which
    /// the queue reaches after these, so the producers of its `DEPENDS` come
    /// after the dependencies of the first queue entries.
    pub(super) fn ordered_source_steps(&self, roots: TraceRoots) -> IndexSet<usize> {
        let TraceRoots {
            events: mut steps,
            sources,
            utility,
        } = roots;
        steps.extend(sources);
        let first = steps.len();
        let mut next = 0;
        loop {
            if next == first {
                steps.extend(utility.iter().copied());
            }
            let Some(&step) = steps.get_index(next) else {
                break;
            };
            steps.extend(self.input_producers(step));
            next += 1;
        }
        steps
    }

    /// Attach custom commands traced across other configurations in multi-config
    /// generators (`cmTargetTraceDependencies`): commands that still produce
    /// outputs or byproducts in this configuration become build steps; commands
    /// whose outputs and byproducts are both empty still propagate their target
    /// utility dependencies.
    pub(super) fn add_traced_commands(
        &self,
        traced: &IndexSet<CommandId>,
        steps: &mut IndexSet<usize>,
        dependencies: &mut IndexSet<TargetId>,
    ) -> Result<(), ResolveError> {
        for command_id in traced {
            let Some(&step) = self.command_steps.get(command_id) else {
                continue;
            };
            if self.step_has_output.contains(&step) {
                self.add_producers([step], steps, dependencies)?;
            } else {
                dependencies.extend(self.dependencies.get(step).into_iter().flatten().copied());
            }
        }
        Ok(())
    }
}

/// The first custom command steps of the dependency trace of one target.
#[derive(Default)]
pub(super) struct TraceRoots {
    /// Producers of the `DEPENDS` of the `PRE_BUILD`, `PRE_LINK`, and
    /// `POST_BUILD` commands.
    pub(super) events: IndexSet<usize>,
    /// Commands of the target sources.
    pub(super) sources: IndexSet<usize>,
    /// Producers of the `DEPENDS` of the custom target command.
    pub(super) utility: IndexSet<usize>,
}

impl TraceRoots {
    pub(super) fn is_empty(&self) -> bool {
        self.events.is_empty() && self.sources.is_empty() && self.utility.is_empty()
    }
}

struct CommandEvaluation<'model, 'resolver> {
    context: EvalContext,
    host: ModelGenexHost<'model, 'resolver>,
}

impl<'model, 'resolver> CommandEvaluation<'model, 'resolver> {
    fn new(
        model: &ProjectModel,
        command: &CustomCommand,
        command_config: &ConfigId,
        output_config: &ConfigId,
        usage: &'resolver mut UsageResolver<'model>,
    ) -> Self {
        let target = command_target(command).map(handle);
        let mut host = usage.host(command.dir);
        host.current = target;
        let multi_config = model.generator == Some(GeneratorKind::NinjaMultiConfig);
        Self {
            context: EvalContext {
                config: output_config.clone(),
                head: target,
                current: target,
                site: EvalSite {
                    backtrace: command.backtrace.clone(),
                    property: None,
                },
                command_config: multi_config.then(|| command_config.clone()),
                output_config: multi_config.then(|| output_config.clone()),
                ..EvalContext::default()
            },
            host,
        }
    }

    fn value(&mut self, value: &[u8]) -> Result<BString, ResolveError> {
        if !value.windows(2).any(|pair| pair == b"$<") {
            return Ok(value.into());
        }
        let ast = parse(value)
            .map_err(|error| error.at(&self.context.site.backtrace, self.host.source_root()))?;
        evaluate_diagnostics(&ast, &self.context, &mut self.host)
            .map(|(value, _)| value)
            .or_else(|errors| {
                let diagnostics = errors
                    .into_iter()
                    .map(|error| {
                        error
                            .at(&self.context.site.backtrace, self.host.source_root())
                            .into()
                    })
                    .collect();
                command_result(BString::default(), diagnostics)
            })
    }

    fn optional(&mut self, value: &Option<BString>) -> Result<Option<BString>, ResolveError> {
        value.as_ref().map(|value| self.value(value)).transpose()
    }

    fn paths(
        &mut self,
        binary: &[u8],
        entries: &[BT<BString>],
    ) -> Result<Vec<BString>, ResolveError> {
        let mut paths = Vec::new();
        for entry in entries {
            let evaluated = self.value(&entry.value)?;
            paths.extend(
                list::split(&evaluated, list::Empty::Drop)
                    .into_iter()
                    .map(|path| Lexical::new(&join(binary, &path)).normalize()),
            );
        }
        Ok(paths)
    }
}

pub(super) fn ide_custom_step(
    model: &ProjectModel,
    step: &CustomStep,
    phase: IdeCustomPhase,
    always_run: bool,
) -> IdeCustomStep {
    let root = &model.dir(DirId::ROOT).binary_dir;
    let paths = |paths: &[BString]| paths.iter().map(|path| absolute_path(root, path)).collect();
    IdeCustomStep {
        phase,
        always_run,
        commands: step
            .invocations
            .iter()
            .map(|invocation| invocation.argv().to_vec())
            .collect(),
        working_dir: step
            .invocations
            .first()
            .and_then(|invocation| invocation.working_dir.clone())
            .unwrap_or_else(|| root.clone()),
        outputs: paths(&step.outputs),
        byproducts: paths(&step.byproducts),
        depends: paths(&step.depends),
        comment: step.comment.clone(),
    }
}

/// Warn about `DEPFILE` custom commands that depend on policy CMP0116.
///
/// The Ninja generators warn when the policy is not set and the command is in
/// a subdirectory, where the transformation changes the paths, or when
/// `CMAKE_POLICY_WARNING_CMP0116` is on.
pub(crate) fn warn_depfile_policy(model: &ProjectModel, host: &dyn wefti_host::Host) {
    if !model.generator.is_some_and(GeneratorKind::is_ninja) {
        return;
    }
    let policy = PolicyId::new(116);
    for (_, command) in model.commands() {
        if command
            .depfile
            .as_ref()
            .is_none_or(|depfile| depfile.is_empty())
            || command.policies.get(policy) != PolicyStatus::Warn
            || definition(model, command.dir, b"CMAKE_SUPPRESS_DEVELOPER_WARNINGS")
                .is_some_and(|value| truth::is_on(value))
        {
            continue;
        }
        let enabled = definition(model, command.dir, b"CMAKE_POLICY_WARNING_CMP0116")
            .is_some_and(|value| truth::is_on(value));
        if command.dir == DirId::ROOT && !enabled {
            continue;
        }
        let backtrace = super::listed_backtrace(&command.backtrace);
        let warning = wefti_diag::Diagnostic {
            annotations: None,
            kind: wefti_diag::MessageKind::AuthorWarning,
            effect: wefti_diag::Effect::None,
            category: Some(wefti_diag::DiagCategory::Policy),
            policy: Some(policy),
            location: wefti_diag::Location::Backtrace(backtrace),
            body: "Policy CMP0116 is not set: Ninja generators transform DEPFILEs from add_custom_command().  Run \"cmake --help-policy CMP0116\" for policy details.  Use the cmake_policy command to set the policy and suppress this warning.".into(),
        };
        host.write_out(
            wefti_host::Stream::Stderr,
            &wefti_diag::render(
                &warning,
                &wefti_diag::RenderOptions {
                    relative_base: Some(model.dir(DirId::ROOT).source_dir.clone()),
                    ..wefti_diag::RenderOptions::default()
                },
            ),
        );
    }
}

/// Replace the `${CONFIGURATION}` value of `CMAKE_CFG_INTDIR` with a
/// configuration name.
fn expand_cfg_intdir(value: &[u8], config: &ConfigId) -> BString {
    const INTDIR: &[u8] = b"${CONFIGURATION}";
    if value.find(INTDIR).is_none() {
        return value.into();
    }
    value.replace(INTDIR, &config.0).into()
}

fn command_target(command: &CustomCommand) -> Option<TargetId> {
    match command.kind {
        CustomCommandKind::Output => None,
        CustomCommandKind::TargetEvent { target, .. } | CustomCommandKind::Utility(target) => {
            Some(target)
        }
    }
}

pub(crate) fn command_outputs(
    model: &ProjectModel,
    command: &CustomCommand,
    config: &ConfigId,
    usage: &mut UsageResolver<'_>,
) -> Result<(Vec<BString>, Vec<BString>), ResolveError> {
    let mut eval = CommandEvaluation::new(model, command, config, config, usage);
    let binary = &model.dir(command.dir).binary_dir;
    Ok((
        eval.paths(binary, &command.outputs)?,
        eval.paths(binary, &command.byproducts)?,
    ))
}

pub(super) fn command_path(model: &ProjectModel, dir: &[u8], path: &[u8]) -> BString {
    build_relative(model, &join(dir, path))
}

fn merge(recipe: &mut CustomStep, step: CustomStep) {
    recipe.outputs.extend(step.outputs);
    recipe.byproducts.extend(step.byproducts);
    recipe.depends.extend(step.depends);
    recipe.invocations.extend(step.invocations);
    recipe.comment = recipe.comment.take().or(step.comment);
    recipe.depfile = recipe.depfile.take().or(step.depfile);
    recipe.uses_terminal |= step.uses_terminal;
    recipe.job_pool = recipe.job_pool.take().or(step.job_pool);
    recipe.symbolic |= step.symbolic;
    recipe.symbolic_outputs.extend(step.symbolic_outputs);
    recipe.target_dependencies.extend(step.target_dependencies);
}

pub(super) fn remove_own_outputs(recipe: &mut CustomStep) {
    recipe.outputs = unique(std::mem::take(&mut recipe.outputs));
    recipe
        .symbolic_outputs
        .retain(|path| recipe.outputs.contains(path));
    recipe.byproducts = unique(std::mem::take(&mut recipe.byproducts));
    recipe
        .byproducts
        .retain(|path| !recipe.outputs.contains(path));
    recipe
        .depends
        .retain(|path| !recipe.outputs.contains(path) && !recipe.byproducts.contains(path));
}

fn unique(values: Vec<BString>) -> Vec<BString> {
    values
        .into_iter()
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn attach_link_events(
    model: &ProjectModel,
    artifacts: &ArtifactSet,
    link: BuildStep,
    mut before: CustomStep,
    after: CustomStep,
    descriptions: &mut IndexMap<BString, BString>,
    link_event_byproducts: &mut IndexMap<BString, Vec<BString>>,
) -> BuildStep {
    let BuildStep::Link {
        step,
        inputs,
        implicit_inputs,
        invocations,
    } = link
    else {
        return link;
    };
    if model.generator.is_some_and(GeneratorKind::is_ninja)
        && (before.comment.is_some() || after.comment.is_some())
    {
        let link = BString::from(crate::progress::link_description(&step, &step.output));
        let description = [before.comment.as_ref(), Some(&link), after.comment.as_ref()]
            .into_iter()
            .flatten()
            .filter(|text| !text.is_empty())
            .map(|text| text.as_slice())
            .collect::<Vec<_>>()
            .join(b"; ".as_slice());
        descriptions.insert(step.output.clone(), description.into());
    }
    before.invocations.extend(invocations);
    merge(&mut before, after);

    // Keep link edges as `BuildStep::Link` even when attached target commands
    // declare `BYPRODUCTS` so objects stay in explicit inputs and linked
    // libraries stay in implicit inputs (`|`). Only fall back to a custom edge
    // when custom outputs or custom rule settings (`DEPFILE`, `USES_TERMINAL`,
    // `JOB_POOL`) require `CUSTOM_COMMAND`.
    if before.outputs.is_empty()
        && before.depfile.is_none()
        && !before.uses_terminal
        && before.job_pool.is_none()
    {
        let mut byproducts = unique(before.byproducts);
        byproducts.retain(|path| *path != step.output);
        if !byproducts.is_empty() {
            link_event_byproducts
                .entry(step.output.clone())
                .or_default()
                .extend(byproducts.iter().cloned());
        }
        let mut inputs = inputs;
        for dependency in before.depends {
            if !inputs.contains(&dependency)
                && !implicit_inputs.contains(&dependency)
                && dependency != step.output
                && !byproducts.contains(&dependency)
            {
                inputs.push(dependency);
            }
        }
        return BuildStep::Link {
            implicit_inputs,
            inputs,
            step,
            invocations: before.invocations,
        };
    }
    before
        .depends
        .splice(..0, inputs.into_iter().chain(implicit_inputs));
    before.outputs.insert(0, step.output);
    before.byproducts.extend(
        [
            &artifacts.soname_file,
            &artifacts.linker_file,
            &artifacts.import_file,
            &artifacts.pdb_file,
        ]
        .into_iter()
        .filter_map(Option::as_ref)
        .map(|path| build_relative(model, path)),
    );
    remove_own_outputs(&mut before);
    BuildStep::Custom(before)
}

#[cfg(test)]
mod tests {
    use wefti_genex::ConfigId;

    use super::expand_cfg_intdir;

    #[test]
    fn cfg_intdir_expands_to_the_configuration() {
        let config = ConfigId("Release".into());
        assert_eq!(
            expand_cfg_intdir(b"-DINTDIR=${CONFIGURATION}/x", &config),
            "-DINTDIR=Release/x"
        );
        assert_eq!(expand_cfg_intdir(b"plain", &config), "plain");
    }

    #[test]
    fn command_tool_orders_without_file_input_and_relative_output_wins_over_source()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::{Backtrace, PolicyMap};
        use wefti_host::PureHost;
        use wefti_model::{
            BT, CustomCommand, CustomCommandKind, DirId, GeneratorKind, ProjectModel, Target,
            TargetKind, TargetOrigin,
        };

        let host = PureHost::default();
        host.seed_file(Path::new("/src/tool.c"), b"int main(void) { return 0; }\n")?;
        host.seed_file(Path::new("/src/gen.hpp"), b"// source tree copy\n")?;
        host.seed_file(Path::new("/src/in.txt"), b"input\n")?;

        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("CMAKE_C_COMPILER".into(), "/usr/bin/cc".into());

        let mut tool = Target::new(
            "tool".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        tool.sources
            .push(BT::new("tool.c".into(), Backtrace::default()));
        model.add_target(tool)?;

        // Producer writes binary-dir `gen.hpp` while depending on its own relative `gen.hpp`
        // (which exists in `/src/gen.hpp`).
        let mut prod = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        prod.outputs
            .push(BT::new("gen.hpp".into(), Backtrace::default()));
        prod.depends
            .push(BT::new("gen.hpp".into(), Backtrace::default()));
        prod.command_lines
            .push(vec!["tool".into(), "in.txt".into()]);
        model.add_command(prod)?;

        // Consumer uses relative `DEPENDS gen.hpp` and `COMMAND tool`.
        let mut cons = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        cons.outputs
            .push(BT::new("out.txt".into(), Backtrace::default()));
        cons.depends
            .push(BT::new("gen.hpp".into(), Backtrace::default()));
        cons.command_lines.push(vec!["tool".into()]);
        model.add_command(cons)?;

        // Explicit `DEPENDS tool` establishes a file-level dependency on `tool`.
        let mut explicit = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        explicit
            .outputs
            .push(BT::new("explicit.txt".into(), Backtrace::default()));
        explicit
            .depends
            .push(BT::new("tool".into(), Backtrace::default()));
        explicit.command_lines.push(vec!["tool".into()]);
        model.add_command(explicit)?;

        let result = crate::resolve(&model, &host, &[ConfigId::default()])?;
        let graph = result.graphs.first().ok_or("missing build graph")?;
        let step_for = |output: &[u8]| {
            graph.steps.iter().find_map(|step| match step {
                crate::BuildStep::Custom(custom)
                    if custom.outputs.iter().any(|out| out.as_slice() == output) =>
                {
                    Some(custom)
                }
                _ => None,
            })
        };
        let prod_step = step_for(b"gen.hpp").ok_or("missing prod step")?;
        assert!(
            prod_step.depends.iter().any(|dep| dep == "/src/gen.hpp"),
            "producer must keep source-tree input: {:?}",
            prod_step.depends
        );
        assert!(
            !prod_step.depends.iter().any(|dep| dep == "tool"),
            "COMMAND tool must not add tool artifact to file depends: {:?}",
            prod_step.depends
        );
        assert!(
            !prod_step.target_dependencies.is_empty(),
            "COMMAND tool must still record target ordering"
        );

        let cons_step = step_for(b"out.txt").ok_or("missing cons step")?;
        assert!(
            cons_step.depends.iter().any(|dep| dep == "gen.hpp"),
            "relative DEPENDS must prefer declaring dir custom-command output over source tree: {:?}",
            cons_step.depends
        );
        assert!(
            !cons_step.depends.iter().any(|dep| dep == "tool"),
            "COMMAND tool must not insert tool file input: {:?}",
            cons_step.depends
        );

        let explicit_step = step_for(b"explicit.txt").ok_or("missing explicit step")?;
        assert!(
            explicit_step.depends.iter().any(|dep| dep == "tool"),
            "explicit DEPENDS tool must record file input: {:?}",
            explicit_step.depends
        );
        Ok(())
    }

    #[test]
    fn relative_unknown_ext_prefers_source_dir_and_traces_binary_producer_separately()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;

        use wefti_diag::{Backtrace, PolicyMap};
        use wefti_host::PureHost;
        use wefti_model::{
            BT, CustomCommand, CustomCommandKind, DirId, GeneratorKind, ProjectModel, Target,
            TargetKind, TargetOrigin,
        };

        let host = PureHost::default();
        host.seed_file(Path::new("/src/libclang.exports"), b"clang_getVersion\n")?;
        host.seed_file(Path::new("/src/test.qrc"), b"<RCC/>\n")?;

        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        model.mark_generated(DirId::ROOT, "/build/libclang.exports".into());

        // Custom command producing binary-dir `libclang.exports`.
        let mut prod = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        prod.outputs.push(BT::new(
            "/build/libclang.exports".into(),
            Backtrace::default(),
        ));
        prod.depends
            .push(BT::new("libclang.exports".into(), Backtrace::default()));
        prod.command_lines.push(vec![
            "/bin/cp".into(),
            "/src/libclang.exports".into(),
            "/build/libclang.exports".into(),
        ]);
        model.add_command(prod)?;

        // Another command depending on relative `libclang.exports` must resolve
        // the file input to `/src/libclang.exports` while tracing `prod`.
        let consumer_target = Target::new(
            "consumer".into(),
            TargetKind::Utility,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        let consumer_id = model.add_target(consumer_target)?;
        let mut util_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Utility(consumer_id),
            Backtrace::default(),
            PolicyMap::default(),
        );
        util_cmd
            .depends
            .push(BT::new("libclang.exports".into(), Backtrace::default()));
        util_cmd.command_lines.push(vec!["/bin/true".into()]);
        model.add_command(util_cmd)?;

        // MAIN_DEPENDENCY must precede explicit DEPENDS (preserving order and multiplicity)
        // and must not be pulled in via another command's file DEPENDS.
        let mut qrc_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            Backtrace::default(),
            PolicyMap::default(),
        );
        qrc_cmd
            .outputs
            .push(BT::new("/build/qrc_test.cpp".into(), Backtrace::default()));
        qrc_cmd.main_dependency = Some("/src/test.qrc".into());
        qrc_cmd.depends.push(BT::new(
            "/src/libclang.exports".into(),
            Backtrace::default(),
        ));
        qrc_cmd
            .depends
            .push(BT::new("/src/test.qrc".into(), Backtrace::default()));
        qrc_cmd.command_lines.push(vec!["/bin/true".into()]);
        model.add_command(qrc_cmd)?;

        let watcher_id = model.add_target(Target::new(
            "watcher".into(),
            TargetKind::Utility,
            TargetOrigin::Normal,
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        ))?;
        let mut watch_cmd = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Utility(watcher_id),
            Backtrace::default(),
            PolicyMap::default(),
        );
        watch_cmd
            .depends
            .push(BT::new("/src/test.qrc".into(), Backtrace::default()));
        watch_cmd.command_lines.push(vec!["/bin/true".into()]);
        model.add_command(watch_cmd)?;

        let result = crate::resolve(&model, &host, &[ConfigId::default()])?;
        let graph = result.graphs.first().ok_or("missing build graph")?;
        let prod_idx = graph
            .steps
            .iter()
            .position(|step| {
                matches!(
                    step,
                    crate::BuildStep::Custom(custom)
                        if custom.outputs.iter().any(|out| out == "libclang.exports")
                )
            })
            .ok_or("missing prod step")?;
        let qrc_idx = graph
            .steps
            .iter()
            .position(|step| {
                matches!(
                    step,
                    crate::BuildStep::Custom(custom)
                        if custom.outputs.iter().any(|out| out == "qrc_test.cpp")
                )
            })
            .ok_or("missing qrc step")?;
        if let crate::BuildStep::Custom(custom) = &graph.steps[qrc_idx] {
            assert_eq!(
                custom.depends,
                vec!["/src/test.qrc", "/src/libclang.exports", "/src/test.qrc"]
            );
        }
        let consumer_graph = graph
            .targets
            .iter()
            .find(|target| target.name == "consumer")
            .ok_or("missing consumer target")?;
        assert!(
            consumer_graph.steps.contains(&prod_idx),
            "consumer should trace binary producer of relative libclang.exports"
        );
        let consumer_util = consumer_graph
            .steps
            .iter()
            .filter_map(|&idx| match &graph.steps[idx] {
                crate::BuildStep::Custom(custom)
                    if custom
                        .outputs
                        .iter()
                        .any(|out| out == "CMakeFiles/consumer") =>
                {
                    Some(custom)
                }
                _ => None,
            })
            .next()
            .ok_or("missing consumer util step")?;
        assert_eq!(consumer_util.depends, vec!["/src/libclang.exports"]);
        let watcher_graph = graph
            .targets
            .iter()
            .find(|target| target.name == "watcher")
            .ok_or("missing watcher target")?;
        assert!(
            !watcher_graph.steps.contains(&qrc_idx),
            "DEPENDS on MAIN_DEPENDENCY must not pull in unrelated custom command"
        );
        Ok(())
    }
}

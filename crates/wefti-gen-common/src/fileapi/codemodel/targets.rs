//! Write target replies and assign their indexes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use wefti_base::{
    BString,
    hash::HashAlgo,
    list,
    path_lex::{Lexical, cmake_style},
    truth::is_on,
};
use wefti_diag::{Backtrace, Frame, FrameKind};
use wefti_genex::{ArtifactKind, ArtifactPart, EvalContext};
use wefti_host::path::{from_native_cmake, to_native};
use wefti_model::{DirId, Directory, GeneratorKind, ProjectModel, Target, TargetId, TargetKind};
use wefti_resolve::{
    ArtifactSet, LinkFragmentRole, LinkKind, ResolvedTarget, TargetMetadata, generator_rule_file,
    lower::{codemodel_link_flags, codemodel_runtime_link_fragments},
    relative_raw_link_paths,
    usage::UsageResolver,
};

use crate::{
    GenError,
    ide::{UtilityKind, project_roots, targets_for_root_indexed, utility_targets},
};

use super::super::{Bool, FileApi, Kind, Members, Object, Value, array, members, object, relative};
use super::{
    ConfigIndices, ProjectIndices, backtraces::Backtraces, file_prefix,
    includes::interface_includes, indices, installers, number, optional_array, projects::Project,
};

pub(super) struct TargetRef<'a> {
    pub(super) id: String,
    pub(super) target: &'a ResolvedTarget,
    pub(super) index: usize,
    dir_index: usize,
    project_index: usize,
    pub(super) abstract_target: bool,
}

#[derive(Clone, Default)]
pub(super) struct TargetIndexes {
    build_targets: Vec<usize>,
    abstract_targets: Vec<usize>,
}

impl TargetIndexes {
    pub(super) fn insert(&self, body: &mut Members) {
        indices(body, "targetIndexes", self.build_targets.iter().copied());
        indices(
            body,
            "abstractTargetIndexes",
            self.abstract_targets.iter().copied(),
        );
    }
}

pub(super) struct TargetReferences<'a> {
    pub(super) build: Vec<TargetId>,
    pub(super) abstract_targets: Vec<TargetId>,
    pub(super) identities: BTreeMap<TargetId, TargetRef<'a>>,
    /// Build target index of each utility slot, in slot order.
    pub(super) utility_indexes: Vec<usize>,
}

/// A target that an IDE generator creates in the top directory of a project
/// (`ALL_BUILD` and `ZERO_CHECK`).
pub(super) struct UtilitySlot {
    pub(super) name: BString,
    pub(super) kind: UtilityKind,
    pub(super) root: DirId,
}

impl<'a> TargetReferences<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect(
        model: &ProjectModel,
        build: &[u8],
        targets: Vec<&'a ResolvedTarget>,
        utilities: &[UtilitySlot],
        directories: &[(DirId, &Directory)],
        project_by_dir: &[usize],
        directory_targets: &mut [TargetIndexes],
        projects: &mut [Project],
    ) -> Self {
        enum Entry<'a> {
            Target(&'a ResolvedTarget),
            Utility(usize),
        }
        // `CodemodelConfig::DumpTargets` sorts every generator target by name,
        // the generator-provided targets too.
        let mut entries: Vec<(&[u8], usize, Entry<'a>)> = targets
            .into_iter()
            .map(|target| {
                (
                    target.metadata.name.as_slice(),
                    target.id.index(),
                    Entry::Target(target),
                )
            })
            .chain(
                utilities
                    .iter()
                    .enumerate()
                    .map(|(slot, utility)| (utility.name.as_slice(), slot, Entry::Utility(slot))),
            )
            .collect();
        wefti_base::sort::sort_by_dyn(&mut entries, &mut |a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut references = Vec::new();
        let mut build_count = 0;
        let mut abstract_refs = Vec::new();
        let mut identities = BTreeMap::new();
        let mut utility_indexes = vec![usize::MAX; utilities.len()];
        let directories_by_build: BTreeMap<_, _> = directories
            .iter()
            .enumerate()
            .map(|(index, (_, dir))| (dir.binary_dir.as_slice(), index))
            .collect();
        for (_, _, entry) in entries {
            let target = match entry {
                Entry::Target(target) => target,
                Entry::Utility(slot) => {
                    let Some(utility) = utilities.get(slot) else {
                        continue;
                    };
                    let dir_index = utility.root.index();
                    let (Some(&project_index), Some(directory)) = (
                        project_by_dir.get(dir_index),
                        directory_targets.get_mut(dir_index),
                    ) else {
                        continue;
                    };
                    let Some(project) = projects.get_mut(project_index) else {
                        continue;
                    };
                    directory.build_targets.push(build_count);
                    project.targets.build_targets.push(build_count);
                    if let Some(index) = utility_indexes.get_mut(slot) {
                        *index = build_count;
                    }
                    build_count += 1;
                    continue;
                }
            };
            let raw = model.target(target.id);
            let dir_index = raw
                .map(|raw| raw.dir.index())
                .or_else(|| {
                    directories_by_build
                        .get(target.metadata.binary_dir.as_slice())
                        .copied()
                })
                .filter(|&index| index < directories.len())
                .unwrap_or_default();
            let Some(&project_index) = project_by_dir.get(dir_index) else {
                continue;
            };
            let Some(directory_targets) = directory_targets.get_mut(dir_index) else {
                continue;
            };
            let Some(project) = projects.get_mut(project_index) else {
                continue;
            };
            let abstract_target = raw.map_or_else(
                || {
                    target.metadata.kind == TargetKind::InterfaceLibrary
                        && target.compile_units.is_empty()
                },
                |raw| !model.is_in_build_system(raw),
            );
            let index = if abstract_target {
                let index = abstract_refs.len();
                directory_targets.abstract_targets.push(index);
                project.targets.abstract_targets.push(index);
                abstract_refs.push(target.id);
                index
            } else {
                let index = build_count;
                build_count += 1;
                directory_targets.build_targets.push(index);
                project.targets.build_targets.push(index);
                references.push(target.id);
                index
            };
            let dir = relative(&target.metadata.binary_dir, build);
            let id = target_id(&target.metadata.name, &dir);
            identities.insert(
                target.id,
                TargetRef {
                    id,
                    target,
                    index,
                    dir_index,
                    project_index,
                    abstract_target,
                },
            );
        }
        Self {
            build: references,
            abstract_targets: abstract_refs,
            identities,
            utility_indexes,
        }
    }
}

pub(super) fn abstract_targets(
    model: &ProjectModel,
    config: &[u8],
    targets: &[&ResolvedTarget],
) -> Vec<ResolvedTarget> {
    let usage = UsageResolver::new(model);
    let config = wefti_genex::ConfigId(config.into());
    let resolved_ids: BTreeSet<_> = targets.iter().map(|target| target.id).collect();
    model
        .targets()
        .filter(|(id, raw)| !model.is_in_build_system(raw) && !resolved_ids.contains(id))
        .map(|(id, raw)| {
            let dir = model.dir(raw.dir);
            let artifact = |kind| usage.artifact(id, kind, ArtifactPart::Full, &config);
            let artifacts = if raw.is_imported()
                && matches!(
                    raw.kind,
                    TargetKind::Executable
                        | TargetKind::StaticLibrary
                        | TargetKind::SharedLibrary
                        | TargetKind::ModuleLibrary
                ) {
                ArtifactSet {
                    file: artifact(ArtifactKind::File),
                    import_file: has_import_library(model, raw, &config)
                        .then(|| artifact(ArtifactKind::ImportFile))
                        .flatten(),
                    ..Default::default()
                }
            } else {
                ArtifactSet::default()
            };
            ResolvedTarget {
                rust_main_crate_root: None,
                fortran: None,
                id,
                config: config.clone(),
                metadata: TargetMetadata {
                    name: raw.name.clone(),
                    kind: raw.kind,
                    source_dir: dir.source_dir.clone(),
                    binary_dir: dir.binary_dir.clone(),
                    backtrace: raw.backtrace.clone(),
                    folder: raw.props.get(b"FOLDER").cloned(),
                    exclude_from_all: false,
                    generator_provided: false,
                },
                artifacts,
                compile_groups: Vec::new(),
                compile_units: Vec::new(),
                link: None,
                dependencies: Vec::new(),
                cxx_modules: None,
                ide: None,
            }
        })
        .collect()
}

/// Return whether the platform gives `raw` an import library
/// (`cmGeneratorTarget::HasImportLibrary`). An `IMPORTED_IMPLIB` stub of a
/// Linux shared library is not an import library.
fn has_import_library(model: &ProjectModel, raw: &Target, config: &wefti_genex::ConfigId) -> bool {
    let set = |name: &[u8]| {
        model
            .definition(raw.dir, name)
            .is_some_and(|value| !value.is_empty() && !value.ends_with(b"-NOTFOUND"))
    };
    let exports = raw
        .props
        .get(b"ENABLE_EXPORTS")
        .is_some_and(|value| is_on(value));
    let shared = raw.kind == TargetKind::SharedLibrary;
    let executable_exports = raw.kind == TargetKind::Executable && exports;
    let dll_platform = model
        .definition(raw.dir, b"CMAKE_IMPORT_LIBRARY_SUFFIX")
        .is_some_and(|suffix| !suffix.is_empty());
    let aix = model
        .definition(raw.dir, b"CMAKE_SYSTEM_NAME")
        .is_some_and(|name| name == "AIX" || name == "OS400");
    let text_stubs = model
        .definition(raw.dir, b"APPLE")
        .is_some_and(|value| is_on(value))
        && set(b"CMAKE_TAPI")
        && shared
        && exports
        && generates_text_stubs(model, raw);
    (dll_platform && (shared || executable_exports) && !managed_only(raw, config))
        || (aix && executable_exports)
        || text_stubs
}

/// Xcode writes `.tbd` stubs unless the `GENERATE_TEXT_BASED_STUBS` attribute
/// is set to a value other than `YES`. Other generators always write them.
fn generates_text_stubs(model: &ProjectModel, raw: &Target) -> bool {
    if model.generator != Some(GeneratorKind::Xcode) {
        return true;
    }
    raw.props
        .get(b"XCODE_ATTRIBUTE_GENERATE_TEXT_BASED_STUBS")
        .or_else(|| model.definition(raw.dir, b"CMAKE_XCODE_ATTRIBUTE_GENERATE_TEXT_BASED_STUBS"))
        .is_none_or(|value| value == "YES")
}

/// A managed-only imported assembly has no import library
/// (`IMPORTED_COMMON_LANGUAGE_RUNTIME` other than empty or `netcore`). The
/// property uses the mapped configuration of the import information.
fn managed_only(raw: &Target, config: &wefti_genex::ConfigId) -> bool {
    let key = b"IMPORTED_COMMON_LANGUAGE_RUNTIME".as_slice();
    wefti_resolve::usage::import_info_config(raw, config)
        .filter(|selected| !selected.is_empty())
        .and_then(|selected| raw.props.get(&[key, b"_", &selected].concat()))
        .or_else(|| raw.props.get(key))
        .is_some_and(|value| !value.is_empty() && value != "netcore")
}

impl FileApi<'_, '_> {
    /// The `ALL_BUILD` and `ZERO_CHECK` targets of each IDE project, in project order.
    ///
    /// Xcode makes both targets in each project. Visual Studio makes
    /// `ALL_BUILD` in each project (`cmGlobalVisualStudioGenerator::AddExtraIDETargets`)
    /// but only one `ZERO_CHECK`, in the top directory
    /// (`cmGlobalVisualStudio8Generator::AddCheckTarget`).
    pub(super) fn utility_slots(&self) -> Vec<UtilitySlot> {
        let Some(kind) = self.generator().filter(|kind| kind.is_ide()) else {
            return Vec::new();
        };
        let utilities = utility_targets(kind, self.model, self.writer.host);
        let mut out = Vec::new();
        for root in project_roots(kind, self.model) {
            out.extend(
                utilities
                    .iter()
                    .filter(|utility| match utility.kind {
                        UtilityKind::AllBuild => true,
                        UtilityKind::ZeroCheck => {
                            kind == GeneratorKind::Xcode || root.dir == DirId::ROOT
                        }
                        _ => false,
                    })
                    .map(|utility| UtilitySlot {
                        name: utility.name.clone(),
                        kind: utility.kind,
                        root: root.dir,
                    }),
            );
        }
        out
    }

    /// The ID of the `ZERO_CHECK` target that an IDE generator adds as a
    /// dependency of every other target in directory `dir`.
    ///
    /// Visual Studio has one `ZERO_CHECK`, in the top directory
    /// (`cmGlobalVisualStudio8Generator::AddExtraIDETargets`).
    ///
    /// With Xcode (`cmGlobalXCodeGenerator::AddExtraTargets`), a target finds the
    /// `ZERO_CHECK` of its own directory first. Otherwise it finds the one that
    /// CMake indexes last. CMake indexes the projects in ascending name order and
    /// each index overwrites the previous one
    /// (`cmGlobalGenerator::IndexGeneratorTarget`), so the result is in the project
    /// with the largest name.
    pub(super) fn zero_check_id(&self, utilities: &[UtilitySlot], dir: DirId) -> Option<String> {
        let mut checks = utilities
            .iter()
            .filter(|utility| utility.kind == UtilityKind::ZeroCheck);
        let id = |check: &UtilitySlot| {
            let build = relative(&self.model.dir(check.root).binary_dir, self.build);
            target_id(&check.name, &build)
        };
        match self.generator() {
            Some(GeneratorKind::VisualStudio(_)) => return checks.next().map(id),
            Some(GeneratorKind::Xcode) => {}
            _ => return None,
        }
        let name_of = |root: DirId| {
            self.model
                .definition(root, b"PROJECT_NAME")
                .or_else(|| self.model.dir(root).props.get(b"PROJECT_NAME"))
                .cloned()
                .unwrap_or_default()
        };
        let check = checks
            .clone()
            .find(|utility| utility.root == dir)
            .or_else(|| {
                checks.max_by_key(|utility| (name_of(utility.root), utility.root.index()))
            })?;
        Some(id(check))
    }

    /// Write the replies of the utility slots. Return each build target index
    /// with its reference object.
    pub(super) fn utility_target_refs(
        &mut self,
        config: &[u8],
        utilities: &[UtilitySlot],
        references: &TargetReferences<'_>,
        project_by_dir: &[usize],
        project_indices: &ProjectIndices<'_>,
    ) -> Result<Vec<(usize, Value)>, GenError> {
        let mut out = Vec::with_capacity(utilities.len());
        for (utility, &index) in utilities.iter().zip(&references.utility_indexes) {
            let root = utility.root;
            let dir_index = root.index();
            let Some(&project_index) = project_by_dir.get(dir_index) else {
                continue;
            };
            let dir = self.model.dir(root);
            let build = relative(&dir.binary_dir, self.build);
            let name = &utility.name;
            let id = target_id(name, &build);
            let mut body = members([
                ("codemodelVersion", Kind::Codemodel.version_json()),
                ("name", Value::string(name.clone())),
                ("id", Value::string(id.as_str())),
                ("type", Value::string("UTILITY")),
                (
                    "paths",
                    self.relative_paths(&dir.source_dir, &dir.binary_dir),
                ),
                ("isGeneratorProvided", Bool(true)),
            ]);
            if let Some(folder) = self.predefined_targets_folder() {
                body.insert("folder".into(), object([("name", Value::string(folder))]));
            }
            let listfile = to_native(&dir.source_dir).join("CMakeLists.txt");
            let trace = Backtrace::default().push(Frame {
                file: from_native_cmake(&listfile).as_slice().into(),
                line: 0,
                name: None,
                kind: FrameKind::Command,
            });
            let mut graph = Backtraces::new(self.source);
            graph.tag(&mut body, &trace);
            let trace_index = graph.add(&trace);
            self.utility_sources(&mut body, utility, trace_index)?;
            body.insert("backtraceGraph".into(), graph.into_json());
            if utility.kind == UtilityKind::AllBuild {
                // `AddExtraTargets` (Xcode) and `AddExtraIDETargets` (Visual
                // Studio) add the targets of the project directories only. A
                // target of another directory that the project also holds, such
                // as a linked library of the parent project, is not one of them.
                let mut dependencies: Vec<&TargetRef<'_>> =
                    targets_for_root_indexed(self.model, &project_indices.first_config_deps, root)
                        .into_iter()
                        .filter(|&id| {
                            self.model.target(id).is_some_and(|target| {
                                self.model.ancestors(target.dir).any(|dir| dir == root)
                            })
                        })
                        .filter_map(|id| references.identities.get(&id))
                        .filter(|target| {
                            !target.abstract_target && !target.target.metadata.exclude_from_all
                        })
                        .collect();
                wefti_base::sort::sort_by_key_dyn(&mut dependencies, |target| target.index);
                let dependencies: Vec<Value> = dependencies
                    .into_iter()
                    .map(|target| object([("id", Value::string(target.id.as_str()))]))
                    .collect();
                optional_array(&mut body, "orderDependencies", dependencies.iter().cloned());
                let zero_check = self
                    .zero_check_id(utilities, root)
                    .map(|id| object([("id", Value::string(id))]));
                optional_array(
                    &mut body,
                    "dependencies",
                    zero_check.into_iter().chain(dependencies),
                );
            }
            let file = self
                .writer
                .hashed(&file_prefix("target", name, config), &Object(body))?;
            out.push((
                index,
                object([
                    ("name", Value::string(name.clone())),
                    ("id", Value::string(id.as_str())),
                    ("directoryIndex", number(dir_index)),
                    ("projectIndex", number(project_index)),
                    ("jsonFile", file),
                ]),
            ));
        }
        Ok(out)
    }

    /// The `FOLDER` that Visual Studio gives to its `ALL_BUILD` and
    /// `ZERO_CHECK` targets when `cmGlobalGenerator::UseFolderProperty` is
    /// true (`cmGlobalVisualStudioGenerator::AddExtraIDETargets`). Xcode sets
    /// no folder.
    fn predefined_targets_folder(&self) -> Option<BString> {
        (matches!(self.generator(), Some(GeneratorKind::VisualStudio(_)))
            && crate::ide::use_folders(self.model))
        .then(|| crate::ide::predefined_targets_folder(self.model))
    }

    /// The sources of an IDE utility target.
    ///
    /// An Xcode utility target has the output of its custom command
    /// (`<binary dir>/CMakeFiles/<name>`) and the `.rule` file of that command.
    /// `ALL_BUILD` also has the `CMAKE_XCODE_XCCONFIG` files of every
    /// configuration.
    ///
    /// The Visual Studio `ZERO_CHECK` has only the `.rule` file of its
    /// `generate.stamp` command. `cmGlobalVisualStudio10Generator::GenerateRuleFile`
    /// puts it in `<top binary dir>/CMakeFiles/<MD5 of the output directory>`.
    /// The Visual Studio `ALL_BUILD` has an empty `sources` array and no
    /// `sourceGroups`: CMake always writes `sources`
    /// (`cmFileAPICodemodel.cxx`, `Target::Dump`), but writes `sourceGroups`
    /// only when it is not empty.
    fn utility_sources(
        &self,
        body: &mut Members,
        utility: &UtilitySlot,
        trace: Option<usize>,
    ) -> Result<(), GenError> {
        let dir = self.model.dir(utility.root);
        let files = match self.generator() {
            Some(GeneratorKind::Xcode) => {
                let mut output = Lexical::new(&dir.binary_dir).append(b"CMakeFiles");
                output = Lexical::new(&output).append(&utility.name);
                let mut rule = output.clone();
                rule.extend_from_slice(b".rule");
                vec![
                    (output, true, BString::default()),
                    (rule, true, BString::from("CMake Rules")),
                ]
            }
            Some(GeneratorKind::VisualStudio(_)) if utility.kind == UtilityKind::ZeroCheck => {
                let stamp = Lexical::new(&dir.binary_dir).append(b"CMakeFiles/generate.stamp");
                let rule = generator_rule_file(self.model, &stamp);
                vec![(rule, true, BString::from("CMake Rules"))]
            }
            _ => Vec::new(),
        };
        let mut files = files;
        if utility.kind == UtilityKind::AllBuild && self.generator() == Some(GeneratorKind::Xcode) {
            for path in self.xcconfig_files(utility.root)? {
                if files.iter().all(|(existing, _, _)| *existing != path) {
                    files.push((path, false, BString::default()));
                }
            }
        }
        let mut groups: Vec<(BString, Vec<usize>)> = Vec::new();
        let mut sources = Vec::with_capacity(files.len());
        for (index, (path, generated, group)) in files.into_iter().enumerate() {
            let group_index = match groups.iter().position(|(name, _)| *name == group) {
                Some(position) => position,
                None => {
                    groups.push((group, Vec::new()));
                    groups.len() - 1
                }
            };
            if let Some((_, indexes)) = groups.get_mut(group_index) {
                indexes.push(index);
            }
            let mut entry = members([("path", Value::string(relative(&path, self.source)))]);
            if let Some(trace) = trace {
                entry.insert("backtrace".into(), number(trace));
                entry.insert("backtraces".into(), array([number(trace)]));
            }
            if generated {
                entry.insert("isGenerated".into(), Bool(true));
            }
            entry.insert("sourceGroupIndex".into(), number(group_index));
            sources.push(Object(entry));
        }
        body.insert("sources".into(), array(sources));
        if !groups.is_empty() {
            body.insert(
                "sourceGroups".into(),
                array(groups.into_iter().map(|(name, indexes)| {
                    object([
                        ("name", Value::string(name)),
                        ("sourceIndexes", array(indexes.into_iter().map(number))),
                    ])
                })),
            );
        }
        Ok(())
    }

    /// The `CMAKE_XCODE_XCCONFIG` value of the project directory `dir`, evaluated
    /// for each configuration, as absolute paths.
    fn xcconfig_files(&self, dir: DirId) -> Result<Vec<BString>, GenError> {
        let Some(value) = self
            .model
            .definition(dir, b"CMAKE_XCODE_XCCONFIG")
            .filter(|value| !value.is_empty())
        else {
            return Ok(Vec::new());
        };
        let error = |error: wefti_genex::GenexError| {
            GenError::Invalid(error.without_location().to_string().into())
        };
        let ast = wefti_genex::parse(value).map_err(error)?;
        let mut usage = UsageResolver::new(self.model);
        let source_dir = Lexical::new(&self.model.dir(dir).source_dir);
        let mut out = Vec::new();
        for config in &self.result.configs {
            let context = EvalContext {
                config: config.clone(),
                ..EvalContext::default()
            };
            let (path, _) =
                wefti_genex::evaluate(&ast, &context, &mut usage.host(dir)).map_err(error)?;
            if path.is_empty() {
                continue;
            }
            let path = Lexical::new(&source_dir.append(&path)).normalize();
            if !out.contains(&path) {
                out.push(path);
            }
        }
        Ok(out)
    }

    pub(super) fn target_references(
        &mut self,
        config: &[u8],
        ids: &[TargetId],
        targets: &BTreeMap<TargetId, TargetRef<'_>>,
        config_indices: &ConfigIndices<'_>,
    ) -> Result<Vec<Value>, GenError> {
        let refs: Vec<&TargetRef<'_>> = ids.iter().filter_map(|id| targets.get(id)).collect();
        let mut usage = UsageResolver::for_codemodel(self.model)
            .with_object_paths(&config_indices.object_paths);
        if refs.len() < 32 {
            return refs
                .into_iter()
                .map(|reference| {
                    let mut value =
                        self.target_object(reference, targets, &mut usage, config_indices)?;
                    if let Some(target) = self.model.target(reference.target.id) {
                        let includes =
                            interface_includes(self.model, &mut usage, reference.target, target)?;
                        optional_array(&mut value, "interfaceIncludes", includes);
                    }
                    let name = &reference.target.metadata.name;
                    let file = self
                        .writer
                        .hashed(&file_prefix("target", name, config), &Object(value))?;
                    Ok(object([
                        ("name", Value::string(name.clone())),
                        ("id", Value::string(reference.id.as_str())),
                        ("directoryIndex", number(reference.dir_index)),
                        ("projectIndex", number(reference.project_index)),
                        ("jsonFile", file),
                    ]))
                })
                .collect();
        }
        let mut payloads: Vec<(&TargetRef<'_>, String, Value)> = Vec::with_capacity(refs.len());
        for reference in refs {
            let mut value = self.target_object(reference, targets, &mut usage, config_indices)?;
            if let Some(target) = self.model.target(reference.target.id) {
                let includes =
                    interface_includes(self.model, &mut usage, reference.target, target)?;
                optional_array(&mut value, "interfaceIncludes", includes);
            }
            let prefix = file_prefix("target", &reference.target.metadata.name, config);
            payloads.push((reference, prefix, Object(value)));
        }
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .clamp(1, 4)
            .min(payloads.len());
        let encoded: Vec<(String, BString)> = if workers <= 1 {
            payloads
                .iter()
                .map(|(_, prefix, value)| {
                    let bytes = super::super::json_bytes(value);
                    let file = format!("{prefix}-{}.json", super::super::hash_prefix(&bytes));
                    (file, bytes)
                })
                .collect()
        } else {
            let chunk_size = payloads.len().div_ceil(workers);
            let chunks: Vec<Vec<(String, BString)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = payloads
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|(_, prefix, value)| {
                                    let bytes = super::super::json_bytes(value);
                                    let file = format!(
                                        "{prefix}-{}.json",
                                        super::super::hash_prefix(&bytes)
                                    );
                                    (file, bytes)
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap_or_default())
                    .collect()
            });
            chunks.into_iter().flatten().collect()
        };
        let mut out = Vec::with_capacity(payloads.len());
        for ((reference, _, _), (file_name, bytes)) in payloads.into_iter().zip(encoded) {
            let file = self.writer.write_hashed(&file_name, &bytes)?;
            out.push(object([
                (
                    "name",
                    Value::string(reference.target.metadata.name.clone()),
                ),
                ("id", Value::string(reference.id.as_str())),
                ("directoryIndex", number(reference.dir_index)),
                ("projectIndex", number(reference.project_index)),
                ("jsonFile", file),
            ]));
        }
        Ok(out)
    }

    fn target_object(
        &self,
        reference: &TargetRef<'_>,
        targets: &BTreeMap<TargetId, TargetRef<'_>>,
        usage: &mut UsageResolver<'_>,
        config_indices: &ConfigIndices<'_>,
    ) -> Result<Members, GenError> {
        let target = reference.target;
        let metadata = &target.metadata;
        let raw = self.model.target(target.id);
        let mut graph = Backtraces::new(self.source);
        let mut body = members([
            ("codemodelVersion", Kind::Codemodel.version_json()),
            ("name", Value::string(metadata.name.clone())),
            ("id", Value::string(reference.id.as_str())),
            ("type", Value::string(metadata.kind.as_str())),
            (
                "paths",
                self.relative_paths(&metadata.source_dir, &metadata.binary_dir),
            ),
        ]);
        if let Some(raw) = raw.filter(|raw| !raw.is_imported()) {
            let specific = match self.model.generator {
                Some(GeneratorKind::VisualStudio(_)) => {
                    raw.props.get(b"VS_DEBUGGER_WORKING_DIRECTORY")
                }
                Some(GeneratorKind::Xcode) => raw.props.get(b"XCODE_SCHEME_WORKING_DIRECTORY"),
                _ => None,
            };
            if let Some(path) = specific.or_else(|| raw.props.get(b"DEBUGGER_WORKING_DIRECTORY")) {
                body.insert(
                    "debugger".into(),
                    object([("workingDirectory", Value::string(path.clone()))]),
                );
            }
        }
        graph.tag(&mut body, &metadata.backtrace);
        if let Some(folder) = &metadata.folder {
            body.insert(
                "folder".into(),
                object([("name", Value::string(folder.clone()))]),
            );
        }
        if metadata.generator_provided {
            body.insert("isGeneratorProvided".into(), Bool(true));
        }
        if reference.abstract_target {
            body.insert("abstract".into(), Bool(true));
        }
        if let Some(raw) = raw.filter(|raw| raw.is_imported()) {
            body.insert("imported".into(), Bool(true));
            if !raw.is_global() {
                body.insert("local".into(), Bool(true));
            }
        }
        if raw
            .and_then(|raw| raw.props.get(b"SYMBOLIC"))
            .is_some_and(|value| is_on(value))
        {
            body.insert("symbolic".into(), Bool(true));
        }

        let artifacts = &target.artifacts;
        let framework = raw.is_some_and(|raw| {
            matches!(
                wefti_resolve::ide::platform_bundle_kind(self.model, raw),
                wefti_resolve::ide::BundleKind::Framework { .. }
            )
        });
        let main = if framework
            || (matches!(
                metadata.kind,
                TargetKind::SharedLibrary | TargetKind::Executable | TargetKind::ModuleLibrary
            ) && artifacts
                .linker_file
                .as_ref()
                .is_some_and(|file| artifacts.import_file.as_ref() != Some(file)))
        {
            artifacts.linker_file.as_ref().or(artifacts.file.as_ref())
        } else {
            artifacts.file.as_ref()
        };
        if let Some(file) = main {
            let name = if framework {
                let wrapper = Lexical::new(file).parent();
                let wrapper = file_name(wrapper);
                [wrapper, b"/", file_name(file)].concat().into()
            } else {
                wefti_base::BString::from(file_name(file))
            };
            body.insert("nameOnDisk".into(), Value::string(name));
        }
        let mut seen = BTreeSet::new();
        // An object library lists the objects of `GetObjectSources`, which
        // include the precompiled header sources.
        let objects: Vec<&wefti_base::BString> = if metadata.kind == TargetKind::ObjectLibrary {
            let units = target.compile_units.iter().map(|unit| &unit.object);
            self.pch_objects(target).into_iter().chain(units).collect()
        } else {
            Vec::new()
        };
        let artifact_paths = [
            main,
            artifacts.import_file.as_ref(),
            artifacts.pdb_file.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|file| Lexical::new(&relative(file, self.build)).normalize())
        .chain(objects.into_iter().map(|unit_object| {
            let object = raw.map_or_else(
                || unit_object.clone(),
                |raw| {
                    wefti_resolve::lower::file_api_object_path(
                        self.model,
                        raw,
                        &target.config,
                        unit_object,
                    )
                },
            );
            relative_preserve_dots(&object, self.build)
        }))
        .filter(|file| seen.insert(file.clone()))
        .map(|file| object([("path", Value::string(file))]));
        optional_array(&mut body, "artifacts", artifact_paths);

        let destinations = config_indices
            .installers_by_target
            .get(&target.id)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|installer| {
                let rule = self.model.installs.get(installer.rule)?;
                let mut destination =
                    members([("path", Value::string(installer.destination.clone()))]);
                graph.tag(&mut destination, &rule.backtrace);
                Some(Object(destination))
            })
            .collect::<Vec<_>>();
        let has_install_rule = self
            .result
            .install_targets
            .have_install_rule
            .contains(&target.id);
        let has_bmi_install = reference.abstract_target
            && self
                .model
                .installs
                .iter()
                .enumerate()
                .any(|(index, rule)| {
                    matches!(&rule.kind, wefti_model::InstallKind::Targets { targets: ids, .. } if ids.contains(&target.id))
                        && wefti_resolve::lower::install_target_group_options(
                            self.model,
                            index,
                            b"CXX_MODULES_BMI",
                        )
                        .is_some_and(|options| {
                            options
                                .destination
                                .as_ref()
                                .is_some_and(|path| !path.is_empty())
                        })
                });
        if !destinations.is_empty() || has_install_rule || has_bmi_install {
            // The prefix is the final value in the directory of the target. A normal
            // variable there overrides the cache entry.
            let dir = raw.map_or(DirId::ROOT, |raw| raw.dir);
            let prefix = installers::prefix_path(
                self.model
                    .definition(dir, b"CMAKE_INSTALL_PREFIX")
                    .map_or(b"", |value| value.as_slice()),
                || self.writer.host.env_get(b"HOME"),
            );
            body.insert(
                "install".into(),
                object([
                    ("prefix", object([("path", Value::string(prefix))])),
                    ("destinations", array(destinations)),
                ]),
            );
        }

        if let Some(link) = &target.link {
            let static_archive = link.kind == LinkKind::StaticArchive;
            let mut step = Members::new();
            if !static_archive {
                step.insert("language".into(), Value::string(link.language.clone()));
            }
            let mut fragments = Vec::new();
            let mut post_flags = Vec::new();
            if let Some(raw) = raw {
                let (flags, extra_post_flags, ipo) = codemodel_link_flags(
                    self.model,
                    target.id,
                    raw,
                    &target.config,
                    link,
                    Some(usage),
                )
                .map_err(|error| GenError::Invalid(error.to_string().into()))?;
                if ipo {
                    step.insert("lto".into(), Bool(true));
                }
                fragments.extend(flags.into_iter().map(|flags| {
                    object([
                        ("role", Value::string("flags")),
                        ("fragment", Value::string(flags)),
                    ])
                }));
                post_flags = extra_post_flags;
                // `cmLocalGenerator::AppendModuleDefinitionFlag` ends the last
                // flags entry. The link line computer makes the path relative.
                if let Some(definition) =
                    wefti_resolve::lower::module_definition_file(self.model, raw, target)
                {
                    let cur_bin = &target.metadata.binary_dir;
                    let path = if matches!(self.generator(), Some(GeneratorKind::VisualStudio(_))) {
                        self.vs_library_fragment(&definition.file, cur_bin)
                    } else {
                        self.relative_to_cur_bin(&definition.file, cur_bin)
                    };
                    let flag = BString::from([definition.flag.as_slice(), &path].concat());
                    match post_flags.last_mut() {
                        Some(last) => {
                            last.push(b' ');
                            last.extend_from_slice(&flag);
                        }
                        None => post_flags.push(flag),
                    }
                }
            }
            let framework_flags: Vec<_> = link
                .fragments
                .iter()
                .filter(|fragment| fragment.role == LinkFragmentRole::FrameworkPath)
                .map(|fragment| fragment.text.value.as_slice())
                .collect();
            let framework_flags = (!framework_flags.is_empty()).then(|| {
                object([
                    ("role", Value::string("frameworkPath")),
                    (
                        "fragment",
                        Value::string(wefti_base::BString::from(framework_flags.join(&b' '))),
                    ),
                ])
            });
            fragments.extend(
                link.fragments
                    .iter()
                    .filter(|fragment| fragment.role == LinkFragmentRole::Flags)
                    .map(|fragment| {
                        let mut item = members([("role", Value::string("flags"))]);
                        if static_archive {
                            item.insert(
                                "fragment".into(),
                                Value::string(fragment.text.value.clone()),
                            );
                        } else {
                            graph.tagged_value(&mut item, "fragment", &fragment.text);
                        }
                        Object(item)
                    }),
            );
            fragments.extend(post_flags.into_iter().map(|flags| {
                object([
                    ("role", Value::string("flags")),
                    ("fragment", Value::string(flags)),
                ])
            }));
            if !static_archive {
                let mut runtime_paths_frags = Vec::new();
                let mut runtime_libs_frags = Vec::new();
                if let Some(raw) = raw {
                    let link_ctx = EvalContext {
                        config: target.config.clone(),
                        link_language: Some(link.language.clone()),
                        ..Default::default()
                    };
                    let languages = usage
                        .link_languages(
                            target.id,
                            &|id| targets.get(&id).map(|dep_ref| dep_ref.target),
                            &link_ctx,
                        )
                        .map_err(|error| GenError::Invalid(error.to_string().into()))?;
                    let extra = codemodel_runtime_link_fragments(
                        self.model,
                        raw,
                        &target.config,
                        link,
                        &languages,
                        usage,
                    )
                    .map_err(|error| GenError::Invalid(error.to_string().into()))?;
                    for (role, text) in extra {
                        if role == "libraryPath" {
                            runtime_paths_frags.push(text);
                        } else {
                            runtime_libs_frags.push(text);
                        }
                    }
                }
                fragments.extend(framework_flags);
                fragments.extend(link.fragments.iter().filter_map(|fragment| {
                    if fragment.role != LinkFragmentRole::LibraryPath {
                        return None;
                    }
                    let mut item = members([("role", Value::string("libraryPath"))]);
                    graph.tagged_value(&mut item, "fragment", &fragment.text);
                    Some(Object(item))
                }));
                for text in runtime_paths_frags {
                    fragments.push(object([
                        ("role", Value::string("libraryPath")),
                        ("fragment", Value::string(text)),
                    ]));
                }
                let ninja = self.generator().is_some_and(GeneratorKind::is_ninja);
                let runtime_paths = config_indices
                    .build_graph
                    .and_then(|graph| graph.link_runtime_paths.get(&link.output));
                if let Some(rpath) = runtime_paths
                    .and_then(|paths| paths.rpath.as_deref())
                    .map(|value| format_runtime_path_fragment(value, ninja))
                    .filter(|value| !value.is_empty())
                {
                    fragments.push(object([
                        ("role", Value::string("libraries")),
                        ("fragment", Value::string(rpath)),
                    ]));
                }
                let visual_studio =
                    matches!(self.generator(), Some(GeneratorKind::VisualStudio(_)));
                let user_paths = raw
                    .filter(|_| visual_studio)
                    .map(|raw| {
                        relative_raw_link_paths(
                            self.model,
                            raw,
                            &target.config,
                            &link.language,
                            usage,
                        )
                    })
                    .unwrap_or_default();
                fragments.extend(link.fragments.iter().filter_map(|fragment| {
                    if fragment.role != LinkFragmentRole::Libraries {
                        return None;
                    }
                    let mut item = members([("role", Value::string("libraries"))]);
                    let mut entry = fragment.text.clone();
                    if visual_studio {
                        // CMake writes a relative user path as it is.
                        entry.value = user_paths.get(&entry.value).cloned().unwrap_or_else(|| {
                            self.vs_library_fragment(&entry.value, &target.metadata.binary_dir)
                        });
                    } else if !ninja && !entry.value.starts_with(b"-") {
                        entry.value =
                            self.relative_to_cur_bin(&entry.value, &target.metadata.binary_dir);
                    }
                    graph.tagged_value(&mut item, "fragment", &entry);
                    Some(Object(item))
                }));
                for text in runtime_libs_frags {
                    fragments.push(object([
                        ("role", Value::string("libraries")),
                        ("fragment", Value::string(text)),
                    ]));
                }
                // `cmLinkLineComputer::ComputeLinkLibraries` puts the
                // `-rpath-link` flag and `CMAKE_<LANG>_STANDARD_LIBRARIES` in one
                // last fragment, which `DumpLinkCommandFragments` trims.
                let mut remaining = BString::default();
                if let Some(rpath_link) = runtime_paths
                    .and_then(|paths| paths.rpath_link.as_deref())
                    .map(|value| format_runtime_path_fragment(value, ninja))
                    .filter(|value| !value.is_empty())
                {
                    remaining.extend_from_slice(&rpath_link);
                    remaining.push(b' ');
                }
                let dir = raw.map_or(DirId::ROOT, |raw| raw.dir);
                let standard =
                    [b"CMAKE_", link.language.as_slice(), b"_STANDARD_LIBRARIES"].concat();
                if let Some(libraries) = self
                    .model
                    .definition(dir, &standard)
                    .filter(|value| !value.is_empty())
                {
                    remaining.extend_from_slice(libraries);
                    remaining.push(b' ');
                }
                let remaining = remaining.trim_ascii();
                if !remaining.is_empty() {
                    fragments.push(object([
                        ("role", Value::string("libraries")),
                        ("fragment", Value::string(remaining)),
                    ]));
                }
            }
            optional_array(&mut step, "commandFragments", fragments);
            body.insert(
                if static_archive { "archive" } else { "link" }.into(),
                Object(step),
            );
        }

        if let Some(raw) = raw.filter(|raw| raw.kind == TargetKind::Executable) {
            let cross = self
                .model
                .definition(raw.dir, b"CMAKE_CROSSCOMPILING")
                .is_some_and(|value| is_on(value));
            let context = EvalContext {
                config: target.config.clone(),
                ..Default::default()
            };
            let mut launchers = Vec::new();
            for (property, kind) in [
                (b"TEST_LAUNCHER".as_slice(), "test"),
                (b"CROSSCOMPILING_EMULATOR", "emulator"),
            ] {
                if kind == "emulator" && !cross {
                    continue;
                }
                let Some(value) = raw.props.get(property) else {
                    continue;
                };
                let expanded = crate::genex(usage, raw.dir, &context, value, None)?;
                let args = list::split(&expanded, list::Empty::Keep);
                let Some((command, args)) = args
                    .split_first()
                    .filter(|(command, _)| !command.is_empty())
                else {
                    continue;
                };
                let mut launcher = members([
                    ("type", Value::string(kind)),
                    (
                        "command",
                        Value::string(relative(&cmake_style(command), self.source)),
                    ),
                ]);
                optional_array(
                    &mut launcher,
                    "arguments",
                    args.iter().cloned().map(Value::string),
                );
                launchers.push(Object(launcher));
            }
            optional_array(&mut body, "launchers", launchers);
        }
        if let Some(raw) = raw {
            let zero_check = self.zero_check_id(&config_indices.utilities, raw.dir);
            super::dependencies::write(
                self, reference, targets, raw, zero_check, usage, &mut graph, &mut body,
            )?;
        }
        if raw.is_none() {
            optional_array(
                &mut body,
                "dependencies",
                target.dependencies.iter().filter_map(|id| {
                    let entry = targets.get(id).filter(|entry| !entry.abstract_target)?;
                    Some(object([("id", Value::string(entry.id.as_str()))]))
                }),
            );
        }
        self.write_target_sources(
            target,
            raw,
            targets,
            &mut body,
            &mut graph,
            usage,
            config_indices,
        )?;
        body.insert("backtraceGraph".into(), graph.into_json());
        Ok(body)
    }
}

fn target_id(name: &wefti_base::BString, dir: &[u8]) -> String {
    let hash = HashAlgo::Sha3_256.hex_digest(dir);
    format!("{name}::@{:.20}", hash)
}

pub(super) fn dependency_backtraces<'a>(
    model: &ProjectModel,
    raw: &'a Target,
) -> HashMap<TargetId, &'a Backtrace> {
    let mut map = HashMap::new();
    for item in &raw.utility_deps {
        if let Some(id) = model.find_target(raw.dir, &item.value) {
            map.entry(id).or_insert(&item.backtrace);
        }
    }
    if let Some(links) = raw.usage.link_libraries.as_deref() {
        for item in links {
            if let Some(id) = model.find_target(item.lookup_dir, &item.text.value) {
                map.entry(id).or_insert(&item.text.backtrace);
            }
        }
    }
    map
}

fn file_name(path: &[u8]) -> &[u8] {
    path.rsplit(|&byte| byte == b'/').next().unwrap_or(path)
}

fn format_runtime_path_fragment(raw: &[u8], ninja: bool) -> wefti_base::BString {
    let trimmed = raw.trim_ascii();
    if !ninja || !trimmed.contains(&b'$') {
        return trimmed.into();
    }
    let mut out = Vec::with_capacity(trimmed.len() + 4);
    for &byte in trimmed {
        if byte == b'$' {
            out.push(b'$');
        }
        out.push(byte);
    }
    out.into()
}

impl FileApi<'_, '_> {
    /// A Visual Studio `libraries` fragment as `cmLinkLineComputer::ConvertToLinkReference`
    /// writes it: a library file path relative to the target binary directory
    /// `cur_bin` (`MaybeRelativeToCurBinDir`), with Windows separators and
    /// Windows shell quoting.
    ///
    /// The link step gives a library file in the build tree relative to the top
    /// build directory, with `./` before a file name without a directory. A
    /// flag (`-...` or `/...:...`), a library name without a directory, and
    /// text that starts with `$`, a backtick, `LINKER:`, or `SHELL:` stay as
    /// they are.
    fn vs_library_fragment(&self, text: &[u8], cur_bin: &[u8]) -> BString {
        let unquoted: BString = match text {
            [b'\'', inner @ .., b'\''] => {
                let mut out = Vec::with_capacity(inner.len());
                let mut rest = inner;
                while let Some((&byte, tail)) = rest.split_first() {
                    if let Some(after) = rest.strip_prefix(b"'\\''") {
                        out.push(b'\'');
                        rest = after;
                    } else {
                        out.push(byte);
                        rest = tail;
                    }
                }
                out.into()
            }
            [b'"', inner @ .., b'"'] => inner.into(),
            _ => text.into(),
        };
        if [b"$".as_slice(), b"`", b"LINKER:", b"SHELL:"]
            .iter()
            .any(|prefix| unquoted.starts_with(prefix))
        {
            return text.into();
        }
        let drive_absolute =
            unquoted.get(1) == Some(&b':') && unquoted.first().is_some_and(u8::is_ascii_alphabetic);
        let path: BString = if let Some(relative) = unquoted.strip_prefix(b"./") {
            [cmake_style(self.build).as_slice(), b"/", relative]
                .concat()
                .into()
        } else if drive_absolute || (unquoted.starts_with(b"/") && !unquoted.contains(&b':')) {
            unquoted.clone()
        } else if !unquoted.starts_with(b"-")
            && !unquoted.starts_with(b"/")
            && unquoted.iter().any(|&byte| matches!(byte, b'/' | b'\\'))
        {
            [
                cmake_style(self.build).as_slice(),
                b"/",
                &cmake_style(&unquoted),
            ]
            .concat()
            .into()
        } else {
            return text.into();
        };
        let path = Lexical::new(&cmake_style(&path)).normalize();
        let relative: Vec<u8> = self
            .relative_to_cur_bin(&path, cur_bin)
            .iter()
            .map(|&byte| if byte == b'/' { b'\\' } else { byte })
            .collect();
        let mut out = Vec::with_capacity(relative.len() + 2);
        wefti_base::shell::windows_argument(&relative, &mut out, false);
        out.into()
    }

    /// `cmOutputConverter::MaybeRelativeToCurBinDir`, which the link line
    /// computer of the Makefile, Visual Studio, and Xcode generators uses: a path
    /// becomes relative to the target binary directory `cur_bin` (with `..` parts)
    /// only when both paths are in the top build tree or both are in the top
    /// source tree.
    ///
    /// When one top directory is inside the other, CMake masks the outer tree as
    /// `cmOutputConverter::MaybeRelativeTo` does. For a build tree in the source
    /// tree (`BinInSrc`), a path in the build tree is not in the source tree. For a
    /// source tree in the build tree (`SrcInBin`), a path in the source tree is not
    /// in the build tree.
    fn relative_to_cur_bin(&self, path: &[u8], cur_bin: &[u8]) -> BString {
        let path = cmake_style(path);
        let cur_bin = cmake_style(cur_bin);
        let source = cmake_style(self.source);
        let build = cmake_style(self.build);
        let inside = |root: &[u8], child: &[u8]| {
            !root.is_empty() && Lexical::new(root).prefix(Lexical::new(child))
        };
        let same = Lexical::new(&source).normalize() == Lexical::new(&build).normalize();
        let bin_in_src = !same && inside(&source, &build);
        let src_in_bin = !same && inside(&build, &source);
        let trees = |child: &[u8]| {
            let mut in_binary = inside(&build, child);
            let mut in_source = inside(&source, child);
            if bin_in_src {
                in_source = in_source && !in_binary;
            }
            if src_in_bin {
                in_binary = in_binary && !in_source;
            }
            (in_binary, in_source)
        };
        let (path_binary, path_source) = trees(&path);
        let (cur_binary, cur_source) = trees(&cur_bin);
        if !(path_binary && cur_binary || path_source && cur_source) {
            return path;
        }
        Lexical::new(&path)
            .relative(Lexical::new(&cur_bin))
            .unwrap_or(path)
    }
}

fn relative_preserve_dots(path: &[u8], root: &[u8]) -> wefti_base::BString {
    let path = cmake_style(path);
    let root = cmake_style(root);
    if !root.is_empty() {
        let trimmed = if root.len() > 1 {
            root.strip_suffix(b"/").unwrap_or(&root)
        } else {
            root.as_slice()
        };
        if trimmed == b"/" {
            if let Some(rest) = path.strip_prefix(b"/") {
                return if rest.is_empty() {
                    ".".into()
                } else {
                    rest.into()
                };
            }
        } else if let Some(rest) = path.strip_prefix(trimmed) {
            if rest.is_empty() {
                return ".".into();
            }
            if let Some(after) = rest.strip_prefix(b"/") {
                return if after.is_empty() {
                    ".".into()
                } else {
                    after.into()
                };
            }
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use wefti_diag::{Backtrace, Frame, FrameKind, PolicyMap};
    use wefti_host::{Host, PureHost, ReadRange, WriteMode};
    use wefti_json::{ReadOptions, Value};
    use wefti_model::{BT, DirId, GeneratorKind, ProjectModel, Target, TargetKind, TargetOrigin};
    use wefti_resolve::{
        ArtifactSet, GenerationResult, LinkFragment, LinkFragmentRole, LinkKind, LinkStep,
        ResolvedTarget, TargetMetadata,
    };

    use crate::fileapi::write_replies;

    fn command_trace(line: u32, command: &str) -> Backtrace {
        Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line,
            name: Some(command.as_bytes().into()),
            kind: FrameKind::Command,
        })
    }

    #[test]
    fn framework_link_fragments_follow_producer_backtraces_in_codemodel()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let build = Path::new("/build");
        let query_dir = build.join(".cmake/api/v1/query");
        host.create_dir_all(&query_dir)?;
        host.write(&query_dir.join("codemodel-v2"), b"", WriteMode::Truncate)?;

        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        let id = model.add_target(Target::new(
            "btop".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            command_trace(5, "add_executable"),
            PolicyMap::default(),
        ))?;

        let result = GenerationResult {
            configs: vec![Default::default()],
            targets: vec![ResolvedTarget {
                rust_main_crate_root: None,
                id,
                config: Default::default(),
                metadata: TargetMetadata {
                    name: "btop".into(),
                    kind: TargetKind::Executable,
                    source_dir: "/src".into(),
                    binary_dir: "/build".into(),
                    backtrace: command_trace(5, "add_executable"),
                    folder: None,
                    exclude_from_all: false,
                    generator_provided: false,
                },
                artifacts: ArtifactSet {
                    file: Some("/build/btop".into()),
                    ..ArtifactSet::default()
                },
                compile_groups: Vec::new(),
                compile_units: Vec::new(),
                link: Some(LinkStep {
                    kind: LinkKind::Executable,
                    language: "CXX".into(),
                    fragments: vec![
                        LinkFragment {
                            text: BT::new("-framework CoreFoundation".into(), Backtrace::default()),
                            role: LinkFragmentRole::Libraries,
                        },
                        LinkFragment {
                            text: BT::new(
                                "-framework UserFlag".into(),
                                command_trace(10, "target_link_libraries"),
                            ),
                            role: LinkFragmentRole::Libraries,
                        },
                        LinkFragment {
                            text: BT::new("-lm".into(), command_trace(11, "target_link_libraries")),
                            role: LinkFragmentRole::Libraries,
                        },
                    ],
                    output: "btop".into(),
                }),
                dependencies: Vec::new(),
                cxx_modules: None,
                fortran: None,
                ide: None,
            }],
            ..GenerationResult::default()
        };

        write_replies(&model, &result, &host, build)?;
        let reply_dir = build.join(".cmake/api/v1/reply");
        let target_file = host
            .read_dir(&reply_dir)?
            .into_iter()
            .map(|entry| entry.name)
            .find(|name| name.starts_with(b"target-btop-"))
            .ok_or("missing target-btop reply")?;
        let raw = host.read(
            &reply_dir.join(wefti_host::path::to_native(&target_file)),
            ReadRange::All { limit: 1_000_000 },
        )?;
        let json = wefti_json::parse(&raw, &ReadOptions::default())?;
        let Value::Object(body) = json else {
            return Err("expected target object".into());
        };
        let Some(Value::Object(link)) = body.get(b"link".as_slice()) else {
            return Err("missing link object".into());
        };
        let Some(Value::Array(fragments)) = link.get(b"commandFragments".as_slice()) else {
            return Err("missing commandFragments".into());
        };
        let find_frag = |needle: &[u8]| {
            fragments.iter().find_map(|val| {
                let Value::Object(obj) = val else {
                    return None;
                };
                (obj.get(b"fragment".as_slice()) == Some(&Value::string(needle))).then_some(obj)
            })
        };
        let fw = find_frag(b"-framework CoreFoundation").ok_or("missing framework fragment")?;
        assert!(
            !fw.contains_key(b"backtrace".as_slice()),
            "discovered/feature -framework fragment must omit backtrace: {fw:?}"
        );
        let raw_fw = find_frag(b"-framework UserFlag").ok_or("missing raw framework fragment")?;
        assert!(
            raw_fw.contains_key(b"backtrace".as_slice()),
            "user-supplied raw -framework fragment must preserve backtrace: {raw_fw:?}"
        );
        let libm = find_frag(b"-lm").ok_or("missing -lm fragment")?;
        assert!(
            libm.contains_key(b"backtrace".as_slice()),
            "-lm fragment must preserve backtrace: {libm:?}"
        );
        Ok(())
    }

    #[test]
    fn codemodel_implicit_link_fragments_exclude_shared_and_build_only_deps()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::LinkItem;

        let base = if cfg!(windows) { "C:/work" } else { "/work" };
        let src = format!("{base}/src");
        let build_str = format!("{base}/build");
        let build = Path::new(&build_str);
        let host = PureHost::new(Path::new(base).into(), Path::new(base).join("cmake"));
        host.seed_file(&Path::new(&src).join("main.c"), b"")?;
        host.seed_file(&Path::new(&src).join("lib.cpp"), b"")?;
        let query_dir = build.join(".cmake/api/v1/query");
        host.create_dir_all(&query_dir)?;
        host.write(&query_dir.join("codemodel-v2"), b"", WriteMode::Truncate)?;

        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs(src.as_str().into(), build_str.as_str().into());
        for (name, value) in [
            ("CMAKE_SYSTEM_NAME", "Linux"),
            ("CMAKE_C_COMPILER", "/toolchain/cc"),
            ("CMAKE_CXX_COMPILER", "/toolchain/c++"),
            ("CMAKE_C_IMPLICIT_LINK_LIBRARIES", "gcc;gcc_s_asneeded;c_rt"),
            ("CMAKE_C_IMPLICIT_LINK_DIRECTORIES", "/toolchain/c"),
            (
                "CMAKE_CXX_IMPLICIT_LINK_LIBRARIES",
                "stdc++;m;gcc_s;gcc;c_rt",
            ),
            (
                "CMAKE_CXX_IMPLICIT_LINK_DIRECTORIES",
                "/toolchain/c;/toolchain/cxx",
            ),
        ] {
            model.global.props.set(name.into(), value.into());
        }
        let make_target = |name: &str, kind: TargetKind, sources: &[&str]| {
            let mut t = Target::new(
                name.into(),
                kind,
                TargetOrigin::Normal,
                DirId::ROOT,
                command_trace(3, "add_library"),
                PolicyMap::default(),
            );
            t.sources.extend(
                sources
                    .iter()
                    .map(|s| BT::new((*s).into(), command_trace(3, "src"))),
            );
            t
        };
        let make_link = |name: &str| LinkItem {
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
            text: BT::new(name.into(), command_trace(5, "target_link_libraries")),
            lookup_dir: DirId::ROOT,
        };
        model.add_target(make_target(
            "cpplib",
            TargetKind::StaticLibrary,
            &["lib.cpp"],
        ))?;
        model.add_target(make_target(
            "cppshared",
            TargetKind::SharedLibrary,
            &["lib.cpp"],
        ))?;
        model.add_target(make_target(
            "cppbuildonly",
            TargetKind::StaticLibrary,
            &["lib.cpp"],
        ))?;

        let mut c_static = make_target("c_static", TargetKind::Executable, &["main.c"]);
        c_static.props.set("LINKER_LANGUAGE".into(), "C".into());
        c_static.usage.link_libraries = Some(vec![make_link("cpplib")]);
        model.add_target(c_static)?;

        let mut c_shared = make_target("c_shared", TargetKind::Executable, &["main.c"]);
        c_shared.props.set("LINKER_LANGUAGE".into(), "C".into());
        c_shared.usage.link_libraries = Some(vec![make_link("cppshared")]);
        model.add_target(c_shared)?;

        let mut c_build_only = make_target("c_build_only", TargetKind::Executable, &["main.c"]);
        c_build_only.props.set("LINKER_LANGUAGE".into(), "C".into());
        c_build_only.utility_deps.push(BT::new(
            "cppbuildonly".into(),
            command_trace(7, "add_dependencies"),
        ));
        model.add_target(c_build_only)?;

        let result = wefti_resolve::resolve(&model, &host, &[])?;
        write_replies(&model, &result, &host, build)?;

        let reply_dir = build.join(".cmake/api/v1/reply");
        let target_fragments = |prefix: &str| -> Result<Vec<String>, Box<dyn std::error::Error>> {
            let file = host
                .read_dir(&reply_dir)?
                .into_iter()
                .map(|entry| entry.name)
                .find(|name| name.starts_with(prefix.as_bytes()))
                .ok_or_else(|| format!("missing reply for {prefix}"))?;
            let raw = host.read(
                &reply_dir.join(wefti_host::path::to_native(&file)),
                ReadRange::All { limit: 1_000_000 },
            )?;
            let Value::Object(body) = wefti_json::parse(&raw, &ReadOptions::default())? else {
                return Err("expected target object".into());
            };
            let Some(Value::Object(link)) = body.get(b"link".as_slice()) else {
                return Err("missing link object".into());
            };
            let Some(Value::Array(fragments)) = link.get(b"commandFragments".as_slice()) else {
                return Ok(Vec::new());
            };
            Ok(fragments
                .iter()
                .filter_map(|val| match val {
                    Value::Object(obj) => match obj.get(b"fragment".as_slice()) {
                        Some(Value::String(text)) => Some(text.to_string()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect())
        };

        let static_frags = target_fragments("target-c_static-")?;
        assert!(
            static_frags.iter().any(|f| f == "-lstdc++"),
            "{static_frags:?}"
        );
        assert!(static_frags.iter().any(|f| f == "-lm"), "{static_frags:?}");
        assert!(
            static_frags.iter().any(|f| f == "-L/toolchain/cxx"),
            "{static_frags:?}"
        );
        assert!(
            !static_frags.iter().any(|f| f == "-lgcc_s"),
            "gcc_s_asneeded must suppress -lgcc_s: {static_frags:?}"
        );

        let shared_frags = target_fragments("target-c_shared-")?;
        assert!(
            !shared_frags.iter().any(|f| f == "-lstdc++"),
            "{shared_frags:?}"
        );
        assert!(
            !shared_frags.iter().any(|f| f == "-L/toolchain/cxx"),
            "{shared_frags:?}"
        );

        let build_only_frags = target_fragments("target-c_build_only-")?;
        assert!(
            !build_only_frags.iter().any(|f| f == "-lstdc++"),
            "{build_only_frags:?}"
        );
        assert!(
            !build_only_frags.iter().any(|f| f == "-L/toolchain/cxx"),
            "{build_only_frags:?}"
        );
        Ok(())
    }

    fn imported_implib_artifacts(
        vars: &[(&str, &str)],
        exports: bool,
    ) -> Result<ArtifactSet, Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        for (name, value) in vars {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert((*name).into(), (*value).into());
        }
        let mut imported = Target::new(
            "import_framework".into(),
            TargetKind::SharedLibrary,
            TargetOrigin::Imported(wefti_model::ImportedVisibility::Local),
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        imported.props.set(
            "IMPORTED_LOCATION".into(),
            "/usr/Frameworks/Foo.framework/Foo".into(),
        );
        imported.props.set(
            "IMPORTED_IMPLIB".into(),
            "/usr/Frameworks/Foo.framework/Foo.lib".into(),
        );
        if exports {
            imported.props.set("ENABLE_EXPORTS".into(), "ON".into());
        }
        model.add_target(imported)?;
        let abstract_targets = super::abstract_targets(&model, b"", &[]);
        let target = abstract_targets
            .into_iter()
            .find(|target| target.metadata.name == "import_framework")
            .ok_or("missing abstract target")?;
        Ok(target.artifacts)
    }

    #[test]
    fn imported_implib_is_an_artifact_only_where_cmake_has_import_libraries()
    -> Result<(), Box<dyn std::error::Error>> {
        let linux = imported_implib_artifacts(&[("CMAKE_SYSTEM_NAME", "Linux")], false)?;
        assert_eq!(
            linux.file,
            Some(wefti_base::BString::from(
                "/usr/Frameworks/Foo.framework/Foo"
            ))
        );
        assert_eq!(linux.import_file, None, "Linux has no import library");

        let windows = imported_implib_artifacts(
            &[
                ("CMAKE_SYSTEM_NAME", "Windows"),
                ("CMAKE_IMPORT_LIBRARY_SUFFIX", ".lib"),
            ],
            false,
        )?;
        assert_eq!(
            windows.import_file,
            Some(wefti_base::BString::from(
                "/usr/Frameworks/Foo.framework/Foo.lib"
            ))
        );

        let apple = [
            ("CMAKE_SYSTEM_NAME", "Darwin"),
            ("APPLE", "1"),
            ("CMAKE_TAPI", "/usr/bin/tapi"),
        ];
        let stubs = imported_implib_artifacts(&apple, true)?;
        assert_eq!(
            stubs.import_file,
            Some(wefti_base::BString::from(
                "/usr/Frameworks/Foo.framework/Foo.lib"
            ))
        );
        let no_exports = imported_implib_artifacts(&apple, false)?;
        assert_eq!(
            no_exports.import_file, None,
            "no text stubs without ENABLE_EXPORTS"
        );
        Ok(())
    }

    fn mapped_import_file(
        runtime: &str,
    ) -> Result<Option<wefti_base::BString>, Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::Ninja);
        model.set_root_dirs("/src".into(), "/build".into());
        for (name, value) in [
            ("CMAKE_SYSTEM_NAME", "Windows"),
            ("CMAKE_IMPORT_LIBRARY_SUFFIX", ".lib"),
        ] {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert(name.into(), value.into());
        }
        let mut assembly = Target::new(
            "assembly".into(),
            TargetKind::SharedLibrary,
            TargetOrigin::Imported(wefti_model::ImportedVisibility::Local),
            DirId::ROOT,
            Backtrace::default(),
            PolicyMap::default(),
        );
        for (name, value) in [
            ("IMPORTED_CONFIGURATIONS", "RELEASE"),
            ("MAP_IMPORTED_CONFIG_DEBUG", "Release"),
            ("IMPORTED_LOCATION_RELEASE", "/sdk/assembly.dll"),
            ("IMPORTED_IMPLIB_RELEASE", "/sdk/assembly.lib"),
            ("IMPORTED_COMMON_LANGUAGE_RUNTIME_RELEASE", runtime),
        ] {
            assembly.props.set(name.into(), value.into());
        }
        model.add_target(assembly)?;
        let target = super::abstract_targets(&model, b"Debug", &[])
            .into_iter()
            .find(|target| target.metadata.name == "assembly")
            .ok_or("missing abstract target")?;
        Ok(target.artifacts.import_file)
    }

    #[test]
    fn mapped_managed_only_assembly_has_no_import_library() -> Result<(), Box<dyn std::error::Error>>
    {
        assert_eq!(
            mapped_import_file("pure")?,
            None,
            "Debug maps to a managed Release"
        );
        assert_eq!(
            mapped_import_file("netcore")?,
            Some(wefti_base::BString::from("/sdk/assembly.lib")),
            "a mixed assembly keeps its import library"
        );
        Ok(())
    }
}

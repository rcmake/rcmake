use indexmap::{IndexMap, IndexSet};
use rcmake_base::{BString, list, path_lex::Lexical, truth};
use rcmake_diag::MessageKind;
use rcmake_genex::{ConfigId, EvalContext};
use rcmake_host::{Host, ReadRange, WriteMode, path::to_native};
use rcmake_model::{DirId, GeneratorKind, ProjectModel, Target, TargetId, TargetKind, UsageField};

use super::{definition, expand_rule, join, policy_flags::Flags, shell::FlagEscape};
use crate::{
    CompileUnit, PchDetails, PchSource, ResolveError, ResolvedTarget,
    cxx_modules::generation_location,
    ide::{IdeCustomStep, IdePch},
    sources,
    usage::UsageResolver,
};

/// IDE facts that lowering computes for each target.
#[derive(Default)]
pub(crate) struct IdeLowering {
    /// Custom commands and build events.
    pub(crate) custom: IndexMap<TargetId, Vec<IdeCustomStep>>,
    /// Precompiled headers.
    pub(crate) pch: IndexMap<TargetId, Vec<IdePch>>,
}

pub(super) mod pdb;

const REUSE: &[u8] = b"PRECOMPILE_HEADERS_REUSE_FROM";

pub(super) struct Plan {
    pub(super) arch: Option<BString>,
    pub(super) companion_object: Option<BString>,
    pub(super) header: BString,
    pub(super) source: BString,
    pub(super) artifact: BString,
    pub(super) project_headers: Vec<BString>,
}

#[derive(Clone, Copy)]
pub(super) enum PchFlags<'a> {
    Create(&'a Plan),
    Use(&'a [&'a Plan]),
}

impl<'a> PchFlags<'a> {
    pub(super) fn architecture(self) -> Option<&'a [u8]> {
        match self {
            Self::Create(plan) => plan.arch.as_ref().map(|value| value.as_slice()),
            Self::Use(_) => None,
        }
    }

    pub(super) fn options(
        self,
        model: &ProjectModel,
        target: &Target,
        language: &[u8],
    ) -> Vec<BString> {
        let build = &model.dir(DirId::ROOT).binary_dir;
        self.options_with_root(model, target, language, Some(build), FlagEscape::Shell)
    }

    /// Return the precompiled header options, each escaped with `escape`.
    ///
    /// `cmGeneratorTarget::GetPchCreateCompileOptions` and
    /// `GetPchUseCompileOptions` put the raw `<PCH_HEADER>` and `<PCH_FILE>`
    /// paths in the option list, and `cmLocalGenerator::AppendCompileOptions`
    /// escapes each option. The Xcode escape follows this rule. For example,
    /// `-include<PCH_HEADER>` becomes `'-include/b/cmake_pch.hxx'`. The shell
    /// escape quotes the substituted paths in place.
    fn options_with_root(
        self,
        model: &ProjectModel,
        target: &Target,
        language: &[u8],
        build: Option<&[u8]>,
        escape: FlagEscape,
    ) -> Vec<BString> {
        let quote = |value: &[u8]| escape.apply(value);
        let policy = Flags::new(model, target, language);
        let mut flags = Vec::new();
        if target
            .props
            .get(b"PCH_WARN_INVALID")
            .is_none_or(|value| truth::is_on(value))
        {
            flags.extend(
                policy
                    .option(b"COMPILE_OPTIONS_INVALID_PCH")
                    .into_iter()
                    .flat_map(|value| list::split(value, list::Empty::Drop))
                    .map(|value| quote(&value)),
            );
        }
        let (plan, option): (_, &[u8]) = match self {
            Self::Create(plan) => (plan, b"COMPILE_OPTIONS_CREATE_PCH"),
            Self::Use([plan]) => (*plan, b"COMPILE_OPTIONS_USE_PCH"),
            Self::Use(plans) => {
                flags.extend(
                    plans
                        .iter()
                        .filter_map(|plan| {
                            let arch = plan.arch.as_ref()?;
                            Some([
                                quote(&[b"-Xarch_", arch.as_slice()].concat()),
                                quote(&[b"-include", plan.header.as_slice()].concat()),
                            ])
                        })
                        .flatten(),
                );
                return flags;
            }
        };
        flags.extend(
            policy
                .option(option)
                .into_iter()
                .flat_map(|value| list::split(value, list::Empty::Drop))
                .map(|option| {
                    let expand = |path: BString| match escape {
                        FlagEscape::Shell => escape.apply(&path),
                        FlagEscape::Xcode => path,
                    };
                    let expanded = expand_rule(&option, |key| match key {
                        b"PCH_HEADER" => Some(expand(plan.header.clone())),
                        b"PCH_FILE" => Some(expand(build.map_or_else(
                            || plan.artifact.clone(),
                            |build| join(build, &plan.artifact),
                        ))),
                        _ => None,
                    });
                    match escape {
                        FlagEscape::Shell => expanded,
                        FlagEscape::Xcode => escape.apply(&expanded),
                    }
                }),
        );
        flags
    }
}

#[derive(Default)]
pub(crate) struct Plans {
    owners: IndexMap<TargetId, TargetId>,
    units: IndexMap<(TargetId, BString), Vec<Plan>>,
}

impl Plans {
    pub(crate) fn new(
        model: &ProjectModel,
        targets: &IndexMap<TargetId, &ResolvedTarget>,
        inputs: &IndexMap<TargetId, sources::TargetInputs>,
        config: &ConfigId,
        usage: &mut UsageResolver<'_>,
    ) -> Result<Self, ResolveError> {
        let Some(paths) = usage.source_paths() else {
            return Ok(Self::default());
        };
        let host = paths.host;
        if !model.targets().any(|(_, target)| {
            target.props.get(REUSE).is_some()
                || [
                    UsageField::PrecompileHeaders,
                    UsageField::InterfacePrecompileHeaders,
                ]
                .into_iter()
                .any(|field| !target.usage.entries(field).is_empty())
        }) {
            return Ok(Self::default());
        }
        let mut plans = Self::default();
        let mut warned = IndexSet::new();
        for (&id, resolved) in targets {
            let Some(target) = model.target(id) else {
                continue;
            };
            if disabled(target) {
                continue;
            }
            let owner = reuse_owner(model, id, target, |id, target, name| {
                if warned.insert(id) {
                    paths.emit(
                        model,
                        MessageKind::Warning,
                        generation_location(model, target),
                        format!(
                            "Target \"{name}\" for the \"{}\" target's \"PRECOMPILE_HEADERS_REUSE_FROM\" property has set \"DISABLE_PRECOMPILE_HEADERS\"; ignoring.",
                            target.name
                        ).into(),
                    );
                }
            }).map_err(|body| {
                paths.emit(
                    model,
                    MessageKind::Error,
                    generation_location(model, target),
                    body.clone(),
                );
                ResolveError::Reported(body)
            })?;
            if let Some(owner) = owner {
                plans.owners.insert(id, owner);
                continue;
            }
            let languages = resolved
                .compile_units
                .iter()
                .filter(|unit| !skip_unit(model, target, unit, inputs.get(&id)))
                .filter_map(|unit| resolved.compile_groups.get(unit.group))
                .map(|group| &group.language)
                .collect::<IndexSet<_>>();
            let first_plan = plans.units.len();
            for language in languages {
                let architectures = selected_architectures(model, target, config, language);
                let universal = architectures.len() > 1;
                let architectures = if universal {
                    architectures.into_iter().map(Some).collect()
                } else {
                    vec![None]
                };
                let mut units = Vec::new();
                for (index, arch) in architectures.into_iter().enumerate() {
                    if let Some(plan) = plan(
                        model,
                        host,
                        usage,
                        id,
                        target,
                        config,
                        language,
                        arch,
                        universal && index == 0,
                    )? {
                        units.push(plan);
                    }
                }
                if !units.is_empty() {
                    plans.units.insert((id, language.clone()), units);
                }
            }
            if vs_full_objects(model) {
                let sources = resolved
                    .compile_units
                    .iter()
                    .map(|unit| unit.object.as_slice());
                disambiguate_pch_objects(&mut plans.units.as_mut_slice()[first_plan..], sources);
            }
        }
        Ok(plans)
    }

    pub(super) fn details(
        &self,
        model: &ProjectModel,
        target: &Target,
        resolved: &ResolvedTarget,
        inputs: Option<&sources::TargetInputs>,
    ) -> Result<PchDetails, ResolveError> {
        let mut result = PchDetails::default();
        if self.units.is_empty() {
            return Ok(result);
        }
        let build = &model.dir(DirId::ROOT).binary_dir;
        // Only the File API codemodel reads these flags.
        let escape = FlagEscape::codemodel(model);
        let mut first_group_by_lang: IndexMap<&[u8], usize> = IndexMap::new();
        for unit in &resolved.compile_units {
            let Some(group) = resolved.compile_groups.get(unit.group) else {
                continue;
            };
            if skip_unit(model, target, unit, inputs) {
                continue;
            }
            let Some((_, plans)) = self.find(model, target, resolved, &group.language)? else {
                continue;
            };
            first_group_by_lang
                .entry(group.language.as_slice())
                .or_insert(unit.group);
            let use_flags = super::shell::join_words(PchFlags::Use(&plans).options_with_root(
                model,
                target,
                &group.language,
                Some(build),
                escape,
            ));
            result
                .use_flags
                .insert(unit.source.value.clone(), use_flags);
        }
        // Match `cmLocalGenerator::AddPchDependencies`: iterate languages in the
        // canonical order (`C`, `CXX`, `OBJC`, `OBJCXX`). File API prepends each
        // creator source in reverse order and appends each header in forward order.
        for &(lang, _, _) in LANGUAGES {
            let Some(&group_idx) = first_group_by_lang.get(lang) else {
                continue;
            };
            let lang_bstr = BString::from(lang);
            let Some((owner, plans)) = self.find(model, target, resolved, &lang_bstr)? else {
                continue;
            };
            let flags = |flags: PchFlags<'_>| {
                super::shell::join_words(flags.options_with_root(
                    model,
                    target,
                    lang,
                    Some(build),
                    escape,
                ))
            };
            if owner == resolved.id {
                result.create.extend(plans.iter().map(|plan| PchSource {
                    path: plan.source.clone(),
                    header: plan.header.clone(),
                    group: group_idx,
                    flags: flags(PchFlags::Create(plan)),
                }));
            } else {
                result.create.extend(plans.iter().map(|plan| PchSource {
                    path: BString::default(),
                    header: plan.header.clone(),
                    group: group_idx,
                    flags: BString::default(),
                }));
            }
        }
        Ok(result)
    }

    /// Return the precompiled headers of `target` for an IDE generator.
    pub(super) fn ide(&self, model: &ProjectModel, target: &ResolvedTarget) -> Vec<IdePch> {
        let languages: IndexSet<_> = target
            .compile_groups
            .iter()
            .map(|group| &group.language)
            .collect();
        languages
            .into_iter()
            .filter_map(|language| {
                let owner = self.owner(target.id);
                let plan = self.units.get(&(owner, language.clone()))?.first()?;
                Some(IdePch {
                    language: language.clone(),
                    header: plan.header.clone(),
                    source: plan.source.clone(),
                    artifact: join(&model.dir(DirId::ROOT).binary_dir, &plan.artifact),
                    compile_pdb: None,
                    companion: plan
                        .companion_object
                        .as_ref()
                        .map(|file| join(&model.dir(DirId::ROOT).binary_dir, file)),
                    reuse_from: (owner != target.id).then_some(owner),
                })
            })
            .collect()
    }

    fn owner(&self, target: TargetId) -> TargetId {
        self.owners.get(&target).copied().unwrap_or(target)
    }

    pub(super) fn find(
        &self,
        model: &ProjectModel,
        target: &Target,
        resolved: &ResolvedTarget,
        language: &BString,
    ) -> Result<Option<(TargetId, Vec<&Plan>)>, ResolveError> {
        let owner = self.owner(resolved.id);
        let Some(plans) = self.units.get(&(owner, language.clone())) else {
            return Ok(None);
        };
        if owner == resolved.id {
            return Ok(Some((owner, plans.iter().collect())));
        }
        let archs = selected_architectures(model, target, &resolved.config, language);
        let missing = || {
            ResolveError::Message(
            format!("Target \"{}\" cannot reuse a precompiled header for its selected architectures.", target.name).into()
        )
        };
        let selected = if let [plan] = plans.as_slice()
            && plan.arch.is_none()
        {
            if archs.len() > 1 {
                return Err(missing());
            }
            vec![plan]
        } else {
            if archs.is_empty() {
                return Err(missing());
            }
            archs
                .iter()
                .map(|arch| {
                    plans
                        .iter()
                        .find(|plan| plan.arch.as_ref() == Some(arch))
                        .ok_or_else(missing)
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(Some((owner, selected)))
    }

    pub(crate) fn register_objects(
        &self,
        model: &ProjectModel,
        config: &ConfigId,
        usage: &mut UsageResolver<'_>,
    ) {
        usage.pch_objects.extend(
            model
                .targets()
                .filter(|(_, target)| target.kind == TargetKind::ObjectLibrary)
                .filter_map(|(id, _)| {
                    let objects: Vec<_> =
                        self.object_library_companions(model, id).cloned().collect();
                    (!objects.is_empty()).then(|| ((id, config.clone()), objects))
                }),
        );
    }

    pub(crate) fn object_library_companions(
        &self,
        model: &ProjectModel,
        id: TargetId,
    ) -> impl Iterator<Item = &BString> {
        let owner = self.owner(id);
        let include = owner == id
            || model
                .target(owner)
                .is_some_and(|target| target.kind == TargetKind::ObjectLibrary);
        self.units
            .iter()
            .filter(move |((id, _), _)| include && *id == owner)
            .flat_map(|(_, plans)| {
                plans
                    .iter()
                    .filter_map(|plan| plan.companion_object.as_ref())
            })
    }
}

fn selected_architectures(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
) -> Vec<BString> {
    if model.generator == Some(GeneratorKind::Xcode) {
        return Vec::new();
    }
    super::apple::arch::architectures(model, target, config, language)
}

fn disabled(target: &Target) -> bool {
    target
        .props
        .get(b"DISABLE_PRECOMPILE_HEADERS")
        .is_some_and(|value| truth::is_on(value))
}

pub(super) fn skip_unit(
    model: &ProjectModel,
    target: &Target,
    unit: &CompileUnit,
    inputs: Option<&sources::TargetInputs>,
) -> bool {
    sources::properties(model.dir(target.dir), &unit.source.value)
        .get(b"SKIP_PRECOMPILE_HEADERS")
        .is_some_and(|value| truth::is_on(value))
        || inputs.is_some_and(|inputs| inputs.sources_without_pch.contains(&unit.source.value))
}

fn reuse_owner(
    model: &ProjectModel,
    id: TargetId,
    origin: &Target,
    mut warn: impl FnMut(TargetId, &Target, &BString),
) -> Result<Option<TargetId>, BString> {
    let mut visited = IndexSet::from([id]);
    let (mut current, mut target) = (id, origin);
    while let Some(name) = target.props.get(REUSE).filter(|name| !name.is_empty()) {
        let missing = || -> BString {
            format!(
                "Unable to resolve precompiled header reuse target \"{name}\" for target \"{}\".",
                target.name
            )
            .into()
        };
        let next = model.find_target(target.dir, name).ok_or_else(missing)?;
        let provider = model.target(next).ok_or_else(missing)?;
        if disabled(provider) {
            warn(current, target, name);
            break;
        }
        if !visited.insert(next) {
            return Err(format!("Circular PCH reuse target involving '{}'", provider.name).into());
        }
        (current, target) = (next, provider);
    }
    Ok((current != id).then_some(current))
}

const LANGUAGES: &[(&[u8], &[u8], &[u8])] = &[
    (b"C", b"cmake_pch.h", b".c"),
    (b"CXX", b"cmake_pch.hxx", b".cxx"),
    (b"OBJC", b"cmake_pch.objc.h", b".m"),
    (b"OBJCXX", b"cmake_pch.objcxx.hxx", b".mm"),
];

#[expect(
    clippy::too_many_arguments,
    reason = "Each precompiled header is configured per language and architecture."
)]
fn plan(
    model: &ProjectModel,
    host: &dyn Host,
    usage: &mut UsageResolver<'_>,
    id: TargetId,
    target: &Target,
    config: &ConfigId,
    language: &BString,
    arch: Option<BString>,
    write_plain_header: bool,
) -> Result<Option<Plan>, ResolveError> {
    let Some(&(_, name, suffix)) = LANGUAGES
        .iter()
        .find(|(key, ..)| *key == language.as_slice())
    else {
        return Ok(None);
    };
    let property = |key| definition(model, target.dir, key);
    let Some(extension) =
        property(b"CMAKE_PCH_EXTENSION").filter(|extension| !extension.is_empty())
    else {
        return Ok(None);
    };
    if Flags::new(model, target, language)
        .option(b"COMPILE_OPTIONS_CREATE_PCH")
        .is_none()
    {
        return Ok(None);
    }
    let ctx = EvalContext {
        config: config.clone(),
        language: Some(language.clone()),
        ..EvalContext::default()
    };
    let entries = usage
        .collect(id, UsageField::PrecompileHeaders, &ctx)?
        .entries;
    if entries.is_empty() {
        return Ok(None);
    }
    let linked = property(b"CMAKE_LINK_PCH").is_some_and(|value| truth::is_on(value));
    let stem = arch.as_ref().map_or_else(
        || BString::from("cmake_pch"),
        |arch| [b"cmake_pch_", arch.as_slice()].concat().into(),
    );
    let arch_name = [&stem, name.strip_prefix(b"cmake_pch").unwrap_or(name)].concat();
    let support_dir = super::artifacts::cmf_support_dir(model, target);
    let dir = if model.generator.is_some_and(GeneratorKind::multi_config) && !config.0.is_empty() {
        join(&support_dir, &config.0)
    } else {
        support_dir.clone()
    };
    let relative = join(&dir, &arch_name);
    let root = &model.dir(DirId::ROOT).binary_dir;
    let header = join(root, &relative);
    let source_stem = if linked {
        stem.as_slice()
    } else {
        arch_name.as_slice()
    };
    let source = join(root, &join(&support_dir, &[source_stem, suffix].concat()));
    let companion_object = linked.then(|| companion_object_path(model, target, config, &source));
    let artifact = companion_object.as_ref().map_or_else(
        || [relative.as_slice(), extension.as_slice()].concat().into(),
        |object| with_extension(object, extension),
    );
    let mut content = b"/* generated by CMake */\n\n".to_vec();
    let mut project_headers = Vec::new();
    if let Some(prologue) = property(b"CMAKE_PCH_PROLOGUE") {
        content.extend_from_slice(prologue);
        content.push(b'\n');
    }
    let xcode = model.generator == Some(rcmake_model::GeneratorKind::Xcode);
    if xcode {
        content.extend_from_slice(b"#ifndef CMAKE_SKIP_PRECOMPILE_HEADERS\n");
    } else if language == b"CXX" {
        content.extend_from_slice(b"#ifdef __cplusplus\n");
    }
    for entry in entries {
        content.extend_from_slice(b"#include ");
        if entry.value.starts_with(b"<") || entry.value.starts_with(b"\"") {
            content.extend_from_slice(&entry.value);
        } else {
            if to_native(&entry.value).is_absolute() {
                project_headers.push(entry.value.clone());
            }
            content.push(b'"');
            content.extend_from_slice(&entry.value);
            content.push(b'"');
        }
        content.push(b'\n');
    }
    if xcode {
        content.extend_from_slice(b"#endif // CMAKE_SKIP_PRECOMPILE_HEADERS\n");
    } else if language == b"CXX" {
        content.extend_from_slice(b"#endif // __cplusplus\n");
    }
    if let Some(epilogue) = property(b"CMAKE_PCH_EPILOGUE") {
        content.extend_from_slice(epilogue);
        content.push(b'\n');
    }
    write_source(host, &header, &content)?;
    if write_plain_header {
        write_source(host, &join(root, &join(&dir, name)), &content)?;
    }
    write_source(host, &source, b"/* generated by CMake */\n")?;
    Ok(Some(Plan {
        arch,
        companion_object,
        header,
        source,
        artifact,
        project_headers,
    }))
}

/// Return the object file of the source that builds a linked precompiled
/// header (`cmGeneratorTarget::GetPchFileObject`). The header file has the
/// same path with the `CMAKE_PCH_EXTENSION` extension.
///
/// The Visual Studio generator puts objects in the intermediate directory
/// of the configuration, `<target>.dir/<config>`, and names an object after
/// the stem of its source, for example `cmake_pch.obj`
/// (`cmLocalVisualStudioGenerator::ComputeObjectFilenames`). With the `SHORT`
/// intermediate directory strategy, it uses the hashed names of the other
/// generators.
fn companion_object_path(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    source: &[u8],
) -> BString {
    if vs_full_objects(model) {
        super::compile_object_path(
            model,
            target,
            config,
            source,
            None,
            Some(crate::ide::IdeFlavor::VisualStudio),
        )
    } else {
        super::object_path(model, target, config, source)
    }
}

fn vs_full_objects(model: &ProjectModel) -> bool {
    matches!(model.generator, Some(GeneratorKind::VisualStudio(_)))
        && !super::short_object_paths(model)
}

fn with_extension(path: &[u8], extension: &[u8]) -> BString {
    let (_, old) = Lexical::new(path).stem_extension(true);
    [path.strip_suffix(old).unwrap_or(path), extension]
        .concat()
        .into()
}

/// Give each companion object a free name in the target's object directory.
///
/// As in `cmLocalVisualStudioGenerator::ComputeObjectFilenames`, the count includes the
/// objects of all other sources of the target (`source_objects`), so a user source
/// `src/cmake_pch.cpp` also makes `cmake_pch.obj` collide. The comparison ignores case.
fn disambiguate_pch_objects<'a>(
    groups: &mut indexmap::map::Slice<(TargetId, BString), Vec<Plan>>,
    source_objects: impl IntoIterator<Item = &'a [u8]>,
) {
    let mut counts = IndexMap::<Vec<u8>, usize>::new();
    for plan in groups.iter().flat_map(|(_, plans)| plans.iter()) {
        if let Some(object) = &plan.companion_object {
            *counts.entry(object.to_ascii_lowercase()).or_default() += 1;
        }
    }
    for object in source_objects {
        *counts.entry(object.to_ascii_lowercase()).or_default() += 1;
    }
    for plan in groups.iter_mut().flat_map(|(_, plans)| plans.iter_mut()) {
        let Some(object) = &mut plan.companion_object else {
            continue;
        };
        if counts.get(&object.to_ascii_lowercase()).copied() == Some(1) {
            continue;
        }
        let Some(stem) = object.strip_suffix(b".obj") else {
            continue;
        };
        let Some(pch_ext) = plan.artifact.strip_prefix(stem) else {
            continue;
        };
        let (_, source_ext) = Lexical::new(&plan.source).stem_extension(true);
        let renamed = [stem, source_ext].concat();
        let mut candidate = [renamed.as_slice(), b".obj"].concat();
        let mut index = 0;
        while counts.contains_key(&candidate.to_ascii_lowercase()) {
            index += 1;
            let serial = format!(".{index}");
            candidate = [renamed.as_slice(), serial.as_bytes(), b".obj"].concat();
        }
        plan.artifact = [
            candidate.strip_suffix(b".obj").unwrap_or(&candidate),
            pch_ext,
        ]
        .concat()
        .into();
        counts.insert(candidate.to_ascii_lowercase(), 1);
        *object = candidate.into();
    }
}

fn write_source(host: &dyn Host, path: &BString, contents: &[u8]) -> Result<(), ResolveError> {
    let file = to_native(path);
    let limit = (contents.len() as u64).saturating_add(1);
    if host
        .read(&file, ReadRange::All { limit })
        .is_ok_and(|old| old == contents)
    {
        return Ok(());
    }
    let write = || {
        if let Some(parent) = file.parent() {
            host.create_dir_all(parent)?;
        }
        host.write(&file, contents, WriteMode::Truncate)
    };
    write().map_err(|error| {
        ResolveError::Message(
            format!("Cannot write precompiled header source {path}. {error}").into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use rcmake_host::PureHost;
    use rcmake_model::{BT, ProjectModel, Target, TargetKind, TargetOrigin, UsageField};

    use super::*;
    use crate::{CompileGroup, TargetMetadata};

    #[test]
    fn pch_options_expand_absolute_pch_file_for_owner_and_reuse_target() {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.dir_mut(DirId::ROOT).vars.insert(
            "CMAKE_CXX_COMPILE_OPTIONS_USE_PCH".into(),
            "-include-pch;<PCH_FILE>".into(),
        );
        let owner = Target::new(
            "owner".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let plan = Plan {
            arch: None,
            companion_object: None,
            header: "/out/CMakeFiles/owner.dir/cmake_pch.hxx".into(),
            source: "/out/CMakeFiles/owner.dir/cmake_pch.hxx.cxx".into(),
            artifact: "CMakeFiles/owner.dir/cmake_pch.hxx.pch".into(),
            project_headers: Vec::new(),
        };
        let plans = [&plan];
        let opts = PchFlags::Use(&plans).options(&model, &owner, b"CXX");
        assert_eq!(
            opts,
            vec![
                BString::from("-include-pch"),
                BString::from("/out/CMakeFiles/owner.dir/cmake_pch.hxx.pch"),
            ]
        );
    }

    #[test]
    fn xcode_pch_options_escape_each_substituted_option() {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_CXX_COMPILE_OPTIONS_INVALID_PCH", "-Winvalid-pch"),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH",
                "-Xclang;-emit-pch;-include;<PCH_HEADER>;-x;c++-header",
            ),
            (
                "CMAKE_CXX_COMPILE_OPTIONS_USE_PCH",
                "-Xclang;-include-pch;-Xclang;<PCH_FILE>;-include<PCH_HEADER>",
            ),
        ] {
            root.vars.insert(key.into(), value.into());
        }
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let plan = Plan {
            arch: None,
            companion_object: None,
            header: "/out/app dir/cmake_pch.hxx".into(),
            source: "/out/app dir/cmake_pch.hxx.cxx".into(),
            artifact: "app dir/cmake_pch.hxx.pch".into(),
            project_headers: Vec::new(),
        };
        let plans = [&plan];
        let options = |flags: PchFlags<'_>, escape| {
            let build = Some(b"/out".as_slice());
            let options = flags.options_with_root(&model, &target, b"CXX", build, escape);
            options
                .iter()
                .map(|option| String::from_utf8_lossy(option).into_owned())
                .collect::<Vec<_>>()
        };
        // `AppendCompileOptions` escapes each option after the substitution.
        assert_eq!(
            options(PchFlags::Use(&plans), FlagEscape::Xcode),
            [
                "-Winvalid-pch",
                "-Xclang",
                "-include-pch",
                "-Xclang",
                "'/out/app dir/cmake_pch.hxx.pch'",
                "'-include/out/app dir/cmake_pch.hxx'",
            ]
        );
        assert_eq!(
            options(PchFlags::Create(&plan), FlagEscape::Xcode),
            [
                "-Winvalid-pch",
                "-Xclang",
                "-emit-pch",
                "-include",
                "'/out/app dir/cmake_pch.hxx'",
                "-x",
                "'c++-header'",
            ]
        );
        // The shell escape stays as the Makefile and Ninja generators need it.
        assert_eq!(
            options(PchFlags::Use(&plans), FlagEscape::Shell),
            [
                "-Winvalid-pch",
                "-Xclang",
                "-include-pch",
                "-Xclang",
                "'/out/app dir/cmake_pch.hxx.pch'",
                "-include'/out/app dir/cmake_pch.hxx'",
            ]
        );
    }

    #[test]
    fn pch_details_order_languages_canonically() -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        root.vars
            .insert("CMAKE_PCH_EXTENSION".into(), ".pch".into());
        root.vars.insert(
            "CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH".into(),
            "-x;c++-header;-o;<PCH_FILE>".into(),
        );
        root.vars.insert(
            "CMAKE_OBJCXX_COMPILE_OPTIONS_CREATE_PCH".into(),
            "-x;objective-c++-header;-o;<PCH_FILE>".into(),
        );
        root.vars.insert(
            "CMAKE_CXX_COMPILE_OPTIONS_USE_PCH".into(),
            "-include-pch;<PCH_FILE>".into(),
        );
        root.vars.insert(
            "CMAKE_OBJCXX_COMPILE_OPTIONS_USE_PCH".into(),
            "-include-pch;<PCH_FILE>".into(),
        );

        let mut target = Target::new(
            "qt_core".into(),
            TargetKind::SharedLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target
            .usage
            .fields
            .entry(UsageField::PrecompileHeaders)
            .or_default()
            .push(BT::new("<vector>".into(), Default::default()));
        let id = model.add_target(target)?;

        // Put OBJCXX before CXX in compile_units to confirm canonical LANGUAGES order.
        let resolved = resolved_target(id, "qt_core", &["a.mm", "b.cpp"], &["OBJCXX", "CXX"]);
        let host = PureHost::default();
        let paths = crate::sources::SourcePaths::new(&host);
        let mut usage = UsageResolver::with_source_paths(&model, &paths);
        let targets = IndexMap::from([(id, &resolved)]);
        let plans = Plans::new(
            &model,
            &targets,
            &IndexMap::new(),
            &ConfigId::default(),
            &mut usage,
        )?;
        let raw = model.target(id).ok_or("missing target")?;
        let details = plans.details(&model, raw, &resolved, None)?;
        let sources: Vec<_> = details
            .create
            .iter()
            .map(|entry| entry.path.as_slice())
            .collect();
        assert_eq!(
            sources,
            vec![
                b"/out/CMakeFiles/qt_core.dir/cmake_pch.hxx.cxx".as_slice(),
                b"/out/CMakeFiles/qt_core.dir/cmake_pch.objcxx.hxx.mm".as_slice(),
            ]
        );
        Ok(())
    }

    #[test]
    fn vs_full_pch_names_keep_source_extensions_only_for_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::VisualStudio(rcmake_model::VsVersion::Vs18));
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_PCH_EXTENSION", ".pch"),
            ("CMAKE_LINK_PCH", "ON"),
            ("CMAKE_C_COMPILE_OPTIONS_CREATE_PCH", "/Yc"),
            ("CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH", "/Yc"),
        ] {
            root.vars.insert(key.into(), value.into());
        }
        let mut target = Target::new(
            "lib".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target
            .usage
            .fields
            .entry(UsageField::PrecompileHeaders)
            .or_default()
            .push(BT::new("<stddef.h>".into(), Default::default()));
        let id = model.add_target(target)?;
        let host = PureHost::default();
        let paths = crate::sources::SourcePaths::new(&host);
        let mut usage = UsageResolver::with_source_paths(&model, &paths);
        let config = ConfigId("Debug".into());

        for (files, languages, expected) in [
            (&["a.cpp"][..], &["CXX"][..], &["cmake_pch.pch"][..]),
            (
                &["a.c", "b.cpp"][..],
                &["C", "CXX"][..],
                &["cmake_pch.c.pch", "cmake_pch.cxx.pch"][..],
            ),
        ] {
            let resolved = resolved_target(id, "lib", files, languages);
            let plans = Plans::new(
                &model,
                &IndexMap::from([(id, &resolved)]),
                &IndexMap::new(),
                &config,
                &mut usage,
            )?;
            let outputs = plans.ide(&model, &resolved);
            let artifacts: Vec<_> = outputs.iter().map(|pch| pch.artifact.clone()).collect();
            let expected: Vec<BString> = expected
                .iter()
                .map(|file| format!("/out/lib.dir/Debug/{file}").into())
                .collect();
            assert_eq!(artifacts, expected);
            for pch in outputs {
                let (_, extension) = Lexical::new(&pch.artifact).stem_extension(true);
                assert_eq!(extension, b".pch");
                assert_eq!(pch.companion, Some(with_extension(&pch.artifact, b".obj")));
            }
        }
        Ok(())
    }

    #[test]
    fn vs_full_pch_object_avoids_a_user_source_with_the_same_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::VisualStudio(rcmake_model::VsVersion::Vs18));
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        for (key, value) in [
            ("CMAKE_PCH_EXTENSION", ".pch"),
            ("CMAKE_LINK_PCH", "ON"),
            ("CMAKE_CXX_COMPILE_OPTIONS_CREATE_PCH", "/Yc"),
        ] {
            root.vars.insert(key.into(), value.into());
        }
        let mut target = Target::new(
            "lib".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target
            .usage
            .fields
            .entry(UsageField::PrecompileHeaders)
            .or_default()
            .push(BT::new("<stddef.h>".into(), Default::default()));
        let id = model.add_target(target)?;
        let host = PureHost::default();
        let paths = crate::sources::SourcePaths::new(&host);
        let mut usage = UsageResolver::with_source_paths(&model, &paths);
        let config = ConfigId("Debug".into());
        let mut resolved = resolved_target(
            id,
            "lib",
            &[
                "src/cmake_pch.cpp",
                "src/cmake_pch.cxx.cpp",
                "src/cmake_pch.cxx.1.cpp",
            ],
            &["CXX", "CXX", "CXX"],
        );
        let target = model.target(id).ok_or("target")?;
        for unit in &mut resolved.compile_units {
            unit.object = super::super::compile_object_path(
                &model,
                target,
                &config,
                &unit.source.value,
                None,
                Some(crate::ide::IdeFlavor::VisualStudio),
            );
        }
        assert_eq!(
            resolved.compile_units[0].object,
            "lib.dir/Debug/cmake_pch.obj"
        );
        assert_eq!(
            resolved.compile_units[1].object,
            "lib.dir/Debug/cmake_pch.cxx.obj"
        );
        assert_eq!(
            resolved.compile_units[2].object,
            "lib.dir/Debug/cmake_pch.cxx.1.obj"
        );

        let plans = Plans::new(
            &model,
            &IndexMap::from([(id, &resolved)]),
            &IndexMap::new(),
            &config,
            &mut usage,
        )?;
        let outputs = plans.ide(&model, &resolved);
        let [pch] = outputs.as_slice() else {
            return Err(format!("expected one precompiled header: {outputs:?}").into());
        };
        assert_eq!(pch.artifact, "/out/lib.dir/Debug/cmake_pch.cxx.2.pch");
        assert_eq!(
            pch.companion,
            Some(BString::from("/out/lib.dir/Debug/cmake_pch.cxx.2.obj"))
        );
        Ok(())
    }

    fn resolved_target(
        id: TargetId,
        name: &str,
        files: &[&str],
        languages: &[&str],
    ) -> ResolvedTarget {
        ResolvedTarget {
            rust_main_crate_root: None,
            id,
            config: ConfigId::default(),
            metadata: TargetMetadata {
                name: name.into(),
                kind: TargetKind::StaticLibrary,
                source_dir: "/src".into(),
                binary_dir: "/out".into(),
                backtrace: Default::default(),
                folder: None,
                exclude_from_all: false,
                generator_provided: false,
            },
            artifacts: Default::default(),
            compile_groups: languages
                .iter()
                .map(|&language| CompileGroup {
                    language: language.into(),
                    ..CompileGroup::default()
                })
                .collect(),
            compile_units: files
                .iter()
                .enumerate()
                .map(|(group, name)| CompileUnit {
                    source: BT::new(format!("/src/{name}").into(), Default::default()),
                    object: format!("CMakeFiles/lib.dir/{name}.o").into(),
                    group,
                    scan: false,
                })
                .collect(),
            link: None,
            dependencies: Vec::new(),
            cxx_modules: None,
            fortran: None,
            ide: None,
        }
    }
}

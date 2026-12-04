use indexmap::{IndexMap, IndexSet, map::Entry};
use wefti_base::{BString, path_lex::Lexical, truth};
use wefti_diag::{Backtrace, MessageKind};
use wefti_genex::EvalContext;
use wefti_model::{
    BT, DirId, FileSet, FileSetId, FileSetKind, GeneratorKind, ProjectModel, Target, TargetId,
    TargetKind, UsageField, UsageScope,
};

use crate::{
    ArtifactSet, CompileGroup, CompileUnit, ResolveError, ResolvedTarget, TargetMetadata,
    cxx_modules::{
        is_std_provider, is_synthetic_provider, resolve_module_info, validate_module_scanning,
        validate_module_source,
    },
    ide::{self, IdeCompile},
    lower,
    sources::{self, SourcePaths, TargetInputs, absolute_path, external_object},
    unity,
    usage::{self, UsageResolver},
};

mod rules;
pub(crate) use rules::instantiate_rules;

/// Internal property of a target that the generator creates (`isGeneratorProvided`).
pub(crate) const GENERATOR_PROVIDED: &[u8] = b"_WEFTI_GENERATOR_PROVIDED";

pub(crate) fn resolve_target<'a>(
    model: &'a ProjectModel,
    paths: &SourcePaths<'_>,
    usage: &mut UsageResolver<'a>,
    id: TargetId,
    target: &Target,
    ctx: &EvalContext,
) -> Result<(ResolvedTarget, TargetInputs), ResolveError> {
    let dir = model.dir(target.dir);
    let mut metadata = TargetMetadata {
        name: target.name.clone(),
        kind: target.kind,
        source_dir: dir.source_dir.clone(),
        binary_dir: dir.binary_dir.clone(),
        backtrace: target.backtrace.clone(),
        folder: target.props.get(b"FOLDER").cloned(),
        exclude_from_all: excluded_from_all(model, usage, id, target, ctx)?,
        generator_provided: target.kind == TargetKind::GlobalTarget
            || is_std_provider(target)
            || is_synthetic_provider(target)
            || target.props.get(GENERATOR_PROVIDED).is_some(),
    };
    if let Some(strategy) = lower::install_object_name_strategy(model, target)
        && !matches!(strategy.as_slice(), b"FULL" | b"SHORT")
    {
        let body: BString = format!(
            "Property INSTALL_OBJECT_NAME_STRATEGY of target \"{}\" set to the unsupported strategy {strategy}", target.name
        ).into();
        paths.emit(
            model,
            MessageKind::Error,
            crate::cxx_modules::generation_location(model, target),
            body.clone(),
        );
        return Err(ResolveError::Reported(body));
    }
    let flavor = usage.ide();
    let (mut artifacts, ide) = if let Some(flavor) = flavor {
        let (artifacts, facts) = ide_artifacts(model, usage, id, target, ctx, flavor)?;
        metadata.folder = facts.attributes.get(b"FOLDER".as_slice()).cloned();
        (artifacts, Some(facts))
    } else {
        let artifacts = if lower::artifacts::is_dll_platform(model, target.dir) {
            usage.ide_artifacts(id, &ctx.config)?.0
        } else if has_configured_artifact_path(model, target) {
            let mut artifacts = lower::compute_artifacts(model, target, &ctx.config);
            let (configured, _) = usage.ide_artifacts(id, &ctx.config)?;
            artifacts.file = configured.file;
            artifacts.linker_file = configured.linker_file;
            artifacts.soname_file = configured.soname_file;
            artifacts.import_file = configured.import_file;
            artifacts
        } else {
            lower::compute_artifacts(model, target, &ctx.config)
        };
        (artifacts, None)
    };
    if target.kind == TargetKind::Utility
        && matches!(
            model.generator,
            Some(GeneratorKind::UnixMakefiles | GeneratorKind::NMakeMakefiles)
        )
    {
        artifacts.object_dir = Some(lower::artifacts::cmf_support_dir(model, target));
    }
    let mut resolved = ResolvedTarget {
        rust_main_crate_root: None,
        fortran: None,
        id,
        config: ctx.config.clone(),
        metadata,
        artifacts,
        compile_groups: Vec::new(),
        compile_units: Vec::new(),
        link: None,
        dependencies: Vec::new(),
        cxx_modules: None,
        ide,
    };

    let export_symbol = export_symbol(target);
    let mut dependencies = IndexSet::new();
    let mut inputs = TargetInputs::default();
    let mut groups = IndexMap::new();
    let mut ide_compile = flavor.map(IdeCompile::new);
    let sources = usage.collect_property(id, b"SOURCES", ctx)?.entries;
    let mut membership = crate::pipeline::file_set_membership::Membership::default();
    let (file_sets, members) = collect_file_sets(model, paths, usage, id, ctx, &mut membership)?;
    if !target.file_sets.is_empty()
        && target.policies.policies.get(wefti_diag::PolicyId::new(154))
            == wefti_diag::PolicyStatus::New
        && matches!(
            model.generator,
            Some(wefti_model::GeneratorKind::Ninja | wefti_model::GeneratorKind::NinjaMultiConfig)
        )
    {
        let mut order = crate::FileSetOrder::default();
        for (file, member) in &members {
            let path = || lower::build_relative(model, file);
            if member.set.kind == FileSetKind::Sources
                && member
                    .set
                    .props
                    .get(b"INDEPENDENT_FILES")
                    .is_some_and(|value| truth::is_on(value))
            {
                order.independent.insert(path());
            } else if member.set.scope != UsageScope::Private {
                order.public.insert(path());
            }
        }
        inputs.file_set_order = Some(order);
    }
    if !membership.is_empty() {
        for source in &sources {
            if let Some(value) = paths.resolve_at(model, dir, source)? {
                membership.source(&value);
            }
        }
        membership.validate(model, paths, target)?;
    }
    let unity = paths.unity.as_ref().and_then(|plan| plan.get(&id));
    let collect_unity = paths.unity.is_none() && unity::enabled(target);
    let unity_sources = unity.into_iter().flat_map(|plan| {
        // CMake prepends each unity file, so the last file comes first.
        plan.files
            .iter()
            .rev()
            .map(|(path, file)| (BT::new(path.clone(), target.backtrace.clone()), Some(file)))
    });
    let original_sources = sources
        .into_iter()
        .chain(members.values().map(|member| member.source.clone()))
        .map(|source| (source, None));
    let mut compile_ctx = ctx.clone();
    let mut entry_start = 0;
    let mut entry_backtrace = None::<wefti_diag::Backtrace>;
    for (mut source, unity_file) in unity_sources.chain(original_sources) {
        if entry_backtrace
            .as_ref()
            .is_none_or(|trace| !trace.frames().eq(source.backtrace.frames()))
        {
            entry_start = inputs.sources.len();
            entry_backtrace = Some(source.backtrace.clone());
        }
        if unity_file.is_none() {
            let Some(value) = paths.resolve_at(model, dir, &source)? else {
                inputs.sources.truncate(entry_start);
                break;
            };
            source.value = value;
        }
        if !inputs.sources.insert(source.value.clone()) {
            continue;
        }
        // A unity member gets no compile unit of its own: its unity file compiles it.
        if let Some(plan) = unity
            && let Some(file) = plan.file_for_source(&source.value, &ctx.config)
        {
            if let Some(unity_file) = plan.files.get(file) {
                inputs
                    .unity_members
                    .insert(source.value.clone(), unity_file.language.clone());
            }
            continue;
        }
        let owner = paths.object_owner(&source.value);
        dependencies.extend(owner);
        if matches!(
            target.kind,
            TargetKind::Utility | TargetKind::GlobalTarget | TargetKind::InterfaceLibrary
        ) && !is_std_provider(target)
        {
            continue;
        }
        if owner.is_some() || external_object(dir, &source.value) {
            inputs
                .objects
                .insert(lower::build_relative(model, &source.value));
            continue;
        }
        let member = members.get(&source.value);
        let source_props = paths.properties(dir, &source.value);
        if source_props.get(b"MACOSX_PACKAGE_LOCATION").is_some()
            && lower::is_darwin(model, target.dir)
            && ide::bundle_kind(target) != ide::BundleKind::None
        {
            continue;
        }
        if paths.is_directory(&source.value)
            || member.is_some_and(|member| member.set.kind == FileSetKind::Headers)
        {
            continue;
        }
        let module = member.filter(|member| member.set.kind == FileSetKind::CxxModules);
        let header_only = source_props
            .get(b"HEADER_FILE_ONLY")
            .is_some_and(|value| truth::is_on(value))
            || paths.is_header_only(target.dir, &source.value);
        let language = if header_only {
            None
        } else {
            unity_file
                .map(|file| file.language.clone())
                .or_else(|| {
                    member
                        .and_then(|member| member.set.props.get(b"LANGUAGE"))
                        .or_else(|| source_props.get(b"LANGUAGE"))
                        .filter(|language| !language.is_empty())
                        .cloned()
                })
                .or_else(|| lower::source_language(model, target, &source.value))
        };
        if module.is_some() {
            validate_module_source(model, paths, target, &source.value, language.as_ref())?;
        }
        let Some(language) = language else { continue };
        if language == b"Rust" && target.kind != TargetKind::ObjectLibrary {
            // `cmGeneratorTarget::ComputeKindedSources`: the link step compiles
            // the main crate root, so it gets no compile unit.
            let path = Lexical::new(&lower::join(&dir.source_dir, &source.value)).normalize();
            match &inputs.rust_main_crate_root {
                Some(root) if *root == path => continue,
                Some(_) => {}
                None => {
                    let named = lower::rust::named_crate_root(target).map(|root| {
                        paths.find(dir, root).map_or_else(
                            || absolute_path(&dir.source_dir, root),
                            |found| Lexical::new(&found).normalize(),
                        )
                    });
                    if named.is_none_or(|named| named == path) {
                        inputs.rust_main_crate_root = Some(path);
                        continue;
                    }
                }
            }
        }
        if member.is_some_and(|member| {
            member.set.kind == FileSetKind::Sources
                && member
                    .set
                    .props
                    .get(b"SKIP_PRECOMPILE_HEADERS")
                    .is_some_and(|value| truth::is_on(value))
        }) {
            inputs.sources_without_pch.insert(source.value.clone());
        }
        if collect_unity && let Some(group) = unity::source_group(id, source_props, member) {
            inputs.unity_groups.insert(source.value.clone(), group);
        }
        let group_key = (
            language.clone(),
            member.map(|member| member.id),
            sources::has_source_compile_properties(source_props, &ctx.config)
                .then(|| source.value.clone()),
            unity_file.map(|file| (file.relocatable, file.config_guard)),
        );
        let (group, facts) = match groups.entry(group_key) {
            Entry::Occupied(entry) => (entry.index(), entry.into_mut()),
            Entry::Vacant(entry) => {
                compile_ctx.language = Some(language.clone());
                let (features, flags, defines, includes) =
                    usage.with_compile_group_language(id, &language, |usage| {
                        let features = usage.collect_for_result(
                            id,
                            UsageField::CompileFeatures,
                            &compile_ctx,
                        )?;
                        for feature in &features.entries {
                            if let Err(message) = model
                                .validate_compile_feature(&feature.value, |key| {
                                    lower::definition(model, target.dir, key)
                                })
                            {
                                let mut message = message;
                                if let Some(first) = message.first_mut() {
                                    first.make_ascii_uppercase();
                                }
                                let body = BString::from(format!(
                                    "{message} for target \"{}\".",
                                    target.name
                                ));
                                paths.emit(
                                    model,
                                    MessageKind::Error,
                                    crate::cxx_modules::generation_location(model, target),
                                    body.clone(),
                                );
                                return Err(ResolveError::Reported(body));
                            }
                        }
                        let mut flags = Vec::new();
                        if let Some(value) = target.props.get(b"COMPILE_FLAGS") {
                            if ide_compile.is_some() {
                                let value = usage.eval_ide_property(
                                    id,
                                    b"COMPILE_FLAGS",
                                    value,
                                    &compile_ctx,
                                )?;
                                sources::append_compile_flags(
                                    &mut flags,
                                    &value,
                                    Backtrace::default(),
                                );
                            } else {
                                sources::append_compile_flags(
                                    &mut flags,
                                    value,
                                    Backtrace::default(),
                                );
                            }
                        }
                        for entry in usage
                            .collect_for_result(id, UsageField::CompileOptions, &compile_ctx)?
                            .entries
                        {
                            if let Some(payload) = entry.value.strip_prefix(b"SHELL:") {
                                for arg in crate::usage::link_options::shell_arguments(payload) {
                                    flags.push(BT::new(arg, entry.backtrace.clone()));
                                }
                            } else {
                                flags.push(entry);
                            }
                        }
                        if let Some(option) =
                            lower::warning_as_error_option(model, target, &language)
                        {
                            flags.push(BT::new(option, Backtrace::default()));
                        }
                        let mut defines = strip_define_flags(
                            usage
                                .collect_for_result(
                                    id,
                                    UsageField::CompileDefinitions,
                                    &compile_ctx,
                                )?
                                .entries,
                        );
                        if let Some(symbol) = &export_symbol {
                            // `cmLocalGenerator::AddCompileDefinitions` inserts the automatic
                            // export symbol first with an empty backtrace, winning deduplication
                            // over any explicit duplicate in `COMPILE_DEFINITIONS`.
                            defines.retain(|define| define.value != *symbol);
                            defines.insert(0, BT::new(symbol.clone(), Backtrace::default()));
                        }
                        if target.policies.policies.get(wefti_diag::PolicyId::new(204))
                            == wefti_diag::PolicyStatus::New
                            && lower::compile::msvc::targets_msvc_abi(model, target.dir, &language)
                            && !defines
                                .iter()
                                .any(|define| is_msvc_charset_define(&define.value))
                        {
                            defines.push(BT::new("_MBCS".into(), Backtrace::default()));
                        }
                        let mut includes = usage.collect_includes_for_result(id, &compile_ctx)?;
                        if flavor.is_none() {
                            // `cmLocalGenerator::GetIncludeDirectories` drops the implicit
                            // directories and appends the standard directories.
                            lower::ImplicitIncludes::new(model, target.dir, &language)
                                .strip(&mut includes, 0);
                        }
                        Ok((features, flags, defines, includes))
                    })?;
                if let Some(standard) =
                    lower::required_standard_for_target(model, target, &language, &features.entries)
                {
                    inputs
                        .standard_requirements
                        .insert(language.clone(), standard);
                }
                let group = entry.index();
                let mut facts = CompileGroup {
                    language,
                    flags,
                    source_flag_start: None,
                    source_option_groups: Vec::new(),
                    defines,
                    source_define_start: None,
                    includes,
                    source_include_count: 0,
                    units: Vec::new(),
                };
                let base = ide_compile.as_ref().map(|ide| ide.settings(&facts));
                sources::apply_compile_properties(
                    usage,
                    id,
                    &compile_ctx,
                    &source,
                    member,
                    source_props,
                    &mut facts,
                )?;
                if let Some(file) = unity_file {
                    file.apply_compile_properties(
                        &model.dir(DirId::ROOT).source_dir,
                        &ctx.config,
                        &mut facts,
                    );
                }
                if let (Some(ide), Some(base)) = (&mut ide_compile, base) {
                    ide.record_group(group, base, &facts);
                }
                let facts = entry.insert(facts);
                (group, facts)
            }
        };
        if source_props.get(b"INSTALL_OBJECT_NAME").is_some()
            && let Err(error) =
                sources::install_object_name(model, target.dir, &source.value, &ctx.config)
        {
            return Err(match error {
                ResolveError::Message(body) => {
                    paths.emit(
                        model,
                        MessageKind::Error,
                        crate::cxx_modules::generation_location(model, target),
                        body.clone(),
                    );
                    ResolveError::Reported(body)
                }
                error => error,
            });
        }
        facts.units.push(resolved.compile_units.len());
        if flavor.is_none()
            && !lower::short_object_paths(model)
            && source_props.get(b"OBJECT_NAME").is_some()
        {
            crate::sources::custom_object_name(model, target.dir, &source.value).map_err(
                |error| match error {
                    ResolveError::Message(body) => {
                        paths.emit(
                            model,
                            MessageKind::Error,
                            crate::cxx_modules::generation_location(model, target),
                            body.clone(),
                        );
                        ResolveError::Reported(body)
                    }
                    error => error,
                },
            )?;
        }
        let object = lower::compile_object_path(
            model,
            target,
            &ctx.config,
            &source.value,
            unity_file,
            flavor,
        );
        resolved.compile_units.push(CompileUnit {
            object,
            source,
            group,
            scan: false,
        });
    }
    if let Some(flavor) = flavor {
        // The object names of all object sources must be known before a
        // source with a shared object name gets its long name.
        let shared = ide::SharedObjectNames::new(
            resolved
                .compile_units
                .iter()
                .map(|unit| unit.source.value.as_slice()),
        );
        for unit in &mut resolved.compile_units {
            if shared.contains(&unit.source.value) {
                unit.object = lower::build_relative(
                    model,
                    &ide::unique_object_path(
                        model,
                        target,
                        &ctx.config,
                        &unit.source.value,
                        flavor,
                        &shared,
                    ),
                );
            }
        }
    }
    resolved.compile_groups = groups.into_values().collect();
    if let Some(ide) = ide_compile {
        ide.finish(&mut resolved, model, target, paths, &inputs, &members)?;
    }
    if let (Some(facts), Some(unity)) = (&mut resolved.ide, unity) {
        facts.unity_files = unity
            .files
            .iter()
            .map(|(path, file)| ide::IdeUnityFile {
                path: path.clone(),
                language: file.language.clone(),
                member_sources: file.member_sources(&ctx.config),
            })
            .collect();
    }
    resolve_module_info(
        model,
        paths,
        target,
        &inputs,
        &mut resolved,
        file_sets,
        &members,
        unity,
    );
    if file_sets || resolved.compile_units.iter().any(|unit| unit.scan) {
        validate_module_scanning(model, paths, target, &inputs, file_sets)?;
    }
    resolved.dependencies = dependencies.into_iter().collect();
    resolved.rust_main_crate_root = inputs.rust_main_crate_root.clone();
    Ok((resolved, inputs))
}

fn has_configured_artifact_path(model: &ProjectModel, target: &Target) -> bool {
    (lower::is_darwin(model, target.dir)
        && (ide::bundle_kind(target) != ide::BundleKind::None
            || (target.kind == TargetKind::SharedLibrary
                && target
                    .props
                    .get(b"ENABLE_EXPORTS")
                    .is_some_and(|value| truth::is_on(value)))))
        || target.props.names().iter().any(|key| {
            (key.windows(b"OUTPUT_NAME".len())
                .any(|part| part == b"OUTPUT_NAME")
                || key
                    .windows(b"OUTPUT_DIRECTORY".len())
                    .any(|part| part == b"OUTPUT_DIRECTORY"))
                && target
                    .props
                    .get(key)
                    .is_some_and(|value| value.windows(2).any(|part| part == b"$<"))
        })
}

fn ide_artifacts(
    model: &ProjectModel,
    usage: &mut UsageResolver<'_>,
    id: TargetId,
    target: &Target,
    ctx: &EvalContext,
    flavor: ide::IdeFlavor,
) -> Result<(ArtifactSet, Box<ide::IdeFacts>), ResolveError> {
    let dir = model.dir(target.dir);
    let (artifacts, mut naming) = usage.ide_artifacts(id, &ctx.config)?;
    if flavor == ide::IdeFlavor::Xcode
        && let Some(prefix) = naming
            .dir
            .strip_suffix(ide::XCODE_EFFECTIVE_PLATFORM_SUFFIX)
    {
        // Xcode shell phases expand this form of the build setting in paths.
        naming.dir = [prefix, b"$(EFFECTIVE_PLATFORM_NAME)"].concat().into();
    }
    let bundle = if flavor == ide::IdeFlavor::Xcode {
        ide::bundle_kind(target)
    } else {
        ide::BundleKind::None
    };
    let info_plist = (bundle != ide::BundleKind::None).then(|| {
        absolute_path(
            &dir.binary_dir,
            &[b"CMakeFiles/", target.name.as_slice(), b".dir/Info.plist"].concat(),
        )
    });
    let mut facts = Box::new(ide::IdeFacts {
        naming,
        bundle,
        info_plist,
        ..Default::default()
    });
    facts.collect_properties(usage, target, id, ctx, flavor)?;
    if flavor == ide::IdeFlavor::VisualStudio {
        facts.compile_pdb = lower::artifacts::ide_compile_pdb(
            model,
            target,
            id,
            &ctx.config,
            usage,
            (&facts.naming.prefix, &facts.naming.dir),
        )?;
    }
    Ok((artifacts, facts))
}

pub(crate) struct FileSetMember<'a> {
    pub(crate) id: FileSetId,
    pub(crate) set: &'a FileSet,
    pub(crate) source: BT<BString>,
    pub(crate) relative_directory: BString,
}

pub(crate) fn collect_file_sets<'a>(
    model: &'a ProjectModel,
    paths: &SourcePaths<'_>,
    usage: &mut UsageResolver<'a>,
    id: TargetId,
    ctx: &EvalContext,
    membership: &mut crate::pipeline::file_set_membership::Membership,
) -> Result<(bool, IndexMap<BString, FileSetMember<'a>>), ResolveError> {
    let mut has_modules = false;
    let mut members = IndexMap::new();
    let mut ctx = ctx.clone();
    ctx.head = Some(usage::handle(id));
    for (set_id, set, link_bt) in usage.source_file_sets(id, &ctx)? {
        let is_module = set.kind == FileSetKind::CxxModules;
        has_modules |= is_module;
        let owner = model
            .target(set.target)
            .ok_or_else(|| ResolveError::Message("Unknown file set target.".into()))?;
        let dir = model.dir(owner.dir);
        let mut bases = usage
            .file_set_paths(set.target, b"BASE_DIRS", &set.base_dirs, &ctx)?
            .into_iter()
            .map(|base| absolute_path(&dir.source_dir, &base.value))
            .collect::<Vec<_>>();
        if bases.is_empty() {
            bases.push(dir.source_dir.clone());
        }
        for file in usage.file_set_target_sources(set, &ctx)? {
            let Some(value) = resolved_file_set_member(model, paths, dir, &file)? else {
                continue;
            };
            if set.kind != FileSetKind::Headers {
                membership.member(&value, set_id, &set.name);
            }
            let parent = Lexical::new(&value).parent();
            let relative_directory = bases.iter().find_map(|base| {
                let base = Lexical::new(base);
                let parent = Lexical::new(parent);
                base.prefix(parent).then(|| parent.relative(base)).flatten()
            });
            let relative_directory =
                match relative_directory {
                    Some(path) if path == "." => BString::default(),
                    Some(path) => path,
                    None if !is_module => BString::default(),
                    None => return Err(ResolveError::Message(
                        format!(
                            "File {value} must be in one of the base directories of file set {}.",
                            set.name
                        )
                        .into(),
                    )),
                };
            let source_bt = if set.target != id {
                link_bt.clone().unwrap_or_else(|| file.backtrace.clone())
            } else {
                file.backtrace.clone()
            };
            let member = FileSetMember {
                id: set_id,
                set,
                source: BT::new(value.clone(), source_bt),
                relative_directory,
            };
            match members.entry(value) {
                Entry::Occupied(mut entry) if is_module => {
                    entry.insert(member);
                }
                Entry::Vacant(entry) => {
                    entry.insert(member);
                }
                _ => {}
            }
        }
    }
    Ok((has_modules, members))
}

fn export_symbol(target: &Target) -> Option<BString> {
    let exports = matches!(
        target.kind,
        TargetKind::SharedLibrary | TargetKind::ModuleLibrary
    ) || (target.kind == TargetKind::Executable
        && target
            .props
            .get(b"ENABLE_EXPORTS")
            .is_some_and(|value| truth::is_on(value)));
    if !exports {
        return None;
    }
    if let Some(symbol) = target.props.get(b"DEFINE_SYMBOL") {
        return (!symbol.is_empty()).then(|| symbol.clone());
    }
    let mut symbol = BString::default();
    if target.name.first().is_some_and(u8::is_ascii_digit) {
        symbol.push(b'_');
    }
    symbol.extend(target.name.iter().map(|&byte| {
        if byte.is_ascii_alphanumeric() {
            byte
        } else {
            b'_'
        }
    }));
    symbol.extend_from_slice(b"_EXPORTS");
    Some(symbol)
}

pub(crate) fn find_file_set_member(
    paths: &SourcePaths<'_>,
    dir: &wefti_model::Directory,
    file: &BT<BString>,
) -> Option<BString> {
    paths.find(dir, &file.value)
}

fn resolved_file_set_member(
    model: &ProjectModel,
    paths: &SourcePaths<'_>,
    dir: &wefti_model::Directory,
    file: &BT<BString>,
) -> Result<Option<BString>, ResolveError> {
    paths.resolve_at(model, dir, file)
}

/// Remove a leading `-D` from each definition, as CMake does when it adds definitions
/// to a compile line. A generator expression can produce such a value after the
/// `target_compile_definitions()` command has removed the literal ones.
fn is_msvc_charset_define(define: &[u8]) -> bool {
    matches!(define, b"_UNICODE" | b"_MBCS" | b"_SBCS")
        || define.starts_with(b"_UNICODE=")
        || define.starts_with(b"_MBCS=")
        || define.starts_with(b"_SBCS=")
}

fn strip_define_flags(defines: Vec<BT<BString>>) -> Vec<BT<BString>> {
    let mut seen = IndexMap::new();
    for mut define in defines {
        if define.value.starts_with(b"-D") {
            define.value.drain(..2);
        }
        seen.entry(define.value).or_insert(define.backtrace);
    }
    seen.into_iter()
        .map(|(value, backtrace)| BT::new(value, backtrace))
        .collect()
}

/// Evaluate `EXCLUDE_FROM_ALL` for one configuration. The property can hold a
/// generator expression, for example `$<NOT:$<CONFIG:Release>>`.
fn excluded_from_all(
    model: &ProjectModel,
    usage: &mut UsageResolver<'_>,
    id: TargetId,
    target: &Target,
    ctx: &EvalContext,
) -> Result<bool, ResolveError> {
    let Some(value) = target
        .props
        .get(b"EXCLUDE_FROM_ALL")
        .filter(|value| value.windows(2).any(|pair| pair == b"$<"))
    else {
        return Ok(model.excluded_from_all(target));
    };
    let ctx = EvalContext {
        head: Some(usage::handle(id)),
        current: Some(usage::handle(id)),
        ..ctx.clone()
    };
    usage
        .eval_ide_property(id, b"EXCLUDE_FROM_ALL", value, &ctx)
        .map(|value| truth::is_on(&value))
}

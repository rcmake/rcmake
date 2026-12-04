use indexmap::{IndexMap, IndexSet};
use wefti_base::truth;
use wefti_diag::{
    DiagAction, DiagCategory, Diagnostic, Effect, Location, MessageKind, RenderOptions,
};
use wefti_host::{Host, Stream};
use wefti_model::{InstallKind, Target, TargetId, TargetKind};

use super::super::compute_artifacts;
use super::projection::{Projection, file_path};
use super::{
    BString, Backtrace, ConfigId, DirId, EvaluateInstall, GeneratorKind, Group, InstallAction,
    InstallActionKind, InstallManifest, InstallObjectName, InstallOptions, InstallRule, Lexical,
    ProjectModel, ResolveError, ResolvedTarget, RuntimeEdits, action_configs, add_bmi_include,
    definition, eval_destination, file_action, join, list, matches_config, target_options,
};
use crate::{NamelinkMode, TargetFileInstaller, TargetFileKind};

pub(super) fn warn_framework_change(
    model: &ProjectModel,
    index: usize,
    rule: &InstallRule,
    host: &dyn Host,
) -> Result<(), crate::ResolveError> {
    let InstallKind::Targets { targets, .. } = &rule.kind else {
        return Ok(());
    };
    let category = DiagCategory::Author;
    let action = model
        .global
        .props
        .get(format!("_WEFTI_INSTALL_{index}_AUTHOR_ACTION").as_bytes())
        .and_then(|value| DiagAction::parse(value))
        .unwrap_or_else(|| category.default_action());
    if action == DiagAction::Ignore {
        return Ok(());
    }
    for target in targets
        .iter()
        .filter_map(|&id| model.target(id).map(|target| (id, target)))
    {
        let (id, target) = target;
        if !super::super::is_darwin(model, target.dir)
            || !framework_added_after_install(model, index, id, target)
        {
            continue;
        }
        let error = action > DiagAction::Warn;
        let body: BString = format!(
            "Target '{}' was changed to a FRAMEWORK sometime after install().  This may result in the wrong install DESTINATION.  Set the FRAMEWORK property earlier.",
            target.name,
        ).into();
        let diagnostic = Diagnostic {
            annotations: None,
            kind: if error {
                MessageKind::AuthorError
            } else {
                MessageKind::AuthorWarning
            },
            effect: Effect::None,
            category: Some(category),
            policy: None,
            location: Location::Backtrace(
                rule.backtrace
                    .frames()
                    .filter(|frame| frame.name.is_some())
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .fold(Backtrace::default(), |trace, frame| {
                        trace.push(frame.clone())
                    }),
            ),
            body: body.clone(),
        };
        host.write_out(
            Stream::Stderr,
            &wefti_diag::render(
                &diagnostic,
                &RenderOptions {
                    relative_base: Some(model.dir(DirId::ROOT).source_dir.clone()),
                    ..RenderOptions::default()
                },
            ),
        );
        if error {
            return Err(crate::ResolveError::Reported(body));
        }
    }
    Ok(())
}

fn framework_added_after_install(
    model: &ProjectModel,
    index: usize,
    id: TargetId,
    target: &Target,
) -> bool {
    matches!(
        crate::ide::bundle_kind(target),
        crate::ide::BundleKind::Framework { .. }
    ) && model
        .global
        .props
        .get(format!("_WEFTI_INSTALL_{index}_FRAMEWORK_{}", id.index()).as_bytes())
        .is_some_and(|value| !truth::is_on(value))
}

type TargetSelection<'a> = (
    &'a [TargetId],
    Option<&'a IndexMap<TargetId, IndexSet<ConfigId>>>,
);

pub(super) fn lower(
    model: &ProjectModel,
    (index, rule): (usize, &InstallRule),
    (targets, configs, (ids, dependencies), edits, (strip, usage)): (
        &[ResolvedTarget],
        &[ConfigId],
        TargetSelection<'_>,
        &RuntimeEdits,
        (
            &mut super::strip::Tools<'_>,
            &mut crate::usage::UsageResolver<'_>,
        ),
    ),
    recorded: &[&[u8]],
    manifest: &mut InstallManifest,
    make_action: &impl Fn(&InstallOptions, &[u8], InstallActionKind) -> InstallAction,
    (eval, object_name, facts): (
        &mut EvaluateInstall<'_>,
        &mut InstallObjectName<'_>,
        &mut crate::InstallTargetFacts,
    ),
) -> Result<(), ResolveError> {
    let options = &rule.options;
    let multi = configs.len() > 1 || model.generator.is_some_and(GeneratorKind::multi_config);
    let source = &model.dir(rule.dir).source_dir;
    let groups = target_options(recorded);
    let roots = ids.iter().map(|id| (id, None));
    let dependencies = dependencies
        .into_iter()
        .flatten()
        .map(|(id, configs)| (id, Some(configs)));
    for (id, dependency_configs) in roots.chain(dependencies) {
        let runtime_only = dependency_configs.is_some();
        let Some(raw) = model.target(*id).filter(|raw| !raw.is_imported()) else {
            continue;
        };
        let matching: Vec<_> = targets
            .iter()
            .filter(|t| {
                t.id == *id && dependency_configs.is_none_or(|configs| configs.contains(&t.config))
            })
            .collect();
        let framework = super::super::is_darwin(model, raw.dir)
            && matches!(
                crate::ide::bundle_kind(raw),
                crate::ide::BundleKind::Framework { .. }
            )
            && !framework_added_after_install(model, index, *id, raw);
        let plan = Generators::new(
            model,
            raw,
            (&groups, options),
            (runtime_only, framework),
            &matching,
        );
        if plan.target {
            facts.have_install_rule.insert(*id);
        }
        let object_library = raw.kind == TargetKind::ObjectLibrary;
        if object_library {
            let object_options = groups
                .get(b"OBJECTS".as_slice())
                .map_or_else(|| options.clone(), |group| group.merge(options));
            let install_objects = !runtime_only
                && object_options
                    .destination
                    .as_ref()
                    .is_some_and(|value| !value.is_empty());
            for target in matching.iter().filter(|_| install_objects) {
                // The generator exists for every configuration. Only the
                // installs of a matching configuration are actions.
                let installs = matches_config(&object_options, &target.config);
                let mut options = object_options.clone();
                eval_destination(&mut options, raw.dir, &target.config, rule, eval)?;
                let destination = options
                    .destination
                    .as_deref()
                    .map_or(b"".as_slice(), Vec::as_slice);
                let projection = Projection {
                    rule: index,
                    target: *id,
                    config: &target.config,
                };
                let mut paths = Vec::new();
                let object_directory = super::super::artifacts::object_install_directory(
                    model,
                    raw,
                    &target.config,
                    destination,
                );
                for unit in &target.compile_units {
                    let custom_name = object_name(raw.dir, &target.config, &unit.source.value)?;
                    let object = super::objects::ObjectPaths::new(
                        model,
                        raw,
                        unit,
                        &object_directory,
                        &custom_name,
                    );
                    paths.push(object.installer_path(destination));
                    if installs {
                        let mut action = object.action(&options, make_action);
                        action.configurations = vec![target.config.0.clone()];
                        manifest.actions.push(action);
                    }
                }
                let action =
                    make_action(&options, b"", InstallActionKind::Code(BString::default()));
                projection.add(manifest, &action, false, NamelinkMode::None, paths);
            }
        }
        for target in matching.iter().filter(|_| !object_library) {
            let per_config = multi || matching.len() > 1;
            let projection = Projection {
                rule: index,
                target: *id,
                config: &target.config,
            };
            if raw.kind == TargetKind::SharedLibrary
                && super::super::artifacts::is_dll_platform(model, raw.dir)
            {
                if !runtime_only
                    && groups
                        .get(b"LIBRARY".as_slice())
                        .is_some_and(|group| group.namelink_only)
                {
                    continue;
                }
                let artifacts = &target.artifacts;
                let runtime = groups
                    .get(b"RUNTIME".as_slice())
                    .map_or_else(|| options.clone(), |group| group.merge(options));
                let archive = groups
                    .get(b"ARCHIVE".as_slice())
                    .map_or_else(|| options.clone(), |group| group.merge(options));
                let has_destination = |options: &InstallOptions| {
                    options
                        .destination
                        .as_ref()
                        .is_some_and(|path| !path.is_empty())
                };
                let explicit = has_destination(&runtime) || has_destination(&archive);
                for (file, mut options, file_type, variable, fallback) in [
                    (
                        &artifacts.import_file,
                        archive,
                        b"STATIC_LIBRARY".as_slice(),
                        b"CMAKE_INSTALL_LIBDIR".as_slice(),
                        b"lib".as_slice(),
                    ),
                    (
                        &artifacts.file,
                        runtime,
                        b"SHARED_LIBRARY".as_slice(),
                        b"CMAKE_INSTALL_BINDIR".as_slice(),
                        b"bin".as_slice(),
                    ),
                ] {
                    let Some(file) = file else { continue };
                    let installs = matches_config(&options, &target.config);
                    if (runtime_only && file_type == b"STATIC_LIBRARY")
                        || (!runtime_only && explicit && !has_destination(&options))
                        || (configs.is_empty() && !installs)
                    {
                        continue;
                    }
                    let declared_optional = options.optional;
                    if file_type == b"STATIC_LIBRARY" {
                        options.optional = true;
                    }
                    if per_config && installs {
                        options.configurations = vec![target.config.0.clone()];
                    }
                    let default = definition(model, rule.dir, variable)
                        .map_or(fallback, |value| value.as_slice());
                    if !has_destination(&options) {
                        options.destination = Some(default.into());
                    }
                    eval_destination(&mut options, raw.dir, &target.config, rule, eval)?;
                    let path = file_path(&model.dir(DirId::ROOT).binary_dir, file);
                    let kind = file_action(file_type, vec![path.0.clone()], &options);
                    let action = make_action(&options, default, kind);
                    let mut projection_action = action.clone();
                    projection_action.optional = declared_optional;
                    projection.add(
                        manifest,
                        &projection_action,
                        file_type == b"STATIC_LIBRARY",
                        NamelinkMode::None,
                        vec![path],
                    );
                    if per_config && !installs {
                        continue;
                    }
                    let strip_action = (file_type == b"SHARED_LIBRARY")
                        .then(|| {
                            strip.action(
                                model,
                                raw,
                                &action,
                                options
                                    .rename
                                    .unwrap_or_else(|| Lexical::new(file).filename().into()),
                            )
                        })
                        .flatten();
                    manifest.actions.push(action);
                    manifest.actions.extend(strip_action);
                }
                continue;
            }
            let layout = if super::super::is_darwin(model, raw.dir) {
                crate::ide::bundle_kind(raw)
            } else {
                crate::ide::BundleKind::None
            };
            let dll = super::super::artifacts::is_dll_platform(model, raw.dir);
            let Some((mut class, file_type, fallback)) =
                target_install_kind(target.metadata.kind, &layout, dll)
            else {
                continue;
            };
            if class == b"FRAMEWORK" && framework_added_after_install(model, index, *id, raw) {
                class = if raw.kind == TargetKind::StaticLibrary {
                    b"ARCHIVE"
                } else {
                    b"LIBRARY"
                };
            }
            let extra = groups.get(class);
            let mut options = extra.map_or_else(|| options.clone(), |extra| extra.merge(options));
            let runtime_group = Group {
                namelink_skip: true,
                ..Group::default()
            };
            let extra = if runtime_only {
                Some(&runtime_group)
            } else {
                extra
            };
            let installs = matches_config(&options, &target.config);
            if configs.is_empty() && !installs {
                continue;
            }
            // In a multi-configuration build, a configuration that the rule
            // does not select keeps the installer for the target destinations
            // (`cmFileAPICodemodel.cxx`), but gets no install actions.
            let record_only = per_config && !installs;
            if per_config && installs {
                options.configurations = vec![target.config.0.clone()];
            }
            let artifacts = if target.artifacts.file.is_some() {
                target.artifacts.clone()
            } else {
                compute_artifacts(model, raw, &target.config)
            };
            let bin = &model.dir(DirId::ROOT).binary_dir;
            let bundle_root = artifacts
                .file
                .as_ref()
                .and_then(|file| layout.root(file))
                .map(BString::from);
            let mut files = if layout == crate::ide::BundleKind::None {
                artifact_paths(&artifacts, extra)
            } else {
                bundle_root.iter().collect()
            };
            let (key, default) = fallback;
            let default = definition(model, rule.dir, key).map_or(default, |v| v.as_slice());
            if !configs.is_empty() {
                options.destination.get_or_insert_with(|| default.into());
                eval_destination(&mut options, raw.dir, &target.config, rule, eval)?;
            }
            if !runtime_only
                && matches!(layout, crate::ide::BundleKind::Framework { .. })
                && groups
                    .get(b"LIBRARY".as_slice())
                    .is_some_and(|group| group.namelink_only)
            {
                continue;
            }
            let projection_action = make_action(
                &options,
                default,
                InstallActionKind::Code(BString::default()),
            );
            if raw.kind == TargetKind::SharedLibrary && layout == crate::ide::BundleKind::None {
                projection.library(
                    manifest,
                    &projection_action,
                    bin,
                    (&artifacts, extra, false),
                );
            } else {
                let paths = if let Some(root) = &bundle_root {
                    let installed = artifacts
                        .file
                        .as_ref()
                        .and_then(|file| {
                            Lexical::new(file).relative(Lexical::new(Lexical::new(root).parent()))
                        })
                        .unwrap_or_else(|| Lexical::new(root).filename().into());
                    vec![(join(bin, root), installed)]
                } else {
                    files
                        .iter()
                        .map(|file| {
                            let (from, to) = file_path(bin, file);
                            (from, options.rename.clone().unwrap_or(to))
                        })
                        .collect()
                };
                projection.add(
                    manifest,
                    &projection_action,
                    false,
                    NamelinkMode::None,
                    paths,
                );
            }
            let namelink = take_namelink(&artifacts, extra, &mut files);
            if !record_only && !files.is_empty() {
                let installed = artifacts.file.as_ref().and_then(|file| {
                    if files.contains(file) {
                        let name = options
                            .rename
                            .clone()
                            .unwrap_or_else(|| Lexical::new(file).filename().into());
                        Some(name)
                    } else if let Some(root) =
                        bundle_root.as_ref().filter(|root| files.contains(root))
                    {
                        let relative = Lexical::new(file).relative(Lexical::new(root))?;
                        let name = options
                            .rename
                            .as_deref()
                            .map_or_else(|| Lexical::new(root).filename(), Vec::as_slice);
                        Some(join(name, &relative))
                    } else {
                        None
                    }
                });
                let edit = edits
                    .get(&(*id, target.config.clone()))
                    .zip(installed.as_ref());
                let files = files.into_iter().map(|path| join(bin, path)).collect();
                let action = make_action(
                    &options,
                    default,
                    if layout == crate::ide::BundleKind::None {
                        file_action(file_type, files, &options)
                    } else {
                        InstallActionKind::Directory {
                            dirs: files,
                            options: vec!["USE_SOURCE_PERMISSIONS".into()],
                        }
                    },
                );
                let configured = !action.configurations.is_empty();
                let as_code = |code| InstallAction {
                    kind: InstallActionKind::Code(code),
                    ..action.clone()
                };
                let (check, change) = edit.map_or((None, None), |(edit, name)| {
                    let check = edit
                        .check(&action.destination, name, configured)
                        .map(as_code);
                    let change = as_code(edit.render(&action.destination, name, configured));
                    (check, Some(change))
                });
                let ios_combined_action = installed
                    .as_ref()
                    .filter(|_| ios_install_combined_enabled(model, raw))
                    .map(|name| {
                        as_code(ios_install_combined_code(
                            &raw.name,
                            &action.destination,
                            name,
                            configured,
                        ))
                    });
                let strip_action = if matches!(layout, crate::ide::BundleKind::App { .. }) {
                    None
                } else {
                    installed.and_then(|name| strip.action(model, raw, &action, name))
                };
                manifest.actions.extend(check);
                manifest.actions.push(action);
                manifest.actions.extend(change);
                manifest.actions.extend(ios_combined_action);
                manifest.actions.extend(strip_action);
            }
            if !runtime_only
                && raw.kind == TargetKind::Executable
                && dll
                && raw
                    .props
                    .get(b"ENABLE_EXPORTS")
                    .is_some_and(|value| truth::is_on(value))
                && let Some(import_file) = &artifacts.import_file
            {
                let mut archive = groups
                    .get(b"ARCHIVE".as_slice())
                    .map_or_else(|| rule.options.clone(), |group| group.merge(&rule.options));
                if archive
                    .destination
                    .as_ref()
                    .is_some_and(|path| !path.is_empty())
                {
                    let archive_installs = matches_config(&archive, &target.config);
                    if archive_installs || per_config {
                        archive.optional = true;
                        if per_config && archive_installs {
                            archive.configurations = vec![target.config.0.clone()];
                        }
                        eval_destination(&mut archive, raw.dir, &target.config, rule, eval)?;
                        let path = file_path(bin, import_file);
                        let default_lib = definition(model, rule.dir, b"CMAKE_INSTALL_LIBDIR")
                            .map_or(b"lib".as_slice(), |value| value.as_slice());
                        let kind = file_action(b"STATIC_LIBRARY", vec![path.0.clone()], &archive);
                        let action = make_action(&archive, default_lib, kind);
                        projection.add(manifest, &action, true, NamelinkMode::None, vec![path]);
                        if archive_installs {
                            manifest.actions.push(action);
                        }
                    }
                }
            }
            if !runtime_only
                && layout == crate::ide::BundleKind::None
                && let Some(stub) = &artifacts.import_file
                && stub.ends_with(b".tbd")
            {
                let group = groups.get(b"ARCHIVE".as_slice());
                let mut stub_options =
                    group.map_or_else(|| rule.options.clone(), |group| group.merge(&rule.options));
                let stub_installs = matches_config(&stub_options, &target.config);
                if stub_installs || per_config {
                    stub_options.optional = true;
                    if per_config && stub_installs {
                        stub_options.configurations = vec![target.config.0.clone()];
                    }
                    eval_destination(&mut stub_options, raw.dir, &target.config, rule, eval)?;
                    let fresh: &crate::usage::UsageResolver<'_> = usage.fresh();
                    let path = |kind| {
                        fresh.artifact(*id, kind, wefti_genex::ArtifactPart::Full, &target.config)
                    };
                    let stubs = crate::ArtifactSet {
                        file: Some(stub.clone()),
                        soname_file: path(wefti_genex::ArtifactKind::SonameImportFile),
                        linker_file: path(wefti_genex::ArtifactKind::LinkerImportFile),
                        ..Default::default()
                    };
                    let stub_action = make_action(
                        &stub_options,
                        default,
                        InstallActionKind::Code(BString::default()),
                    );
                    projection.library(manifest, &stub_action, bin, (&stubs, group, true));
                    let mut files = artifact_paths(&stubs, group);
                    let namelink = take_namelink(&stubs, group, &mut files);
                    if stub_installs && !files.is_empty() {
                        let kind = file_action(
                            b"STATIC_LIBRARY",
                            files.into_iter().map(|path| join(bin, path)).collect(),
                            &stub_options,
                        );
                        manifest
                            .actions
                            .push(make_action(&stub_options, default, kind));
                    }
                    if let Some((component, linker)) = namelink.filter(|_| stub_installs) {
                        stub_options.component = Some(component.into());
                        let kind =
                            file_action(b"STATIC_LIBRARY", vec![join(bin, linker)], &stub_options);
                        manifest
                            .actions
                            .push(make_action(&stub_options, default, kind));
                    }
                }
            }
            if let Some((component, file)) = namelink.filter(|_| !record_only) {
                options.component = Some(component.into());
                let kind = file_action(file_type, vec![join(bin, file)], &options);
                manifest.actions.push(make_action(&options, default, kind));
            }
        }
        if runtime_only {
            continue;
        }
        if matches!(
            model.generator,
            Some(GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig)
        ) {
            let bmi = groups
                .get(b"CXX_MODULES_BMI".as_slice())
                .map_or_else(|| options.clone(), |group| group.merge(options));
            if bmi
                .destination
                .as_ref()
                .is_some_and(|destination| !destination.is_empty())
            {
                for target in &matching {
                    if target
                        .compile_groups
                        .iter()
                        .any(|group| group.language == b"CXX")
                    {
                        let mut bmi = bmi.clone();
                        eval_destination(&mut bmi, raw.dir, &target.config, rule, eval)?;
                        add_bmi_include(
                            manifest,
                            model,
                            rule,
                            &bmi,
                            target,
                            multi || matching.len() > 1,
                        );
                    }
                }
            }
        }
        if !plan.files {
            continue;
        }
        for (key, file_kind) in [
            (b"PRIVATE_HEADER".as_slice(), TargetFileKind::PrivateHeader),
            (b"PUBLIC_HEADER", TargetFileKind::PublicHeader),
            (b"RESOURCE", TargetFileKind::Resource),
        ] {
            let property = String::from_utf8_lossy(key);
            let snapshot = format!("_WEFTI_INSTALL_{index}_{property}_{}", id.index());
            let Some(headers) = model
                .global
                .props
                .get(snapshot.as_bytes())
                .or_else(|| raw.props.get(key))
            else {
                continue;
            };
            let expand_headers = super::has_genex(headers);
            let mut eval_headers = |config: &ConfigId| -> Result<Vec<BString>, ResolveError> {
                let evaluated = if expand_headers {
                    let context = wefti_genex::EvalContext {
                        config: config.clone(),
                        head: Some(crate::usage::handle(*id)),
                        current: Some(crate::usage::handle(*id)),
                        site: wefti_genex::EvalSite {
                            backtrace: rule.backtrace.clone(),
                            property: Some(key.into()),
                        },
                        ..wefti_genex::EvalContext::default()
                    };
                    wefti_genex::evaluate(
                        &wefti_genex::parse(headers)?,
                        &context,
                        &mut usage.fresh().host(raw.dir),
                    )?
                    .0
                } else {
                    headers.clone()
                };
                Ok(list::split(&evaluated, list::Empty::Drop)
                    .iter()
                    .map(|path| join(source, path))
                    .collect())
            };
            let options = groups
                .get(key)
                .map_or_else(|| options.clone(), |extra| extra.merge(options));
            // A header without its own destination installs to the
            // default only when no artifact destination is given.
            let own_destination = options
                .destination
                .as_ref()
                .is_some_and(|path| !path.is_empty());
            if !own_destination && (key == b"RESOURCE" || plan.artifacts_specified) {
                continue;
            }
            let default = definition(model, rule.dir, b"CMAKE_INSTALL_INCLUDEDIR")
                .map_or(b"include".as_slice(), |value| value.as_slice());
            let mut options = options;
            if !configs.is_empty() {
                options.destination.get_or_insert_with(|| default.into());
            }
            for target in &matching {
                let files = eval_headers(&target.config)?;
                if files.is_empty() {
                    continue;
                }
                let mut resolved = options.clone();
                eval_destination(&mut resolved, rule.dir, &target.config, rule, eval)?;
                let action = make_action(
                    &resolved,
                    default,
                    InstallActionKind::Code(BString::default()),
                );
                facts.file_installers.push(TargetFileInstaller {
                    rule: index,
                    target: *id,
                    config: target.config.clone(),
                    kind: file_kind,
                    destination: action.destination,
                    component: action.component,
                    optional: action.optional,
                    exclude_from_all: action.exclude_from_all,
                    configurations: action.configurations,
                    files,
                });
            }
            for config in action_configs(configs, &options, expand_headers, multi) {
                let mut options = options.clone();
                let files = if let Some(config) = config {
                    eval_destination(&mut options, rule.dir, config, rule, eval)?;
                    if multi {
                        options.configurations = vec![config.0.clone()];
                    }
                    eval_headers(config)?
                } else {
                    let fallback = configs
                        .first()
                        .cloned()
                        .unwrap_or_else(|| ConfigId(BString::default()));
                    eval_headers(&fallback)?
                };
                if !files.is_empty() {
                    let kind = file_action(b"FILE", files, &options);
                    manifest.actions.push(make_action(&options, default, kind));
                }
            }
        }
    }
    Ok(())
}

/// The generators that one `install(TARGETS)` rule creates for one target
/// (`cmInstallCommand.cxx`, `HandleTargetsMode`). The decisions do not depend
/// on the build configuration.
struct Generators {
    /// A target or C++ module BMI generator, which sets
    /// `cmTarget::SetHaveInstallRule`.
    target: bool,
    /// The `PRIVATE_HEADER`, `PUBLIC_HEADER`, and `RESOURCE` generators can
    /// exist: the target is not a framework and the rule is not namelink only.
    files: bool,
    /// An artifact destination was given (`artifactsSpecified`). Then a header
    /// without its own destination gets no generator.
    artifacts_specified: bool,
}

impl Generators {
    fn new(
        model: &ProjectModel,
        raw: &Target,
        (groups, options): (&IndexMap<&[u8], Group<'_>>, &InstallOptions),
        (runtime_only, framework): (bool, bool),
        targets: &[&ResolvedTarget],
    ) -> Self {
        let has_destination = |key: &[u8]| {
            groups
                .get(key)
                .map_or_else(|| options.clone(), |group| group.merge(options))
                .destination
                .is_some_and(|path| !path.is_empty())
        };
        let namelink_only = |key: &[u8]| groups.get(key).is_some_and(|group| group.namelink_only);
        let none = Self {
            target: false,
            files: false,
            artifacts_specified: false,
        };
        if runtime_only {
            return Self {
                target: matches!(
                    raw.kind,
                    TargetKind::SharedLibrary | TargetKind::ModuleLibrary
                ),
                ..none
            };
        }
        let dll = super::super::artifacts::is_dll_platform(model, raw.dir);
        // (target generator, artifacts specified, namelink only)
        let (target, artifacts_specified, namelink) = match raw.kind {
            TargetKind::SharedLibrary | TargetKind::StaticLibrary
                if (framework || (dll && raw.kind == TargetKind::SharedLibrary))
                    && namelink_only(b"LIBRARY") =>
            {
                // `NAMELINK_ONLY` skips the target before any other generator.
                return none;
            }
            TargetKind::SharedLibrary if framework => (true, false, false),
            TargetKind::SharedLibrary if dll => (
                true,
                has_destination(b"ARCHIVE") || has_destination(b"RUNTIME"),
                false,
            ),
            TargetKind::SharedLibrary => {
                let stubs = targets.iter().any(|target| {
                    target
                        .artifacts
                        .import_file
                        .as_ref()
                        .is_some_and(|file| file.ends_with(b".tbd"))
                });
                if stubs {
                    (
                        true,
                        has_destination(b"LIBRARY") || has_destination(b"ARCHIVE"),
                        namelink_only(b"ARCHIVE"),
                    )
                } else {
                    (true, has_destination(b"LIBRARY"), namelink_only(b"LIBRARY"))
                }
            }
            TargetKind::StaticLibrary if framework => (true, false, false),
            TargetKind::StaticLibrary => (true, has_destination(b"ARCHIVE"), false),
            TargetKind::ModuleLibrary => (true, false, namelink_only(b"LIBRARY")),
            TargetKind::ObjectLibrary => (has_destination(b"OBJECTS"), false, false),
            TargetKind::Executable => {
                let exports = raw
                    .props
                    .get(b"ENABLE_EXPORTS")
                    .is_some_and(|value| truth::is_on(value));
                let app = matches!(
                    crate::ide::bundle_kind(raw),
                    crate::ide::BundleKind::App { .. }
                ) && super::super::is_darwin(model, raw.dir);
                let import = dll && exports && has_destination(b"ARCHIVE");
                (true, !app && (has_destination(b"RUNTIME") || import), false)
            }
            _ => (false, false, false),
        };
        Self {
            target: target || has_destination(b"CXX_MODULES_BMI"),
            files: !framework && !namelink,
            artifacts_specified,
        }
    }
}

type TargetInstallKind = (&'static [u8], &'static [u8], (&'static [u8], &'static [u8]));

fn target_install_kind(
    kind: TargetKind,
    layout: &crate::ide::BundleKind,
    dll: bool,
) -> Option<TargetInstallKind> {
    use crate::ide::BundleKind;
    match layout {
        BundleKind::Framework { .. } => {
            return Some((
                b"FRAMEWORK",
                b"DIRECTORY",
                (b"CMAKE_INSTALL_LIBDIR", b"lib"),
            ));
        }
        BundleKind::App { .. } => {
            return Some((b"BUNDLE", b"DIRECTORY", (b"CMAKE_INSTALL_BINDIR", b"bin")));
        }
        _ => {}
    }
    match kind {
        TargetKind::Executable => {
            Some((b"RUNTIME", b"EXECUTABLE", (b"CMAKE_INSTALL_BINDIR", b"bin")))
        }
        TargetKind::StaticLibrary => Some((
            b"ARCHIVE",
            b"STATIC_LIBRARY",
            (b"CMAKE_INSTALL_LIBDIR", b"lib"),
        )),
        TargetKind::SharedLibrary => Some((
            b"LIBRARY",
            b"SHARED_LIBRARY",
            (b"CMAKE_INSTALL_LIBDIR", b"lib"),
        )),
        TargetKind::ModuleLibrary => Some((
            b"LIBRARY",
            b"MODULE_LIBRARY",
            if dll {
                (b"CMAKE_INSTALL_BINDIR", b"bin")
            } else {
                (b"CMAKE_INSTALL_LIBDIR", b"lib")
            },
        )),
        _ => None,
    }
}

fn artifact_paths<'a>(
    artifacts: &'a crate::ArtifactSet,
    group: Option<&Group<'_>>,
) -> IndexSet<&'a BString> {
    let mut paths = IndexSet::new();
    let has_namelink = artifacts
        .soname_file
        .as_ref()
        .zip(artifacts.linker_file.as_ref())
        .is_some_and(|(soname, linker)| soname != linker);
    if !group.is_some_and(|group| group.namelink_only) {
        paths.extend(artifacts.file.iter().chain(&artifacts.soname_file));
    }
    if group.is_none_or(|group| !group.namelink_skip && (!group.namelink_only || has_namelink))
        && artifacts.linker_file != artifacts.import_file
    {
        paths.extend(&artifacts.linker_file);
    }
    paths
}

fn take_namelink<'a, 'g>(
    artifacts: &'a crate::ArtifactSet,
    group: Option<&Group<'g>>,
    files: &mut IndexSet<&'a BString>,
) -> Option<(&'g [u8], &'a BString)> {
    let component = group?.namelink_component?;
    let linker = artifacts.linker_file.as_ref()?;
    let soname = artifacts.soname_file.as_ref()?;
    (soname != linker && files.shift_remove(linker)).then_some((component, linker))
}

fn ios_install_combined_enabled(model: &ProjectModel, target: &Target) -> bool {
    if model.generator != Some(GeneratorKind::Xcode)
        || !matches!(
            target.kind,
            TargetKind::Executable
                | TargetKind::StaticLibrary
                | TargetKind::SharedLibrary
                | TargetKind::ModuleLibrary
        )
    {
        return false;
    }
    let embedded = matches!(
        super::super::apple::system(model, target.dir),
        b"iOS" | b"tvOS" | b"watchOS" | b"visionOS"
    ) || definition(model, target.dir, b"CMAKE_OSX_SYSROOT").is_some_and(|sdk| {
        let name = Lexical::new(sdk).filename().to_ascii_lowercase();
        [
            b"iphone".as_slice(),
            b"appletv",
            b"watch",
            b"xros",
            b"xrsimulator",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    });
    if !embedded {
        return false;
    }
    if let Some(version) = definition(model, target.dir, b"XCODE_VERSION")
        .or_else(|| definition(model, DirId::ROOT, b"XCODE_VERSION"))
        .and_then(|value| wefti_base::version::Version::parse_strict(value))
        && version.major() < 6
    {
        return false;
    }
    match target
        .props
        .get(b"IOS_INSTALL_COMBINED")
        .filter(|value| !value.is_empty())
    {
        Some(value) => truth::is_on(value),
        None => definition(model, target.dir, b"CMAKE_IOS_INSTALL_COMBINED")
            .is_some_and(|value| truth::is_on(value)),
    }
}

fn ios_install_combined_code(
    target_name: &[u8],
    destination: &[u8],
    installed_name: &[u8],
    configured: bool,
) -> BString {
    let indent: &[u8] = if configured { b"    " } else { b"  " };
    let mut path = BString::from("\"$ENV{DESTDIR}");
    if !destination.starts_with(b"/") && !Lexical::windows(destination).absolute() {
        path.extend_from_slice(b"${CMAKE_INSTALL_PREFIX}/");
    }
    super::cmake_quoted_content(&mut path, destination);
    if !destination.is_empty() && !destination.ends_with(b"/") {
        path.push(b'/');
    }
    super::cmake_quoted_content(&mut path, installed_name);
    path.push(b'"');
    let mut out = BString::from("if(EXISTS ");
    out.extend_from_slice(&path);
    out.extend_from_slice(b" AND NOT IS_SYMLINK ");
    out.extend_from_slice(&path);
    out.extend_from_slice(b")\n");
    out.extend_from_slice(indent);
    out.extend_from_slice(b"  include(CMakeIOSInstallCombined)\n");
    out.extend_from_slice(indent);
    out.extend_from_slice(b"  ios_install_combined(");
    super::cmake_quote(&mut out, target_name);
    out.push(b' ');
    out.extend_from_slice(&path);
    out.extend_from_slice(b")\n");
    out.extend_from_slice(indent);
    out.extend_from_slice(b"endif()");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use wefti_host::PureHost;
    use wefti_model::{BT, InstallKind, TargetOrigin};

    #[test]
    fn object_libraries_install_headers_and_resources_with_or_without_object_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        for install_objects in [false, true] {
            let mut model = ProjectModel::default();
            model.set_root_dirs("/src".into(), "/out".into());
            model.generator = Some(GeneratorKind::Ninja);
            let mut target = Target::new(
                "objects".into(),
                TargetKind::ObjectLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new("a.c".into(), Default::default()));
            for (property, value) in [
                ("PRIVATE_HEADER", "private.h"),
                ("PUBLIC_HEADER", "public.h"),
                ("RESOURCE", "resource"),
            ] {
                target.props.set(property.into(), value.into());
            }
            let id = model.add_target(target)?;
            let rule = model.add_install(InstallRule {
                dir: DirId::ROOT,
                backtrace: Default::default(),
                kind: InstallKind::Targets {
                    targets: vec![id],
                    export: None,
                },
                options: InstallOptions::default(),
            });
            let mut args = vec![
                "TARGETS",
                "objects",
                "PRIVATE_HEADER",
                "PUBLIC_HEADER",
                "RESOURCE",
                "DESTINATION",
                "share",
            ];
            if install_objects {
                args.extend(["OBJECTS", "DESTINATION", "lib"]);
            }
            for (index, arg) in args.into_iter().enumerate() {
                model.global.props.set(
                    format!("_WEFTI_INSTALL_{rule}_ARG{index}").into(),
                    arg.into(),
                );
            }
            let host = PureHost::default();
            host.seed_file(Path::new("/src/a.c"), b"")?;
            let result = crate::resolve(&model, &host, &[])?;
            assert_eq!(
                result.install_targets.have_install_rule.contains(&id),
                install_objects
            );
            let installers: Vec<_> = result
                .install_targets
                .file_installers
                .iter()
                .map(|installer| {
                    (
                        installer.kind,
                        installer.destination.as_slice(),
                        installer.files.as_slice(),
                    )
                })
                .collect();
            assert_eq!(
                installers,
                [
                    (
                        TargetFileKind::PrivateHeader,
                        b"include".as_slice(),
                        [BString::from("/src/private.h")].as_slice()
                    ),
                    (
                        TargetFileKind::PublicHeader,
                        b"include".as_slice(),
                        [BString::from("/src/public.h")].as_slice()
                    ),
                    (
                        TargetFileKind::Resource,
                        b"share".as_slice(),
                        [BString::from("/src/resource")].as_slice()
                    ),
                ]
            );
        }
        Ok(())
    }
}

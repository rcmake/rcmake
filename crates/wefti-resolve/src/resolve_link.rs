use std::{collections::HashMap, sync::Arc};

use indexmap::{IndexMap, IndexSet};
use wefti_base::{BString, list, path_lex::Lexical, shell::quote, truth};
use wefti_genex::{ArtifactKind, ArtifactPart, ConfigId, EvalContext, UsageTraversal};
use wefti_host::path::to_native;
use wefti_model::{BT, DirId, ProjectModel, Target, TargetId, TargetKind, UsageField};

use crate::{
    InterfaceInclude, LinkFragment, LinkFragmentRole, LinkKind, LinkStep, ResolveError,
    ResolvedTarget, ide, lower,
    sources::{SourcePaths, TargetInputs},
    usage::{ResolvedLinkItem, ResolvedLinkKind, UsageResolver},
};

pub(crate) mod directories;
mod features;
pub(crate) mod no_soname;
use features::{Features, NamedItem};

#[derive(Default)]
pub(crate) struct ResolvedLink {
    step: Option<LinkStep>,
    languages: IndexSet<BString>,
    shared_defines: Vec<BString>,
    position_independent: Option<bool>,
    dependencies: Vec<TargetId>,
    module_links: Vec<TargetId>,
    objects: IndexSet<BString>,
    xcframework_inputs: IndexSet<BString>,
    xcframework_includes: Vec<InterfaceInclude>,
    ide: Option<IdeLinkSettings>,
}

struct IdeLinkSettings {
    items: Vec<ide::IdeLinkItem>,
    xcframeworks: IndexMap<BString, BString>,
    options: Vec<BT<BString>>,
    directories: Vec<BString>,
    rpaths: Vec<BString>,
    install_name_dir: Option<BString>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Link resolution consumes target, usage, and precompiled-header plans."
)]
pub(crate) fn resolve_link(
    model: &ProjectModel,
    usage: &mut UsageResolver<'_>,
    paths: &SourcePaths<'_>,
    resolved: &IndexMap<TargetId, ResolvedTarget>,
    id: TargetId,
    target: &Target,
    ctx: &EvalContext,
    precompiled: &lower::PchPlans,
) -> Result<ResolvedLink, ResolveError> {
    let facts = resolved
        .get(&id)
        .ok_or_else(|| ResolveError::Message("Missing resolved target.".into()))?;
    crate::usage::link_options::warning_as_error_options(model, target).map_err(|body| {
        let body_text = wefti_diag::format_paragraphs(&body, 2, 77);
        paths.host.write_out(
            wefti_host::Stream::Stderr,
            &([b"CMake Error:\n".as_slice(), &body_text, b"\n\n"].concat()),
        );
        ResolveError::Reported(body)
    })?;
    let mut ctx = ctx.clone();
    ctx.link_language = usage.select_link_language(id, target, resolved, &ctx)?;
    let kind = LinkKind::for_target(target.kind);
    let items = if kind.is_some() {
        usage.ordered_links_for_result(id, &ctx)?
    } else {
        Vec::new()
    };
    let linked_targets = usage.link_targets(id, &ctx)?;
    let compile_targets = usage.compile_targets(id, &ctx)?;
    for dep_id in linked_targets.iter().chain(&compile_targets) {
        if let Some(dep_target) = model.target(*dep_id).filter(|t| t.is_imported()) {
            crate::usage::artifacts::warn_cmp0200(model, paths, dep_target, &ctx.config);
        }
    }
    let position_independent = usage.validate_compatible(id, &ctx, paths)?;
    let mut link = ResolvedLink {
        position_independent,
        dependencies: target
            .utility_deps
            .iter()
            .filter_map(|dep| model.find_target(target.dir, &dep.value))
            .chain(linked_targets.iter().copied())
            .chain(compile_targets.iter().copied())
            .chain(facts.dependencies.iter().copied())
            .chain(link_items(&items).filter_map(|item| paths.object_owner(&item.text.value)))
            .filter(|dep| *dep != id && resolved.contains_key(dep))
            .collect::<IndexSet<_>>()
            .into_iter()
            .collect(),
        module_links: if facts.cxx_modules.is_some() {
            linked_targets
                .into_iter()
                .chain(facts.dependencies.iter().copied())
                .collect()
        } else {
            Vec::new()
        },
        ..ResolvedLink::default()
    };
    let Some(kind) = kind else {
        return Ok(link);
    };
    let language = ctx.link_language.clone().ok_or_else(|| {
        ResolveError::Message(
            [
                b"Cannot determine link language for target ",
                target.name.as_slice(),
            ]
            .concat()
            .into(),
        )
    })?;
    if matches!(
        target.kind,
        TargetKind::SharedLibrary | TargetKind::ModuleLibrary
    ) && target.policies.policies.get(wefti_diag::PolicyId::new(203))
        == wefti_diag::PolicyStatus::New
        && let Some(defs) = lower::definition(
            model,
            target.dir,
            &[
                b"CMAKE_",
                language.as_slice(),
                b"_SHARED_LIBRARY_COMPILE_DEFINITIONS",
            ]
            .concat(),
        )
    {
        for def in list::split(defs, list::Empty::Drop) {
            let def = match def.strip_prefix(b"-D") {
                Some(stripped) => BString::from(stripped),
                None => def,
            };
            if !def.is_empty() && !link.shared_defines.contains(&def) {
                link.shared_defines.push(def);
            }
        }
    }
    let options = usage
        .collect_for_result(id, UsageField::LinkOptions, &ctx)?
        .entries;
    let implicit = lower::implicit_directories(model, target, &language, Some(paths));
    let directories: Vec<_> = usage
        .collect_for_result(id, UsageField::LinkDirectories, &ctx)?
        .entries
        .into_iter()
        .filter(|entry| !entry.value.is_empty() && !implicit.contains(&entry.value))
        .collect();
    link.languages = usage
        .language_closure(id, &|id| resolved.get(&id), &ctx, true)?
        .0;
    let naming = LinkLibraryFlags::new(model, target, &language);
    let mut fragments = Vec::with_capacity(options.len() + directories.len() + items.len());
    let windows_host = lower::windows_host(model, target.dir);
    for option in &options {
        let value = option.value.as_slice();
        let text = if value.starts_with(b"LINKER:") {
            value.into()
        } else {
            value.strip_prefix(b"SHELL:").map_or_else(
                || {
                    if windows_host {
                        quote(value)
                    } else {
                        lower::cmake_posix_quote(value)
                    }
                },
                BString::from,
            )
        };
        fragments.push(link_fragment(text, option, LinkFragmentRole::Flags));
    }
    if language == b"Swift" && kind != LinkKind::StaticArchive {
        // Mirrors `cmLinkLineComputer::ComputeLinkPath` (`cmLinkLineComputer.cxx:132-159`):
        // Swift links emit `<LIBRARY_PATH_FLAG><dir>` for every linked library target.
        let mut swift_dirs = BString::default();
        for item in link_items(&items) {
            if let ResolvedLinkKind::Library(dep_id) = item.kind
                && let Some(dep) = model.target(dep_id)
                && matches!(
                    dep.kind,
                    wefti_model::TargetKind::StaticLibrary | wefti_model::TargetKind::SharedLibrary
                )
            {
                let dep_file = resolved
                    .get(&dep_id)
                    .and_then(|facts| {
                        facts
                            .artifacts
                            .import_file
                            .as_ref()
                            .or(facts.artifacts.file.as_ref())
                    })
                    .cloned()
                    .or_else(|| {
                        usage.artifact(
                            dep_id,
                            ArtifactKind::ImportFile,
                            ArtifactPart::Full,
                            &ctx.config,
                        )
                    })
                    .or_else(|| {
                        usage.artifact(dep_id, ArtifactKind::File, ArtifactPart::Full, &ctx.config)
                    });
                if let Some(file) = dep_file {
                    let dir = Lexical::new(&file).parent();
                    if !dir.is_empty() {
                        if !swift_dirs.is_empty() {
                            swift_dirs.push(b' ');
                        }
                        if naming.path.ends_with(b" ") {
                            swift_dirs.extend_from_slice(naming.path);
                            swift_dirs.extend_from_slice(&quote(dir));
                            swift_dirs.extend_from_slice(naming.path_terminator);
                        } else {
                            swift_dirs.extend_from_slice(&quote(
                                &[naming.path, dir, naming.path_terminator].concat(),
                            ));
                        }
                    }
                }
            }
        }
        if !swift_dirs.is_empty() {
            fragments.push(LinkFragment {
                text: BT::new(swift_dirs, Default::default()),
                role: LinkFragmentRole::LibraryPath,
            });
        }
    }
    let user_at = fragments.len();
    for directory in &directories {
        let text = quote(&[naming.path, directory.value.as_slice()].concat());
        fragments.push(link_fragment(
            text,
            directory,
            LinkFragmentRole::LibraryPath,
        ));
    }
    // `cmOrderDirectories` orders the `LINK_DIRECTORIES` with the directories
    // of the libraries linked by name. The standard directories come after.
    let search_at = fragments.len();
    if kind != LinkKind::StaticArchive
        && let Some(standard) = lower::definition(
            model,
            target.dir,
            &[
                b"CMAKE_",
                language.as_slice(),
                b"_STANDARD_LINK_DIRECTORIES",
            ]
            .concat(),
        )
    {
        for directory in list::split(standard, list::Empty::Drop) {
            let text = quote(&[naming.path, directory.as_slice(), naming.path_terminator].concat());
            let origin = BT::new(directory, target.backtrace.clone());
            fragments.push(link_fragment(text, &origin, LinkFragmentRole::LibraryPath));
        }
    }
    let mut slices = IndexMap::new();
    if lower::is_darwin(model, target.dir) {
        for item in link_items(&items) {
            if let Some(root) = xcframework_root(usage, model, &ctx.config, item)
                && let indexmap::map::Entry::Vacant(entry) = slices.entry(root.clone())
            {
                let slice = paths
                    .xcframeworks
                    .select(model, paths, target, &root, &item.text)?;
                let wrapper = Lexical::new(&slice.library);
                let framework = wrapper.filename().strip_suffix(b".framework");
                let include = match framework {
                    Some(_) => Some(&slice.library),
                    None => slice.headers.as_ref(),
                };
                if let Some(include) = include {
                    link.xcframework_includes.push(InterfaceInclude {
                        path: BT::new(include.clone(), item.text.backtrace.clone()),
                        system: false,
                    });
                }
                if kind != LinkKind::StaticArchive {
                    let dependency = if let Some(name) = framework {
                        lower::join(&slice.library, name)
                    } else {
                        slice.library.clone()
                    };
                    link.xcframework_inputs.insert(dependency);
                }
                entry.insert(slice);
            }
        }
    }
    let mut line = LinkLine {
        dir: target.dir,
        loader_flag: module_loader_flag(model, target, &language),
        naming: &naming,
        no_soname: (kind != LinkKind::StaticArchive && no_soname::enabled(model, target.dir))
            .then_some(paths),
        libraries: Vec::new(),
    };
    let mut features = Features::new(model, target, paths, &language);
    features.append(
        items.iter().map(Arc::as_ref),
        &mut fragments,
        &mut |item, fragments| {
            if let Some(slice) =
                xcframework_root(usage, model, &ctx.config, item).and_then(|root| slices.get(&root))
            {
                append_library_path(model, target.dir, &slice.library, &item.text, fragments);
                None
            } else {
                append_link_item(
                    model,
                    usage,
                    resolved,
                    &mut line,
                    &ctx.config,
                    item,
                    fragments,
                )
            }
        },
    )?;
    if !line.libraries.is_empty() {
        let search = no_soname::SearchPaths {
            user: directories
                .iter()
                .map(|entry| entry.value.as_slice())
                .collect(),
            libraries: &line.libraries,
        };
        let order = no_soname::search_order(model, paths, target, &ctx.config, &language, &search);
        let mut user: Vec<_> = fragments.drain(user_at..search_at).map(Some).collect();
        let ordered: Vec<_> = order
            .into_iter()
            .filter_map(|dir| match dir {
                no_soname::SearchDir::User(at) => user.get_mut(at).and_then(Option::take),
                // Like `cmComputeLinkInformation::GetDirectoriesWithBacktraces`,
                // a directory that no `LINK_DIRECTORIES` entry names has no
                // backtrace.
                no_soname::SearchDir::Library(dir) => Some(LinkFragment {
                    text: BT::new(
                        quote(&[naming.path, dir.as_slice(), naming.path_terminator].concat()),
                        Default::default(),
                    ),
                    role: LinkFragmentRole::LibraryPath,
                }),
            })
            .collect();
        fragments.splice(user_at..user_at, ordered);
    }
    fragments.sort_by_key(|fragment| fragment.role == LinkFragmentRole::Libraries);
    for item in link_items(&items) {
        if let ResolvedLinkKind::Objects(id) = item.kind {
            if let Some(facts) = resolved.get(&id) {
                link.objects
                    .extend(facts.compile_units.iter().map(|unit| unit.object.clone()));
                link.objects
                    .extend(precompiled.object_library_companions(model, id).cloned());
            } else if let Some(objects) = usage.target_objects(id, &ctx.config, None) {
                link.objects
                    .extend(
                        list::split(&objects, list::Empty::Drop)
                            .into_iter()
                            .map(|object| {
                                if model
                                    .generator
                                    .is_some_and(wefti_model::GeneratorKind::is_ninja)
                                {
                                    lower::build_relative(model, &object)
                                } else {
                                    object
                                }
                            }),
                    );
            }
        }
    }
    let output = facts
        .artifacts
        .file
        .as_ref()
        .map_or_else(BString::default, |path| build_path(model, path));
    let vs_template = (usage.ide() == Some(ide::IdeFlavor::VisualStudio)
        && kind != LinkKind::StaticArchive)
        .then(|| features.visual_studio_whole_archive())
        .flatten();
    let step = LinkStep {
        kind,
        language,
        fragments,
        output,
    };
    if let Some(flavor) = usage.ide() {
        let mut items = ide::collect_link_items(
            usage,
            model,
            &ctx.config,
            link_items(&items),
            vs_template.as_ref(),
        );
        for item in &mut items {
            if let ide::IdeLinkItem::File(path) = item
                && let Some(slice) = slices.get(&Lexical::new(path).normalize())
            {
                *path = slice.library.clone();
            }
        }
        let (rpaths, install_name_dir) = if flavor == ide::IdeFlavor::Xcode {
            let libraries = items
                .iter()
                .filter_map(|item| match item {
                    ide::IdeLinkItem::File(path) => Some(path.clone()),
                    ide::IdeLinkItem::Target(id) => resolved.get(id)?.artifacts.linker_file.clone(),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let rpaths = lower::ide_rpaths(
                model,
                target,
                &ctx.config,
                &step,
                &libraries,
                &link.languages,
                usage,
            )?;
            let install_name_dir = (kind == LinkKind::SharedLibrary)
                .then(|| {
                    lower::install_name_dir(
                        model,
                        target,
                        &facts.artifacts,
                        &ctx.config,
                        None,
                        usage,
                    )
                })
                .transpose()?;
            (rpaths, install_name_dir)
        } else {
            (Vec::new(), None)
        };
        link.ide = Some(IdeLinkSettings {
            items,
            xcframeworks: slices
                .into_iter()
                .map(|(root, slice)| (root, slice.library))
                .collect(),
            options,
            directories: directories.into_iter().map(|entry| entry.value).collect(),
            rpaths,
            install_name_dir,
        });
    }
    link.step = Some(step);
    Ok(link)
}

pub(crate) fn attach_links(
    resolved: &mut IndexMap<TargetId, ResolvedTarget>,
    inputs: &mut IndexMap<TargetId, TargetInputs>,
    links: Vec<(TargetId, ResolvedLink)>,
    providers: Option<&IndexMap<TargetId, TargetId>>,
    synthetic_bindings: Option<&crate::cxx_modules::synthetic::SyntheticBindings>,
) {
    let std_objects: IndexMap<_, Vec<_>> = providers
        .into_iter()
        .flat_map(|providers| providers.values().copied())
        .collect::<IndexSet<_>>()
        .into_iter()
        .filter_map(|id| {
            let target = resolved.get(&id)?;
            let info = target.cxx_modules.as_ref()?;
            let objects = info
                .units
                .iter()
                .filter(|unit| !unit.bmi_only)
                .filter_map(|unit| target.compile_units.get(unit.unit))
                .map(|unit| unit.object.clone())
                .collect();
            Some((id, objects))
        })
        .collect();
    let module_dirs: IndexMap<_, _> = resolved
        .values()
        .filter_map(|target| {
            let info = target.cxx_modules.as_ref()?;
            let plain_interface = target.metadata.kind == TargetKind::InterfaceLibrary
                && !target.metadata.generator_provided;
            (!info.units.is_empty() && !plain_interface)
                .then(|| (target.id, info.module_dir.clone()))
        })
        .collect();
    for (id, link) in links {
        let (Some(target), Some(inputs)) = (resolved.get_mut(&id), inputs.get_mut(&id)) else {
            continue;
        };
        if let (Some(facts), Some(settings)) = (&mut target.ide, link.ide) {
            facts.link_items = settings.items;
            facts.xcframeworks = settings.xcframeworks;
            for group in &mut facts.compile {
                for entry in &link.xcframework_includes {
                    let include = ide::include(entry, ide::IdeFlavor::Xcode);
                    if !group.includes.contains(&include) {
                        group.includes.push(include);
                    }
                }
                for def in &link.shared_defines {
                    if !group.defines.iter().any(|entry| entry.value == *def) {
                        group
                            .defines
                            .push(BT::new(def.clone(), wefti_diag::Backtrace::default()));
                    }
                }
            }
            facts.link_options = settings.options;
            facts.link_directories = settings.directories;
            facts.build_rpaths = settings.rpaths;
            facts.install_name_dir = settings.install_name_dir;
        }
        for group in &mut target.compile_groups {
            for include in &link.xcframework_includes {
                if !group
                    .includes
                    .iter()
                    .any(|entry| entry.path.value == include.path.value)
                {
                    group.includes.push(include.clone());
                }
            }
            for def in &link.shared_defines {
                if !group.defines.iter().any(|entry| entry.value == *def) {
                    let pos = group.source_define_start.unwrap_or(group.defines.len());
                    group
                        .defines
                        .insert(pos, BT::new(def.clone(), wefti_diag::Backtrace::default()));
                    if let Some(start) = &mut group.source_define_start {
                        *start += 1;
                    }
                }
            }
        }
        inputs.link_languages = link.languages;
        inputs.xcframework_inputs = link.xcframework_inputs;
        target.link = link.step;
        target.dependencies = link.dependencies;
        inputs.position_independent = link.position_independent;
        inputs.objects.extend(link.objects);
        if let Some(info) = &mut target.cxx_modules {
            let mut linked = link.module_links.into_iter().collect::<IndexSet<_>>();
            if let Some(redirects) =
                synthetic_bindings.and_then(|bindings| bindings.get(&target.id))
            {
                for &(original, synth) in redirects {
                    linked.shift_remove(&original);
                    linked.insert(synth);
                    if !target.dependencies.contains(&synth) {
                        target.dependencies.push(synth);
                    }
                }
            }
            if let Some(&id) = providers.and_then(|providers| providers.get(&target.id)) {
                linked.insert(id);
                target.dependencies.push(id);
                inputs
                    .objects
                    .extend(std_objects.get(&id).into_iter().flatten().cloned());
            }
            info.linked_target_dirs.extend(
                linked
                    .iter()
                    .filter(|id| **id != target.id)
                    .filter_map(|id| module_dirs.get(id).cloned()),
            );
        }
    }
}

fn link_items(items: &[Arc<ResolvedLinkItem>]) -> impl Iterator<Item = &ResolvedLinkItem> {
    items.iter().flat_map(|item| match &item.kind {
        ResolvedLinkKind::Group { members, .. } => members.as_slice(),
        _ => std::slice::from_ref(item.as_ref()),
    })
}

fn xcframework_root(
    usage: &UsageResolver<'_>,
    model: &ProjectModel,
    config: &ConfigId,
    item: &ResolvedLinkItem,
) -> Option<BString> {
    let path = match item.kind {
        ResolvedLinkKind::Library(id) if model.target(id)?.is_imported() => {
            usage.artifact(id, ArtifactKind::File, ArtifactPart::Full, config)?
        }
        ResolvedLinkKind::Raw if Lexical::new(&item.text.value).absolute() => {
            item.text.value.clone()
        }
        _ => return None,
    };
    Lexical::new(&path)
        .filename()
        .ends_with(b".xcframework")
        .then(|| Lexical::new(&path).normalize())
}

fn direct_compile_framework_roots<'a>(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    link_language: Option<&BString>,
    artifact: &impl Fn(TargetId) -> Option<&'a BString>,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<(BString, bool)>, ResolveError> {
    if !lower::is_darwin(model, target.dir) {
        return Ok(Vec::new());
    }
    let no_imported_system = target
        .props
        .get(b"NO_SYSTEM_FROM_IMPORTED")
        .is_some_and(|value| truth::is_on(value));
    let binary_root = &model.dir(DirId::ROOT).binary_dir;
    let context = EvalContext {
        config: config.clone(),
        head: Some(crate::usage::handle(id)),
        traversal: UsageTraversal::Compile,
        link_language: link_language.cloned(),
        ..EvalContext::default()
    };
    let items = usage.direct_link_items(id, false, &context)?;
    let mut seen = IndexSet::new();
    let mut roots = Vec::new();
    let mut visit = |item: &ResolvedLinkItem| match &item.kind {
        ResolvedLinkKind::Library(dep_id) => {
            let Some(dependency) = model.target(*dep_id) else {
                return;
            };
            let imported = dependency.is_imported();
            let layout = ide::bundle_kind(dependency);
            if !matches!(layout, ide::BundleKind::Framework { .. }) {
                return;
            }
            let owned_path;
            let path = if let Some(path) = artifact(*dep_id) {
                path
            } else if let Some(path) =
                usage.artifact(*dep_id, ArtifactKind::File, ArtifactPart::Full, config)
            {
                owned_path = path;
                &owned_path
            } else {
                let Some(path) = lower::compute_artifacts(model, dependency, config).file else {
                    return;
                };
                owned_path = path;
                &owned_path
            };
            let Some(root) = framework_root(
                &layout,
                imported && imports_framework_folder(dependency),
                path,
            ) else {
                return;
            };
            let normalized = Lexical::new(root).normalize();
            if seen.insert(normalized.clone()) {
                let system = !(imported && no_imported_system)
                    && dependency
                        .props
                        .get(b"SYSTEM")
                        .map_or(imported, |value| truth::is_on(value));
                roots.push((normalized, system));
            }
        }
        ResolvedLinkKind::Raw => {
            let collapsed = if Lexical::new(&item.text.value).absolute() {
                Lexical::new(&item.text.value).normalize()
            } else {
                Lexical::new(&Lexical::new(binary_root).append(&item.text.value)).normalize()
            };
            if let Some(root) = lower::framework::wrapper_root(&collapsed, b".framework") {
                let normalized = Lexical::new(root).normalize();
                if seen.insert(normalized.clone()) {
                    roots.push((normalized, false));
                }
            }
        }
        _ => {}
    };
    for item in items.iter() {
        if let ResolvedLinkKind::Group { members, .. } = &item.kind {
            for member in members {
                visit(member);
            }
        } else {
            visit(item.as_ref());
        }
    }
    Ok(roots)
}

#[cfg(test)]
fn direct_raw_framework_roots(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    link_language: Option<&BString>,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<BString>, ResolveError> {
    if !lower::is_darwin(model, target.dir) {
        return Ok(Vec::new());
    }
    let mut roots = IndexSet::new();
    for traversal in [UsageTraversal::Link, UsageTraversal::Compile] {
        let context = EvalContext {
            config: config.clone(),
            head: Some(crate::usage::handle(id)),
            traversal,
            link_language: link_language.cloned(),
            ..EvalContext::default()
        };
        let items = usage.direct_link_items(id, false, &context)?;
        for item in items.iter() {
            if matches!(item.kind, ResolvedLinkKind::Raw)
                && let Some(root) = lower::framework::wrapper_root(&item.text.value, b".framework")
            {
                roots.insert(Lexical::new(root).normalize());
            }
        }
    }
    Ok(roots.into_iter().collect())
}

/// Select the link language for a target query without resolved compile units.
pub(crate) fn resolve_target_link_language(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    usage: &mut UsageResolver<'_>,
) -> Option<BString> {
    let head = Some(crate::usage::handle(id));
    if let Some(language) = target
        .props
        .get(b"LINKER_LANGUAGE")
        .filter(|lang| !lang.is_empty())
    {
        Some(language.clone())
    } else if target
        .props
        .get(b"HAS_CXX")
        .is_some_and(|flag| truth::is_on(flag))
    {
        Some("CXX".into())
    } else {
        let source_languages: Vec<BString> = target
            .sources
            .iter()
            .flat_map(|source| list::split(&source.value, list::Empty::Drop))
            .filter_map(|source| lower::source_language(model, target, &source))
            .collect();
        let base_ctx = EvalContext {
            config: config.clone(),
            head,
            traversal: UsageTraversal::Link,
            ..EvalContext::default()
        };
        lower::linker_language(
            model,
            target,
            source_languages.iter().map(|language| language.as_slice()),
        )
        .or_else(|| {
            usage
                .select_link_language(id, target, &IndexMap::new(), &base_ctx)
                .ok()
                .flatten()
        })
    }
}

#[cfg(test)]
pub(crate) fn transitive_raw_framework_dirs(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<BString>, ResolveError> {
    if !lower::is_darwin(model, target.dir) {
        return Ok(Vec::new());
    }
    let head = Some(crate::usage::handle(id));
    let link_language = resolve_target_link_language(model, target, id, config, usage);
    let mut excluded: IndexSet<BString> = lower::definition(
        model,
        target.dir,
        b"CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES",
    )
    .into_iter()
    .flat_map(|value| list::split(value, list::Empty::Drop))
    .map(|value| Lexical::new(&value).normalize())
    .collect();
    for root in
        direct_raw_framework_roots(model, target, id, config, link_language.as_ref(), usage)?
    {
        excluded.insert(Lexical::new(Lexical::new(&root).parent()).normalize());
    }
    let context = EvalContext {
        config: config.clone(),
        head,
        traversal: UsageTraversal::Link,
        link_language,
        ..EvalContext::default()
    };
    let deps = usage.link_targets(id, &context)?;
    let mut dirs = IndexSet::new();
    for dep in deps {
        let items = usage.direct_link_items(dep, true, &context)?;
        for item in items.iter() {
            if matches!(item.kind, ResolvedLinkKind::Raw)
                && let Some(root) = lower::framework::wrapper_root(&item.text.value, b".framework")
            {
                let parent = Lexical::new(Lexical::new(root).parent()).normalize();
                if !parent.is_empty() && !excluded.contains(&parent) {
                    dirs.insert(parent);
                }
            }
        }
    }
    Ok(dirs.into_iter().collect())
}

/// Return whether `target` builds link information (`cmGeneratorTarget::CanCompileSources` /
/// `cmComputeLinkInformation`): normal linkable targets plus `OBJECT` libraries that use
/// C++20 modules or Fortran sources.
fn target_has_link_information(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    usage: &mut UsageResolver<'_>,
) -> bool {
    if LinkKind::for_target(target.kind).is_some() {
        return true;
    }
    if target.kind != TargetKind::ObjectLibrary {
        return false;
    }
    if target.file_sets.iter().any(|&set_id| {
        model
            .file_set(set_id)
            .is_some_and(|set| set.kind == wefti_model::FileSetKind::CxxModules)
    }) {
        return true;
    }
    let languages = usage.target_compile_languages(id, config).ok();
    if languages
        .as_ref()
        .is_some_and(|langs| langs.contains(b"Fortran".as_slice()))
    {
        return true;
    }
    let scans_cxx_modules = target
        .props
        .get(b"CXX_SCAN_FOR_MODULES")
        .or_else(|| lower::definition(model, target.dir, b"CMAKE_CXX_SCAN_FOR_MODULES"))
        .is_some_and(|value| truth::is_on(value));
    scans_cxx_modules
        && languages
            .as_ref()
            .is_some_and(|langs| langs.contains(b"CXX".as_slice()))
}

/// Collect link-discovered framework search directories for compiler `<FLAGS>`
/// (`cmLocalGenerator::GetFrameworkFlags`), deduplicated against implicit
/// framework directories and framework include directories from the target's
/// `C` include list.
pub(crate) fn compile_framework_flag_dirs(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<BString>, ResolveError> {
    if !lower::is_darwin(model, target.dir)
        || !target_has_link_information(model, target, id, config, usage)
    {
        return Ok(Vec::new());
    }
    let head = Some(crate::usage::handle(id));
    let link_language = resolve_target_link_language(model, target, id, config, usage);
    let mut excluded: IndexSet<BString> = lower::definition(
        model,
        target.dir,
        b"CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES",
    )
    .into_iter()
    .flat_map(|value| list::split(value, list::Empty::Drop))
    .map(|value| Lexical::new(&value).normalize())
    .collect();
    excluded.insert(BString::from("/System/Library/Frameworks"));
    let context = EvalContext {
        config: config.clone(),
        head,
        traversal: UsageTraversal::Link,
        link_language,
        ..EvalContext::default()
    };
    let ordered = usage.ordered_links(id, &context)?;
    let mut dirs = IndexSet::new();
    let mut visit = |item: &ResolvedLinkItem| match &item.kind {
        ResolvedLinkKind::Raw => {
            record_raw_framework_parent(&mut dirs, &excluded, &item.text.value);
        }
        ResolvedLinkKind::Library(dep_id) => {
            record_target_framework_parent(&mut dirs, &excluded, model, config, *dep_id, usage);
        }
        _ => {}
    };
    for item in &ordered {
        if let ResolvedLinkKind::Group { members, .. } = &item.kind {
            for member in members {
                visit(member);
            }
        } else {
            visit(item.as_ref());
        }
    }
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    // Match `cmLocalGenerator::GetFrameworkFlags` (`cmLocalGenerator.cxx:1950`):
    // seed framework-flag deduplication from the target's `C` include list.
    let c_context = EvalContext {
        config: config.clone(),
        head,
        language: Some(BString::from("C")),
        traversal: UsageTraversal::Compile,
        ..EvalContext::default()
    };
    for include in usage.collect_includes(id, &c_context)? {
        let path = Lexical::new(&include.path.value).normalize();
        if Lexical::new(&path).filename().ends_with(b".framework") {
            let parent = Lexical::new(Lexical::new(&path).parent()).normalize();
            if !parent.is_empty() {
                excluded.insert(parent);
            }
        }
    }
    Ok(dirs
        .into_iter()
        .filter(|dir| !excluded.contains(dir))
        .collect())
}

fn record_raw_framework_parent(
    dirs: &mut IndexSet<BString>,
    excluded: &IndexSet<BString>,
    raw: &[u8],
) {
    if let Some(root) = lower::framework::wrapper_root(raw, b".framework") {
        let parent = Lexical::new(Lexical::new(root).parent()).normalize();
        if !parent.is_empty() && !excluded.contains(&parent) {
            dirs.insert(parent);
        }
    }
}

fn record_target_framework_parent(
    dirs: &mut IndexSet<BString>,
    excluded: &IndexSet<BString>,
    model: &ProjectModel,
    config: &ConfigId,
    dep_id: TargetId,
    usage: &UsageResolver<'_>,
) {
    let Some(dependency) = model.target(dep_id) else {
        return;
    };
    let imported = dependency.is_imported();
    let layout = ide::bundle_kind(dependency);
    if !imported && !matches!(layout, ide::BundleKind::Framework { .. }) {
        return;
    }
    let path = usage
        .artifact(dep_id, ArtifactKind::File, ArtifactPart::Full, config)
        .or_else(|| lower::compute_artifacts(model, dependency, config).file);
    if let Some(path) = path.as_ref()
        && let Some(root) = framework_root(
            &layout,
            imported && imports_framework_folder(dependency),
            path,
        )
    {
        let parent = Lexical::new(Lexical::new(root).parent()).normalize();
        if !parent.is_empty() && !excluded.contains(&parent) {
            dirs.insert(parent);
        }
    }
}

fn imports_framework_folder(target: &Target) -> bool {
    matches!(
        target.kind,
        TargetKind::StaticLibrary | TargetKind::SharedLibrary | TargetKind::UnknownLibrary
    )
}

/// Return the framework directory for a framework target or an imported
/// library whose location names the framework directory.
fn framework_root<'p>(
    layout: &ide::BundleKind,
    imported: bool,
    path: &'p [u8],
) -> Option<&'p [u8]> {
    if matches!(layout, ide::BundleKind::App { .. }) {
        return None;
    }
    match layout {
        _ if imported
            && (path.starts_with(b"/") || Lexical::new(path).absolute())
            && path.ends_with(b".framework") =>
        {
            Some(path)
        }
        ide::BundleKind::Framework { .. } => layout.root(path),
        _ => None,
    }
}

/// Collect the framework bundles that supply includes to a target's compile groups.
pub fn codemodel_frameworks<'a>(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
    artifact: impl Fn(TargetId) -> Option<&'a BString>,
    usage: &mut UsageResolver<'_>,
) -> Result<Vec<InterfaceInclude>, ResolveError> {
    if !lower::is_darwin(model, target.dir) || resolved.compile_units.is_empty() {
        return Ok(Vec::new());
    }
    let link_language = resolved.link.as_ref().map(|link| link.language.clone());
    Ok(direct_compile_framework_roots(
        model,
        target,
        resolved.id,
        &resolved.config,
        link_language.as_ref(),
        &artifact,
        usage,
    )?
    .into_iter()
    .map(|(path, system)| InterfaceInclude {
        path: BT::new(path, Default::default()),
        system,
    })
    .collect())
}

/// Return whether a target link item links the real file name of the library
/// (`cmComputeLinkInformation::AddTargetItem` calls `GetFullPath(..., realname=true)`
/// for these generators).
fn links_real_file_name(model: &ProjectModel) -> bool {
    matches!(
        model.generator,
        Some(
            wefti_model::GeneratorKind::Ninja
                | wefti_model::GeneratorKind::NinjaMultiConfig
                | wefti_model::GeneratorKind::Xcode
        )
    )
}

/// The link line state that [`append_link_item`] reads and extends.
struct LinkLine<'a, 'paths> {
    /// Directory of the linking target.
    dir: DirId,
    naming: &'a LinkLibraryFlags<'a>,
    /// The source paths, when `CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME` is on
    /// and the step links, not archives.
    no_soname: Option<&'a SourcePaths<'paths>>,
    /// Files of the libraries linked by name, without repeats, in link order.
    libraries: Vec<BString>,
    /// The [`module_loader_flag`] of the step.
    loader_flag: Option<&'a BString>,
}

/// The `CMAKE_SHARED_MODULE_LOADER_<LANG>_FLAG` that a module on a platform
/// without import libraries puts before an executable that it links.
pub(crate) fn module_loader_flag<'a>(
    model: &'a ProjectModel,
    target: &Target,
    language: &[u8],
) -> Option<&'a BString> {
    if target.kind != wefti_model::TargetKind::ModuleLibrary
        || lower::artifacts::is_dll_platform(model, target.dir)
    {
        return None;
    }
    let key = [b"CMAKE_SHARED_MODULE_LOADER_", language, b"_FLAG"].concat();
    lower::definition(model, target.dir, &key).filter(|flag| !flag.is_empty())
}

/// Whether `dependency` is an executable with `ENABLE_EXPORTS` that has no
/// import library. Only DLL platforms and AIX make one for an executable
/// (`cmGeneratorTarget::HasImportLibrary`).
fn exports_without_import_library(model: &ProjectModel, dir: DirId, dependency: &Target) -> bool {
    dependency.kind == wefti_model::TargetKind::Executable
        && dependency
            .props
            .get(b"ENABLE_EXPORTS")
            .is_some_and(|value| truth::is_on(value))
        && !lower::artifacts::is_dll_platform(model, dir)
        && lower::definition(model, dir, b"CMAKE_SYSTEM_NAME").is_none_or(|name| name != b"AIX")
}

fn append_link_item(
    model: &ProjectModel,
    usage: &UsageResolver<'_>,
    resolved: &IndexMap<TargetId, ResolvedTarget>,
    line: &mut LinkLine<'_, '_>,
    config: &ConfigId,
    item: &ResolvedLinkItem,
    fragments: &mut Vec<LinkFragment>,
) -> Option<NamedItem> {
    use LinkFragmentRole::Libraries;
    let (dir, naming) = (line.dir, line.naming);
    if let Some(paths) = line.no_soname
        && let Some(named) = no_soname::link_by_name(model, paths, config, dir, item)
    {
        // `AddSharedLibNoSOName` links the file name as a user item without a
        // backtrace, and asks `cmOrderDirectories` to search its directory.
        let named_item = naming.named(&named);
        fragments.push(LinkFragment {
            text: BT::new(quote(&named_item.link_item), Default::default()),
            role: Libraries,
        });
        if !line.libraries.contains(&named.file) {
            line.libraries.push(named.file);
        }
        return Some(named_item);
    }
    let value = item.text.value.as_slice();
    let (text, role) = match &item.kind {
        ResolvedLinkKind::Library(id) => {
            // `cmComputeLinkInformation::AddItem`: only a module with a loader
            // flag puts such an executable on its link line.
            if let Some(dependency) = model.target(*id)
                && exports_without_import_library(model, dir, dependency)
            {
                let file = if dependency.is_imported() {
                    lower::compute_artifacts(model, dependency, config).linker_file
                } else {
                    resolved.get(id).map_or_else(
                        || usage.artifact(*id, ArtifactKind::File, ArtifactPart::Full, config),
                        |facts| facts.artifacts.file.clone(),
                    )
                };
                if let (Some(flag), Some(file)) = (line.loader_flag, file) {
                    let path = quote(&library_path_spelling(model, dir, &file));
                    fragments.push(link_fragment(
                        [flag.as_slice(), &path].concat().into(),
                        &item.text,
                        Libraries,
                    ));
                }
                return None;
            }
            if lower::is_darwin(model, dir)
                && let Some(dependency) = model.target(*id).filter(|target| !target.is_imported())
                && let layout @ ide::BundleKind::Framework { .. } = ide::bundle_kind(dependency)
                && let Some(path) = resolved.get(id).and_then(|target| {
                    target
                        .artifacts
                        .import_file
                        .as_ref()
                        .or(target.artifacts.file.as_ref())
                })
                && let Some(root) = layout.root(path)
            {
                append_framework_dir(
                    model,
                    dir,
                    Lexical::new(root).parent(),
                    &item.text,
                    fragments,
                );
                fragments.push(link_fragment(
                    quote(&build_path(model, path)),
                    &item.text,
                    Libraries,
                ));
                return None;
            }
            let path =
                if let Some(imported) = model.target(*id).filter(|target| target.is_imported()) {
                    lower::compute_artifacts(model, imported, config).linker_file
                } else if let Some(target) = resolved.get(id) {
                    target
                        .artifacts
                        .import_file
                        .as_ref()
                        .or_else(|| {
                            if links_real_file_name(model) {
                                target
                                    .artifacts
                                    .file
                                    .as_ref()
                                    .or(target.artifacts.linker_file.as_ref())
                            } else {
                                target
                                    .artifacts
                                    .linker_file
                                    .as_ref()
                                    .or(target.artifacts.file.as_ref())
                            }
                        })
                        .cloned()
                } else {
                    let [first, second] = if links_real_file_name(model) {
                        [ArtifactKind::File, ArtifactKind::LinkerFile]
                    } else {
                        [ArtifactKind::LinkerFile, ArtifactKind::File]
                    };
                    usage
                        .artifact(*id, ArtifactKind::ImportFile, ArtifactPart::Full, config)
                        .or_else(|| usage.artifact(*id, first, ArtifactPart::Full, config))
                        .or_else(|| usage.artifact(*id, second, ArtifactPart::Full, config))
                };
            if let Some(path) = path {
                if lower::is_darwin(model, dir)
                    && model.target(*id).is_some_and(|target| {
                        target.is_imported()
                            && target
                                .props
                                .get(b"FRAMEWORK")
                                .is_some_and(|value| truth::is_on(value))
                    })
                    && let Some(directory) = imported_framework_parent(&path)
                {
                    append_framework_dir(model, dir, directory, &item.text, fragments);
                }
                append_library_path(model, dir, &path, &item.text, fragments);
                return None;
            }
            (naming.library(value), Libraries)
        }
        ResolvedLinkKind::Objects(_) | ResolvedLinkKind::Interface(_) => return None,
        ResolvedLinkKind::Group { members, .. } => {
            for member in members {
                append_link_item(model, usage, resolved, line, config, member, fragments);
            }
            return None;
        }
        ResolvedLinkKind::ObjectFile => {
            let spelled = object_file_link_path(model, usage, Some(resolved), config, value);
            (quote(&spelled), Libraries)
        }
        ResolvedLinkKind::Raw if value.starts_with(b"LINKER:") || value.starts_with(b"SHELL:") => {
            (value.into(), Libraries)
        }
        ResolvedLinkKind::Raw if value.contains(&b'/') && !value.starts_with(b"-") => {
            append_library_path(model, dir, value, &item.text, fragments);
            return None;
        }
        ResolvedLinkKind::Raw if is_framework_option(value) && lower::is_darwin(model, dir) => {
            (value.into(), Libraries)
        }
        ResolvedLinkKind::Raw => (naming.library(value), Libraries),
    };
    fragments.push(link_fragment(text, &item.text, role));
    None
}

/// Return the directory that contains `<Name>.framework` for a binary inside
/// that bundle, for example `/sdk/lib` for `/sdk/lib/Qt.framework/Versions/A/Qt`.
fn imported_framework_parent(path: &[u8]) -> Option<&[u8]> {
    let marker = b".framework/";
    let end = path.windows(marker.len()).position(|part| part == marker)?;
    let bundle = path.get(..end + marker.len() - 1)?;
    let parent = Lexical::new(bundle).parent();
    (!parent.is_empty()).then_some(parent)
}

fn is_framework_option(value: &[u8]) -> bool {
    matches!(
        value.split(|byte| byte.is_ascii_whitespace()).next(),
        Some(
            b"-framework"
                | b"-weak_framework"
                | b"-needed_framework"
                | b"-reexport_framework"
                | b"-lazy_framework"
        )
    )
}

fn append_library_path(
    model: &ProjectModel,
    dir: DirId,
    path: &[u8],
    origin: &BT<BString>,
    fragments: &mut Vec<LinkFragment>,
) {
    let path_view = Lexical::new(path);
    if let Some(name) = path_view.filename().strip_suffix(b".framework")
        && !name.is_empty()
    {
        append_framework_dir(model, dir, path_view.parent(), origin, fragments);
        let framework = [b"-framework ", quote(name).as_slice()].concat().into();
        // Match `cmComputeLinkInformation::AddFrameworkItem` and `AddTargetItem`:
        // discovered `.framework` paths emit `-framework <Name>` without a backtrace.
        fragments.push(LinkFragment {
            text: BT::new(framework, Default::default()),
            role: LinkFragmentRole::Libraries,
        });
    } else {
        fragments.push(link_fragment(
            quote(&library_path_spelling(model, dir, path)),
            origin,
            LinkFragmentRole::Libraries,
        ));
    }
}

/// Return how the link line of a target in `dir` spells the library file
/// `path`, before shell quoting.
fn library_path_spelling(model: &ProjectModel, dir: DirId, path: &[u8]) -> BString {
    let windows = lower::artifacts::is_dll_platform(model, dir);
    let ninja = model
        .generator
        .is_some_and(wefti_model::GeneratorKind::is_ninja);
    let mut path = if windows || ninja {
        lower::build_relative(model, path)
    } else {
        path.into()
    };
    if windows && !path.contains(&b'/') && !path.contains(&b'\\') {
        path = [b"./".as_slice(), &path].concat().into();
    }
    path
}

/// Return the libraries that the link line of `target` links by name because
/// they have no SONAME, in link order.
///
/// Each entry is the link line fragment, such as `-lm` or its
/// `$<LINK_LIBRARY:...>` decoration, and the file spelling
/// that the link step depends on, such as `/usr/lib/libm.so`. The fragment
/// does not name the file, so the link step finds the file here.
pub(crate) fn no_soname_files(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    usage: &mut UsageResolver<'_>,
) -> Vec<(BString, BString)> {
    if !no_soname::enabled(model, target.dir) {
        return Vec::new();
    }
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return Vec::new();
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(language.into()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return Vec::new();
    };
    let Some(paths) = usage.source_paths() else {
        return Vec::new();
    };
    let naming = LinkLibraryFlags::new(model, target, language);
    let language = BString::from(language);
    let mut features = Features::new(model, target, paths, &language);
    let mut files = Vec::new();
    let mut stack: Vec<&ResolvedLinkItem> = items.iter().rev().map(Arc::as_ref).collect();
    while let Some(item) = stack.pop() {
        if let ResolvedLinkKind::Group { members, .. } = &item.kind {
            stack.extend(members.iter().rev());
        } else if let Some(named) = no_soname::link_by_name(model, paths, config, target.dir, item)
        {
            let named_item = naming.named(&named);
            let feature = item
                .feature
                .as_ref()
                .filter(|feature| feature.as_slice() != b"DEFAULT");
            let text = match feature {
                Some(feature) => match features.decorate_named(feature, &named_item) {
                    Ok(text) => text,
                    Err(_) => continue,
                },
                None => quote(&named_item.link_item),
            };
            let file = library_path_spelling(model, target.dir, &named.file);
            files.push((text, file));
        }
    }
    files
}

fn append_framework_dir(
    model: &ProjectModel,
    dir: DirId,
    directory: &[u8],
    origin: &BT<BString>,
    fragments: &mut Vec<LinkFragment>,
) {
    let parent = Lexical::new(directory).normalize();
    let implicit = lower::definition(
        model,
        dir,
        b"CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES",
    )
    .is_some_and(|dirs| {
        list::split(dirs, list::Empty::Drop)
            .iter()
            .any(|path| Lexical::new(path).normalize() == parent)
    });
    let directory = quote(&[b"-F", directory].concat());
    let role = LinkFragmentRole::FrameworkPath;
    if !implicit
        && !fragments
            .iter()
            .any(|fragment| fragment.role == role && fragment.text.value == directory)
    {
        fragments.push(link_fragment(directory, origin, role));
    }
}

struct LinkLibraryFlags<'a> {
    path: &'a [u8],
    path_terminator: &'a [u8],
    prefix: &'a [u8],
    suffix: &'a [u8],
    msvc: bool,
}

impl<'a> LinkLibraryFlags<'a> {
    fn new(model: &'a ProjectModel, target: &Target, language: &[u8]) -> Self {
        let msvc = lower::artifacts::is_msvc(model, target.dir, language);
        let flag = |key: &[u8], fallback: &'static [u8]| {
            lower::definition(
                model,
                target.dir,
                &[b"CMAKE_", language, b"_", key].concat(),
            )
            .or_else(|| lower::definition(model, target.dir, &[b"CMAKE_", key].concat()))
            .map_or(fallback, |value| value.as_slice())
        };
        Self {
            path: flag(
                b"LIBRARY_PATH_FLAG",
                if msvc { b"-LIBPATH:" } else { b"-L" },
            ),
            path_terminator: flag(b"LIBRARY_PATH_TERMINATOR", b""),
            prefix: flag(b"LINK_LIBRARY_FLAG", if msvc { b"" } else { b"-l" }),
            suffix: flag(b"LINK_LIBRARY_SUFFIX", if msvc { b".lib" } else { b"" }),
            msvc,
        }
    }

    /// Return how the link line names the library `named` that has no SONAME
    /// (`cmComputeLinkInformation::AddUserItem`).
    fn named(&self, named: &no_soname::NoSoName) -> NamedItem {
        NamedItem {
            library: [named.name.as_slice(), self.suffix].concat().into(),
            lib_item: Lexical::new(&named.file).filename().into(),
            link_item: [self.prefix, named.name.as_slice(), self.suffix]
                .concat()
                .into(),
        }
    }

    fn library(&self, value: &[u8]) -> BString {
        if value.starts_with(b"-") {
            return value.into();
        }
        let (_, extension) = Lexical::new(value).stem_extension(true);
        if value.contains(&b'/')
            || value.contains(&b'\\')
            || (self.msvc && !extension.is_empty())
            || extension.eq_ignore_ascii_case(b".lib")
        {
            quote(value)
        } else {
            quote(&[self.prefix, value, self.suffix].concat())
        }
    }
}

/// Return the relative raw link items of `target` that are paths, such as
/// `sub/foo.lib` or `$(ROOT)/z.lib` from `target_link_libraries()`. Each key is
/// the link fragment that the item gives, and each value is the item text.
///
/// Such an item is text from the project and not a file that the build gives,
/// so a reader must not change its path. The fragment is the one that
/// `append_link_item` writes, which can have shell quotes.
#[must_use]
pub fn relative_raw_link_paths(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    usage: &mut UsageResolver<'_>,
) -> HashMap<BString, BString> {
    let mut paths = HashMap::new();
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return paths;
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(language.into()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return paths;
    };
    let naming = LinkLibraryFlags::new(model, target, language);
    let mut pending: Vec<_> = items.iter().map(AsRef::as_ref).collect();
    while let Some(item) = pending.pop() {
        let value = item.text.value.as_slice();
        match &item.kind {
            ResolvedLinkKind::Group { members, .. } => pending.extend(members),
            ResolvedLinkKind::Raw
                if !value.starts_with(b"-") && !Lexical::new(value).absolute() =>
            {
                let fragment = if value.contains(&b'/') {
                    quote(&library_path_spelling(model, target.dir, value))
                } else if value.contains(&b'\\') {
                    naming.library(value)
                } else {
                    continue;
                };
                paths.insert(fragment, value.into());
            }
            _ => {}
        }
    }
    paths
}

/// Return the link-line spelling of a plain library name, such as `other.lib` for MSVC.
///
/// Return `None` for a flag, a path, or a `LINKER:` or `SHELL:` item. The spelling is the
/// one that `append_link_item` writes for a raw item. A plain name is a user item in
/// `cmComputeLinkInformation::AddUserItem`, which adds no file dependency.
pub(crate) fn plain_library_spelling(
    model: &ProjectModel,
    target: &Target,
    language: &[u8],
    value: &[u8],
) -> Option<BString> {
    let path_or_flag = value.starts_with(b"-")
        || value.starts_with(b"LINKER:")
        || value.starts_with(b"SHELL:")
        || value.contains(&b'/')
        || value.contains(&b'\\');
    (!path_or_flag).then(|| LinkLibraryFlags::new(model, target, language).library(value))
}

pub(crate) fn object_file_link_path(
    model: &ProjectModel,
    usage: &UsageResolver<'_>,
    resolved: Option<&IndexMap<TargetId, ResolvedTarget>>,
    config: &ConfigId,
    value: &[u8],
) -> BString {
    if model
        .generator
        .is_some_and(wefti_model::GeneratorKind::is_ninja)
    {
        let rel = lower::build_relative(model, value);
        let owner = usage
            .source_paths()
            .and_then(|paths| paths.object_owner(value))
            .or_else(|| {
                resolved.and_then(|resolved| {
                    resolved.iter().find_map(|(&id, target)| {
                        (target.metadata.kind == TargetKind::ObjectLibrary
                            && target.compile_units.iter().any(|unit| unit.object == rel))
                        .then_some(id)
                    })
                })
            })
            .and_then(|id| model.target(id));
        owner.map_or(rel.clone(), |owner| {
            lower::file_api_object_path(model, owner, config, &rel)
        })
    } else {
        value.into()
    }
}

/// Collect the build-spelled paths of object files contributed via link items
/// (`ResolvedLinkKind::ObjectFile`, e.g. `INTERFACE_LINK_LIBRARIES` containing
/// `$<TARGET_OBJECTS:...>` or external object files).
pub(crate) fn link_interface_object_files(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    link_language: &BString,
    usage: &mut UsageResolver<'_>,
) -> IndexSet<BString> {
    let Some(id) = model.find_target(target.dir, &target.name) else {
        return IndexSet::new();
    };
    let ctx = EvalContext {
        config: config.clone(),
        link_language: Some(link_language.clone()),
        ..EvalContext::default()
    };
    let Ok(items) = usage.ordered_links(id, &ctx) else {
        return IndexSet::new();
    };
    let mut objects = IndexSet::new();
    let mut collect = |item: &ResolvedLinkItem| {
        if matches!(item.kind, ResolvedLinkKind::ObjectFile) {
            let raw = item.text.value.as_slice();
            let spelled = object_file_link_path(model, usage, None, config, raw);
            objects.insert(spelled);
            objects.insert(lower::build_relative(model, raw));
            objects.insert(raw.into());
        }
    };
    for item in &items {
        if let ResolvedLinkKind::Group { members, .. } = &item.kind {
            for member in members {
                collect(member);
            }
        } else {
            collect(item.as_ref());
        }
    }
    objects
}

fn link_fragment(text: BString, origin: &BT<BString>, role: LinkFragmentRole) -> LinkFragment {
    LinkFragment {
        text: BT::new(text, origin.backtrace.clone()),
        role,
    }
}

fn build_path(model: &ProjectModel, path: &[u8]) -> BString {
    // Xcode runs the linker outside the build tree, so it needs full paths.
    if model.generator == Some(wefti_model::GeneratorKind::Xcode) {
        return path.into();
    }
    let root = to_native(&model.dir(DirId::ROOT).binary_dir);
    let native = to_native(path);
    native
        .strip_prefix(root)
        .map_or_else(|_| path.into(), wefti_host::path::from_native)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use wefti_host::{Host, PureHost};
    use wefti_model::{GeneratorKind, TargetOrigin};

    fn test_target(name: &str, kind: TargetKind, sources: &[&str]) -> Target {
        let mut target = Target::new(
            name.into(),
            kind,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target.sources.extend(
            sources
                .iter()
                .map(|&source| BT::new(source.into(), Default::default())),
        );
        target
    }

    #[test]
    fn explicit_link_directories_keep_spelling_and_skip_implicit_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_diag::{Backtrace, Frame, FrameKind};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model.generator = Some(GeneratorKind::Ninja);
        for (name, value) in [
            ("CMAKE_SYSTEM_NAME", "Darwin"),
            ("CMAKE_PLATFORM_IMPLICIT_LINK_DIRECTORIES", "/platform/lib"),
            ("CMAKE_C_IMPLICIT_LINK_DIRECTORIES", "/sdk/usr/lib"),
            ("CMAKE_CXX_IMPLICIT_LINK_DIRECTORIES", "/usr/lib"),
            ("CMAKE_EXECUTABLE_RUNTIME_C_FLAG", "-Wl,-rpath,"),
        ] {
            model.global.props.set(name.into(), value.into());
        }
        let mut app = test_target("app", TargetKind::Executable, &["main.c"]);
        for (line, dir) in [
            (1, "/platform/lib"),
            (2, "/src/."),
            (3, "/sdk/usr/lib/../lib"),
            (4, "/usr/lib"),
            (5, "/src/."),
            (6, "/sdk-alias"),
        ] {
            let origin = Backtrace::default().push(Frame {
                file: b"/src/CMakeLists.txt".as_slice().into(),
                line,
                name: None,
                kind: FrameKind::Command,
            });
            app.usage
                .push(UsageField::LinkDirectories, BT::new(dir.into(), origin));
        }
        let id = model.add_target(app)?;
        let host = PureHost::default();
        host.seed_file(Path::new("/src/main.c"), b"")?;
        host.seed_file(Path::new("/sdk/usr/lib/libc.a"), b"")?;
        host.symlink(Path::new("/sdk/usr/lib"), Path::new("/sdk-alias"))?;
        let result = crate::resolve(&model, &host, &[])?;
        let step = result
            .targets
            .iter()
            .find(|target| target.id == id)
            .and_then(|target| target.link.as_ref())
            .ok_or("Missing executable link step.")?;
        let explicit: Vec<_> = step
            .fragments
            .iter()
            .filter(|fragment| fragment.role == LinkFragmentRole::LibraryPath)
            .map(|fragment| {
                (
                    fragment.text.value.as_slice(),
                    fragment.text.backtrace.top().map(|frame| frame.line),
                )
            })
            .collect();
        assert_eq!(
            explicit,
            [(b"-L/src/.".as_slice(), Some(2)), (b"-L/usr/lib", Some(4))]
        );
        let rpath = result
            .graphs
            .first()
            .and_then(|graph| graph.link_runtime_paths.get(&step.output))
            .and_then(|paths| paths.rpath.as_ref())
            .ok_or("Missing runtime path.")?;
        assert_eq!(rpath, "-Wl,-rpath,/src/. -Wl,-rpath,/usr/lib");
        Ok(())
    }

    #[test]
    fn ninja_target_objects_keep_text_spelling_and_unity_prepend_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::usage::ObjectPaths;
        use wefti_genex::GenexHost;

        for (generator, config, directory) in [
            (GeneratorKind::Ninja, ConfigId::default(), "./"),
            (
                GeneratorKind::NinjaMultiConfig,
                ConfigId("Debug".into()),
                "Debug/",
            ),
        ] {
            let mut model = ProjectModel::default();
            model.set_root_dirs("/src".into(), "/out".into());
            model.generator = Some(generator);
            let mut o = test_target(
                "o",
                TargetKind::ObjectLibrary,
                &["a.c", "b.c", "c.c", "z.c"],
            );
            o.props.set("UNITY_BUILD".into(), "ON".into());
            o.props.set("UNITY_BUILD_BATCH_SIZE".into(), "1".into());
            model
                .dir_mut(DirId::ROOT)
                .source_props
                .entry("/src/z.c".into())
                .or_default()
                .set("SKIP_UNITY_BUILD_INCLUSION".into(), "ON".into());
            let id = model.add_target(o)?;
            model.add_target(test_target(
                "collect",
                TargetKind::StaticLibrary,
                &["$<TARGET_OBJECTS:o>"],
            ))?;
            let host = PureHost::default();
            for file in ["/src/a.c", "/src/b.c", "/src/c.c", "/src/z.c"] {
                host.seed_file(Path::new(file), b"")?;
            }
            let result = crate::resolve(&model, &host, std::slice::from_ref(&config))?;
            let paths = ObjectPaths::new(&result.targets);
            let mut usage = UsageResolver::new(&model);
            let evaluator = usage.host(DirId::ROOT).with_object_paths(&paths);
            let objects = evaluator
                .target_objects(crate::usage::handle(id), &config, None)
                .ok_or("Missing target objects.")?;
            let names = [
                "Unity/unity_2_c.c.o",
                "Unity/unity_1_c.c.o",
                "Unity/unity_0_c.c.o",
                "z.c.o",
            ];
            let expected = list::join(
                names.map(|name| BString::from(format!("/out/CMakeFiles/o.dir/{directory}{name}"))),
            );
            assert_eq!(objects, expected);
            let filtered = evaluator
                .target_objects(crate::usage::handle(id), &config, Some(b"z.c"))
                .ok_or("Missing filtered target objects.")?;
            assert_eq!(filtered, format!("/out/CMakeFiles/o.dir/{directory}z.c.o"));
            let (inputs, invocations) = result
                .graphs
                .iter()
                .flat_map(|graph| &graph.steps)
                .find_map(|step| match step {
                    crate::BuildStep::Link {
                        inputs,
                        step,
                        invocations,
                        ..
                    } if step.kind == LinkKind::StaticArchive => Some((inputs, invocations)),
                    _ => None,
                })
                .ok_or("Missing archive step.")?;
            let build_dir = if directory == "./" { "" } else { directory };
            let expected_inputs =
                names.map(|name| BString::from(format!("CMakeFiles/o.dir/{build_dir}{name}")));
            assert_eq!(inputs.as_slice(), expected_inputs);
            let command_objects: Vec<_> = invocations
                .iter()
                .flat_map(|invocation| invocation.argv().iter())
                .filter(|arg| arg.ends_with(b".o"))
                .cloned()
                .collect();
            assert_eq!(command_objects, expected_inputs);
        }
        Ok(())
    }

    #[test]
    fn framework_root_accepts_only_framework_layouts() {
        let library: &[u8] = b"/opt/Foo.framework/Versions/A/Foo";
        let framework = ide::BundleKind::Framework {
            extension: BString::from("framework"),
            version: BString::from("A"),
        };
        assert_eq!(
            framework_root(&framework, false, library),
            Some(b"/opt/Foo.framework".as_slice())
        );
        assert_eq!(framework_root(&ide::BundleKind::None, true, library), None);
        let directory: &[u8] = b"/opt/Foo.framework";
        assert_eq!(
            framework_root(&ide::BundleKind::None, true, directory),
            Some(directory)
        );
        assert_eq!(framework_root(&framework, true, directory), Some(directory));
        assert_eq!(
            framework_root(&ide::BundleKind::None, false, directory),
            None
        );
        assert_eq!(framework_root(&ide::BundleKind::None, false, library), None);

        let app = ide::BundleKind::App {
            extension: BString::from("app"),
        };
        let executable: &[u8] = b"/opt/tool.app/Contents/MacOS/tool";
        assert_eq!(framework_root(&app, true, executable), None);
        assert_eq!(framework_root(&app, false, executable), None);

        let helper: &[u8] =
            b"/opt/Foo.framework/Versions/A/Helpers/helper.app/Contents/MacOS/helper";
        assert_eq!(framework_root(&app, true, helper), None);
        assert_eq!(framework_root(&app, false, helper), None);
    }

    #[test]
    fn imported_framework_search_flags_follow_the_selected_location_and_layout()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{ImportedVisibility, LinkItem};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model
            .global
            .props
            .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
        let mut app = test_target("app", TargetKind::Executable, &["main.c"]);
        let link = app.usage.link_libraries.get_or_insert_default();
        for (name, kind, framework, location) in [
            (
                "binary",
                TargetKind::UnknownLibrary,
                "OFF",
                "/binary/Foo.framework/Versions/A/Foo",
            ),
            (
                "folder",
                TargetKind::UnknownLibrary,
                "OFF",
                "/folder/Bar.framework",
            ),
            (
                "declared",
                TargetKind::SharedLibrary,
                "ON",
                "/declared/Baz.framework/Baz",
            ),
        ] {
            let mut target = test_target(name, kind, &[]);
            target.origin = TargetOrigin::Imported(ImportedVisibility::Global);
            target
                .props
                .set("IMPORTED_LOCATION_RELEASE".into(), location.into());
            target
                .props
                .set("MAP_IMPORTED_CONFIG_DEBUG".into(), "Release".into());
            target.props.set("FRAMEWORK".into(), framework.into());
            model.add_target(target)?;
            link.push(LinkItem {
                text: BT::new(name.into(), Default::default()),
                lookup_dir: DirId::ROOT,
                opens_lookup_scope: false,
                closes_lookup_scope: false,
                scope: None,
            });
        }
        let id = model.add_target(app)?;
        let target = model.target(id).ok_or("Missing executable.")?;
        let config = ConfigId("Debug".into());
        let mut usage = UsageResolver::new(&model);
        let declared = model
            .find_target(DirId::ROOT, b"declared")
            .ok_or("Missing framework target.")?;
        let location = usage
            .artifact(declared, ArtifactKind::File, ArtifactPart::Full, &config)
            .ok_or("Missing imported framework location.")?;
        let layout = ide::bundle_kind(model.target(declared).ok_or("Missing framework target.")?);
        assert_eq!(
            framework_root(&layout, true, &location),
            Some(b"/declared/Baz.framework".as_slice())
        );
        assert_eq!(
            compile_framework_flag_dirs(&model, target, id, &config, &mut usage)?,
            ["/folder"],
        );
        let includes = usage.collect_includes(
            id,
            &EvalContext {
                config,
                language: Some("C".into()),
                ..EvalContext::default()
            },
        )?;
        assert!(
            includes
                .iter()
                .any(|entry| entry.path.value == "/declared/Baz.framework")
        );
        assert!(
            !includes
                .iter()
                .any(|entry| entry.path.value.starts_with(b"/binary/"))
        );
        Ok(())
    }

    #[test]
    fn unresolved_target_link_item_links_the_real_file_name_for_ninja_and_xcode()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{GeneratorKind, TargetKind, TargetOrigin};

        let new_target = |name: &str, kind| {
            Target::new(
                BString::from(name),
                kind,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            )
        };
        for (generator, expected) in [
            (GeneratorKind::Ninja, "libz.so.1.4"),
            (GeneratorKind::Xcode, "libz.1.4.so"),
            (GeneratorKind::UnixMakefiles, "libz.so"),
        ] {
            let mut model = ProjectModel::default();
            model.set_root_dirs("/src".into(), "/out".into());
            model.generator = Some(generator);
            for (name, value) in [
                ("CMAKE_SYSTEM_NAME", "Linux"),
                ("CMAKE_SHARED_LIBRARY_PREFIX", "lib"),
                ("CMAKE_SHARED_LIBRARY_SUFFIX", ".so"),
                ("CMAKE_SHARED_LIBRARY_SONAME_C_FLAG", "-Wl,-soname,"),
            ] {
                model.global.props.set(name.into(), value.into());
            }
            let mut z = new_target("z", TargetKind::SharedLibrary);
            z.props.set("VERSION".into(), "1.4".into());
            z.props.set("SOVERSION".into(), "1".into());
            let z_id = model.add_target(z)?;
            let app = new_target("app", TargetKind::Executable);
            model.add_target(app.clone())?;
            let usage = UsageResolver::new(&model);
            let naming = LinkLibraryFlags::new(&model, &app, b"C");
            let item = ResolvedLinkItem {
                text: BT::new("z".into(), Default::default()),
                kind: ResolvedLinkKind::Library(z_id),
                feature: None,
                direct: true,
                scope: wefti_model::UsageScope::Private,
                injected_by: None,
            };
            let mut fragments = Vec::new();
            // No resolved facts for `z`: the fallback reads the artifact properties.
            append_link_item(
                &model,
                &usage,
                &IndexMap::new(),
                &mut LinkLine {
                    dir: DirId::ROOT,
                    naming: &naming,
                    no_soname: None,
                    libraries: Vec::new(),
                    loader_flag: None,
                },
                &ConfigId::default(),
                &item,
                &mut fragments,
            );
            let texts: Vec<_> = fragments.iter().map(|f| f.text.value.clone()).collect();
            assert!(
                texts.iter().any(|text| text.ends_with(expected.as_bytes())),
                "{generator:?}: {texts:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn link_library_flags_preserves_raw_dash_flags_verbatim() {
        use wefti_model::{TargetKind, TargetOrigin};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let flags = LinkLibraryFlags::new(&model, &target, b"CXX");
        let raw = br#"-Wl,--no-as-needed,"/build/lib/libtorch.so" -Wl,--as-needed"#;
        assert_eq!(flags.library(raw).as_slice(), raw);
    }

    #[test]
    fn transitive_raw_framework_dirs_evaluates_against_consuming_target_head_and_link_language()
    -> Result<(), Box<dyn std::error::Error>> {
        use wefti_model::{LinkItem, TargetKind, TargetOrigin, UsageScope};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        let root = model.dir_mut(DirId::ROOT);
        root.vars
            .insert("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
        root.vars
            .insert("CMAKE_C_SOURCE_FILE_EXTENSIONS".into(), "c".into());
        root.vars
            .insert("CMAKE_CXX_SOURCE_FILE_EXTENSIONS".into(), "cpp".into());

        let link_item = |text: &str, scope: UsageScope| LinkItem {
            text: BT::new(text.into(), Default::default()),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
        };

        let mut iface = Target::new(
            "iface".into(),
            TargetKind::InterfaceLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        // Set USE_FOO on the dependency itself so evaluating against the dependency
        // instead of the consuming head target would falsely enable Foo.framework for app_off.
        iface.props.set("USE_FOO".into(), "ON".into());
        iface.usage.interface_link_libraries = Some(vec![
            link_item(
                "$<$<BOOL:$<TARGET_PROPERTY:USE_FOO>>:/opt/Foo/Foo.framework>",
                UsageScope::Interface,
            ),
            link_item(
                "$<$<LINK_LANGUAGE:CXX>:/opt/Cxx/Bar.framework>",
                UsageScope::Interface,
            ),
        ]);
        model.add_target(iface)?;

        let mut app_on = Target::new(
            "app_on".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        app_on.props.set("USE_FOO".into(), "ON".into());
        app_on
            .sources
            .push(BT::new("main.cpp".into(), Default::default()));
        app_on.usage.link_libraries = Some(vec![link_item("iface", UsageScope::Private)]);
        let on_id = model.add_target(app_on)?;

        let mut app_off = Target::new(
            "app_off".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        app_off.props.set("USE_FOO".into(), "OFF".into());
        app_off
            .sources
            .push(BT::new("main.c".into(), Default::default()));
        app_off.usage.link_libraries = Some(vec![link_item("iface", UsageScope::Private)]);
        let off_id = model.add_target(app_off)?;

        let mut usage = UsageResolver::new(&model);
        let config = ConfigId::default();
        let on_dirs = transitive_raw_framework_dirs(
            &model,
            model.target(on_id).ok_or("missing app_on")?,
            on_id,
            &config,
            &mut usage,
        )?;
        assert_eq!(on_dirs, vec![BString::from("/opt/Foo"), "/opt/Cxx".into()]);

        let off_dirs = transitive_raw_framework_dirs(
            &model,
            model.target(off_id).ok_or("missing app_off")?,
            off_id,
            &config,
            &mut usage,
        )?;
        assert!(
            off_dirs.is_empty(),
            "app_off must evaluate TARGET_PROPERTY and LINK_LANGUAGE against itself, not iface: {off_dirs:?}"
        );
        Ok(())
    }

    #[test]
    fn discovered_framework_omits_backtrace_while_raw_framework_flag_preserves_it() {
        use wefti_diag::{Backtrace, Frame, FrameKind};
        use wefti_model::{TargetOrigin, UsageScope};

        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
        let target = Target::new(
            "app".into(),
            TargetKind::Executable,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        let naming = LinkLibraryFlags::new(&model, &target, b"CXX");
        let usage = UsageResolver::new(&model);
        let resolved = IndexMap::new();
        let config = ConfigId::default();
        let bt = |line| {
            Backtrace::default().push(Frame {
                file: b"/src/CMakeLists.txt".as_slice().into(),
                line,
                name: Some(b"target_link_libraries".as_slice().into()),
                kind: FrameKind::Command,
            })
        };

        let discovered = ResolvedLinkItem {
            text: BT::new(
                "/SDK/System/Library/Frameworks/CoreFoundation.framework".into(),
                bt(10),
            ),
            kind: ResolvedLinkKind::Raw,
            feature: None,
            direct: true,
            scope: UsageScope::Private,
            injected_by: None,
        };
        let raw_flag = ResolvedLinkItem {
            text: BT::new("-framework UserFlag".into(), bt(11)),
            kind: ResolvedLinkKind::Raw,
            feature: None,
            direct: true,
            scope: UsageScope::Private,
            injected_by: None,
        };
        let mut fragments = Vec::new();
        for item in [&discovered, &raw_flag] {
            append_link_item(
                &model,
                &usage,
                &resolved,
                &mut LinkLine {
                    dir: DirId::ROOT,
                    naming: &naming,
                    no_soname: None,
                    libraries: Vec::new(),
                    loader_flag: None,
                },
                &config,
                item,
                &mut fragments,
            );
        }
        let lib_frags: Vec<_> = fragments
            .iter()
            .filter(|frag| frag.role == LinkFragmentRole::Libraries)
            .collect();
        assert_eq!(lib_frags.len(), 2);
        assert_eq!(lib_frags[0].text.value, "-framework CoreFoundation");
        assert!(
            lib_frags[0].text.backtrace.top().is_none(),
            "discovered .framework path must omit backtrace"
        );
        assert_eq!(lib_frags[1].text.value, "-framework UserFlag");
        assert!(
            lib_frags[1].text.backtrace.top().is_some(),
            "user-supplied raw -framework flag must preserve backtrace"
        );
    }
}

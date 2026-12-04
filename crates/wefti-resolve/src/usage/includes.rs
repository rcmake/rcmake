use std::collections::HashSet;

use wefti_base::path_lex::Lexical;
use wefti_genex::{ArtifactKind, ArtifactPart, EvalContext, UsageTraversal};
use wefti_model::{BT, DirId, ProjectModel, TargetId, UsageField};

use super::{
    InterfaceInclude, ResolveError, ResolvedLinkItem, ResolvedLinkKind, UsageResolver, UsageValue,
    context, definition, entry_origin, handle, on, truth,
};

impl UsageResolver<'_> {
    /// Collect includes in search order and mark system paths.
    pub fn collect_includes(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<Vec<InterfaceInclude>, ResolveError> {
        self.collect_includes_impl(target, ctx, false)
    }

    pub(crate) fn collect_includes_for_result(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<Vec<InterfaceInclude>, ResolveError> {
        self.collect_includes_impl(target, ctx, self.provenance.is_some())
    }

    /// Collect the normalized system include directories for `target` in `ctx`,
    /// including both the wrapper path and parent search directory for eligible
    /// Darwin system framework dependencies.
    pub(crate) fn collect_system_include_dirs(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<HashSet<wefti_base::BString>, ResolveError> {
        let mut ctx = context(target, ctx, UsageTraversal::Compile);
        ctx.head.get_or_insert(handle(target));
        self.collect_system_include_dirs_in_context(target, &ctx)
    }

    fn collect_system_include_dirs_in_context(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<HashSet<wefti_base::BString>, ResolveError> {
        use UsageField::*;
        let head = ctx.head.unwrap_or_else(|| handle(target));
        let no_imported_system = self
            .ids
            .get(head.0 as usize)
            .and_then(|id| self.model.target(*id))
            .is_some_and(|head| on(head, b"NO_SYSTEM_FROM_IMPORTED"));
        let owner = self.target(target)?;
        let darwin = crate::lower::is_darwin(self.model, owner.dir);
        let mut system = UsageValue::default();
        self.eval_entries(
            target,
            b"SYSTEM_INCLUDE_DIRECTORIES",
            self.model
                .dir(owner.dir)
                .usage
                .entries(InterfaceSystemIncludeDirectories),
            ctx,
            &mut system,
        )?;
        // A SYSTEM PUBLIC include has matching entries from the same command.
        let own_includes: HashSet<_> = owner
            .usage
            .entries(IncludeDirectories)
            .iter()
            .map(entry_origin)
            .collect();
        self.eval_entries(
            target,
            InterfaceSystemIncludeDirectories.name().as_bytes(),
            owner
                .usage
                .entries(InterfaceSystemIncludeDirectories)
                .iter()
                .filter(|entry| own_includes.contains(&entry_origin(entry))),
            ctx,
            &mut system,
        )?;
        if let Some(raw) = owner.props.get(b"SYSTEM_INCLUDE_DIRECTORIES") {
            self.eval_entries(
                target,
                b"SYSTEM_INCLUDE_DIRECTORIES",
                &[BT::new(raw.clone(), owner.backtrace.clone())],
                ctx,
                &mut system,
            )?;
        }

        let mut extra_system = Vec::new();
        if self.has_system_interface_includes {
            let (links, _) = self.usage_links(target, false, ctx)?;
            let mut todo: Vec<_> = links.iter().flat_map(|item| item.edge_targets()).collect();
            let mut visited = HashSet::new();
            while let Some(id) = todo.pop() {
                if !visited.insert(id) {
                    continue;
                }
                let dependency = self.target(id)?;
                let default_system = dependency
                    .props
                    .get(b"SYSTEM")
                    .map_or(dependency.is_imported(), |value| truth::is_on(value));
                let sys_entries = dependency.usage.entries(InterfaceSystemIncludeDirectories);
                if !sys_entries.is_empty() {
                    self.eval_entries(
                        id,
                        InterfaceSystemIncludeDirectories.name().as_bytes(),
                        sys_entries,
                        ctx,
                        &mut system,
                    )?;
                }
                if default_system && !(dependency.is_imported() && no_imported_system) {
                    let iface_entries = dependency.usage.entries(InterfaceIncludeDirectories);
                    if !iface_entries.is_empty() {
                        self.eval_entries(
                            id,
                            InterfaceIncludeDirectories.name().as_bytes(),
                            iface_entries,
                            ctx,
                            &mut system,
                        )?;
                    }
                    if darwin {
                        let layout = crate::ide::bundle_kind(dependency);
                        let is_framework_target =
                            matches!(layout, crate::ide::BundleKind::Framework { .. });
                        if is_framework_target || dependency.is_imported() {
                            let path = self
                                .artifact(id, ArtifactKind::File, ArtifactPart::Full, &ctx.config)
                                .or_else(|| {
                                    crate::lower::compute_artifacts(
                                        self.model,
                                        dependency,
                                        &ctx.config,
                                    )
                                    .file
                                });
                            if let Some(path) = path {
                                let root = if is_framework_target {
                                    layout.root(&path).or_else(|| {
                                        dependency
                                            .is_imported()
                                            .then(|| {
                                                crate::lower::framework::wrapper_root(
                                                    &path,
                                                    b".framework",
                                                )
                                            })
                                            .flatten()
                                    })
                                } else {
                                    Lexical::new(&path)
                                        .filename()
                                        .ends_with(b".framework")
                                        .then_some(path.as_slice())
                                };
                                if let Some(root) = root {
                                    let norm_root = Lexical::new(root).normalize();
                                    extra_system.push(normalize_include_separators(&norm_root));
                                    let parent =
                                        Lexical::new(Lexical::new(&norm_root).parent()).normalize();
                                    if !parent.is_empty() {
                                        extra_system.push(normalize_include_separators(&parent));
                                    }
                                }
                            }
                        }
                    }
                }
                let (links, _) = self.usage_links(id, true, ctx)?;
                todo.extend(links.iter().flat_map(|item| item.edge_targets()));
            }
        }

        if system.entries.is_empty() && extra_system.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(system
            .entries
            .iter()
            .map(|entry| normalize_include_separators(&entry.value))
            .chain(extra_system)
            .collect())
    }

    fn collect_direct_framework_includes(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
    ) -> Result<Vec<BT<wefti_base::BString>>, ResolveError> {
        let owner = self.target(target)?;
        if !crate::lower::is_darwin(self.model, owner.dir) {
            return Ok(Vec::new());
        }
        let binary_root = self.model.dir(DirId::ROOT).binary_dir.clone();
        let items = self.direct_link_items(target, false, ctx)?;
        let mut out = Vec::new();
        let mut visit = |item: &ResolvedLinkItem| match &item.kind {
            ResolvedLinkKind::Library(dep_id) => {
                let Some(dependency) = self.model.target(*dep_id) else {
                    return;
                };
                let layout = crate::ide::bundle_kind(dependency);
                if !matches!(layout, crate::ide::BundleKind::Framework { .. }) {
                    return;
                }
                let Some(path) = self
                    .artifact(*dep_id, ArtifactKind::File, ArtifactPart::Full, &ctx.config)
                    .or_else(|| {
                        crate::lower::compute_artifacts(self.model, dependency, &ctx.config).file
                    })
                else {
                    return;
                };
                let root = layout.root(&path).or_else(|| {
                    dependency
                        .is_imported()
                        .then(|| crate::lower::framework::wrapper_root(&path, b".framework"))
                        .flatten()
                });
                if let Some(root) = root {
                    out.push(BT::new(Lexical::new(root).normalize(), Default::default()));
                }
            }
            ResolvedLinkKind::Raw => {
                let collapsed = if Lexical::new(&item.text.value).absolute() {
                    Lexical::new(&item.text.value).normalize()
                } else {
                    Lexical::new(&Lexical::new(&binary_root).append(&item.text.value)).normalize()
                };
                if let Some(root) = crate::lower::framework::wrapper_root(&collapsed, b".framework")
                {
                    out.push(BT::new(Lexical::new(root).normalize(), Default::default()));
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
        Ok(out)
    }

    fn collect_includes_impl(
        &mut self,
        target: TargetId,
        ctx: &EvalContext,
        record: bool,
    ) -> Result<Vec<InterfaceInclude>, ResolveError> {
        use UsageField::*;
        let (usage, chains) = self.collect_usage(target, IncludeDirectories, ctx, record, false)?;
        let mut ctx = context(target, ctx, UsageTraversal::Compile);
        ctx.head.get_or_insert(handle(target));
        let system = self.collect_system_include_dirs_in_context(target, &ctx)?;
        let has_system = !system.is_empty();
        let direct_frameworks = self.collect_direct_framework_includes(target, &ctx)?;
        let owner = self.target(target)?;
        let directory = self.model.dir(owner.dir);
        let current_dirs = definition(self.model, owner.dir, b"CMAKE_INCLUDE_CURRENT_DIR")
            .filter(|value| truth::is_on(value))
            .into_iter()
            .flat_map(|_| [&directory.binary_dir, &directory.source_dir])
            .filter(|path| !path.is_empty())
            .map(|path| (BT::new(path.clone(), Default::default()), Vec::new()));
        // CMake automatically adds Swift module output directories of linked Swift
        // dependencies as include search paths (`cmGeneratorTarget_IncludeDirectories.cxx:96-139`).
        let mut swift_module_dirs = Vec::new();
        if ctx.language.as_deref().map(Vec::as_slice) == Some(b"Swift") {
            let (direct, _) = self.usage_links(target, false, &ctx)?;
            let mut visited_direct = HashSet::from([target]);
            for dep_id in direct.iter().flat_map(|item| item.edge_targets()) {
                if !visited_direct.insert(dep_id) {
                    continue;
                }
                let dep = self.target(dep_id)?;
                if dep.is_imported() {
                    continue;
                }
                if !self
                    .target_compile_languages(dep_id, &ctx.config)?
                    .contains(b"Swift".as_slice())
                {
                    continue;
                }
                let dep = self.target(dep_id)?;
                let mod_dir =
                    crate::lower::swift::module_directory(self.model, dep, &ctx.config, self)?;
                if !mod_dir.is_empty() {
                    swift_module_dirs.push((BT::new(mod_dir, Default::default()), Vec::new()));
                }
                let mut seen_iface = HashSet::from([target, dep_id]);
                self.collect_swift_interface_module_dirs(
                    dep_id,
                    &ctx,
                    &mut seen_iface,
                    &mut swift_module_dirs,
                )?;
            }
        }
        let mut standard_includes = Vec::new();
        if let Some(lang) = ctx.language.as_deref() {
            let key = [
                b"CMAKE_".as_slice(),
                lang.as_slice(),
                b"_STANDARD_INCLUDE_DIRECTORIES",
            ]
            .concat();
            if let Some(raw) = definition(self.model, owner.dir, &key) {
                for dir in wefti_base::list::split(raw, wefti_base::list::Empty::Drop) {
                    if !dir.is_empty() {
                        standard_includes.push((BT::new(dir, Default::default()), Vec::new()));
                    }
                }
            }
        }
        let has_standard = !standard_includes.is_empty();
        let mut target_entries: Vec<_> = swift_module_dirs
            .into_iter()
            .chain(
                usage.entries.into_iter().zip(
                    chains
                        .into_iter()
                        .flatten()
                        .chain(std::iter::repeat_with(Vec::new)),
                ),
            )
            .chain(direct_frameworks.into_iter().map(|path| (path, Vec::new())))
            .map(|(mut path, hops)| {
                path.value = normalize_include_separators(&path.value);
                (path, hops, false)
            })
            .collect();
        if definition(
            self.model,
            owner.dir,
            b"CMAKE_INCLUDE_DIRECTORIES_PROJECT_BEFORE",
        )
        .is_some_and(|value| truth::is_on(value))
        {
            let root = self.model.dir(DirId::ROOT);
            let root_src = normalize_include_separators(&root.source_dir);
            let root_bin = normalize_include_separators(&root.binary_dir);
            let case_insensitive = case_insensitive_host_paths(self.model, owner.dir);
            let (mut in_project, mut external): (Vec<_>, Vec<_>) =
                target_entries.into_iter().partition(|(path, _, _)| {
                    is_in_project_tree(&path.value, &root_src, &root_bin, case_insensitive)
                });
            in_project.append(&mut external);
            target_entries = in_project;
        }
        let mut raw: Vec<_> = current_dirs
            .map(|(mut path, hops)| {
                path.value = normalize_include_separators(&path.value);
                (path, hops, false)
            })
            .chain(target_entries)
            .chain(standard_includes.into_iter().map(|(mut path, hops)| {
                path.value = normalize_include_separators(&path.value);
                (path, hops, true)
            }))
            .collect();
        let keep: Vec<bool> = {
            let mut seen = HashSet::with_capacity(raw.len());
            raw.iter()
                .map(|(path, _, _)| seen.insert(path.value.as_slice()))
                .collect()
        };
        let mut includes: Vec<_> = raw
            .drain(..)
            .zip(keep)
            .filter_map(|((path, hops, standard_sys), keep)| {
                keep.then(|| {
                    (
                        InterfaceInclude {
                            system: standard_sys || (has_system && system.contains(&path.value)),
                            path,
                        },
                        hops,
                    )
                })
            })
            .collect();
        if has_system || has_standard {
            includes.sort_by_key(|(include, _)| include.system);
        }
        if record && let Some(provenance) = self.provenance.as_mut() {
            for (include, hops) in &includes {
                provenance.record(
                    target,
                    &ctx.config,
                    crate::ChainKind::Usage(IncludeDirectories),
                    &include.path,
                    hops.clone(),
                    Vec::new(),
                );
            }
        }
        Ok(includes.into_iter().map(|(include, _)| include).collect())
    }

    fn collect_swift_interface_module_dirs(
        &mut self,
        owner: TargetId,
        ctx: &EvalContext,
        seen: &mut HashSet<TargetId>,
        out: &mut Vec<(BT<wefti_base::BString>, Vec<crate::Hop>)>,
    ) -> Result<(), ResolveError> {
        let (iface_links, _) = self.usage_links(owner, true, ctx)?;
        for dep_id in iface_links.iter().flat_map(|item| item.edge_targets()) {
            if !seen.insert(dep_id) {
                continue;
            }
            let dep = self.target(dep_id)?;
            if !dep.is_imported()
                && self
                    .target_compile_languages(dep_id, &ctx.config)?
                    .contains(b"Swift".as_slice())
            {
                let dep = self.target(dep_id)?;
                // Mirrors `AddLangSpecificInterfaceIncludeDirectories` (`cmGeneratorTarget_IncludeDirectories.cxx:76`).
                let raw_dir = dep
                    .props
                    .get(b"Swift_MODULE_DIRECTORY")
                    .filter(|value| !value.is_empty())
                    .cloned()
                    .unwrap_or_else(|| self.model.dir(dep.dir).binary_dir.clone());
                if !raw_dir.is_empty() {
                    out.push((BT::new(raw_dir, Default::default()), Vec::new()));
                }
            }
            self.collect_swift_interface_module_dirs(dep_id, ctx, seen, out)?;
        }
        Ok(())
    }
}

pub(crate) fn pending_current_dir_interfaces(
    model: &ProjectModel,
) -> impl Iterator<Item = (TargetId, BT<wefti_base::BString>)> + '_ {
    use wefti_model::TargetKind;

    model
        .targets()
        .filter(|(_, target)| {
            !target.is_imported()
                && (matches!(
                    target.kind,
                    TargetKind::SharedLibrary
                        | TargetKind::StaticLibrary
                        | TargetKind::ModuleLibrary
                        | TargetKind::InterfaceLibrary
                ) || target.kind == TargetKind::Executable
                    && target
                        .props
                        .get(b"ENABLE_EXPORTS")
                        .is_some_and(|value| truth::is_on(value)))
                && definition(model, target.dir, b"CMAKE_INCLUDE_CURRENT_DIR_IN_INTERFACE")
                    .is_some_and(|value| truth::is_on(value))
        })
        .filter_map(|(id, target)| {
            let dir = model.dir(target.dir);
            let includes = [
                b"$<BUILD_INTERFACE:".as_slice(),
                &dir.binary_dir,
                b";",
                &dir.source_dir,
                b">",
            ]
            .concat();
            let entry = BT::new(includes.into(), Default::default());
            let entries = target
                .usage
                .entries(UsageField::InterfaceIncludeDirectories);
            (!entries.contains(&entry)).then_some((id, entry))
        })
}

pub(crate) fn append_current_dir_interfaces(
    model: &mut ProjectModel,
    entries: impl IntoIterator<Item = (TargetId, BT<wefti_base::BString>)>,
) {
    for (id, entry) in entries {
        if let Some(target) = model.target_mut(id) {
            target
                .usage
                .push(UsageField::InterfaceIncludeDirectories, entry);
        }
    }
}

/// Add the current build and source directories to eligible target interfaces.
/// Call this after configuration and before evaluating generation expressions.
pub fn finalize_current_dir_interfaces(model: &mut ProjectModel) {
    let entries: Vec<_> = pending_current_dir_interfaces(model).collect();
    append_current_dir_interfaces(model, entries);
}

/// Normalize include path separators following `cmSystemTools::ConvertToUnixSlashes`:
/// convert `\` to `/`, collapse repeated `/` (preserving an exact leading `//`),
/// keep `..` segments intact, and strip a trailing `/` except on `/` or `X:/`.
pub(crate) fn normalize_include_separators(path: &[u8]) -> wefti_base::BString {
    if path.is_empty() || truth::is_off(path) {
        return path.into();
    }
    let is_sep = |byte: u8| byte == b'/' || byte == b'\\';
    let has_double_slash = path.first().copied().is_some_and(is_sep)
        && path.get(1).copied().is_some_and(is_sep)
        && !path.get(2).copied().is_some_and(is_sep);
    let mut out = Vec::with_capacity(path.len());
    let mut bytes = path.iter().copied();
    if has_double_slash {
        let _ = bytes.next();
        let _ = bytes.next();
        out.extend_from_slice(b"//");
    }
    let mut prev_slash = false;
    for byte in bytes {
        let byte = if byte == b'\\' { b'/' } else { byte };
        if byte == b'/' {
            if !prev_slash {
                out.push(b'/');
                prev_slash = true;
            }
        } else {
            out.push(byte);
            prev_slash = false;
        }
    }
    let len = out.len();
    if len > 1
        && out.last() == Some(&b'/')
        && !(len == 3 && out.get(1) == Some(&b':'))
        && out.get(len.saturating_sub(2)) != Some(&b'/')
    {
        out.pop();
    }
    out.into()
}

fn case_insensitive_host_paths(model: &ProjectModel, dir: DirId) -> bool {
    definition(model, dir, b"CMAKE_HOST_SYSTEM_NAME").map_or_else(
        || {
            definition(model, dir, b"CMAKE_HOST_WIN32").is_some_and(|value| truth::is_on(value))
                || definition(model, dir, b"CMAKE_HOST_APPLE")
                    .is_some_and(|value| truth::is_on(value))
                || (definition(model, dir, b"CMAKE_HOST_WIN32").is_none()
                    && definition(model, dir, b"CMAKE_HOST_APPLE").is_none()
                    && cfg!(any(windows, target_os = "macos")))
        },
        |value| value.eq_ignore_ascii_case(b"Windows") || value.eq_ignore_ascii_case(b"Darwin"),
    )
}

fn is_in_project_tree(
    path: &[u8],
    root_src: &[u8],
    root_bin: &[u8],
    case_insensitive: bool,
) -> bool {
    let matches_root = |root: &[u8]| {
        if root.is_empty() {
            return false;
        }
        paths_equal(path, root, case_insensitive) || is_subdirectory(path, root, case_insensitive)
    };
    matches_root(root_src) || matches_root(root_bin)
}

fn paths_equal(left: &[u8], right: &[u8], case_insensitive: bool) -> bool {
    if case_insensitive {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn is_subdirectory(subdir: &[u8], dir: &[u8], case_insensitive: bool) -> bool {
    if dir.is_empty() || subdir.len() <= dir.len() {
        return false;
    }
    let is_root = dir.last() == Some(&b'/');
    let slash_pos = if is_root { dir.len() - 1 } else { dir.len() };
    if subdir.get(slash_pos) != Some(&b'/') {
        return false;
    }
    subdir
        .get(..dir.len())
        .is_some_and(|prefix| paths_equal(prefix, dir, case_insensitive))
}

#[cfg(test)]
mod tests {
    use wefti_genex::EvalContext;
    use wefti_model::{BT, DirId, ProjectModel, Target, TargetKind, TargetOrigin, UsageField};

    use super::{UsageResolver, normalize_include_separators};

    #[test]
    fn normalize_include_separators_collapses_slashes_and_preserves_dotdot_and_unc() {
        assert_eq!(
            normalize_include_separators(b"/src/hal/carotene/hal/..//include/"),
            "/src/hal/carotene/hal/../include"
        );
        assert_eq!(
            normalize_include_separators(b"C:\\foo\\\\bar\\..\\baz\\"),
            "C:/foo/bar/../baz"
        );
        assert_eq!(
            normalize_include_separators(b"//server\\share//inc/"),
            "//server/share/inc"
        );
        assert_eq!(normalize_include_separators(b"///root//inc"), "/root/inc");
        assert_eq!(normalize_include_separators(b"/"), "/");
        assert_eq!(normalize_include_separators(b"C:\\"), "C:/");
    }

    #[test]
    fn collect_includes_normalizes_separators_before_dedup_and_system_check()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        let mut target = Target::new(
            "opencv_core".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        target.usage.push(
            UsageField::IncludeDirectories,
            BT::new(
                "/src/hal/carotene/hal/..//include".into(),
                Default::default(),
            ),
        );
        target.usage.push(
            UsageField::IncludeDirectories,
            BT::new(
                "/src/hal/carotene/hal/../include/".into(),
                Default::default(),
            ),
        );
        target.props.set(
            "SYSTEM_INCLUDE_DIRECTORIES".into(),
            "/src/hal/carotene/hal/../include".into(),
        );
        let id = model.add_target(target)?;
        let mut resolver = UsageResolver::new(&model);
        let includes = resolver.collect_includes(id, &EvalContext::default())?;
        assert_eq!(includes.len(), 1);
        assert_eq!(includes[0].path.value, "/src/hal/carotene/hal/../include");
        assert!(includes[0].system);
        Ok(())
    }

    #[test]
    fn project_before_partitions_in_project_includes_at_directory_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/build".into());
        model.dir_mut(DirId::ROOT).vars.insert(
            "CMAKE_INCLUDE_DIRECTORIES_PROJECT_BEFORE".into(),
            "ON".into(),
        );
        let mut target = Target::new(
            "app".into(),
            TargetKind::StaticLibrary,
            TargetOrigin::Normal,
            DirId::ROOT,
            Default::default(),
            Default::default(),
        );
        for inc in [
            "/src-external",
            "/opt/ext/include",
            "/src/include",
            "/build/generated",
            "/src",
        ] {
            target.usage.push(
                UsageField::IncludeDirectories,
                BT::new(inc.into(), Default::default()),
            );
        }
        let id = model.add_target(target)?;
        let mut resolver = UsageResolver::new(&model);
        let paths: Vec<String> = resolver
            .collect_includes(id, &EvalContext::default())?
            .into_iter()
            .map(|inc| inc.path.value.to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "/src/include",
                "/build/generated",
                "/src",
                "/src-external",
                "/opt/ext/include",
            ]
        );
        Ok(())
    }
}

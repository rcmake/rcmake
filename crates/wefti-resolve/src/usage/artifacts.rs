use std::collections::{HashMap, HashSet};

use indexmap::IndexSet;
use wefti_base::{BString, list, path_lex::Lexical, truth};
use wefti_diag::{PolicyId, PolicyStatus};
use wefti_genex::{ArtifactKind, ArtifactPart, ConfigId, EvalContext, GenexError};
use wefti_model::{BT, DirId, FileSetKind, ProjectModel, Target, TargetId, TargetKind, UsageField};

use super::{UsageResolver, handle, on};
use crate::{
    ArtifactSet, ResolveError,
    ide::{BundleKind, IdeFlavor, OutputNaming},
    lower,
    lower::definition,
    sources::absolute_path,
    sources::{external_object, properties},
};

/// The object lists that [`UsageResolver::target_objects`] computed during
/// one build of the object index (`SourcePaths::index_objects`).
///
/// The memo keeps and gives only the lists of static targets (see
/// [`ObjectsMemo::is_static`]). The computation of such a list evaluates no
/// generator expression, so its result does not depend on the property
/// chains of the evaluation that asks for it, and a second evaluation gives
/// the same result. The object index does not change during its build, so
/// the list of a static target and a configuration is then fixed.
#[derive(Debug)]
pub(crate) struct ObjectsMemo {
    pub(super) objects: HashMap<(TargetId, ConfigId), BString>,
    /// Whether the dependencies of a target add no generator expression to
    /// its `SOURCES` walk: no target has `INTERFACE_SOURCES` or a file set,
    /// and no link item of any target contains a generator expression.
    plain_dependencies: bool,
    /// Whether a target sets a link injection property, which a link walk
    /// evaluates.
    injections: bool,
    /// The directories with a source whose `OBJECT_NAME` contains a generator
    /// expression.
    object_name_expressions: HashSet<DirId>,
    /// The number of lists that came from the memo.
    #[cfg(test)]
    pub(crate) hits: usize,
}

impl ObjectsMemo {
    pub(super) fn new(model: &ProjectModel) -> Self {
        let has_expression = |text: &[u8]| text.windows(2).any(|pair| pair == b"$<");
        let mut plain_dependencies = true;
        let mut injections = false;
        for (_, target) in model.targets() {
            let interface_sources = !target
                .usage
                .entries(UsageField::InterfaceSources)
                .is_empty()
                || target.props.get(b"INTERFACE_SOURCES").is_some()
                || target.props.tracked_entries(b"INTERFACE_SOURCES").is_some()
                || !target.file_sets.is_empty();
            let link_expressions = [
                &target.usage.link_libraries,
                &target.usage.interface_link_libraries,
            ]
            .into_iter()
            .flatten()
            .flatten()
            .any(|item| has_expression(&item.text.value));
            plain_dependencies &= !interface_sources && !link_expressions;
            injections |= target.props.get(super::link::DIRECT).is_some()
                || target.props.get(super::link::EXCLUDE).is_some();
        }
        let object_name_expressions = model
            .dirs()
            .filter(|(_, dir)| {
                dir.source_props.values().any(|props| {
                    props
                        .get(b"OBJECT_NAME")
                        .is_some_and(|value| has_expression(value))
                })
            })
            .map(|(id, _)| id)
            .collect();
        Self {
            objects: HashMap::new(),
            plain_dependencies,
            injections,
            object_name_expressions,
            #[cfg(test)]
            hits: 0,
        }
    }

    /// Return whether the object list of `target` comes from a computation
    /// that evaluates no generator expression: its sources, its object names,
    /// its file sets, and its link walk have none.
    ///
    /// Without link items, the `SOURCES` walk of the target visits no
    /// dependency. With link items, the walk visits the dependencies, so they
    /// must also be plain.
    pub(super) fn is_static(&self, target: &Target) -> bool {
        let has_expression = |text: &[u8]| text.windows(2).any(|pair| pair == b"$<");
        !self.injections
            && target.file_sets.is_empty()
            && !self.object_name_expressions.contains(&target.dir)
            && !target
                .sources
                .iter()
                .any(|entry| has_expression(&entry.value))
            && (self.plain_dependencies
                || target
                    .usage
                    .link_libraries
                    .as_ref()
                    .is_none_or(|items| items.is_empty()))
    }

    fn get(&mut self, key: &(TargetId, ConfigId)) -> Option<BString> {
        let found = self.objects.get(key).cloned();
        #[cfg(test)]
        if found.is_some() {
            self.hits += 1;
        }
        found
    }
}

struct Artifact {
    path: BString,
    output_dir: BString,
    prefix: BString,
    base: BString,
    suffix: BString,
}

impl Artifact {
    fn from_path(path: BString, prefix: &[u8], suffix: &[u8]) -> Self {
        let name = Lexical::new(&path).filename();
        let prefix = if name.starts_with(prefix) {
            prefix
        } else {
            b""
        };
        let base = name.strip_prefix(prefix).unwrap_or(name);
        let suffix = if base.ends_with(suffix) { suffix } else { b"" };
        let base = base.strip_suffix(suffix).unwrap_or(base);
        Self {
            prefix: prefix.into(),
            base: base.into(),
            suffix: suffix.into(),
            output_dir: Lexical::new(&path).parent().into(),
            path,
        }
    }

    fn part(self, part: ArtifactPart) -> BString {
        match part {
            ArtifactPart::Full => self.path,
            ArtifactPart::Dir => Lexical::new(&self.path).parent().into(),
            ArtifactPart::Name => Lexical::new(&self.path).filename().into(),
            ArtifactPart::Prefix => self.prefix,
            ArtifactPart::BaseName => self.base,
            ArtifactPart::Suffix => self.suffix,
        }
    }
}

impl UsageResolver<'_> {
    /// Compute an artifact path or name part for a target and configuration.
    #[must_use]
    pub fn artifact(
        &self,
        id: TargetId,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Option<BString> {
        self.checked_artifact(id, kind, part, config).ok().flatten()
    }

    pub(super) fn checked_artifact(
        &self,
        id: TargetId,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Result<Option<BString>, ResolveError> {
        Ok(self
            .output_artifact(id, kind, part, config)?
            .map(|artifact| artifact.part(part)))
    }

    pub(super) fn expression_artifact(
        &self,
        id: TargetId,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Result<Option<BString>, ResolveError> {
        let Some(mut artifact) = self.output_artifact(id, kind, part, config)? else {
            return Ok(None);
        };
        if matches!(
            kind,
            ArtifactKind::File | ArtifactKind::LinkerFile | ArtifactKind::LinkerLibraryFile
        ) && Lexical::new(&artifact.path)
            .filename()
            .ends_with(b".xcframework")
            && let Some(paths) = self.source_paths()
            && let Some(target) = self
                .model
                .target(id)
                .filter(|target| target.is_imported() && lower::is_darwin(self.model, target.dir))
        {
            let root = Lexical::new(&artifact.path).normalize();
            let origin = BT::new(root.clone(), target.backtrace.clone());
            let slice = paths
                .xcframeworks
                .select(self.model, paths, target, &root, &origin)?;
            artifact = Artifact::from_path(slice.library, &artifact.prefix, &artifact.suffix);
        }
        Ok(Some(artifact.part(part)))
    }

    fn output_artifact(
        &self,
        id: TargetId,
        kind: ArtifactKind,
        part: ArtifactPart,
        config: &ConfigId,
    ) -> Result<Option<Artifact>, ResolveError> {
        use ArtifactKind::*;
        use TargetKind::*;
        let Some(target) = self.model.target(id) else {
            return Ok(None);
        };
        let variable = |name: &[u8]| definition(self.model, target.dir, name).cloned();
        let mut system = variable(b"CMAKE_SYSTEM_NAME").unwrap_or_default();
        if matches!(system.as_slice(), b"" | b"Darwin")
            && let Some(sdk) = variable(b"CMAKE_OSX_SYSROOT")
        {
            let sdk = Lexical::new(&sdk).filename().to_ascii_lowercase();
            for (prefix, platform) in [
                (b"iphone".as_slice(), b"iOS".as_slice()),
                (b"appletv", b"tvOS"),
                (b"watch", b"watchOS"),
                (b"xros", b"visionOS"),
                (b"xrsimulator", b"visionOS"),
            ] {
                if sdk.starts_with(prefix) {
                    system = platform.into();
                    break;
                }
            }
        }
        let platform = ArtifactPlatform::new(
            &system,
            self.ide,
            lower::apple::variant(self.model, target.dir),
        );
        let ArtifactPlatform {
            apple,
            windows,
            visual_studio,
            ..
        } = platform;
        let apple_import = apple
            && target.kind == SharedLibrary
            && on(target, b"ENABLE_EXPORTS")
            && (target.is_imported()
                || definition(self.model, target.dir, b"CMAKE_TAPI")
                    .is_some_and(|value| !value.is_empty() && !value.ends_with(b"-NOTFOUND")))
            && !target
                .props
                .get(b"XCODE_ATTRIBUTE_GENERATE_TEXT_BASED_STUBS")
                .is_some_and(|value| value.eq_ignore_ascii_case(b"NO"));
        let windows_has_import_lib = !windows
            || target.is_imported()
            || target
                .props
                .get(b"IMPORT_SUFFIX")
                .or_else(|| definition(self.model, target.dir, b"CMAKE_IMPORT_LIBRARY_SUFFIX"))
                .is_none_or(|suffix| !suffix.is_empty());
        let import = matches!(kind, ImportFile | LinkerImportFile | SonameImportFile)
            || (kind == LinkerFile
                && ((windows
                    && windows_has_import_lib
                    && matches!(target.kind, SharedLibrary | Executable))
                    || apple_import));
        if apple && import && !apple_import {
            return Ok(None);
        }
        if windows && import && !windows_has_import_lib {
            return Ok(None);
        }
        if windows && import && target.kind == Executable && !on(target, b"ENABLE_EXPORTS") {
            return Ok(None);
        }
        let Some(kind_defaults) = artifact_defaults(target, import, apple, windows, visual_studio)
        else {
            return Ok(None);
        };
        if matches!(kind, LinkerFile | LinkerLibraryFile | LinkerImportFile)
            && (target.kind == ModuleLibrary
                || (target.kind == Executable && !on(target, b"ENABLE_EXPORTS")))
        {
            return Ok(None);
        }
        if matches!(kind, SonameFile | SonameImportFile) && target.kind != SharedLibrary {
            return Ok(None);
        }
        let (category, stem, prefix, suffix) = kind_defaults;
        let prefix_prop = if import {
            b"IMPORT_PREFIX".as_slice()
        } else {
            b"PREFIX"
        };
        let suffix_prop = if import {
            b"IMPORT_SUFFIX".as_slice()
        } else {
            b"SUFFIX"
        };
        let prefix = target
            .props
            .get(prefix_prop)
            .cloned()
            .or_else(|| variable(format!("CMAKE_{stem}_PREFIX").as_bytes()))
            .unwrap_or_else(|| prefix.into());
        let suffix = target
            .props
            .get(suffix_prop)
            .cloned()
            .or_else(|| variable(format!("CMAKE_{stem}_SUFFIX").as_bytes()))
            .unwrap_or_else(|| suffix.into());
        if target.is_imported() && part != ArtifactPart::BaseName {
            if matches!(part, ArtifactPart::Prefix | ArtifactPart::Suffix) {
                return Ok(Some(Artifact {
                    prefix,
                    suffix,
                    base: target.name.clone(),
                    path: BString::default(),
                    output_dir: BString::default(),
                }));
            }
            let artifact =
                imported_artifact(target, kind, config, import, prefix.clone(), suffix.clone());
            // A stub library in IMPORTED_IMPLIB can replace IMPORTED_LOCATION for linking
            // on platforms without DLLs.
            let stub = artifact.is_none()
                && !import
                && kind == LinkerFile
                && (target.kind == SharedLibrary
                    || (target.kind == Executable && on(target, b"ENABLE_EXPORTS")));
            if stub {
                return Ok(imported_artifact(
                    target, kind, config, true, prefix, suffix,
                ));
            }
            return Ok(artifact);
        }

        self.local_artifact(
            id,
            (kind, part),
            config,
            target,
            platform,
            ArtifactNaming {
                import,
                category,
                prefix,
                suffix,
            },
        )
    }

    fn local_artifact(
        &self,
        id: TargetId,
        (kind, part): (ArtifactKind, ArtifactPart),
        config: &ConfigId,
        target: &Target,
        platform: ArtifactPlatform,
        naming: ArtifactNaming,
    ) -> Result<Option<Artifact>, ResolveError> {
        use ArtifactKind::*;
        use TargetKind::*;
        let ArtifactPlatform {
            apple,
            windows,
            desktop_apple,
            ..
        } = platform;
        let ArtifactNaming {
            import,
            category,
            prefix,
            suffix,
        } = naming;
        let config_upper = BString::from(config.0.to_ascii_uppercase());
        let bundle = kind == BundleDir || kind == BundleContentDir;
        let layout = if apple {
            crate::ide::bundle_kind(target)
        } else {
            BundleKind::None
        };
        let app = matches!(layout, BundleKind::App { .. });
        let framework = matches!(layout, BundleKind::Framework { .. });
        let module_bundle = matches!(layout, BundleKind::Bundle { .. });
        if (bundle && !(app || framework || module_bundle))
            || (kind == PdbFile
                && (!windows || !matches!(target.kind, Executable | SharedLibrary | ModuleLibrary)))
            || (kind == SonameFile && (windows || on(target, b"NO_SONAME")))
        {
            return Ok(None);
        }
        if kind == PdbFile {
            let dir = if matches!(part, ArtifactPart::Dir | ArtifactPart::Full) {
                if target.props.get(b"PDB_OUTPUT_DIRECTORY").is_some()
                    || target
                        .props
                        .get(format!("PDB_OUTPUT_DIRECTORY_{config_upper}").as_bytes())
                        .is_some()
                {
                    self.artifact_output_directory(id, config, target, "PDB", &config_upper)?
                } else {
                    self.artifact_output_directory(id, config, target, category, &config_upper)?
                }
            } else {
                BString::default()
            };
            let base = if matches!(
                part,
                ArtifactPart::Full | ArtifactPart::Name | ArtifactPart::BaseName
            ) {
                let cmp0202_new =
                    target.policies.policies.get(PolicyId::new(202)) == PolicyStatus::New;
                let postfix = target
                    .props
                    .get(format!("{config_upper}_POSTFIX").as_bytes())
                    .filter(|_| !app);
                let pdb_out = self.pdb_output_name(
                    id,
                    config,
                    target,
                    category,
                    &config_upper,
                    cmp0202_new,
                    postfix,
                )?;
                if cmp0202_new {
                    append_postfix(pdb_out, postfix)
                } else {
                    pdb_out
                }
            } else {
                BString::default()
            };
            let file = [prefix.as_slice(), &base, b".pdb"].concat();
            let path = if dir.is_empty() {
                file.into()
            } else {
                lower::join(&dir, &file)
            };
            return Ok(Some(Artifact {
                output_dir: dir,
                path,
                prefix,
                base,
                suffix: ".pdb".into(),
            }));
        }
        let nested = app || framework || module_bundle;
        let category = if framework && target.kind == TargetKind::SharedLibrary {
            "LIBRARY"
        } else {
            category
        };
        let dir = if matches!(part, ArtifactPart::Dir | ArtifactPart::Full) {
            self.artifact_output_directory(id, config, target, category, &config_upper)?
        } else {
            BString::default()
        };
        let read_name = matches!(
            part,
            ArtifactPart::Full | ArtifactPart::Name | ArtifactPart::BaseName
        ) || (part == ArtifactPart::Dir && nested);
        let name = if read_name {
            self.artifact_property(
                id,
                config,
                "OUTPUT_NAME",
                &lower::output_name_keys(category, config_upper.as_slice())
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )?
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| target.name.clone())
        } else {
            target.name.clone()
        };
        let postfix = target
            .props
            .get(format!("{config_upper}_POSTFIX").as_bytes())
            .filter(|_| !app);
        let base: BString = if let Some(postfix) = postfix {
            [name.as_slice(), postfix.as_slice()].concat().into()
        } else {
            name
        };
        let (prefix, suffix) = if framework || module_bundle {
            (
                BString::default(),
                BString::from(if framework && import { ".tbd" } else { "" }),
            )
        } else {
            (prefix, suffix)
        };
        let version = target.props.get(b"VERSION");
        let soversion = target.props.get(b"SOVERSION");
        let version = if target.kind == SharedLibrary
            && !framework
            && !module_bundle
            && !windows
            && !on(target, b"NO_SONAME")
        {
            match kind {
                File | ImportFile => version.or(soversion),
                SonameFile | SonameImportFile => soversion.or(version),
                _ => None,
            }
        } else {
            None
        };
        let p = prefix.as_slice();
        let n = base.as_slice();
        let s = suffix.as_slice();
        let exe_version = (target.kind == Executable && kind == File && !app && !windows)
            .then_some(version.or_else(|| target.props.get(b"VERSION")))
            .flatten()
            .filter(|version| !version.is_empty());
        let dll_soversion = (windows && !import && kind == File)
            .then(|| lower::artifacts::dll_soversion(self.model, target))
            .flatten();
        let file = match version {
            _ if let Some(version) = exe_version => [p, n, s, b"-", version.as_slice()].concat(),
            _ if let Some(soversion) = dll_soversion => [p, n, b"-", soversion, s].concat(),
            Some(version) if apple => [p, n, b".", version.as_slice(), s].concat(),
            Some(version) => [p, n, s, b".", version.as_slice()].concat(),
            None => [p, n, s].concat(),
        };
        let subdir = layout.extension().map_or_else(Vec::new, |extension| {
            [n, b".", extension.as_slice()].concat()
        });
        let mut path = Lexical::new(&dir).append(&subdir);
        if kind == BundleDir {
            return Ok(Some(Artifact::from_path(path, b"", b"")));
        }
        if (app || module_bundle) && desktop_apple {
            path = Lexical::new(&path).append(b"Contents");
        }
        if kind == BundleContentDir {
            return Ok(Some(Artifact::from_path(path, b"", b"")));
        }
        if (app || module_bundle) && desktop_apple {
            path = Lexical::new(&path).append(b"MacOS");
        } else if desktop_apple
            && !matches!(kind, LinkerFile | LinkerLibraryFile | LinkerImportFile)
            && let BundleKind::Framework { version, .. } = layout
        {
            path = Lexical::new(&Lexical::new(&path).append(b"Versions")).append(&version);
        }
        path = Lexical::new(&path).append(&file);
        Ok(Some(Artifact {
            output_dir: dir,
            path,
            prefix,
            base,
            suffix,
        }))
    }

    fn artifact_output_directory(
        &self,
        id: TargetId,
        config: &ConfigId,
        target: &Target,
        category: &str,
        config_upper: &BString,
    ) -> Result<BString, ResolveError> {
        let binary = lower::artifacts::model_path(&self.model.dir(target.dir).binary_dir);
        let config_dir = format!("{category}_OUTPUT_DIRECTORY_{config_upper}");
        let general_dir = format!("{category}_OUTPUT_DIRECTORY");
        let configured = !config.0.is_empty() && target.props.get(config_dir.as_bytes()).is_some();
        let general = target.props.get(general_dir.as_bytes());
        let mut dir = self
            .artifact_property(id, config, "OUTPUT_DIRECTORY", &[config_dir, general_dir])?
            .or_else(|| {
                matches!(category, "LIBRARY" | "ARCHIVE" | "RUNTIME")
                    .then(|| lower::artifacts::legacy_output_path(self.model, target).cloned())
                    .flatten()
            })
            .map_or_else(
                || self.model.dir(target.dir).binary_dir.clone(),
                |path| binary.append(&path),
            );
        if (self.ide.is_some()
            || self
                .model
                .generator
                .is_some_and(|generator| generator.multi_config()))
            && !config.0.is_empty()
            && !configured
            && !general.is_some_and(|value| value.windows(2).any(|part| part == b"$<"))
        {
            dir = Lexical::new(&dir)
                .append(&lower::artifacts::artifact_config_dir(self.model, config));
        }
        let normalized = lower::artifacts::model_path(&dir).normalize();
        Ok(lower::without_trailing_slashes(&normalized).into())
    }

    pub(crate) fn ide_artifacts(
        &self,
        id: TargetId,
        config: &ConfigId,
    ) -> Result<(ArtifactSet, OutputNaming), ResolveError> {
        use ArtifactKind::*;
        let artifact = |kind| self.output_artifact(id, kind, ArtifactPart::Full, config);
        let main = artifact(File)?;
        let target = self.model.target(id);
        let naming = main
            .as_ref()
            .map_or_else(OutputNaming::default, |file| OutputNaming {
                dir: file.output_dir.clone(),
                prefix: file.prefix.clone(),
                base_name: file.base.clone(),
                suffix: file.suffix.clone(),
                version: target
                    .and_then(|target| target.props.get(b"VERSION"))
                    .cloned(),
                soversion: target
                    .and_then(|target| target.props.get(b"SOVERSION"))
                    .cloned(),
            });
        let path = |kind| Ok::<_, ResolveError>(artifact(kind)?.map(|file| file.path));
        let artifacts = ArtifactSet {
            file: main.map(|file| file.path),
            linker_file: if target.is_some_and(|target| {
                !target.is_imported()
                    && target.kind == TargetKind::SharedLibrary
                    && self.ide != Some(IdeFlavor::VisualStudio)
                    && lower::is_darwin(self.model, target.dir)
            }) {
                path(LinkerLibraryFile)?
            } else {
                path(LinkerFile)?
            },
            soname_file: path(SonameFile)?,
            import_file: path(ImportFile)?,
            pdb_file: path(PdbFile)?,
            object_dir: target
                .filter(|target| {
                    target.kind.is_library()
                        || target.kind == TargetKind::Executable
                        || (self.ide == Some(IdeFlavor::VisualStudio)
                            && target.kind == TargetKind::Utility
                            && lower::short_object_paths(self.model))
                })
                .and_then(|_| self.object_directory(id, config))
                .map(|path| lower::build_relative(self.model, &path)),
        };
        Ok((artifacts, naming))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "PDB output name resolution checks policy, config, category, and postfix."
    )]
    fn pdb_output_name(
        &self,
        id: TargetId,
        config: &ConfigId,
        target: &Target,
        category: &str,
        config_upper: &BString,
        cmp0202_new: bool,
        postfix: Option<&BString>,
    ) -> Result<BString, ResolveError> {
        let frame = (id, config.clone(), BString::from("PDB_NAME"), "PDB_NAME");
        if self.artifact_cycle(&frame, target)? {
            return Ok(BString::default());
        }
        if self.artifact_properties.len() >= super::MAX_WALK_DEPTH {
            return Err(GenexError::TooDeep.into());
        }
        let mut resolver = self.fork_for_artifacts();
        resolver.artifact_properties.push(frame.clone());
        let name = resolver.pdb_output_name_in(
            id,
            config,
            target,
            category,
            config_upper,
            (cmp0202_new, postfix),
        )?;
        self.finish_artifact(&frame, &name);
        Ok(name)
    }

    /// Compute the PDB output name in the session `self` that has the
    /// `PDB_NAME` lookup of [`Self::pdb_output_name`] in progress.
    fn pdb_output_name_in(
        &mut self,
        id: TargetId,
        config: &ConfigId,
        target: &Target,
        category: &str,
        config_upper: &BString,
        (cmp0202_new, postfix): (bool, Option<&BString>),
    ) -> Result<BString, ResolveError> {
        let pdb_names = if config_upper.is_empty() {
            vec!["PDB_NAME".to_owned()]
        } else {
            vec![format!("PDB_NAME_{config_upper}"), "PDB_NAME".to_owned()]
        };
        let raw_pdb = pdb_names
            .iter()
            .find_map(|name| target.props.get(name.as_bytes()).map(|value| (name, value)));
        if let Some((name, value)) = raw_pdb
            && !value.is_empty()
        {
            if !value.windows(2).any(|window| window == b"$<") {
                return Ok(value.clone());
            }
            let ctx = EvalContext {
                head: Some(handle(id)),
                config: config.clone(),
                ..Default::default()
            };
            let entry = BT::new(value.clone(), target.backtrace.clone());
            let (evaluated, _) =
                self.eval_entry(id, target.dir, name.as_bytes(), &entry, &ctx, false)?;
            return Ok(evaluated);
        }
        let output_name = self
            .artifact_property(
                id,
                config,
                "OUTPUT_NAME",
                &lower::output_name_keys(category, config_upper.as_slice())
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            )?
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| target.name.clone());
        if cmp0202_new {
            Ok(output_name)
        } else {
            Ok(append_postfix(output_name, postfix))
        }
    }

    pub(super) fn pdb_base_name_without_postfix(
        &self,
        id: TargetId,
        config: &ConfigId,
    ) -> Result<Option<BString>, ResolveError> {
        let Some(target) = self.model.target(id) else {
            return Ok(None);
        };
        if !matches!(
            target.kind,
            TargetKind::Executable | TargetKind::SharedLibrary | TargetKind::ModuleLibrary
        ) {
            return Ok(None);
        }
        let config_upper = BString::from(config.0.to_ascii_uppercase());
        let category = if target.kind == TargetKind::ModuleLibrary {
            "LIBRARY"
        } else {
            "RUNTIME"
        };
        let cmp0202_new = target.policies.policies.get(PolicyId::new(202)) == PolicyStatus::New;
        let postfix = target
            .props
            .get(format!("{config_upper}_POSTFIX").as_bytes());
        let output = self.pdb_output_name(
            id,
            config,
            target,
            category,
            &config_upper,
            cmp0202_new,
            postfix,
        )?;
        Ok(Some(output))
    }

    fn artifact_property(
        &self,
        id: TargetId,
        config: &ConfigId,
        class: &'static str,
        names: &[String],
    ) -> Result<Option<BString>, ResolveError> {
        let target = self.target(id)?;
        let Some((name, value)) = names
            .iter()
            .find_map(|name| target.props.get(name.as_bytes()).map(|value| (name, value)))
        else {
            return Ok(None);
        };
        if !value.windows(2).any(|window| window == b"$<") {
            return Ok(Some(value.clone()));
        }
        let frame = (id, config.clone(), BString::from(name.as_str()), class);
        if self.artifact_cycle(&frame, target)? {
            return Ok(Some(BString::default()));
        }
        if self.artifact_properties.len() >= super::MAX_WALK_DEPTH {
            return Err(GenexError::TooDeep.into());
        }
        let ctx = EvalContext {
            head: Some(handle(id)),
            config: config.clone(),
            ..Default::default()
        };
        let entry = BT::new(value.clone(), target.backtrace.clone());
        let mut resolver = self.fork_for_artifacts();
        resolver.artifact_properties.push(frame.clone());
        let (value, _) =
            resolver.eval_entry(id, target.dir, name.as_bytes(), &entry, &ctx, false)?;
        self.finish_artifact(&frame, &value);
        Ok(Some(value))
    }

    /// Finish the artifact property lookup `frame` with `value`.
    ///
    /// CMake stores the finished value over the empty name of the lookup in
    /// progress (`cmGeneratorTarget::GetPDBOutputName` and `GetOutputName`).
    /// A nonempty value thus ends the cycle state of the lookup: later lookups
    /// get the value and report nothing. An empty value stays poisoned, so a
    /// later lookup reports the cycle, as CMake does.
    fn finish_artifact(&self, frame: &super::ArtifactFrame, value: &[u8]) {
        if value.is_empty() {
            return;
        }
        if let Some(cycles) = &self.artifact_cycles {
            let (id, config, _, class) = frame;
            cycles
                .borrow_mut()
                .poisoned
                .shift_remove(&(*id, config.clone(), *class));
        }
    }

    /// Check the artifact property lookup `frame` against the lookups in progress.
    ///
    /// Return `Ok(false)` when the lookup can go on. A session that does not record cycles
    /// returns a cycle as an error. A recording session marks the lookups in progress for
    /// the same target and configuration, from the repeated one to the newest, as poisoned
    /// (CMake stores an empty name for them), records the error once, and returns
    /// `Ok(true)`: the caller then continues with an empty name, as CMake does.
    fn artifact_cycle(
        &self,
        frame: &super::ArtifactFrame,
        target: &Target,
    ) -> Result<bool, ResolveError> {
        let (id, config, name, class) = frame;
        let repeated =
            self.artifact_properties
                .iter()
                .position(|(frame_id, frame_config, frame_name, _)| {
                    frame_id == id && frame_config == config && frame_name == name
                });
        let Some(cycles) = &self.artifact_cycles else {
            return match repeated {
                Some(_) => Err(GenexError::ArtifactCycle {
                    target: target.name.clone(),
                    property: class,
                }
                .into()),
                None => Ok(false),
            };
        };
        let key = (*id, config.clone(), *class);
        let mut cycles = cycles.borrow_mut();
        if repeated.is_none() && !cycles.poisoned.contains(&key) {
            return Ok(false);
        }
        if let Some(repeated) = repeated {
            for (frame_id, frame_config, _, frame_class) in
                self.artifact_properties.iter().skip(repeated)
            {
                if frame_id == id && frame_config == config {
                    cycles
                        .poisoned
                        .insert((*frame_id, frame_config.clone(), *frame_class));
                }
            }
        }
        if cycles.reported.insert(key.clone()) {
            let error = GenexError::ArtifactCycle {
                target: target.name.clone(),
                property: class,
            }
            .at(&target.backtrace, &self.model.dir(DirId::ROOT).source_dir);
            cycles.errors.push((key, error.into()));
        }
        Ok(true)
    }

    /// Compute the object directory used by the selected generator.
    #[must_use]
    pub fn object_directory(&self, id: TargetId, config: &ConfigId) -> Option<BString> {
        let target = self.model.target(id)?;
        if let Some(flavor) = self.ide {
            return Some(crate::ide::object_directory(
                self.model, target, config, flavor,
            ));
        }
        Some(absolute_path(
            &self.model.dir(DirId::ROOT).binary_dir,
            &lower::object_dir(self.model, target, config),
        ))
    }

    /// Compute the compiled object file list, with an optional source filter.
    #[must_use]
    pub fn target_objects(
        &self,
        id: TargetId,
        config: &ConfigId,
        sources: Option<&[u8]>,
    ) -> Option<BString> {
        let target = self.model.target(id)?;
        if !target.kind.compiles_objects() {
            return None;
        }
        if target.is_imported() {
            return imported_property(target, b"IMPORTED_OBJECTS", config).map(|(value, _)| value);
        }
        if let Some(value) = target
            .props
            .get(b"TARGET_OBJECTS")
            .filter(|_| sources.is_none())
        {
            return Some(value.clone());
        }
        // A full list of a static target can come from the memo and go into it.
        let memo = self.objects_memo.as_ref().filter(|memo| {
            sources.is_none() && self.source_reads.is_none() && memo.borrow().is_static(target)
        });
        let key = (id, config.clone());
        if let Some(found) = memo.and_then(|memo| memo.borrow_mut().get(&key)) {
            return Some(found);
        }
        // Keep the active property chain when TARGET_OBJECTS queries another target.
        let mut resolver = self.fork_for_artifacts();
        resolver.source_paths = self.source_paths;
        resolver.active.clone_from(&self.active);
        let objects = self.target_objects_with(&mut resolver, id, target, config, sources);
        if let Some(memo) = memo
            && resolver.cycle_count == 0
            && let Some(objects) = &objects
        {
            memo.borrow_mut().objects.insert(key, objects.clone());
        }
        objects
    }

    /// Compute the object file list of [`Self::target_objects`] with
    /// `resolver`, a fork of this session.
    fn target_objects_with(
        &self,
        resolver: &mut Self,
        id: TargetId,
        target: &Target,
        config: &ConfigId,
        sources: Option<&[u8]>,
    ) -> Option<BString> {
        let dir = self.model.dir(target.dir);
        let ctx = EvalContext {
            config: config.clone(),
            head: Some(handle(id)),
            ..Default::default()
        };
        let value = resolver.collect_property(id, b"SOURCES", &ctx).ok()?;
        let path = |entry: &[u8]| {
            self.source_paths
                .and_then(|paths| paths.find(dir, entry))
                .unwrap_or_else(|| absolute_path(&dir.source_dir, entry))
        };
        let source_filter = sources.map(|values| {
            list::split(values, list::Empty::Drop)
                .into_iter()
                .map(|source| path(&source))
                .collect::<IndexSet<_>>()
        });
        let binary_root = &self.model.dir(DirId::ROOT).binary_dir;
        let unity = self
            .source_paths
            .and_then(|paths| paths.unity.as_ref())
            .and_then(|plan| plan.get(&id));
        let mut file_set_sources = Vec::new();
        let mut file_set_headers = IndexSet::new();
        for (_, set, _) in resolver.source_file_sets(id, &ctx).ok()? {
            let owner = self.model.target(set.target)?;
            let dir = self.model.dir(owner.dir);
            for entry in resolver.file_set_target_sources(set, &ctx).ok()? {
                let source = self
                    .source_paths
                    .and_then(|paths| paths.find(dir, &entry.value))
                    .unwrap_or_else(|| absolute_path(&dir.source_dir, &entry.value));
                if set.kind == FileSetKind::Headers {
                    file_set_headers.insert(source);
                    continue;
                }
                file_set_sources.push((
                    source,
                    set.props
                        .get(b"LANGUAGE")
                        .is_some_and(|value| !value.is_empty()),
                ));
            }
        }
        let object_sources = unity
            .into_iter()
            .flat_map(|plan| plan.files.keys().rev())
            .map(|path| (path.clone(), true))
            .chain(
                value
                    .entries
                    .into_iter()
                    .map(|entry| (path(&entry.value), false))
                    .chain(file_set_sources),
            )
            .filter(|(source, _)| {
                source_filter
                    .as_ref()
                    .is_none_or(|filter| filter.contains(source))
            })
            .filter(|(source, explicit_language)| {
                unity
                    .and_then(|plan| plan.file_for_source(source, config))
                    .is_none()
                    && !external_object(dir, source)
                    && !file_set_headers.contains(source)
                    && !properties(dir, source)
                        .get(b"HEADER_FILE_ONLY")
                        .is_some_and(|value| truth::is_on(value))
                    && (*explicit_language
                        || lower::source_language(self.model, target, source).is_some())
            })
            .map(|(source, _)| source)
            .collect::<Vec<_>>();
        // Visual Studio gives sources with a shared object name a long name.
        let shared = if self.ide.is_some() {
            crate::ide::SharedObjectNames::new(
                object_sources.iter().map(|source| source.as_slice()),
            )
        } else {
            crate::ide::SharedObjectNames::default()
        };
        let mut files = object_sources
            .into_iter()
            .map(|source| {
                if let Some(flavor) = self.ide {
                    return crate::ide::unique_object_path(
                        self.model, target, config, &source, flavor, &shared,
                    );
                }
                let object = unity.and_then(|plan| plan.files.get(&source)).map_or_else(
                    || lower::object_path(self.model, target, config, &source),
                    |file| file.object_path(self.model, target, config, &source),
                );
                target_object_path(self.model, target, config, binary_root, &object)
            })
            .collect::<IndexSet<_>>();
        if sources.is_none() {
            files.extend(
                self.pch_objects
                    .get(&(id, config.clone()))
                    .into_iter()
                    .flatten()
                    .map(|object| {
                        target_object_path(self.model, target, config, binary_root, object)
                    }),
            );
        }
        Some(list::join(files))
    }
}

/// Return the absolute object path used by a generator expression.
pub(super) fn target_object_path(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    binary_root: &[u8],
    object: &[u8],
) -> BString {
    if model.generator == Some(wefti_model::GeneratorKind::Ninja) {
        let path = lower::file_api_object_path(model, target, config, object);
        lower::join(binary_root, &path)
    } else {
        absolute_path(binary_root, object)
    }
}

fn append_postfix(name: BString, postfix: Option<&BString>) -> BString {
    if let Some(postfix) = postfix {
        [name.as_slice(), postfix.as_slice()].concat().into()
    } else {
        name
    }
}

#[derive(Clone, Copy)]
struct ArtifactPlatform {
    visual_studio: bool,
    apple: bool,
    windows: bool,
    desktop_apple: bool,
}

impl ArtifactPlatform {
    fn new(system: &[u8], ide: Option<IdeFlavor>, variant: Option<lower::apple::Variant>) -> Self {
        let xcode = ide == Some(IdeFlavor::Xcode);
        let vs = ide == Some(IdeFlavor::VisualStudio);
        let apple = xcode
            || (!vs
                && (matches!(
                    system,
                    b"Darwin" | b"iOS" | b"tvOS" | b"watchOS" | b"visionOS"
                ) || (system.is_empty() && cfg!(target_os = "macos"))));
        let windows = vs || (!xcode && (system.starts_with(b"Windows") || system == b"CYGWIN"));
        let desktop_apple = variant == Some(lower::apple::Variant::Catalyst)
            || system == b"Darwin"
            || system.is_empty()
            || (xcode && !matches!(system, b"iOS" | b"tvOS" | b"watchOS" | b"visionOS"));
        Self {
            visual_studio: vs,
            apple,
            windows,
            desktop_apple,
        }
    }
}

struct ArtifactNaming {
    import: bool,
    category: &'static str,
    prefix: BString,
    suffix: BString,
}

fn artifact_defaults(
    target: &Target,
    import: bool,
    apple: bool,
    windows: bool,
    visual_studio: bool,
) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    use TargetKind::*;
    let (category, stem, prefix, suffix) = match (target.kind, import) {
        (StaticLibrary, false) if visual_studio => ("ARCHIVE", "STATIC_LIBRARY", "", ".lib"),
        (StaticLibrary, false) => ("ARCHIVE", "STATIC_LIBRARY", "lib", ".a"),
        (SharedLibrary, false) if windows => ("RUNTIME", "SHARED_LIBRARY", "", ".dll"),
        (SharedLibrary, false) if apple => ("LIBRARY", "SHARED_LIBRARY", "lib", ".dylib"),
        (SharedLibrary, false) => ("LIBRARY", "SHARED_LIBRARY", "lib", ".so"),
        (ModuleLibrary, false) if windows => ("LIBRARY", "SHARED_MODULE", "", ".dll"),
        (ModuleLibrary, false) => (
            "LIBRARY",
            "SHARED_MODULE",
            "lib",
            if windows { ".dll" } else { ".so" },
        ),
        (Executable, false) => (
            "RUNTIME",
            "EXECUTABLE",
            "",
            if windows { ".exe" } else { "" },
        ),
        (SharedLibrary | Executable, true) if windows || apple || target.is_imported() => {
            if apple && !target.is_imported() && !on(target, b"ENABLE_EXPORTS") {
                return None;
            }
            (
                "ARCHIVE",
                "IMPORT_LIBRARY",
                if apple { "lib" } else { "" },
                if apple { ".tbd" } else { ".lib" },
            )
        }
        (UnknownLibrary, false) if target.is_imported() => ("LIBRARY", "SHARED_LIBRARY", "", ""),
        _ => return None,
    };
    Some((category, stem, prefix, suffix))
}

fn imported_artifact(
    target: &Target,
    kind: ArtifactKind,
    config: &ConfigId,
    import: bool,
    prefix: BString,
    suffix: BString,
) -> Option<Artifact> {
    use ArtifactKind::*;
    if matches!(kind, PdbFile | BundleDir | BundleContentDir) {
        return None;
    }
    let property = if import {
        b"IMPORTED_IMPLIB".as_slice()
    } else {
        b"IMPORTED_LOCATION"
    };
    let (path, selected) = imported_property(target, property, config)?;
    let path = if matches!(kind, SonameFile | SonameImportFile) {
        let name = imported_for_config(target, b"IMPORTED_SONAME", &selected)
            .or_else(|| on(target, b"IMPORTED_NO_SONAME").then(|| path.clone()))?;
        let base = crate::ide::bundle_kind(target)
            .root(&path)
            .filter(|root| {
                name.strip_prefix(b"@rpath/")
                    .unwrap_or(&name)
                    .starts_with(Lexical::new(root).filename())
            })
            .map_or_else(
                || Lexical::new(&path).parent(),
                |root| Lexical::new(root).parent(),
            );
        Lexical::new(base).append(name.strip_prefix(b"@rpath/").unwrap_or(&name))
    } else {
        path
    };
    Some(Artifact {
        output_dir: Lexical::new(&path).parent().into(),
        path,
        prefix,
        suffix,
        base: target.name.clone(),
    })
}

pub(crate) fn imported_for_config(
    target: &Target,
    property: &[u8],
    config: &[u8],
) -> Option<BString> {
    if config.is_empty() {
        return target.props.get(property).cloned();
    }
    target
        .props
        .get(&[property, b"_", config].concat())
        .cloned()
}

/// Return the upper-case configuration of the import information of an
/// imported `target` for `config`: the configuration where
/// `IMPORTED_LOCATION`, else `IMPORTED_IMPLIB`, is found after
/// `MAP_IMPORTED_CONFIG_<CONFIG>` (`cmGeneratorTarget::ComputeImportInfo`).
/// An empty value means the properties without a configuration suffix.
#[must_use]
pub fn import_info_config(target: &Target, config: &ConfigId) -> Option<BString> {
    imported_property(target, b"IMPORTED_LOCATION", config)
        .or_else(|| imported_property(target, b"IMPORTED_IMPLIB", config))
        .map(|(_, selected)| selected)
}

pub(crate) fn imported_property(
    target: &Target,
    property: &[u8],
    config: &ConfigId,
) -> Option<(BString, BString)> {
    if advertised_imports(target) {
        let selected = selected_imported_config(target, config)?;
        let path = imported_for_config(target, property, &selected)
            .filter(|path| !path.is_empty())
            .or_else(|| {
                imported_for_config(target, property, b"").filter(|path| !path.is_empty())
            })?;
        return Some((path, selected));
    }
    let select = |config: BString| {
        imported_for_config(target, property, &config)
            .filter(|value| !value.is_empty())
            .map(|value| (value, config))
    };
    if let Some(mapped) = imported_config_map(target, config) {
        return imported_configs(mapped).into_iter().find_map(select);
    }
    select(imported_consumer_config(config))
        .or_else(|| select(BString::default()))
        .or_else(|| {
            let available = target.props.get(b"IMPORTED_CONFIGURATIONS")?;
            list::split(available, list::Empty::Drop)
                .into_iter()
                .map(|config| config.to_ascii_uppercase().into())
                .find_map(select)
        })
}

fn imported_consumer_config(config: &ConfigId) -> BString {
    if config.0.is_empty() {
        "NOCONFIG".into()
    } else {
        config.0.to_ascii_uppercase().into()
    }
}

pub(super) fn imported_config_map<'a>(
    target: &'a Target,
    config: &ConfigId,
) -> Option<&'a BString> {
    target.props.get(
        &[
            b"MAP_IMPORTED_CONFIG_",
            imported_consumer_config(config).as_slice(),
        ]
        .concat(),
    )
}

pub(super) fn imported_from_cps(target: &Target) -> bool {
    target.props.get(b"_WEFTI_CPS_SOURCE").is_some()
}

fn advertised_imports(target: &Target) -> bool {
    imported_from_cps(target)
        || target.policies.policies.get(PolicyId::new(200)) == PolicyStatus::New
}

fn imported_configs(value: &[u8]) -> Vec<BString> {
    if value.is_empty() {
        return vec![BString::default()];
    }
    list::split(value, list::Empty::Keep)
        .into_iter()
        .map(|config| config.to_ascii_uppercase().into())
        .collect()
}

pub(crate) fn selected_imported_config(target: &Target, config: &ConfigId) -> Option<BString> {
    if advertised_imports(target) {
        selected_imported_config_new(target, config)
    } else {
        selected_imported_config_old(target, config)
    }
}

fn imported_location_exists(target: &Target, config: &[u8]) -> bool {
    let base = match target.kind {
        TargetKind::InterfaceLibrary => b"IMPORTED_LIBNAME".as_slice(),
        TargetKind::ObjectLibrary => b"IMPORTED_OBJECTS".as_slice(),
        _ => b"IMPORTED_LOCATION".as_slice(),
    };
    let allow_imp = target.kind == TargetKind::SharedLibrary
        || (target.kind == TargetKind::Executable && on(target, b"ENABLE_EXPORTS"));
    imported_for_config(target, base, config).is_some_and(|path| !path.is_empty())
        || (allow_imp
            && imported_for_config(target, b"IMPORTED_IMPLIB", config)
                .is_some_and(|path| !path.is_empty()))
}

fn selected_imported_config_new(target: &Target, config: &ConfigId) -> Option<BString> {
    let consumer = imported_consumer_config(config);
    let mapping = imported_config_map(target, config).map(|value| imported_configs(value));
    let advertised = target
        .props
        .get(b"IMPORTED_CONFIGURATIONS")
        .map(|value| imported_configs(value));
    let interface = target.kind == TargetKind::InterfaceLibrary;
    let usable = |cfg: &[u8]| {
        interface || imported_location_exists(target, cfg) || imported_location_exists(target, b"")
    };
    match (mapping, advertised) {
        (Some(mapped), Some(advertised)) => mapped.into_iter().find(|cfg| advertised.contains(cfg)),
        (Some(mapped), None) => mapped.into_iter().find(|cfg| usable(cfg)),
        (None, Some(advertised)) if advertised.contains(&consumer) => Some(consumer),
        (None, Some(advertised)) => advertised.into_iter().next(),
        (None, None) => usable(&consumer).then_some(consumer),
    }
}

fn selected_imported_config_old(target: &Target, config: &ConfigId) -> Option<BString> {
    let consumer = imported_consumer_config(config);
    let mapping = imported_config_map(target, config).map(|value| imported_configs(value));
    let advertised = target
        .props
        .get(b"IMPORTED_CONFIGURATIONS")
        .map(|value| imported_configs(value))
        .unwrap_or_default();
    let interface = target.kind == TargetKind::InterfaceLibrary;
    if let Some(mapped) = mapping {
        return mapped
            .into_iter()
            .find(|cfg| imported_location_exists(target, cfg))
            .or_else(|| interface.then_some(consumer));
    }
    if imported_location_exists(target, &consumer) {
        return Some(consumer);
    }
    if imported_location_exists(target, b"") {
        return Some(BString::default());
    }
    advertised
        .iter()
        .find(|cfg| imported_location_exists(target, cfg))
        .cloned()
        .or_else(|| interface.then(|| advertised.into_iter().next_back().unwrap_or_default()))
}

pub(crate) fn warn_cmp0200(
    model: &wefti_model::ProjectModel,
    paths: &crate::sources::SourcePaths<'_>,
    target: &Target,
    config: &ConfigId,
) {
    if !target.is_imported() || imported_from_cps(target) {
        return;
    }
    let policy = PolicyId::new(200);
    if target.policies.policies.get(policy) != PolicyStatus::Warn
        || !model
            .definition(target.dir, b"CMAKE_POLICY_WARNING_CMP0200")
            .is_some_and(|value| truth::is_on(value))
    {
        return;
    }
    let old_cfg = selected_imported_config_old(target, config);
    let new_cfg = selected_imported_config_new(target, config);
    let label = |cfg: &BString| {
        if cfg.is_empty() {
            "(none)".to_owned()
        } else {
            cfg.to_string()
        }
    };
    let detail = match (&old_cfg, &new_cfg) {
        (None, Some(new_c)) => format!(
            "Configuration selection for imported target \"{}\" failed, but would select configuration \"{}\" under the NEW policy.",
            target.name,
            label(new_c)
        ),
        (Some(old_c), None) => format!(
            "Configuration selection for imported target \"{}\" selected configuration \"{}\", but would fail under the NEW policy.",
            target.name,
            label(old_c)
        ),
        (Some(old_c), Some(new_c)) if old_c != new_c => format!(
            "Configuration selection for imported target \"{}\" selected configuration \"{}\", but would select configuration \"{}\" under the NEW policy.",
            target.name,
            label(old_c),
            label(new_c)
        ),
        _ => return,
    };
    let body = format!("{}\n{detail}", policy.warning_text());
    paths.warn_once(
        model,
        wefti_diag::MessageKind::AuthorWarning,
        Some(policy),
        crate::cxx_modules::generation_location(model, target),
        body.into(),
    );
}

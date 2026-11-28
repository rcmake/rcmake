use rcmake_base::{BString, list, path_lex::Lexical, truth};
use rcmake_genex::{ConfigId, EvalContext};
use rcmake_host::{Host, ReadRange, WriteMode, path::to_native};
use rcmake_model::{ProjectModel, Target, TargetId, TargetKind};

use super::{build_relative, definition, join, shell::direct};
use crate::{ArtifactSet, CustomStep, ResolveError, ResolvedTarget, sources::TargetInputs};

/// Apple bundle form of a target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BundleKind {
    /// Not a bundle.
    #[default]
    None,
    /// `MACOSX_BUNDLE` executable (`.app`).
    App {
        /// `BUNDLE_EXTENSION` (default `app`).
        extension: BString,
    },
    /// `FRAMEWORK` library.
    Framework {
        /// `BUNDLE_EXTENSION` (default `framework`).
        extension: BString,
        /// `FRAMEWORK_VERSION` (default `A`).
        version: BString,
    },
    /// `BUNDLE` module or library.
    Bundle {
        /// `BUNDLE_EXTENSION` (default `bundle`).
        extension: BString,
    },
}

/// Return the Apple bundle layout specified by the target properties.
pub fn bundle_kind(target: &Target) -> BundleKind {
    let on = |key| {
        target
            .props
            .get(key)
            .is_some_and(|value| truth::is_on(value))
    };
    let value = |key, fallback: &str| {
        target
            .props
            .get(key)
            .cloned()
            .unwrap_or_else(|| fallback.into())
    };
    match target.kind {
        TargetKind::Executable if on(b"MACOSX_BUNDLE") => BundleKind::App {
            extension: value(b"BUNDLE_EXTENSION", "app"),
        },
        TargetKind::StaticLibrary | TargetKind::SharedLibrary if on(b"FRAMEWORK") => {
            BundleKind::Framework {
                extension: value(b"BUNDLE_EXTENSION", "framework"),
                version: target
                    .props
                    .get(b"FRAMEWORK_VERSION")
                    .or_else(|| target.props.get(b"VERSION"))
                    .cloned()
                    .unwrap_or_else(|| "A".into()),
            }
        }
        TargetKind::ModuleLibrary if on(b"BUNDLE") => BundleKind::Bundle {
            extension: value(
                b"BUNDLE_EXTENSION",
                if on(b"XCTEST") { "xctest" } else { "bundle" },
            ),
        },
        _ => BundleKind::None,
    }
}

/// Return the bundle layout that the target platform supports.
pub fn platform_bundle_kind(model: &ProjectModel, target: &Target) -> BundleKind {
    if super::is_darwin(model, target.dir) {
        bundle_kind(target)
    } else {
        BundleKind::None
    }
}

impl BundleKind {
    /// Return the bundle wrapper extension, without the leading dot.
    #[must_use]
    pub fn extension(&self) -> Option<&BString> {
        match self {
            Self::None => None,
            Self::App { extension }
            | Self::Framework { extension, .. }
            | Self::Bundle { extension } => Some(extension),
        }
    }

    pub(crate) fn root<'a>(&self, executable: &'a [u8]) -> Option<&'a [u8]> {
        let suffix = [b".".as_slice(), self.extension()?.as_slice()].concat();
        wrapper_root(Lexical::new(executable).parent(), &suffix)
    }
}

pub(crate) fn wrapper_root<'a>(mut path: &'a [u8], suffix: &[u8]) -> Option<&'a [u8]> {
    while !path.is_empty() {
        let current = Lexical::new(path);
        if current.filename().ends_with(suffix) {
            return Some(path);
        }
        let parent = current.parent();
        if path == parent {
            break;
        }
        path = parent;
    }
    None
}

#[derive(Default)]
pub(super) struct PreparedBundle {
    pub(super) steps: Vec<CustomStep>,
    pub(super) legacy_chained: bool,
    pub(super) configure_inputs: Vec<BString>,
}

pub(super) fn prepare(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
    artifacts: &ArtifactSet,
    inputs: Option<&TargetInputs>,
    host: &dyn Host,
) -> Result<PreparedBundle, ResolveError> {
    let ninja = model
        .generator
        .is_some_and(rcmake_model::GeneratorKind::is_ninja);
    let layout = bundle_kind(target);
    let app = matches!(layout, BundleKind::App { .. });
    let cfbundle = matches!(layout, BundleKind::Bundle { .. });
    let framework_version = match &layout {
        BundleKind::Framework { version, .. } => Some(version),
        BundleKind::App { .. } => None,
        BundleKind::Bundle { .. } if ninja => None,
        _ => return Ok(PreparedBundle::default()),
    };
    let Some(file) = &artifacts.file else {
        return Ok(PreparedBundle::default());
    };
    let Some(root) = layout.root(file) else {
        return Ok(PreparedBundle::default());
    };
    let binary_dir = &model.dir(target.dir).binary_dir;
    let source_dir = &model.dir(target.dir).source_dir;
    let relative = |path: &[u8]| build_relative(model, path);
    let executable_dir = Lexical::new(file).parent();
    let desktop = executable_dir != root;
    let content = if (app || cfbundle) && desktop {
        Lexical::new(executable_dir).parent()
    } else {
        executable_dir
    };
    let executable = Lexical::new(file).filename();
    let resources = if desktop {
        join(content, b"Resources")
    } else {
        content.into()
    };
    let plist = join(
        if app || cfbundle { content } else { &resources },
        b"Info.plist",
    );
    let cmake = definition(model, target.dir, b"CMAKE_COMMAND")
        .cloned()
        .unwrap_or_else(|| "cmake".into());
    if ninja {
        return prepare_ninja(
            model,
            target,
            resolved,
            artifacts,
            inputs,
            host,
            NinjaBundlePaths {
                app,
                cfbundle,
                framework_version,
                root,
                executable_dir,
                desktop,
                content,
                executable,
                plist,
                cmake,
            },
        );
    }
    let support_dir = join(
        binary_dir,
        &[b"CMakeFiles/", target.name.as_slice(), b".dir"].concat(),
    );
    let input_plist = if app && !resolved.config.0.is_empty() {
        join(&join(&support_dir, &resolved.config.0), b"Info.plist")
    } else {
        join(&support_dir, b"Info.plist")
    };
    let mut step = CustomStep::default();
    let mut configure_inputs = Vec::new();
    let mut run = |operation: &str, args: &[BString]| {
        let mut argv = vec![cmake.clone(), "-E".into(), operation.into()];
        argv.extend_from_slice(args);
        step.invocations.push(direct(argv, None));
    };
    run("make_directory", &[relative(Lexical::new(&plist).parent())]);
    let template = if app {
        app_template(model, target, host)?
    } else {
        framework_template(model, target, host)?
    };
    let input = if let Some(template) = template {
        configure_inputs.push(template.clone());
        step.depends.push(relative(&template));
        host.read(&to_native(&template), ReadRange::All { limit: 1024 * 1024 })
            .map_err(|error| {
                ResolveError::Message(format!("Cannot read {template}: {error}").into())
            })?
    } else if app {
        default_app_plist()
    } else {
        default_framework_plist()
    };
    let info = expand_plist(model, target, app, executable, &input);
    write_if_different(host, &input_plist, &info)?;
    run(
        "copy_if_different",
        &[relative(&input_plist), relative(&plist)],
    );
    step.depends.push(relative(&input_plist));
    step.byproducts.push(relative(&plist));

    if let Some(version) = framework_version.filter(|_| desktop) {
        for (destination, source) in [
            (join(root, b"Versions/Current"), version.clone()),
            (
                join(root, executable),
                join(b"Versions/Current", executable),
            ),
            (
                join(root, b"Resources"),
                "Versions/Current/Resources".into(),
            ),
        ] {
            run("create_symlink", &[source, relative(&destination)]);
            step.byproducts.push(relative(&destination));
        }
    }
    if !app {
        for (property, directory) in [
            (b"PUBLIC_HEADER".as_slice(), b"Headers".as_slice()),
            (b"PRIVATE_HEADER", b"PrivateHeaders"),
            (b"RESOURCE", b"Resources"),
        ] {
            let Some(values) = target.props.get(property).filter(|value| !value.is_empty()) else {
                continue;
            };
            let dest = if directory == b"Resources" {
                resources.clone()
            } else {
                join(content, directory)
            };
            run("make_directory", &[relative(&dest)]);
            if desktop && directory != b"Resources" {
                let link = relative(&join(root, directory));
                run(
                    "create_symlink",
                    &[join(b"Versions/Current", directory), link.clone()],
                );
                step.byproducts.push(link);
            }
            for value in list::split(values, list::Empty::Drop) {
                let source = join(source_dir, &value);
                let output = join(&dest, Lexical::new(&source).filename());
                let source = relative(&source);
                run("copy_if_different", &[source.clone(), relative(&output)]);
                step.depends.push(source);
                step.byproducts.push(relative(&output));
            }
        }
    }
    for (source, location) in
        collect_package_location_entries(model, target, resolved, inputs, app)?
    {
        let location = adjust_package_location(&location, desktop);
        let dest = join(content, location);
        let output = relative(&join(&dest, Lexical::new(&source).filename()));
        let copy = copy_operation(host, &source);
        let source = relative(&source);
        run("make_directory", &[relative(&dest)]);
        run(copy, &[source.clone(), output.clone()]);
        step.depends.push(source);
        step.byproducts.push(output);
    }
    let steps = if step.invocations.is_empty() {
        Vec::new()
    } else {
        vec![step]
    };
    Ok(PreparedBundle {
        steps,
        legacy_chained: true,
        configure_inputs,
    })
}

struct NinjaBundlePaths<'a> {
    app: bool,
    cfbundle: bool,
    framework_version: Option<&'a BString>,
    root: &'a [u8],
    executable_dir: &'a [u8],
    desktop: bool,
    content: &'a [u8],
    executable: &'a [u8],
    plist: BString,
    cmake: BString,
}

fn prepare_ninja(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
    artifacts: &ArtifactSet,
    inputs: Option<&TargetInputs>,
    host: &dyn Host,
    paths: NinjaBundlePaths<'_>,
) -> Result<PreparedBundle, ResolveError> {
    let source_dir = &model.dir(target.dir).source_dir;
    let relative = |path: &[u8]| build_relative(model, path);
    let mut mac_content_folders = indexmap::IndexSet::<BString>::new();
    let mut content_entries: Vec<(BString, BString)> = Vec::new();
    let mut seen_copies = indexmap::IndexSet::<(BString, BString)>::new();

    if !paths.app {
        for (property, directory) in [
            (b"PUBLIC_HEADER".as_slice(), b"Headers".as_slice()),
            (b"PRIVATE_HEADER", b"PrivateHeaders"),
            (b"RESOURCE", b"Resources"),
        ] {
            let Some(values) = target.props.get(property).filter(|value| !value.is_empty()) else {
                continue;
            };
            for value in list::split(values, list::Empty::Drop) {
                let source = join(source_dir, &value);
                let loc = BString::from(directory);
                if seen_copies.insert((source.clone(), loc.clone())) {
                    content_entries.push((source, loc));
                }
            }
        }
    }
    for (source, location) in
        collect_package_location_entries(model, target, resolved, inputs, paths.app)?
    {
        if seen_copies.insert((source.clone(), location.clone())) {
            content_entries.push((source, location));
        }
    }

    let mut steps = Vec::with_capacity(content_entries.len());
    for (source, raw_location) in content_entries {
        let location = adjust_package_location(&raw_location, paths.desktop);
        if let Some(top) = location
            .split(|&byte| byte == b'/')
            .next()
            .filter(|segment| !segment.is_empty())
        {
            mac_content_folders.insert(top.into());
        }
        let dest = if location.is_empty() {
            BString::from(paths.content)
        } else {
            join(paths.content, location)
        };
        host.create_dir_all(&to_native(&dest))
            .map_err(|error| ResolveError::Message(error.to_string().into()))?;
        let output = relative(&join(&dest, Lexical::new(&source).filename()));
        let copy = copy_operation(host, &source);
        let source_rel = relative(&source);
        steps.push(CustomStep {
            outputs: vec![output.clone()],
            depends: vec![source_rel.clone()],
            invocations: vec![direct(
                vec![
                    paths.cmake.clone(),
                    "-E".into(),
                    copy.into(),
                    source_rel,
                    output.clone(),
                ],
                None,
            )],
            comment: Some(format!("Copying OS X Content {output}").into()),
            ..CustomStep::default()
        });
    }

    let mut configure_inputs = Vec::new();
    let skip_info_plist = paths.framework_version.is_some()
        && model.generator == Some(rcmake_model::GeneratorKind::NinjaMultiConfig)
        && !resolved.config.0.is_empty()
        && {
            let postfix_key = [
                b"FRAMEWORK_MULTI_CONFIG_POSTFIX_".as_slice(),
                &resolved.config.0.to_ascii_uppercase(),
            ]
            .concat();
            target
                .props
                .get(&postfix_key)
                .is_some_and(|value| !value.is_empty())
        };
    if !skip_info_plist {
        if paths.framework_version.is_some() && paths.desktop {
            mac_content_folders.insert(BString::from("Resources"));
        }
        let is_apple_plist = paths.app || paths.cfbundle;
        let template = if is_apple_plist {
            app_template(model, target, host)?
        } else {
            framework_template(model, target, host)?
        };
        let input = if let Some(template) = template {
            configure_inputs.push(template.clone());
            host.read(&to_native(&template), ReadRange::All { limit: 1024 * 1024 })
                .map_err(|error| {
                    ResolveError::Message(format!("Cannot read {template}: {error}").into())
                })?
        } else if is_apple_plist {
            default_app_plist()
        } else {
            default_framework_plist()
        };
        let info = expand_plist(model, target, is_apple_plist, paths.executable, &input);
        write_if_different(host, &paths.plist, &info)?;
    }

    if paths.app || paths.cfbundle {
        host.create_dir_all(&to_native(paths.executable_dir))
            .map_err(|error| ResolveError::Message(error.to_string().into()))?;
    } else if let Some(version) = paths.framework_version.filter(|_| paths.desktop) {
        host.create_dir_all(&to_native(&join(paths.root, b"Versions")))
            .map_err(|error| ResolveError::Message(error.to_string().into()))?;
        host.create_dir_all(&to_native(paths.executable_dir))
            .map_err(|error| ResolveError::Message(error.to_string().into()))?;
        create_bundle_symlink(host, version, &join(paths.root, b"Versions/Current"))?;
        create_bundle_symlink(
            host,
            &join(b"Versions/Current", paths.executable),
            &join(paths.root, paths.executable),
        )?;
        if let Some(import_file) = &artifacts.import_file {
            let tbd_name = Lexical::new(import_file).filename();
            create_bundle_symlink(
                host,
                &join(b"Versions/Current", tbd_name),
                &join(paths.root, tbd_name),
            )?;
        }
        for folder in [b"Resources".as_slice(), b"Headers", b"PrivateHeaders"] {
            if mac_content_folders.contains(folder) {
                create_bundle_symlink(
                    host,
                    &join(b"Versions/Current", folder),
                    &join(paths.root, folder),
                )?;
            }
        }
    }

    Ok(PreparedBundle {
        steps,
        legacy_chained: false,
        configure_inputs,
    })
}

fn collect_package_location_entries(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
    inputs: Option<&TargetInputs>,
    app: bool,
) -> Result<Vec<(BString, BString)>, ResolveError> {
    let directory = model.dir(target.dir);
    let source_dir = &directory.source_dir;
    let binary_dir = &directory.binary_dir;
    let sources = if app {
        inputs
            .into_iter()
            .flat_map(|inputs| &inputs.sources)
            .cloned()
            .collect()
    } else {
        let context = EvalContext {
            config: resolved.config.clone(),
            ..Default::default()
        };
        crate::usage::UsageResolver::new(model)
            .collect_property(resolved.id, b"SOURCES", &context)?
            .entries
            .into_iter()
            .map(|entry| join(source_dir, &entry.value))
            .collect::<Vec<_>>()
    };
    let resources_list = target
        .props
        .get(b"RESOURCE")
        .filter(|_| app)
        .map(|values| {
            list::split(values, list::Empty::Drop)
                .into_iter()
                .map(|value| {
                    let source = crate::sources::absolute_path(source_dir, &value);
                    if inputs.is_some_and(|inputs| inputs.sources.contains(&source)) {
                        source
                    } else {
                        crate::sources::absolute_path(binary_dir, &value)
                    }
                })
                .collect::<indexmap::IndexSet<_>>()
        })
        .unwrap_or_default();
    let mut entries = Vec::new();
    for source in sources {
        let location = if resources_list.contains(&source) {
            Some(b"Resources".as_slice())
        } else {
            crate::sources::properties(directory, &source)
                .get(b"MACOSX_PACKAGE_LOCATION")
                .map(|value| value.as_slice())
        };
        if let Some(location) = location {
            entries.push((source, location.into()));
        }
    }
    Ok(entries)
}

fn adjust_package_location(location: &[u8], desktop: bool) -> &[u8] {
    if desktop {
        location
    } else if location == b"Resources" {
        b""
    } else {
        location.strip_prefix(b"Resources/").unwrap_or(location)
    }
}

fn copy_operation(host: &dyn Host, source: &[u8]) -> &'static str {
    if host
        .metadata(&to_native(source), rcmake_host::Follow::Yes)
        .is_ok_and(|metadata| metadata.kind == rcmake_host::FileKind::Dir)
    {
        "copy_directory"
    } else {
        "copy"
    }
}

fn default_app_plist() -> Vec<u8> {
    br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleExecutable</key><string>${MACOSX_BUNDLE_EXECUTABLE_NAME}</string><key>CFBundlePackageType</key><string>APPL</string><key>CFBundleIdentifier</key><string>${MACOSX_BUNDLE_GUI_IDENTIFIER}</string></dict></plist>
"#
    .to_vec()
}

fn default_framework_plist() -> Vec<u8> {
    br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleExecutable</key><string>${MACOSX_FRAMEWORK_NAME}</string><key>CFBundlePackageType</key><string>FMWK</string><key>CFBundleIdentifier</key><string>${MACOSX_FRAMEWORK_IDENTIFIER}</string></dict></plist>
"#
    .to_vec()
}

fn expand_plist(
    model: &ProjectModel,
    target: &Target,
    app: bool,
    executable: &[u8],
    input: &[u8],
) -> Vec<u8> {
    let executable_key = if app {
        b"MACOSX_BUNDLE_EXECUTABLE_NAME".as_slice()
    } else {
        b"MACOSX_FRAMEWORK_NAME"
    };
    expand(input, |key| {
        if key == executable_key {
            executable
        } else {
            let property = if !app
                || matches!(
                    key,
                    b"MACOSX_BUNDLE_BUNDLE_NAME"
                        | b"MACOSX_BUNDLE_BUNDLE_VERSION"
                        | b"MACOSX_BUNDLE_COPYRIGHT"
                        | b"MACOSX_BUNDLE_GUI_IDENTIFIER"
                        | b"MACOSX_BUNDLE_ICON_FILE"
                        | b"MACOSX_BUNDLE_INFO_STRING"
                        | b"MACOSX_BUNDLE_LONG_VERSION_STRING"
                        | b"MACOSX_BUNDLE_SHORT_VERSION_STRING"
                ) {
                target.props.get(key)
            } else {
                None
            };
            property
                .or_else(|| definition(model, target.dir, key))
                .map_or(b"", |value| value.as_slice())
        }
    })
}

fn write_if_different(host: &dyn Host, path: &[u8], contents: &[u8]) -> Result<(), ResolveError> {
    let native = to_native(path);
    if host
        .read(&native, ReadRange::All { limit: 1024 * 1024 })
        .is_ok_and(|old| old == contents)
    {
        return Ok(());
    }
    if let Some(parent) = native.parent() {
        host.create_dir_all(parent)
            .map_err(|error| ResolveError::Message(error.to_string().into()))?;
    }
    host.write(&native, contents, WriteMode::Truncate)
        .map_err(|error| ResolveError::Message(error.to_string().into()))
}

fn create_bundle_symlink(host: &dyn Host, target: &[u8], link: &[u8]) -> Result<(), ResolveError> {
    let link_native = to_native(link);
    let target_native = to_native(target);
    if host
        .read_link(&link_native)
        .is_ok_and(|existing| existing == target_native)
    {
        return Ok(());
    }
    let _ = host.remove_file(&link_native);
    host.symlink(&target_native, &link_native)
        .map_err(|error| ResolveError::Message(error.to_string().into()))
}

fn framework_template(
    model: &ProjectModel,
    target: &Target,
    host: &dyn Host,
) -> Result<Option<BString>, ResolveError> {
    let source_dir = &model.dir(target.dir).source_dir;
    if let Some(custom) = target.props.get(b"MACOSX_FRAMEWORK_INFO_PLIST") {
        return Ok(Some(join(source_dir, custom)));
    }
    let name = b"MacOSXFrameworkInfo.plist.in";
    let module_paths = definition(model, target.dir, b"CMAKE_MODULE_PATH");
    let cmake_root = definition(model, target.dir, b"CMAKE_ROOT");
    let paths = module_paths
        .into_iter()
        .flat_map(|paths| list::split(paths, list::Empty::Drop))
        .map(|path| join(source_dir, &path))
        .chain(cmake_root.map(|root| join(root, b"Modules")));
    for path in paths {
        let candidate = join(&path, name);
        if host
            .metadata(&to_native(&candidate), rcmake_host::Follow::Yes)
            .is_ok()
        {
            return Ok(Some(candidate));
        }
    }
    Ok(cmake_root.map(|root| join(root, b"Modules/MacOSXFrameworkInfo.plist.in")))
}

fn app_template(
    model: &ProjectModel,
    target: &Target,
    host: &dyn Host,
) -> Result<Option<BString>, ResolveError> {
    let custom = target.props.get(b"MACOSX_BUNDLE_INFO_PLIST");
    let name = custom.map_or(b"MacOSXBundleInfo.plist.in".as_slice(), |name| {
        name.as_slice()
    });
    if Lexical::new(name).absolute() || Lexical::windows(name).absolute() {
        return Ok(Some(name.into()));
    }
    let module_paths = definition(model, target.dir, b"CMAKE_MODULE_PATH");
    let cmake_root = definition(model, target.dir, b"CMAKE_ROOT");
    let source_dir = &model.dir(target.dir).source_dir;
    let paths = module_paths
        .into_iter()
        .flat_map(|paths| list::split(paths, list::Empty::Drop))
        .map(|path| join(source_dir, &path))
        .chain(cmake_root.map(|root| join(root, b"Modules")));
    for path in paths {
        let candidate = join(&path, name);
        if host
            .metadata(&to_native(&candidate), rcmake_host::Follow::Yes)
            .is_ok()
        {
            return Ok(Some(candidate));
        }
    }
    if custom.is_none() && cmake_root.is_none() {
        return Ok(None);
    }
    Err(ResolveError::Message(
        format!(
            "CMake Error: Target {} Info.plist template \"{}\" could not be found.",
            target.name,
            BString::from(name),
        )
        .into(),
    ))
}

pub(super) fn append_text_stub(
    model: &ProjectModel,
    target: &Target,
    id: TargetId,
    config: &ConfigId,
    artifacts: &ArtifactSet,
    step: &mut CustomStep,
) -> Result<(), ResolveError> {
    let (Some(stub), Some(runtime), Some(rule)) = (
        artifacts.import_file.as_ref(),
        artifacts.file.as_ref(),
        definition(model, target.dir, b"CMAKE_CREATE_TEXT_STUBS"),
    ) else {
        return Ok(());
    };
    let relative = |path: &[u8]| build_relative(model, path);
    let quote = |path: &[u8]| rcmake_base::shell::quote(path);
    let cmake = definition(model, target.dir, b"CMAKE_COMMAND")
        .cloned()
        .unwrap_or_else(|| "cmake".into());
    let run = |operation: &str, args: &[BString]| {
        let mut argv = vec![cmake.clone(), "-E".into(), operation.into()];
        argv.extend_from_slice(args);
        direct(argv, None)
    };
    let parent = relative(Lexical::new(stub).parent());
    if !parent.is_empty() {
        step.invocations.push(run("make_directory", &[parent]));
    }
    let command = super::expand_rule(rule, |key| match key {
        b"TARGET" => Some(quote(&relative(runtime))),
        b"TARGET_IMPLIB" => Some(quote(&relative(stub))),
        b"CMAKE_OSX_SYSROOT" => Some(quote(
            definition(model, target.dir, b"CMAKE_OSX_SYSROOT")
                .filter(|value| !value.is_empty())
                .map_or(b"/", |value| value.as_slice()),
        )),
        _ => definition(model, target.dir, key).map(|value| quote(value)),
    });
    step.invocations.push(super::shell::command(command));
    step.byproducts.push(relative(stub));
    let usage = crate::usage::UsageResolver::new(model);
    for kind in [
        rcmake_genex::ArtifactKind::SonameImportFile,
        rcmake_genex::ArtifactKind::LinkerImportFile,
    ] {
        let Some(path) = usage.artifact(id, kind, rcmake_genex::ArtifactPart::Full, config) else {
            continue;
        };
        let path = relative(&path);
        if step.byproducts.contains(&path) {
            continue;
        }
        let source = if let Some(root) = bundle_kind(target).root(stub)
            && Lexical::new(stub).parent() != root
        {
            join(b"Versions/Current", Lexical::new(stub).filename())
        } else {
            Lexical::new(stub).filename().into()
        };
        step.invocations
            .push(run("create_symlink", &[source, path.clone()]));
        step.byproducts.push(path);
    }
    Ok(())
}

fn expand<'a>(input: &[u8], lookup: impl Fn(&[u8]) -> &'a [u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut rest = input;
    while let Some((&byte, tail)) = rest.split_first() {
        let token = match byte {
            b'@' => Some((tail, b'@')),
            b'$' => tail.strip_prefix(b"{").map(|key| (key, b'}')),
            _ => None,
        };
        if let Some((key, close)) = token
            && let Some(end) = key
                .iter()
                .position(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
            && key.get(end) == Some(&close)
            && end > 0
            && let Some((key, remainder)) = key.get(..end).zip(key.get(end + 1..))
        {
            output.extend_from_slice(lookup(key));
            rest = remainder;
        } else {
            output.push(byte);
            rest = tail;
        }
    }
    output
}

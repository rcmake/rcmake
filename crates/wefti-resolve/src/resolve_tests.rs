mod app_bundle;
mod artifact_cycles;
mod command_sharing;
mod compile_db;
mod excluded_export;
mod generation_rules;
mod ide_unity;
mod l1_parity;
mod languages;
mod link_lines;
mod model_copies;
mod no_soname;
mod parallel_determinism;
mod parity;
mod runtime_paths;
mod rust;
mod target_depends;
mod visual_studio;
mod wave7b;

use std::path::Path;
use std::sync::Arc;

use wefti_base::BString;
use wefti_cxxmodules::ModuleVisibility;
use wefti_diag::{Backtrace, Frame, FrameKind, PolicyId, PolicyStatus};
use wefti_genex::{ConfigId, EvalContext};
use wefti_host::{Host, PureHost};
use wefti_model::{
    BT, CacheEntry, CacheType, DirId, ExportSet, FileSet, FileSetKind, ImportedVisibility,
    InstallKind, InstallOptions, InstallRule, LinkItem, ProjectModel, Target, TargetId, TargetKind,
    TargetOrigin, UsageField, UsageScope,
};

use super::*;
use crate::{cxx_modules::STD_MODULE_TARGET, sources::absolute_path, usage::UsageResolver};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn project() -> ProjectModel {
    project_with_roots("/src", "/out")
}

fn project_with_roots(source: &str, build: &str) -> ProjectModel {
    let mut model = ProjectModel::default();
    model.set_root_dirs(source.into(), build.into());
    let configure_log = format!("{build}/CMakeFiles/CMakeConfigureLog.yaml");
    for (name, value) in [
        ("CMAKE_SYSTEM_NAME", "Darwin"),
        ("CMAKE_C_COMPILER", "/toolchain/cc"),
        ("CMAKE_C_COMPILER_ID", "AppleClang"),
        ("CMAKE_CXX_COMPILER", "/toolchain/c++"),
        ("CMAKE_CONFIGURE_LOG", configure_log.as_str()),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let listfile = format!("{source}/CMakeLists.txt");
    model.dir_mut(DirId::ROOT).listfiles.push(listfile.into());
    model
}

fn backtrace(line: u32) -> Backtrace {
    Backtrace::default().push(Frame {
        file: Arc::from(b"/src/CMakeLists.txt".as_slice()),
        line,
        name: None,
        kind: FrameKind::Command,
    })
}

fn entry(value: &str) -> BT<BString> {
    BT::new(value.into(), backtrace(8))
}

fn target(name: &str, kind: TargetKind, sources: &[&str]) -> Target {
    let mut target = Target::new(
        name.into(),
        kind,
        TargetOrigin::Normal,
        DirId::ROOT,
        backtrace(3),
        Default::default(),
    );
    target
        .sources
        .extend(sources.iter().map(|source| entry(source)));
    target
}

fn link_item(name: &str) -> LinkItem {
    LinkItem {
        opens_lookup_scope: false,
        closes_lookup_scope: false,
        scope: None,
        text: entry(name),
        lookup_dir: DirId::ROOT,
    }
}

#[test]
fn compile_flags_keep_shell_arguments_and_property_order() -> TestResult {
    let mut model = project();
    for (name, value) in [
        ("CMAKE_CXX_FLAGS", "-DLANGUAGE_FLAG"),
        ("CMAKE_CXX_FLAGS_DEBUG", "-g"),
        ("CMAKE_OSX_ARCHITECTURES", "arm64"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let mut app = target(
        "app",
        TargetKind::SharedLibrary,
        &["a.cpp", "b.cpp", "c.cpp"],
    );
    app.props.set(
        "COMPILE_FLAGS".into(),
        r#"-DTARGET_TEXT="a b" -DESCAPED=a\ b"#.into(),
    );
    app.usage
        .push(UsageField::CompileOptions, entry("-DTARGET_OPTION"));
    app.usage
        .push(UsageField::CompileDefinitions, entry("TARGET_DEF"));
    app.usage
        .push(UsageField::CompileDefinitions, entry(r#"QUOTED="value""#));
    model.add_target(app)?;
    let source = model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/b.cpp".into())
        .or_default();
    source.set("COMPILE_FLAGS".into(), "-DSOURCE='$<CONFIG>;a b'".into());
    source.set("COMPILE_OPTIONS".into(), "-DSOURCE_OPTION".into());
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/c.cpp".into())
        .or_default()
        .set("COMPILE_FLAGS".into(), "-DSOURCE_ONLY".into());
    let host = PureHost::default();
    for path in ["/src/a.cpp", "/src/b.cpp", "/src/c.cpp"] {
        host.seed_file(Path::new(path), b"")?;
    }

    let result = resolve(&model, &host, &[ConfigId("Debug".into())])?;
    let compile_args = result.graphs[0]
        .steps
        .iter()
        .filter_map(|step| match step {
            BuildStep::Compile { invocation, .. } => Some(invocation.argv().to_vec()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [plain, with_source_flags, flags_only] = compile_args.as_slice() else {
        return Err("Expected three compile commands.".into());
    };
    let shared = [
        r#"-DQUOTED="value""#,
        "-DTARGET_DEF",
        "-Dapp_EXPORTS",
        "-DLANGUAGE_FLAG",
        "-g",
        "-arch",
        "arm64",
        "-fPIC",
        "-DTARGET_TEXT=a b",
        "-DESCAPED=a b",
        "-DTARGET_OPTION",
    ];
    assert_eq!(&plain[1..=shared.len()], shared);
    assert_eq!(&with_source_flags[1..=shared.len()], shared);
    assert!(!plain.iter().any(|arg| arg.starts_with(b"-DSOURCE")));
    assert_eq!(
        &with_source_flags[shared.len() + 1..=shared.len() + 2],
        ["-DSOURCE=Debug;a b", "-DSOURCE_OPTION"],
    );
    assert_eq!(flags_only[shared.len() + 1], "-DSOURCE_ONLY");
    Ok(())
}

#[test]
fn darwin_framework_items_keep_linker_argument_boundaries() -> TestResult {
    let mut model = project();
    model.global.props.set(
        "CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES".into(),
        "/SDK/System/Library/Frameworks".into(),
    );
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(vec![
        link_item("-framework Cocoa"),
        link_item(r#"-weak_framework "Two Words""#),
        link_item("/SDK/System/Library/Frameworks/IOKit.framework"),
        link_item("/framework dir/Local Name.framework"),
        link_item("/framework dir/Other.framework"),
    ]);
    model.add_target(app)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve(&model, &host, &[])?;
    let Some(BuildStep::Link { invocations, .. }) = result.graphs[0].steps.last() else {
        return Err("Expected a link command.".into());
    };
    let [link] = invocations.as_slice() else {
        return Err("Expected one linker invocation.".into());
    };
    assert!(
        link.argv().to_vec().ends_with(
            &[
                "-F/framework dir",
                "-framework",
                "Cocoa",
                "-weak_framework",
                "Two Words",
                "-framework",
                "IOKit",
                "-framework",
                "Local Name",
                "-framework",
                "Other",
            ]
            .map(BString::from),
        )
    );
    Ok(())
}

#[test]
fn darwin_imported_framework_adds_search_and_runtime_paths() -> TestResult {
    let mut model = project();
    let binary = "/sdk/lib/QtCore.framework/Versions/A/QtCore";
    let mut core = target("QtCore", TargetKind::SharedLibrary, &[]);
    core.origin = TargetOrigin::Imported(ImportedVisibility::Global);
    core.props.set("FRAMEWORK".into(), "1".into());
    core.props.set("IMPORTED_LOCATION".into(), binary.into());
    model.add_target(core)?;
    let mut plain = target("Plain", TargetKind::SharedLibrary, &[]);
    plain.origin = TargetOrigin::Imported(ImportedVisibility::Global);
    plain.props.set(
        "IMPORTED_LOCATION".into(),
        "/other/Plain.framework/Plain".into(),
    );
    model.add_target(plain)?;
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(vec![link_item("QtCore"), link_item("Plain")]);
    model.add_target(app)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve(&model, &host, &[])?;
    let link = result
        .targets
        .last()
        .and_then(|target| target.link.as_ref())
        .ok_or("Expected a link step.")?;
    let fragments = link
        .fragments
        .iter()
        .map(|fragment| (fragment.text.value.as_slice(), fragment.role))
        .collect::<Vec<_>>();
    assert!(fragments.contains(&(b"-F/sdk/lib".as_slice(), LinkFragmentRole::FrameworkPath)));
    assert!(
        !fragments
            .iter()
            .any(|(text, _)| text.starts_with(b"-F/other")),
        "A target without FRAMEWORK must not add a framework search path."
    );
    let BuildStep::Link { invocations, .. } = link_build_step(&result.graphs[0], "app")? else {
        return Err("Expected a link command.".into());
    };
    let argv = invocations
        .iter()
        .flat_map(|invocation| invocation.argv().iter())
        .collect::<Vec<_>>();
    assert!(argv.contains(&&BString::from("-Wl,-rpath,/sdk/lib")));
    assert!(argv.contains(&&BString::from(binary)));
    Ok(())
}

#[test]
fn resolves_build_install_and_export_for_each_config() -> TestResult {
    #[cfg(windows)]
    let (source_root, build_root, drive) = ("C:/src", "C:/build", "C:");
    #[cfg(not(windows))]
    let (source_root, build_root, drive) = ("/src", "/out", "");
    let include_dir = format!("{source_root}/include");
    let library_dir = format!("{build_root}/lib path");
    let framework_dir = format!("{drive}/SDK/Frameworks");
    let sdk_dir = format!("{drive}/opt/sdk");
    let archive_path = BString::from(format!("{build_root}/libmath.a"));
    let configure_log = BString::from(format!("{build_root}/CMakeFiles/CMakeConfigureLog.yaml"));
    let mut model = project_with_roots(source_root, build_root);
    model.cache.insert(
        "CMAKE_BUILD_TYPE".into(),
        CacheEntry {
            value: "Debug".into(),
            ty: CacheType::String,
            help: BString::default(),
            advanced: false,
            props: Default::default(),
        },
    );

    let mut math = target(
        "libmath",
        TargetKind::StaticLibrary,
        &["math.c", "$<$<CONFIG:Debug>:trace.c>", "math.h"],
    );
    math.props.set("PREFIX".into(), "".into());
    math.props.set("FOLDER".into(), "Libraries".into());
    math.props.set("EXPORT_NAME".into(), "math".into());
    let build_include = format!("$<BUILD_INTERFACE:{include_dir}>");
    math.usage
        .push(UsageField::IncludeDirectories, entry(&build_include));
    math.usage.push(UsageField::InterfaceIncludeDirectories, entry(
        &format!("{build_include};$<INSTALL_INTERFACE:include>;$<INSTALL_INTERFACE:$<INSTALL_PREFIX>/extra>"),
    ));
    math.usage.push(
        UsageField::CompileDefinitions,
        entry("MATH_PRIVATE;$<$<CONFIG:Debug>:MATH_TRACE>"),
    );
    math.usage.push(
        UsageField::CompileOptions,
        entry("$<$<COMPILE_LANGUAGE:C>:-Wall>"),
    );
    let math_id = model.add_target(math)?;
    model.add_alias(DirId::ROOT, "local::math".into(), math_id)?;

    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(vec![
        link_item("local::math"),
        link_item("m"),
        link_item(&format!("{framework_dir}/Foo.framework")),
    ]);
    app.usage.push(
        UsageField::LinkOptions,
        entry("$<$<LINK_LANG_AND_ID:C,AppleClang>:-v>"),
    );
    app.usage
        .push(UsageField::LinkDirectories, entry(&library_dir));
    let app_id = model.add_target(app)?;
    for (id, destination) in [(math_id, "lib"), (app_id, "bin")] {
        model.add_install(InstallRule {
            dir: DirId::ROOT,
            backtrace: backtrace(11),
            kind: InstallKind::Targets {
                targets: vec![id],
                export: Some("sdk".into()),
            },
            options: InstallOptions {
                destination: Some(destination.into()),
                includes_destination: if id == math_id {
                    [
                        "./sdk",
                        sdk_dir.as_str(),
                        "$<INSTALL_PREFIX>/extra2",
                        "$<1:more;paths>",
                    ]
                    .map(BString::from)
                    .into()
                } else {
                    vec!["app/include".into()]
                },
                ..InstallOptions::default()
            },
        });
    }
    model.exports.insert(
        "sdk".into(),
        ExportSet {
            name: "sdk".into(),
            targets: vec![math_id, app_id],
            install_rules: vec![0, 1],
        },
    );
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(12),
        kind: InstallKind::Export {
            set: "sdk".into(),
            namespace: "sdk::".into(),
            file: None,
            cxx_modules_directory: None,
        },
        options: InstallOptions {
            destination: Some("lib/cmake/sdk".into()),
            ..InstallOptions::default()
        },
    });
    for (key, value) in [
        ("_WEFTI_BUILD_EXPORT_COUNT", "1"),
        ("_WEFTI_BUILD_EXPORT_0_DIRECTORY", "0"),
        ("_WEFTI_BUILD_EXPORT_0_ARGC", "6"),
        ("_WEFTI_BUILD_EXPORT_0_ARG0", "EXPORT"),
        ("_WEFTI_BUILD_EXPORT_0_ARG1", "sdk"),
        ("_WEFTI_BUILD_EXPORT_0_ARG2", "FILE"),
        ("_WEFTI_BUILD_EXPORT_0_ARG3", "SdkBuild.cmake"),
        ("_WEFTI_BUILD_EXPORT_0_ARG4", "NAMESPACE"),
        ("_WEFTI_BUILD_EXPORT_0_ARG5", "sdk::"),
    ] {
        model.global.props.set(key.into(), value.into());
    }
    let host = PureHost::default();
    for source in ["math.c", "trace.c", "math.h", "main.c"] {
        host.seed_file(&Path::new(source_root).join(source), b"")?;
    }

    let debug = ConfigId("Debug".into());
    let result = resolve(&model, &host, &[])?;
    assert_eq!(result.configs, std::slice::from_ref(&debug));
    let [math, app] = result.targets.as_slice() else {
        return Err("Expected two resolved targets.".into());
    };
    assert_eq!((math.id, app.id), (math_id, app_id));
    assert_eq!(math.metadata.folder, Some("Libraries".into()));
    assert_eq!(
        math.metadata.backtrace.top().map(|frame| frame.line),
        Some(3)
    );
    assert_eq!(math.artifacts.file.as_ref(), Some(&archive_path));
    let [math_group] = math.compile_groups.as_slice() else {
        return Err("Expected one compile group for the library.".into());
    };
    assert_eq!(math_group.language, "C");
    assert_eq!(math_group.units, [0, 1]);
    assert_eq!(
        math_group.defines,
        [entry("MATH_PRIVATE"), entry("MATH_TRACE")]
    );
    assert_eq!(math_group.flags, [entry("-Wall")]);
    let trace = math
        .compile_units
        .get(1)
        .ok_or("Expected the trace compile unit.")?;
    assert_eq!(trace.source, entry(&format!("{source_root}/trace.c")));
    assert_eq!(
        math.link.as_ref().map(|link| link.kind),
        Some(LinkKind::StaticArchive)
    );
    let [app_group] = app.compile_groups.as_slice() else {
        return Err("Expected one compile group for the executable.".into());
    };
    assert!(app_group.defines.is_empty());
    assert_eq!(
        app_group.includes,
        [
            InterfaceInclude {
                path: entry(&include_dir),
                system: false
            },
            InterfaceInclude {
                path: BT::new(
                    format!("{framework_dir}/Foo.framework").into(),
                    Backtrace::default(),
                ),
                system: false
            },
        ]
    );
    assert_eq!(app.dependencies, [math_id]);
    let app_link = app.link.as_ref().ok_or("Expected a link step.")?;
    assert_eq!(app_link.language, "C");
    assert_eq!(app_link.output, "app");
    assert_eq!(
        app_link
            .fragments
            .iter()
            .map(|fragment| (fragment.text.value.as_slice(), fragment.role))
            .collect::<Vec<_>>(),
        [
            (b"-v".as_slice(), LinkFragmentRole::Flags),
            (
                format!("'-L{library_dir}'").as_bytes(),
                LinkFragmentRole::LibraryPath
            ),
            (
                format!("-F{framework_dir}").as_bytes(),
                LinkFragmentRole::FrameworkPath
            ),
            (archive_path.as_slice(), LinkFragmentRole::Libraries),
            (b"-lm", LinkFragmentRole::Libraries),
            (b"-framework Foo", LinkFragmentRole::Libraries),
        ],
    );

    let [graph] = result.graphs.as_slice() else {
        return Err("Expected one build graph.".into());
    };
    assert_eq!(graph.config, debug);
    let [math_target, app_target, ..] = graph.targets.as_slice() else {
        return Err("Expected the library and executable build targets.".into());
    };
    assert_eq!(app_target.depends, [0]);
    let include_arg = BString::from(format!("-I{include_dir}"));
    assert!(matches!(
        math_target.steps.first().and_then(|&step| graph.steps.get(step)),
        Some(BuildStep::Compile { invocation, .. })
            if invocation.argv().to_vec().contains(&"-DMATH_TRACE".into())
                && invocation.argv().to_vec().contains(&include_arg)
    ));
    let library_arg = BString::from(format!("-L{library_dir}"));
    assert!(matches!(
        link_build_step(graph, "app")?,
        BuildStep::Link { inputs, invocations, .. }
            if inputs.contains(&archive_path)
                && invocations.iter().any(|invocation| invocation.argv().to_vec().contains(&library_arg))
    ));
    let install_entries = result
        .install
        .actions
        .iter()
        .filter(|action| !matches!(action.kind, InstallActionKind::Code(_)))
        .collect::<Vec<_>>();
    let [archive, executable, export] = install_entries.as_slice() else {
        return Err("Expected three install actions.".into());
    };
    assert!(
        matches!(&archive.kind, InstallActionKind::Files { file_type, files, .. }
        if file_type == "STATIC_LIBRARY" && files == std::slice::from_ref(&archive_path))
    );
    assert_eq!(archive.destination, "lib");
    assert_eq!(executable.destination, "bin");
    assert_eq!(export.kind, InstallActionKind::Export { plan: 0 });
    assert_eq!(export.destination, "lib/cmake/sdk");

    let [install, build] = result.exports.as_slice() else {
        return Err("Expected one install export and one build export.".into());
    };
    let includes = b"INTERFACE_INCLUDE_DIRECTORIES".as_slice();
    let location = b"IMPORTED_LOCATION".as_slice();
    assert!(install.install);
    assert_eq!(install.file, "sdk.cmake");
    assert_eq!(install.namespace, "sdk::");
    let [installed_math, installed_app, ..] = install.targets.as_slice() else {
        return Err("Expected two installed targets.".into());
    };
    assert_eq!(installed_math.name, "math");
    let installed_includes = format!(
        "${{_IMPORT_PREFIX}}/include;${{_IMPORT_PREFIX}}/extra;\
         ${{_IMPORT_PREFIX}}/./sdk;{sdk_dir};${{_IMPORT_PREFIX}}/extra2;\
         ${{_IMPORT_PREFIX}}/more;${{_IMPORT_PREFIX}}/paths"
    );
    assert_eq!(
        installed_math
            .properties
            .get(includes)
            .map(|value| value.as_slice()),
        Some(installed_includes.as_bytes())
    );
    assert_eq!(
        installed_app
            .properties
            .get(includes)
            .map(|value| value.as_slice()),
        Some(b"${_IMPORT_PREFIX}/app/include".as_slice())
    );
    assert_eq!(
        installed_math
            .config_properties
            .get(&debug.0)
            .and_then(|p| p.get(location))
            .map(|value| value.as_slice()),
        Some(b"lib/libmath.a".as_slice())
    );
    assert_eq!(
        installed_app
            .config_properties
            .get(&debug.0)
            .and_then(|p| p.get(location))
            .map(|value| value.as_slice()),
        Some(b"bin/app".as_slice())
    );
    assert!(!build.install);
    assert_eq!(
        build.file.as_slice(),
        format!("{build_root}/SdkBuild.cmake").as_bytes()
    );
    let built_math = build
        .targets
        .first()
        .ok_or("Expected the exported library.")?;
    assert_eq!(
        built_math
            .properties
            .get(includes)
            .map(|value| value.as_slice()),
        Some(include_dir.as_bytes())
    );
    assert_eq!(
        built_math
            .config_properties
            .get(&debug.0)
            .and_then(|p| p.get(location)),
        Some(&archive_path)
    );

    assert_eq!(
        result.metadata.listfiles,
        [BString::from(format!("{source_root}/CMakeLists.txt"))]
    );
    let toolchain = result
        .metadata
        .toolchains
        .get(b"C".as_slice())
        .ok_or("Expected a C toolchain.")?;
    assert_eq!(toolchain.compiler_path, "/toolchain/cc");
    assert_eq!(result.metadata.configure_log, Some(configure_log));

    let release = ConfigId("Release".into());
    let multi = resolve(&model, &host, &[debug, release.clone()])?;
    assert_eq!(multi.graphs.len(), 2);
    let math_release = multi.targets.get(2).ok_or("Expected a Release library.")?;
    assert_eq!(math_release.config, release);
    assert_eq!(math_release.compile_units.len(), 1);
    let release_group = math_release
        .compile_groups
        .first()
        .ok_or("Expected a Release compile group.")?;
    assert_eq!(release_group.defines, [entry("MATH_PRIVATE")]);
    let multi_math = multi
        .exports
        .first()
        .and_then(|export| export.targets.first())
        .ok_or("Expected a library export for both configurations.")?;
    assert_eq!(multi_math.config_properties.len(), 2);
    let multi_executable = multi
        .install
        .actions
        .get(1)
        .ok_or("Expected an executable install action.")?;
    assert_eq!(multi_executable.configurations, [release.0]);
    Ok(())
}

#[test]
fn resolves_normal_definitions_before_cache_values() -> TestResult {
    let mut model = project();
    let root = model.dir_mut(DirId::ROOT);
    root.vars.extend([
        ("CMAKE_BUILD_TYPE".into(), "Debug".into()),
        ("CMAKE_C_COMPILER".into(), "/root/cc".into()),
        ("CMAKE_COMMAND".into(), "/tools/cmake".into()),
        ("CMAKE_CTEST_COMMAND".into(), "/tools/ctest".into()),
        ("CMAKE_ASM_COMPILER".into(), "/tools/as".into()),
    ]);
    let child = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/out/sub".into(),
        Default::default(),
    )?;
    model.dir_mut(child).vars.extend([
        ("CMAKE_C_COMPILER".into(), "/sub/cc".into()),
        ("CMAKE_C_COMPILER_ID".into(), "Clang".into()),
        ("CMAKE_C_FLAGS".into(), "-O1".into()),
        ("CMAKE_SYSTEM_NAME".into(), "Linux".into()),
    ]);
    for (name, value) in [
        ("CMAKE_BUILD_TYPE", "Release"),
        ("CMAKE_C_COMPILER", "/cache/cc"),
        ("CMAKE_C_COMPILER_ID", "GNU"),
        ("CMAKE_C_FLAGS", "-O2"),
        ("CMAKE_C_FLAGS_DEBUG", "-g"),
    ] {
        model.cache.insert(
            name.into(),
            CacheEntry {
                value: value.into(),
                ty: CacheType::String,
                help: BString::default(),
                advanced: false,
                props: Default::default(),
            },
        );
    }
    let mut raw = target("shared", TargetKind::SharedLibrary, &["a.c"]);
    raw.dir = child;
    raw.usage.push(
        UsageField::CompileDefinitions,
        entry("$<$<C_COMPILER_ID:Clang>:SUBDIR_CLANG>"),
    );
    model.add_target(raw)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/sub/a.c"), b"")?;

    let result = resolve(&model, &host, &[])?;
    assert_eq!(result.configs, [ConfigId("Debug".into())]);
    assert_eq!(
        result.metadata.toolchains[b"C".as_slice()].compiler_path,
        "/root/cc"
    );
    assert_eq!(
        result.metadata.toolchains[b"ASM".as_slice()].compiler_path,
        "/tools/as"
    );
    assert_eq!(
        result
            .metadata
            .cmake_command
            .as_ref()
            .map(|value| value.as_slice()),
        Some(&b"/tools/cmake"[..])
    );
    assert_eq!(
        result
            .metadata
            .ctest_command
            .as_ref()
            .map(|value| value.as_slice()),
        Some(&b"/tools/ctest"[..])
    );
    assert_eq!(
        result.targets[0].artifacts.file,
        Some("/out/sub/libshared.so".into())
    );
    let invocation = result.graphs[0]
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Compile { invocation, .. } => Some(invocation),
            _ => None,
        })
        .ok_or("Expected a compile step.")?;
    for arg in ["/sub/cc", "-O1", "-g", "-DSUBDIR_CLANG"] {
        assert!(
            invocation.argv().to_vec().contains(&arg.into()),
            "{:?}",
            invocation.argv()
        );
    }
    Ok(())
}

#[test]
fn adds_export_symbols_only_to_the_library_compile_steps() -> TestResult {
    let mut model = project();
    let cases = [
        (
            "1my-lib",
            TargetKind::SharedLibrary,
            None,
            Some("_1my_lib_EXPORTS"),
        ),
        (
            "explicit",
            TargetKind::SharedLibrary,
            Some("ZLIB_DLL"),
            Some("ZLIB_DLL"),
        ),
        (
            "module",
            TargetKind::ModuleLibrary,
            None,
            Some("module_EXPORTS"),
        ),
        ("disabled", TargetKind::SharedLibrary, Some(""), None),
        ("static", TargetKind::StaticLibrary, Some("NOT_USED"), None),
        ("app", TargetKind::Executable, None, None),
    ];
    for (name, kind, symbol, _) in cases {
        let mut raw = target(name, kind, &["a.c"]);
        if let Some(symbol) = symbol {
            raw.props.set("DEFINE_SYMBOL".into(), symbol.into());
        }
        if name == "app" {
            raw.usage.link_libraries = Some(vec![link_item("explicit")]);
        }
        model.add_target(raw)?;
    }
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let graph = &result.graphs[0];
    for (name, _, _, expected) in cases {
        let target = result
            .targets
            .iter()
            .find(|target| target.metadata.name == name)
            .ok_or("Expected a resolved target.")?;
        let defines: Vec<_> = target.compile_groups[0]
            .defines
            .iter()
            .map(|define| &define.value)
            .collect();
        assert_eq!(
            defines,
            expected.map(BString::from).iter().collect::<Vec<_>>()
        );
        let graph_target = graph
            .targets
            .iter()
            .find(|target| target.name == name)
            .ok_or("Expected a graph target.")?;
        let invocation = graph_target
            .steps
            .iter()
            .find_map(|&step| match &graph.steps[step] {
                BuildStep::Compile { invocation, .. } => Some(invocation),
                _ => None,
            })
            .ok_or("Expected a compile step.")?;
        let definitions: Vec<_> = invocation
            .argv()
            .iter()
            .filter(|arg| arg.starts_with(b"-D"))
            .collect();
        assert_eq!(
            definitions,
            expected
                .map(|symbol| BString::from(format!("-D{symbol}")))
                .iter()
                .collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[test]
fn checks_sources_and_resolves_generated_files_in_the_binary_directory() -> TestResult {
    let mut model = project();
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.c", "generated.cpp", "header.c"],
    ))?;
    let dir = model.dir_mut(DirId::ROOT);
    dir.source_props
        .entry("/out/generated.cpp".into())
        .or_default()
        .set("GENERATED".into(), "1".into());
    dir.source_props
        .entry("/src/header.c".into())
        .or_default()
        .set("HEADER_FILE_ONLY".into(), "ON".into());
    let host = PureHost::default();
    host.seed_file(Path::new("/src/header.c"), b"")?;
    assert_eq!(
        resolve(&model, &host, &[]).expect_err("The source is missing."),
        ResolveError::Message("Cannot find source file:\n  main.c".into())
    );
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve(&model, &host, &[])?;
    assert_eq!(result.configs, [ConfigId::default()]);
    let app = &result.targets[0];
    assert_eq!(app.compile_groups.len(), 2);
    assert_eq!(app.compile_units.len(), 2);
    assert_eq!(app.compile_units[1].source.value, "/out/generated.cpp");
    assert_eq!(app.compile_groups[1].language, "CXX");
    assert_eq!(
        app.link.as_ref().map(|link| link.language.as_slice()),
        Some(b"CXX".as_slice())
    );
    Ok(())
}

#[test]
fn keeps_local_dependency_order_and_links_imported_artifacts() -> TestResult {
    let mut model = project();
    let mut imported = target("external", TargetKind::StaticLibrary, &["missing.c"]);
    imported.origin = TargetOrigin::Imported(ImportedVisibility::Global);
    imported
        .props
        .set("IMPORTED_LOCATION".into(), "/pkg/libexternal.a".into());
    model.add_target(imported)?;
    let utility = model.add_target(target("prepare", TargetKind::Utility, &[]))?;
    let mut interface = target("headers", TargetKind::InterfaceLibrary, &[]);
    interface.usage.interface_link_libraries = Some(vec![link_item("external")]);
    model.add_target(interface)?;
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.props.set("EXCLUDE_FROM_ALL".into(), "ON".into());
    app.utility_deps.push(entry("prepare"));
    app.usage.link_libraries = Some(vec![link_item("headers")]);
    model.add_target(app)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve(&model, &host, &[])?;
    assert_eq!(result.targets.len(), 3);
    let app = &result.targets[2];
    // `headers` is not in the build system and has no utilities to follow.
    assert_eq!(app.dependencies, [utility]);
    assert!(app.metadata.exclude_from_all);
    let graph = &result.graphs[0];
    let names: Vec<_> = graph
        .targets
        .iter()
        .map(|target| target.name.as_slice())
        .collect();
    assert_eq!(names, [b"prepare".as_slice(), b"app"]);
    assert_eq!(graph.targets[1].depends, [0]);
    assert!(!graph.targets[1].in_all);
    let link = app.link.as_ref().ok_or("Expected a link step.")?;
    assert_eq!(link.fragments[0].text.value, "/pkg/libexternal.a");
    Ok(())
}

fn link_build_step<'a>(graph: &'a BuildGraph, name: &str) -> Result<&'a BuildStep, &'static str> {
    graph
        .targets
        .iter()
        .find(|target| target.name == name)
        .into_iter()
        .flat_map(|target| &target.steps)
        .filter_map(|&index| graph.steps.get(index))
        .find(|step| matches!(step, BuildStep::Link { .. }))
        .ok_or("Expected a link step.")
}

fn assert_object_input(graph: &BuildGraph, name: &str, path: &BString) -> TestResult {
    let BuildStep::Link {
        inputs,
        invocations,
        ..
    } = link_build_step(graph, name)?
    else {
        return Err("Expected a link step.".into());
    };
    assert_eq!(inputs.iter().filter(|input| *input == path).count(), 1);
    assert_eq!(
        invocations
            .iter()
            .flat_map(|command| command.argv().to_vec())
            .filter(|arg| arg == path)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn target_objects_source_links_the_producer_object() -> TestResult {
    let mut model = project();
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<TARGET_OBJECTS:obj>", "main.c"],
    ))?;
    let objects_dir = model.add_directory(
        DirId::ROOT,
        "/src/lib".into(),
        "/out/lib".into(),
        backtrace(3),
    )?;
    let mut obj = target("obj", TargetKind::ObjectLibrary, &["../a.cpp"]);
    obj.dir = objects_dir;
    let obj_id = model.add_target(obj)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.cpp"), b"")?;
    host.seed_file(Path::new("/src/main.c"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let [app, obj] = result.targets.as_slice() else {
        return Err("Expected two resolved targets.".into());
    };
    assert_eq!(app.compile_units.len(), 1);
    assert_eq!(app.dependencies, [obj_id]);
    let graph = &result.graphs[0];
    assert_eq!(graph.targets[0].depends, [1]);
    assert_object_input(graph, "app", &obj.compile_units[0].object)
}

#[test]
fn unity_objects_use_shared_sources_and_config_specific_objects() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::NinjaMultiConfig);
    let mut library = target(
        "obj",
        TargetKind::ObjectLibrary,
        &["always.c", "$<$<CONFIG:Debug>:debug.c>", "separate.c"],
    );
    library.props.set("UNITY_BUILD".into(), "ON".into());
    let object_id = model.add_target(library)?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<TARGET_OBJECTS:obj>", "main.c"],
    ))?;
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/separate.c".into())
        .or_default()
        .set("COMPILE_OPTIONS".into(), "-DSEPARATE".into());
    let host = PureHost::default();
    for source in [
        "/src/always.c",
        "/src/debug.c",
        "/src/separate.c",
        "/src/main.c",
    ] {
        host.seed_file(Path::new(source), b"")?;
    }

    let configs = [ConfigId("Debug".into()), ConfigId("Release".into())];
    let result = resolve(&model, &host, &configs)?;
    let unity_file = "/out/CMakeFiles/obj.dir/Unity/unity_0_c.c";
    let content = host.read(
        Path::new(unity_file),
        wefti_host::ReadRange::All { limit: 4096 },
    )?;
    let content = String::from_utf8(content)?;
    assert!(content.contains("#include \"/src/always.c\""));
    assert!(content.contains("#if defined(CMAKE_UNITY_CONFIG_DEBUG)"));
    assert!(content.contains("#include \"/src/debug.c\""));
    assert!(!content.contains("separate.c"));
    for (config, graph) in configs.iter().zip(&result.graphs) {
        let facts = result
            .targets
            .iter()
            .find(|target| target.id == object_id && target.config == *config)
            .ok_or("Missing object library.")?;
        let [unity, separate] = facts.compile_units.as_slice() else {
            return Err("Expected one unity unit and one separate unit.".into());
        };
        assert_eq!(unity.source.value, unity_file);
        assert_eq!(
            unity.object,
            format!("CMakeFiles/obj.dir/{}/Unity/unity_0_c.c.o", config.0)
        );
        let definition = format!(
            "CMAKE_UNITY_CONFIG_{}",
            config.0.to_string().to_ascii_uppercase()
        );
        assert!(
            facts.compile_groups[unity.group]
                .defines
                .iter()
                .any(|define| define.value == definition)
        );
        assert_object_input(graph, "app", &unity.object)?;
        assert_object_input(graph, "app", &separate.object)?;
    }
    Ok(())
}

#[test]
fn direct_link_to_object_library_includes_objects_and_usage() -> TestResult {
    let mut model = project();
    let mut obj = target("obj", TargetKind::ObjectLibrary, &["a.cpp"]);
    obj.usage
        .push(UsageField::InterfaceCompileDefinitions, entry("FROM_OBJ"));
    let obj_id = model.add_target(obj)?;
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(vec![link_item("obj")]);
    model.add_target(app)?;
    let mut archive = target("archive", TargetKind::StaticLibrary, &[]);
    archive.usage.link_libraries = Some(vec![link_item("obj")]);
    model.add_target(archive)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.cpp"), b"")?;
    host.seed_file(Path::new("/src/main.c"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let [obj, app, archive] = result.targets.as_slice() else {
        return Err("Expected three resolved targets.".into());
    };
    assert_eq!(app.compile_groups[0].defines, [entry("FROM_OBJ")]);
    let graph = &result.graphs[0];
    for consumer in [app, archive] {
        assert_eq!(consumer.dependencies, [obj_id]);
        let link = consumer.link.as_ref().ok_or("Expected a link step.")?;
        assert_eq!(link.language, "CXX");
        assert!(link.fragments.is_empty());
        assert_object_input(
            graph,
            &consumer.metadata.name.to_string(),
            &obj.compile_units[0].object,
        )?;
    }
    Ok(())
}

#[test]
fn archive_commands_keep_flags_and_objects_with_full_resolved_fragments() -> TestResult {
    let mut model = project();
    let library = model.add_target(target("lib", TargetKind::StaticLibrary, &["lib.c"]))?;
    let objects = model.add_target(target("obj", TargetKind::ObjectLibrary, &["obj.c"]))?;
    let mut archive = target("archive", TargetKind::StaticLibrary, &[]);
    archive.usage.link_libraries = Some(vec![link_item("lib"), link_item("obj")]);
    archive
        .props
        .set(b"STATIC_LIBRARY_OPTIONS".into(), "-archive-flag".into());
    archive
        .usage
        .push(UsageField::LinkDirectories, entry("/lib/path"));
    model.add_target(archive)?;
    let host = PureHost::default();
    for file in ["/src/lib.c", "/src/obj.c"] {
        host.seed_file(Path::new(file), b"")?;
    }
    let result = resolve(&model, &host, &[])?;
    let [_, obj, archive] = result.targets.as_slice() else {
        return Err("Expected three resolved targets.".into());
    };
    assert_eq!(archive.dependencies, [library, objects]);
    let link = archive.link.as_ref().ok_or("Expected an archive step.")?;
    assert_eq!(
        link.fragments
            .iter()
            .map(|fragment| fragment.role)
            .collect::<Vec<_>>(),
        [
            LinkFragmentRole::Flags,
            LinkFragmentRole::LibraryPath,
            LinkFragmentRole::Libraries
        ]
    );

    let graph = &result.graphs[0];
    assert_eq!(graph.targets[2].depends, [0, 1]);
    assert_object_input(graph, "archive", &obj.compile_units[0].object)?;
    let BuildStep::Link { step, .. } = link_build_step(graph, "archive")? else {
        return Err("Expected an archive step.".into());
    };
    assert_eq!(step.fragments, link.fragments[..1]);
    Ok(())
}

#[test]
fn interface_object_library_link_requires_explicit_objects() -> TestResult {
    let mut model = project();
    let mut obj = target("obj", TargetKind::ObjectLibrary, &["a.cpp"]);
    obj.usage
        .push(UsageField::InterfaceCompileDefinitions, entry("FROM_OBJ"));
    let obj_id = model.add_target(obj)?;
    let mut iface = target("iface", TargetKind::InterfaceLibrary, &[]);
    iface.usage.interface_link_libraries = Some(vec![link_item("obj")]);
    model.add_target(iface)?;
    let mut forward = target("forward", TargetKind::InterfaceLibrary, &[]);
    forward.usage.interface_link_libraries = Some(vec![link_item("$<TARGET_OBJECTS:obj>")]);
    model.add_target(forward)?;
    for (name, interface) in [("app", "iface"), ("explicit", "forward")] {
        let mut app = target(name, TargetKind::Executable, &["main.c"]);
        app.usage.link_libraries = Some(vec![link_item(interface)]);
        model.add_target(app)?;
    }
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.cpp"), b"")?;
    host.seed_file(Path::new("/src/main.c"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let [obj, _, _, app, explicit] = result.targets.as_slice() else {
        return Err("Expected five resolved targets.".into());
    };
    let BuildStep::Link { inputs, step, .. } = link_build_step(&result.graphs[0], "app")? else {
        return Err("Expected a link step.".into());
    };
    assert_eq!(inputs, &[app.compile_units[0].object.clone()]);
    assert_eq!(step.language, "C");
    assert_eq!(app.compile_groups[0].defines, [entry("FROM_OBJ")]);
    assert!(explicit.dependencies.contains(&obj_id));
    let object = absolute_path(b"/out", &obj.compile_units[0].object);
    // An object that a link item names is an implicit input of the link step
    // and appears once on the linker command line.
    let BuildStep::Link {
        implicit_inputs,
        invocations,
        ..
    } = link_build_step(&result.graphs[0], "explicit")?
    else {
        return Err("Expected a link step.".into());
    };
    assert_eq!(
        implicit_inputs
            .iter()
            .filter(|input| *input == &object)
            .count(),
        1
    );
    assert_eq!(
        invocations
            .iter()
            .flat_map(|command| command.argv().to_vec())
            .filter(|arg| *arg == object)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn target_objects_source_supplies_the_link_language() -> TestResult {
    let mut model = project();
    let obj_id = model.add_target(target("cxx_obj", TargetKind::ObjectLibrary, &["main.cpp"]))?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<TARGET_OBJECTS:cxx_obj>"],
    ))?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.cpp"), b"")?;

    let result = resolve(&model, &host, &[])?;
    let [obj, app] = result.targets.as_slice() else {
        return Err("Expected two resolved targets.".into());
    };
    assert!(app.compile_units.is_empty());
    assert_eq!(app.dependencies, [obj_id]);
    assert_eq!(
        app.link.as_ref().map(|link| link.language.as_slice()),
        Some(b"CXX".as_slice())
    );
    assert_object_input(&result.graphs[0], "app", &obj.compile_units[0].object)
}

#[test]
fn external_object_source_is_linked_without_compilation() -> TestResult {
    let mut model = project();
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.c", "prebuilt.data"],
    ))?;
    let props = model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/prebuilt.data".into())
        .or_default();
    props.set("EXTERNAL_OBJECT".into(), "ON".into());
    props.set("LANGUAGE".into(), "CXX".into());
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    host.seed_file(Path::new("/src/prebuilt.data"), b"")?;

    let result = resolve(&model, &host, &[])?;
    assert_eq!(result.targets[0].compile_units.len(), 1);
    assert_object_input(&result.graphs[0], "app", &"/src/prebuilt.data".into())
}

#[test]
fn relative_custom_dependencies_resolve_to_source_files_or_generated_outputs() -> TestResult {
    use wefti_model::{CustomCommand, CustomCommandKind};

    let mut model = project();
    let command = |output| {
        let mut command = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::Output,
            backtrace(7),
            Default::default(),
        );
        command.outputs.push(entry(output));
        command
    };
    let mut consumer = command("result");
    consumer.depends.extend(
        [
            "source.txt",
            "both.txt",
            "generated.txt",
            "byproduct.txt",
            "missing.txt",
        ]
        .map(entry),
    );
    model.add_command(consumer)?;
    model.add_command(command("both.txt"))?;
    let mut producer = command("generated.txt");
    producer.byproducts.push(entry("byproduct.txt"));
    model.add_command(producer)?;
    model.mark_generated(DirId::ROOT, "/out/generated.txt".into());
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/generated.txt".into())
        .or_default()
        .set("GENERATED".into(), "1".into());
    let host = PureHost::default();
    for source in ["/src/source.txt", "/src/both.txt"] {
        host.seed_file(Path::new(source), b"")?;
    }

    let result = resolve(&model, &host, &[])?;
    let Some(BuildStep::Custom(recipe)) = result.graphs[0].steps.first() else {
        return Err("Expected a custom command.".into());
    };
    assert_eq!(
        recipe.depends,
        // An existing source file wins over a same-named output with an
        // unknown extension; a generated file resolves to its output.
        [
            "/src/source.txt",
            "/src/both.txt",
            "generated.txt",
            "byproduct.txt",
            "missing.txt"
        ],
    );
    Ok(())
}

#[test]
fn custom_command_outputs_and_byproducts_are_sources_across_directories() -> TestResult {
    use wefti_model::{CustomCommand, CustomCommandKind};

    let mut model = project();
    let mut policies = wefti_diag::PolicyMap::default();
    policies.set(PolicyId::new(118), PolicyStatus::New)?;
    model.dir_mut(DirId::ROOT).final_policies = Some(policies);
    let producer = model.add_directory(
        DirId::ROOT,
        "/src/gen".into(),
        "/out/gen".into(),
        backtrace(3),
    )?;
    let mut command = CustomCommand::new(
        producer,
        CustomCommandKind::Output,
        backtrace(7),
        Default::default(),
    );
    command.outputs.push(entry("generated-$<CONFIG>.cpp"));
    command.byproducts.push(entry("generated-$<CONFIG>.o"));
    command
        .depends
        .push(entry("$<IF:$<CONFIG:Debug>,input1;input2,input3>"));
    command.working_directory = Some("stage-$<CONFIG>".into());
    command.comment = Some("Generate $<CONFIG> sources".into());
    command.depfile = Some("deps-$<CONFIG>.d".into());
    command.command_lines.push(vec![
        "echo".into(),
        "$<CONFIG>".into(),
        "$<0:empty>".into(),
        "a;b".into(),
    ]);
    model.add_command(command)?;
    model.add_target(target(
        "generated",
        TargetKind::ObjectLibrary,
        &["gen/generated-$<CONFIG>.cpp"],
    ))?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<TARGET_OBJECTS:generated>", "gen/generated-$<CONFIG>.o"],
    ))?;

    let result = resolve(&model, &PureHost::default(), &[ConfigId("Debug".into())])?;
    let [generated, app] = result.targets.as_slice() else {
        return Err("Expected two resolved targets.".into());
    };
    assert_eq!(
        generated.compile_units[0].source.value,
        "/out/gen/generated-Debug.cpp"
    );
    let graph = &result.graphs[0];
    let Some(BuildStep::Custom(recipe)) = graph.steps.first() else {
        return Err("Expected the source generator.".into());
    };
    assert_eq!(recipe.depends, ["gen/input1", "gen/input2"]);
    assert_eq!(recipe.depfile, Some("gen/deps-Debug.d".into()));
    assert_eq!(recipe.comment, Some("Generate Debug sources".into()));
    assert_eq!(
        recipe.invocations[0].working_dir,
        Some("/out/gen/stage-Debug".into())
    );
    assert_eq!(
        recipe.invocations[0].argv().to_vec(),
        ["echo", "Debug", "", "a;b"]
    );
    // The dependency trace follows an output of a custom command, not a byproduct. The
    // object library owns the command, and `app` only links its objects.
    let runs_generator = |target: &crate::GraphTarget| {
        target.steps.iter().any(|&index| {
            matches!(
                &graph.steps[index],
                BuildStep::Custom(step) if step.outputs == ["gen/generated-Debug.cpp"]
            )
        })
    };
    let [generated_target, app_target] = graph.targets.as_slice() else {
        return Err("Expected two graph targets.".into());
    };
    assert!(runs_generator(generated_target));
    assert!(!runs_generator(app_target));
    assert!(app.compile_units.is_empty());
    assert_object_input(graph, "app", &generated.compile_units[0].object)?;
    assert_object_input(graph, "app", &"gen/generated-Debug.o".into())
}

#[test]
fn transitive_compile_features_raise_the_standard_when_needed() -> TestResult {
    use wefti_diag::{PolicyId, PolicyStatus};

    let mut model = project();
    for (key, value) in [
        ("CMAKE_CXX_STANDARD_DEFAULT", "17"),
        ("CMAKE_CXX_EXTENSIONS_DEFAULT", "ON"),
        ("CMAKE_C_STANDARD_DEFAULT", "90"),
        ("CMAKE_C_EXTENSIONS_DEFAULT", "ON"),
    ] {
        model
            .dir_mut(DirId::ROOT)
            .props
            .set(key.into(), value.into());
    }
    let mut features = target("features", TargetKind::InterfaceLibrary, &[]);
    features.usage.push(
        UsageField::InterfaceCompileFeatures,
        entry("cxx_std_98;cxx_std_14;c_static_assert"),
    );
    model.add_target(features)?;
    let mut bridge = target("bridge", TargetKind::InterfaceLibrary, &[]);
    bridge.usage.interface_link_libraries = Some(vec![link_item("features")]);
    model.add_target(bridge)?;

    for (name, sources, properties) in [
        (
            "explicit_cxx",
            vec!["main.cpp"],
            vec![("CXX_STANDARD", "11"), ("CXX_EXTENSIONS", "OFF")],
        ),
        ("default_cxx", vec!["main.cpp"], vec![]),
        (
            "strict_default_cxx",
            vec!["main.cpp"],
            vec![("CXX_EXTENSIONS", "OFF")],
        ),
        ("explicit_c", vec!["main.c"], vec![("C_STANDARD", "99")]),
    ] {
        let mut app = target(name, TargetKind::Executable, &sources);
        app.policies
            .policies
            .set(PolicyId::new(128), PolicyStatus::New)?;
        for (key, value) in properties {
            app.props.set(key.into(), value.into());
        }
        app.usage.link_libraries = Some(vec![link_item("bridge")]);
        model.add_target(app)?;
    }
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.cpp"), b"")?;
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve(&model, &host, &[])?;
    let graph = &result.graphs[0];
    for (name, expected) in [
        ("explicit_cxx", Some("-std=c++14")),
        ("default_cxx", None),
        ("strict_default_cxx", Some("-std=c++17")),
        ("explicit_c", Some("-std=gnu11")),
    ] {
        let invocation = graph
            .targets
            .iter()
            .find(|target| target.name == name)
            .and_then(|target| {
                target
                    .steps
                    .iter()
                    .find_map(|&index| match &graph.steps[index] {
                        BuildStep::Compile { invocation, .. } => Some(invocation),
                        _ => None,
                    })
            })
            .ok_or("Expected a compiler invocation.")?;
        let flags: Vec<_> = invocation
            .argv()
            .iter()
            .filter(|arg| arg.starts_with(b"-std="))
            .cloned()
            .collect();
        assert_eq!(
            flags,
            expected.into_iter().map(BString::from).collect::<Vec<_>>(),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn install_file_paths_use_target_artifacts_and_the_install_configuration() -> TestResult {
    let mut model = project();
    let mut library = target("png_shared", TargetKind::SharedLibrary, &["png.c"]);
    library
        .props
        .set("LIBRARY_OUTPUT_DIRECTORY_DEBUG".into(), "/out/debug".into());
    library.props.set(
        "LIBRARY_OUTPUT_DIRECTORY_RELEASE".into(),
        "/out/release".into(),
    );
    model.add_target(library)?;
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(15),
        kind: InstallKind::Files(vec![
            entry("$<TARGET_LINKER_FILE_DIR:png_shared>/libpng.dylib"),
            entry("$<$<CONFIG:Debug>:debug.txt>"),
        ]),
        options: InstallOptions {
            destination: Some("lib".into()),
            ..InstallOptions::default()
        },
    });
    let host = PureHost::default();
    host.seed_file(Path::new("/src/png.c"), b"")?;
    let configs = [ConfigId("Debug".into()), ConfigId("Release".into())];
    let result = resolve(&model, &host, &configs)?;
    let [debug, release] = result.install.actions.as_slice() else {
        return Err("Expected one install action per configuration.".into());
    };
    for (action, config, paths) in [
        (
            debug,
            "Debug",
            vec!["/out/debug/libpng.dylib", "/src/debug.txt"],
        ),
        (release, "Release", vec!["/out/release/libpng.dylib"]),
    ] {
        assert_eq!(action.configurations, [config]);
        let InstallActionKind::Files { files, .. } = &action.kind else {
            return Err("Expected a file install action.".into());
        };
        assert_eq!(files, &paths);
    }
    Ok(())
}

#[test]
fn evaluates_install_destinations_with_the_selected_configuration() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/lib.c"), b"")?;
    let library = model.add_target(target("demo", TargetKind::StaticLibrary, &["lib.c"]))?;
    model.exports.insert(
        "demo".into(),
        ExportSet {
            name: "demo".into(),
            targets: vec![library],
            install_rules: vec![0],
        },
    );
    for (kind, destination) in [
        (
            InstallKind::Targets {
                targets: vec![library],
                export: Some("demo".into()),
            },
            "$<IF:$<CONFIG:Debug>,debug/lib,/release/lib>",
        ),
        (
            InstallKind::Files(vec![entry("header.h")]),
            "headers/$<CONFIG>",
        ),
        (
            InstallKind::Programs(vec![entry("tool")]),
            "tools/$<CONFIG>",
        ),
        (
            InstallKind::Directory(vec![entry("data/")]),
            "data/$<CONFIG>",
        ),
        (
            InstallKind::Export {
                set: "demo".into(),
                namespace: "Demo::".into(),
                file: None,
                cxx_modules_directory: None,
            },
            "cmake/$<CONFIG>",
        ),
    ] {
        model.add_install(InstallRule {
            dir: DirId::ROOT,
            backtrace: backtrace(15),
            kind,
            options: InstallOptions {
                destination: Some(destination.into()),
                ..InstallOptions::default()
            },
        });
    }
    let configs = [ConfigId("Debug".into()), ConfigId("Release".into())];
    let result = resolve(&model, &host, &configs)?;
    let destinations: Vec<_> = result
        .install
        .actions
        .iter()
        .map(|action| action.destination.as_slice())
        .collect();
    assert_eq!(
        destinations,
        [
            b"debug/lib".as_slice(),
            b"/release/lib",
            b"headers/Debug",
            b"headers/Release",
            b"tools/Debug",
            b"tools/Release",
            b"data/Debug",
            b"data/Release",
            b"cmake/$<CONFIG>",
        ]
    );
    for (index, action) in result.install.actions[..8].iter().enumerate() {
        assert_eq!(action.configurations, [configs[index % 2].0.clone()]);
    }
    let exported = &result.exports[0].targets[0].config_properties;
    assert_eq!(
        exported[b"Debug".as_slice()][b"IMPORTED_LOCATION".as_slice()],
        "debug/lib/libdemo.a"
    );
    assert_eq!(
        exported[b"Release".as_slice()][b"IMPORTED_LOCATION".as_slice()],
        "/release/lib/libdemo.a"
    );

    model.installs[1].options.destination = Some("$<$<CONFIG:Debug>:headers>".into());
    let result = resolve(&model, &host, &configs[1..])?;
    assert_eq!(result.install.actions[0].destination, "/release/lib");
    assert!(result.install.actions[0].configurations.is_empty());
    assert_eq!(
        result.install.actions[1].kind,
        InstallActionKind::Code("file(INSTALL DESTINATION \"\")".into())
    );
    Ok(())
}

#[test]
fn current_directory_includes_are_local_to_the_compile_group() -> TestResult {
    let mut model = project();
    let dir = model.add_directory(
        DirId::ROOT,
        "/src/child".into(),
        "/out/child".into(),
        Default::default(),
    )?;
    let mut library = target("child", TargetKind::StaticLibrary, &["child.c"]);
    library.dir = dir;
    library
        .usage
        .push(UsageField::IncludeDirectories, entry("/src/extra"));
    library
        .usage
        .push(UsageField::IncludeDirectories, entry("/out/child/"));
    let child = model.add_target(library)?;
    let parent = model.add_target(target("parent", TargetKind::StaticLibrary, &["parent.c"]))?;
    model
        .dir_mut(dir)
        .vars
        .insert("CMAKE_INCLUDE_CURRENT_DIR".into(), "ON".into());
    let host = PureHost::default();
    host.seed_file(Path::new("/src/child/child.c"), b"")?;
    host.seed_file(Path::new("/src/parent.c"), b"")?;
    let result = resolve(&model, &host, &[ConfigId::default()])?;
    for (target, includes) in [
        (child, &["/out/child", "/src/child", "/src/extra"][..]),
        (parent, &[][..]),
    ] {
        let found = result
            .targets
            .iter()
            .find(|resolved| resolved.id == target)
            .ok_or("Missing target.")?;
        let actual: Vec<_> = found.compile_groups[0]
            .includes
            .iter()
            .map(|include| &include.path.value)
            .collect();
        assert_eq!(actual, includes);
    }
    let property = UsageResolver::new(&model).collect(
        child,
        UsageField::IncludeDirectories,
        &EvalContext::default(),
    )?;
    assert_eq!(
        property
            .entries
            .into_iter()
            .map(|entry| entry.value)
            .collect::<Vec<_>>(),
        ["/src/extra", "/out/child/"]
    );
    Ok(())
}

fn clang_scan(model: &mut ProjectModel) {
    for (key, value) in [
        ("CMAKE_CXX_COMPILER_ID", "Clang"),
        ("CMAKE_CXX_MODULE_MAP_FORMAT", "clang"),
        ("CMAKE_CXX_MODULE_MAP_FLAG", "@<MODULE_MAP_FILE>"),
        (
            "CMAKE_CXX_SCANDEP_SOURCE",
            "scan <CMAKE_CXX_COMPILER> <DEFINES> <INCLUDES> <FLAGS> <SOURCE> <DYNDEP_INTERMEDIATE_FILE> <OBJ_FILE> <DEP_FILE> <PREPROCESSED_OUTPUT_FILE>",
        ),
    ] {
        model.global.props.set(key.into(), value.into());
    }
}

fn module_set(model: &mut ProjectModel, target: TargetId, file: &str) -> TestResult {
    model.add_file_set(FileSet {
        target,
        name: "modules".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Public,
        base_dirs: vec![entry("/src/lib")],
        files: vec![entry(file)],
        props: Default::default(),
    })?;
    Ok(())
}

#[test]
fn module_diagnostic_does_not_report_the_compiler_default_as_a_requested_standard() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    host.seed_file(
        Path::new("/src/lib/example.cppm"),
        b"export module example;",
    )?;
    clang_scan(&mut model);
    model
        .global
        .props
        .set("CMAKE_CXX_STANDARD_DEFAULT".into(), "14".into());
    let mut library = target("example", TargetKind::StaticLibrary, &[]);
    library
        .policies
        .policies
        .set(PolicyId::new(128), PolicyStatus::New)?;
    let id = model.add_target(library)?;
    module_set(&mut model, id, "lib/example.cppm")?;
    assert!(resolve(&model, &host, &[]).is_err());
    let message = host.stream_bytes(wefti_host::Stream::Stderr).to_string();
    assert!(
        message
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("; no C++ standard found."),
        "{message}"
    );
    Ok(())
}

#[test]
fn lowers_clang_module_scans_and_linked_module_inputs() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    host.seed_file(
        Path::new("/src/lib/detail/math.cppm"),
        b"export module math;",
    )?;
    host.seed_file(Path::new("/src/main.cpp"), b"import math;")?;
    clang_scan(&mut model);
    let mut library = target("math", TargetKind::StaticLibrary, &[]);
    library
        .usage
        .push(UsageField::CompileFeatures, entry("cxx_std_20"));
    library
        .usage
        .push(UsageField::CompileDefinitions, entry("TEST_MODULE"));
    library
        .usage
        .push(UsageField::IncludeDirectories, entry("/src/include path"));
    library
        .props
        .set("CXX_SCAN_FOR_MODULES".into(), "OFF".into());
    let library = model.add_target(library)?;
    module_set(&mut model, library, "lib/detail/math.cppm")?;

    let mut app = target("app", TargetKind::Executable, &["main.cpp"]);
    app.usage
        .push(UsageField::CompileFeatures, entry("cxx_std_20"));
    app.usage.link_libraries = Some(vec![link_item("math")]);
    app.policies
        .policies
        .set(PolicyId::new(155), PolicyStatus::New)?;
    model.add_target(app)?;

    let result = resolve(&model, &host, &[])?;
    let producer = result.targets[0]
        .cxx_modules
        .as_ref()
        .ok_or("Missing producer module info")?;
    let consumer = result.targets[1]
        .cxx_modules
        .as_ref()
        .ok_or("Missing consumer module info")?;
    assert_eq!(producer.units[0].relative_directory, "detail");
    assert_eq!(producer.units[0].visibility, ModuleVisibility::Public);
    assert_eq!(
        consumer.linked_target_dirs,
        std::slice::from_ref(&producer.module_dir)
    );
    let graph = &result.graphs[0];
    let [scan, collate, compile, ..] = graph.targets[0].steps.as_slice() else {
        return Err("Missing module build steps".into());
    };
    let BuildStep::Scan {
        invocation,
        ddi,
        object,
        depfile,
        ..
    } = &graph.steps[*scan]
    else {
        return Err("Missing scan step".into());
    };
    assert_eq!(
        invocation.argv(),
        [
            BString::from("scan"),
            "/toolchain/c++".into(),
            "-DTEST_MODULE".into(),
            "-I/src/include path".into(),
            "-std=gnu++20".into(),
            "/src/lib/detail/math.cppm".into(),
            ddi.clone(),
            object.clone(),
            depfile.clone().ok_or("Missing scan dependency file")?,
            format!("{object}.ddi.i").into(),
        ]
    );
    assert!(
        matches!(&graph.steps[*collate], BuildStep::Collate { ddis, .. } if ddis == std::slice::from_ref(ddi))
    );
    assert!(matches!(&graph.steps[*compile], BuildStep::Compile {
        modmap: Some(map), dyndep: Some(dd), invocation, ..
    } if map == format!("{object}.modmap").as_str() && dd == &producer.dyndep
        && invocation.argv().to_vec().contains(&BString::from(format!("@{map}")))));
    assert!(graph.steps.iter().any(|step| matches!(step, BuildStep::Collate {
        target, implicit_inputs, depend_info, ..
    } if target == "app"
        && implicit_inputs == &[consumer.tdi.clone(), format!("{}/CXXModules.json", producer.module_dir).into()]
        && matches!(depend_info.as_ref(), crate::DependInfo::Cxx(info) if info.linked_target_dirs == consumer.linked_target_dirs))));
    Ok(())
}

#[test]
fn cpp20_without_a_scan_rule_only_errors_when_scanning_is_required() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.cpp"), b"int main() {}")?;
    host.seed_file(Path::new("/src/lib/math.cppm"), b"export module math;")?;
    model
        .global
        .props
        .set("CMAKE_CXX_COMPILER_ID".into(), "AppleClang".into());
    let mut app = target("app", TargetKind::Executable, &["main.cpp"]);
    app.props.set("CXX_STANDARD".into(), "20".into());
    app.policies
        .policies
        .set(PolicyId::new(155), PolicyStatus::New)?;
    let app = model.add_target(app)?;

    let result = resolve(&model, &host, &[])?;
    assert!(!result.targets[0].compile_units[0].scan);
    assert!(result.targets[0].cxx_modules.is_none());

    model
        .target_mut(app)
        .ok_or("Missing app")?
        .props
        .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    let error = resolve(&model, &host, &[]).expect_err("Explicit scanning must fail");
    assert!(
        error
            .to_string()
            .contains("compiler does not provide a way to discover the import graph")
    );

    model
        .target_mut(app)
        .ok_or("Missing app")?
        .props
        .set("CXX_SCAN_FOR_MODULES".into(), "OFF".into());
    module_set(&mut model, app, "lib/math.cppm")?;
    let error = resolve(&model, &host, &[]).expect_err("Module file sets require scanning");
    assert!(
        error
            .to_string()
            .contains("compiler does not provide a way to discover the import graph")
    );
    Ok(())
}

#[test]
fn module_scan_precedence_uses_file_set_source_target_and_policy() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    for name in ["file_set.cpp", "source.cpp", "target.cpp"] {
        host.seed_file(&Path::new("/src").join(name), b"int x;")?;
    }
    clang_scan(&mut model);
    let mut library = target(
        "library",
        TargetKind::ObjectLibrary,
        &["file_set.cpp", "source.cpp", "target.cpp"],
    );
    library.props.set("CXX_STANDARD".into(), "20".into());
    library
        .props
        .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    let library = model.add_target(library)?;
    for file in ["/src/file_set.cpp", "/src/source.cpp"] {
        model
            .dir_mut(DirId::ROOT)
            .source_props
            .entry(file.into())
            .or_default()
            .set("CXX_SCAN_FOR_MODULES".into(), "OFF".into());
    }
    let mut set = FileSet {
        target: library,
        name: "ordinary".into(),
        kind: FileSetKind::Sources,
        scope: UsageScope::Private,
        base_dirs: vec![entry("/src")],
        files: vec![entry("file_set.cpp")],
        props: Default::default(),
    };
    set.props.set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    model.add_file_set(set)?;
    let result = resolve(&model, &host, &[])?;
    assert_eq!(
        result.targets[0]
            .compile_units
            .iter()
            .map(|unit| unit.scan)
            .collect::<Vec<_>>(),
        [true, false, true]
    );

    model
        .target_mut(library)
        .ok_or("Missing target")?
        .props
        .set("CXX_STANDARD".into(), "17".into());
    let result = resolve(&model, &host, &[])?;
    assert!(
        result.targets[0]
            .compile_units
            .iter()
            .all(|unit| !unit.scan)
    );
    Ok(())
}

#[test]
fn synthesizes_std_module_target_and_bmi_install_metadata() -> TestResult {
    let mut model = project();
    let host = PureHost::default();
    clang_scan(&mut model);
    for (file, contents) in [
        ("/src/main.cpp", "import std;"),
        ("/src/lib/part.cppm", "export module part;"),
        ("/toolchain/stdlib/std.cppm", "export module std;"),
        (
            "/toolchain/modules.json",
            r#"{"version":1,"modules":[{"logical-name":"std","source-path":"stdlib/std.cppm"}]}"#,
        ),
    ] {
        host.seed_file(Path::new(file), contents.as_bytes())?;
    }
    model.global.props.set(
        "CMAKE_CXX_STDLIB_MODULES_JSON".into(),
        "/toolchain/modules.json".into(),
    );
    let mut lib = target("lib", TargetKind::StaticLibrary, &["main.cpp"]);
    lib.props.set("CXX_STANDARD".into(), "23".into());
    lib.props.set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    let lib = model.add_target(lib)?;
    module_set(&mut model, lib, "lib/part.cppm")?;
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(10),
        kind: InstallKind::Targets {
            targets: vec![lib],
            export: None,
        },
        options: InstallOptions::default(),
    });
    for (index, arg) in [
        "TARGETS",
        "lib",
        "FILE_SET",
        "modules",
        "DESTINATION",
        "include/modules",
        "CXX_MODULES_BMI",
        "DESTINATION",
        "bmi",
        "COMPONENT",
        "sdk",
        "OPTIONAL",
    ]
    .into_iter()
    .enumerate()
    {
        model
            .global
            .props
            .set(format!("_WEFTI_INSTALL_0_ARG{index}").into(), arg.into());
    }

    let result = resolve(&model, &host, &[])?;
    let std = &result.targets[1];
    assert_eq!(std.metadata.name, STD_MODULE_TARGET);
    assert!(std.metadata.generator_provided);
    let std_modules = std
        .cxx_modules
        .as_ref()
        .ok_or("Missing standard library modules")?;
    assert!(std_modules.units[0].bmi_only);
    let modules = result.targets[0]
        .cxx_modules
        .as_ref()
        .ok_or("Missing library modules")?;
    assert_eq!(
        modules.linked_target_dirs,
        ["CMakeFiles/@cmake_cxx_std.dir"]
    );
    let install = modules
        .bmi_install
        .as_ref()
        .ok_or("Missing BMI installation")?;
    assert_eq!(install.destination, "bmi");
    assert_eq!(install.component, "sdk");
    assert!(install.optional);
    assert_eq!(result.graphs[0].targets[0].depends, [1]);
    assert!(!result.graphs[0].targets[1].in_all);
    Ok(())
}

#[test]
fn xcode_embedded_artifacts_keep_the_platform_suffix_in_build_phases() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Xcode);
    model
        .global
        .props
        .set("CMAKE_OSX_SYSROOT".into(), "iphonesimulator".into());
    let mut library = target("library", TargetKind::SharedLibrary, &["core.c"]);
    library.props.set("VERSION".into(), "1.2.3".into());
    let id = model.add_target(library)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/core.c"), b"")?;
    let configs = [ConfigId("Debug".into())];
    let result = resolve_with_options(
        &model,
        &host,
        &configs,
        &ResolveOptions {
            ide: Some(ide::IdeFlavor::Xcode),
            ..ResolveOptions::default()
        },
    )?;
    let library = result.targets.iter().find(|target| target.id == id);
    let library = library.ok_or("Missing library.")?;
    assert_eq!(
        library.artifacts.file,
        Some("/out/Debug${EFFECTIVE_PLATFORM_NAME}/liblibrary.1.2.3.dylib".into())
    );
    let facts = library
        .ide
        .as_deref()
        .ok_or("Missing Xcode target facts.")?;
    assert_eq!(facts.naming.dir, "/out/Debug$(EFFECTIVE_PLATFORM_NAME)");
    Ok(())
}

#[test]
fn xcode_ide_facts_keep_raw_settings_and_resolve_apple_artifacts() -> TestResult {
    use ide::{BundleKind, IdeFlavor, IdeLinkItem, IdeSourceKind};
    use wefti_model::GeneratorKind;

    let mut model = project();
    model.generator = Some(GeneratorKind::Xcode);
    model
        .global
        .props
        .set("CMAKE_XCODE_ARCHS".into(), "arm64".into());
    model
        .global
        .props
        .set("CMAKE_C_FLAGS_DEBUG".into(), "-g".into());
    let obj = model.add_target(target("obj", TargetKind::ObjectLibrary, &["core.c"]))?;
    let mut fw = target("fw", TargetKind::SharedLibrary, &["core.c"]);
    fw.props.set("FRAMEWORK".into(), "ON".into());
    let fw = model.add_target(fw)?;
    let plain = model.add_target(target("tool", TargetKind::Executable, &["main.c"]))?;
    let archive = model.add_target(target("archive", TargetKind::StaticLibrary, &["core.c"]))?;
    let mut app = target(
        "app",
        TargetKind::Executable,
        &["main.c", "$<TARGET_OBJECTS:obj>"],
    );
    for (name, value) in [
        ("MACOSX_BUNDLE", "ON"),
        ("MACOSX_BUNDLE_GUI_IDENTIFIER", "org.example.app"),
        ("MACOSX_BUNDLE_INFO_PLIST", "Custom.plist.in"),
        ("PUBLIC_HEADER", "public.h"),
        ("RESOURCE", "image.png"),
        (
            "XCODE_ATTRIBUTE_TEST[variant=Debug][arch=arm64]",
            "debug $<CONFIG>",
        ),
        ("XCODE_ATTRIBUTE_TEST[arch=arm64]", "generic $<CONFIG>"),
        (
            "XCODE_ATTRIBUTE_FILTER[sdk=macosx*][variant=Debug]",
            "filtered",
        ),
        ("XCODE_GENERATE_SCHEME", "ON"),
        ("XCODE_SCHEME_ARGUMENTS", "an argument;second"),
        ("COMPILE_FLAGS", "-DNAME=\"two words\""),
    ] {
        app.props.set(name.into(), value.into());
    }
    for (field, value) in [
        (UsageField::CompileOptions, "-fno-common"),
        (UsageField::CompileDefinitions, "APP_$<CONFIG>"),
        (UsageField::IncludeDirectories, "/path with spaces"),
        (UsageField::IncludeDirectories, "/sdk/Kit.framework/Headers"),
        (UsageField::LinkDirectories, "/link path/$<CONFIG>"),
        (UsageField::LinkOptions, "SHELL:-exported_symbol _main"),
    ] {
        app.usage.push(field, entry(value));
    }
    app.props.set(
        "SYSTEM_INCLUDE_DIRECTORIES".into(),
        "/path with spaces".into(),
    );
    app.usage.link_libraries = Some(
        ["fw", "z", "/vendor/lib.a", "-framework Cocoa", "-pthread"]
            .into_iter()
            .map(link_item)
            .collect(),
    );
    let app = model.add_target(app)?;
    model.add_file_set(FileSet {
        target: app,
        name: "headers".into(),
        kind: FileSetKind::Headers,
        scope: UsageScope::Private,
        base_dirs: vec![entry("/src")],
        files: vec![entry("/src/file_set.h")],
        props: Default::default(),
    })?;
    let mut event = wefti_model::CustomCommand::new(
        DirId::ROOT,
        wefti_model::CustomCommandKind::TargetEvent {
            target: app,
            event: wefti_model::TargetEvent::PreLink,
        },
        Backtrace::default(),
        Default::default(),
    );
    event
        .command_lines
        .push(vec!["echo".into(), "two words $<CONFIG>".into()]);
    model.add_command(event)?;

    let source = model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/main.c".into())
        .or_default();
    source.set("COMPILE_FLAGS".into(), "-DSOURCE=\"$<CONFIG> x\"".into());
    source.set("COMPILE_OPTIONS".into(), "-Wextra".into());
    source.set("COMPILE_DEFINITIONS".into(), "SOURCE=$<CONFIG>".into());
    source.set("SOURCE_GROUP".into(), "App\\Code".into());
    let host = PureHost::default();
    for path in [
        "/src/core.c",
        "/src/main.c",
        "/src/public.h",
        "/src/file_set.h",
        "/src/image.png",
    ] {
        host.seed_file(Path::new(path), b"")?;
    }

    let configs = [ConfigId("Debug".into()), ConfigId("Release".into())];
    let result = resolve_with_options(
        &model,
        &host,
        &configs,
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(IdeFlavor::Xcode),
        },
    )?;
    let resolved = |id, config| {
        result
            .targets
            .iter()
            .find(|target| target.id == id && target.config.0 == config)
            .ok_or("Missing target.")
    };
    let debug = resolved(app, "Debug")?;
    let facts = debug.ide.as_deref().ok_or("Missing Xcode facts.")?;
    assert_eq!(result.graphs.len(), 2);
    assert_eq!(
        debug.artifacts.file,
        Some("/out/Debug/app.app/Contents/MacOS/app".into())
    );
    assert_eq!(
        resolved(plain, "Debug")?.artifacts.file,
        Some("/out/Debug/tool".into())
    );
    assert_eq!(
        resolved(archive, "Debug")?.artifacts.file,
        Some("/out/Debug/libarchive.a".into())
    );
    assert_eq!(
        resolved(fw, "Debug")?.artifacts.file,
        Some("/out/Debug/fw.framework/Versions/A/fw".into())
    );
    assert_eq!(
        resolved(fw, "Debug")?
            .ide
            .as_deref()
            .ok_or("Missing framework facts.")?
            .bundle,
        BundleKind::Framework {
            extension: "framework".into(),
            version: "A".into()
        }
    );
    assert_eq!(
        facts.bundle,
        BundleKind::App {
            extension: "app".into()
        }
    );
    assert_eq!(
        facts.info_plist,
        Some("/out/CMakeFiles/app.dir/Info.plist".into())
    );
    assert_eq!(facts.naming.dir, "/out/Debug");
    assert_eq!(facts.naming.base_name, "app");
    assert_eq!(
        facts.attributes[b"MACOSX_BUNDLE_GUI_IDENTIFIER".as_slice()],
        "org.example.app"
    );
    assert_eq!(
        facts.attributes[b"MACOSX_BUNDLE_INFO_PLIST".as_slice()],
        "Custom.plist.in"
    );
    assert_eq!(
        facts.attributes[b"XCODE_SCHEME_ARGUMENTS".as_slice()],
        "an argument;second"
    );
    assert_eq!(
        facts.attributes[b"XCODE_ATTRIBUTE_TEST[arch=arm64]".as_slice()],
        "debug Debug"
    );
    assert_eq!(
        facts.attributes[b"XCODE_ATTRIBUTE_FILTER[sdk=macosx*]".as_slice()],
        "filtered"
    );
    let release = resolved(app, "Release")?
        .ide
        .as_deref()
        .ok_or("Missing Release facts.")?;
    assert_eq!(
        release.attributes[b"XCODE_ATTRIBUTE_TEST[arch=arm64]".as_slice()],
        "generic Release"
    );
    assert!(
        !release
            .attributes
            .contains_key(b"XCODE_ATTRIBUTE_FILTER[sdk=macosx*]".as_slice())
    );

    let compile = &facts.compile[0];
    assert_eq!(
        compile
            .flags
            .iter()
            .map(|flag| flag.value.as_slice())
            .collect::<Vec<_>>(),
        [
            b"SHELL:-g".as_slice(),
            b"SHELL:-DNAME=\"two words\"",
            b"-fno-common"
        ]
    );
    assert_eq!(compile.defines[0].value, "APP_Debug");
    assert_eq!(
        compile.includes,
        [
            ide::IdeInclude {
                path: "/sdk/Kit.framework/Headers".into(),
                system: false,
                framework: false
            },
            ide::IdeInclude {
                path: "/out/Debug".into(),
                system: false,
                framework: true
            },
            ide::IdeInclude {
                path: "/path with spaces".into(),
                system: true,
                framework: false
            },
        ]
    );
    let main = facts
        .sources
        .iter()
        .find(|source| source.path == "/src/main.c")
        .ok_or("Missing main.c.")?;
    assert_eq!(main.group, "App\\Code");
    let overrides = main
        .compile
        .as_ref()
        .ok_or("Missing source compile settings.")?;
    assert_eq!(overrides.flags[0].value, "SHELL:-DSOURCE=\"Debug x\"");
    assert_eq!(overrides.flags[1].value, "-Wextra");
    assert_eq!(overrides.defines[0].value, "SOURCE=Debug");
    assert!(
        facts
            .sources
            .iter()
            .any(|source| source.path == "/src/public.h" && source.kind == IdeSourceKind::Header)
    );
    assert!(facts.sources.iter().any(|source| source.path == "/src/image.png" && source.kind == IdeSourceKind::Resource));
    assert!(facts.sources.iter().any(|source| source.path
        == "/out/build/obj.build/Debug/Objects-normal/arm64/core.o"
        && source.kind == IdeSourceKind::Object));

    assert!(facts.sources.iter().any(|source| {
        source.path == "/src/file_set.h"
            && source
                .file_set
                .as_ref()
                .is_some_and(|name| name == "headers")
            && source.kind == IdeSourceKind::Header
    }));
    assert_eq!(facts.custom.len(), 1);
    assert_eq!(facts.custom[0].phase, ide::IdeCustomPhase::PreLink);
    assert_eq!(facts.custom[0].commands[0], ["echo", "two words Debug"]);
    assert_eq!(facts.custom[0].working_dir, "/out");

    assert_eq!(
        facts
            .link_options
            .iter()
            .map(|item| item.value.as_slice())
            .collect::<Vec<_>>(),
        [b"-exported_symbol".as_slice(), b"_main".as_slice()]
    );
    assert_eq!(facts.link_directories, ["/link path/Debug"]);
    assert_eq!(
        facts.link_items,
        [
            IdeLinkItem::Target(fw),
            IdeLinkItem::Library("z".into()),
            IdeLinkItem::File("/vendor/lib.a".into()),
            IdeLinkItem::Framework("Cocoa".into()),
            IdeLinkItem::Flag("-pthread".into()),
        ]
    );
    let usage = UsageResolver::new(&model);
    assert_eq!(
        usage.target_objects(obj, &configs[0], None),
        Some("/out/build/obj.build/Debug/Objects-normal/arm64/core.o".into())
    );
    model
        .target_mut(obj)
        .ok_or("Missing object library.")?
        .props
        .set("OSX_ARCHITECTURES".into(), "arm64;x86_64".into());
    assert_eq!(
        UsageResolver::new(&model).target_objects(obj, &configs[0], None),
        Some("/out/build/obj.build/Debug/Objects-normal/$(CURRENT_ARCH)/core.o".into())
    );
    Ok(())
}

#[test]
fn visual_studio_layout_and_per_configuration_source_union() -> TestResult {
    use ide::{IdeFlavor, IdeLinkItem};
    let mut model = project();
    let obj = model.add_target(target("obj", TargetKind::ObjectLibrary, &["obj.c"]))?;
    let lib = model.add_target(target("support", TargetKind::StaticLibrary, &["lib.c"]))?;
    let dll = model.add_target(target("shared", TargetKind::SharedLibrary, &["lib.c"]))?;
    let mut app = target(
        "app",
        TargetKind::Executable,
        &[
            "main.c",
            "$<$<CONFIG:Debug>:debug.c>",
            "$<$<CONFIG:Release>:release.c>",
        ],
    );
    for (name, value) in [
        ("FOLDER", "Apps/$<CONFIG>"),
        ("VS_GLOBAL_RootNamespace", "tools"),
        ("VS_DEBUGGER_COMMAND_ARGUMENTS", "--config $<CONFIG>"),
        ("VS_DPI_AWARE", "PerMonitor"),
    ] {
        app.props.set(name.into(), value.into());
    }
    app.usage.link_libraries = Some(
        ["support", "shared", "kernel32.lib"]
            .into_iter()
            .map(link_item)
            .collect(),
    );
    let app = model.add_target(app)?;
    let host = PureHost::default();
    for path in [
        "/src/main.c",
        "/src/debug.c",
        "/src/release.c",
        "/src/lib.c",
        "/src/obj.c",
    ] {
        host.seed_file(Path::new(path), b"")?;
    }
    let result = resolve_with_options(
        &model,
        &host,
        &[ConfigId("Debug".into()), ConfigId("Release".into())],
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(IdeFlavor::VisualStudio),
        },
    )?;
    let debug = |id| {
        result
            .targets
            .iter()
            .find(|target| target.id == id && target.config.0 == "Debug")
            .ok_or("Missing Debug target.")
    };
    let facts = debug(app)?
        .ide
        .as_deref()
        .ok_or("Missing Visual Studio facts.")?;
    assert_eq!(
        debug(app)?.artifacts.file,
        Some("/out/Debug/app.exe".into())
    );
    assert_eq!(
        debug(lib)?.artifacts.file,
        Some("/out/Debug/support.lib".into())
    );
    assert_eq!(
        debug(dll)?.artifacts.file,
        Some("/out/Debug/shared.dll".into())
    );
    assert_eq!(
        debug(dll)?.artifacts.linker_file,
        Some("/out/Debug/shared.lib".into())
    );
    assert_eq!(debug(obj)?.compile_units[0].object, "obj.dir/Debug/obj.obj");
    assert_eq!(
        facts.attributes[b"VS_GLOBAL_RootNamespace".as_slice()],
        "tools"
    );
    assert_eq!(
        facts.attributes[b"VS_DEBUGGER_COMMAND_ARGUMENTS".as_slice()],
        "--config Debug"
    );
    assert_eq!(facts.attributes[b"VS_DPI_AWARE".as_slice()], "PerMonitor");
    assert_eq!(facts.attributes[b"FOLDER".as_slice()], "Apps/Debug");
    assert_eq!(
        facts.link_items,
        [
            IdeLinkItem::Target(lib),
            IdeLinkItem::Target(dll),
            IdeLinkItem::Library("kernel32.lib".into()),
        ]
    );
    for resolved in result.targets.iter().filter(|target| target.id == app) {
        let facts = resolved.ide.as_deref().ok_or("Missing source union.")?;
        assert_eq!(facts.sources.len(), 3);
        assert_eq!(facts.sources[0].path, "/src/main.c");
        assert!(facts.sources[0].excluded_configs.is_empty());
        assert_eq!(facts.sources[1].path, "/src/debug.c");
        assert_eq!(facts.sources[1].excluded_configs, ["Release"]);
        assert_eq!(facts.sources[2].path, "/src/release.c");
        assert_eq!(facts.sources[2].excluded_configs, ["Debug"]);
    }
    Ok(())
}

#[test]
fn xcode_rejects_sources_that_vary_by_configuration() -> TestResult {
    let mut model = project();
    let mut pc = target(
        "pc",
        TargetKind::Executable,
        &["main.c", "$<$<CONFIG:Debug,DebugExtra>:core.c>"],
    );
    pc.props.set("RESOURCE".into(), "image.png".into());
    model.add_target(pc)?;
    let host = PureHost::default();
    for path in ["/src/main.c", "/src/core.c"] {
        host.seed_file(Path::new(path), b"")?;
    }
    let result = resolve_with_options(
        &model,
        &host,
        &[
            ConfigId("Debug".into()),
            ConfigId("DebugExtra".into()),
            ConfigId("Release".into()),
            ConfigId("MinSizeRel".into()),
            ConfigId("RelWithDebInfo".into()),
        ],
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(ide::IdeFlavor::Xcode),
        },
    );
    assert_eq!(result.err(), Some(ResolveError::Reported(concat!(
        "Target \"pc\" has source files which vary by configuration. This is not supported by the \"Xcode\" generator.",
        "\nConfig \"Debug\":\n  /src/main.c\n  /src/core.c",
        "\nConfig \"Release\":\n  /src/main.c",
    ).into())));
    Ok(())
}

#[test]
fn default_resolve_keeps_ninja_and_make_layouts() -> TestResult {
    use wefti_model::GeneratorKind;
    let mut model = project();
    let obj = model.add_target(target("obj", TargetKind::ObjectLibrary, &["core.c"]))?;
    let mut app = target(
        "app",
        TargetKind::Executable,
        &["main.c", "$<TARGET_OBJECTS:obj>"],
    );
    app.props.set("MACOSX_BUNDLE".into(), "ON".into());
    let app = model.add_target(app)?;
    let host = PureHost::default();
    for path in ["/src/main.c", "/src/core.c"] {
        host.seed_file(Path::new(path), b"")?;
    }
    for (generator, object, artifact) in [
        (
            GeneratorKind::Ninja,
            "CMakeFiles/obj.dir/core.c.o",
            "/out/app.app/Contents/MacOS/app",
        ),
        (
            GeneratorKind::NinjaMultiConfig,
            "CMakeFiles/obj.dir/Debug/core.c.o",
            "/out/Debug/app.app/Contents/MacOS/app",
        ),
        (
            GeneratorKind::UnixMakefiles,
            "CMakeFiles/obj.dir/core.c.o",
            "/out/app.app/Contents/MacOS/app",
        ),
    ] {
        model.generator = Some(generator);
        let configs = [ConfigId("Debug".into())];
        let legacy = resolve(&model, &host, &configs)?;
        let explicit = resolve_with_options(
            &model,
            &host,
            &configs,
            &ResolveOptions {
                provenance: false,
                generator_facts: None,
                ide: None,
            },
        )?;
        assert_eq!(legacy.graphs, explicit.graphs);
        assert!(
            legacy
                .targets
                .iter()
                .chain(&explicit.targets)
                .all(|target| target.ide.is_none())
        );
        let resolved = |id| {
            legacy
                .targets
                .iter()
                .find(|target| target.id == id)
                .ok_or("Missing target.")
        };
        assert_eq!(resolved(obj)?.compile_units[0].object, object);
        assert_eq!(resolved(app)?.artifacts.file, Some(artifact.into()));
        assert!(legacy.graphs[0].steps.iter().any(|step| matches!(step,
            BuildStep::Link { inputs, .. } if inputs.iter().any(|input| input == object))));
    }
    Ok(())
}

#[test]
fn xcode_reports_configuration_with_no_sources_before_link_language_error() -> TestResult {
    let mut model = project();
    model.add_target(target(
        "pc",
        TargetKind::Executable,
        &["$<$<CONFIG:Debug>:main.c>"],
    ))?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = resolve_with_options(
        &model,
        &host,
        &[ConfigId("Debug".into()), ConfigId("Release".into())],
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(ide::IdeFlavor::Xcode),
        },
    );
    assert_eq!(result.err(), Some(ResolveError::Reported(concat!(
        "Target \"pc\" has source files which vary by configuration. This is not supported by the \"Xcode\" generator.",
        "\nConfig \"Debug\":\n  /src/main.c",
        "\nConfig \"Release\":",
    ).into())));
    Ok(())
}

#[test]
fn xcode_uses_root_object_directory_for_subdirectory_targets() -> TestResult {
    use ide::{IdeFlavor, IdeSourceKind};

    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Xcode);
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/out/sub".into(),
        Default::default(),
    )?;
    let mut obj = target("obj", TargetKind::ObjectLibrary, &["core.c"]);
    obj.dir = sub;
    obj.props
        .set("OSX_ARCHITECTURES_DEBUG".into(), "ignored".into());
    let obj = model.add_target(obj)?;
    model.add_install(InstallRule {
        dir: sub,
        backtrace: Backtrace::default(),
        kind: InstallKind::Targets {
            targets: vec![obj],
            export: None,
        },
        options: InstallOptions {
            destination: Some("lib".into()),
            ..Default::default()
        },
    });
    let app = model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.c", "$<TARGET_OBJECTS:obj>"],
    ))?;
    let host = PureHost::default();
    for path in ["/src/main.c", "/src/sub/core.c"] {
        host.seed_file(Path::new(path), b"")?;
    }
    let debug = ConfigId("Debug".into());
    for (key, value, arch) in [
        ("CMAKE_XCODE_ARCHS", "x86_64;arm64", "x86_64"),
        ("_CMAKE_APPLE_ARCHS_DEFAULT", "arm64", "arm64"),
        ("CMAKE_OSX_ARCHITECTURES", "x86_64", "x86_64"),
        ("CMAKE_OSX_SYSROOT", "/SDKs/iPhoneOS.sdk", "$(CURRENT_ARCH)"),
    ] {
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert(key.into(), value.into());
        let result = resolve_with_options(
            &model,
            &host,
            std::slice::from_ref(&debug),
            &ResolveOptions {
                provenance: false,
                generator_facts: None,
                ide: Some(IdeFlavor::Xcode),
            },
        )?;
        let object = format!("/out/build/obj.build/Debug/Objects-normal/{arch}/core.o");
        assert!(
            result
                .install
                .actions
                .iter()
                .any(|action| matches!(&action.kind,
            InstallActionKind::Files { rename: Some(name), files, .. }
            if name == b"core.o" && files.iter().any(|file| file == object.as_bytes())))
        );
        let facts = result
            .targets
            .iter()
            .find(|target| target.id == app)
            .and_then(|target| target.ide.as_deref())
            .ok_or("Missing IDE facts.")?;
        assert!(
            facts
                .sources
                .iter()
                .any(|source| source.kind == IdeSourceKind::Object && source.path == object)
        );
    }
    Ok(())
}

#[test]
fn xcode_resolves_embed_paths_and_records_per_config_diagnostic() -> TestResult {
    use ide::IdeFlavor;

    let mut model = project();
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.props.set("MACOSX_BUNDLE".into(), "ON".into());
    app.props.set(
        "XCODE_EMBED_FRAMEWORKS".into(),
        "$<1:Vendor.framework>".into(),
    );
    let app = model.add_target(app)?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let configs = [ConfigId("Debug".into())];
    let options = ResolveOptions {
        provenance: false,
        generator_facts: None,
        ide: Some(IdeFlavor::Xcode),
    };
    let result = resolve_with_options(&model, &host, &configs, &options)?;
    let facts = result
        .targets
        .iter()
        .find(|target| target.id == app)
        .and_then(|target| target.ide.as_deref())
        .ok_or("Missing IDE facts.")?;
    assert_eq!(
        facts.attributes.get(b"XCODE_EMBED_FRAMEWORKS".as_slice()),
        Some(&"Vendor.framework".into())
    );
    assert_eq!(facts.xcode_config_sensitive_embed, None);
    model.target_mut(app).ok_or("Missing target.")?.props.set(
        "XCODE_EMBED_FRAMEWORKS".into(),
        "$<$<CONFIG:Debug>:Vendor.framework>".into(),
    );
    let result = resolve_with_options(&model, &host, &configs, &options)?;
    let facts = result
        .targets
        .iter()
        .find(|target| target.id == app)
        .and_then(|target| target.ide.as_deref())
        .ok_or("Missing IDE facts.")?;
    assert_eq!(
        facts.xcode_config_sensitive_embed,
        Some(
            concat!(
                "Xcode does not support per-config XCODE_EMBED_FRAMEWORKS:",
                "\n  $<$<CONFIG:Debug>:Vendor.framework>",
                "\nspecified for target:\n  app",
            )
            .into()
        )
    );
    Ok(())
}

#[test]
fn std_module_providers_follow_effective_consumer_settings() -> TestResult {
    let mut model = project();
    clang_scan(&mut model);
    for (key, value) in [
        ("CMAKE_CXX_COMPILER_FRONTEND_VARIANT", "GNU"),
        ("CMAKE_CXX_STDLIB_MODULES_JSON", "/toolchain/modules.json"),
    ] {
        model.global.props.set(key.into(), value.into());
    }
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.cpp"), b"import std;")?;
    host.seed_file(Path::new("/toolchain/std.cppm"), b"export module std;")?;
    host.seed_file(
        Path::new("/toolchain/modules.json"),
        br#"{"version":1,"modules":[{"logical-name":"std","source-path":"std.cppm"}]}"#,
    )?;
    let mut features = target("features", TargetKind::InterfaceLibrary, &[]);
    features
        .usage
        .push(UsageField::InterfaceCompileFeatures, entry("cxx_std_23"));
    model.add_target(features)?;
    let add = |model: &mut ProjectModel, name, standard, extra, options: &[&str]| {
        let mut library = target(name, TargetKind::StaticLibrary, &["main.cpp"]);
        library
            .props
            .set("CXX_STANDARD".into(), BString::from(standard));
        library
            .props
            .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
        if extra {
            library.usage.link_libraries = Some(vec![link_item("features")]);
        }
        for flag in options {
            library.usage.push(UsageField::CompileOptions, entry(flag));
        }
        model.add_target(library)
    };
    let twenty = add(&mut model, "twenty", "20", false, &[])?;
    let transitive = add(
        &mut model,
        "transitive",
        "20",
        true,
        &["-Wall", "-isystem", "/a"],
    )?;
    let same = add(&mut model, "same", "23", false, &["-Wextra", "-I/b"])?;
    let different = add(&mut model, "different", "23", false, &["-fno-exceptions"])?;
    let result = resolve(&model, &host, &[])?;
    let module_dir = |id| -> Option<&BString> {
        result
            .targets
            .iter()
            .find(|target| target.id == id)?
            .cxx_modules
            .as_ref()?
            .linked_target_dirs
            .first()
    };
    assert!(module_dir(twenty).is_some());
    assert_eq!(module_dir(transitive), module_dir(same));
    assert_ne!(module_dir(twenty), module_dir(same));
    assert_ne!(module_dir(different), module_dir(same));
    assert_eq!(
        result
            .targets
            .iter()
            .filter(|target| target.metadata.generator_provided)
            .count(),
        3
    );
    Ok(())
}

#[test]
fn ipo_compile_flag_precedes_apple_architecture_flags() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    for (name, value) in [
        ("CMAKE_SYSTEM_NAME", "Darwin"),
        ("CMAKE_OSX_ARCHITECTURES", "arm64"),
        ("CMAKE_C_COMPILER_ID", "AppleClang"),
        ("CMAKE_C_COMPILE_OPTIONS_IPO", "-flto=thin"),
        ("CMAKE_C_STANDARD_DEFAULT", "17"),
        ("CMAKE_C23_EXTENSION_COMPILE_OPTION", "-std=gnu2x"),
        ("CMAKE_C_FLAGS", "-O3 -DNDEBUG"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    let _ = app
        .policies
        .policies
        .set(wefti_diag::PolicyId::new(69), wefti_diag::PolicyStatus::New);
    app.props
        .set("INTERPROCEDURAL_OPTIMIZATION".into(), "ON".into());
    app.props.set("C_STANDARD".into(), "23".into());
    app.props
        .set("POSITION_INDEPENDENT_CODE".into(), "ON".into());
    let app_id = model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"int main(void) { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let compile = result.graphs[0]
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Compile { invocation, .. } => Some(invocation.shell_text().to_string()),
            _ => None,
        })
        .ok_or("missing compile step")?;
    assert!(
        compile.contains("-std=gnu2x -flto=thin -arch arm64"),
        "IPO flag must precede -arch arm64:\n{compile}"
    );
    let raw = model.target(app_id).ok_or("missing app target")?;
    let resolved = result
        .targets
        .iter()
        .find(|t| t.id == app_id)
        .ok_or("missing resolved app")?;
    let mut usage = crate::usage::UsageResolver::new(&model);
    let (cm_flags, _) = crate::lower::codemodel_compile_info(
        &model,
        raw,
        &resolved.config,
        &resolved.compile_groups[0],
        &mut usage,
    )?;
    assert!(
        cm_flags
            .as_slice()
            .windows(b"-std=gnu2x -flto=thin -arch arm64".len())
            .any(|w| w == b"-std=gnu2x -flto=thin -arch arm64"),
        "codemodel flags must place IPO before -arch: {cm_flags}"
    );

    // When language flags and C_STANDARD are empty, IPO still precedes -arch with no leading space.
    model.global.props.set("CMAKE_C_FLAGS".into(), "".into());
    if let Some(raw_mut) = model.target_mut(app_id) {
        raw_mut.props.unset(b"C_STANDARD");
        raw_mut.props.unset(b"POSITION_INDEPENDENT_CODE");
    }
    let result_empty = resolve(&model, &host, &[])?;
    let raw = model.target(app_id).ok_or("missing app target")?;
    let resolved = result_empty
        .targets
        .iter()
        .find(|t| t.id == app_id)
        .ok_or("missing resolved app")?;
    let mut usage = crate::usage::UsageResolver::new(&model);
    let (cm_empty, _) = crate::lower::codemodel_compile_info(
        &model,
        raw,
        &resolved.config,
        &resolved.compile_groups[0],
        &mut usage,
    )?;
    assert_eq!(cm_empty, "-flto=thin -arch arm64");
    Ok(())
}

#[test]
fn darwin_direct_raw_framework_emits_compile_includes_and_codemodel_frameworks() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model.global.props.set(
        "CMAKE_PLATFORM_IMPLICIT_LINK_FRAMEWORK_DIRECTORIES".into(),
        "/SDK/System/Library/Frameworks;/System/Library/Frameworks".into(),
    );

    let mut base = target("base", TargetKind::StaticLibrary, &["base.c"]);
    base.usage.link_libraries = Some(vec![
        link_item("/SDK/System/Library/Frameworks/ApplicationServices.framework"),
        link_item("/System/Library/Frameworks/CoreFoundation.framework"),
        link_item("/custom/Custom.framework/Custom"),
    ]);
    base.usage.interface_link_libraries = Some(vec![
        link_item("/SDK/System/Library/Frameworks/ApplicationServices.framework"),
        link_item("/transitive/Trans.framework"),
    ]);
    let base_id = model.add_target(base)?;

    let mut consumer = target("consumer", TargetKind::Executable, &["main.c"]);
    consumer.usage.link_libraries = Some(vec![link_item("base")]);
    let consumer_id = model.add_target(consumer)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/base.c"), b"int b(void) { return 0; }\n")?;
    host.seed_file(Path::new("/src/main.c"), b"int main(void) { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;

    let compile_for = |stem: &str| -> Result<String, Box<dyn std::error::Error>> {
        result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Compile {
                    source, invocation, ..
                } if source.ends_with(stem.as_bytes()) => Some(invocation.shell_text().to_string()),
                _ => None,
            })
            .ok_or_else(|| format!("missing compile step for {stem}").into())
    };
    let base_cmd = compile_for("base.c")?;
    assert!(
        base_cmd.contains("-F/SDK/System/Library/Frameworks"),
        "direct SDK framework must emit -F in INCLUDES:\n{base_cmd}"
    );
    assert!(
        base_cmd.contains("-F/custom"),
        "direct custom framework binary must emit -F in INCLUDES:\n{base_cmd}"
    );
    assert!(
        !base_cmd.contains("-F/System/Library/Frameworks"),
        "/System/Library/Frameworks must be omitted from INCLUDES:\n{base_cmd}"
    );

    let consumer_cmd = compile_for("main.c")?;
    assert!(
        consumer_cmd.contains("-F/transitive"),
        "non-implicit transitive raw framework must emit -F in compile flags:\n{consumer_cmd}"
    );
    assert!(
        !consumer_cmd.contains("-F/SDK/System/Library/Frameworks"),
        "implicit SDK transitive raw framework must not emit -F on consumer:\n{consumer_cmd}"
    );

    let raw_base = model.target(base_id).ok_or("missing base")?;
    let res_base = result
        .targets
        .iter()
        .find(|t| t.id == base_id)
        .ok_or("missing resolved base")?;
    let mut usage = crate::usage::UsageResolver::new(&model);
    let fws = crate::lower::codemodel_frameworks(&model, raw_base, res_base, |_| None, &mut usage)?;
    let paths: Vec<_> = fws.iter().map(|fw| fw.path.value.as_slice()).collect();
    assert_eq!(
        paths,
        vec![
            b"/SDK/System/Library/Frameworks/ApplicationServices.framework".as_slice(),
            b"/System/Library/Frameworks/CoreFoundation.framework".as_slice(),
            b"/custom/Custom.framework".as_slice(),
        ]
    );

    let raw_consumer = model.target(consumer_id).ok_or("missing consumer")?;
    let res_consumer = result
        .targets
        .iter()
        .find(|t| t.id == consumer_id)
        .ok_or("missing resolved consumer")?;
    let consumer_fws = crate::lower::codemodel_frameworks(
        &model,
        raw_consumer,
        res_consumer,
        |_| None,
        &mut usage,
    )?;
    assert!(
        consumer_fws.is_empty(),
        "transitive raw frameworks do not populate consumer compileGroups.frameworks"
    );
    Ok(())
}

#[test]
fn ninja_unity_build_orders_generated_sources_without_synthetic_unity_targets() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    let mut cmd = wefti_model::CustomCommand::new(
        DirId::ROOT,
        wefti_model::CustomCommandKind::Output,
        Default::default(),
        Default::default(),
    );
    cmd.outputs
        .push(BT::new("/out/gen.c".into(), Default::default()));
    cmd.command_lines.push(vec![
        "cmake".into(),
        "-E".into(),
        "touch".into(),
        "gen.c".into(),
    ]);
    model.add_command(cmd)?;

    let mut lib = target("u", TargetKind::StaticLibrary, &["a.c", "/out/gen.c"]);
    lib.props.set("UNITY_BUILD".into(), "ON".into());
    model.add_target(lib)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"int a(void) { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let graph = &result.graphs[0];
    assert!(
        !graph
            .targets
            .iter()
            .any(|t| t.name.starts_with(b"cmake_object_order_depends_unity_")),
        "Ninja unity builds must not emit synthetic cmake_object_order_depends_unity_* targets"
    );
    assert!(
        !graph.steps.iter().any(|step| matches!(
            step,
            BuildStep::Custom(custom)
                if custom.invocations.is_empty()
                    && custom.outputs.iter().any(|o| o.ends_with(b"unity_0_c.c"))
        )),
        "Ninja unity builds must not emit phony custom edges for Unity/*.c"
    );
    let u_target = graph
        .targets
        .iter()
        .find(|t| t.name == b"u")
        .ok_or("missing target u")?;
    assert!(
        u_target.steps.iter().any(|&idx| matches!(
            graph.steps.get(idx),
            Some(BuildStep::Custom(custom)) if custom.outputs.iter().any(|o| o == "gen.c")
        )),
        "target u must keep ownership of generated source custom step"
    );
    Ok(())
}

#[test]
fn compatible_link_library_features_ignore_private_shared_dep_features() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    for (k, v) in [
        ("CMAKE_C_LINK_LIBRARY_USING_feat1_SUPPORTED", "TRUE"),
        ("CMAKE_C_LINK_LIBRARY_USING_feat1", "<LIBRARY>"),
        ("CMAKE_C_LINK_LIBRARY_USING_feat2_SUPPORTED", "TRUE"),
        ("CMAKE_C_LINK_LIBRARY_USING_feat2", "<LIBRARY>"),
    ] {
        model.global.props.set(k.into(), v.into());
    }
    let dep1 = target("dep1", TargetKind::SharedLibrary, &["empty.c"]);
    let mut dep2 = target("dep2", TargetKind::SharedLibrary, &["empty.c"]);
    dep2.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("$<LINK_LIBRARY:feat1,dep1>"));
    let mut lib1 = target("lib1", TargetKind::SharedLibrary, &["empty.c"]);
    lib1.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("$<LINK_LIBRARY:feat2,dep1,dep2>"));
    model.add_target(dep1)?;
    model.add_target(dep2)?;
    model.add_target(lib1)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/empty.c"), b"int e(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    assert!(result.targets.iter().any(|t| t.metadata.name == "lib1"));
    Ok(())
}

#[test]
fn feature_wrapped_apple_framework_uses_bundle_artifact_path() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model.global.props.set(
        "CMAKE_C_LINK_LIBRARY_USING_FRAMEWORK_SUPPORTED".into(),
        "TRUE".into(),
    );
    model.global.props.set(
        "CMAKE_C_LINK_LIBRARY_USING_FRAMEWORK".into(),
        "-framework <LIBRARY>".into(),
    );
    let mut fw = target("myfw", TargetKind::SharedLibrary, &["empty.c"]);
    fw.props.set("FRAMEWORK".into(), "TRUE".into());
    let mut app = target("app", TargetKind::Executable, &["empty.c"]);
    app.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("$<LINK_LIBRARY:FRAMEWORK,myfw>"));
    model.add_target(fw)?;
    model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/empty.c"), b"int main(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let link_inputs = result.graphs[0]
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Link { step, inputs, .. } if step.output == "app" => Some(inputs),
            _ => None,
        })
        .ok_or("missing app link step")?;
    assert!(
        link_inputs
            .iter()
            .any(|p| p == "myfw.framework/Versions/A/myfw"),
        "expected bundle framework artifact in link inputs: {link_inputs:?}"
    );
    assert!(
        !link_inputs.iter().any(|p| p.ends_with(b"libmyfw.dylib")),
        "must not add non-existent libmyfw.dylib: {link_inputs:?}"
    );
    Ok(())
}

#[test]
fn cxx_modules_synthesizes_cached_providers_for_msvc_runtime_variants() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    clang_scan(&mut model);
    for (k, v) in [
        (
            "CMAKE_MSVC_RUNTIME_LIBRARY_DEFAULT",
            "MultiThreaded$<$<CONFIG:Debug>:Debug>DLL",
        ),
        (
            "CMAKE_CXX_COMPILE_OPTIONS_MSVC_RUNTIME_LIBRARY_MultiThreaded",
            "-runtime-MultiThreaded",
        ),
        (
            "CMAKE_CXX_COMPILE_OPTIONS_MSVC_RUNTIME_LIBRARY_MultiThreadedDLL",
            "-runtime-MultiThreadedDLL",
        ),
    ] {
        model.global.props.set(k.into(), v.into());
    }
    let prov = Target::new(
        "runtime-module".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Imported(wefti_model::ImportedVisibility::Global),
        DirId::ROOT,
        backtrace(1),
        Default::default(),
    );
    let prov_id = model.add_target(prov)?;
    model.add_file_set(FileSet {
        target: prov_id,
        name: "modules".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Interface,
        base_dirs: vec![entry("/src")],
        files: vec![entry("module.cxx")],
        props: Default::default(),
    })?;

    for (name, runtime) in [
        ("mt", Some("MultiThreaded")),
        ("mtdll", Some("MultiThreadedDLL")),
        ("empty_rt", Some("")),
        ("default_rt", None),
    ] {
        let mut consumer = target(name, TargetKind::ObjectLibrary, &["main.cxx"]);
        consumer.props.set("CXX_STANDARD".into(), "20".into());
        consumer
            .props
            .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
        if let Some(rt) = runtime {
            consumer.props.set("MSVC_RUNTIME_LIBRARY".into(), rt.into());
        }
        consumer
            .usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link_item("runtime-module"));
        model.add_target(consumer)?;
    }

    let host = PureHost::default();
    host.seed_file(Path::new("/src/module.cxx"), b"export module m;\n")?;
    host.seed_file(Path::new("/src/main.cxx"), b"int main() { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let synth_targets: Vec<_> = result.graphs[0]
        .targets
        .iter()
        .filter(|t| t.name.starts_with(b"runtime-module@synth_"))
        .collect();
    // default_rt resolves to MultiThreadedDLL and reuses mtdll's cached provider -> 3 unique providers!
    assert_eq!(
        synth_targets.len(),
        3,
        "expected 3 deduplicated synthetic providers, got: {:?}",
        synth_targets.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    let mut saw_mt = false;
    let mut saw_mtdll = false;
    let mut saw_empty = false;
    for synth in synth_targets {
        let cmd = synth
            .steps
            .iter()
            .find_map(|&idx| match result.graphs[0].steps.get(idx) {
                Some(BuildStep::Compile { invocation, .. }) => {
                    Some(invocation.shell_text().to_string())
                }
                _ => None,
            })
            .ok_or("missing synthetic compile step")?;
        if cmd.contains("-runtime-MultiThreadedDLL") {
            saw_mtdll = true;
        } else if cmd.contains("-runtime-MultiThreaded") {
            saw_mt = true;
        } else {
            saw_empty = true;
        }
    }
    assert!(saw_mt && saw_mtdll && saw_empty);
    Ok(())
}

#[test]
fn msvc_system_include_respects_cmake_include_system_flag() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    for (k, v) in [
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER", "cl.exe"),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
        ("CMAKE_INCLUDE_FLAG_C", "-I"),
        ("CMAKE_INCLUDE_SYSTEM_FLAG_C", ""),
    ] {
        model.global.props.set(k.into(), v.into());
    }
    let mut dep_inc = Target::new(
        "sys_iface".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        backtrace(1),
        Default::default(),
    );
    dep_inc
        .usage
        .push(UsageField::InterfaceIncludeDirectories, entry("/sysinc"));
    dep_inc.usage.push(
        UsageField::InterfaceSystemIncludeDirectories,
        entry("/sysinc"),
    );
    model.add_target(dep_inc)?;
    let mut app = target("app", TargetKind::ObjectLibrary, &["main.c"]);
    app.usage
        .push(UsageField::IncludeDirectories, entry("/inc"));
    app.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("sys_iface"));
    model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"int main(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let cmd = result.graphs[0]
        .steps
        .iter()
        .find_map(|s| match s {
            BuildStep::Compile { invocation, .. } => Some(invocation.shell_text().to_string()),
            _ => None,
        })
        .ok_or("missing compile step")?;
    assert!(
        !cmd.contains("-isystem"),
        "MSVC must not emit -isystem: {cmd}"
    );
    assert!(
        cmd.contains("-I/sysinc"),
        "expected fallback -I for system include: {cmd}"
    );

    // When CMAKE_INCLUDE_SYSTEM_FLAG_C is set to -external:I, honor it.
    model
        .global
        .props
        .set("CMAKE_INCLUDE_SYSTEM_FLAG_C".into(), "-external:I".into());
    let result2 = resolve(&model, &host, &[])?;
    let cmd2 = result2.graphs[0]
        .steps
        .iter()
        .find_map(|s| match s {
            BuildStep::Compile { invocation, .. } => Some(invocation.shell_text().to_string()),
            _ => None,
        })
        .ok_or("missing compile step 2")?;
    assert!(
        cmd2.contains("-external:I/sysinc"),
        "expected -external:I: {cmd2}"
    );
    Ok(())
}

#[test]
fn dll_name_with_soversion_suffixes_only_runtime_dll() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Windows".into());
    model
        .global
        .props
        .set("CMAKE_SHARED_LIBRARY_NAME_WITH_VERSION".into(), "ON".into());

    let mut lib_on = target("exA", TargetKind::SharedLibrary, &["a.c"]);
    lib_on.props.set("SOVERSION".into(), "2".into());
    lib_on
        .props
        .set("DLL_NAME_WITH_SOVERSION".into(), "ON".into());

    let mut lib_fallback = target("exB", TargetKind::SharedLibrary, &["a.c"]);
    lib_fallback.props.set("SOVERSION".into(), "3".into());

    let mut lib_off = target("exC", TargetKind::SharedLibrary, &["a.c"]);
    lib_off.props.set("SOVERSION".into(), "4".into());
    lib_off
        .props
        .set("DLL_NAME_WITH_SOVERSION".into(), "OFF".into());

    model.add_target(lib_on)?;
    model.add_target(lib_fallback)?;
    model.add_target(lib_off)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"int a(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let find = |name: &str| {
        result
            .targets
            .iter()
            .find(|t| t.metadata.name == name)
            .expect("target")
    };
    assert!(
        find("exA")
            .artifacts
            .file
            .as_deref()
            .is_some_and(|p| p.ends_with(b"exA-2.dll"))
    );
    assert!(
        find("exA")
            .artifacts
            .import_file
            .as_deref()
            .is_some_and(|p| p.ends_with(b"exA.lib"))
    );
    assert!(
        find("exB")
            .artifacts
            .file
            .as_deref()
            .is_some_and(|p| p.ends_with(b"exB-3.dll"))
    );
    assert!(
        find("exC")
            .artifacts
            .file
            .as_deref()
            .is_some_and(|p| p.ends_with(b"exC.dll"))
    );
    Ok(())
}

#[test]
fn unknown_msvc_runtime_library_reports_generation_file_line_zero() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_C_COMPILER_ID".into(), "MSVC".into());
    model.global.props.set(
        "CMAKE_MSVC_RUNTIME_LIBRARY_DEFAULT".into(),
        "MultiThreadedDLL".into(),
    );
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.props
        .set("MSVC_RUNTIME_LIBRARY".into(), "BogusValue".into());
    model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"int main(void){return 0;}\n")?;
    let err = resolve(&model, &host, &[]);
    assert!(err.is_err());
    let stderr = host.stream_bytes(wefti_host::Stream::Stderr).to_string();
    assert!(
        stderr.contains("CMake Error in CMakeLists.txt:"),
        "expected generation-time CMakeLists.txt header, got:\n{stderr}"
    );
    assert!(
        stderr.contains("MSVC_RUNTIME_LIBRARY value 'BogusValue' not known for this C compiler.")
    );
    Ok(())
}

#[test]
fn object_path_max_shortens_overlong_directory_with_md5() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_OBJECT_PATH_MAX".into(), "130".into());
    let deep = "very_long_directory_one/very_long_directory_two/very_long_directory_three/very_long_directory_four/file.c";
    let lib = target("mylib", TargetKind::StaticLibrary, &[deep]);
    model.add_target(lib)?;

    let host = PureHost::default();
    host.seed_file(&Path::new("/src").join(deep), b"int f(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let obj = &result.targets[0].compile_units[0].object;
    assert!(
        !obj.windows(b"very_long_directory_one".len())
            .any(|w| w == b"very_long_directory_one"),
        "expected hashed directory portion, got: {obj}"
    );
    assert!(
        obj.ends_with(b"/file.c.o"),
        "expected filename preserved after hash dir, got: {obj}"
    );
    Ok(())
}

#[test]
fn static_archive_export_and_link_language_include_object_library_languages() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    let obj = target("cpp_objs", TargetKind::ObjectLibrary, &["obj.cpp"]);
    let mut slib = target("slib", TargetKind::StaticLibrary, &["csrc.c"]);
    slib.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("cpp_objs"));
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("slib"));
    let _obj_id = model.add_target(obj)?;
    let slib_id = model.add_target(slib)?;
    model.add_target(app)?;
    model.exports.insert(
        "slib_exp".into(),
        ExportSet {
            name: "slib_exp".into(),
            targets: vec![slib_id],
            install_rules: vec![0],
        },
    );
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(10),
        kind: InstallKind::Targets {
            targets: vec![slib_id],
            export: Some("slib_exp".into()),
        },
        options: InstallOptions {
            destination: Some("lib".into()),
            ..Default::default()
        },
    });
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(11),
        kind: InstallKind::Export {
            set: "slib_exp".into(),
            namespace: BString::default(),
            file: Some("exp.cmake".into()),
            cxx_modules_directory: None,
        },
        options: InstallOptions {
            destination: Some("lib/cmake".into()),
            ..Default::default()
        },
    });

    let host = PureHost::default();
    host.seed_file(
        Path::new("/src/obj.cpp"),
        b"extern \"C\" int f(){return 0;}\n",
    )?;
    host.seed_file(Path::new("/src/csrc.c"), b"int c(void){return 0;}\n")?;
    host.seed_file(Path::new("/src/main.c"), b"int main(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let app_link = result
        .targets
        .iter()
        .find(|t| t.metadata.name == "app")
        .and_then(|t| t.link.as_ref())
        .ok_or("missing app link")?;
    assert_eq!(app_link.language, "CXX");
    let exported = &result.exports[0].targets[0];
    let langs = exported
        .config_properties
        .values()
        .next()
        .and_then(|props| props.get(b"IMPORTED_LINK_INTERFACE_LANGUAGES".as_slice()))
        .ok_or("missing IMPORTED_LINK_INTERFACE_LANGUAGES")?;
    assert!(
        langs.windows(3).any(|w| w == b"CXX"),
        "expected CXX in static export languages: {langs}"
    );
    Ok(())
}

#[test]
fn install_public_header_evaluates_generator_expressions_per_config() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::NinjaMultiConfig);
    let mut lib = target("mylib", TargetKind::StaticLibrary, &["a.c"]);
    lib.props.set(
        "PUBLIC_HEADER".into(),
        "$<$<CONFIG:Debug>:dbg.h>;common.h;$<$<BOOL:OFF>:skipped.h>".into(),
    );
    let id = model.add_target(lib)?;
    model.add_install(wefti_model::InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(20),
        kind: wefti_model::InstallKind::Targets {
            targets: vec![id],
            export: None,
        },
        options: wefti_model::InstallOptions::default(),
    });
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"int a(void){return 0;}\n")?;
    let result = resolve(
        &model,
        &host,
        &[ConfigId("Debug".into()), ConfigId("Release".into())],
    )?;
    let debug_headers: Vec<_> = result
        .install
        .actions
        .iter()
        .filter(|a| a.configurations == [BString::from("Debug")])
        .filter_map(|a| match &a.kind {
            InstallActionKind::Files {
                file_type, files, ..
            } if file_type == b"FILE" => Some(files.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let release_headers: Vec<_> = result
        .install
        .actions
        .iter()
        .filter(|a| a.configurations == [BString::from("Release")])
        .filter_map(|a| match &a.kind {
            InstallActionKind::Files {
                file_type, files, ..
            } if file_type == b"FILE" => Some(files.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        debug_headers,
        vec![BString::from("/src/dbg.h"), BString::from("/src/common.h")]
    );
    assert_eq!(release_headers, vec![BString::from("/src/common.h")]);
    Ok(())
}

#[test]
fn ios_install_combined_emits_post_copy_action_on_xcode_ios() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Xcode);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "iOS".into());
    model
        .global
        .props
        .set("CMAKE_IOS_INSTALL_COMBINED".into(), "YES".into());
    model
        .global
        .props
        .set("XCODE_VERSION".into(), "16.0".into());
    let lib = target("foo_static", TargetKind::StaticLibrary, &["a.c"]);
    let id = model.add_target(lib)?;
    model.add_install(wefti_model::InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(25),
        kind: wefti_model::InstallKind::Targets {
            targets: vec![id],
            export: None,
        },
        options: wefti_model::InstallOptions::default(),
    });
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"int a(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[ConfigId("Debug".into())])?;
    let combined = result
        .install
        .actions
        .iter()
        .find_map(|action| match &action.kind {
            InstallActionKind::Code(code)
                if code
                    .windows(b"ios_install_combined".len())
                    .any(|w| w == b"ios_install_combined") =>
            {
                Some(code.to_string())
            }
            _ => None,
        });
    let code = combined.ok_or("missing ios_install_combined install action")?;
    assert!(code.contains("include(CMakeIOSInstallCombined)"));
    assert!(code.contains("ios_install_combined(\"foo_static\""));
    Ok(())
}

#[test]
fn cxx_modules_synthetic_key_separates_definitions_and_module_sources() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    clang_scan(&mut model);

    let mut prov = Target::new(
        "param_mod".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        DirId::ROOT,
        backtrace(1),
        Default::default(),
    );
    prov.usage.push(
        UsageField::InterfaceCompileDefinitions,
        entry("MODE=$<TARGET_PROPERTY:CUSTOM_MODE>"),
    );
    let prov_id = model.add_target(prov)?;
    model.add_file_set(FileSet {
        target: prov_id,
        name: "modules".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Interface,
        base_dirs: vec![entry("/src")],
        files: vec![entry("$<TARGET_PROPERTY:CUSTOM_MOD_SRC>")],
        props: Default::default(),
    })?;

    for (name, mode, mod_src) in [
        ("c1", "A", "mod_a.cxx"),
        ("c2", "B", "mod_a.cxx"),
        ("c3", "A", "mod_b.cxx"),
        ("c4", "A", "mod_a.cxx"),
    ] {
        let mut consumer = target(name, TargetKind::ObjectLibrary, &["main.cxx"]);
        consumer.props.set("CXX_STANDARD".into(), "20".into());
        consumer
            .props
            .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
        consumer.props.set("CUSTOM_MODE".into(), mode.into());
        consumer.props.set("CUSTOM_MOD_SRC".into(), mod_src.into());
        consumer
            .usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link_item("param_mod"));
        model.add_target(consumer)?;
    }

    let host = PureHost::default();
    host.seed_file(Path::new("/src/mod_a.cxx"), b"export module a;\n")?;
    host.seed_file(Path::new("/src/mod_b.cxx"), b"export module b;\n")?;
    host.seed_file(Path::new("/src/main.cxx"), b"int main() { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let synths: Vec<_> = result
        .targets
        .iter()
        .filter(|t| t.metadata.name.starts_with(b"param_mod@synth_"))
        .collect();
    // c1 & c4 share one provider; c2 (different def) and c3 (different module source) get distinct ones.
    assert_eq!(
        synths.len(),
        3,
        "expected 3 distinct synthetic providers, got: {:?}",
        synths.iter().map(|t| &t.metadata.name).collect::<Vec<_>>()
    );
    let has_def_b = synths.iter().any(|t| {
        t.compile_groups
            .iter()
            .any(|g| g.defines.iter().any(|d| d.value == "MODE=B"))
    });
    let has_mod_b = synths.iter().any(|t| {
        t.compile_units
            .iter()
            .any(|u| u.source.value.ends_with(b"/mod_b.cxx"))
    });
    assert!(has_def_b, "expected synthetic provider with MODE=B");
    assert!(has_mod_b, "expected synthetic provider compiling mod_b.cxx");
    Ok(())
}

#[test]
fn cxx_modules_transitive_imported_providers_wire_synthetic_dependencies() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    clang_scan(&mut model);

    let mod_b = Target::new(
        "mod_b".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        DirId::ROOT,
        backtrace(1),
        Default::default(),
    );
    let mod_b_id = model.add_target(mod_b)?;
    model.add_file_set(FileSet {
        target: mod_b_id,
        name: "modules".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Interface,
        base_dirs: vec![entry("/src")],
        files: vec![entry("b.cxx")],
        props: Default::default(),
    })?;

    let mut mod_a = Target::new(
        "mod_a".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        DirId::ROOT,
        backtrace(2),
        Default::default(),
    );
    mod_a
        .usage
        .interface_link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("mod_b"));
    let mod_a_id = model.add_target(mod_a)?;
    model.add_file_set(FileSet {
        target: mod_a_id,
        name: "modules".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Interface,
        base_dirs: vec![entry("/src")],
        files: vec![entry("a.cxx")],
        props: Default::default(),
    })?;

    let mut app = target("app", TargetKind::ObjectLibrary, &["main.cxx"]);
    app.props.set("CXX_STANDARD".into(), "20".into());
    app.props.set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    app.usage
        .link_libraries
        .get_or_insert_with(Vec::new)
        .push(link_item("mod_a"));
    model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/b.cxx"), b"export module b;\n")?;
    host.seed_file(Path::new("/src/a.cxx"), b"export module a; import b;\n")?;
    host.seed_file(
        Path::new("/src/main.cxx"),
        b"import a; int main() { return 0; }\n",
    )?;
    let result = resolve(&model, &host, &[])?;

    let synth_a = result
        .targets
        .iter()
        .find(|t| t.metadata.name == "mod_a@synth_0")
        .ok_or("missing mod_a@synth_0")?;
    let synth_b = result
        .targets
        .iter()
        .find(|t| t.metadata.name == "mod_b@synth_0")
        .ok_or("missing mod_b@synth_0")?;
    let synth_b_dir = synth_b
        .cxx_modules
        .as_ref()
        .ok_or("missing synth_b cxx_modules")?
        .module_dir
        .clone();
    let synth_a_modules = synth_a
        .cxx_modules
        .as_ref()
        .ok_or("missing synth_a cxx_modules")?;
    assert!(
        synth_a.dependencies.contains(&synth_b.id),
        "mod_a@synth_0 must depend on mod_b@synth_0: {:?}",
        synth_a.dependencies
    );
    assert!(
        synth_a_modules.linked_target_dirs.contains(&synth_b_dir),
        "mod_a@synth_0 must read mod_b@synth_0 module dir {synth_b_dir}: {:?}",
        synth_a_modules.linked_target_dirs
    );
    Ok(())
}

#[test]
fn static_archive_add_dependencies_object_library_does_not_add_cxx_language() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);

    let cxx_objs = target("cxx_objs", TargetKind::ObjectLibrary, &["obj.cpp"]);
    let mut c_archive = target("c_archive", TargetKind::StaticLibrary, &["csrc.c"]);
    // Plain build-order dependency (`add_dependencies(c_archive cxx_objs)`), NOT archived objects.
    c_archive.utility_deps.push(entry("cxx_objs"));
    model.add_target(cxx_objs)?;
    let archive_id = model.add_target(c_archive)?;

    model.exports.insert(
        "c_exp".into(),
        ExportSet {
            name: "c_exp".into(),
            targets: vec![archive_id],
            install_rules: vec![0],
        },
    );
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(10),
        kind: InstallKind::Targets {
            targets: vec![archive_id],
            export: Some("c_exp".into()),
        },
        options: InstallOptions {
            destination: Some("lib".into()),
            ..Default::default()
        },
    });
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: backtrace(11),
        kind: InstallKind::Export {
            set: "c_exp".into(),
            namespace: BString::default(),
            file: Some("c_exp.cmake".into()),
            cxx_modules_directory: None,
        },
        options: InstallOptions {
            destination: Some("lib/cmake".into()),
            ..Default::default()
        },
    });

    let host = PureHost::default();
    host.seed_file(Path::new("/src/obj.cpp"), b"int f() { return 0; }\n")?;
    host.seed_file(Path::new("/src/csrc.c"), b"int c(void) { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let exported = &result.exports[0].targets[0];
    let langs = exported
        .config_properties
        .values()
        .next()
        .and_then(|props| props.get(b"IMPORTED_LINK_INTERFACE_LANGUAGES".as_slice()))
        .ok_or("missing IMPORTED_LINK_INTERFACE_LANGUAGES")?;
    assert_eq!(
        langs.as_slice(),
        b"C",
        "add_dependencies on CXX object library must not pollute C archive languages: {langs}"
    );
    Ok(())
}

#[test]
fn object_path_max_falls_through_to_full_name_hash_when_dir_hash_still_overlong() -> TestResult {
    // Long binary dir so `<root>/<obj_dir>/<32-char-md5>/<file>.c.o` still exceeds 128,
    // forcing fallthrough to `<32-char-md5>.o`.
    let long_build = "/out/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut model = project_with_roots("/src", long_build);
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_OBJECT_PATH_MAX".into(), "128".into());
    let deep = "very_long_directory_one/very_long_directory_two/medium_file_name.c";
    let lib = target("mylib", TargetKind::StaticLibrary, &[deep]);
    model.add_target(lib)?;

    let host = PureHost::default();
    host.seed_file(&Path::new("/src").join(deep), b"int f(void){return 0;}\n")?;
    let result = resolve(&model, &host, &[])?;
    let obj = &result.targets[0].compile_units[0].object;
    let obj_dir = result.targets[0]
        .artifacts
        .object_dir
        .as_deref()
        .ok_or("missing object_dir")?;
    let rel = obj
        .strip_prefix(obj_dir.as_slice())
        .and_then(|rest| rest.strip_prefix(b"/"))
        .ok_or("object not under object_dir")?;
    assert!(
        !rel.contains(&b'/'),
        "expected full-name MD5 hash without subdir slash, got: {obj}"
    );
    assert!(
        rel.ends_with(b".o") && rel.len() == 34,
        "expected 32-char MD5 + '.o', got: {rel:?}"
    );
    assert!(
        long_build.len() + 1 + obj.len() <= 128,
        "full object path still exceeded limit 128: {long_build}/{obj}"
    );
    Ok(())
}

#[test]
fn darwin_unified_framework_includes_ordering_dedup_and_provenance() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model
        .global
        .props
        .set("CMAKE_CXX_FRAMEWORK_SEARCH_FLAG".into(), "-F".into());
    model.global.props.set(
        "CMAKE_CXX_SYSTEM_FRAMEWORK_SEARCH_FLAG".into(),
        "-iframework ".into(),
    );

    // Imported framework target without FRAMEWORK TRUE (like FindOpenGL's OpenGL::GL).
    let mut opengl = Target::new(
        "OpenGL::GL".into(),
        TargetKind::UnknownLibrary,
        TargetOrigin::Imported(ImportedVisibility::Local),
        DirId::ROOT,
        backtrace(1),
        Default::default(),
    );
    opengl.props.set(
        "IMPORTED_LOCATION".into(),
        "/SDK/System/Library/Frameworks/OpenGL.framework".into(),
    );
    opengl.usage.push(
        UsageField::InterfaceIncludeDirectories,
        BT::new(
            "/SDK/System/Library/Frameworks/OpenGL.framework".into(),
            backtrace(42),
        ),
    );
    model.add_target(opengl)?;

    let mut app = target("app", TargetKind::Executable, &["main.cpp"]);
    app.usage.push(
        UsageField::IncludeDirectories,
        BT::new("/src/include".into(), backtrace(10)),
    );
    app.usage.push(
        UsageField::IncludeDirectories,
        BT::new("/opt/sys/include".into(), backtrace(11)),
    );
    app.props.set(
        "SYSTEM_INCLUDE_DIRECTORIES".into(),
        "/opt/sys/include".into(),
    );
    app.usage.link_libraries = Some(vec![
        link_item("/SDK/System/Library/Frameworks/GLUT.framework"),
        link_item("/SDK/System/Library/Frameworks/Cocoa.framework"),
        link_item("OpenGL::GL"),
        link_item("/custom/QtCore.framework"),
    ]);
    let app_id = model.add_target(app)?;

    // Ordinary -I includes must appear before -F (harfbuzz / qtbase pattern).
    let mut hb = target("hb", TargetKind::StaticLibrary, &["hb.cpp"]);
    hb.usage.push(
        UsageField::IncludeDirectories,
        BT::new("/src/src".into(), backtrace(20)),
    );
    hb.usage.push(
        UsageField::IncludeDirectories,
        BT::new("/out/src".into(), backtrace(21)),
    );
    hb.usage.link_libraries = Some(vec![link_item(
        "/SDK/System/Library/Frameworks/ApplicationServices.framework",
    )]);
    model.add_target(hb)?;

    let host = PureHost::default();
    host.create_dir_all(Path::new("/SDK/System/Library/Frameworks/OpenGL.framework"))?;
    host.seed_file(Path::new("/src/main.cpp"), b"int main() { return 0; }\n")?;
    host.seed_file(Path::new("/src/hb.cpp"), b"int hb() { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;

    let app_res = result
        .targets
        .iter()
        .find(|t| t.id == app_id)
        .ok_or("missing app")?;
    let fws: Vec<_> = app_res.compile_groups[0]
        .includes
        .iter()
        .filter(|inc| inc.path.value.ends_with(b".framework"))
        .map(|inc| {
            (
                inc.path.value.clone(),
                inc.system,
                inc.path.backtrace.top().map(|f| f.line),
            )
        })
        .collect();
    assert_eq!(
        fws,
        vec![
            (
                BString::from("/SDK/System/Library/Frameworks/GLUT.framework"),
                false,
                None
            ),
            (
                BString::from("/SDK/System/Library/Frameworks/Cocoa.framework"),
                false,
                None
            ),
            (BString::from("/custom/QtCore.framework"), false, None),
            (
                BString::from("/SDK/System/Library/Frameworks/OpenGL.framework"),
                true,
                Some(42)
            ),
        ]
    );

    let compile_for = |stem: &str| -> Result<String, Box<dyn std::error::Error>> {
        result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Compile {
                    source, invocation, ..
                } if source.ends_with(stem.as_bytes()) => Some(invocation.shell_text().to_string()),
                _ => None,
            })
            .ok_or_else(|| format!("missing compile step for {stem}").into())
    };
    let app_cmd = compile_for("main.cpp")?;
    assert!(
        !app_cmd.contains("-F/SDK/System/Library/Frameworks"),
        "system framework parent must suppress redundant -F: {app_cmd}"
    );
    assert_eq!(
        app_cmd
            .matches("-iframework /SDK/System/Library/Frameworks")
            .count(),
        1,
        "shared SDK framework parent must be emitted once as -iframework: {app_cmd}"
    );
    let idx_i = app_cmd
        .find("-I/src/include")
        .ok_or("missing -I/src/include")?;
    let idx_ifw = app_cmd
        .find("-iframework /SDK/System/Library/Frameworks")
        .ok_or("missing -iframework")?;
    let idx_custom = app_cmd.find("-F/custom").ok_or("missing -F/custom")?;
    let idx_isys = app_cmd
        .find("-isystem /opt/sys/include")
        .ok_or("missing -isystem")?;
    assert!(
        idx_i < idx_ifw && idx_ifw < idx_custom && idx_custom < idx_isys,
        "unexpected unified include ordering: {app_cmd}"
    );

    let hb_cmd = compile_for("hb.cpp")?;
    let hb_i1 = hb_cmd.find("-I/src/src").ok_or("missing -I/src/src")?;
    let hb_i2 = hb_cmd.find("-I/out/src").ok_or("missing -I/out/src")?;
    let hb_fw = hb_cmd
        .find("-F/SDK/System/Library/Frameworks")
        .ok_or("missing -F/SDK/System/Library/Frameworks")?;
    assert!(
        hb_i1 < hb_i2 && hb_i2 < hb_fw,
        "ordinary -I flags must precede -F: {hb_cmd}"
    );
    Ok(())
}

#[test]
fn darwin_transitive_framework_target_flags_and_object_library_exclusion() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model
        .global
        .props
        .set("CMAKE_CXX_FRAMEWORK_SEARCH_FLAG".into(), "-F".into());
    model.global.props.set(
        "CMAKE_CXX_SYSTEM_FRAMEWORK_SEARCH_FLAG".into(),
        "-iframework ".into(),
    );

    let mut qt_core = target("QtCore", TargetKind::SharedLibrary, &["core.cpp"]);
    qt_core.props.set("FRAMEWORK".into(), "ON".into());
    qt_core
        .props
        .set("LIBRARY_OUTPUT_DIRECTORY".into(), "/out/lib".into());
    model.add_target(qt_core)?;

    let mut sys_fw = target("SysFw", TargetKind::SharedLibrary, &["sys.cpp"]);
    sys_fw.props.set("FRAMEWORK".into(), "ON".into());
    sys_fw.props.set("SYSTEM".into(), "ON".into());
    sys_fw
        .props
        .set("LIBRARY_OUTPUT_DIRECTORY".into(), "/sysfw".into());
    model.add_target(sys_fw)?;

    let mut bridge = Target::new(
        "bridge".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        backtrace(2),
        Default::default(),
    );
    bridge.usage.interface_link_libraries = Some(vec![link_item("QtCore"), link_item("SysFw")]);
    model.add_target(bridge)?;

    let mut plugin = target("plugin", TargetKind::ModuleLibrary, &["plugin.cpp"]);
    plugin.usage.link_libraries = Some(vec![link_item("bridge")]);
    plugin.usage.push(
        UsageField::CompileOptions,
        BT::new("-Wall".into(), backtrace(5)),
    );
    let plugin_id = model.add_target(plugin)?;

    let mut direct = target("direct", TargetKind::ModuleLibrary, &["direct.cpp"]);
    direct.usage.link_libraries = Some(vec![link_item("QtCore")]);
    model.add_target(direct)?;

    let mut obj = target("obj", TargetKind::ObjectLibrary, &["obj.cpp"]);
    obj.usage.link_libraries = Some(vec![link_item("bridge")]);
    model.add_target(obj)?;

    let host = PureHost::default();
    for file in [
        "/src/core.cpp",
        "/src/sys.cpp",
        "/src/plugin.cpp",
        "/src/direct.cpp",
        "/src/obj.cpp",
    ] {
        host.seed_file(Path::new(file), b"int f() { return 0; }\n")?;
    }
    let result = resolve(&model, &host, &[])?;

    let compile_for = |stem: &str| -> Result<String, Box<dyn std::error::Error>> {
        result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Compile {
                    source, invocation, ..
                } if source.ends_with(stem.as_bytes()) => Some(invocation.shell_text().to_string()),
                _ => None,
            })
            .ok_or_else(|| format!("missing compile step for {stem}").into())
    };
    let plugin_cmd = compile_for("plugin.cpp")?;
    assert!(
        plugin_cmd.contains("-F/out/lib -iframework /sysfw  -Wall"),
        "transitive framework dirs must appear before compile options with trailing space: {plugin_cmd}"
    );
    let raw_plugin = model.target(plugin_id).ok_or("missing plugin")?;
    let res_plugin = result
        .targets
        .iter()
        .find(|t| t.id == plugin_id)
        .ok_or("missing resolved plugin")?;
    let mut usage = crate::usage::UsageResolver::new(&model);
    let (cm_flags, _) = crate::lower::codemodel_compile_info(
        &model,
        raw_plugin,
        &res_plugin.config,
        &res_plugin.compile_groups[0],
        &mut usage,
    )?;
    assert!(
        cm_flags.ends_with(b"-F/out/lib -iframework /sysfw "),
        "codemodel flags must end with framework flags plus trailing space: {cm_flags:?}"
    );

    let direct_cmd = compile_for("direct.cpp")?;
    assert_eq!(
        direct_cmd.matches("-F/out/lib").count(),
        1,
        "direct framework target dir must not be duplicated between INCLUDES and FLAGS: {direct_cmd}"
    );

    let obj_cmd = compile_for("obj.cpp")?;
    assert!(
        !obj_cmd.contains("-F/out/lib") && !obj_cmd.contains("-iframework /sysfw"),
        "plain OBJECT library has no link information and must not emit framework FLAGS: {obj_cmd}"
    );
    Ok(())
}

#[test]
fn darwin_object_library_with_modules_or_fortran_and_c_include_dedup_for_framework_flags()
-> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model
        .global
        .props
        .set("CMAKE_C_FRAMEWORK_SEARCH_FLAG".into(), "-F".into());
    model
        .global
        .props
        .set("CMAKE_CXX_FRAMEWORK_SEARCH_FLAG".into(), "-F".into());
    model
        .global
        .props
        .set("CMAKE_Fortran_FRAMEWORK_SEARCH_FLAG".into(), "-F".into());
    model
        .global
        .props
        .set("CMAKE_CXX_STANDARD_DEFAULT".into(), "20".into());
    model.global.props.set(
        "CMAKE_CXX_SCANDEP_SOURCE".into(),
        "clang-scan-deps <SOURCE> -o <DYNDEP_FILE>".into(),
    );
    model
        .global
        .props
        .set("CMAKE_Fortran_COMPILER".into(), "gfortran".into());
    model.global.props.set(
        "CMAKE_Fortran_PREPROCESS_SOURCE".into(),
        "<CMAKE_Fortran_COMPILER> -E <SOURCE> -o <PREPROCESSED_SOURCE>".into(),
    );

    let mut fw_a = target("fw_a", TargetKind::SharedLibrary, &["a.c"]);
    fw_a.props.set("FRAMEWORK".into(), "ON".into());
    fw_a.props
        .set("LIBRARY_OUTPUT_DIRECTORY".into(), "/out/fwa".into());
    model.add_target(fw_a)?;

    let mut fw_b = target("fw_b", TargetKind::SharedLibrary, &["b.c"]);
    fw_b.props.set("FRAMEWORK".into(), "ON".into());
    fw_b.props
        .set("LIBRARY_OUTPUT_DIRECTORY".into(), "/out/fwb".into());
    model.add_target(fw_b)?;

    let mut bridge = Target::new(
        "bridge".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        backtrace(2),
        Default::default(),
    );
    bridge.usage.interface_link_libraries = Some(vec![link_item("fw_a"), link_item("fw_b")]);
    model.add_target(bridge)?;

    // Item 2: C-only framework include excludes `/out/fwa` from FLAGS for BOTH C and CXX,
    // while CXX-only framework include does NOT exclude `/out/fwb` from FLAGS.
    let mut mixed = target("mixed", TargetKind::Executable, &["mc.c", "mxx.cpp"]);
    mixed.usage.push(
        UsageField::IncludeDirectories,
        BT::new(
            "$<$<COMPILE_LANGUAGE:C>:/out/fwa/fw_a.framework>".into(),
            backtrace(10),
        ),
    );
    mixed.usage.push(
        UsageField::IncludeDirectories,
        BT::new(
            "$<$<COMPILE_LANGUAGE:CXX>:/out/fwb/fw_b.framework>".into(),
            backtrace(11),
        ),
    );
    mixed.usage.link_libraries = Some(vec![link_item("bridge")]);
    let mixed_id = model.add_target(mixed)?;

    // Item 1: OBJECT libraries with C++20 modules or Fortran DO get link-discovered `-F` flags.
    let mut mod_obj = target("mod_obj", TargetKind::ObjectLibrary, &["mod_obj.cpp"]);
    mod_obj
        .props
        .set("CXX_SCAN_FOR_MODULES".into(), "ON".into());
    mod_obj.usage.push(
        UsageField::CompileFeatures,
        BT::new("cxx_std_20".into(), backtrace(12)),
    );
    mod_obj.usage.push(
        UsageField::InterfaceCompileFeatures,
        BT::new("cxx_std_20".into(), backtrace(12)),
    );
    mod_obj.usage.link_libraries = Some(vec![link_item("bridge")]);
    let mod_obj_id = model.add_target(mod_obj)?;
    model.add_file_set(FileSet {
        target: mod_obj_id,
        name: "cxx_mods".into(),
        kind: FileSetKind::CxxModules,
        scope: UsageScope::Public,
        base_dirs: vec![BT::new("/src".into(), backtrace(12))],
        files: vec![BT::new("/src/m.cppm".into(), backtrace(12))],
        props: Default::default(),
    })?;

    let mut fortran_obj = target("fortran_obj", TargetKind::ObjectLibrary, &["sub.f90"]);
    fortran_obj.usage.link_libraries = Some(vec![link_item("bridge")]);
    let fortran_obj_id = model.add_target(fortran_obj)?;

    let host = PureHost::default();
    for file in [
        "/src/a.c",
        "/src/b.c",
        "/src/mc.c",
        "/src/mxx.cpp",
        "/src/mod_obj.cpp",
        "/src/m.cppm",
        "/src/sub.f90",
    ] {
        host.seed_file(Path::new(file), b"")?;
    }
    let result = resolve(&model, &host, &[])?;

    let mut usage = crate::usage::UsageResolver::new(&model);
    let mut cm_flags = |id: TargetId, lang: &[u8]| -> Result<BString, Box<dyn std::error::Error>> {
        let raw = model.target(id).ok_or("missing raw target")?;
        let res = result
            .targets
            .iter()
            .find(|t| t.id == id)
            .ok_or("missing resolved target")?;
        let group = res
            .compile_groups
            .iter()
            .find(|g| g.language.as_slice() == lang)
            .ok_or("missing compile group")?;
        Ok(crate::lower::codemodel_compile_info(&model, raw, &res.config, group, &mut usage)?.0)
    };

    let c_flags = cm_flags(mixed_id, b"C")?;
    let cxx_flags = cm_flags(mixed_id, b"CXX")?;
    assert!(
        !c_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwa")
            && c_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwb"),
        "C FLAGS should exclude C-include /out/fwa and include /out/fwb: {c_flags}"
    );
    assert!(
        !cxx_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwa")
            && cxx_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwb"),
        "CXX FLAGS must also deduplicate against the target's C include list: {cxx_flags}"
    );

    let mod_flags = cm_flags(mod_obj_id, b"CXX")?;
    assert!(
        mod_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwa")
            && mod_flags.as_slice().windows(10).any(|w| w == b"-F/out/fwb"),
        "OBJECT library with CXX_MODULES must emit link-discovered -F flags: {mod_flags}"
    );

    let fort_flags = cm_flags(fortran_obj_id, b"Fortran")?;
    assert!(
        fort_flags
            .as_slice()
            .windows(10)
            .any(|w| w == b"-F/out/fwa")
            && fort_flags
                .as_slice()
                .windows(10)
                .any(|w| w == b"-F/out/fwb"),
        "OBJECT library with Fortran sources must emit link-discovered -F flags: {fort_flags}"
    );
    Ok(())
}

#[test]
fn objcxx_inherits_cxx_compile_feature_unless_own_standard_is_set() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    model
        .global
        .props
        .set("CMAKE_C_STANDARD_DEFAULT".into(), "17".into());
    model
        .global
        .props
        .set("CMAKE_CXX_STANDARD_DEFAULT".into(), "14".into());
    model
        .global
        .props
        .set("CMAKE_OBJC_STANDARD_DEFAULT".into(), "17".into());
    model
        .global
        .props
        .set("CMAKE_OBJCXX_STANDARD_DEFAULT".into(), "14".into());

    let mut inherited = target("inherited", TargetKind::StaticLibrary, &["a.mm", "b.m"]);
    inherited.usage.push(
        UsageField::CompileFeatures,
        BT::new("cxx_std_17".into(), backtrace(7)),
    );
    let inherited_id = model.add_target(inherited)?;

    let mut explicit = target("explicit", TargetKind::StaticLibrary, &["c.mm"]);
    explicit.props.set("OBJCXX_STANDARD".into(), "14".into());
    explicit.usage.push(
        UsageField::CompileFeatures,
        BT::new("cxx_std_17".into(), backtrace(8)),
    );
    let explicit_id = model.add_target(explicit)?;

    let host = PureHost::default();
    for file in ["/src/a.mm", "/src/b.m", "/src/c.mm"] {
        host.seed_file(Path::new(file), b"int f() { return 0; }\n")?;
    }
    let result = resolve(&model, &host, &[])?;
    let compile_for = |stem: &str| -> Result<String, Box<dyn std::error::Error>> {
        result.graphs[0]
            .steps
            .iter()
            .find_map(|step| match step {
                BuildStep::Compile {
                    source, invocation, ..
                } if source.ends_with(stem.as_bytes()) => Some(invocation.shell_text().to_string()),
                _ => None,
            })
            .ok_or_else(|| format!("missing compile step for {stem}").into())
    };
    assert!(
        compile_for("a.mm")?.contains("-std=gnu++17"),
        "OBJCXX without own standard must inherit cxx_std_17 in Ninja flags"
    );
    assert!(
        compile_for("c.mm")?.contains("-std=gnu++14")
            && !compile_for("c.mm")?.contains("-std=gnu++17"),
        "explicit OBJCXX_STANDARD must take precedence over cxx_std_17"
    );

    let mut usage = crate::usage::UsageResolver::new(&model);
    let raw_inh = model.target(inherited_id).ok_or("missing inherited")?;
    let res_inh = result
        .targets
        .iter()
        .find(|t| t.id == inherited_id)
        .ok_or("missing resolved inherited")?;
    let objcxx_group = res_inh
        .compile_groups
        .iter()
        .find(|g| g.language == b"OBJCXX")
        .ok_or("missing OBJCXX group")?;
    let (inh_flags, inh_std) = crate::lower::codemodel_compile_info(
        &model,
        raw_inh,
        &res_inh.config,
        objcxx_group,
        &mut usage,
    )?;
    assert!(
        inh_flags
            .as_slice()
            .windows(12)
            .any(|w| w == b"-std=gnu++17"),
        "codemodel flags for OBJCXX must inherit cxx_std_17: {inh_flags}"
    );
    assert_eq!(
        inh_std.as_ref().map(|s| s.value.as_slice()),
        Some(b"17".as_slice())
    );

    let objc_group = res_inh
        .compile_groups
        .iter()
        .find(|g| g.language == b"OBJC")
        .ok_or("missing OBJC group")?;
    let (_, objc_std) = crate::lower::codemodel_compile_info(
        &model,
        raw_inh,
        &res_inh.config,
        objc_group,
        &mut usage,
    )?;
    let objc_std = objc_std.ok_or("missing OBJC languageStandard")?;
    assert_eq!(objc_std.value, "17");
    assert_eq!(objc_std.backtraces.len(), 1);
    assert!(objc_std.backtraces[0].is_empty());

    let raw_exp = model.target(explicit_id).ok_or("missing explicit")?;
    let res_exp = result
        .targets
        .iter()
        .find(|t| t.id == explicit_id)
        .ok_or("missing resolved explicit")?;
    let (exp_flags, exp_std) = crate::lower::codemodel_compile_info(
        &model,
        raw_exp,
        &res_exp.config,
        &res_exp.compile_groups[0],
        &mut usage,
    )?;
    assert!(
        exp_flags
            .as_slice()
            .windows(12)
            .any(|w| w == b"-std=gnu++14"),
        "codemodel flags for explicit OBJCXX_STANDARD must stay 14: {exp_flags}"
    );
    assert_eq!(
        exp_std.as_ref().map(|s| s.value.as_slice()),
        Some(b"14".as_slice())
    );
    Ok(())
}

#[test]
fn framework_link_library_features_clear_backtrace_while_literal_flags_keep_it() -> TestResult {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), "Darwin".into());
    for (feature, flag) in [
        ("FRAMEWORK", "-framework"),
        ("WEAK_FRAMEWORK", "-weak_framework"),
    ] {
        model.global.props.set(
            format!("CMAKE_LINK_LIBRARY_USING_{feature}_SUPPORTED").into(),
            "TRUE".into(),
        );
        model.global.props.set(
            format!("CMAKE_LINK_LIBRARY_USING_{feature}").into(),
            format!("LINKER:{flag},<LIBRARY>").into(),
        );
    }
    model.global.props.set(
        "CMAKE_LINK_LIBRARY_USING_WHOLE_ARCHIVE_SUPPORTED".into(),
        "TRUE".into(),
    );
    model.global.props.set(
        "CMAKE_LINK_LIBRARY_USING_WHOLE_ARCHIVE".into(),
        "LINKER:-force_load,<LINK_ITEM>".into(),
    );
    model.global.props.set(
        "CMAKE_LINK_LIBRARY_USING_CUSTOM_WRAP_SUPPORTED".into(),
        "TRUE".into(),
    );
    model.global.props.set(
        "CMAKE_LINK_LIBRARY_USING_CUSTOM_WRAP".into(),
        "LINKER:-force_load,<LINK_ITEM>".into(),
    );

    let mut myfw = target("MyFw", TargetKind::StaticLibrary, &["fw.c"]);
    myfw.props.set("FRAMEWORK".into(), "ON".into());
    model.add_target(myfw)?;

    let mut myfw2 = target("MyFw2", TargetKind::StaticLibrary, &["fw2.c"]);
    myfw2.props.set("FRAMEWORK".into(), "ON".into());
    model.add_target(myfw2)?;

    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    app.usage.link_libraries = Some(vec![
        LinkItem {
            text: BT::new(
                "$<LINK_LIBRARY:FRAMEWORK,CoreFoundation>".into(),
                backtrace(20),
            ),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        },
        LinkItem {
            text: BT::new("$<LINK_LIBRARY:WEAK_FRAMEWORK,Metal>".into(), backtrace(21)),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        },
        LinkItem {
            text: BT::new("-framework IOKit".into(), backtrace(22)),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        },
        LinkItem {
            text: BT::new("$<LINK_LIBRARY:WHOLE_ARCHIVE,MyFw>".into(), backtrace(23)),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        },
        LinkItem {
            text: BT::new("$<LINK_LIBRARY:CUSTOM_WRAP,MyFw2>".into(), backtrace(24)),
            lookup_dir: DirId::ROOT,
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
        },
    ]);
    let app_id = model.add_target(app)?;

    let host = PureHost::default();
    host.seed_file(Path::new("/src/fw.c"), b"int fw(void) { return 0; }\n")?;
    host.seed_file(Path::new("/src/fw2.c"), b"int fw2(void) { return 0; }\n")?;
    host.seed_file(Path::new("/src/main.c"), b"int main(void) { return 0; }\n")?;
    let result = resolve(&model, &host, &[])?;
    let app_res = result
        .targets
        .iter()
        .find(|t| t.id == app_id)
        .ok_or("missing app")?;
    let link = app_res.link.as_ref().ok_or("missing link step")?;

    let find_frag = |needle: &[u8]| {
        link.fragments
            .iter()
            .find(|f| f.text.value.as_slice() == needle)
    };
    let cf = find_frag(b"-framework CoreFoundation").ok_or("missing CoreFoundation fragment")?;
    assert!(
        cf.text.backtrace.is_empty(),
        "FRAMEWORK link feature must clear backtrace: {:?}",
        cf.text.backtrace
    );
    let metal = find_frag(b"-weak_framework Metal").ok_or("missing Metal fragment")?;
    assert!(
        metal.text.backtrace.is_empty(),
        "WEAK_FRAMEWORK link feature must clear backtrace: {:?}",
        metal.text.backtrace
    );
    let iokit = find_frag(b"-framework IOKit").ok_or("missing literal IOKit fragment")?;
    assert_eq!(
        iokit.text.backtrace.top().map(|f| f.line),
        Some(22),
        "literal -framework option must preserve backtrace"
    );
    let whole_fw = link
        .fragments
        .iter()
        .find(|f| {
            f.text.value.as_slice().windows(4).any(|w| w == b"MyFw")
                && !f.text.value.as_slice().windows(5).any(|w| w == b"MyFw2")
        })
        .ok_or("missing WHOLE_ARCHIVE framework fragment")?;
    assert_eq!(
        whole_fw.text.backtrace.top().map(|f| f.line),
        Some(23),
        "WHOLE_ARCHIVE wrapping a built framework must preserve backtrace: {whole_fw:?}"
    );
    let custom_fw = link
        .fragments
        .iter()
        .find(|f| f.text.value.as_slice().windows(5).any(|w| w == b"MyFw2"))
        .ok_or("missing CUSTOM_WRAP framework fragment")?;
    assert_eq!(
        custom_fw.text.backtrace.top().map(|f| f.line),
        Some(24),
        "custom link feature wrapping a built framework must preserve backtrace: {custom_fw:?}"
    );
    Ok(())
}

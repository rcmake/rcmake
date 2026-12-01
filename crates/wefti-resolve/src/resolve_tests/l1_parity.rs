//! Cases that CMake 4.5.1 probes pinned for build order, link lines, and flags.

use super::*;
use crate::{BuildStep, Invocation};

fn ninja_project() -> ProjectModel {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    for (name, value) in [
        ("CMAKE_OSX_ARCHITECTURES", "arm64"),
        ("CMAKE_C_COMPILE_OPTIONS_WARNING_AS_ERROR", "-Werror"),
        ("CMAKE_C_COMPILE_OPTIONS_EXPLICIT_LANGUAGE", "-x;c"),
        ("CMAKE_SHARED_MODULE_LOADER_C_FLAG", "-Wl,-bundle_loader,"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "C".into());
    model
}

fn resolve_seeded(
    model: &ProjectModel,
    sources: &[&str],
) -> Result<GenerationResult, Box<dyn std::error::Error>> {
    let host = PureHost::default();
    for source in sources {
        host.seed_file(Path::new(&format!("/src/{source}")), b"")?;
    }
    Ok(resolve(model, &host, &[])?)
}

/// The compile command of each compile step whose source ends with `source`.
fn compile_commands(result: &GenerationResult, source: &str) -> Vec<String> {
    result
        .graphs
        .iter()
        .flat_map(|graph| &graph.steps)
        .filter_map(|step| match step {
            BuildStep::Compile {
                source: path,
                invocation,
                ..
            } if path.ends_with(source.as_bytes()) => Some(shell(invocation)),
            _ => None,
        })
        .collect()
}

fn shell(invocation: &Invocation) -> String {
    String::from_utf8_lossy(&invocation.shell()).into_owned()
}

/// The command and implicit inputs of the link step of `name`.
fn link_step(result: &GenerationResult, name: &str) -> Option<(String, Vec<BString>)> {
    let graph = result.graphs.first()?;
    let target = graph.targets.iter().find(|target| target.name == name)?;
    target
        .steps
        .iter()
        .find_map(|&index| match graph.steps.get(index) {
            Some(BuildStep::Link {
                invocations,
                implicit_inputs,
                ..
            }) => Some((
                invocations.iter().map(shell).collect::<Vec<_>>().join(" "),
                implicit_inputs.clone(),
            )),
            _ => None,
        })
}

fn depends(result: &GenerationResult, id: TargetId) -> Vec<TargetId> {
    result
        .target_depends
        .direct_depends(id)
        .iter()
        .map(|depend| depend.target)
        .collect()
}

#[test]
fn warning_as_error_follows_target_options_and_precedes_source_options() -> TestResult {
    let mut model = ninja_project();
    let mut lib = target("lib", TargetKind::StaticLibrary, &["a.c"]);
    lib.props
        .set("COMPILE_WARNING_AS_ERROR".into(), "ON".into());
    lib.usage
        .push(UsageField::CompileOptions, entry("-Wno-error=unused"));
    model.add_target(lib)?;
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/a.c".into())
        .or_default()
        .set("COMPILE_OPTIONS".into(), "-Wsource".into());
    let result = resolve_seeded(&model, &["a.c"])?;
    let command = compile_commands(&result, "a.c").concat();
    assert!(
        command.contains("-Wno-error=unused -Werror -Wsource"),
        "{command}"
    );
    assert_eq!(command.matches(" -Werror").count(), 1, "{command}");
    Ok(())
}

#[test]
fn explicit_language_flag_keeps_the_space_before_the_architecture() -> TestResult {
    let mut model = ninja_project();
    let mut lib = target("lib", TargetKind::StaticLibrary, &["a.inc"]);
    lib.policies
        .policies
        .set(PolicyId::new(119), PolicyStatus::New)?;
    model.add_target(lib)?;
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/a.inc".into())
        .or_default()
        .set("LANGUAGE".into(), "C".into());
    let result = resolve_seeded(&model, &["a.inc"])?;
    let command = compile_commands(&result, "a.inc").concat();
    assert!(command.contains("-x c  -arch arm64"), "{command}");
    Ok(())
}

#[test]
fn inherited_link_directory_names_the_consumer_link_call() -> TestResult {
    let mut model = ninja_project();
    let mut lib = target("lib", TargetKind::StaticLibrary, &["a.c"]);
    lib.usage.push(
        UsageField::InterfaceLinkDirectories,
        BT::new("/some/dir".into(), backtrace(4)),
    );
    model.add_target(lib)?;
    let mut app = target("app", TargetKind::Executable, &["main.c"]);
    let mut item = link_item("lib");
    item.text.backtrace = backtrace(11);
    app.usage.link_libraries = Some(vec![item]);
    let app = model.add_target(app)?;
    let result = resolve_seeded(&model, &["a.c", "main.c"])?;
    let link = result
        .targets
        .iter()
        .find(|target| target.id == app)
        .and_then(|target| target.link.as_ref())
        .ok_or("Missing link")?;
    let fragment = link
        .fragments
        .iter()
        .find(|fragment| fragment.text.value == "-L/some/dir")
        .ok_or("Missing link directory")?;
    let lines: Vec<_> = fragment
        .text
        .backtrace
        .frames()
        .map(|frame| frame.line)
        .collect();
    assert_eq!(lines, [11]);
    Ok(())
}

#[test]
fn evaluated_target_objects_order_the_object_library() -> TestResult {
    let mut model = ninja_project();
    let nested = model.add_target(target("nested", TargetKind::ObjectLibrary, &["n.c"]))?;
    let inherited = model.add_target(target("inherited", TargetKind::ObjectLibrary, &["i.c"]))?;
    let mut interface = target("iface", TargetKind::InterfaceLibrary, &[]);
    interface.usage.push(
        UsageField::InterfaceSources,
        entry("$<TARGET_OBJECTS:inherited>"),
    );
    model.add_target(interface)?;
    let mut app = target(
        "app",
        TargetKind::Executable,
        &["main.c", "$<$<BOOL:1>:$<TARGET_OBJECTS:nested>>"],
    );
    app.usage.link_libraries = Some(vec![link_item("iface")]);
    let app = model.add_target(app)?;
    let result = resolve_seeded(&model, &["main.c", "n.c", "i.c"])?;
    assert_eq!(depends(&result, app), [nested, inherited]);
    let ordered: Vec<_> = result
        .target_depends
        .order_dependencies(&model, app)
        .map(|item| item.target)
        .collect();
    assert_eq!(ordered, [nested, inherited]);
    Ok(())
}

#[test]
fn only_a_module_links_an_executable_that_exports_symbols() -> TestResult {
    let mut model = ninja_project();
    let mut host_exe = target("host", TargetKind::Executable, &["main.c"]);
    host_exe.props.set("ENABLE_EXPORTS".into(), "ON".into());
    model.add_target(host_exe)?;
    for (name, kind) in [
        ("plugin", TargetKind::ModuleLibrary),
        ("shared", TargetKind::SharedLibrary),
        ("tool", TargetKind::Executable),
    ] {
        let mut consumer = target(name, kind, &["a.c"]);
        consumer.usage.link_libraries = Some(vec![link_item("host")]);
        model.add_target(consumer)?;
    }
    let result = resolve_seeded(&model, &["main.c", "a.c"])?;
    let (command, implicit) = link_step(&result, "plugin").ok_or("Missing plugin")?;
    assert!(command.contains(" -Wl,-bundle_loader,host"), "{command}");
    assert!(implicit.contains(&"host".into()), "{implicit:?}");
    for name in ["shared", "tool"] {
        let (command, implicit) = link_step(&result, name).ok_or("Missing consumer")?;
        assert!(!command.contains("host"), "{command}");
        assert!(!implicit.contains(&"host".into()), "{implicit:?}");
    }
    Ok(())
}

#[test]
fn verification_targets_keep_the_original_target_as_a_dependency() -> TestResult {
    let mut model = ninja_project();
    let mut lib = target("lib", TargetKind::StaticLibrary, &["a.c"]);
    for property in ["VERIFY_INTERFACE_HEADER_SETS", "VERIFY_PRIVATE_HEADER_SETS"] {
        lib.props.set(property.into(), "ON".into());
    }
    let lib = model.add_target(lib)?;
    for (name, scope) in [
        ("HEADERS", UsageScope::Public),
        ("private_headers", UsageScope::Private),
    ] {
        model.add_file_set(FileSet {
            target: lib,
            name: name.into(),
            kind: FileSetKind::Headers,
            scope,
            base_dirs: vec![entry("/src")],
            files: vec![entry(&format!("/src/{name}.h"))],
            props: Default::default(),
        })?;
    }
    let result = resolve_seeded(&model, &["a.c", "HEADERS.h", "private_headers.h"])?;
    let verified = result.resolved_model.as_deref().ok_or("Missing model")?;
    for side in ["private", "interface"] {
        let name = format!("lib_verify_{side}_header_sets");
        let id = verified
            .find_target(DirId::ROOT, name.as_bytes())
            .ok_or("Missing verification target")?;
        let resolved = result
            .targets
            .iter()
            .find(|target| target.id == id)
            .ok_or("Missing resolved target")?;
        assert_eq!(resolved.dependencies, [lib], "{name}");
        let graph = result.graphs.first().ok_or("Missing graph")?;
        let built = graph
            .targets
            .iter()
            .find(|target| target.name == name.as_str())
            .ok_or("Missing graph target")?;
        let linked: Vec<_> = built
            .depends
            .iter()
            .filter_map(|&index| graph.targets.get(index))
            .map(|target| target.name.clone())
            .collect();
        assert_eq!(linked, ["lib"], "{name}");
    }
    Ok(())
}

#[test]
fn unity_sources_list_languages_in_reverse_generation_order() -> TestResult {
    let mut model = ninja_project();
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "C;CXX".into());
    let mut app = target("app", TargetKind::Executable, &["a.c", "b.cpp"]);
    app.props.set("UNITY_BUILD".into(), "ON".into());
    model.add_target(app)?;
    let result = resolve_seeded(&model, &["a.c", "b.cpp"])?;
    let units: Vec<_> = result
        .targets
        .iter()
        .flat_map(|target| &target.compile_units)
        .map(|unit| {
            let source = unit.source.value.to_string();
            source.rsplit('/').next().unwrap_or_default().to_owned()
        })
        .collect();
    assert_eq!(units, ["unity_0_cxx.cxx", "unity_0_c.c"]);
    Ok(())
}

#[test]
fn toolchains_come_from_the_enabled_compiler_variables() -> TestResult {
    let mut model = ninja_project();
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "C;CXX".into());
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/out/sub".into(),
        backtrace(2),
    )?;
    for (name, value) in [
        ("CMAKE_CXX_COMPILER", "/sub/c++"),
        ("CMAKE_C_COMPILER", "/sub/cc"),
        ("CMAKE_Fortran_COMPILER", "/sub/fc"),
    ] {
        model.dir_mut(sub).vars.insert(name.into(), value.into());
    }
    model.global.props.set("CMAKE_C_COMPILER".into(), "".into());
    let metadata = crate::lower::collect_metadata(&model);
    let languages: Vec<_> = metadata
        .toolchains
        .keys()
        .map(|language| language.to_string())
        .collect();
    assert_eq!(languages, ["CXX", "C"]);
    Ok(())
}

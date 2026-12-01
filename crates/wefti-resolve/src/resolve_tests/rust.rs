use super::*;

/// Return a project with the C and Rust languages of CMake's experimental Rust
/// support (`CMakeRustInformation.cmake`).
fn rust_project() -> ProjectModel {
    let mut model = project();
    model.generator = Some(wefti_model::GeneratorKind::Ninja);
    for (name, value) in [
        ("ENABLED_LANGUAGES", "C;Rust"),
        ("CMAKE_C_SOURCE_FILE_EXTENSIONS", "c"),
        ("CMAKE_Rust_SOURCE_FILE_EXTENSIONS", "rs"),
        ("CMAKE_Rust_COMPILER", "/toolchain/rustc"),
        ("CMAKE_Rust_LINKER_PREFERENCE", "60"),
        ("CMAKE_Rust_EMIT_link_OUTPUT_EXTENSION", ".rlib"),
        ("CMAKE_C_COMPILE_OBJECT", "cc -o <OBJECT> -c <SOURCE>"),
        (
            "CMAKE_Rust_COMPILE_OBJECT",
            "rustc --emit=<RUST_EMIT> -o <OBJECT> <SOURCE>",
        ),
        (
            "CMAKE_Rust_LINK_EXECUTABLE",
            "rustc --crate-type=bin <RUST_LINK_CRATES> <RUST_NATIVE_OBJECTS> -o <TARGET> <RUST_MAIN_CRATE_ROOT>",
        ),
        (
            "CMAKE_Rust_CREATE_SHARED_LIBRARY",
            "rustc --crate-type=cdylib <RUST_LINK_CRATES> <RUST_NATIVE_OBJECTS> -o <TARGET> <RUST_MAIN_CRATE_ROOT>",
        ),
        (
            "CMAKE_Rust_CREATE_STATIC_LIBRARY",
            "rustc --crate-type=staticlib <RUST_LINK_CRATES> <RUST_NATIVE_OBJECTS> -o <TARGET> <RUST_MAIN_CRATE_ROOT>",
        ),
        ("CMAKE_SHARED_LIBRARY_PREFIX", "lib"),
        ("CMAKE_SHARED_LIBRARY_SUFFIX", ".dylib"),
        ("CMAKE_STATIC_LIBRARY_PREFIX", "lib"),
        ("CMAKE_STATIC_LIBRARY_SUFFIX", ".a"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    model
}

/// Resolve one target and return its link language, its compiled sources, and
/// its link command.
fn resolve_one(
    model: &ProjectModel,
    host: &PureHost,
    name: &str,
) -> Result<(BString, Vec<BString>, String), Box<dyn std::error::Error>> {
    resolve_one_in(model, host, name, &[])
}

/// [`resolve_one`] for the configurations `configs`.
fn resolve_one_in(
    model: &ProjectModel,
    host: &PureHost,
    name: &str,
    configs: &[ConfigId],
) -> Result<(BString, Vec<BString>, String), Box<dyn std::error::Error>> {
    let result = resolve(model, host, configs)?;
    let resolved = result
        .targets
        .iter()
        .find(|target| target.metadata.name == name)
        .ok_or("Expected the target.")?;
    let link = resolved.link.as_ref().ok_or("Expected a link step.")?;
    let sources = resolved
        .compile_units
        .iter()
        .map(|unit| unit.source.value.clone())
        .collect();
    let BuildStep::Link { invocations, .. } = link_build_step(&result.graphs[0], name)? else {
        return Err("Expected a link build step.".into());
    };
    let command = invocations
        .iter()
        .map(|invocation| {
            if invocation.shell().is_empty() {
                invocation
                    .argv()
                    .iter()
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                String::from_utf8_lossy(&invocation.shell()).into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok((link.language.clone(), sources, command))
}

#[test]
fn single_file_rust_targets_link_with_the_rust_main_crate_root() -> TestResult {
    for (kind, source, crate_type) in [
        (TargetKind::Executable, "main.rs", "--crate-type=bin"),
        (TargetKind::SharedLibrary, "lib.rs", "--crate-type=cdylib"),
        (
            TargetKind::StaticLibrary,
            "lib.rs",
            "--crate-type=staticlib",
        ),
    ] {
        let mut model = rust_project();
        let host = PureHost::default();
        host.seed_file(Path::new(&format!("/src/{source}")), b"")?;
        model.add_target(target("t", kind, &[source]))?;
        let (language, sources, command) = resolve_one(&model, &host, "t")?;
        assert_eq!(language, "Rust", "{kind:?}");
        // The link step compiles the main crate root, so it has no compile unit.
        assert!(sources.is_empty(), "{kind:?}: {sources:?}");
        assert!(command.contains(crate_type), "{kind:?}: {command}");
        assert!(
            command.ends_with(&format!("/src/{source}")),
            "{kind:?}: {command}"
        );
    }
    Ok(())
}

#[test]
fn mixed_rust_and_c_executable_links_as_rust() -> TestResult {
    let mut model = rust_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.rs"), b"")?;
    host.seed_file(Path::new("/src/helper.c"), b"")?;
    model.add_target(target(
        "mix",
        TargetKind::Executable,
        &["main.rs", "helper.c"],
    ))?;
    let (language, sources, command) = resolve_one(&model, &host, "mix")?;
    // `CMAKE_Rust_LINKER_PREFERENCE` (60) is higher than the C preference.
    assert_eq!(language, "Rust");
    assert_eq!(sources, [BString::from("/src/helper.c")]);
    assert!(command.starts_with("rustc --crate-type=bin"), "{command}");
    assert!(command.contains("-Clink-arg="), "{command}");
    assert!(command.ends_with("/src/main.rs"), "{command}");
    Ok(())
}

#[test]
fn rust_main_crate_root_compiles_once_with_a_second_spelling() -> TestResult {
    let mut model = rust_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.rs"), b"")?;
    host.seed_file(Path::new("/src/util.rs"), b"")?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.rs", "./main.rs", "util.rs"],
    ))?;
    let (language, sources, command) = resolve_one(&model, &host, "app")?;
    assert_eq!(language, "Rust");
    // Only the crate that is not the main crate root compiles into an rlib.
    assert_eq!(sources, [BString::from("/src/util.rs")]);
    assert!(command.contains("--extern=util="), "{command}");
    Ok(())
}

#[test]
fn generated_rust_main_crate_root_resolves_in_the_build_tree() -> TestResult {
    let mut model = rust_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/util.rs"), b"")?;
    host.seed_file(Path::new("/out/gen.rs"), b"")?;
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/out/gen.rs".into())
        .or_default()
        .set("GENERATED".into(), "1".into());
    let mut app = target("app", TargetKind::Executable, &["util.rs", "gen.rs"]);
    app.props
        .set("Rust_MAIN_CRATE_ROOT".into(), "gen.rs".into());
    model.add_target(app)?;
    let (language, sources, command) = resolve_one(&model, &host, "app")?;
    assert_eq!(language, "Rust");
    assert_eq!(sources, [BString::from("/src/util.rs")]);
    assert!(command.ends_with("gen.rs"), "{command}");
    assert!(!command.contains("/src/gen.rs"), "{command}");
    Ok(())
}

/// Return [`rust_project`] with a C link rule.
fn rust_and_c_project() -> ProjectModel {
    let mut model = rust_project();
    model.global.props.set(
        "CMAKE_C_LINK_EXECUTABLE".into(),
        "cc <OBJECTS> -o <TARGET>".into(),
    );
    model
}

/// Set the source property `name` of `/src/<source>` to `value`.
fn set_source_property(model: &mut ProjectModel, source: &str, name: &str, value: &str) {
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry(format!("/src/{source}").into())
        .or_default()
        .set(name.into(), value.into());
}

#[test]
fn header_only_rust_source_does_not_make_a_c_executable_link_as_rust() -> TestResult {
    let mut model = rust_and_c_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    host.seed_file(Path::new("/src/notes.rs"), b"")?;
    // An explicit `LANGUAGE` does not make a header-only source compile.
    set_source_property(&mut model, "notes.rs", "LANGUAGE", "Rust");
    set_source_property(&mut model, "notes.rs", "HEADER_FILE_ONLY", "ON");
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.c", "notes.rs"],
    ))?;
    let (language, sources, command) = resolve_one(&model, &host, "app")?;
    assert_eq!(language, "C");
    assert_eq!(sources, [BString::from("/src/main.c")]);
    assert!(command.starts_with("cc "), "{command}");
    Ok(())
}

#[test]
fn relative_rust_source_with_language_c_links_as_c() -> TestResult {
    let mut model = rust_and_c_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    host.seed_file(Path::new("/src/util.rs"), b"")?;
    set_source_property(&mut model, "util.rs", "LANGUAGE", "C");
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["main.c", "util.rs"],
    ))?;
    let (language, sources, command) = resolve_one(&model, &host, "app")?;
    assert_eq!(language, "C");
    assert_eq!(
        sources,
        [BString::from("/src/main.c"), BString::from("/src/util.rs")]
    );
    assert!(command.starts_with("cc "), "{command}");
    Ok(())
}

#[test]
fn rust_main_crate_root_from_a_generator_expression_links_as_rust() -> TestResult {
    let mut model = rust_and_c_project();
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.rs"), b"")?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<$<CONFIG:Debug>:main.rs>"],
    ))?;
    let (language, sources, command) =
        resolve_one_in(&model, &host, "app", &[ConfigId("Debug".into())])?;
    assert_eq!(language, "Rust");
    assert!(sources.is_empty(), "{sources:?}");
    assert!(command.starts_with("rustc --crate-type=bin"), "{command}");
    assert!(command.ends_with("/src/main.rs"), "{command}");
    Ok(())
}

//! Visual Studio parity rules: object names that sources share, compiler program
//! databases, and module definition files.

use rcmake_model::{GeneratorKind, VsVersion};

use super::*;
use crate::{ResolvedTarget, ide::IdeFlavor};

/// Return a Visual Studio 17 project model with a Windows MSVC toolchain.
fn vs_project() -> ProjectModel {
    let mut model = project();
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    for (name, value) in [
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
        ("CMAKE_CXX_COMPILER_ID", "MSVC"),
        ("CMAKE_CONFIGURATION_TYPES", "Debug;Release"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    model
}

/// Resolve `model` for Visual Studio in `Debug`, with each path in `files` on disk.
fn resolve_vs(
    model: &ProjectModel,
    files: &[&str],
) -> Result<GenerationResult, Box<dyn std::error::Error>> {
    let host = PureHost::default();
    for file in files {
        host.seed_file(Path::new(file), b"")?;
    }
    Ok(resolve_with_options(
        model,
        &host,
        &[ConfigId("Debug".into())],
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(IdeFlavor::VisualStudio),
        },
    )?)
}

fn resolved(result: &GenerationResult, id: TargetId) -> Result<&ResolvedTarget, String> {
    result
        .targets
        .iter()
        .find(|target| target.id == id)
        .ok_or_else(|| format!("missing target {id:?}"))
}

/// Return the object path of each compile unit, by source file name and parent.
fn objects(target: &ResolvedTarget) -> Vec<(String, String)> {
    target
        .compile_units
        .iter()
        .map(|unit| {
            (
                String::from_utf8_lossy(&unit.source.value).into_owned(),
                String::from_utf8_lossy(&unit.object).into_owned(),
            )
        })
        .collect()
}

#[test]
fn sources_that_share_an_object_name_get_distinct_long_object_names() -> TestResult {
    let mut model = vs_project();
    let id = model.add_target(target(
        "parts",
        TargetKind::StaticLibrary,
        &[
            "parts/private/xml.cpp",
            "parts/private/reporters/XML.cpp",
            "../outside/xml.cpp",
            "main.cpp",
        ],
    ))?;
    let result = resolve_vs(
        &model,
        &[
            "/src/parts/private/xml.cpp",
            "/src/parts/private/reporters/XML.cpp",
            "/outside/xml.cpp",
            "/src/main.cpp",
        ],
    )?;
    let objects = objects(resolved(&result, id)?);
    let object = |source: &str| {
        objects
            .iter()
            .find(|(path, _)| path.ends_with(source))
            .map(|(_, object)| object.as_str())
    };
    // The count ignores case, so `XML.cpp` shares the name `xml.obj` too.
    assert_eq!(
        object("private/xml.cpp"),
        Some("parts.dir/Debug/parts/private/xml.cpp.obj"),
        "{objects:?}"
    );
    assert_eq!(
        object("reporters/XML.cpp"),
        Some("parts.dir/Debug/parts/private/reporters/XML.cpp.obj"),
        "{objects:?}"
    );
    // A source outside the source and binary trees keeps its full path, made safe.
    let outside = object("outside/xml.cpp").ok_or("missing outside object")?;
    assert!(
        outside.starts_with("parts.dir/Debug/") && outside.ends_with("outside/xml.cpp.obj"),
        "{objects:?}"
    );
    assert!(!outside.contains(':'), "{objects:?}");
    // A source with its own object name keeps the short name.
    assert_eq!(
        object("main.cpp"),
        Some("parts.dir/Debug/main.obj"),
        "{objects:?}"
    );
    let unique = objects
        .iter()
        .map(|(_, object)| object.to_ascii_lowercase())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(unique.len(), objects.len(), "{objects:?}");
    Ok(())
}

#[test]
fn target_objects_use_the_long_object_names_of_the_object_library() -> TestResult {
    let mut model = vs_project();
    let id = model.add_target(target(
        "obj",
        TargetKind::ObjectLibrary,
        &["a/util.c", "b/util.c"],
    ))?;
    model.add_target(target(
        "app",
        TargetKind::Executable,
        &["$<TARGET_OBJECTS:obj>", "main.c"],
    ))?;
    let result = resolve_vs(&model, &["/src/a/util.c", "/src/b/util.c", "/src/main.c"])?;
    let units = objects(resolved(&result, id)?);
    assert_eq!(
        units
            .iter()
            .map(|(_, object)| object.as_str())
            .collect::<Vec<_>>(),
        ["obj.dir/Debug/a/util.c.obj", "obj.dir/Debug/b/util.c.obj"]
    );
    let app = result
        .targets
        .iter()
        .find(|target| target.metadata.name == "app")
        .and_then(|target| target.ide.as_deref())
        .ok_or("missing app IDE facts")?;
    let linked = app
        .sources
        .iter()
        .filter(|source| source.kind == crate::ide::IdeSourceKind::Object)
        .map(|source| String::from_utf8_lossy(&source.path).into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        linked,
        [
            "/out/obj.dir/Debug/a/util.c.obj",
            "/out/obj.dir/Debug/b/util.c.obj"
        ],
        "{linked:?}"
    );
    Ok(())
}

/// Resolve a static library with `props` and return its compiler program database.
fn compile_pdb(props: &[(&str, &str)]) -> Result<Option<BString>, Box<dyn std::error::Error>> {
    let mut model = vs_project();
    let mut library = target("gtest", TargetKind::StaticLibrary, &["a.cpp"]);
    for (name, value) in props {
        library.props.set((*name).into(), (*value).into());
    }
    let id = model.add_target(library)?;
    let result = resolve_vs(&model, &["/src/a.cpp"])?;
    let facts = resolved(&result, id)?
        .ide
        .as_deref()
        .ok_or("missing IDE facts")?;
    Ok(facts.compile_pdb.clone())
}

#[test]
fn static_library_compile_pdb_uses_the_configured_name_and_directory() -> TestResult {
    // googletest sets a name for each configuration and one directory.
    let pdb = compile_pdb(&[
        ("COMPILE_PDB_NAME", "gtest"),
        ("COMPILE_PDB_NAME_DEBUG", "gtestpdb_debug_postfix-NOTFOUND"),
        ("COMPILE_PDB_OUTPUT_DIRECTORY", "/out/lib"),
    ])?;
    assert_eq!(
        pdb,
        Some(BString::from(
            "/out/lib/Debug/gtestpdb_debug_postfix-NOTFOUND.pdb"
        ))
    );
    // A configuration-specific directory gets no configuration subdirectory, and a
    // relative directory is relative to the binary directory of the target.
    let pdb = compile_pdb(&[
        ("COMPILE_PDB_NAME", "named.pdb"),
        ("COMPILE_PDB_OUTPUT_DIRECTORY_DEBUG", "pdbs"),
    ])?;
    assert_eq!(pdb, Some(BString::from("/out/pdbs/named.pdb.pdb")));
    // A generator expression in the directory removes the configuration subdirectory.
    let pdb = compile_pdb(&[
        ("COMPILE_PDB_NAME", "x"),
        ("COMPILE_PDB_OUTPUT_DIRECTORY", "/out/$<CONFIG>-pdb"),
    ])?;
    assert_eq!(pdb, Some(BString::from("/out/Debug-pdb/x.pdb")));
    Ok(())
}

#[test]
fn compile_pdb_without_a_directory_uses_the_linker_pdb_directory() -> TestResult {
    let pdb = compile_pdb(&[
        ("COMPILE_PDB_NAME", "x"),
        ("PDB_OUTPUT_DIRECTORY", "/out/bin"),
    ])?;
    assert_eq!(pdb, Some(BString::from("/out/bin/Debug/x.pdb")));
    // Without a linker PDB directory, the output directory of the target is used.
    let pdb = compile_pdb(&[("COMPILE_PDB_NAME", "x")])?.ok_or("missing compile PDB")?;
    assert!(pdb.ends_with(b"/Debug/x.pdb"), "{pdb}");
    Ok(())
}

#[test]
fn compile_pdb_without_a_name_is_not_written() -> TestResult {
    assert_eq!(compile_pdb(&[])?, None);
    assert_eq!(
        compile_pdb(&[("COMPILE_PDB_OUTPUT_DIRECTORY", "/out/lib")])?,
        None
    );
    // An empty name is not a name.
    assert_eq!(compile_pdb(&[("COMPILE_PDB_NAME_DEBUG", "")])?, None);
    Ok(())
}

/// Resolve a static library `pch` that makes a precompiled header, with
/// `provider` properties, and an executable `app` that reuses the header.
/// Return the compiler program databases of `pch` and `app`.
fn reused_pch_pdbs(
    provider: &[(&str, &str)],
) -> Result<(Option<BString>, Option<BString>), Box<dyn std::error::Error>> {
    let mut model = vs_project();
    let mut pch = target("pch", TargetKind::StaticLibrary, &["a.cpp"]);
    pch.usage.push(
        rcmake_model::UsageField::PrecompileHeaders,
        entry("<vector>"),
    );
    for (name, value) in provider {
        pch.props.set((*name).into(), (*value).into());
    }
    let pch = model.add_target(pch)?;
    let mut app = target("app", TargetKind::Executable, &["main.cpp"]);
    app.props
        .set("PRECOMPILE_HEADERS_REUSE_FROM".into(), "pch".into());
    let app = model.add_target(app)?;
    let result = resolve_vs(&model, &["/src/a.cpp", "/src/main.cpp"])?;
    let pdb = |id| -> Result<Option<BString>, String> {
        Ok(resolved(&result, id)?
            .ide
            .as_deref()
            .ok_or("missing IDE facts")?
            .compile_pdb
            .clone())
    };
    Ok((pdb(pch)?, pdb(app)?))
}

#[test]
fn reused_precompiled_headers_name_the_pdb_with_the_provider_prefix() -> TestResult {
    // `GetCompilePDBName` of the provider: its output prefix and its name. The
    // directory is the support directory of each target, with the configuration
    // subdirectory of `ComputePDBOutputDir`.
    let (pch, app) = reused_pch_pdbs(&[("PREFIX", "lib")])?;
    assert_eq!(
        pch,
        Some(BString::from("/out/CMakeFiles/pch.dir/Debug/libpch.pdb"))
    );
    assert_eq!(
        app,
        Some(BString::from("/out/CMakeFiles/app.dir/Debug/libpch.pdb"))
    );
    // A provider name takes the provider prefix too.
    let (_, app) = reused_pch_pdbs(&[("PREFIX", "lib"), ("COMPILE_PDB_NAME", "shared")])?;
    assert_eq!(
        app,
        Some(BString::from("/out/CMakeFiles/app.dir/Debug/libshared.pdb"))
    );
    // Without a prefix, the name is the provider name.
    let (_, app) = reused_pch_pdbs(&[])?;
    assert_eq!(
        app,
        Some(BString::from("/out/CMakeFiles/app.dir/Debug/pch.pdb"))
    );
    // A provider with `DISABLE_PRECOMPILE_HEADERS` gives no reuse.
    let (_, app) = reused_pch_pdbs(&[("DISABLE_PRECOMPILE_HEADERS", "ON")])?;
    assert_eq!(app, None);
    Ok(())
}

/// Resolve a target of `kind` with `sources` and return its module definition.
fn module_definition(
    kind: TargetKind,
    sources: &[&str],
    configure: impl FnOnce(&mut ProjectModel, &mut Target),
) -> Result<Option<crate::lower::ModuleDefinition>, Box<dyn std::error::Error>> {
    let mut model = vs_project();
    model
        .global
        .props
        .set("CMAKE_C_LINK_DEF_FILE_FLAG".into(), "/DEF:".into());
    let mut library = target("zlib", kind, sources);
    configure(&mut model, &mut library);
    let id = model.add_target(library)?;
    let files = sources
        .iter()
        .map(|source| {
            if source.starts_with('/') {
                (*source).to_owned()
            } else {
                format!("/src/{source}")
            }
        })
        .collect::<Vec<_>>();
    let files = files.iter().map(String::as_str).collect::<Vec<_>>();
    let result = resolve_vs(&model, &files)?;
    let resolved = resolved(&result, id)?;
    let raw = model.target(id).ok_or("missing target")?;
    Ok(crate::lower::module_definition_file(&model, raw, resolved))
}

#[test]
fn shared_library_def_source_in_the_build_tree_is_the_module_definition() -> TestResult {
    let definition = module_definition(
        TargetKind::SharedLibrary,
        &["adler32.c", "/out/zlib.def"],
        |_, _| {},
    )?
    .ok_or("missing module definition")?;
    assert_eq!(definition.flag, "/DEF:");
    assert_eq!(definition.file, "/out/zlib.def");
    Ok(())
}

#[test]
fn two_def_sources_use_the_generated_exports_file() -> TestResult {
    let definition = module_definition(
        TargetKind::SharedLibrary,
        &["a.c", "win32/a.def", "win32/b.DEF"],
        |_, _| {},
    )?
    .ok_or("missing module definition")?;
    assert_eq!(definition.file, "/out/zlib.dir/Debug/exports.def");
    let definition = module_definition(TargetKind::SharedLibrary, &["a.c"], |model, target| {
        model.global.props.set(
            "CMAKE_SUPPORT_WINDOWS_EXPORT_ALL_SYMBOLS".into(),
            "ON".into(),
        );
        target
            .props
            .set("WINDOWS_EXPORT_ALL_SYMBOLS".into(), "ON".into());
    })?
    .ok_or("missing module definition")?;
    assert_eq!(definition.file, "/out/zlib.dir/Debug/exports.def");
    Ok(())
}

#[test]
fn module_definition_needs_an_exporting_target_and_a_flag() -> TestResult {
    // A static library and an executable without exports have no module definition.
    for kind in [TargetKind::StaticLibrary, TargetKind::Executable] {
        assert_eq!(
            module_definition(kind, &["a.c", "a.def"], |_, _| {})?,
            None,
            "{kind:?}"
        );
    }
    let definition = module_definition(TargetKind::Executable, &["a.c", "a.def"], |_, target| {
        target.props.set("ENABLE_EXPORTS".into(), "ON".into());
    })?;
    assert_eq!(
        definition.map(|definition| definition.file),
        Some("/src/a.def".into())
    );
    // Without a flag variable, the link line gets no module definition.
    let definition =
        module_definition(TargetKind::SharedLibrary, &["a.c", "a.def"], |model, _| {
            model.global.props.unset(b"CMAKE_C_LINK_DEF_FILE_FLAG");
        })?;
    assert_eq!(definition, None);
    Ok(())
}

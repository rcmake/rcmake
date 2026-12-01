//! Codemodel install and interface source tests. The expected values come from
//! CMake 4.5.1 probes of the same projects.

use std::path::Path;

use wefti_base::BString;
use wefti_diag::{Backtrace, PolicyMap};
use wefti_genex::ConfigId;
use wefti_host::{Host, PureHost, ReadRange, WriteMode};
use wefti_json::Value;
use wefti_model::{
    BT, DirId, ExportSet, GeneratorKind, InstallKind, InstallOptions, InstallRule, PackageInfoSpec,
    ProjectModel, SourceGroupDef, Target, TargetId, TargetKind, TargetOrigin, UsageField,
};
use wefti_resolve::{
    ArtifactSet, CompileGroup, CompileUnit, GenerationResult, ResolvedTarget, TargetMetadata,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn model() -> ProjectModel {
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model.generator = Some(GeneratorKind::Ninja);
    let root = model.dir_mut(DirId::ROOT);
    for (key, value) in [
        ("CMAKE_SYSTEM_NAME", "Darwin"),
        ("CMAKE_C_COMPILER_ID", "AppleClang"),
        ("CMAKE_C_COMPILER_LOADED", "1"),
        ("CMAKE_C_OUTPUT_EXTENSION", ".o"),
    ] {
        root.vars.insert(key.into(), value.into());
    }
    model
}

fn add_target(
    model: &mut ProjectModel,
    name: &str,
    kind: TargetKind,
    dir: DirId,
) -> Result<TargetId, Box<dyn std::error::Error>> {
    Ok(model.add_target(Target::new(
        name.into(),
        kind,
        TargetOrigin::Normal,
        dir,
        Backtrace::default(),
        PolicyMap::default(),
    ))?)
}

fn resolved(id: TargetId, name: &str, kind: TargetKind) -> ResolvedTarget {
    ResolvedTarget {
        rust_main_crate_root: None,
        id,
        config: ConfigId::default(),
        metadata: TargetMetadata {
            name: name.into(),
            kind,
            source_dir: "/src".into(),
            binary_dir: "/build".into(),
            backtrace: Backtrace::default(),
            folder: None,
            exclude_from_all: false,
            generator_provided: false,
        },
        artifacts: ArtifactSet::default(),
        compile_groups: Vec::new(),
        compile_units: Vec::new(),
        link: None,
        dependencies: Vec::new(),
        cxx_modules: None,
        fortran: None,
        ide: None,
    }
}

fn generation(targets: Vec<ResolvedTarget>) -> GenerationResult {
    GenerationResult {
        configs: vec![ConfigId::default()],
        targets,
        ..GenerationResult::default()
    }
}

fn rule(model: &mut ProjectModel, kind: InstallKind, destination: &str) {
    model.add_install(InstallRule {
        dir: DirId::ROOT,
        backtrace: Backtrace::default(),
        kind,
        options: InstallOptions {
            destination: Some(destination.into()),
            ..InstallOptions::default()
        },
    });
}

/// Write the codemodel reply and return the JSON objects whose file name starts
/// with `prefix`.
fn reply(
    host: &PureHost,
    model: &ProjectModel,
    result: GenerationResult,
    prefix: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let build = Path::new("/build");
    let api = build.join(".cmake/api/v1");
    host.create_dir_all(&api.join("query"))?;
    host.write(&api.join("query/codemodel-v2"), b"", WriteMode::Truncate)?;
    crate::fileapi::write_replies(model, &result, host, build)?;
    let entry = host
        .read_dir(&api.join("reply"))?
        .into_iter()
        .find(|entry| entry.name.starts_with(prefix.as_bytes()))
        .ok_or_else(|| format!("missing {prefix} reply"))?;
    let bytes = host.read(
        &api.join("reply")
            .join(String::from_utf8_lossy(&entry.name).as_ref()),
        ReadRange::All { limit: 1_000_000 },
    )?;
    Ok(wefti_json::parse(&bytes, &Default::default())?)
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(members) => members.get(key.as_bytes()),
        _ => None,
    }
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    match field(value, key) {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    match field(value, key)? {
        Value::String(text) => Some(String::from_utf8_lossy(text).into_owned()),
        _ => None,
    }
}

fn paths(installer: &Value) -> Vec<String> {
    items(installer, "paths")
        .iter()
        .filter_map(|path| match path {
            Value::String(text) => Some(String::from_utf8_lossy(text).into_owned()),
            _ => None,
        })
        .collect()
}

#[test]
fn directory_installer_without_a_source_has_one_empty_path() -> TestResult {
    let mut model = model();
    rule(&mut model, InstallKind::Directory(Vec::new()), "x");
    // A source that evaluates to nothing makes no installer.
    rule(
        &mut model,
        InstallKind::Directory(vec![BT::new("$<0:d>".into(), Backtrace::default())]),
        "y",
    );
    // The other path kinds have no destination-only form.
    rule(&mut model, InstallKind::Files(Vec::new()), "z");

    let result = generation(Vec::new());
    let directory = reply(&PureHost::default(), &model, result, "directory-")?;

    let installers = items(&directory, "installers");
    assert_eq!(installers.len(), 1, "{installers:?}");
    let installer = installers.first().ok_or("missing installer")?;
    assert_eq!(text(installer, "type").as_deref(), Some("directory"));
    assert_eq!(text(installer, "destination").as_deref(), Some("x"));
    assert_eq!(paths(installer), [""]);
    Ok(())
}

#[test]
fn export_installers_keep_the_unevaluated_destination() -> TestResult {
    let mut model = model();
    let lib = add_target(&mut model, "a", TargetKind::InterfaceLibrary, DirId::ROOT)?;
    model.exports.insert(
        "E".into(),
        ExportSet {
            name: "E".into(),
            targets: vec![lib],
            install_rules: Vec::new(),
        },
    );
    rule(
        &mut model,
        InstallKind::PackageInfo(Box::new(PackageInfoSpec {
            package: "Foo".into(),
            export: "E".into(),
            appendix: Some("ExTra".into()),
            lower_case_file: true,
            ..PackageInfoSpec::default()
        })),
        "lib/cps/foo",
    );
    let genex = "$<PATH:CMAKE_PATH,NORMALIZE,d/$<CONFIG>/>";
    rule(
        &mut model,
        InstallKind::Export {
            set: "E".into(),
            namespace: BString::default(),
            file: None,
            cxx_modules_directory: None,
        },
        genex,
    );

    let host = PureHost::default();
    let targets = vec![resolved(lib, "a", TargetKind::InterfaceLibrary)];
    let directory = reply(&host, &model, generation(targets), "directory-")?;

    let [package, export] = items(&directory, "installers") else {
        return Err("expected two installers".into());
    };
    for (installer, destination, path) in [
        (
            package,
            "lib/cps/foo",
            "CMakeFiles/Export/b395cc33e79277f8ce388faff361524d/foo-ExTra.cps",
        ),
        (
            export,
            genex,
            "CMakeFiles/Export/d6f309112a0f3f3c6d94cd7f89f6809b/E.cmake",
        ),
    ] {
        assert_eq!(text(installer, "type").as_deref(), Some("export"));
        assert_eq!(text(installer, "exportName").as_deref(), Some("E"));
        assert_eq!(text(installer, "component").as_deref(), Some("Unspecified"));
        assert_eq!(text(installer, "destination").as_deref(), Some(destination));
        assert_eq!(paths(installer), [path]);
        assert_eq!(items(installer, "exportTargets").len(), 1);
    }
    Ok(())
}

#[test]
fn install_prefix_is_the_final_definition_in_the_target_directory() -> TestResult {
    for (cache, root_value, sub_value, expected) in [
        (Some("/cache"), Some("/root"), Some("/sub"), "/sub"),
        (Some("/cache/"), Some("/root"), None, "/cache"),
        (Some("/cache"), None, Some(""), ""),
        (None, None, None, ""),
        (None, None, Some("~\\w//x/"), "/home/u/w/x"),
    ] {
        let mut model = model();
        let sub = model.add_directory(
            DirId::ROOT,
            "/src/s".into(),
            "/build/s".into(),
            Backtrace::default(),
        )?;
        if let Some(value) = cache {
            model.cache.insert(
                "CMAKE_INSTALL_PREFIX".into(),
                wefti_model::CacheEntry {
                    value: value.into(),
                    ty: wefti_model::CacheType::Path,
                    help: BString::default(),
                    advanced: false,
                    props: Default::default(),
                },
            );
        }
        for (dir, value) in [(DirId::ROOT, root_value), (sub, sub_value)] {
            if let Some(value) = value {
                model
                    .dir_mut(dir)
                    .vars
                    .insert("CMAKE_INSTALL_PREFIX".into(), value.into());
            }
        }
        let lib = add_target(&mut model, "a", TargetKind::StaticLibrary, sub)?;
        // The rule is in the root directory. Its prefix does not count.
        model.add_install(InstallRule {
            dir: DirId::ROOT,
            backtrace: Backtrace::default(),
            kind: InstallKind::Targets {
                targets: vec![lib],
                export: None,
            },
            options: InstallOptions {
                destination: Some("lib".into()),
                ..InstallOptions::default()
            },
        });
        let host = PureHost::default();
        host.env_set(b"HOME", Some(b"/home/u"));
        let mut resolved_lib = resolved(lib, "a", TargetKind::StaticLibrary);
        resolved_lib.artifacts.file = Some("/build/s/liba.a".into());
        resolved_lib.metadata.binary_dir = "/build/s".into();
        let mut result = generation(vec![resolved_lib]);
        result.install_targets.have_install_rule.insert(lib);

        let target = reply(&host, &model, result, "target-a-")?;

        let prefix = field(&target, "install")
            .and_then(|install| field(install, "prefix"))
            .and_then(|prefix| text(prefix, "path"));
        assert_eq!(
            prefix.as_deref(),
            Some(expected),
            "{cache:?} {root_value:?} {sub_value:?}"
        );
    }
    Ok(())
}

#[test]
fn interface_target_objects_are_generated_object_library_sources() -> TestResult {
    let mut model = model();
    // A user group that matches the object file does not apply.
    model
        .dir_mut(DirId::ROOT)
        .source_groups
        .push(SourceGroupDef {
            name: "Mine".into(),
            regex: Some("\\.o$".into()),
            files: Default::default(),
            children: Vec::new(),
        });
    let objects = add_target(&mut model, "o", TargetKind::ObjectLibrary, DirId::ROOT)?;
    model
        .target_mut(objects)
        .ok_or("missing o")?
        .sources
        .push(BT::new("o.c".into(), Backtrace::default()));
    let host = PureHost::default();
    host.seed_file(Path::new("/src/o.c"), b"int o;\n")?;
    let interface = add_target(&mut model, "i", TargetKind::InterfaceLibrary, DirId::ROOT)?;
    model.target_mut(interface).ok_or("missing i")?.usage.push(
        UsageField::InterfaceSources,
        BT::new("$<TARGET_OBJECTS:o>".into(), Backtrace::default()),
    );
    let mut object_library = resolved(objects, "o", TargetKind::ObjectLibrary);
    object_library.compile_groups.push(CompileGroup {
        language: "C".into(),
        ..CompileGroup::default()
    });
    object_library.compile_units.push(CompileUnit {
        source: BT::new("/src/o.c".into(), Backtrace::default()),
        object: "CMakeFiles/o.dir/o.c.o".into(),
        group: 0,
        scan: false,
    });
    let targets = vec![
        object_library,
        resolved(interface, "i", TargetKind::InterfaceLibrary),
    ];

    let target = reply(&host, &model, generation(targets), "target-i-")?;

    let [source] = items(&target, "interfaceSources") else {
        return Err(format!("expected one interface source: {target:?}").into());
    };
    assert_eq!(
        text(source, "path").as_deref(),
        Some("/build/CMakeFiles/o.dir/o.c.o")
    );
    assert_eq!(field(source, "isGenerated"), Some(&Value::Bool(true)));
    let groups: Vec<_> = items(&target, "sourceGroups")
        .iter()
        .filter_map(|group| text(group, "name"))
        .collect();
    assert_eq!(groups, ["Object Libraries"]);
    Ok(())
}

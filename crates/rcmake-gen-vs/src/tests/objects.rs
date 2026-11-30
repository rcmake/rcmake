//! Object file names and compiler program databases of a C++ project.

use rcmake_resolve::CompileUnit;

use super::*;

const SOURCES: [&str; 3] = [
    "/source tree/parts/private/xml.cpp",
    "/source tree/parts/private/reporters/xml.cpp",
    "/source tree/main.cpp",
];

/// Generate a static library whose two sources share the file name `xml.cpp`.
/// The resolver gave them long object names, and `main.cpp` the default name.
/// Return the project text.
fn parts_project(compile_pdb: Option<&str>) -> String {
    let host = PureHost::default();
    let bin = Path::new("/build tree");
    host.seed_file(&bin.join("CPackConfig.cmake"), b"")
        .expect("CPack configuration");
    let (mut model, mut result) = fixture(VsVersion::Vs17, "x64", bin, &host);
    let id = model
        .add_target(target("parts", TargetKind::StaticLibrary, ""))
        .expect("static library");
    let source = |path: &str| IdeSource {
        skip_precompile_headers: false,
        path: path.into(),
        kind: IdeSourceKind::Compile {
            language: "CXX".into(),
        },
        group: BString::default(),
        generated: false,
        excluded_configs: Vec::new(),
        file_set: None,
        package_location: None,
        compile: None,
    };
    for config in result.configs.clone() {
        let name = string(&config.0);
        let objects = [
            format!("parts.dir/{name}/parts/private/xml.cpp.obj"),
            format!("parts.dir/{name}/parts/private/reporters/xml.cpp.obj"),
            format!("parts.dir/{name}/main.obj"),
        ];
        result.targets.push(ResolvedTarget {
            rust_main_crate_root: None,
            fortran: None,
            id,
            config: config.clone(),
            metadata: TargetMetadata {
                name: "parts".into(),
                kind: TargetKind::StaticLibrary,
                source_dir: "/source tree".into(),
                binary_dir: from_native(bin),
                backtrace: Default::default(),
                folder: None,
                exclude_from_all: false,
                generator_provided: false,
            },
            artifacts: Default::default(),
            compile_groups: Vec::new(),
            compile_units: SOURCES
                .iter()
                .zip(&objects)
                .map(|(source, object)| CompileUnit {
                    source: bt(source),
                    object: object.as_str().into(),
                    group: 0,
                    scan: false,
                })
                .collect(),
            link: None,
            dependencies: Vec::new(),
            cxx_modules: None,
            ide: Some(Box::new(IdeFacts {
                sources: SOURCES.iter().map(|path| source(path)).collect(),
                compile: vec![IdeCompileSettings {
                    language: "CXX".into(),
                    ..Default::default()
                }],
                compile_pdb: compile_pdb.map(|pdb| pdb.replace("<CONFIG>", &name).as_str().into()),
                ..Default::default()
            })),
        });
    }
    generate(VsVersion::Vs17, &result, &model, &host, bin).expect("generate project");
    contents(&host, bin, "parts.vcxproj")
}

fn item<'a>(project: &'a str, path: &str) -> &'a str {
    let start = format!(r#"<ClCompile Include="{}""#, windows(path));
    project
        .split_once(&start)
        .and_then(|(_, rest)| rest.split_once("</ClCompile>"))
        .map_or("", |(element, _)| element)
}

#[test]
fn only_sources_with_a_long_object_name_name_their_object_file() {
    let project = parts_project(None);
    // MSBuild compiles the other sources in one batch into the directory.
    assert!(
        project.contains("<ObjectFileName>$(IntDir)</ObjectFileName>"),
        "{project}"
    );
    let main = item(&project, SOURCES[2]);
    assert!(!main.contains("ObjectFileName"), "{main}");
    let first = item(&project, SOURCES[0]);
    let second = item(&project, SOURCES[1]);
    for config in ["Debug", "Release"] {
        let expected =
            format!(r"\build tree\parts.dir\{config}\parts\private\xml.cpp.obj</ObjectFileName>");
        assert!(first.contains(&expected), "{first}");
        let expected = format!(
            r"\build tree\parts.dir\{config}\parts\private\reporters\xml.cpp.obj</ObjectFileName>"
        );
        assert!(second.contains(&expected), "{second}");
    }
    // Each configuration names one object file per source.
    assert_eq!(first.matches("<ObjectFileName ").count(), 2, "{first}");
    assert_eq!(second.matches("<ObjectFileName ").count(), 2, "{second}");
}

#[test]
fn static_library_names_the_configured_compiler_program_database() {
    let project = parts_project(Some(
        "/build tree/lib/<CONFIG>/gtestpdb_debug_postfix-NOTFOUND.pdb",
    ));
    for config in ["Debug", "Release"] {
        let expected = format!(
            r"<ProgramDataBaseFileName>\build tree\lib\{config}\gtestpdb_debug_postfix-NOTFOUND.pdb</ProgramDataBaseFileName>"
        );
        assert!(project.contains(&expected), "{expected}\n{project}");
    }
    // Without a configured name, the project keeps the MSBuild default.
    let project = parts_project(None);
    assert!(!project.contains("ProgramDataBaseFileName"), "{project}");
}

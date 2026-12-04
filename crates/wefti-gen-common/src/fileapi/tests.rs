use std::path::Path;

use wefti_diag::{Backtrace, Frame, FrameKind, PolicyId, PolicyMap, PolicyStatus};
use wefti_host::{PureHost, ReadRange};
use wefti_json::ReadOptions;
use wefti_model::{
    BT, CacheEntry, CacheType, InstallKind, InstallOptions, InstallRule, Target, TargetKind,
    TargetOrigin, VsVersion,
};
use wefti_resolve::{
    ArtifactSet, CompileGroup, CompileUnit, InterfaceInclude, LinkFragment, LinkFragmentRole,
    LinkKind, LinkStep, ResolvedTarget, TargetMetadata, Toolchain,
};

use super::*;

const CLIENT_QUERY: &[u8] = br#"{
  "client": {"token": [1, null, "opaque"]},
  "ignored": "reserved",
  "requests": [
    {"kind": "codemodel", "version": [3, {"major": 2, "minor": 12}], "client": {"id": 7}},
    {"kind": "codemodel", "version": {"major": 2, "minor": 13}},
    {"kind": "cache", "version": 2},
    {"kind": "toolchains", "version": {"major": 1, "minor": 1}},
    {"kind": "cmakeFiles", "version": 1},
    {"kind": "configureLog", "version": 1},
    {"kind": "cache", "version": [2, false]},
    {"kind": "other", "version": 1}
  ]
}"#;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn parse(bytes: &[u8]) -> TestResult<Value> {
    Ok(wefti_json::parse(bytes, &ReadOptions::default())?)
}

fn read_json(host: &dyn Host, path: &Path) -> TestResult<Value> {
    parse(&host.read(path, ReadRange::All { limit: 4_000_000 })?)
}

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    fields(value)
        .get(key.as_bytes())
        .unwrap_or_else(|| panic!("missing {key} in {value:?}"))
}

fn fields(value: &Value) -> &Members {
    let Object(fields) = value else {
        panic!("expected object, got {value:?}");
    };
    fields
}

fn items(value: &Value) -> &[Value] {
    let Array(items) = value else {
        panic!("expected array, got {value:?}");
    };
    items
}

fn string(value: &Value) -> &[u8] {
    let Value::String(value) = value else {
        panic!("expected string, got {value:?}");
    };
    value
}

fn uint(value: &Value) -> TestResult<usize> {
    match value {
        Value::Int(value) => Ok((*value).try_into()?),
        UInt(value) => Ok((*value).try_into()?),
        _ => Err(format!("expected non-negative integer, got {value:?}").into()),
    }
}

fn at(values: &[Value], index: usize) -> TestResult<&Value> {
    values
        .get(index)
        .ok_or_else(|| format!("missing array element {index}").into())
}

fn entry<'a>(values: &'a Value, key: &str, name: &str) -> &'a Value {
    items(values)
        .iter()
        .find(|value| string(get(value, key)) == name.as_bytes())
        .unwrap_or_else(|| panic!("missing {name}"))
}

fn write(host: &dyn Host, path: &Path, content: &[u8]) -> TestResult {
    let parent = path.parent().ok_or("missing parent directory")?;
    host.create_dir_all(parent)?;
    host.write(path, content, WriteMode::Truncate)?;
    Ok(())
}

fn query_files(host: &dyn Host, build: &Path) -> TestResult {
    let query = build.join(API_DIR).join("query");
    for kind in Kind::ALL {
        write(
            host,
            &query.join(format!("{}-v{}", kind.name(), kind.version().0)),
            b"",
        )?;
    }
    write(host, &query.join("unknown"), b"")?;
    write(host, &query.join("client-test/cache-v2"), b"")?;
    write(host, &query.join("client-test/query.json"), CLIENT_QUERY)?;
    write(host, &query.join("client-malformed/query.json"), b"{")?;
    write(host, &query.join("client-missing/query.json"), b"{}")?;
    host.create_dir_all(&query.join("client-empty"))?;
    Ok(())
}

fn index(host: &dyn Host, reply: &Path) -> TestResult<(BString, Value)> {
    let entries = host.read_dir(reply)?;
    let names: Vec<_> = entries
        .into_iter()
        .map(|entry| entry.name)
        .filter(|name| name.starts_with(b"index-"))
        .collect();
    let [name] = names.as_slice() else {
        return Err("expected one index".into());
    };
    Ok((name.clone(), read_json(host, &reply.join(to_native(name)))?))
}

fn follow(host: &dyn Host, reply: &Path, reference: &Value) -> TestResult<Value> {
    read_json(
        host,
        &reply.join(to_native(string(get(reference, "jsonFile")))),
    )
}

fn trace(root: &Path, line: u32, command: &str) -> Backtrace {
    Backtrace::default().push(Frame {
        file: from_native_cmake(&root.join("CMakeLists.txt"))
            .to_vec()
            .into(),
        line,
        name: Some(command.as_bytes().into()),
        kind: FrameKind::Command,
    })
}

fn tagged(root: &Path, line: u32, command: &str, value: &[u8]) -> BT<BString> {
    BT::new(value.into(), trace(root, line, command))
}

fn cache_entry(model: &mut ProjectModel, name: &str, value: &[u8], ty: CacheType, help: &str) {
    model.cache.insert(
        name.into(),
        CacheEntry {
            value: value.into(),
            ty,
            help: help.into(),
            advanced: false,
            props: Default::default(),
        },
    );
}

fn fixture(source: &Path, build: &Path) -> TestResult<(ProjectModel, GenerationResult)> {
    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    let source_dir = from_native_cmake(source);
    let binary_dir = from_native_cmake(build);
    model.set_root_dirs(source_dir.clone(), binary_dir.clone());
    cache_entry(
        &mut model,
        "CMAKE_PROJECT_NAME",
        b"Probe",
        CacheType::Static,
        "",
    );
    cache_entry(
        &mut model,
        "CMAKE_INSTALL_PREFIX",
        b"/probe",
        CacheType::Path,
        "",
    );
    cache_entry(&mut model, "PROBE", b"ON", CacheType::Bool, "Probe option");
    let probe = model
        .cache
        .get_mut(b"PROBE")
        .ok_or("missing PROBE cache entry")?;
    probe.advanced = true;
    probe.props.set("STRINGS".into(), "ON;OFF".into());

    let mut result = GenerationResult {
        configs: vec![Default::default()],
        ..Default::default()
    };
    let mut library = None;
    for (name, kind, line, command, output) in [
        (
            "lib",
            TargetKind::StaticLibrary,
            5,
            "add_library",
            "liblib.a",
        ),
        ("app", TargetKind::Executable, 6, "add_executable", "app"),
    ] {
        let backtrace = trace(source, line, command);
        let id = model.add_target(Target::new(
            name.into(),
            kind,
            TargetOrigin::Normal,
            DirId::ROOT,
            backtrace.clone(),
            PolicyMap::default(),
        ))?;
        let mut group = CompileGroup {
            language: "C".into(),
            units: vec![0],
            ..Default::default()
        };
        let mut fragments = Vec::new();
        if kind == TargetKind::Executable {
            group.flags = vec![tagged(source, 9, "target_compile_options", b"-Wall")];
            group.defines = vec![
                tagged(source, 8, "target_compile_definitions", b"Z_LAST"),
                tagged(source, 8, "target_compile_definitions", b"NAME=1"),
            ];
            let raw = model.target_mut(id).ok_or("Missing app.")?;
            for header in [
                b"$<$<COMPILE_LANGUAGE:C>:<stdio.h$<ANGLE-R>>".as_slice(),
                b"<stdio.h>",
                b"$<$<COMPILE_LANGUAGE:CXX>:<vector$<ANGLE-R>>",
            ] {
                raw.usage.push(
                    wefti_model::UsageField::PrecompileHeaders,
                    tagged(source, 12, "target_precompile_headers", header),
                );
            }
            group.includes = vec![InterfaceInclude {
                path: tagged(
                    source,
                    7,
                    "target_include_directories",
                    &from_native_cmake(&source.join("inc")),
                ),
                system: false,
            }];
            fragments.push(LinkFragment {
                text: tagged(source, 10, "target_link_libraries", b"liblib.a"),
                role: LinkFragmentRole::Libraries,
            });
            model.add_install(InstallRule {
                dir: DirId::ROOT,
                backtrace: trace(source, 11, "install"),
                kind: InstallKind::Targets {
                    targets: vec![id],
                    export: None,
                },
                options: InstallOptions::default(),
            });
        }
        result.targets.push(ResolvedTarget {
            rust_main_crate_root: None,
            fortran: None,
            id,
            config: Default::default(),
            metadata: TargetMetadata {
                name: name.into(),
                kind,
                source_dir: source_dir.clone(),
                binary_dir: binary_dir.clone(),
                backtrace: backtrace.clone(),
                folder: None,
                exclude_from_all: false,
                generator_provided: false,
            },
            artifacts: ArtifactSet {
                file: Some(output.into()),
                ..Default::default()
            },
            compile_groups: vec![group],
            compile_units: vec![CompileUnit {
                source: BT::new(from_native_cmake(&source.join("main.c")), backtrace),
                object: format!("CMakeFiles/{name}.dir/main.c.o").into(),
                group: 0,
                scan: false,
            }],
            link: Some(LinkStep {
                kind: if kind == TargetKind::Executable {
                    LinkKind::Executable
                } else {
                    LinkKind::StaticArchive
                },
                language: "C".into(),
                fragments,
                output: output.into(),
            }),
            dependencies: library.into_iter().collect(),
            cxx_modules: None,
            ide: None,
        });
        library = Some(id);
    }
    result.metadata.listfiles = vec![
        from_native_cmake(&source.join("CMakeLists.txt")),
        from_native_cmake(&build.join("generated.cmake")),
        "/elsewhere/module.cmake".into(),
        "/elsewhere/module.cmake".into(),
        "/cmake/Modules/Check.cmake".into(),
    ];
    result.metadata.toolchains.insert(
        "C".into(),
        Toolchain {
            compiler_path: "/usr/bin/cc".into(),
            compiler_id: "Clang".into(),
            compiler_version: "21.0.0".into(),
            implicit_includes: vec!["/usr/include".into()],
            implicit_link_dirs: vec!["/usr/lib".into()],
            source_extensions: vec!["c".into()],
            scandep_rule: None,
            module_map_format: None,
            module_map_flag: None,
            compile_bmi_rule: None,
        },
    );
    cache_entry(&mut model, "CMAKE_ROOT", b"/cmake", CacheType::Internal, "");
    result.install = wefti_resolve::lower::lower_install_manifest(&model, &result.targets);
    Ok((model, result))
}

#[test]
fn discovers_queries_and_replaces_stale_replies() -> TestResult {
    let host = PureHost::new("/src".into(), "/bin/cmake".into());
    let build = Path::new("/build");
    let reply = build.join(API_DIR).join("reply");
    let (model, result) = fixture(Path::new("/src"), build)?;
    write_replies(&model, &result, &host, build)?;
    assert!(host.read_dir(&reply).is_err());

    query_files(&host, build)?;
    for stale in ["error-old.json", "index-old.json", "old.json"] {
        write(&host, &reply.join(stale), b"old")?;
    }
    write_replies(&model, &result, &host, build)?;
    let (before, index_json) = index(&host, &reply)?;
    let replies = get(&index_json, "reply");
    let client = get(get(replies, "client-test"), "query.json");
    let requests = parse(CLIENT_QUERY)?;
    assert_eq!(get(client, "client"), get(&requests, "client"));
    assert_eq!(get(client, "requests"), get(&requests, "requests"));
    assert!(!fields(client).contains_key(b"ignored".as_slice()));
    let responses = items(get(client, "responses"));
    assert_eq!(at(responses, 0)?, get(replies, "codemodel-v2"));
    assert_eq!(
        get(at(responses, 1)?, "error"),
        &Value::string("no supported version specified among: 2.13")
    );
    assert_eq!(
        at(responses, 2)?,
        get(get(replies, "client-test"), "cache-v2")
    );
    assert_eq!(
        get(at(responses, 6)?, "error"),
        &Value::string("'version' array entry is not a non-negative integer or object")
    );
    assert_eq!(
        get(at(responses, 7)?, "error"),
        &Value::string("unknown request kind 'other'")
    );
    assert_eq!(
        get(get(replies, "unknown"), "error"),
        &Value::string("unknown query file")
    );
    assert!(fields(get(replies, "client-empty")).is_empty());
    assert!(
        fields(get(get(replies, "client-malformed"), "query.json"))
            .contains_key(b"error".as_slice())
    );
    assert_eq!(
        get(
            get(
                get(get(replies, "client-missing"), "query.json"),
                "responses"
            ),
            "error"
        ),
        &Value::string("'requests' member missing")
    );
    assert_eq!(items(get(&index_json, "objects")).len(), 5);
    for reference in items(get(&index_json, "objects")) {
        let name = string(get(reference, "jsonFile"));
        let path = reply.join(to_native(name));
        let data = host.read(&path, ReadRange::All { limit: 4_000_000 })?;
        assert!(name.ends_with(format!("-{}.json", hash_prefix(&data)).as_bytes()));
        let object = parse(&data)?;
        assert_eq!(get(reference, "kind"), get(&object, "kind"));
        assert_eq!(get(reference, "version"), get(&object, "version"));
    }
    assert!(
        host.read_dir(&reply)?
            .iter()
            .all(|entry| !entry.name.ends_with(b"old.json"))
    );
    write_replies(&model, &result, &host, build)?;
    let (after, next_index) = index(&host, &reply)?;
    assert!(after > before);
    assert_eq!(next_index, index_json);

    host.remove_dir_all(&build.join(API_DIR).join("query"))?;
    write_replies(&model, &result, &host, build)?;
    assert!(host.read_dir(&reply)?.is_empty());
    Ok(())
}

#[test]
fn empty_directory_and_user_queries_publish_an_index() -> TestResult {
    let host = PureHost::new("/src".into(), "/bin/cmake".into());
    let build = Path::new("/build");
    let reply = build.join(API_DIR).join("reply");
    let (model, result) = fixture(Path::new("/src"), build)?;
    host.create_dir_all(&build.join(API_DIR).join("query"))?;
    write_replies(&model, &result, &host, build)?;
    let (_, empty) = index(&host, &reply)?;
    assert!(fields(get(&empty, "reply")).is_empty());
    assert!(items(get(&empty, "objects")).is_empty());

    host.env_set(b"CMAKE_CONFIG_DIR", Some(b"/settings"));
    write(&host, Path::new("/settings/api/v1/query/__test-v1"), b"")?;
    write(&host, Path::new("/settings/api/v1/query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let (_, user) = index(&host, &reply)?;
    let objects = items(get(&user, "objects"));
    assert_eq!(objects.len(), 2);
    let test = get(get(&user, "reply"), "__test-v1");
    assert_eq!(test, entry(get(&user, "objects"), "kind", "__test"));
    let object = follow(&host, &reply, test)?;
    assert_eq!(uint(get(get(&object, "version"), "minor"))?, 3);
    Ok(())
}

#[test]
fn codemodel_merges_interface_includes_by_language_and_system_status() -> TestResult {
    let host = PureHost::new("/src".into(), "/bin/cmake".into());
    let build = Path::new("/build");
    let reply = build.join(API_DIR).join("reply");
    let (mut model, result) = fixture(Path::new("/src"), build)?;
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "C;CXX".into());
    let lib = model
        .find_target(DirId::ROOT, b"lib")
        .ok_or("missing lib target")?;
    let target = model.target_mut(lib).ok_or("missing lib target")?;
    target.props.set(
        "INTERFACE_INCLUDE_DIRECTORIES".into(),
        "/common;/mixed;$<$<COMPILE_LANGUAGE:C>:/c-only>;$<INSTALL_INTERFACE:/install>".into(),
    );
    target.props.set(
        "INTERFACE_SYSTEM_INCLUDE_DIRECTORIES".into(),
        "$<$<COMPILE_LANGUAGE:CXX>:/mixed>".into(),
    );
    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let targets = get(at(items(get(&codemodel, "configurations")), 0)?, "targets");
    let lib = follow(&host, &reply, entry(targets, "name", "lib"))?;
    assert_eq!(
        get(&lib, "interfaceIncludes"),
        &parse(
            br#"[
        {"path":"/common"},
        {"path":"/mixed","languages":["C"]},
        {"path":"/c-only","languages":["C"]},
        {"path":"/mixed","isSystem":true,"languages":["CXX"]}
    ]"#
        )?
    );
    Ok(())
}

#[test]
fn links_object_replies_and_backtraces() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let reply = build.join(API_DIR).join("reply");
    let (model, result) = fixture(Path::new("/src"), build)?;
    query_files(&host, build)?;
    write_replies(&model, &result, &host, build)?;
    let (_, index) = index(&host, &reply)?;
    let replies = get(&index, "reply");
    let codemodel = follow(&host, &reply, get(replies, "codemodel-v2"))?;
    assert_eq!(uint(get(get(&codemodel, "version"), "minor"))?, 12);
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let dir = at(items(get(config, "directories")), 0)?;
    assert_eq!(get(dir, "source"), &Value::string("."));
    assert_eq!(
        get(at(items(get(config, "projects")), 0)?, "name"),
        &Value::string("Probe")
    );
    assert_eq!(get(dir, "hasInstallRule"), &Bool(true));
    let references = get(config, "targets");
    let app = follow(&host, &reply, entry(references, "name", "app"))?;
    let library = entry(references, "name", "lib");
    assert_eq!(
        get(at(items(get(&app, "dependencies")), 0)?, "id"),
        get(library, "id")
    );
    let dir_object = follow(&host, &reply, dir)?;
    let install = at(items(get(&dir_object, "installers")), 0)?;
    assert_eq!(get(install, "targetId"), get(&app, "id"));
    assert_eq!(get(install, "destination"), &Value::string("bin"));
    assert_eq!(
        get(get(get(&app, "install"), "prefix"), "path"),
        &Value::string("/probe")
    );

    let graph = get(&app, "backtraceGraph");
    assert_eq!(
        get(graph, "files"),
        &array([Value::string("CMakeLists.txt")])
    );
    let nodes = items(get(graph, "nodes"));
    let add = at(nodes, uint(get(&app, "backtrace"))?)?;
    assert_eq!(uint(get(add, "line"))?, 6);
    assert_eq!(
        at(items(get(graph, "commands")), uint(get(add, "command"))?)?,
        &Value::string("add_executable")
    );
    assert_eq!(uint(get(add, "parent"))?, 0);
    let group = at(items(get(&app, "compileGroups")), 0)?;
    let source_index = uint(at(items(get(group, "sourceIndexes")), 0)?)?;
    let source = at(items(get(&app, "sources")), source_index)?;
    assert_eq!(get(source, "path"), &Value::string("main.c"));
    assert_eq!(uint(get(source, "compileGroupIndex"))?, 0);
    let flag = at(items(get(group, "compileCommandFragments")), 0)?;
    assert_eq!(get(flag, "fragment"), &Value::string("-Wall"));
    let flag_location = at(nodes, uint(get(flag, "backtrace"))?)?;
    assert_eq!(uint(get(flag_location, "line"))?, 9);
    assert_eq!(
        get(at(items(get(group, "defines")), 0)?, "define"),
        &Value::string("NAME=1")
    );
    assert_eq!(
        get(at(items(get(group, "includes")), 0)?, "path"),
        &Value::string("/src/inc")
    );
    let pch = items(get(group, "precompileHeaders"));
    assert_eq!(pch.len(), 1);
    let header = at(pch, 0)?;
    assert_eq!(get(header, "header"), &Value::string("<stdio.h>"));
    assert_eq!(
        uint(get(at(nodes, uint(get(header, "backtrace"))?)?, "line"))?,
        12
    );
    let link = at(items(get(get(&app, "link"), "commandFragments")), 0)?;
    assert_eq!(get(link, "role"), &Value::string("libraries"));
    assert_eq!(get(link, "fragment"), &Value::string("liblib.a"));

    let cache = follow(&host, &reply, get(replies, "cache-v2"))?;
    let probe = entry(get(&cache, "entries"), "name", "PROBE");
    assert_eq!(get(probe, "type"), &Value::string("BOOL"));
    let properties = get(probe, "properties");
    for (name, value) in [
        ("ADVANCED", "1"),
        ("HELPSTRING", "Probe option"),
        ("STRINGS", "ON;OFF"),
    ] {
        assert_eq!(
            get(entry(properties, "name", name), "value"),
            &Value::string(value)
        );
    }
    let toolchains = follow(&host, &reply, get(replies, "toolchains-v1"))?;
    let c = entry(get(&toolchains, "toolchains"), "language", "C");
    assert_eq!(
        get(get(c, "compiler"), "path"),
        &Value::string("/usr/bin/cc")
    );
    assert_eq!(get(c, "sourceFileExtensions"), &array([Value::string("c")]));
    let cmake_files = follow(&host, &reply, get(replies, "cmakeFiles-v1"))?;
    let inputs = get(&cmake_files, "inputs");
    assert_eq!(
        items(inputs)
            .iter()
            .filter(|input| string(get(input, "path")) == b"/elsewhere/module.cmake")
            .count(),
        2
    );
    for (path, flag) in [
        ("/build/generated.cmake", "isGenerated"),
        ("/elsewhere/module.cmake", "isExternal"),
        ("/cmake/Modules/Check.cmake", "isCMake"),
    ] {
        assert_eq!(get(entry(inputs, "path", path), flag), &Bool(true));
    }
    let configure_log = follow(&host, &reply, get(replies, "configureLog-v1"))?;
    assert_eq!(
        get(&configure_log, "path"),
        &Value::string("/build/CMakeFiles/CMakeConfigureLog.yaml")
    );
    assert!(
        items(get(&configure_log, "eventKindNames")).contains(&Value::string("try_compile-v1"))
    );
    Ok(())
}

#[test]
fn indexes_subprojects_and_abstract_targets_per_configuration() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::NinjaMultiConfig);
    let child = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Backtrace::default(),
    )?;
    cache_entry(
        &mut model,
        "Child_SOURCE_DIR",
        b"/src/sub",
        CacheType::Static,
        "",
    );
    cache_entry(
        &mut model,
        "Child_BINARY_DIR",
        b"/build/sub",
        CacheType::Static,
        "",
    );
    model.add_target(Target::new(
        "api".into(),
        TargetKind::InterfaceLibrary,
        TargetOrigin::Normal,
        child,
        trace(Path::new("/src/sub"), 2, "add_library"),
        PolicyMap::default(),
    ))?;
    result.configs = ["Debug", "Release"]
        .map(|name| wefti_genex::ConfigId(name.into()))
        .into();
    for target in &mut result.targets {
        target.config.0 = "Debug".into();
    }
    let app = result
        .targets
        .iter()
        .find(|target| target.metadata.name == "app")
        .ok_or("missing resolved app target")?;
    let mut release = app.clone();
    release.config.0 = "Release".into();
    release.artifacts.file = Some("Release/app".into());
    result.targets.push(release);
    let install = model.installs.first_mut().ok_or("missing install rule")?;
    install.options.configurations = vec!["Release".into()];
    install.options.destination = Some("bin/release".into());
    result.install = wefti_resolve::lower::lower_install_manifest(&model, &result.targets);

    let mut imported = Target::new(
        "external".into(),
        TargetKind::SharedLibrary,
        TargetOrigin::Imported(wefti_model::ImportedVisibility::Local),
        DirId::ROOT,
        Backtrace::default(),
        PolicyMap::default(),
    );
    imported.props.set(
        "IMPORTED_LOCATION".into(),
        "/third-party/libexternal.dylib".into(),
    );
    model.add_target(imported)?;
    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let configs = get(&codemodel, "configurations");
    let debug = entry(configs, "name", "Debug");
    let release = entry(configs, "name", "Release");
    let debug_ref = entry(get(debug, "targets"), "name", "app");
    let release_ref = entry(get(release, "targets"), "name", "app");
    assert_eq!(get(debug_ref, "id"), get(release_ref, "id"));
    assert_ne!(get(debug_ref, "jsonFile"), get(release_ref, "jsonFile"));
    assert_eq!(items(get(release, "targets")).len(), 1);
    let debug_app = follow(&host, &reply, debug_ref)?;
    let release_app = follow(&host, &reply, release_ref)?;
    assert!(!fields(&debug_app).contains_key(b"install".as_slice()));
    let destination = at(items(get(get(&release_app, "install"), "destinations")), 0)?;
    assert_eq!(get(destination, "path"), &Value::string("bin/release"));

    for config in [debug, release] {
        let directories = items(get(config, "directories"));
        let projects = items(get(config, "projects"));
        let imported = follow(
            &host,
            &reply,
            entry(get(config, "abstractTargets"), "name", "external"),
        )?;
        assert_eq!(
            get(&imported, "nameOnDisk"),
            &Value::string("libexternal.dylib")
        );
        assert_eq!(
            get(at(items(get(&imported, "artifacts")), 0)?, "path"),
            &Value::string("/third-party/libexternal.dylib")
        );
        let api = entry(get(config, "abstractTargets"), "name", "api");
        let definition = follow(&host, &reply, api)?;
        assert_eq!(get(&definition, "abstract"), &Bool(true));
        let directory = at(directories, uint(get(api, "directoryIndex"))?)?;
        let project = at(projects, uint(get(api, "projectIndex"))?)?;
        assert_eq!(get(directory, "source"), &Value::string("sub"));
        assert_eq!(uint(get(directory, "parentIndex"))?, 0);
        assert_eq!(get(project, "name"), &Value::string("Child"));
        assert_eq!(uint(get(project, "parentIndex"))?, 0);
    }
    Ok(())
}

#[test]
fn codemodel_projects_follow_directory_project_identity() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model.generator = Some(GeneratorKind::Ninja);
    let root = DirId::ROOT;
    let set_project = |model: &mut ProjectModel, dir, name: &str| {
        model
            .dir_mut(dir)
            .props
            .set("_WEFTI_PROJECT_NAME".into(), name.into());
    };
    set_project(&mut model, root, "root");

    for (source, binary, project, names) in [
        ("inherit", "inherit", None, ["inherited", ""]),
        ("same", "same", Some("root"), ["same", ""]),
        (
            "shared",
            "first",
            Some("child"),
            ["abstract_first", "imported_first"],
        ),
        (
            "shared",
            "second",
            Some("child"),
            ["abstract_second", "imported_second"],
        ),
        ("replace", "replace", Some("earlier"), ["before", "after"]),
    ] {
        let dir = model.add_directory(
            root,
            format!("/src/{source}").into(),
            format!("/build/{binary}").into(),
            Backtrace::default(),
        )?;
        if let Some(project) = project {
            set_project(&mut model, dir, project);
        } else {
            model
                .dir_mut(dir)
                .vars
                .insert("PROJECT_NAME".into(), "fake".into());
        }
        for name in names.into_iter().filter(|name| !name.is_empty()) {
            if name == "after" {
                set_project(&mut model, dir, "later");
            }
            let origin = if name.starts_with("imported") {
                TargetOrigin::Imported(wefti_model::ImportedVisibility::Local)
            } else {
                TargetOrigin::Normal
            };
            model.add_target(Target::new(
                name.into(),
                TargetKind::InterfaceLibrary,
                origin,
                dir,
                Backtrace::default(),
                PolicyMap::default(),
            ))?;
        }
    }
    // The cache records the last build instance of the shared source directory.
    cache_entry(
        &mut model,
        "CMAKE_PROJECT_NAME",
        b"root",
        CacheType::Static,
        "",
    );
    cache_entry(
        &mut model,
        "child_SOURCE_DIR",
        b"/src/shared",
        CacheType::Static,
        "",
    );
    cache_entry(
        &mut model,
        "child_BINARY_DIR",
        b"/build/second",
        CacheType::Static,
        "",
    );

    let result = wefti_resolve::resolve(&model, &host, &[wefti_genex::ConfigId::default()])?;
    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let dir_projects = items(get(config, "directories"))
        .iter()
        .map(|dir| uint(get(dir, "projectIndex")))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(dir_projects, [0, 0, 0, 1, 2, 3]);

    for (project, (name, dirs, targets)) in items(get(config, "projects")).iter().zip([
        ("root", &[0, 1, 2][..], [6, 7]),
        ("child", &[3][..], [0, 4]),
        ("child", &[4][..], [1, 5]),
        ("later", &[5][..], [2, 3]),
    ]) {
        assert_eq!(string(get(project, "name")), name.as_bytes());
        let indexes = |key| {
            items(get(project, key))
                .iter()
                .map(uint)
                .collect::<TestResult<Vec<_>>>()
        };
        assert_eq!(indexes("directoryIndexes")?, dirs);
        assert_eq!(indexes("abstractTargetIndexes")?, targets);
    }
    let target_projects = items(get(config, "abstractTargets"))
        .iter()
        .map(|target| uint(get(target, "projectIndex")))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(target_projects, [1, 2, 3, 3, 1, 2, 0, 0]);
    Ok(())
}

#[test]
fn xcode_reports_configuration_artifacts_and_utility_targets() -> TestResult {
    check_ide_replies(GeneratorKind::Xcode, "", false)
}

#[test]
fn visual_studio_reports_configuration_artifacts_and_utility_targets() -> TestResult {
    for version in VsVersion::ALL {
        check_ide_replies(GeneratorKind::VisualStudio(version), ".exe", true)?;
    }
    Ok(())
}

/// Visual Studio makes `ALL_BUILD` in each project but only one `ZERO_CHECK`,
/// in the top directory. Each target and each `ALL_BUILD` depends on it. With
/// `USE_FOLDERS`, both utility targets are in `PREDEFINED_TARGETS_FOLDER`.
#[test]
fn visual_studio_has_one_top_zero_check_and_predefined_folders() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    model.global.props.set("USE_FOLDERS".into(), "ON".into());
    model
        .global
        .props
        .set("PREDEFINED_TARGETS_FOLDER".into(), "Predefined".into());
    let child = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Backtrace::default(),
    )?;
    let vars = &mut model.dir_mut(child).vars;
    vars.insert("PROJECT_SOURCE_DIR".into(), "/src/sub".into());
    vars.insert("PROJECT_NAME".into(), "Child".into());
    for (key, value) in [
        ("Child_SOURCE_DIR", b"/src/sub".as_slice()),
        ("Child_BINARY_DIR", b"/build/sub"),
    ] {
        cache_entry(&mut model, key, value, CacheType::Static, "");
    }
    result.configs = vec![wefti_genex::ConfigId("Debug".into())];
    for target in &mut result.targets {
        target.config.0 = "Debug".into();
    }

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = entry(get(&codemodel, "configurations"), "name", "Debug");
    let targets = items(get(config, "targets"));
    let named = |name: &str| {
        targets
            .iter()
            .filter(|target| get(target, "name") == &Value::string(name))
            .collect::<Vec<_>>()
    };
    let checks = named("ZERO_CHECK");
    assert_eq!(checks.len(), 1, "{targets:?}");
    let zero_id = get(checks.first().ok_or("missing ZERO_CHECK")?, "id");
    assert_eq!(zero_id, &Value::string("ZERO_CHECK::@6890427a1f51a3e7e1df"));
    let builds = named("ALL_BUILD");
    assert_eq!(builds.len(), 2, "{targets:?}");
    for reference in builds.into_iter().chain(checks) {
        let utility = follow(&host, &reply, reference)?;
        assert_eq!(
            get(get(&utility, "folder"), "name"),
            &Value::string("Predefined")
        );
        if get(&utility, "name") == &Value::string("ALL_BUILD") {
            assert!(
                items(get(&utility, "dependencies"))
                    .iter()
                    .any(|target| get(target, "id") == zero_id),
                "{utility:?}"
            );
        }
    }
    let child_project = entry(get(config, "projects"), "name", "Child");
    for index in items(get(child_project, "targetIndexes")) {
        let target = at(targets, uint(index)?)?;
        assert_ne!(get(target, "name"), &Value::string("ZERO_CHECK"));
    }
    Ok(())
}

/// Write the Visual Studio replies of the fixture after `setup`, and return
/// the codemodel target objects of the Debug configuration by name.
fn visual_studio_targets(
    setup: impl FnOnce(&mut ProjectModel),
) -> Result<Vec<(Value, Value)>, Box<dyn std::error::Error>> {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    setup(&mut model);
    result.configs = vec![wefti_genex::ConfigId("Debug".into())];
    for target in &mut result.targets {
        target.config.0 = "Debug".into();
    }
    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = entry(get(&codemodel, "configurations"), "name", "Debug");
    items(get(config, "targets"))
        .iter()
        .map(|reference| {
            let target = follow(&host, &reply, reference)?;
            Ok((get(reference, "name").clone(), target))
        })
        .collect()
}

/// Set policy CMP0143 of the top directory to `NEW`, as
/// `cmake_minimum_required(VERSION 4.0)` does.
fn cmp0143_new(model: &mut ProjectModel) {
    let mut policies = PolicyMap::default();
    let _ = policies.set(PolicyId::new(143), PolicyStatus::New);
    model.dir_mut(DirId::ROOT).final_policies = Some(policies);
}

/// The `FOLDER` and the `ZERO_CHECK` dependencies of the Visual Studio
/// utility targets follow `cmGlobalGenerator::UseFolderProperty` and
/// `CMAKE_SUPPRESS_REGENERATION`:
///
/// - Without `USE_FOLDERS`, CMP0143 `NEW` puts them in `CMakePredefinedTargets`.
/// - `USE_FOLDERS` `OFF` gives them no folder, also when CMP0143 is `NEW`.
/// - `CMAKE_SUPPRESS_REGENERATION` `ON` removes `ZERO_CHECK` and each
///   dependency on it.
#[test]
fn visual_studio_utility_folders_follow_cmp0143_use_folders_and_regeneration() -> TestResult {
    let folder = |target: &Value| {
        fields(target)
            .get(b"folder".as_slice())
            .map(|folder| get(folder, "name").clone())
    };
    let depends_on_zero_check = |target: &Value| {
        fields(target)
            .get(b"dependencies".as_slice())
            .is_some_and(|dependencies| {
                items(dependencies)
                    .iter()
                    .any(|dependency| string(get(dependency, "id")).starts_with(b"ZERO_CHECK::"))
            })
    };
    let predefined = Some(Value::string("CMakePredefinedTargets"));

    let targets = visual_studio_targets(cmp0143_new)?;
    for (name, target) in &targets {
        if matches!(string(name), b"ALL_BUILD" | b"ZERO_CHECK") {
            assert_eq!(folder(target), predefined, "{target:?}");
        }
    }
    assert!(
        targets
            .iter()
            .any(|(name, _)| name == &Value::string("ZERO_CHECK")),
        "{targets:?}"
    );
    assert!(
        targets
            .iter()
            .filter(|(name, _)| name != &Value::string("ZERO_CHECK"))
            .all(|(_, target)| depends_on_zero_check(target)),
        "{targets:?}"
    );

    let targets = visual_studio_targets(|model| {
        cmp0143_new(model);
        model.global.props.set("USE_FOLDERS".into(), "OFF".into());
    })?;
    for (_, target) in &targets {
        assert_eq!(folder(target), None, "{target:?}");
    }

    let targets = visual_studio_targets(|model| {
        cmp0143_new(model);
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("CMAKE_SUPPRESS_REGENERATION".into(), "ON".into());
    })?;
    assert!(
        targets
            .iter()
            .all(|(name, _)| name != &Value::string("ZERO_CHECK")),
        "{targets:?}"
    );
    let all_build = targets
        .iter()
        .find(|(name, _)| name == &Value::string("ALL_BUILD"))
        .map(|(_, target)| target)
        .ok_or("missing ALL_BUILD")?;
    assert_eq!(folder(all_build), predefined, "{all_build:?}");
    assert!(items(get(all_build, "sources")).is_empty(), "{all_build:?}");
    for (_, target) in &targets {
        assert!(!depends_on_zero_check(target), "{target:?}");
    }
    Ok(())
}

fn check_ide_replies(kind: GeneratorKind, suffix: &str, platform: bool) -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    if platform {
        cache_entry(
            &mut model,
            "CMAKE_GENERATOR",
            kind.name().as_bytes(),
            CacheType::Internal,
            "",
        );
        cache_entry(
            &mut model,
            "CMAKE_GENERATOR_PLATFORM",
            b"x64",
            CacheType::Internal,
            "",
        );
        model.generator = None;
    } else {
        model.generator = Some(kind);
    }
    let mut artifact_model = model.clone();
    artifact_model.generator = Some(kind);
    let app = artifact_model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app target")?;
    artifact_model
        .target_mut(app)
        .ok_or("missing app target")?
        .props
        .set("SUFFIX".into(), suffix.into());
    let debug = wefti_genex::ConfigId("Debug".into());
    let release = wefti_genex::ConfigId("Release".into());
    result.configs = vec![debug.clone(), release.clone()];
    let mut release_targets = result.targets.clone();
    for (targets, config) in [
        (&mut result.targets, debug),
        (&mut release_targets, release),
    ] {
        for target in targets {
            let raw = artifact_model
                .target(target.id)
                .ok_or("missing artifact target")?;
            target.artifacts =
                wefti_resolve::lower::compute_artifacts(&artifact_model, raw, &config);
            target.config = config.clone();
        }
    }
    result.targets.extend(release_targets);

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let generator = get(get(&index, "cmake"), "generator");
    assert_eq!(get(generator, "name"), &Value::string(kind.name()));
    assert_eq!(get(generator, "multiConfig"), &Bool(true));
    if platform {
        assert_eq!(get(generator, "platform"), &Value::string("x64"));
    }
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let configs = get(&codemodel, "configurations");
    assert_eq!(items(configs).len(), 2);
    for name in ["Debug", "Release"] {
        let config = entry(configs, "name", name);
        let targets = get(config, "targets");
        let app = entry(targets, "name", "app");
        let target = follow(&host, &reply, app)?;
        let artifacts = items(get(&target, "artifacts"));
        assert_eq!(artifacts.len(), 1);
        assert_eq!(
            get(at(artifacts, 0)?, "path"),
            &Value::string(format!("{name}/app{suffix}"))
        );
        assert_eq!(
            get(&target, "nameOnDisk"),
            &Value::string(format!("app{suffix}"))
        );

        let all = entry(targets, "name", "ALL_BUILD");
        let all = follow(&host, &reply, all)?;
        assert_eq!(get(&all, "type"), &Value::string("UTILITY"));
        assert_eq!(get(&all, "isGeneratorProvided"), &Bool(true));
        let zero_ref = entry(targets, "name", "ZERO_CHECK");
        let zero = follow(&host, &reply, zero_ref)?;
        assert_eq!(get(&zero, "isGeneratorProvided"), &Bool(true));
        // `ALL_BUILD` of Visual Studio has an empty `sources` array and no
        // `sourceGroups`. Its `ZERO_CHECK` has the `.rule` file of
        // `generate.stamp`, as in CMake's
        // `Tests/RunCMake/FileAPI/codemodel-v2-check.py`.
        if kind == GeneratorKind::Xcode {
            assert!(!items(get(&all, "sources")).is_empty(), "{all:?}");
        } else {
            assert!(items(get(&all, "sources")).is_empty(), "{all:?}");
            assert!(
                !fields(&all).contains_key(b"sourceGroups".as_slice()),
                "{all:?}"
            );
        }
        if kind == GeneratorKind::Xcode {
            assert!(fields(&zero).contains_key(b"sources".as_slice()));
        } else {
            let source = at(items(get(&zero, "sources")), 0)?;
            let rule_dir = HashAlgo::Md5.hex_digest(b"/build/CMakeFiles");
            assert_eq!(
                get(source, "path"),
                &Value::string(format!("/build/CMakeFiles/{rule_dir}/generate.stamp.rule"))
            );
            assert_eq!(get(source, "isGenerated"), &Bool(true));
            let group = at(items(get(&zero, "sourceGroups")), 0)?;
            assert_eq!(get(group, "name"), &Value::string("CMake Rules"));
            // Every other target depends on `ZERO_CHECK`.
            let app = follow(&host, &reply, app)?;
            assert!(
                items(get(&app, "dependencies"))
                    .iter()
                    .any(|target| get(target, "id") == get(zero_ref, "id")),
                "{app:?}"
            );
        }
        for dependency in [app, zero_ref] {
            assert!(
                items(get(&all, "dependencies"))
                    .iter()
                    .any(|target| get(target, "id") == get(dependency, "id"))
            );
        }
        let directory = at(items(get(config, "directories")), 0)?;
        assert_eq!(
            items(get(directory, "targetIndexes")).len(),
            items(targets).len()
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn cmake_451_oracle_matches_reply_schema() -> TestResult {
    use std::{path::PathBuf, time::Duration};

    use wefti_host::{CommandSpec, Input, NativeHost, Output, ProcessResult, RunRequest};

    let host = NativeHost::new()?;
    let Some(oracle) = host.env_get(b"WEFTI_TEST_REFERENCE_CMAKE") else {
        return Ok(());
    };
    struct Temp<'a>(&'a NativeHost, PathBuf);
    impl Drop for Temp<'_> {
        fn drop(&mut self) {
            let _ = self.0.remove_dir_all(&self.1);
        }
    }

    let time = host.now();
    let temp = Temp(
        &host,
        Path::new("/tmp").join(format!(
            "wefti-fileapi-{}-{}-{}",
            host.system().pid,
            time.secs,
            time.nanos
        )),
    );
    let source = temp.1.join("src");
    let oracle_build = temp.1.join("oracle");
    let build = temp.1.join("wefti");
    write(
        &host,
        &source.join("CMakeLists.txt"),
        br#"cmake_minimum_required(VERSION 4.5)
project(Probe C)
option(PROBE "Probe option" ON)
set_property(CACHE PROBE PROPERTY STRINGS ON OFF)
add_library(lib STATIC main.c)
add_executable(app main.c)
target_include_directories(app PRIVATE inc)
target_compile_definitions(app PRIVATE NAME=1)
target_compile_options(app PRIVATE -Wall)
target_link_libraries(app PRIVATE lib)
install(TARGETS app)
mark_as_advanced(PROBE)
"#,
    )?;
    write(
        &host,
        &source.join("main.c"),
        b"int main(void) { return 0; }\n",
    )?;
    query_files(&host, &oracle_build)?;
    let result = host.run(
        &RunRequest {
            pipeline: vec![CommandSpec {
                program: oracle,
                args: vec![
                    "-S".into(),
                    from_native_cmake(&source),
                    "-B".into(),
                    from_native_cmake(&oracle_build),
                    "-G".into(),
                    "Ninja".into(),
                    "-DCMAKE_INSTALL_PREFIX=/probe".into(),
                ],
            }],
            cwd: temp.1.clone(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(45)),
            tee: false,
            default_error_mode: false,
        },
        &mut |_, _| {},
    )?;
    assert_eq!(
        result.results,
        [ProcessResult::Exited(0)],
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );

    query_files(&host, &build)?;
    let (model, result) = fixture(&source, &build)?;
    write_replies(&model, &result, &host, &build)?;
    let expected_dir = oracle_build.join(API_DIR).join("reply");
    let actual_dir = build.join(API_DIR).join("reply");
    let (_, expected) = index(&host, &expected_dir)?;
    let (_, actual) = index(&host, &actual_dir)?;
    assert_fields(&actual, &expected, &["cmake", "objects", "reply"]);
    assert_eq!(
        get(get(&actual, "cmake"), "version"),
        get(get(&expected, "cmake"), "version")
    );
    let actual_replies = get(&actual, "reply");
    let expected_replies = get(&expected, "reply");
    for (query, payload) in [
        ("codemodel-v2", "configurations"),
        ("cache-v2", "entries"),
        ("toolchains-v1", "toolchains"),
        ("cmakeFiles-v1", "inputs"),
        ("configureLog-v1", "eventKindNames"),
    ] {
        let actual = follow(&host, &actual_dir, get(actual_replies, query))?;
        let expected = follow(&host, &expected_dir, get(expected_replies, query))?;
        assert_fields(&actual, &expected, &["kind", "version", payload]);
        assert_eq!(get(&actual, "kind"), get(&expected, "kind"));
        assert_eq!(get(&actual, "version"), get(&expected, "version"));
        match query {
            "codemodel-v2" => {
                compare_codemodel(&host, &actual_dir, &actual, &expected_dir, &expected)?;
            }
            "cache-v2" => {
                let actual = entry(get(&actual, payload), "name", "PROBE");
                let expected = entry(get(&expected, payload), "name", "PROBE");
                for key in ["name", "type", "value", "properties"] {
                    assert_eq!(get(actual, key), get(expected, key));
                }
            }
            "toolchains-v1" => {
                let actual = get(entry(get(&actual, payload), "language", "C"), "compiler");
                let expected = get(entry(get(&expected, payload), "language", "C"), "compiler");
                assert_fields(actual, expected, &["path", "id", "version", "implicit"]);
            }
            "cmakeFiles-v1" => assert_eq!(
                entry(get(&actual, payload), "path", "CMakeLists.txt"),
                entry(get(&expected, payload), "path", "CMakeLists.txt"),
            ),
            "configureLog-v1" => assert_eq!(get(&actual, payload), get(&expected, payload)),
            _ => unreachable!(),
        }
    }
    let state = |value| get(get(value, "client-test"), "query.json");
    for key in ["client", "requests"] {
        assert_eq!(
            get(state(actual_replies), key),
            get(state(expected_replies), key)
        );
    }
    assert_eq!(
        at(items(get(state(actual_replies), "responses")), 1)?,
        at(items(get(state(expected_replies), "responses")), 1)?
    );
    Ok(())
}

#[cfg(unix)]
fn assert_fields(actual: &Value, expected: &Value, keys: &[&str]) {
    for key in keys {
        assert_eq!(
            std::mem::discriminant(get(actual, key)),
            std::mem::discriminant(get(expected, key)),
            "{key}"
        );
    }
}

#[cfg(unix)]
fn compare_codemodel(
    host: &dyn Host,
    actual_dir: &Path,
    actual: &Value,
    expected_dir: &Path,
    expected: &Value,
) -> TestResult {
    let actual = at(items(get(actual, "configurations")), 0)?;
    let expected = at(items(get(expected, "configurations")), 0)?;
    assert_fields(
        actual,
        expected,
        &[
            "name",
            "directories",
            "projects",
            "targets",
            "abstractTargets",
        ],
    );
    let actual = follow(
        host,
        actual_dir,
        entry(get(actual, "targets"), "name", "app"),
    )?;
    let expected = follow(
        host,
        expected_dir,
        entry(get(expected, "targets"), "name", "app"),
    )?;
    assert_fields(
        &actual,
        &expected,
        &[
            "name",
            "id",
            "type",
            "paths",
            "artifacts",
            "backtrace",
            "backtraceGraph",
            "compileGroups",
            "link",
            "sources",
            "dependencies",
            "install",
        ],
    );
    for field in ["type", "paths", "artifacts", "nameOnDisk"] {
        assert_eq!(get(&actual, field), get(&expected, field));
    }
    assert_fields(
        get(&actual, "backtraceGraph"),
        get(&expected, "backtraceGraph"),
        &["files", "commands", "nodes"],
    );
    let actual_group = at(items(get(&actual, "compileGroups")), 0)?;
    let expected_group = at(items(get(&expected, "compileGroups")), 0)?;
    assert_fields(
        actual_group,
        expected_group,
        &[
            "language",
            "compileCommandFragments",
            "defines",
            "includes",
            "sourceIndexes",
        ],
    );
    let actual_flag = entry(
        get(actual_group, "compileCommandFragments"),
        "fragment",
        "-Wall",
    );
    let expected_flag = entry(
        get(expected_group, "compileCommandFragments"),
        "fragment",
        "-Wall",
    );
    assert_fields(actual_flag, expected_flag, &["fragment", "backtrace"]);
    let actual_link = get(&actual, "link");
    let expected_link = get(&expected, "link");
    assert_fields(
        actual_link,
        expected_link,
        &["language", "commandFragments"],
    );
    assert_eq!(
        get(
            entry(get(actual_link, "commandFragments"), "role", "libraries"),
            "fragment"
        ),
        get(
            entry(get(expected_link, "commandFragments"), "role", "libraries"),
            "fragment"
        )
    );
    Ok(())
}

#[test]
fn codemodel_deduplicates_identical_compile_groups_and_preserves_directory_and_fileset_rules()
-> TestResult {
    let host = PureHost::default();
    let src = Path::new("/src");
    let bld = Path::new("/bld");
    write(&host, &src.join("a.c"), b"int a(void){return 0;}\n")?;
    write(&host, &src.join("b.c"), b"int b(void){return 1;}\n")?;
    write(&host, &src.join("z_dir/z1.h"), b"")?;
    write(&host, &src.join("a_dir/a1.h"), b"")?;
    write(&host, &src.join("z_dir/sub/z2.h"), b"")?;
    write(&host, &src.join("a_dir/sub/a2.h"), b"")?;
    write(&host, &bld.join(".cmake/api/v1/query/codemodel-v2"), b"")?;

    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    model.set_root_dirs("/src".into(), "/bld".into());
    let root = model.dir_mut(DirId::ROOT);
    root.vars.insert("CMAKE_C_COMPILER".into(), "cc".into());
    // Give both a.c and b.c identical source-level COMPILE_FLAGS (no per-source backtrace diff).
    root.source_props
        .entry("/src/a.c".into())
        .or_default()
        .set("COMPILE_FLAGS".into(), "-Wno-unused".into());
    root.source_props
        .entry("/src/b.c".into())
        .or_default()
        .set("COMPILE_FLAGS".into(), "-Wno-unused".into());

    let mut target = Target::new(
        "mylib".into(),
        TargetKind::StaticLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        trace(src, 1, "add_library"),
        PolicyMap::default(),
    );
    target.sources.push(tagged(src, 1, "add_library", b"a.c"));
    target.sources.push(tagged(src, 1, "add_library", b"b.c"));
    let target_id = model.add_target(target)?;

    let fset = wefti_model::FileSet {
        target: target_id,
        name: "hdrs".into(),
        kind: wefti_model::FileSetKind::Headers,
        scope: wefti_model::UsageScope::Public,
        base_dirs: vec![
            tagged(src, 2, "target_sources", b"z_dir"),
            tagged(src, 2, "target_sources", b"a_dir"),
        ],
        files: vec![
            tagged(src, 2, "target_sources", b"z_dir/z1.h"),
            tagged(src, 2, "target_sources", b"a_dir/a1.h"),
            tagged(src, 2, "target_sources", b"z_dir/sub/z2.h"),
            tagged(src, 2, "target_sources", b"a_dir/sub/a2.h"),
        ],
        props: Default::default(),
    };
    let set_id = model.add_file_set(fset)?;
    model
        .target_mut(target_id)
        .expect("target exists")
        .file_sets
        .push(set_id);

    // Install FILE_SET and two DIRECTORY rules (trailing slash and `dir/.`).
    let rule_idx = model.installs.len();
    model.installs.push(InstallRule {
        dir: DirId::ROOT,
        kind: InstallKind::Targets {
            targets: vec![target_id],
            export: None,
        },
        options: InstallOptions::default(),
        backtrace: trace(src, 3, "install"),
    });
    for (i, arg) in [
        "TARGETS",
        "mylib",
        "FILE_SET",
        "hdrs",
        "DESTINATION",
        "include",
    ]
    .into_iter()
    .enumerate()
    {
        model.global.props.set(
            format!("_WEFTI_INSTALL_{rule_idx}_ARG{i}").into(),
            arg.into(),
        );
    }
    model.installs.push(InstallRule {
        dir: DirId::ROOT,
        kind: InstallKind::Directory(vec![tagged(src, 4, "install", b"/src/z_dir/.")]),
        options: InstallOptions {
            destination: Some("share/cmake/Pkg/".into()),
            ..InstallOptions::default()
        },
        backtrace: trace(src, 4, "install"),
    });

    let result = wefti_resolve::resolve(&model, &host, &[])?;
    write_replies(&model, &result, &host, bld)?;

    let reply = bld.join(API_DIR).join("reply");
    let (_, idx) = index(&host, &reply)?;
    let cm_ref = entry(get(&idx, "objects"), "kind", "codemodel");
    let cm = follow(&host, &reply, cm_ref)?;
    let cfg = at(items(get(&cm, "configurations")), 0)?;

    // 1. Both a.c and b.c merge into ONE compileGroup with sourceIndexes [0, 1].
    let target_json = follow(&host, &reply, entry(get(cfg, "targets"), "name", "mylib"))?;
    let groups = items(get(&target_json, "compileGroups"));
    assert_eq!(groups.len(), 1, "identical compileGroups must merge");
    let src_indices: Vec<usize> = items(get(&groups[0], "sourceIndexes"))
        .iter()
        .map(uint)
        .collect::<TestResult<_>>()?;
    assert_eq!(src_indices, vec![0, 1]);

    // 2. Directory installer preserves trailing slash on destination and `z_dir/.` path;
    //    fileSet installer groups paths by relative subdir while preserving declaration order.
    let dir_json = follow(&host, &reply, at(items(get(cfg, "directories")), 0)?)?;
    let installers = items(get(&dir_json, "installers"));
    let fset_inst = entry(get(&dir_json, "installers"), "type", "fileSet");
    let fset_paths: Vec<String> = items(get(fset_inst, "paths"))
        .iter()
        .map(|p| match p {
            Value::String(s) => s.to_string(),
            Object(_) => format!(
                "{}->{}",
                BString::from(string(get(p, "from"))),
                BString::from(string(get(p, "to")))
            ),
            other => panic!("unexpected path {other:?}"),
        })
        .collect();
    assert_eq!(
        fset_paths,
        vec![
            "z_dir/z1.h",
            "a_dir/a1.h",
            "z_dir/sub/z2.h->sub/z2.h",
            "a_dir/sub/a2.h->sub/a2.h",
        ]
    );
    let dir_inst = installers
        .iter()
        .find(|inst| string(get(inst, "type")) == b"directory")
        .expect("directory installer");
    assert_eq!(string(get(dir_inst, "destination")), b"share/cmake/Pkg/");
    assert_eq!(string(at(items(get(dir_inst, "paths")), 0)?), b"z_dir/.");
    Ok(())
}

/// Visual Studio link library fragments follow
/// `cmLinkLineComputer::ConvertToLinkReference`: a library file is relative to
/// the target binary directory and has Windows separators. The last fragment
/// has `CMAKE_<LANG>_STANDARD_LIBRARIES` (`ComputeLinkLibraries`).
#[test]
fn visual_studio_link_libraries_are_relative_with_standard_libraries() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Default::default(),
    )?;
    let x = model.add_directory(
        sub,
        "/src/sub/x".into(),
        "/build/sub/x".into(),
        Default::default(),
    )?;
    model.dir_mut(x).vars.insert(
        "CMAKE_C_STANDARD_LIBRARIES".into(),
        "kernel32.lib user32.lib ".into(),
    );
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    model.target_mut(app).ok_or("missing app")?.dir = x;
    result.configs = vec![wefti_genex::ConfigId("Debug".into())];
    for target in &mut result.targets {
        target.config.0 = "Debug".into();
    }
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.metadata.source_dir = "/src/sub/x".into();
    target.metadata.binary_dir = "/build/sub/x".into();
    let link = target.link.as_mut().ok_or("missing app link")?;
    // A relative item from `target_link_libraries()` is not a build tree file.
    model
        .target_mut(app)
        .ok_or("missing app")?
        .usage
        .link_libraries = Some(
        ["sub/foo.lib", r"..\x\y.lib", "$(VCPKG_ROOT)/lib/z.lib"]
            .into_iter()
            .map(|text| wefti_model::LinkItem {
                text: BT::new(text.into(), Backtrace::default()),
                lookup_dir: x,
                opens_lookup_scope: false,
                closes_lookup_scope: false,
                scope: None,
            })
            .collect(),
    );
    link.fragments = [
        "sub/foo.lib",
        r"'..\x\y.lib'",
        "'$(VCPKG_ROOT)/lib/z.lib'",
        "`pkg-config --libs x/y`",
        "SHELL:sub/s.lib",
        "LINKER:sub/l.lib",
        "lib/Debug/a.lib",
        "./top.lib",
        "'/build/my dir/b.lib'",
        "advapi32.lib",
        "-flag",
    ]
    .into_iter()
    .map(|text| LinkFragment {
        text: BT::new(text.into(), Backtrace::default()),
        role: LinkFragmentRole::Libraries,
    })
    .collect();

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = entry(get(&codemodel, "configurations"), "name", "Debug");
    let reference = items(get(config, "targets"))
        .iter()
        .find(|target| get(target, "name") == &Value::string("app"))
        .ok_or("missing app target")?;
    let app_reply = follow(&host, &reply, reference)?;
    let fragments: Vec<&[u8]> = items(get(get(&app_reply, "link"), "commandFragments"))
        .iter()
        .filter(|fragment| string(get(fragment, "role")) == b"libraries")
        .map(|fragment| string(get(fragment, "fragment")))
        .collect();
    assert_eq!(
        fragments,
        [
            b"sub/foo.lib".as_slice(),
            br"..\x\y.lib",
            b"$(VCPKG_ROOT)/lib/z.lib",
            b"`pkg-config --libs x/y`",
            b"SHELL:sub/s.lib",
            b"LINKER:sub/l.lib",
            br"..\..\lib\Debug\a.lib",
            br"..\..\top.lib",
            br#""..\..\my dir\b.lib""#,
            b"advapi32.lib",
            b"-flag",
            b"kernel32.lib user32.lib",
        ]
    );
    Ok(())
}

/// `cmLocalGenerator::GetTargetFlags` keeps `CMAKE_<LANG>_CREATE_WIN32_EXE` and
/// the `LINK_FLAGS` property in separate link flag entries. The module
/// definition flag (`AppendModuleDefinitionFlag`) ends the last entry, with a
/// path relative to the target binary directory.
#[test]
fn visual_studio_link_flags_keep_creation_flags_and_module_definition_apart() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    let root = model.dir_mut(DirId::ROOT);
    for (name, value) in [
        ("CMAKE_EXE_LINKER_FLAGS", "/machine:x64"),
        ("CMAKE_C_CREATE_WIN32_EXE", "/subsystem:windows"),
        ("CMAKE_C_CREATE_CONSOLE_EXE", "/subsystem:console"),
        ("CMAKE_C_LINK_DEF_FILE_FLAG", "/DEF:"),
    ] {
        root.vars.insert(name.into(), value.into());
    }
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    let raw = model.target_mut(app).ok_or("missing app")?;
    for (name, value) in [
        ("WIN32_EXECUTABLE", "ON"),
        ("LINK_FLAGS", "/ENTRY:mainCRTStartup"),
        ("ENABLE_EXPORTS", "ON"),
    ] {
        raw.props.set(name.into(), value.into());
    }
    result.configs = vec![wefti_genex::ConfigId("Debug".into())];
    for target in &mut result.targets {
        target.config.0 = "Debug".into();
    }
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.ide = Some(Box::new(wefti_resolve::ide::IdeFacts {
        sources: vec![wefti_resolve::ide::IdeSource {
            path: "/build/app exports.def".into(),
            kind: wefti_resolve::ide::IdeSourceKind::Other,
            group: BString::default(),
            generated: true,
            excluded_configs: Vec::new(),
            file_set: None,
            package_location: None,
            skip_precompile_headers: false,
            compile: None,
        }],
        ..Default::default()
    }));

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = entry(get(&codemodel, "configurations"), "name", "Debug");
    let reference = items(get(config, "targets"))
        .iter()
        .find(|target| get(target, "name") == &Value::string("app"))
        .ok_or("missing app target")?;
    let app_reply = follow(&host, &reply, reference)?;
    let fragments = items(get(get(&app_reply, "link"), "commandFragments"));
    let flags: Vec<&[u8]> = fragments
        .iter()
        .filter(|fragment| string(get(fragment, "role")) == b"flags")
        .map(|fragment| string(get(fragment, "fragment")))
        .collect();
    assert_eq!(
        flags,
        [
            b"/machine:x64".as_slice(),
            b"/subsystem:windows",
            b"/ENTRY:mainCRTStartup",
            br#"/DEF:"app exports.def""#,
        ]
    );
    // CMake gives these flag fragments no backtrace.
    assert!(
        fragments
            .iter()
            .filter(|fragment| string(get(fragment, "role")) == b"flags")
            .all(|fragment| fields(fragment).get(b"backtrace".as_slice()).is_none()),
        "{fragments:?}"
    );
    Ok(())
}

#[test]
fn xcode_codemodel_sorts_generator_targets_and_matches_their_details() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::Xcode);
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Default::default(),
    )?;
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    model.target_mut(app).ok_or("missing app")?.dir = sub;
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.metadata.source_dir = "/src/sub".into();
    target.metadata.binary_dir = "/build/sub".into();
    let link = target.link.as_mut().ok_or("missing app link")?;
    // C sources linked with C++ get the Xcode `ForceLinkerLanguage` source.
    link.language = "CXX".into();
    link.fragments = vec![
        LinkFragment {
            text: BT::new("/build/Debug/liblib.a".into(), Backtrace::default()),
            role: LinkFragmentRole::Libraries,
        },
        LinkFragment {
            text: BT::new("/usr/lib/libz.tbd".into(), Backtrace::default()),
            role: LinkFragmentRole::Libraries,
        },
    ];

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let targets = items(get(config, "targets"));

    // C1: every target, the generator-provided ones too, in name order.
    let names: Vec<&[u8]> = targets
        .iter()
        .map(|target| string(get(target, "name")))
        .collect();
    assert_eq!(
        names,
        [b"ALL_BUILD".as_slice(), b"ZERO_CHECK", b"app", b"lib"]
    );
    let directories = items(get(config, "directories"));
    let indexes = |value: &Value| -> TestResult<Vec<usize>> {
        items(get(value, "targetIndexes"))
            .iter()
            .map(uint)
            .collect()
    };
    assert_eq!(indexes(at(directories, 0)?)?, [0, 1, 3]);
    assert_eq!(indexes(at(directories, 1)?)?, [2]);
    assert_eq!(
        indexes(at(items(get(config, "projects")), 0)?)?,
        [0, 1, 2, 3]
    );
    let root = follow(&host, &reply, at(directories, 0)?)?;
    let installer = at(items(get(&root, "installers")), 0)?;
    assert_eq!(uint(get(installer, "targetIndex"))?, 2);
    assert_eq!(get(installer, "targetId"), get(at(targets, 2)?, "id"));

    // C2: the sources of the generator-provided targets.
    for (position, name) in [(0, "ALL_BUILD"), (1, "ZERO_CHECK")] {
        let reply_target = follow(&host, &reply, at(targets, position)?)?;
        let sources = items(get(&reply_target, "sources"));
        let paths: Vec<&[u8]> = sources
            .iter()
            .map(|source| string(get(source, "path")))
            .collect();
        let output = format!("/build/CMakeFiles/{name}");
        let rule = format!("{output}.rule");
        assert_eq!(paths, [output.as_bytes(), rule.as_bytes()]);
        for source in sources {
            assert_eq!(get(source, "isGenerated"), &Bool(true));
            assert_eq!(uint(get(source, "backtrace"))?, 0);
        }
        let groups: Vec<&[u8]> = items(get(&reply_target, "sourceGroups"))
            .iter()
            .map(|group| string(get(group, "name")))
            .collect();
        assert_eq!(groups, [b"".as_slice(), b"CMake Rules"]);
    }

    // C3: every target except `ZERO_CHECK` depends on `ZERO_CHECK`.
    let zero_id = get(at(targets, 1)?, "id");
    let zero = follow(&host, &reply, at(targets, 1)?)?;
    assert!(fields(&zero).get(b"dependencies".as_slice()).is_none());
    for position in [0, 2, 3] {
        let reply_target = follow(&host, &reply, at(targets, position)?)?;
        let first = at(items(get(&reply_target, "dependencies")), 0)?;
        assert_eq!(get(first, "id"), zero_id);
    }

    // C4: link items are relative to the binary directory of the target.
    let app_reply = follow(&host, &reply, at(targets, 2)?)?;
    let fragments: Vec<&[u8]> = items(get(get(&app_reply, "link"), "commandFragments"))
        .iter()
        .filter(|fragment| string(get(fragment, "role")) == b"libraries")
        .map(|fragment| string(get(fragment, "fragment")))
        .collect();
    assert_eq!(
        fragments,
        [b"../Debug/liblib.a".as_slice(), b"/usr/lib/libz.tbd"]
    );

    // C6: the `ForceLinkerLanguage` source has a CXX compile group.
    let force = items(get(&app_reply, "sources"))
        .iter()
        .find(|source| {
            string(get(source, "path")) == b"/build/sub/CMakeFiles/app-CMakeForceLinker.cxx"
        })
        .ok_or("missing ForceLinker source")?;
    assert!(fields(force).get(b"isGenerated".as_slice()).is_none());
    let group = at(
        items(get(&app_reply, "compileGroups")),
        uint(get(force, "compileGroupIndex"))?,
    )?;
    assert_eq!(get(group, "language"), &Value::string("CXX"));
    Ok(())
}

/// The `libraries` link fragments of `app` in an Xcode reply. The project has the
/// top source directory `source` and the top build directory `build`, and `app` is
/// in the top directory. `paths` are the link items of `app`.
fn xcode_app_link_libraries(source: &str, build: &str, paths: &[&str]) -> TestResult<Vec<BString>> {
    let host = PureHost::default();
    let build_path = Path::new(build);
    let (mut model, mut result) = fixture(Path::new(source), build_path)?;
    model.generator = Some(GeneratorKind::Xcode);
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.metadata.source_dir = source.into();
    target.metadata.binary_dir = build.into();
    let link = target.link.as_mut().ok_or("missing app link")?;
    link.fragments = paths
        .iter()
        .map(|path| LinkFragment {
            text: BT::new((*path).into(), Backtrace::default()),
            role: LinkFragmentRole::Libraries,
        })
        .collect();
    write(
        &host,
        &build_path.join(API_DIR).join("query/codemodel-v2"),
        b"",
    )?;
    write_replies(&model, &result, &host, build_path)?;
    let reply = build_path.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let app_reply = follow(&host, &reply, entry(get(config, "targets"), "name", "app"))?;
    Ok(items(get(get(&app_reply, "link"), "commandFragments"))
        .iter()
        .filter(|fragment| string(get(fragment, "role")) == b"libraries")
        .map(|fragment| BString::from(string(get(fragment, "fragment"))))
        .collect())
}

#[test]
fn xcode_link_items_mask_the_outer_tree_when_one_tree_contains_the_other() -> TestResult {
    // BinInSrc: a path in the source tree outside the build tree stays absolute.
    assert_eq!(
        xcode_app_link_libraries(
            "/src",
            "/src/build",
            &["/src/build/Debug/liblib.a", "/src/vendor/libfoo.a"]
        )?,
        ["Debug/liblib.a", "/src/vendor/libfoo.a"]
    );
    // SrcInBin: a path in the source tree is not in the build tree.
    assert_eq!(
        xcode_app_link_libraries(
            "/b/src",
            "/b",
            &["/b/Debug/liblib.a", "/b/src/vendor/libfoo.a"]
        )?,
        ["Debug/liblib.a", "/b/src/vendor/libfoo.a"]
    );
    // InSource: the two trees are the same, so no path is masked.
    assert_eq!(
        xcode_app_link_libraries("/p", "/p", &["/p/vendor/libfoo.a", "/other/libz.a"])?,
        ["vendor/libfoo.a", "/other/libz.a"]
    );
    Ok(())
}

#[test]
fn xcode_target_outside_a_project_directory_uses_the_last_indexed_zero_check() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::Xcode);
    let project = |model: &mut ProjectModel, dir: DirId, name: &str, source: &str| {
        let vars = &mut model.dir_mut(dir).vars;
        vars.insert("PROJECT_NAME".into(), name.into());
        vars.insert("PROJECT_SOURCE_DIR".into(), source.into());
    };
    project(&mut model, DirId::ROOT, "Probe", "/src");
    let alpha = model.add_directory(
        DirId::ROOT,
        "/src/alpha".into(),
        "/build/alpha".into(),
        Default::default(),
    )?;
    project(&mut model, alpha, "Alpha", "/src/alpha");
    let plain = model.add_directory(
        alpha,
        "/src/alpha/plain".into(),
        "/build/alpha/plain".into(),
        Default::default(),
    )?;
    project(&mut model, plain, "Alpha", "/src/alpha");
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    model.target_mut(app).ok_or("missing app")?.dir = plain;
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.metadata.source_dir = "/src/alpha/plain".into();
    target.metadata.binary_dir = "/build/alpha/plain".into();

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let targets = items(get(config, "targets"));
    let zero_check = |directory: usize| -> TestResult<&Value> {
        let zero = targets
            .iter()
            .find(|target| {
                string(get(target, "name")) == b"ZERO_CHECK"
                    && uint(get(target, "directoryIndex")).ok() == Some(directory)
            })
            .ok_or("missing ZERO_CHECK")?;
        Ok(get(zero, "id"))
    };
    // "Probe" is after "Alpha" in name order, so CMake indexes its ZERO_CHECK last.
    let probe = zero_check(DirId::ROOT.index())?;
    let other = zero_check(alpha.index())?;
    assert_ne!(probe, other);
    let app_reply = follow(&host, &reply, entry(get(config, "targets"), "name", "app"))?;
    let dependencies: Vec<&Value> = items(get(&app_reply, "dependencies"))
        .iter()
        .map(|dependency| get(dependency, "id"))
        .collect();
    assert!(dependencies.contains(&probe), "{dependencies:?}");
    assert!(!dependencies.contains(&other), "{dependencies:?}");
    Ok(())
}

#[test]
fn xcode_subproject_reply_matches_cmake_flag_escape_includes_and_all_build() -> TestResult {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(GeneratorKind::Xcode);
    let sdk = "/SDKs/MacOSX.sdk/usr/include";

    let project = |model: &mut ProjectModel, dir: DirId, name: &str, source: &str| {
        let vars = &mut model.dir_mut(dir).vars;
        vars.insert("PROJECT_NAME".into(), name.into());
        vars.insert("PROJECT_SOURCE_DIR".into(), source.into());
    };
    project(&mut model, DirId::ROOT, "Probe", "/src");
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Default::default(),
    )?;
    project(&mut model, sub, "Sub", "/src/sub");
    model
        .dir_mut(sub)
        .vars
        .insert("CMAKE_C_IMPLICIT_INCLUDE_DIRECTORIES".into(), sdk.into());
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    model.target_mut(app).ok_or("missing app")?.dir = sub;
    let target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?;
    target.metadata.source_dir = "/src/sub".into();
    target.metadata.binary_dir = "/build/sub".into();
    let group = target
        .compile_groups
        .first_mut()
        .ok_or("missing app group")?;
    group.flags = vec![tagged(
        Path::new("/src"),
        9,
        "target_compile_options",
        b"-Wno-c++98-compat",
    )];
    group.includes.push(InterfaceInclude {
        path: tagged(
            Path::new("/src"),
            7,
            "target_include_directories",
            sdk.as_bytes(),
        ),
        system: false,
    });

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let targets = items(get(config, "targets"));
    let id_of = |name: &str, directory: usize| -> TestResult<BString> {
        let found = targets
            .iter()
            .find(|target| {
                string(get(target, "name")) == name.as_bytes()
                    && uint(get(target, "directoryIndex")).ok() == Some(directory)
            })
            .ok_or("missing target")?;
        Ok(string(get(found, "id")).into())
    };
    let dependencies = |directory: usize| -> TestResult<Vec<BString>> {
        let all_build = targets
            .iter()
            .find(|target| {
                string(get(target, "name")) == b"ALL_BUILD"
                    && uint(get(target, "directoryIndex")).ok() == Some(directory)
            })
            .ok_or("missing ALL_BUILD")?;
        let all_build = follow(&host, &reply, all_build)?;
        Ok(items(get(&all_build, "dependencies"))
            .iter()
            .map(|dependency| string(get(dependency, "id")).into())
            .collect())
    };
    let (lib, app_id) = (
        id_of("lib", DirId::ROOT.index())?,
        id_of("app", sub.index())?,
    );
    // The Sub project also holds `lib`, but its `ALL_BUILD` builds only `app`.
    let sub_all = dependencies(sub.index())?;
    assert!(sub_all.contains(&app_id), "{sub_all:?}");
    assert!(!sub_all.contains(&lib), "{sub_all:?}");
    let root_all = dependencies(DirId::ROOT.index())?;
    assert!(
        root_all.contains(&app_id) && root_all.contains(&lib),
        "{root_all:?}"
    );

    let app_reply = follow(&host, &reply, entry(get(config, "targets"), "name", "app"))?;
    let group = at(items(get(&app_reply, "compileGroups")), 0)?;
    let fragments: Vec<&[u8]> = items(get(group, "compileCommandFragments"))
        .iter()
        .map(|fragment| string(get(fragment, "fragment")))
        .collect();
    assert!(
        fragments.contains(&b"'-Wno-c++98-compat'".as_slice()),
        "{fragments:?}"
    );
    let includes: Vec<&[u8]> = items(get(group, "includes"))
        .iter()
        .map(|include| string(get(include, "path")))
        .collect();
    assert!(!includes.contains(&sdk.as_bytes()), "{includes:?}");
    assert!(!includes.is_empty(), "{includes:?}");
    Ok(())
}

#[test]
fn xcode_target_objects_use_the_build_system_object_directory_once() -> TestResult {
    let expected = "/build/build/objs.build/$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME)/$(OBJECT_FILE_DIR_normal:base)/arm64/o.o";
    let object = "build/objs.build/Debug/Objects-normal/arm64/o.o";
    for from in [ObjectsFrom::Sources, ObjectsFrom::InterfaceSources] {
        let objects = target_object_sources(GeneratorKind::Xcode, from, object)?;
        assert_eq!(objects, [expected], "{from:?}");
    }
    Ok(())
}

#[test]
fn visual_studio_target_objects_use_the_build_system_object_directory() -> TestResult {
    let expected = "/build/objs.dir/$(Configuration)/o.obj";
    for version in VsVersion::ALL {
        for from in [ObjectsFrom::Sources, ObjectsFrom::InterfaceSources] {
            let generator = GeneratorKind::VisualStudio(version);
            let objects = target_object_sources(generator, from, "objs.dir/Debug/o.obj")?;
            assert_eq!(objects, [expected], "{version:?} {from:?}");
        }
    }
    Ok(())
}

/// Where `app` names `$<TARGET_OBJECTS:objs>`.
#[derive(Clone, Copy, Debug)]
enum ObjectsFrom {
    /// The `SOURCES` of `app`.
    Sources,
    /// The `INTERFACE_SOURCES` of an interface library that `app` links.
    InterfaceSources,
}

/// Return the File API source paths of `app` that name an object of the
/// object library `objs`, whose compile unit has the object `object`.
fn target_object_sources(
    generator: GeneratorKind,
    from: ObjectsFrom,
    object: &str,
) -> TestResult<Vec<String>> {
    let host = PureHost::default();
    let build = Path::new("/build");
    let (mut model, mut result) = fixture(Path::new("/src"), build)?;
    model.generator = Some(generator);
    model
        .dir_mut(DirId::ROOT)
        .vars
        .insert("CMAKE_OSX_ARCHITECTURES".into(), "arm64".into());
    let debug = wefti_genex::ConfigId("Debug".into());
    result.configs = vec![debug.clone()];
    let mut objs_raw = Target::new(
        "objs".into(),
        TargetKind::ObjectLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Backtrace::default(),
        PolicyMap::default(),
    );
    objs_raw
        .sources
        .push(BT::new("/src/o.c".into(), Backtrace::default()));
    let objs = model.add_target(objs_raw)?;
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    let genex = BT::new("$<TARGET_OBJECTS:objs>".into(), Backtrace::default());
    match from {
        ObjectsFrom::Sources => {
            model
                .target_mut(app)
                .ok_or("missing app")?
                .sources
                .push(genex);
        }
        ObjectsFrom::InterfaceSources => {
            let mut iface = Target::new(
                "iface".into(),
                TargetKind::InterfaceLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Backtrace::default(),
                PolicyMap::default(),
            );
            iface
                .usage
                .push(wefti_model::UsageField::InterfaceSources, genex);
            model.add_target(iface)?;
            model
                .target_mut(app)
                .ok_or("missing app")?
                .usage
                .link_libraries = Some(vec![wefti_model::LinkItem {
                opens_lookup_scope: false,
                closes_lookup_scope: false,
                scope: None,
                text: BT::new("iface".into(), Backtrace::default()),
                lookup_dir: DirId::ROOT,
            }]);
        }
    }
    let mut library = result
        .targets
        .iter()
        .find(|target| target.id != app)
        .cloned()
        .ok_or("missing lib")?;
    library.id = objs;
    library.metadata.name = "objs".into();
    library.metadata.kind = TargetKind::ObjectLibrary;
    library.artifacts = ArtifactSet::default();
    library.link = None;
    library.dependencies.clear();
    library.compile_units = vec![CompileUnit {
        source: BT::new("/src/o.c".into(), Backtrace::default()),
        object: object.into(),
        group: 0,
        scan: false,
    }];
    result.targets.push(library);
    for target in &mut result.targets {
        target.config = debug.clone();
        if target.id == app {
            target.dependencies.push(objs);
        }
    }

    write(&host, &build.join(API_DIR).join("query/codemodel-v2"), b"")?;
    write_replies(&model, &result, &host, build)?;
    let reply = build.join(API_DIR).join("reply");
    let (_, index) = index(&host, &reply)?;
    let codemodel = follow(&host, &reply, get(get(&index, "reply"), "codemodel-v2"))?;
    let config = at(items(get(&codemodel, "configurations")), 0)?;
    let app_reply = follow(&host, &reply, entry(get(config, "targets"), "name", "app"))?;
    Ok(items(get(&app_reply, "sources"))
        .iter()
        .map(|source| String::from_utf8_lossy(string(get(source, "path"))).into_owned())
        .filter(|path| path.contains("objs."))
        .collect())
}

#[test]
fn xcode_force_linker_source_reads_the_languages_of_used_object_libraries() -> TestResult {
    use wefti_resolve::ide::{IdeFacts, IdeSource, IdeSourceKind};

    let (mut model, mut result) = fixture(Path::new("/src"), Path::new("/build"))?;
    model.generator = Some(GeneratorKind::Xcode);
    let app = model
        .find_target(DirId::ROOT, b"app")
        .ok_or("missing app")?;
    let objs = model.add_target(Target::new(
        "objs".into(),
        TargetKind::ObjectLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Backtrace::default(),
        PolicyMap::default(),
    ))?;
    let mut library = result
        .targets
        .iter()
        .find(|target| target.id != app)
        .cloned()
        .ok_or("missing lib")?;
    library.id = objs;
    library.metadata.name = "objs".into();
    library.metadata.kind = TargetKind::ObjectLibrary;
    library.link = None;
    for group in &mut library.compile_groups {
        group.language = "CXX".into();
    }
    let mut c_library = library.clone();
    for group in &mut c_library.compile_groups {
        group.language = "C".into();
    }
    let mut target = result
        .targets
        .iter_mut()
        .find(|target| target.id == app)
        .ok_or("missing resolved app")?
        .clone();
    target.link.as_mut().ok_or("missing app link")?.language = "CXX".into();
    target.dependencies = vec![objs];
    let object = IdeSource {
        path: "/build/build/objs.build/Debug/Objects-normal/arm64/obj.o".into(),
        kind: IdeSourceKind::Object,
        group: BString::default(),
        generated: true,
        excluded_configs: Vec::new(),
        file_set: None,
        package_location: None,
        skip_precompile_headers: false,
        compile: None,
    };
    let force = "/build/CMakeFiles/app-CMakeForceLinker.cxx";
    let path = |target: &ResolvedTarget, library: &ResolvedTarget| {
        let resolved = |id: wefti_model::TargetId| (id == library.id).then_some(library);
        crate::ide::xcode_force_linker_source(&model, target, &resolved).map(|source| source.path)
    };

    // A dependency on the object library without its objects adds no language.
    assert_eq!(path(&target, &library), Some(force.into()));
    // The objects of a C++ object library make Xcode link with C++.
    target.ide = Some(Box::new(IdeFacts {
        sources: vec![object],
        ..IdeFacts::default()
    }));
    assert_eq!(path(&target, &library), None);
    // The objects of a C object library do not.
    assert_eq!(path(&target, &c_library), Some(force.into()));
    Ok(())
}

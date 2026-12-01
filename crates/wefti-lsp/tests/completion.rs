//! Completion of installed packages, link targets, and presets files.

#![allow(clippy::panic, clippy::unwrap_used, clippy::indexing_slicing)]

use std::{path::Path, sync::Arc};

use wefti_host::{Host, PureHost, WriteMode};
use wefti_json::Value;
use wefti_lsp::{RequestId, RpcMessage, Server};

#[cfg(windows)]
const ROOT: &str = "C:/work";
#[cfg(not(windows))]
const ROOT: &str = "/work";

#[cfg(windows)]
const DEPS: &str = "C:/deps";
#[cfg(not(windows))]
const DEPS: &str = "/deps";

fn root_uri() -> String {
    if cfg!(windows) {
        format!("file:///{ROOT}")
    } else {
        format!("file://{ROOT}")
    }
}

fn file_uri(name: &str) -> String {
    format!("{}/{name}", root_uri())
}

fn write(host: &PureHost, path: &Path, text: &str) {
    host.create_dir_all(path.parent().unwrap()).unwrap();
    host.write(path, text.as_bytes(), WriteMode::Truncate)
        .unwrap();
}

/// A host with bundled modules, project files, and files at absolute paths.
fn host(project: &[(&str, &str)], other: &[&str]) -> Arc<PureHost> {
    let install = if cfg!(windows) {
        "C:/opt/wefti"
    } else {
        "/opt/wefti"
    };
    let exe = Path::new(install).join("bin/wefti-lsp");
    let host = Arc::new(PureHost::new(Path::new(ROOT).into(), exe));
    write(
        &host,
        &Path::new(install).join("share/cmake-4.5/Modules/CMakeDetermineSystem.cmake"),
        "",
    );
    for (name, text) in project {
        write(&host, &Path::new(ROOT).join(name), text);
    }
    for path in other {
        write(&host, Path::new(path), "");
    }
    host
}

fn object(fields: &[(&str, Value)]) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|(key, value)| ((*key).into(), value.clone()))
            .collect(),
    )
}

fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(object) => object.get(key.as_bytes()),
        _ => None,
    }
}

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    member(value, key).unwrap_or_else(|| panic!("Missing {key} in {value:?}."))
}

fn array(value: &Value) -> &[Value] {
    let Value::Array(array) = value else {
        panic!("Expected an array. Got {value:?}.")
    };
    array
}

fn text(value: &Value) -> &str {
    let Value::String(text) = value else {
        panic!("Expected a string. Got {value:?}.")
    };
    std::str::from_utf8(text.as_ref()).unwrap()
}

fn number(value: &Value) -> usize {
    match value {
        Value::Int(number) => usize::try_from(*number).unwrap(),
        Value::UInt(number) => usize::try_from(*number).unwrap(),
        _ => panic!("Expected a number. Got {value:?}."),
    }
}

fn start(server: &mut Server<'_>, extra: &[(&str, Value)]) -> Value {
    let mut params = vec![("rootUri", Value::string(root_uri()))];
    params.extend(extra.iter().cloned());
    if member(&object(&params), "capabilities").is_none() {
        params.push(("capabilities", Value::object()));
    }
    let Some(RpcMessage::Result { result, .. }) = server
        .handle(RpcMessage::request(
            RequestId::Int(1),
            "initialize",
            object(&params),
        ))
        .into_iter()
        .next()
    else {
        panic!("The server did not initialize.");
    };
    result
}

fn server(host: &PureHost) -> Server<'_> {
    let mut server = Server::new(host);
    start(&mut server, &[]);
    let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
    server
}

fn open(server: &mut Server<'_>, uri: &str, body: &str) -> Vec<RpcMessage> {
    server.handle(RpcMessage::notification(
        "textDocument/didOpen",
        object(&[(
            "textDocument",
            object(&[
                ("uri", Value::string(uri)),
                ("version", Value::Int(1)),
                ("text", Value::string(body)),
            ]),
        )]),
    ))
}

fn request(server: &mut Server<'_>, method: &str, params: Value) -> Value {
    match server
        .handle(RpcMessage::request(RequestId::Int(9), method, params))
        .into_iter()
        .next()
    {
        Some(RpcMessage::Result { result, .. }) => result,
        other => panic!("Unexpected reply {other:?}."),
    }
}

/// Split `source` at the `|` cursor mark. Return the text and the position.
fn cursor(source: &str) -> (String, usize, usize) {
    let (before, after) = source.split_once('|').unwrap();
    let line = before.matches('\n').count();
    let character = before.rsplit('\n').next().unwrap().len();
    (format!("{before}{after}"), line, character)
}

fn position(uri: &str, line: usize, character: usize) -> Value {
    object(&[
        ("textDocument", object(&[("uri", Value::string(uri))])),
        (
            "position",
            object(&[
                ("line", Value::Int(line.try_into().unwrap())),
                ("character", Value::Int(character.try_into().unwrap())),
            ]),
        ),
    ])
}

fn items(result: &Value) -> Vec<Value> {
    match result {
        Value::Array(items) => items.clone(),
        other => array(get(other, "items")).to_vec(),
    }
}

/// Open `source` at `uri` and complete at its cursor mark.
fn complete(server: &mut Server<'_>, uri: &str, source: &str) -> Vec<Value> {
    let (body, line, character) = cursor(source);
    open(server, uri, &body);
    let result = request(
        server,
        "textDocument/completion",
        position(uri, line, character),
    );
    let _ = server.handle(RpcMessage::notification(
        "textDocument/didClose",
        object(&[("textDocument", object(&[("uri", Value::string(uri))]))]),
    ));
    items(&result)
}

fn labels(items: &[Value]) -> Vec<&str> {
    items.iter().map(|item| text(get(item, "label"))).collect()
}

fn item<'a>(items: &'a [Value], label: &str) -> &'a Value {
    items
        .iter()
        .find(|item| text(get(item, "label")) == label)
        .unwrap_or_else(|| panic!("Missing {label} in {:?}.", labels(items)))
}

fn detail<'a>(items: &'a [Value], label: &str) -> &'a str {
    text(get(item(items, label), "detail"))
}

/// Apply the text edit of an item to the document with the cursor mark.
fn apply(source: &str, item: &Value) -> String {
    let (body, ..) = cursor(source);
    let edit = get(item, "textEdit");
    let offset = |name: &str| {
        let position = get(get(edit, "range"), name);
        let line = number(get(position, "line"));
        let before: usize = body.split_inclusive('\n').take(line).map(str::len).sum();
        before + number(get(position, "character"))
    };
    let mut result = body.clone();
    result.replace_range(offset("start")..offset("end"), text(get(edit, "newText")));
    result
}

#[test]
fn find_package_offers_installed_packages_and_find_modules() {
    let config = |path: &str| format!("{DEPS}/{path}");
    let files = [
        config("lib/cmake/Foo/FooConfig.cmake"),
        config("share/bar/bar-config.cmake"),
        config("lib/cmake/ZLIB/ZLIBConfig.cmake"),
        config("direct/PinnedConfig.cmake"),
    ];
    let host = host(
        &[(
            "build/CMakeCache.txt",
            &format!("Pinned_DIR:PATH={DEPS}/direct\n"),
        )],
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    host.env_set(b"CMAKE_PREFIX_PATH", Some(DEPS.as_bytes()));
    let mut server = server(&host);
    let uri = file_uri("CMakeLists.txt");

    let all = complete(&mut server, &uri, "find_package(|)\n");
    for name in ["Foo", "bar", "ZLIB", "Pinned", "Threads"] {
        item(&all, name);
    }
    assert_eq!(
        labels(&all).iter().filter(|name| **name == "ZLIB").count(),
        1
    );
    assert!(detail(&all, "Foo").starts_with("Config package: "));
    assert!(detail(&all, "Foo").ends_with("FooConfig.cmake"));
    assert!(detail(&all, "Pinned").ends_with("PinnedConfig.cmake"));
    assert!(detail(&all, "ZLIB").starts_with("Find module and Config package: "));
    assert!(detail(&all, "Threads").starts_with("Find module: "));
    assert!(detail(&all, "Threads").ends_with("FindThreads.cmake"));

    let filtered = complete(&mut server, &uri, "find_package(Foo|)\n");
    assert_eq!(labels(&filtered), ["Foo"]);
    // Only the package name argument offers packages.
    let later = complete(&mut server, &uri, "find_package(Foo |)\n");
    assert!(!labels(&later).contains(&"bar"), "{:?}", labels(&later));
}

#[test]
fn link_items_offer_listfile_targets_with_types_and_without_self() {
    let source = concat!(
        "add_library(core STATIC core.c)\n",
        "add_library(shared SHARED shared.c)\n",
        "add_library(headers INTERFACE)\n",
        "add_library(vendor::zlib UNKNOWN IMPORTED)\n",
        "add_library(demo::core ALIAS core)\n",
        "add_library(demo::app ALIAS app)\n",
        "add_executable(app main.c)\n",
        "add_custom_target(docs)\n",
        "target_link_libraries(app PRIVATE |)\n",
    );
    let host = host(&[], &[]);
    let mut server = server(&host);
    let uri = file_uri("CMakeLists.txt");
    let found = complete(&mut server, &uri, source);
    for (name, expected, kind) in [
        ("core", "STATIC_LIBRARY", 7),
        ("shared", "SHARED_LIBRARY", 7),
        ("headers", "INTERFACE_LIBRARY", 8),
        ("vendor::zlib", "IMPORTED UNKNOWN_LIBRARY", 9),
        ("demo::core", "ALIAS of core (STATIC_LIBRARY)", 18),
    ] {
        assert_eq!(detail(&found, name), expected);
        assert_eq!(number(get(item(&found, name), "kind")), kind, "{name}");
    }
    let names = labels(&found);
    for absent in ["app", "demo::app", "docs"] {
        assert!(!names.contains(&absent), "{absent} in {names:?}");
    }
    // The scope keywords stay available.
    for keyword in ["PUBLIC", "PRIVATE", "INTERFACE"] {
        assert!(names.contains(&keyword), "{keyword} not in {names:?}");
    }

    let namespaced = source.replace("PRIVATE |", "PRIVATE vendor::|");
    let found = complete(&mut server, &uri, &namespaced);
    assert_eq!(labels(&found), ["vendor::zlib"]);
    assert!(apply(&namespaced, &found[0]).contains("PRIVATE vendor::zlib)"));

    // The target argument is not a link item.
    let first = complete(
        &mut server,
        &uri,
        &source.replace("(app PRIVATE |)", "(ap|)"),
    );
    assert!(labels(&first).contains(&"app"), "{:?}", labels(&first));
}

#[cfg(feature = "eval")]
mod evaluated {
    use wefti_api::ConfigureRequest;
    use wefti_lsp::eval_provider::EvalSemanticProvider;

    use super::*;

    const PROJECT: &str = concat!(
        "cmake_minimum_required(VERSION 4.5)\n",
        "project(demo LANGUAGES NONE)\n",
        "set(NS Boost)\n",
        "add_library(${NS}::filesystem SHARED IMPORTED)\n",
        "add_library(core INTERFACE)\n",
        "add_library(${PROJECT_NAME} INTERFACE)\n",
        "add_library(${NS}::alias ALIAS core)\n",
        "add_library(${NS}::self ALIAS ${PROJECT_NAME})\n",
        "add_custom_target(docs)\n",
        "list(APPEND CMAKE_PREFIX_PATH \"@DEPS@\")\n",
    );

    fn provider(host: &Arc<PureHost>) -> EvalSemanticProvider {
        let shared: Arc<dyn Host> = host.clone();
        let request = ConfigureRequest::new(
            ROOT,
            Path::new(ROOT).join("build"),
            "/missing/cmake",
            shared,
        );
        EvalSemanticProvider::new(request, wefti_api::PreparedConfigure::evaluate)
    }

    #[test]
    fn evaluated_targets_and_prefix_paths_complete() {
        let project = PROJECT.replace("@DEPS@", DEPS);
        let config = format!("{DEPS}/lib/cmake/Evaluated/EvaluatedConfig.cmake");
        let body = format!("{project}target_link_libraries(${{PROJECT_NAME}} INTERFACE )\n");
        let host = host(&[("CMakeLists.txt", &body)], &[&config]);
        let provider = provider(&host);
        let mut server = Server::new(host.as_ref()).with_semantic_provider(&provider);
        start(&mut server, &[]);
        let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
        let uri = file_uri("CMakeLists.txt");

        let source = body.replace("INTERFACE )", "INTERFACE |)");
        let found = complete(&mut server, &uri, &source);
        assert_eq!(
            detail(&found, "Boost::filesystem"),
            "IMPORTED SHARED_LIBRARY"
        );
        assert_eq!(
            detail(&found, "Boost::alias"),
            "ALIAS of core (INTERFACE_LIBRARY)"
        );
        assert_eq!(detail(&found, "core"), "INTERFACE_LIBRARY");
        let names = labels(&found);
        for absent in ["demo", "Boost::self", "docs"] {
            assert!(!names.contains(&absent), "{absent} in {names:?}");
        }

        open(&mut server, &uri, &body);
        let (call, ..) = cursor(&format!("{body}find_package(|)\n"));
        let line = call.lines().count() - 1;
        let _ = server.handle(RpcMessage::notification(
            "textDocument/didChange",
            object(&[
                (
                    "textDocument",
                    object(&[
                        ("uri", Value::string(uri.as_str())),
                        ("version", Value::Int(2)),
                    ]),
                ),
                (
                    "contentChanges",
                    Value::Array(vec![object(&[("text", Value::string(call.as_str()))])]),
                ),
            ]),
        ));
        let result = request(
            &mut server,
            "textDocument/completion",
            position(&uri, line, "find_package(".len()),
        );
        item(&items(&result), "Evaluated");
    }
}

const PRESETS: &str = "CMakePresets.json";
const USER_PRESETS: &str = "CMakeUserPresets.json";

const PROJECT_PRESETS: &str = r#"{
  "version": 10,
  "include": ["cmake/${sourceDirName}.json"],
  "configurePresets": [
    { "name": "base", "hidden": true },
    { "name": "dev", "displayName": "Developer", "inherits": "base" }
  ],
  "buildPresets": [{ "name": "dev-build", "configurePreset": "dev" }]
}
"#;

fn presets_host() -> Arc<PureHost> {
    host(
        &[
            (PRESETS, PROJECT_PRESETS),
            (
                "cmake/work.json",
                r#"{"version": 10, "configurePresets": [{"name": "included"}]}"#,
            ),
        ],
        &[],
    )
}

fn at(server: &mut Server<'_>, file: &str, source: &str) -> Vec<Value> {
    complete(server, &file_uri(file), source)
}

#[test]
fn presets_complete_keys_for_each_object() {
    let host = presets_host();
    let mut server = server(&host);

    let top = at(&mut server, PRESETS, "{\n  |\n}\n");
    assert_eq!(
        labels(&top)[..4],
        [
            "version",
            "cmakeMinimumRequired",
            "include",
            "configurePresets"
        ]
    );
    for key in [
        "buildPresets",
        "testPresets",
        "packagePresets",
        "workflowPresets",
        "vendor",
        "$comment",
    ] {
        item(&top, key);
    }
    assert_eq!(
        apply("{\n  |\n}\n", item(&top, "version")),
        "{\n  \"version\": \n}\n"
    );

    // Keys that the object already has are not offered again.
    let quoted = "{\n  \"version\": 10,\n  \"conf|\"\n}\n";
    let found = at(&mut server, PRESETS, quoted);
    assert_eq!(labels(&found), ["configurePresets"]);
    assert_eq!(
        apply(quoted, &found[0]),
        "{\n  \"version\": 10,\n  \"configurePresets\"\n}\n"
    );

    let configure = at(
        &mut server,
        PRESETS,
        r#"{"configurePresets": [{"name": "a", |, "generator": "Ninja"}]}"#,
    );
    for key in [
        "displayName",
        "inherits",
        "binaryDir",
        "installDir",
        "toolchainFile",
        "cacheVariables",
        "environment",
        "condition",
        "architecture",
        "toolset",
        "warnings",
        "errors",
        "debug",
        "trace",
    ] {
        item(&configure, key);
    }
    let names = labels(&configure);
    assert!(!names.contains(&"name") && !names.contains(&"generator"));
    assert!(!names.contains(&"configurePreset"));

    for (section, keys) in [
        (
            "buildPresets",
            &["configurePreset", "targets", "jobs", "cleanFirst"][..],
        ),
        (
            "testPresets",
            &["configurePreset", "filter", "execution", "output"][..],
        ),
        ("workflowPresets", &["steps"][..]),
    ] {
        let found = at(&mut server, PRESETS, &format!("{{\"{section}\": [{{|}}]}}"));
        for key in keys {
            item(&found, key);
        }
    }

    // Incomplete text with no closing brackets.
    let nested = at(
        &mut server,
        PRESETS,
        "{\"version\": 12, \"configurePresets\": [{\"warnings\": {\"|",
    );
    item(&nested, "unusedCli");
    item(&nested, "policy");
    assert!(!labels(&nested).contains(&"dev"));
    assert!(!labels(&nested).contains(&"strict"));

    // Free-form objects have no key completions.
    for object in ["environment", "cacheVariables", "vendor"] {
        let source = format!("{{\"configurePresets\": [{{\"{object}\": {{|}}}}]}}");
        assert_eq!(at(&mut server, PRESETS, &source), []);
    }
}

#[test]
fn presets_complete_preset_names() {
    let host = presets_host();
    let mut server = server(&host);

    let inherits = PROJECT_PRESETS.replace("\"inherits\": \"base\"", "\"inherits\": \"|\"");
    let found = at(&mut server, PRESETS, &inherits);
    assert_eq!(labels(&found), ["base", "included"]);
    assert_eq!(detail(&found, "base"), "Hidden preset in CMakePresets.json");
    assert_eq!(detail(&found, "included"), "Preset in work.json");

    let list = PROJECT_PRESETS.replace("\"inherits\": \"base\"", "\"inherits\": [\"base\", |]");
    let found = at(&mut server, PRESETS, &list);
    assert_eq!(labels(&found), ["included"]);
    assert!(apply(&list, &found[0]).contains("[\"base\", \"included\"]"));

    let configure =
        PROJECT_PRESETS.replace("\"configurePreset\": \"dev\"", "\"configurePreset\": \"|\"");
    let found = at(&mut server, PRESETS, &configure);
    assert_eq!(labels(&found), ["base", "dev", "included"]);
    assert_eq!(detail(&found, "dev"), "Developer");

    // A user file sees the project presets. A project file does not see user presets.
    let user = r#"{"version": 10, "configurePresets": [{"name": "mine", "inherits": "|"}]}"#;
    assert_eq!(
        labels(&at(&mut server, USER_PRESETS, user)),
        ["base", "dev", "included"]
    );

    let step = r#"{"workflowPresets": [{"name": "w", "steps": [{"type": "build", "name": "|"}]}], "buildPresets": [{"name": "b"}]}"#;
    assert_eq!(labels(&at(&mut server, PRESETS, step)), ["b"]);
}

#[test]
fn presets_read_unsaved_text_of_an_included_file() {
    let host = presets_host();
    let mut server = server(&host);
    open(
        &mut server,
        &file_uri("cmake/work.json"),
        r#"{"configurePresets": [{"name": "unsaved"}]}"#,
    );
    let source = r#"{"include": ["cmake/work.json"], "configurePresets": [{"inherits": "|"}]}"#;
    assert_eq!(labels(&at(&mut server, PRESETS, source)), ["unsaved"]);
}

#[test]
fn presets_complete_macros_in_strings() {
    let host = presets_host();
    let mut server = server(&host);
    let source = "{\"configurePresets\": [{\"binaryDir\": \"out/${|}\"}]}";
    let found = at(&mut server, PRESETS, source);
    assert_eq!(
        labels(&found),
        [
            "${sourceDir}",
            "${sourceParentDir}",
            "${sourceDirName}",
            "${presetName}",
            "${generator}",
            "${hostSystemName}",
            "${fileDir}",
            "${dollar}",
            "${pathListSep}",
        ]
    );
    // The closing brace that the editor added is not duplicated.
    assert_eq!(
        apply(source, item(&found, "${presetName}")),
        "{\"configurePresets\": [{\"binaryDir\": \"out/${presetName}\"}]}"
    );

    let dollar = "{\"configurePresets\": [{\"environment\": {\"P\": \"$|\"}}]}";
    let found = at(&mut server, PRESETS, dollar);
    for name in ["${sourceDir}", "$env{", "$penv{", "$vendor{"] {
        item(&found, name);
    }

    let penv = "{\"configurePresets\": [{\"binaryDir\": \"$pe|\"}]}";
    assert_eq!(labels(&at(&mut server, PRESETS, penv)), ["$penv{"]);

    let closed = "{\"configurePresets\": [{\"binaryDir\": \"${sourceDir}/|\"}]}";
    assert_eq!(at(&mut server, PRESETS, closed), []);
}

#[test]
fn presets_files_get_no_listfile_results() {
    let host = presets_host();
    let mut server = server(&host);
    for name in [PRESETS, USER_PRESETS] {
        let uri = file_uri(name);
        // This text is a parse error for a listfile.
        let messages = open(&mut server, &uri, "{\n  \"version\": (\n");
        for message in &messages {
            if let RpcMessage::Call { method, params, .. } = message
                && method == "textDocument/publishDiagnostics"
            {
                assert_eq!(array(get(params, "diagnostics")), []);
            }
        }
        assert!(!messages.is_empty());
        let document = object(&[(
            "textDocument",
            object(&[("uri", Value::string(uri.as_str()))]),
        )]);
        for method in [
            "textDocument/documentSymbol",
            "textDocument/semanticTokens/full",
            "textDocument/formatting",
        ] {
            assert_eq!(request(&mut server, method, document.clone()), Value::Null);
        }
    }
}

#[test]
fn registers_formatting_for_cmake_documents_when_the_client_asks() {
    let host = host(&[], &[]);
    let capabilities = object(&[(
        "textDocument",
        object(&[(
            "formatting",
            object(&[("dynamicRegistration", Value::Bool(true))]),
        )]),
    )]);
    let options = object(&[("listfileFormattingOnly", Value::Bool(true))]);

    let mut plain = Server::new(host.as_ref());
    let result = start(&mut plain, &[("capabilities", capabilities.clone())]);
    assert_eq!(
        get(get(&result, "capabilities"), "documentFormattingProvider"),
        &Value::Bool(true)
    );

    let mut scoped = Server::new(host.as_ref());
    let result = start(
        &mut scoped,
        &[
            ("capabilities", capabilities),
            ("initializationOptions", options),
        ],
    );
    assert_eq!(
        get(get(&result, "capabilities"), "documentFormattingProvider"),
        &Value::Bool(false)
    );
    let messages = scoped.handle(RpcMessage::notification("initialized", Value::object()));
    let [RpcMessage::Call { method, params, .. }] = messages.as_slice() else {
        panic!("Expected one registration. Got {messages:?}.");
    };
    assert_eq!(method, "client/registerCapability");
    let registration = &array(get(params, "registrations"))[0];
    assert_eq!(text(get(registration, "method")), "textDocument/formatting");
    let selector = &array(get(
        get(registration, "registerOptions"),
        "documentSelector",
    ))[0];
    assert_eq!(text(get(selector, "language")), "cmake");
}

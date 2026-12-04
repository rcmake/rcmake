//! Template parsing, references, rename, and lint quick fixes in lexical mode.

#![allow(clippy::panic, clippy::unwrap_used)]

use std::path::Path;

use wefti_host::{Host, PureHost, WriteMode};
use wefti_json::Value;
use wefti_lsp::{RequestId, RpcMessage, Server};

#[cfg(windows)]
const ROOT: &str = "C:/work";
#[cfg(not(windows))]
const ROOT: &str = "/work";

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

fn host() -> PureHost {
    let root = Path::new(ROOT);
    let executable = if cfg!(windows) {
        "C:/opt/wefti/bin/wefti-lsp"
    } else {
        "/opt/wefti/bin/wefti-lsp"
    };
    PureHost::new(root.into(), Path::new(executable).into())
}

fn object(fields: &[(&str, Value)]) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|(key, value)| ((*key).into(), value.clone()))
            .collect(),
    )
}

fn get<'a>(value: &'a Value, key: &str) -> &'a Value {
    let Value::Object(object) = value else {
        panic!("Expected an object. Got {value:?}.")
    };
    object
        .get(key.as_bytes())
        .unwrap_or_else(|| panic!("Missing {key} in {value:?}."))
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

fn number(value: &Value) -> i64 {
    match value {
        Value::Int(number) => *number,
        Value::UInt(number) => i64::try_from(*number).unwrap(),
        _ => panic!("Expected a number. Got {value:?}."),
    }
}

fn initialized(host: &dyn Host) -> Server<'_> {
    let mut server = Server::new(host);
    let params = object(&[
        ("rootUri", Value::string(root_uri())),
        (
            "capabilities",
            object(&[(
                "workspace",
                object(&[(
                    "workspaceEdit",
                    object(&[("documentChanges", Value::Bool(true))]),
                )]),
            )]),
        ),
    ]);
    let _ = server.handle(RpcMessage::request(RequestId::Int(1), "initialize", params));
    let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
    server
}

fn open(server: &mut Server<'_>, uri: &str, text: &str) -> Vec<RpcMessage> {
    server.handle(RpcMessage::notification(
        "textDocument/didOpen",
        object(&[(
            "textDocument",
            object(&[
                ("uri", Value::string(uri)),
                ("version", Value::Int(1)),
                ("text", Value::string(text)),
            ]),
        )]),
    ))
}

fn diagnostics_for(messages: &[RpcMessage], uri: &str) -> Vec<Value> {
    messages
        .iter()
        .filter_map(|message| match message {
            RpcMessage::Call {
                id: None,
                method,
                params,
            } if method == "textDocument/publishDiagnostics" && text(get(params, "uri")) == uri => {
                Some(array(get(params, "diagnostics")).to_vec())
            }
            _ => None,
        })
        .next_back()
        .unwrap_or_default()
}

fn request(server: &mut Server<'_>, method: &str, params: Value) -> Result<Value, String> {
    match server
        .handle(RpcMessage::request(RequestId::Int(7), method, params))
        .into_iter()
        .next()
    {
        Some(RpcMessage::Result { result, .. }) => Ok(result),
        Some(RpcMessage::Error { message, .. }) => Err(message),
        other => panic!("Unexpected reply {other:?}."),
    }
}

fn position_params(uri: &str, line: i64, character: i64, extra: &[(&str, Value)]) -> Value {
    let mut fields = vec![
        ("textDocument", object(&[("uri", Value::string(uri))])),
        (
            "position",
            object(&[
                ("line", Value::Int(line)),
                ("character", Value::Int(character)),
            ]),
        ),
    ];
    fields.extend(extra.iter().cloned());
    object(&fields)
}

fn save(server: &mut Server<'_>, uri: &str) -> Vec<RpcMessage> {
    server.handle(RpcMessage::notification(
        "textDocument/didSave",
        object(&[("textDocument", object(&[("uri", Value::string(uri))]))]),
    ))
}

#[test]
fn package_init_placeholders_are_not_parse_errors_in_templates() {
    let host = host();
    let mut server = initialized(&host);
    let template = file_uri("FooConfig.cmake.in");
    let body = "@PACKAGE_INIT@\n\ninclude(\"${CMAKE_CURRENT_LIST_DIR}/FooTargets.cmake\")\ncheck_required_components(Foo)\n";
    let _ = open(&mut server, &template, body);
    let diagnostics = diagnostics_for(&save(&mut server, &template), &template);
    assert!(
        diagnostics
            .iter()
            .all(|item| number(get(item, "severity")) != 1),
        "{diagnostics:?}"
    );
    let formatting = request(
        &mut server,
        "textDocument/formatting",
        object(&[
            (
                "textDocument",
                object(&[("uri", Value::string(template.as_str()))]),
            ),
            (
                "options",
                object(&[
                    ("tabSize", Value::Int(2)),
                    ("insertSpaces", Value::Bool(true)),
                ]),
            ),
        ]),
    );
    assert_eq!(formatting, Ok(Value::Array(Vec::new())));

    let lists = file_uri("CMakeLists.txt");
    let _ = open(&mut server, &lists, "@PACKAGE_INIT@\nproject(Demo)\n");
    let diagnostics = diagnostics_for(&save(&mut server, &lists), &lists);
    assert!(
        diagnostics
            .iter()
            .any(|item| number(get(item, "severity")) == 1),
        "a CMakeLists.txt keeps its parse error: {diagnostics:?}"
    );
}

#[test]
fn references_and_rename_cover_open_and_closed_files() {
    let host = host();
    let root = Path::new(ROOT);
    host.create_dir_all(&root.join("app")).unwrap();
    let app = "add_executable(app main.c)\ntarget_link_libraries(app PRIVATE core)\n";
    host.write(
        &root.join("app/CMakeLists.txt"),
        app.as_bytes(),
        WriteMode::Truncate,
    )
    .unwrap();
    let lists_text = "cmake_minimum_required(VERSION 3.20)\nproject(Demo)\nadd_library(core STATIC core.c)\nadd_library(ext::zlib UNKNOWN IMPORTED)\nadd_subdirectory(app)\nfunction(helper value)\n  set(local ${value})\n  message(${local})\nendfunction()\nhelper(core)\n";
    host.write(
        &root.join("CMakeLists.txt"),
        lists_text.as_bytes(),
        WriteMode::Truncate,
    )
    .unwrap();
    let mut server = initialized(&host);
    let lists = file_uri("CMakeLists.txt");
    let closed = file_uri("app/CMakeLists.txt");
    let _ = open(&mut server, &lists, lists_text);

    let references = request(
        &mut server,
        "textDocument/references",
        position_params(
            &lists,
            2,
            13,
            &[(
                "context",
                object(&[("includeDeclaration", Value::Bool(true))]),
            )],
        ),
    )
    .unwrap();
    let uris: Vec<&str> = array(&references)
        .iter()
        .map(|location| text(get(location, "uri")))
        .collect();
    assert_eq!(uris, [lists.as_str(), closed.as_str()], "{references:?}");

    let prepare = request(
        &mut server,
        "textDocument/prepareRename",
        position_params(&lists, 2, 13, &[]),
    )
    .unwrap();
    assert_eq!(text(get(&prepare, "placeholder")), "core");
    for (line, character) in [(2, 2), (3, 14)] {
        let refused = request(
            &mut server,
            "textDocument/prepareRename",
            position_params(&lists, line, character, &[]),
        );
        assert_eq!(refused, Ok(Value::Null), "line {line}");
    }

    let edit = request(
        &mut server,
        "textDocument/rename",
        position_params(&lists, 2, 13, &[("newName", Value::string("engine"))]),
    )
    .unwrap();
    let changes = array(get(&edit, "documentChanges"));
    assert_eq!(changes.len(), 2, "{edit:?}");
    let open_doc = get(changes.first().unwrap(), "textDocument");
    assert_eq!(text(get(open_doc, "uri")), lists);
    assert_eq!(get(open_doc, "version"), &Value::Int(1));
    let closed_doc = get(changes.get(1).unwrap(), "textDocument");
    assert_eq!(text(get(closed_doc, "uri")), closed);
    assert_eq!(get(closed_doc, "version"), &Value::Null);

    let invalid = request(
        &mut server,
        "textDocument/rename",
        position_params(&lists, 2, 13, &[("newName", Value::string("NOT"))]),
    );
    assert!(invalid.is_err());

    let local = request(
        &mut server,
        "textDocument/rename",
        position_params(&lists, 7, 13, &[("newName", Value::string("item"))]),
    )
    .unwrap();
    let local_changes = array(get(&local, "documentChanges"));
    assert_eq!(local_changes.len(), 1);
    let edits = array(get(local_changes.first().unwrap(), "edits"));
    assert_eq!(edits.len(), 2, "only the function body changes: {local:?}");
}

#[test]
fn lint_fixes_become_quick_fixes() {
    let host = host();
    let mut server = initialized(&host);
    let lists = file_uri("CMakeLists.txt");
    let body = "cmake_minimum_required(VERSION 3.20 FATAL_ERROR)\nproject(Demo)\nset(CMAKE_BUILD_TYPE Release CACHE STRING \"\" FORCE)\n";
    let _ = open(&mut server, &lists, body);
    let actions = request(
        &mut server,
        "textDocument/codeAction",
        object(&[
            (
                "textDocument",
                object(&[("uri", Value::string(lists.as_str()))]),
            ),
            (
                "range",
                object(&[
                    (
                        "start",
                        object(&[("line", Value::Int(0)), ("character", Value::Int(0))]),
                    ),
                    (
                        "end",
                        object(&[("line", Value::Int(2)), ("character", Value::Int(40))]),
                    ),
                ]),
            ),
            (
                "context",
                object(&[("diagnostics", Value::Array(Vec::new()))]),
            ),
        ]),
    )
    .unwrap();
    let find = |title: &str| {
        array(&actions)
            .iter()
            .find(|action| text(get(action, "title")) == title)
            .cloned()
            .unwrap_or_else(|| panic!("Missing {title} in {actions:?}."))
    };
    let safe = find("Remove FATAL_ERROR");
    assert_eq!(get(&safe, "kind"), &Value::string("quickfix"));
    assert_eq!(get(&safe, "isPreferred"), &Value::Bool(true));
    let document = array(get(get(&safe, "edit"), "documentChanges"))
        .first()
        .cloned()
        .unwrap();
    let edit = array(get(&document, "edits")).first().cloned().unwrap();
    let start = get(get(&edit, "range"), "start");
    assert_eq!(number(get(start, "line")), 0);
    let unsafe_fix = find("Remove FORCE");
    assert_eq!(get(&unsafe_fix, "isPreferred"), &Value::Bool(false));
}

#[test]
fn fetchcontent_definitions_use_the_selected_build_and_reject_escaping_links() {
    let host = host();
    let root = Path::new(ROOT);
    let build = root.join("out/dev");
    host.seed_file(
        &build.join("_deps/mydep-src/CMakeLists.txt"),
        b"# Dependency\n",
    )
    .unwrap();
    host.seed_file(&root.join("external/CMakeLists.txt"), b"# Outside _deps\n")
        .unwrap();
    host.symlink(&root.join("external"), &build.join("_deps/elsewhere-src"))
        .unwrap();
    let mut server = initialized(&host);
    let _ = server.handle(RpcMessage::notification(
        "workspace/didChangeConfiguration",
        object(&[(
            "settings",
            object(&[("buildDirectory", Value::string("out/dev"))]),
        )]),
    ));
    let uri = file_uri("CMakeLists.txt");
    let _ = open(
        &mut server,
        &uri,
        concat!(
            "FetchContent_Declare(\"MyDep\" SOURCE_DIR alt)\n",
            "FetchContent_MakeAvailable(Missing MyDep Elsewhere ../bad x/y ${BAD})\n",
        ),
    );
    let definition = |server: &mut Server<'_>, line, character| {
        request(
            server,
            "textDocument/definition",
            position_params(&uri, line, character, &[]),
        )
        .unwrap()
    };
    for (line, character) in [(0, 24), (1, 37)] {
        let target = definition(&mut server, line, character);
        assert_eq!(
            text(get(&target, "uri")),
            file_uri("out/dev/_deps/mydep-src/CMakeLists.txt")
        );
    }
    for character in [28, 44, 51, 57, 62] {
        assert_eq!(definition(&mut server, 1, character), Value::Null);
    }
}

#[test]
fn bundled_and_custom_module_definitions_follow_module_search_order() {
    let host = host();
    let root = Path::new(ROOT);
    let executable = host.current_exe().unwrap();
    let modules = executable
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("share/cmake-4.5/Modules");
    host.seed_file(&modules.join("CMakeDetermineSystem.cmake"), b"")
        .unwrap();
    host.seed_file(&modules.join("FindDemo.cmake"), b"")
        .unwrap();
    host.seed_file(&modules.join("Demo.cmake"), b"").unwrap();
    host.seed_file(&root.join("cmake/FindDemo.cmake"), b"")
        .unwrap();
    host.seed_file(&root.join("cmake/Demo.cmake"), b"").unwrap();
    let mut server = initialized(&host);
    let uri = file_uri("CMakeLists.txt");
    let _ = open(
        &mut server,
        &uri,
        concat!(
            "find_package(Demo MODULE)\ninclude(Demo)\n",
            "set(CMAKE_MODULE_PATH cmake)\nfind_package(Demo MODULE)\ninclude(Demo)\n",
            "find_package(Demo CONFIG)\n",
        ),
    );
    let definition = |server: &mut Server<'_>, line, character| {
        request(
            server,
            "textDocument/definition",
            position_params(&uri, line, character, &[]),
        )
        .unwrap()
    };
    assert!(text(get(&definition(&mut server, 0, 15), "uri")).ends_with("/Modules/FindDemo.cmake"));
    assert!(text(get(&definition(&mut server, 1, 10), "uri")).ends_with("/Modules/Demo.cmake"));
    assert_eq!(
        text(get(&definition(&mut server, 3, 15), "uri")),
        file_uri("cmake/FindDemo.cmake")
    );
    assert_eq!(
        text(get(&definition(&mut server, 4, 10), "uri")),
        file_uri("cmake/Demo.cmake")
    );
    assert_eq!(definition(&mut server, 5, 15), Value::Null);
}

#[test]
fn code_lenses_open_the_recorded_package_and_explain_the_target() {
    let host = host();
    let root = Path::new(ROOT);
    let cache = root.join("build/CMakeCache.txt");
    host.seed_file(
        &cache,
        format!("CMAKE_HOME_DIRECTORY:INTERNAL={ROOT}\n").as_bytes(),
    )
    .unwrap();
    let trace = format!(
        r#"{{"schema":"wefti-find-trace-v1","source":"{ROOT}","build":"{ROOT}/build","completed":false,"calls":[
        {{"name":"Demo","ordinal":1,"outcome":"found","version":"1.2","call":[{{"file":"{ROOT}/CMakeLists.txt","line":2}}],
            "selected":{{"mode":"module","file":"{ROOT}/cmake/FindDemo.cmake"}}}}
    ]}}"#
    );
    let trace_path = root.join("build/CMakeFiles/wefti/find-trace.v1.json");
    host.seed_file(&trace_path, trace.as_bytes()).unwrap();
    host.seed_file(&root.join("cmake/FindDemo.cmake"), b"")
        .unwrap();
    host.seed_file(
        &root.join("build/CMakeFiles/wefti/why.v1.json"),
        br#"{"schemaVersion":1,"mode":"full","f0Decision":"full","generator":"Ninja"}"#,
    )
    .unwrap();
    let mut server = Server::new(&host);
    let capabilities = wefti_json::Value::object_from([
        (
            "workspace",
            object(&[("codeLens", object(&[("refreshSupport", Value::Bool(true))]))]),
        ),
        (
            "window",
            object(&[("showDocument", object(&[("support", Value::Bool(true))]))]),
        ),
    ]);
    let response = request(
        &mut server,
        "initialize",
        object(&[
            ("rootUri", Value::string(root_uri())),
            ("capabilities", capabilities),
        ]),
    )
    .unwrap();
    let caps = get(&response, "capabilities");
    assert_eq!(
        get(get(caps, "inlayHintProvider"), "resolveProvider"),
        &Value::Bool(false)
    );
    assert_eq!(
        get(get(caps, "codeLensProvider"), "resolveProvider"),
        &Value::Bool(false)
    );
    assert_eq!(
        array(get(get(caps, "executeCommandProvider"), "commands")),
        &[Value::string("wefti.openPackage")]
    );
    let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
    let uri = file_uri("CMakeLists.txt");
    let _ = open(
        &mut server,
        &uri,
        "add_library(Demo::Core INTERFACE IMPORTED)\nfind_package(Demo MODULE)\n",
    );
    let params = object(&[(
        "textDocument",
        object(&[("uri", Value::string(uri.as_str()))]),
    )]);
    let lenses = request(&mut server, "textDocument/codeLens", params.clone()).unwrap();
    let [target, package] = array(&lenses) else {
        panic!("Expected two lenses. Got {lenses:?}.");
    };
    let target = get(target, "command");
    assert_eq!(text(get(target, "title")), "Explain target");
    assert_eq!(text(get(target, "command")), "wefti.explain");
    let result = request(
        &mut server,
        "wefti/explainTarget",
        array(get(target, "arguments")).first().unwrap().clone(),
    )
    .unwrap();
    assert!(text(&result).contains("Configure mode"));
    assert!(text(&result).contains("Ninja"));
    let result = request(
        &mut server,
        "wefti/explainTarget",
        object(&[
            ("sourceUri", Value::string(uri.as_str())),
            (
                "position",
                object(&[("line", Value::Int(0)), ("character", Value::Int(15))]),
            ),
        ]),
    )
    .unwrap();
    assert!(text(&result).contains("Ninja"));
    assert!(
        request(
            &mut server,
            "wefti/explainTarget",
            object(&[
                ("sourceUri", Value::string(file_uri("closed.cmake"))),
                ("target", Value::string("Demo::Core")),
            ])
        )
        .is_err()
    );
    let package = get(package, "command");
    assert!(text(get(package, "title")).starts_with("Demo 1.2 · "));
    let responses = server.handle(RpcMessage::request(
        RequestId::Int(8),
        "workspace/executeCommand",
        object(&[
            ("command", get(package, "command").clone()),
            ("arguments", get(package, "arguments").clone()),
        ]),
    ));
    let [
        RpcMessage::Result { .. },
        RpcMessage::Call {
            method,
            params: show,
            ..
        },
    ] = responses.as_slice()
    else {
        panic!("Expected a response and showDocument request. Got {responses:?}.");
    };
    assert_eq!(method, "window/showDocument");
    assert_eq!(text(get(show, "uri")), file_uri("cmake/FindDemo.cmake"));
    assert_eq!(get(show, "external"), &Value::Bool(false));

    host.seed_file(&root.join("cmake/local.env"), b"PRIVATE=value")
        .unwrap();
    let forged = trace.replace("cmake/FindDemo.cmake", "cmake/local.env");
    host.write(&trace_path, forged.as_bytes(), WriteMode::Truncate)
        .unwrap();
    let responses = server.handle(RpcMessage::request(
        RequestId::Int(9),
        "workspace/executeCommand",
        object(&[
            ("command", Value::string("wefti.openPackage")),
            (
                "arguments",
                Value::Array(vec![object(&[
                    ("sourceUri", Value::string(uri.as_str())),
                    ("line", Value::Int(2)),
                    ("ordinal", Value::Int(1)),
                    ("selectedUri", Value::string(file_uri("cmake/local.env"))),
                ])]),
            ),
        ]),
    ));
    assert!(matches!(
        responses.as_slice(),
        [RpcMessage::Result {
            result: Value::Null,
            ..
        }]
    ));
    assert_eq!(
        array(&request(&mut server, "textDocument/codeLens", params.clone()).unwrap()).len(),
        1
    );

    host.write(&trace_path, b"{", WriteMode::Truncate).unwrap();
    let responses = server.handle(RpcMessage::notification(
        "workspace/didChangeWatchedFiles",
        object(&[(
            "changes",
            Value::Array(vec![object(&[(
                "uri",
                Value::string(file_uri("build/CMakeFiles/wefti/find-trace.v1.json")),
            )])]),
        )]),
    ));
    assert!(responses.iter().any(|message| matches!(message,
        RpcMessage::Call { method, .. } if method == "workspace/codeLens/refresh"
    )));
    assert_eq!(
        array(&request(&mut server, "textDocument/codeLens", params).unwrap()).len(),
        1
    );
}

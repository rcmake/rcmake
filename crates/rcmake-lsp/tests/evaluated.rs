//! Evaluated sessions: dimming, build settings, provenance hover, definitions, and save sync.

#![cfg(all(feature = "eval", feature = "stdio"))]
#![allow(clippy::panic, clippy::unwrap_used)]

use std::{path::Path, sync::Arc};

use rcmake_api::ConfigureRequest;
use rcmake_host::{Host, PureHost, ReadRange, WriteMode};
use rcmake_json::Value;
use rcmake_language_tools::config::LspConfig;
use rcmake_lsp::{
    LspSettings, RequestId, RpcMessage, Server,
    build_context::{BuildContext, BuildSource},
    compdb_sync::{self, SyncOutcome},
    eval_provider::EvalSemanticProvider,
};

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

fn host(files: &[(&str, &str)]) -> Arc<PureHost> {
    let exe = Path::new(if cfg!(windows) {
        "C:/opt/rcmake/bin/rcmake-lsp"
    } else {
        "/opt/rcmake/bin/rcmake-lsp"
    });
    let host = Arc::new(PureHost::new(Path::new(ROOT).into(), exe.into()));
    let modules = exe
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("share/cmake-4.5/Modules");
    host.create_dir_all(&modules).unwrap();
    host.write(
        &modules.join("CMakeDetermineSystem.cmake"),
        b"",
        WriteMode::Truncate,
    )
    .unwrap();
    for (name, text) in files {
        let path = Path::new(ROOT).join(name);
        host.create_dir_all(path.parent().unwrap()).unwrap();
        host.write(&path, text.as_bytes(), WriteMode::Truncate)
            .unwrap();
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

fn session<'a>(
    host: &'a Arc<PureHost>,
    options: Option<Value>,
) -> (Server<'a>, Arc<EvalSemanticProvider>) {
    let mut server = Server::new(host.as_ref());
    let mut params = vec![
        ("rootUri", Value::string(root_uri())),
        (
            "capabilities",
            object(&[(
                "workspace",
                object(&[(
                    "semanticTokens",
                    object(&[("refreshSupport", Value::Bool(true))]),
                )]),
            )]),
        ),
    ];
    if let Some(options) = options {
        params.push(("initializationOptions", options));
    }
    let _ = server.handle(RpcMessage::request(
        RequestId::Int(1),
        "initialize",
        object(&params),
    ));
    let shared: Arc<dyn Host> = host.clone();
    let provider = server.attach_workspace_evaluator(shared).unwrap();
    let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
    (server, provider)
}

/// Build an evaluator without bundled modules, so that `project()` needs no module files.
fn provider(host: &Arc<PureHost>, context: Option<&BuildContext>) -> EvalSemanticProvider {
    let shared: Arc<dyn Host> = host.clone();
    let build = context.map_or_else(
        || Path::new(ROOT).join("build"),
        |context| context.build_dir.clone(),
    );
    let mut request = ConfigureRequest::new(ROOT, build, "/missing/cmake", shared);
    if let Some(context) = context {
        request = request.initial_cache(context.cache.clone());
    }
    EvalSemanticProvider::new(request, rcmake_api::PreparedConfigure::evaluate)
        .with_explicit_refresh()
}

fn borrowed<'a>(host: &'a PureHost, provider: &'a EvalSemanticProvider) -> Server<'a> {
    let mut server = Server::new(host).with_semantic_provider(provider);
    let params = object(&[
        ("rootUri", Value::string(root_uri())),
        (
            "capabilities",
            object(&[(
                "workspace",
                object(&[(
                    "semanticTokens",
                    object(&[("refreshSupport", Value::Bool(true))]),
                )]),
            )]),
        ),
    ]);
    let _ = server.handle(RpcMessage::request(RequestId::Int(1), "initialize", params));
    let _ = server.handle(RpcMessage::notification("initialized", Value::object()));
    server
}

fn open(server: &mut Server<'_>, uri: &str, body: &str) {
    let _ = server.handle(RpcMessage::notification(
        "textDocument/didOpen",
        object(&[(
            "textDocument",
            object(&[
                ("uri", Value::string(uri)),
                ("version", Value::Int(1)),
                ("text", Value::string(body)),
            ]),
        )]),
    ));
}

fn diagnostics(server: &Server<'_>, uri: &str) -> Vec<Value> {
    let Some(RpcMessage::Call { params, .. }) = server.refresh_diagnostics(uri) else {
        panic!("Expected diagnostics for {uri}.");
    };
    array(get(&params, "diagnostics")).to_vec()
}

fn inactive_lines(server: &Server<'_>, uri: &str) -> Vec<i64> {
    diagnostics(server, uri)
        .iter()
        .filter(|item| matches!(item, Value::Object(map) if map.get(b"code".as_slice()) == Some(&Value::string("inactive-branch"))))
        .map(|item| {
            assert_eq!(number(get(item, "severity")), 4);
            assert_eq!(array(get(item, "tags")), [Value::UInt(1)]);
            number(get(get(get(item, "range"), "start"), "line"))
        })
        .collect()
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

fn at(uri: &str, line: i64, character: i64) -> Value {
    object(&[
        ("textDocument", object(&[("uri", Value::string(uri))])),
        (
            "position",
            object(&[
                ("line", Value::Int(line)),
                ("character", Value::Int(character)),
            ]),
        ),
    ])
}

const HEADER: &str = "cmake_minimum_required(VERSION 4.5)\nproject(Demo LANGUAGES NONE)\n";

#[test]
fn dims_branches_that_did_not_run() {
    let body = format!(
        "{HEADER}if(ON)\n  set(A 1)\nelse()\n  set(B 1)\nendif()\nfunction(both value)\n  if(value)\n    set(C 1)\n  else()\n    set(D 1)\n  endif()\nendfunction()\nboth(ON)\nboth(OFF)\nfunction(never)\n  if(OFF)\n    set(E 1)\n  endif()\nendfunction()\n"
    );
    let host = host(&[("CMakeLists.txt", &body)]);
    let provider = provider(&host, None);
    let mut server = borrowed(&host, &provider);
    let uri = file_uri("CMakeLists.txt");
    open(&mut server, &uri, &body);
    provider.snapshots().refresh().unwrap();
    assert_eq!(
        inactive_lines(&server, &uri),
        [5],
        "only the else() body is inactive"
    );

    let tokens = request(
        &mut server,
        "textDocument/semanticTokens/full",
        object(&[(
            "textDocument",
            object(&[("uri", Value::string(uri.as_str()))]),
        )]),
    );
    let data: Vec<i64> = array(get(&tokens, "data")).iter().map(number).collect();
    let mut line = 0;
    let mut inactive = Vec::new();
    for token in data.chunks(5) {
        line += token.first().copied().unwrap_or_default();
        if token.get(4).copied().unwrap_or_default() & 8 != 0 {
            inactive.push(line);
        }
    }
    inactive.dedup();
    assert_eq!(inactive, [5]);
    assert!(server.semantic_tokens_refresh().is_some());

    let messages = server.handle(RpcMessage::notification(
        "workspace/didChangeConfiguration",
        object(&[(
            "settings",
            object(&[("dimInactiveBranches", Value::Bool(false))]),
        )]),
    ));
    assert!(!messages.is_empty());
    assert!(inactive_lines(&server, &uri).is_empty());
}

#[test]
fn a_provisional_snapshot_does_not_dim() {
    let body = format!("{HEADER}execute_process(COMMAND tool)\nif(OFF)\n  set(A 1)\nendif()\n");
    let host = host(&[("CMakeLists.txt", &body)]);
    let provider = provider(&host, None);
    let mut server = borrowed(&host, &provider);
    let uri = file_uri("CMakeLists.txt");
    open(&mut server, &uri, &body);
    let _ = provider.snapshots().refresh();
    assert!(inactive_lines(&server, &uri).is_empty());
}

#[test]
fn build_settings_follow_initialization_and_configuration_changes() {
    let cache = format!("CMAKE_HOME_DIRECTORY:INTERNAL={ROOT}\nCMAKE_BUILD_TYPE:STRING=Debug\n");
    let host = host(&[
        ("CMakeLists.txt", HEADER),
        ("build/CMakeCache.txt", &cache),
        ("b2/CMakeCache.txt", &cache),
    ]);
    let options = object(&[("buildDirectory", Value::string("b1"))]);
    let (mut server, provider) = session(&host, Some(options));
    let context = server.build_context().unwrap();
    assert_eq!(context.source, BuildSource::ClientSetting);
    assert_eq!(context.build_dir, Path::new(ROOT).join("b1"));
    assert!(!context.configured);

    let _ = server.handle(RpcMessage::notification(
        "workspace/didChangeConfiguration",
        object(&[(
            "settings",
            object(&[("rcmake", object(&[("buildDirectory", Value::string("b2"))]))]),
        )]),
    ));
    assert!(server.take_settings_changed());
    assert!(server.apply_build_settings(&provider));
    let context = server.build_context().unwrap();
    assert_eq!(context.build_dir, Path::new(ROOT).join("b2"));
    assert!(context.configured);
    assert_eq!(
        provider.snapshots().request().build_dir,
        Path::new(ROOT).join("b2")
    );

    let _ = server.handle(RpcMessage::notification(
        "workspace/didChangeConfiguration",
        object(&[("settings", Value::object())]),
    ));
    assert!(server.take_settings_changed());
    assert!(server.apply_build_settings(&provider));
    let context = server.build_context().unwrap();
    assert_eq!(context.source, BuildSource::Discovered);
    assert_eq!(context.build_dir, Path::new(ROOT).join("build"));
    assert!(
        !server.apply_build_settings(&provider),
        "no change, no refresh"
    );
}

#[test]
fn hover_shows_target_provenance_and_variable_writes() {
    let body = format!(
        "{HEADER}add_library(core INTERFACE)\ntarget_compile_definitions(core INTERFACE CORE_DEF)\nadd_library(app INTERFACE)\ntarget_link_libraries(app INTERFACE core)\ntarget_compile_definitions(app INTERFACE APP_DEF)\nset(MODE first)\nset(MODE second)\nmessage(STATUS \"${{MODE}}\")\n"
    );
    let host = host(&[("CMakeLists.txt", &body)]);
    let provider = provider(&host, None);
    let mut server = borrowed(&host, &provider);
    let uri = file_uri("CMakeLists.txt");
    open(&mut server, &uri, &body);
    provider.snapshots().refresh().unwrap();

    let hover = request(&mut server, "textDocument/hover", at(&uri, 4, 13));
    let value = text(get(get(&hover, "contents"), "value")).to_owned();
    assert!(value.contains("APP"), "{value}");
    assert!(value.contains("core"), "{value}");

    let hover = request(&mut server, "textDocument/hover", at(&uri, 9, 19));
    let value = text(get(get(&hover, "contents"), "value")).replace('\\', "");
    assert!(value.contains("Recent writes"), "{value}");
    assert!(value.contains("CMakeLists.txt:8"), "{value}");
    assert!(value.contains("previously first"), "{value}");
}

#[test]
fn definition_returns_every_evaluated_location() {
    let root = format!("{HEADER}set(V root)\ninclude(inc.cmake)\nadd_subdirectory(sub)\n");
    let sub = "set(V sub)\ninclude(../inc.cmake)\n";
    let inc = "message(STATUS \"${V}\")\n";
    let host = host(&[
        ("CMakeLists.txt", &root),
        ("sub/CMakeLists.txt", sub),
        ("inc.cmake", inc),
    ]);
    let provider = provider(&host, None);
    let mut server = borrowed(&host, &provider);
    let uri = file_uri("inc.cmake");
    open(&mut server, &uri, inc);
    provider.snapshots().refresh().unwrap();
    let definition = request(&mut server, "textDocument/definition", at(&uri, 0, 18));
    let locations = array(&definition);
    assert_eq!(locations.len(), 2, "{definition:?}");
}

#[test]
fn save_sync_writes_valid_results_only_once() {
    let home =
        format!("CMAKE_HOME_DIRECTORY:INTERNAL={ROOT}\nCMAKE_EXPORT_COMPILE_COMMANDS:BOOL=ON\n");
    let body = format!("{HEADER}add_custom_target(tool)\n");
    let host = host(&[("CMakeLists.txt", &body), ("build/CMakeCache.txt", &home)]);
    let context = BuildContext::discover(
        host.as_ref(),
        Path::new(ROOT),
        &LspSettings::default(),
        &LspConfig::default(),
    );
    assert_eq!(context.source, BuildSource::Discovered);
    let provider = provider(&host, Some(&context));
    let mut server = borrowed(&host, &provider);
    let uri = file_uri("CMakeLists.txt");
    open(&mut server, &uri, &body);
    provider.snapshots().refresh().unwrap();
    assert!(context.compile_commands_eligible(host.as_ref()));
    let database = Path::new(ROOT).join("build/compile_commands.json");

    let change = RpcMessage::notification(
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
                Value::Array(vec![object(&[("text", Value::string(body.as_str()))])]),
            ),
        ]),
    );
    assert!(
        !server.saves_workspace_listfile(&change),
        "an edit never syncs"
    );
    let save = RpcMessage::notification(
        "textDocument/didSave",
        object(&[(
            "textDocument",
            object(&[("uri", Value::string(uri.as_str()))]),
        )]),
    );
    assert!(server.saves_workspace_listfile(&save));

    let outcome = provider
        .snapshots()
        .with_latest_result(|result, fresh| {
            compdb_sync::sync(host.as_ref(), &context, result, fresh)
        })
        .unwrap();
    assert!(
        matches!(outcome, SyncOutcome::Written { .. }),
        "{outcome:?}"
    );
    let written = host
        .read(&database, ReadRange::All { limit: 1 << 20 })
        .unwrap();
    let outcome = provider
        .snapshots()
        .with_latest_result(|result, fresh| {
            compdb_sync::sync(host.as_ref(), &context, result, fresh)
        })
        .unwrap();
    assert_eq!(outcome, SyncOutcome::Unchanged);

    let broken = format!("{HEADER}message(FATAL_ERROR \"stop\")\n");
    let _ = server.handle(RpcMessage::notification(
        "textDocument/didChange",
        object(&[
            (
                "textDocument",
                object(&[
                    ("uri", Value::string(uri.as_str())),
                    ("version", Value::Int(3)),
                ]),
            ),
            (
                "contentChanges",
                Value::Array(vec![object(&[("text", Value::string(broken.as_str()))])]),
            ),
        ]),
    ));
    let _ = provider.snapshots().refresh();
    let outcome = provider
        .snapshots()
        .with_latest_result(|result, fresh| {
            compdb_sync::sync(host.as_ref(), &context, result, fresh)
        })
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::Skipped(_)), "{outcome:?}");
    assert_eq!(
        host.read(&database, ReadRange::All { limit: 1 << 20 })
            .unwrap(),
        written,
        "an error never clobbers the database"
    );
}

/// Set up a configured `build` directory that exports compile commands, and evaluate once.
fn configured_sync(extra: &[(&str, &str)]) -> (Arc<PureHost>, BuildContext, EvalSemanticProvider) {
    let home =
        format!("CMAKE_HOME_DIRECTORY:INTERNAL={ROOT}\nCMAKE_EXPORT_COMPILE_COMMANDS:BOOL=ON\n");
    let body = format!("{HEADER}add_custom_target(tool)\n");
    let mut files = vec![
        ("CMakeLists.txt", body.as_str()),
        ("build/CMakeCache.txt", home.as_str()),
    ];
    files.extend_from_slice(extra);
    let host = host(&files);
    let context = BuildContext::discover(
        host.as_ref(),
        Path::new(ROOT),
        &LspSettings::default(),
        &LspConfig::default(),
    );
    let provider = provider(&host, Some(&context));
    provider.snapshots().refresh().unwrap();
    (host, context, provider)
}

fn sync_now(
    host: &PureHost,
    context: &BuildContext,
    provider: &EvalSemanticProvider,
) -> SyncOutcome {
    provider
        .snapshots()
        .with_latest_result(|result, fresh| compdb_sync::sync(host, context, result, fresh))
        .unwrap()
}

fn temporary_files(host: &PureHost, dir: &Path) -> Vec<String> {
    host.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|entry| String::from_utf8_lossy(&entry.name).into_owned())
        .filter(|name| name.starts_with(".compile_commands.json."))
        .collect()
}

#[test]
fn save_sync_refuses_a_linked_database_or_build_directory() {
    let (host, context, evaluator) = configured_sync(&[("outside/target.json", "keep")]);
    let build = Path::new(ROOT).join("build");
    let outside = Path::new(ROOT).join("outside/target.json");
    host.symlink(&outside, &build.join("compile_commands.json"))
        .unwrap();
    let outcome = sync_now(&host, &context, &evaluator);
    assert!(matches!(outcome, SyncOutcome::Skipped(_)), "{outcome:?}");
    assert_eq!(
        host.read(&outside, ReadRange::All { limit: 64 }).unwrap(),
        b"keep"
    );
    assert!(temporary_files(&host, &build).is_empty());

    let (host, _, _) = configured_sync(&[]);
    let real = Path::new(ROOT).join("real");
    host.create_dir_all(&real).unwrap();
    let cache = host
        .read(
            &Path::new(ROOT).join("build/CMakeCache.txt"),
            ReadRange::All { limit: 1 << 16 },
        )
        .unwrap();
    host.write(&real.join("CMakeCache.txt"), &cache, WriteMode::Truncate)
        .unwrap();
    host.symlink(&real, &Path::new(ROOT).join("linked"))
        .unwrap();
    let settings = LspSettings {
        build_directory: Some("linked".into()),
        ..LspSettings::default()
    };
    let context = BuildContext::discover(
        host.as_ref(),
        Path::new(ROOT),
        &settings,
        &LspConfig::default(),
    );
    assert!(context.configured);
    let provider = provider(&host, Some(&context));
    provider.snapshots().refresh().unwrap();
    let outcome = sync_now(&host, &context, &provider);
    assert!(matches!(outcome, SyncOutcome::Skipped(_)), "{outcome:?}");
    assert!(
        host.metadata(&real.join("compile_commands.json"), rcmake_host::Follow::No)
            .is_err()
    );
}

#[test]
fn save_sync_removes_the_temporary_file_after_a_failure() {
    let (host, context, provider) = configured_sync(&[]);
    let build = Path::new(ROOT).join("build");
    // A directory at the database path makes the rename fail.
    host.create_dir_all(&build.join("compile_commands.json"))
        .unwrap();
    let outcome = sync_now(&host, &context, &provider);
    assert_eq!(
        outcome,
        SyncOutcome::Skipped("Cannot replace the compile database.")
    );
    assert!(temporary_files(&host, &build).is_empty());

    host.remove_dir(&build.join("compile_commands.json"))
        .unwrap();
    let outcome = sync_now(&host, &context, &provider);
    assert!(
        matches!(outcome, SyncOutcome::Written { .. }),
        "{outcome:?}"
    );
    assert!(temporary_files(&host, &build).is_empty());
}

#[test]
fn save_sync_skips_partial_results_and_a_foreign_cache() {
    let (host, context, provider) = configured_sync(&[]);
    let database = Path::new(ROOT).join("build/compile_commands.json");
    let outcome = provider
        .snapshots()
        .with_latest_result(|result, fresh| {
            let mut partial = result.clone();
            partial.completion = rcmake_api::CompletionState::Partial {
                denied_processes: Vec::new(),
                omitted_denials: 0,
                omitted_denial_bytes: 0,
                module_denials: 0,
                project_denial_sites: Vec::new(),
                cancelled: true,
            };
            compdb_sync::sync(host.as_ref(), &context, &partial, fresh)
        })
        .unwrap();
    assert!(matches!(outcome, SyncOutcome::Skipped(_)), "{outcome:?}");
    assert!(host.metadata(&database, rcmake_host::Follow::No).is_err());

    let foreign =
        "CMAKE_HOME_DIRECTORY:INTERNAL=/elsewhere\nCMAKE_EXPORT_COMPILE_COMMANDS:BOOL=ON\n";
    host.write(
        &Path::new(ROOT).join("build/CMakeCache.txt"),
        foreign.as_bytes(),
        WriteMode::Truncate,
    )
    .unwrap();
    let outcome = sync_now(&host, &context, &provider);
    assert!(matches!(outcome, SyncOutcome::Skipped(_)), "{outcome:?}");
    assert!(host.metadata(&database, rcmake_host::Follow::No).is_err());
}

#[test]
fn save_sync_is_silent_when_it_is_off() {
    let (host, mut context, provider) = configured_sync(&[]);
    context.sync_compile_commands = Some(false);
    let outcome = sync_now(&host, &context, &provider);
    assert_eq!(outcome, SyncOutcome::Disabled);
    assert_eq!(outcome.message(&context.build_dir), None);
}

#[test]
fn an_editor_only_setting_does_not_reconfigure() {
    let cache = format!("CMAKE_HOME_DIRECTORY:INTERNAL={ROOT}\n");
    let host = host(&[("CMakeLists.txt", HEADER), ("build/CMakeCache.txt", &cache)]);
    let (mut server, provider) = session(&host, None);
    let _ = provider.snapshots().refresh();
    let fresh = || {
        provider
            .snapshots()
            .with_latest_result(|_, fresh| fresh)
            .unwrap()
    };
    assert!(fresh());
    for settings in [
        object(&[("dimInactiveBranches", Value::Bool(false))]),
        object(&[
            ("dimInactiveBranches", Value::Bool(false)),
            ("syncCompileCommandsOnSave", Value::Bool(false)),
        ]),
    ] {
        let _ = server.handle(RpcMessage::notification(
            "workspace/didChangeConfiguration",
            object(&[("settings", settings)]),
        ));
        assert!(server.take_settings_changed());
        assert!(!server.apply_build_settings(&provider));
        assert!(fresh(), "an editor-only setting keeps the snapshot");
    }
    let context = server.build_context().unwrap();
    assert!(!context.dim_inactive_branches);
    assert_eq!(context.sync_compile_commands, Some(false));
}

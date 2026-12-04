use std::path::Path;

use wefti_host::PureHost;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[cfg(windows)]
const ROOT: &str = "C:/work";
#[cfg(not(windows))]
const ROOT: &str = "/work";
const WHY: &str = "CMakeFiles/wefti/why.v1.json";
const PREVIOUS: &str = "CMakeFiles/wefti/why.prev.v1.json";
const FIND_TRACE: &str = "CMakeFiles/wefti/find-trace.v1.json";

fn host() -> PureHost {
    PureHost::new(ROOT.into(), Path::new(ROOT).join("wefti"))
}

#[test]
fn reads_configure_receipt_and_compares_listfile_fingerprints() -> TestResult {
    let host = host();
    let build = Path::new(ROOT).join("build");
    host.seed_file(
        &build.join(PREVIOUS),
        br#"{
        "schemaVersion": 1, "generator": "Ninja", "mode": "full", "f0Decision": "full",
        "listfiles": ["CMakeLists.txt","old.cmake","same.cmake","unknown.cmake"],
        "listfileDigests": {"CMakeLists.txt":"old","same.cmake":"ok"}
    }"#,
    )?;
    host.seed_file(
        &build.join(WHY),
        br#"{
        "schemaVersion": 1, "generator": "Ninja", "mode": "incremental", "f0Decision": "skip",
        "listfiles": ["CMakeLists.txt","new.cmake","same.cmake","unknown.cmake"],
        "listfileDigests": {"CMakeLists.txt":"new","same.cmake":"ok","unknown.cmake":"new-stamp"},
        "targets": ["lib", {"name":"app"}, "app"]
    }"#,
    )?;

    let summary =
        read_configure_summary(&host, Path::new("build"))?.ok_or("Missing configure summary.")?;
    assert_eq!(summary.mode, "incremental");
    assert_eq!(summary.f0_decision, "skip");
    assert_eq!(
        summary.generator.as_ref().map(|text| text.as_slice()),
        Some(b"Ninja".as_slice())
    );
    assert_eq!(
        summary.listfiles,
        ["CMakeLists.txt", "new.cmake", "same.cmake", "unknown.cmake"].map(BString::from)
    );
    assert_eq!(
        summary.targets.as_deref(),
        Some([BString::from("app"), BString::from("lib")].as_slice())
    );
    let changes = summary
        .listfile_changes
        .as_ref()
        .ok_or("Missing listfile changes.")?;
    assert_eq!(changes.added, [BString::from("new.cmake")]);
    assert_eq!(changes.removed, [BString::from("old.cmake")]);
    assert_eq!(changes.changed, [BString::from("CMakeLists.txt")]);

    let target = summary.target(b"app");
    assert_eq!(target.recorded, Some(true));
    let markdown = target.render_markdown();
    assert!(markdown.contains("# Target app"));
    assert!(markdown.contains("## Changed listfiles"));
    assert!(markdown.contains("CMakeLists\\.txt"));
    assert_eq!(summary.target(b"other").recorded, Some(false));
    Ok(())
}

#[test]
fn first_configure_without_inventory_uses_cache_generator() -> TestResult {
    let host = host();
    let build = Path::new(ROOT).join("build");
    host.seed_file(
        &build.join(WHY),
        br#"{
        "schemaVersion":1, "mode":"full", "f0Decision":"full", "generator":"",
        "listfiles":["CMakeLists.txt"]
    }"#,
    )?;
    host.seed_file(
        &build.join("CMakeCache.txt"),
        b"// Generator\r\nCMAKE_GENERATOR:INTERNAL=Unix Makefiles\r\n",
    )?;
    let summary = read_configure_summary(&host, &build)?.ok_or("Missing configure summary.")?;
    assert_eq!(
        summary.generator.as_ref().map(|text| text.as_slice()),
        Some(b"Unix Makefiles".as_slice())
    );
    assert_eq!(summary.listfile_changes, None);
    assert_eq!(summary.target(b"app").recorded, None);
    Ok(())
}

#[test]
fn reads_found_and_missing_package_calls_in_trace_order() -> TestResult {
    let host = host();
    let build = Path::new(ROOT).join("build");
    host.seed_file(
        &build.join(FIND_TRACE),
        br#"{
        "schema":"wefti-find-trace-v1","producer":"wefti","completed":false,
        "calls_started":5,"omitted_calls":1,
        "calls":[
          {"ordinal":1,"name":"ZLIB","outcome":"found","version":"1.3.1",
           "call":[{"file":"/src/CMakeLists.txt","line":7,"command":"find_package"}],
           "selected":{"mode":"config","file":"/chosen/ZLIBConfig.cmake","version":"1.3.1"},
           "roots":[{"category":"CMAKE_PREFIX_PATH","enabled":true}],
           "candidates":[{"path":"/first"},{"path":"/chosen"},{"path":"/first"}],
           "candidates_omitted":2},
          {"ordinal":2,"name":"ZLIB","outcome":"not_found","version":null,"selected":null,
           "call":[{"file":"/src/deps.cmake","line":2,"command":"find_package"}],
           "candidates":[{"path":"/missing"}]},
          {"ordinal":3,"name":"Threads","outcome":"found","version":null,
           "selected":{"mode":"module","file":"/modules/FindThreads.cmake","version":"2"}},
          {"ordinal":4,"name":"Disabled","outcome":"disabled","selected":null}
        ]
    }"#,
    )?;
    let trace = read_package_summaries(&host, &build)?.ok_or("Missing package trace.")?;
    assert!(!trace.completed);
    assert_eq!(trace.omitted_calls, 1);
    let [found, missing, module, disabled] = trace.calls.as_slice() else {
        return Err("Unexpected package calls.".into());
    };
    assert_eq!(found.ordinal, 1);
    assert_eq!(found.name, "ZLIB");
    assert_eq!(found.outcome, PackageOutcome::Found);
    assert_eq!(
        found.version.as_ref().map(|text| text.as_slice()),
        Some(b"1.3.1".as_slice())
    );
    assert_eq!(
        found.config_file.as_ref().map(|text| text.as_slice()),
        Some(b"/chosen/ZLIBConfig.cmake".as_slice())
    );
    assert_eq!(found.selected_file, found.config_file);
    assert_eq!(found.call_site.as_ref().map(|site| site.line), Some(7));
    assert_eq!(
        found.search_paths,
        [BString::from("/first"), BString::from("/chosen")]
    );
    assert_eq!(found.candidates_omitted, 2);
    assert!(found.render_markdown().contains("## Search paths"));
    assert_eq!(missing.name, "ZLIB");
    assert_eq!(missing.outcome, PackageOutcome::NotFound);
    assert_eq!(missing.version, None);
    assert_eq!(missing.config_file, None);
    assert_eq!(missing.call_site.as_ref().map(|site| site.line), Some(2));
    assert_eq!(module.config_file, None);
    assert_eq!(
        module.version.as_ref().map(|text| text.as_slice()),
        Some(b"2".as_slice())
    );
    assert_eq!(
        module.selected_file.as_ref().map(|text| text.as_slice()),
        Some(b"/modules/FindThreads.cmake".as_slice())
    );
    assert_eq!(disabled.outcome, PackageOutcome::Disabled);
    Ok(())
}

#[test]
fn handles_missing_invalid_and_oversized_artifacts() -> TestResult {
    let host = host();
    let build = Path::new(ROOT).join("build");
    assert_eq!(read_configure_summary(&host, &build)?, None);
    assert_eq!(read_package_summaries(&host, &build)?, None);

    let why = build.join(WHY);
    host.seed_file(&why, b"{")?;
    assert!(matches!(
        read_configure_summary(&host, &build),
        Err(ExplainError::Json { .. })
    ));
    host.seed_file(&why, br#"{"schemaVersion":2}"#)?;
    assert!(matches!(
        read_configure_summary(&host, &build),
        Err(ExplainError::Schema { .. })
    ));

    let trace = build.join(FIND_TRACE);
    host.seed_file(
        &trace,
        br#"{"schema":"wefti-find-trace-v1","completed":true,"calls":[{"name":4}]}"#,
    )?;
    assert!(matches!(
        read_package_summaries(&host, &build),
        Err(ExplainError::Schema { .. })
    ));
    host.seed_file(&trace, &vec![b' '; MAX_ARTIFACT_BYTES + 1])?;
    assert!(matches!(
        read_package_summaries(&host, &build),
        Err(ExplainError::Read(_))
    ));
    Ok(())
}

#[test]
fn markdown_limits_paths_and_escapes_untrusted_text() -> TestResult {
    let host = host();
    let build = Path::new(ROOT).join("build");
    host.seed_file(
        &build.join(FIND_TRACE),
        br#"{
        "schema":"wefti-find-trace-v1","completed":true,
        "calls":[{"ordinal":1,"name":"a\n# <img>","outcome":"error",
          "candidates":[{"path":"a"},{"path":"b"},{"path":"c"},{"path":"d"},
                        {"path":"e"},{"path":"f"},{"path":"g"},{"path":"h"},{"path":"i"}]}]
    }"#,
    )?;
    let trace = read_package_summaries(&host, &build)?.ok_or("Missing package trace.")?;
    let call = trace.calls.first().ok_or("Missing package call.")?;
    assert_eq!(call.outcome, PackageOutcome::Error);
    let markdown = call.render_markdown();
    assert!(markdown.contains("# Package a \\# \\<img\\>"));
    assert!(markdown.contains("1 more entries."));
    assert!(!markdown.contains("\n- i\n"));
    Ok(())
}

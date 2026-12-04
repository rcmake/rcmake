//! End-to-end tests of the live no-op configure (R0).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use wefti_base::BString;

use crate::driver_tests::{fixture_path, replay_project_host};
use wefti_host::{
    Follow, Host, HostError, HostResult, ProcessResult, PureHost, ReadRange, RunOutput, RunRequest,
    Stream, WriteMode,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SOURCE: &str = fixture_path!("/work/CMakeLists.txt");
const NOOP: &str = fixture_path!("/work/out/CMakeFiles/wefti/noop.v1.bin");
const RECEIPT: &str = fixture_path!("/work/out/CMakeFiles/wefti/why.v1.json");
const MANIFEST: &str = fixture_path!("/work/out/build.ninja");
const CACHE: &str = fixture_path!("/work/out/CMakeCache.txt");
const GENERATED: &str = fixture_path!("/work/out/generated.txt");
const SIDECAR: &str = fixture_path!("/work/out/CMakeFiles/wefti/generation.v1.bin");

const PROJECT: &str = r#"cmake_minimum_required(VERSION 4.5)
project(example LANGUAGES NONE)
file(GLOB inputs CONFIGURE_DEPENDS "${CMAKE_SOURCE_DIR}/data/*.txt")
list(LENGTH inputs count)
message(STATUS "inputs=${count}")
file(WRITE "${CMAKE_BINARY_DIR}/generated.txt" "count=${count}\n")
add_custom_target(hello ALL COMMAND echo hello)
"#;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn host() -> Result<Arc<PureHost>, Box<dyn std::error::Error>> {
    let host = replay_project_host()?;
    host.seed_file(Path::new(SOURCE), PROJECT.as_bytes())?;
    host.seed_file(Path::new(fixture_path!("/work/data/a.txt")), b"a\n")?;
    host.env_set(b"WEFTI_MEASURE_REPLAY", Some(b"1"));
    host.env_set(b"R0_TEST_ENV", Some(b"1"));
    // The key of the record holds the digest of the running executable.
    let exe = host.current_exe()?;
    host.seed_file(&exe, b"wefti executable")?;
    // Ninja answers `--version`, as a real Ninja does. Each other run succeeds.
    host.set_command_handler(|_, request, _| version_output(request))?;
    Ok(host)
}

fn is_version(request: &RunRequest) -> bool {
    request
        .pipeline
        .first()
        .is_some_and(|command| command.args.as_slice() == [BString::from("--version")])
}

fn is_noop_version(request: &RunRequest) -> bool {
    is_version(request) && !request.env.iter().any(|(name, _)| name == b"R0_TEST_ENV")
}

fn version_output(request: &RunRequest) -> HostResult<RunOutput> {
    if request.pipeline.is_empty() {
        return Err(HostError::unsupported("Missing command."));
    }
    Ok(RunOutput {
        stdout: if is_version(request) {
            b"1.12.1\n".to_vec()
        } else {
            Vec::new()
        },
        results: vec![ProcessResult::Exited(0)],
        ..RunOutput::default()
    })
}

fn configure_as(host: &Arc<PureHost>, program: &str, extra: &[&str]) -> Run {
    let stdout = host.stream_bytes(Stream::Stdout).len();
    let stderr = host.stream_bytes(Stream::Stderr).len();
    let argv: Vec<BString> = [program, "-S", ".", "-B", "out", "-G", "Ninja"]
        .iter()
        .chain(extra)
        .map(|arg| BString::from(*arg))
        .collect();
    let code = crate::run(&argv, host.clone());
    let tail = |stream, from: usize| {
        String::from_utf8_lossy(host.stream_bytes(stream).get(from..).unwrap_or_default())
            .into_owned()
    };
    Run {
        code,
        stdout: tail(Stream::Stdout, stdout),
        stderr: tail(Stream::Stderr, stderr),
    }
}

fn success(host: &Arc<PureHost>, extra: &[&str]) -> Run {
    let run = configure_as(host, "wefti", extra);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    run
}

fn read(host: &PureHost, file: &str) -> Option<Vec<u8>> {
    host.read(Path::new(file), ReadRange::All { limit: 1 << 24 })
        .ok()
}

fn exists(host: &PureHost, file: &str) -> bool {
    host.metadata(Path::new(file), Follow::No).is_ok()
}

/// The `mode` of the configure receipt: `noop`, `incremental`, or `full`.
fn mode(host: &PureHost) -> String {
    read(host, RECEIPT)
        .and_then(|bytes| wefti_json::parse(&bytes, &wefti_json::ReadOptions::default()).ok())
        .and_then(|value| {
            value
                .get("mode")
                .and_then(|mode| mode.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "none".into())
}

/// Configure until the build tree holds a no-op record, as a user does after the
/// first configure of a new build tree. Return the configure that wrote it.
fn settle(host: &Arc<PureHost>) -> Result<Run, Box<dyn std::error::Error>> {
    for _ in 0..4 {
        let run = success(host, &[]);
        if exists(host, NOOP) {
            return Ok(run);
        }
    }
    let report = read(
        host,
        fixture_path!("/work/out/CMakeFiles/wefti/noop-result.v1.json"),
    )
    .unwrap_or_default();
    Err(format!("no no-op record: {}", String::from_utf8_lossy(&report)).into())
}

/// Run a normal configure without R0, to compare its output with a no-op configure.
fn live(host: &Arc<PureHost>) -> Run {
    host.env_set(b"WEFTI_NOOP", Some(b"0"));
    let run = success(host, &[]);
    host.env_set(b"WEFTI_NOOP", None);
    run
}

fn append(host: &PureHost, file: &str, text: &str) -> TestResult {
    let mut bytes = read(host, file).ok_or("no file")?;
    bytes.extend_from_slice(text.as_bytes());
    host.write(Path::new(file), &bytes, WriteMode::Truncate)?;
    Ok(())
}

#[test]
fn an_unchanged_tree_skips_the_listfiles_and_the_generation() -> TestResult {
    let host = host()?;
    let reference = settle(&host)?;
    let manifest = read(&host, MANIFEST).ok_or("no build.ninja")?;
    let cache = read(&host, CACHE).ok_or("no cache")?;
    let generated = Path::new(GENERATED);
    let before = host.metadata(generated, Follow::No)?.mtime;
    host.sleep(Duration::from_secs(1));
    let hit = success(&host, &[]);
    assert_eq!(mode(&host), "noop");
    assert_eq!(hit.stdout, reference.stdout);
    assert_eq!(hit.stderr, reference.stderr);
    assert!(hit.stdout.contains("-- inputs=1\n"), "{}", hit.stdout);
    assert!(hit.stdout.ends_with(&format!(
        "-- Build files have been written to: {}\n",
        fixture_path!("/work/out")
    )));
    assert_eq!(read(&host, MANIFEST), Some(manifest));
    assert_eq!(read(&host, CACHE), Some(cache));
    assert_eq!(
        read(&host, GENERATED).as_deref(),
        Some(b"count=1\n".as_slice())
    );
    assert_eq!(host.metadata(generated, Follow::No)?.mtime, before);
    // The record stays, so the next configure hits again.
    assert!(exists(&host, NOOP));
    success(&host, &[]);
    assert_eq!(mode(&host), "noop");
    Ok(())
}

#[test]
fn keep_cache_profile_records_a_noop_without_evaluating_listfiles() -> TestResult {
    let host = host()?;
    settle(&host)?;
    let profile = fixture_path!("/profiles/warm");
    success(&host, &[&format!("--profile={profile},keep-cache")]);
    assert_eq!(mode(&host), "noop");
    let trace = read(&host, &format!("{profile}/trace.json")).ok_or("no profile trace")?;
    let trace = wefti_json::parse(&trace, &wefti_json::ReadOptions::default())?;
    let phases = trace.as_array().ok_or("expected trace events")?;
    let names = phases
        .iter()
        .filter_map(|event| {
            if event.get("cat")?.as_str()? == "phase" {
                event.get("name")?.as_str()
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(names, ["eval", "generate"]);
    Ok(())
}

#[test]
fn a_hit_writes_a_deleted_configure_output_again() -> TestResult {
    let host = host()?;
    settle(&host)?;
    host.remove_file(Path::new(fixture_path!("/work/out/generated.txt")))?;
    success(&host, &[]);
    // A deleted output is a changed build tree: the configure runs.
    assert_ne!(mode(&host), "noop");
    assert_eq!(
        read(&host, fixture_path!("/work/out/generated.txt")).as_deref(),
        Some(b"count=1\n".as_slice())
    );
    Ok(())
}

#[test]
fn a_comment_edit_still_hits() -> TestResult {
    let host = host()?;
    settle(&host)?;
    let manifest = read(&host, MANIFEST).ok_or("no build.ninja")?;
    append(&host, SOURCE, "# a comment\n")?;
    success(&host, &[]);
    assert_eq!(mode(&host), "noop");
    assert_eq!(read(&host, MANIFEST), Some(manifest));
    Ok(())
}

#[test]
fn a_semantic_edit_misses() -> TestResult {
    let host = host()?;
    settle(&host)?;
    append(
        &host,
        SOURCE,
        "add_custom_target(other ALL COMMAND echo other)\n",
    )?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    let manifest = read(&host, MANIFEST).ok_or("no build.ninja")?;
    assert!(String::from_utf8_lossy(&manifest).contains("other"));
    Ok(())
}

#[test]
fn a_deleted_manifest_misses_and_is_written_again() -> TestResult {
    let host = host()?;
    settle(&host)?;
    let manifest = read(&host, MANIFEST).ok_or("no build.ninja")?;
    host.remove_file(Path::new(MANIFEST))?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    assert_eq!(read(&host, MANIFEST), Some(manifest));
    Ok(())
}

#[test]
fn the_saved_cache_and_sidecar_are_checked_before_the_noop_version_query() -> TestResult {
    let host = host()?;
    settle(&host)?;
    let queries = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&queries);
    host.set_command_handler(move |_, request, _| {
        if is_noop_version(request) {
            count.fetch_add(1, Ordering::Relaxed);
        }
        version_output(request)
    })?;
    success(&host, &[]);
    assert_eq!(mode(&host), "noop");
    assert_eq!(queries.swap(0, Ordering::Relaxed), 1);

    host.write(Path::new(SIDECAR), b"damaged", WriteMode::Truncate)?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    assert_eq!(queries.swap(0, Ordering::Relaxed), 0);
    assert!(exists(&host, NOOP));

    append(&host, CACHE, "# edited\n")?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    assert_eq!(queries.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn noop_restores_a_generated_listfile_before_refreshing_the_manifest() -> TestResult {
    let host = host()?;
    append(
        &host,
        SOURCE,
        r##"file(WRITE "${CMAKE_BINARY_DIR}/generated.cmake" "# generated\n")
include("${CMAKE_BINARY_DIR}/generated.cmake")
"##,
    )?;
    settle(&host)?;
    let generated = Path::new(fixture_path!("/work/out/generated.cmake"));
    let before = host.metadata(generated, Follow::No)?;
    let queries = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&queries);
    host.set_command_handler(move |host, request, _| {
        if is_noop_version(request) {
            count.fetch_add(1, Ordering::Relaxed);
            host.sleep(Duration::from_secs(1));
            host.write(generated, b"# changed\n", WriteMode::Truncate)?;
            host.sleep(Duration::from_secs(1));
        }
        version_output(request)
    })?;
    success(&host, &[]);
    assert_eq!(mode(&host), "noop");
    assert_eq!(queries.load(Ordering::Relaxed), 1);
    let after = host.metadata(generated, Follow::No)?;
    assert_eq!(host.read_regular(generated, 40)?, b"# generated\n");
    assert_ne!(after.ino, before.ino);
    assert!(after.mtime > before.mtime);
    assert!(host.metadata(Path::new(MANIFEST), Follow::No)?.mtime >= after.mtime);
    Ok(())
}

#[test]
fn an_edited_cache_misses() -> TestResult {
    let host = host()?;
    settle(&host)?;
    // A comment keeps the entries, but the configure writes the file again.
    append(&host, CACHE, "# edited\n")?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    assert!(!String::from_utf8_lossy(&read(&host, CACHE).unwrap_or_default()).contains("# edited"));
    // A new entry changes the key.
    settle(&host)?;
    append(&host, CACHE, "EXTRA_SETTING:STRING=1\n")?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    Ok(())
}

#[test]
fn a_new_file_for_a_configure_depends_glob_misses() -> TestResult {
    let host = host()?;
    settle(&host)?;
    host.seed_file(Path::new(fixture_path!("/work/data/b.txt")), b"b\n")?;
    let run = success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    assert!(run.stdout.contains("-- inputs=2\n"), "{}", run.stdout);
    Ok(())
}

#[test]
fn a_new_file_api_query_misses() -> TestResult {
    let host = host()?;
    settle(&host)?;
    host.seed_file(
        Path::new(fixture_path!("/work/out/.cmake/api/v1/query/codemodel-v2")),
        b"",
    )?;
    success(&host, &[]);
    assert_ne!(mode(&host), "noop");
    let replies = host.read_dir(Path::new(fixture_path!("/work/out/.cmake/api/v1/reply")))?;
    assert!(
        replies
            .iter()
            .any(|entry| entry.name.starts_with(b"index-")),
        "no reply index"
    );
    Ok(())
}

#[test]
fn a_new_definition_misses() -> TestResult {
    let host = host()?;
    settle(&host)?;
    success(&host, &["-DEXTRA=1"]);
    assert_ne!(mode(&host), "noop");
    Ok(())
}

/// The F0 decision of the last configure: `f0_decision` and `f0_reason`.
fn decision(host: &PureHost) -> String {
    let value = read(
        host,
        fixture_path!("/work/out/CMakeFiles/wefti/f0-result.v1.json"),
    )
    .and_then(|bytes| wefti_json::parse(&bytes, &wefti_json::ReadOptions::default()).ok());
    let field = |name: &str| {
        value
            .as_ref()
            .and_then(|value| value.get(name))
            .and_then(|field| field.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    format!("{}:{}", field("f0_decision"), field("f0_reason"))
}

#[test]
fn the_compatible_persona_and_the_oracle_mode_never_use_the_record() -> TestResult {
    let host = host()?;
    settle(&host)?;
    let receipt = read(&host, RECEIPT);
    let compat = configure_as(&host, "cmake", &[]);
    assert_eq!(compat.code, 0, "{}", compat.stderr);
    // A no-op configure skips the generation. The compatible persona generates.
    assert_eq!(decision(&host), "full:persona");
    assert_eq!(read(&host, RECEIPT), receipt);

    settle(&host)?;
    let receipt = read(&host, RECEIPT);
    host.env_set(b"WEFTI_ORACLE_MODE", Some(b"1"));
    success(&host, &[]);
    host.env_set(b"WEFTI_ORACLE_MODE", None);
    // The oracle mode selects the compatible persona.
    let oracle = decision(&host);
    assert!(
        matches!(oracle.as_str(), "full:persona" | "full:oracle-mode"),
        "{oracle}"
    );
    assert_eq!(read(&host, RECEIPT), receipt);
    Ok(())
}

#[test]
fn opting_out_runs_the_listfiles() -> TestResult {
    let host = host()?;
    settle(&host)?;
    live(&host);
    assert_ne!(mode(&host), "noop");
    success(&host, &["--fresh"]);
    assert_eq!(mode(&host), "full");
    Ok(())
}

#[test]
fn a_generator_change_gives_a_hint_in_the_native_persona_only() -> TestResult {
    let host = host()?;
    success(&host, &[]);
    let argv = |program: &str| -> Vec<BString> {
        [program, "-S", ".", "-B", "out", "-G", "Unix Makefiles"]
            .iter()
            .map(|arg| BString::from(*arg))
            .collect()
    };
    let before = host.stream_bytes(Stream::Stderr).len();
    let mut rich = argv("wefti");
    rich.push("--diagnostics=rich".into());
    assert_eq!(crate::run(&rich, host.clone()), 1);
    let native = String::from_utf8_lossy(
        host.stream_bytes(Stream::Stderr)
            .get(before..)
            .unwrap_or_default(),
    )
    .into_owned();
    assert!(native.contains("Does not match the generator used previously: Ninja"));
    assert!(
        native.contains("Hint: run wefti --fresh -G \"Unix Makefiles\""),
        "{native}"
    );

    let before = host.stream_bytes(Stream::Stderr).len();
    assert_eq!(crate::run(&argv("cmake"), host.clone()), 1);
    let compat = String::from_utf8_lossy(
        host.stream_bytes(Stream::Stderr)
            .get(before..)
            .unwrap_or_default(),
    )
    .into_owned();
    assert!(compat.contains("Does not match the generator used previously: Ninja"));
    assert!(!compat.contains("Hint:"), "{compat}");
    Ok(())
}

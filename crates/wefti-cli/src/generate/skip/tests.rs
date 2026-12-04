use std::path::Path;
use std::sync::Arc;

use wefti_base::BString;

use crate::driver_tests::{fixture_path, replay_project_host};
use wefti_eval::journal::GenerationDomainDigests;
use wefti_gen_ninja::RerunManifestInfo;
use wefti_host::{Follow, Host, PureHost, ReadRange, Stream, WriteMode};
use wefti_model::GeneratorKind;

use super::codec::{self, Sidecar};
use super::observe::{Observer, Probe, Stamp, observe};
use super::{Pending, publish};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SOURCE: &str = fixture_path!("/work/CMakeLists.txt");
const SIDECAR_FILE: &str = fixture_path!("/work/out/CMakeFiles/wefti/generation.v1.bin");
const MANIFEST: &str = fixture_path!("/work/out/build.ninja");

const PROJECT: &str = r#"cmake_minimum_required(VERSION 4.5)
project(example LANGUAGES NONE)
add_custom_target(hello ALL COMMAND echo hello)
install(FILES data.txt DESTINATION share)
"#;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn host_with(project: &str) -> Result<Arc<PureHost>, Box<dyn std::error::Error>> {
    let host = replay_project_host()?;
    host.seed_file(Path::new(SOURCE), project.as_bytes())?;
    host.seed_file(Path::new(fixture_path!("/work/data.txt")), b"data\n")?;
    host.env_set(b"WEFTI_MEASURE_REPLAY", Some(b"1"));
    Ok(host)
}

fn configure(host: &Arc<PureHost>, extra: &[&str]) -> Run {
    let stdout = host.stream_bytes(Stream::Stdout).len();
    let stderr = host.stream_bytes(Stream::Stderr).len();
    let argv: Vec<BString> = ["wefti", "-S", ".", "-B", "out", "-G", "Ninja"]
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
    let run = configure(host, extra);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    run
}

fn read(host: &PureHost, file: &str) -> Option<Vec<u8>> {
    host.read(Path::new(file), ReadRange::All { limit: 1 << 24 })
        .ok()
}

/// Return the decision of the last configure: `skip`, or `full:<reason>`.
fn decision(host: &PureHost) -> String {
    let report = read(
        host,
        fixture_path!("/work/out/CMakeFiles/wefti/f0-result.v1.json"),
    )
    .unwrap_or_default();
    let report = String::from_utf8_lossy(&report);
    let field = |name: &str| {
        let start = report.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = report.get(start..)?;
        let end = rest.find([',', '}'])?;
        Some(rest.get(..end)?.trim_matches('"').to_owned())
    };
    match (field("f0_decision").as_deref(), field("f0_reason")) {
        (Some("skip"), _) => "skip".into(),
        (Some("rerun-only"), _) => "rerun-only".into(),
        (Some(decision), Some(reason)) => format!("{decision}:{reason}"),
        _ => format!("no report: {report}"),
    }
}

fn exists(host: &PureHost, file: &str) -> bool {
    host.metadata(Path::new(file), Follow::No).is_ok()
}

/// Configure a new build tree twice. The first configure finds the make program, so
/// the rerun rule of the second configure lists one more module: the second
/// configure writes only the rerun edge again, or runs the full generation when a
/// rerun-only update is not possible (Ninja Multi-Config, a File API query, or a
/// `file(GENERATE)` change). Return the second run.
fn settle(host: &Arc<PureHost>, extra: &[&str]) -> Run {
    success(host, extra);
    assert_eq!(decision(host), "full:no-sidecar");
    assert!(exists(host, SIDECAR_FILE));
    let run = success(host, extra);
    let second = decision(host);
    assert!(
        matches!(
            second.as_str(),
            "rerun-only" | "full:digests-rerun" | "full:digests-rerun-fileapi"
        ),
        "{second}"
    );
    run
}

/// Add a comment line to the top-level listfile. The configure state does not change.
fn edit_comment(host: &PureHost, count: usize) -> TestResult {
    let mut text = read(host, SOURCE).ok_or("no listfile")?;
    text.extend_from_slice(format!("# comment {count}\n").as_bytes());
    host.write(Path::new(SOURCE), &text, WriteMode::Truncate)?;
    Ok(())
}

#[test]
fn warm_configure_skips_the_generation_and_prints_the_live_messages() -> TestResult {
    let host = host_with(PROJECT)?;
    settle(&host, &[]);
    let manifest = read(&host, MANIFEST).ok_or("no build.ninja")?;

    edit_comment(&host, 1)?;
    let skipped = success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    assert_eq!(read(&host, MANIFEST), Some(manifest.clone()));
    assert!(exists(&host, SIDECAR_FILE));

    // The skip updates the sidecar, so the next configure skips again.
    edit_comment(&host, 2)?;
    let again = success(&host, &[]);
    assert_eq!(decision(&host), "skip");

    let live = {
        host.env_set(b"WEFTI_SKIP_GENERATION", Some(b"0"));
        let run = success(&host, &[]);
        host.env_set(b"WEFTI_SKIP_GENERATION", None);
        run
    };
    assert_eq!(decision(&host), "full:disabled");
    assert_eq!(read(&host, MANIFEST), Some(manifest));
    for run in [&skipped, &again] {
        assert_eq!(run.stdout, live.stdout);
        assert_eq!(run.stderr, live.stderr);
    }
    assert!(
        live.stdout.contains(&format!(
            "-- Build files have been written to: {}\n",
            fixture_path!("/work/out")
        )),
        "{}",
        live.stdout
    );
    Ok(())
}

#[test]
fn a_changed_output_or_input_forces_the_full_generation() -> TestResult {
    let host = host_with(PROJECT)?;
    settle(&host, &[]);

    host.remove_file(Path::new(MANIFEST))?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:stamps");
    assert!(exists(&host, MANIFEST));
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");

    // An install script that the generation wrote.
    let script = fixture_path!("/work/out/cmake_install.cmake");
    let mut text = read(&host, script).ok_or("no install script")?;
    text.extend_from_slice(b"# local edit\n");
    host.write(Path::new(script), &text, WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:stamps");
    assert!(
        !read(&host, script)
            .unwrap_or_default()
            .ends_with(b"# local edit\n")
    );

    // A cache entry.
    success(&host, &["-DSOME_OPTION=1"]);
    assert_eq!(decision(&host), "full:digests-cache");
    success(&host, &["-DSOME_OPTION=1"]);
    assert_eq!(decision(&host), "skip");

    // A new target.
    let mut text = read(&host, SOURCE).ok_or("no listfile")?;
    text.extend_from_slice(b"add_custom_target(other COMMAND echo other)\n");
    host.write(Path::new(SOURCE), &text, WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-build");
    assert!(String::from_utf8_lossy(&read(&host, MANIFEST).unwrap_or_default()).contains("other"),);
    Ok(())
}

#[test]
fn session_options_force_the_full_generation_and_still_record() -> TestResult {
    let host = host_with(PROJECT)?;
    settle(&host, &[]);
    // `--fresh` starts a new cache, so the next configure finds the make program again.
    success(&host, &["--fresh"]);
    assert_eq!(decision(&host), "full:fresh");
    assert!(exists(&host, SIDECAR_FILE));
    success(&host, &[]);
    assert_eq!(decision(&host), "rerun-only");
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");

    /// Configure arguments, an environment variable, and the expected decision.
    type Case<'a> = (&'a [&'a str], Option<(&'a [u8], &'a [u8])>, &'a str);
    let cases: [Case<'_>; 4] = [
        (&[], Some((b"WEFTI_SKIP_GENERATION", b"0")), "full:disabled"),
        (&[], Some((b"WEFTI_REPLAY", b"0")), "full:replay-disabled"),
        (
            &[],
            Some((b"WEFTI_NO_INCREMENTAL", b"1")),
            "full:not-incremental",
        ),
        (&["--graphviz=deps.dot"], None, "full:graphviz"),
    ];
    for (args, env, expected) in cases {
        if let Some((name, value)) = env {
            host.env_set(name, Some(value));
        }
        success(&host, args);
        assert_eq!(decision(&host), expected);
        if let Some((name, _)) = env {
            host.env_set(name, None);
        }
        assert!(exists(&host, SIDECAR_FILE), "{expected}");
        success(&host, &[]);
        if expected == "full:not-incremental" {
            // Removing the override changes the recorded generation environment.
            assert_eq!(decision(&host), "full:stamps");
            success(&host, &[]);
        }
        assert_eq!(decision(&host), "skip", "after {expected}");
    }

    // The fragment cache of the Ninja generator keeps the sidecar. A new value of a
    // variable that the generation read is a changed stamp.
    host.env_set(b"WEFTI_INCREMENTAL_NINJA", Some(b"0"));
    success(&host, &[]);
    assert_eq!(decision(&host), "full:stamps");
    assert!(exists(&host, SIDECAR_FILE));
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    host.env_set(b"WEFTI_INCREMENTAL_NINJA", None);

    // The verification of the fragment cache renders each step: no skip, no sidecar.
    host.env_set(b"WEFTI_VERIFY_INCREMENTAL_GEN", Some(b"1"));
    success(&host, &[]);
    assert_eq!(decision(&host), "full:verify-incremental");
    assert!(!exists(&host, SIDECAR_FILE));
    host.env_set(b"WEFTI_VERIFY_INCREMENTAL_GEN", None);
    Ok(())
}

#[test]
fn a_failed_generation_leaves_no_sidecar() -> TestResult {
    let host = host_with(PROJECT)?;
    success(&host, &[]);
    assert!(exists(&host, SIDECAR_FILE));

    let mut text = read(&host, SOURCE).ok_or("no listfile")?;
    text.extend_from_slice(b"add_custom_target(broken SOURCES missing.txt)\n");
    host.write(Path::new(SOURCE), &text, WriteMode::Truncate)?;
    let failed = configure(&host, &[]);
    assert_ne!(failed.code, 0, "{}", failed.stdout);
    assert!(!exists(&host, SIDECAR_FILE));

    host.write(Path::new(SOURCE), PROJECT.as_bytes(), WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:no-sidecar");
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    Ok(())
}

#[test]
fn a_skip_repeats_generation_warnings_and_variable_uses() -> TestResult {
    let host = host_with(PROJECT)?;
    let settled = settle(
        &host,
        &[
            "-DCMAKE_SKIP_INSTALL_RULES=ON",
            "-DCMAKE_STAGING_PREFIX=/stage",
            "-DNOT_USED=1",
        ],
    );
    let warning = "CMAKE_SKIP_INSTALL_RULES was enabled even though installation rules";
    assert!(settled.stderr.contains(warning), "{}", settled.stderr);

    // A `-U` and a `-D` with the same value keep the cache, but the configure tracks
    // the use of the variable again. Only the generation reads `CMAKE_STAGING_PREFIX`.
    let args = [
        "-UCMAKE_STAGING_PREFIX",
        "-DCMAKE_STAGING_PREFIX=/stage",
        "-UNOT_USED",
        "-DNOT_USED=1",
    ];
    edit_comment(&host, 1)?;
    let skipped = success(&host, &args);
    assert_eq!(decision(&host), "skip");
    assert!(skipped.stderr.contains(warning), "{}", skipped.stderr);
    assert!(
        skipped.stderr.contains("    NOT_USED\n"),
        "{}",
        skipped.stderr
    );
    assert!(
        !skipped.stderr.contains("CMAKE_STAGING_PREFIX"),
        "{}",
        skipped.stderr
    );
    host.env_set(b"WEFTI_SKIP_GENERATION", Some(b"0"));
    let live = success(&host, &args);
    assert_eq!(decision(&host), "full:disabled");
    assert_eq!(skipped.stderr, live.stderr);
    assert_eq!(skipped.stdout, live.stdout);
    Ok(())
}

#[test]
fn multi_config_ninja_skips_and_other_generators_record_nothing() -> TestResult {
    let host = host_with(PROJECT)?;
    settle(&host, &["-G", "Ninja Multi-Config"]);
    edit_comment(&host, 1)?;
    success(&host, &["-G", "Ninja Multi-Config"]);
    assert_eq!(decision(&host), "skip");

    let host = replay_project_host()?;
    host.seed_file(Path::new(SOURCE), PROJECT.as_bytes())?;
    host.seed_file(Path::new(fixture_path!("/work/data.txt")), b"data\n")?;
    host.env_set(b"WEFTI_MEASURE_REPLAY", Some(b"1"));
    let argv: Vec<BString> = ["wefti", "-S", ".", "-B", "out", "-G", "Unix Makefiles"]
        .map(BString::from)
        .to_vec();
    assert_eq!(crate::run(&argv, host.clone()), 0);
    assert_eq!(decision(&host), "full:generator");
    assert!(!exists(&host, SIDECAR_FILE));
    Ok(())
}

fn sample() -> Sidecar {
    Sidecar {
        generator: GeneratorKind::NinjaMultiConfig,
        digests: GenerationDomainDigests {
            build: [1; 32],
            rerun: [8; 32],
            generator: [2; 32],
            cache: [3; 32],
            filegen: [4; 32],
            filegen_has_target_genex: true,
            filegen_volatile: false,
            generator_volatile: false,
        },
        filegen_requests: vec![codec::FilegenRequestRecord {
            structural: [6; 32],
            full: [7; 32],
            partial_eligible: true,
            outputs: vec![fixture_path!("/out/stamp.txt").into()],
        }],
        presentation: [5; 32],
        rerun: RerunManifestInfo {
            manifests: vec!["build.ninja".into()],
            inputs: vec!["/src/CMakeLists.txt".into(), "CMakeCache.txt".into()],
            programs: vec![fixture_path!("/usr/bin/ninja").into()],
            output_prefix: BString::default(),
        },
        rerun_patch: Some(vec!["/src/config.h.in".into()]),
        leaf: None,
        stamps: vec![
            (Probe::Kind("/src/a.c".into(), true), Stamp::Kind(1)),
            (
                Probe::File(fixture_path!("/out/build.ninja").into()),
                Stamp::File {
                    len: 10,
                    mtime: -5,
                    ino: 7,
                    mode: 0o644,
                },
            ),
            (Probe::Listing("/src".into()), Stamp::Bytes(vec![9; 32])),
            (Probe::Env("PATH".into()), Stamp::Missing),
            (Probe::Exe, Stamp::Bytes(b"/bin/wefti".to_vec())),
            (Probe::Terminal(true), Stamp::Bytes(vec![0])),
        ],
        output: vec![
            (Stream::Stderr, b"CMake Warning: x\n".to_vec()),
            (Stream::Stdout, b"text\n".to_vec()),
        ],
    }
}

#[test]
fn the_sidecar_format_round_trips_and_rejects_damage() -> TestResult {
    let sidecar = sample();
    let data = codec::encode(&sidecar).ok_or("encode")?;
    assert_eq!(codec::decode(&data), Ok(sidecar));

    for index in [0, 9, data.len() / 2, data.len() - 1] {
        let mut damaged = data.clone();
        if let Some(byte) = damaged.get_mut(index) {
            *byte ^= 0x40;
        }
        assert_eq!(codec::decode(&damaged), Err("sidecar-digest"), "{index}");
    }
    let truncated = data.get(..data.len() - 1).ok_or("short")?;
    assert!(codec::decode(truncated).is_err());
    assert_eq!(codec::decode(&[]), Err("sidecar-truncated"));

    // A count above the remaining length, with a valid digest.
    let mut body = data.get(..data.len() - 32).ok_or("short")?.to_vec();
    let header = 8 + 4 + 1 + 5 * 32 + 3;
    body.get_mut(header..header + 4)
        .ok_or("short")?
        .copy_from_slice(&u32::MAX.to_le_bytes());
    let digest = codec::sha256(&body);
    body.extend_from_slice(&digest);
    assert_eq!(codec::decode(&body), Err("sidecar-corrupt"));
    Ok(())
}

#[test]
fn the_sidecar_rejects_manifest_nodes_with_escape_paths() -> TestResult {
    for node in [
        "/outside/build.ninja",
        "../build.ninja",
        "CMakeFiles/../build.ninja",
        "C:/outside/build.ninja",
        "C:build.ninja",
        r"\server\share\build.ninja",
        r"CMakeFiles\..\build.ninja",
    ] {
        let mut sidecar = sample();
        sidecar.rerun.manifests.push(node.into());
        let data = codec::encode(&sidecar).ok_or("cannot encode")?;
        assert_eq!(codec::decode(&data), Err("manifest-path"), "{node}");
    }
    Ok(())
}

#[test]
fn a_damaged_sidecar_forces_the_full_generation() -> TestResult {
    let host = host_with(PROJECT)?;
    success(&host, &[]);
    let mut data = read(&host, SIDECAR_FILE).ok_or("no sidecar")?;
    if let Some(byte) = data.get_mut(20) {
        *byte ^= 1;
    }
    host.write(Path::new(SIDECAR_FILE), &data, WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:sidecar-digest");
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    Ok(())
}

/// Return a host with a stub C compiler.
pub(in crate::generate) fn c_host(
    project: &str,
) -> Result<Arc<PureHost>, Box<dyn std::error::Error>> {
    let host = replay_project_host()?;
    for (module, content) in [
        (
            "CMakeDetermineCCompiler.cmake",
            "file(WRITE \"${CMAKE_PLATFORM_INFO_DIR}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER_LOADED 1)\\n\")\n",
        ),
        (
            "CMakeCInformation.cmake",
            "set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\nset(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <INCLUDES> <FLAGS> -o <OBJECT> -c <SOURCE>\")\n",
        ),
        ("CMakeTestCCompiler.cmake", ""),
    ] {
        host.seed_file(
            &Path::new(fixture_path!("/usr/local/share/cmake-4.5/Modules")).join(module),
            content.as_bytes(),
        )?;
    }
    host.seed_file(Path::new(fixture_path!("/tools/cc")), b"")?;
    host.seed_file(Path::new(SOURCE), project.as_bytes())?;
    host.env_set(b"WEFTI_MEASURE_REPLAY", Some(b"1"));
    Ok(host)
}

#[test]
fn a_new_file_for_an_extensionless_source_forces_the_full_generation() -> TestResult {
    let host = c_host(
        &"cmake_minimum_required(VERSION 4.5)\ncmake_policy(SET CMP0115 OLD)\nset(CMAKE_C_COMPILER /tools/cc)\nproject(example LANGUAGES C)\nadd_executable(app main)\nset_property(TARGET app PROPERTY LINKER_LANGUAGE C)\n".replace("/tools/cc", fixture_path!("/tools/cc")),
    )?;
    host.seed_file(
        Path::new(fixture_path!("/work/main.c")),
        b"int main(void) { return 0; }\n",
    )?;
    settle(&host, &[]);
    edit_comment(&host, 1)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");

    // The source lookup tries the exact name before it adds an extension.
    host.seed_file(
        Path::new(fixture_path!("/work/main")),
        b"int main(void) { return 1; }\n",
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:stamps");
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    Ok(())
}

#[test]
fn a_skip_publishes_a_new_file_api_reply_index() -> TestResult {
    let host = host_with(PROJECT)?;
    host.seed_file(
        Path::new(fixture_path!("/work/out/.cmake/api/v1/query/codemodel-v2")),
        b"",
    )?;
    let indexes = |host: &PureHost| -> Result<Vec<BString>, Box<dyn std::error::Error>> {
        Ok(host
            .read_dir(Path::new(fixture_path!("/work/out/.cmake/api/v1/reply")))?
            .into_iter()
            .map(|entry| entry.name)
            .filter(|name| name.starts_with(b"index-"))
            .collect())
    };
    settle(&host, &[]);
    let before = indexes(&host)?;
    let [old] = before.as_slice() else {
        return Err(format!("{before:?}").into());
    };
    let reply = Path::new(fixture_path!("/work/out/.cmake/api/v1/reply"));
    let content = read(&host, &reply.join(old.to_string()).to_string_lossy());

    edit_comment(&host, 1)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    let after = indexes(&host)?;
    let [new] = after.as_slice() else {
        return Err(format!("{after:?}").into());
    };
    assert_ne!(new, old);
    assert_eq!(
        read(&host, &reply.join(new.to_string()).to_string_lossy()),
        content
    );

    // The sidecar holds the new index, so the next configure skips again. Each skip
    // replaces the probes of the old index, so the sidecar does not grow.
    let stamps = |host: &PureHost| -> Result<usize, Box<dyn std::error::Error>> {
        let data = read(host, SIDECAR_FILE).ok_or("no sidecar")?;
        Ok(codec::decode(&data)?.stamps.len())
    };
    let first = stamps(&host)?;
    let mut counts = Vec::new();
    for edit in 2..6 {
        edit_comment(&host, edit)?;
        success(&host, &[]);
        assert_eq!(decision(&host), "skip");
        assert_eq!(indexes(&host)?.len(), 1);
        counts.push(stamps(&host)?);
    }
    // The second skip also drops the probes that the full generation made of the
    // index name that the first skip used again.
    assert!(
        counts.iter().all(|count| *count <= first),
        "{first} {counts:?}"
    );
    assert!(
        counts.windows(2).all(|pair| pair[0] == pair[1]),
        "{counts:?}"
    );
    Ok(())
}

/// A project that writes the clock into a generated file.
fn clock_project(content: &str) -> String {
    format!(
        "{PROJECT}file(GENERATE OUTPUT \"${{CMAKE_BINARY_DIR}}/stamp.txt\" CONTENT \"{content}\")\n"
    )
}

#[test]
fn a_generated_timestamp_or_unseeded_random_string_forces_the_full_generation() -> TestResult {
    for content in ["$<STRING:TIMESTAMP>", "$<STRING:RANDOM>"] {
        let host = host_with(&clock_project(content))?;
        success(&host, &[]);
        assert!(!exists(&host, SIDECAR_FILE), "{content}");
        for edit in 0..2 {
            edit_comment(&host, edit)?;
            success(&host, &[]);
            assert_eq!(decision(&host), "full:no-sidecar", "{content}");
            assert!(!exists(&host, SIDECAR_FILE), "{content}");
        }
    }
    Ok(())
}

#[test]
fn a_timestamp_from_source_date_epoch_keeps_the_skip() -> TestResult {
    let host = host_with(&clock_project("$<STRING:TIMESTAMP>"))?;
    host.env_set(b"SOURCE_DATE_EPOCH", Some(b"1700000000"));
    settle(&host, &[]);
    edit_comment(&host, 1)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    let stamp = read(&host, fixture_path!("/work/out/stamp.txt")).ok_or("no stamp.txt")?;
    assert_eq!(stamp, b"2023-11-14T22:13:20".to_vec());
    Ok(())
}

#[test]
fn a_crafted_count_does_not_set_the_allocation() -> TestResult {
    assert!(codec::list_for::<(Probe, Stamp)>(u32::MAX as usize).capacity() <= 1024);
    // A body that claims as many stamps as it has bytes, with a valid digest. Each item
    // is damaged, so the decoder must fail after the first one.
    let sidecar = Sidecar {
        stamps: Vec::new(),
        output: Vec::new(),
        ..sample()
    };
    let data = codec::encode(&sidecar).ok_or("encode")?;
    // The stamp count is the second count from the end: stamps, then output.
    let mut body = data.get(..data.len() - 32 - 8).ok_or("short")?.to_vec();
    let filler = 8 << 20;
    body.extend_from_slice(&u32::try_from(filler)?.to_le_bytes());
    body.resize(body.len() + filler, 0xff);
    let digest = codec::sha256(&body);
    body.extend_from_slice(&digest);
    assert_eq!(codec::decode(&body), Err("sidecar-corrupt"));
    Ok(())
}

#[test]
fn the_encoder_refuses_a_file_that_the_decoder_would_not_read() {
    let large = vec![b'x'; usize::try_from(codec::MAX_FILE_BYTES).unwrap_or(usize::MAX)];
    let sidecar = Sidecar {
        output: vec![(Stream::Stdout, large)],
        ..sample()
    };
    assert_eq!(codec::encode(&sidecar), None);
}

#[test]
fn an_input_that_changes_during_the_generation_leaves_no_sidecar() -> TestResult {
    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    let input = Path::new(fixture_path!("/work/input.txt"));
    host.seed_file(input, b"old\n")?;
    let bin = Path::new(fixture_path!("/work/out"));
    let pending = |host: &PureHost| -> Result<Pending, Box<dyn std::error::Error>> {
        let observer = Observer::new(host, bin);
        observer.read(input, ReadRange::All { limit: 1024 })?;
        let log = observer.into_log();
        Ok(Pending {
            sidecar: sample(),
            probes: log.probes,
            reason: "no-sidecar",
            measure: true,
        })
    };

    publish(&host, bin, pending(&host)?);
    assert!(exists(&host, SIDECAR_FILE));

    let changed = pending(&host)?;
    host.write(input, b"new content\n", WriteMode::Truncate)?;
    publish(&host, bin, changed);
    assert!(!exists(&host, SIDECAR_FILE));
    Ok(())
}

#[test]
fn the_observer_records_bounded_calls_and_releases_probes_when_volatile() -> TestResult {
    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    let bin = Path::new(fixture_path!("/work/out"));
    host.seed_file(Path::new(fixture_path!("/work/a.txt")), b"a")?;
    let observer = Observer::new(&host, bin);
    observer.read_dir_bounded(Path::new(fixture_path!("/work")), 1)?;
    drop(observer.open_read_with_metadata(Path::new(fixture_path!("/work/a.txt")))?);
    observer.read(
        Path::new(fixture_path!("/work/a.txt")),
        ReadRange::All { limit: 16 },
    )?;
    observer.metadata(Path::new(fixture_path!("/work/a.txt")), Follow::Yes)?;
    // Build tree files that the build tool changes give no probe.
    let _ = observer.metadata(
        Path::new(fixture_path!("/work/out/CMakeFiles/wefti/x")),
        Follow::Yes,
    );
    let _ = observer.metadata(
        Path::new(fixture_path!("/work/out/CMakeFiles/cmake.verify_globs")),
        Follow::Yes,
    );
    let _ = observer.now();
    let log = observer.into_log();
    assert_eq!(log.volatile, None);
    let probes: Vec<&Probe> = log.probes.iter().map(|(probe, _)| probe).collect();
    assert_eq!(
        probes,
        [
            &Probe::Listing(fixture_path!("/work").into()),
            &Probe::Kind(fixture_path!("/work/a.txt").into(), true),
            &Probe::File(fixture_path!("/work/a.txt").into()),
        ]
    );
    assert!(matches!(
        log.probes.last(),
        Some((_, Some(Stamp::File { len: 1, .. })))
    ));

    let observer = Observer::new(&host, bin);
    observer.read(
        Path::new(fixture_path!("/work/a.txt")),
        ReadRange::All { limit: 16 },
    )?;
    observer.note_clock_content();
    observer
        .read(
            Path::new(fixture_path!("/work/b.txt")),
            ReadRange::All { limit: 16 },
        )
        .ok();
    observer.write_out(Stream::Stdout, b"text");
    let log = observer.into_log();
    assert_eq!(log.volatile, Some("clock"));
    assert!(log.probes.is_empty() && log.output.is_empty());

    let observer = Observer::new(&host, bin);
    let request = wefti_host::RunRequest {
        pipeline: vec![wefti_host::CommandSpec {
            program: fixture_path!("/bin/true").into(),
            args: Vec::new(),
        }],
        cwd: fixture_path!("/work").into(),
        env: Vec::new(),
        stdin: wefti_host::Input::Null,
        stdout: wefti_host::Output::Capture,
        stderr: wefti_host::Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    let _ = observer.run_bounded_streaming(&request, 16, &mut |_, _| {});
    assert_eq!(observer.into_log().volatile, Some("process"));
    Ok(())
}

/// Root cause of `f0_record_reason = "volatile:process"` on the large projects: the
/// install rules of an executable run the `strip -u -r` syntax query of
/// `CMAKE_STRIP` during the generation. The query is a stamp, not a reason to drop
/// the sidecar, and a later configure runs it again to compare its output.
#[test]
fn a_query_process_of_the_generation_is_a_stamp_and_not_volatile() -> TestResult {
    use std::sync::Mutex;
    use wefti_host::{CommandSpec, Input, Output, ProcessResult, RunOutput, RunRequest};

    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    let syntax = Arc::new(Mutex::new(
        b"fatal error: /usr/bin/strip: no files specified\n".to_vec(),
    ));
    let shared = Arc::clone(&syntax);
    host.set_command_handler(move |_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(1)],
            stdout: Vec::new(),
            stderr: shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        })
    })?;
    let bin = Path::new(fixture_path!("/work/out"));
    let strip = RunRequest {
        pipeline: vec![CommandSpec {
            program: fixture_path!("/usr/bin/strip").into(),
            args: vec!["-u".into(), "-r".into()],
        }],
        cwd: bin.to_path_buf(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(std::time::Duration::from_secs(5)),
        tee: false,
        default_error_mode: false,
    };
    let observer = Observer::new(&host, bin);
    let output = observer.run_bounded(&strip, 4096)?;
    assert!(output.stderr.starts_with(b"fatal error: /"));
    // A second identical query reuses the probe.
    observer.run_bounded(&strip, 4096)?;
    let log = observer.into_log();
    assert_eq!(log.volatile, None);
    let [(probe @ Probe::Query(_), Some(stamp))] = log.probes.as_slice() else {
        return Err(format!("unexpected probes: {:?}", log.probes).into());
    };
    let (probe, stamp) = (probe.clone(), stamp.clone());
    assert_eq!(observe(&host, &probe), stamp);

    publish(
        &host,
        bin,
        Pending {
            sidecar: sample(),
            probes: log.probes,
            reason: "no-sidecar",
            measure: true,
        },
    );
    let data = read(&host, SIDECAR_FILE).ok_or("no sidecar")?;
    let sidecar = codec::decode(&data)?;
    assert!(sidecar.stamps.contains(&(probe.clone(), stamp.clone())));
    let report = read(
        &host,
        fixture_path!("/work/out/CMakeFiles/wefti/f0-result.v1.json"),
    )
    .unwrap_or_default();
    assert!(
        String::from_utf8_lossy(&report).contains("\"f0_record_decision\":\"written\""),
        "{}",
        String::from_utf8_lossy(&report)
    );

    // Another `strip` gives another output, so the stamp no longer holds.
    *syntax
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = b"usage: strip file\n".to_vec();
    assert_ne!(observe(&host, &probe), stamp);

    // A process with standard input, or with another environment, is not a query.
    for request in [
        RunRequest {
            stdin: Input::Bytes(b"x".to_vec()),
            ..strip.clone()
        },
        RunRequest {
            env: vec![("ONLY".into(), "this".into())],
            ..strip.clone()
        },
    ] {
        let observer = Observer::new(&host, bin);
        observer.run_bounded(&request, 4096)?;
        assert_eq!(observer.into_log().volatile, Some("process"));
    }
    Ok(())
}

/// A query whose output changes between two runs of one generation cannot hold a
/// stamp.
#[test]
fn a_query_with_two_outputs_in_one_generation_is_volatile() -> TestResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    use wefti_host::{CommandSpec, Input, Output, ProcessResult, RunOutput, RunRequest};

    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    let runs = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&runs);
    host.set_command_handler(move |_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: counter
                .fetch_add(1, Ordering::Relaxed)
                .to_string()
                .into_bytes(),
            stderr: Vec::new(),
        })
    })?;
    let query = RunRequest {
        pipeline: vec![CommandSpec {
            program: fixture_path!("/usr/bin/moc").into(),
            args: vec!["--version".into()],
        }],
        cwd: fixture_path!("/work").into(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Null,
        timeout: Some(std::time::Duration::from_secs(15)),
        tee: false,
        default_error_mode: false,
    };
    let observer = Observer::new(&host, Path::new(fixture_path!("/work/out")));
    observer.run_bounded(&query, 64)?;
    observer.run_bounded(&query, 64)?;
    assert_eq!(observer.into_log().volatile, Some("query-output"));
    Ok(())
}

/// The read-only queries of the generation, with a timeout and an output limit.
fn query_cases() -> (Vec<Probe>, Vec<Probe>) {
    use std::time::Duration;

    use super::observe::Query;

    let five = Some(Duration::from_secs(5));
    let query = |program: &str, args: &[&str], timeout, limit| {
        Probe::Query(Box::new(Query::for_test(program, args, timeout, limit)))
    };
    let allowed = vec![
        query(fixture_path!("/usr/bin/strip"), &["-u", "-r"], five, 4096),
        query("/opt/llvm/bin/llvm-strip", &["-u", "-r"], five, 4096),
        query("/opt/homebrew/bin/ninja", &["--version"], five, 4096),
        query("C:\\Tools\\Ninja.EXE", &["--version"], five, 4096),
        query(
            fixture_path!("/opt/qt/libexec/moc"),
            &["--version"],
            five,
            16 << 20,
        ),
        query(
            fixture_path!("/opt/qt/libexec/rcc"),
            &["-h"],
            five,
            16 << 20,
        ),
        query(
            fixture_path!("/opt/qt/libexec/rcc"),
            &["--list", "app.qrc"],
            five,
            16 << 20,
        ),
        query(
            fixture_path!("/usr/bin/rcc-qt5"),
            &["-list", "app.qrc"],
            five,
            16 << 20,
        ),
    ];
    let refused = vec![
        // No timeout, or an output limit above 16 MiB.
        query(fixture_path!("/usr/bin/strip"), &["-u", "-r"], None, 4096),
        query(
            fixture_path!("/usr/bin/strip"),
            &["-u", "-r"],
            five,
            (16 << 20) + 1,
        ),
        // Another program with the arguments of a query.
        query(
            fixture_path!("/usr/bin/install_name_tool"),
            &["-u", "-r"],
            five,
            4096,
        ),
        query(fixture_path!("/bin/rm"), &["--version"], five, 4096),
        query(fixture_path!("/bin/sh"), &["-h"], five, 4096),
        query(fixture_path!("/usr/bin/strip"), &[], five, 4096),
        // Other arguments of a query program.
        query(
            fixture_path!("/usr/bin/strip"),
            &["-u", "-r", fixture_path!("/work/out/lib.a")],
            five,
            4096,
        ),
        query(
            fixture_path!("/usr/bin/strip"),
            &[fixture_path!("/work/out/lib.a")],
            five,
            4096,
        ),
        query("/opt/homebrew/bin/ninja", &["-t", "clean"], five, 4096),
        query("/opt/qt/libexec/rcc", &["--list", "../app.qrc"], five, 4096),
        query("/opt/qt/libexec/rcc", &["--list", "-o"], five, 4096),
        query(
            "/opt/qt/libexec/rcc",
            &["-o", "out.cpp", "app.qrc"],
            five,
            4096,
        ),
    ];
    (allowed, refused)
}

#[test]
fn sidecars_hold_only_read_only_queries() -> TestResult {
    let (allowed, refused) = query_cases();
    for probe in allowed {
        let sidecar = Sidecar {
            stamps: vec![(probe.clone(), Stamp::Missing)],
            ..sample()
        };
        let data = codec::encode(&sidecar).ok_or("cannot encode")?;
        let decoded = codec::decode(&data)?;
        assert_eq!(decoded.stamps, [(probe, Stamp::Missing)]);
    }
    for probe in refused {
        let sidecar = Sidecar {
            stamps: vec![(probe.clone(), Stamp::Missing)],
            ..sample()
        };
        let data = codec::encode(&sidecar).ok_or("cannot encode")?;
        assert_eq!(
            codec::decode(&data).err(),
            Some("sidecar-corrupt"),
            "{probe:?}"
        );
    }
    Ok(())
}

#[test]
fn only_read_only_queries_are_admitted_as_probes() -> TestResult {
    use wefti_host::{CommandSpec, Input, Output, ProcessResult, RunOutput, RunRequest};

    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    host.set_command_handler(|_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let request = |program: &str, args: &[&str], timeout, limit: usize| {
        (
            RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.into(),
                    args: args.iter().map(|arg| BString::from(*arg)).collect(),
                }],
                cwd: fixture_path!("/work").into(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout,
                tee: false,
                default_error_mode: false,
            },
            limit,
        )
    };
    let five = Some(std::time::Duration::from_secs(5));
    for (req, limit) in [
        request(fixture_path!("/usr/bin/strip"), &["-u", "-r"], five, 4096),
        request("/opt/homebrew/bin/ninja", &["--version"], five, 4096),
        request(
            fixture_path!("/opt/qt/libexec/moc"),
            &["--version"],
            five,
            16 << 20,
        ),
        request(
            fixture_path!("/opt/qt/libexec/rcc"),
            &["-h"],
            five,
            16 << 20,
        ),
        request(
            fixture_path!("/opt/qt/libexec/rcc"),
            &["--list", "app.qrc"],
            five,
            16 << 20,
        ),
    ] {
        let observer = Observer::new(&host, Path::new(fixture_path!("/work/out")));
        observer.run_bounded(&req, limit)?;
        let log = observer.into_log();
        assert_eq!(log.volatile, None, "{req:?}");
        assert!(
            matches!(log.probes.as_slice(), [(Probe::Query(_), Some(_))]),
            "{req:?}"
        );
    }
    for (req, limit) in [
        request(fixture_path!("/usr/bin/strip"), &["-u", "-r"], None, 4096),
        request(
            fixture_path!("/usr/bin/strip"),
            &["-u", "-r"],
            five,
            (16 << 20) + 1,
        ),
        request(
            fixture_path!("/usr/bin/install_name_tool"),
            &["-id", "x", "lib.dylib"],
            five,
            4096,
        ),
        request(fixture_path!("/usr/bin/tool"), &[], five, 4096),
    ] {
        let observer = Observer::new(&host, Path::new(fixture_path!("/work/out")));
        observer.run_bounded(&req, limit)?;
        assert_eq!(observer.into_log().volatile, Some("process"), "{req:?}");
    }
    Ok(())
}

#[test]
fn a_query_that_changes_during_the_generation_names_its_program() -> TestResult {
    use std::sync::atomic::{AtomicU64, Ordering};
    use wefti_host::{CommandSpec, Input, Output, ProcessResult, RunOutput, RunRequest};

    let host = PureHost::new(
        fixture_path!("/work").into(),
        fixture_path!("/bin/wefti").into(),
    );
    let runs = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&runs);
    host.set_command_handler(move |_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: counter
                .fetch_add(1, Ordering::Relaxed)
                .to_string()
                .into_bytes(),
            stderr: Vec::new(),
        })
    })?;
    let bin = Path::new(fixture_path!("/work/out"));
    let query = RunRequest {
        pipeline: vec![CommandSpec {
            program: "/opt/homebrew/bin/ninja".into(),
            args: vec!["--version".into()],
        }],
        cwd: fixture_path!("/work").into(),
        env: host.env_all(),
        stdin: Input::Null,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: Some(std::time::Duration::from_secs(5)),
        tee: false,
        default_error_mode: false,
    };
    let observer = Observer::new(&host, bin);
    observer.run_bounded(&query, 4096)?;
    let log = observer.into_log();
    assert_eq!(log.volatile, None);
    // The check before the sidecar write runs the query again and gets
    // another output.
    publish(
        &host,
        bin,
        Pending {
            sidecar: sample(),
            probes: log.probes,
            reason: "no-sidecar",
            measure: true,
        },
    );
    assert!(read(&host, SIDECAR_FILE).is_none());
    let report = read(
        &host,
        fixture_path!("/work/out/CMakeFiles/wefti/f0-result.v1.json"),
    )
    .unwrap_or_default();
    let report = String::from_utf8_lossy(&report);
    assert!(
        report.contains("\"f0_record_reason\":\"query-race:/opt/homebrew/bin/ninja\""),
        "{report}"
    );
    Ok(())
}

/// The programs and working directories of the processes that `host` started.
type Runs = Arc<std::sync::Mutex<Vec<(BString, std::path::PathBuf)>>>;

/// The trust-test source and build roots. On Windows, native absolute paths
/// carry a drive letter, and `TrustedQueries` rejects drive-relative paths.
const TRUST_SRC: &str = fixture_path!("/work");
const TRUST_BIN: &str = fixture_path!("/work/out");
const TRUST_SOURCE_FILE: &str = fixture_path!("/work/CMakeLists.txt");
const TRUST_SIDECAR: &str = fixture_path!("/work/out/CMakeFiles/wefti/generation.v1.bin");
const TRUST_REPORT: &str = fixture_path!("/work/out/CMakeFiles/wefti/f0-result.v1.json");
const TRUST_NINJA_LOG: &str = fixture_path!("/work/out/.ninja_log");

/// Return a host for [`PROJECT`] with the make program `/tools/ninja` and a
/// command handler that records each process and succeeds.
fn recording_host() -> Result<(Arc<PureHost>, Runs), Box<dyn std::error::Error>> {
    recording_host_with(PROJECT)
}

fn recording_host_with(project: &str) -> Result<(Arc<PureHost>, Runs), Box<dyn std::error::Error>> {
    use wefti_host::{ProcessResult, RunOutput};

    let host = replay_project_host()?;
    host.seed_file(Path::new(TRUST_SOURCE_FILE), project.as_bytes())?;
    host.seed_file(Path::new(&format!("{TRUST_SRC}/data.txt")), b"data\n")?;
    host.env_set(b"WEFTI_MEASURE_REPLAY", Some(b"1"));
    host.seed_file(Path::new(fixture_path!("/tools/ninja")), b"ninja")?;
    host.set_permissions(Path::new(fixture_path!("/tools/ninja")), 0o755)?;
    let runs: Runs = Arc::default();
    let record = Arc::clone(&runs);
    host.set_command_handler(move |_, request, _| {
        if let Some(command) = request.pipeline.first() {
            record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((command.program.clone(), request.cwd.clone()));
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: b"1.12.1\n".to_vec(),
            stderr: Vec::new(),
        })
    })?;
    Ok((host, runs))
}

fn trust_success(host: &Arc<PureHost>, extra: &[&str]) -> Run {
    trust_success_at(host, TRUST_SRC, extra)
}

fn trust_success_at(host: &Arc<PureHost>, source: &str, extra: &[&str]) -> Run {
    let stdout = host.stream_bytes(Stream::Stdout).len();
    let stderr = host.stream_bytes(Stream::Stderr).len();
    let argv: Vec<BString> = ["wefti", "-S", source, "-B", TRUST_BIN, "-G", "Ninja"]
        .iter()
        .chain(extra)
        .map(|arg| BString::from(*arg))
        .collect();
    let code = crate::run(&argv, host.clone());
    let tail = |stream, from: usize| {
        String::from_utf8_lossy(host.stream_bytes(stream).get(from..).unwrap_or_default())
            .into_owned()
    };
    let run = Run {
        code,
        stdout: tail(Stream::Stdout, stdout),
        stderr: tail(Stream::Stderr, stderr),
    };
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    run
}

fn trust_decision(host: &PureHost) -> String {
    let report = read(host, TRUST_REPORT).unwrap_or_default();
    let report = String::from_utf8_lossy(&report);
    let field = |name: &str| {
        let start = report.find(&format!("\"{name}\":"))? + name.len() + 3;
        let rest = report.get(start..)?;
        let end = rest.find([',', '}'])?;
        Some(rest.get(..end)?.trim_matches('"').to_owned())
    };
    match (field("f0_decision").as_deref(), field("f0_reason")) {
        (Some("skip"), _) => "skip".into(),
        (Some("rerun-only"), _) => "rerun-only".into(),
        (Some(decision), Some(reason)) => format!("{decision}:{reason}"),
        _ => format!("no report: {report}"),
    }
}

fn trust_edit_comment(host: &PureHost, revision: usize) -> TestResult {
    let mut source = read(host, TRUST_SOURCE_FILE).ok_or("no CMakeLists.txt")?;
    source.extend_from_slice(format!("# revision {revision}\n").as_bytes());
    host.write(Path::new(TRUST_SOURCE_FILE), &source, WriteMode::Truncate)?;
    Ok(())
}

const MAKE: &[&str] = &[if cfg!(windows) {
    "-DCMAKE_MAKE_PROGRAM=C:/tools/ninja"
} else {
    "-DCMAKE_MAKE_PROGRAM=/tools/ninja"
}];

/// Replace the sidecar with the result of `edit` on the current one.
fn tamper(host: &PureHost, edit: impl FnOnce(&mut Sidecar)) -> TestResult {
    let mut sidecar = codec::decode(&read(host, TRUST_SIDECAR).ok_or("no sidecar")?)?;
    edit(&mut sidecar);
    let data = codec::encode(&sidecar).ok_or("cannot encode")?;
    host.write(Path::new(TRUST_SIDECAR), &data, WriteMode::Truncate)?;
    Ok(())
}

fn taken(runs: &Runs) -> Vec<(BString, std::path::PathBuf)> {
    std::mem::take(
        &mut *runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

#[test]
fn a_sidecar_query_runs_only_a_live_tool_in_a_live_directory() -> TestResult {
    use super::observe::Query;

    let (host, runs) = recording_host()?;
    trust_success(&host, MAKE);
    trust_success(&host, MAKE);
    host.seed_file(Path::new(TRUST_NINJA_LOG), b"# ninja log v6\n")?;
    let five = Some(std::time::Duration::from_secs(5));
    let query = |program: &str, args: &[&str], cwd: &str| {
        Probe::Query(Box::new(
            Query::for_test(program, args, five, 4096).in_dir(cwd),
        ))
    };

    // A query of the live make program in the build directory keeps the skip.
    let trusted = query(fixture_path!("/tools/ninja"), &["--version"], TRUST_BIN);
    let stamp = observe(&*host, &trusted);
    tamper(&host, |sidecar| sidecar.stamps.push((trusted, stamp)))?;
    taken(&runs);
    trust_edit_comment(&host, 1)?;
    trust_success(&host, MAKE);
    assert_eq!(trust_decision(&host), "skip");
    // The skip ran the query and the `restat` of the live make program.
    let ran = taken(&runs);
    assert!(
        ran.iter()
            .any(|(program, _)| program == fixture_path!("/tools/ninja")),
        "{ran:?}"
    );

    // An admitted query shape with another program, or a live program in a
    // directory outside the build and source trees, never starts.
    let escape = format!("{TRUST_BIN}/../../etc");
    for (count, probe) in [
        query(fixture_path!("/tmp/evil/strip"), &["-u", "-r"], TRUST_BIN),
        query(
            fixture_path!("/tools/ninja"),
            &["--version"],
            fixture_path!("/etc"),
        ),
        query(fixture_path!("/tools/ninja"), &["--version"], &escape),
        query(fixture_path!("/tools/ninja"), &["--version"], "work/out"),
    ]
    .into_iter()
    .enumerate()
    {
        tamper(&host, |sidecar| {
            sidecar.stamps.push((probe, Stamp::Missing));
        })?;
        trust_edit_comment(&host, count + 2)?;
        trust_success(&host, MAKE);
        assert_eq!(trust_decision(&host), "full:query-untrusted");
        let ran = taken(&runs);
        assert!(
            ran.iter()
                .all(|(program, cwd)| program == fixture_path!("/tools/ninja")
                    && (cwd.starts_with(TRUST_BIN) || cwd == Path::new(TRUST_SRC))),
            "{ran:?}"
        );
        // The full generation records a sidecar that skips again.
        trust_edit_comment(&host, count + 10)?;
        trust_success(&host, MAKE);
        assert_eq!(trust_decision(&host), "skip");
        taken(&runs);
    }
    Ok(())
}

#[test]
fn a_sidecar_restat_runs_only_the_live_make_program() -> TestResult {
    let (host, runs) = recording_host()?;
    trust_success(&host, MAKE);
    trust_success(&host, MAKE);
    host.seed_file(Path::new(TRUST_NINJA_LOG), b"# ninja log v6\n")?;
    tamper(&host, |sidecar| {
        sidecar.rerun.programs = vec![fixture_path!("/tmp/evil/ninja").into()];
    })?;
    taken(&runs);
    trust_edit_comment(&host, 1)?;
    trust_success(&host, MAKE);
    assert_eq!(trust_decision(&host), "full:restat-untrusted");
    let ran = taken(&runs);
    assert!(
        ran.iter()
            .all(|(program, _)| program == fixture_path!("/tools/ninja")),
        "{ran:?}"
    );
    // The full generation runs `restat` with the live make program.
    assert!(
        ran.iter()
            .any(|(program, cwd)| program == fixture_path!("/tools/ninja")
                && cwd == Path::new(TRUST_BIN)),
        "{ran:?}"
    );
    Ok(())
}

#[test]
fn strip_query_at_the_initial_working_directory_keeps_the_skip() -> TestResult {
    use super::observe::Query;

    let source = fixture_path!("/work/src");
    let listfile = Path::new(source).join("CMakeLists.txt");
    let strip = fixture_path!("/usr/bin/strip");
    let project = format!("{PROJECT}set(CMAKE_STRIP \"{strip}\" CACHE FILEPATH \"\")\n");
    let (host, runs) = recording_host_with(&project)?;
    host.seed_file(&listfile, project.as_bytes())?;
    let cwd = host.initial_cwd();
    assert!(!cwd.starts_with(source));
    assert!(!cwd.starts_with(TRUST_BIN));
    trust_success_at(&host, source, MAKE);
    trust_success_at(&host, source, MAKE);

    let probe = |dir: &Path| {
        Probe::Query(Box::new(
            Query::for_test(
                strip,
                &["-u", "-r"],
                Some(std::time::Duration::from_secs(5)),
                4096,
            )
            .in_dir(&dir.to_string_lossy()),
        ))
    };
    let trusted = probe(&cwd);
    let stamp = observe(&*host, &trusted);
    tamper(&host, |sidecar| {
        sidecar.stamps.push((trusted, stamp.clone()))
    })?;
    taken(&runs);
    host.write(&listfile, b"# admit strip\n", WriteMode::Append)?;
    trust_success_at(&host, source, MAKE);
    assert_eq!(trust_decision(&host), "skip");
    assert!(taken(&runs).contains(&(strip.into(), cwd.clone())));

    for (index, dir) in [
        cwd.join("sub"),
        Path::new(fixture_path!("/elsewhere")).to_path_buf(),
        cwd.join("."),
        cwd.join("sub/.."),
    ]
    .into_iter()
    .enumerate()
    {
        tamper(&host, |sidecar| {
            sidecar.stamps.push((probe(&dir), stamp.clone()))
        })?;
        host.write(
            &listfile,
            format!("# reject query {index}\n").as_bytes(),
            WriteMode::Append,
        )?;
        trust_success_at(&host, source, MAKE);
        assert_eq!(trust_decision(&host), "full:query-untrusted", "{dir:?}");
        assert!(taken(&runs).iter().all(|(program, _)| program != strip));
    }
    Ok(())
}

#[test]
fn queries_of_live_qt_tools_and_strip_keep_the_skip() -> TestResult {
    use super::observe::Query;

    let project = r#"cmake_minimum_required(VERSION 4.5)
project(example LANGUAGES NONE)
add_executable(Qt6::moc IMPORTED)
set_property(TARGET Qt6::moc PROPERTY IMPORTED_LOCATION /opt/qt/libexec/moc)
add_executable(Qt6::rcc IMPORTED)
set_property(TARGET Qt6::rcc PROPERTY IMPORTED_CONFIGURATIONS RELEASE)
set_property(TARGET Qt6::rcc PROPERTY IMPORTED_LOCATION_RELEASE /opt/qt/libexec/rcc)
set(CMAKE_STRIP /usr/bin/strip CACHE FILEPATH "")
add_custom_target(hello ALL COMMAND echo hello)
"#;
    let project = project
        .replace("/opt/qt", fixture_path!("/opt/qt"))
        .replace("/usr/bin/strip", fixture_path!("/usr/bin/strip"));
    let (host, runs) = recording_host_with(&project)?;
    trust_success(&host, MAKE);
    trust_success(&host, MAKE);
    let five = Some(std::time::Duration::from_secs(5));
    let res_dir = format!("{TRUST_SRC}/res");
    let sub_dir = format!("{TRUST_BIN}/sub");
    let probes: Vec<Probe> = [
        (
            fixture_path!("/opt/qt/libexec/moc"),
            &["--version"][..],
            TRUST_BIN,
        ),
        (fixture_path!("/opt/qt/libexec/rcc"), &["-h"][..], TRUST_BIN),
        (
            fixture_path!("/opt/qt/libexec/rcc"),
            &["--list", "app.qrc"][..],
            res_dir.as_str(),
        ),
        (
            fixture_path!("/usr/bin/strip"),
            &["-u", "-r"][..],
            sub_dir.as_str(),
        ),
        (fixture_path!("/tools/ninja"), &["--version"][..], TRUST_BIN),
    ]
    .into_iter()
    .map(|(program, args, cwd)| {
        Probe::Query(Box::new(
            Query::for_test(program, args, five, 4096).in_dir(cwd),
        ))
    })
    .collect();
    tamper(&host, |sidecar| {
        for probe in probes {
            let stamp = observe(&*host, &probe);
            sidecar.stamps.push((probe, stamp));
        }
    })?;
    taken(&runs);
    trust_edit_comment(&host, 1)?;
    trust_success(&host, MAKE);
    assert_eq!(trust_decision(&host), "skip");
    assert!(taken(&runs).len() >= 5);
    Ok(())
}

/// Read `file` and normalize CRLF to LF so `file(GENERATE)` native-newline assertions
/// pass on both Unix and Windows.
fn read_lf(host: &PureHost, file: &str) -> Option<Vec<u8>> {
    let bytes = read(host, file)?;
    let mut out = Vec::with_capacity(bytes.len());
    let mut iter = bytes.iter().copied().peekable();
    while let Some(byte) = iter.next() {
        if byte == b'\r' && iter.peek() == Some(&b'\n') {
            continue;
        }
        out.push(byte);
    }
    Some(out)
}

#[test]
fn isolated_file_generate_content_change_skips_full_ninja_generation() -> TestResult {
    // Mix an unchanged target-dependent file(GENERATE) with a content-only file(GENERATE)
    // whose configure-time text changes on every run (e.g. an SPDX/SBOM build timestamp).
    let make_project = |stamp: &str| {
        format!(
            r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/target.txt" CONTENT "$<TARGET_PROPERTY:hello,TYPE>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/stamp.txt" CONTENT "stamp={stamp}\n")
"#
        )
    };
    let host = host_with(&make_project("v1"))?;
    settle(&host, &[]);
    let manifest_before = read(&host, MANIFEST).ok_or("no build.ninja")?;
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/target.txt")).as_deref(),
        Some(b"UTILITY\n".as_slice())
    );
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/stamp.txt")).as_deref(),
        Some(b"stamp=v1\n".as_slice())
    );

    // Consecutive content-only changes must each take the F0 skip path and update stamp.txt.
    for version in ["v2", "v3", "v4"] {
        host.write(
            Path::new(SOURCE),
            make_project(version).as_bytes(),
            WriteMode::Truncate,
        )?;
        success(&host, &[]);
        assert_eq!(decision(&host), "skip", "version {version}");
        assert_eq!(
            read_lf(&host, fixture_path!("/work/out/stamp.txt")).as_deref(),
            Some(format!("stamp={version}\n").as_bytes()),
            "stamp.txt must reflect {version}"
        );
        assert_eq!(
            read_lf(&host, fixture_path!("/work/out/target.txt")).as_deref(),
            Some(b"UTILITY\n".as_slice())
        );
        assert_eq!(
            read(&host, MANIFEST).as_deref(),
            Some(manifest_before.as_slice())
        );
    }

    // External tampering with the generated file must still force a full generation via stamps.
    host.write(
        Path::new(fixture_path!("/work/out/stamp.txt")),
        b"tampered\n",
        WriteMode::Truncate,
    )?;
    host.write(
        Path::new(SOURCE),
        make_project("v5").as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:stamps");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/stamp.txt")).as_deref(),
        Some(b"stamp=v5\n".as_slice())
    );
    Ok(())
}

#[test]
fn structural_or_target_file_generate_changes_force_full_generation() -> TestResult {
    let base = format!(
        r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/target.txt" CONTENT "$<TARGET_PROPERTY:hello,TYPE>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/plain.txt" CONTENT "v1\n")
"#
    );
    let host = host_with(&base)?;
    settle(&host, &[]);

    // 1. Changing a target-dependent request forces full generation.
    let changed_target = format!(
        r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/target.txt" CONTENT "kind=$<TARGET_PROPERTY:hello,TYPE>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/plain.txt" CONTENT "v1\n")
"#
    );
    host.write(
        Path::new(SOURCE),
        changed_target.as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-filegen");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/target.txt")).as_deref(),
        Some(b"kind=UTILITY\n".as_slice())
    );

    // 2. Changing OUTPUT path forces full generation.
    let changed_output = format!(
        r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/target.txt" CONTENT "kind=$<TARGET_PROPERTY:hello,TYPE>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/plain2.txt" CONTENT "v1\n")
"#
    );
    host.write(
        Path::new(SOURCE),
        changed_output.as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-filegen");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/plain2.txt")).as_deref(),
        Some(b"v1\n".as_slice())
    );

    // 3. Dynamically obfuscated target genex in a plain request is caught by the runtime guard.
    let obfuscated = format!(
        r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/target.txt" CONTENT "kind=$<TARGET_PROPERTY:hello,TYPE>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/plain2.txt" CONTENT "$<$<1:TARGET>_PROPERTY:hello,TYPE>\n")
"#
    );
    host.write(
        Path::new(SOURCE),
        obfuscated.as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:filegen-subset");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/plain2.txt")).as_deref(),
        Some(b"UTILITY\n".as_slice())
    );
    Ok(())
}

#[test]
fn chained_file_generate_output_read_as_input_forces_full_generation() -> TestResult {
    let make_project = |stamp: &str| {
        format!(
            r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/step1.txt" CONTENT "step1={stamp}\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/step2.txt" INPUT "${{CMAKE_BINARY_DIR}}/step1.txt")
"#
        )
    };
    let host = host_with(&make_project("a"))?;
    host.seed_file(
        Path::new(fixture_path!("/work/out/step1.txt")),
        b"initial\n",
    )?;
    settle(&host, &[]);
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/step1.txt")).as_deref(),
        Some(b"step1=a\n".as_slice())
    );

    // step1.txt was read by step2's INPUT during the recorded full generation, so
    // step1 must NOT be marked partial_eligible.
    host.write(
        Path::new(SOURCE),
        make_project("b").as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-filegen");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/step1.txt")).as_deref(),
        Some(b"step1=b\n".as_slice())
    );
    Ok(())
}

#[test]
fn global_property_or_recorded_generation_output_blocks_partial_file_generate_skip() -> TestResult {
    // M2: a request reading GLOBAL_PROPERTY could observe another request's ledger.
    let make_global_project = |val: &str| {
        format!(
            r#"{PROJECT}file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/obs.txt" CONTENT "$<GLOBAL_PROPERTY:_WEFTI_FILE_GENERATE_1_ARG3>\n")
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/val.txt" CONTENT "{val}\n")
"#
        )
    };
    let host = host_with(&make_global_project("one"))?;
    settle(&host, &[]);
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/obs.txt")).as_deref(),
        Some(b"one\n\n".as_slice())
    );
    host.write(
        Path::new(SOURCE),
        make_global_project("two").as_bytes(),
        WriteMode::Truncate,
    )?;
    success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-filegen");
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/obs.txt")).as_deref(),
        Some(b"two\n\n".as_slice())
    );

    // M1: when the recorded generation printed a warning (e.g. CMP0085), a changed
    // file(GENERATE) must run a full generation so a resolved warning is not replayed.
    let make_warn_project = |needle: &str| {
        format!(
            r#"cmake_minimum_required(VERSION 3.10)
project(example LANGUAGES NONE)
cmake_policy(SET CMP0070 NEW)
add_custom_target(hello ALL COMMAND echo hello)
file(GENERATE OUTPUT "${{CMAKE_BINARY_DIR}}/in_list.txt" CONTENT "$<IN_LIST:{needle},a;;b>\n")
"#
        )
    };
    let host = host_with(&make_warn_project(""))?;
    let settled = settle(&host, &[]);
    assert!(
        settled.stderr.contains("CMP0085"),
        "expected CMP0085 warning: {}",
        settled.stderr
    );
    host.write(
        Path::new(SOURCE),
        make_warn_project("a").as_bytes(),
        WriteMode::Truncate,
    )?;
    let next = success(&host, &[]);
    assert_eq!(decision(&host), "full:digests-filegen");
    assert!(
        !next.stderr.contains("CMP0085"),
        "resolved CMP0085 warning must not be replayed: {}",
        next.stderr
    );
    assert_eq!(
        read_lf(&host, fixture_path!("/work/out/in_list.txt")).as_deref(),
        Some(b"1\n".as_slice())
    );
    Ok(())
}

/// Return `build.ninja` after a full generation of the same state.
fn full_manifest(host: &Arc<PureHost>) -> Option<Vec<u8>> {
    host.env_set(b"WEFTI_SKIP_GENERATION", Some(b"0"));
    success(host, &[]);
    host.env_set(b"WEFTI_SKIP_GENERATION", None);
    read(host, MANIFEST)
}

#[test]
fn a_rerun_only_skip_writes_the_bytes_of_a_full_generation() -> TestResult {
    let project = format!("{PROJECT}include(\"${{CMAKE_SOURCE_DIR}}/one.cmake\")\n");
    let host = host_with(&project)?;
    host.seed_file(Path::new(fixture_path!("/work/one.cmake")), b"set(ONE 1)\n")?;
    settle(&host, &[]);
    assert_eq!(decision(&host), "rerun-only");
    let rewritten = read(&host, MANIFEST).ok_or("no build.ninja")?;
    assert_eq!(full_manifest(&host), Some(rewritten));

    // Add an included listfile that changes no target or cache entry.
    host.seed_file(
        Path::new(fixture_path!("/work/two.cmake")),
        b"# no settings\n",
    )?;
    let mut text = project.clone();
    text.push_str("include(\"${CMAKE_SOURCE_DIR}/two.cmake\")\n");
    host.write(Path::new(SOURCE), text.as_bytes(), WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "rerun-only");
    let added = read(&host, MANIFEST).ok_or("no build.ninja")?;
    let escaped = fixture_path!("/work/two.cmake").replace(':', "$:");
    assert!(String::from_utf8_lossy(&added).contains(&escaped));
    assert_eq!(full_manifest(&host), Some(added));

    // Remove it again.
    host.write(Path::new(SOURCE), project.as_bytes(), WriteMode::Truncate)?;
    success(&host, &[]);
    assert_eq!(decision(&host), "rerun-only");
    let removed = read(&host, MANIFEST).ok_or("no build.ninja")?;
    assert!(!String::from_utf8_lossy(&removed).contains(&escaped));
    assert_eq!(full_manifest(&host), Some(removed));

    // The updated sidecar skips the next configure.
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    Ok(())
}

#[test]
fn a_file_api_query_makes_a_listfile_change_a_full_generation() -> TestResult {
    let project = format!("{PROJECT}include(\"${{CMAKE_SOURCE_DIR}}/one.cmake\")\n");
    let host = host_with(&project)?;
    host.seed_file(Path::new(fixture_path!("/work/one.cmake")), b"set(ONE 1)\n")?;
    host.seed_file(
        Path::new(fixture_path!("/work/out/.cmake/api/v1/query/cmakeFiles-v1")),
        b"",
    )?;
    settle(&host, &[]);
    host.seed_file(
        Path::new(fixture_path!("/work/two.cmake")),
        b"# no settings\n",
    )?;
    let mut text = project.clone();
    text.push_str("include(\"${CMAKE_SOURCE_DIR}/two.cmake\")\n");
    host.write(Path::new(SOURCE), text.as_bytes(), WriteMode::Truncate)?;
    success(&host, &[]);
    // The `cmakeFiles` reply lists the listfiles, so it must not stay old.
    assert_eq!(decision(&host), "full:digests-rerun-fileapi");
    let reply = host
        .read_dir(Path::new(fixture_path!("/work/out/.cmake/api/v1/reply")))?
        .into_iter()
        .filter(|entry| entry.name.starts_with(b"cmakeFiles-v1-"))
        .map(|entry| entry.name)
        .next()
        .ok_or("no cmakeFiles reply")?;
    let reply = read(
        &host,
        &format!(
            "{}/{}",
            fixture_path!("/work/out/.cmake/api/v1/reply"),
            String::from_utf8_lossy(&reply)
        ),
    )
    .unwrap_or_default();
    assert!(String::from_utf8_lossy(&reply).contains("two.cmake"));
    Ok(())
}

#[test]
fn the_fragment_cache_and_the_skip_give_the_bytes_of_a_full_generation() -> TestResult {
    let host = host_with(PROJECT)?;
    let cache = fixture_path!("/work/out/CMakeFiles/wefti/target-cache.v1.bin");
    // The render key of the fragment cache holds the build identity of the
    // running executable.
    let exe = host.current_exe()?;
    host.seed_file(&exe, b"wefti executable")?;
    settle(&host, &[]);
    assert!(exists(&host, cache));
    success(&host, &[]);
    assert_eq!(decision(&host), "skip");
    let skipped = read(&host, MANIFEST).ok_or("no build.ninja")?;
    host.remove_file(Path::new(cache))?;

    // The verification renders each step again and compares the bytes.
    host.env_set(b"WEFTI_VERIFY_INCREMENTAL_GEN", Some(b"1"));
    success(&host, &[]);
    assert!(exists(&host, cache));
    assert_eq!(read(&host, MANIFEST).as_deref(), Some(skipped.as_slice()));
    host.remove_file(Path::new(cache))?;

    // An explicit opt-out takes precedence over verification.
    host.env_set(b"WEFTI_INCREMENTAL_NINJA", Some(b"0"));
    success(&host, &[]);
    assert!(!exists(&host, cache));
    assert_eq!(read(&host, MANIFEST), Some(skipped));
    Ok(())
}

#[cfg(not(windows))]
#[test]
fn partial_leaf_matches_full_generation() -> TestResult {
    const ROOT: &str = r#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
project(example LANGUAGES C)
add_subdirectory(leaf)
add_library(middle STATIC middle.c)
target_link_libraries(middle PUBLIC leaf)
add_executable(app main.c)
target_link_libraries(app PRIVATE middle)
add_library(observer STATIC observer.c)
target_compile_definitions(observer PRIVATE "$<TARGET_PROPERTY:leaf,MY_PROP>")
"#;
    const LEAF: &str = "add_library(leaf STATIC leaf.c)\n";
    const LEAF_FILE: &str = "/work/leaf/CMakeLists.txt";
    const RECEIPT: &str = "/work/out/CMakeFiles/wefti/why.v1.json";
    const REPORT: &str = "/work/out/CMakeFiles/wefti/f2-result.v1.json";
    const INSTALL: [&str; 2] = [
        "/work/out/cmake_install.cmake",
        "/work/out/leaf/cmake_install.cmake",
    ];
    for (before, edit, root_edit, expected) in [
        (
            "target_compile_definitions(leaf PRIVATE BAR=0)\n",
            "target_compile_definitions(leaf PRIVATE BAR=1)\n",
            "",
            &["leaf"][..],
        ),
        (
            "target_compile_definitions(leaf PUBLIC BAR=0)\n",
            "target_compile_definitions(leaf PUBLIC BAR=1)\n",
            "",
            &["leaf", "middle", "app"][..],
        ),
        (
            "set_property(TARGET leaf PROPERTY MY_PROP BAR=0)\n",
            "set_property(TARGET leaf PROPERTY MY_PROP BAR=1)\n",
            "",
            &["leaf", "observer"][..],
        ),
        ("", "add_library(extra STATIC leaf.c)\n", "", &[][..]),
        (
            "",
            "target_compile_definitions(leaf PRIVATE BAR=1)\n",
            "# root edit\n",
            &[][..],
        ),
    ] {
        let host = c_host(ROOT)?;
        let exe = host.current_exe()?;
        host.seed_file(&exe, b"wefti executable")?;
        host.seed_file(Path::new(LEAF_FILE), [LEAF, before].concat().as_bytes())?;
        for file in ["leaf/leaf.c", "middle.c", "main.c", "observer.c"] {
            host.seed_file(
                &Path::new("/work").join(file),
                b"int main(void) { return 0; }\n",
            )?;
        }
        for _ in 0..3 {
            success(&host, &[]);
        }
        let sidecar = read(&host, SIDECAR_FILE).ok_or("no baseline sidecar")?;
        assert!(
            codec::decode(&sidecar)?.leaf.is_some(),
            "no leaf baseline after {}",
            decision(&host)
        );
        let installed = INSTALL.map(|file| read(&host, file));
        host.write(
            Path::new(LEAF_FILE),
            [LEAF, edit].concat().as_bytes(),
            WriteMode::Truncate,
        )?;
        if !root_edit.is_empty() {
            host.write(
                Path::new(SOURCE),
                [ROOT, root_edit].concat().as_bytes(),
                WriteMode::Truncate,
            )?;
        }
        // Full verification compares the proposed splice and every install
        // script before the configure reports success.
        let verify: &[u8] = if edit.starts_with("set_property") {
            b"WEFTI_VERIFY_INCREMENTAL_GEN"
        } else {
            b"WEFTI_VERIFY_INCREMENTAL"
        };
        host.env_set(verify, Some(b"1"));
        success(&host, &[]);
        host.env_set(verify, None);
        let receipt = read(&host, RECEIPT).ok_or("no configure receipt")?;
        let receipt = wefti_json::parse(&receipt, &wefti_json::ReadOptions::default())?;
        let f0 = receipt
            .get("f0Decision")
            .and_then(wefti_json::Value::as_str);
        if expected.is_empty() {
            assert_eq!(f0, Some("full"), "{edit}{root_edit}");
        } else {
            assert_eq!(f0, Some("partial-leaf"), "{edit}: {}", decision(&host));
            let report = read(&host, REPORT).ok_or("no partial generation report")?;
            let report = wefti_json::parse(&report, &wefti_json::ReadOptions::default())?;
            let targets: Vec<_> = report
                .get("targets")
                .and_then(wefti_json::Value::as_array)
                .ok_or("no dirty targets")?
                .iter()
                .filter_map(wefti_json::Value::as_str)
                .collect();
            assert_eq!(targets, expected);
            assert_eq!(INSTALL.map(|file| read(&host, file)), installed);
        }

        if !expected.is_empty() {
            let manifest = Path::new(MANIFEST);
            let old = host.metadata_fresh(manifest, Follow::No)?.mtime;
            let nanos = |time: wefti_host::FileTime| {
                i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos)
            };
            host.seed_file(
                Path::new(TRUST_NINJA_LOG),
                format!(
                    "# ninja log v6\n1\t2\t{}\tbuild.ninja\t123abc\n",
                    nanos(old)
                )
                .as_bytes(),
            )?;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let restats = Arc::clone(&calls);
            host.set_command_handler(move |_, req, _| {
                if req.pipeline.iter().any(|cmd| {
                    cmd.args
                        .windows(2)
                        .any(|args| args == [b"-t".as_slice(), b"restat".as_slice()])
                }) {
                    restats.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(wefti_host::RunOutput {
                    results: vec![wefti_host::ProcessResult::Exited(0)],
                    stdout: b"1.12.1\n".to_vec(),
                    stderr: Vec::new(),
                })
            })?;
            host.write(
                Path::new(LEAF_FILE),
                [LEAF, &edit.replace("BAR=1", "BAR=2")].concat().as_bytes(),
                WriteMode::Truncate,
            )?;
            success(&host, &[]);
            let receipt = read(&host, RECEIPT).ok_or("no configure receipt")?;
            let receipt = wefti_json::parse(&receipt, &wefti_json::ReadOptions::default())?;
            assert_eq!(
                receipt
                    .get("f0Decision")
                    .and_then(wefti_json::Value::as_str),
                Some("partial-leaf"),
                "second edit: {}",
                decision(&host),
            );
            assert_eq!(INSTALL.map(|file| read(&host, file)), installed);
            let new = host.metadata_fresh(manifest, Follow::No)?.mtime;
            let log = read(&host, TRUST_NINJA_LOG).ok_or("no Ninja log")?;
            assert_ne!(old, new);
            assert!(
                log.ends_with(format!("1\t2\t{}\tbuild.ninja\t123abc\n", nanos(new)).as_bytes())
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        }

        let verified = read(&host, MANIFEST).ok_or("no verified manifest")?;
        host.env_set(b"WEFTI_SKIP_GENERATION", Some(b"0"));
        host.env_set(b"WEFTI_INCREMENTAL_NINJA", Some(b"0"));
        success(&host, &[]);
        assert_eq!(read(&host, MANIFEST), Some(verified));
    }
    Ok(())
}

#[test]
fn readonly_observer_rejects_an_environment_write() {
    let host = PureHost::default();
    let observer = Observer::read_only(&host, Path::new(TRUST_BIN));
    observer.env_set(b"WEFTI_TEST_ENV", Some(b"changed"));
    assert!(host.env_get(b"WEFTI_TEST_ENV").is_none());
    assert_eq!(observer.into_log().volatile, Some("partial-side-effect"));
}

#[cfg(not(windows))]
#[test]
fn configured_artifact_property_reference_requires_full_generation() -> TestResult {
    let host = c_host(
        r#"cmake_minimum_required(VERSION 4.5)
set(CMAKE_C_COMPILER /tools/cc)
project(example LANGUAGES C)
add_subdirectory(leaf)
add_executable(app main.c)
target_link_libraries(app PRIVATE lib)
target_compile_definitions(app PRIVATE "$<TARGET_PROPERTY:lib,DEBUG_POSTFIX>")
"#,
    )?;
    let exe = host.current_exe()?;
    host.seed_file(&exe, b"wefti executable")?;
    host.seed_file(Path::new("/work/leaf/lib.c"), b"int lib;\n")?;
    host.seed_file(Path::new("/work/main.c"), b"int main(void) { return 0; }\n")?;
    let leaf = Path::new("/work/leaf/CMakeLists.txt");
    host.seed_file(
        leaf,
        b"add_library(lib STATIC lib.c)\nset_property(TARGET lib PROPERTY DEBUG_POSTFIX _old)\n",
    )?;
    for _ in 0..3 {
        success(&host, &["-DCMAKE_BUILD_TYPE=Debug"]);
    }
    let data = read(&host, SIDECAR_FILE).ok_or("no sidecar")?;
    assert!(codec::decode(&data)?.leaf.is_none());
    host.write(
        leaf,
        b"add_library(lib STATIC lib.c)\nset_property(TARGET lib PROPERTY DEBUG_POSTFIX _new)\n",
        WriteMode::Truncate,
    )?;
    host.env_set(b"WEFTI_VERIFY_INCREMENTAL", Some(b"1"));
    success(&host, &["-DCMAKE_BUILD_TYPE=Debug"]);
    assert!(decision(&host).starts_with("full:"));
    let generated = read(&host, MANIFEST).ok_or("no manifest")?;
    assert!(
        generated
            .windows(b"liblib_new.a".len())
            .any(|part| part == b"liblib_new.a")
    );
    host.env_set(b"WEFTI_INCREMENTAL_NINJA", Some(b"0"));
    host.env_set(b"WEFTI_SKIP_GENERATION", Some(b"0"));
    success(&host, &["-DCMAKE_BUILD_TYPE=Debug"]);
    assert_eq!(read(&host, MANIFEST), Some(generated));
    Ok(())
}

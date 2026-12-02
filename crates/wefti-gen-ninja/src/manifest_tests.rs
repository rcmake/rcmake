//! Tests for streamed manifests, manifest times, and the Ninja log `restat` run.

#![allow(clippy::panic)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use wefti_base::BString;
use wefti_host::{FileTime, Follow, Host, PureHost, ReadRange, RunOutput, SystemInfo};
use wefti_model::{GeneratorKind, ProjectModel};
use wefti_resolve::{
    BuildGraph, BuildStep, ConfigureMetadata, GenerationResult, GraphTarget, Invocation, LinkKind,
    LinkStep,
};

use wefti_genex::ConfigId;

use crate::stream::{TEST_SPILL_BYTES, write_manifest_with};
use crate::{
    Graph, IncrementalInput, IncrementalOptions, RerunManifestInfo, generate_multi_config,
    generate_multi_config_with_manifest_info, generate_single_config,
    generate_single_config_incremental_with_manifest_info,
    generate_single_config_with_manifest_info, refresh_after_skip,
};

const BUILD: &str = "/work/build";

/// Return a graph of `count` static libraries with two objects each. Each library
/// depends on the library before it.
fn chain_graph(count: usize, config: &str) -> BuildGraph {
    let mut steps = Vec::new();
    let mut targets = Vec::new();
    for i in 0..count {
        let mut target_steps = Vec::new();
        let mut objects = Vec::new();
        for part in ["a", "b"] {
            let object = BString::from(format!("obj/t_{i:03}_{part}.o"));
            target_steps.push(steps.len());
            steps.push(BuildStep::Compile {
                byproducts: Vec::new(),
                compile_input: None,
                object: object.clone(),
                source: format!("/work/src/t_{i:03}_{part}.c").into(),
                invocation: Invocation::from_shell(format!(
                    "cc -c /work/src/t_{i:03}_{part}.c -o {object}"
                )),
                depfile: Some(format!("obj/t_{i:03}_{part}.d").into()),
                modmap: None,
                dyndep: None,
            });
            objects.push(object);
        }
        let library = BString::from(format!("libt_{i:03}.a"));
        target_steps.push(steps.len());
        steps.push(BuildStep::Link {
            implicit_inputs: Vec::new(),
            inputs: objects,
            step: LinkStep {
                kind: LinkKind::StaticArchive,
                language: "C".into(),
                fragments: Vec::new(),
                output: library.clone(),
            },
            invocations: vec![Invocation::from_shell(format!(
                "ar qc {library} obj/t_{i:03}_a.o obj/t_{i:03}_b.o"
            ))],
        });
        targets.push(GraphTarget {
            name: format!("t_{i:03}").into(),
            steps: target_steps,
            depends: if i > 0 { vec![i - 1] } else { Vec::new() },
            in_all: true,
        });
    }
    let mut graph = BuildGraph {
        steps,
        targets,
        ..BuildGraph::default()
    };
    graph.config.0 = config.into();
    graph
}

fn result_for(configs: &[&str], count: usize) -> GenerationResult {
    GenerationResult {
        configs: configs
            .iter()
            .map(|config| ConfigId((*config).into()))
            .collect(),
        graphs: configs
            .iter()
            .map(|config| chain_graph(count, config))
            .collect(),
        metadata: ConfigureMetadata {
            listfiles: vec!["/work/src/CMakeLists.txt".into()],
            cmake_command: Some("cmake".into()),
            ..Default::default()
        },
        ..GenerationResult::default()
    }
}

fn read(host: &PureHost, file: &str) -> Vec<u8> {
    host.read(
        &Path::new(BUILD).join(file),
        ReadRange::All { limit: 1 << 26 },
    )
    .unwrap_or_else(|error| panic!("{file}: {error}"))
}

fn mtime(host: &PureHost, file: &str) -> FileTime {
    host.metadata(&Path::new(BUILD).join(file), Follow::Yes)
        .map(|metadata| metadata.mtime)
        .unwrap_or_else(|error| panic!("{file}: {error}"))
}

/// Generate with the given spill threshold, and return the bytes of each file.
fn generate_with_threshold(
    result: &GenerationResult,
    multi: bool,
    threshold: usize,
    files: &[&str],
) -> Vec<Vec<u8>> {
    let host = PureHost::default();
    host.seed_file(Path::new("/work/src/CMakeLists.txt"), b"project(x)\n")
        .unwrap_or_else(|error| panic!("{error}"));
    let previous = TEST_SPILL_BYTES.with(|cell| cell.replace(threshold));
    let generated = if multi {
        generate_multi_config(result, &host, Path::new(BUILD))
    } else {
        generate_single_config(result, &host, Path::new(BUILD))
    };
    TEST_SPILL_BYTES.with(|cell| cell.set(previous));
    generated.unwrap_or_else(|error| panic!("{error}"));
    for file in files {
        let dir = Path::new(BUILD)
            .join(file)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| panic!("{file}: no parent"));
        let entries = host
            .read_dir(&dir)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        let temps: Vec<_> = entries
            .iter()
            .filter(|entry| entry.name.ends_with(b".tmp"))
            .map(|entry| entry.name.clone())
            .collect();
        assert!(
            temps.is_empty(),
            "{}: temporary files stay: {temps:?}",
            dir.display()
        );
    }
    files.iter().map(|file| read(&host, file)).collect()
}

#[test]
fn single_config_streamed_manifest_matches_in_memory_bytes() {
    // 400 targets give 1,200 steps: more than one parallel render batch.
    let result = result_for(&["Debug"], 400);
    let files = ["build.ninja", "CMakeFiles/rules.ninja"];
    let reference = generate_with_threshold(&result, false, usize::MAX, &files);
    for threshold in [1, 4096, crate::stream::SPILL_BYTES] {
        let streamed = generate_with_threshold(&result, false, threshold, &files);
        assert!(streamed == reference, "threshold {threshold}");
    }
    let build = String::from_utf8_lossy(&reference[0]);
    assert!(build.contains("build libt_399.a: STATIC_ARCHIVE"));
    assert!(build.ends_with("default all\n"));
}

#[test]
fn multi_config_streamed_manifests_match_in_memory_bytes() {
    let result = result_for(&["Debug", "Release"], 400);
    let files = [
        "build.ninja",
        "build-Debug.ninja",
        "build-Release.ninja",
        "CMakeFiles/impl-Debug.ninja",
        "CMakeFiles/impl-Release.ninja",
    ];
    let reference = generate_with_threshold(&result, true, usize::MAX, &files);
    for threshold in [1, 4096] {
        let streamed = generate_with_threshold(&result, true, threshold, &files);
        assert!(streamed == reference, "threshold {threshold}");
    }
    let implementation = String::from_utf8_lossy(&reference[3]);
    assert!(implementation.contains("RERUN_CMAKE"));
}

#[test]
fn streamed_parallel_emit_matches_serial_in_memory_emit() -> Result<(), Box<dyn std::error::Error>>
{
    let input = chain_graph(400, "");
    let artifacts = BTreeMap::new();
    let graph = Graph::new(&input, &artifacts, Path::new(BUILD), None)?;
    let custom_inputs = BTreeMap::new();
    let mut serial = graph.manifest();
    graph.emit_into_with_workers(
        &mut serial,
        b"cmake",
        b"",
        &[],
        None,
        &custom_inputs,
        Some(1),
    )?;
    let host = PureHost::default();
    host.create_dir_all(Path::new(BUILD))?;
    for threshold in [1, 512, 1 << 20] {
        let target = Path::new(BUILD).join("parallel.ninja");
        write_manifest_with(&host, &target, 0, threshold, |ninja| {
            graph.emit_into_with_workers(ninja, b"cmake", b"", &[], None, &custom_inputs, Some(4))
        })?;
        let streamed = host.read(&target, ReadRange::All { limit: 1 << 26 })?;
        assert!(streamed == serial.0, "threshold {threshold}");
    }
    Ok(())
}

#[test]
fn manifests_get_a_time_not_older_than_the_newest_rerun_input()
-> Result<(), Box<dyn std::error::Error>> {
    let host = PureHost::default();
    let listfile = Path::new("/work/src/CMakeLists.txt");
    host.seed_file(listfile, b"project(x)\n")?;
    let now = host.now();
    // A listfile time after the current time, as after an edit on a skewed clock.
    let future = FileTime {
        secs: now.secs + 30,
        nanos: 0,
    };
    host.set_times(listfile, None, Some(future))?;
    let result = result_for(&["Debug"], 2);
    generate_single_config(&result, &host, Path::new(BUILD))?;
    assert!(mtime(&host, "build.ninja") >= future);
    assert!(mtime(&host, "build.ninja") >= now);

    let multi = result_for(&["Debug", "Release"], 2);
    generate_multi_config(&multi, &host, Path::new(BUILD))?;
    for file in [
        "build.ninja",
        "build-Debug.ninja",
        "build-Release.ninja",
        "CMakeFiles/impl-Debug.ninja",
        "CMakeFiles/impl-Release.ninja",
    ] {
        assert!(mtime(&host, file) >= future, "{file}");
    }
    Ok(())
}

type Requests = Arc<Mutex<Vec<(BString, Vec<BString>)>>>;

fn recording_host() -> (PureHost, Requests) {
    let host = PureHost::default();
    let requests: Requests = Arc::default();
    let seen = Arc::clone(&requests);
    host.set_command_handler(move |_, request, _| {
        if let Some(command) = request.pipeline.first()
            && let Ok(mut seen) = seen.lock()
        {
            seen.push((command.program.clone(), command.args.clone()));
        }
        Ok(RunOutput::default())
    })
    .unwrap_or_else(|error| panic!("{error}"));
    host.env_set(b"CMAKE_MAKE_PROGRAM", Some(b"/tools/ninja"));
    (host, requests)
}

#[test]
fn restat_runs_only_when_the_ninja_log_exists() -> Result<(), Box<dyn std::error::Error>> {
    let (host, requests) = recording_host();
    let result = result_for(&["Debug"], 1);
    generate_single_config(&result, &host, Path::new(BUILD))?;
    assert!(requests.lock().map_err(|_| "lock")?.is_empty());

    host.seed_file(&Path::new(BUILD).join(".ninja_log"), b"# ninja log v7\n")?;
    generate_single_config(&result, &host, Path::new(BUILD))?;
    let seen = requests.lock().map_err(|_| "lock")?.clone();
    let [(program, args)] = seen.as_slice() else {
        panic!("one restat run expected: {seen:?}");
    };
    assert_eq!(program, "/tools/ninja");
    assert_eq!(
        args.get(..5),
        Some(
            [
                BString::from("-C"),
                BString::from(BUILD),
                BString::from("-t"),
                BString::from("restat"),
                BString::from("build.ninja"),
            ]
            .as_slice()
        )
    );
    Ok(())
}

#[test]
fn multi_config_restat_lists_every_manifest() -> Result<(), Box<dyn std::error::Error>> {
    let (host, requests) = recording_host();
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), b"# ninja log v7\n")?;
    let result = result_for(&["Debug", "Release"], 1);
    generate_multi_config(&result, &host, Path::new(BUILD))?;
    let seen = requests.lock().map_err(|_| "lock")?.clone();
    let [(_, args)] = seen.as_slice() else {
        panic!("one restat run expected: {seen:?}");
    };
    for output in [
        "build.ninja",
        "build-Debug.ninja",
        "CMakeFiles/impl-Debug.ninja",
        "build-Release.ninja",
        "CMakeFiles/impl-Release.ninja",
    ] {
        assert!(args.iter().any(|arg| arg == output), "{output}: {args:?}");
    }
    Ok(())
}

#[test]
fn restat_does_not_run_a_notfound_make_program() -> Result<(), Box<dyn std::error::Error>> {
    let (host, requests) = recording_host();
    host.env_set(b"CMAKE_MAKE_PROGRAM", Some(b"CMAKE_MAKE_PROGRAM-NOTFOUND"));
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), b"# ninja log v7\n")?;
    let result = result_for(&["Debug"], 1);
    generate_single_config(&result, &host, Path::new(BUILD))?;
    let seen = requests.lock().map_err(|_| "lock")?.clone();
    assert!(seen.is_empty(), "no restat run expected: {seen:?}");
    Ok(())
}

const LISTFILE: &str = "/work/src/CMakeLists.txt";
const MULTI_MANIFESTS: [&str; 5] = [
    "build.ninja",
    "build-Debug.ninja",
    "CMakeFiles/impl-Debug.ninja",
    "build-Release.ninja",
    "CMakeFiles/impl-Release.ninja",
];

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn strings(values: &[&str]) -> Vec<BString> {
    values.iter().map(|value| BString::from(*value)).collect()
}

fn model() -> ProjectModel {
    let mut model = ProjectModel::default();
    model.set_root_dirs("/work/src".into(), BUILD.into());
    model.generator = Some(GeneratorKind::Ninja);
    model
}

/// Return a host with a listfile, a cache file, and a `.ninja_log`.
fn skip_host() -> Result<(PureHost, Requests), Box<dyn std::error::Error>> {
    let (host, requests) = recording_host();
    host.seed_file(Path::new(LISTFILE), b"project(x)\n")?;
    host.seed_file(&Path::new(BUILD).join("CMakeCache.txt"), b"")?;
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), b"# ninja log v7\n")?;
    Ok((host, requests))
}

/// Return the current time of `host` plus `offset` seconds.
fn at(host: &PureHost, offset: i64) -> FileTime {
    FileTime {
        secs: host.now().secs + offset,
        nanos: 0,
    }
}

fn set_mtime(host: &PureHost, file: &str, time: FileTime) -> TestResult {
    host.set_times(&Path::new(BUILD).join(file), None, Some(time))?;
    Ok(())
}

/// Set the inputs to a time before the manifests, and the manifests to a time
/// before the current time.
fn settle(
    host: &PureHost,
    info: &RerunManifestInfo,
) -> Result<FileTime, Box<dyn std::error::Error>> {
    for input in &info.inputs {
        set_mtime(host, &input.to_string(), at(host, -200))?;
    }
    let time = at(host, -100);
    for manifest in &info.manifests {
        set_mtime(host, &manifest.to_string(), time)?;
    }
    Ok(time)
}

/// Run `refresh_after_skip`, and return the outputs of its `restat` run, or
/// `None` when it ran no `restat`.
fn refresh(
    host: &PureHost,
    requests: &Requests,
    info: &RerunManifestInfo,
) -> Result<Option<Vec<BString>>, Box<dyn std::error::Error>> {
    requests.lock().map_err(|_| "lock")?.clear();
    refresh_after_skip(host, Path::new(BUILD), info)?;
    let seen = requests.lock().map_err(|_| "lock")?.clone();
    match seen.as_slice() {
        [] => Ok(None),
        [(program, args)] => {
            assert_eq!(program, "/tools/ninja");
            Ok(Some(args.get(4..).unwrap_or_default().to_vec()))
        }
        _ => panic!("at most one restat run expected: {seen:?}"),
    }
}

/// The time that Ninja logs for `time`: nanoseconds since the epoch.
fn ninja_time(time: FileTime) -> i128 {
    i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos)
}

/// Write a `.ninja_log` with one entry for each of `outputs` at `time`.
fn seed_log(host: &PureHost, outputs: &[BString], time: FileTime) -> TestResult {
    let mut log = String::from("# ninja log v7\n0\t5\t1\tobj/a.o\tabc\n");
    for output in outputs {
        log.push_str(&format!("1\t9\t{}\t{output}\t1f2e\n", ninja_time(time)));
    }
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), log.as_bytes())?;
    Ok(())
}

#[test]
fn single_config_skip_refreshes_only_old_manifests() -> TestResult {
    let (host, requests) = skip_host()?;
    let mut result = result_for(&["Debug"], 2);
    let generated = "/work/build/generated.cmake";
    host.seed_file(Path::new(generated), b"")?;
    result.metadata.generated_files = vec![generated.into()];
    let info =
        generate_single_config_with_manifest_info(&result, &host, Path::new(BUILD), &model())?;
    assert_eq!(
        info,
        RerunManifestInfo {
            manifests: strings(&["build.ninja", "generated.cmake"]),
            inputs: strings(&[LISTFILE, "CMakeCache.txt"]),
            programs: strings(&["/tools/ninja"]),
            output_prefix: BString::default(),
        }
    );
    let manifest = String::from_utf8(read(&host, "build.ninja"))?;
    assert!(manifest.contains(
        "build build.ninja generated.cmake: RERUN_CMAKE | /work/src/CMakeLists.txt CMakeCache.txt\n"
    ));

    // A log without an entry of a manifest: `restat` would change nothing.
    let old = settle(&host, &info)?;
    assert_eq!(refresh(&host, &requests, &info)?, None);
    assert_eq!(mtime(&host, "build.ninja"), old);
    assert_eq!(mtime(&host, "generated.cmake"), old);

    // A log with another time: `restat` records the times.
    seed_log(&host, &info.manifests, at(&host, -150))?;
    assert_eq!(
        refresh(&host, &requests, &info)?,
        Some(info.manifests.clone())
    );

    // A log with the current times: nothing to record.
    seed_log(&host, &info.manifests, old)?;
    assert_eq!(refresh(&host, &requests, &info)?, None);

    // A refresh of a logged time appends the new time without `restat`.
    let edited = at(&host, 30);
    set_mtime(&host, LISTFILE, edited)?;
    assert_eq!(refresh(&host, &requests, &info)?, None);
    let new = mtime(&host, "build.ninja");
    assert!(new >= edited);
    assert!(mtime(&host, "generated.cmake") >= edited);
    let log = String::from_utf8(read(&host, ".ninja_log"))?;
    let time = ninja_time(new);
    assert!(
        log.ends_with(&format!(
            "1\t9\t{time}\tbuild.ninja\t1f2e\n1\t9\t{time}\tgenerated.cmake\t1f2e\n"
        )),
        "{log}"
    );
    // The log is current now, and the rewrite left no temporary file.
    assert_eq!(refresh(&host, &requests, &info)?, None);
    assert_no_temp_files(&host)?;

    // An unknown log format runs `restat`.
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), b"# ninja log v4\n")?;
    assert_eq!(
        refresh(&host, &requests, &info)?,
        Some(info.manifests.clone())
    );
    Ok(())
}

#[test]
fn incremental_generation_returns_the_same_rerun_information() -> TestResult {
    let (host, _) = skip_host()?;
    let result = result_for(&["Debug"], 2);
    let full =
        generate_single_config_with_manifest_info(&result, &host, Path::new(BUILD), &model())?;
    let (report, info) = generate_single_config_incremental_with_manifest_info(
        &result,
        &host,
        Path::new(BUILD),
        &model(),
        IncrementalOptions {
            input: IncrementalInput::Disabled("test"),
            verify: false,
            cache_host: None,
        },
    )?;
    assert_eq!(report.fallback, Some("test"));
    assert_eq!(info, full);
    Ok(())
}

#[test]
fn multi_config_skip_refreshes_each_old_manifest() -> TestResult {
    let (host, requests) = skip_host()?;
    let result = result_for(&["Debug", "Release"], 2);
    let (database, info) =
        generate_multi_config_with_manifest_info(&result, &host, Path::new(BUILD), &model(), None)?;
    assert!(database.is_none());
    assert_eq!(
        info,
        RerunManifestInfo {
            manifests: strings(&MULTI_MANIFESTS),
            inputs: strings(&[LISTFILE, "CMakeCache.txt"]),
            programs: strings(&["/tools/ninja"]),
            output_prefix: BString::default(),
        }
    );

    let edited = at(&host, 30);
    settle(&host, &info)?;
    seed_log(&host, &info.manifests, at(&host, -150))?;
    set_mtime(&host, "CMakeCache.txt", edited)?;
    assert_eq!(
        refresh(&host, &requests, &info)?,
        Some(info.manifests.clone())
    );
    for file in MULTI_MANIFESTS {
        assert!(mtime(&host, file) >= edited, "{file}");
    }

    // One old manifest among current manifests: only that one gets a new time.
    let current = settle(&host, &info)?;
    set_mtime(&host, "CMakeFiles/impl-Release.ninja", at(&host, -300))?;
    refresh(&host, &requests, &info)?;
    assert!(mtime(&host, "CMakeFiles/impl-Release.ninja") > current);
    assert_eq!(mtime(&host, "build.ninja"), current);
    Ok(())
}

#[test]
fn skip_refresh_examines_the_glob_stamp_and_strips_the_output_prefix() -> TestResult {
    let (host, _) = skip_host()?;
    let info = RerunManifestInfo {
        manifests: strings(&["sub/build.ninja"]),
        inputs: Vec::new(),
        programs: Vec::new(),
        output_prefix: "sub".into(),
    };
    for file in ["build.ninja", "CMakeFiles/cmake.verify_globs"] {
        host.seed_file(&Path::new(BUILD).join(file), b"")?;
    }
    let stamp = at(&host, 30);
    set_mtime(&host, "build.ninja", at(&host, -100))?;
    set_mtime(&host, "CMakeFiles/cmake.verify_globs", stamp)?;
    refresh_after_skip(&host, Path::new(BUILD), &info)?;
    assert!(mtime(&host, "build.ninja") >= stamp);
    Ok(())
}

#[test]
fn skip_refresh_fails_when_a_rerun_file_is_missing() -> TestResult {
    let (host, requests) = skip_host()?;
    let result = result_for(&["Debug", "Release"], 1);
    let (_, info) =
        generate_multi_config_with_manifest_info(&result, &host, Path::new(BUILD), &model(), None)?;
    requests.lock().map_err(|_| "lock")?.clear();
    let failure = |info: &RerunManifestInfo| match refresh_after_skip(&host, Path::new(BUILD), info)
    {
        Ok(()) => panic!("an error is expected"),
        Err(error) => error.to_string(),
    };

    let none = RerunManifestInfo {
        manifests: Vec::new(),
        ..info.clone()
    };
    assert!(failure(&none).contains("no manifest"));

    host.remove_file(&Path::new(BUILD).join("CMakeFiles/impl-Debug.ninja"))?;
    assert!(failure(&info).contains("CMakeFiles/impl-Debug.ninja"));

    generate_multi_config(&result, &host, Path::new(BUILD))?;
    requests.lock().map_err(|_| "lock")?.clear();
    host.remove_file(Path::new(LISTFILE))?;
    assert!(failure(&info).contains(LISTFILE));
    assert!(requests.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

#[test]
fn skip_refresh_refuses_manifest_paths_that_can_reach_files_outside_the_build() -> TestResult {
    let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
    let (host, requests) = recording_host();
    let build = root.join("build");
    let manifest = build.join("build.ninja");
    let cache = build.join("CMakeCache.txt");
    let outside_dir = root.join("outside");
    let outside = outside_dir.join("build.ninja");
    let old_time = at(&host, -100);
    for file in [&outside, &manifest] {
        host.seed_file(file, b"")?;
        host.set_times(file, None, Some(old_time))?;
    }
    host.seed_file(&build.join(".ninja_log"), b"# ninja log v7\n")?;
    host.seed_file(&cache, b"")?;
    host.set_times(&cache, None, Some(at(&host, 100)))?;
    host.symlink(&outside, &build.join("link.ninja"))?;
    host.symlink(&outside_dir, &build.join("link-dir"))?;
    host.hard_link(&outside, &build.join("hard.ninja"))?;
    let absolute = wefti_host::path::from_native_cmake(&outside);
    for node in [
        std::str::from_utf8(&absolute)?,
        "../outside/build.ninja",
        "C:build.ninja",
        "link.ninja",
        "link-dir/build.ninja",
        "hard.ninja",
    ] {
        let info = RerunManifestInfo {
            manifests: strings(&["build.ninja", node]),
            inputs: strings(&["CMakeCache.txt"]),
            programs: strings(&[if cfg!(windows) {
                "C:/tools/ninja.exe"
            } else {
                "/tools/ninja"
            }]),
            output_prefix: BString::default(),
        };
        assert!(refresh_after_skip(&host, &build, &info).is_err(), "{node}");
        assert_eq!(host.metadata(&outside, Follow::No)?.mtime, old_time);
        assert_eq!(host.metadata(&manifest, Follow::No)?.mtime, old_time);
    }
    assert!(requests.lock().map_err(|_| "lock")?.is_empty());
    Ok(())
}

/// Fail if the build directory has a temporary file of the `.ninja_log` rewrite.
fn assert_no_temp_files(host: &PureHost) -> TestResult {
    for entry in host.read_dir(Path::new(BUILD))? {
        assert!(!entry.name.ends_with(b".tmp"), "{}", entry.name);
    }
    Ok(())
}

/// Return the rerun data of one manifest with the cache file as its input, on a
/// host with a `.ninja_log` entry of the manifest at its old time.
fn logged_manifest(
    host: &PureHost,
    log_time: impl Fn(FileTime) -> i128,
) -> Result<(RerunManifestInfo, FileTime), Box<dyn std::error::Error>> {
    let info = RerunManifestInfo {
        manifests: strings(&["build.ninja"]),
        inputs: strings(&["CMakeCache.txt"]),
        programs: strings(&["/tools/ninja"]),
        output_prefix: BString::default(),
    };
    host.seed_file(&Path::new(BUILD).join("build.ninja"), b"")?;
    let old = at(host, -100);
    set_mtime(host, "CMakeCache.txt", at(host, -200))?;
    set_mtime(host, "build.ninja", old)?;
    let log = format!(
        "# ninja log v6\n1\t9\t{}\tbuild.ninja\t1f2e\n",
        log_time(old)
    );
    host.seed_file(&Path::new(BUILD).join(".ninja_log"), log.as_bytes())?;
    Ok((info, old))
}

#[test]
fn skip_refresh_does_not_create_or_change_a_missing_or_headerless_log() -> TestResult {
    let (host, requests) = skip_host()?;
    let (info, _) = logged_manifest(&host, ninja_time)?;
    let log = Path::new(BUILD).join(".ninja_log");

    // No log: `restat` would change nothing, and no log appears.
    host.remove_file(&log)?;
    set_mtime(&host, "CMakeCache.txt", at(&host, 30))?;
    assert_eq!(refresh(&host, &requests, &info)?, None);
    assert!(host.metadata(&log, Follow::No).is_err());

    // A log without a header: `restat` runs, and the log keeps its bytes.
    let headerless = format!("1\t9\t{}\tbuild.ninja\t1f2e\n", ninja_time(at(&host, -100)));
    host.seed_file(&log, headerless.as_bytes())?;
    set_mtime(&host, "build.ninja", at(&host, -100))?;
    set_mtime(&host, "CMakeCache.txt", at(&host, 40))?;
    assert_eq!(
        refresh(&host, &requests, &info)?,
        Some(info.manifests.clone())
    );
    assert_eq!(read(&host, ".ninja_log"), headerless.as_bytes());
    assert_no_temp_files(&host)?;
    Ok(())
}

#[test]
fn skip_refresh_rewrites_the_log_with_its_header_and_old_entries() -> TestResult {
    let (host, requests) = skip_host()?;
    let (info, old) = logged_manifest(&host, ninja_time)?;
    set_mtime(&host, "CMakeCache.txt", at(&host, 30))?;
    assert_eq!(refresh(&host, &requests, &info)?, None);
    let new = mtime(&host, "build.ninja");
    let log = String::from_utf8(read(&host, ".ninja_log"))?;
    assert_eq!(
        log,
        format!(
            "# ninja log v6\n1\t9\t{}\tbuild.ninja\t1f2e\n1\t9\t{}\tbuild.ninja\t1f2e\n",
            ninja_time(old),
            ninja_time(new)
        )
    );
    assert_no_temp_files(&host)?;
    Ok(())
}

/// The time that Ninja on Windows logs for `time`: the `FILETIME` value (100 ns
/// units since 1601) less `12622770400` seconds.
fn windows_ninja_time(time: FileTime) -> i128 {
    let filetime =
        (i128::from(time.secs) + 11_644_473_600) * 10_000_000 + i128::from(time.nanos / 100);
    filetime - 12_622_770_400 * 10_000_000
}

#[test]
fn windows_ninja_time_uses_the_ninja_filetime_epoch() {
    let unix_epoch = FileTime { secs: 0, nanos: 0 };
    assert_eq!(windows_ninja_time(unix_epoch), -9_782_968_000_000_000);
    let time = FileTime {
        secs: 978_296_800,
        nanos: 1_234_567_899,
    };
    assert_eq!(windows_ninja_time(time), 12_345_678);
}

#[test]
fn skip_refresh_logs_windows_file_times_without_restat() -> TestResult {
    let (host, requests) = skip_host()?;
    host.set_system(SystemInfo {
        sysname: "Windows".into(),
        ..host.system()
    })?;
    let (info, old) = logged_manifest(&host, windows_ninja_time)?;
    set_mtime(&host, "CMakeCache.txt", at(&host, 30))?;
    assert_eq!(refresh(&host, &requests, &info)?, None);
    let new = mtime(&host, "build.ninja");
    let log = String::from_utf8(read(&host, ".ninja_log"))?;
    assert!(
        log.ends_with(&format!(
            "\t{}\tbuild.ninja\t1f2e\n1\t9\t{}\tbuild.ninja\t1f2e\n",
            windows_ninja_time(old),
            windows_ninja_time(new)
        )),
        "{log}"
    );

    // A log with POSIX times on a Windows host does not match: `restat` runs.
    let (info, _) = logged_manifest(&host, ninja_time)?;
    set_mtime(&host, "CMakeCache.txt", at(&host, 60))?;
    assert!(refresh(&host, &requests, &info)?.is_some());
    Ok(())
}

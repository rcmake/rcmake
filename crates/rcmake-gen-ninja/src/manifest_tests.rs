//! Tests for streamed manifests, manifest times, and the Ninja log `restat` run.

#![allow(clippy::panic)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rcmake_base::BString;
use rcmake_host::{FileTime, Follow, Host, PureHost, ReadRange, RunOutput};
use rcmake_resolve::{
    BuildGraph, BuildStep, ConfigureMetadata, GenerationResult, GraphTarget, Invocation, LinkKind,
    LinkStep,
};

use rcmake_genex::ConfigId;

use crate::stream::{TEST_SPILL_BYTES, write_manifest_with};
use crate::{Graph, generate_multi_config, generate_single_config};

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
                invocation: Invocation {
                    shell: format!("cc -c /work/src/t_{i:03}_{part}.c -o {object}").into(),
                    ..Invocation::default()
                },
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
            invocations: vec![Invocation {
                shell: format!("ar qc {library} obj/t_{i:03}_a.o obj/t_{i:03}_b.o").into(),
                ..Invocation::default()
            }],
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

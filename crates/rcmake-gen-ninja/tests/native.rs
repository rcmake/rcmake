//! End-to-end checks with the pinned Ninja binary on PATH.

#![cfg(unix)]
#![allow(clippy::panic, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_gen_ninja::{
    generate_multi_config, generate_single_config, generate_single_config_with_manifest_info,
    refresh_after_skip,
};
use rcmake_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, ReadRange, RunOutput,
    RunRequest, WriteMode, path,
};
use rcmake_model::{
    BT, CustomCommand, CustomCommandKind, DirId, GeneratorKind, LinkItem, ProjectModel, Target,
    TargetKind, TargetOrigin,
};
use rcmake_resolve::{
    BuildGraph, BuildStep, GenerationResult, GraphTarget, Invocation, LinkKind, LinkStep, resolve,
};

const LIB_SOURCE: &[u8] = b"#include \"value.h\"\nint answer(void) { return VALUE; }\n";
const APP_SOURCE: &[u8] = b"#include <stdio.h>\nint answer(void);\nint main(void) { printf(\"answer=%d\\n\", answer()); return 0; }\n";

struct Project {
    host: NativeHost,
    dir: PathBuf,
}

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let host = NativeHost::new().unwrap_or_else(|error| panic!("{error}"));
        let parent = std::env::temp_dir();
        let now = host.now();
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("rcmake-ninja-{}-{}-{index}", now.secs, now.nanos));
        host.create_dir_all(&dir)
            .unwrap_or_else(|error| panic!("{error}"));
        let project = Self { host, dir };
        project.write("lib source$.c", LIB_SOURCE);
        project.write("main.c", APP_SOURCE);
        project.write("value.h", b"#define VALUE 42\n");
        project.write("CMakeLists.txt", b"project(NinjaTest C)\n");
        project
    }

    fn write(&self, file: &str, bytes: &[u8]) {
        self.host
            .write(&self.dir.join(file), bytes, WriteMode::Truncate)
            .unwrap_or_else(|error| panic!("{error}"));
    }

    fn run(&self, cwd: &Path, program: &str, args: &[&str]) -> RunOutput {
        let command = CommandSpec {
            program: program.into(),
            args: args.iter().copied().map(BString::from).collect(),
        };
        let output = self
            .host
            .run(
                &RunRequest {
                    pipeline: vec![command],
                    cwd: cwd.to_path_buf(),
                    env: self.host.env_all(),
                    stdin: Input::Null,
                    stdout: Output::Capture,
                    stderr: Output::Capture,
                    timeout: Some(Duration::from_secs(45)),
                    tee: false,
                    default_error_mode: false,
                },
                &mut |_, _| {},
            )
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            output.results,
            [ProcessResult::Exited(0)],
            "{program} {args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.dir);
    }
}

fn compile(source: BString, object: BString) -> BuildStep {
    let mut depfile = object.clone();
    depfile.extend_from_slice(b".d");
    let invocation = Invocation {
        argv: vec![
            "cc".into(),
            "-MMD".into(),
            "-MF".into(),
            depfile.clone(),
            "-c".into(),
            source.clone(),
            "-o".into(),
            object.clone(),
        ],
        ..Invocation::default()
    };
    BuildStep::Compile {
        byproducts: Vec::new(),
        compile_input: None,
        object,
        source,
        invocation,
        depfile: Some(depfile),
        modmap: None,
        dyndep: None,
    }
}

fn link(kind: LinkKind, output: BString, inputs: Vec<BString>, args: Vec<BString>) -> BuildStep {
    BuildStep::Link {
        implicit_inputs: Vec::new(),
        inputs,
        step: LinkStep {
            kind,
            language: "C".into(),
            fragments: Vec::new(),
            output,
        },
        invocations: vec![Invocation {
            argv: args,
            ..Invocation::default()
        }],
    }
}

fn graph(project: &Project, config: &str, prefix: &str) -> BuildGraph {
    let lib_object = BString::from(format!("{prefix}objects/lib.o"));
    let app_object = BString::from(format!("{prefix}objects/app.o"));
    let archive = BString::from(format!("{prefix}libanswer.a"));
    let app = BString::from(format!("{prefix}app"));
    let mut graph = BuildGraph {
        steps: vec![
            compile(
                path::from_native(&project.dir.join("lib source$.c")),
                lib_object.clone(),
            ),
            link(
                LinkKind::StaticArchive,
                archive.clone(),
                vec![lib_object.clone()],
                vec!["ar".into(), "rcs".into(), archive.clone(), lib_object],
            ),
            compile(
                path::from_native(&project.dir.join("main.c")),
                app_object.clone(),
            ),
            link(
                LinkKind::Executable,
                app.clone(),
                vec![app_object.clone(), archive.clone()],
                vec!["cc".into(), app_object, archive, "-o".into(), app],
            ),
        ],
        targets: vec![
            GraphTarget {
                name: "answer".into(),
                steps: vec![0, 1],
                in_all: true,
                ..GraphTarget::default()
            },
            GraphTarget {
                name: "app".into(),
                steps: vec![2, 3],
                depends: vec![0],
                in_all: true,
            },
        ],
        ..BuildGraph::default()
    };
    graph.config.0 = config.into();
    graph
}

#[test]
fn ninja_builds_and_rebuilds_a_static_library_and_executable() {
    let project = Project::new();
    let build = project.dir.join("build $ space");
    let cmake = project.dir.join("fake cmake's path");
    project.write(
        "fake cmake's path",
        b"#!/bin/sh\nprintf '%s\\n' \"$@\" > rerun.args\ntouch build.ninja CMakeFiles/rules.ninja\n",
    );
    project
        .host
        .set_permissions(&cmake, 0o700)
        .unwrap_or_else(|error| panic!("{error}"));
    project
        .host
        .env_set(b"CMAKE_COMMAND", Some(&path::from_native(&cmake)));
    let graph = graph(&project, "Debug", "");
    let mut result = GenerationResult {
        configs: vec![graph.config.clone()],
        graphs: vec![graph],
        ..GenerationResult::default()
    };
    result.metadata.listfiles = vec![path::from_native(&project.dir.join("CMakeLists.txt"))];
    generate_single_config(&result, &project.host, &build)
        .unwrap_or_else(|error| panic!("{error}"));
    project.run(&build, "ninja", &["-j", "2"]);
    assert_eq!(project.run(&build, "./app", &[]).stdout, b"answer=42\n");
    assert_eq!(
        project.run(&build, "ninja", &["-j", "2"]).stdout,
        b"ninja: no work to do.\n"
    );

    project.write("value.h", b"#define VALUE 43\n");
    project.run(&build, "ninja", &["-j", "2"]);
    assert_eq!(project.run(&build, "./app", &[]).stdout, b"answer=43\n");

    project.write("CMakeLists.txt", b"project(NinjaTest C)\n# Changed\n");
    project.run(&build, "ninja", &["-j", "2"]);
    let rerun = project
        .host
        .read(&build.join("rerun.args"), ReadRange::All { limit: 4096 })
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        rerun,
        [
            b"--regenerate-during-build\n-S".as_slice(),
            &path::from_native(&project.dir),
            b"\n-B",
            &path::from_native(&build),
            b"\n",
        ]
        .concat()
    );

    project.run(&build, "ninja", &["clean"]);
    assert!(
        project
            .host
            .metadata(&build.join("app"), Follow::Yes)
            .is_err()
    );
    assert!(
        project
            .host
            .metadata(&build.join("build.ninja"), Follow::Yes)
            .is_ok()
    );
}

#[test]
fn ninja_accepts_the_manifests_after_a_skipped_generation() -> Result<(), Box<dyn std::error::Error>>
{
    let project = Project::new();
    let build = project.dir.join("build");
    let cmake = project.dir.join("fake cmake");
    project.write("fake cmake", b"#!/bin/sh\ntouch build.ninja\n");
    project.host.set_permissions(&cmake, 0o700)?;
    project
        .host
        .env_set(b"CMAKE_COMMAND", Some(&path::from_native(&cmake)));
    project.host.env_set(b"CMAKE_MAKE_PROGRAM", Some(b"ninja"));
    let mut model = ProjectModel::default();
    model.set_root_dirs(path::from_native(&project.dir), path::from_native(&build));
    model.generator = Some(GeneratorKind::Ninja);
    let graph = graph(&project, "Debug", "");
    let mut result = GenerationResult {
        configs: vec![graph.config.clone()],
        graphs: vec![graph],
        ..GenerationResult::default()
    };
    let listfile = project.dir.join("CMakeLists.txt");
    result.metadata.listfiles = vec![path::from_native(&listfile)];
    let info = generate_single_config_with_manifest_info(&result, &project.host, &build, &model)?;

    let mtime = |file: &Path| project.host.metadata(file, Follow::Yes).map(|m| m.mtime);
    let edit_listfile = || -> Result<_, Box<dyn std::error::Error>> {
        // A real edit gets the current time, which the fake CMake can pass.
        project.host.sleep(Duration::from_millis(20));
        project.write("CMakeLists.txt", b"project(NinjaTest C)\n# Changed\n");
        Ok(mtime(&listfile)?)
    };
    // Ninja adds `build.ninja` to its log only when it runs the rerun edge.
    project.run(&build, "ninja", &[]);
    edit_listfile()?;
    project.run(&build, "ninja", &[]);

    let edited = edit_listfile()?;
    let dirty = project.run(&build, "ninja", &["-n"]).stdout;
    assert!(
        String::from_utf8_lossy(&dirty).contains("Re-running CMake"),
        "the edit must make the rerun edge dirty"
    );
    refresh_after_skip(&project.host, &build, &info)?;
    assert_eq!(
        project.run(&build, "ninja", &["-n"]).stdout,
        b"ninja: no work to do.\n"
    );

    let refreshed = mtime(&build.join("build.ninja"))?;
    assert!(refreshed >= edited);
    let log = project
        .host
        .read(&build.join(".ninja_log"), ReadRange::All { limit: 1 << 20 })?;
    let logged = String::from_utf8(log)?
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').skip(2);
            let time = fields.next()?;
            (fields.next()? == "build.ninja").then(|| time.parse::<i64>())
        })
        .next_back()
        .ok_or("no log entry for build.ninja")??;
    assert_eq!(
        logged,
        refreshed.secs * 1_000_000_000 + i64::from(refreshed.nanos)
    );
    Ok(())
}

#[test]
fn ninja_builds_the_requested_configuration_and_default() {
    let project = Project::new();
    let build = project.dir.join("build");
    let graphs = vec![
        graph(&project, "Debug", "Debug/"),
        graph(&project, "Release", "Release/"),
    ];
    let mut result = GenerationResult {
        configs: graphs.iter().map(|graph| graph.config.clone()).collect(),
        graphs,
        ..GenerationResult::default()
    };
    result.metadata.listfiles = vec![path::from_native(&project.dir.join("CMakeLists.txt"))];
    generate_multi_config(&result, &project.host, &build).unwrap_or_else(|error| panic!("{error}"));
    project.run(
        &build,
        "ninja",
        &["-f", "build-Release.ninja", "app:Release", "-j", "2"],
    );
    assert_eq!(
        project.run(&build, "./Release/app", &[]).stdout,
        b"answer=42\n"
    );
    assert!(
        project
            .host
            .metadata(&build.join("Debug/app"), Follow::Yes)
            .is_err()
    );

    project.run(&build, "ninja", &["-j", "2"]);
    assert_eq!(
        project.run(&build, "./Debug/app", &[]).stdout,
        b"answer=42\n"
    );
    project.run(
        &build,
        "ninja",
        &["-f", "build-Release.ninja", "clean:Release"],
    );
    assert!(
        project
            .host
            .metadata(&build.join("Release/app"), Follow::Yes)
            .is_err()
    );
    assert!(
        project
            .host
            .metadata(&build.join("Debug/app"), Follow::Yes)
            .is_ok()
    );
}

fn c_target(name: &str, kind: TargetKind, source: &str) -> Target {
    let mut target = Target::new(
        name.into(),
        kind,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target
        .sources
        .push(BT::new(source.into(), Default::default()));
    target
}

#[test]
fn ninja_builds_an_executable_whose_output_name_matches_its_library()
-> Result<(), Box<dyn std::error::Error>> {
    let project = Project::new();
    let build = project.dir.join("build");
    let mut model = ProjectModel::default();
    model.set_root_dirs(path::from_native(&project.dir), path::from_native(&build));
    model.generator = Some(GeneratorKind::Ninja);
    model
        .dir_mut(DirId::ROOT)
        .vars
        .insert("CMAKE_C_COMPILER".into(), "cc".into());
    model.add_target(c_target(
        "sqlite3",
        TargetKind::StaticLibrary,
        "lib source$.c",
    ))?;
    let mut shell = c_target("sqlite_shell", TargetKind::Executable, "main.c");
    shell.props.set("OUTPUT_NAME".into(), "sqlite3".into());
    shell.usage.link_libraries = Some(vec![LinkItem {
        opens_lookup_scope: false,
        closes_lookup_scope: false,
        scope: None,
        text: BT::new("sqlite3".into(), Default::default()),
        lookup_dir: DirId::ROOT,
    }]);
    model.add_target(shell)?;
    let mut check = CustomCommand::new(
        DirId::ROOT,
        CustomCommandKind::Output,
        Default::default(),
        Default::default(),
    );
    check
        .outputs
        .push(BT::new("check".into(), Default::default()));
    check
        .depends
        .push(BT::new("sqlite_shell".into(), Default::default()));
    check.verbatim = true;
    check
        .command_lines
        .push(vec!["sh".into(), "-c".into(), "./sqlite3 > check".into()]);
    model.add_command(check)?;
    // Attach a utility target so `check` is referenced by the build graph
    // (CMake does not emit Ninja edges for unreferenced `add_custom_command(OUTPUT)`).
    let mut run_check_target = Target::new(
        "run_check".into(),
        TargetKind::Utility,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    run_check_target
        .props
        .set("EXCLUDE_FROM_ALL".into(), "1".into());
    let run_check = model.add_target(run_check_target)?;
    let mut run_check_cmd = CustomCommand::new(
        DirId::ROOT,
        CustomCommandKind::Utility(run_check),
        Default::default(),
        Default::default(),
    );
    run_check_cmd
        .depends
        .push(BT::new("check".into(), Default::default()));
    model.add_command(run_check_cmd)?;

    let result = resolve(&model, &project.host, &[])?;
    generate_single_config(&result, &project.host, &build)?;
    project.run(&build, "ninja", &["-j", "2", "sqlite3"]);
    project
        .host
        .metadata(&build.join("libsqlite3.a"), Follow::Yes)?;
    assert_eq!(project.run(&build, "./sqlite3", &[]).stdout, b"answer=42\n");
    assert_eq!(
        project.run(&build, "ninja", &["-j", "2"]).stdout,
        b"ninja: no work to do.\n"
    );

    project.host.remove_file(&build.join("sqlite3"))?;
    project.run(&build, "ninja", &["-j", "2", "check"]);
    assert_eq!(
        project
            .host
            .read(&build.join("check"), ReadRange::All { limit: 64 })?,
        b"answer=42\n"
    );
    Ok(())
}

fn versioned_library_model(
    project: &Project,
    build: &Path,
    generator: GeneratorKind,
) -> Result<ProjectModel, Box<dyn std::error::Error>> {
    let symlink = project.dir.join("symlink-library");
    project.write(
        "symlink-library",
        b"#!/bin/sh\n\
          set -eu\n\
          test \"$1\" = -E\n\
          test \"$2\" = cmake_symlink_library\n\
          ln -sfn \"${3##*/}\" \"$4\"\n\
          ln -sfn \"${4##*/}\" \"$5\"\n",
    );
    project.host.set_permissions(&symlink, 0o700)?;

    let mut model = ProjectModel::default();
    model.set_root_dirs(path::from_native(&project.dir), path::from_native(build));
    model.generator = Some(generator);
    let vars = &mut model.dir_mut(DirId::ROOT).vars;
    vars.insert("CMAKE_C_COMPILER".into(), "cc".into());
    vars.insert("CMAKE_COMMAND".into(), path::from_native(&symlink));
    // The C compiler module sets this flag. The resolver adds no default for it.
    vars.insert(
        "CMAKE_SHARED_LIBRARY_CREATE_C_FLAGS".into(),
        if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        }
        .into(),
    );
    let mut library = c_target("demo", TargetKind::SharedLibrary, "lib source$.c");
    library.props.set("VERSION".into(), "1.2.3".into());
    library.props.set("SOVERSION".into(), "1".into());
    model.add_target(library)?;
    let mut app = c_target("app", TargetKind::Executable, "main.c");
    app.usage.link_libraries = Some(vec![LinkItem {
        opens_lookup_scope: false,
        closes_lookup_scope: false,
        scope: None,
        text: BT::new("demo".into(), Default::default()),
        lookup_dir: DirId::ROOT,
    }]);
    model.add_target(app)?;
    Ok(model)
}

#[test]
fn ninja_links_and_rebuilds_a_versioned_shared_library() -> Result<(), Box<dyn std::error::Error>> {
    let project = Project::new();
    let [file, soname, linker] = if cfg!(target_os = "macos") {
        ["libdemo.1.2.3.dylib", "libdemo.1.dylib", "libdemo.dylib"]
    } else {
        ["libdemo.so.1.2.3", "libdemo.so.1", "libdemo.so"]
    };
    let mut debug = BuildGraph::default().config;
    debug.0 = "Debug".into();
    let mut release = debug.clone();
    release.0 = "Release".into();
    let configs = [debug, release];

    for generator in [GeneratorKind::Ninja, GeneratorKind::NinjaMultiConfig] {
        let build = project.dir.join(generator.name());
        let model = versioned_library_model(&project, &build, generator)?;
        let (entries, prefix, all, clean): (&[&str], &str, &str, &str) = if generator.multi_config()
        {
            let result = resolve(&model, &project.host, &configs)?;
            generate_multi_config(&result, &project.host, &build)?;
            project.run(&build, "ninja", &["-j", "2"]);
            assert_eq!(
                project.run(&build, "./Debug/app", &[]).stdout,
                b"answer=42\n"
            );
            (
                &["-f", "build-Release.ninja"],
                "Release/",
                "all:Release",
                "clean:Release",
            )
        } else {
            let result = resolve(&model, &project.host, &[])?;
            generate_single_config(&result, &project.host, &build)?;
            (&[], "", "all", "clean")
        };

        let args = [entries, &["-j", "2", all]].concat();
        let app = format!("./{prefix}app");
        let output_dir = build.join(prefix);
        project.run(&build, "ninja", &args);
        assert_eq!(project.run(&build, &app, &[]).stdout, b"answer=42\n");
        assert_eq!(
            project.host.read_link(&output_dir.join(soname))?,
            Path::new(file)
        );
        assert_eq!(
            project.host.read_link(&output_dir.join(linker))?,
            Path::new(soname)
        );
        assert_eq!(
            project.run(&build, "ninja", &args).stdout,
            b"ninja: no work to do.\n"
        );

        project.host.remove_file(&output_dir.join(linker))?;
        project.run(&build, "ninja", &args);
        assert_eq!(
            project.host.read_link(&output_dir.join(linker))?,
            Path::new(soname)
        );
        assert_eq!(project.run(&build, &app, &[]).stdout, b"answer=42\n");

        project.run(&build, "ninja", &[entries, &[clean]].concat());
        for output in [file, soname, linker, "app"] {
            assert!(
                project
                    .host
                    .metadata(&output_dir.join(output), Follow::No)
                    .is_err()
            );
        }
        if generator.multi_config() {
            assert!(
                project
                    .host
                    .metadata(&build.join("Debug").join(linker), Follow::Yes)
                    .is_ok()
            );
        }
    }
    Ok(())
}

#[test]
fn ninja_reads_cxx_dyndep_and_builds_a_scanned_unit() -> Result<(), Box<dyn std::error::Error>> {
    use rcmake_resolve::Toolchain;

    let project = Project::new();
    let build = &project.dir;
    let object = BString::from("module state/unit.o");
    let ddi = BString::from("module state/unit.o.ddi");
    let dd = BString::from("module state/CXX.dd");
    let map = BString::from("module state/unit.o.modmap");
    let depfile = BString::from("module state/unit.o.ddi.d");
    let cmake = project.host.env_get(b"RCMAKE_NINJA_TEST_CMAKE");
    project.write(
        "scan.sh",
        br#"set -eu
printf '%s\n' '{"version":1,"revision":0,"rules":[{"primary-output":"module state/unit.o"}]}' > "$1"
printf '%s\n' 'module\ state/unit.o.ddi: main.c' > "$2"
"#,
    );
    let mut result = GenerationResult {
        graphs: vec![BuildGraph {
            steps: vec![
                BuildStep::Scan {
                    lang: "CXX".into(),
                    preprocessed: None,
                    source: "main.c".into(),
                    object: object.clone(),
                    ddi: ddi.clone(),
                    invocation: Invocation {
                        argv: vec!["sh".into(), "scan.sh".into(), ddi.clone(), depfile.clone()],
                        ..Invocation::default()
                    },
                    depfile: Some(depfile),
                },
                BuildStep::Collate {
                    lang: "CXX".into(),
                    target: "demo".into(),
                    ddis: vec![ddi],
                    dd: dd.clone(),
                    modmaps: vec![map.clone()],
                    tdi: "module state/CXXDependInfo.json".into(),
                    depend_info: Box::new(rcmake_resolve::DependInfo::Cxx(Default::default())),
                    modmap_format: Some(rcmake_cxxmodules::ModmapFormat::Clang),
                    implicit_inputs: vec![],
                },
                BuildStep::Compile {
                    byproducts: Vec::new(),
                    compile_input: None,
                    object: object.clone(),
                    source: "main.c".into(),
                    invocation: Invocation {
                        argv: vec![
                            "sh".into(),
                            "-c".into(),
                            "test -f \"$1\" && printf built > \"$2\"".into(),
                            "compile".into(),
                            map,
                            object,
                        ],
                        ..Invocation::default()
                    },
                    depfile: None,
                    modmap: Some("module state/unit.o.modmap".into()),
                    dyndep: Some(dd),
                },
            ],
            targets: vec![GraphTarget {
                name: "demo".into(),
                steps: vec![0, 1, 2],
                in_all: true,
                ..GraphTarget::default()
            }],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    result.metadata.cmake_command.clone_from(&cmake);
    result.metadata.toolchains.insert(
        "CXX".into(),
        Toolchain {
            module_map_format: Some("clang".into()),
            ..Toolchain::default()
        },
    );
    generate_single_config(&result, &project.host, build)?;
    if cmake.is_some() {
        project.run(build, "ninja", &["demo"]);
        assert_eq!(
            project.host.read(
                &build.join("module state/unit.o"),
                ReadRange::All { limit: 1024 }
            )?,
            b"built"
        );
        assert!(
            project
                .host
                .metadata(&build.join("module state/CXXModules.json"), Follow::Yes)
                .is_ok()
        );
        project
            .host
            .remove_file(&build.join("module state/unit.o.modmap"))?;
        project.run(build, "ninja", &["demo"]);
    } else {
        project.write(
            "module state/CXX.dd",
            b"ninja_dyndep_version = 1.0\nbuild module$ state/unit.o: dyndep\n",
        );
        project.run(build, "ninja", &["-n", "demo"]);
    }
    Ok(())
}

#[test]
fn long_posix_link_uses_ordered_response_arguments() {
    long_posix_link_or_archive(false);
}

#[test]
fn batched_archive_keeps_each_shell_command_bounded() {
    long_posix_link_or_archive(true);
}

fn long_posix_link_or_archive(archive: bool) {
    let project = Project::new();
    let root = &project.dir;
    let build = root.join("build space");
    project
        .host
        .create_dir_all(&build)
        .expect("create build directory");
    let write = |name: &str, content: &[u8]| {
        project
            .host
            .write(&root.join(name), content, WriteMode::Truncate)
            .expect("write source");
    };
    let run = |program, args: &[&str]| {
        String::from_utf8(project.run(&build, program, args).stdout).expect("read command output")
    };
    write("empty.c", b"/* Empty translation unit. */\n");
    write("main.c", b"int main(void) { return 0; }\n");
    run("cc", &["-c", "../empty.c", "-o", "empty.o"]);
    let bytes = project
        .host
        .read(&build.join("empty.o"), ReadRange::All { limit: 64 * 1024 })
        .expect("read object");
    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    model.set_root_dirs(path::from_native(root), path::from_native(&build));
    for (key, value) in [
        ("CMAKE_COMMAND", "cmake"),
        ("CMAKE_C_COMPILER", "cc"),
        ("CMAKE_AR", "ar"),
        ("CMAKE_RANLIB", "ranlib"),
    ] {
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert(key.into(), value.into());
    }
    let kind = if archive {
        TargetKind::StaticLibrary
    } else {
        TargetKind::Executable
    };
    let mut target = Target::new(
        "long_input".into(),
        kind,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target
        .sources
        .push(BT::new("main.c".into(), Default::default()));
    const COUNT: usize = 680;
    let mut last = String::new();
    let mut total = 0;
    for index in 0..COUNT {
        last = format!("object {index:04} $ '.{}.o", "p".repeat(186));
        let path = build.join(&last);
        project
            .host
            .write(&path, &bytes, WriteMode::Truncate)
            .expect("write object");
        total += last.len();
        target
            .sources
            .push(BT::new(path::from_native(&path), Default::default()));
    }
    assert!(total > 128 * 1024);
    model.add_target(target).expect("add target");
    let result = resolve(&model, &project.host, &[]).expect("resolve model");
    rcmake_gen_ninja::generate_single_config_with_model(&result, &project.host, &build, &model)
        .expect("generate build files");
    let stdout = run("ninja", &["-j2"]);
    assert!(!stdout.is_empty());
    if archive {
        let members = run("ar", &["t", "liblong_input.a"]);
        assert_eq!(
            members
                .lines()
                .filter(|member| !member.starts_with("__.SYMDEF"))
                .count(),
            COUNT + 1
        );
        assert!(members.lines().any(|member| member == last));
    } else {
        run("./long_input", &[]);
    }
    let output = if archive {
        "liblong_input.a"
    } else {
        "long_input"
    };
    let before = project
        .host
        .metadata(&build.join(output), Follow::Yes)
        .expect("read output")
        .mtime;
    run("ninja", &["-j2"]);
    let after = project
        .host
        .metadata(&build.join(output), Follow::Yes)
        .expect("read output again")
        .mtime;
    assert_eq!(before, after);
}

#[cfg(unix)]
#[test]
fn ninja_one_step_swift_mixed_target_has_clean_noop_second_build()
-> Result<(), Box<dyn std::error::Error>> {
    let project = Project::new();
    let src = project.dir.join("src");
    let build = project.dir.join("build");
    project.host.create_dir_all(&src)?;
    project.host.create_dir_all(&build)?;
    project.host.write(
        &src.join("main.swift"),
        b"public func greet() {}\n",
        WriteMode::Truncate,
    )?;
    project.host.write(
        &src.join("helper.c"),
        b"int helper(void) { return 42; }\n",
        WriteMode::Truncate,
    )?;
    // Fake C compiler and one-step Swift driver that create every declared output
    // (including objects mapped by -output-file-map).
    let fake_cc = project.dir.join("fake-cc.sh");
    project.host.write(
        &fake_cc,
        b"#!/bin/sh\nset -eu\nout=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then out=\"$2\"; shift 2; else shift; fi\ndone\nmkdir -p \"$(dirname \"$out\")\"\nprintf 'obj' > \"$out\"\n",
        WriteMode::Truncate,
    )?;
    project.host.set_permissions(&fake_cc, 0o755)?;
    let fake_swiftc = project.dir.join("fake-swiftc.sh");
    project.host.write(
        &fake_swiftc,
        b"#!/bin/sh\nset -eu\nout=\"\"\nmod=\"\"\nmap=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -o) out=\"$2\"; shift 2 ;;\n    -emit-module-path) mod=\"$2\"; shift 2 ;;\n    -output-file-map) map=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nmkdir -p \"$(dirname \"$out\")\"\nprintf 'lib' > \"$out\"\nif [ -n \"$mod\" ]; then mkdir -p \"$(dirname \"$mod\")\"; printf 'mod' > \"$mod\"; fi\nif [ -n \"$map\" ]; then\n  sed -n 's/.*\"object\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$map\" | while IFS= read -r obj; do\n    mkdir -p \"$(dirname \"$obj\")\"\n    printf 'swiftobj' > \"$obj\"\n  done\nfi\n",
        WriteMode::Truncate,
    )?;
    project.host.set_permissions(&fake_swiftc, 0o755)?;

    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    model.set_root_dirs(path::from_native(&src), path::from_native(&build));
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "C;Swift".into());
    let vars = &mut model.dir_mut(DirId::ROOT).vars;
    vars.insert("CMAKE_SKIP_INSTALL_RULES".into(), "ON".into());
    vars.insert("CMAKE_C_COMPILER".into(), path::from_native(&fake_cc));
    vars.insert("CMAKE_C_SOURCE_FILE_EXTENSIONS".into(), "c".into());
    vars.insert(
        "CMAKE_C_COMPILE_OBJECT".into(),
        "<CMAKE_C_COMPILER> -c <SOURCE> -o <OBJECT>".into(),
    );
    vars.insert(
        "CMAKE_Swift_COMPILER".into(),
        path::from_native(&fake_swiftc),
    );
    vars.insert("CMAKE_Swift_LINKER_PREFERENCE".into(), "50".into());
    vars.insert("CMAKE_Swift_SOURCE_FILE_EXTENSIONS".into(), "swift".into());
    vars.insert("CMAKE_Swift_COMPILE_OBJECT".into(), ":".into());
    vars.insert(
        "CMAKE_Swift_CREATE_SHARED_LIBRARY".into(),
        "<CMAKE_Swift_COMPILER> -emit-library -o <TARGET> -emit-module-path <SWIFT_MODULE> <FLAGS> <SWIFT_SOURCES>".into(),
    );
    let mut lib = Target::new(
        "mixed".into(),
        TargetKind::SharedLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    lib.sources
        .push(BT::new("main.swift".into(), Default::default()));
    lib.sources
        .push(BT::new("helper.c".into(), Default::default()));
    model.add_target(lib)?;

    let result = resolve(&model, &project.host, &[])?;
    rcmake_gen_ninja::generate_single_config_with_model(&result, &project.host, &build, &model)?;
    project
        .host
        .write(&build.join("cmake_install.cmake"), b"", WriteMode::Truncate)?;
    let build_ninja = String::from_utf8(project.host.read(
        &build.join("build.ninja"),
        rcmake_host::ReadRange::All { limit: 1 << 20 },
    )?)?;
    assert!(
        !build_ninja.contains(": COMPILE ") || !build_ninja.contains("main.swift.o: COMPILE"),
        "{build_ninja}"
    );
    assert!(
        project
            .host
            .metadata(
                &build.join("CMakeFiles/mixed.dir/output-file-map.json"),
                Follow::No
            )
            .is_ok()
    );

    project.run(&build, "ninja", &["-j", "1"]);
    assert!(
        project
            .host
            .metadata(&build.join("CMakeFiles/mixed.dir/main.swift.o"), Follow::No)
            .is_ok()
    );
    assert!(
        project
            .host
            .metadata(&build.join("mixed.swiftmodule"), Follow::No)
            .is_ok()
    );
    assert_eq!(
        project.run(&build, "ninja", &["-j", "1"]).stdout,
        b"ninja: no work to do.\n"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn ninja_one_step_swift_exported_executable_uses_export_rule_and_is_noop_on_second_build()
-> Result<(), Box<dyn std::error::Error>> {
    let project = Project::new();
    let src = project.dir.join("src");
    let build = project.dir.join("build");
    project.host.create_dir_all(&src)?;
    project.host.create_dir_all(&build)?;
    project.host.write(
        &src.join("main.swift"),
        b"public func entry() {}\n",
        WriteMode::Truncate,
    )?;
    let fake_swiftc = project.dir.join("fake-swiftc.sh");
    project.host.write(
        &fake_swiftc,
        b"#!/bin/sh\nset -eu\nout=\"\"\nmod=\"\"\nmap=\"\"\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    -o) out=\"$2\"; shift 2 ;;\n    -emit-module-path) mod=\"$2\"; shift 2 ;;\n    -output-file-map) map=\"$2\"; shift 2 ;;\n    *) shift ;;\n  esac\ndone\nmkdir -p \"$(dirname \"$out\")\"\nprintf 'exe' > \"$out\"\nif [ -n \"$mod\" ]; then mkdir -p \"$(dirname \"$mod\")\"; printf 'mod' > \"$mod\"; fi\nif [ -n \"$map\" ]; then\n  sed -n 's/.*\"object\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$map\" | while IFS= read -r obj; do\n    mkdir -p \"$(dirname \"$obj\")\"\n    printf 'swiftobj' > \"$obj\"\n  done\nfi\n",
        WriteMode::Truncate,
    )?;
    project.host.set_permissions(&fake_swiftc, 0o755)?;

    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::Ninja);
    model.set_root_dirs(path::from_native(&src), path::from_native(&build));
    model
        .global
        .props
        .set("ENABLED_LANGUAGES".into(), "Swift".into());
    let vars = &mut model.dir_mut(DirId::ROOT).vars;
    vars.insert("CMAKE_SKIP_INSTALL_RULES".into(), "ON".into());
    vars.insert(
        "CMAKE_Swift_COMPILER".into(),
        path::from_native(&fake_swiftc),
    );
    vars.insert("CMAKE_Swift_SOURCE_FILE_EXTENSIONS".into(), "swift".into());
    vars.insert("CMAKE_Swift_COMPILE_OBJECT".into(), ":".into());
    vars.insert(
        "CMAKE_Swift_LINK_EXECUTABLE".into(),
        "<CMAKE_Swift_COMPILER> -emit-executable -o <TARGET> <FLAGS> <SWIFT_SOURCES>".into(),
    );
    vars.insert(
        "CMAKE_Swift_LINK_EXECUTABLE_WITH_EXPORTS".into(),
        "<CMAKE_Swift_COMPILER> -emit-executable -o <TARGET> <FLAGS> <SWIFT_SOURCES> -emit-module -emit-module-path <SWIFT_MODULE>".into(),
    );
    let mut exported = Target::new(
        "exported_app".into(),
        TargetKind::Executable,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    exported.props.set("ENABLE_EXPORTS".into(), "ON".into());
    exported
        .sources
        .push(BT::new("main.swift".into(), Default::default()));
    model.add_target(exported)?;

    let mut plain = Target::new(
        "plain_app".into(),
        TargetKind::Executable,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    plain
        .sources
        .push(BT::new("main.swift".into(), Default::default()));
    model.add_target(plain)?;

    let result = resolve(&model, &project.host, &[])?;
    rcmake_gen_ninja::generate_single_config_with_model(&result, &project.host, &build, &model)?;
    project
        .host
        .write(&build.join("cmake_install.cmake"), b"", WriteMode::Truncate)?;

    let build_ninja = String::from_utf8(project.host.read(
        &build.join("build.ninja"),
        rcmake_host::ReadRange::All { limit: 1 << 20 },
    )?)?;
    assert!(
        build_ninja.contains("exported_app.swiftmodule"),
        "{build_ninja}"
    );
    assert!(
        !build_ninja.contains("plain_app.swiftmodule"),
        "{build_ninja}"
    );

    project.run(&build, "ninja", &["-j", "1"]);
    assert!(
        project
            .host
            .metadata(&build.join("exported_app.swiftmodule"), Follow::No)
            .is_ok()
    );
    assert!(
        project
            .host
            .metadata(&build.join("plain_app.swiftmodule"), Follow::No)
            .is_err()
    );
    assert_eq!(
        project.run(&build, "ninja", &["-j", "1"]).stdout,
        b"ninja: no work to do.\n"
    );
    Ok(())
}

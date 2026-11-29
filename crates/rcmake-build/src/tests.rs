use std::path::Path;
use std::sync::{Arc, Mutex};

use rcmake_host::{FileKind, Follow, PureHost, RunOutput};
use rcmake_resolve::{CustomStep, GraphTarget, LinkKind, LinkStep};

use super::*;

fn invocation(argv: &[&str]) -> Invocation {
    Invocation {
        argv: argv.iter().copied().map(BString::from).collect(),
        ..Invocation::default()
    }
}

fn custom(program: &str) -> BuildStep {
    BuildStep::Custom(CustomStep {
        outputs: vec!["custom/out".into()],
        byproducts: vec!["custom/byproduct/out".into()],
        invocations: vec![invocation(&[program])],
        ..CustomStep::default()
    })
}

fn link(file: &str, invocations: Vec<Invocation>) -> BuildStep {
    BuildStep::Link {
        implicit_inputs: Vec::new(),
        inputs: vec!["obj/main.o".into()],
        step: LinkStep {
            kind: LinkKind::Executable,
            language: "C".into(),
            fragments: Vec::new(),
            output: file.into(),
        },
        invocations,
    }
}

fn target(name: &str, steps: Vec<usize>, depends: Vec<usize>, in_all: bool) -> GraphTarget {
    GraphTarget {
        name: name.into(),
        steps,
        depends,
        in_all,
    }
}

#[test]
fn builds_selected_dependencies_first_and_runs_shared_steps_once() {
    let host = PureHost::default();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let order = calls.clone();
    host.set_command_handler(move |host, request, _| {
        assert_eq!(request.stderr, Output::SharedWithStdout);
        assert!(request.timeout.is_some());
        assert_eq!(request.cwd, Path::new("/work/build"));
        for dir in ["/work/build/custom", "/work/build/custom/byproduct"] {
            assert_eq!(
                host.metadata(Path::new(dir), Follow::No)?.kind,
                FileKind::Dir
            );
        }
        order
            .lock()
            .unwrap()
            .push(request.pipeline[0].program.clone());
        Ok(RunOutput {
            stdout: b"stdout\n".to_vec(),
            stderr: b"stderr\n".to_vec(),
            results: vec![ProcessResult::Exited(0)],
        })
    })
    .unwrap();
    let graph = BuildGraph {
        steps: vec![
            custom("main"),
            custom("dep"),
            custom("common"),
            custom("extra"),
        ],
        targets: vec![
            target("main", vec![0], vec![1, 2], true),
            target("dep", vec![1, 2], vec![2], false),
            target("common", vec![2], vec![], false),
            target("extra", vec![3], vec![], false),
        ],
        ..BuildGraph::default()
    };
    let opts = BuildOptions {
        build_dir: "/work/build".into(),
        ..BuildOptions::default()
    };
    let result = execute(&graph, &host, &opts).unwrap();
    assert_eq!(*calls.lock().unwrap(), ["common", "dep", "main"]);
    assert_eq!(
        result,
        BuildOutcome {
            success: true,
            exit_code: 0,
            steps_run: 3,
            output: b"stdout\nstderr\n".repeat(3).into()
        }
    );

    calls.lock().unwrap().clear();
    let opts = BuildOptions {
        targets: vec!["extra".into(), "dep".into()],
        ..opts
    };
    execute(&graph, &host, &opts).unwrap();
    assert_eq!(*calls.lock().unwrap(), ["extra", "common", "dep"]);
}

#[test]
fn rejects_bad_indices_and_cycles_before_running_steps() {
    let host = PureHost::default();
    let options = BuildOptions::default();
    let mut graph = BuildGraph {
        steps: vec![custom("must-not-run")],
        targets: vec![target("all", vec![0], vec![1], true)],
        ..BuildGraph::default()
    };
    assert_eq!(
        execute(&graph, &host, &options),
        Err(BuildError::InvalidTarget(1))
    );
    graph.targets[0].depends = vec![0];
    assert_eq!(execute(&graph, &host, &options), Err(BuildError::Cycle));
    graph.targets[0].depends.clear();
    graph.targets[0].steps.push(1);
    assert_eq!(
        execute(&graph, &host, &options),
        Err(BuildError::InvalidStep(1))
    );
    let options = BuildOptions {
        targets: vec!["unknown".into()],
        ..options
    };
    assert_eq!(
        execute(&graph, &host, &options),
        Err(BuildError::UnknownTarget("unknown".into()))
    );
}

#[test]
fn uses_argv_and_shell_fallback_and_stops_at_first_failed_invocation() -> Result<(), BuildError> {
    #[cfg(windows)]
    let build_dir = Path::new("C:/work/build");
    #[cfg(not(windows))]
    let build_dir = Path::new("/work/build");
    let host = PureHost::default();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    host.set_command_handler(move |host, request, _| {
        let [command] = request.pipeline.as_slice() else {
            return Err(HostError::unsupported("Expected one command."));
        };
        let shell = command.program == "/bin/sh";
        if shell {
            assert_eq!(command.args, ["-c", "first link"]);
            assert_eq!(request.cwd, build_dir.join("obj"));
            assert_eq!(
                host.metadata(&build_dir.join("bin"), Follow::No)?.kind,
                FileKind::Dir
            );
        } else {
            assert_eq!(command.args, ["arg with spaces"]);
            assert_eq!(
                host.metadata(&build_dir.join("obj"), Follow::No)?.kind,
                FileKind::Dir
            );
        }
        observed
            .lock()
            .map_err(|_| HostError::unsupported("The command log lock is poisoned."))?
            .push(command.program.clone());
        Ok(RunOutput {
            stdout: if shell {
                b"link failed\n".to_vec()
            } else {
                b"compile output\n".to_vec()
            },
            results: vec![ProcessResult::Exited(if shell { 7 } else { 0 })],
            ..RunOutput::default()
        })
    })?;
    let graph = BuildGraph {
        steps: vec![
            BuildStep::Compile {
                byproducts: Vec::new(),
                compile_input: None,
                object: "obj/main.o".into(),
                source: "main.c".into(),
                invocation: invocation(&["compiler", "arg with spaces"]),
                depfile: None,
                modmap: None,
                dyndep: None,
            },
            link(
                "bin/main",
                vec![
                    Invocation {
                        shell: "first link".into(),
                        working_dir: Some("obj".into()),
                        ..Invocation::default()
                    },
                    invocation(&["must-not-run"]),
                ],
            ),
            custom("must-not-run-either"),
        ],
        targets: vec![target("main", vec![0, 1, 2], vec![], true)],
        ..BuildGraph::default()
    };
    let result = execute(
        &graph,
        &host,
        &BuildOptions {
            build_dir: build_dir.into(),
            ..BuildOptions::default()
        },
    )?;
    assert_eq!(
        *calls
            .lock()
            .map_err(|_| HostError::unsupported("The command log lock is poisoned."))?,
        ["compiler", "/bin/sh"]
    );
    assert!(!result.success);
    assert_eq!(result.exit_code, 7);
    assert_eq!(result.steps_run, 2);
    assert_eq!(result.output, "compile output\nlink failed\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn builds_and_links_c_with_native_host() -> Result<(), Box<dyn std::error::Error>> {
    use rcmake_host::{NativeHost, WriteMode};

    let host = NativeHost::new()?;
    let temp = host.run(
        &RunRequest {
            pipeline: vec![CommandSpec {
                program: "mktemp".into(),
                args: vec!["-d".into(), "/tmp/rcmake-build.XXXXXXXX".into()],
            }],
            cwd: "/tmp".into(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(15)),
            tee: false,
            default_error_mode: false,
        },
        &mut |_, _| {},
    )?;
    assert_eq!(temp.results, [ProcessResult::Exited(0)]);
    let work = PathBuf::from(std::str::from_utf8(&temp.stdout)?.trim());
    struct Temp<'a>(&'a dyn Host, &'a Path);
    impl Drop for Temp<'_> {
        fn drop(&mut self) {
            let _ = self.0.remove_dir_all(self.1);
        }
    }
    let _temp = Temp(&host, &work);
    host.write(
        &work.join("main.c"),
        b"int main(void) { return 0; }",
        WriteMode::CreateNew,
    )?;
    let graph = BuildGraph {
        steps: vec![
            BuildStep::Compile {
                byproducts: Vec::new(),
                compile_input: None,
                object: "obj/main.o".into(),
                source: "main.c".into(),
                depfile: None,
                invocation: invocation(&["/usr/bin/cc", "-v", "-c", "main.c", "-o", "obj/main.o"]),
                modmap: None,
                dyndep: None,
            },
            link(
                "bin/main",
                vec![invocation(&["/usr/bin/cc", "obj/main.o", "-o", "bin/main"])],
            ),
        ],
        targets: vec![target("main", vec![0, 1], vec![], true)],
        ..BuildGraph::default()
    };
    let options = BuildOptions {
        build_dir: work.clone(),
        ..BuildOptions::default()
    };
    let outcome = execute(&graph, &host, &options)?;
    assert!(outcome.success, "{}", outcome.output);
    assert!(!outcome.output.is_empty());
    assert_ne!(
        host.metadata(&work.join("bin/main"), Follow::Yes)?.mode & 0o111,
        0
    );
    Ok(())
}

#[test]
fn scans_and_collates_before_compiling_module_providers() -> Result<(), Box<dyn std::error::Error>>
{
    use rcmake_cxxmodules::tdi::read_tdi;
    use rcmake_cxxmodules::{ModmapFormat, ModuleSourceInfo, ModuleVisibility, TargetDependInfo};

    let host = PureHost::default();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = calls.clone();
    host.set_command_handler(move |host, request, _| {
        let command = &request.pipeline[0];
        let file = &command.args[0];
        observed.lock().unwrap().push(file.clone());
        if command.program == "scan" {
            let data = if file == "obj/use.o.ddi" {
                br#"{"version":1,"rules":[{"primary-output":"obj/use.o","requires":[{"logical-name":"math"}]}]}"#.as_slice()
            } else {
                br#"{"version":1,"rules":[{"primary-output":"obj/math.o","provides":[{"logical-name":"math"}]}]}"#
            };
            host.write(&request.cwd.join(path::to_native(file)), data, WriteMode::Truncate)?;
        } else {
            let contents = host.read(&request.cwd.join("obj/CXX.dd"), ReadRange::All { limit: 1024 })?;
            assert!(contents.starts_with(b"ninja_dyndep_version = 1.0"));
            let map = &command.args[1];
            let map = map.strip_prefix(b"@").unwrap();
            let contents = host.read(&request.cwd.join(path::to_native(map)), ReadRange::All { limit: 1024 })?;
            if file == "obj/use.o" {
                assert!(contents.starts_with(br#"-fmodule-file="math=obj/math.pcm""#));
                assert_eq!(host.metadata(&request.cwd.join("obj/math.o"), Follow::Yes)?.kind, FileKind::File);
            }
            host.write(&request.cwd.join(path::to_native(file)), b"object", WriteMode::Truncate)?;
        }
        Ok(RunOutput { results: vec![ProcessResult::Exited(0)], ..RunOutput::default() })
    })?;
    let scan = |source: &str, object: &str, ddi: &str| BuildStep::Scan {
        lang: "CXX".into(),
        preprocessed: None,
        source: source.into(),
        object: object.into(),
        ddi: ddi.into(),
        invocation: invocation(&["scan", ddi]),
        depfile: None,
    };
    let compile = |source: &str, object: &str, map: &str| BuildStep::Compile {
        byproducts: Vec::new(),
        compile_input: None,
        source: source.into(),
        object: object.into(),
        modmap: Some(map.into()),
        invocation: invocation(&["compile", object, &format!("@{map}")]),
        depfile: None,
        dyndep: Some("obj/CXX.dd".into()),
    };
    let graph = BuildGraph {
        steps: vec![
            scan("use.cpp", "obj/use.o", "obj/use.o.ddi"),
            scan("math.cppm", "obj/math.o", "obj/math.o.ddi"),
            BuildStep::Collate {
                lang: "CXX".into(),
                target: "main".into(),
                ddis: vec!["obj/use.o.ddi".into(), "obj/math.o.ddi".into()],
                dd: "obj/CXX.dd".into(),
                modmaps: vec!["obj/use.o.modmap".into(), "obj/math.o.modmap".into()],
                tdi: "obj/CXXDependInfo.json".into(),
                depend_info: Box::new(rcmake_resolve::DependInfo::Cxx(TargetDependInfo {
                    language: "CXX".into(),
                    cxx_modules: BTreeMap::from([(
                        "obj/math.o".into(),
                        ModuleSourceInfo {
                            source: "/work/math.cppm".into(),
                            file_set: "modules".into(),
                            visibility: ModuleVisibility::Public,
                            ..ModuleSourceInfo::default()
                        },
                    )]),
                    ..TargetDependInfo::default()
                })),
                modmap_format: Some(ModmapFormat::Clang),
                implicit_inputs: vec!["obj/CXXDependInfo.json".into()],
            },
            compile("use.cpp", "obj/use.o", "obj/use.o.modmap"),
            compile("math.cppm", "obj/math.o", "obj/math.o.modmap"),
        ],
        targets: vec![target("main", vec![0, 1, 2, 3, 4], vec![], true)],
        ..BuildGraph::default()
    };
    let outcome = execute(
        &graph,
        &host,
        &BuildOptions {
            build_dir: "/work/build".into(),
            ..BuildOptions::default()
        },
    )?;
    assert!(outcome.success);
    assert_eq!(outcome.steps_run, 5);
    assert_eq!(
        *calls.lock().unwrap(),
        ["obj/use.o.ddi", "obj/math.o.ddi", "obj/math.o", "obj/use.o"]
    );
    let tdi = host.read(
        Path::new("/work/build/obj/CXXDependInfo.json"),
        ReadRange::All { limit: 8192 },
    )?;
    assert_eq!(read_tdi(&tdi)?.module_dir, "/work/build/obj");
    let metadata = host.read(
        Path::new("/work/build/obj/CXXModules.json"),
        ReadRange::All { limit: 8192 },
    )?;
    assert_eq!(
        read_modules_json(&metadata)?.modules["math".as_bytes()].bmi,
        "/work/build/obj/math.pcm"
    );
    Ok(())
}

#[test]
fn windows_build_processes_use_argv_and_prepare_side_output_paths() {
    let cwd = Path::new("C:/Probe Build/CMakeFiles/CMakeScratch");
    let host = PureHost::new(cwd.into(), "C:/Program Files/Rcmake/cmake.exe".into());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&calls);
    host.set_command_handler(move |host, request, _| {
        let command = &request.pipeline[0];
        recorded.lock().unwrap().push(command.program.clone());
        for dir in match command.program.as_slice() {
            b"C:/Program Files (x86)/VC Tools/cl.exe" => {
                assert_eq!(
                    command.args,
                    [
                        "/Foobj dir/main.obj",
                        "/Fdobj dir/pdb/",
                        "C:/Source Tree/a'b.cpp"
                    ]
                );
                &["C:/Probe Build/CMakeFiles/CMakeScratch/obj dir/pdb"][..]
            }
            b"C:/Program Files (x86)/VC Tools/link.exe" => {
                assert_eq!(
                    command.args,
                    [
                        "/PDB:C:/Debug Files/bin/main.pdb",
                        "/implib:import lib/main.lib",
                        "obj dir/main.obj"
                    ]
                );
                &[
                    "C:/Debug Files/bin",
                    "C:/Probe Build/CMakeFiles/CMakeScratch/import lib",
                ][..]
            }
            _ => panic!("Unexpected build command."),
        } {
            assert_eq!(
                host.metadata(Path::new(dir), Follow::Yes)?.kind,
                FileKind::Dir
            );
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })
    .unwrap();
    let mut output = Vec::new();
    for args in [
        &[
            "C:/Program Files (x86)/VC Tools/cl.exe",
            "/Foobj dir/main.obj",
            "/Fdobj dir/pdb/",
            "C:/Source Tree/a'b.cpp",
        ][..],
        &[
            "C:/Program Files (x86)/VC Tools/link.exe",
            "/PDB:C:/Debug Files/bin/main.pdb",
            "/implib:import lib/main.lib",
            "obj dir/main.obj",
        ][..],
    ] {
        assert_eq!(
            run(&host, cwd, &invocation(args), true, false, &mut output).unwrap(),
            0
        );
    }
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[test]
fn windows_shell_fragment_runs_from_a_temporary_command_file() -> Result<(), HostError> {
    let host = PureHost::default();
    host.env_set(b"ComSpec", Some(b"C:/Windows/System32/cmd.exe"));
    let script = Arc::new(Mutex::new(PathBuf::new()));
    let observed = Arc::clone(&script);
    let cmd = concat!(
        r#"echo one^&two 100%% | find "a file's contents" > "spaced file""#,
        r#" && link.exe /out:demo.exe "C:\trailing space\" 2>&1"#,
    );
    host.set_command_handler(move |host, request, _| {
        let [tool] = request.pipeline.as_slice() else {
            return Err(HostError::unsupported("Expected one command."));
        };
        assert_eq!(tool.program, "C:/Windows/System32/cmd.exe");
        let name = batch_test_name(&tool.args)?;
        let path = request.cwd.join(path::to_native(name));
        assert_eq!(
            host.read(&path, ReadRange::All { limit: 1024 })?,
            format!("@echo off\r\n{cmd}\r\n").as_bytes()
        );
        *observed
            .lock()
            .map_err(|error| HostError::unsupported(error.to_string()))? = path;
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(9)],
            ..RunOutput::default()
        })
    })?;
    let invocation = Invocation {
        shell: cmd.into(),
        ..Invocation::default()
    };
    assert_eq!(
        run(
            &host,
            Path::new("/work"),
            &invocation,
            true,
            false,
            &mut Vec::new()
        )?,
        9
    );
    let script = script
        .lock()
        .map_err(|error| HostError::unsupported(error.to_string()))?;
    assert_eq!(
        host.metadata(&script, Follow::No).unwrap_err().kind,
        std::io::ErrorKind::NotFound
    );
    Ok(())
}

#[test]
fn windows_compound_rule_uses_comspec_and_preserves_literal_arguments() -> Result<(), HostError> {
    use rcmake_base::shell::quote;

    let host = PureHost::default();
    host.env_set(b"COMSPEC", Some(b"C:/Windows/System32/cmd.exe"));
    host.set_command_handler(|host, request, _| {
        let [tool] = request.pipeline.as_slice() else {
            return Err(HostError::unsupported("Expected one command."));
        };
        assert_eq!(tool.program, "C:/Windows/System32/cmd.exe");
        let path = request.cwd.join(path::to_native(batch_test_name(&tool.args)?));
        assert_eq!(
            host.read(&path, ReadRange::All { limit: 1024 })?,
            concat!(
                "@echo off\r\n",
                r#""C:\MSVC Tools\cl.exe" "C:\100%% complete\\" && link.exe "/PDB:symbol dir\build%%PATH%%.pdb" && echo one^&two"#,
                "\r\n"
            ).as_bytes(),
        );
        assert!(host.metadata(&request.cwd.join("symbol dir"), Follow::Yes)?.kind == rcmake_host::FileKind::Dir);
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let shell = BString::from(format!(
        "{} {} && link.exe {} && echo one^&two",
        quote(br"C:\MSVC Tools\cl.exe"),
        quote(br"C:\100% complete\"),
        quote(br"/PDB:symbol dir\build%PATH%.pdb"),
    ));
    let invocation = Invocation {
        argv: vec!["sh".into(), "-c".into(), shell.clone()],
        shell,
        working_dir: None,
        link_response: None,
    };
    assert_eq!(
        run(
            &host,
            Path::new("/work"),
            &invocation,
            true,
            false,
            &mut Vec::new()
        )?,
        0
    );
    Ok(())
}

#[test]
fn windows_direct_link_moves_objects_from_a_long_nmake_command()
-> Result<(), Box<dyn std::error::Error>> {
    use rcmake_resolve::{LinkResponse, ResponseQuoting, ResponseRole, ResponseSpan};

    let host = PureHost::default();
    let mut system = host.system();
    system.sysname = "Windows".into();
    host.set_system(system)?;
    let objects: Vec<BString> = (0..80)
        .map(|index| format!("objs/object{index:02}.obj").into())
        .collect();
    let prefix = format!("link.exe /comment:{} ", "x".repeat(7000));
    let start = prefix.len();
    let mut shell = BString::from(prefix);
    shell.extend_from_slice(&objects.join(&b' '));
    let end = shell.len();
    let limit = link_response::command_line_limit(b"Windows");
    assert!(end > limit && end - start < limit / 2);
    shell.extend_from_slice(b" @<<\n/out:app.exe\n<<");
    let invocation = Invocation {
        shell,
        link_response: Some(Box::new(LinkResponse {
            flag: "@".into(),
            quoting: ResponseQuoting::Msvc,
            objects: None,
            libraries: None,
            spans: vec![ResponseSpan {
                role: ResponseRole::Objects,
                argv: 2..2 + objects.len(),
                shell: start..end,
            }],
            archive_batch: false,
        })),
        ..Invocation::default()
    };
    let graph = BuildGraph {
        steps: vec![link("app.exe", vec![invocation])],
        targets: vec![target("app", vec![0], Vec::new(), true)],
        ..BuildGraph::default()
    };
    host.set_command_handler(move |host, request, _| {
        use rcmake_resolve::lower::windows_arguments;

        let script = request
            .cwd
            .join(path::to_native(batch_test_name(&request.pipeline[0].args)?));
        let contents = host.read(&script, ReadRange::All { limit: 8192 })?;
        let line = contents
            .strip_prefix(b"@echo off\r\n")
            .ok_or_else(|| HostError::unsupported("Expected a batch script."))?;
        assert!(line.len() < limit);
        let args = windows_arguments(line);
        let [linker, _, object_file, inline_file] = args.as_slice() else {
            return Err(HostError::unsupported("Expected two link response files."));
        };
        assert_eq!(linker, "link.exe");
        let read_response = |arg: &BString| {
            let name = arg
                .strip_prefix(b"@")
                .ok_or_else(|| HostError::unsupported("Expected a response file argument."))?;
            host.read(
                &request.cwd.join(path::to_native(name)),
                ReadRange::All { limit: 4096 },
            )
        };
        assert_eq!(windows_arguments(&read_response(object_file)?), objects);
        assert_eq!(read_response(inline_file)?, b"/out:app.exe\r\n");
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let outcome = execute(&graph, &host, &BuildOptions::default())?;
    assert!(outcome.success);
    assert_eq!(outcome.steps_run, 1);
    Ok(())
}

#[test]
fn windows_nmake_inline_file_becomes_a_response_file() -> Result<(), HostError> {
    use rcmake_base::{ByteSlice, shell::quote};

    let host = PureHost::default();
    host.env_set(b"COMSPEC", Some(b"C:/Windows/System32/cmd.exe"));
    let files = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&files);
    host.set_command_handler(move |host, request, _| {
        let [tool] = request.pipeline.as_slice() else {
            return Err(HostError::unsupported("Expected one command."));
        };
        let script = request
            .cwd
            .join(path::to_native(batch_test_name(&tool.args)?));
        let contents = host.read(&script, ReadRange::All { limit: 4096 })?;
        let line = contents
            .strip_prefix(b"@echo off\r\n")
            .and_then(|line| line.strip_suffix(b"\r\n"))
            .ok_or_else(|| HostError::unsupported("Expected one batch line."))?;
        let (command, response) = line
            .split_once_str(b" @")
            .ok_or_else(|| HostError::unsupported("Expected a response file argument."))?;
        assert_eq!(command, br#""C:/MSVC Tools/cl.exe""#);
        let name = response
            .rsplit_str(b"/")
            .next()
            .ok_or_else(|| HostError::unsupported("Expected a response file name."))?;
        assert!(name.ends_with(b".rsp"));
        let response = request.cwd.join(path::to_native(name));
        assert_eq!(
            host.read(&response, ReadRange::All { limit: 4096 })?,
            concat!(
                r#"/nologo "-DCMAKE_INTDIR=\"Debug\"" "/FoCMakeFiles/t.dir/a b.obj" "#,
                "/FdCMakeFiles/t.dir/ -c a.c\r\n",
            )
            .as_bytes(),
        );
        assert!(
            host.metadata(&request.cwd.join("CMakeFiles").join("t.dir"), Follow::Yes)?
                .kind
                == FileKind::Dir
        );
        observed
            .lock()
            .map_err(|error| HostError::unsupported(error.to_string()))?
            .extend([script, response]);
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let shell = BString::from(format!(
        "{} @<<\n /nologo {} {} /FdCMakeFiles/t.dir/ -c a.c\n<<",
        quote(b"C:/MSVC Tools/cl.exe"),
        quote(br#"-DCMAKE_INTDIR="Debug""#),
        quote(b"/FoCMakeFiles/t.dir/a b.obj"),
    ));
    let invocation = Invocation {
        argv: vec!["sh".into(), "-c".into(), shell.clone()],
        shell,
        working_dir: None,
        link_response: None,
    };
    assert_eq!(
        run(
            &host,
            Path::new("/work"),
            &invocation,
            true,
            false,
            &mut Vec::new()
        )?,
        0
    );
    let files = files
        .lock()
        .map_err(|error| HostError::unsupported(error.to_string()))?;
    assert_eq!(files.len(), 2);
    for file in files.iter() {
        assert_eq!(
            host.metadata(file, Follow::No).unwrap_err().kind,
            std::io::ErrorKind::NotFound
        );
    }
    Ok(())
}

#[test]
fn windows_native_inline_file_preserves_arguments_and_prepares_pdb_directory()
-> Result<(), HostError> {
    let host = PureHost::default();
    host.create_dir_all(Path::new("/work"))?;
    let arguments = br#" /nologo /Fd"pdb dir/O'Brien/compiler.pdb" /c a.c"#;
    host.set_command_handler(move |host, request, _| {
        let files = file_names(host, &request.cwd)?;
        let response = files
            .iter()
            .find(|name| name.ends_with(".rsp"))
            .ok_or_else(|| HostError::unsupported("Expected an inline response file."))?;
        assert_eq!(
            host.read(&request.cwd.join(response), ReadRange::All { limit: 4096 })?,
            [arguments.as_slice(), b"\r\n"].concat(),
        );
        assert_eq!(
            host.metadata(&request.cwd.join("pdb dir/O'Brien"), Follow::Yes)?
                .kind,
            FileKind::Dir,
        );
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let invocation = Invocation {
        shell: [b"cl.exe @<<\n".as_slice(), arguments, b"\n<<"]
            .concat()
            .into(),
        ..Invocation::default()
    };
    assert_eq!(
        run(
            &host,
            Path::new("/work"),
            &invocation,
            true,
            false,
            &mut Vec::new()
        )?,
        0
    );
    assert!(file_names(&host, Path::new("/work"))?.is_empty());
    Ok(())
}

fn batch_test_name(args: &[BString]) -> Result<&[u8], HostError> {
    let [defaults, expansion, execute, script] = args else {
        return Err(HostError::unsupported(
            "Expected the batch command arguments.",
        ));
    };
    assert_eq!(
        [defaults.as_slice(), expansion, execute],
        [b"/D".as_slice(), b"/V:OFF", b"/C"]
    );
    script
        .strip_prefix(b".\\")
        .ok_or_else(|| HostError::unsupported("Expected a relative batch file path."))
}

/// Names of the files in `dir`, sorted.
fn file_names(host: &dyn Host, dir: &Path) -> Result<Vec<String>, HostError> {
    let mut names: Vec<String> = host
        .read_dir(dir)?
        .into_iter()
        .filter(|entry| entry.kind == FileKind::File)
        .map(|entry| String::from_utf8_lossy(&entry.name).into_owned())
        .collect();
    names.sort();
    Ok(names)
}

/// Run the lowered Windows rule `shell` in `/work`. The command handler
/// records the files in `/work` and their contents while the command runs.
fn run_lowered_windows_rule(
    host: &PureHost,
    shell: &str,
    stop: bool,
) -> Result<Vec<(String, Vec<u8>)>, HostError> {
    host.env_set(b"COMSPEC", Some(b"C:/Windows/System32/cmd.exe"));
    host.create_dir_all(Path::new("/work"))?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    host.set_command_handler(move |host, request, _| {
        let mut files = Vec::new();
        for name in file_names(host, &request.cwd)? {
            let contents = host.read(&request.cwd.join(&name), ReadRange::All { limit: 4096 })?;
            files.push((name, contents));
        }
        *record
            .lock()
            .map_err(|error| HostError::unsupported(error.to_string()))? = files;
        if stop {
            std::panic::resume_unwind(Box::new("the command handler stops"));
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let invocation = Invocation {
        argv: vec!["sh".into(), "-c".into(), shell.into()],
        shell: shell.into(),
        working_dir: None,
        link_response: None,
    };
    let code = run(
        host,
        Path::new("/work"),
        &invocation,
        true,
        false,
        &mut Vec::new(),
    )?;
    assert_eq!(code, 0);
    let seen = seen
        .lock()
        .map_err(|error| HostError::unsupported(error.to_string()))?
        .clone();
    Ok(seen)
}

#[test]
fn windows_nmake_keep_markers_select_the_inline_files_that_stay() -> Result<(), HostError> {
    let host = PureHost::default();
    let seen = run_lowered_windows_rule(
        &host,
        "tool.exe @<<  \t\n/a\n<<KEEP && tool.exe @<<\n/b\n<<nokeep && tool.exe @<<named.rsp\n/c\n<<",
        false,
    )?;
    let contents = |wanted: &[u8]| {
        seen.iter()
            .filter(|(_, contents)| contents.as_slice() == wanted)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };
    let kept = contents(b"/a\r\n");
    let [kept_name] = kept.as_slice() else {
        return Err(HostError::unsupported(format!(
            "Expected one /a file: {seen:?}"
        )));
    };
    assert!(kept_name.ends_with(".rsp"), "{kept_name}");
    assert_eq!(contents(b"/b\r\n").len(), 1, "{seen:?}");
    assert_eq!(contents(b"/c\r\n"), ["named.rsp"]);
    let script = seen
        .iter()
        .find(|(name, _)| name.ends_with(".cmd"))
        .ok_or_else(|| HostError::unsupported("Expected the batch script."))?;
    let script = String::from_utf8_lossy(&script.1);
    assert!(script.contains("tool.exe @named.rsp"), "{script}");
    assert!(!script.to_ascii_uppercase().contains("KEEP"), "{script}");
    // Only the file of the `<<KEEP` block stays after the command.
    assert_eq!(
        file_names(&host, Path::new("/work"))?,
        std::slice::from_ref(kept_name)
    );
    Ok(())
}

#[test]
fn windows_nmake_inline_opener_keeps_the_arguments_after_it() -> Result<(), HostError> {
    let host = PureHost::default();
    let seen = run_lowered_windows_rule(&host, "tool.exe @<< /quiet\n/a\n<<", false)?;
    let script = seen
        .iter()
        .find(|(name, _)| name.ends_with(".cmd"))
        .ok_or_else(|| HostError::unsupported("Expected the batch script."))?;
    let script = String::from_utf8_lossy(&script.1);
    let response = seen
        .iter()
        .find(|(name, contents)| name.ends_with(".rsp") && contents == b"/a\r\n")
        .ok_or_else(|| HostError::unsupported(format!("Expected the /a file: {seen:?}")))?;
    let command = script.lines().nth(1).unwrap_or_default();
    assert!(
        command.starts_with("tool.exe @") && command.ends_with(&format!("{} /quiet", response.0)),
        "{script}"
    );
    Ok(())
}

#[test]
fn windows_named_inline_file_never_truncates_through_a_link() -> Result<(), HostError> {
    let host = PureHost::default();
    host.env_set(b"COMSPEC", Some(b"C:/Windows/System32/cmd.exe"));
    host.create_dir_all(Path::new("/work"))?;
    let target = Path::new("/secret/target.txt");
    host.seed_file(target, b"keep")?;
    host.symlink(target, Path::new("/work/named.rsp"))?;
    host.set_command_handler(|_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    let shell = "tool.exe @<<named.rsp\n/c\n<<";
    let invocation = Invocation {
        argv: vec!["sh".into(), "-c".into(), shell.into()],
        shell: shell.into(),
        working_dir: None,
        link_response: None,
    };
    let error = run(
        &host,
        Path::new("/work"),
        &invocation,
        true,
        false,
        &mut Vec::new(),
    )
    .expect_err("a linked inline file must stop the command");
    assert_eq!(error.kind, std::io::ErrorKind::InvalidInput, "{error:?}");
    assert_eq!(host.read(target, ReadRange::All { limit: 64 })?, b"keep");
    assert_eq!(
        host.metadata(Path::new("/work/named.rsp"), Follow::No)?
            .kind,
        FileKind::Symlink
    );
    Ok(())
}

#[test]
fn windows_named_inline_file_refuses_a_linked_parent_before_writing() -> Result<(), HostError> {
    let host = PureHost::default();
    let cwd = Path::new("/work");
    let target = Path::new("/outside");
    let sentinel = target.join("nested/named.rsp");
    host.seed_file(&sentinel, b"keep")?;
    host.symlink(target, &cwd.join("parent"))?;

    let result = windows::shell_command(
        &host,
        cwd,
        &[],
        windows::BatchRule::Native(b"tool.exe @<<parent/nested/named.rsp\n/c\n<<"),
        &mut HashSet::new(),
    );
    let Err(error) = result else {
        panic!("The write must reject a linked parent.");
    };
    assert_eq!(error.kind, std::io::ErrorKind::InvalidInput);
    assert_eq!(error.path, Some(cwd.join("parent")));
    assert_eq!(host.read_regular(&sentinel, 64)?, b"keep");
    Ok(())
}

#[test]
fn windows_named_inline_file_refuses_a_parent_replaced_with_a_link_during_cleanup()
-> Result<(), HostError> {
    let host = PureHost::default();
    let cwd = Path::new("/work");
    let parent = cwd.join("parent");
    let target = Path::new("/outside");
    let sentinel = target.join("nested/named.rsp");
    host.seed_file(&sentinel, b"keep")?;
    host.create_dir_all(&parent.join("nested"))?;

    let (_, files) = windows::shell_command(
        &host,
        cwd,
        &[],
        windows::BatchRule::Native(b"tool.exe @<<parent/nested/named.rsp\n/c\n<<"),
        &mut HashSet::new(),
    )?;
    assert_eq!(
        host.read_regular(&parent.join("nested/named.rsp"), 64)?,
        b"/c\r\n"
    );
    host.rename(&parent, &cwd.join("moved"))?;
    host.symlink(target, &parent)?;

    let error = files
        .remove()
        .expect_err("Cleanup must reject a linked parent.");
    assert_eq!(error.kind, std::io::ErrorKind::InvalidInput);
    assert_eq!(error.path, Some(parent));
    assert_eq!(host.read_regular(&sentinel, 64)?, b"keep");
    Ok(())
}

#[test]
fn windows_named_inline_file_accepts_a_link_above_the_working_directory() -> Result<(), HostError> {
    let host = PureHost::default();
    let target = Path::new("/actual");
    let cwd = Path::new("/work/alias/build");
    let inline = target.join("build/nested/named.rsp");
    host.create_dir_all(&target.join("build/nested"))?;
    host.symlink(target, Path::new("/work/alias"))?;

    let (_, files) = windows::shell_command(
        &host,
        cwd,
        &[],
        windows::BatchRule::Native(b"tool.exe @<<nested/named.rsp\n/c\n<<"),
        &mut HashSet::new(),
    )?;
    assert_eq!(host.read_regular(&inline, 64)?, b"/c\r\n");
    files.remove()?;
    assert_eq!(
        host.metadata(&inline, Follow::No).unwrap_err().kind,
        std::io::ErrorKind::NotFound
    );
    Ok(())
}

#[test]
fn windows_named_inline_file_reports_an_invalid_parent() -> Result<(), HostError> {
    let host = PureHost::default();
    host.seed_file(Path::new("/work/parent"), b"keep")?;
    let error = run_lowered_windows_rule(&host, "tool.exe @<<parent/named.rsp\n/c\n<<", false)
        .expect_err("The inline file requires a parent directory.");
    assert_eq!(error.kind, std::io::ErrorKind::NotADirectory);
    assert_eq!(host.read_regular(Path::new("/work/parent"), 64)?, b"keep");
    Ok(())
}

#[test]
fn windows_inline_files_go_away_when_the_command_panics() -> Result<(), HostError> {
    let host = PureHost::default();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_lowered_windows_rule(&host, "tool.exe @<<\n/a\n<<", true)
    }));
    assert!(outcome.is_err(), "The command handler must stop the run.");
    assert_eq!(file_names(&host, Path::new("/work"))?, Vec::<String>::new());
    Ok(())
}

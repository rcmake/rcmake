use std::path::Path;
use std::time::Duration;

use rcmake_host::{Follow, PureHost, ReadRange};
use rcmake_resolve::{CustomStep, GraphTarget, Invocation};

use super::*;

fn invocation(shell: &str) -> Invocation {
    Invocation {
        shell: shell.into(),
        ..Invocation::default()
    }
}

fn graph_target(name: &str, steps: Vec<usize>, depends: Vec<usize>, in_all: bool) -> GraphTarget {
    GraphTarget {
        name: name.into(),
        steps,
        depends,
        in_all,
    }
}

fn read(host: &dyn Host, path: &Path) -> String {
    let contents = host
        .read(path, ReadRange::All { limit: 128 * 1024 })
        .expect("read file");
    String::from_utf8(contents).expect("read UTF-8")
}

#[test]
fn writes_hierarchy_and_escapes_make_and_shell_words() {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/rcmake".into());
    let mut result = GenerationResult {
        graphs: vec![BuildGraph {
            steps: vec![
                BuildStep::Custom(CustomStep {
                    outputs: vec!["generated $/first.h".into(), "generated $/second.h".into()],
                    byproducts: vec!["generated $/byproduct".into()],
                    depends: vec!["input #1.txt".into()],
                    comment: Some("Create $ headers".into()),
                    invocations: vec![Invocation {
                        working_dir: Some("some dir".into()),
                        ..invocation("printf '%s' '$value'")
                    }],
                    depfile: Some("generated $/custom.d".into()),
                    ..CustomStep::default()
                }),
                BuildStep::Compile {
                    byproducts: Vec::new(),
                    compile_input: None,
                    object: "obj $/foo.o".into(),
                    source: "/src/source file.c".into(),
                    invocation: invocation("cc -o 'obj $/foo.o' -c '/src/source file.c'"),
                    depfile: Some("obj $/foo.d".into()),
                    modmap: None,
                    dyndep: None,
                },
            ],
            targets: vec![
                graph_target("tool $", vec![0, 1], vec![1], true),
                graph_target("generator", vec![0], Vec::new(), false),
                graph_target("manual", Vec::new(), Vec::new(), false),
            ],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    result.metadata.listfiles = vec![
        "/src/CMakeLists.txt".into(),
        "/src/config file.cmake".into(),
    ];
    generate_unix_makefiles(&result, &host, root).expect("generate");

    let top = read(&host, &root.join("Makefile"));
    for target in GLOBAL_TARGETS {
        let name = std::str::from_utf8(target).expect("target is ASCII");
        assert!(top.contains(&format!(".PHONY: {name}\n")), "{name}");
    }
    assert!(top.contains(".PHONY: tool\\ $$\n"));
    assert!(top.contains("$(CMAKE_COMMAND) -P cmake_install.cmake"));
    assert!(top.contains("$(CTEST_COMMAND) --force-new-ctest-process"));
    assert!(top.contains("$(CMAKE_COMMAND) -B . -S '/src' --regenerate-during-build"));
    assert!(top.contains(
        "CMakeFiles/rcmake-regenerate.stamp: /src/CMakeLists.txt /src/config\\ file.cmake"
    ));

    let dispatch = read(&host, &root.join("CMakeFiles/Makefile2"));
    assert!(dispatch.contains("all: CMakeFiles/tool\\ $$.dir/all\n"));
    assert!(dispatch.contains("CMakeFiles/tool\\ $$.dir/all: CMakeFiles/generator.dir/all\n"));
    assert!(dispatch.contains("$(MAKE) $(MAKE_SILENT) -f 'CMakeFiles/tool $$.dir/build.make'"));
    let compile = read(&host, &root.join("CMakeFiles/tool $.dir/build.make"));
    assert!(
        compile
            .contains("obj\\ $$/foo.o: /src/source\\ file.c CMakeFiles/tool\\ $$.dir/build.make")
    );
    assert!(compile.contains("mkdir -p -- 'obj $$'"));
    assert!(compile.contains("-include obj\\ $$/foo.d"));
    assert!(compile.contains("rm -f -- 'obj $$/foo.d'"));
    assert!(!compile.contains("Create $$ headers"));
    let custom = read(&host, &root.join("CMakeFiles/generator.dir/build.make"));
    assert!(custom.contains("generated\\ $$/first.h: input\\ \\#1.txt"));
    assert!(custom.contains("generated\\ $$/second.h: generated\\ $$/first.h"));
    assert!(custom.contains("(CDPATH= cd 'some dir' && printf '%s' '$$value')"));
    assert!(custom.contains("'Create $$ headers'"));
    assert!(custom.contains("-include generated\\ $$/custom.d"));
    assert!(custom.contains("rm -f -- 'generated $$/byproduct'"));

    let metadata = host
        .metadata(&root.join("Makefile"), Follow::Yes)
        .expect("metadata");
    host.sleep(Duration::from_secs(1));
    generate_unix_makefiles(&result, &host, root).expect("regenerate");
    let after = host
        .metadata(&root.join("Makefile"), Follow::Yes)
        .expect("metadata");
    assert_eq!(after.mtime, metadata.mtime);

    result.metadata.cmake_command = Some("/tools/rcmake".into());
    generate_with_model(&result, &host, root, &ProjectModel::default())
        .expect("generate with progress");
    let top = read(&host, &root.join("Makefile"));
    assert!(top.contains("cmake_progress_start CMakeFiles 2"));
    let dispatch = read(&host, &root.join("CMakeFiles/Makefile2"));
    assert!(dispatch.contains("--progress-num=1 'Built target tool $$'"));
    assert!(dispatch.contains("--progress-num=2 'Built target generator'"));
}

#[test]
fn rejects_invalid_dependency_before_writing_files() {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/rcmake".into());
    let result = GenerationResult {
        graphs: vec![BuildGraph {
            targets: vec![graph_target("bad", Vec::new(), vec![5], true)],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    assert!(generate_unix_makefiles(&result, &host, root).is_err());
    assert!(host.metadata(&root.join("Makefile"), Follow::Yes).is_err());
}

#[test]
fn custom_commands_without_a_comment_report_their_outputs() {
    let build = if cfg!(windows) { "C:/build" } else { "/build" };
    let step = CustomStep {
        outputs: vec![
            format!("{build}/out/a.h").into(),
            format!("{build}/b.h").into(),
        ],
        ..CustomStep::default()
    };
    assert_eq!(
        plan_step::default_comment(&step, Path::new(build), build.as_bytes()),
        Some("Generating out/a.h, b.h".into())
    );
    let commented = CustomStep {
        comment: Some(String::new().into()),
        ..step.clone()
    };
    assert_eq!(
        plan_step::default_comment(&commented, Path::new(build), build.as_bytes()),
        None
    );
    let symbolic = CustomStep {
        symbolic: true,
        ..step
    };
    assert_eq!(
        plan_step::default_comment(&symbolic, Path::new(build), build.as_bytes()),
        None
    );
}

#[test]
fn target_messages_follow_the_global_property_and_variable() {
    assert!(target_messages(None));
    let mut model = ProjectModel::default();
    assert!(target_messages(Some(&model)));
    model
        .global
        .props
        .set("TARGET_MESSAGES".into(), "OFF".into());
    assert!(!target_messages(Some(&model)));
}

#[test]
fn make_test_depends_on_all_only_if_explicitly_enabled() {
    for (skip, dependency) in [(None, ""), (Some("ON"), ""), (Some("OFF"), " all")] {
        let mut model = ProjectModel::default();
        if let Some(skip) = skip {
            model
                .dir_mut(rcmake_model::DirId::ROOT)
                .vars
                .insert("CMAKE_SKIP_TEST_ALL_DEPENDENCY".into(), skip.into());
        }
        let root = Path::new("/build");
        let host = PureHost::new(root.into(), "/tools/rcmake".into());
        let result = GenerationResult {
            graphs: vec![BuildGraph::default()],
            ..GenerationResult::default()
        };
        generate_with_model(&result, &host, root, &model).expect("Generate Makefiles");
        let makefile = read(&host, &root.join("Makefile"));
        assert!(
            makefile.contains(&format!("\ntest:{dependency}\n")),
            "{makefile}"
        );
    }
}

#[test]
fn subdirectory_makefile_builds_only_the_directory_and_included_children()
-> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/rcmake".into());
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Default::default(),
    )?;
    let child = model.add_directory(
        sub,
        "/src/sub/child".into(),
        "/build/sub/child".into(),
        Default::default(),
    )?;
    let skipped = model.add_directory(
        sub,
        "/src/sub/skipped".into(),
        "/build/sub/skipped".into(),
        Default::default(),
    )?;
    model.dir_mut(skipped).exclude_from_all = true;
    for (dir, name) in [
        (DirId::ROOT, "outside"),
        (sub, "inside"),
        (sub, "manual"),
        (child, "child"),
        (skipped, "skipped"),
    ] {
        let mut target = rcmake_model::Target::new(
            name.into(),
            rcmake_model::TargetKind::Utility,
            rcmake_model::TargetOrigin::Normal,
            dir,
            Default::default(),
            Default::default(),
        );
        if name == "manual" {
            target.props.set("EXCLUDE_FROM_ALL".into(), "ON".into());
        }
        model.add_target(target)?;
    }
    let result = GenerationResult {
        graphs: vec![BuildGraph {
            targets: ["outside", "inside", "manual", "child", "skipped"]
                .map(|name| graph_target(name, Vec::new(), Vec::new(), true))
                .into(),
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    generate_with_model(&result, &host, root, &model)?;
    let wrapper = read(&host, &root.join("sub/Makefile"));
    assert!(
        wrapper.contains("$(MAKE) -C '/build' -f 'Makefile' 'sub/all'"),
        "{wrapper}"
    );
    assert!(wrapper.contains(".PHONY: inside/fast"), "{wrapper}");
    let dispatch = read(&host, &root.join("CMakeFiles/Makefile2"));
    let all = dispatch
        .lines()
        .find(|line| line.starts_with("sub/all:"))
        .ok_or("Missing sub/all.")?;
    assert!(
        all.contains("sub/child/all") && all.contains("inside.dir/all"),
        "{all}"
    );
    for name in ["outside", "manual", "skipped"] {
        assert!(!all.contains(name), "{all}");
    }
    Ok(())
}

#[test]
fn link_event_byproducts_are_cleaned_without_forcing_relink_outputs()
-> Result<(), Box<dyn std::error::Error>> {
    use rcmake_resolve::{LinkKind, LinkStep};

    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/rcmake".into());
    let link_event_byproducts = [(BString::from("app"), vec![BString::from("post.stamp")])]
        .into_iter()
        .collect();
    let result = GenerationResult {
        graphs: vec![BuildGraph {
            steps: vec![BuildStep::Link {
                inputs: vec!["CMakeFiles/app.dir/main.c.o".into()],
                implicit_inputs: Vec::new(),
                step: LinkStep {
                    kind: LinkKind::Executable,
                    language: "C".into(),
                    fragments: Vec::new(),
                    output: "app".into(),
                },
                invocations: vec![
                    invocation("cc -o app CMakeFiles/app.dir/main.c.o"),
                    invocation("cmake -E touch post.stamp"),
                ],
            }],
            targets: vec![graph_target("app", vec![0], Vec::new(), true)],
            link_event_byproducts,
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    generate_unix_makefiles(&result, &host, root)?;
    let build = read(&host, &root.join("CMakeFiles/app.dir/build.make"));
    assert!(
        build.contains("rm -f -- 'post.stamp'") && build.contains("rm -f -- 'app'"),
        "post-build byproducts must be emitted in the target clean rule:\n{build}"
    );
    assert!(
        !build.contains("ifeq ($(wildcard post.stamp),)") && !build.contains("post.stamp: app"),
        "post-build byproducts must not become link step outputs that trigger relinks:\n{build}"
    );
    Ok(())
}

#[test]
fn nmake_dialect_emits_windows_nmake_and_cmd_syntax() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
    let mut model = ProjectModel::default();
    model.set_root_dirs("D:/src (x86)".into(), "/build".into());
    let sub = model.add_directory(
        DirId::ROOT,
        "D:/src (x86)/sub".into(),
        "/build/sub".into(),
        Default::default(),
    )?;
    let target = rcmake_model::Target::new(
        "app".into(),
        rcmake_model::TargetKind::Executable,
        rcmake_model::TargetOrigin::Normal,
        sub,
        Default::default(),
        Default::default(),
    );
    model.add_target(target)?;

    let mut result = GenerationResult {
        graphs: vec![BuildGraph {
            steps: vec![
                BuildStep::Custom(CustomStep {
                    outputs: vec!["generated/first.h".into(), "generated/second.h".into()],
                    depends: vec!["D:/src (x86)/input.txt".into()],
                    comment: Some("Generate headers".into()),
                    invocations: vec![Invocation {
                        argv: vec![
                            "cmake".into(),
                            "-E".into(),
                            "echo".into(),
                            "hello world".into(),
                        ],
                        working_dir: Some("sub dir".into()),
                        ..Invocation::default()
                    }],
                    depfile: Some("generated/custom.d".into()),
                    ..CustomStep::default()
                }),
                BuildStep::Compile {
                    byproducts: Vec::new(),
                    compile_input: None,
                    object: "CMakeFiles/app.dir/main.c.obj".into(),
                    source: "D:/src (x86)/main.c".into(),
                    invocation: invocation("cl /nologo /c \"D:/src (x86)/main.c\""),
                    depfile: Some("CMakeFiles/app.dir/main.c.d".into()),
                    modmap: None,
                    dyndep: None,
                },
            ],
            targets: vec![graph_target("app", vec![0, 1], Vec::new(), true)],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };
    result.metadata.cmake_command = Some("D:/Program Files/CMake/bin/cmake.exe".into());
    result.metadata.listfiles = vec!["D:/src (x86)/CMakeLists.txt".into()];

    generate_nmake_with_model(&result, &host, root, &model)?;

    let top = read(&host, &root.join("Makefile"));
    assert!(top.contains("SHELL = cmd.exe\n"), "{top}");
    assert!(top.contains("!IF \"$(VERBOSE)\" == \"\"\n"), "{top}");
    assert!(top.contains("MAKE_SILENT = /nologo\n"), "{top}");
    assert!(top.contains("!IFNDEF CMAKE_COMMAND\n"), "{top}");
    assert!(
        top.contains("\"D:/Program Files/CMake/bin/cmake.exe\""),
        "{top}"
    );
    assert!(
        top.contains("$(CMAKE_COMMAND) -E touch CMakeFiles/rcmake-regenerate.stamp"),
        "{top}"
    );
    assert!(
        top.contains("@$(CMAKE_COMMAND) -E echo \"... app\""),
        "{top}"
    );
    for forbidden in [
        ".PHONY:",
        ".NOTPARALLEL:",
        "SHELL = /bin/sh",
        "export ",
        "?=",
        "printf ",
    ] {
        assert!(
            !top.contains(forbidden),
            "unexpected GNU Make syntax {forbidden} in Makefile:\n{top}"
        );
    }

    let dispatch = read(&host, &root.join("CMakeFiles/Makefile2"));
    assert!(dispatch.contains("!IFNDEF CMAKE_COMMAND\n"), "{dispatch}");
    assert!(
        dispatch.contains(
            "$(MAKE) $(MAKE_SILENT) -f \"CMakeFiles/app.dir/build.make\" -$(MAKEFLAGS) VERBOSE=$(VERBOSE) \"CMakeFiles/app.dir/all\""
        ),
        "{dispatch}"
    );
    assert!(dispatch.contains("\"Built target app\""), "{dispatch}");
    assert!(!dispatch.contains(".PHONY:"), "{dispatch}");

    let build = read(&host, &root.join("CMakeFiles/app.dir/build.make"));
    assert!(build.contains("\"D:/src (x86)/main.c\""), "{build}");
    assert!(
        build.contains("$(CMAKE_COMMAND) -E make_directory \"generated\""),
        "{build}"
    );
    assert!(
        build.contains("$(CMAKE_COMMAND) -E rm -f \"generated/first.h\""),
        "{build}"
    );
    assert!(
        build.contains("cd /d \"sub dir\" && \"cmake\" \"-E\" \"echo\" \"hello world\""),
        "{build}"
    );
    assert!(
        build.contains("!IF !EXIST(\"generated/second.h\")\n"),
        "{build}"
    );
    assert!(
        build.contains("if not exist \"generated/second.h\" exit /b 1\n"),
        "{build}"
    );
    assert!(
        build.contains(
            "!IF EXIST(\"generated/custom.d\")\n!INCLUDE \"generated/custom.d\"\n!ENDIF\n"
        ),
        "{build}"
    );
    for forbidden in [
        ".PHONY:",
        ".DELETE_ON_ERROR:",
        "mkdir -p",
        "rm -f --",
        "ifeq (",
        "-include ",
        "test -e",
        "CDPATH=",
    ] {
        assert!(
            !build.contains(forbidden),
            "unexpected Unix syntax {forbidden} in build.make:\n{build}"
        );
    }

    let sub_makefile = read(&host, &root.join("sub/Makefile"));
    assert!(
        sub_makefile.contains(
            "cd /d \"/build\" && $(MAKE) $(MAKE_SILENT) -f \"Makefile\" -$(MAKEFLAGS) VERBOSE=$(VERBOSE) \"sub/all\""
        ),
        "{sub_makefile}"
    );
    assert!(!sub_makefile.contains("$(MAKE) -C"), "{sub_makefile}");

    let dir_info = read(
        &host,
        &root.join("CMakeFiles/CMakeDirectoryInformation.cmake"),
    );
    assert!(dir_info.contains("\"NMake Makefiles\""), "{dir_info}");
    assert!(!dir_info.contains("CMAKE_FORCE_UNIX_PATHS"), "{dir_info}");
    Ok(())
}

#[test]
fn nmake_resolves_windows_recipes_and_support_files() -> Result<(), Box<dyn std::error::Error>> {
    use rcmake_model::{
        BT, CacheEntry, CacheType, CustomCommand, CustomCommandKind, GeneratorKind, Target,
        TargetEvent, TargetKind, TargetOrigin, UsageField,
    };

    for (strategy, hello_dir, child_dir, hello_object) in [
        (
            "FULL",
            "CMakeFiles/hello.dir",
            "child dir/CMakeFiles/part.dir",
            "hello.c.obj",
        ),
        (
            "SHORT",
            ".o/75d5d702",
            "child dir/.o/2ac1f0fb",
            "4efa03e1.obj",
        ),
    ] {
        let root = Path::new("/build");
        let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
        let mut model = ProjectModel::default();
        model.generator = Some(GeneratorKind::NMakeMakefiles);
        model.set_root_dirs("/source O'Brien".into(), "/build".into());
        model.cache.insert(
            "CMAKE_INTERMEDIATE_DIR_STRATEGY".into(),
            CacheEntry {
                value: strategy.into(),
                ty: CacheType::String,
                help: Default::default(),
                advanced: false,
                props: Default::default(),
            },
        );
        for (key, value) in [
            ("CMAKE_HOST_SYSTEM_NAME", "Windows"),
            ("CMAKE_SYSTEM_NAME", "Windows"),
            ("CMAKE_C_COMPILER_ID", "MSVC"),
            ("CMAKE_C_COMPILER", r"C:\Program Files\O'Brien\cl.exe"),
            ("CMAKE_COMMAND", "/tools/cmake.exe"),
            ("CMAKE_DEPFILE_FLAGS_C", "-showINCLUDES"),
            ("CMAKE_DEFINE_FLAG", "-D"),
            ("CMAKE_AR", r"C:\Program Files\O'Brien\lib.exe"),
            ("CMAKE_LINKER", r"C:\Program Files\O'Brien\link.exe"),
            ("CMAKE_C_OUTPUT_EXTENSION", ".obj"),
            ("CMAKE_EXECUTABLE_SUFFIX", ".exe"),
            ("CMAKE_STATIC_LIBRARY_PREFIX", ""),
            ("CMAKE_STATIC_LIBRARY_SUFFIX", ".lib"),
            ("CMAKE_C_USE_RESPONSE_FILE_FOR_OBJECTS", "ON"),
            (
                "CMAKE_C_COMPILE_OBJECT",
                "<CMAKE_C_COMPILER> /nologo <DEFINES> <FLAGS> /Fo<OBJECT> /c <SOURCE>",
            ),
            (
                "CMAKE_C_LINK_EXECUTABLE",
                "<CMAKE_LINKER> /out:<TARGET> <OBJECTS>",
            ),
        ] {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert(key.into(), value.into());
        }
        let child = model.add_directory(
            DirId::ROOT,
            "/source O'Brien/sub".into(),
            "/build/child dir".into(),
            Default::default(),
        )?;
        model.dir_mut(child).vars = model.dir(DirId::ROOT).vars.clone();
        model.dir_mut(child).vars.insert(
            "CMAKE_C_COMPILE_OBJECT".into(),
            concat!(
                r#"cd /d "C:\work dir" && cmd /S /C ""C:\tool dir\log.exe" O'Brien";"#,
                "<CMAKE_C_COMPILER> @<<\n /nologo <FLAGS> /Fo<OBJECT> /c <SOURCE>\n<<",
            )
            .into(),
        );
        model.dir_mut(child).vars.insert(
            "CMAKE_C_CREATE_STATIC_LIBRARY".into(),
            "<CMAKE_AR> @<<\n /out:<TARGET> <OBJECTS>\n<<".into(),
        );
        let mut add_target = |name: &str, source: &str, kind, dir| {
            let mut target = Target::new(
                name.into(),
                kind,
                TargetOrigin::Normal,
                dir,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new(source.into(), Default::default()));
            if dir == DirId::ROOT {
                target.usage.push(
                    UsageField::CompileDefinitions,
                    BT::new("DEFINE_FOR_VERBOSE_DETECTION".into(), Default::default()),
                );
                target.props.set(
                    "C_LINKER_LAUNCHER".into(),
                    r"C:\Tools Folder\spy.exe;link arg".into(),
                );
            }
            model.add_target(target)
        };
        let hello = add_target("hello", "hello.c", TargetKind::Executable, DirId::ROOT)?;
        add_target("part", "O'Brien unit.c", TargetKind::StaticLibrary, child)?;
        host.seed_file(Path::new("/source O'Brien/hello.c"), b"")?;
        host.seed_file(Path::new("/source O'Brien/sub/O'Brien unit.c"), b"")?;

        let mut event = CustomCommand::new(
            DirId::ROOT,
            CustomCommandKind::TargetEvent {
                target: hello,
                event: TargetEvent::PreLink,
            },
            Default::default(),
            Default::default(),
        );
        event.verbatim = true;
        event.working_directory = Some(r"C:\work dir".into());
        event.command_lines.push(
            [
                r"C:\Tools Folder\spy.exe",
                "O'Brien 50% $x",
                ">",
                "a b.log",
                "2>&1",
                "&&",
                "echo",
                "O'Brien",
            ]
            .map(BString::from)
            .to_vec(),
        );
        model.add_command(event)?;

        let result = rcmake_resolve::resolve(&model, &host, &[])?;
        generate_nmake_with_model(&result, &host, root, &model)?;
        let dispatch = read(&host, &root.join("CMakeFiles/Makefile2"));
        for directory in [hello_dir, child_dir] {
            assert!(
                dispatch.contains(&format!("-f \"{directory}/build.make\"")),
                "{dispatch}"
            );
            assert!(
                dispatch.contains(&format!("\"{directory}/clean\"")),
                "{dispatch}"
            );
        }
        let hello = read(&host, &root.join(hello_dir).join("build.make"));
        assert!(hello.contains(&format!(
            r#""C:\Program Files\O'Brien\cl.exe" /nologo -DDEFINE_FOR_VERBOSE_DETECTION -showINCLUDES /Fo{hello_dir}/{hello_object} /c "/source O'Brien/hello.c""#,
        )), "{hello}");
        assert!(
            hello.lines().any(|line| {
                line.contains(" -E cmake_cl_compile_depends ")
                    && line.contains(&format!("--dep-file={hello_dir}/{hello_object}.d"))
                    && line.contains("\"--filter-prefix=Note: including file: \"")
                    && line.contains(" -DDEFINE_FOR_VERBOSE_DETECTION ")
                    && line.contains(&format!("/Fo{hello_dir}/{hello_object}"))
            }),
            "{hello}"
        );
        assert!(
            hello.contains(&format!("!INCLUDE \"{hello_dir}/compiler_depend.make\"")),
            "{hello}"
        );
        assert!(
            dispatch.contains(&format!("\"{hello_dir}/compiler_depend\"")),
            "{dispatch}"
        );
        let info = read(
            &host,
            &root.join(hello_dir).join("CompilerDependInfo.cmake"),
        );
        assert!(
            info.contains(&format!(
                "\"{hello_dir}/{hello_object}\"\n  \"msvc\"\n  \"{hello_dir}/{hello_object}.d\""
            )),
            "{info}"
        );
        assert!(hello.contains(&format!(r#""C:\Tools Folder\spy.exe" "link arg" "C:\Program Files\O'Brien\link.exe" /out:hello.exe @{hello_dir}/objects1.rsp"#)), "{hello}");
        assert!(
            hello.contains(
                r#""C:\Tools Folder\spy.exe" "O'Brien 50%% $$x" > "a b.log" 2>&1 && echo O'Brien"#
            ),
            "{hello}"
        );
        assert!(hello.contains("cd /d "), "{hello}");
        assert_eq!(
            read(&host, &root.join(hello_dir).join("objects1.rsp")),
            format!("{hello_dir}/{hello_object}\n")
        );

        let child = read(&host, &root.join(child_dir).join("build.make"));
        assert!(child.contains(r#"cd /d "C:\work dir" && cmd /S /C ""C:\tool dir\log.exe" O'Brien" && "/tools/cmake.exe" -E cmake_cl_compile_depends"#), "{child}");
        assert!(
            child.contains(&format!(
                r#""C:\Program Files\O'Brien\cl.exe" @<<
 /nologo -showINCLUDES /Fo"{child_dir}/"#
            )),
            "{child}"
        );
        assert!(
            child.contains("/c \"/source O'Brien/sub/O'Brien unit.c\"\n<<"),
            "{child}"
        );
        assert!(
            child.contains(
                "\"C:\\Program Files\\O'Brien\\lib.exe\" @<<\n /out:\"child dir/part.lib\""
            ),
            "{child}"
        );
        assert!(child.contains(&format!("\"{child_dir}/clean\"")), "{child}");
        let child_wrapper = read(&host, &root.join("child dir/Makefile"));
        assert!(
            child_wrapper.contains(&format!("-f \"{child_dir}/build.make\"")),
            "{child_wrapper}"
        );
    }
    Ok(())
}

#[test]
fn nmake_msvc_keeps_inline_link_flags_and_moves_objects_to_a_response_file()
-> Result<(), Box<dyn std::error::Error>> {
    use rcmake_model::{BT, GeneratorKind, Target, TargetKind, TargetOrigin, UsageField};

    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::NMakeMakefiles);
    model.set_root_dirs("/src".into(), "/build".into());
    let raw_flags = "/DA='x' /DB=O'Brien /DC=O'Neil";
    for (key, value) in [
        ("CMAKE_HOST_SYSTEM_NAME", "Windows"),
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
        ("CMAKE_C_COMPILER", "cl.exe"),
        ("CMAKE_C_OUTPUT_EXTENSION", ".obj"),
        ("CMAKE_EXECUTABLE_SUFFIX", ".exe"),
        ("CMAKE_C_FLAGS", raw_flags),
        ("CMAKE_C_USE_RESPONSE_FILE_FOR_OBJECTS", "1"),
        ("CMAKE_C_USE_RESPONSE_FILE_FOR_LIBRARIES", "1"),
        ("CMAKE_C_STANDARD_LIBRARIES", "kernel32.lib user32.lib"),
        (
            "CMAKE_C_COMPILE_OBJECT",
            "<CMAKE_C_COMPILER> @<<\n /nologo /showIncludes <DEFINES> <INCLUDES> <FLAGS> /Fo<OBJECT> /Fd<TARGET_COMPILE_PDB> -c <SOURCE>\n<<",
        ),
        (
            "CMAKE_C_LINK_EXECUTABLE",
            concat!(
                "<CMAKE_COMMAND> -E vs_link_exe --msvc-ver=1944 --intdir=<OBJECT_DIR> ",
                "--rc=<CMAKE_RC_COMPILER> --mt=<CMAKE_MT> --manifests <MANIFESTS> -- ",
                "<CMAKE_LINKER> /nologo <OBJECTS> @<<\n /out:<TARGET> /implib:<TARGET_IMPLIB> ",
                "/pdb:<TARGET_PDB> /version:<TARGET_VERSION_MAJOR>.<TARGET_VERSION_MINOR> ",
                "<LINK_FLAGS> <LINK_LIBRARIES>\n<<",
            ),
        ),
    ] {
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert(key.into(), value.into());
    }
    let mut target = Target::new(
        "app".into(),
        TargetKind::Executable,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target
        .props
        .set("C_LINKER_LAUNCHER".into(), "C:/Tool Folder/spy.exe".into());
    target.usage.push(
        UsageField::CompileOptions,
        BT::new("/DD=O'Brien unit".into(), Default::default()),
    );
    for index in 0..1200 {
        let file = format!("source O'Brien {index:04}.c");
        host.seed_file(&Path::new("/src").join(&file), b"")?;
        target
            .sources
            .push(BT::new(file.into(), Default::default()));
    }
    model.add_target(target)?;

    let result = rcmake_resolve::resolve(&model, &host, &[])?;
    let link = result.graphs[0]
        .steps
        .iter()
        .find_map(|step| match step {
            BuildStep::Link { invocations, .. } => invocations.first(),
            _ => None,
        })
        .ok_or("Missing app link command.")?;
    assert!(link.argv.is_empty());
    let (original, inline) = std::str::from_utf8(&link.shell)?
        .split_once("@<<\n")
        .ok_or("Missing inline link file.")?;
    assert!(original.len() > 8191);
    assert!(inline.contains("/out:app.exe"));
    assert!(inline.contains("kernel32.lib user32.lib"));

    generate_nmake_with_model(&result, &host, root, &model)?;
    let support = root.join("CMakeFiles/app.dir");
    let build_make = String::from_utf8(host.read(
        &support.join("build.make"),
        ReadRange::All {
            limit: 2 * 1024 * 1024,
        },
    )?)?;
    let rewritten = build_make
        .find("\t$(SILENT)\"C:/Tool Folder/spy.exe\"")
        .and_then(|start| build_make.get(start..))
        .ok_or("Missing link recipe.")?;
    let (recipe, suffix) = rewritten
        .split_once("@<<\n")
        .ok_or("Missing inline link file in the recipe.")?;
    assert!(
        recipe.contains("@CMakeFiles/app.dir/objects1.rsp "),
        "{recipe}"
    );
    assert!(recipe.len() < 8191, "{recipe}");
    assert!(suffix.starts_with(&format!("{inline}\n")), "{suffix}");
    let response = read(&host, &support.join("objects1.rsp"));
    let objects = rcmake_resolve::lower::windows_arguments(response.as_bytes());
    assert_eq!(objects.len(), 1200);
    assert_eq!(
        objects.first().map(|object| object.as_slice()),
        Some(b"CMakeFiles/app.dir/source_O'Brien_0000.c.obj".as_slice())
    );
    assert_eq!(
        objects.last().map(|object| object.as_slice()),
        Some(b"CMakeFiles/app.dir/source_O'Brien_1199.c.obj".as_slice())
    );
    assert!(build_make.contains(&format!("{raw_flags} \"/DD=O'Brien unit\"")));
    assert!(build_make.contains(" -E cmake_cl_compile_depends "));
    Ok(())
}

/// The `Make` `VerboseBuild` and `InstallNameDir` cases of CMake 4.5.1
/// `RunCMake` with `NMake Makefiles` and MSVC. CMake sets
/// `CMAKE_START_TEMP_FILE` to `@<<` and a line feed and `CMAKE_END_TEMP_FILE`
/// to a line feed and `<<`. `VerboseBuild` removes the markers from the compile
/// rule only, so the link rule keeps its inline file. `InstallNameDir` keeps
/// the markers in the compile rule.
#[test]
fn nmake_rule_commands_keep_their_inline_files() -> Result<(), Box<dyn std::error::Error>> {
    use rcmake_resolve::{LinkKind, LinkStep};

    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
    let compile = "C:\\VC\\bin\\cl.exe  /nologo /DDEFINE_FOR_VERBOSE_DETECTION /DWIN32 -DMASK=(1<<3) \
                   /FoCMakeFiles\\hello.dir\\hello.c.obj /FdCMakeFiles\\hello.dir\\ /FS -c D:\\src\\hello.c";
    let marked_compile = "C:\\VC\\bin\\cl.exe /D CMD_PCT=50% @<<\n /nologo /D \"PCT=100%\" \
                          /FoCMakeFiles\\lib.dir\\hello.c.obj -c D:\\src\\hello.c\n<<";
    let link = "\"C:/CMake/bin/cmake.exe\" -E vs_link_exe --intdir=CMakeFiles\\hello.dir \
                --rc=rc.exe --mt=mt.exe --manifests -- C:\\VC\\bin\\link.exe /nologo \
                CMakeFiles\\hello.dir\\hello.c.obj  @<<\n /out:hello.exe /implib:hello.lib \
                /pdb:hello.pdb /version:0.0 /machine:x64 kernel32.lib $(EXTRA) \n<<";
    let pre_build = "echo \"PRE_BUILD <<\"";
    let post_build = "echo \"POST_BUILD <<\"";
    let link_step = |output: &str, object: &str, shell: &str| BuildStep::Link {
        inputs: vec![object.into()],
        implicit_inputs: Vec::new(),
        step: LinkStep {
            kind: LinkKind::Executable,
            language: "C".into(),
            fragments: Vec::new(),
            output: output.into(),
        },
        invocations: [pre_build, shell, post_build].map(invocation).to_vec(),
    };
    let compile_step = |object: &str, shell: &str| BuildStep::Compile {
        byproducts: Vec::new(),
        compile_input: None,
        object: object.into(),
        source: "D:/src/hello.c".into(),
        invocation: invocation(shell),
        depfile: None,
        modmap: None,
        dyndep: None,
    };
    let result = GenerationResult {
        graphs: vec![BuildGraph {
            steps: vec![
                compile_step("CMakeFiles/hello.dir/hello.c.obj", compile),
                link_step("hello.exe", "CMakeFiles/hello.dir/hello.c.obj", link),
                compile_step("CMakeFiles/lib.dir/hello.c.obj", marked_compile),
            ],
            targets: vec![
                graph_target("hello", vec![0, 1], Vec::new(), true),
                graph_target("lib", vec![2], Vec::new(), true),
            ],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };

    generate_nmake_makefiles(&result, &host, root)?;
    let hello = read(&host, &root.join("CMakeFiles/hello.dir/build.make"));
    assert!(
        hello.contains(&format!("\t$(SILENT){compile}\n")),
        "{hello}"
    );
    let pre_build = hello.find(pre_build).ok_or("Missing PRE_BUILD command.")?;
    let link_command = hello
        .find(" -E vs_link_exe ")
        .ok_or("Missing link command.")?;
    let post_build = hello
        .find(post_build)
        .ok_or("Missing POST_BUILD command.")?;
    assert!(
        pre_build < link_command && link_command < post_build,
        "{hello}"
    );
    assert!(
        hello.contains(
            "\t$(SILENT)\"C:/CMake/bin/cmake.exe\" -E vs_link_exe --intdir=CMakeFiles\\hello.dir \
             --rc=rc.exe --mt=mt.exe --manifests -- C:\\VC\\bin\\link.exe /nologo \
             CMakeFiles\\hello.dir\\hello.c.obj  @<<\n /out:hello.exe /implib:hello.lib \
             /pdb:hello.pdb /version:0.0 /machine:x64 kernel32.lib $$(EXTRA) \n<<\n"
        ),
        "{hello}"
    );
    let lib = read(&host, &root.join("CMakeFiles/lib.dir/build.make"));
    assert!(
        lib.contains(
            "\t$(SILENT)C:\\VC\\bin\\cl.exe /D CMD_PCT=50%% @<<\n /nologo /D \"PCT=100%\" \
             /FoCMakeFiles\\lib.dir\\hello.c.obj -c D:\\src\\hello.c\n<<\n"
        ),
        "{lib}"
    );

    // Unix Makefiles have no inline files, so the same command is not valid there.
    let error = generate_unix_makefiles(&result, &host, root)
        .err()
        .ok_or("Unix Makefiles accepted a line feed in a recipe.")?;
    assert!(
        error.to_string().contains("invalid byte in recipe"),
        "{error}"
    );
    Ok(())
}

#[test]
fn nmake_rejects_line_feeds_outside_inline_files() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
    let generate = |shell: &str, custom: bool| {
        let step = if custom {
            BuildStep::Custom(CustomStep {
                outputs: vec!["out.txt".into()],
                invocations: vec![invocation(shell)],
                ..CustomStep::default()
            })
        } else {
            BuildStep::Compile {
                byproducts: Vec::new(),
                compile_input: None,
                object: "CMakeFiles/t.dir/a.c.obj".into(),
                source: "D:/src/a.c".into(),
                invocation: invocation(shell),
                depfile: None,
                modmap: None,
                dyndep: None,
            }
        };
        let result = GenerationResult {
            graphs: vec![BuildGraph {
                steps: vec![step],
                targets: vec![graph_target("t", vec![0], Vec::new(), true)],
                ..BuildGraph::default()
            }],
            ..GenerationResult::default()
        };
        generate_nmake_makefiles(&result, &host, root)
    };
    for shell in [
        "cl.exe /c a.c\nall: evil",
        "cl.exe @<<\n/nologo -c a.c",
        "cl.exe @<<\n/nologo\n<<\nevil:",
        "cl.exe @<<\n/nologo\n<< && echo <<",
        "cl.exe @<< @<<\n/a\n<< more\n/b\n<<",
        "cl.exe /c a.c\0",
        "cl.exe /c a.c\r",
        "cl.exe @<<\r\n/nologo\r\n<<",
    ] {
        let error = generate(shell, false)
            .err()
            .ok_or_else(|| format!("accepted {shell:?}"))?;
        assert!(
            error.to_string().contains("invalid byte in recipe"),
            "{error}"
        );
    }
    for shell in [
        "cl.exe @<<",
        "cl.exe -DMASK=(1<<3) /c a.c",
        "cl.exe @<<\n/nologo\n<<",
        "cl.exe @<< /Fo:a.obj\n/nologo -c a.c\n<<",
        "cl.exe @<<\n<<",
        "link.exe @<<one.rsp @<<two.rsp\n/a\n<<KEEP\n/b\n<<nokeep && echo @<<\n/c\n<<",
    ] {
        generate(shell, false)?;
    }
    // A custom command keeps the strict rule.
    let error = generate("echo @<<\n/a\n<<", true)
        .err()
        .ok_or("A custom command accepted a line feed.")?;
    assert!(
        error.to_string().contains("invalid byte in recipe"),
        "{error}"
    );
    Ok(())
}

#[test]
fn nmake_adds_space_before_colon_for_single_letter_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("/build");
    let host = PureHost::new(root.into(), "/tools/cmake.exe".into());
    let result = GenerationResult {
        graphs: vec![BuildGraph {
            targets: vec![graph_target("x", Vec::new(), Vec::new(), true)],
            ..BuildGraph::default()
        }],
        ..GenerationResult::default()
    };

    generate_nmake_makefiles(&result, &host, root)?;
    let nmake_top = read(&host, &root.join("Makefile"));
    assert!(
        nmake_top.contains("\nx : cmake_check_build_system\n"),
        "{nmake_top}"
    );

    generate_unix_makefiles(&result, &host, root)?;
    let unix_top = read(&host, &root.join("Makefile"));
    assert!(
        unix_top.contains("\nx: cmake_check_build_system\n"),
        "{unix_top}"
    );
    Ok(())
}

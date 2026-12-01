use std::path::{Path, PathBuf};
use std::sync::Arc;

use wefti_eval::{Interp, InterpConfig, RunMode};
use wefti_host::{PureHost, Stream};
use wefti_model::{DirId, UsageField};

use crate::test_support::TestResult;

#[test]
fn subdirectory_commands_share_the_model_with_property_commands() -> TestResult {
    let source = PathBuf::from("/work/src");
    let binary = PathBuf::from("/work/build");
    let command = PathBuf::from("/bin/cmake");
    let host = Arc::new(PureHost::new(source.clone(), command.clone()));
    host.seed_file(
        &source.join("CMakeLists.txt"),
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(check NONE)
        define_property(SOURCE PROPERTY INHERIT INHERITED)
        set_property(DIRECTORY PROPERTY INHERIT parent)
        set_property(SOURCE shared.c PROPERTY LABEL root)
        include_directories(one)
        include_directories(BEFORE SYSTEM two three)
        add_definitions(-DKEEP -DDROP)
        remove_definitions(-DDROP)
        add_compile_definitions(EXTRA=1)
        enable_testing()
        add_test(duplicate echo old)
        add_test(duplicate echo new)
        add_subdirectory(child other EXCLUDE_FROM_ALL SYSTEM)
        set_property(DIRECTORY "${CMAKE_BINARY_DIR}/other" PROPERTY LOCAL child)
        set_property(SOURCE shared.c DIRECTORY "${CMAKE_BINARY_DIR}/other" PROPERTY LABEL child)
        get_source_file_property(label shared.c DIRECTORY child LABEL)
        get_property(parent SOURCE shared.c DIRECTORY child PROPERTY INHERIT)
        get_property(child_dir DIRECTORY child PROPERTY BINARY_DIR)
        get_property(tests DIRECTORY "${CMAKE_BINARY_DIR}/other" PROPERTY TESTS)
        set_tests_properties(example DIRECTORY child PROPERTIES LABELS initial)
        set_property(TEST example DIRECTORY "${CMAKE_BINARY_DIR}/other" APPEND PROPERTY LABELS appended)
        get_test_property(example LABELS DIRECTORY "${CMAKE_BINARY_DIR}/other" labels)
        get_test_property(missing LABELS missing)
        set_property(INSTALL artifact PROPERTY LABEL value)
        get_property(install_label INSTALL artifact PROPERTY LABEL)
        if(NOT label STREQUAL "child" OR NOT parent STREQUAL "parent"
           OR NOT child_dir STREQUAL "${CMAKE_BINARY_DIR}/other"
           OR NOT tests STREQUAL "example" OR NOT labels STREQUAL "initial;appended"
           OR NOT missing STREQUAL "NOTFOUND" OR NOT install_label STREQUAL "value")
          message(FATAL_ERROR "Scoped property query failed")
        endif()
        "#,
    )?;
    host.seed_file(
        Path::new("/work/src/child/CMakeLists.txt"),
        br#"
        add_test(NAME example COMMAND echo "a;b"
                 CONFIGURATIONS Release WORKING_DIRECTORY here COMMAND_EXPAND_LISTS)
        if(NOT TEST example OR TEST duplicate OR NOT CMAKE_TESTING_ENABLED)
          message(FATAL_ERROR "Unexpected test visibility")
        endif()
        "#,
    )?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            "/share/cmake-4.5",
            command,
            source.clone(),
        ),
        crate::register_all,
    );
    let outcome = interp.run_configure(&source, &binary, &[]);
    assert_eq!(
        outcome.exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );

    let mut cx = interp.cx();
    let model = cx.project();
    let root = model.dir(DirId::ROOT);
    let [child_id] = root.children.as_slice() else {
        return Err("Expected one child directory".into());
    };
    let child = model.dir(*child_id);
    assert!(child.exclude_from_all);
    assert_eq!(
        child.props.get(b"SYSTEM").map(|v| v.as_slice()),
        Some(b"TRUE".as_slice())
    );
    assert_eq!(
        child.usage.joined(UsageField::IncludeDirectories),
        Some("/work/src/three;/work/src/two;/work/src/one".into())
    );
    assert_eq!(
        child.usage.joined(UsageField::CompileDefinitions),
        Some("KEEP;EXTRA=1".into())
    );
    let legacy = model
        .find_test(DirId::ROOT, b"duplicate")
        .and_then(|id| model.test(id));
    assert_eq!(
        legacy
            .and_then(|test| test.command.last())
            .map(|arg| arg.as_slice()),
        Some(b"new".as_slice())
    );
    let Some(test) = model
        .find_test(*child_id, b"example")
        .and_then(|id| model.test(id))
    else {
        return Err("Expected a test entry in the child directory".into());
    };
    assert_eq!(
        test.working_directory.as_ref().map(|dir| dir.as_slice()),
        Some(b"here".as_slice())
    );
    assert_eq!(test.configurations, ["Release"]);
    assert!(test.command_expand_lists);
    Ok(())
}

fn source_group_model(
    source: &[u8],
) -> Result<(Interp, Arc<PureHost>, i32), Box<dyn std::error::Error>> {
    let src = PathBuf::from("/work/src");
    let bin = PathBuf::from("/work/build");
    let command = PathBuf::from("/bin/cmake");
    let host = Arc::new(PureHost::new(src.clone(), command.clone()));
    host.seed_file(&src.join("CMakeLists.txt"), source)?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            "/share/cmake-4.5",
            command,
            src.clone(),
        ),
        crate::register_all,
    );
    let outcome = interp.run_configure(&src, &bin, &[]);
    Ok((interp, host, outcome.exit_code))
}

#[test]
fn source_group_records_files_tree_and_empty_group() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(groups NONE)
        source_group("a/b" FILES src/left.c src/reset.c)
        source_group("a\\b" FILES src/right.c)
        source_group(TREE src/ PREFIX "Files/Code" FILES src/direct.c src/sub/nested.c)
        source_group("" FILES src/reset.c)
    "#,
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    let mut cx = interp.cx();
    let props = &cx.project().dir(DirId::ROOT).source_props;
    for (path, expected) in [
        ("/work/src/src/left.c", r"a\b"),
        ("/work/src/src/right.c", r"a\b"),
        ("/work/src/src/direct.c", r"Files\Code"),
        ("/work/src/src/sub/nested.c", r"Files\Code\sub"),
        ("/work/src/src/reset.c", ""),
    ] {
        let value = props
            .get(path.as_bytes())
            .and_then(|props| props.get(b"SOURCE_GROUP"));
        assert_eq!(
            value.map(|item| item.as_slice()),
            Some(expected.as_bytes()),
            "{path}"
        );
    }
    Ok(())
}

#[test]
fn source_group_regex_applies_to_sources_added_later() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(groups NONE)
        add_custom_target(early SOURCES early.c manual.c)
        set_source_files_properties(manual.c PROPERTIES SOURCE_GROUP "Manual")
        source_group("Code" REGULAR_EXPRESSION "[.]c$")
        source_group("Override" REGULAR_EXPRESSION "late[.]c$")
        source_group("" FILES reset.c)
        add_library(later STATIC late.c reset.c)
        target_sources(later PRIVATE added.c)
        target_sources(later PRIVATE FILE_SET HEADERS FILES include.h)
        source_group("Header" REGULAR_EXPRESSION "[.]h$")
    "#,
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    let mut cx = interp.cx();
    let props = &cx.project().dir(DirId::ROOT).source_props;
    for (path, expected) in [
        ("/work/src/early.c", "Code"),
        ("/work/src/manual.c", "Manual"),
        ("/work/src/late.c", "Override"),
        ("/work/src/added.c", "Code"),
        ("/work/src/include.h", "Header"),
        ("/work/src/reset.c", ""),
    ] {
        let value = props
            .get(path.as_bytes())
            .and_then(|props| props.get(b"SOURCE_GROUP"));
        assert_eq!(
            value.map(|item| item.as_slice()),
            Some(expected.as_bytes()),
            "{path}"
        );
    }
    Ok(())
}

#[test]
fn source_group_tree_rejects_paths_outside_the_root() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(groups NONE)
        source_group(TREE src FILES src/valid.c src-other/outside.c)
    "#,
    )?;
    assert_ne!(exit, 0);
    assert!(
        host.stream_bytes(Stream::Stderr)
            .to_string()
            .contains("is not a prefix")
    );
    assert!(
        interp
            .cx()
            .project()
            .dir(DirId::ROOT)
            .source_props
            .is_empty()
    );
    Ok(())
}

/// Configure `files` (relative path, content) with an optional project file name.
fn configure_tree(
    files: &[(&str, &str)],
    list_file: Option<&str>,
) -> Result<(Arc<PureHost>, i32), Box<dyn std::error::Error>> {
    let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
    let source = root.join("src");
    let command = root.join("bin/cmake");
    let host = Arc::new(PureHost::new(source.clone(), command.clone()));
    for (name, content) in files {
        host.seed_file(&source.join(name), content.as_bytes())?;
    }
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            root.join("share/cmake-4.5"),
            command,
            source.clone(),
        ),
        crate::register_all,
    );
    if let Some(name) = list_file {
        interp.set_list_file_name(name.into());
    }
    let outcome = interp.run_configure(&source, &root.join("build"), &[]);
    Ok((host, outcome.exit_code))
}

#[test]
fn subdirectory_diagnostics_start_a_new_call_stack() -> TestResult {
    let (host, code) = configure_tree(
        &[
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.10)\nproject(p NONE)\nadd_subdirectory(sub)\n",
            ),
            (
                "sub/CMakeLists.txt",
                "message(AUTHOR_WARNING \"in sub\")\n\
                 set_property(SOURCE \"${CMAKE_CURRENT_BINARY_DIR}/../gen.txt\"\n\
                   DIRECTORY \"${CMAKE_CURRENT_BINARY_DIR}/..\" PROPERTY GENERATED 0)\n",
            ),
        ],
        None,
    )?;
    assert_eq!(code, 0);
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    let sub_warning = stderr
        .split("CMake Warning")
        .find(|warning| warning.contains("in sub"))
        .ok_or("missing subdirectory warning")?;
    assert!(!sub_warning.contains("Call Stack"), "{stderr}");
    // A GENERATED warning for the parent directory uses the parent's current call site.
    assert!(
        stderr.contains("at CMakeLists.txt:3 (add_subdirectory):"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Unsetting property 'GENERATED' will not be allowed"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn project_file_name_selects_each_directory_listfile() -> TestResult {
    let (host, code) = configure_tree(
        &[
            ("CMakeLists.txt", "message(FATAL_ERROR \"wrong root\")\n"),
            (
                "other.cmake",
                "cmake_minimum_required(VERSION 4.5)\nproject(p NONE)\n\
                 add_subdirectory(a)\nadd_subdirectory(b)\n",
            ),
            (
                "a/other.cmake",
                "message(STATUS \"a: ${CMAKE_CURRENT_LIST_FILE}\")\n",
            ),
            ("a/CMakeLists.txt", "message(FATAL_ERROR \"wrong a\")\n"),
            ("b/CMakeLists.txt", "message(STATUS \"b: fallback\")\n"),
        ],
        Some("other.cmake"),
    )?;
    assert_eq!(code, 0, "{}", host.stream_bytes(Stream::Stderr));
    let stdout = host.stream_bytes(Stream::Stdout).to_string();
    assert!(stdout.contains("a/other.cmake"), "{stdout}");
    assert!(stdout.contains("b: fallback"), "{stdout}");
    Ok(())
}

#[test]
fn directory_usage_preserves_native_path_meaning_and_inherits_paths() -> TestResult {
    let (
        root,
        include,
        include_system,
        library,
        expected_include,
        expected_system,
        expected_library,
    ) = if cfg!(windows) {
        (
            "C:/usage-paths",
            r"C:\SDK\include",
            "C:/SDK/system",
            r"C:\SDK\lib",
            "C:/SDK/include",
            "C:/SDK/system",
            "C:/SDK/lib",
        )
    } else {
        (
            "/usage-paths",
            r"/sdk/include\literal",
            "/sdk/system",
            r"/sdk/lib\literal",
            r"/sdk/include\literal",
            "/sdk/system",
            r"/sdk/lib\literal",
        )
    };
    let source = Path::new(root).join("source");
    let binary = Path::new(root).join("build");
    let command = Path::new(root).join("bin/cmake");
    let host = Arc::new(PureHost::new(source.clone(), command.clone()));
    let script = format!(
        "cmake_minimum_required(VERSION 4.5)\nproject(Usage NONE)\ninclude_directories([[{include}]])\ninclude_directories(SYSTEM [[{include_system}]])\nlink_directories([[{library}]])\nadd_subdirectory(child)\n"
    );
    host.seed_file(&source.join("CMakeLists.txt"), script.as_bytes())?;
    host.seed_file(&source.join("child/CMakeLists.txt"), b"")?;
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            Path::new(root).join("share/cmake"),
            command,
            source.clone(),
        ),
        crate::register_all,
    );
    assert_eq!(
        interp.run_configure(&source, &binary, &[]).exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let mut cx = interp.cx();
    let model = cx.project();
    let root = model.dir(DirId::ROOT);
    let [child_id] = root.children.as_slice() else {
        return Err("Expected a child directory".into());
    };
    let child = model.dir(*child_id);
    for dir in [root, child] {
        assert_eq!(
            dir.usage.joined(UsageField::IncludeDirectories),
            Some(format!("{expected_include};{expected_system}").into())
        );
        assert_eq!(
            dir.usage.joined(UsageField::LinkDirectories),
            Some(expected_library.into())
        );
    }
    Ok(())
}

#[test]
fn false_valued_names_stay_unmodified_only_for_include_directories() -> TestResult {
    let root = if cfg!(windows) { "C:/work" } else { "/work" };
    let source = Path::new(root).join("source");
    let binary = Path::new(root).join("build");
    let command = Path::new(root).join("bin/cmake");
    let host = Arc::new(PureHost::new(source.clone(), command.clone()));
    host.seed_file(
        &source.join("CMakeLists.txt"),
        b"cmake_minimum_required(VERSION 4.5)\nproject(FalseDir NONE)\ninclude_directories(OFF)\nlink_directories(OFF)\n",
    )?;
    let mut interp = Interp::new(
        InterpConfig {
            services: Default::default(),
            host: host.clone(),
            mode: RunMode::Configure,
            cmake_root: Path::new(root).join("share/cmake"),
            cmake_command: command,
            cwd: source.clone(),
            limits: Default::default(),
            diag: Default::default(),
            defines: Vec::new(),
            script_args: Vec::new(),
        },
        crate::register_all,
    );
    assert_eq!(
        interp.run_configure(&source, &binary, &[]).exit_code,
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let mut cx = interp.cx();
    let root_dir = cx.project().dir(DirId::ROOT);
    assert_eq!(
        root_dir.usage.joined(UsageField::IncludeDirectories),
        Some("OFF".into())
    );
    assert_eq!(
        root_dir.usage.joined(UsageField::LinkDirectories),
        Some(format!("{root}/source/OFF").into())
    );
    Ok(())
}

#[test]
fn add_subdirectory_rejects_duplicate_binary_directory() -> TestResult {
    let (host, code) = configure_tree(
        &[
            (
                "CMakeLists.txt",
                concat!(
                    "cmake_minimum_required(VERSION 4.5)\n",
                    "project(p NONE)\n",
                    "add_subdirectory(a shared_bin)\n",
                    "add_subdirectory(b other_bin)\n",
                    "add_subdirectory(c shared_bin)\n",
                ),
            ),
            ("a/CMakeLists.txt", ""),
            ("b/CMakeLists.txt", ""),
            ("c/CMakeLists.txt", ""),
        ],
        None,
    )?;
    assert_ne!(code, 0);
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(
        stderr.contains("is already used to build a source directory"),
        "{stderr}"
    );
    assert!(stderr.contains("shared_bin"), "{stderr}");
    assert!(stderr.contains("/c"), "{stderr}");
    Ok(())
}

#[test]
fn add_subdirectory_sees_root_binary_dir_replaced_in_place() -> TestResult {
    let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
    let source = root.join("src");
    let build = root.join("build");
    let replaced = root.join("replaced_build");
    let command = root.join("bin/cmake");
    let host = Arc::new(PureHost::new(source.clone(), command.clone()));
    let build_cmake = wefti_host::path::from_native_cmake(&build);
    let replaced_cmake = wefti_host::path::from_native_cmake(&replaced);
    let script = format!(
        concat!(
            "cmake_minimum_required(VERSION 4.5)\n",
            "project(p NONE)\n",
            "add_subdirectory(a sub_a)\n",
            "test_replace_root_bin(\"{replaced}\")\n",
            "add_subdirectory(b \"{old_build}\")\n",
            "add_subdirectory(c \"{replaced}\")\n",
        ),
        old_build = build_cmake,
        replaced = replaced_cmake,
    );
    host.seed_file(&source.join("CMakeLists.txt"), script.as_bytes())?;
    for sub in ["a", "b", "c"] {
        host.seed_file(&source.join(sub).join("CMakeLists.txt"), b"")?;
    }
    let mut interp = Interp::new(
        InterpConfig::new(
            host.clone(),
            RunMode::Configure,
            root.join("share/cmake-4.5"),
            command,
            source.clone(),
        ),
        |registry| {
            crate::register_all(registry);
            registry.add(
                "test_replace_root_bin",
                |cx, args| {
                    let src = cx.project().dir(DirId::ROOT).source_dir.clone();
                    cx.project().set_root_dirs(src, args[0].value.clone());
                    Ok(wefti_eval::Flow::Normal)
                },
                wefti_eval::CmdFlags { scriptable: false },
            );
        },
    );
    let outcome = interp.run_configure(&source, &build, &[]);
    assert_ne!(outcome.exit_code, 0);
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(
        stderr.contains("is already used to build a source directory"),
        "{stderr}"
    );
    assert!(stderr.contains("replaced_build"), "{stderr}");
    assert!(stderr.contains("/c"), "{stderr}");
    assert!(!stderr.contains("/b"), "{stderr}");
    assert_eq!(interp.cx().project().dirs().count(), 3);
    Ok(())
}

#[test]
fn add_definitions_keeps_non_define_flags_raw_and_inherits_them() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        b"
        cmake_minimum_required(VERSION 4.5)
        project(defines NONE)
        add_definitions(-D HAVE_COMPRESS)
        add_definitions(-D THREAD -DGOOD -DVAL=1 -fno-common)
        add_definitions(\"-fa\nb\")
        remove_definitions(-fno-common)
        add_definitions(-fno-common-x)
        remove_definitions(-fno-common)
    ",
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    let mut cx = interp.cx();
    let root = cx.project().dir(DirId::ROOT);
    assert_eq!(
        root.define_flags.as_slice(),
        b" -D HAVE_COMPRESS -D THREAD  -fa b -fno-common-x".as_slice()
    );
    assert_eq!(
        root.usage.joined(UsageField::CompileDefinitions),
        Some("GOOD;VAL=1".into())
    );
    Ok(())
}

/// Collect `(value, line of the top backtrace frame)` for each directory `COMPILE_DEFINITIONS` entry.
fn definition_entries(interp: &mut Interp) -> Option<Vec<(String, u32)>> {
    let mut cx = interp.cx();
    let entries = cx
        .project()
        .dir(DirId::ROOT)
        .usage
        .fields
        .get(&UsageField::CompileDefinitions)?;
    Some(
        entries
            .iter()
            .map(|entry| {
                (
                    String::from_utf8_lossy(&entry.value).into_owned(),
                    entry.backtrace.top().map_or(0, |frame| frame.line),
                )
            })
            .collect(),
    )
}

#[test]
fn remove_definitions_rewrites_every_remaining_definition_with_its_own_backtrace() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        b"cmake_minimum_required(VERSION 4.5)
project(rm NONE)
add_definitions(-DFOO -DBAR)
add_definitions(-DKEEP)
remove_definitions(-DBAR)
add_definitions(-DLATE)
remove_definitions(-DNOPE)
",
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    assert_eq!(
        definition_entries(&mut interp),
        Some(vec![("FOO;KEEP;LATE".to_string(), 7)])
    );
    Ok(())
}

#[test]
fn remove_definitions_without_define_flag_keeps_entry_backtraces() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        b"cmake_minimum_required(VERSION 4.5)
project(rm NONE)
add_definitions(-DFOO)
add_definitions(-DKEEP)
remove_definitions(-O1)
",
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    assert_eq!(
        definition_entries(&mut interp),
        Some(vec![("FOO".to_string(), 3), ("KEEP".to_string(), 4)])
    );
    Ok(())
}

#[test]
fn remove_definitions_does_not_create_a_missing_property() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        b"cmake_minimum_required(VERSION 4.5)
project(rm NONE)
remove_definitions(-DONE)
add_definitions(-DTWO)
",
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    assert_eq!(
        definition_entries(&mut interp),
        Some(vec![("TWO".to_string(), 4)])
    );
    Ok(())
}

#[test]
fn remove_definitions_of_the_last_definition_leaves_an_empty_property() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        b"cmake_minimum_required(VERSION 4.5)
project(rm NONE)
add_definitions(-DONE)
remove_definitions(-DONE)
",
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    assert_eq!(definition_entries(&mut interp), Some(Vec::new()));
    Ok(())
}

#[test]
fn source_groups_keep_creation_order_and_resolve_the_last_explicit_group() -> TestResult {
    let (mut interp, host, exit) = source_group_model(
        br#"
        cmake_minimum_required(VERSION 4.5)
        project(groups NONE)
        source_group("Generated" FILES g1.c)
        source_group("Source Files" FILES g1.c s1.c)
        source_group("Zeta" FILES s1.c)
        source_group("Source Files" FILES s1.c)
        source_group("a\\b" FILES nested.c REGULAR_EXPRESSION "\\.x$")
        source_group("unused")
    "#,
    )?;
    assert_eq!(exit, 0, "{}", host.stream_bytes(Stream::Stderr));
    let mut cx = interp.cx();
    let dir = cx.project().dir(DirId::ROOT);
    let names: Vec<_> = dir
        .source_groups
        .iter()
        .map(|group| String::from_utf8_lossy(&group.name).into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "",
            "Source Files",
            "Header Files",
            "Precompile Header File",
            "CMake Rules",
            "Resources",
            "Object Files",
            "Object Libraries",
            "Generated",
            "Zeta",
            "a"
        ]
    );
    let mut regex = |pattern: &[u8], path: &[u8]| {
        wefti_regex::Regex::new(pattern).is_ok_and(|regex| {
            regex
                .find_at(path, 0, wefti_regex::MatchOptions::default(), &mut 100_000)
                .is_ok_and(|found| found.is_some())
        })
    };
    for (path, expected) in [
        ("/work/src/g1.c", "Generated"),
        ("/work/src/s1.c", "Zeta"),
        ("/work/src/nested.c", r"a\b"),
        ("/work/src/other.x", r"a\b"),
        ("/work/src/other.cpp", "Source Files"),
        ("/work/src/notes.txt", ""),
    ] {
        assert_eq!(
            wefti_resolve::ide::find_source_group(dir, path.as_bytes(), &mut regex),
            expected,
            "{path}"
        );
    }
    Ok(())
}

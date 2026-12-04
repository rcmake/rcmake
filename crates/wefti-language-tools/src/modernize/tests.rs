use super::*;

const PATH: &str = "CMakeLists.txt";

fn options(ids: &[&str]) -> ModernizeOptions {
    ModernizeOptions {
        allow_behavior_change: true,
        selected_rules: ids.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn assert_rewrite(rule: &str, source: &[u8], expected: &[u8]) -> Result<(), ModernizeError> {
    let path = Path::new(PATH);
    let options = options(&[rule]);
    let plan = plan_file(source, path, &options);
    let output = apply_plan(source, &plan)?;
    assert_eq!(
        String::from_utf8_lossy(&output),
        String::from_utf8_lossy(expected)
    );
    assert!(!plan.edits().is_empty());
    assert!(
        plan.findings
            .iter()
            .all(|finding| finding.applies && finding.rule.id == rule)
    );

    let second = plan_file(&output, path, &options);
    assert_eq!(second.error(), None);
    assert!(second.edits().is_empty());

    let mut gated = options;
    gated.allow_behavior_change = false;
    let gated = plan_file(source, path, &gated);
    let equivalent = ALL_RULES
        .iter()
        .any(|meta| meta.id == rule && meta.class == RewriteClass::Equivalent);
    assert_eq!(gated.edits().is_empty(), !equivalent);
    assert!(
        gated
            .findings
            .iter()
            .all(|finding| finding.applies == equivalent)
    );
    Ok(())
}

fn assert_skipped(rule: &str, samples: &[&[u8]]) -> Result<(), ModernizeError> {
    for &source in samples {
        let plan = plan_file(source, Path::new(PATH), &options(&[rule]));
        assert_eq!(apply_plan(source, &plan)?, source);
        assert!(
            plan.findings.is_empty(),
            "{}",
            String::from_utf8_lossy(source)
        );
        assert!(plan.edits().is_empty());
    }
    Ok(())
}

#[test]
fn exec_program_preserves_arguments_options_and_comments() -> Result<(), ModernizeError> {
    assert_rewrite(
        "exec-program",
        b"ExEc_PrOgRaM(tool \"work dir\" ARGS a b OUTPUT_VARIABLE out RETURN_VALUE ret) # run\n\nmessage(  done )\n",
        b"execute_process(COMMAND tool a b WORKING_DIRECTORY \"work dir\" OUTPUT_VARIABLE out RESULT_VARIABLE ret) # run\n\nmessage(  done )\n",
    )?;
    assert_rewrite(
        "exec-program",
        b"exec_program(${tool} # use this tool\n  ARGS x #[[ keep ]] y\n  RETURN_VALUE rc)\nexec_program(tool dir)\n",
        b"execute_process(COMMAND ${tool} # use this tool\n x #[[ keep ]] y\n  RESULT_VARIABLE rc)\nexecute_process(COMMAND tool WORKING_DIRECTORY dir)\n",
    )?;
    assert_skipped(
        "exec-program",
        &[
            b"exec_program()",
            b"exec_program(\"tool --with-inline-args\")",
            b"exec_program(tool ARGS a | b)",
            b"exec_program(tool OUTPUT_VARIABLE)",
            b"exec_program(tool ARGS COMMAND)",
            b"exec_program(tool ARGS)",
            b"exec_program(tool RETURN_VALUE rc RETURN_VALUE other)",
        ],
    )
}

#[test]
fn definitions_keep_quotes_brackets_comments_and_line_endings() -> Result<(), ModernizeError> {
    assert_rewrite(
        "add-definitions",
        b"\xef\xbb\xbfadd_definitions(-DFOO # \xff\r\n  \"/DBAR=one two\" [=[-DBAZ=1]=])\r\nmessage(  done )\r\n",
        b"\xef\xbb\xbfadd_compile_definitions(FOO # \xff\r\n  \"BAR=one two\" [=[BAZ=1]=])\r\nmessage(  done )\r\n",
    )?;
    assert_skipped(
        "add-definitions",
        &[
            b"add_definitions()",
            b"add_definitions(-Wall -DFOO)",
            b"add_definitions(${DEFINITIONS})",
            b"add_definitions(-D)",
            b"add_definitions(-DA;-Wall)",
            b"add_definitions(\"-D\")",
        ],
    )
}

#[test]
fn glob_places_flag_after_existing_options() -> Result<(), ModernizeError> {
    assert_rewrite(
        "glob-configure-depends",
        b"file(GLOB sources # glob\n  \"*.c\")\nfile(GLOB_RECURSE files FOLLOW_SYMLINKS LIST_DIRECTORIES false RELATIVE ${root} *.cc)\n",
        b"file(GLOB sources # glob\n  CONFIGURE_DEPENDS \"*.c\")\nfile(GLOB_RECURSE files FOLLOW_SYMLINKS LIST_DIRECTORIES false RELATIVE ${root} CONFIGURE_DEPENDS *.cc)\n",
    )?;
    assert_skipped(
        "glob-configure-depends",
        &[
            b"file(GLOB files CONFIGURE_DEPENDS *.c)",
            b"file(GLOB_RECURSE files LIST_DIRECTORIES false CONFIGURE_DEPENDS *.c)",
            b"file(GLOB files RELATIVE)",
            b"file(GLOB files *.c RELATIVE dir)",
            b"file(GLOB files LIST_DIRECTORIES maybe *.c)",
            b"file(GLOB_RECURSE files *.c FOLLOW_SYMLINKS)",
            b"file(GLOB files)",
            b"file(STRINGS input result)",
        ],
    )
}

#[test]
fn include_directories_handles_targets_before_and_after_the_command() -> Result<(), ModernizeError>
{
    assert_rewrite(
        "include-directories",
        b"add_library(core core.cc)\ninclude_directories(BEFORE SYSTEM # dirs\n  \"dir one\" another) # group\nadd_executable(app app.cc) # app\nadd_library(alias ALIAS core)\n",
        b"add_library(core core.cc)\ntarget_include_directories(core SYSTEM BEFORE PRIVATE # dirs\n  \"dir one\" another) # group\nadd_executable(app app.cc) # app\ntarget_include_directories(app SYSTEM BEFORE PRIVATE \"dir one\" another)\nadd_library(alias ALIAS core)\n",
    )?;
    assert_rewrite(
        "include-directories",
        b"include_directories(AFTER include)\nadd_executable(app app.cc)\n",
        b"add_executable(app app.cc)\ntarget_include_directories(app PRIVATE include)\n",
    )?;
    assert_skipped(
        "include-directories",
        &[
            b"include_directories(inc)",
            b"include_directories(inc)\nadd_library(api INTERFACE)",
            b"include_directories(inc)\nadd_library(dep STATIC IMPORTED)",
            b"include_directories(inc)\nif(ON)\n add_executable(app main.cc)\nendif()",
            b"add_executable(app main.cc)\nfunction(f)\n include_directories(inc)\nendfunction()",
            b"add_executable(app main.cc)\ninclude_directories(BEFORE AFTER inc)",
        ],
    )
}

#[test]
fn link_libraries_applies_only_to_supported_targets_in_the_file() -> Result<(), ModernizeError> {
    assert_rewrite(
        "link-libraries",
        b"link_libraries(debug debug_lib optimized release_lib)\nadd_library(x x.cc)\nadd_executable(y y.cc)\nlink_libraries(m # math\n  dl)\n",
        b"add_library(x x.cc)\ntarget_link_libraries(x PRIVATE debug debug_lib optimized release_lib)\nadd_executable(y y.cc)\ntarget_link_libraries(y PRIVATE debug debug_lib optimized release_lib)\ntarget_link_libraries(x PRIVATE m # math\n  dl)\ntarget_link_libraries(y PRIVATE m dl)\n",
    )?;
    assert_skipped(
        "link-libraries",
        &[
            b"link_libraries(m)",
            b"add_executable(app app.cc)\nlink_libraries()",
            b"add_executable(app app.cc)\nlink_libraries(PRIVATE m)",
            b"add_executable(app app.cc)\nlink_libraries(m debug)",
            b"add_executable(app app.cc)\nlink_libraries(m)\ntarget_link_libraries(app z)",
        ],
    )
}

#[test]
fn tll_keyword_preserves_link_items_and_legacy_signatures() -> Result<(), ModernizeError> {
    assert_rewrite(
        "tll-keyword",
        b"target_link_libraries(app # link\n  debug a optimized b ${LIBS})\n",
        b"target_link_libraries(app # link\n  PRIVATE debug a optimized b ${LIBS})\n",
    )?;
    assert_skipped(
        "tll-keyword",
        &[
            b"target_link_libraries(app)",
            b"target_link_libraries(app PRIVATE lib)",
            b"target_link_libraries(app PUBLIC lib)",
            b"target_link_libraries(app INTERFACE lib)",
            b"target_link_libraries(app LINK_PRIVATE lib)",
            b"target_link_libraries(app LINK_PUBLIC lib)",
            b"target_link_libraries(app LINK_INTERFACE_LIBRARIES lib)",
            b"target_link_libraries(app \"PUBLIC\" lib)",
            b"target_link_libraries(app m optimized)",
            b"target_link_libraries(app \"a\"b)",
        ],
    )
}

#[test]
fn cxx_standard_removes_only_the_flag_and_preserves_trivia() -> Result<(), ModernizeError> {
    for standard in [11, 14, 17, 20, 23] {
        let original =
            format!("set(CMAKE_CXX_FLAGS \"${{CMAKE_CXX_FLAGS}} -std=c++{standard}\")\n");
        let expected =
            format!("set(CMAKE_CXX_STANDARD {standard})\nset(CMAKE_CXX_STANDARD_REQUIRED ON)\n");
        assert_rewrite("cxx-std-flag", original.as_bytes(), expected.as_bytes())?;
    }
    assert_rewrite(
        "cxx-std-flag",
        b"if(ON)\r\n  string(APPEND CMAKE_CXX_FLAGS \" -Wall\" # flags\r\n    \" -std=c++20 -g\") # keep\r\nendif()\r\n",
        b"if(ON)\r\n  string(APPEND CMAKE_CXX_FLAGS \" -Wall\" # flags\r\n    \"  -g\") # keep\r\n  set(CMAKE_CXX_STANDARD 20)\r\n  set(CMAKE_CXX_STANDARD_REQUIRED ON)\r\nendif()\r\n",
    )?;
    assert_skipped(
        "cxx-std-flag",
        &[
            b"set(CMAKE_C_FLAGS \"-std=c++17\")",
            b"set(CMAKE_CXX_FLAGS_DEBUG \"-std=c++17\")",
            b"set(CMAKE_CXX_FLAGS \"-std=gnu++17\")",
            b"set(CMAKE_CXX_FLAGS \"-std=c++26\")",
            b"set(CMAKE_CXX_FLAGS \"-std=c++17\" CACHE STRING \"flags\")",
            b"set(CMAKE_CXX_FLAGS \"-DNAME=' -std=c++17 '\")",
            b"set(CMAKE_CXX_FLAGS \"-std=c++17 -std=gnu++20\")",
            b"string(APPEND CMAKE_CXX_FLAGS \"-DNAME=\" \"-std=c++17\")",
            b"string(APPEND CMAKE_CXX_FLAGS \"-std=c++17\" \"x\")",
        ],
    )
}

#[test]
fn python_preserves_supported_options_and_literals() -> Result<(), ModernizeError> {
    assert_rewrite(
        "legacy-find-python",
        b"find_package(PythonInterp 3.10 EXACT # version\n  REQUIRED)\nfind_package(\"PythonLibs\" QUIET # headers\n)\n",
        b"find_package(Python3 3.10 EXACT # version\n  REQUIRED COMPONENTS Interpreter)\nfind_package(\"Python3\" QUIET COMPONENTS Development # headers\n)\n",
    )?;
    assert_skipped(
        "legacy-find-python",
        &[
            b"find_package(Python3 COMPONENTS Interpreter)",
            b"find_package(Python)",
            b"find_package(${python} REQUIRED)",
            b"find_package(PythonLibs CONFIG)",
            b"find_package(PythonInterp COMPONENTS Custom)",
            b"find_package(PythonInterp NAMES NewName)",
        ],
    )
}

#[test]
fn minimum_version_compares_numeric_versions() -> Result<(), ModernizeError> {
    assert_rewrite(
        "min-version",
        b"cmake_minimum_required(VERSION # policies\n  \"3.9.12\" FATAL_ERROR)\ncmake_minimum_required(VERSION 2.8...3.20)\n",
        b"cmake_minimum_required(VERSION # policies\n  \"3.10...4.5\" FATAL_ERROR)\ncmake_minimum_required(VERSION 3.10...4.5)\n",
    )?;
    assert_skipped(
        "min-version",
        &[
            b"cmake_minimum_required(VERSION 3.10)",
            b"cmake_minimum_required(VERSION 3.10...4.4)",
            b"cmake_minimum_required(VERSION 4.0)",
            b"cmake_minimum_required(VERSION ${MIN})",
            b"cmake_minimum_required(VERSION 3.2x)",
            b"cmake_minimum_required(VERSION 3.9...<4.5)",
            b"cmake_minimum_required(VERSION 3.9 EXTRA)",
        ],
    )
}

#[test]
fn mixed_rules_share_insertions_and_leave_the_second_plan_empty() -> Result<(), ModernizeError> {
    let path = Path::new(PATH);
    let source = b"cmake_minimum_required(VERSION 3.9)\ninclude_directories(inc)\nlink_libraries(m)\nadd_executable(app app.cc) # keep\ntarget_link_libraries(app z)\nadd_definitions(-DFOO)\n";
    let expected = b"cmake_minimum_required(VERSION 3.10...4.5)\nadd_executable(app app.cc) # keep\ntarget_include_directories(app PRIVATE inc)\ntarget_link_libraries(app PRIVATE m)\ntarget_link_libraries(app PRIVATE z)\nadd_compile_definitions(FOO)\n";
    let options = options(&[]);
    let result = modernize_file(source, path, &options)?;
    assert_eq!(result.applied, 5);
    assert_eq!(result.output, expected);
    let second = plan_file(&result.output, path, &options);
    assert_eq!(second.error(), None);
    assert!(second.edits().is_empty());
    Ok(())
}

#[test]
fn comments_remain_when_the_original_directory_command_moves() -> Result<(), ModernizeError> {
    assert_rewrite(
        "include-directories",
        b"include_directories(#[[keep]] inc) # also keep\nadd_library(lib lib.cc)\n",
        b"#[[keep]]  # also keep\nadd_library(lib lib.cc)\ntarget_include_directories(lib PRIVATE inc)\n",
    )
}

#[test]
fn plan_rejects_changed_source_and_reports_invalid_cmake() {
    let path = Path::new(PATH);
    let opts = ModernizeOptions::default();
    let plan = plan_file(b"add_definitions(-DX)\n", path, &opts);
    assert_eq!(
        apply_plan(b"add_definitions(-DY)\n", &plan),
        Err(ModernizeError::StalePlan)
    );
    let invalid = b"add_definitions(-D";
    let plan = plan_file(invalid, path, &opts);
    assert!(matches!(
        plan.error(),
        Some(ModernizeError::Fix(FixError::Parse(_)))
    ));
    assert!(apply_plan(invalid, &plan).is_err());
    assert!(plan.edits().is_empty());
}

#[test]
fn unified_diff_uses_the_file_name_and_shows_only_changed_lines() {
    let path = Path::new("sub/CMakeLists.txt");
    let original = b"add_definitions(-DX)\n";
    let new = b"add_compile_definitions(X)\n";
    let diff = render_unified_diff(path, original, new);
    assert!(diff.starts_with("--- a/sub/CMakeLists.txt\n+++ b/sub/CMakeLists.txt\n"));
    assert!(diff.contains("\n-add_definitions(-DX)\n+add_compile_definitions(X)\n"));
    assert!(render_unified_diff(path, original, original).is_empty());
}

#[test]
fn directory_rewrites_enforce_the_expansion_limit() {
    use core::fmt::Write;

    let mut source = format!("include_directories({})\n", "a".repeat(4096));
    for index in 0..4500 {
        assert!(writeln!(source, "add_library(t{index} source.cc)").is_ok());
    }
    let plan = plan_file(
        source.as_bytes(),
        Path::new(PATH),
        &options(&["include-directories"]),
    );
    assert_eq!(plan.error(), Some(&ModernizeError::Budget));
    assert!(plan.edits().is_empty());
}

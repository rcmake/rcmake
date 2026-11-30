use std::error::Error;

use rcmake_host::{HostError, PureHost, ReadRange};

use super::*;

fn invoke(host: Arc<PureHost>, args: &[&str]) -> i32 {
    let argv = std::iter::once("ctest")
        .chain(args.iter().copied())
        .map(BString::from)
        .collect::<Vec<_>>();
    crate::main(&argv, host)
}

#[test]
fn checks_test_arguments_in_input_order() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        ctest_test(CAPTURE_CMAKE_ERROR captured INCLUDE)
        ctest_test(CAPTURE_CMAKE_ERROR captured QUIET QUIET)
        ctest_test(CAPTURE_CMAKE_ERROR captured INCLUDE_LABEL EXCLUDE_LABEL)
        ctest_test(CAPTURE_CMAKE_ERROR captured UNKNOWN INCLUDE)
        if(NOT captured EQUAL -1)
          message(FATAL_ERROR "Wrong captured error code")
        endif()
        "#,
    )?;
    assert_eq!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 0);
    assert_eq!(
        host.stream_bytes(Stream::Stderr),
        "requires a value for INCLUDE\n\
         called with more than one value for QUIET\n\
         Error after keyword \"INCLUDE_LABEL\":\n  missing required value\n\
         ctest_test called with unknown argument \"UNKNOWN\".\n",
    );
    Ok(())
}

#[test]
fn reports_first_start_group_without_a_value() -> Result<(), Box<dyn Error>> {
    for keyword in ["TRACK", "GROUP"] {
        let host = Arc::new(PureHost::default());
        host.seed_file(
            Path::new("/work/dashboard.cmake"),
            format!("ctest_start(Experimental {keyword} QUIET)").as_bytes(),
        )?;
        assert_eq!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 255);
        assert!(
            host.stream_bytes(Stream::Stderr)
                .to_string()
                .contains(&format!("{keyword} argument missing group name"))
        );
    }
    Ok(())
}

#[test]
fn configures_from_a_ctest_link_outside_the_install_directory() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::new("/work".into(), "/work/ctest".into()));
    let binary = Path::new("/install/bin/rcmake");
    let cmake = Path::new(if cfg!(windows) {
        "/install/bin/cmake.exe"
    } else {
        "/install/bin/cmake"
    });
    host.seed_file(binary, b"")?;
    host.symlink(binary, Path::new("/work/ctest"))?;
    host.symlink(binary, cmake)?;
    host.seed_file(
        Path::new("/work/src/CMakeLists.txt"),
        b"project(sample NONE)",
    )?;
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CTEST_CMAKE_GENERATOR Ninja)
        set(CTEST_CONFIGURATION_TYPE Debug)
        ctest_start(Experimental)
        ctest_configure()
    "#,
    )?;
    host.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing configure command"))?;
        assert_eq!(path::to_native(&command.program), cmake);
        assert!(
            command
                .args
                .iter()
                .any(|arg| arg == b"-DCMAKE_BUILD_TYPE:STRING=Debug")
        );
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    assert_eq!(invoke(host, &["-S", "dashboard.cmake"]), 0);
    Ok(())
}

#[test]
fn runs_dashboard_handlers_and_sets_script_variables() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(Path::new("/work/src/CMakeLists.txt"), b"project(test NONE)")?;
    host.seed_file(
        Path::new("/work/build/CTestTestfile.cmake"),
        br#"
        add_test(wanted runner)
        add_test(excluded unexpected)
        set_tests_properties(wanted PROPERTIES LABELS fast)
    "#,
    )?;
    host.seed_file(Path::new("/work/nested.cmake"), b"cmake_language(EXIT 7)")?;
    host.seed_file(Path::new("/work/dashboard.cmake"), br#"
        if(NOT CTEST_SCRIPT_NAME STREQUAL "dashboard.cmake" OR NOT CTEST_SCRIPT_ARG STREQUAL "a,b")
          message(FATAL_ERROR "Wrong script variables")
        endif()
        set(CTEST_SITE "test-site")
        set(CTEST_BUILD_NAME "test-build")
        set(CTEST_CMAKE_GENERATOR "Ninja")
        set(CTEST_SOURCE_DIRECTORY "/work/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CMAKE_COMMAND fake-cmake)
        ctest_start(Experimental TRACK "Test track")
        ctest_configure(OPTIONS "-DONE=1;-DTWO=2" RETURN_VALUE configure CAPTURE_CMAKE_ERROR captured)
        if(NOT configure EQUAL 0 OR NOT captured EQUAL 0)
          message(FATAL_ERROR "Configure failed")
        endif()
        ctest_build(TARGET sample CONFIGURATION Debug FLAGS [=[-v "two words"]=] NUMBER_WARNINGS warnings NUMBER_ERRORS errors RETURN_VALUE build)
        if(NOT build EQUAL 0 OR NOT warnings EQUAL 1 OR NOT errors EQUAL 0)
          message(FATAL_ERROR "Wrong build result")
        endif()
        ctest_test(INCLUDE_LABEL "^fast$" PARALLEL_LEVEL 2 STOP_ON_FAILURE OUTPUT_JUNIT junit.xml RETURN_VALUE test CAPTURE_CMAKE_ERROR captured)
        if(NOT test EQUAL -1 OR NOT captured EQUAL 0)
          message(FATAL_ERROR "Wrong test result")
        endif()
        ctest_run_script(nested.cmake RETURN_VALUE child)
        if(NOT child EQUAL 7)
          message(FATAL_ERROR "Wrong script exit code")
        endif()
        ctest_configure(SOURCE /work/missing CAPTURE_CMAKE_ERROR captured)
        if(NOT captured EQUAL -1)
          message(FATAL_ERROR "Missing configure error")
        endif()
    "#)?;
    host.set_command_handler(|_, request, _| {
        assert_eq!(request.cwd, Path::new("/work/build"));
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing dashboard command"))?;
        let (code, text): (_, &[u8]) = if command.program == "runner" {
            (12, b"test output")
        } else {
            assert_eq!(command.program, "fake-cmake");
            if command.args.first().is_some_and(|arg| arg == "--build") {
                assert_eq!(
                    command.args,
                    [
                        "--build",
                        ".",
                        "--config",
                        "Debug",
                        "--target",
                        "sample",
                        "--",
                        "-v",
                        "two words"
                    ]
                );
                (0, b"compiler: warning: sample\n")
            } else {
                assert_eq!(
                    command.args,
                    [
                        "-S/work/src",
                        "-B/work/build",
                        "-GNinja",
                        "-DONE=1",
                        "-DTWO=2"
                    ]
                );
                (0, b"")
            }
        };
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(code)],
            stdout: text.to_vec(),
            stderr: Vec::new(),
        })
    })?;
    assert_eq!(
        invoke(host.clone(), &["-S", "dashboard.cmake,a,b"]),
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    let dir = Path::new("/work/build");
    let tag = Tag::read(host.as_ref(), dir)?;
    assert_eq!(tag.track, "Test track");
    let xml = host.read(
        &dir.join("Testing").join(tag.stamp()).join("Test.xml"),
        ReadRange::All { limit: 16_384 },
    )?;
    let xml = String::from_utf8(xml)?;
    assert!(xml.contains("<Site BuildName=\"test-build\""));
    assert!(xml.contains("Name=\"test-site\""));
    assert!(xml.contains("<Test Status=\"failed\">"));
    assert!(xml.contains("<Value>12</Value>"));
    assert!(!xml.contains("excluded"));
    Ok(())
}

#[test]
fn starts_a_child_ctest_for_sp() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.set_command_handler(|_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing child CTest command"))?;
        assert_eq!(command.args, ["-S", "/work/dashboard.cmake,argument", "-V"]);
        assert!(
            request
                .env
                .iter()
                .any(|(key, value)| key.as_slice() == DEPTH_KEY && value == "1")
        );
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(3)],
            ..RunOutput::default()
        })
    })?;
    assert_eq!(invoke(host, &["-V", "-SP", "dashboard.cmake,argument"]), 3);
    Ok(())
}

#[test]
fn empties_only_build_directories_with_cmake_cache() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(Path::new("/work/build/CMakeCache.txt"), b"")?;
    host.seed_file(Path::new("/work/source/CMakeLists.txt"), b"")?;
    host.seed_file(
        Path::new("/work/empty.cmake"),
        b"ctest_empty_binary_directory(/work/build)",
    )?;
    host.seed_file(
        Path::new("/work/invalid.cmake"),
        b"ctest_empty_binary_directory(/work/source)",
    )?;
    assert_eq!(invoke(host.clone(), &["-S", "empty.cmake"]), 0);
    assert!(
        host.metadata(Path::new("/work/build"), Follow::Yes)
            .is_err()
    );
    assert_eq!(invoke(host.clone(), &["-S", "invalid.cmake"]), 255);
    assert!(
        host.metadata(Path::new("/work/source/CMakeLists.txt"), Follow::Yes)
            .is_ok()
    );
    Ok(())
}

#[test]
fn empties_a_build_directory_under_a_symlinked_ancestor() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(Path::new("/private/tmp/build/CMakeCache.txt"), b"")?;
    host.seed_file(Path::new("/private/tmp/other/CMakeCache.txt"), b"")?;
    host.symlink(Path::new("/private/tmp"), Path::new("/tmp"))?;
    host.symlink(Path::new("other"), Path::new("/private/tmp/link"))?;

    for (argument, expected) in [
        ("/tmp/build/", 0),
        ("/tmp/link", 255),
        ("/tmp/link/", 255),
        ("/tmp/link/.", 255),
        ("/", 255),
    ] {
        host.seed_file(
            Path::new("/work/empty.cmake"),
            format!("ctest_empty_binary_directory({argument})").as_bytes(),
        )?;
        assert_eq!(invoke(host.clone(), &["-S", "empty.cmake"]), expected);
    }
    assert!(
        host.metadata(Path::new("/private/tmp/build"), Follow::No)
            .is_err()
    );
    assert_eq!(
        host.metadata(Path::new("/tmp/link"), Follow::No)?.kind,
        FileKind::Symlink
    );
    assert_eq!(
        host.metadata(Path::new("/private/tmp/other/CMakeCache.txt"), Follow::No)?
            .kind,
        FileKind::File
    );
    Ok(())
}

#[test]
fn update_honors_version_options_and_counts_distinct_changed_files() -> Result<(), Box<dyn Error>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let host = Arc::new(PureHost::default());
    host.seed_file(Path::new("/work/src/.git/HEAD"), b"")?;
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CTEST_GIT_COMMAND fake-git)
        ctest_start(Experimental)
        set(CTEST_UPDATE_VERSION_OVERRIDE from-variable)
        ctest_update(VERSION_OVERRIDE from-argument RETURN_VALUE count)
        if(NOT count EQUAL 0)
          message(FATAL_ERROR "The version override changed files")
        endif()
        ctest_update(RETURN_VALUE count)
        if(NOT count EQUAL 0)
          message(FATAL_ERROR "The version variable changed files")
        endif()
        unset(CTEST_UPDATE_VERSION_OVERRIDE)
        ctest_update(VERSION_ONLY RETURN_VALUE count)
        if(NOT count EQUAL 0)
          message(FATAL_ERROR "The version query changed files")
        endif()
        ctest_update(RETURN_VALUE count)
        if(NOT count EQUAL 2)
          message(FATAL_ERROR "Wrong update count")
        endif()
        "#,
    )?;
    let calls = Arc::new(AtomicUsize::new(0));
    let commands = Arc::clone(&calls);
    host.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing update command"))?;
        assert_eq!(request.cwd, Path::new("/work/src"));
        assert_eq!(command.program, "fake-git");
        let (operation, output): (_, &[u8]) = match commands.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => ("rev-parse", b"1111111111111111111111111111111111111111\n"),
            2 => ("pull", b""),
            3 => ("rev-parse", b"2222222222222222222222222222222222222222\n"),
            4 => ("log", b"src/first.c\0src/second.c\0src/first.c\0"),
            _ => return Err(HostError::unsupported("Unexpected update command")),
        };
        assert_eq!(command.args.first(), Some(&BString::from(operation)));
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: output.to_vec(),
            ..RunOutput::default()
        })
    })?;
    assert_eq!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 0);
    assert_eq!(calls.load(Ordering::Relaxed), 5);
    let build = Path::new("/work/build");
    let tag = Tag::read(host.as_ref(), build)?;
    let report = build.join("Testing").join(tag.stamp()).join("Update.xml");
    let xml = host.read(&report, ReadRange::All { limit: 4096 })?;
    let xml = std::str::from_utf8(&xml)?;
    assert_eq!(xml.matches("<Updated>").count(), 2);
    assert!(xml.contains("<FullName>src/second.c</FullName>"));
    Ok(())
}

#[test]
fn collects_gcov_data_and_filters_coverage_by_multiple_labels() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    for name in ["first", "second", "excluded"] {
        host.seed_file(
            &Path::new("/work/src").join(format!("{name}.c")),
            b"int main(void) { return 0; }\n",
        )?;
    }
    host.seed_file(
        Path::new("/work/build/CMakeFiles/TargetDirectories.txt"),
        b"/work/build/CMakeFiles/sample.dir\n",
    )?;
    host.seed_file(
        Path::new("/work/build/CMakeFiles/sample.dir/Labels.txt"),
        b"/work/src/first.c\n fast\n/work/src/second.c\n slow\n/work/src/excluded.c\n ignored\n",
    )?;
    host.seed_file(
        Path::new("/work/build/CMakeFiles/sample.dir/sample.gcda"),
        b"",
    )?;
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CTEST_COVERAGE_COMMAND fake-gcov)
        ctest_start(Experimental)
        ctest_coverage(LABELS fast slow APPEND QUIET RETURN_VALUE result)
        if(NOT result EQUAL 0)
          message(FATAL_ERROR "Coverage failed")
        endif()
    "#,
    )?;
    host.set_command_handler(|host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing coverage command"))?;
        assert_eq!(command.program, "fake-gcov");
        for (name, hits) in [("first", "1"), ("second", "#####"), ("excluded", "1")] {
            let file = request.cwd.join(format!("{name}.c.gcov"));
            host.seed_file(
                &file,
                format!(
                    " -: 0:Source:/work/src/{name}.c\n {hits}: 1:int main(void) {{ return 0; }}\n"
                )
                .as_bytes(),
            )?;
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    assert_eq!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 0);
    let build = Path::new("/work/build");
    let tag = Tag::read(host.as_ref(), build)?;
    let report = build.join("Testing").join(tag.stamp()).join("Coverage.xml");
    let xml = host.read(&report, ReadRange::All { limit: 4096 })?;
    let xml = std::str::from_utf8(&xml)?;
    assert!(xml.contains("Append=\"true\""));
    assert!(xml.contains("Name=\"first.c\""));
    assert!(xml.contains("Name=\"second.c\""));
    assert!(!xml.contains("excluded.c"));
    assert!(xml.contains("<LOC>2</LOC>"));
    assert!(xml.contains("<PercentCoverage>50.00</PercentCoverage>"));
    Ok(())
}

#[test]
fn runs_dashboard_steps_in_order_and_combines_error_bits() -> Result<(), Box<dyn Error>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let host = Arc::new(PureHost::default());
    host.seed_file(
        Path::new("/work/src/CMakeLists.txt"),
        b"project(sample NONE)",
    )?;
    host.seed_file(
        Path::new("/work/build/DartConfiguration.tcl"),
        b"SourceDirectory: /work/src\nMakeCommand: builder \"two words\"\n",
    )?;
    let calls = Arc::new(AtomicUsize::new(0));
    let commands = Arc::clone(&calls);
    host.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing dashboard command"))?;
        let result = match commands.fetch_add(1, Ordering::Relaxed) {
            0 => {
                assert_eq!(request.cwd, Path::new("/work/src"));
                assert_eq!(command.args.first(), Some(&BString::from("-S")));
                ProcessResult::Exited(1)
            }
            1 => {
                assert_eq!(request.cwd, Path::new("/work/build"));
                assert_eq!(command.program, "builder");
                assert_eq!(command.args, [BString::from("two words")]);
                return Err(HostError::unsupported("Build process could not start"));
            }
            _ => return Err(HostError::unsupported("Unexpected dashboard command")),
        };
        Ok(RunOutput {
            results: vec![result],
            ..RunOutput::default()
        })
    })?;
    assert_eq!(
        invoke(
            host.clone(),
            &[
                "--build-dir",
                "/work/build",
                "-T",
                "Submit",
                "-T",
                "Build",
                "-T",
                "Configure"
            ]
        ),
        4 | 64
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn runs_dashboard_build_presets_from_the_build_directory() -> Result<(), Box<dyn Error>> {
    let (work, build_text) = if cfg!(windows) {
        ("C:/work", "C:/work/build")
    } else {
        ("/work", "/work/build")
    };
    let root = Path::new(work);
    let build = Path::new(build_text);
    let host = Arc::new(PureHost::new(root.into(), root.join("bin/ctest")));
    host.seed_file(
        &root.join("src/CMakePresets.json"),
        br#"{
            "version": 3,
            "configurePresets": [{"name": "setup", "generator": "Ninja", "binaryDir": "${sourceDir}/../build"}],
            "buildPresets": [{"name": "compile", "configurePreset": "setup"}]
        }"#,
    )?;
    host.seed_file(
        &build.join("DartConfiguration.tcl"),
        format!("SourceDirectory: {work}/src\nMakeCommand: unexpected\n").as_bytes(),
    )?;
    host.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing build command"))?;
        assert_eq!(request.cwd, build);
        assert_eq!(
            command.args,
            ["--build", ".", "--preset", "compile"].map(BString::from)
        );
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            ..RunOutput::default()
        })
    })?;
    assert_eq!(
        invoke(
            host.clone(),
            &[
                "--build-dir",
                build_text,
                "-T",
                "Build",
                "-D",
                "CTEST_BUILD_PRESET=compile",
                "-D",
                "CTEST_BUILD_COMMAND=ignored"
            ]
        ),
        0
    );
    let tag = Tag::read(host.as_ref(), build)?;
    assert!(
        host.metadata(
            &build.join("Testing").join(tag.stamp()).join("Build.xml"),
            Follow::Yes
        )
        .is_ok()
    );
    Ok(())
}

#[test]
fn dashboard_start_runs_checkout_before_source_validation() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/checkout/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CTEST_CHECKOUT_COMMAND [=[checkout "new tree"]=])
        set(CTEST_CVS_CHECKOUT ignored)
        ctest_start(Experimental QUIET)
    "#,
    )?;
    host.set_command_handler(|host, request, _| {
        assert_eq!(request.cwd, Path::new("/work/checkout"));
        let checkout = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing checkout command."))?;
        assert_eq!(checkout.program, "checkout");
        assert_eq!(checkout.args, ["new tree"]);
        host.create_dir_all(&request.cwd.join("src"))?;
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: b"finished\n".to_vec(),
            stderr: b"notice\n".to_vec(),
        })
    })?;
    assert_eq!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 0);
    let contents = host.read(
        Path::new("/work/build/Testing/Temporary/LastStart.log"),
        ReadRange::All { limit: 4096 },
    )?;
    let contents = std::str::from_utf8(&contents)?;
    assert!(contents.contains("--- Begin Initial Checkout ---"));
    assert!(contents.contains("co-out> finished\nco-err> notice\n"));
    assert!(contents.contains("--- End Initial Checkout ---"));
    assert!(
        host.metadata(Path::new("/work/build/Testing/TAG"), Follow::Yes)
            .is_ok()
    );
    Ok(())
}

#[test]
fn dashboard_start_reports_failed_checkout_on_stderr() -> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/checkout/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        set(CTEST_CHECKOUT_COMMAND checkout)
        ctest_start(Experimental QUIET)
        "#,
    )?;
    host.set_command_handler(|_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(1)],
            stdout: Vec::new(),
            stderr: b"checkout output\n".to_vec(),
        })
    })?;
    assert_ne!(invoke(host.clone(), &["-S", "dashboard.cmake"]), 0);
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(stderr.starts_with("Initial checkout failed!\n"), "{stderr}");
    assert!(stderr.contains("ctest_start unknown error."), "{stderr}");
    let log = host.read(
        Path::new("/work/build/Testing/Temporary/LastStart.log"),
        ReadRange::All { limit: 4096 },
    )?;
    assert_eq!(
        std::str::from_utf8(&log)?,
        "--- Begin Initial Checkout ---\ncheckout\nco-err> checkout output\n--- End Initial Checkout ---\n"
    );
    Ok(())
}

#[test]
fn ctest_submit_verbose_redacts_scheme_relative_and_invalid_submit_urls()
-> Result<(), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.create_dir_all(Path::new("/work/src"))?;
    host.create_dir_all(Path::new("/work/build"))?;
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        br#"
        set(CTEST_SOURCE_DIRECTORY "/work/src")
        set(CTEST_BINARY_DIRECTORY "/work/build")
        ctest_start(Experimental)
        ctest_submit(
            SUBMIT_URL "//user:secret@cdash.example/submit.php?token=xyz"
            RETURN_VALUE submit_rc
        )
        "#,
    )?;
    let _ = invoke(host.clone(), &["-V", "-S", "dashboard.cmake"]);
    let stdout = host.stream_bytes(Stream::Stdout).to_string();
    let stderr = host.stream_bytes(Stream::Stderr).to_string();
    assert!(
        stdout.contains("SubmitURL: <redacted-invalid-url>"),
        "stdout={stdout}\nstderr={stderr}"
    );
    for secret in ["user:secret", "secret", "xyz", "cdash.example"] {
        assert!(!stdout.contains(secret), "leaked in stdout: {stdout}");
        assert!(!stderr.contains(secret), "leaked in stderr: {stderr}");
    }
    Ok(())
}

type RecordedChildren = Arc<std::sync::Mutex<Vec<(PathBuf, Option<BString>)>>>;

/// Record the program and the `RCMAKE_ORACLE_MODE` value of each child.
fn record_children(host: &PureHost) -> Result<RecordedChildren, Box<dyn Error>> {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    host.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Missing configure command"))?;
        let mode = request
            .env
            .iter()
            .find(|(key, _)| key == "RCMAKE_ORACLE_MODE")
            .map(|(_, value)| value.clone());
        record
            .lock()
            .map_err(|_| HostError::unsupported("Poisoned record"))?
            .push((path::to_native(&command.program), mode));
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(1)],
            ..RunOutput::default()
        })
    })?;
    Ok(seen)
}

#[test]
fn builtin_configure_children_keep_compatibility_mode() -> Result<(), Box<dyn Error>> {
    let cmake_name = if cfg!(windows) { "cmake.exe" } else { "cmake" };
    for sibling in [false, true] {
        let host = Arc::new(PureHost::new("/work".into(), "/work/ctest".into()));
        let binary = Path::new("/install/bin/rcmake");
        host.seed_file(binary, b"")?;
        host.symlink(binary, Path::new("/work/ctest"))?;
        let cmake = Path::new("/install/bin").join(cmake_name);
        if sibling {
            host.symlink(binary, &cmake)?;
        }
        host.env_set(b"RCMAKE_ORACLE_MODE", Some(b"0"));
        host.seed_file(
            Path::new("/work/src/CMakeLists.txt"),
            b"project(sample NONE)\nfind_package(Missing REQUIRED)\n",
        )?;
        host.seed_file(
            Path::new("/work/build/DartConfiguration.tcl"),
            b"SourceDirectory: /work/src\n",
        )?;
        host.seed_file(
            Path::new("/work/dashboard.cmake"),
            br#"
            set(CTEST_SOURCE_DIRECTORY "/work/src")
            set(CTEST_BINARY_DIRECTORY "/work/build")
            set(CTEST_CMAKE_GENERATOR Ninja)
            ctest_start(Experimental)
            ctest_configure(CAPTURE_CMAKE_ERROR captured)
            set(CTEST_CONFIGURE_COMMAND "/install/bin/rcmake -S /work/src -B /work/build")
            ctest_configure(CAPTURE_CMAKE_ERROR captured)
        "#,
        )?;
        let seen = record_children(&host)?;
        invoke(host.clone(), &["-S", "dashboard.cmake"]);
        invoke(
            host.clone(),
            &["--build-dir", "/work/build", "-T", "Configure"],
        );
        let seen = seen.lock().map_err(|_| "poisoned record")?.clone();
        let one = Some(BString::from("1"));
        let zero = Some(BString::from("0"));
        let expected = if sibling {
            vec![
                (cmake.clone(), zero.clone()),
                (binary.to_path_buf(), zero.clone()),
                (cmake.clone(), zero),
            ]
        } else {
            vec![
                (binary.to_path_buf(), one.clone()),
                (binary.to_path_buf(), zero),
                (binary.to_path_buf(), one),
            ]
        };
        assert_eq!(seen, expected, "sibling cmake: {sibling}");
    }
    Ok(())
}

/// Runs `script` as a `ctest -S -VV` dashboard script over a build tree with
/// the tests in `tests`, and returns the exit code, stdout, and stderr.
fn run_test_script(tests: &str, script: &str) -> Result<(i32, String, String), Box<dyn Error>> {
    run_test_script_with(tests, script, &[], &[])
}

/// Runs [`run_test_script`] with the extra `ctest` arguments in `args` and the
/// extra files in `files` (pairs of path and content).
fn run_test_script_with(
    tests: &str,
    script: &str,
    args: &[&str],
    files: &[(&str, &str)],
) -> Result<(i32, String, String), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    host.seed_file(Path::new("/work/CTestTestfile.cmake"), tests.as_bytes())?;
    for (path, content) in files {
        host.seed_file(Path::new(path), content.as_bytes())?;
    }
    host.seed_file(
        Path::new("/work/test.cmake"),
        format!(
            "set(CTEST_SOURCE_DIRECTORY /work)\n\
             set(CTEST_BINARY_DIRECTORY /work)\n\
             ctest_start(Experimental QUIET)\n\
             {script}\n"
        )
        .as_bytes(),
    )?;
    host.set_command_handler(|_, _, _| {
        Ok(rcmake_host::RunOutput {
            results: vec![rcmake_host::ProcessResult::Exited(0)],
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    })?;
    let mut argv = vec!["-S", "/work/test.cmake", "-VV"];
    argv.extend_from_slice(args);
    let code = invoke(host.clone(), &argv);
    Ok((
        code,
        host.stream_bytes(rcmake_host::Stream::Stdout).to_string(),
        host.stream_bytes(rcmake_host::Stream::Stderr).to_string(),
    ))
}

#[test]
fn ctest_test_uses_the_script_timeout_and_its_default() -> Result<(), Box<dyn Error>> {
    // CTest does not read `TimeOut` from DartConfiguration.tcl in `-S` mode.
    let tests = "add_test(a runner)\n\
                 add_test(b runner)\n\
                 set_tests_properties(b PROPERTIES TIMEOUT 5)\n";
    let (code, stdout, stderr) = run_test_script(tests, "ctest_test()")?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.contains("1: Test timeout computed to be: 600\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("2: Test timeout computed to be: 5\n"),
        "{stdout}"
    );

    let (code, stdout, stderr) =
        run_test_script(tests, "set(CTEST_TEST_TIMEOUT 42.9)\nctest_test()")?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.contains("1: Test timeout computed to be: 42\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("2: Test timeout computed to be: 5\n"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn ctest_test_preset_timeout_does_not_override_the_script_timeout() -> Result<(), Box<dyn Error>> {
    // Only `ctest --preset` applies `execution.timeout`. `ctest_test(PRESET)`
    // keeps `CTEST_TEST_TIMEOUT`, or the default of 600 seconds.
    let presets = r#"{
        "version": 6,
        "configurePresets": [{"name": "setup", "generator": "Ninja", "binaryDir": "/work"}],
        "testPresets": [{"name": "check", "configurePreset": "setup", "execution": {"timeout": 7}}]
    }"#;
    let files = [("/work/CMakePresets.json", presets)];
    let tests = "add_test(a runner)\n";
    let (code, stdout, stderr) = run_test_script_with(
        tests,
        "set(CTEST_TEST_TIMEOUT 42)\nctest_test(PRESET check)",
        &[],
        &files,
    )?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.contains("1: Test timeout computed to be: 42\n"),
        "{stdout}"
    );
    let (code, stdout, stderr) =
        run_test_script_with(tests, "ctest_test(PRESET check)", &[], &files)?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.contains("1: Test timeout computed to be: 600\n"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn ctest_test_global_timeout_zero_uses_the_script_timeout() -> Result<(), Box<dyn Error>> {
    let tests = "add_test(a runner)\n";
    for timeout in ["0", "-3"] {
        let args = ["--timeout", timeout];
        let (code, stdout, stderr) = run_test_script_with(
            tests,
            "set(CTEST_TEST_TIMEOUT 42)\nctest_test()",
            &args,
            &[],
        )?;
        assert_eq!(code, 0, "{stdout}{stderr}");
        assert!(
            stdout.contains("1: Test timeout computed to be: 42\n"),
            "--timeout {timeout}: {stdout}"
        );
        let (code, stdout, stderr) = run_test_script_with(tests, "ctest_test()", &args, &[])?;
        assert_eq!(code, 0, "{stdout}{stderr}");
        assert!(
            stdout.contains("1: Test timeout computed to be: 600\n"),
            "--timeout {timeout}: {stdout}"
        );
    }
    // A positive `--timeout` has precedence over `CTEST_TEST_TIMEOUT`.
    let (code, stdout, stderr) = run_test_script_with(
        tests,
        "set(CTEST_TEST_TIMEOUT 42)\nctest_test()",
        &["--timeout", "9"],
        &[],
    )?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(
        stdout.contains("1: Test timeout computed to be: 9\n"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn ctest_test_returns_minus_one_on_a_dependency_cycle() -> Result<(), Box<dyn Error>> {
    let tests = "add_test(a runner)\n\
                 add_test(b runner)\n\
                 set_tests_properties(a PROPERTIES DEPENDS b)\n\
                 set_tests_properties(b PROPERTIES DEPENDS a)\n";
    let cycle = "Error: a cycle exists in the test dependency graph for the test \"a\".\n\
                 Please fix the cycle and run ctest again.\n";

    // The script continues after the error, and the error fails the script.
    let (code, stdout, stderr) = run_test_script(
        tests,
        "ctest_test(RETURN_VALUE result)\nmessage(\"result=${result}\")",
    )?;
    assert_eq!(code, 255, "{stdout}{stderr}");
    assert_eq!(stderr, format!("{cycle}result=-1\n"));

    // `CAPTURE_CMAKE_ERROR` captures the error, so the script passes.
    let (code, stdout, stderr) = run_test_script(
        tests,
        "ctest_test(RETURN_VALUE result CAPTURE_CMAKE_ERROR captured)\n\
         message(\"result=${result} captured=${captured}\")",
    )?;
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert_eq!(stderr, format!("{cycle}result=-1 captured=-1\n"));
    Ok(())
}

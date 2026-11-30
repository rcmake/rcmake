use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_host::{CommandSpec, Host, ProcessResult, PureHost, RunOutput, Stream, path};

use super::{
    Analysis, Checker, Defects, SetupError, Style, bounds_checker, cuda, parse_arguments, purify,
    sanitizer, valgrind,
};
use crate::dart::Configuration;
use crate::main;

type TestResult = Result<(), Box<dyn Error>>;

fn configuration(settings: &[(&str, &str)]) -> Configuration {
    let mut configuration = Configuration::default();
    for (key, value) in settings {
        configuration.set(key.as_bytes(), value.as_bytes());
    }
    configuration
}

fn checker(host: &PureHost, settings: &[(&str, &str)]) -> Result<Checker, SetupError> {
    Checker::new(
        host,
        Path::new("/work"),
        &configuration(settings),
        &BString::from("/bin/cmake"),
    )
}

fn host_with(files: &[&str]) -> Result<PureHost, Box<dyn Error>> {
    let host = PureHost::default();
    for file in files {
        host.seed_file(Path::new(file), b"")?;
    }
    Ok(host)
}

fn wrapped(checker: &Checker, host: &PureHost) -> Vec<String> {
    let command = CommandSpec {
        program: "/work/test".into(),
        args: vec!["arg".into()],
    };
    let wrapped = checker.wrap(host, &command, 3);
    std::iter::once(wrapped.program)
        .chain(wrapped.args)
        .map(|arg| arg.to_string())
        .collect()
}

fn analysis(defects: &Defects) -> Analysis {
    Analysis {
        log: String::new(),
        counts: vec![0; defects.names.len()],
        defects: 0,
    }
}

/// Returns the `<long name> - <count>` lines for an analysis.
fn summary(defects: &Defects, analysis: &Analysis) -> Vec<String> {
    analysis
        .counts
        .iter()
        .enumerate()
        .filter(|(_, count)| **count > 0)
        .map(|(index, count)| {
            let name = defects
                .names
                .get(index)
                .map_or("", |(_, long)| long.as_str());
            format!("{name} - {count}")
        })
        .collect()
}

#[test]
fn selects_the_checker_from_the_command_name_and_type() -> TestResult {
    let host = host_with(&[
        "/tools/valgrind",
        "/tools/purify",
        "/tools/pseudo_BC",
        "/tools/compute-sanitizer",
        "/tools/cuda-memcheck",
        "/tools/drmemory",
        "/tools/custom",
    ])?;
    for (command, kind, style) in [
        ("/tools/valgrind", "", Style::Valgrind),
        ("/tools/custom", "Valgrind", Style::Valgrind),
        ("/tools/purify", "", Style::Purify),
        ("/tools/pseudo_BC", "", Style::BoundsChecker),
        ("/tools/compute-sanitizer", "", Style::CudaSanitizer),
        ("/tools/cuda-memcheck", "", Style::CudaSanitizer),
        ("/tools/drmemory", "", Style::DrMemory),
        ("/tools/custom", "Purify", Style::Purify),
        ("/tools/custom", "CudaSanitizer", Style::CudaSanitizer),
        ("/tools/custom", "BoundsChecker", Style::BoundsChecker),
        ("", "ThreadSanitizer", Style::Thread),
    ] {
        let checker = checker(
            &host,
            &[("MemoryCheckCommand", command), ("MemoryCheckType", kind)],
        )
        .map_err(|error| error.message)?;
        assert_eq!(checker.style, style, "{command} {kind}");
    }
    let legacy =
        checker(&host, &[("ValgrindCommand", "/tools/custom")]).map_err(|error| error.message)?;
    assert_eq!(legacy.style, Style::Valgrind);
    Ok(())
}

#[test]
fn reports_checkers_that_cannot_start() -> TestResult {
    let host = host_with(&["/tools/custom", "/tools/valgrind"])?;
    assert_eq!(
        checker(&host, &[("MemoryCheckCommand", "/tools/missing")]).err(),
        Some(SetupError {
            message:
                "Memory checker (MemoryCheckCommand) not set, or cannot find the specified program."
                    .into(),
            error: false,
        })
    );
    assert_eq!(
        checker(&host, &[("MemoryCheckCommand", "/tools/custom")]).err(),
        Some(SetupError {
            message: "Do not understand memory checker: /tools/custom".into(),
            error: true,
        })
    );
    assert_eq!(
        checker(
            &host,
            &[
                ("MemoryCheckCommand", "/tools/valgrind"),
                ("MemoryCheckSuppressionFile", "/work/does-not-exist"),
            ]
        )
        .err(),
        Some(SetupError {
            message: "Cannot find memory checker suppression file: /work/does-not-exist".into(),
            error: true,
        })
    );
    Ok(())
}

#[test]
fn wraps_test_commands_for_each_checker() -> TestResult {
    let host = host_with(&[
        "/tools/valgrind",
        "/tools/purify",
        "/tools/BC",
        "/tools/compute-sanitizer",
        "/work/supp.txt",
    ])?;
    let log = "/work/Testing/Temporary/MemoryChecker.3.log";
    let valgrind = checker(
        &host,
        &[
            ("MemoryCheckCommand", "/tools/valgrind"),
            ("MemoryCheckSuppressionFile", "/work/supp.txt"),
        ],
    )
    .map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&valgrind, &host),
        [
            "/tools/valgrind",
            &format!("--log-file={log}"),
            "-q",
            "--tool=memcheck",
            "--leak-check=yes",
            "--show-reachable=yes",
            "--num-callers=50",
            "--suppressions=/work/supp.txt",
            "/work/test",
            "arg",
        ]
    );
    let custom = checker(
        &host,
        &[
            ("MemoryCheckCommand", "/tools/valgrind"),
            ("MemoryCheckCommandOptions", "--log-file= \"--a b\""),
        ],
    )
    .map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&custom, &host),
        [
            "/tools/valgrind",
            &format!("--log-file={log}"),
            "--log-file=",
            "--a b",
            "/work/test",
            "arg",
        ]
    );
    let purify = checker(&host, &[("MemoryCheckCommand", "/tools/purify")])
        .map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&purify, &host),
        [
            "/tools/purify",
            &format!("-log-file={log}"),
            "/work/test",
            "arg"
        ]
    );
    let bounds =
        checker(&host, &[("MemoryCheckCommand", "/tools/BC")]).map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&bounds, &host),
        [
            "/tools/BC",
            "/B",
            "/work/Testing/Temporary/MemoryChecker.3.DPbd",
            "/X",
            log,
            "/M",
            "/work/test",
            "arg",
        ]
    );
    let cuda = checker(&host, &[("MemoryCheckCommand", "/tools/compute-sanitizer")])
        .map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&cuda, &host),
        [
            "/tools/compute-sanitizer",
            "--log-file",
            log,
            "--tool",
            "memcheck",
            "--leak-check",
            "full",
            "/work/test",
            "arg",
        ]
    );
    let address = checker(
        &host,
        &[
            ("MemoryCheckType", "AddressSanitizer"),
            ("MemoryCheckSanitizerOptions", "report_bugs=1"),
            ("MemoryCheckSuppressionFile", "/work/supp.txt"),
        ],
    )
    .map_err(|error| error.message)?;
    assert_eq!(
        wrapped(&address, &host),
        [
            "/bin/cmake",
            "-E",
            "env",
            &format!("ASAN_OPTIONS=log_path='{log}':suppressions=/work/supp.txt:report_bugs=1"),
            "/work/test",
            "arg",
        ]
    );
    Ok(())
}

#[test]
fn parses_arguments_with_quotes() {
    assert_eq!(
        parse_arguments(b" -a  \"b c\" d\"e f\" "),
        ["-a", "b c", "de f"].map(BString::from)
    );
    assert!(parse_arguments(b"   ").is_empty());
}

#[test]
fn counts_valgrind_defects_and_puts_other_output_last() {
    let defects = Defects::new(Style::Valgrind);
    let mut result = analysis(&defects);
    valgrind(
        "program output\n\
         ==12== Invalid read of size 4\n\
         ==12==    at 0x1: main\n\
         ==12== 40 bytes in 1 blocks are definitely lost in loss record 1 of 2\n\
         ==12== Mismatched free() / delete / delete []\n\
         ==12== Conditional jump or move depends on uninitialised value(s)\n\
         ==12== Invalid write of size 8\n\
         ==12== 8 bytes in 1 blocks are still reachable in loss record 2 of 2\n",
        &defects,
        &mut result,
    );
    assert_eq!(result.defects, 6);
    assert_eq!(
        summary(&defects, &result),
        [
            "Mismatched deallocation - 1",
            "IPW - 1",
            "Memory Leak - 1",
            "Potential Memory Leak - 1",
            "Uninitialized Memory Conditional - 1",
            "Uninitialized Memory Read - 1",
        ]
    );
    assert!(
        result
            .log
            .starts_with("<b>UMR</b> ==12== Invalid read of size 4\n==12==    at 0x1: main\n")
    );
    assert!(result.log.ends_with("program output\n"));
}

#[test]
fn counts_purify_defects_and_reports_unknown_faults() {
    let host = PureHost::default();
    let defects = Defects::new(Style::Purify);
    let mut result = analysis(&defects);
    purify(
        &host,
        "[W] ABR: read\n[E] MLK: leak\n[I] ZZZZ: other\nplain\n",
        &defects,
        &mut result,
    );
    assert_eq!(
        summary(&defects, &result),
        ["Threading Problem - 1", "Memory Leak - 1"]
    );
    assert!(
        result
            .log
            .contains("*** Unknown Purify memory fault: ZZZZ\n[I] ZZZZ: other\n")
    );
    assert_eq!(
        host.stream_bytes(Stream::Stderr),
        "Unknown Purify memory fault: ZZZZ\n"
    );
}

#[test]
fn counts_sanitizer_defects_by_their_names() {
    let mut defects = Defects::new(Style::Address);
    let mut result = analysis(&defects);
    sanitizer(
        Style::Address,
        "==1==ERROR: AddressSanitizer: heap-use-after-free on address 0x1\n\
         Direct leak of 4 byte(s)\n\
         Indirect leak of 8 byte(s)\n\
         Direct leak of 2 byte(s)\n",
        &mut defects,
        &mut result,
    );
    assert_eq!(
        summary(&defects, &result),
        [
            "heap-use-after-free - 1",
            "Direct leak - 2",
            "Indirect leak - 1"
        ]
    );
    let mut defects = Defects::new(Style::Leak);
    let mut result = analysis(&defects);
    sanitizer(
        Style::Leak,
        "WARNING: ThreadSanitizer: data race (pid=9)\nDirect leak of 1 byte(s)\n",
        &mut defects,
        &mut result,
    );
    assert_eq!(summary(&defects, &result), ["Direct leak - 1"]);
    let mut defects = Defects::new(Style::Thread);
    let mut result = analysis(&defects);
    sanitizer(
        Style::Thread,
        "WARNING: ThreadSanitizer: data race (pid=9)\n",
        &mut defects,
        &mut result,
    );
    assert_eq!(summary(&defects, &result), ["data race - 1"]);
    let mut defects = Defects::new(Style::UndefinedBehavior);
    let mut result = analysis(&defects);
    sanitizer(
        Style::UndefinedBehavior,
        "a.c:1: runtime error: signed integer overflow\n",
        &mut defects,
        &mut result,
    );
    assert_eq!(summary(&defects, &result), ["signed integer overflow - 1"]);
}

#[test]
fn counts_cuda_sanitizer_defects_and_skips_false_positives() {
    let mut defects = Defects::new(Style::CudaSanitizer);
    let mut result = analysis(&defects);
    cuda(
        "========= CUDA-MEMCHECK\n\
         ========= Uninitialized __global__ memory read of size 4\n\
         ========= Unused memory in allocation 0x1 of size 16 bytes\n\
         ========= Invalid __global__ read of size 4\n\
         ========= Program hit cudaErrorLaunchFailure (error 4) due to \"x\" on CUDA API call to cudaDeviceSynchronize.\n\
         ========= Leaked 64 bytes at 0x2\n\
         ========= ERROR: Potential WAR hazard detected at __shared__ 0x0 in block (0,0,0) :\n\
         ========= ERROR: Race reported between Write access at 0x1 and Read access at 0x2\n\
         ========= Barrier error detected. Divergent thread(s) in warp\n\
         ========= Fatal UVM GPU fault of type invalid pde\n\
         ========= Error: No attachable process found. compute-sanitizer timed-out.\n\
         ========= ERROR SUMMARY: 2 errors\n\
         other output\n",
        &mut defects,
        &mut result,
    );
    assert_eq!(
        summary(&defects, &result),
        [
            "Uninitialized __global__ memory read - 1",
            "Unused memory - 1",
            "Invalid __global__ read - 1",
            "cudaErrorLaunchFailure - 1",
            "Memory leak - 1",
            "Potential WAR hazard detected - 1",
            "Race reported - 1",
            "Barrier error - 1",
            "Fatal UVM GPU fault - 1",
        ]
    );
    assert_eq!(result.defects, 9);
    assert!(result.log.ends_with("other output\n"));
}

#[test]
fn reads_bounds_checker_xml_after_the_marker() {
    let defects = Defects::new(Style::BoundsChecker);
    let mut result = analysis(&defects);
    let errors = bounds_checker(
        "test output\n\
         ******######*****Begin BOUNDS CHECKER XML******######******\n\
         <Results>\n\
         <MemoryLeak Size=\"4\"/>\n\
         <Error ErrorCategory=\"Read Overrun\" Line=\"3\"/>\n\
         <Error ErrorCategory=\"Dangling Pointer\"/>\n\
         <Error/>\n\
         </Results>\n",
        &mut result,
    );
    assert_eq!(errors, ["No Category found in Bounds checker XML"]);
    assert_eq!(
        summary(&defects, &result),
        [
            "Threading Problem - 1",
            "ABW - 1",
            "FMR - 1",
            "Memory Leak - 1"
        ]
    );
    assert!(result.log.contains("MemoryLeak:\n   Size - 4\n\n"));
    let mut empty = analysis(&defects);
    assert_eq!(
        bounds_checker("no xml\n", &mut empty),
        ["Error parsing XML in stream at line 1: no element found"]
    );
    assert_eq!(empty.defects, 0);
}

/// A `ctest -S` run on a pure host with fake memory checkers.
struct Run {
    host: Arc<PureHost>,
}

impl Run {
    fn new(script: &str, extra_tests: &str) -> Result<Self, Box<dyn Error>> {
        let host = Arc::new(PureHost::default());
        host.seed_file(
            Path::new("/work/CTestTestfile.cmake"),
            format!("add_test(RunCMake /work/run --version)\n{extra_tests}").as_bytes(),
        )?;
        for tool in ["/tools/valgrind", "/tools/custom", "/tools/fail"] {
            host.seed_file(Path::new(tool), b"")?;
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
        host.set_command_handler(|host, request, _| {
            let exit = |code| {
                Ok(RunOutput {
                    results: vec![ProcessResult::Exited(code)],
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            };
            let Some(command) = request.pipeline.first() else {
                return exit(1);
            };
            if command.program == "/tools/fail" {
                return exit(1);
            }
            if command.program == "/tools/valgrind" {
                let log = command
                    .args
                    .iter()
                    .rev()
                    .find_map(|arg| arg.strip_prefix(b"--log-file=".as_slice()))
                    .filter(|log| !log.is_empty());
                if let Some(log) = log {
                    host.seed_file(
                        &path::to_native(log),
                        b"==7== Invalid read of size 4\n==7== 4 bytes in 1 blocks are definitely lost in loss record 1 of 1\n",
                    )?;
                }
            }
            if command.args.get(..2) == Some(&[BString::from("-E"), BString::from("env")])
                && let Some(log) = command
                    .args
                    .get(2)
                    .and_then(|value| value.strip_prefix(b"ASAN_OPTIONS=log_path='".as_slice()))
                    .and_then(|value| value.split(|&byte| byte == b'\'').next())
            {
                let mut file = log.to_vec();
                file.extend_from_slice(b".4242");
                host.seed_file(
                    &path::to_native(&file),
                    b"==1==ERROR: AddressSanitizer: stack-buffer-overflow on address 0x1\n",
                )?;
            }
            exit(0)
        })?;
        Ok(Self { host })
    }

    fn invoke(&self) -> i32 {
        self.invoke_with("-V")
    }

    fn invoke_with(&self, verbosity: &str) -> i32 {
        let argv: Vec<_> = ["ctest", "-S", "/work/test.cmake", verbosity]
            .into_iter()
            .map(BString::from)
            .collect();
        main(&argv, self.host.clone())
    }

    fn stream(&self, stream: Stream) -> String {
        self.host.stream_bytes(stream).to_string()
    }

    fn xml(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let tag = self.host.read(
            Path::new("/work/Testing/TAG"),
            rcmake_host::ReadRange::All { limit: 4096 },
        )?;
        let stamp = BString::from(tag)
            .to_string()
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        let file = format!("/work/Testing/{stamp}/{name}");
        Ok(BString::from(self.host.read(
            Path::new(&file),
            rcmake_host::ReadRange::All { limit: 1 << 20 },
        )?)
        .to_string())
    }
}

#[test]
fn ctest_memcheck_runs_valgrind_and_writes_dynamic_analysis() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         ctest_memcheck(RETURN_VALUE result DEFECT_COUNT defects)\n\
         message(\"result=${result} defects=${defects}\")",
        "",
    )?;
    let code = run.invoke();
    let stdout = run.stream(Stream::Stdout);
    assert_eq!(code, 0, "{}{stdout}", run.stream(Stream::Stderr));
    assert!(stdout.contains("Memory check project /work\n"), "{stdout}");
    assert!(stdout.contains("1/1 MemCheck #1: RunCMake "), "{stdout}");
    assert!(
        stdout.contains(
            "-- Processing memory checking output:\n\
             1/1 MemCheck: #1: RunCMake .........................   Defects: 2\n\
             MemCheck log files can be found here: (<#> corresponds to test number)\n\
             /work/Testing/Temporary/MemoryChecker.<#>.log\n\
             Memory checking results:\n\
             Memory Leak - 1\n\
             Uninitialized Memory Read - 1\n"
        ),
        "{stdout}"
    );
    assert!(run.stream(Stream::Stderr).contains("result=0 defects=2"));
    let xml = run.xml("DynamicAnalysis.xml")?;
    assert!(
        xml.contains("<DynamicAnalysis Checker=\"Valgrind\">"),
        "{xml}"
    );
    assert!(xml.contains("<Test>./RunCMake</Test>"), "{xml}");
    assert!(
        xml.contains("<Defect type=\"Memory Leak\">1</Defect>"),
        "{xml}"
    );
    assert!(
        xml.contains("<Defect Type=\"Uninitialized Memory Read\"/>"),
        "{xml}"
    );
    assert!(
        xml.contains("&lt;b&gt;UMR&lt;/b&gt; ==7== Invalid read of size 4"),
        "{xml}"
    );
    assert!(run.xml("DynamicAnalysis-Test.xml")?.contains("<Testing>"));
    assert!(run.xml("Test.xml").is_err());
    Ok(())
}

#[test]
fn ctest_memcheck_reads_sanitizer_logs_with_the_process_id() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_TYPE AddressSanitizer)\n\
         ctest_memcheck(DEFECT_COUNT defects)\n\
         message(\"defects=${defects}\")",
        "",
    )?;
    assert_eq!(run.invoke(), 0, "{}", run.stream(Stream::Stderr));
    assert!(
        run.stream(Stream::Stdout)
            .contains("stack-buffer-overflow - 1\n")
    );
    assert!(run.stream(Stream::Stderr).contains("defects=1"));
    assert!(
        run.host
            .metadata(
                Path::new("/work/Testing/Temporary/MemoryChecker.1.log"),
                rcmake_host::Follow::Yes
            )
            .is_ok()
    );
    assert!(
        run.xml("DynamicAnalysis.xml")?
            .contains("Checker=\"AddressSanitizer\"")
    );
    Ok(())
}

#[test]
fn ctest_memcheck_warns_when_the_checker_is_missing() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/missing)\n\
         ctest_memcheck(RETURN_VALUE result)\n\
         message(\"result=${result}\")",
        "",
    )?;
    assert_eq!(run.invoke(), 0);
    let stderr = run.stream(Stream::Stderr);
    assert!(
        stderr.contains(
            "Memory checker (MemoryCheckCommand) not set, or cannot find the specified program.\n"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("result=-1"), "{stderr}");
    assert!(
        run.stream(Stream::Stdout)
            .contains("Memory check project /work\n")
    );
    Ok(())
}

#[test]
fn ctest_memcheck_fails_for_an_unknown_checker() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/custom)\nctest_memcheck()",
        "",
    )?;
    assert_eq!(run.invoke(), 255);
    assert!(
        run.stream(Stream::Stderr)
            .contains("Do not understand memory checker: /tools/custom\n")
    );
    Ok(())
}

#[test]
fn ctest_memcheck_reports_a_missing_log_file() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         set(CTEST_MEMORYCHECK_COMMAND_OPTIONS \"--log-file=\")\n\
         ctest_memcheck()",
        "",
    )?;
    assert_eq!(run.invoke(), 0);
    assert!(run.stream(Stream::Stderr).contains(
        "Cannot find memory tester output file: /work/Testing/Temporary/MemoryChecker.1.log\n"
    ));
    Ok(())
}

#[test]
fn ctest_memcheck_runs_custom_commands_and_ignores_tests() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         set(CTEST_CUSTOM_MEMCHECK_IGNORE Other)\n\
         set(CTEST_CUSTOM_PRE_MEMCHECK \"/tools/valgrind pre\")\n\
         set(CTEST_CUSTOM_POST_MEMCHECK \"/tools/fail post\")\n\
         ctest_memcheck(RETURN_VALUE result)\n\
         message(\"result=${result}\")",
        "add_test(Other /work/other)\n",
    )?;
    assert_eq!(run.invoke(), 255);
    let stdout = run.stream(Stream::Stdout);
    assert!(!stdout.contains("Other"), "{stdout}");
    let stderr = run.stream(Stream::Stderr);
    assert!(
        stderr.contains(
            "Problem running command: /tools/fail post\nProblem executing post-memcheck command(s).\n"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("result=-1"), "{stderr}");
    let failing = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         set(CTEST_CUSTOM_PRE_MEMCHECK /tools/fail)\n\
         ctest_memcheck()",
        "",
    )?;
    assert_eq!(failing.invoke(), 255);
    assert!(failing.stream(Stream::Stderr).contains(
        "Problem running command: /tools/fail\nProblem executing pre-memcheck command(s).\n"
    ));
    assert!(!failing.stream(Stream::Stdout).contains("MemCheck #1"));
    Ok(())
}

#[test]
fn ctest_memcheck_quiet_prints_only_the_summary() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\nctest_memcheck(QUIET)",
        "",
    )?;
    assert_eq!(run.invoke(), 0);
    let stdout = run.stream(Stream::Stdout);
    assert!(
        !stdout.contains("Processing memory checking output"),
        "{stdout}"
    );
    assert!(!stdout.contains("Memory check project"), "{stdout}");
    Ok(())
}

#[test]
fn ctest_memcheck_prints_the_memory_check_command_before_the_test_command() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         ctest_memcheck()",
        "add_test(RunCMakeAgain /work/run --version)\n",
    )?;
    let code = run.invoke_with("-VV");
    let stdout = run.stream(Stream::Stdout);
    assert_eq!(code, 0, "{}{stdout}", run.stream(Stream::Stderr));
    let options = "\"-q\" \"--tool=memcheck\" \"--leak-check=yes\" \
                   \"--show-reachable=yes\" \"--num-callers=50\"";
    for (index, name) in [(1, "RunCMake"), (2, "RunCMakeAgain")] {
        let log = format!("\"--log-file=/work/Testing/Temporary/MemoryChecker.{index}.log\"");
        let expected = format!(
            "    Start {index}: {name}\n\
             Memory check command: /tools/valgrind {log} {options}\n\
             \n\
             {index}: MemCheck command: /tools/valgrind {log} {options} "
        );
        assert!(stdout.contains(&expected), "{expected}\n---\n{stdout}");
    }
    Ok(())
}

#[test]
fn ctest_memcheck_prints_the_sanitizer_environment_unquoted_on_the_first_line() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_TYPE AddressSanitizer)\n\
         ctest_memcheck()",
        "",
    )?;
    let code = run.invoke_with("-VV");
    let stdout = run.stream(Stream::Stdout);
    assert_eq!(code, 0, "{}{stdout}", run.stream(Stream::Stderr));
    let environment = "ASAN_OPTIONS=log_path='/work/Testing/Temporary/MemoryChecker.1.log'";
    let first = format!(" \"-E\" \"env\" {environment}\n\n1: MemCheck command: ");
    let second = format!("\"-E\" \"env\" \"{environment}\" \"/work/run\" \"--version\"\n");
    let (_, rest) = stdout
        .split_once("Memory check command: ")
        .ok_or("no memory check command")?;
    let (_, rest) = rest
        .split_once(&first)
        .ok_or(format!("{first}\n---\n{stdout}"))?;
    let (_, rest) = rest.split_once(' ').ok_or("no program")?;
    assert!(rest.starts_with(&second), "{second}\n---\n{stdout}");
    Ok(())
}

#[test]
fn quiet_ctest_memcheck_omits_the_memory_check_command() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         ctest_memcheck(QUIET)",
        "",
    )?;
    let code = run.invoke_with("-VV");
    let stdout = run.stream(Stream::Stdout);
    assert_eq!(code, 0, "{}{stdout}", run.stream(Stream::Stderr));
    assert!(!stdout.contains("Memory check command:"), "{stdout}");
    Ok(())
}

#[test]
fn ctest_memcheck_returns_minus_one_on_a_dependency_cycle() -> TestResult {
    let run = Run::new(
        "set(CTEST_MEMORYCHECK_COMMAND /tools/valgrind)\n\
         set(defects unset)\n\
         ctest_memcheck(RETURN_VALUE result DEFECT_COUNT defects)\n\
         message(\"result=${result} defects=${defects}\")",
        "add_test(Other /work/run)\n\
         set_tests_properties(RunCMake PROPERTIES DEPENDS Other)\n\
         set_tests_properties(Other PROPERTIES DEPENDS RunCMake)\n",
    )?;
    let code = run.invoke();
    let stderr = run.stream(Stream::Stderr);
    assert_eq!(code, 255, "{stderr}");
    assert!(
        stderr.starts_with("Error: a cycle exists in the test dependency graph for the test "),
        "{stderr}"
    );
    // `ctest_memcheck()` sets `DEFECT_COUNT` to 0 when the handler fails.
    assert!(stderr.ends_with("result=-1 defects=0\n"), "{stderr}");
    Ok(())
}

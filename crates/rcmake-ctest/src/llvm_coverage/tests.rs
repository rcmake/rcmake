use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rcmake_base::BString;
use rcmake_host::{Follow, Host, ProcessResult, PureHost, ReadRange, RunOutput, Stream, path};

use super::{LcovFile, merge_test, parse_lcov, profile_pattern, profile_stem};
use crate::main;

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn parses_lcov_source_and_line_records() {
    let files = parse_lcov(
        b"TN:\nSF:/work/src/a.c\nFN:1,main\nDA:1,4\nDA:2,0,abc\nBRDA:2,0,0,1\nDA:x,1\nDA:0,9\nend_of_record\nSF:/work/src/b.c\r\nDA:3,12\r\nend_of_record\n",
    );
    assert_eq!(
        files,
        [
            LcovFile {
                source: "/work/src/a.c".into(),
                lines: vec![(1, 4), (2, 0)],
            },
            LcovFile {
                source: "/work/src/b.c".into(),
                lines: vec![(3, 12)],
            },
        ]
    );
}

#[test]
fn names_profiles_after_the_test() {
    assert_eq!(profile_stem(b"suite/case\\one"), "suite_case_one");
    assert_eq!(
        profile_pattern(Path::new("/work/sub"), "case"),
        "/work/sub/case_%p.profraw"
    );
}

/// The command lines that a fake tool host received.
type Commands = Arc<Mutex<Vec<Vec<String>>>>;

/// Records the commands and makes `llvm-profdata` write its `-o` file.
fn tool_host(writes: bool) -> Result<(Arc<PureHost>, Commands), Box<dyn Error>> {
    let host = Arc::new(PureHost::default());
    let commands = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&commands);
    host.set_command_handler(move |host, request, _| {
        let mut stdout = Vec::new();
        if let Some(command) = request.pipeline.first() {
            let words: Vec<String> = std::iter::once(command.program.to_string())
                .chain(command.args.iter().map(ToString::to_string))
                .collect();
            if let Ok(mut list) = recorded.lock() {
                list.push(words.clone());
            }
            if words.first().is_some_and(|word| word == "llvm-profdata")
                && writes
                && let Some(index) = words.iter().position(|word| word == "-o")
                && let Some(output) = words.get(index + 1)
            {
                host.seed_file(&request.cwd.join(output), b"merged")?;
            }
            if words.first().is_some_and(|word| word == "llvm-cov") {
                stdout = b"SF:/work/src/main.c\nDA:1,1\nDA:2,0\nDA:4,3\nend_of_record\nSF:/elsewhere/x.c\nDA:1,1\nend_of_record\n".to_vec();
            }
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout,
            stderr: Vec::new(),
        })
    })?;
    Ok((host, commands))
}

#[test]
fn merges_the_raw_profiles_of_a_test() -> TestResult {
    let (host, commands) = tool_host(true)?;
    host.seed_file(Path::new("/work/case_11.profraw"), b"raw")?;
    host.seed_file(Path::new("/work/case_12.profraw"), b"raw")?;
    host.seed_file(Path::new("/work/other_1.profraw"), b"raw")?;
    merge_test(host.as_ref(), Path::new("/work"), "case", b"")?;
    assert_eq!(
        commands.lock().map_err(|_| "poisoned")?.as_slice(),
        [[
            "llvm-profdata",
            "merge",
            "-sparse",
            "--input-files=/work/case.manifest",
            "-o",
            "/work/case.profdata",
            "--failure-mode=all",
        ]]
    );
    for (file, exists) in [
        ("/work/case.profdata", true),
        ("/work/case_11.profraw", false),
        ("/work/case_12.profraw", false),
        ("/work/case.manifest", false),
        ("/work/other_1.profraw", true),
    ] {
        assert_eq!(
            host.metadata(Path::new(file), Follow::Yes).is_ok(),
            exists,
            "{file}"
        );
    }
    Ok(())
}

#[test]
fn reports_a_merge_that_writes_no_profile() -> TestResult {
    let (host, _) = tool_host(false)?;
    host.seed_file(Path::new("/work/case_11.profraw"), b"raw")?;
    assert_eq!(
        merge_test(host.as_ref(), Path::new("/work"), "case", b""),
        Err("Something went wrong while merging .profraw data.".into())
    );
    assert!(merge_test(host.as_ref(), Path::new("/none"), "case", b"").is_ok());
    Ok(())
}

fn read(host: &PureHost, file: &str) -> Result<String, Box<dyn Error>> {
    Ok(BString::from(host.read(Path::new(file), ReadRange::All { limit: 1 << 20 })?).to_string())
}

fn stamp(host: &PureHost) -> Result<String, Box<dyn Error>> {
    Ok(read(host, "/work/build/Testing/TAG")?
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned())
}

#[test]
fn ctest_runs_llvm_coverage_from_the_test_step_to_the_reports() -> TestResult {
    let (host, commands) = tool_host(true)?;
    host.seed_file(
        Path::new("/work/src/main.c"),
        b"int main(void) {\n  int x = 0;\n  /* comment */\n  return x;\n}\n",
    )?;
    host.seed_file(Path::new("/work/build/main.c.o"), b"object")?;
    host.seed_file(
        Path::new("/work/build/CTestTestfile.cmake"),
        b"add_test(Main /work/build/main)\n",
    )?;
    host.seed_file(
        Path::new("/work/dashboard.cmake"),
        b"set(CTEST_SOURCE_DIRECTORY /work/src)\n\
          set(CTEST_BINARY_DIRECTORY /work/build)\n\
          set(CTEST_TEST_COVERAGE_TOOL LLVM-COV)\n\
          ctest_start(Experimental QUIET)\n\
          ctest_test(RETURN_VALUE tested)\n\
          ctest_coverage(RETURN_VALUE covered)\n\
          message(\"tested=${tested} covered=${covered}\")\n",
    )?;
    let profile = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&profile);
    let previous = Arc::clone(&commands);
    host.set_command_handler(move |host, request, _| {
        let command = request.pipeline.first().map(|command| command.program.to_string());
        if command.as_deref() == Some("/work/build/main") {
            let value = request
                .env
                .iter()
                .find(|(name, _)| name == "LLVM_PROFILE_FILE")
                .map(|(_, value)| value.to_string());
            if let Some(value) = &value {
                host.seed_file(&path::to_native(value.replace("%p", "77").as_bytes()), b"raw")?;
            }
            if let Ok(mut slot) = seen.lock() {
                *slot = value;
            }
            return Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            });
        }
        let mut stdout = Vec::new();
        if let Some(command) = request.pipeline.first() {
            let words: Vec<String> = std::iter::once(command.program.to_string())
                .chain(command.args.iter().map(ToString::to_string))
                .collect();
            if let Ok(mut list) = previous.lock() {
                list.push(words.clone());
            }
            if words.first().is_some_and(|word| word == "llvm-profdata")
                && let Some(index) = words.iter().position(|word| word == "-o")
                && let Some(output) = words.get(index + 1)
            {
                host.seed_file(&request.cwd.join(output), b"merged")?;
            }
            if words.first().is_some_and(|word| word == "llvm-cov") {
                stdout = b"SF:/work/src/main.c\nDA:1,1\nDA:2,0\nDA:4,3\nend_of_record\nSF:/elsewhere/x.c\nDA:1,1\nend_of_record\n".to_vec();
            }
        }
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout,
            stderr: Vec::new(),
        })
    })?;
    let argv: Vec<_> = ["ctest", "-S", "/work/dashboard.cmake", "-V"]
        .into_iter()
        .map(BString::from)
        .collect();
    assert_eq!(
        main(&argv, host.clone()),
        0,
        "{}",
        host.stream_bytes(Stream::Stderr)
    );
    assert!(
        host.stream_bytes(Stream::Stderr)
            .to_string()
            .contains("tested=0 covered=0")
    );
    assert_eq!(
        profile.lock().map_err(|_| "poisoned")?.as_deref(),
        Some("/work/build/Main_%p.profraw")
    );
    let commands = commands.lock().map_err(|_| "poisoned")?.clone();
    assert!(
        commands.contains(
            &[
                "llvm-profdata",
                "merge",
                "-sparse",
                "--input-files=/work/build/Main.manifest",
                "-o",
                "/work/build/Main.profdata",
                "--failure-mode=all",
            ]
            .map(String::from)
            .to_vec()
        )
    );
    assert!(
        commands.contains(
            &[
                "llvm-profdata",
                "merge",
                "-sparse",
                "--input-files=/work/build/coverage.manifest",
                "-o",
                "default.profdata",
                "--failure-mode=all",
            ]
            .map(String::from)
            .to_vec()
        )
    );
    assert!(
        commands.contains(
            &[
                "llvm-cov",
                "export",
                "-instr-profile=default.profdata",
                "-format=lcov",
                "/work/build/main.c.o",
            ]
            .map(String::from)
            .to_vec()
        )
    );
    assert!(
        host.metadata(Path::new("/work/build/Main.profdata"), Follow::Yes)
            .is_ok()
    );
    assert!(
        host.metadata(Path::new("/work/build/default.profdata"), Follow::Yes)
            .is_err()
    );
    let stdout = host.stream_bytes(Stream::Stdout).to_string();
    assert!(
        stdout.contains(".Process file: /work/src/main.c\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\tCovered LOC:         2\n\tNot covered LOC:     1\n"),
        "{stdout}"
    );
    let stamp = stamp(&host)?;
    let coverage = read(&host, &format!("/work/build/Testing/{stamp}/Coverage.xml"))?;
    assert!(coverage.contains("Name=\"main.c\""), "{coverage}");
    assert!(!coverage.contains("x.c"), "{coverage}");
    assert!(coverage.contains("<LOC>3</LOC>"), "{coverage}");
    let log = read(
        &host,
        &format!("/work/build/Testing/{stamp}/CoverageLog-0.xml"),
    )?;
    assert!(log.contains("<CoverageLog>"), "{log}");
    assert!(
        log.contains("<Line Number=\"0\" Count=\"1\">int main(void) {</Line>"),
        "{log}"
    );
    assert!(
        log.contains("<Line Number=\"1\" Count=\"0\">  int x = 0;</Line>"),
        "{log}"
    );
    assert!(
        log.contains("<Line Number=\"2\" Count=\"-1\">  /* comment */</Line>"),
        "{log}"
    );
    assert!(
        log.contains("<Line Number=\"3\" Count=\"3\">  return x;</Line>"),
        "{log}"
    );
    Ok(())
}

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};

use rcmake_base::BString;
use rcmake_host::{Host, ProcessResult, PureHost, RunOutput, Stream};

use super::{Allocator, Requirement, Shortage, environment, parse_groups, read_spec};
use crate::main;

type TestResult = Result<(), Box<dyn Error>>;

/// The spec file of the upstream `CTestResourceAllocation` tests.
const SPEC: &str = r#"{
  "version": {
    "major": 1,
    "minor": 0
  },
  "local": [
    {
      "widgets": [
        { "id": "0", "slots": 4 },
        { "id": "1", "slots": 2 },
        { "id": "2", "slots": 4 },
        { "id": "3", "slots": 8 },
        { "id": "4", "slots": 1 },
        { "id": "5", "slots": 1 },
        { "id": "6", "slots": 1 },
        { "id": "7" }
      ],
      "transmogrifiers": [
        { "id": "calvin", "slots": 2 },
        { "id": "hobbes", "slots": 2 }
      ],
      "fluxcapacitors": [
        { "id": "outatime", "slots": 121 }
      ]
    }
  ]
}
"#;

fn requirement(kind: &str, slots: u32) -> Requirement {
    Requirement {
        kind: kind.into(),
        slots,
    }
}

fn spec_host(contents: &str) -> Result<PureHost, Box<dyn Error>> {
    let host = PureHost::default();
    host.seed_file(Path::new("/work/resspec.json"), contents.as_bytes())?;
    Ok(host)
}

fn spec_error(contents: &str) -> Result<String, Box<dyn Error>> {
    let host = spec_host(contents)?;
    match read_spec(&host, Path::new("/work"), b"/work/resspec.json") {
        Ok(_) => Err("the spec file was accepted".into()),
        Err(message) => Ok(message),
    }
}

fn allocator() -> Result<Allocator, Box<dyn Error>> {
    let host = spec_host(SPEC)?;
    Ok(Allocator::new(&read_spec(
        &host,
        Path::new("/work"),
        b"resspec.json",
    )?))
}

fn variables(groups: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let groups = parse_groups(groups.as_bytes()).ok_or("the groups do not parse")?;
    let allocation = allocator()?.plan(&groups).ok_or("the groups do not fit")?;
    Ok(environment(&allocation)
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect())
}

#[test]
fn parses_single_and_multiple_groups() {
    assert_eq!(
        parse_groups(b"widgets:2"),
        Some(vec![vec![requirement("widgets", 2)]])
    );
    assert_eq!(
        parse_groups(b"2,widgets:1;gadgets:4,widgets:8"),
        Some(vec![
            vec![requirement("widgets", 1)],
            vec![requirement("widgets", 1)],
            vec![requirement("gadgets", 4), requirement("widgets", 8)],
        ])
    );
    assert_eq!(
        parse_groups(b"widgets:8,,widgets:4;;"),
        Some(vec![vec![
            requirement("widgets", 8),
            requirement("widgets", 4)
        ]])
    );
    assert_eq!(parse_groups(b""), Some(Vec::new()));
    assert_eq!(parse_groups(b";;"), Some(Vec::new()));
    assert_eq!(parse_groups(b"2"), Some(vec![Vec::new(), Vec::new()]));
    assert_eq!(parse_groups(b"0,widgets:1"), Some(Vec::new()));
    assert_eq!(
        parse_groups(b"2,;widgets:1"),
        Some(vec![vec![requirement("widgets", 1)]; 2])
    );
}

#[test]
fn rejects_groups_that_the_lexer_rejects() {
    for value in [
        "Widgets:1",
        "widgets",
        "widgets:",
        "widgets:1,2",
        "widgets:-1",
        "1widgets:1",
        "widgets:1 ",
        "widgets:99999999999",
        "5000,widgets:1",
    ] {
        assert_eq!(parse_groups(value.as_bytes()), None, "{value}");
    }
}

#[test]
fn reads_a_valid_spec_with_default_slots() -> TestResult {
    let host = spec_host(SPEC)?;
    let spec = read_spec(&host, Path::new("/work"), b"resspec.json")?;
    let widgets = spec.types.get(b"widgets".as_slice()).ok_or("no widgets")?;
    assert_eq!(widgets.len(), 8);
    assert_eq!(widgets.get(b"3".as_slice()), Some(&8));
    assert_eq!(widgets.get(b"7".as_slice()), Some(&1));
    assert_eq!(spec.types.len(), 3);
    Ok(())
}

#[test]
fn spec_keeps_the_last_duplicate_id_and_skips_other_keys() -> TestResult {
    let host = spec_host(
        r#"{"version":{"major":1,"minor":0},"local":[{"widgets":[{"id":"a","slots":1},{"id":"a","slots":5}],"Bad-Key":3,"$comment":"x"}]}"#,
    )?;
    let spec = read_spec(&host, Path::new("/work"), b"resspec.json")?;
    assert_eq!(spec.types.len(), 1);
    assert_eq!(
        spec.types
            .get(b"widgets".as_slice())
            .and_then(|units| units.get(b"a".as_slice())),
        Some(&5)
    );
    Ok(())
}

#[test]
fn reports_a_missing_spec_file() {
    let host = PureHost::default();
    assert_eq!(
        read_spec(&host, Path::new("/work"), b"/work/noexist.json").err(),
        Some(
            "Could not read/parse resource spec file /work/noexist.json:\nFile not found: /work/noexist.json"
                .to_owned()
        )
    );
}

#[test]
fn reports_json_syntax_errors_like_jsoncpp() -> TestResult {
    assert_eq!(
        spec_error("This is not a valid JSON file!\n")?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:1: Syntax error: value, object or array expected.\n\
         This is not a valid JSON file!\n\
         ^\n\
         resspec.json:1: Extra non-whitespace after JSON value.\n\
         This is not a valid JSON file!\n \
         ^"
    );
    assert_eq!(
        spec_error("")?,
        "Could not read/parse resource spec file /work/resspec.json:\nA JSON document cannot be empty"
    );
    Ok(())
}

#[test]
fn reports_version_errors() -> TestResult {
    assert_eq!(
        spec_error(r#"{"local":[]}"#)?,
        "Could not read/parse resource spec file /work/resspec.json:\nNo version specified"
    );
    assert_eq!(
        spec_error("{\"version\":{\"major\":\"1\"},\"local\":[]}")?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:1: Invalid version object\n\
         {\"version\":{\"major\":\"1\"},\"local\":[]}\n                    ^"
    );
    assert_eq!(
        spec_error(r#"{"version":{"major":1},"local":[]}"#)?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:1: Missing required field \"minor\" in Object\n\
         {\"version\":{\"major\":1},\"local\":[]}\n           ^"
    );
    assert_eq!(
        spec_error(r#"{"version":{"major":2,"minor":0},"local":[]}"#)?,
        "Could not read/parse resource spec file /work/resspec.json:\n"
    );
    assert_eq!(
        spec_error(r#"["version"]"#)?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:1: Invalid Object\n[\"version\"]\n^"
    );
    Ok(())
}

#[test]
fn reports_socket_and_resource_errors_at_their_values() -> TestResult {
    assert_eq!(
        spec_error(r#"{"version":{"major":1,"minor":0}}"#)?,
        "Could not read/parse resource spec file /work/resspec.json:\nInvalid socket object"
    );
    assert_eq!(
        spec_error("{\"version\":{\"major\":1,\"minor\":0},\n\"local\":[{},{}]}")?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:2: Invalid socket object\n\"local\":[{},{}]}\n        ^"
    );
    let document = "{\"version\":{\"major\":1,\"minor\":0},\"local\":[{\n\
                    \"widgets\":[{\"id\":\"0\",\"slots\":-1},\n\
                    {\"slots\":1},{\"id\":\"BAD\"}],\n\
                    \"gadgets\":5}]}";
    assert_eq!(
        spec_error(document)?,
        "Could not read/parse resource spec file /work/resspec.json:\n\
         resspec.json:4: Invalid resource type object\n\"gadgets\":5}]}\n          ^\n\
         resspec.json:2: Invalid resource object\n\"widgets\":[{\"id\":\"0\",\"slots\":-1},\n                             ^\n\
         resspec.json:3: Missing required field \"id\" in Object\n{\"slots\":1},{\"id\":\"BAD\"}],\n^\n\
         resspec.json:3: Invalid resource object\n{\"slots\":1},{\"id\":\"BAD\"}],\n                  ^"
    );
    Ok(())
}

#[test]
fn packs_round_robin_onto_the_freest_units() -> TestResult {
    assert_eq!(
        variables("widgets:8,widgets:4")?,
        [
            "CTEST_RESOURCE_GROUP_0=widgets",
            "CTEST_RESOURCE_GROUP_0_WIDGETS=id:3,slots:8;id:0,slots:4",
            "CTEST_RESOURCE_GROUP_COUNT=1",
        ]
    );
    assert_eq!(
        variables("1,widgets:2,transmogrifiers:1;2,widgets:1,widgets:2")?,
        [
            "CTEST_RESOURCE_GROUP_0=transmogrifiers,widgets",
            "CTEST_RESOURCE_GROUP_0_TRANSMOGRIFIERS=id:calvin,slots:1",
            "CTEST_RESOURCE_GROUP_0_WIDGETS=id:3,slots:2",
            "CTEST_RESOURCE_GROUP_1=widgets",
            "CTEST_RESOURCE_GROUP_1_WIDGETS=id:0,slots:1;id:3,slots:2",
            "CTEST_RESOURCE_GROUP_2=widgets",
            "CTEST_RESOURCE_GROUP_2_WIDGETS=id:2,slots:1;id:3,slots:2",
            "CTEST_RESOURCE_GROUP_COUNT=3",
        ]
    );
    assert_eq!(
        variables("2")?,
        [
            "CTEST_RESOURCE_GROUP_0=",
            "CTEST_RESOURCE_GROUP_1=",
            "CTEST_RESOURCE_GROUP_COUNT=2",
        ]
    );
    assert_eq!(variables("")?, ["CTEST_RESOURCE_GROUP_COUNT=0"]);
    Ok(())
}

#[test]
fn backtracks_when_the_first_choice_does_not_fit() -> TestResult {
    let host = spec_host(
        r#"{"version":{"major":1,"minor":0},"local":[{"gpus":[{"id":"a","slots":4},{"id":"b","slots":3}]}]}"#,
    )?;
    let allocator = Allocator::new(&read_spec(&host, Path::new("/work"), b"resspec.json")?);
    let groups = parse_groups(b"gpus:2,gpus:2,gpus:3").ok_or("no groups")?;
    let allocation = allocator.plan(&groups).ok_or("the groups do not fit")?;
    assert!(environment(&allocation).contains(&(
        BString::from("CTEST_RESOURCE_GROUP_0_GPUS"),
        BString::from("id:a,slots:2;id:a,slots:2;id:b,slots:3")
    )));
    Ok(())
}

#[test]
fn locked_units_move_the_next_test_to_other_units() -> TestResult {
    let mut allocator = allocator()?;
    let groups = parse_groups(b"transmogrifiers:2").ok_or("no groups")?;
    let first = allocator.plan(&groups).ok_or("no first allocation")?;
    assert!(allocator.lock(&first));
    let second = allocator.plan(&groups).ok_or("no second allocation")?;
    assert!(allocator.lock(&second));
    assert_eq!(
        [&first, &second].map(|allocation| environment(allocation)[1].1.clone()),
        [
            BString::from("id:calvin,slots:2"),
            BString::from("id:hobbes,slots:2")
        ]
    );
    assert!(allocator.plan(&groups).is_none());
    assert!(!allocator.lock(&first));
    allocator.unlock(&first);
    assert!(allocator.plan(&groups).is_some());
    Ok(())
}

#[test]
fn finds_types_that_never_fit() -> TestResult {
    let allocator = allocator()?;
    let groups = parse_groups(b"terminators:1;widgets:12;fluxcapacitors:121").ok_or("no groups")?;
    assert_eq!(
        allocator.shortages(&groups),
        BTreeMap::from([
            (BString::from("terminators"), Shortage::NoType),
            (BString::from("widgets"), Shortage::Insufficient),
        ])
    );
    Ok(())
}

/// The environment of each test command, by program name.
type Environments = Arc<Mutex<BTreeMap<String, Vec<(BString, BString)>>>>;

/// A `ctest` run on a pure host that records the environment of each test.
struct Run {
    host: Arc<PureHost>,
    environments: Environments,
}

impl Run {
    fn new(testfile: &str) -> Result<Self, Box<dyn Error>> {
        let host = Arc::new(PureHost::default());
        host.seed_file(Path::new("/work/CTestTestfile.cmake"), testfile.as_bytes())?;
        host.seed_file(Path::new("/work/resspec.json"), SPEC.as_bytes())?;
        let environments = Arc::new(Mutex::new(BTreeMap::new()));
        let recorded = Arc::clone(&environments);
        host.set_command_handler(move |host, request, _| {
            let command = request.pipeline.first().ok_or_else(|| {
                rcmake_host::HostError::from_io(std::io::Error::other("no command"), None)
            })?;
            if let Ok(mut map) = recorded.lock() {
                map.insert(command.program.to_string(), request.env.clone());
            }
            if command.program == "generate"
                && let Some(target) = command.args.first()
            {
                host.seed_file(&rcmake_host::path::to_native(target), SPEC.as_bytes())?;
            }
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        })?;
        Ok(Self { host, environments })
    }

    fn invoke(&self, args: &[&str]) -> i32 {
        let argv: Vec<_> = std::iter::once("ctest")
            .chain(["--test-dir", "/work"])
            .chain(args.iter().copied())
            .map(BString::from)
            .collect();
        main(&argv, self.host.clone())
    }

    fn stream(&self, stream: Stream) -> String {
        self.host.stream_bytes(stream).to_string()
    }

    fn variable(&self, program: &str, name: &str) -> Option<String> {
        let map = self.environments.lock().ok()?;
        map.get(program)?
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_string())
    }
}

#[test]
fn ctest_reports_a_missing_spec_file_with_exit_code_8() -> TestResult {
    let run = Run::new("add_test(true run-true)\n")?;
    assert_eq!(
        run.invoke(&["--resource-spec-file", "/work/noexist.json"]),
        8
    );
    assert_eq!(
        run.stream(Stream::Stderr),
        "Could not read/parse resource spec file /work/noexist.json:\n\
         File not found: /work/noexist.json\n\
         Errors while running CTest\n\
         Output from these tests are in: /work/Testing/Temporary/LastTest.log\n\
         Use \"--rerun-failed --output-on-failure\" to re-run the failed cases verbosely.\n"
    );
    Ok(())
}

#[test]
fn ctest_sets_the_resource_environment_of_each_test() -> TestResult {
    let run = Run::new(
        "add_test(grouped run-grouped)\n\
         set_tests_properties(grouped PROPERTIES RESOURCE_GROUPS \"2,widgets:1;transmogrifiers:2\")\n\
         add_test(plain run-plain)\n",
    )?;
    run.host.env_set(b"CTEST_RESOURCE_GROUP_COUNT", Some(b"9"));
    assert_eq!(run.invoke(&["--resource-spec-file", "resspec.json"]), 0);
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_COUNT")
            .as_deref(),
        Some("3")
    );
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_0_WIDGETS")
            .as_deref(),
        Some("id:3,slots:1")
    );
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_1_WIDGETS")
            .as_deref(),
        Some("id:3,slots:1")
    );
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_2")
            .as_deref(),
        Some("transmogrifiers")
    );
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_2_TRANSMOGRIFIERS")
            .as_deref(),
        Some("id:calvin,slots:2")
    );
    assert_eq!(
        run.variable("run-plain", "CTEST_RESOURCE_GROUP_COUNT")
            .as_deref(),
        Some("0")
    );
    Ok(())
}

#[test]
fn ctest_unsets_the_group_count_without_a_spec_file() -> TestResult {
    let run = Run::new(
        "add_test(grouped run-grouped)\n\
         set_tests_properties(grouped PROPERTIES RESOURCE_GROUPS widgets:1)\n",
    )?;
    run.host.env_set(b"CTEST_RESOURCE_GROUP_COUNT", Some(b"2"));
    assert_eq!(run.invoke(&[]), 0);
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_COUNT"),
        None
    );
    Ok(())
}

#[test]
fn ctest_uses_the_spec_file_variable_of_the_test_file() -> TestResult {
    let run = Run::new(
        "set(CTEST_RESOURCE_SPEC_FILE \"/work/resspec.json\")\n\
         add_test(grouped run-grouped)\n\
         set_tests_properties(grouped PROPERTIES RESOURCE_GROUPS fluxcapacitors:121)\n",
    )?;
    assert_eq!(run.invoke(&[]), 0);
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_0_FLUXCAPACITORS")
            .as_deref(),
        Some("id:outatime,slots:121")
    );
    Ok(())
}

#[test]
fn ctest_does_not_run_a_test_with_insufficient_resources() -> TestResult {
    let run = Run::new(
        "add_test(Test1 run-test1)\n\
         set_tests_properties(Test1 PROPERTIES RESOURCE_GROUPS \"fluxcapacitors:200;terminators:1\")\n",
    )?;
    assert_eq!(
        run.invoke(&["--resource-spec-file", "/work/resspec.json"]),
        8
    );
    assert!(run.variable("run-test1", "PATH").is_none());
    let stderr = run.stream(Stream::Stderr);
    assert!(
        stderr.starts_with(
            "Insufficient resources for test Test1:\n\n\
             \x20 Test requested resources of type 'fluxcapacitors' in the following amounts:\n\
             \x20   200 slots\n\
             \x20 but only the following units were available:\n\
             \x20   'outatime': 121 slots\n\n\
             \x20 Test requested resources of type 'terminators' which does not exist\n\n\
             Resource spec file:\n\n\
             \x20 /work/resspec.json\n"
        ),
        "{stderr}"
    );
    let stdout = run.stream(Stream::Stdout);
    assert!(stdout.contains("    Start 1: Test1\n"), "{stdout}");
    assert!(stdout.contains("***Not Run   0.00 sec"), "{stdout}");
    Ok(())
}

#[test]
fn ctest_skips_a_test_with_the_skip_error_action() -> TestResult {
    let run = Run::new(
        "set(CTEST_RESOURCE_ERROR_ACTION SKIP)\n\
         add_test(Test1 run-test1)\n\
         set_tests_properties(Test1 PROPERTIES RESOURCE_GROUPS widgets:9)\n\
         add_test(Test2 run-test2)\n\
         set_tests_properties(Test2 PROPERTIES RESOURCE_GROUPS widgets:9 RESOURCE_ERROR_ACTION FAIL)\n",
    )?;
    assert_eq!(
        run.invoke(&["--resource-spec-file", "/work/resspec.json"]),
        8
    );
    let stdout = run.stream(Stream::Stdout);
    assert!(
        stdout.contains("Test1 ............................***Skipped (Resource error)  0.00 sec"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Test2 ............................***Not Run"),
        "{stdout}"
    );
    assert_eq!(
        run.stream(Stream::Stderr)
            .matches("Insufficient resources for test")
            .count(),
        1
    );
    Ok(())
}

const DYNAMIC: &str = "add_test(RealTest run-real)\n\
    add_test(GenerateSpecFile generate /work/dynamic.json)\n\
    set_tests_properties(GenerateSpecFile PROPERTIES GENERATED_RESOURCE_SPEC_FILE dynamic.json FIXTURES_SETUP ResourceSpec)\n\
    set_tests_properties(RealTest PROPERTIES FIXTURES_REQUIRED ResourceSpec RESOURCE_GROUPS widgets:1)\n";

#[test]
fn ctest_loads_a_generated_spec_file() -> TestResult {
    let run = Run::new(DYNAMIC)?;
    assert_eq!(run.invoke(&["-V"]), 0);
    let stdout = run.stream(Stream::Stdout);
    let generated = stdout
        .find("Using generated resource spec file dynamic.json\n")
        .ok_or("no generated spec message")?;
    let real = stdout.find("Start 1: RealTest").ok_or("no real test")?;
    assert!(generated < real, "{stdout}");
    assert_eq!(run.variable("generate", "CTEST_RESOURCE_GROUP_COUNT"), None);
    assert_eq!(
        run.variable("run-real", "CTEST_RESOURCE_GROUP_0_WIDGETS")
            .as_deref(),
        Some("id:3,slots:1")
    );
    Ok(())
}

#[test]
fn ctest_fails_the_generator_when_its_spec_file_is_missing() -> TestResult {
    let run = Run::new(&DYNAMIC.replace("dynamic.json FIXTURES", "missing.json FIXTURES"))?;
    assert_eq!(run.invoke(&[]), 8);
    let stdout = run.stream(Stream::Stdout);
    assert!(
        stdout.contains(
            "GenerateSpecFile .................***Failed  Invalid resource spec file  0.00 sec"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("Failed test dependencies: GenerateSpecFile"),
        "{stdout}"
    );
    assert!(run.stream(Stream::Stderr).starts_with(
        "Could not read/parse resource spec file missing.json:\nFile not found: missing.json\n"
    ));
    Ok(())
}

#[test]
fn ctest_rejects_invalid_generator_setups() -> TestResult {
    let cases = [
        (
            format!(
                "{DYNAMIC}add_test(Other generate /work/other.json)\n\
                 set_tests_properties(Other PROPERTIES GENERATED_RESOURCE_SPEC_FILE other.json FIXTURES_SETUP Other)\n"
            ),
            "Only one test may define the GENERATED_RESOURCE_SPEC_FILE property\n",
        ),
        (
            DYNAMIC.replace(
                "FIXTURES_SETUP ResourceSpec",
                "FIXTURES_SETUP \"ResourceSpec;Other\"",
            ),
            "Test that defines GENERATED_RESOURCE_SPEC_FILE must have exactly one FIXTURES_SETUP\n",
        ),
        (
            DYNAMIC.replace(" FIXTURES_SETUP ResourceSpec", ""),
            "Test that defines GENERATED_RESOURCE_SPEC_FILE must have exactly one FIXTURES_SETUP\n",
        ),
        (
            DYNAMIC.replace("FIXTURES_REQUIRED ResourceSpec ", ""),
            "All tests that have RESOURCE_GROUPS must include the resource spec generator fixture in their FIXTURES_REQUIRED\n",
        ),
        (
            format!("set(CTEST_RESOURCE_SPEC_FILE /work/resspec.json)\n{DYNAMIC}"),
            "GENERATED_RESOURCE_SPEC_FILE test property cannot be used in conjunction with ResourceSpecFile option\n",
        ),
    ];
    for (testfile, message) in cases {
        let run = Run::new(&testfile)?;
        assert_eq!(run.invoke(&[]), 8, "{testfile}");
        let stderr = run.stream(Stream::Stderr);
        assert!(stderr.starts_with(message), "{stderr}");
    }
    Ok(())
}

#[test]
fn ctest_test_script_command_reads_the_resource_spec_file_argument() -> TestResult {
    let run = Run::new(
        "add_test(grouped run-grouped)\n\
         set_tests_properties(grouped PROPERTIES RESOURCE_GROUPS transmogrifiers:2)\n",
    )?;
    run.host.seed_file(
        Path::new("/work/test.cmake"),
        b"set(CTEST_SOURCE_DIRECTORY /work)\n\
          set(CTEST_BINARY_DIRECTORY /work)\n\
          set(CTEST_RESOURCE_SPEC_FILE /work/noexist.json)\n\
          ctest_start(Experimental QUIET)\n\
          ctest_test(RESOURCE_SPEC_FILE /work/resspec.json RETURN_VALUE result)\n\
          message(\"result=${result}\")\n",
    )?;
    let argv: Vec<_> = ["ctest", "-S", "/work/test.cmake"]
        .into_iter()
        .map(BString::from)
        .collect();
    assert_eq!(
        main(&argv, run.host.clone()),
        0,
        "{}",
        run.stream(Stream::Stderr)
    );
    assert!(run.stream(Stream::Stderr).contains("result=0"));
    assert_eq!(
        run.variable("run-grouped", "CTEST_RESOURCE_GROUP_0_TRANSMOGRIFIERS")
            .as_deref(),
        Some("id:calvin,slots:2")
    );
    run.host.seed_file(
        Path::new("/work/test.cmake"),
        b"set(CTEST_SOURCE_DIRECTORY /work)\n\
          set(CTEST_BINARY_DIRECTORY /work)\n\
          set(CTEST_RESOURCE_SPEC_FILE /work/noexist.json)\n\
          ctest_start(Experimental QUIET)\n\
          ctest_test(RETURN_VALUE result)\n\
          message(\"result=${result}\")\n",
    )?;
    assert_eq!(main(&argv, run.host.clone()), 0);
    let stderr = run.stream(Stream::Stderr);
    assert!(
        stderr.contains("Could not read/parse resource spec file /work/noexist.json:\nFile not found: /work/noexist.json\n"),
        "{stderr}"
    );
    assert!(stderr.contains("result=-1"), "{stderr}");
    Ok(())
}

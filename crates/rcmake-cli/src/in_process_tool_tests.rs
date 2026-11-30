use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rcmake_base::BString;
use rcmake_host::{
    CommandSpec, Host, Input, Output, ProcessResult, PureHost, RunOutput, RunRequest, Stream,
};

use super::InProcessToolEHost;

/// The exit code of the fallback command handler.
const SPAWNED: i32 = 77;

/// Prefix a POSIX-style test path with a drive letter on Windows so it is
/// native-absolute there.
fn abs(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{path}")
    } else {
        path.to_owned()
    }
}

fn cmake_exe() -> String {
    if cfg!(windows) {
        "C:/usr/local/bin/cmake.exe".to_owned()
    } else {
        "/usr/local/bin/cmake".to_owned()
    }
}

fn host() -> (Arc<PureHost>, InProcessToolEHost) {
    let cmake = cmake_exe();
    let pure = Arc::new(PureHost::new(
        PathBuf::from(abs("/work")),
        PathBuf::from(&cmake),
    ));
    pure.seed_file(Path::new(&cmake), b"binary").unwrap();
    pure.seed_file(Path::new(&abs("/work/a.txt")), b"one\ntwo\n")
        .unwrap();
    pure.seed_file(Path::new(&abs("/work/same.txt")), b"one\ntwo\n")
        .unwrap();
    pure.seed_file(Path::new(&abs("/work/crlf.txt")), b"one\r\ntwo\r\n")
        .unwrap();
    pure.seed_file(Path::new(&abs("/work/sub/b.txt")), b"other\n")
        .unwrap();
    pure.set_command_handler(|_, _, _| {
        Ok(RunOutput {
            results: vec![ProcessResult::Exited(SPAWNED)],
            ..RunOutput::default()
        })
    })
    .unwrap();
    let wrapper = InProcessToolEHost::new(pure.clone());
    (pure, wrapper)
}

fn request(program: &str, args: &[&str]) -> RunRequest {
    RunRequest {
        pipeline: vec![CommandSpec {
            program: program.into(),
            args: args.iter().copied().map(BString::from).collect(),
        }],
        cwd: abs("/work").into(),
        env: vec![("PATH".into(), abs("/usr/bin").into())],
        stdin: Input::Inherit,
        stdout: Output::Capture,
        stderr: Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    }
}

fn run(host: &InProcessToolEHost, req: &RunRequest) -> RunOutput {
    host.run(req, &mut |_, _| {}).unwrap()
}

fn code(output: &RunOutput) -> i32 {
    match output.results.as_slice() {
        [ProcessResult::Exited(code)] => *code,
        other => panic!("unexpected results {other:?}"),
    }
}

#[test]
fn compare_files_runs_in_process() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let a = abs("/work/a.txt");
    let same = abs("/work/same.txt");
    for (args, expected) in [
        (&["-E", "compare_files", "a.txt", "same.txt"][..], 0),
        (&["-E", "compare_files", "a.txt", "sub/b.txt"][..], 1),
        (&["-E", "compare_files", a.as_str(), same.as_str()][..], 0),
        (&["-E", "compare_files", "a.txt", "missing.txt"][..], 1),
        (&["-E", "compare_files", "a.txt", "crlf.txt"][..], 1),
        (
            &["-E", "compare_files", "--ignore-eol", "a.txt", "crlf.txt"][..],
            0,
        ),
    ] {
        let output = run(&host, &request(&cmake, args));
        assert_eq!(code(&output), expected, "{args:?}");
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "{args:?}"
        );
    }
}

#[test]
fn relative_paths_use_the_request_directory() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let mut req = request(&cmake, &["-E", "compare_files", "b.txt", "b.txt"]);
    req.cwd = abs("/work/sub").into();
    assert_eq!(code(&run(&host, &req)), 0);
    req.cwd = abs("/work").into();
    assert_eq!(code(&run(&host, &req)), 1);
}

#[test]
fn echo_true_false_and_checksums_run_in_process() {
    let (pure, host) = host();
    let cmake = cmake_exe();
    assert_eq!(code(&run(&host, &request(&cmake, &["-E", "true", "x"]))), 0);
    assert_eq!(code(&run(&host, &request(&cmake, &["-E", "false"]))), 1);
    let echo = run(&host, &request(&cmake, &["-E", "echo", "a", "b"]));
    assert_eq!(
        (code(&echo), echo.stdout.as_slice()),
        (0, b"a b\n".as_slice())
    );
    let append = run(&host, &request(&cmake, &["-E", "echo_append", "a"]));
    assert_eq!(append.stdout, b"a");
    let sum = run(
        &host,
        &request(&cmake, &["-E", "sha256sum", "a.txt", "nope.txt"]),
    );
    assert_eq!(code(&sum), 1);
    assert!(
        sum.stdout.ends_with(b"  a.txt\n"),
        "{:?}",
        BString::from(sum.stdout)
    );
    assert!(!sum.stderr.is_empty());

    // Inherited output goes to the inner host, and null output goes nowhere.
    let mut req = request(&cmake, &["-E", "echo", "inherited"]);
    req.stdout = Output::Inherit;
    assert!(run(&host, &req).stdout.is_empty());
    assert_eq!(pure.stream_bytes(Stream::Stdout), "inherited\n");
    req.stdout = Output::Null;
    assert!(run(&host, &req).stdout.is_empty());
    assert_eq!(pure.stream_bytes(Stream::Stdout), "inherited\n");
}

#[test]
fn shared_stderr_and_tee_keep_the_child_order() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let mut req = request(&cmake, &["-E", "md5sum", "nope.txt", "a.txt"]);
    req.stderr = Output::SharedWithStdout;
    req.tee = true;
    let mut chunks = Vec::new();
    let output = host
        .run(&req, &mut |stream, bytes| {
            chunks.push((stream, bytes.to_vec()))
        })
        .unwrap();
    assert!(output.stderr.is_empty());
    let text = String::from_utf8_lossy(&output.stdout);
    let error = text.find("nope.txt").unwrap();
    let digest = text.find("  a.txt").unwrap();
    assert!(error < digest, "{text}");
    assert!(chunks.iter().all(|(stream, _)| *stream == Stream::Stdout));
    assert_eq!(chunks.concat_bytes(), output.stdout);
}

trait ConcatBytes {
    fn concat_bytes(&self) -> Vec<u8>;
}

impl ConcatBytes for Vec<(Stream, Vec<u8>)> {
    fn concat_bytes(&self) -> Vec<u8> {
        self.iter().flat_map(|(_, bytes)| bytes.clone()).collect()
    }
}

#[test]
fn other_requests_go_to_the_inner_host() {
    let (pure, host) = host();
    let cmake = cmake_exe();
    let base = request(&cmake, &["-E", "compare_files", "a.txt", "same.txt"]);
    let mut cases = Vec::new();
    for args in [
        &["-E", "copy", "a.txt", "c.txt"][..],
        &["-E", "env", "X=1", "true"][..],
        &["-E", "sleep", "0"][..],
        &["-E", "compare_files", "a.txt"][..],
        &["-E", "sha256sum"][..],
        &["-E", "sha256sum", "-"][..],
        &["--version"][..],
    ] {
        cases.push(request(&cmake, args));
    }
    for program in [
        abs("/usr/bin/cmake"),
        abs("/usr/local/bin/ctest"),
        "cmake".to_owned(),
    ] {
        let mut req = base.clone();
        req.pipeline[0].program = program.into();
        cases.push(req);
    }
    let mut req = base.clone();
    req.pipeline.push(req.pipeline[0].clone());
    cases.push(req);
    let mut req = base.clone();
    req.timeout = Some(Duration::from_secs(5));
    cases.push(req);
    let mut req = base.clone();
    req.stdin = Input::Bytes(b"x".to_vec());
    cases.push(req);
    let mut req = base.clone();
    req.stdout = Output::File {
        path: abs("/work/out.txt").into(),
        append: false,
    };
    cases.push(req);
    let mut req = base.clone();
    req.stdout = Output::Stream;
    cases.push(req);
    let mut req = base.clone();
    req.env
        .push(("RCMAKE_EXEC_LOG".into(), abs("/work/log").into()));
    cases.push(req);
    let mut req = base.clone();
    req.cwd = abs("/work/missing").into();
    cases.push(req);
    for req in &cases {
        assert_eq!(
            host.run(req, &mut |_, _| {}).map(|output| output.results),
            Ok(vec![ProcessResult::Exited(SPAWNED)]),
            "{req:?}"
        );
    }
    // A program that is a link to this executable runs in the process.
    let link_dir = abs("/opt/link");
    let link_path = abs("/opt/link/cmake");
    pure.create_dir_all(Path::new(&link_dir)).unwrap();
    pure.symlink(Path::new(&cmake), Path::new(&link_path))
        .unwrap();
    let mut req = base;
    req.pipeline[0].program = link_path.into();
    assert_eq!(code(&run(&host, &req)), 0);
}

#[test]
fn a_repointed_link_goes_to_the_inner_host_at_once() {
    let (pure, host) = host();
    let cmake = cmake_exe();
    let other = abs("/opt/other/cmake");
    let link_dir = abs("/opt/link");
    let link_str = abs("/opt/link/cmake");
    pure.seed_file(Path::new(&other), b"other binary").unwrap();
    pure.create_dir_all(Path::new(&link_dir)).unwrap();
    let link = Path::new(&link_str);
    pure.symlink(Path::new(&cmake), link).unwrap();
    let req = request(&link_str, &["-E", "compare_files", "a.txt", "same.txt"]);
    assert_eq!(code(&run(&host, &req)), 0);
    // The link now names another `cmake`, which must start as a child.
    pure.remove_file(link).unwrap();
    pure.symlink(Path::new(&other), link).unwrap();
    assert_eq!(code(&run(&host, &req)), SPAWNED);
    // Back to this executable: in the process again.
    pure.remove_file(link).unwrap();
    pure.symlink(Path::new(&cmake), link).unwrap();
    assert_eq!(code(&run(&host, &req)), 0);
}

#[test]
fn bounded_runs_go_to_the_inner_host() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let req = request(&cmake, &["-E", "echo", "0123456789"]);
    assert_eq!(code(&run(&host, &req)), 0);
    let spawned = Ok(vec![ProcessResult::Exited(SPAWNED)]);
    assert_eq!(
        host.run_bounded(&req, 4).map(|output| output.results),
        spawned
    );
    assert_eq!(
        host.run_bounded_streaming(&req, 4, &mut |_, _| {})
            .map(|output| output.results),
        spawned
    );
}

#[test]
fn exit_codes_match_the_status_of_a_child() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let mut args = vec!["-E", "md5sum"];
    let names: Vec<String> = (0..256)
        .map(|index| format!("missing{index}.txt"))
        .collect();
    args.extend(names.iter().map(String::as_str));
    let output = run(&host, &request(&cmake, &args));
    // The command returns 256, one for each missing file. A Unix status keeps
    // only the low 8 bits.
    assert_eq!(code(&output), if cfg!(windows) { 256 } else { 0 });
}

#[test]
fn file_arguments_and_working_directories_that_can_differ_in_a_child_go_to_the_inner_host() {
    let (_, host) = host();
    let cmake = cmake_exe();
    let mut relative = request(&cmake, &["-E", "compare_files", "a.txt", "same.txt"]);
    relative.cwd = "work".into();
    // The inner host gets the request, and the pure host refuses a relative
    // working directory.
    assert!(host.run(&relative, &mut |_, _| {}).is_err());
    // On Windows, a path with a drive and no root, or a root and no drive,
    // depends on the current directories of the process.
    for arg in ["C:a.txt", "\\work\\a.txt"] {
        let expected = if cfg!(windows) { SPAWNED } else { 1 };
        for args in [
            &["-E", "compare_files", arg, "same.txt"][..],
            &["-E", "sha256sum", arg][..],
        ] {
            assert_eq!(
                code(&run(&host, &request(&cmake, args))),
                expected,
                "{args:?}"
            );
        }
    }
}

#[test]
fn execute_process_compare_files_in_a_script() {
    let (pure, _) = host();
    let script = abs("/work/check.cmake");
    pure.seed_file(
        Path::new(&script),
        br#"
file(WRITE "${CMAKE_CURRENT_LIST_DIR}/gen.txt" "one\ntwo\n")
execute_process(COMMAND ${CMAKE_COMMAND} -E compare_files a.txt gen.txt
  RESULT_VARIABLE same OUTPUT_VARIABLE out ERROR_VARIABLE err)
execute_process(COMMAND ${CMAKE_COMMAND} -E compare_files a.txt sub/b.txt
  RESULT_VARIABLE different)
if(NOT same STREQUAL "0" OR NOT different STREQUAL "1" OR NOT out STREQUAL "" OR NOT err STREQUAL "")
  message(FATAL_ERROR "same=[${same}] different=[${different}] out=[${out}] err=[${err}]")
endif()
"#,
    )
    .unwrap();
    let host: Arc<dyn Host> = Arc::new(InProcessToolEHost::new(pure.clone()));
    let argv: Vec<BString> = ["cmake", "-P", script.as_str()]
        .into_iter()
        .map(BString::from)
        .collect();
    assert_eq!(
        crate::run(&argv, host),
        0,
        "{}",
        pure.stream_bytes(Stream::Stderr)
    );
}

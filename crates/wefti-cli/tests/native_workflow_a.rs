// SPDX-License-Identifier: MIT OR Apache-2.0

//! Check scaffolding and modernization through the native CLI.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wefti_host::{
    CommandSpec, Host, Input, NativeHost, Output, ProcessResult, RunOutput, RunRequest, WriteMode,
};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    host: NativeHost,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let host = NativeHost::new()?;
        let pid = host.system().pid;
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = Path::new("/tmp").join(format!("wefti-native-workflow-a.{pid}.{sequence}"));
        host.create_private_dir(&root)?;
        Ok(Self { host, root })
    }

    fn write(&self, file: &str, contents: &[u8]) -> wefti_host::HostResult<()> {
        self.host
            .write(&self.root.join(file), contents, WriteMode::CreateNew)
    }

    fn wefti(&self, dir: &str, args: &[&str], code: i32) -> wefti_host::HostResult<RunOutput> {
        let env = self
            .host
            .env_all()
            .into_iter()
            .filter(|(key, _)| key != "PWD")
            .collect();
        let output = self.host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: env!("CARGO_BIN_EXE_wefti").into(),
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                }],
                cwd: self.root.join(dir),
                env,
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(60)),
                tee: false,
                default_error_mode: false,
            },
            1024 * 1024,
        )?;
        assert_eq!(
            output.results,
            [ProcessResult::Exited(code)],
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    fn assert_no_proof_trees(&self) -> wefti_host::HostResult<()> {
        assert!(
            self.host
                .read_dir(&self.root)?
                .iter()
                .all(|entry| !entry.name.starts_with(b".wefti-modernize."))
        );
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.root);
    }
}

#[test]
fn scaffolded_executable_configures_builds_and_passes_its_test()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    fixture.wefti(".", &["new", "Example", "--test"], 0)?;
    fixture.wefti("Example", &["fmt", "--check"], 0)?;
    let lint = fixture.wefti("Example", &["lint", "--deny-warnings"], 0)?;
    assert!(
        lint.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&lint.stdout)
    );
    fixture.wefti("Example", &["--preset", "dev"], 0)?;
    fixture.wefti("Example", &["--build", "--preset", "dev", "-j", "2"], 0)?;
    let tests = fixture.wefti("Example", &["ctest", "--test-dir", "build/dev"], 0)?;
    assert!(String::from_utf8_lossy(&tests.stdout).contains("1/1 Test"));
    Ok(())
}

#[test]
fn scaffolded_c_library_builds_with_release_presets() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    fixture.wefti(
        ".",
        &["new", "c-example", "--lang", "c", "--lib", "--test"],
        0,
    )?;
    fixture.wefti("c-example", &["--preset", "release"], 0)?;
    fixture.wefti(
        "c-example",
        &["--build", "--preset", "release", "-j", "2"],
        0,
    )?;
    let tests = fixture.wefti("c-example", &["ctest", "--test-dir", "build/release"], 0)?;
    assert!(String::from_utf8_lossy(&tests.stdout).contains("1/1 Test"));
    Ok(())
}

const BASE: &[u8] = br#"cmake_minimum_required(VERSION 3.20...4.5)
project(Proof LANGUAGES C)
add_executable(app main.c)
add_definitions(-DVALUE=1)
"#;

#[test]
fn modernize_keeps_verified_definition_edits_and_emits_json()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let mut source = BASE.to_vec();
    source.extend_from_slice(
        br#"execute_process(COMMAND "${CMAKE_COMMAND}" -E echo proof-child-output)
file(WRITE "${CMAKE_CURRENT_SOURCE_DIR}/cmake-write.txt" "Staged source")
execute_process(COMMAND "${CMAKE_COMMAND}" -E touch process-write.txt)
"#,
    );
    source.extend_from_slice(format!(
        "file(READ \"{}/CMakeLists.txt\" live)\nif(live MATCHES \"add_compile_definitions[(]VALUE\")\n  message(FATAL_ERROR \"The verification changed the live source.\")\nendif()\n",
        fixture.root.display()
    ).as_bytes());
    fixture.write("CMakeLists.txt", &source)?;
    fixture.write("main.c", b"int main(void) { return VALUE - 1; }\n")?;
    let output = fixture.wefti(
        ".",
        &[
            "modernize",
            "--apply",
            "--json",
            "-G",
            "Ninja",
            "-B",
            "scratch/proof",
        ],
        0,
    )?;
    let report = wefti_json::parse(&output.stdout, &wefti_json::ReadOptions::default())?;
    let proof = report
        .get("proofs")
        .and_then(wefti_json::Value::as_array)
        .and_then(|proofs| proofs.first())
        .ok_or("Missing proof result.")?;
    assert_eq!(
        proof.get("rules").and_then(wefti_json::Value::as_str),
        Some("add-definitions")
    );
    assert_eq!(
        proof.get("status").and_then(wefti_json::Value::as_str),
        Some("verified")
    );
    let cmake = fixture
        .host
        .read_regular(&fixture.root.join("CMakeLists.txt"), 4096)?;
    assert!(String::from_utf8_lossy(&cmake).contains("add_compile_definitions(VALUE=1)"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("proof-child-output"));
    assert!(
        fixture
            .host
            .read_dir(&fixture.root.join("scratch"))
            .is_err()
    );
    fixture.assert_no_proof_trees()?;
    Ok(())
}

#[test]
fn modernize_rejects_an_equivalent_rule_that_changes_configuration()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let mut source = BASE.to_vec();
    source.extend_from_slice(
        br#"file(READ "${CMAKE_CURRENT_LIST_FILE}" content)
if(content MATCHES "add_compile_definitions[(]VALUE")
  set(REWRITE_CHANGED yes CACHE STRING "Detect changed input")
endif()
"#,
    );
    fixture.write("CMakeLists.txt", &source)?;
    fixture.write("main.c", b"int main(void) { return VALUE - 1; }\n")?;
    let output = fixture.wefti(
        ".",
        &[
            "modernize",
            "--apply",
            "--rule",
            "add-definitions",
            "-G",
            "Ninja",
            "-B",
            ".",
        ],
        1,
    )?;
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains("[add-definitions] Rejected rule edits."),
        "{log}"
    );
    assert!(log.contains("REWRITE_CHANGED"), "{log}");
    assert_eq!(
        fixture
            .host
            .read_regular(&fixture.root.join("CMakeLists.txt"), 4096)?,
        source
    );
    fixture.assert_no_proof_trees()?;
    Ok(())
}

#[test]
fn modernize_gates_behavior_changes_and_reports_the_config_diff()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = Fixture::new()?;
    let source = br#"cmake_minimum_required(VERSION 3.20...4.5)
project(Proof LANGUAGES C)
add_library(helper INTERFACE)
target_compile_definitions(helper INTERFACE FROM_HELPER)
add_library(wrapper SHARED source.c)
target_link_libraries(wrapper helper)
add_executable(app main.c)
target_link_libraries(app PRIVATE wrapper)
"#;
    fixture.write("CMakeLists.txt", source)?;
    fixture.write("source.c", b"int example(void) { return 0; }\n")?;
    fixture.write("main.c", b"int main(void) { return 0; }\n")?;
    fixture.wefti(".", &["modernize", "--apply", "--rule", "tll-keyword"], 0)?;
    assert_eq!(
        fixture
            .host
            .read_regular(&fixture.root.join("CMakeLists.txt"), 4096)?,
        source
    );
    let output = fixture.wefti(
        ".",
        &[
            "modernize",
            "--apply",
            "--rule",
            "tll-keyword",
            "--allow-behavior-change",
            "-G",
            "Ninja",
            "-B",
            ".",
        ],
        0,
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("FROM_HELPER"), "{text}");
    let cmake = fixture
        .host
        .read_regular(&fixture.root.join("CMakeLists.txt"), 4096)?;
    assert!(
        String::from_utf8_lossy(&cmake).contains("target_link_libraries(wrapper PRIVATE helper)")
    );
    fixture.assert_no_proof_trees()?;
    Ok(())
}

#[test]
fn modernize_refuses_files_the_configure_did_not_evaluate() -> Result<(), Box<dyn std::error::Error>>
{
    let fixture = Fixture::new()?;
    fixture.write(
        "CMakeLists.txt",
        b"cmake_minimum_required(VERSION 3.20...4.5)\nproject(Outer NONE)\n",
    )?;
    fixture.host.create_dir_all(&fixture.root.join("nested"))?;
    let original = b"cmake_minimum_required(VERSION 3.20...4.5)\nproject(Nested NONE)\nadd_definitions(-DVALUE)\n";
    fixture.write("nested/CMakeLists.txt", original)?;
    let output = fixture.wefti(
        ".",
        &[
            "modernize",
            "--apply",
            "nested/CMakeLists.txt",
            "-G",
            "Ninja",
            "-B",
            ".",
        ],
        1,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("did not evaluate the expected bytes"),
        "{stderr}"
    );
    assert!(stderr.contains("Use --no-verify"), "{stderr}");
    assert_eq!(
        fixture
            .host
            .read_regular(&fixture.root.join("nested/CMakeLists.txt"), 4096)?,
        original
    );
    fixture.assert_no_proof_trees()?;
    fixture.wefti("nested", &["modernize", "--apply", "-G", "Ninja"], 0)?;
    Ok(())
}

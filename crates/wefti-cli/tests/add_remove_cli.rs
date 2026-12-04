// SPDX-License-Identifier: MIT OR Apache-2.0

//! Verify dependency edits through the native Wefti command line.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use wefti_fetch::LockFile;
use wefti_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, ReadRange, RunOutput,
    RunRequest, WriteMode,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PIN: &str = "40626af88bd7df9a5fb80be7b25ac85b122d6c21";
const SHA256: &str = "6b1546c2ebc11a84f9e30954612179d25a0d4680c068e72080abdf0c45ff9281";
const PROJECT: &[u8] = b"\xef\xbb\xbf# Project header.\r\ncmake_minimum_required(VERSION 4.0)\r\n\r\nproject(Demo NONE) # Keep this comment.  \r\n\r\n# Define the example.\r\nadd_library(app INTERFACE)  \r\n\r\n# End.";

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    host: NativeHost,
    root: PathBuf,
}

impl Fixture {
    fn new(source: &[u8]) -> Result<Self, Box<dyn std::error::Error>> {
        let host = NativeHost::new()?;
        let pid = host.system().pid;
        let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = Path::new("/tmp").join(format!("wefti-add-remove.{pid}.{sequence}"));
        host.create_private_dir(&root)?;
        let fixture = Self { host, root };
        fixture.write("CMakeLists.txt", source)?;
        Ok(fixture)
    }

    fn write(&self, path: &str, bytes: &[u8]) -> wefti_host::HostResult<()> {
        self.host
            .write(&self.root.join(path), bytes, WriteMode::CreateNew)
    }

    fn source(&self) -> wefti_host::HostResult<Vec<u8>> {
        self.host.read(
            &self.root.join("CMakeLists.txt"),
            ReadRange::All { limit: 64 * 1024 },
        )
    }

    fn no_lock(&self) -> bool {
        self.host
            .metadata(&self.root.join("wefti.lock"), Follow::No)
            .is_err_and(|error| error.kind == std::io::ErrorKind::NotFound)
    }

    fn run(&self, args: &[&str], code: i32) -> wefti_host::HostResult<RunOutput> {
        let mut env: Vec<_> = self
            .host
            .env_all()
            .into_iter()
            .filter(|(key, _)| {
                key != "PWD" && key != "WEFTI_OFFLINE" && key != "WEFTI_FETCH_OFFLINE"
            })
            .collect();
        env.push(("WEFTI_OFFLINE".into(), "1".into()));
        let output = self.host.run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: env!("CARGO_BIN_EXE_wefti").into(),
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                }],
                cwd: self.root.clone(),
                env,
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(45)),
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.root);
    }
}

#[test]
fn curated_alias_round_trips_bom_crlf_and_comments() -> TestResult {
    let project = Fixture::new(PROJECT)?;
    project.run(&["add", "FMTLIB", "--commit", PIN, "--interface"], 0)?;
    let added = String::from_utf8(project.source()?)?;
    assert_eq!(added.matches("include(FetchContent)").count(), 1);
    assert!(added.contains(&format!("GIT_TAG {PIN} # 11.1.4")));
    assert!(added.contains("target_link_libraries(app INTERFACE fmt::fmt)"));
    assert!(added.contains("project(Demo NONE) # Keep this comment.  \r\n"));
    let lock = LockFile::load_project(&project.host, &project.root)?.ok_or("Missing lock.")?;
    let dep = lock.declared.get("fmt").ok_or("Missing curated package.")?;
    assert_eq!(dep.pinned_commit.as_deref(), Some(PIN));
    assert_eq!(dep.cmake_target.as_deref(), Some("app"));

    project.run(&["remove", "fmtlib"], 0)?;
    assert_eq!(project.source()?, PROJECT);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn custom_find_link_configures_and_lints_then_round_trips() -> TestResult {
    let source = b"# Local Boost fixture.\ncmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\n\nlist(APPEND CMAKE_MODULE_PATH \"${CMAKE_CURRENT_SOURCE_DIR}\")\n\nadd_library(app INTERFACE)";
    let project = Fixture::new(source)?;
    project.write(
        "FindBoost.cmake",
        b"set(Boost_FOUND TRUE)\nadd_library(Local::Filesystem INTERFACE IMPORTED)\n",
    )?;
    project.run(
        &[
            "add",
            "--find",
            "Boost",
            "--components",
            "filesystem,system",
            "--link",
            "Local::Filesystem",
        ],
        0,
    )?;
    let added = String::from_utf8(project.source()?)?;
    assert!(added.contains("find_package(Boost REQUIRED COMPONENTS filesystem system)"));
    assert!(added.contains("target_link_libraries(app INTERFACE Local::Filesystem)"));
    project.run(&["-S", ".", "-B", "build", "-G", "Ninja"], 0)?;
    let lint = project.run(&["lint", "--deny-warnings"], 0)?;
    assert!(
        lint.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&lint.stdout)
    );
    project.run(&["remove", "Boost"], 0)?;
    assert_eq!(project.source()?, source);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn archive_preserves_existing_include_and_shared_make_available() -> TestResult {
    let source = b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\n\ninclude( FetchContent ) # Keep this include.\nFetchContent_Declare(first URL https://example.invalid/first.zip)\nFetchContent_Declare(last URL https://example.invalid/last.zip)\nFetchContent_MakeAvailable(first last)\n\nadd_library(app INTERFACE)\n";
    let project = Fixture::new(source)?;
    project.run(
        &[
            "add",
            "https://example.invalid/archive.tar.gz",
            "--sha256",
            SHA256,
            "--interface",
        ],
        0,
    )?;
    let added = String::from_utf8(project.source()?)?;
    assert!(added.contains(&format!("URL_HASH SHA256={SHA256}")));
    assert_eq!(added.matches("FetchContent )").count(), 1);
    project.run(&["remove", "archive"], 0)?;
    assert_eq!(project.source()?, source);
    project.run(&["remove", "first"], 0)?;
    let removed = String::from_utf8(project.source()?)?;
    assert!(removed.contains("FetchContent_MakeAvailable(last)"));
    assert!(removed.contains("include( FetchContent ) # Keep this include."));
    Ok(())
}

#[test]
fn removing_the_first_added_dependency_keeps_the_include_for_the_second() -> TestResult {
    let project = Fixture::new(PROJECT)?;
    project.run(&["add", "fmt", "--commit", PIN, "--interface"], 0)?;
    project.run(
        &[
            "add",
            "https://example.invalid/archive.zip",
            "--sha256",
            SHA256,
            "--interface",
        ],
        0,
    )?;
    project.run(&["remove", "fmt"], 0)?;
    let intermediate = String::from_utf8(project.source()?)?;
    assert!(intermediate.contains("include(FetchContent)"));
    assert!(!intermediate.contains("FetchContent_Declare(fmt"));
    project.run(&["remove", "archive"], 0)?;
    assert_eq!(project.source()?, PROJECT);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn validates_sources_and_requires_a_target_for_ambiguous_projects() -> TestResult {
    let source = b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\nadd_library(app INTERFACE)\nadd_library(other INTERFACE)\nadd_library(Example::Alias ALIAS app)\nadd_library(Example::Imported INTERFACE IMPORTED)\n";
    let project = Fixture::new(source)?;
    let out = project.run(&["add", "fmt", "--commit", PIN], 2)?;
    let error = String::from_utf8(out.stderr)?;
    assert!(error.contains("app, other"));
    assert!(error.contains("--target"));
    assert!(!error.contains("Example::"));
    for source in [
        "http://example.invalid/archive.zip",
        "https://example.invalid/x.zip;${extra}",
        "gh:fmtlib/../fmt@11.2.0",
        "gh:fmtlib/fmt@tag\nmessage(Evil)",
    ] {
        project.run(&["add", source, "--target", "app"], 2)?;
    }
    project.run(
        &[
            "add",
            "--find",
            "Boost",
            "--components",
            "a;b",
            "--target",
            "app",
        ],
        2,
    )?;
    let out = project.run(&["add", "fmt", "--target", "app"], 2)?;
    assert!(String::from_utf8(out.stderr)?.contains("Supply --commit <sha>"));
    assert_eq!(project.source()?, source);
    assert!(project.no_lock());
    project.run(
        &[
            "add",
            "fmt",
            "--commit",
            PIN,
            "--target",
            "app",
            "--interface",
        ],
        0,
    )?;
    let duplicate = project.run(&["add", "fmtlib", "--commit", PIN, "--target", "other"], 2)?;
    assert!(String::from_utf8(duplicate.stderr)?.contains("already declared"));
    project.run(&["remove", "fmt"], 0)?;
    assert_eq!(project.source()?, source);
    Ok(())
}

#[test]
fn dry_run_and_unlocked_round_trip() -> TestResult {
    let source =
        b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\nadd_library(app INTERFACE)";
    let project = Fixture::new(source)?;
    let dry = project.run(
        &["add", "fmt", "--commit", PIN, "--interface", "--dry-run"],
        0,
    )?;
    assert!(String::from_utf8(dry.stdout)?.contains("FetchContent_Declare(fmt"));
    assert_eq!(project.source()?, source);
    assert!(project.no_lock());
    project.run(
        &["add", "fmt", "--commit", PIN, "--interface", "--no-lock"],
        0,
    )?;
    assert!(project.no_lock());
    let edited = project.source()?;
    let dry = project.run(&["remove", "fmt", "--dry-run"], 0)?;
    assert_eq!(dry.stdout, source);
    assert_eq!(project.source()?, edited);
    project.run(&["remove", "fmt", "--no-lock"], 0)?;
    assert_eq!(project.source()?, source);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn conditional_targets_keep_their_link_in_the_same_branch() -> TestResult {
    let source = b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\nfunction(example)\n  add_library(in_function INTERFACE)\nendfunction()\nif(TRUE)\n  add_library(app INTERFACE) # Target comment.\nelse()\n  message(STATUS \"No example target.\")\nendif()\n";
    let project = Fixture::new(source)?;
    project.run(&["add", "--find", "Boost", "--interface"], 0)?;
    let added = String::from_utf8(project.source()?)?;
    assert!(added.contains("  target_link_libraries(app INTERFACE Boost::Boost)\nelse()"));
    project.run(&["remove", "boost"], 0)?;
    assert_eq!(project.source()?, source);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn rejects_incompatible_visibility_and_plain_link_calls() -> TestResult {
    let interface = Fixture::new(PROJECT)?;
    for visibility in ["--private", "--public"] {
        let error = interface.run(&["add", "--find", "Boost", visibility], 2)?;
        assert!(String::from_utf8(error.stderr)?.contains("Use --interface"));
    }
    assert_eq!(interface.source()?, PROJECT);

    let source = b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\nadd_library(app STATIC example.c)\ntarget_link_libraries(app other)\n";
    let plain = Fixture::new(source)?;
    let error = plain.run(&["add", "--find", "Boost"], 2)?;
    assert!(String::from_utf8(error.stderr)?.contains("plain target_link_libraries signature"));
    assert_eq!(plain.source()?, source);
    assert!(plain.no_lock());
    Ok(())
}

#[test]
fn rejects_reserved_components_and_archive_parent_segments() -> TestResult {
    let project = Fixture::new(PROJECT)?;
    for component in [
        "eXaCt",
        "QUIET",
        "required",
        "PATHS",
        "only_cmake_find_root_path",
        "UNWIND_INCLUDE",
    ] {
        let error = project.run(&["add", "--find", "Boost", "--components", component], 2)?;
        assert!(String::from_utf8(error.stderr)?.contains("find_package option"));
    }
    for url in [
        "https://example.invalid/path/../archive.zip",
        "https://example.invalid/path/%2E%2e/archive.zip",
        "https://example.invalid/path%2f.%2E%5carchive.zip",
    ] {
        let error = project.run(&["add", url, "--sha256", SHA256], 2)?;
        assert!(String::from_utf8(error.stderr)?.contains("parent path segments"));
    }
    assert_eq!(project.source()?, PROJECT);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn preserves_mode_and_refuses_to_replace_a_symlink() -> TestResult {
    let project = Fixture::new(PROJECT)?;
    let list = project.root.join("CMakeLists.txt");
    project.host.set_permissions(&list, 0o640)?;
    project.run(&["add", "--find", "Boost"], 0)?;
    assert_eq!(
        project.host.metadata(&list, Follow::No)?.mode & 0o777,
        0o640
    );
    project.run(&["remove", "Boost"], 0)?;
    assert_eq!(
        project.host.metadata(&list, Follow::No)?.mode & 0o777,
        0o640
    );

    let linked_source = project.root.join("linked.cmake");
    project.host.rename(&list, &linked_source)?;
    project.host.symlink(&linked_source, &list)?;
    let error = project.run(&["add", "--find", "Boost"], 2)?;
    assert!(String::from_utf8(error.stderr)?.contains("symbolic link"));
    assert_eq!(
        project.host.metadata(&list, Follow::No)?.kind,
        wefti_host::FileKind::Symlink
    );
    assert_eq!(project.source()?, PROJECT);
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn lock_ownership_keeps_a_user_fetch_content_include() -> TestResult {
    let source = b"cmake_minimum_required(VERSION 4.0)\nproject(Demo NONE)\ninclude(\"FetchContent\")\nFetchContent_Declare(\n  old\n  URL https://example.invalid/old.zip\n)\nadd_library(app INTERFACE)\n";
    let project = Fixture::new(source)?;
    project.run(&["add", "fmt", "--commit", PIN], 0)?;
    project.run(&["remove", "old"], 0)?;
    project.run(&["remove", "fmt"], 0)?;
    let remaining = String::from_utf8(project.source()?)?;
    assert!(remaining.contains("include(\"FetchContent\")"));
    assert!(project.no_lock());
    Ok(())
}

#[test]
fn find_before_first_command_round_trips() -> TestResult {
    let source = b"\xef\xbb\xbf# Header.\r\nadd_library(app INTERFACE)";
    let project = Fixture::new(source)?;
    project.run(&["add", "--find", "Boost"], 0)?;
    let added = String::from_utf8(project.source()?)?;
    assert!(added.find("find_package") < added.find("add_library"));
    project.run(&["remove", "Boost"], 0)?;
    assert_eq!(project.source()?, source);
    Ok(())
}

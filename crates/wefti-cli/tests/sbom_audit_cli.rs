// SPDX-License-Identifier: MIT OR Apache-2.0

//! Integration tests for the native SBOM and audit commands.

#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods, clippy::expect_used)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use wefti_api::{FIND_TRACE_PATH, FindTraceDocument};
use wefti_eval::find_trace::{
    FindMode, FindOutcome, FindPackageTrace, FindRequestSummary, FindSelection, FindTraceStore,
};
use wefti_fetch::{GitEntry, LockEntry, LockFile, UrlEntry};
use wefti_host::{NativeHost, path};
use wefti_json::{ReadOptions, Value, parse};

const WEFTI: &str = env!("CARGO_BIN_EXE_wefti");
const COMMIT: &str = "c109f9ac6c4cba4cb3f76a5d711d7ceffa05a56a";
const DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "wefti-sbom-audit-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let fixture = Self(root);
        fixture.write(
            "CMakeLists.txt",
            b"project(Demo VERSION 1.2.3 LANGUAGES NONE)\n",
        )?;
        Ok(fixture)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(WEFTI);
        command
            .current_dir(&self.0)
            .args(args)
            .env_remove("SOURCE_DATE_EPOCH")
            .env_remove("WEFTI_OFFLINE")
            .env_remove("WEFTI_FETCH_OFFLINE")
            .env("WEFTI_FETCH_CACHE_DIR", self.0.join("cache"));
        command
    }

    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> io::Result<()> {
        let file = self.0.join(name);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, contents)
    }

    fn build_tree(&self) -> io::Result<()> {
        self.write("build/CMakeCache.txt", format!(
            "CMAKE_PROJECT_NAME:STATIC=Demo\nCMAKE_PROJECT_VERSION:STATIC=1.2.3\nCMAKE_GENERATOR:INTERNAL=Ninja\nCMAKE_HOME_DIRECTORY:INTERNAL={}\nCMAKE_CXX_COMPILER:FILEPATH=/toolchain/clang++\nCMAKE_CXX_COMPILER_ID:INTERNAL=Clang\nCMAKE_CXX_COMPILER_VERSION:INTERNAL=18.1.0\n",
            path::from_native(&self.0)
        ))?;
        self.write(
            "build/CMakeFiles/wefti/drift-digests-v1.json",
            format!(
                r#"{{"version":1,"files":[{{"path":"/toolchain/clang++","sha256":"{DIGEST}"}}]}}"#,
            ),
        )?;
        let trace = FindTraceDocument {
            producer: "wefti test".into(),
            build: path::from_native(&self.0.join("build")),
            source: path::from_native(&self.0),
            completed: true,
            store: FindTraceStore {
                calls_started: 1,
                calls: vec![FindPackageTrace {
                    ordinal: 1,
                    package_call: Some(1),
                    name: "ZLIB".into(),
                    call: Vec::new(),
                    request: FindRequestSummary {
                        mode: Some(FindMode::Config),
                        ..FindRequestSummary::default()
                    },
                    roots: Vec::new(),
                    root_path_mode: "BOTH".into(),
                    candidates: Vec::new(),
                    candidates_omitted: 0,
                    fields_cut: 0,
                    items_omitted: 0,
                    selected: Some(FindSelection {
                        file: "/opt/zlib/ZLIBConfig.cmake".into(),
                        mode: FindMode::Config,
                        version: Some("1.3.1".into()),
                    }),
                    outcome: FindOutcome::Found,
                    version: Some("1.3.1".into()),
                }],
                ..FindTraceStore::default()
            },
            ..FindTraceDocument::default()
        };
        self.write(&format!("build/{FIND_TRACE_PATH}"), trace.to_bytes())
    }

    fn write_lock(&self, name: &str, entries: &[(&str, LockEntry)]) -> io::Result<()> {
        let mut lock = LockFile::default();
        for (name, entry) in entries {
            lock.insert(name, entry.clone()).map_err(io::Error::other)?;
        }
        self.write(name, lock.to_json().map_err(io::Error::other)?)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn json(bytes: &[u8]) -> Value {
    parse(bytes, &ReadOptions::default()).expect("valid JSON")
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).expect("string")
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).expect("array")
}

fn status(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git(tag: &str) -> LockEntry {
    LockEntry::Git(GitEntry {
        repository: "https://github.com/acme/library.git".into(),
        commit: COMMIT.into(),
        tag: Some(tag.into()),
    })
}

#[test]
fn sbom_reads_project_inventory_in_both_formats() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    let archive = UrlEntry::from_bytes(
        vec!["https://example.invalid/archive.tar.gz".into()],
        b"archive",
    );
    fixture.write_lock(
        "wefti.lock",
        &[
            ("library", git("v1")),
            ("archive", LockEntry::Url(archive.clone())),
        ],
    )?;
    fixture.write_lock("wefti-fetch.lock", &[("ignored-legacy", git("v1"))])?;

    let spdx_args = ["sbom", "--format", "spdx"];
    let output = fixture.command(&spdx_args).output()?;
    status(&output, 0);
    assert_eq!(fixture.command(&spdx_args).output()?.stdout, output.stdout);
    assert_eq!(fixture.command(&["sbom"]).output()?.stdout, output.stdout);
    let spdx = json(&output.stdout);
    let graph = array(&spdx, "@graph");
    let package = |name| {
        graph.iter().find(|node| {
            node.get("name").and_then(Value::as_str) == Some(name)
                && node.get("type").and_then(Value::as_str) == Some("software_Package")
        })
    };
    assert_eq!(
        string(package("Demo").expect("project"), "software_packageVersion"),
        "1.2.3"
    );
    assert_eq!(
        string(package("ZLIB").expect("ZLIB"), "software_sourceInfo"),
        "/opt/zlib/ZLIBConfig.cmake"
    );
    assert_eq!(
        string(
            &array(package("Clang").expect("compiler"), "verifiedUsing")[0],
            "hashValue"
        ),
        DIGEST
    );
    assert_eq!(
        string(
            &array(package("archive").expect("archive"), "verifiedUsing")[0],
            "hashValue"
        ),
        archive.sha256.to_hex()
    );
    assert!(package("ignored-legacy").is_none());

    fixture.write("bill.json", b"old file")?;
    let output = fixture
        .command(&[
            "sbom",
            "build",
            "--format",
            "cyclonedx",
            "--output",
            "bill.json",
        ])
        .env("SOURCE_DATE_EPOCH", "1")
        .output()?;
    status(&output, 0);
    assert!(output.stdout.is_empty());
    let cdx = json(&fs::read(fixture.0.join("bill.json"))?);
    assert_eq!(string(&cdx, "specVersion"), "1.6");
    let metadata = cdx.get("metadata").expect("metadata");
    assert_eq!(string(metadata, "timestamp"), "1970-01-01T00:00:01Z");
    let tools = array(metadata.get("tools").expect("tools"), "components");
    let compiler = tools
        .iter()
        .find(|tool| string(tool, "name") == "Clang")
        .expect("compiler");
    assert_eq!(string(&array(compiler, "hashes")[0], "content"), DIGEST);
    let components = array(&cdx, "components");
    let library = components
        .iter()
        .find(|item| string(item, "name") == "library")
        .expect("library");
    assert_eq!(
        string(library, "purl"),
        format!("pkg:github/acme/library@{COMMIT}")
    );
    Ok(())
}

#[test]
fn sbom_accepts_the_legacy_lock_and_rejects_invalid_arguments() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    fixture.write_lock("wefti-fetch.lock", &[("legacy", git("v1"))])?;
    let output = fixture.command(&["sbom", "--format", "cdx"]).output()?;
    status(&output, 0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"legacy\""));
    status(
        &fixture.command(&["sbom", "--format", "unknown"]).output()?,
        2,
    );
    status(&fixture.command(&["sbom", "--source"]).output()?, 2);
    status(
        &fixture
            .command(&["sbom"])
            .env("SOURCE_DATE_EPOCH", "1.5")
            .output()?,
        1,
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn sbom_rejects_symbolic_links_in_output_paths() -> io::Result<()> {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    fixture.write("outside/bill.json", b"keep this file")?;
    symlink("outside", fixture.0.join("linked-dir"))?;
    symlink("outside/bill.json", fixture.0.join("linked-file"))?;
    for filename in [
        "linked-dir/bill.json",
        "linked-file",
        "linked-dir/../other.json",
    ] {
        let output = fixture.command(&["sbom", "--output", filename]).output()?;
        status(&output, 1);
        assert!(String::from_utf8_lossy(&output.stderr).contains("symbolic link"));
    }
    assert_eq!(
        fs::read(fixture.0.join("outside/bill.json"))?,
        b"keep this file"
    );
    assert!(!fixture.0.join("other.json").exists());
    Ok(())
}

#[test]
fn audit_reports_source_findings_and_skips_the_build_tree() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("CMakeLists.txt", b"# file(DOWNLOAD http://ignored)\ninclude(cmake/deps.cmake)\ninclude(build/bad.cmake)\nadd_subdirectory(sub)\n")?;
    fixture.write("cmake/deps.cmake", b"FetchContent_Declare(one GIT_REPOSITORY http://example.invalid/project GIT_TAG main)\nExternalProject_Add(two URL https://example.invalid/two.tar.gz)\n")?;
    fixture.write("sub/CMakeLists.txt", b"file(DOWNLOAD https://example.invalid/file downloaded)\nfile(DOWNLOAD http://example.invalid/file downloaded EXPECTED_MD5 d41d8cd98f00b204e9800998ecf8427e)\n")?;
    fixture.write(
        "build/bad.cmake",
        b"file(DOWNLOAD https://ignored.invalid/file downloaded)\n",
    )?;
    let args = ["audit", "--json"];
    let output = fixture.command(&args).output()?;
    status(&output, 1);
    assert_eq!(output.stdout, fixture.command(&args).output()?.stdout);
    let report = json(&output.stdout);
    assert_eq!(report.get("errors").and_then(Value::as_u64), Some(5));
    assert_eq!(report.get("warnings").and_then(Value::as_u64), Some(1));
    let findings = array(&report, "findings");
    for (code, file, line) in [
        ("plaintext-url", "deps.cmake", 1),
        ("unpinned-git", "deps.cmake", 1),
        ("unpinned-archive", "deps.cmake", 2),
        ("download-no-hash", "CMakeLists.txt", 1),
        ("download-weak-hash", "CMakeLists.txt", 2),
    ] {
        assert!(
            findings.iter().any(|finding| {
                string(finding, "code") == code
                    && string(finding, "file").ends_with(file)
                    && finding.get("line").and_then(Value::as_u64) == Some(line)
                    && !string(finding, "hint").is_empty()
            }),
            "missing {code}"
        );
    }
    assert!(
        findings
            .iter()
            .all(|item| !string(item, "file").ends_with("bad.cmake"))
    );
    let human = fixture.command(&["audit"]).output()?;
    status(&human, 1);
    let report = String::from_utf8_lossy(&human.stdout);
    assert!(report.contains("Error findings"));
    assert!(report.contains("Warning findings"));
    Ok(())
}

#[test]
fn audit_requires_a_literal_git_pin_and_exact_archive_url_order() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    let first = "https://example.invalid/archive";
    let second = "https://mirror.invalid/archive";
    fixture.write_lock(
        "wefti.lock",
        &[
            ("library", git("v1")),
            (
                "zip",
                LockEntry::Url(UrlEntry::from_bytes(
                    vec![first.into(), second.into()],
                    b"archive",
                )),
            ),
        ],
    )?;
    for (tag, urls, expected) in [
        (COMMIT, format!("{first};{second}"), None),
        ("v1", format!("{first} {second}"), Some("unpinned-git")),
        (COMMIT, first.into(), Some("unpinned-archive")),
        (
            COMMIT,
            format!("{second} {first}"),
            Some("unpinned-archive"),
        ),
    ] {
        fixture.write("CMakeLists.txt", format!(
            "FetchContent_Declare(library GIT_REPOSITORY https://github.com/acme/library.git GIT_TAG {tag})\nExternalProject_Add(zip URL {urls})\n",
        ))?;
        let output = fixture.command(&["audit", "--json"]).output()?;
        status(&output, i32::from(expected.is_some()));
        let report = json(&output.stdout);
        let findings = array(&report, "findings");
        assert_eq!(findings.first().map(|item| string(item, "code")), expected);
        assert_eq!(findings.len(), usize::from(expected.is_some()));
    }
    Ok(())
}

#[test]
fn audit_reports_dynamic_inputs_and_scopes_plaintext_to_source_urls() -> io::Result<()> {
    let fixture = Fixture::new()?;
    let md5 = "d41d8cd98f00b204e9800998ecf8427e";
    fixture.write_lock(
        "wefti.lock",
        &[(
            "archive",
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["https://example.invalid/archive".into()],
                b"archive",
            )),
        )],
    )?;
    fixture.write("CMakeLists.txt", format!(r#"include("${{DEPS_FILE}}")
ExternalProject_Add(archive URL https://example.invalid/archive URL_HASH "SHA256=${{DIGEST}}")
FetchContent_Declare(project GIT_REPOSITORY https://example.invalid/repo GIT_TAG "${{COMMIT}}")
file(DOWNLOAD https://example.invalid/archive out EXPECTED_HASH "${{HASH}}")
ExternalProject_Add(weak URL https://example.invalid/archive URL_MD5 {md5} HTTP_HEADER "Link: http://unrelated.invalid")
FetchContent_Declare(hg HG_REPOSITORY http://example.invalid/hg)
ExternalProject_Add(svn SVN_REPOSITORY HTTP://example.invalid/svn)
"#))?;
    let output = fixture.command(&["audit", "--json"]).output()?;
    status(&output, 1);
    let report = json(&output.stdout);
    let findings = array(&report, "findings");
    for (code, line, severity) in [
        ("source-unresolved-include", 1, "warning"),
        ("unpinned-archive", 2, "error"),
        ("unpinned-git", 3, "error"),
        ("download-no-hash", 4, "error"),
        ("archive-weak-hash", 5, "warning"),
        ("plaintext-url", 6, "error"),
        ("plaintext-url", 7, "error"),
    ] {
        assert!(
            findings.iter().any(|item| string(item, "code") == code
                && string(item, "severity") == severity
                && item.get("line").and_then(Value::as_u64) == Some(line)),
            "missing {code}"
        );
    }
    assert_eq!(findings.len(), 7);
    Ok(())
}

#[cfg(unix)]
#[test]
fn audit_follows_local_modules_and_skips_symlinks() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.write(
        "CMakeLists.txt",
        b"list(APPEND CMAKE_MODULE_PATH \"${CMAKE_CURRENT_LIST_DIR}/modules\")\ninclude(Deps)\ninclude(link.cmake)\ninclude(BuIlD/bad.cmake)\ninclude(CMAKEFILES/bad.cmake)\ninclude(_DEPS/bad.cmake)\ninclude(.GIT/bad.cmake)\n",
    )?;
    fixture.write(
        "modules/Deps.cmake",
        b"file(DOWNLOAD https://example.invalid/file output)\n",
    )?;
    fixture.write(
        "skipped.cmake",
        b"file(DOWNLOAD http://example.invalid/file output)\n",
    )?;
    for dir in ["BuIlD", "CMAKEFILES", "_DEPS", ".GIT"] {
        fixture.write(
            &format!("{dir}/bad.cmake"),
            b"file(DOWNLOAD http://example.invalid/file output)\n",
        )?;
    }
    std::os::unix::fs::symlink("skipped.cmake", fixture.0.join("link.cmake"))?;
    let output = fixture.command(&["audit", "--json"]).output()?;
    status(&output, 1);
    let report = json(&output.stdout);
    let findings = array(&report, "findings");
    assert_eq!(findings.len(), 1);
    assert_eq!(string(&findings[0], "code"), "download-no-hash");
    assert!(string(&findings[0], "file").ends_with("modules/Deps.cmake"));
    Ok(())
}

#[test]
fn audit_reports_invalid_lock_and_plaintext_legacy_url() -> io::Result<()> {
    let fixture = Fixture::new()?;
    fixture.write("wefti.lock", br#"{"version":1,"entries":{"bad":{"kind":"git","repository":"https://example.invalid/repo","commit":"main"}}}"#)?;
    fixture.write_lock(
        "wefti-fetch.lock",
        &[(
            "archive",
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["http://example.invalid/archive".into()],
                b"archive",
            )),
        )],
    )?;
    let output = fixture.command(&["audit", "--json"]).output()?;
    status(&output, 1);
    let report = json(&output.stdout);
    let codes: Vec<_> = array(&report, "findings")
        .iter()
        .map(|item| string(item, "code"))
        .collect();
    assert!(codes.contains(&"lock-invalid"));
    assert!(codes.contains(&"plaintext-url"));
    Ok(())
}

#[test]
fn audit_detects_a_corrupted_cached_archive() -> io::Result<()> {
    use wefti_store::{Store, StoreConfig};

    let fixture = Fixture::new()?;
    let cache = fixture.0.join("cache");
    let host = NativeHost::new().map_err(io::Error::other)?;
    let store = Store::new(&host, StoreConfig::new(cache.clone())).map_err(io::Error::other)?;
    let bytes = b"cached archive";
    let digest = store.put_blob(bytes).map_err(io::Error::other)?.to_hex();
    fixture.write_lock(
        "wefti.lock",
        &[(
            "cached",
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["https://example.invalid/archive".into()],
                bytes,
            )),
        )],
    )?;
    status(&fixture.command(&["audit"]).output()?, 0);
    let blob = cache
        .join("blobs")
        .join(digest.get(..2).expect("SHA-256 prefix"))
        .join(format!("{digest}.blob"));
    let mut corrupt = fs::read(&blob)?;
    *corrupt.last_mut().expect("nonempty blob") ^= 0xff;
    fs::write(&blob, &corrupt)?;
    let output = fixture.command(&["audit", "--json"]).output()?;
    status(&output, 1);
    assert_eq!(
        string(&array(&json(&output.stdout), "findings")[0], "code"),
        "cache-digest-mismatch"
    );
    assert_eq!(fs::read(blob)?, corrupt);
    Ok(())
}

#[test]
fn audit_checks_the_build_local_mirror_when_the_global_mirror_is_absent() -> io::Result<()> {
    use wefti_store::Digest;

    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    fixture.write_lock("wefti.lock", &[("library", git("v1"))])?;
    let digest = Digest::hash(b"https://github.com/acme/library.git");
    let mirror = format!("build/CMakeFiles/wefti/git/{digest}.git");
    fixture.write(&mirror, b"invalid mirror")?;
    let output = fixture.command(&["audit", "--json"]).output()?;
    status(&output, 1);
    let report = json(&output.stdout);
    assert_eq!(
        string(&array(&report, "findings")[0], "code"),
        "cache-git-integrity"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn audit_osv_sends_only_opt_in_queries_and_reports_cves() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new()?;
    fixture.build_tree()?;
    fixture.write_lock("wefti.lock", &[("zlib", git("1.3.1"))])?;
    fixture.write(
        "bin/curl",
        br#"#!/bin/sh
for arg do
    if [ "$arg" = 'https://api.osv.dev/v1/querybatch' ]; then
        if [ -e osv-request.json ]; then
            /bin/cat > osv-page.json
            echo '{"results":[{"vulns":[{"id":"GHSA-1234-5678-abcd"}]}]}'
        else
            /bin/cat > osv-request.json
            echo '{"results":[{"vulns":[{"id":"CVE-2026-12345"}],"next_page_token":"page2"}]}'
        fi
        exit 0
    fi
done
exit 1
"#,
    )?;
    fs::set_permissions(
        fixture.0.join("bin/curl"),
        fs::Permissions::from_mode(0o755),
    )?;
    let run = |args: &[&str]| {
        fixture
            .command(args)
            .env("PATH", fixture.0.join("bin"))
            .output()
    };
    status(&run(&["audit"])?, 0);
    assert!(!fixture.0.join("osv-request.json").exists());
    let output = run(&["audit", "--json", "--osv"])?;
    status(&output, 1);
    let findings = json(&output.stdout);
    assert!(string(&array(&findings, "findings")[0], "message").contains("CVE-2026-12345"));
    assert!(string(&array(&findings, "findings")[1], "message").contains("GHSA-1234-5678-abcd"));
    let request = json(&fs::read(fixture.0.join("osv-request.json"))?);
    let queries = array(&request, "queries");
    assert_eq!(queries.len(), 1);
    assert_eq!(string(&queries[0], "commit"), COMMIT);
    let page = json(&fs::read(fixture.0.join("osv-page.json"))?);
    let queries = array(&page, "queries");
    assert_eq!(queries.len(), 1);
    assert_eq!(string(&queries[0], "page_token"), "page2");
    Ok(())
}

#[test]
fn audit_rejects_osv_in_offline_mode() -> io::Result<()> {
    let fixture = Fixture::new()?;
    for var in ["WEFTI_OFFLINE", "WEFTI_FETCH_OFFLINE"] {
        let output = fixture
            .command(&["audit", "--osv", "--json"])
            .env(var, "1")
            .output()?;
        status(&output, 1);
        let report = json(&output.stdout);
        assert_eq!(
            string(&array(&report, "findings")[0], "code"),
            "osv-offline"
        );
        assert!(string(&array(&report, "findings")[0], "message").contains(var));
    }
    Ok(())
}

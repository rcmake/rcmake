// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pack CMake 4.5.1 data and attribution notices into a deterministic `tar.zst`
//! archive. Store `Help/reference.zst` separately with its original bytes.
//!
//! The tar header has `mtime=0`, `uid=0`, `gid=0`, and mode `0755` or `0644`.
//! Entries are in sorted path order. The same input tree gives the same bytes on
//! each OS: the mode comes from the file name and content, not from file-system
//! mode bits, which a Windows checkout does not have.

#![forbid(unsafe_code)]
#![allow(
    clippy::disallowed_methods,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::exit
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

const DATA_DIRS: [&str; 3] = ["Modules", "Templates", "Help"];
const REFERENCE_PATH: &str = "Help/reference.zst";
const NOTICE_FILES: [&str; 3] = [
    "THIRD_PARTY_NOTICES.md",
    "third_party/licences/CMake-BSD-3-Clause.txt",
    "third_party/licences/CMake-CONTRIBUTORS.rst",
];

type BuildResult<T> = Result<T, Box<dyn std::error::Error>>;

fn main() {
    if let Err(error) = run() {
        eprintln!("wefti-data build script failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> BuildResult<()> {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let repo_root = manifest_dir.join("../..");
    let data_root = repo_root.join("modules/cmake-4.5");
    let reference_path = data_root.join(REFERENCE_PATH);

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", data_root.display());
    println!("cargo:rerun-if-changed={}", reference_path.display());
    for notice in NOTICE_FILES {
        println!(
            "cargo:rerun-if-changed={}",
            repo_root.join(notice).display()
        );
    }

    let reference = std::fs::read(reference_path)?;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for dir in DATA_DIRS {
        collect(&data_root.join(dir), dir, &mut files)?;
    }
    for notice in NOTICE_FILES {
        let path = repo_root.join(notice);
        if path.is_file() {
            let name = Path::new(notice)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            files.push((format!("share-notices/{name}"), path));
        }
    }
    files.retain(|(name, _)| name != REFERENCE_PATH);
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut builder = tar::Builder::new(Vec::new());
    for (name, path) in &files {
        let bytes = std::fs::read(path)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(bytes.len())?);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mode(if is_executable(path, &bytes) {
            0o755
        } else {
            0o644
        });
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, name, bytes.as_slice())?;
    }
    let tar_bytes = builder.into_inner()?;

    let level = if std::env::var("PROFILE").as_deref() == Ok("release") {
        19
    } else {
        3
    };
    let archive = zstd::bulk::compress(&tar_bytes, level)?;

    let mut digest = Sha256::new();
    digest.update(b"wefti-cmake-data-split-v1\0");
    digest.update(u64::try_from(archive.len())?.to_le_bytes());
    digest.update(&archive);
    digest.update(u64::try_from(reference.len())?.to_le_bytes());
    digest.update(&reference);
    let mut hex = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(hex, "{byte:02x}")?;
    }
    std::fs::write(out_dir.join("cmake_data.tar.zst"), &archive)?;
    std::fs::write(out_dir.join("cmake_help_reference.zst"), &reference)?;
    std::fs::write(
        out_dir.join("cmake_data_meta.rs"),
        format!("const EMBEDDED_HASH_HEX: &str = \"{hex}\";\n"),
    )?;
    Ok(())
}

/// Collect regular files below `dir` as `(archive name, path)` pairs.
fn collect(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> BuildResult<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with("._") || name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        let archive_name = format!("{prefix}/{name}");
        let file_type = std::fs::metadata(&path)?.file_type();
        if file_type.is_dir() {
            collect(&path, &archive_name, out)?;
        } else if file_type.is_file() {
            out.push((archive_name, path));
        }
    }
    Ok(())
}

/// Return `true` for a script: a file with the `.sh` extension or a file that
/// starts with a `#!` line.
///
/// The rule uses only the name and the content, so each OS gives the same mode.
/// For example, `Modules/SquishRunTestCase.sh` gets mode `0755` also on Windows.
fn is_executable(path: &Path, bytes: &[u8]) -> bool {
    path.extension().is_some_and(|extension| extension == "sh") || bytes.starts_with(b"#!")
}

//! Clang source-based coverage for CTest.
//!
//! When the coverage tool is `LLVM-COV`, each test writes
//! `<test>_<pid>.profraw` files. After the test, CTest merges them into
//! `<test>.profdata` with `llvm-profdata merge -sparse`. The coverage step
//! then merges all `.profdata` files of the build tree into
//! `default.profdata`, runs `llvm-cov export -format=lcov` for each object
//! file, and reads the LCOV records. On macOS, CTest runs both tools through
//! `xcrun`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_host::{CommandSpec, FileKind, Follow, Host, Input, Output, RunRequest, Stream, path};

/// The default program that merges `.profraw` and `.profdata` files.
const DEFAULT_MERGE_TOOL: &str = "llvm-profdata";
/// The default program that exports coverage data.
const DEFAULT_DATA_TOOL: &str = "llvm-cov";
/// The name of the merged profile of the coverage step.
const MERGED_PROFILE: &str = "default.profdata";
/// The name of the input list of the coverage step.
const MANIFEST: &str = "coverage.manifest";
/// The message for a merge that did not write its output file.
const MERGE_FAILED: &str = "Something went wrong while merging .profraw data.";
/// Largest number of directory entries that the coverage step visits.
const MAX_ENTRIES: usize = 1_000_000;
/// Largest directory depth that the coverage step visits.
const MAX_DEPTH: usize = 128;
/// Largest output of one tool run.
const MAX_OUTPUT: usize = 64 * 1024 * 1024;
/// Time limit for one tool run.
const TOOL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Returns the file name stem of the profile files of a test.
pub(crate) fn profile_stem(test: &[u8]) -> String {
    BString::from(test).to_string().replace(['/', '\\'], "_")
}

/// Returns the `LLVM_PROFILE_FILE` value of a test: `<dir>/<stem>_%p.profraw`.
pub(crate) fn profile_pattern(dir: &Path, stem: &str) -> BString {
    path::from_native_cmake(&dir.join(format!("{stem}_%p.profraw")))
}

/// Removes the profile files that an earlier run of the test left.
pub(crate) fn clean_test(host: &dyn Host, dir: &Path, stem: &str) {
    for file in raw_profiles(host, dir, stem) {
        let _ = host.remove_file(&file);
    }
    let _ = host.remove_file(&dir.join(format!("{stem}.profdata")));
}

/// Merges the `.profraw` files of a test into `<dir>/<stem>.profdata`.
///
/// Returns the error message when the merge does not write the profile.
pub(crate) fn merge_test(
    host: &dyn Host,
    dir: &Path,
    stem: &str,
    merge_tool: &[u8],
) -> Result<(), String> {
    let profiles = raw_profiles(host, dir, stem);
    if profiles.is_empty() {
        return Ok(());
    }
    let manifest = dir.join(format!("{stem}.manifest"));
    let output = dir.join(format!("{stem}.profdata"));
    write_manifest(host, &manifest, &profiles)?;
    let _ = run_tool(
        host,
        dir,
        merge_tool,
        DEFAULT_MERGE_TOOL,
        merge_arguments(&manifest, &path::from_native_cmake(&output)),
    );
    if !exists(host, &output) {
        return Err(MERGE_FAILED.into());
    }
    for profile in profiles {
        let _ = host.remove_file(&profile);
    }
    let _ = host.remove_file(&manifest);
    Ok(())
}

/// Merges the `.profdata` files of the build tree and exports LCOV text for
/// each object file.
///
/// Returns no text when the tree has no profile or no object file.
///
/// # Errors
///
/// Returns an error when the tree cannot be read, and the merge message when
/// the merge does not write `default.profdata`.
pub(crate) fn export(
    host: &dyn Host,
    build: &Path,
    merge_tool: &[u8],
    data_tool: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    let manifest = build.join(MANIFEST);
    let merged = build.join(MERGED_PROFILE);
    let _ = host.remove_file(&merged);
    let profiles = find_files(host, build, &[b".profdata"])?;
    if profiles.is_empty() {
        return Ok(Vec::new());
    }
    write_manifest(host, &manifest, &profiles)?;
    let _ = run_tool(
        host,
        build,
        merge_tool,
        DEFAULT_MERGE_TOOL,
        merge_arguments(&manifest, &BString::from(MERGED_PROFILE)),
    );
    if !exists(host, &merged) {
        let _ = host.remove_file(&manifest);
        return Err(MERGE_FAILED.into());
    }
    let mut reports = Vec::new();
    for object in find_files(host, build, &[b".o", b".obj"])? {
        let args = vec![
            "export".into(),
            format!("-instr-profile={MERGED_PROFILE}").into(),
            "-format=lcov".into(),
            path::from_native_cmake(&object),
        ];
        if let Ok(stdout) = run_tool(host, build, data_tool, DEFAULT_DATA_TOOL, args) {
            reports.push(stdout);
        }
    }
    let _ = host.remove_file(&merged);
    let _ = host.remove_file(&manifest);
    Ok(reports)
}

/// One `SF` record of LCOV text: the source file and its `DA` line counts.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LcovFile {
    /// The source file, as the `SF` line gives it.
    pub(crate) source: BString,
    /// The one-based line numbers and their hit counts.
    pub(crate) lines: Vec<(u32, u64)>,
}

/// Reads the `SF` and `DA` records of LCOV text.
pub(crate) fn parse_lcov(text: &[u8]) -> Vec<LcovFile> {
    let mut files: Vec<LcovFile> = Vec::new();
    let mut current: Option<LcovFile> = None;
    for line in text.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line == b"end_of_record" {
            if let Some(file) = current.take() {
                files.push(file);
            }
            continue;
        }
        let Some((kind, value)) = crate::dart::split(line, b':') else {
            continue;
        };
        match kind {
            b"SF" => {
                if let Some(file) = current.take() {
                    files.push(file);
                }
                current = Some(LcovFile {
                    source: value.into(),
                    lines: Vec::new(),
                });
            }
            b"DA" => {
                let mut fields = value.split(|&byte| byte == b',');
                let number = fields.next().and_then(leading_number);
                let hits = fields.next().and_then(leading_number).unwrap_or(0);
                if let (Some(file), Some(number)) = (current.as_mut(), number)
                    && let Ok(number) = u32::try_from(number)
                    && number > 0
                {
                    file.lines.push((number, hits));
                }
            }
            _ => {}
        }
    }
    if let Some(file) = current.take() {
        files.push(file);
    }
    files
}

/// Reads the decimal number at the start of `text`, as `atoi` does.
fn leading_number(text: &[u8]) -> Option<u64> {
    let text = text.trim_ascii_start();
    let length = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    std::str::from_utf8(text.get(..length)?).ok()?.parse().ok()
}

fn merge_arguments(manifest: &Path, output: &[u8]) -> Vec<BString> {
    vec![
        "merge".into(),
        "-sparse".into(),
        format!("--input-files={}", path::from_native_cmake(manifest)).into(),
        "-o".into(),
        output.into(),
        "--failure-mode=all".into(),
    ]
}

fn raw_profiles(host: &dyn Host, dir: &Path, stem: &str) -> Vec<PathBuf> {
    let prefix = format!("{stem}_");
    let Ok(entries) = host.read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .into_iter()
        .filter(|entry| {
            entry.kind != FileKind::Dir
                && entry.name.starts_with(prefix.as_bytes())
                && entry.name.ends_with(b".profraw")
        })
        .map(|entry| dir.join(path::to_native(&entry.name)))
        .collect();
    files.sort();
    files
}

fn write_manifest(host: &dyn Host, manifest: &Path, files: &[PathBuf]) -> Result<(), String> {
    let mut text = Vec::new();
    for file in files {
        text.extend_from_slice(&path::from_native_cmake(file));
        text.push(b'\n');
    }
    crate::junit::write_file(host, manifest, &text).map_err(|error| error.to_string())
}

fn exists(host: &dyn Host, file: &Path) -> bool {
    host.metadata(file, Follow::Yes).is_ok()
}

/// Runs a coverage tool in `cwd` and returns its standard output.
fn run_tool(
    host: &dyn Host,
    cwd: &Path,
    tool: &[u8],
    default: &str,
    args: Vec<BString>,
) -> Result<Vec<u8>, String> {
    let tool = if tool.is_empty() {
        BString::from(default)
    } else {
        tool.into()
    };
    let command = if host.system().sysname == "Darwin" {
        CommandSpec {
            program: "xcrun".into(),
            args: std::iter::once(tool).chain(args).collect(),
        }
    } else {
        CommandSpec {
            program: tool,
            args,
        }
    };
    let output = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![command],
                cwd: cwd.to_path_buf(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(TOOL_TIMEOUT),
                tee: false,
                default_error_mode: false,
            },
            MAX_OUTPUT,
        )
        .map_err(|error| error.to_string())?;
    Ok(output.stdout)
}

/// Lists the files under `root` whose names end with any suffix in `suffixes`, in sorted order.
fn find_files(host: &dyn Host, root: &Path, suffixes: &[&[u8]]) -> Result<Vec<PathBuf>, String> {
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut files = Vec::new();
    let mut visited = 0;
    while let Some((dir, depth)) = pending.pop() {
        for entry in host.read_dir(&dir).map_err(|error| error.to_string())? {
            visited += 1;
            if visited > MAX_ENTRIES {
                return Err("Coverage directory entry limit exceeded.".into());
            }
            let file = dir.join(path::to_native(&entry.name));
            match entry.kind {
                FileKind::Dir
                    if depth < MAX_DEPTH
                        && !matches!(entry.name.as_slice(), b"Testing" | b".git" | b".svn") =>
                {
                    pending.push((file, depth + 1));
                }
                FileKind::File if suffixes.iter().any(|suffix| entry.name.ends_with(suffix)) => {
                    files.push(file);
                }
                _ => {}
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Writes an LLVM coverage error to standard error.
pub(crate) fn report_error(host: &dyn Host, message: &str) {
    host.write_out(Stream::Stderr, format!("{message}\n").as_bytes());
}

#[cfg(test)]
mod tests;

// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use wefti_base::{BString, path_lex::Lexical};
use wefti_ctest::TestEventInfo;
use wefti_host::{FileKind, FileTime, Follow, Host, Stream, path};
use wefti_instrument::interrupt::{guard, guard_and_flush, is_interrupted};
use wefti_ninja::{BuildOptions, run_build, run_tool};

use super::{Options, error, failure_history_exit, is_file, run_tests};

const INTERVAL: Duration = Duration::from_millis(300);
const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 65_536;
const MAX_NINJA_INPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: FileTime,
    changed: Option<FileTime>,
}

type Stamps = BTreeMap<PathBuf, Stamp>;
type Snapshot = (Stamps, bool);

struct SourceChanges {
    paths: BTreeSet<PathBuf>,
    complete: bool,
}

fn stamp(host: &dyn Host, file: &Path) -> Option<Stamp> {
    let metadata = host.metadata_fresh(file, Follow::No).ok()?;
    (metadata.kind == FileKind::File).then_some(Stamp {
        size: metadata.len,
        modified: metadata.mtime,
        changed: metadata.ctime,
    })
}

fn source_dir(host: &dyn Host, build: &Path) -> PathBuf {
    let cached = crate::cache::load(host, build)
        .ok()
        .and_then(|cache| Some(path::to_native(&cache.get(b"CMAKE_HOME_DIRECTORY")?.value)))
        .filter(|path| path.is_absolute());
    let source = cached
        .as_deref()
        .unwrap_or_else(|| build.parent().unwrap_or(build));
    host.canonicalize_fresh(source)
        .unwrap_or_else(|_| source.to_owned())
}

fn snapshot(host: &dyn Host, source: &Path, build: &Path) -> Snapshot {
    let mut files = Stamps::new();
    let mut pending = vec![(source.to_path_buf(), 0)];
    let mut remaining = MAX_ENTRIES;
    let mut incomplete = false;
    while let Some((directory, depth)) = pending.pop() {
        if is_interrupted() || remaining == 0 {
            return (files, true);
        }
        let Some(directory) = source_subdir(host, source, &directory) else {
            incomplete = true;
            continue;
        };
        let Ok((mut entries, truncated)) = host.read_dir_bounded(&directory, remaining) else {
            incomplete = true;
            continue;
        };
        if source_subdir(host, source, &directory).as_ref() != Some(&directory) {
            incomplete = true;
            continue;
        }
        remaining = remaining.saturating_sub(entries.len());
        incomplete |= truncated;
        entries.sort_unstable_by(|a, b| b.name.cmp(&a.name));
        for entry in entries {
            let name = entry.name.as_slice();
            if name.starts_with(b"._") {
                continue;
            }
            let file = directory.join(path::to_native(name));
            match entry.kind {
                FileKind::Dir
                    if file != build
                        && !matches!(name, b"build" | b".git" | b"CMakeFiles")
                        && (directory != build || name != b"Testing") =>
                {
                    if depth < MAX_DEPTH {
                        pending.push((file, depth + 1));
                    } else {
                        incomplete = true;
                    }
                }
                FileKind::File if directory != build || !generated_file(name) => {
                    if let Some(stamp) = stamp(host, &file) {
                        files.insert(file, stamp);
                    }
                }
                _ => {}
            }
        }
    }
    (files, incomplete)
}

fn generated_file(name: &[u8]) -> bool {
    matches!(
        name,
        b"CMakeCache.txt" | b"CTestTestfile.cmake" | b"cmake_install.cmake" | b"Makefile"
    ) || name.starts_with(b".ninja_")
        || name.starts_with(b".wefti-ninja.lock")
        || name.ends_with(b".ninja")
}

fn source_subdir(host: &dyn Host, source: &Path, path: &Path) -> Option<PathBuf> {
    let canonical = host.canonicalize_fresh(path).ok()?;
    (canonical.starts_with(source)
        && host
            .metadata_fresh(path, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::Dir))
    .then_some(canonical)
}

fn poll_change(
    host: &dyn Host,
    source: &Path,
    build: &Path,
    baseline: &mut Snapshot,
) -> Option<SourceChanges> {
    let current = snapshot(host, source, build);
    if is_interrupted() || baseline.0 == current.0 {
        return None;
    }
    // Record the source state before the build can change it.
    let previous = std::mem::replace(baseline, current);
    Some(SourceChanges {
        complete: !previous.1 && !baseline.1,
        paths: previous
            .0
            .keys()
            .chain(baseline.0.keys())
            .filter(|file| previous.0.get(*file) != baseline.0.get(*file))
            .cloned()
            .collect(),
    })
}

fn wait_for_change(
    host: &dyn Host,
    source: &Path,
    build: &Path,
    baseline: &mut Snapshot,
) -> Option<SourceChanges> {
    while !is_interrupted() {
        host.sleep(INTERVAL);
        if !is_interrupted()
            && let Some(changes) = poll_change(host, source, build, baseline)
        {
            return Some(changes);
        }
    }
    None
}

fn command_paths<'a>(
    host: &'a dyn Host,
    test: &'a TestEventInfo,
) -> impl Iterator<Item = PathBuf> + 'a {
    test.command.iter().filter_map(move |arg| {
        if arg.is_empty() || arg.starts_with(b"-") {
            return None;
        }
        let file = test.working_directory.join(path::to_native(arg));
        let resolved = host
            .canonicalize_fresh(&file)
            .ok()
            .or_else(|| {
                let parent = host.canonicalize_fresh(file.parent()?).ok()?;
                Some(parent.join(file.file_name()?))
            })
            .unwrap_or(file);
        let spelling = path::from_native_cmake(&resolved);
        Some(path::to_native(&Lexical::new(&spelling).normalize()))
    })
}

fn target_stamps(host: &dyn Host, build: &Path, tests: &[TestEventInfo]) -> Stamps {
    tests
        .iter()
        .flat_map(|test| command_paths(host, test))
        .filter(|file| file.starts_with(build))
        .filter_map(|file| Some((file.clone(), stamp(host, &file)?)))
        .collect()
}

fn affected_filter(
    host: &dyn Host,
    build: &Path,
    manifest: &Path,
    changes: &SourceChanges,
    tests: &[TestEventInfo],
    before: &Stamps,
    after: &Stamps,
) -> Option<BString> {
    // Other files can be runtime inputs, even when Ninja lists them.
    if !changes.complete || !changes.paths.iter().all(|file| is_compiled_source(file)) {
        return None;
    }
    let mut rebuilt = BTreeSet::new();
    let mut unchanged = BTreeSet::new();
    let mut affected = BTreeSet::new();
    for test in tests {
        let mut known_target = false;
        let mut rebuilt_target = false;
        for file in command_paths(host, test) {
            if changes.paths.contains(&file) {
                return None;
            }
            let old = before.get(&file);
            let new = after.get(&file);
            known_target |= old.is_some() || new.is_some();
            if old != new {
                rebuilt_target = true;
                rebuilt.insert(file);
            } else if old.is_some() {
                unchanged.insert(file);
            }
        }
        if !known_target {
            return None;
        }
        if rebuilt_target {
            affected.insert(&test.name);
        }
    }
    if affected.is_empty() || affected.len() == tests.len() {
        return None;
    }
    let inputs = ninja_inputs(host, build, manifest, &rebuilt)?;
    if !changes.paths.is_subset(&inputs)
        || (!unchanged.is_empty()
            && !changes
                .paths
                .is_disjoint(&ninja_inputs(host, build, manifest, &unchanged)?))
    {
        return None;
    }
    let mut regex = b"^(".to_vec();
    for (index, name) in affected.into_iter().enumerate() {
        if index > 0 {
            regex.push(b'|');
        }
        if name.is_empty() || name.contains(&0) {
            return None;
        }
        for &byte in name.as_slice() {
            if b".^$|()[]*+?\\".contains(&byte) {
                regex.push(b'\\');
            }
            regex.push(byte);
        }
        // A very large alternation can exceed CTest's regular expression limits.
        if regex.len() > 4096 {
            return None;
        }
    }
    regex.extend_from_slice(b")$");
    Some(regex.into())
}

fn is_compiled_source(file: &Path) -> bool {
    matches!(
        file.extension().and_then(|ext| ext.to_str()),
        Some("c" | "cc" | "cpp" | "cxx" | "C" | "m" | "mm" | "rs" | "s" | "S")
    )
}

fn ninja_manifest(host: &dyn Host, dir: &Path, config: Option<&BString>) -> Option<PathBuf> {
    if !is_file(host, &dir.join("build.ninja")) {
        return None;
    }
    let configured = config
        .filter(|name| !name.iter().any(|byte| b"/\\:\0".contains(byte)))
        .map(|name| path::to_native(&[b"build-", name.as_slice(), b".ninja"].concat()))
        .filter(|file| is_file(host, &dir.join(file)));
    Some(configured.unwrap_or_else(|| PathBuf::from("build.ninja")))
}

fn ninja_inputs(
    host: &dyn Host,
    build: &Path,
    manifest: &Path,
    targets: &BTreeSet<PathBuf>,
) -> Option<BTreeSet<PathBuf>> {
    let mut args = vec!["-0".to_owned(), "-E".to_owned()];
    for target in targets {
        let relative = target.strip_prefix(build).ok()?;
        let name = path::from_native_cmake(relative);
        args.push(std::str::from_utf8(&name).ok()?.to_owned());
    }
    let capture = NinjaInputCapture {
        base: host,
        output: Mutex::new(Some(Vec::new())),
    };
    if run_tool(build, Some(manifest), "inputs", &args, &capture).ok()? != 0 {
        return None;
    }
    let output = capture
        .output
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Some(
        output?
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .filter_map(|input| {
                host.canonicalize_fresh(&build.join(path::to_native(input)))
                    .ok()
            })
            .collect(),
    )
}

struct NinjaInputCapture<'a> {
    base: &'a dyn Host,
    output: Mutex<Option<Vec<u8>>>,
}

impl Host for NinjaInputCapture<'_> {
    wefti_host::forward_host!(base, fs, env, process);
    wefti_host::forward_host!(@method base, read_stdin(limit: u64) -> wefti_host::HostResult<Vec<u8>>);
    wefti_host::forward_host!(@method base, is_terminal(stream: Stream) -> bool);
    wefti_host::forward_host!(@method base, now() -> FileTime);
    wefti_host::forward_host!(@method base, monotonic() -> Duration);
    wefti_host::forward_host!(@method base, sleep(duration: Duration));
    wefti_host::forward_host!(@method base, time_zone() -> wefti_host::TimeZone);
    wefti_host::forward_host!(@method base, current_exe() -> wefti_host::HostResult<PathBuf>);
    wefti_host::forward_host!(@method base, initial_cwd() -> PathBuf);
    wefti_host::forward_host!(@method base, system() -> wefti_host::SystemInfo);

    fn write_out(&self, _stream: Stream, bytes: &[u8]) {
        let mut current = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(output) = current.as_mut() {
            if bytes.len() <= MAX_NINJA_INPUT_BYTES.saturating_sub(output.len()) {
                output.extend_from_slice(bytes);
            } else {
                *current = None;
            }
        }
    }
}

fn rebuild(argv0: Option<&BString>, options: &Options, dir: &Path, host: &dyn Host) -> i32 {
    if let Some(manifest) = ninja_manifest(host, dir, options.config.as_ref()) {
        match run_build(
            &BuildOptions {
                dir: dir.to_path_buf(),
                manifest: Some(manifest),
                jobs: options.jobs,
                cancel: Some(Arc::new(is_interrupted)),
                ..BuildOptions::default()
            },
            host,
        ) {
            Ok(result) if result.interrupted => 130,
            Ok(result) => i32::from(result.failed != 0),
            Err(message) => {
                error(host, message);
                1
            }
        }
    } else {
        let mut args = vec![path::from_native(dir)];
        if let Some(config) = &options.config {
            args.extend(["--config".into(), config.clone()]);
        }
        match options.jobs {
            Some(0) => args.push("--parallel".into()),
            Some(jobs) => args.push(format!("--parallel={jobs}").into()),
            None => {}
        }
        let argv: Vec<_> = [
            argv0.cloned().unwrap_or_else(|| "wefti".into()),
            "--build".into(),
        ]
        .into_iter()
        .chain(args.iter().cloned())
        .collect();
        crate::build::run(&argv, &args, crate::persona::Persona::Native, host)
    }
}

pub(super) fn run(
    argv0: Option<&BString>,
    options: &Options,
    dir: &Path,
    host: &Arc<dyn Host>,
) -> i32 {
    let dir = host
        .canonicalize_fresh(dir)
        .unwrap_or_else(|_| dir.to_owned());
    let source = source_dir(host.as_ref(), &dir);
    let mut baseline = snapshot(host.as_ref(), &source, &dir);
    host.write_out(
        Stream::Stdout,
        format!("Watching {}. Press Ctrl-C to stop.\n", source.display()).as_bytes(),
    );
    if baseline.1 {
        error(host.as_ref(), "The source tree exceeds the watch limit.");
    }
    let (code, mut tests) = run_tests(options, &dir, host, None);
    if code == 130 {
        return code;
    }
    while !is_interrupted() {
        let change = guard(true, || {
            wait_for_change(host.as_ref(), &source, &dir, &mut baseline)
        });
        let Some(changes) = change.value else {
            break;
        };
        if change.signal.is_some() || is_interrupted() {
            break;
        }
        let before = tests
            .as_deref()
            .map(|tests| target_stamps(host.as_ref(), &dir, tests));
        let definitions = stamp(host.as_ref(), &dir.join("CTestTestfile.cmake"));
        host.write_out(Stream::Stdout, b"Source files changed. Rebuilding.\n");
        let built = guard_and_flush(
            true,
            |_| {},
            || {
                if is_interrupted() {
                    130
                } else {
                    rebuild(argv0, options, &dir, host.as_ref())
                }
            },
        );
        if built.signal.is_some() || is_interrupted() || built.value == 130 {
            break;
        }
        if built.value != 0 {
            error(
                host.as_ref(),
                format!("Build failed with exit code {}.", built.value),
            );
            tests = None;
            continue;
        }
        let include = if !options.failed
            && definitions == stamp(host.as_ref(), &dir.join("CTestTestfile.cmake"))
        {
            tests.as_deref().zip(before).and_then(|(tests, before)| {
                let manifest = ninja_manifest(host.as_ref(), &dir, options.config.as_ref())?;
                let after = target_stamps(host.as_ref(), &dir, tests);
                affected_filter(
                    host.as_ref(),
                    &dir,
                    &manifest,
                    &changes,
                    tests,
                    &before,
                    &after,
                )
            })
        } else {
            None
        };
        if is_interrupted() {
            break;
        }
        if let Some(code) = failure_history_exit(options, &dir, host.as_ref()) {
            return code;
        }
        let (code, discovered) = run_tests(options, &dir, host, include.as_ref());
        if code == 130 {
            break;
        }
        if include.is_none() {
            tests = discovered;
        } else if discovered.is_none() {
            tests = None;
        }
    }
    130
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wefti_host::{HostResult, ProcessResult, PureHost, RunOutput, WriteMode};

    use super::*;

    fn test(index: usize, name: &str, cwd: &str, command: &[&str]) -> TestEventInfo {
        TestEventInfo {
            index,
            total: 2,
            name: name.into(),
            labels: Vec::new(),
            command: command.iter().copied().map(BString::from).collect(),
            working_directory: cwd.into(),
        }
    }

    fn fixture() -> HostResult<(PureHost, [TestEventInfo; 2])> {
        let host = PureHost::default();
        let source = Path::new("/work");
        for file in [
            "src/test.cc",
            "src/other.cc",
            "fixture.json",
            "out/sub/alpha",
            "out/beta",
            "build/skip.cc",
            ".git/skip",
            "CMakeFiles/skip.c",
        ] {
            host.seed_file(&source.join(file), b"first")?;
        }
        host.symlink(&source.join("src"), &source.join("linked"))?;
        host.symlink(source, &source.join("workspace"))?;
        host.seed_file(
            &source.join("out/CMakeCache.txt"),
            b"CMAKE_HOME_DIRECTORY:INTERNAL=/work\n",
        )?;
        host.seed_file(
            &source.join("out/build.ninja"),
            b"rule cc\n  command = cc\nbuild ordering: phony\nbuild sub/alpha: cc ../src/test.cc || ordering ../fixture.json\nbuild beta: cc ../src/other.cc || ordering\n",
        )?;
        Ok((
            host,
            [
                test(
                    1,
                    "alpha[1]+",
                    "/work/workspace/out/sub",
                    &["wrapper", "./alpha"],
                ),
                test(2, "beta", "/work/out", &["beta"]),
            ],
        ))
    }

    #[test]
    fn detects_source_changes_and_resolves_test_arguments_from_their_working_directory()
    -> Result<(), Box<dyn Error>> {
        let (host, tests) = fixture()?;
        let source = Path::new("/work");
        let build = source.join("out");
        assert_eq!(source_dir(&host, &build), source);
        let mut baseline = snapshot(&host, source, &build);
        assert!(!baseline.1);
        assert_eq!(
            baseline.0.keys().cloned().collect::<Vec<_>>(),
            [
                source.join("fixture.json"),
                source.join("src/other.cc"),
                source.join("src/test.cc")
            ]
        );

        let before = target_stamps(&host, &build, &tests);
        host.write(
            &source.join("build/skip.cc"),
            b"ignored change",
            WriteMode::Truncate,
        )?;
        assert!(poll_change(&host, source, &build, &mut baseline).is_none());
        host.write(
            &source.join("src/test.cc"),
            b"source change",
            WriteMode::Truncate,
        )?;
        let changes =
            poll_change(&host, source, &build, &mut baseline).ok_or("expected source change")?;
        host.write(
            &build.join("sub/alpha"),
            b"rebuilt binary",
            WriteMode::Truncate,
        )?;
        let after = target_stamps(&host, &build, &tests);
        assert_eq!(
            affected_filter(
                &host,
                &build,
                Path::new("build.ninja"),
                &changes,
                &tests,
                &before,
                &after
            ),
            Some(r"^(alpha\[1\]\+)$".into())
        );
        Ok(())
    }

    #[test]
    fn fixture_edit_requires_the_full_suite_even_when_a_binary_rebuilds()
    -> Result<(), Box<dyn Error>> {
        let (host, tests) = fixture()?;
        let source = Path::new("/work");
        let build = source.join("out");
        let mut baseline = snapshot(&host, source, &build);
        let before = target_stamps(&host, &build, &tests);
        host.write(
            &source.join("src/test.cc"),
            b"source change",
            WriteMode::Truncate,
        )?;
        host.write(
            &source.join("fixture.json"),
            b"fixture change",
            WriteMode::Truncate,
        )?;
        let changes =
            poll_change(&host, source, &build, &mut baseline).ok_or("expected source change")?;
        host.write(
            &build.join("sub/alpha"),
            b"rebuilt binary",
            WriteMode::Truncate,
        )?;
        let after = target_stamps(&host, &build, &tests);
        assert_eq!(
            affected_filter(
                &host,
                &build,
                Path::new("build.ninja"),
                &changes,
                &tests,
                &before,
                &after
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn edit_during_a_failed_build_triggers_the_next_rebuild() -> HostResult<()> {
        let host = PureHost::default();
        let source = Path::new("/work");
        let input = source.join("main.cc");
        host.seed_file(&input, b"initial")?;
        host.seed_file(
            &source.join("build.ninja"),
            b"rule cc\n  command = mock-cc\nbuild app: cc main.cc\n",
        )?;
        let calls = Arc::new(AtomicUsize::new(0));
        let build_calls = calls.clone();
        let fix = input.clone();
        host.set_command_handler(move |host, _, _| {
            let first = build_calls.fetch_add(1, Ordering::Relaxed) == 0;
            if first {
                host.write(&fix, b"saved during build", WriteMode::Truncate)?;
            }
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(i32::from(first))],
                ..RunOutput::default()
            })
        })?;
        let mut baseline = snapshot(&host, source, source);
        host.write(&input, b"edit before build", WriteMode::Truncate)?;
        assert!(poll_change(&host, source, source, &mut baseline).is_some());
        let options = Options {
            jobs: Some(1),
            ..Options::default()
        };
        assert_eq!(rebuild(None, &options, source, &host), 1);
        let changes = poll_change(&host, source, source, &mut baseline);
        assert_eq!(
            changes.map(|changes| changes.paths),
            Some(BTreeSet::from([input]))
        );
        assert_eq!(rebuild(None, &options, source, &host), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(poll_change(&host, source, source, &mut baseline).is_none());
        Ok(())
    }

    #[test]
    fn automatic_parallelism_reaches_the_non_ninja_build_tool() -> HostResult<()> {
        let host = PureHost::default();
        let build = Path::new("/work");
        host.seed_file(
            &build.join("CMakeCache.txt"),
            b"CMAKE_GENERATOR:INTERNAL=Unix Makefiles\nCMAKE_MAKE_PROGRAM:FILEPATH=/tools/make\n",
        )?;
        let invoked = Arc::new(AtomicUsize::new(0));
        let calls = invoked.clone();
        host.set_command_handler(move |_, request, _| {
            assert!(
                request.pipeline.first().is_some_and(|command| {
                    command.program == "/tools/make"
                        && command.args.iter().any(|arg| arg == "-j")
                        && command.args.iter().all(|arg| arg != "-j0")
                }),
                "{request:?}"
            );
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..RunOutput::default()
            })
        })?;
        let options = Options {
            jobs: Some(0),
            ..Options::default()
        };
        assert_eq!(rebuild(None, &options, build, &host), 0);
        assert_eq!(invoked.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn a_directory_replaced_by_a_symlink_is_rejected() -> HostResult<()> {
        let host = PureHost::default();
        let root = Path::new("/work");
        let directory = root.join("pending");
        let outside = Path::new("/outside");
        host.create_dir_all(outside)?;
        host.create_dir_all(&directory)?;
        assert_eq!(
            source_subdir(&host, root, &directory),
            Some(directory.clone())
        );
        host.remove_dir(&directory)?;
        host.symlink(outside, &directory)?;
        assert!(source_subdir(&host, root, &directory).is_none());
        Ok(())
    }
}

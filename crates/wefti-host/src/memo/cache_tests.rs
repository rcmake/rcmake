//! Tests of eviction, scoped and process invalidation, and canonical prefixes
//! against the native filesystem.

use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

use wefti_base::BString;

use super::store::{MAX_CACHE_BYTES, MAX_CACHE_ENTRIES};
use super::*;
use crate::{CommandSpec, Input, NativeHost, Output, ProcessResult, PureHost, ReadRange};

/// A native host that records the queries that reach it.
struct CountingHost {
    base: NativeHost,
    calls: Mutex<Vec<(&'static str, PathBuf)>>,
    /// Seconds to add to the clock, so that new fixtures count as settled.
    ahead: i64,
}

impl CountingHost {
    fn record(&self, query: &'static str, path: &Path) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push((query, path.to_path_buf()));
        }
    }

    /// Remove and return the recorded queries.
    fn take(&self) -> Vec<(&'static str, PathBuf)> {
        self.calls
            .lock()
            .map(|mut calls| std::mem::take(&mut *calls))
            .unwrap_or_default()
    }

    fn count(calls: &[(&str, PathBuf)], query: &str) -> usize {
        calls.iter().filter(|(name, _)| *name == query).count()
    }
}

impl Host for CountingHost {
    fn metadata(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.record(
            match follow {
                Follow::Yes => "stat",
                Follow::No => "lstat",
            },
            p,
        );
        self.base.metadata(p, follow)
    }

    fn metadata_fresh(&self, p: &Path, follow: Follow) -> HostResult<Metadata> {
        self.record("fresh", p);
        self.base.metadata(p, follow)
    }

    fn read_dir(&self, p: &Path) -> HostResult<Vec<DirEntry>> {
        self.record("list", p);
        self.base.read_dir(p)
    }

    fn read_dir_bounded(&self, p: &Path, limit: usize) -> HostResult<(Vec<DirEntry>, bool)> {
        self.record("list", p);
        self.base.read_dir_bounded(p, limit)
    }

    fn canonicalize(&self, p: &Path) -> HostResult<PathBuf> {
        self.record("realpath", p);
        self.base.canonicalize(p)
    }

    fn directory_times_track_names(&self) -> bool {
        true
    }

    fn now(&self) -> FileTime {
        let now = self.base.now();
        FileTime {
            secs: now.secs + self.ahead,
            ..now
        }
    }

    crate::forward_host!(base, env, process);
    crate::forward_host!(
        base,
        read,
        read_with_origin,
        read_chunks,
        read_link,
        open_read,
        scratch_file,
        scratch_file_in,
    );
    crate::forward_host!(@method base, read_regular(p: &Path, limit: u64) -> HostResult<Vec<u8>>);
    crate::forward_host!(@method base, write(p: &Path, data: &[u8], mode: WriteMode) -> HostResult<()>);
    crate::forward_host!(@method base, create_dir_all(p: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, remove_file(p: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, remove_dir(p: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, remove_dir_all(p: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, rename(from: &Path, to: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, rename_noreplace(from: &Path, to: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, lock_file(path: &Path, timeout: Option<Duration>) -> HostResult<Box<dyn FileLockGuard>>);
    crate::forward_host!(@method base, copy_file(from: &Path, to: &Path, opts: CopyOptions) -> HostResult<()>);
    crate::forward_host!(@method base, symlink(target: &Path, link: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, hard_link(src: &Path, dst: &Path) -> HostResult<()>);
    crate::forward_host!(@method base, set_permissions(p: &Path, mode: u32) -> HostResult<()>);
    crate::forward_host!(@method base, set_times(p: &Path, atime: Option<FileTime>, mtime: Option<FileTime>) -> HostResult<()>);
    crate::forward_host!(@method base, set_symlink_times(p: &Path, atime: Option<FileTime>, mtime: Option<FileTime>) -> HostResult<()>);
    crate::forward_host!(@method base, write_from(p: &Path, mode: WriteMode, input: &mut dyn std::io::Read, len: u64) -> HostResult<()>);
    crate::forward_host!(@method base, write_out(stream: Stream, bytes: &[u8]));
    crate::forward_host!(@method base, read_stdin(limit: u64) -> HostResult<Vec<u8>>);
    crate::forward_host!(@method base, is_terminal(stream: Stream) -> bool);
    crate::forward_host!(@method base, monotonic() -> Duration);
    crate::forward_host!(@method base, sleep(duration: Duration));
    crate::forward_host!(@method base, time_zone() -> crate::TimeZone);
    crate::forward_host!(@method base, current_exe() -> HostResult<PathBuf>);
    crate::forward_host!(@method base, initial_cwd() -> PathBuf);
    crate::forward_host!(@method base, system() -> crate::SystemInfo);
    crate::forward_host!(@method base, effective_uid() -> Option<u32>);
}

struct Fixture {
    _temp: tempfile::TempDir,
    host: Arc<CountingHost>,
    memo: MemoHost<CountingHost>,
    root: PathBuf,
}

impl Fixture {
    /// Make an empty tree. `ahead` moves the clock of the host forward.
    fn new(ahead: i64) -> HostResult<Self> {
        let temp = tempfile::tempdir().map_err(|error| HostError::from_io(error, None))?;
        let base = NativeHost::new()?;
        let root = base.canonicalize(temp.path())?;
        let host = Arc::new(CountingHost {
            base,
            calls: Mutex::default(),
            ahead,
        });
        Ok(Self {
            _temp: temp,
            memo: MemoHost::from_shared(Arc::clone(&host)),
            host,
            root,
        })
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    /// Create a file below the root without the memo.
    fn seed(&self, relative: &str, data: &[u8]) -> HostResult<()> {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            self.host.base.create_dir_all(parent)?;
        }
        self.host.base.write(&path, data, WriteMode::Truncate)
    }

    fn request(&self, script: &str) -> RunRequest {
        RunRequest {
            pipeline: vec![CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            }],
            cwd: self.root.clone(),
            env: Vec::new(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(30)),
            tee: false,
            default_error_mode: false,
        }
    }

    /// Change the tree with a real child process that the memo runs.
    fn run(&self, script: &str) -> HostResult<()> {
        let output = self.memo.run(&self.request(script), &mut |_, _| {})?;
        assert_exit(&output, script);
        Ok(())
    }

    fn run_confined(&self, scope: &Path, script: &str) -> HostResult<()> {
        let output =
            self.memo
                .run_confined(&self.request(script), WriteScope(&[scope]), &mut |_, _| {})?;
        assert_exit(&output, script);
        Ok(())
    }

    /// Compare every memo answer for the paths with a fresh base answer.
    fn assert_matches(&self, paths: &[&str]) {
        for relative in paths {
            let path = self.path(relative);
            self.assert_path_matches(&path);
        }
    }

    fn assert_path_matches(&self, path: &Path) {
        // Reads can change the access time, so compare everything else.
        let stat = |result: HostResult<Metadata>| {
            result.map(|metadata| Metadata {
                atime: FileTime::default(),
                ..metadata
            })
        };
        let base = &self.host.base;
        for follow in [Follow::Yes, Follow::No] {
            assert_eq!(
                stat(self.memo.metadata(path, follow)),
                stat(base.metadata(path, follow)),
                "{} {follow:?}",
                path.display()
            );
        }
        let listing = |result: HostResult<Vec<DirEntry>>| {
            result
                .map(|entries| {
                    let mut names: Vec<(BString, FileKind)> =
                        entries.into_iter().map(|e| (e.name, e.kind)).collect();
                    names.sort_by(|left, right| left.0.cmp(&right.0));
                    names
                })
                .map_err(|error| error.kind)
        };
        assert_eq!(
            listing(self.memo.read_dir(path)),
            listing(base.read_dir(path)),
            "{}",
            path.display()
        );
        let real = |result: HostResult<PathBuf>| {
            result
                .map(|path| path.into_os_string())
                .map_err(|error| error.kind)
        };
        assert_eq!(
            real(self.memo.canonicalize(path)),
            real(base.canonicalize(path)),
            "{}",
            path.display()
        );
    }
}

fn assert_exit(output: &RunOutput, script: &str) {
    assert_eq!(
        output.results.last(),
        Some(&ProcessResult::Exited(0)),
        "{script}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Query every kind of answer, so that the cache holds them.
fn warm(memo: &impl Host, paths: &[PathBuf]) {
    for path in paths {
        let _ = memo.metadata(path, Follow::Yes);
        let _ = memo.metadata(path, Follow::No);
        let _ = memo.read_dir(path);
        let _ = memo.canonicalize(path);
    }
}

#[test]
fn eviction_keeps_recently_read_answers_within_both_limits() -> HostResult<()> {
    let base = PureHost::default();
    let hot = Path::new("/work/hot");
    let cold = Path::new("/work/cold");
    base.seed_file(hot, b"hot")?;
    base.seed_file(cold, b"cold")?;
    let memo = MemoHost::new(base);
    memo.metadata(hot, Follow::No)?;
    memo.metadata(cold, Follow::No)?;
    for n in 0..MAX_CACHE_ENTRIES * 2 {
        // Names that are not ASCII get no directory listing.
        let missing = PathBuf::from(format!("/work/é{n}"));
        assert!(memo.metadata(&missing, Follow::No).is_err());
        if n % 1000 == 0 {
            memo.metadata(hot, Follow::No)?;
        }
    }
    let (entries, bytes) = memo.read_cache().store.recount();
    assert!(entries <= MAX_CACHE_ENTRIES);
    assert!(bytes <= MAX_CACHE_BYTES);
    // The limit evicts old values one at a time instead of all of them.
    assert!(bytes > MAX_CACHE_BYTES / 2);
    let before = memo.stats();
    memo.metadata(hot, Follow::No)?;
    assert_eq!(memo.stats().hits, before.hits + 1);
    memo.metadata(cold, Follow::No)?;
    assert_eq!(memo.stats().misses, before.misses + 1);
    Ok(())
}

#[test]
fn a_confined_process_ends_only_the_answers_that_its_scope_reaches() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("src/a.c", b"int a;")?;
    tree.seed("src/sub/b.h", b"b")?;
    tree.seed("build/scratch/old", b"old")?;
    // Names outside the scope that reach objects inside it.
    tree.host
        .base
        .symlink(&tree.path("build/scratch/old"), &tree.path("src/into"))?;
    tree.host
        .base
        .symlink(&tree.path("build/scratch"), &tree.path("alias"))?;
    tree.host
        .base
        .hard_link(&tree.path("build/scratch/old"), &tree.path("src/hard"))?;
    let outside = ["src", "src/a.c", "src/sub", "src/sub/b.h", "src/missing"];
    let reaching = [
        "src/into",
        "src/hard",
        "alias",
        "alias/old",
        "alias/new",
        "build/scratch",
        "build/scratch/old",
        "build/scratch/new",
    ];
    let paths: Vec<PathBuf> = outside
        .iter()
        .chain(&reaching)
        .map(|name| tree.path(name))
        .collect();
    warm(&tree.memo, &paths);
    warm(&tree.memo, &paths);
    tree.host.take();

    tree.run_confined(
        &tree.path("build/scratch"),
        "printf longer >> build/scratch/old && : > build/scratch/new",
    )?;
    tree.host.take();
    warm(&tree.memo, &paths[..outside.len()]);
    // No query for the source tree reaches the base again, except the listing of
    // a regular file, whose error is never cached.
    let calls = tree.host.take();
    assert!(
        calls.iter().all(|(query, path)| {
            !path.starts_with(tree.path("src")) || *query == "list" && path.is_file()
        }),
        "{calls:?}"
    );
    tree.assert_matches(&reaching);
    tree.assert_matches(&outside);
    tree.memo.read_cache().store.recount();
    Ok(())
}

#[test]
fn an_empty_write_scope_ends_every_metadata_answer() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("src/a", b"a")?;
    let path = tree.path("src/a");
    tree.memo.metadata(&path, Follow::Yes)?;
    tree.memo.run_confined(
        &tree.request("printf longer >> src/a"),
        WriteScope(&[]),
        &mut |_, _| {},
    )?;
    assert_eq!(tree.memo.metadata(&path, Follow::Yes)?.len, 7);
    Ok(())
}

#[test]
fn every_change_of_a_process_is_visible_after_it() -> HostResult<()> {
    // The clock is ahead, so every fixture directory can get a trusted stamp.
    let tree = Fixture::new(3600)?;
    for (name, data) in [
        ("content/grow", &b"a"[..]),
        ("content/same_size", b"aaaa"),
        ("create/old", b"o"),
        ("delete/gone", b"g"),
        ("rename/from", b"f"),
        ("mode/file", b"m"),
        ("retarget/one/file", b"1"),
        ("retarget/two/file", b"22"),
        ("replace/dir/file", b"r"),
        ("kind/entry", b"e"),
        ("ancestor/mid/leaf/file", b"l"),
    ] {
        tree.seed(name, data)?;
    }
    tree.host
        .base
        .symlink(Path::new("one"), &tree.path("retarget/link"))?;
    tree.host
        .base
        .symlink(Path::new("target"), &tree.path("create/dangling"))?;
    let names = [
        "content",
        "content/grow",
        "content/same_size",
        "create",
        "create/old",
        "create/new",
        "create/dangling",
        "delete",
        "delete/gone",
        "rename",
        "rename/from",
        "rename/to",
        "mode/file",
        "retarget/link",
        "retarget/link/file",
        "retarget/link/missing",
        "replace/dir",
        "replace/dir/file",
        "replace/dir/other",
        "kind",
        "kind/entry",
        "ancestor/mid/leaf",
        "ancestor/mid/leaf/file",
        "ancestor/mid/leaf/none",
    ];
    let paths: Vec<PathBuf> = names.iter().map(|name| tree.path(name)).collect();
    warm(&tree.memo, &paths);
    warm(&tree.memo, &paths);
    tree.run(concat!(
        "printf more >> content/grow && printf bbbb > content/same_size && ",
        ": > create/new && : > create/target && rm delete/gone && ",
        "mv rename/from rename/to && chmod 600 mode/file && ",
        "rm retarget/link && ln -s two retarget/link && : > retarget/two/missing && ",
        "mv replace/dir replace/was && mkdir replace/dir && : > replace/dir/other && ",
        "rm kind/entry && mkdir kind/entry && ",
        "mv ancestor/mid ancestor/was && mkdir -p ancestor/mid/leaf && ",
        ": > ancestor/mid/leaf/none",
    ))?;
    tree.assert_matches(&names);
    // A second process changes the same objects again.
    tree.run(": > content/more && rm create/new && : > delete/gone")?;
    tree.assert_matches(&names);
    tree.assert_matches(&["content/more"]);
    tree.memo.read_cache().store.recount();
    Ok(())
}

#[test]
fn an_unchanged_directory_answers_by_name_after_one_check() -> HostResult<()> {
    let tree = Fixture::new(3600)?;
    tree.seed("src/a", b"a")?;
    tree.seed("probe/present", b"p")?;
    let src = tree.path("src");
    let probe = tree.path("probe");
    tree.memo.read_dir(&src)?;
    for name in ["x", "y"] {
        assert!(tree.memo.metadata(&probe.join(name), Follow::Yes).is_err());
    }
    tree.run(":")?;
    tree.host.take();
    assert_eq!(tree.memo.read_dir(&src)?.len(), 1);
    for name in ["x", "y"] {
        assert!(tree.memo.metadata(&probe.join(name), Follow::Yes).is_err());
    }
    assert_eq!(
        tree.host.take(),
        [("fresh", src.clone()), ("fresh", probe.clone())]
    );
    // A positive answer always needs its own query again.
    tree.memo.metadata(&src.join("a"), Follow::Yes)?;
    assert_eq!(CountingHost::count(&tree.host.take(), "lstat"), 1);
    Ok(())
}

#[test]
fn a_directory_that_changed_just_before_its_query_is_read_again() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("src/a", b"a")?;
    let src = tree.path("src");
    tree.memo.read_dir(&src)?;
    tree.run(":")?;
    tree.host.take();
    tree.memo.read_dir(&src)?;
    // Its times are too new to prove that nothing changed in the same time step.
    assert_eq!(CountingHost::count(&tree.host.take(), "list"), 1);
    Ok(())
}

#[test]
fn canonical_queries_resolve_each_prefix_once() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    for name in ["e", "f", "g", "h"] {
        tree.seed(&format!("a/b/c/d/{name}"), b"x")?;
    }
    let dir = tree.path("a/b/c/d");
    tree.host.take();
    assert_eq!(tree.memo.canonicalize(&dir.join("e"))?, dir.join("e"));
    assert_eq!(tree.host.take(), [("realpath", dir.join("e"))]);
    // The ancestors of a canonical path are canonical.
    assert_eq!(tree.memo.canonicalize(&dir)?, dir);
    assert_eq!(tree.memo.canonicalize(&tree.path("a/b"))?, tree.path("a/b"));
    assert!(tree.host.take().is_empty());
    // A second name lists the directory once, and later names need no query.
    for name in ["f", "g", "h"] {
        assert_eq!(tree.memo.canonicalize(&dir.join(name))?, dir.join(name));
    }
    assert_eq!(tree.host.take(), [("list", dir.clone())]);
    Ok(())
}

#[test]
fn canonical_prefixes_follow_link_changes() -> HostResult<()> {
    let tree = Fixture::new(3600)?;
    tree.seed("a/one/e", b"1")?;
    tree.seed("a/one/f", b"1")?;
    tree.seed("a/two/e", b"2")?;
    tree.seed("a/two/f", b"2")?;
    tree.host
        .base
        .symlink(Path::new("one"), &tree.path("a/d"))?;
    let names = ["a/d", "a/d/e", "a/d/f", "a/one/e", "a/one/f"];
    let paths: Vec<PathBuf> = names.iter().map(|name| tree.path(name)).collect();
    warm(&tree.memo, &paths);
    tree.assert_matches(&names);
    assert_eq!(
        tree.memo.canonicalize(&tree.path("a/d/f"))?,
        tree.path("a/one/f")
    );
    // A change through the memo.
    tree.memo.remove_file(&tree.path("a/d"))?;
    tree.memo.symlink(Path::new("two"), &tree.path("a/d"))?;
    assert_eq!(
        tree.memo.canonicalize(&tree.path("a/d/f"))?,
        tree.path("a/two/f")
    );
    tree.assert_matches(&names);
    // A change that a process makes.
    tree.run("rm a/d && ln -s one a/d && mv a/one/e a/one/E")?;
    assert_eq!(
        tree.memo.canonicalize(&tree.path("a/d/f"))?,
        tree.path("a/one/f")
    );
    tree.assert_matches(&names);
    Ok(())
}

#[test]
fn listings_do_not_change_canonical_paths_or_errors() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("dir/Mixed", b"m")?;
    tree.seed("dir/plain", b"p")?;
    tree.seed("dir/sub/leaf", b"l")?;
    tree.seed("dir/caf\u{e9}", b"c")?;
    tree.host
        .base
        .symlink(Path::new("sub"), &tree.path("dir/link"))?;
    tree.host
        .base
        .symlink(Path::new("nowhere"), &tree.path("dir/dangling"))?;
    for name in ["dir", "dir/sub"] {
        tree.memo.read_dir(&tree.path(name))?;
    }
    let names = [
        "dir/plain",
        "dir/Mixed",
        "dir/mixed",
        "DIR/plain",
        "dir/missing",
        "dir/sub/",
        "dir/sub/../plain",
        "dir/plain/",
        "dir/plain/child",
        "dir/link",
        "dir/link/leaf",
        "dir/link/none",
        "dir/dangling",
        "dir/caf\u{e9}",
        "dir/cafe\u{301}",
        "dir/sub/leaf",
    ];
    // The second round reads answers that the first round cached.
    tree.assert_matches(&names);
    tree.assert_matches(&names);
    Ok(())
}

#[test]
fn a_listing_without_search_permission_answers_no_name() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("locked/present", b"p")?;
    let locked = tree.path("locked");
    let mode = |mode| {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode))
            .map_err(|error| HostError::from_io(error, None))
    };
    // Readable, so a listing succeeds, but no lookup in it does.
    mode(0o600)?;
    // One successful not-found answer lets listings answer for absent names.
    assert!(
        tree.memo
            .metadata(&tree.path("absent"), Follow::No)
            .is_err()
    );
    let listed = tree.memo.read_dir(&locked);
    for name in ["locked/present", "locked/absent", "locked/other"] {
        tree.assert_matches(&[name]);
    }
    mode(0o700)?;
    assert_eq!(listed?.len(), 1);
    Ok(())
}

#[test]
fn a_listing_answers_absent_names_without_a_query() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("dir/sub/file", b"f")?;
    let dir = tree.path("dir");
    assert!(tree.memo.metadata(&tree.path("none"), Follow::No).is_err());
    // A recursive walk lists the directory and then a directory below it.
    tree.memo.read_dir(&dir)?;
    tree.memo.read_dir(&dir.join("sub"))?;
    assert!(tree.memo.metadata(&dir.join("first"), Follow::Yes).is_err());
    tree.host.take();
    for follow in [Follow::Yes, Follow::No] {
        assert!(tree.memo.metadata(&dir.join("absent"), follow).is_err());
    }
    // The first answer checks that the listing omits no name. It resolves the
    // directory one time.
    let calls = tree.host.take();
    assert!(
        calls.iter().all(|(query, _)| *query == "realpath"),
        "{calls:?}"
    );
    assert!(tree.memo.canonicalize(&dir.join("gone")).is_err());
    assert!(tree.host.take().is_empty());
    // A change through the memo ends the answer.
    tree.memo
        .write(&dir.join("absent"), b"now", WriteMode::CreateNew)?;
    assert_eq!(tree.memo.metadata(&dir.join("absent"), Follow::No)?.len, 3);
    assert_eq!(
        tree.memo
            .read(&dir.join("absent"), ReadRange::All { limit: 8 })?,
        b"now"
    );
    Ok(())
}

#[test]
fn a_write_scope_with_a_trailing_separator_keeps_unrelated_answers() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("src/a.c", b"int a;")?;
    tree.seed("tmp/old", b"old")?;
    let outside = ["src", "src/a.c", "src/missing"];
    let paths: Vec<PathBuf> = outside.iter().map(|name| tree.path(name)).collect();
    warm(&tree.memo, &paths);
    warm(&tree.memo, &paths);
    // A temporary directory from `TMPDIR` often ends with a separator.
    let mut scope = tree.path("tmp").into_os_string();
    scope.push("/");
    let scope = PathBuf::from(scope);
    let output = tree.memo.run_confined(
        &tree.request(": > tmp/new"),
        WriteScope(&[&scope]),
        &mut |_, _| {},
    )?;
    assert_exit(&output, ": > tmp/new");
    tree.host.take();
    let before = tree.memo.stats();
    warm(&tree.memo, &paths);
    let calls = tree.host.take();
    assert!(
        calls
            .iter()
            .all(|(query, path)| *query == "list" && path.is_file()),
        "{calls:?}"
    );
    assert!(tree.memo.stats().hits > before.hits);
    tree.assert_matches(&["tmp", "tmp/old", "tmp/new"]);
    tree.assert_matches(&outside);
    Ok(())
}

/// Compare the kind that the memo gives with a fresh base answer.
fn assert_kind(tree: &Fixture, memo: &impl Host, relative: &str, follow: Follow) {
    let path = tree.path(relative);
    assert_eq!(
        memo.entry_kind(&path, follow).map_err(|error| error.kind),
        tree.host
            .base
            .metadata(&path, follow)
            .map(|meta| meta.kind)
            .map_err(|error| error.kind),
        "{relative} {follow:?}"
    );
}

#[test]
fn a_listing_gives_entry_kinds_without_a_stat() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("dir/file", b"f")?;
    tree.seed("dir/sub/leaf", b"l")?;
    let base = &tree.host.base;
    base.symlink(Path::new("file"), &tree.path("dir/to_file"))?;
    base.symlink(Path::new("sub"), &tree.path("dir/to_sub"))?;
    base.symlink(Path::new("nowhere"), &tree.path("dir/broken"))?;
    // One not-found answer lets a listing answer for absent names.
    assert!(tree.memo.metadata(&tree.path("none"), Follow::No).is_err());
    tree.memo.read_dir(&tree.path("dir"))?;
    // A successful lookup shows that the directory permits a search.
    tree.memo.metadata(&tree.path("dir/file"), Follow::No)?;
    tree.memo.canonicalize(&tree.path("dir"))?;
    tree.host.take();
    let listed = [
        ("dir/sub", Follow::Yes),
        ("dir/sub", Follow::No),
        ("dir/to_file", Follow::No),
        ("dir/to_sub", Follow::No),
        ("dir/broken", Follow::No),
        ("dir/absent", Follow::Yes),
        ("dir/absent", Follow::No),
    ];
    for (name, follow) in listed {
        assert_kind(&tree, &tree.memo, name, follow);
    }
    let calls = tree.host.take();
    assert_eq!(CountingHost::count(&calls, "stat"), 0, "{calls:?}");
    assert_eq!(CountingHost::count(&calls, "lstat"), 0, "{calls:?}");
    // `stat` of a link needs the target. A trailing separator also follows a
    // link, and another case of a name can exist on a filesystem without case.
    for (name, follow) in [
        ("dir/to_file", Follow::Yes),
        ("dir/to_sub", Follow::Yes),
        ("dir/broken", Follow::Yes),
        ("dir/to_sub/", Follow::No),
        ("dir/to_file/", Follow::No),
        ("dir/FILE", Follow::No),
        ("dir/Sub", Follow::Yes),
    ] {
        assert_kind(&tree, &tree.memo, name, follow);
    }
    let calls = tree.host.take();
    assert!(
        CountingHost::count(&calls, "stat") + CountingHost::count(&calls, "lstat") > 0,
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn a_listing_without_search_permission_gives_no_entry_kind() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("locked/present", b"p")?;
    tree.seed("locked/sub/leaf", b"l")?;
    let locked = tree.path("locked");
    let mode = |mode| {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode))
            .map_err(|error| HostError::from_io(error, None))
    };
    assert!(tree.memo.metadata(&tree.path("none"), Follow::No).is_err());
    mode(0o600)?;
    let listed = tree.memo.read_dir(&locked);
    for name in ["locked/present", "locked/sub", "locked/absent"] {
        for follow in [Follow::Yes, Follow::No] {
            assert_kind(&tree, &tree.memo, name, follow);
        }
    }
    mode(0o700)?;
    assert_eq!(listed?.len(), 2);
    Ok(())
}

#[test]
fn an_overlay_above_the_memo_gives_its_own_entry_kinds() -> HostResult<()> {
    let tree = Fixture::new(0)?;
    tree.seed("dir/file", b"f")?;
    tree.seed("dir/gone", b"g")?;
    let memo = Arc::new(MemoHost::from_shared(Arc::clone(&tree.host)));
    assert!(memo.metadata(&tree.path("none"), Follow::No).is_err());
    memo.read_dir(&tree.path("dir"))?;
    memo.metadata(&tree.path("dir/file"), Follow::No)?;
    let overlay = crate::OverlayHost::from_shared(Arc::clone(&memo));
    overlay.write(&tree.path("dir/new"), b"n", WriteMode::Truncate)?;
    overlay.remove_file(&tree.path("dir/gone"))?;
    // The memo listing holds `gone` and lacks `new`. The overlay shadows both.
    assert_eq!(
        overlay.entry_kind(&tree.path("dir/new"), Follow::No)?,
        FileKind::File
    );
    assert_eq!(
        overlay
            .entry_kind(&tree.path("dir/gone"), Follow::Yes)
            .map_err(|error| error.kind),
        Err(std::io::ErrorKind::NotFound)
    );
    assert_eq!(
        memo.entry_kind(&tree.path("dir/gone"), Follow::Yes)?,
        FileKind::File
    );
    assert_eq!(
        overlay.entry_kind(&tree.path("dir/file"), Follow::Yes)?,
        FileKind::File
    );
    Ok(())
}

/// Host-mediated writes, renames, removes, and link changes in a nested tree
/// keep every memo answer equal to a fresh base answer.
///
/// Each change also runs the test-only check in `Store::retain_unaffected`.
/// That check proves that the indexed visit holds every group that a visit of
/// all groups would change, so the two visits give the same cache.
#[test]
fn indexed_invalidation_matches_a_full_scan_under_mixed_changes() -> HostResult<()> {
    let tree = Fixture::new(10)?;
    let names = [
        "a", "a/b", "a/b/c", "a/b/c/f", "a/b/g", "a/h", "d", "d/e", "d/e/f", "link", "link/c",
        "link/c/f", "link/g", "dlink", "dlink/f", "x", "x/y", "x/y/z",
    ];
    for file in ["a/b/c/f", "a/b/g", "a/h", "d/e/f"] {
        tree.seed(file, b"seed")?;
    }
    tree.memo.symlink(Path::new("a/b"), &tree.path("link"))?;
    tree.memo.symlink(&tree.path("d/e"), &tree.path("dlink"))?;
    let paths: Vec<PathBuf> = names.iter().map(|name| tree.path(name)).collect();
    // A small linear congruential generator keeps the sequence the same in each run.
    let mut state: u64 = 0x5eed;
    let mut next = |bound: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % bound
    };
    for _ in 0..120 {
        warm(&tree.memo, &paths);
        let pick = |n: u64| {
            tree.path(
                names
                    .get(usize::try_from(n).unwrap_or(0))
                    .copied()
                    .unwrap_or("a"),
            )
        };
        let len = names.len() as u64;
        let (one, two) = (pick(next(len)), pick(next(len)));
        // Failed changes are part of the test: the cache must stay correct.
        let _ = match next(8) {
            0 => tree.memo.write(&one, b"new", WriteMode::Truncate),
            1 => tree.memo.create_dir_all(&one),
            2 => tree.memo.remove_file(&one),
            3 => tree.memo.remove_dir_all(&one),
            4 => tree.memo.rename(&one, &two),
            5 => tree.memo.symlink(&two, &one),
            6 => tree.memo.write(&one.join("n"), b"n", WriteMode::Truncate),
            _ => tree.memo.set_permissions(&one, 0o755),
        };
        tree.assert_matches(&names);
    }
    Ok(())
}

#[test]
fn a_batch_of_time_changes_leaves_no_stale_metadata() -> HostResult<()> {
    for count in [BATCH_CHANGE_PATHS - 1, BATCH_CHANGE_PATHS + 1] {
        let base = PureHost::default();
        let files: Vec<PathBuf> = (0..count)
            .map(|index| PathBuf::from(format!("/work/out/{index}.cmake")))
            .collect();
        for file in &files {
            base.seed_file(file, b"x")?;
        }
        let memo = MemoHost::new(base);
        let other = Path::new("/work/out/0.cmake");
        for file in &files {
            memo.metadata(file, Follow::Yes)?;
        }
        let time = FileTime {
            secs: 2_000_000_000,
            nanos: 7,
        };
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let results = memo.set_times_each(&paths, None, Some(time));
        assert_eq!(results.len(), count);
        assert!(results.iter().all(Result::is_ok));
        for file in &files {
            assert_eq!(memo.metadata(file, Follow::Yes)?.mtime, time, "{count}");
        }
        assert_eq!(memo.metadata(other, Follow::Yes)?.mtime, time);
    }
    Ok(())
}

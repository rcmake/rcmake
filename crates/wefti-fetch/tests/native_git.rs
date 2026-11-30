//! Verify Git commands against a real local repository.

#![cfg(all(feature = "native", any(unix, windows)))]
#![cfg(unix)]
#![forbid(unsafe_code)]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use wefti_fetch::{FetchError, GitMirror, classify_git_clone};
use wefti_host::{
    CommandSpec, Follow, Host, Input, NativeHost, Output, ProcessResult, ReadRange, RunRequest,
    WriteMode, path::from_native,
};

use wefti_store::Digest;

struct Scratch<'a> {
    host: &'a dyn Host,
    root: PathBuf,
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = self.host.remove_dir_all(&self.root);
    }
}

fn git(host: &dyn Host, cwd: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = host.run_bounded(
        &RunRequest {
            pipeline: vec![CommandSpec {
                program: "git".into(),
                args: args.iter().map(|arg| (*arg).into()).collect(),
            }],
            cwd: cwd.to_owned(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(Duration::from_secs(10)),
            tee: false,
            default_error_mode: false,
        },
        1024 * 1024,
    )?;
    assert_eq!(
        output.results,
        [ProcessResult::Exited(0)],
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

#[test]
fn mirror_clones_updates_and_checks_out_old_pins() -> Result<(), Box<dyn std::error::Error>> {
    let host = NativeHost::new()?;
    let time = host.now();
    let root = PathBuf::from(format!(
        "/tmp/wefti-fetch-test-{}-{}",
        time.secs, time.nanos
    ));
    host.create_dir_all(&root)?;
    let scratch = Scratch { host: &host, root };
    let root = scratch.root.as_path();
    let upstream = root.join("upstream");
    host.create_dir_all(&upstream)?;
    git(&host, &upstream, &["init", "-q", "--initial-branch=main"])?;
    git(
        &host,
        &upstream,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "First",
            "--allow-empty",
        ],
    )?;
    let first = git(&host, &upstream, &["rev-parse", "HEAD"])?;
    let mirrors = GitMirror::new(&host, &root.join("cache"))?;
    let repository = upstream.to_str().ok_or("The upstream path is not UTF-8.")?;
    mirrors.prefetch(repository, &first)?;
    git(&host, &upstream, &["switch", "-qc", "stable"])?;

    git(
        &host,
        &upstream,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "Second",
            "--allow-empty",
            "--amend",
        ],
    )?;
    git(&host, &upstream, &["branch", "-f", "main", "HEAD"])?;
    let second = git(&host, &upstream, &["rev-parse", "HEAD"])?;
    let template_args = vec![
        "clone".into(),
        "--no-checkout".into(),
        "--depth".into(),
        "1".into(),
        "--origin".into(),
        "upstream".into(),
        from_native(&upstream),
        "latest".into(),
    ];
    let clone = classify_git_clone(&template_args).ok_or("Invalid Git clone arguments.")?;
    mirrors.clone_template(&clone, root, None)?;
    let latest = root.join("latest");
    assert_eq!(mirrors.checkout_head(&latest)?, second);
    let nested = latest.join("nested");
    host.create_dir_all(&nested)?;
    assert_eq!(mirrors.head(&nested)?, second);
    assert!(mirrors.checkout_head(&nested).is_err());
    assert_eq!(
        git(&host, &latest, &["symbolic-ref", "--short", "HEAD"])?,
        "stable"
    );
    let config = host.read(&latest.join(".git/config"), ReadRange::All { limit: 4096 })?;
    assert!(String::from_utf8(config)?.contains(repository));

    let frozen_args = vec![
        "clone".into(),
        "--no-checkout".into(),
        "--depth".into(),
        "1".into(),
        from_native(&upstream),
        "frozen".into(),
    ];
    let frozen_clone = classify_git_clone(&frozen_args).ok_or("Invalid Git clone arguments.")?;
    let seeded =
        GitMirror::new(&host, &root.join("seeded-cache"))?.with_timeout(Duration::from_secs(10));
    let unavailable = root.join("unavailable-upstream");
    let unavailable = unavailable
        .to_str()
        .ok_or("The repository path is not UTF-8.")?;
    seeded.seed_checkout(unavailable, &latest, &second)?;
    host.env_set(b"WEFTI_FETCH_OFFLINE", Some(b"1"));
    let seeded_checkout = root.join("seeded-checkout");
    seeded.checkout(unavailable, &second, &seeded_checkout)?;
    assert_eq!(seeded.head(&seeded_checkout)?, second);
    mirrors.clone_template(&frozen_clone, root, Some(&first))?;
    let frozen = root.join("frozen");
    mirrors.checkout_commit(&frozen, &first)?;
    assert_eq!(mirrors.checkout_head(&frozen)?, first);
    let source = root.join("pinned");
    mirrors.checkout(repository, &first, &source)?;
    assert_eq!(mirrors.head(&source)?, first);

    let full_args = [
        "clone".into(),
        "--no-checkout".into(),
        from_native(&upstream),
        "full".into(),
    ];
    let full_clone = classify_git_clone(&full_args).ok_or("Invalid Git clone arguments.")?;
    mirrors.clone_template(&full_clone, root, Some(&first))?;
    let full = root.join("full");
    assert_eq!(
        git(&host, &full, &["remote", "get-url", "origin"])?,
        repository
    );
    for path in ["shallow", "objects/info/alternates"] {
        assert!(
            host.metadata(&full.join(".git").join(path), Follow::No)
                .is_err()
        );
    }
    let mirror = mirrors.prefetch(repository, &first)?;
    host.remove_dir_all(&mirror)?;
    mirrors.checkout_commit(&full, &first)?;
    assert_eq!(mirrors.checkout_head(&full)?, first);
    Ok(())
}

#[test]
fn damaged_mirror_repairs_online_and_can_be_used_as_an_immutable_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let host = NativeHost::new()?;
    let time = host.now();
    let root = PathBuf::from(format!(
        "/tmp/wefti-fetch-repair-{}-{}",
        time.secs, time.nanos
    ));
    host.create_dir_all(&root)?;
    // The mirror resolves its cache root without links (`/tmp` is a link on macOS).
    let root = host.canonicalize(&root)?;
    let scratch = Scratch { host: &host, root };
    let root = scratch.root.as_path();
    let cache = root.join("cache");
    let upstream = root.join("upstream");
    let disposable = root.join("disposable");
    for repo in [&upstream, &disposable] {
        host.create_dir_all(repo)?;
        git(&host, repo, &["init", "-q", "--initial-branch=main"])?;
        host.write(
            &repo.join("fixture.txt"),
            b"tracked content\n",
            WriteMode::CreateNew,
        )?;
        git(&host, repo, &["add", "--", "fixture.txt"])?;
        git(
            &host,
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "Initial commit",
                "--allow-empty",
            ],
        )?;
    }
    let pin = git(&host, &upstream, &["rev-parse", "HEAD"])?;
    let repo = upstream.to_str().ok_or("The upstream path is not UTF-8.")?;
    let digest = Digest::hash(repo.as_bytes());
    let mirror_path = cache.join("git").join(format!("{digest}.git"));
    host.create_dir_all(&mirror_path)?;

    let mirror = GitMirror::new(&host, &cache)?.with_timeout(Duration::from_secs(10));
    host.env_set(b"WEFTI_FETCH_OFFLINE", Some(b"1"));
    assert!(
        matches!(mirror.prefetch(repo, &pin), Err(FetchError::Git { path, commit, cause, .. })
        if path == mirror_path && commit.as_deref() == Some(pin.as_str())
            && *cause == FetchError::DamagedGitMirror)
    );
    host.env_set(b"WEFTI_FETCH_OFFLINE", None);
    assert_eq!(mirror.prefetch(repo, &pin)?, mirror_path);

    let tree = git(&host, &upstream, &["rev-parse", "HEAD^{tree}"])?;
    let (shard, object) = tree
        .split_at_checked(2)
        .ok_or("Missing Git tree object path.")?;
    let tree_object = mirror_path.join("objects").join(shard).join(object);
    host.remove_file(&tree_object)?;
    host.env_set(b"WEFTI_FETCH_OFFLINE", Some(b"1"));
    assert!(
        matches!(mirror.prefetch(repo, &pin), Err(FetchError::Git { cause, .. })
        if cause.as_ref() == &FetchError::DamagedGitMirror)
    );
    host.env_set(b"WEFTI_FETCH_OFFLINE", None);
    assert_eq!(mirror.prefetch(repo, &pin)?, mirror_path);

    let template = [
        "clone".into(),
        "--no-checkout".into(),
        from_native(&disposable),
        "unlocked".into(),
    ];
    let clone = classify_git_clone(&template).ok_or("Invalid Git clone arguments.")?;
    mirror.clone_template(&clone, root, None)?;
    let unpinned_digest = Digest::hash(&from_native(&disposable));
    let unpinned = cache.join("git").join(format!("{unpinned_digest}.git"));
    let guard = host.lock_file(&unpinned.with_added_extension("lock"), Some(Duration::ZERO))?;
    host.env_set(b"WEFTI_FETCH_GIT_MAX_SIZE", Some(b"0"));
    let busy = mirror.collect()?;
    assert_eq!(busy.busy_skipped, 1);
    assert_eq!(busy.mirrors_removed, 0);
    drop(guard);
    let report = mirror.collect()?;
    assert_eq!(report.mirrors_removed, 1);
    assert_eq!(report.pinned_retained, 1);
    assert!(report.bytes_before > report.bytes_after && report.bytes_after > 0);
    assert!(host.metadata(&unpinned, Follow::No).is_err());
    let lock = mirror_path.with_added_extension("lock");
    host.remove_file(&lock)?;
    let snapshot = mirror.read_only_cache();
    assert_eq!(snapshot.prefetch(repo, &pin)?, mirror_path);
    let checkout = root.join("snapshot-checkout");
    snapshot.checkout(repo, &pin, &checkout)?;
    assert_eq!(snapshot.head(&checkout)?, pin);
    host.env_set(b"WEFTI_FETCH_OFFLINE", Some(b"1"));
    host.env_set(b"WEFTI_FETCH_GIT_READ_ONLY", Some(b"1"));
    assert_eq!(
        GitMirror::new(&host, &cache)?.prefetch(repo, &pin)?,
        mirror_path
    );
    assert!(host.metadata(&lock, Follow::No).is_err());
    Ok(())
}

#[test]
fn a_mirror_with_a_missing_or_altered_blob_is_not_published()
-> Result<(), Box<dyn std::error::Error>> {
    let host = NativeHost::new()?;
    let time = host.now();
    let root = PathBuf::from(format!(
        "/tmp/wefti-fetch-blob-{}-{}",
        time.secs, time.nanos
    ));
    host.create_dir_all(&root)?;
    let root = host.canonicalize(&root)?;
    let scratch = Scratch { host: &host, root };
    let root = scratch.root.as_path();
    let upstream = root.join("upstream");
    host.create_dir_all(&upstream)?;
    git(&host, &upstream, &["init", "-q", "--initial-branch=main"])?;
    for (name, body) in [("kept.txt", "kept\n"), ("lost.txt", "lost\n")] {
        host.write(&upstream.join(name), body.as_bytes(), WriteMode::CreateNew)?;
    }
    git(&host, &upstream, &["add", "--", "kept.txt", "lost.txt"])?;
    git(
        &host,
        &upstream,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "Two files",
        ],
    )?;
    let pin = git(&host, &upstream, &["rev-parse", "HEAD"])?;
    let blob = git(&host, &upstream, &["rev-parse", "HEAD:lost.txt"])?;
    let repository = upstream.to_str().ok_or("The upstream path is not UTF-8.")?;
    let (shard, object) = blob
        .split_at_checked(2)
        .ok_or("Missing Git blob object path.")?;

    // A valid loose object with other contents, to put under the name of the original blob.
    let other = root.join("other");
    host.create_dir_all(&other)?;
    git(&host, &other, &["init", "-q"])?;
    host.write(&other.join("other.txt"), b"other\n", WriteMode::CreateNew)?;
    let other_id = git(&host, &other, &["hash-object", "-w", "--", "other.txt"])?;
    let (other_shard, other_object) = other_id
        .split_at_checked(2)
        .ok_or("Missing Git blob object path.")?;
    let altered = host.read(
        &other
            .join(".git/objects")
            .join(other_shard)
            .join(other_object),
        ReadRange::All { limit: 4096 },
    )?;

    for (label, replacement) in [("missing", None), ("altered", Some(altered.as_slice()))] {
        let mirrors = GitMirror::new(&host, &root.join(format!("cache-{label}")))?
            .with_timeout(Duration::from_secs(10));
        let healthy = root.join(format!("healthy-{label}"));
        mirrors.checkout(repository, &pin, &healthy)?;
        assert_eq!(
            host.read(&healthy.join("lost.txt"), ReadRange::All { limit: 64 })?,
            b"lost\n"
        );

        // Damage one tracked-file blob. The commit and the root tree stay intact.
        let mirror = mirrors.prefetch(repository, &pin)?;
        let blob_file = mirror.join("objects").join(shard).join(object);
        host.remove_file(&blob_file)?;
        if let Some(bytes) = replacement {
            host.write(&blob_file, bytes, WriteMode::CreateNew)?;
        }
        let mirror_dir = mirror.to_str().ok_or("The mirror path is not UTF-8.")?;
        for object in [pin.clone(), format!("{pin}^{{tree}}")] {
            git(
                &host,
                root,
                &["--git-dir", mirror_dir, "cat-file", "-e", &object],
            )?;
        }

        let damaged = root.join(format!("damaged-{label}"));
        let error = mirrors
            .checkout(repository, &pin, &damaged)
            .err()
            .ok_or(format!(
                "A checkout from a mirror with a {label} blob must fail."
            ))?;
        assert!(
            matches!(&error, FetchError::Git { cause, .. }
                if matches!(cause.as_ref(), FetchError::Process { .. })),
            "{label}: {error:?}"
        );
        assert!(host.metadata(&damaged, Follow::No).is_err(), "{label}");

        let directory = format!("template-{label}");
        let args = [
            "clone".into(),
            "--no-checkout".into(),
            from_native(&upstream),
            directory.as_str().into(),
        ];
        let clone = classify_git_clone(&args).ok_or("Invalid Git clone arguments.")?;
        let error = mirrors
            .clone_template(&clone, root, Some(&pin))
            .err()
            .ok_or(format!(
                "A template clone from a mirror with a {label} blob must fail."
            ))?;
        assert!(
            matches!(&error, FetchError::Git { cause, .. }
                if matches!(cause.as_ref(), FetchError::Process { .. })),
            "{label}: {error:?}"
        );
        assert!(
            host.metadata(&root.join(&directory), Follow::No).is_err(),
            "{label}"
        );
    }
    Ok(())
}

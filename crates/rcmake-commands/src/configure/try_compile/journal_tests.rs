use super::*;
use rcmake_host::PureHost;

#[test]
fn keeps_exact_environment_and_validates_a_read() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    let header = Path::new("/work/input.h");
    host.create_dir_all(scratch)?;
    host.seed_file(header, b"old")?;
    host.env_set(b"LC_MESSAGES", Some(b"C"));
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    assert_eq!(journal.read(header, ReadRange::All { limit: 32 })?, b"old");
    journal.env_get(b"LC_MESSAGES");
    journal.env_all();
    let journal = journal.finish();
    assert_eq!(journal.full_environment(), Some(host.env_all().as_slice()));
    assert_eq!(
        journal.environment().get(b"LC_MESSAGES".as_slice()),
        Some(&Some("C".into()))
    );
    assert!(journal.verified_inputs(&host).is_some());
    host.env_set(b"LC_MESSAGES", Some(b"en_US"));
    assert!(journal.verified_inputs(&host).is_none());
    Ok(())
}

#[test]
fn observes_external_writes_and_blocks_them_in_speculation() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    let outside = Path::new("/work/outside");
    host.create_dir_all(scratch)?;
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    journal.write(outside, b"first", WriteMode::Truncate)?;
    assert_eq!(journal.finish().impure(), Some(ImpureReason::ExternalWrite));

    host.symlink(outside, &scratch.join("alias"))?;
    let journal = JournalHost::new(&host, scratch, JournalMode::Speculate, None)?;
    assert!(
        journal
            .write(&scratch.join("alias"), b"second", WriteMode::Truncate)
            .is_err()
    );
    assert_eq!(host.read(outside, ReadRange::All { limit: 32 })?, b"first");
    assert_eq!(journal.finish().impure(), Some(ImpureReason::ExternalWrite));
    Ok(())
}

#[test]
fn ignores_internal_time_and_private_link_reads() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    let link = scratch.join("link");
    host.create_dir_all(scratch)?;
    host.symlink(Path::new("/unused"), &link)?;
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    assert_eq!(journal.read_link(&link)?, Path::new("/unused"));
    journal.monotonic();
    journal.system();
    let recorded = journal.finish();
    host.remove_file(&link)?;
    assert!(recorded.verified_inputs(&host).is_some());
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    journal.now();
    assert_eq!(
        journal.finish().impure(),
        Some(ImpureReason::NondeterministicInput)
    );
    Ok(())
}

#[test]
fn logs_distinct_impurity_sites_and_preserves_the_first_reason() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    host.create_dir_all(scratch)?;
    let journal =
        JournalHost::new(&host, scratch, JournalMode::Observe, None)?.with_impurity_sites(true);
    journal.guard_effect(ImpureReason::ExternalWrite)?;
    journal.guard_effect(ImpureReason::SharedState)?;
    let journal = journal.finish();
    assert_eq!(journal.impure(), Some(ImpureReason::ExternalWrite));
    let [(first, write), (second, shared)] = journal.impurities() else {
        panic!("Expected two impurity sites.");
    };
    assert_eq!(*first, ImpureReason::ExternalWrite);
    assert_eq!(*second, ImpureReason::SharedState);
    assert_eq!(write.file(), file!());
    assert_eq!(shared.line(), write.line() + 1);
    Ok(())
}

#[test]
fn process_environment_keeps_unknown_variables_and_scalar_reads() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    host.create_dir_all(scratch)?;
    host.env_set(b"PWD", Some(b"/first"));
    host.env_set(b"SHLVL", Some(b"1"));
    host.env_set(b"GITHUB_RUN_ID", Some(b"123"));
    host.env_set(b"CPATH", Some(b"/include"));
    host.env_set(b"COLUMNS", Some(b"80"));
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    let mut projected = journal.env_all();
    super::super::plan::process_environment(&mut projected);
    assert_eq!(
        projected,
        vec![
            ("COLUMNS".into(), "80".into()),
            ("CPATH".into(), "/include".into())
        ]
    );
    let process_journal = journal.finish();
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    assert_eq!(
        journal.env_get(b"PWD").as_deref().map(Vec::as_slice),
        Some(b"/first".as_slice())
    );
    let scalar_journal = journal.finish();
    host.env_set(b"PWD", Some(b"/second"));
    host.env_set(b"SHLVL", Some(b"2"));
    host.env_set(b"GITHUB_RUN_ID", Some(b"456"));
    assert!(process_journal.verified_inputs(&host).is_some());
    assert!(scalar_journal.verified_inputs(&host).is_none());
    host.env_set(b"CPATH", Some(b"/other"));
    assert!(process_journal.verified_inputs(&host).is_none());
    Ok(())
}

#[test]
fn journal_checks_json_round_trips_all_variants() -> Result<(), Box<dyn std::error::Error>> {
    use rcmake_json::{ReadOptions, parse, write_compact};

    let digest = Digest::from_bytes([0x55; 32]);
    let checks = JournalChecks(vec![
        (Check::Metadata(PathBuf::from("/work/a.h"), true), digest),
        (
            Check::Slice(
                PathBuf::from("/work/b.h"),
                Slice {
                    offset: 4,
                    len: Some(16),
                },
            ),
            digest,
        ),
        (
            Check::Slice(
                PathBuf::from("/work/c.h"),
                Slice {
                    offset: 0,
                    len: None,
                },
            ),
            digest,
        ),
        (Check::Chunks(PathBuf::from("/work/d.h")), digest),
        (Check::DirectoryOrder(PathBuf::from("/work/dir")), digest),
        (
            Check::OrderedDirectoryMissing(PathBuf::from("/work/missing")),
            digest,
        ),
        (
            Check::FollowMissing(PathBuf::from("/work/dangling")),
            digest,
        ),
        (Check::Link(PathBuf::from("/work/link")), digest),
        (Check::Canonical(PathBuf::from("/work/real")), digest),
        (Check::Environment, digest),
        (Check::Executable, digest),
        (Check::WorkingDirectory, digest),
        (Check::System, digest),
        (Check::Request(3), digest),
        (Check::Chunks(PathBuf::from("/work/é/😀.h")), digest),
    ]);
    let encoded = write_compact(&checks.to_json());
    let parsed = parse(
        encoded.as_slice(),
        &ReadOptions {
            allow_comments: false,
            dup_keys_last_wins: false,
        },
    )?;
    assert_eq!(JournalChecks::from_json(&parsed)?, checks);
    assert!(
        JournalChecks::from_json(&Value::array_from([Value::array_from([
            Value::string("UnknownVariant"),
            digest.to_json(),
        ])]))
        .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn journal_checks_round_trip_non_utf8_unix_path() -> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use rcmake_json::{ReadOptions, parse, write_compact};

    let raw = PathBuf::from(OsString::from_vec(b"/work/raw-\xff-header.h".to_vec()));
    let checks = JournalChecks(vec![(Check::Chunks(raw), Digest::from_bytes([0xaa; 32]))]);
    let encoded = write_compact(&checks.to_json());
    assert!(
        encoded.windows(10).any(|chunk| chunk == b"unix_bytes"),
        "expected unix_bytes encoding in {}",
        String::from_utf8_lossy(encoded.as_slice())
    );
    let parsed = parse(
        encoded.as_slice(),
        &ReadOptions {
            allow_comments: false,
            dup_keys_last_wins: false,
        },
    )?;
    assert_eq!(JournalChecks::from_json(&parsed)?, checks);
    Ok(())
}

#[test]
fn journal_deduplicates_subsumed_missing_checks_but_keeps_dangling_symlink() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    host.create_dir_all(scratch)?;
    let missing = Path::new("/work/absent_header.h");
    let dangling = Path::new("/work/dangling_link.h");
    host.symlink(Path::new("/work/no_such_target.h"), dangling)?;

    let journal_host = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    // Touching a genuinely absent path with Follow::No and Follow::Yes records both
    // InputStamp::Missing and Check::FollowMissing, plus read_dir records OrderedDirectoryMissing.
    assert!(journal_host.metadata(missing, Follow::No).is_err());
    assert!(journal_host.metadata(missing, Follow::Yes).is_err());
    assert!(journal_host.read_dir(missing).is_err());
    // Touching a dangling symlink with Follow::Yes records Check::FollowMissing (NOT Missing).
    assert!(journal_host.metadata(dangling, Follow::Yes).is_err());

    let journal = journal_host.finish();
    let (trace, checks) = journal
        .pure_inputs()
        .ok_or_else(|| HostError::unsupported("Expected pure journal."))?;
    assert!(
        trace
            .iter()
            .any(|stamp| matches!(stamp, InputStamp::Missing { path } if path == missing))
    );
    assert!(
        !checks.0.iter().any(|(check, _)| matches!(
            check,
            Check::FollowMissing(path) | Check::OrderedDirectoryMissing(path) if path == missing
        )),
        "subsumed missing checks must be stripped when InputStamp::Missing covers the path"
    );
    assert!(
        checks
            .0
            .iter()
            .any(|(check, _)| matches!(check, Check::FollowMissing(path) if path == dangling)),
        "dangling symlink Check::FollowMissing must be preserved"
    );
    assert!(checks.verify(&host));
    Ok(())
}

#[test]
fn records_the_on_disk_spelling_and_rejects_a_case_change() -> HostResult<()> {
    let host = PureHost::default();
    let scratch = Path::new("/work/scratch");
    host.create_dir_all(scratch)?;
    host.seed_file(Path::new("/tools/Include/config.h"), b"")?;
    let asked = Path::new("/tools/include/config.h");
    let journal = JournalHost::new(&host, scratch, JournalMode::Observe, None)?;
    assert_eq!(
        journal.path_on_disk(asked),
        PathBuf::from("/tools/Include/config.h")
    );
    let (_, checks) = journal
        .finish()
        .into_pure_inputs()
        .ok_or_else(|| HostError::unsupported("Expected a pure journal."))?;
    assert!(
        checks
            .0
            .iter()
            .any(|(check, _)| matches!(check, Check::OnDisk(path) if path == asked))
    );
    assert!(checks.verify(&host));
    host.remove_dir_all(Path::new("/tools/Include"))?;
    host.seed_file(Path::new("/tools/INCLUDE/config.h"), b"")?;
    assert!(!checks.verify(&host));
    Ok(())
}

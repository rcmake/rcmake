use std::time::Duration;

use wefti_host::{PureHost, ReadRange, WriteMode};

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Tree {
    host: PureHost,
    bin: PathBuf,
    cc: PathBuf,
}

impl Tree {
    /// A tree with a compiler that did not change for some seconds.
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let tree = Self {
            host: PureHost::new(root.clone(), root.join("wefti")),
            bin: root.join("build"),
            cc: root.join("toolchain/bin/cc"),
        };
        tree.host.seed_file(&tree.cc, b"compiler one")?;
        tree.settle();
        Ok(tree)
    }

    fn settle(&self) {
        self.host.sleep(Duration::from_secs(5));
    }

    /// Hash the compiler and save the memo, as one configure does.
    fn configure(&self) -> Option<Digest> {
        let memo = DigestMemo::load(&self.host, &self.bin);
        let digest = memo.digest(&self.host, &self.cc);
        memo.save(&self.host, &self.bin);
        digest
    }

    fn saved(&self) -> Option<String> {
        let bytes = self
            .host
            .read(
                &digests_path(&self.bin),
                ReadRange::All {
                    limit: DIGESTS_LIMIT,
                },
            )
            .ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Replace the saved digest, so that a reused entry differs from a new hash.
    fn plant(&self, real: Digest) -> Result<Digest, Box<dyn std::error::Error>> {
        let sentinel = Digest::from_bytes([9; 32]);
        let text = self.saved().ok_or("saved digests")?;
        assert!(text.contains(&real.to_hex()), "{text}");
        let text = text.replace(&real.to_hex(), &sentinel.to_hex());
        self.host.write(
            &digests_path(&self.bin),
            text.as_bytes(),
            WriteMode::Truncate,
        )?;
        Ok(sentinel)
    }
}

#[test]
fn a_new_memo_reuses_the_saved_digest_of_an_unchanged_file() -> TestResult {
    let tree = Tree::new()?;
    let real = tree.configure().ok_or("digest")?;
    assert_eq!(real, Digest::hash(b"compiler one"));
    let sentinel = tree.plant(real)?;
    // The sentinel proves that the file bytes were not read.
    assert_eq!(tree.configure(), Some(sentinel));
    Ok(())
}

#[test]
fn each_identity_change_hashes_the_file_again() -> TestResult {
    let fields = [
        "len",
        "ino",
        "dev",
        "mtime_secs",
        "mtime_nanos",
        "ctime_secs",
        "ctime_nanos",
    ];
    for field in fields {
        let tree = Tree::new()?;
        let real = tree.configure().ok_or("digest")?;
        tree.plant(real)?;
        let text = tree.saved().ok_or("saved digests")?;
        let value = parse(text.as_bytes(), &READ_OPTIONS)?;
        let files: Vec<Value> = req(object(&value)?, "files")?;
        let entry = object(files.first().ok_or("entry")?)?;
        let old: i64 = req(entry, field)?;
        let marker = format!("\"{field}\":{old}");
        let compact = text.replace(' ', "");
        assert!(compact.contains(&marker), "{field}: {text}");
        let changed = compact.replace(&marker, &format!("\"{field}\":{}", old + 1));
        tree.host.write(
            &digests_path(&tree.bin),
            changed.as_bytes(),
            WriteMode::Truncate,
        )?;
        assert_eq!(tree.configure(), Some(real), "{field}");
    }
    Ok(())
}

#[test]
fn a_changed_compiler_is_hashed_again_even_with_a_restored_modification_time() -> TestResult {
    let tree = Tree::new()?;
    let real = tree.configure().ok_or("digest")?;
    let sentinel = tree.plant(real)?;
    let mtime = tree.host.metadata(&tree.cc, Follow::Yes)?.mtime;
    // The same length and modification time. Only the change time differs.
    tree.host
        .write(&tree.cc, b"compiler two", WriteMode::Truncate)?;
    tree.host.set_times(&tree.cc, None, Some(mtime))?;
    tree.settle();
    let changed = tree.configure().ok_or("digest")?;
    assert_eq!(changed, Digest::hash(b"compiler two"));
    assert_ne!(changed, sentinel);

    // A replaced file has another inode.
    let sentinel = tree.plant(changed)?;
    let old = tree.host.metadata(&tree.cc, Follow::Yes)?;
    tree.host.remove_file(&tree.cc)?;
    tree.host.seed_file(&tree.cc, b"compiler six")?;
    tree.settle();
    assert_ne!(tree.host.metadata(&tree.cc, Follow::Yes)?.ino, old.ino);
    assert_ne!(tree.configure(), Some(sentinel));
    Ok(())
}

#[test]
fn a_recently_changed_file_is_not_saved() -> TestResult {
    let tree = Tree::new()?;
    tree.host
        .write(&tree.cc, b"just written", WriteMode::Truncate)?;
    assert_eq!(tree.configure(), Some(Digest::hash(b"just written")));
    assert_eq!(tree.saved(), None);
    tree.settle();
    tree.configure().ok_or("digest")?;
    assert!(tree.saved().is_some());
    Ok(())
}

#[test]
fn memory_digests_are_reused_only_while_the_identity_matches() -> TestResult {
    let tree = Tree::new()?;
    let memo = DigestMemo::default();
    let first = memo.digest(&tree.host, &tree.cc).ok_or("digest")?;
    let sentinel = Digest::from_bytes([9; 32]);
    for slot in memo.0.borrow_mut().values_mut() {
        slot.digest = sentinel;
    }
    assert_eq!(memo.digest(&tree.host, &tree.cc), Some(sentinel));
    tree.host
        .write(&tree.cc, b"a longer compiler", WriteMode::Truncate)?;
    let changed = memo.digest(&tree.host, &tree.cc).ok_or("digest")?;
    assert_ne!(changed, sentinel);
    assert_ne!(changed, first);
    Ok(())
}

#[test]
fn a_damaged_or_large_digest_file_is_ignored_and_replaced() -> TestResult {
    let tree = Tree::new()?;
    let real = tree.configure().ok_or("digest")?;
    let large = vec![b' '; usize::try_from(DIGESTS_LIMIT)? + 1];
    for bad in [
        b"{".as_slice(),
        b"{\"version\":2,\"files\":[]}",
        large.as_slice(),
    ] {
        tree.host
            .write(&digests_path(&tree.bin), bad, WriteMode::Truncate)?;
        assert_eq!(tree.configure(), Some(real));
        assert!(tree.saved().ok_or("replaced")?.contains(&real.to_hex()));
    }
    Ok(())
}

#[test]
fn the_digest_file_stays_within_its_limits() -> TestResult {
    let tree = Tree::new()?;
    let files: Vec<_> = (0..ENTRY_LIMIT + 8)
        .map(|index| tree.cc.with_file_name(format!("tool-{index:04}")))
        .collect();
    for file in &files {
        tree.host.seed_file(file, b"tool")?;
    }
    tree.settle();
    let memo = DigestMemo::default();
    for file in &files {
        memo.digest(&tree.host, file).ok_or("digest")?;
    }
    memo.save(&tree.host, &tree.bin);
    let text = tree.saved().ok_or("saved digests")?;
    assert!(u64::try_from(text.len())? <= DIGESTS_LIMIT);
    let loaded = DigestMemo::load(&tree.host, &tree.bin).0.into_inner().len();
    assert!(loaded > 0 && loaded <= ENTRY_LIMIT, "{loaded}");
    // The next save drops entries that the process did not use.
    tree.configure().ok_or("digest")?;
    assert_eq!(
        DigestMemo::load(&tree.host, &tree.bin).0.into_inner().len(),
        1
    );
    Ok(())
}

//! The configure receipt `CMakeFiles/wefti/why.v1.json`.
//!
//! After each Native configure that succeeds, the receipt of the previous configure
//! moves to `why.prev.v1.json`, and a new receipt records the inputs of this
//! configure: the listfiles, the cache, key environment variables, and the command
//! line. `wefti explain --why-rebuilt` compares the two receipts, and `wefti watch`
//! reads the `listfiles` array.
//!
//! The receipt holds digests of cache values, not the values, so that it does not
//! copy secrets out of the cache. The writer reads only file metadata, so it stays
//! fast on large projects.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use wefti_base::BString;
use wefti_base::hash::HashAlgo;
use wefti_host::{Follow, Host, ReadRange, WriteMode, path};
use wefti_json::{ParseBudget, ReadOptions, Value, write_compact};
use wefti_model::{Cache, CacheType};

/// The receipt of the last configure, relative to the build directory.
pub(crate) const RECEIPT: &str = "CMakeFiles/wefti/why.v1.json";

/// The receipt of the configure before it, relative to the build directory.
pub(crate) const PREVIOUS: &str = "CMakeFiles/wefti/why.prev.v1.json";

/// The largest receipt that a reader accepts.
pub(crate) const MAX_BYTES: u64 = 16 << 20;

/// The most listfiles and cache entries that one receipt names.
const MAX_ITEMS: usize = 50_000;

/// The environment variables that the receipt records by value.
pub(crate) const ENV_KEYS: &[&str] = &[
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "CMAKE_TOOLCHAIN_FILE",
    "CMAKE_PREFIX_PATH",
    "CMAKE_GENERATOR",
    "CMAKE_BUILD_TYPE",
    "CMAKE_MAKE_PROGRAM",
];

/// How the configure got its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The no-op check (R0) held, and the listfiles did not run.
    Noop,
    /// The listfiles ran with replay of unchanged parts.
    Incremental,
    /// The listfiles ran in full.
    Full,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Noop => "noop",
            Self::Incremental => "incremental",
            Self::Full => "full",
        }
    }
}

/// The facts of one configure for its receipt.
pub(crate) struct Facts<'a> {
    pub(crate) argv: &'a [BString],
    pub(crate) source: &'a Path,
    pub(crate) binary: &'a Path,
    pub(crate) cache: &'a Cache,
    /// The listfiles that the configure read. `None` keeps the listfiles of the
    /// previous receipt: a no-op configure read the same files.
    pub(crate) listfiles: Option<BTreeSet<BString>>,
    pub(crate) mode: Mode,
    /// The generation decision: `noop`, `skip`, `rerun-only`, `filegen-only`, or
    /// `full`.
    pub(crate) f0: &'static str,
}

/// Move the old receipt to [`PREVIOUS`] and write a new receipt. A host error only
/// leaves no new receipt: the receipt is a report, not a build input.
pub(crate) fn write(host: &dyn Host, facts: &Facts<'_>) {
    let file = facts.binary.join(RECEIPT);
    let Some(dir) = file.parent() else {
        return;
    };
    let listfiles = match &facts.listfiles {
        Some(listfiles) => listfiles.clone(),
        None => read(host, &file)
            .map(|value| listfiles_of(&value))
            .unwrap_or_default(),
    };
    let value = render(host, facts, &listfiles);
    if host.create_dir_all(dir).is_err() {
        return;
    }
    let previous = facts.binary.join(PREVIOUS);
    if host.metadata(&file, Follow::No).is_ok() {
        let _ = host.rename(&file, &previous);
    }
    let mut bytes = write_compact(&value);
    bytes.push(b'\n');
    let now = host.now();
    let temp = dir.join(format!(
        ".why.v1.json.{}-{}-{}.tmp",
        host.system().pid,
        now.secs,
        now.nanos
    ));
    if host.write(&temp, &bytes, WriteMode::CreateNew).is_err() {
        return;
    }
    if host.rename(&temp, &file).is_err() {
        let _ = host.remove_file(&temp);
    }
}

/// Read and parse a receipt.
pub(crate) fn read(host: &dyn Host, file: &Path) -> Option<Value> {
    let bytes = host.read(file, ReadRange::All { limit: MAX_BYTES }).ok()?;
    let budget = ParseBudget::artifact(usize::try_from(MAX_BYTES).ok()?);
    wefti_json::parse_bounded(&bytes, &ReadOptions::default(), &budget).ok()
}

/// The `listfiles` array of a receipt.
pub(crate) fn listfiles_of(value: &Value) -> BTreeSet<BString> {
    value
        .get("listfiles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_bytes)
                .take(MAX_ITEMS)
                .map(BString::from)
                .collect()
        })
        .unwrap_or_default()
}

/// The listfiles of the configured project: each directory's listfiles.
pub(crate) fn project_listfiles(model: &wefti_model::ProjectModel) -> BTreeSet<BString> {
    model
        .dirs()
        .flat_map(|(_, dir)| dir.listfiles.iter().cloned())
        .take(MAX_ITEMS)
        .collect()
}

fn render(host: &dyn Host, facts: &Facts<'_>, listfiles: &BTreeSet<BString>) -> Value {
    let string = |text: &str| Value::String(text.into());
    let bytes = |text: &[u8]| Value::String(text.into());
    let native = |dir: &Path| Value::String(path::from_native_cmake(dir));
    let now = host.now();
    let timestamp = jiff::Timestamp::from_second(now.secs).map_or_else(
        |_| String::new(),
        |time| time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    );
    let generator = facts
        .cache
        .get(b"CMAKE_GENERATOR")
        .map_or_else(BString::default, |entry| entry.value.clone());
    let digests: BTreeMap<BString, Value> = listfiles
        .iter()
        .map(|file| (file.clone(), string(&file_stamp(host, file))))
        .collect();
    let (cache_digest, cache_entries) = cache_digests(facts.cache);
    let mut env = BTreeMap::new();
    let mut env_text = Vec::new();
    for name in ENV_KEYS {
        if let Some(value) = host.env_get(name.as_bytes()) {
            env_text.extend_from_slice(name.as_bytes());
            env_text.push(b'=');
            env_text.extend_from_slice(&value);
            env_text.push(b'\n');
            env.insert(BString::from(*name), Value::String(value));
        }
    }
    Value::Object(BTreeMap::from([
        ("schemaVersion".into(), Value::UInt(1)),
        ("timestampUtc".into(), string(&timestamp)),
        ("generator".into(), Value::String(generator)),
        ("sourceDir".into(), native(facts.source)),
        ("binaryDir".into(), native(facts.binary)),
        ("mode".into(), string(facts.mode.as_str())),
        ("f0Decision".into(), string(facts.f0)),
        (
            "listfiles".into(),
            Value::Array(listfiles.iter().map(|file| bytes(file)).collect()),
        ),
        ("listfileDigests".into(), Value::Object(digests)),
        ("cacheDigest".into(), string(&cache_digest)),
        ("cacheEntries".into(), Value::Object(cache_entries)),
        (
            "envDigest".into(),
            string(&short(&HashAlgo::Sha256.hex_digest(&env_text), 64)),
        ),
        ("envVars".into(), Value::Object(env)),
        (
            "argv".into(),
            Value::Array(facts.argv.iter().map(|arg| bytes(arg)).collect()),
        ),
    ]))
}

/// The size and modification time of a listfile, or `missing`.
fn file_stamp(host: &dyn Host, file: &[u8]) -> String {
    match host.metadata(&path::to_native(file), Follow::Yes) {
        Ok(metadata) => format!(
            "{}:{}.{:09}",
            metadata.len, metadata.mtime.secs, metadata.mtime.nanos
        ),
        Err(_) => "missing".into(),
    }
}

/// The digest of all cache entries, and a short digest of each entry that is not
/// `INTERNAL`.
fn cache_digests(cache: &Cache) -> (String, BTreeMap<BString, Value>) {
    let mut entries: Vec<_> = cache.iter().collect();
    wefti_base::sort::sort_unstable_by_dyn(&mut entries, &mut |a, b| a.0.cmp(b.0));
    let mut all = Vec::new();
    let mut each = BTreeMap::new();
    for (name, entry) in entries {
        let mut text = Vec::with_capacity(entry.value.len().saturating_add(16));
        text.extend_from_slice(entry.ty.as_str().as_bytes());
        text.push(0);
        text.extend_from_slice(&entry.value);
        all.extend_from_slice(name);
        all.push(0);
        all.extend_from_slice(&text);
        all.push(b'\n');
        if entry.ty != CacheType::Internal && each.len() < MAX_ITEMS {
            each.insert(
                BString::from(name.as_slice()),
                Value::String(short(&HashAlgo::Sha256.hex_digest(&text), 16).into()),
            );
        }
    }
    (short(&HashAlgo::Sha256.hex_digest(&all), 64), each)
}

fn short(hex: &str, len: usize) -> String {
    hex.get(..len).unwrap_or(hex).to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use wefti_host::{Host, PureHost};
    use wefti_model::{Cache, CacheEntry, CacheType};

    use super::{Facts, Mode, PREVIOUS, RECEIPT, listfiles_of, read, write};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn cache(value: &str) -> Cache {
        let mut cache = Cache::default();
        cache.insert(
            "CMAKE_BUILD_TYPE".into(),
            CacheEntry {
                value: value.into(),
                ty: CacheType::String,
                help: "".into(),
                advanced: false,
                props: Default::default(),
            },
        );
        cache
    }

    #[test]
    fn a_receipt_rotates_and_keeps_the_listfiles_of_a_noop() -> TestResult {
        let host = PureHost::default();
        host.seed_file(Path::new("/work/CMakeLists.txt"), b"project(x)\n")?;
        let argv = ["wefti".into()];
        let cache = cache("Debug");
        let mut facts = Facts {
            argv: &argv,
            source: Path::new("/work"),
            binary: Path::new("/work/out"),
            cache: &cache,
            listfiles: Some(["/work/CMakeLists.txt".into()].into()),
            mode: Mode::Full,
            f0: "full",
        };
        write(&host, &facts);
        let first = read(&host, &Path::new("/work/out").join(RECEIPT)).ok_or("no receipt")?;
        assert_eq!(first.get("mode").and_then(|v| v.as_str()), Some("full"));
        facts.listfiles = None;
        facts.mode = Mode::Noop;
        facts.f0 = "noop";
        write(&host, &facts);
        let second = read(&host, &Path::new("/work/out").join(RECEIPT)).ok_or("no receipt")?;
        let previous = read(&host, &Path::new("/work/out").join(PREVIOUS)).ok_or("no previous")?;
        assert_eq!(previous, first);
        assert_eq!(listfiles_of(&second), listfiles_of(&first));
        assert_eq!(second.get("mode").and_then(|v| v.as_str()), Some("noop"));
        let digests = second.get("listfileDigests").ok_or("no digests")?;
        assert!(digests.get("/work/CMakeLists.txt").is_some());
        // The receipt holds a digest of each cache value, not the value.
        let bytes = host.read(
            &Path::new("/work/out").join(RECEIPT),
            wefti_host::ReadRange::All { limit: 1 << 20 },
        )?;
        assert!(!String::from_utf8_lossy(&bytes).contains("Debug"));
        Ok(())
    }
}

//! The configure receipt `CMakeFiles/wefti/why.v1.json`.
//!
//! After each Native configure that succeeds, the receipt of the previous configure
//! moves to `why.prev.v1.json`, and a new receipt records the inputs of this
//! configure: the listfiles, the cache, key environment variables, and the command
//! line. `wefti explain --why-rebuilt` compares the two receipts, and `wefti watch`
//! reads the `listfiles` array.
//!
//! The receipt stores digests for cache values, command-line definitions, and
//! environment values. It reads listfile metadata to track listfile changes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use wefti_base::BString;
use wefti_base::hash::HashAlgo;
use wefti_host::{Host, ReadRange, WriteMode, path};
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

/// The environment variables that the receipt fingerprints.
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
    pub(crate) listfile_digests: Option<&'a BTreeMap<BString, wefti_eval::journal::JournalDigest>>,
    pub(crate) mode: Mode,
    /// The generation decision, which includes `partial-leaf` when F2 runs.
    pub(crate) f0: &'static str,
}

/// Move the old receipt to [`PREVIOUS`] and write a new receipt. A host error only
/// leaves no new receipt: the receipt is a report, not a build input.
pub(crate) fn write(host: &dyn Host, facts: &Facts<'_>) {
    let file = facts.binary.join(RECEIPT);
    let Some(dir) = file.parent() else {
        return;
    };
    let prior = read(host, &file);
    let listfiles = match &facts.listfiles {
        Some(listfiles) => listfiles.clone(),
        None => prior.as_ref().map(listfiles_of).unwrap_or_default(),
    };
    let value = render(host, facts, &listfiles, prior.as_ref());
    if host.create_dir_all(dir).is_err() {
        return;
    }
    let previous = facts.binary.join(PREVIOUS);
    if let Some(prior) = prior {
        write_file(host, dir, &previous, &prior);
    }
    write_file(host, dir, &file, &value);
}

fn write_file(host: &dyn Host, dir: &Path, file: &Path, value: &Value) {
    let mut bytes = write_compact(value);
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
    if host.rename(&temp, file).is_err() {
        let _ = host.remove_file(&temp);
    }
}

/// Read and parse a receipt.
pub(crate) fn read(host: &dyn Host, file: &Path) -> Option<Value> {
    let bytes = host.read(file, ReadRange::All { limit: MAX_BYTES }).ok()?;
    let budget = ParseBudget::artifact(usize::try_from(MAX_BYTES).ok()?);
    let mut value = wefti_json::parse_bounded(&bytes, &ReadOptions::default(), &budget).ok()?;
    if let Value::Object(fields) = &mut value {
        if let Some(Value::Object(env)) = fields.remove(b"envVars".as_slice()) {
            let digests = env
                .into_iter()
                .filter_map(|(name, value)| Some((name, fingerprint(value.as_bytes()?))))
                .collect();
            fields
                .entry("envDigests".into())
                .or_insert(Value::Object(digests));
            // Recompute this field from the new digests when a new receipt is written.
            fields.remove(b"envDigest".as_slice());
        }
        if let Some(Value::Array(argv)) = fields.remove(b"argv".as_slice()) {
            let mut definitions = match fields.remove(b"argFingerprints".as_slice()) {
                Some(Value::Object(values)) => values,
                _ => BTreeMap::new(),
            };
            let argv: Vec<_> = argv
                .iter()
                .filter_map(Value::as_bytes)
                .map(BString::from)
                .collect();
            let (argv, recovered) = argument_fields(&argv, Some(&definitions));
            definitions.extend(recovered);
            fields.insert("argv".into(), Value::Array(argv));
            fields.insert("argFingerprints".into(), Value::Object(definitions));
        }
    }
    Some(value)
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

fn render(
    host: &dyn Host,
    facts: &Facts<'_>,
    listfiles: &BTreeSet<BString>,
    prior: Option<&Value>,
) -> Value {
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
    let digests = prior
        .and_then(|receipt| receipt.get("listfileDigests"))
        .filter(|digests| {
            facts.mode == Mode::Noop
                && digests.as_object().is_some_and(|entries| {
                    entries.values().all(|value| {
                        value.as_bytes().is_some_and(|digest| {
                            digest.len() == 64 && digest.iter().all(u8::is_ascii_hexdigit)
                        })
                    })
                })
        })
        .cloned()
        .unwrap_or_else(|| {
            Value::Object(
                listfiles
                    .iter()
                    .filter_map(|file| {
                        let digest = facts
                            .listfile_digests
                            .and_then(|digests| digests.get(file))
                            .copied()
                            .or_else(|| {
                                wefti_eval::journal::file_digest(host, &path::to_native(file)).ok()
                            })?;
                        let mut hex = String::with_capacity(64);
                        for byte in digest.as_bytes() {
                            use std::fmt::Write as _;
                            let _ = write!(hex, "{byte:02x}");
                        }
                        Some((file.clone(), string(&hex)))
                    })
                    .collect(),
            )
        });
    let (cache_digest, cache_entries) = cache_digests(facts.cache);
    let env = Value::Object(
        ENV_KEYS
            .iter()
            .filter_map(|name| {
                Some((
                    BString::from(*name),
                    fingerprint(&host.env_get(name.as_bytes())?),
                ))
            })
            .collect(),
    );
    let (argv, definitions) = argument_fields(facts.argv, None);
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
        ("listfileDigests".into(), digests),
        ("cacheDigest".into(), string(&cache_digest)),
        ("cacheEntries".into(), Value::Object(cache_entries)),
        ("envDigest".into(), fingerprint(&write_compact(&env))),
        ("envDigests".into(), env),
        ("argv".into(), Value::Array(argv)),
        ("argFingerprints".into(), Value::Object(definitions)),
    ]))
}

fn fingerprint(value: &[u8]) -> Value {
    Value::string(HashAlgo::Sha256.hex_digest(value))
}

/// Keep flags and operands, with each cache definition reduced to a key and digest.
fn argument_fields(
    argv: &[BString],
    known: Option<&BTreeMap<BString, Value>>,
) -> (Vec<Value>, BTreeMap<BString, Value>) {
    let mut args = Vec::new();
    let mut definitions = BTreeMap::<BString, BString>::new();
    let mut argv = argv.iter();
    while let Some(arg) = argv.next() {
        let Some(attached) = arg.strip_prefix(b"-D") else {
            args.push(Value::String(arg.clone()));
            continue;
        };
        let operand = if attached.is_empty() {
            argv.next().map_or(attached, |arg| arg.as_slice())
        } else {
            attached
        };
        let Some(definition) = crate::cache::parse_definition(operand) else {
            if !attached.is_empty()
                && !attached.contains(&b'=')
                && known.is_some_and(|known| known.contains_key(arg))
            {
                args.push(Value::String(arg.clone()));
            }
            continue;
        };
        let mut name = BString::from("-D");
        name.extend_from_slice(definition.name);
        let mut value = BString::default();
        if let Some(ty) = definition.ty {
            value.extend_from_slice(ty);
        }
        value.push(b'=');
        value.extend_from_slice(definition.value);
        // Keep argument order and detect changes to repeated definitions.
        args.push(Value::String(name.clone()));
        definitions
            .entry(name)
            .or_default()
            .extend_from_slice(HashAlgo::Sha256.hex_digest(&value).as_bytes());
    }
    (
        args,
        definitions
            .into_iter()
            .map(|(name, values)| (name, fingerprint(&values)))
            .collect(),
    )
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
    use wefti_json::Value;
    use wefti_model::{Cache, CacheEntry, CacheType};

    use super::{Facts, MAX_BYTES, Mode, PREVIOUS, RECEIPT, listfiles_of, read, write};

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
    fn receipts_hash_defines_and_environment_values_including_legacy_receipts() -> TestResult {
        use crate::driver_tests::fixture_path;
        use wefti_host::ReadRange;

        let source = Path::new(fixture_path!("/work"));
        let binary = source.join("out");
        let host = PureHost::new(source.into(), source.join("wefti"));
        let cache = cache("Debug");
        let legacy = br#"{"argv":["wefti","-DMY_TOKEN=supersecret123"],"envVars":{"CFLAGS":"private-flag"}}"#;
        host.seed_file(&binary.join(RECEIPT), legacy)?;
        host.env_set(b"CFLAGS", Some(b"private-flag"));
        let argv = [
            "wefti".into(),
            "-DMY_TOKEN=supersecret123".into(),
            "-D".into(),
            "OTHER:STRING=second-secret".into(),
        ];
        write(
            &host,
            &Facts {
                argv: &argv,
                source,
                binary: &binary,
                cache: &cache,
                listfiles: None,
                listfile_digests: None,
                mode: Mode::Full,
                f0: "full",
            },
        );
        for name in [RECEIPT, PREVIOUS] {
            let path = binary.join(name);
            let bytes = host.read(&path, ReadRange::All { limit: 1 << 20 })?;
            let text = std::str::from_utf8(&bytes)?;
            for secret in ["supersecret123", "private-flag", "second-secret"] {
                assert!(!text.contains(secret));
            }
            let receipt = read(&host, &path).ok_or("no receipt")?;
            assert!(
                receipt
                    .get("argFingerprints")
                    .and_then(|v| v.get("-DMY_TOKEN"))
                    .is_some()
            );
            assert!(
                receipt
                    .get("envDigests")
                    .and_then(|v| v.get("CFLAGS"))
                    .is_some()
            );
        }
        Ok(())
    }

    #[test]
    fn a_receipt_rotates_and_keeps_the_listfiles_of_a_noop() -> TestResult {
        use crate::driver_tests::fixture_path;

        let source = Path::new(fixture_path!("/work"));
        let binary = source.join("out");
        let listfile = source.join("CMakeLists.txt");
        let listfile_cmake = wefti_host::path::from_native_cmake(&listfile);
        let host = PureHost::default();
        host.seed_file(&listfile, b"project(x)\n")?;
        let argv = ["wefti".into()];
        let cache = cache("Debug");
        let mut facts = Facts {
            argv: &argv,
            source,
            binary: &binary,
            cache: &cache,
            listfiles: Some([listfile_cmake.clone()].into()),
            listfile_digests: None,
            mode: Mode::Full,
            f0: "full",
        };
        write(&host, &facts);
        let first = read(&host, &binary.join(RECEIPT)).ok_or("no receipt")?;
        assert_eq!(first.get("mode").and_then(|v| v.as_str()), Some("full"));
        facts.listfiles = None;
        facts.mode = Mode::Noop;
        facts.f0 = "noop";
        write(&host, &facts);
        let second = read(&host, &binary.join(RECEIPT)).ok_or("no receipt")?;
        let previous = read(&host, &binary.join(PREVIOUS)).ok_or("no previous")?;
        assert_eq!(previous, first);
        assert_eq!(listfiles_of(&second), listfiles_of(&first));
        assert_eq!(second.get("mode").and_then(|v| v.as_str()), Some("noop"));
        let digests = second.get("listfileDigests").ok_or("no digests")?;
        assert!(
            digests
                .get(listfile_cmake.as_slice())
                .and_then(Value::as_bytes)
                .is_some_and(|value| value.len() == 64 && value.iter().all(u8::is_ascii_hexdigit))
        );
        // The receipt holds a digest of each cache value, not the value.
        let bytes = host.read(
            &binary.join(RECEIPT),
            wefti_host::ReadRange::All { limit: 1 << 20 },
        )?;
        assert!(!String::from_utf8_lossy(&bytes).contains("Debug"));
        Ok(())
    }

    #[test]
    fn rotation_sanitizes_a_receipt_that_already_has_argument_fingerprints() -> TestResult {
        use crate::driver_tests::fixture_path;

        let source = Path::new(fixture_path!("/work"));
        let binary = source.join("out");
        let host = PureHost::new(source.into(), source.join("wefti"));
        let hybrid = br#"{"argv":["wefti","-DSTABLE","-DTOKEN=attached-secret","-D","KEY:STRING=separate-secret"],"argFingerprints":{"-DSTABLE":"stable","-DTOKEN":"old"}}"#;
        host.seed_file(&binary.join(RECEIPT), hybrid)?;
        write(
            &host,
            &Facts {
                argv: &["wefti".into()],
                source,
                binary: &binary,
                cache: &cache("Debug"),
                listfiles: None,
                listfile_digests: None,
                mode: Mode::Full,
                f0: "full",
            },
        );
        let file = binary.join(PREVIOUS);
        let bytes = host.read_regular(&file, MAX_BYTES)?;
        let text = std::str::from_utf8(&bytes)?;
        assert!(!text.contains("attached-secret"));
        assert!(!text.contains("separate-secret"));
        let previous = read(&host, &file).ok_or("no previous receipt")?;
        let definitions = previous.get("argFingerprints").ok_or("no fingerprints")?;
        assert_eq!(
            definitions.get("-DSTABLE").and_then(Value::as_str),
            Some("stable")
        );
        assert!(definitions.get("-DKEY").is_some());
        assert_ne!(
            definitions.get("-DTOKEN").and_then(Value::as_str),
            Some("old")
        );
        Ok(())
    }
}

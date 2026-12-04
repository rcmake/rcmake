use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_host::{FileKind, Follow, Host, path::to_native};
use wefti_json::Value;

use super::{ExplainError, build_dir, read_json, read_optional, schema, text};

const CURRENT: &str = "why.v1.json";
const PREVIOUS: &str = "why.prev.v1.json";

pub(super) fn build_artifact_dirs(
    host: &dyn Host,
    build: &Path,
) -> Result<Option<(PathBuf, PathBuf)>, ExplainError> {
    let build = match host.canonicalize_fresh(build) {
        Ok(build) => build,
        Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ExplainError::Read(error)),
    };
    let cmake_files = build.join("CMakeFiles");
    let artifacts = cmake_files.join("wefti");
    for path in [&cmake_files, &artifacts] {
        match host.metadata(path, Follow::No) {
            Ok(metadata) if metadata.kind == FileKind::Dir => {}
            Ok(_) => return Err(schema(path, "build artifact directory")),
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ExplainError::Read(error)),
        }
    }
    match host.canonicalize_fresh(&artifacts) {
        Ok(real) if real == artifacts => Ok(Some((build, real))),
        Ok(_) => Err(schema(&artifacts, "build artifact directory")),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ExplainError::Read(error)),
    }
}

/// Changes between the two most recent configure receipts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListfileChanges {
    /// Paths present only in the current receipt.
    pub added: Vec<BString>,
    /// Paths present only in the previous receipt.
    pub removed: Vec<BString>,
    /// Paths with a different recorded fingerprint.
    pub changed: Vec<BString>,
}

/// Summary of the most recent configure receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigureExplainSummary {
    /// Configure mode, such as `full`, `incremental`, or `noop`.
    pub mode: BString,
    /// Generation decision, such as `full`, `skip`, or `rerun-only`.
    pub f0_decision: BString,
    /// CMake generator name, when available.
    pub generator: Option<BString>,
    /// Listfiles in the current receipt.
    pub listfiles: Vec<BString>,
    /// Changes since the previous receipt, if that receipt exists.
    pub listfile_changes: Option<ListfileChanges>,
    /// Target names if the receipt has a target inventory.
    pub targets: Option<Vec<BString>>,
}

/// Configure information for a target named by a caller, such as an editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetExplainSummary<'a> {
    /// Target name supplied by the caller.
    pub target: &'a [u8],
    /// Whether the target occurs in the receipt's inventory, if available.
    pub recorded: Option<bool>,
    /// The configure receipt shared by the target summaries.
    pub configure: &'a ConfigureExplainSummary,
}

impl ConfigureExplainSummary {
    /// Read a saved receipt that belongs to this source directory.
    ///
    /// Return `Ok(None)` if there is no receipt or its source cannot be verified.
    ///
    /// # Errors
    ///
    /// Return an error if an artifact exists but cannot be read or interpreted.
    pub fn read_for_source(
        host: &dyn Host,
        build: &Path,
        source: &Path,
    ) -> Result<Option<Self>, ExplainError> {
        let root = match host.canonicalize_fresh(source) {
            Ok(root) => root,
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ExplainError::Read(error)),
        };
        read_summary(host, build, Some(&root))
    }

    /// Create a summary for a target found in a listfile or a build model.
    #[must_use]
    pub fn target<'a>(&'a self, name: &'a [u8]) -> TargetExplainSummary<'a> {
        let recorded = self.targets.as_ref().map(|targets| {
            targets
                .binary_search_by(|target| target.as_slice().cmp(name))
                .is_ok()
        });
        TargetExplainSummary {
            target: name,
            recorded,
            configure: self,
        }
    }
}

/// Read the current configure receipt and compare its listfiles with the prior receipt.
///
/// An empty or missing generator field can use the generator in `CMakeCache.txt`.
/// A missing current receipt returns `Ok(None)`. A relative build directory is
/// resolved against the host's initial working directory.
///
/// # Errors
///
/// Returns an error if an artifact exists but cannot be read or interpreted.
pub fn read_configure_summary(
    host: &dyn Host,
    build: &Path,
) -> Result<Option<ConfigureExplainSummary>, ExplainError> {
    read_summary(host, build, None)
}

fn read_summary(
    host: &dyn Host,
    build: &Path,
    source: Option<&Path>,
) -> Result<Option<ConfigureExplainSummary>, ExplainError> {
    let Some((build, artifacts)) = build_artifact_dirs(host, &build_dir(host, build))? else {
        return Ok(None);
    };
    let cache_path = build.join("CMakeCache.txt");
    let cache = if source.is_some() {
        read_optional(host, &cache_path)?
    } else {
        None
    };
    let cache_home = cache_entry(cache.as_deref(), b"CMAKE_HOME_DIRECTORY:INTERNAL=");
    let receipt_home = |receipt: &Value| {
        receipt
            .get("sourceDir")
            .or_else(|| receipt.get("source"))
            .map(|value| value.as_bytes().map(to_native))
    };
    let matches_source = |recorded: &Path| {
        recorded.is_absolute()
            && source.is_some_and(|root| {
                host.canonicalize_fresh(recorded)
                    .is_ok_and(|path| path == root)
            })
    };
    let cache_matches = cache_home.map(|home| matches_source(&to_native(home)));
    let receipt_matches = |receipt: &Value| {
        receipt_home(receipt).map(|home| home.as_deref().is_some_and(matches_source))
    };
    if cache_matches == Some(false) {
        return Ok(None);
    }
    let path = artifacts.join(CURRENT);
    let Some(current) = read_json(host, &path)? else {
        return Ok(None);
    };
    if source.is_some() {
        let current_matches = receipt_matches(&current);
        if current_matches == Some(false)
            || (cache_matches != Some(true) && current_matches != Some(true))
        {
            return Ok(None);
        }
    }
    let listfiles = receipt_listfiles(&current, &path)?;
    let previous_path = artifacts.join(PREVIOUS);
    let listfile_changes = read_json(host, &previous_path)?
        .filter(|previous| {
            source.is_none() || receipt_matches(previous).unwrap_or(cache_matches == Some(true))
        })
        .map(|previous| {
            let previous = receipt_listfiles(&previous, &previous_path)?;
            Ok::<_, ExplainError>(compare(&previous, &listfiles))
        })
        .transpose()?;
    let mode = text(&current, "mode").ok_or_else(|| schema(&path, "configure mode"))?;
    let f0_decision =
        text(&current, "f0Decision").ok_or_else(|| schema(&path, "generation decision"))?;
    let generator =
        if let Some(generator) = text(&current, "generator").filter(|name| !name.is_empty()) {
            Some(generator)
        } else {
            let cache = if source.is_some() {
                cache
            } else {
                read_optional(host, &cache_path)?
            };
            cache_entry(cache.as_deref(), b"CMAKE_GENERATOR:INTERNAL=")
                .filter(|name| !name.is_empty())
                .map(BString::from)
        };
    let targets = current
        .get("targets")
        .map(|targets| {
            let entries = targets
                .as_array()
                .ok_or_else(|| schema(&path, "target inventory"))?;
            let mut names = entries
                .iter()
                .map(|entry| {
                    entry
                        .as_bytes()
                        .or_else(|| entry.get("name").and_then(Value::as_bytes))
                        .map(BString::from)
                        .ok_or_else(|| schema(&path, "target name"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            names.sort_unstable();
            names.dedup();
            Ok::<_, ExplainError>(names)
        })
        .transpose()?;
    Ok(Some(ConfigureExplainSummary {
        mode,
        f0_decision,
        generator,
        listfiles: listfiles.into_keys().map(BString::from).collect(),
        listfile_changes,
        targets,
    }))
}

fn cache_entry<'a>(cache: Option<&'a [u8]>, prefix: &[u8]) -> Option<&'a [u8]> {
    cache?
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            line.strip_suffix(b"\r")
                .unwrap_or(line)
                .strip_prefix(prefix)
        })
        .next_back()
}

type Listfiles<'a> = BTreeMap<&'a [u8], Option<&'a [u8]>>;

fn receipt_listfiles<'a>(value: &'a Value, path: &Path) -> Result<Listfiles<'a>, ExplainError> {
    if value.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
        return Err(schema(path, "configure receipt schema"));
    }
    let mut files = BTreeMap::new();
    if let Some(listfiles) = value.get("listfiles") {
        let listfiles = listfiles
            .as_array()
            .ok_or_else(|| schema(path, "listfile list"))?;
        for file in listfiles {
            files.insert(
                file.as_bytes()
                    .ok_or_else(|| schema(path, "listfile path"))?,
                None,
            );
        }
    }
    if let Some(digests) = value.get("listfileDigests") {
        let digests = digests
            .as_object()
            .ok_or_else(|| schema(path, "listfile digests"))?;
        for (name, digest) in digests {
            let digest = digest
                .as_bytes()
                .ok_or_else(|| schema(path, "listfile digest"))?;
            files.insert(name.as_slice(), Some(digest));
        }
    }
    Ok(files)
}

fn compare(previous: &Listfiles<'_>, current: &Listfiles<'_>) -> ListfileChanges {
    let mut changes = ListfileChanges::default();
    for (&path, &digest) in current {
        match (previous.get(path), digest) {
            (None, _) => changes.added.push(path.into()),
            (Some(Some(old)), Some(new)) if *old != new => changes.changed.push(path.into()),
            _ => {}
        }
    }
    changes.removed = previous
        .keys()
        .filter(|path| !current.contains_key(**path))
        .map(|&path| path.into())
        .collect();
    changes
}

#[cfg(test)]
mod tests {
    use wefti_host::{PureHost, WriteMode};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn test_host() -> PureHost {
        let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        PureHost::new(root.into(), root.join("wefti"))
    }

    #[test]
    fn explain_readers_reject_linked_artifact_parents() -> TestResult {
        for (link, suffix) in [("CMakeFiles", "wefti"), ("CMakeFiles/wefti", "")] {
            let host = test_host();
            let root = host.initial_cwd();
            let build = root.join("build");
            let external = root.join("external");
            host.seed_file(
                &external.join(suffix).join(CURRENT),
                br#"{"schemaVersion":1,"mode":"full","f0Decision":"full","generator":"Ninja"}"#,
            )?;
            host.seed_file(
                &external.join(suffix).join("find-trace.v1.json"),
                br#"{"schema":"wefti-find-trace-v1","completed":true,"calls":[]}"#,
            )?;
            let parent = build.join(link);
            host.create_dir_all(parent.parent().ok_or("Missing parent directory.")?)?;
            host.symlink(&external, &parent)?;

            assert!(matches!(
                read_configure_summary(&host, &build),
                Err(ExplainError::Schema {
                    field: "build artifact directory",
                    ..
                })
            ));
            assert!(matches!(
                crate::explain::read_package_summaries(&host, &build),
                Err(ExplainError::Schema {
                    field: "build artifact directory",
                    ..
                })
            ));
        }
        Ok(())
    }

    #[test]
    fn explain_receipt_requires_a_verified_source() -> TestResult {
        let host = test_host();
        let root = host.initial_cwd();
        let foreign = root.join("foreign");
        host.create_dir_all(&foreign)?;
        let build = root.join("build");
        let receipt = build.join("CMakeFiles/wefti").join(CURRENT);
        let previous = receipt.with_file_name(PREVIOUS);
        let cache = build.join("CMakeCache.txt");
        let input = |directory: &Path| {
            let value = Value::object_from([
                ("schemaVersion", Value::UInt(1)),
                ("mode", Value::string("full")),
                ("f0Decision", Value::string("full")),
                ("generator", Value::string("Ninja")),
                (
                    "sourceDir",
                    Value::String(wefti_host::path::from_native_cmake(directory)),
                ),
                (
                    "listfiles",
                    Value::Array(vec![Value::string("CMakeLists.txt")]),
                ),
            ]);
            wefti_json::write_compact(&value)
        };

        host.seed_file(
            &receipt,
            br#"{"schemaVersion":1,"mode":"full","f0Decision":"full","generator":"Ninja"}"#,
        )?;
        assert_eq!(
            ConfigureExplainSummary::read_for_source(&host, &build, &root)?,
            None
        );

        host.write(&receipt, &input(&root), WriteMode::Truncate)?;
        host.seed_file(&previous, &input(&foreign))?;
        let summary = ConfigureExplainSummary::read_for_source(&host, &build, &root)?
            .ok_or("Missing receipt with a matching source.")?;
        assert!(summary.listfile_changes.is_none());

        let foreign_cache = format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={}\n",
            wefti_host::path::from_native_cmake(&foreign)
        );
        host.seed_file(&cache, foreign_cache.as_bytes())?;
        assert_eq!(
            ConfigureExplainSummary::read_for_source(&host, &build, &root)?,
            None
        );
        Ok(())
    }
}

use std::collections::BTreeMap;
use std::path::Path;

use wefti_base::BString;
use wefti_host::Host;
use wefti_json::Value;

use super::{ExplainError, build_dir, read_json, read_optional, schema, text};

const CURRENT: &str = "CMakeFiles/wefti/why.v1.json";
const PREVIOUS: &str = "CMakeFiles/wefti/why.prev.v1.json";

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
    let build = build_dir(host, build);
    let path = build.join(CURRENT);
    let Some(current) = read_json(host, &path)? else {
        return Ok(None);
    };
    let listfiles = receipt_listfiles(&current, &path)?;
    let previous_path = build.join(PREVIOUS);
    let listfile_changes = read_json(host, &previous_path)?
        .map(|previous| {
            let previous = receipt_listfiles(&previous, &previous_path)?;
            Ok::<_, ExplainError>(compare(&previous, &listfiles))
        })
        .transpose()?;
    let mode = text(&current, "mode").ok_or_else(|| schema(&path, "configure mode"))?;
    let f0_decision =
        text(&current, "f0Decision").ok_or_else(|| schema(&path, "generation decision"))?;
    let mut generator = text(&current, "generator").filter(|name| !name.is_empty());
    if generator.is_none()
        && let Some(cache) = read_optional(host, &build.join("CMakeCache.txt"))?
    {
        generator = cache.split(|&byte| byte == b'\n').find_map(|line| {
            let name = line.strip_prefix(b"CMAKE_GENERATOR:INTERNAL=")?;
            let name = name.strip_suffix(b"\r").unwrap_or(name);
            (!name.is_empty()).then(|| BString::from(name))
        });
    }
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

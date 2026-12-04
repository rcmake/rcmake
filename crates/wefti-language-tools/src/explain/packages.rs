use std::collections::BTreeSet;
use std::path::Path;

use wefti_base::BString;
use wefti_host::Host;
use wefti_json::Value;

use super::{ExplainError, build_dir, configure::build_artifact_dirs, read_json, schema, text};

const TRACE: &str = "find-trace.v1.json";

/// The recorded outcome of a package lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageOutcome {
    /// CMake found the package.
    Found,
    /// CMake did not find the package.
    NotFound,
    /// A setting disabled the lookup.
    Disabled,
    /// The lookup failed with an error.
    Error,
}

/// Source location of a recorded package lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageCallSite {
    /// Source listfile path.
    pub file: BString,
    /// One-based line number.
    pub line: u64,
}

/// Compact information about one recorded `find_package()` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageExplainSummary {
    /// Package name as requested.
    pub name: BString,
    /// Lookup number in the configure run.
    pub ordinal: u64,
    /// Source location of the call, when available.
    pub call_site: Option<PackageCallSite>,
    /// The recorded lookup outcome.
    pub outcome: PackageOutcome,
    /// Package version reported by the lookup.
    pub version: Option<BString>,
    /// Selected CMake config or Common Package Specification file.
    pub config_file: Option<BString>,
    /// Selected module, config, or package specification file.
    pub selected_file: Option<BString>,
    /// Distinct candidate paths in recorded search order.
    pub search_paths: Vec<BString>,
    /// Number of candidate records omitted by the trace writer.
    pub candidates_omitted: u64,
}

/// The package lookups recorded during the last configure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageTraceSummary {
    /// Build directory recorded in the trace header, when available.
    pub build: Option<BString>,
    /// Top-level source directory recorded in the trace header, when available.
    pub source: Option<BString>,
    /// Whether the configure ran to completion.
    pub completed: bool,
    /// Number of package calls omitted by the trace writer.
    pub omitted_calls: u64,
    /// One summary for each recorded call, in call order.
    pub calls: Vec<PackageExplainSummary>,
}

/// Read the saved package trace. A missing trace returns `Ok(None)`.
///
/// A relative build directory is resolved against the host's initial working
/// directory. The reader keeps repeated calls to the same package so a caller
/// can match each result to its source location.
///
/// # Errors
///
/// Returns an error if the trace cannot be read within its limits, has invalid
/// JSON, or has an unsupported schema or invalid summary fields.
pub fn read_package_summaries(
    host: &dyn Host,
    build: &Path,
) -> Result<Option<PackageTraceSummary>, ExplainError> {
    let Some((_, artifacts)) = build_artifact_dirs(host, &build_dir(host, build))? else {
        return Ok(None);
    };
    let path = artifacts.join(TRACE);
    let Some(trace) = read_json(host, &path)? else {
        return Ok(None);
    };
    if trace.get("schema").and_then(Value::as_str) != Some("wefti-find-trace-v1") {
        return Err(schema(&path, "package trace schema"));
    }
    let calls = trace
        .get("calls")
        .and_then(Value::as_array)
        .ok_or_else(|| schema(&path, "package trace calls"))?
        .iter()
        .map(|call| summarize(call).ok_or_else(|| schema(&path, "package call")))
        .collect::<Result<Vec<_>, _>>()?;
    let identity = |field| {
        trace
            .get(field)
            .map(|value| {
                value
                    .as_bytes()
                    .map(BString::from)
                    .ok_or_else(|| schema(&path, field))
            })
            .transpose()
    };
    Ok(Some(PackageTraceSummary {
        build: identity("build")?,
        source: identity("source")?,
        completed: trace
            .get("completed")
            .and_then(Value::as_bool)
            .ok_or_else(|| schema(&path, "package trace completion status"))?,
        omitted_calls: count(&trace, "omitted_calls"),
        calls,
    }))
}

fn count(value: &Value, field: &str) -> u64 {
    value.get(field).and_then(Value::as_u64).unwrap_or(0)
}

fn summarize(call: &Value) -> Option<PackageExplainSummary> {
    let outcome = match call.get("outcome")?.as_str()? {
        "found" => PackageOutcome::Found,
        "not_found" => PackageOutcome::NotFound,
        "disabled" => PackageOutcome::Disabled,
        "error" => PackageOutcome::Error,
        _ => return None,
    };
    let selected = call.get("selected");
    let selected_file = selected
        .and_then(|item| text(item, "file"))
        .filter(|file| !file.is_empty());
    let config_file = if matches!(
        selected
            .and_then(|item| item.get("mode"))
            .and_then(Value::as_str),
        Some("config" | "cps")
    ) {
        selected_file.clone()
    } else {
        None
    };
    let mut paths = BTreeSet::new();
    let mut search_paths = Vec::new();
    if let Some(candidates) = call.get("candidates") {
        for candidate in candidates.as_array()? {
            let path = candidate.get("path")?.as_bytes()?;
            if !path.is_empty() && paths.insert(path) {
                search_paths.push(path.into());
            }
        }
    }
    let call_site = call
        .get("call")
        .and_then(Value::as_array)
        .and_then(<[Value]>::first)
        .and_then(|frame| {
            Some(PackageCallSite {
                file: text(frame, "file")?,
                line: frame.get("line")?.as_u64()?,
            })
        });
    Some(PackageExplainSummary {
        name: text(call, "name")?,
        ordinal: call.get("ordinal")?.as_u64()?,
        call_site,
        outcome,
        version: text(call, "version").or_else(|| selected.and_then(|item| text(item, "version"))),
        config_file,
        selected_file,
        search_paths,
        candidates_omitted: count(call, "candidates_omitted"),
    })
}

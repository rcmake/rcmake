//! Read summaries from the artifacts of the last Wefti configure.
//!
//! These readers use [`Host`] for all file access. They do not run CMake, Ninja,
//! or a new configure. The data describes a recorded run and can be out of date.

use core::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_host::{Host, HostError};
use wefti_json::{JsonError, ParseBudget, ReadOptions, Value, parse_bounded};

mod configure;
mod markdown;
mod packages;

pub use configure::{
    ConfigureExplainSummary, ListfileChanges, TargetExplainSummary, read_configure_summary,
};
pub use packages::{
    PackageCallSite, PackageExplainSummary, PackageOutcome, PackageTraceSummary,
    read_package_summaries,
};

const MAX_ARTIFACT_BYTES: usize = 16 << 20;

/// An explanation artifact could not be read or interpreted.
#[derive(Debug)]
pub enum ExplainError {
    /// The host could not read the artifact within its size limit.
    Read(HostError),
    /// The artifact contains invalid JSON or exceeds a parser limit.
    Json {
        /// Path of the artifact.
        path: PathBuf,
        /// The first JSON error.
        error: JsonError,
    },
    /// The artifact has an unsupported schema or invalid fields.
    Schema {
        /// Path of the artifact.
        path: PathBuf,
        /// The invalid section or field.
        field: &'static str,
    },
}

impl fmt::Display for ExplainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Json { path, error } => write!(f, "Invalid JSON in {}. {error}", path.display()),
            Self::Schema { path, field } => write!(f, "Invalid {field} in {}.", path.display()),
        }
    }
}

impl std::error::Error for ExplainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Json { error, .. } => Some(error),
            Self::Schema { .. } => None,
        }
    }
}

fn build_dir(host: &dyn Host, dir: &Path) -> PathBuf {
    if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        host.initial_cwd().join(dir)
    }
}

fn read_optional(host: &dyn Host, path: &Path) -> Result<Option<Vec<u8>>, ExplainError> {
    match host.read_regular(path, MAX_ARTIFACT_BYTES as u64) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ExplainError::Read(error)),
    }
}

fn read_json(host: &dyn Host, path: &Path) -> Result<Option<Value>, ExplainError> {
    let Some(bytes) = read_optional(host, path)? else {
        return Ok(None);
    };
    parse_bounded(
        &bytes,
        &ReadOptions::default(),
        &ParseBudget::artifact(MAX_ARTIFACT_BYTES),
    )
    .map(Some)
    .map_err(|error| ExplainError::Json {
        path: path.to_path_buf(),
        error,
    })
}

fn schema(path: &Path, field: &'static str) -> ExplainError {
    ExplainError::Schema {
        path: path.to_path_buf(),
        field,
    }
}

fn text(value: &Value, field: &str) -> Option<BString> {
    value
        .get(field)
        .and_then(Value::as_bytes)
        .map(BString::from)
}

#[cfg(test)]
mod tests;

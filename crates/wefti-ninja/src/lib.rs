// SPDX-License-Identifier: MIT OR Apache-2.0

//! Built-in Ninja-compatible build executor for Wefti (ADR-068).
//!
//! All filesystem and subprocess access goes through [`wefti_host::Host`].

#![forbid(unsafe_code)]

use std::path::PathBuf;

/// Ninja tool version advertised by Wefti's built-in executor.
pub const NINJA_COMPAT_VERSION: &str = "1.13.2";

/// Execution options for a Ninja build invocation.
#[derive(Clone)]
pub struct BuildOptions {
    /// Working build directory containing `build.ninja`.
    pub dir: PathBuf,
    /// Optional manifest filename relative to [`Self::dir`] (defaults to `build.ninja`).
    pub manifest: Option<PathBuf>,
    /// Explicit target names to build (empty selects manifest defaults or all).
    pub targets: Vec<String>,
    /// Maximum concurrent build jobs (`None` uses default parallelism).
    pub jobs: Option<usize>,
    /// Stop after this many failures (`0` keeps going until no more work can run).
    pub keep_going: usize,
    /// Print commands without executing them.
    pub dry_run: bool,
    /// Print every executed command line.
    pub verbose: bool,
    /// Optional directory for Chrome Trace and critical-path profile outputs.
    pub profile_dir: Option<PathBuf>,
    /// Optional check that returns true when the build must stop dispatching work.
    pub cancel: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Optional process environment. By default, commands inherit the host environment.
    pub env: Option<Vec<(wefti_base::BString, wefti_base::BString)>>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            manifest: None,
            targets: Vec::new(),
            jobs: None,
            keep_going: 1,
            dry_run: false,
            verbose: false,
            profile_dir: None,
            cancel: None,
            env: None,
        }
    }
}

mod build_log;
mod depfile;
mod deps_log;
mod dirty;
mod dyndep;
mod eval;
mod graph;
mod lexer;
mod msvc;
mod parser;
mod plan;
mod run;
mod status;
/// Ninja maintenance and inspection tools.
pub mod tools;
mod trace;

pub use graph::Manifest;
pub use parser::parse_manifest;
pub use run::run_build;
pub use tools::{restat_paths, run_tool};

/// Summary of a completed build invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuildOutcome {
    /// Number of commands completed successfully or printed in a dry run.
    pub edges_built: usize,
    /// Number of commands that failed.
    pub failed: usize,
    /// Number of times a generated manifest was reloaded.
    pub reloads: usize,
    /// Whether an interrupt stopped the build.
    pub interrupted: bool,
}

/// Error from parsing, planning, or running a Ninja build.
#[derive(Debug)]
pub enum NinjaError {
    /// A host operation failed.
    Host(wefti_host::HostError),
    /// A build file or graph is invalid.
    Invalid(String),
}

impl std::fmt::Display for NinjaError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(error) => error.fmt(formatter),
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for NinjaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Host(error) => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<wefti_host::HostError> for NinjaError {
    fn from(error: wefti_host::HostError) -> Self {
        Self::Host(error)
    }
}

use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use wefti_host::{Host, ReadRange, WriteMode};

fn invalid(message: impl Into<String>) -> NinjaError {
    NinjaError::Invalid(message.into())
}

fn read_optional(host: &dyn Host, path: &Path, limit: u64) -> Result<Option<Vec<u8>>, NinjaError> {
    match host.read(path, ReadRange::All { limit }) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_optional(host: &dyn Host, path: &Path) -> Result<bool, NinjaError> {
    match host.remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn atomic_write(host: &dyn Host, path: &Path, data: &[u8]) -> Result<(), NinjaError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = host.system().pid;
    for _ in 0..64 {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".wefti-{pid}-{sequence}.tmp"));
        let temp = PathBuf::from(name);
        match host.write(&temp, data, WriteMode::CreateNew) {
            Ok(()) => {
                if let Err(error) = host.rename(&temp, path) {
                    let _ = host.remove_file(&temp);
                    return Err(error.into());
                }
                return Ok(());
            }
            Err(error) if error.kind == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(invalid("Cannot create a temporary file for the Ninja log"))
}

#[cfg(test)]
mod tests;

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Built-in Ninja-compatible build executor for Wefti (ADR-068).
//!
//! All filesystem and subprocess access goes through [`wefti_host::Host`].

#![forbid(unsafe_code)]

use std::path::PathBuf;

/// Ninja tool version advertised by Wefti's built-in executor.
pub const NINJA_COMPAT_VERSION: &str = "1.12.1";

/// Execution options for a Ninja build invocation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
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
}

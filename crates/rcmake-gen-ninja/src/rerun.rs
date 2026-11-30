//! Keep the modification times of the rerun edge valid for Ninja.
//!
//! Ninja runs CMake again when an output of the `RERUN_CMAKE` edge (a manifest) is
//! older than an input of that edge, on disk or in `.ninja_log`. A generation sets
//! these times after it writes the manifests. A configure that skips the generation
//! must set them with [`refresh_after_skip`].

use std::path::{Path, PathBuf};

use rcmake_base::BString;
use rcmake_gen_common::GenError;
use rcmake_gen_common::glob::{SCRIPT, STAMP};
use rcmake_host::{FileTime, Follow, Host, path};

use crate::restat;

/// The data of the `RERUN_CMAKE` edge of one Ninja generation.
///
/// A generation returns this value. Keep it with the build tree, and give it to
/// [`refresh_after_skip`] when a later configure skips the generation. Paths are
/// Ninja node paths: relative to the build directory (below
/// [`output_prefix`](Self::output_prefix), when one is set) or absolute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RerunManifestInfo {
    /// The outputs of the rerun edge, for example `build.ninja` and
    /// `CMakeFiles/impl-Debug.ninja`.
    pub manifests: Vec<BString>,
    /// The implicit inputs of the rerun edge: listfiles, `CMakeCache.txt`, and the
    /// glob verification script. The glob stamp is not in this list, because the
    /// time refresh always examines it.
    pub inputs: Vec<BString>,
    /// The unquoted `CMAKE_MAKE_PROGRAM` path, which runs `-t restat`. The list is
    /// empty when no usable make program is set. Only the first item runs.
    pub programs: Vec<BString>,
    /// The value of `CMAKE_NINJA_OUTPUT_PATH_PREFIX`, or an empty string.
    pub output_prefix: BString,
}

impl RerunManifestInfo {
    /// Set the manifest times, and record them in `.ninja_log`, after a generation
    /// that wrote the `written` manifests.
    pub(crate) fn record_generation(&self, host: &dyn Host, build_dir: &Path, written: &[BString]) {
        refresh_manifest_outputs(
            host,
            build_dir,
            &self.output_prefix,
            &self.manifests,
            written,
            &self.inputs,
        );
        self.restat(host, build_dir);
    }

    fn restat(&self, host: &dyn Host, build_dir: &Path) {
        restat::restat_manifests(
            host,
            build_dir,
            &self.output_prefix,
            &self.programs,
            &self.manifests,
        );
    }
}

/// Satisfy the `RERUN_CMAKE` time rule of Ninja after a configure that skipped the
/// generation.
///
/// Each manifest that is older than an input gets a time that is not older than any
/// input or the current time. A manifest that is not older than any input keeps its
/// time. Then `<make program> -t restat` records the manifest times in `.ninja_log`.
/// As after a generation, that run does not occur without a `.ninja_log`, a make
/// program, or process support, or with an output path prefix. A failed run is not
/// an error.
///
/// # Errors
///
/// Returns an error if `info` has no manifest, if the host cannot read a manifest or
/// an input (for example, a deleted file), or if the host cannot set the time of an
/// old manifest. The skip is then not safe: run a complete generation.
pub fn refresh_after_skip(
    host: &dyn Host,
    build_dir: &Path,
    info: &RerunManifestInfo,
) -> Result<(), GenError> {
    if info.manifests.is_empty() {
        return Err(GenError::Invalid(
            "The Ninja rerun information has no manifest.".into(),
        ));
    }
    let mtime = |file: &Path| -> Result<FileTime, GenError> {
        host.metadata(file, Follow::Yes)
            .map(|metadata| metadata.mtime)
            .map_err(|error| {
                GenError::Invalid(
                    format!(
                        "Cannot read the Ninja rerun file {}: {error}",
                        path::from_native(file)
                    )
                    .into(),
                )
            })
    };
    // The glob files exist only for a project with `CONFIGURE_DEPENDS` globs.
    let mut newest = [STAMP, SCRIPT]
        .iter()
        .filter_map(|file| mtime(&build_dir.join(file)).ok())
        .max();
    for node in &info.inputs {
        newest = newest.max(Some(mtime(&manifest_path(
            build_dir,
            &info.output_prefix,
            node,
        ))?));
    }
    let mut old = Vec::new();
    for node in &info.manifests {
        let time = mtime(&manifest_path(build_dir, &info.output_prefix, node))?;
        if newest.is_some_and(|newest| time < newest) {
            old.push(node.clone());
        }
    }
    if !old.is_empty() {
        refresh_manifest_outputs(
            host,
            build_dir,
            &info.output_prefix,
            &old,
            &[],
            &info.inputs,
        );
        // The refresh ignores host errors, so examine the result.
        for node in &old {
            let file = manifest_path(build_dir, &info.output_prefix, node);
            if newest.is_some_and(|newest| mtime(&file).is_ok_and(|time| time < newest)) {
                return Err(GenError::Write {
                    path: path::from_native(&file),
                    message: "cannot set the modification time".into(),
                });
            }
        }
    }
    info.restat(host, build_dir);
    Ok(())
}

/// Return the file of a Ninja node path.
fn manifest_path(build_dir: &Path, prefix: &[u8], node: &[u8]) -> PathBuf {
    let stripped = if prefix.is_empty() {
        node
    } else {
        node.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(b"/"))
            .unwrap_or(node)
    };
    let native = path::to_native(stripped);
    if native.is_absolute() {
        native
    } else {
        build_dir.join(native)
    }
}

/// Give each manifest output a modification time that is not older than the time of
/// any rerun input, the written manifests, and the current time.
///
/// Ninja runs CMake again when an output of the rerun edge is older than an input.
/// An input can be newer than a manifest that was written in the same second, or
/// newer than the current time on a skewed clock. `build.ninja` gets the time too.
fn refresh_manifest_outputs(
    host: &dyn Host,
    build_dir: &Path,
    prefix: &[u8],
    manifests: &[BString],
    written: &[BString],
    inputs: &[BString],
) {
    let file = |node: &BString| manifest_path(build_dir, prefix, node);
    let mut target_mtime = host.now();
    for candidate in written
        .iter()
        .chain(inputs)
        .map(&file)
        .chain([build_dir.join(STAMP), build_dir.join(SCRIPT)])
    {
        if let Ok(meta) = host.metadata(&candidate, Follow::Yes)
            && meta.mtime > target_mtime
        {
            target_mtime = meta.mtime;
        }
    }
    let extra = written.iter().filter(|node| !manifests.contains(node));
    for node in manifests.iter().chain(extra) {
        let path = file(node);
        if let Ok(meta) = host.metadata(&path, Follow::Yes)
            && meta.mtime < target_mtime
        {
            let _ = host.set_times(&path, None, Some(target_mtime));
        }
    }
}

//! Keep the modification times of the rerun edge valid for Ninja.
//!
//! Ninja runs CMake again when an output of the `RERUN_CMAKE` edge (a manifest) is
//! older than an input of that edge, on disk or in `.ninja_log`. A generation sets
//! these times after it writes the manifests. A configure that skips the generation
//! must set them with [`refresh_after_skip`].

use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_gen_common::GenError;
use wefti_gen_common::glob::{SCRIPT, STAMP};
use wefti_host::{FileTime, Follow, Host, path};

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

/// The largest `build.ninja` that [`rewrite_rerun_inputs`] reads.
const MAX_MANIFEST_BYTES: u64 = 1 << 31;

/// Write the `RERUN_CMAKE` edge of a single-configuration `build.ninja` again for
/// a configure that changed only its listfiles.
///
/// `listfiles` is the new configure listfile list of the generation
/// (`GenerationResult::metadata.listfiles`). The function writes the implicit
/// inputs of the rerun edge, and the phony edge that lets a listfile be missing,
/// with the bytes that a full generation writes. Each other byte of the manifest
/// stays. Return the new rerun edge data.
///
/// # Errors
///
/// Return the reason when the manifest does not have the layout that a
/// single-configuration generation of `info` writes, or when the host cannot read
/// or write it. Run a full generation then.
pub fn rewrite_rerun_inputs(
    host: &dyn Host,
    build_dir: &Path,
    info: &RerunManifestInfo,
    listfiles: &[BString],
) -> Result<RerunManifestInfo, &'static str> {
    if !info.output_prefix.is_empty() {
        return Err("output-prefix");
    }
    if info.manifests.first().map(|first| first.as_slice()) != Some(b"build.ninja".as_slice())
        || info
            .manifests
            .iter()
            .any(|manifest| manifest.starts_with(b"CMakeFiles/impl-"))
    {
        return Err("manifests");
    }
    let manifest = build_dir.join("build.ninja");
    let text = host
        .read_regular(&manifest, MAX_MANIFEST_BYTES)
        .map_err(|_| "manifest-read")?;
    let commands = crate::commands::Commands::new(host);
    let build_root = commands.path(&path::from_native(build_dir));
    let node = |value: &[u8]| {
        let value = commands.path(value);
        commands
            .beneath(&value, &build_root)
            .map_or_else(|| value.clone(), BString::from)
    };
    let stamp = node(STAMP.as_bytes());
    let script = node(SCRIPT.as_bytes());
    let cache = node(b"CMakeCache.txt");

    let lines: Vec<&[u8]> = text.split_inclusive(|byte| *byte == b'\n').collect();
    let mut rerun_lines = lines.iter().enumerate().filter(|(_, line)| {
        line.starts_with(b"build ") && line.windows(13).any(|part| part == b": RERUN_CMAKE")
    });
    let (rerun_index, rerun_line) = rerun_lines.next().ok_or("rerun-edge")?;
    if rerun_lines.next().is_some() {
        return Err("rerun-edge");
    }
    let rerun_inputs = [Vec::new(), vec![stamp.clone()]]
        .into_iter()
        .find(|inputs| render_rerun(&info.manifests, inputs, &info.inputs) == **rerun_line)
        .ok_or("rerun-edge")?;
    let bindings = lines
        .iter()
        .skip(rerun_index + 1)
        .take_while(|line| line.starts_with(b"  "))
        .count();
    let phony_index = rerun_index + 1 + bindings;
    let phony_line = lines
        .get(phony_index)
        .copied()
        .filter(|line| line.starts_with(b"build ") && line.ends_with(b": phony\n"))
        .ok_or("phony-edge")?;
    let targets: std::collections::HashSet<Vec<u8>> = lines
        .iter()
        .enumerate()
        .filter(|(index, line)| {
            *index != rerun_index && *index != phony_index && line.starts_with(b"build ")
        })
        .flat_map(|(_, line)| outputs_of(line))
        .collect();
    let has_target = |file: &BString| targets.contains(&escaped(file));
    let missing_ok = |inputs: &[BString]| -> Vec<BString> {
        inputs
            .iter()
            .filter(|input| **input != stamp && !has_target(input))
            .cloned()
            .collect()
    };
    let old_missing = missing_ok(&info.inputs);
    if old_missing.is_empty() || render_phony(&old_missing) != phony_line {
        return Err("phony-edge");
    }

    // The same steps as `emit_regeneration`.
    let exists = |file: &BString| {
        let native = path::to_native(file);
        let full = if native.is_absolute() {
            native
        } else {
            build_dir.join(native)
        };
        host.metadata(&full, Follow::Yes).is_ok()
    };
    let prune_missing = listfiles.iter().any(exists);
    let mut seen = std::collections::HashSet::new();
    let mut inputs: Vec<BString> = listfiles
        .iter()
        .filter(|file| !prune_missing || exists(file))
        .map(|file| node(file))
        .filter(|file| !info.manifests.contains(file) && seen.insert(file.clone()))
        .collect();
    let has_cache = host
        .metadata(&build_dir.join("CMakeCache.txt"), Follow::Yes)
        .is_ok();
    if has_cache && !info.manifests.contains(&cache) && seen.insert(cache.clone()) {
        inputs.push(cache);
    }
    if !rerun_inputs.is_empty() && !info.manifests.contains(&script) && seen.insert(script.clone())
    {
        inputs.push(script);
    }
    let new_missing = missing_ok(&inputs);

    let mut out = Vec::with_capacity(text.len().saturating_add(4096));
    for line in lines.iter().take(rerun_index) {
        out.extend_from_slice(line);
    }
    out.extend_from_slice(&render_rerun(&info.manifests, &rerun_inputs, &inputs));
    for line in lines.iter().skip(rerun_index + 1).take(bindings) {
        out.extend_from_slice(line);
    }
    if !new_missing.is_empty() {
        out.extend_from_slice(&render_phony(&new_missing));
    }
    for line in lines.iter().skip(phony_index + 1) {
        out.extend_from_slice(line);
    }
    if out != text {
        crate::write_always(host, &manifest, &out).map_err(|_| "manifest-write")?;
    }
    Ok(RerunManifestInfo {
        inputs,
        ..info.clone()
    })
}

/// The `RERUN_CMAKE` edge line of [`emit_regeneration`](crate::regenerate).
fn render_rerun(outputs: &[BString], inputs: &[BString], implicit: &[BString]) -> Vec<u8> {
    let mut ninja = crate::syntax::Ninja::from_bytes(Vec::new());
    ninja.edge(
        b"RERUN_CMAKE",
        crate::syntax::Edge {
            outputs,
            inputs,
            implicit_inputs: implicit,
            ..crate::syntax::Edge::default()
        },
    );
    ninja.0
}

/// The phony edge line for the listfiles that can be missing.
fn render_phony(outputs: &[BString]) -> Vec<u8> {
    let mut ninja = crate::syntax::Ninja::from_bytes(Vec::new());
    ninja.edge(
        b"phony",
        crate::syntax::Edge {
            outputs,
            ..crate::syntax::Edge::default()
        },
    );
    ninja.0
}

/// The escaped form of a Ninja path, as a manifest holds it.
fn escaped(file: &[u8]) -> Vec<u8> {
    let mut ninja = crate::syntax::Ninja::from_bytes(Vec::new());
    ninja.edge(
        b"",
        crate::syntax::Edge {
            outputs: &[BString::from(file)],
            ..crate::syntax::Edge::default()
        },
    );
    // `build <path>: \n`
    ninja
        .0
        .strip_prefix(b"build ")
        .and_then(|rest| rest.strip_suffix(b": \n"))
        .map_or_else(Vec::new, <[u8]>::to_vec)
}

/// The escaped outputs (explicit and implicit) of a `build` line.
fn outputs_of(line: &[u8]) -> Vec<Vec<u8>> {
    let body = line.strip_prefix(b"build ").unwrap_or_default();
    let mut outputs = Vec::new();
    let mut token = Vec::new();
    let mut bytes = body.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'$' => {
                token.push(byte);
                match bytes.next() {
                    Some(b'{') => {
                        token.push(b'{');
                        for inner in bytes.by_ref() {
                            token.push(inner);
                            if inner == b'}' {
                                break;
                            }
                        }
                    }
                    Some(next) => token.push(next),
                    None => break,
                }
            }
            b' ' | b':' | b'\n' => {
                if !token.is_empty() && token != b"|" {
                    outputs.push(std::mem::take(&mut token));
                }
                token.clear();
                if byte != b' ' {
                    break;
                }
            }
            _ => token.push(byte),
        }
    }
    outputs
}

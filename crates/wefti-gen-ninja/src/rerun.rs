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
use wefti_host::{FileKind, FileTime, Follow, Host, WriteMode, path};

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
    refresh_after_manifest_replace(host, build_dir, info, None)
}

/// Refresh Ninja rerun outputs and update the log after replacing `build.ninja`.
///
/// Supply the modification time from before the replacement so that the existing
/// log entry can be updated in place of a Ninja subprocess.
///
/// # Errors
///
/// Returns the same errors as [`refresh_after_skip`].
pub fn refresh_after_manifest_replace(
    host: &dyn Host,
    build_dir: &Path,
    info: &RerunManifestInfo,
    previous_build_time: Option<FileTime>,
) -> Result<(), GenError> {
    let mut manifests = skip_manifests(host, build_dir, info)?;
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
    if let Some(newest) = newest
        && manifests.iter().any(|(_, time, _)| *time < newest)
    {
        // As `refresh_manifest_outputs`, with the input times of the scan above.
        let target = host.now().max(newest);
        for (node, before, after) in &mut manifests {
            if *before >= newest {
                continue;
            }
            let file = confined_manifest(host, build_dir, &info.output_prefix, node)?;
            let _ = host.set_symlink_times(&file, None, Some(target));
            // The host can ignore the request, so examine the result.
            *after = manifest_time(host, &file)?;
            if *after < newest {
                return Err(GenError::Write {
                    path: path::from_native(&file),
                    message: "cannot set the modification time".into(),
                });
            }
        }
    }
    if let Some(previous) = previous_build_time
        && let Some((_, before, _)) = manifests
            .iter_mut()
            .find(|(node, _, _)| *node == b"build.ninja")
    {
        *before = previous;
    }
    if !log_records_manifests(host, build_dir, info, &manifests) {
        info.restat(host, build_dir);
    }
    Ok(())
}

/// Check whether a manifest node uses a relative path on all supported hosts.
#[must_use]
pub fn is_relative_manifest_node(node: &[u8]) -> bool {
    is_plain_node(node)
        && !node.contains(&b':')
        && !node.contains(&0)
        && node
            .split(|byte| *byte == b'/')
            .all(|part| !part.ends_with(b".") && !part.ends_with(b" "))
}

/// Check the manifest paths and their file types without changing the build tree.
///
/// # Errors
///
/// Return an error if a manifest is missing or can refer to a file outside the build directory.
pub fn validate_skip_manifests(
    host: &dyn Host,
    build_dir: &Path,
    info: &RerunManifestInfo,
) -> Result<(), GenError> {
    skip_manifests(host, build_dir, info).map(|_| ())
}

type ManifestTimes<'a> = Vec<(&'a BString, FileTime, FileTime)>;

fn skip_manifests<'a>(
    host: &dyn Host,
    build_dir: &Path,
    info: &'a RerunManifestInfo,
) -> Result<ManifestTimes<'a>, GenError> {
    if info.manifests.is_empty() {
        return Err(GenError::Invalid(
            "The Ninja rerun information has no manifest.".into(),
        ));
    }
    info.manifests
        .iter()
        .map(|node| {
            let file = confined_manifest(host, build_dir, &info.output_prefix, node)?;
            let time = manifest_time(host, &file)?;
            Ok((node, time, time))
        })
        .collect()
}

fn confined_manifest(
    host: &dyn Host,
    build_dir: &Path,
    prefix: &[u8],
    node: &[u8],
) -> Result<PathBuf, GenError> {
    let invalid = || {
        GenError::Invalid(format!("Invalid Ninja rerun manifest {}.", BString::from(node)).into())
    };
    if !is_relative_manifest_node(node) {
        return Err(invalid());
    }
    let file = manifest_path(build_dir, prefix, node);
    let relative = file.strip_prefix(build_dir).map_err(|_| invalid())?;
    let mut parent = build_dir.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        parent.push(part);
        if parts.peek().is_some()
            && !host
                .metadata_fresh(&parent, Follow::No)
                .is_ok_and(|meta| meta.kind == FileKind::Dir)
        {
            return Err(invalid());
        }
    }
    Ok(file)
}

fn manifest_time(host: &dyn Host, file: &Path) -> Result<FileTime, GenError> {
    host.metadata_fresh(file, Follow::No)
        .ok()
        .filter(|meta| meta.kind == FileKind::File && meta.nlink <= 1)
        .map(|meta| meta.mtime)
        .ok_or_else(|| {
            GenError::Invalid(
                format!(
                    "Cannot read the Ninja rerun manifest {}.",
                    path::from_native(file)
                )
                .into(),
            )
        })
}

/// The largest `.ninja_log` that [`log_records_manifests`] reads.
const MAX_LOG_BYTES: u64 = 64 << 20;

/// Make `.ninja_log` record the current time of each manifest without a
/// `<make program> -t restat` run, if possible. Return `true` when the log records
/// each time now, or when no `restat` run would occur.
///
/// `manifests` holds each manifest node with its time before and after the
/// refresh. The log of a supported format (versions 5 to 7) keeps the time of
/// each output as nanoseconds. For each manifest, the last log entry decides:
///
/// - no entry: `restat` changes nothing (it updates only logged outputs),
/// - the time after the refresh: the log is current,
/// - the time before the refresh: the refresh changed the time, so add a copy
///   of the entry with the new time, as `restat` sets it,
/// - another time: return `false`, so that `restat` runs.
///
/// A copy of the entry keeps its command hash, so Ninja reads it as the same
/// entry. Ninja uses the last entry of an output. The function does not append
/// to the log in place: it writes the old log and the new entries to a private
/// temporary file, and renames that file over the log ([`replace_log`]). Thus a
/// failure cannot leave a partial line or a log without its header.
fn log_records_manifests(
    host: &dyn Host,
    build_dir: &Path,
    info: &RerunManifestInfo,
    manifests: &[(&BString, FileTime, FileTime)],
) -> bool {
    let log = build_dir.join(".ninja_log");
    if info.programs.is_empty()
        || !info.output_prefix.is_empty()
        || !host.supports_process_execution()
    {
        return true;
    }
    let windows = is_windows_host(host);
    let text = match host.read_regular(&log, MAX_LOG_BYTES) {
        Ok(text) => text,
        Err(error) => return error.kind == std::io::ErrorKind::NotFound,
    };
    let mut lines = text.split(|byte| *byte == b'\n');
    let supported = lines
        .next()
        .and_then(|header| header.strip_prefix(b"# ninja log v"))
        .is_some_and(|version| matches!(version, b"5" | b"6" | b"7"));
    if !supported {
        return false;
    }
    let mut last: std::collections::HashMap<&[u8], Option<[&[u8]; 5]>> = manifests
        .iter()
        .map(|(node, _, _)| (node.as_slice(), None))
        .collect();
    for line in lines {
        let mut fields = line.split(|byte| *byte == b'\t');
        let entry = [(); 5].map(|()| fields.next().unwrap_or_default());
        if fields.next().is_some() {
            continue;
        }
        let [_, _, _, output, _] = entry;
        if let Some(slot) = last.get_mut(output) {
            *slot = Some(entry);
        }
    }
    let mut append = Vec::new();
    for (node, before, after) in manifests {
        let Some(Some([start, end, logged, _, hash])) = last.get(node.as_slice()) else {
            if !is_plain_node(node) {
                return false;
            }
            continue;
        };
        let logged = std::str::from_utf8(logged)
            .ok()
            .and_then(|time| time.parse::<i128>().ok());
        let (Some(old_time), Some(new_time)) =
            (ninja_time(*before, windows), ninja_time(*after, windows))
        else {
            return false;
        };
        if logged == Some(new_time) {
            continue;
        }
        if before == after || logged != Some(old_time) {
            return false;
        }
        for field in [*start, b"\t", *end, b"\t"] {
            append.extend_from_slice(field);
        }
        append.extend_from_slice(new_time.to_string().as_bytes());
        for field in [b"\t", node.as_slice(), b"\t", *hash, b"\n"] {
            append.extend_from_slice(field);
        }
    }
    if append.is_empty() {
        return true;
    }
    if !text.ends_with(b"\n") {
        return false;
    }
    let mut content = text;
    content.extend_from_slice(&append);
    replace_log(host, build_dir, &log, &content)
}

/// Replace the file `log` with `content` in one step. Return `true` on success.
///
/// The function writes `content` to a new private file in `build_dir`, and then
/// renames that file over `log`. On a failure it removes the temporary file and
/// returns `false`, and `log` keeps its old content.
fn replace_log(host: &dyn Host, build_dir: &Path, log: &Path, content: &[u8]) -> bool {
    let pid = host.system().pid;
    let stamp = host.monotonic().as_nanos();
    for attempt in 0..16u32 {
        let temp = build_dir.join(format!(".ninja_log.wefti-{pid}-{stamp}-{attempt}.tmp"));
        match host.write(&temp, content, WriteMode::CreateNew) {
            Ok(()) => {}
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                let _ = host.remove_file(&temp);
                return false;
            }
        }
        if host.rename(&temp, log).is_ok() {
            return true;
        }
        let _ = host.remove_file(&temp);
        return false;
    }
    false
}

/// `true` when Ninja on `host` uses the Windows file time: a Windows host.
fn is_windows_host(host: &dyn Host) -> bool {
    let system = host.system();
    system.sysname.eq_ignore_ascii_case(b"Windows")
        || system.sysname.eq_ignore_ascii_case(b"Windows_NT")
}

/// The seconds from the Unix epoch to the epoch of the Ninja time on Windows.
///
/// Ninja on Windows takes the `FILETIME` value (100 ns units since 1601) and
/// subtracts `12622770400` seconds. The Unix epoch is `11644473600` seconds
/// after 1601, so the Ninja epoch is `12622770400 - 11644473600` seconds after
/// the Unix epoch.
const NINJA_WINDOWS_EPOCH_SECS: i128 = 12_622_770_400 - 11_644_473_600;

/// The time that Ninja keeps in `.ninja_log` for `time`, or `None` on overflow.
///
/// On a POSIX host, Ninja keeps nanoseconds since the Unix epoch. On a Windows
/// host (`windows`), Ninja keeps 100 ns units since [`NINJA_WINDOWS_EPOCH_SECS`].
fn ninja_time(time: FileTime, windows: bool) -> Option<i128> {
    let secs = i128::from(time.secs);
    let nanos = i128::from(time.nanos);
    if windows {
        secs.checked_sub(NINJA_WINDOWS_EPOCH_SECS)?
            .checked_mul(10_000_000)?
            .checked_add(nanos / 100)
    } else {
        secs.checked_mul(1_000_000_000)?.checked_add(nanos)
    }
}

/// `true` when Ninja logs the node path with the same bytes: a relative path
/// with no empty, `.`, or `..` component and no backslash.
fn is_plain_node(node: &[u8]) -> bool {
    !node.is_empty()
        && !node.starts_with(b"/")
        && !node.contains(&b'\\')
        && node
            .split(|byte| *byte == b'/')
            .all(|part| !part.is_empty() && part != b"." && part != b"..")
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

//! Per-step Ninja fragment cache for incremental generation (wave F3).
//!
//! `build.ninja` holds one block of text for each build step, in step order,
//! between a prelude and a tail. The text of one step is a function of three
//! inputs:
//!
//! 1. The render context: every field of the generator graph, the variables
//!    of each directory, the cache, the programs, and the build identity of
//!    the running executable ([`render_key`]).
//! 2. The payload of the step, which the keys of its owner targets cover
//!    ([`wefti_resolve::incremental::IncrementalKeys::steps`]).
//! 3. The kind of the other steps, which the global key covers.
//!
//! When the render context and the step key match the cached generation, the
//! generator copies the cached text of the step. Each other step, the prelude,
//! and the tail are rendered again. The result is the same bytes as a full
//! generation. The cache file is a hint: a missing, invalid, or linked cache
//! file only gives a full render.

use std::ops::Range;
use std::path::Path;

use wefti_base::BString;
use wefti_base::hash::Sha256Hasher;
use wefti_gen_common::GenError;
use wefti_host::{Follow, Host, path};
use wefti_model::ProjectModel;
use wefti_resolve::incremental::{Digest, DigestSink, IncrementalKeys};
use wefti_resolve::{BuildGraph, BuildStep, GenerationResult, Invocation};

use crate::{graph::Graph, stream::ManifestDigest};

/// The cache file, relative to the build directory.
pub(crate) const CACHE_PATH: &str = "CMakeFiles/wefti/target-cache.v1.bin";
/// The first bytes of a cache file.
const MAGIC: &[u8; 8] = b"RCMKF3\x00\x03";
/// The largest cache file that a read accepts, and that a write makes.
pub(crate) const MAX_CACHE_BYTES: u64 = 128 << 20;
/// The largest manifest that can supply reusable step text.
const MAX_MANIFEST_BYTES: u64 = 128 << 20;
/// The size of the SHA-256 trailer that authenticates a cache record.
const TRAILER_BYTES: usize = 32;
/// The largest number of targets in a cache file.
const MAX_TARGETS: u64 = 1 << 20;
/// The largest number of step entries in a cache file.
const MAX_ENTRIES: u64 = 1 << 24;
/// The largest target name in a cache file.
const MAX_NAME: u64 = 1 << 16;
/// The size of one encoded step entry: index, key, offset, and length.
const ENTRY_BYTES: u64 = 4 + 32 + 4 + 4;
/// The smallest size of one encoded target: name length and key.
const TARGET_BYTES: u64 = 4 + 32;

/// The keys of an incremental generation, or the reason that it is off.
#[derive(Clone, Copy, Debug)]
pub enum IncrementalInput<'k> {
    /// Reuse the cached text of each step whose key is unchanged.
    Enabled(&'k IncrementalKeys),
    /// Render all steps, for this reason.
    Disabled(&'static str),
}

/// The settings of an incremental single-configuration generation.
#[derive(Clone, Copy)]
pub struct IncrementalOptions<'k> {
    /// The keys, or the reason that incremental generation is off.
    pub input: IncrementalInput<'k>,
    /// Render all steps a second time and compare the bytes with the
    /// incremental result (`WEFTI_VERIFY_INCREMENTAL_GEN=1`).
    pub verify: bool,
    /// The host for the cache file only, or `None` for the generation host. A
    /// caller that observes the generation host passes the host below it: the
    /// cache is a hint, not an input of the generated files.
    pub cache_host: Option<&'k dyn Host>,
}

impl std::fmt::Debug for IncrementalOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncrementalOptions")
            .field("input", &self.input)
            .field("verify", &self.verify)
            .field("cache_host", &self.cache_host.is_some())
            .finish()
    }
}

/// The measurement of one incremental generation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncrementalReport {
    /// The number of graph targets.
    pub targets_total: usize,
    /// The number of targets whose steps all came from the cache.
    pub targets_reused: usize,
    /// The number of targets with at least one rendered step, or with no cached key.
    pub targets_rebuilt: usize,
    /// The number of rendered or reused steps.
    pub steps_total: usize,
    /// The number of steps that came from the cache.
    pub steps_reused: usize,
    /// The reason that the generator did not use the cache, if it did not.
    pub fallback: Option<&'static str>,
    /// `true` if a full render confirmed the bytes of `build.ninja`.
    pub verified: bool,
    /// `true` if the generator wrote a new cache file.
    pub cache_written: bool,
}

/// One decoded step entry.
#[derive(PartialEq, Eq)]
struct Entry {
    step: usize,
    key: Digest,
    range: Range<usize>,
}

/// A decoded cache file.
struct Decoded {
    render: Digest,
    step_total: u64,
    targets: Vec<(BString, [u8; 32])>,
    entries: Vec<Entry>,
    manifest: ManifestDigest,
}

/// A bounded reader of cache bytes. Each read checks the remaining length.
struct Reader<'b> {
    bytes: &'b [u8],
    position: usize,
}

impl<'b> Reader<'b> {
    fn take(&mut self, len: usize) -> Option<&'b [u8]> {
        let end = self.position.checked_add(len)?;
        let slice = self.bytes.get(self.position..end)?;
        self.position = end;
        Some(slice)
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.take(8)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }

    fn digest(&mut self) -> Option<[u8; 32]> {
        self.take(32)?.try_into().ok()
    }

    fn remaining(&self) -> u64 {
        self.bytes.len().saturating_sub(self.position) as u64
    }
}

/// Decode a cache file. Return `None` for a file that is not a complete cache.
///
/// A SHA-256 trailer covers all bytes before it: the magic, the render key,
/// the manifest digest and length, the step count, the targets, and the entry table. The
/// decoder checks the trailer before it reads a field, so a damaged or
/// truncated file gives `None`. Each count is also checked against the bytes
/// that remain before the decoder allocates for it, so a small file cannot
/// request a large allocation.
fn decode(bytes: Vec<u8>) -> Option<Decoded> {
    let record_end = bytes.len().checked_sub(TRAILER_BYTES)?;
    let (record, trailer) = bytes.split_at_checked(record_end)?;
    if !record.starts_with(MAGIC) || digest(record) != *trailer {
        return None;
    }
    let mut reader = Reader {
        bytes: record,
        position: 0,
    };
    if reader.take(MAGIC.len())? != MAGIC {
        return None;
    }
    let render = Digest(reader.digest()?);
    let step_total = reader.u64()?;
    let manifest = ManifestDigest {
        len: reader.u64()?,
        sha256: reader.digest()?,
    };
    if manifest.len > MAX_MANIFEST_BYTES {
        return None;
    }
    let target_count = u64::from(reader.u32()?);
    if target_count > MAX_TARGETS || target_count.saturating_mul(TARGET_BYTES) > reader.remaining()
    {
        return None;
    }
    let mut targets = Vec::with_capacity(usize::try_from(target_count).ok()?);
    for _ in 0..target_count {
        let len = u64::from(reader.u32()?);
        if len > MAX_NAME {
            return None;
        }
        let name = BString::from(reader.take(usize::try_from(len).ok()?)?);
        targets.push((name, reader.digest()?));
    }
    let entry_count = u64::from(reader.u32()?);
    if entry_count > MAX_ENTRIES
        || entry_count > step_total
        || entry_count.saturating_mul(ENTRY_BYTES) > reader.remaining()
    {
        return None;
    }
    let mut previous_end = 0;
    let mut entries = Vec::with_capacity(usize::try_from(entry_count).ok()?);
    let mut previous = None;
    for _ in 0..entry_count {
        let step = u64::from(reader.u32()?);
        // Entries are in strictly increasing step order.
        if step >= step_total || previous.is_some_and(|last| step <= last) {
            return None;
        }
        previous = Some(step);
        let key = Digest(reader.digest()?);
        let offset = usize::try_from(reader.u32()?).ok()?;
        let len = usize::try_from(reader.u32()?).ok()?;
        let end = offset.checked_add(len)?;
        if offset < previous_end || end as u64 > manifest.len {
            return None;
        }
        entries.push(Entry {
            step: usize::try_from(step).ok()?,
            key,
            range: offset..end,
        });
        previous_end = end;
    }
    if reader.remaining() != 0 {
        return None;
    }
    Some(Decoded {
        render,
        step_total,
        targets,
        entries,
        manifest,
    })
}

/// Return the SHA-256 digest of a manifest or cache record.
fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize_bytes()
}

/// Read the cache file of `build_dir`. A link, a file that is too large, or an
/// invalid file gives `None`.
fn read_cache(host: &dyn Host, build_dir: &Path) -> Option<Decoded> {
    let file = build_dir.join(path::to_native(CACHE_PATH.as_bytes()));
    // One open checks the kind and the size, so a file that changes between
    // two checks cannot pass.
    let bytes = host.read_regular(&file, MAX_CACHE_BYTES).ok()?;
    decode(bytes)
}

/// The cached text of each step that the generator can reuse, by step index.
#[derive(Default)]
pub(crate) struct StepReuse<'c> {
    slots: Vec<Option<&'c [u8]>>,
}

impl<'c> StepReuse<'c> {
    /// The cached text of step `index`, if the step key is unchanged.
    pub(crate) fn get(&self, index: usize) -> Option<&'c [u8]> {
        self.slots.get(index).copied().flatten()
    }
}

/// The reusable steps of one generation and the step text that it records for
/// the next generation.
pub(crate) struct StepCache<'c> {
    reuse: StepReuse<'c>,
    recorder: Recorder<'c>,
}

/// The step text that one generation records for the next generation.
pub(crate) struct Recorder<'c> {
    keys: &'c [Option<Digest>],
    entries: Vec<Entry>,
    reused: Vec<bool>,
    rendered: Vec<bool>,
    /// The recorded ranges exceed the format limits.
    overflow: bool,
}

impl<'c> StepCache<'c> {
    /// The cached step text that the generator can copy.
    pub(crate) fn reuse(&self) -> &StepReuse<'c> {
        &self.reuse
    }

    /// Record the text of step `index` for the next generation.
    pub(crate) fn record(&mut self, index: usize, start: usize, len: usize, reused: bool) {
        self.recorder.record(index, start, len, reused);
    }

    /// The cached text and the recorder, for a render that reads one and
    /// writes the other.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn parts(&mut self) -> (&StepReuse<'c>, &mut Recorder<'c>) {
        (&self.reuse, &mut self.recorder)
    }
}

impl Recorder<'_> {
    /// Record the text of step `index` for the next generation.
    pub(crate) fn record(&mut self, index: usize, start: usize, len: usize, reused: bool) {
        if let Some(slot) = if reused {
            self.reused.get_mut(index)
        } else {
            self.rendered.get_mut(index)
        } {
            *slot = true;
        }
        let Some(Some(key)) = self.keys.get(index) else {
            return;
        };
        let end = start.saturating_add(len);
        if end as u64 > MAX_MANIFEST_BYTES || self.entries.len() as u64 >= MAX_ENTRIES {
            self.overflow = true;
            return;
        }
        self.entries.push(Entry {
            step: index,
            key: *key,
            range: start..end,
        });
    }
}

/// The state of one admitted incremental generation.
pub(crate) struct Session {
    render: Digest,
    /// The reason that no cached step is reusable, if there is one.
    miss: Option<&'static str>,
    keys_targets: Vec<(BString, [u8; 32])>,
    step_total: usize,
    previous: Option<(Decoded, Vec<u8>)>,
}

/// The reason that the generator graph cannot use the fragment cache.
#[allow(clippy::too_many_arguments)]
fn graph_admission(
    input: &BuildGraph,
    result: &GenerationResult,
    model: Option<&ProjectModel>,
    host: &dyn Host,
    build_dir: &Path,
    exports_empty: bool,
    keys: &IncrementalKeys,
) -> Result<(), &'static str> {
    // The wasm build cannot write the cache, so it renders every step.
    if cfg!(target_arch = "wasm32") {
        return Err("wasm");
    }
    if model.is_none() {
        return Err("no-model");
    }
    if host
        .env_get(b"WEFTI_NO_INCREMENTAL")
        .is_some_and(|v| v == "1")
    {
        return Err("disabled");
    }
    if host.env_get(b"WEFTI_ORACLE_MODE").is_some_and(|v| v == "1") {
        return Err("oracle-mode");
    }
    if keys.steps.len() != input.steps.len() {
        return Err("step-count");
    }
    if !input.swift_actions.is_empty() || !input.swift_output_file_maps.is_empty() {
        return Err("swift");
    }
    // One pass over the steps finds each step whose text depends on other
    // steps: module scans and their consumers, device links, and Swift links.
    for step in &input.steps {
        match step {
            BuildStep::Scan { .. }
            | BuildStep::Collate { .. }
            | BuildStep::Compile {
                modmap: Some(_), ..
            }
            | BuildStep::Compile {
                dyndep: Some(_), ..
            } => return Err("modules"),
            BuildStep::DeviceLink { .. } => return Err("device-link"),
            BuildStep::Link { step, .. } if step.language == "Swift" => return Err("swift"),
            BuildStep::Compile { .. } | BuildStep::Link { .. } | BuildStep::Custom(_) => {}
        }
    }
    if !exports_empty {
        return Err("module-exports");
    }
    if crate::has_instrumentation(result, model, host, build_dir) {
        return Err("instrumentation");
    }
    Ok(())
}

/// The key of every render input that is the same for all steps.
fn render_key(
    graph: &Graph<'_>,
    keys: &IncrementalKeys,
    host: &dyn Host,
    cmake: &[u8],
    modmap_flag: &[u8],
    custom_inputs: &std::collections::BTreeMap<usize, Vec<BString>>,
) -> Result<Digest, &'static str> {
    let mut sink = DigestSink::new(b"wefti-f3-render");
    sink.u64(u64::from(wefti_resolve::incremental::SCHEMA_VERSION));
    sink.bytes(env!("CARGO_PKG_VERSION").as_bytes());
    // The render code itself is an input: a different executable can render a
    // step differently, so the path, size, time, and file identity (device
    // and inode) of the executable are part of the key.
    let exe = host.current_exe().map_err(|_| "build-identity")?;
    let exe_meta = host
        .metadata_fresh(&exe, Follow::Yes)
        .map_err(|_| "build-identity")?;
    sink.bytes(&path::from_native(&exe));
    sink.u64(exe_meta.len);
    sink.debug(&exe_meta.mtime);
    sink.debug(&exe_meta.ctime);
    sink.u64(exe_meta.dev);
    sink.u64(exe_meta.ino);
    sink.digest(&keys.global.0);
    sink.digest(&keys.aux.0);
    sink.digest(&keys.vars.0);
    graph.render_fingerprint(&mut sink);
    // The facts that make the shell command rules of the generator.
    sink.bytes(&host.system().sysname);
    sink.debug(&host.env_get(b"COMSPEC"));
    sink.bytes(cmake);
    sink.bytes(modmap_flag);
    sink.debug(custom_inputs);
    sink.finish().map_err(|_| "digest")
}

impl Session {
    /// Admit the generation of `graph`, or return the reason that it renders
    /// every step.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        graph: &Graph<'_>,
        input: &BuildGraph,
        result: &GenerationResult,
        model: Option<&ProjectModel>,
        (host, cache_host): (&dyn Host, &dyn Host),
        build_dir: &Path,
        (cmake, modmap_flag, exports_empty): (&[u8], &[u8], bool),
        custom_inputs: &std::collections::BTreeMap<usize, Vec<BString>>,
        keys: &IncrementalKeys,
    ) -> Result<Self, &'static str> {
        graph_admission(input, result, model, host, build_dir, exports_empty, keys)?;
        let render = render_key(graph, keys, host, cmake, modmap_flag, custom_inputs)?;
        let (previous, miss) = match read_cache(cache_host, build_dir) {
            None => (None, Some("no-cache")),
            Some(cached)
                if cached.render == render && cached.step_total == keys.steps.len() as u64 =>
            {
                match cache_host.read_regular(&build_dir.join("build.ninja"), cached.manifest.len) {
                    Ok(bytes)
                        if bytes.len() as u64 == cached.manifest.len
                            && digest(&bytes) == cached.manifest.sha256 =>
                    {
                        (Some((cached, bytes)), None)
                    }
                    _ => (None, Some("manifest-digest")),
                }
            }
            Some(_) => (None, Some("render-context")),
        };
        Ok(Self {
            render,
            miss,
            keys_targets: keys
                .targets
                .iter()
                .map(|entry| (entry.name.clone(), entry.key.0))
                .collect(),
            step_total: keys.steps.len(),
            previous,
        })
    }

    /// Return the step cache of this generation.
    pub(crate) fn step_cache<'c>(&'c self, keys: &'c IncrementalKeys) -> StepCache<'c> {
        let mut slots = vec![None; self.step_total];
        if let Some((previous, manifest)) = &self.previous {
            for entry in &previous.entries {
                if let (Some(slot), Some(Some(key)), Some(bytes)) = (
                    slots.get_mut(entry.step),
                    keys.steps.get(entry.step),
                    manifest.get(entry.range.clone()),
                ) && *key == entry.key
                {
                    *slot = Some(bytes);
                }
            }
        }
        StepCache {
            reuse: StepReuse { slots },
            recorder: Recorder {
                keys: &keys.steps,
                entries: Vec::new(),
                reused: vec![false; self.step_total],
                rendered: vec![false; self.step_total],
                overflow: false,
            },
        }
    }

    /// Count the reused and rebuilt targets of a finished step render.
    ///
    /// A target is reused when its key is the cached key and the generator
    /// copied every step of the target that it emitted.
    pub(crate) fn report(
        &self,
        input: &BuildGraph,
        keys: &IncrementalKeys,
        cache: &StepCache<'_>,
    ) -> IncrementalReport {
        let cache = &cache.recorder;
        let previous_keys: std::collections::HashMap<&[u8], &[u8; 32]> = self
            .previous
            .iter()
            .flat_map(|(previous, _)| &previous.targets)
            .map(|(name, key)| (name.as_slice(), key))
            .collect();
        let targets_reused = keys
            .targets
            .iter()
            .zip(&input.targets)
            .filter(|(entry, target)| {
                previous_keys
                    .get(entry.name.as_slice())
                    .is_some_and(|key| **key == entry.key.0)
                    && target
                        .steps
                        .iter()
                        .all(|&step| !cache.rendered.get(step).copied().unwrap_or(false))
            })
            .count();
        IncrementalReport {
            targets_total: keys.targets.len(),
            targets_reused,
            targets_rebuilt: keys.targets.len().saturating_sub(targets_reused),
            steps_total: cache
                .reused
                .iter()
                .zip(&cache.rendered)
                .filter(|(reused, rendered)| **reused || **rendered)
                .count(),
            steps_reused: cache.reused.iter().filter(|reused| **reused).count(),
            fallback: self.miss,
            verified: false,
            cache_written: false,
        }
    }

    /// Write the cache file for the next generation. A cache that would not
    /// change is not written again. A write error only leaves the old cache,
    /// whose keys still describe its own text.
    pub(crate) fn write(
        &self,
        host: &dyn Host,
        build_dir: &Path,
        cache: &StepCache<'_>,
        manifest: ManifestDigest,
    ) -> bool {
        let cache = &cache.recorder;
        if cache.overflow || manifest.len > MAX_MANIFEST_BYTES {
            remove_cache(host, build_dir);
            return false;
        }
        if let Some((previous, _)) = &self.previous
            && previous.targets == self.keys_targets
            && previous.entries == cache.entries
            && previous.manifest == manifest
        {
            return false;
        }
        write_cache(
            host,
            build_dir,
            self.render,
            self.step_total,
            &self.keys_targets,
            cache,
            manifest,
        )
        .is_ok()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_cache(
    host: &dyn Host,
    build_dir: &Path,
    render: Digest,
    step_total: usize,
    targets: &[(BString, [u8; 32])],
    cache: &Recorder<'_>,
    manifest: ManifestDigest,
) -> Result<(), ()> {
    if targets.len() as u64 > MAX_TARGETS || cache.entries.len() as u64 > MAX_ENTRIES {
        return Err(());
    }
    let file = build_dir.join(path::to_native(CACHE_PATH.as_bytes()));
    let dir = file.parent().ok_or(())?;
    host.create_dir_all(dir).map_err(drop)?;
    // A linked directory is refused, so the file stays in the build tree.
    match host.metadata_fresh(dir, Follow::No) {
        Ok(metadata) if metadata.kind == wefti_host::FileKind::Dir => {}
        _ => return Err(()),
    }
    let capacity = 64_usize
        .saturating_add(targets.len().saturating_mul(48))
        .saturating_add(cache.entries.len().saturating_mul(ENTRY_BYTES as usize));
    let mut header = Vec::with_capacity(capacity);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&render.0);
    header.extend_from_slice(&(step_total as u64).to_le_bytes());
    header.extend_from_slice(&manifest.len.to_le_bytes());
    header.extend_from_slice(&manifest.sha256);
    let target_count = u32::try_from(targets.len()).map_err(drop)?;
    header.extend_from_slice(&target_count.to_le_bytes());
    for (name, key) in targets {
        let len = u32::try_from(name.len()).map_err(drop)?;
        if u64::from(len) > MAX_NAME {
            return Err(());
        }
        header.extend_from_slice(&len.to_le_bytes());
        header.extend_from_slice(name);
        header.extend_from_slice(key);
    }
    let entry_count = u32::try_from(cache.entries.len()).map_err(drop)?;
    header.extend_from_slice(&entry_count.to_le_bytes());
    for entry in &cache.entries {
        let step = u32::try_from(entry.step).map_err(drop)?;
        let offset = u32::try_from(entry.range.start).map_err(drop)?;
        let len = u32::try_from(entry.range.len()).map_err(drop)?;
        header.extend_from_slice(&step.to_le_bytes());
        header.extend_from_slice(&entry.key.0);
        header.extend_from_slice(&offset.to_le_bytes());
        header.extend_from_slice(&len.to_le_bytes());
    }
    if header.len().saturating_add(TRAILER_BYTES) as u64 > MAX_CACHE_BYTES {
        return Err(());
    }
    let trailer = digest(&header);
    header.extend_from_slice(&trailer);
    let temp = crate::stream::TempFile::create(host, &file, &header).map_err(drop)?;
    temp.rename_to(&file).map_err(drop)
}

#[cfg(target_arch = "wasm32")]
fn write_cache(
    _host: &dyn Host,
    _build_dir: &Path,
    _render: Digest,
    _step_total: usize,
    _targets: &[(BString, [u8; 32])],
    _cache: &Recorder<'_>,
    _manifest: ManifestDigest,
) -> Result<(), ()> {
    Err(())
}

/// A compile action with a stable step index and a new lowered invocation.
pub struct LeafCompile<'a> {
    /// The step index in the previous full graph.
    pub step: usize,
    /// The object output of the compile step.
    pub object: &'a BString,
    /// The new invocation.
    pub invocation: &'a Invocation,
}

/// A manifest spliced from authenticated ranges of a previous full generation.
pub struct LeafManifest {
    bytes: Vec<u8>,
    index: Decoded,
}

impl LeafManifest {
    /// Return the bytes of the updated manifest.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Return the digest of the updated manifest.
    #[must_use]
    pub fn digest(&self) -> [u8; 32] {
        self.index.manifest.sha256
    }

    /// Write the manifest and update the range index for the next leaf update.
    ///
    /// # Errors
    ///
    /// Returns an error if the host cannot replace the manifest.
    pub fn publish(self, host: &dyn Host, bin: &Path) -> Result<(), GenError> {
        let manifest = bin.join("build.ninja");
        #[cfg(not(target_arch = "wasm32"))]
        crate::stream::TempFile::create(host, &manifest, &self.bytes)
            .and_then(|file| file.rename_to(&manifest))
            .map_err(|error| crate::generation_error(&manifest, error.to_string()))?;
        #[cfg(target_arch = "wasm32")]
        crate::write_always(host, &manifest, &self.bytes)?;
        let recorder = Recorder {
            keys: &[],
            entries: self.index.entries,
            reused: Vec::new(),
            rendered: Vec::new(),
            overflow: false,
        };
        // Full F3 generation must recompute its render keys after a partial update.
        if write_cache(
            host,
            bin,
            Digest::default(),
            self.index.step_total as usize,
            &self.index.targets,
            &recorder,
            self.index.manifest,
        )
        .is_err()
        {
            remove_cache(host, bin);
        }
        Ok(())
    }
}

/// Return the digest recorded in the current fragment index.
pub fn manifest_digest(host: &dyn Host, bin: &Path) -> Option<[u8; 32]> {
    Some(read_cache(host, bin)?.manifest.sha256)
}

/// Splice new compile commands into the manifest. A changed layout or an
/// unauthenticated manifest requires full generation.
pub fn splice_leaf_compiles(
    host: &dyn Host,
    bin: &Path,
    previous: [u8; 32],
    updates: &[LeafCompile<'_>],
    profile: Option<&crate::NinjaPhaseProfiler<'_>>,
) -> Option<LeafManifest> {
    let started = profile.map(|_| host.monotonic());
    let mut index = read_cache(host, bin)?;
    if index.manifest.sha256 != previous || host.system().sysname == b"Windows" {
        return None;
    }
    let old = host
        .read_regular(&bin.join("build.ninja"), index.manifest.len)
        .ok()?;
    if old.len() as u64 != index.manifest.len || digest(&old) != previous {
        return None;
    }
    let render = profile.zip(started).map(|(profile, start)| {
        let end = host.monotonic();
        profile(crate::NinjaPhase::FragmentCache, start, end);
        (profile, end)
    });
    let commands = crate::commands::Commands::new(host);
    let bin_bytes = path::from_native(bin);
    let mut updated = Vec::with_capacity(old.len());
    let mut start = 0;
    let mut updates = updates.iter().peekable();
    for entry in &mut index.entries {
        updated.extend_from_slice(old.get(start..entry.range.start)?);
        let output_start = updated.len();
        let fragment = old.get(entry.range.clone())?;
        if updates
            .peek()
            .is_some_and(|update| update.step == entry.step)
        {
            let update = updates.next()?;
            let header = fragment.split(|&byte| byte == b'\n').next()?;
            let mut output = crate::syntax::Ninja::from_bytes(b"build ".to_vec());
            output.path(&commands.path(update.object));
            output.0.extend_from_slice(b": ");
            let rule = header
                .strip_prefix(output.0.as_slice())?
                .split(|&byte| byte == b' ')
                .next()?;
            if !matches!(rule, b"COMPILE" | b"COMPILE_DEPFILE") {
                return None;
            }
            const COMMAND: &[u8] = b"\n  COMMAND = ";
            let command = fragment
                .windows(COMMAND.len())
                .position(|window| window == COMMAND)?;
            let end = fragment
                .get(command + COMMAND.len()..)?
                .iter()
                .position(|&byte| byte == b'\n')?
                + command
                + COMMAND.len();
            // A normal POSIX compile binding is one logical line.
            if fragment.get(end.checked_sub(1)?) == Some(&b'$') {
                return None;
            }
            let command_line = commands.line(
                std::slice::from_ref(update.invocation),
                false,
                &bin_bytes,
                false,
            );
            if command_line.len() >= commands.posix_limit {
                return None;
            }
            let mut binding = crate::syntax::Ninja::default();
            binding.binding(b"COMMAND", &command_line);
            updated.extend_from_slice(fragment.get(..command + 1)?);
            updated.extend_from_slice(&binding.0);
            updated.extend_from_slice(fragment.get(end + 1..)?);
        } else {
            updated.extend_from_slice(fragment);
        }
        start = entry.range.end;
        entry.range = output_start..updated.len();
    }
    if updates.next().is_some() {
        return None;
    }
    updated.extend_from_slice(old.get(start..)?);
    if updated.len() as u64 > MAX_MANIFEST_BYTES {
        return None;
    }
    index.manifest = ManifestDigest {
        len: updated.len() as u64,
        sha256: digest(&updated),
    };
    if let Some((profile, start)) = render {
        profile(crate::NinjaPhase::Render, start, host.monotonic());
    }
    Some(LeafManifest {
        bytes: updated,
        index,
    })
}

/// Remove the cache file of `build_dir`. A missing file is not an error.
pub(crate) fn remove_cache(host: &dyn Host, build_dir: &Path) {
    let file = build_dir.join(path::to_native(CACHE_PATH.as_bytes()));
    if host.metadata(&file, Follow::No).is_ok() {
        let _ = host.remove_file(&file);
    }
}

/// Compare the incremental manifest with a full render. Return the error that
/// names the first different byte.
pub(crate) fn compare(incremental: &[u8], full: &[u8]) -> Result<(), GenError> {
    if incremental == full {
        return Ok(());
    }
    let first = incremental
        .iter()
        .zip(full)
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| incremental.len().min(full.len()));
    Err(GenError::Invalid(
        format!(
            "WEFTI_VERIFY_INCREMENTAL_GEN: the incremental build.ninja differs from a full \
             generation at byte {first} ({} incremental bytes, {} full bytes).",
            incremental.len(),
            full.len()
        )
        .into(),
    ))
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use std::path::Path;

    use wefti_host::{Host, PureHost, ReadRange, WriteMode};
    use wefti_model::{
        BT, CustomCommand, CustomCommandKind, DirId, GeneratorKind, LinkItem, ProjectModel, Target,
        TargetKind, TargetOrigin, UsageField, UsageScope,
    };
    use wefti_resolve::incremental::{IncrementalKeys, compute_keys};

    use super::{CACHE_PATH, IncrementalInput, IncrementalOptions, IncrementalReport};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const BUILD: &str = "/work/build";

    /// The edits of the test project.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Edit {
        None,
        /// `target_compile_definitions(E PRIVATE FOO=1)`.
        LeafDefinition,
        /// `target_compile_definitions(A INTERFACE BAR=2)`.
        InterfaceDefinition,
        /// `add_compile_definitions(DIR_DEF=1)` in `sub`.
        DirectoryDefinition,
        /// `add_library(F STATIC f.c)`.
        NewTarget,
        /// `set_target_properties(A PROPERTIES OUTPUT_NAME renamed)`.
        OutputName,
        /// `add_custom_command(OUTPUT gen.txt ...)`.
        CustomCommand,
    }

    fn host() -> TestResult<PureHost> {
        let host = PureHost::default();
        for file in ["a.c", "b.c", "c.c", "f.c", "sub/d.c", "sub/leaf/e.c"] {
            host.seed_file(&Path::new("/work/src").join(file), b"int x;\n")?;
        }
        // The render key reads the executable identity.
        let exe = host.current_exe()?;
        host.seed_file(&exe, b"wefti")?;
        Ok(host)
    }

    fn link_item(name: &str, scope: UsageScope) -> LinkItem {
        LinkItem {
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: Some(scope),
            text: BT::new(name.into(), Default::default()),
            lookup_dir: DirId::ROOT,
        }
    }

    /// A, B, and C are in the root directory, D is in `sub`, and E is in
    /// `sub/leaf`. C links B, and B links A publicly.
    fn project(edit: Edit) -> TestResult<ProjectModel> {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/work/src".into(), BUILD.into());
        model.generator = Some(GeneratorKind::Ninja);
        for (name, value) in [
            ("CMAKE_HOST_SYSTEM_NAME", "Linux"),
            ("CMAKE_SYSTEM_NAME", "Linux"),
            ("CMAKE_C_COMPILER", "/usr/bin/cc"),
            ("CMAKE_C_COMPILER_ID", "GNU"),
            ("CMAKE_C_COMPILER_LOADED", "1"),
            ("CMAKE_C_OUTPUT_EXTENSION", ".o"),
            ("CMAKE_C_DEFINE_FLAG", "-D"),
            ("CMAKE_STATIC_LIBRARY_PREFIX", "lib"),
            ("CMAKE_STATIC_LIBRARY_SUFFIX", ".a"),
            ("CMAKE_EXPORT_COMPILE_COMMANDS", "ON"),
            (
                "CMAKE_C_COMPILE_OBJECT",
                "<CMAKE_C_COMPILER> <DEFINES> <INCLUDES> <FLAGS> -o <OBJECT> -c <SOURCE>",
            ),
            (
                "CMAKE_C_LINK_EXECUTABLE",
                "<CMAKE_C_COMPILER> <FLAGS> <OBJECTS> -o <TARGET> <LINK_LIBRARIES>",
            ),
            (
                "CMAKE_C_ARCHIVE_CREATE",
                "/usr/bin/ar qc <TARGET> <OBJECTS>",
            ),
        ] {
            model
                .dir_mut(DirId::ROOT)
                .vars
                .insert(name.into(), value.into());
        }
        let root_vars = model.dir(DirId::ROOT).vars.clone();
        let sub = model.add_directory(
            DirId::ROOT,
            "/work/src/sub".into(),
            format!("{BUILD}/sub").into(),
            Default::default(),
        )?;
        let leaf = model.add_directory(
            sub,
            "/work/src/sub/leaf".into(),
            format!("{BUILD}/sub/leaf").into(),
            Default::default(),
        )?;
        for dir in [sub, leaf] {
            model.dir_mut(dir).vars = root_vars.clone();
        }
        if edit == Edit::DirectoryDefinition {
            model.dir_mut(sub).usage.push(
                UsageField::CompileDefinitions,
                BT::new("DIR_DEF=1".into(), Default::default()),
            );
        }
        let target = |name: &str, kind: TargetKind, dir: DirId, source: &str| {
            let mut target = Target::new(
                name.into(),
                kind,
                TargetOrigin::Normal,
                dir,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new(source.into(), Default::default()));
            target
        };
        let mut a = target("A", TargetKind::StaticLibrary, DirId::ROOT, "a.c");
        if edit == Edit::InterfaceDefinition {
            a.usage.push(
                UsageField::InterfaceCompileDefinitions,
                BT::new("BAR=2".into(), Default::default()),
            );
        }
        if edit == Edit::OutputName {
            a.props.set("OUTPUT_NAME".into(), "renamed".into());
        }
        model.add_target(a)?;
        let mut b = target("B", TargetKind::StaticLibrary, DirId::ROOT, "b.c");
        b.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link_item("A", UsageScope::Public));
        b.usage
            .interface_link_libraries
            .get_or_insert_with(Vec::new)
            .push(link_item("A", UsageScope::Public));
        model.add_target(b)?;
        let mut c = target("C", TargetKind::Executable, DirId::ROOT, "c.c");
        c.usage
            .link_libraries
            .get_or_insert_with(Vec::new)
            .push(link_item("B", UsageScope::Private));
        model.add_target(c)?;
        model.add_target(target("D", TargetKind::StaticLibrary, sub, "d.c"))?;
        let mut e = target("E", TargetKind::StaticLibrary, leaf, "e.c");
        if edit == Edit::LeafDefinition {
            e.usage.push(
                UsageField::CompileDefinitions,
                BT::new("FOO=1".into(), Default::default()),
            );
        }
        model.add_target(e)?;
        if edit == Edit::NewTarget {
            model.add_target(target("F", TargetKind::StaticLibrary, DirId::ROOT, "f.c"))?;
        }
        if edit == Edit::CustomCommand {
            let mut command = CustomCommand::new(
                DirId::ROOT,
                CustomCommandKind::Output,
                Default::default(),
                Default::default(),
            );
            command.outputs.push(BT::new(
                format!("{BUILD}/gen.txt").into(),
                Default::default(),
            ));
            command
                .command_lines
                .push(vec!["echo".into(), "gen".into()]);
            model.add_command(command)?;
        }
        Ok(model)
    }

    fn read(host: &PureHost, file: &str) -> TestResult<Vec<u8>> {
        Ok(host.read(
            &Path::new(BUILD).join(file),
            ReadRange::All { limit: 1 << 24 },
        )?)
    }

    /// The manifests of one generation.
    #[derive(Debug, PartialEq, Eq)]
    struct Outputs {
        build: Vec<u8>,
        rules: Vec<u8>,
        compile_commands: Vec<u8>,
    }

    /// Generate `model` with the fragment cache. Then generate it again
    /// without the cache, and return the report and the outputs of both runs.
    fn generate(
        host: &PureHost,
        model: &ProjectModel,
        verify: bool,
    ) -> TestResult<(IncrementalReport, IncrementalKeys, Outputs, Outputs)> {
        let result = wefti_resolve::resolve(model, host, &[])?;
        let keys = compute_keys(model, &result).map_err(|reason| reason.as_str())?;
        let dir = Path::new(BUILD);
        let compile_commands = |result: &wefti_resolve::GenerationResult| -> TestResult<Vec<u8>> {
            let graph = result.graphs.first().ok_or("no graph")?;
            Ok(wefti_gen_common::compile_commands::render(graph, BUILD.as_bytes())?.to_vec())
        };
        let report = super::super::generate_single_config_incremental(
            &result,
            host,
            dir,
            model,
            IncrementalOptions {
                input: IncrementalInput::Enabled(&keys),
                verify,
                cache_host: None,
            },
        )?;
        let incremental = Outputs {
            build: read(host, "build.ninja")?,
            rules: read(host, "CMakeFiles/rules.ninja")?,
            compile_commands: compile_commands(&result)?,
        };
        // A full generation from a fresh resolve of the same model.
        let fresh = wefti_resolve::resolve(model, host, &[])?;
        super::super::generate_single_config_with_model(&fresh, host, dir, model)?;
        let full = Outputs {
            build: read(host, "build.ninja")?,
            rules: read(host, "CMakeFiles/rules.ninja")?,
            compile_commands: compile_commands(&fresh)?,
        };
        Ok((report, keys, incremental, full))
    }

    /// The names of the targets whose key differs between `old` and `new`.
    fn changed(old: &IncrementalKeys, new: &IncrementalKeys) -> Vec<String> {
        new.targets
            .iter()
            .filter(|entry| {
                old.targets
                    .iter()
                    .find(|previous| previous.name == entry.name)
                    .is_none_or(|previous| previous.key != entry.key)
            })
            .map(|entry| entry.name.to_string())
            .collect()
    }

    /// Prime the cache with the base project and return its keys.
    fn prime(host: &PureHost) -> TestResult<IncrementalKeys> {
        let (report, keys, incremental, full) = generate(host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, Some("no-cache"));
        assert_eq!(report.steps_reused, 0);
        assert!(report.cache_written, "{report:?}");
        assert!(report.verified);
        assert_eq!(incremental, full);
        Ok(keys)
    }

    #[test]
    fn unchanged_project_reuses_every_target() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, None, "{report:?}");
        assert_eq!(report.targets_reused, report.targets_total);
        assert_eq!(report.targets_total, 5);
        assert_eq!(report.steps_reused, report.steps_total);
        assert!(report.steps_total > 0);
        assert!(
            !report.cache_written,
            "an unchanged cache is not written again"
        );
        assert!(report.verified);
        assert_eq!(incremental, full);
        Ok(())
    }

    /// T37: a private compile definition of the leaf target E renders only E.
    #[test]
    fn t37_leaf_compile_definition_rebuilds_only_the_leaf() -> TestResult {
        let host = host()?;
        let base = prime(&host)?;
        let (report, keys, incremental, full) =
            generate(&host, &project(Edit::LeafDefinition)?, true)?;
        assert_eq!(changed(&base, &keys), ["E"]);
        assert_eq!(report.fallback, None, "{report:?}");
        assert_eq!(report.targets_reused, 4, "{report:?}");
        assert_eq!(report.targets_rebuilt, 1, "{report:?}");
        assert!(report.steps_reused > 0 && report.steps_reused < report.steps_total);
        assert!(report.verified);
        assert!(report.cache_written);
        assert_eq!(incremental, full);
        let text = String::from_utf8_lossy(&incremental.build);
        assert!(text.contains("-DFOO=1"), "{text}");
        Ok(())
    }

    /// T38: an interface compile definition of A renders A and its consumers B and C.
    #[test]
    fn t38_interface_definition_rebuilds_the_consumers() -> TestResult {
        let host = host()?;
        let base = prime(&host)?;
        let (report, keys, incremental, full) =
            generate(&host, &project(Edit::InterfaceDefinition)?, true)?;
        assert_eq!(changed(&base, &keys), ["A", "B", "C"]);
        assert_eq!(report.fallback, None, "{report:?}");
        assert_eq!(report.targets_reused, 2, "{report:?}");
        assert_eq!(report.targets_rebuilt, 3, "{report:?}");
        assert!(report.verified);
        assert_eq!(incremental, full);
        let text = String::from_utf8_lossy(&incremental.build);
        assert!(text.contains("-DBAR=2"), "{text}");
        Ok(())
    }

    /// A directory compile definition renders the targets of the directory and
    /// of its child directories.
    #[test]
    fn directory_definition_rebuilds_the_directory_subtree() -> TestResult {
        let host = host()?;
        let base = prime(&host)?;
        let (report, keys, incremental, full) =
            generate(&host, &project(Edit::DirectoryDefinition)?, true)?;
        assert_eq!(changed(&base, &keys), ["D", "E"]);
        assert_eq!(report.fallback, None, "{report:?}");
        assert_eq!(report.targets_reused, 3, "{report:?}");
        assert!(report.verified);
        assert_eq!(incremental, full);
        Ok(())
    }

    /// A structural change makes a different render context. Then no cached
    /// step is used, and the output is the output of a full generation.
    #[test]
    fn structural_changes_render_every_step() -> TestResult {
        for edit in [Edit::NewTarget, Edit::OutputName, Edit::CustomCommand] {
            let host = host()?;
            prime(&host)?;
            let (report, _, incremental, full) = generate(&host, &project(edit)?, true)?;
            assert_eq!(report.fallback, Some("render-context"), "{report:?}");
            assert_eq!(report.steps_reused, 0);
            assert_eq!(report.targets_reused, 0);
            assert!(report.verified);
            assert_eq!(incremental, full);
            // The next generation of the same project uses the new cache.
            let (again, _, incremental, full) = generate(&host, &project(edit)?, true)?;
            assert_eq!(again.fallback, None, "{again:?}");
            assert_eq!(again.steps_reused, again.steps_total);
            assert_eq!(incremental, full);
        }
        Ok(())
    }

    fn cache_file() -> std::path::PathBuf {
        Path::new(BUILD).join(CACHE_PATH)
    }

    /// Append the SHA-256 trailer of `record` to it.
    fn seal(record: &mut Vec<u8>) {
        let trailer = super::digest(record);
        record.extend_from_slice(&trailer);
    }

    /// Replace the SHA-256 trailer of a changed cache file.
    fn reseal(bytes: &mut Vec<u8>) {
        bytes.truncate(bytes.len().saturating_sub(super::TRAILER_BYTES));
        seal(bytes);
    }

    /// A damaged, truncated, oversized, or linked cache file gives a full render.
    #[test]
    fn invalid_cache_files_fall_back_to_a_full_render() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let good = host.read(&cache_file(), ReadRange::All { limit: 1 << 24 })?;
        let mut huge_targets = good.clone();
        // The target count follows the magic, the render key, and the step
        // count. The trailer is made again, so the decoder checks the count.
        if let Some(count) = huge_targets.get_mut(88..92) {
            count.copy_from_slice(&u32::MAX.to_le_bytes());
        }
        reseal(&mut huge_targets);
        let mut huge_entries = good.clone();
        huge_entries.truncate(88);
        huge_entries.extend_from_slice(&0_u32.to_le_bytes());
        huge_entries.extend_from_slice(&(1_u32 << 23).to_le_bytes());
        seal(&mut huge_entries);
        let mut flipped = good.clone();
        if let Some(last) = flipped.last_mut() {
            *last ^= 0x55;
        }
        // A changed key in the entry table, with the old trailer.
        let decoded = super::decode(good.clone()).ok_or("valid cache")?;
        let table_start = good
            .len()
            .saturating_sub(super::TRAILER_BYTES)
            .checked_sub(decoded.entries.len() * super::ENTRY_BYTES as usize)
            .ok_or("entry table")?;
        let mut entry_key = good.clone();
        if let Some(byte) = entry_key.get_mut(table_start + 4) {
            *byte ^= 0x01;
        }
        let truncated = good.get(..good.len() / 2).unwrap_or_default().to_vec();
        let mut longer = good.clone();
        longer.extend_from_slice(b"tail");
        let cases: [(&str, Vec<u8>); 8] = [
            ("empty", Vec::new()),
            ("magic", b"not a cache".to_vec()),
            ("truncated", truncated),
            ("huge-targets", huge_targets),
            ("huge-entries", huge_entries),
            ("flipped", flipped),
            ("entry-key", entry_key),
            ("longer", longer),
        ];
        for (name, bytes) in cases {
            host.write(&cache_file(), &bytes, WriteMode::Truncate)?;
            let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
            assert_eq!(report.fallback, Some("no-cache"), "{name}: {report:?}");
            assert_eq!(report.steps_reused, 0, "{name}");
            assert_eq!(incremental, full, "{name}");
        }
        // A link at the cache path is not read.
        let target = Path::new("/work/elsewhere.bin");
        host.write(target, &good, WriteMode::Truncate)?;
        host.remove_file(&cache_file())?;
        host.symlink(target, &cache_file())?;
        let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, Some("no-cache"), "{report:?}");
        assert_eq!(incremental, full);
        Ok(())
    }

    #[test]
    fn decode_refuses_counts_larger_than_the_file() {
        let mut header = super::MAGIC.to_vec();
        header.extend_from_slice(&[0; 32]);
        header.extend_from_slice(&u64::MAX.to_le_bytes());
        header.extend_from_slice(&[0; 40]);
        let mut targets = header.clone();
        targets.extend_from_slice(&(1_u32 << 20).to_le_bytes());
        seal(&mut targets);
        assert!(super::decode(targets).is_none());
        let mut entries = header;
        entries.extend_from_slice(&0_u32.to_le_bytes());
        entries.extend_from_slice(&(1_u32 << 20).to_le_bytes());
        seal(&mut entries);
        assert!(super::decode(entries).is_none());
    }

    #[test]
    fn leaf_splice_rejects_a_compile_command_at_the_response_limit() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let dir = Path::new(BUILD);
        let model = project(Edit::None)?;
        let result = wefti_resolve::resolve(&model, &host, &[])?;
        let (step, object) = result
            .graphs
            .first()
            .ok_or("no graph")?
            .steps
            .iter()
            .enumerate()
            .find_map(|(step, action)| match action {
                wefti_resolve::BuildStep::Compile { object, .. } => Some((step, object)),
                _ => None,
            })
            .ok_or("no compile step")?;
        let previous = super::manifest_digest(&host, dir).ok_or("no manifest digest")?;
        let update = |argument: wefti_base::BString| {
            let command = wefti_resolve::Invocation::from_argv(vec!["clang-cl".into(), argument]);
            super::splice_leaf_compiles(
                &host,
                dir,
                previous,
                &[super::LeafCompile {
                    step,
                    object,
                    invocation: &command,
                }],
                None,
            )
        };
        assert!(update("-DVALUE=1".into()).is_some());
        let limit = crate::commands::Commands::new(&host).posix_limit;
        assert!(update(vec![b'x'; limit.saturating_sub(b"clang-cl ".len())].into()).is_none());
        Ok(())
    }

    #[test]
    fn manifest_digest_mismatch_rejects_all_ranges() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let mut manifest = read(&host, "build.ninja")?;
        *manifest.first_mut().ok_or("empty manifest")? ^= 1;
        host.write(
            &Path::new(BUILD).join("build.ninja"),
            &manifest,
            WriteMode::Truncate,
        )?;
        let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, Some("manifest-digest"));
        assert_eq!(report.steps_reused, 0);
        assert_eq!(incremental, full);
        Ok(())
    }

    /// The verification gate passes on reuse and finds a wrong cached text.
    #[test]
    fn verification_finds_a_different_byte() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let (report, _, _, _) = generate(&host, &project(Edit::None)?, true)?;
        assert!(report.verified && report.steps_reused > 0, "{report:?}");
        // Authenticate a manifest with the wrong step text to simulate a renderer bug.
        let mut bytes = host.read(&cache_file(), ReadRange::All { limit: 1 << 24 })?;
        let decoded = super::decode(bytes.clone()).ok_or("valid cache")?;
        let last = decoded.entries.last().ok_or("an entry")?.range.clone();
        let mut manifest = read(&host, "build.ninja")?;
        *manifest.get_mut(last.start).ok_or("step start")? = b'#';
        host.write(
            &Path::new(BUILD).join("build.ninja"),
            &manifest,
            WriteMode::Truncate,
        )?;
        bytes
            .get_mut(56..88)
            .ok_or("manifest digest")?
            .copy_from_slice(&super::digest(&manifest));
        reseal(&mut bytes);
        host.write(&cache_file(), &bytes, WriteMode::Truncate)?;
        let model = project(Edit::None)?;
        let result = wefti_resolve::resolve(&model, &host, &[])?;
        let keys = compute_keys(&model, &result).map_err(|reason| reason.as_str())?;
        let generated = super::super::generate_single_config_incremental(
            &result,
            &host,
            Path::new(BUILD),
            &model,
            IncrementalOptions {
                input: IncrementalInput::Enabled(&keys),
                verify: true,
                cache_host: None,
            },
        );
        let Err(error) = generated else {
            panic!("the gate must find the changed byte");
        };
        assert!(
            error.to_string().contains("WEFTI_VERIFY_INCREMENTAL_GEN"),
            "{error}"
        );
        // The gate leaves the full manifest and removes the cache.
        let written = read(&host, "build.ninja")?;
        let fresh = wefti_resolve::resolve(&model, &host, &[])?;
        super::super::generate_single_config_with_model(&fresh, &host, Path::new(BUILD), &model)?;
        assert_eq!(written, read(&host, "build.ninja")?);
        assert!(
            host.metadata(&cache_file(), wefti_host::Follow::No)
                .is_err()
        );
        Ok(())
    }

    /// The base project with 48 more libraries, so the step render runs on
    /// parallel workers. `edited` gets a private compile definition.
    fn wide_project(host: &PureHost, edited: Option<usize>) -> TestResult<ProjectModel> {
        let mut model = project(Edit::None)?;
        for index in 0..48 {
            let source = format!("x{index}.c");
            host.seed_file(&Path::new("/work/src").join(&source), b"int x;\n")?;
            let mut target = Target::new(
                format!("X{index}").into(),
                TargetKind::StaticLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Default::default(),
                Default::default(),
            );
            target
                .sources
                .push(BT::new(source.into(), Default::default()));
            if edited == Some(index) {
                target.usage.push(
                    UsageField::CompileDefinitions,
                    BT::new("WIDE=1".into(), Default::default()),
                );
            }
            model.add_target(target)?;
        }
        Ok(model)
    }

    #[test]
    fn parallel_render_splices_cached_steps() -> TestResult {
        let host = host()?;
        let (first, _, incremental, full) = generate(&host, &wide_project(&host, None)?, true)?;
        assert!(first.steps_total >= 64, "{first:?}");
        assert_eq!(incremental, full);
        let (report, _, incremental, full) =
            generate(&host, &wide_project(&host, Some(30))?, true)?;
        assert_eq!(report.fallback, None, "{report:?}");
        assert_eq!(report.targets_rebuilt, 1, "{report:?}");
        assert_eq!(report.targets_reused, report.targets_total - 1);
        assert!(report.verified);
        assert_eq!(incremental, full);
        assert!(String::from_utf8_lossy(&incremental.build).contains("-DWIDE=1"));
        Ok(())
    }

    /// A render input outside the step payload (here the response-file switch of
    /// the environment) changes the render context, so no cached step is used.
    #[test]
    fn render_settings_outside_the_steps_render_again() -> TestResult {
        let host = host()?;
        prime(&host)?;
        host.env_set(b"CMAKE_NINJA_FORCE_RESPONSE_FILE", Some(b"1"));
        let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, Some("render-context"), "{report:?}");
        assert_eq!(report.steps_reused, 0);
        assert!(report.verified);
        assert_eq!(incremental, full);
        assert!(String::from_utf8_lossy(&incremental.build).contains("RSP_FILE"));
        Ok(())
    }

    #[test]
    fn disabled_input_removes_the_cache() -> TestResult {
        let host = host()?;
        prime(&host)?;
        let model = project(Edit::None)?;
        let result = wefti_resolve::resolve(&model, &host, &[])?;
        let report = super::super::generate_single_config_incremental(
            &result,
            &host,
            Path::new(BUILD),
            &model,
            IncrementalOptions {
                input: IncrementalInput::Disabled("disabled"),
                verify: true,
                cache_host: None,
            },
        )?;
        assert_eq!(report.fallback, Some("disabled"));
        assert!(!report.verified);
        assert!(
            host.metadata(&cache_file(), wefti_host::Follow::No)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn environment_switch_turns_the_cache_off() -> TestResult {
        let host = host()?;
        prime(&host)?;
        host.env_set(b"WEFTI_NO_INCREMENTAL", Some(b"1"));
        let (report, _, incremental, full) = generate(&host, &project(Edit::None)?, true)?;
        assert_eq!(report.fallback, Some("disabled"));
        assert_eq!(incremental, full);
        Ok(())
    }
}

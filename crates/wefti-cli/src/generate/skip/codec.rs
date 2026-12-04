//! Binary format of `generation.v1.bin`.
//!
//! The file starts with [`MAGIC`] and a version, and ends with the SHA-256 digest
//! of all bytes before it. All integers are little endian. A byte string is a
//! `u32` length and the bytes. A list is a `u32` count and the items. The decoder
//! examines each length and count against the bytes that remain, so a damaged file
//! cannot cause a large allocation.

use std::collections::HashMap;
use std::path::PathBuf;

use wefti_base::BString;
use wefti_base::hash::Sha256Hasher;
use wefti_eval::journal::GenerationDomainDigests;
use wefti_gen_ninja::{RerunManifestInfo, is_relative_manifest_node};
use wefti_host::{Stream, path};
use wefti_model::GeneratorKind;

use super::{
    leaf::Baseline,
    observe::{Probe, Stamp},
};

/// The first bytes of the file.
const MAGIC: &[u8; 8] = b"WFTIF0\0\n";

/// The format version.
const VERSION: u32 = 5;

/// The length of the SHA-256 trailer.
const DIGEST_LEN: usize = 32;

/// The largest file that the decoder reads and that the encoder writes.
pub(super) const MAX_FILE_BYTES: u64 = 64 << 20;

/// The most items that the decoder allocates for a list before it reads them. A
/// count can be as large as the file, and an item in memory is larger than its
/// encoding, so a crafted count must not set the allocation.
pub(super) const MAX_PREALLOCATED_ITEMS: usize = 1024;

/// Return an empty list with space for at most `count` items.
pub(super) fn list_for<T>(count: usize) -> Vec<T> {
    Vec::with_capacity(count.min(MAX_PREALLOCATED_ITEMS))
}

/// Per-request `file(GENERATE)` metadata for sound `FileGenerateOnly` skips.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FilegenRequestRecord {
    /// Digest of structural fields: `DIRECTORY`, `CMP0070`, `CMP0189`, `ARG0`,
    /// `ARG1`, `CONDITION`, and `TARGET`.
    pub(super) structural: [u8; 32],
    /// Digest of all ledger fields for this request plus any `INPUT` file content.
    pub(super) full: [u8; 32],
    /// Whether this request can be re-evaluated in isolation without running target
    /// resolution or rewriting Ninja manifests.
    pub(super) partial_eligible: bool,
    /// Sorted output paths produced by this request during the recorded generation.
    pub(super) outputs: Vec<PathBuf>,
}

/// The decoded contents of `generation.v1.bin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Sidecar {
    /// The generator of the recorded generation: Ninja or Ninja Multi-Config.
    pub(super) generator: GeneratorKind,
    /// The digests of the configure state that the generation read.
    pub(super) digests: GenerationDomainDigests,
    /// Per-request `file(GENERATE)` digests and recorded output paths.
    pub(super) filegen_requests: Vec<FilegenRequestRecord>,
    /// The digest of the diagnostic presentation settings.
    pub(super) presentation: [u8; 32],
    /// The rerun edge data of the generated manifests.
    pub(super) rerun: RerunManifestInfo,
    /// The configure inputs of the build graph (`BuildGraph::configure_inputs`), in
    /// order, when the listfile list of the generation is the directory listfiles
    /// and these inputs only. `None` when a rerun-only update cannot rebuild the
    /// list: then a listfile change needs a full generation.
    pub(super) rerun_patch: Option<Vec<BString>>,
    /// The state that an eligible leaf update can reuse.
    pub(super) leaf: Option<Baseline>,
    /// Each host observation of the generation, with its state after the generation.
    pub(super) stamps: Vec<(Probe, Stamp)>,
    /// The text that the generation wrote to the standard streams, in order.
    pub(super) output: Vec<(Stream, Vec<u8>)>,
}

/// Return the SHA-256 digest of `data`.
pub(super) fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hash = Sha256Hasher::new();
    hash.update(data);
    hash.finalize_bytes()
}

/// Encode `sidecar`. Return `None` if a length does not fit the format, or if the
/// file would be larger than [`MAX_FILE_BYTES`]: the decoder would not read it.
pub(super) fn encode(sidecar: &Sidecar) -> Option<Vec<u8>> {
    let mut out = Writer(
        Vec::with_capacity(4096),
        HashMap::new(),
        BString::default(),
        0,
    );
    out.0.extend_from_slice(MAGIC);
    out.u32(VERSION);
    out.u8(match sidecar.generator {
        GeneratorKind::Ninja => 1,
        GeneratorKind::NinjaMultiConfig => 2,
        _ => return None,
    });
    let digests = &sidecar.digests;
    for digest in [
        &digests.build,
        &digests.rerun,
        &digests.generator,
        &digests.cache,
        &digests.filegen,
    ] {
        out.0.extend_from_slice(digest);
    }
    for flag in [
        digests.filegen_has_target_genex,
        digests.filegen_volatile,
        digests.generator_volatile,
    ] {
        out.u8(u8::from(flag));
    }
    out.len(sidecar.filegen_requests.len())?;
    for req in &sidecar.filegen_requests {
        out.0.extend_from_slice(&req.structural);
        out.0.extend_from_slice(&req.full);
        out.u8(u8::from(req.partial_eligible));
        out.len(req.outputs.len())?;
        for file in &req.outputs {
            out.path(&path::from_native(file))?;
        }
    }
    out.0.extend_from_slice(&sidecar.presentation);
    let rerun = &sidecar.rerun;
    for list in [&rerun.manifests, &rerun.inputs, &rerun.programs] {
        out.len(list.len())?;
        for item in list {
            out.path(item)?;
        }
    }
    out.bytes(&rerun.output_prefix)?;
    match &sidecar.rerun_patch {
        None => out.u8(0),
        Some(inputs) => {
            out.u8(1);
            out.len(inputs.len())?;
            for input in inputs {
                out.path(input)?;
            }
        }
    }
    out.u8(u8::from(sidecar.leaf.is_some()));
    if let Some(leaf) = &sidecar.leaf {
        leaf.encode(&mut out)?;
    }
    out.len(sidecar.stamps.len())?;
    for (probe, stamp) in &sidecar.stamps {
        probe.encode(&mut out)?;
        stamp.encode(&mut out)?;
    }
    out.len(sidecar.output.len())?;
    for (stream, bytes) in &sidecar.output {
        out.u8(match stream {
            Stream::Stdout => 1,
            Stream::Stderr => 2,
        });
        out.bytes(bytes)?;
    }
    if u64::try_from(out.0.len().saturating_add(DIGEST_LEN)).ok()? > MAX_FILE_BYTES {
        return None;
    }
    let digest = sha256(&out.0);
    out.0.extend_from_slice(&digest);
    Some(out.0)
}

/// Decode a file that [`encode`] wrote. Return the reason of a failure.
pub(super) fn decode(data: &[u8]) -> Result<Sidecar, &'static str> {
    let body_len = data
        .len()
        .checked_sub(DIGEST_LEN)
        .ok_or("sidecar-truncated")?;
    let (body, digest) = data.split_at(body_len);
    if sha256(body) != digest {
        return Err("sidecar-digest");
    }
    let mut input = Reader(body, Vec::new(), 0);
    if input.take(MAGIC.len())? != MAGIC || input.u32()? != VERSION {
        return Err("sidecar-version");
    }
    let generator = match input.u8()? {
        1 => GeneratorKind::Ninja,
        2 => GeneratorKind::NinjaMultiConfig,
        _ => return Err("sidecar-corrupt"),
    };
    let digests = GenerationDomainDigests {
        build: input.digest()?,
        rerun: input.digest()?,
        generator: input.digest()?,
        cache: input.digest()?,
        filegen: input.digest()?,
        filegen_has_target_genex: input.bool()?,
        filegen_volatile: input.bool()?,
        generator_volatile: input.bool()?,
    };
    let req_count = input.count()?;
    let mut filegen_requests = list_for(req_count);
    for _ in 0..req_count {
        let structural = input.digest()?;
        let full = input.digest()?;
        let partial_eligible = input.bool()?;
        let out_count = input.count()?;
        let mut outputs = list_for(out_count);
        for _ in 0..out_count {
            outputs.push(path::to_native(&input.path()?));
        }
        filegen_requests.push(FilegenRequestRecord {
            structural,
            full,
            partial_eligible,
            outputs,
        });
    }
    let presentation = input.digest()?;
    let mut lists = [Vec::new(), Vec::new(), Vec::new()];
    for list in &mut lists {
        let count = input.count()?;
        list.reserve(count.min(MAX_PREALLOCATED_ITEMS));
        for _ in 0..count {
            list.push(input.path()?);
        }
    }
    let [manifests, inputs, programs] = lists;
    if manifests
        .iter()
        .any(|node| !is_relative_manifest_node(node))
    {
        return Err("manifest-path");
    }
    let rerun = RerunManifestInfo {
        manifests,
        inputs,
        programs,
        output_prefix: input.bytes()?.into(),
    };
    let rerun_patch = if input.bool()? {
        let count = input.count()?;
        let mut inputs = list_for(count);
        for _ in 0..count {
            inputs.push(input.path()?);
        }
        Some(inputs)
    } else {
        None
    };
    let leaf = if input.bool()? {
        Some(Baseline::decode(&mut input)?)
    } else {
        None
    };
    let count = input.count()?;
    let mut stamps = list_for(count);
    for _ in 0..count {
        stamps.push((Probe::decode(&mut input)?, Stamp::decode(&mut input)?));
    }
    let count = input.count()?;
    let mut output = list_for(count);
    for _ in 0..count {
        let stream = match input.u8()? {
            1 => Stream::Stdout,
            2 => Stream::Stderr,
            _ => return Err("sidecar-corrupt"),
        };
        output.push((stream, input.bytes()?.to_vec()));
    }
    if !input.0.is_empty() {
        return Err("sidecar-corrupt");
    }
    Ok(Sidecar {
        generator,
        digests,
        filegen_requests,
        presentation,
        rerun,
        rerun_patch,
        leaf,
        stamps,
        output,
    })
}

/// The output buffer of [`encode`].
pub(super) struct Writer(Vec<u8>, HashMap<BString, u32>, BString, u64);

impl Writer {
    pub(super) fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    pub(super) fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(super) fn i128(&mut self, value: i128) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a length or a count. Return `None` above `u32::MAX`.
    pub(super) fn len(&mut self, len: usize) -> Option<()> {
        self.u32(u32::try_from(len).ok()?);
        Some(())
    }

    /// Refer to an existing path or store its suffix after the shared prefix.
    pub(super) fn path(&mut self, bytes: &[u8]) -> Option<()> {
        self.3 = self.3.saturating_add(bytes.len() as u64);
        if self.3 > MAX_FILE_BYTES {
            return None;
        }
        if let Some(&index) = self.1.get(bytes) {
            self.u32(index);
            return Some(());
        }
        let index = u32::try_from(self.1.len()).ok()?;
        self.u32(index);
        let prefix = self.2.iter().zip(bytes).take_while(|(a, b)| a == b).count();
        self.len(prefix)?;
        self.bytes(bytes.get(prefix..)?)?;
        self.2 = bytes.into();
        self.1.insert(self.2.clone(), index);
        Some(())
    }

    pub(super) fn digest(&mut self, digest: &[u8; 32]) {
        self.0.extend_from_slice(digest);
    }

    pub(super) fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        self.len(bytes.len())?;
        self.0.extend_from_slice(bytes);
        Some(())
    }
}

/// The input of [`decode`]: the bytes that remain.
pub(super) struct Reader<'a>(&'a [u8], Vec<BString>, u64);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        if len > self.0.len() {
            return Err("sidecar-truncated");
        }
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let mut out = [0_u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(super) fn u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.array::<1>()?[0])
    }

    pub(super) fn bool(&mut self) -> Result<bool, &'static str> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("sidecar-corrupt"),
        }
    }

    pub(super) fn u32(&mut self) -> Result<u32, &'static str> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(super) fn u64(&mut self) -> Result<u64, &'static str> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(super) fn i128(&mut self) -> Result<i128, &'static str> {
        Ok(i128::from_le_bytes(self.array()?))
    }

    pub(super) fn digest(&mut self) -> Result<[u8; 32], &'static str> {
        self.array()
    }

    /// Read a count of items. Each item has at least one byte, so a count above the
    /// remaining length is damage.
    pub(super) fn count(&mut self) -> Result<usize, &'static str> {
        let count = usize::try_from(self.u32()?).map_err(|_| "sidecar-corrupt")?;
        if count > self.0.len() {
            return Err("sidecar-corrupt");
        }
        Ok(count)
    }

    /// Reconstruct a path from the preceding path or return an interned path.
    pub(super) fn path(&mut self) -> Result<BString, &'static str> {
        let index = self.u32()? as usize;
        if let Some(path) = self.1.get(index) {
            self.2 = self.2.saturating_add(path.len() as u64);
            return if self.2 <= MAX_FILE_BYTES {
                Ok(path.clone())
            } else {
                Err("sidecar-corrupt")
            };
        }
        if index != self.1.len() {
            return Err("sidecar-corrupt");
        }
        let prefix = self.u32()? as usize;
        let suffix = self.bytes()?;
        let base = self.1.last().map_or(b"".as_slice(), |path| path.as_slice());
        let base = base.get(..prefix).ok_or("sidecar-corrupt")?;
        let len = base.len().saturating_add(suffix.len());
        self.2 = self.2.saturating_add(len as u64);
        if self.2 > MAX_FILE_BYTES {
            return Err("sidecar-corrupt");
        }
        let mut path = BString::from(base);
        path.extend_from_slice(suffix);
        self.1.push(path.clone());
        Ok(path)
    }

    pub(super) fn bytes(&mut self) -> Result<&'a [u8], &'static str> {
        let len = usize::try_from(self.u32()?).map_err(|_| "sidecar-corrupt")?;
        self.take(len)
    }
}

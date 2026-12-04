// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use wefti_json::Value;

use super::{
    CacheEntryKind, CacheManifest, GhaCacheKey, INVALID_TAG, LOCAL_STORE, ManifestEntry, Method,
    RESPONSE_LIMIT, RemoteError, RemoteStoreClient, RemoteTrust, decode_blob, decode_entry,
    entry_tag, gha, read_frame, tags_equal,
};
use crate::{
    ArchiveLimits, Digest, EntryBudget, ProbeBundle, Store, VerifyOutcome, probe_payload_valid,
    verify_trace,
};

const LIMITS: ArchiveLimits = ArchiveLimits::DEFAULT;
const ARCHIVE_BYTES: usize = LIMITS.archive_bytes as usize;
const INVALID_PACK: RemoteError = RemoteError::Failure("The remote cache pack is invalid.");
// GitHub Actions uses immutable keys. Reserve at most once per Wefti process.
static GHA_SAVE_STARTED: AtomicBool = AtomicBool::new(false);

/// How the client transfers cache data.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RemoteTransportMode {
    /// Transfer individual cache entries and blobs.
    #[default]
    Objects,
    /// Transfer a portable archive for a toolchain.
    Pack,
}

impl RemoteTransportMode {
    /// Return the name used in environment settings and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Objects => "objects",
            Self::Pack => "pack",
        }
    }
}

/// Service that holds the remote cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteBackend {
    /// An HTTP object store.
    Http,
    /// An S3 object store using Signature Version 4.
    S3,
    /// GitHub Actions Cache v2.
    GitHubActions,
}

impl RemoteBackend {
    /// Return the backend name for diagnostic output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::S3 => "s3",
            Self::GitHubActions => "github-actions",
        }
    }
}

/// Remote cache settings that are safe to print.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteDiagnostic {
    /// Configured cache service.
    pub backend: RemoteBackend,
    /// Effective trust level.
    pub trust: RemoteTrust,
    /// Configured transfer method.
    pub mode: RemoteTransportMode,
    /// Endpoint host, with its port if specified.
    pub endpoint_host: String,
}

/// Result of restoring one portable archive.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PackRestore {
    /// Number of compressed bytes received.
    pub bytes: usize,
    /// Number of entries admitted, including entries already present.
    pub accepted: usize,
    /// Number of entries skipped because their traces or pins did not match.
    pub skipped: usize,
}

impl RemoteStoreClient<'_> {
    /// Return the effective cache settings without sending a request.
    pub fn diagnostic(&self) -> RemoteDiagnostic {
        self.config.diagnostic()
    }

    /// Test connectivity with one authenticated request. A cache miss confirms connectivity.
    /// Return `None` when remote access is disabled or the circuit is open.
    pub fn probe_remote(
        &mut self,
        toolchain: Digest,
        build_identity: &str,
    ) -> Result<Option<RemoteDiagnostic>, RemoteError> {
        self.attempt(false, |client, deadline| {
            let key = client.pack_key(toolchain, build_identity, false)?;
            if client.config.gha {
                client.gha_download_url(&key, deadline)?;
            } else {
                client.request(
                    &pack_path(toolchain, key.version()),
                    Method::Head,
                    64 * 1024,
                    deadline,
                )?;
            }
            Ok(Some(client.diagnostic()))
        })
    }

    /// Restore a portable pack and admit only entries that pass trust and trace checks.
    ///
    /// Use a bounded portable gzip tar decoder for `decode`. It receives the same
    /// limits as local archive import. A cache miss or disabled client yields `None`.
    /// The local store must permit writes.
    pub fn pull_pack(
        &mut self,
        store: &Store<'_>,
        toolchain: Digest,
        build_identity: &str,
        decode: impl FnOnce(&[u8], &ArchiveLimits) -> Result<ProbeBundle, RemoteError>,
    ) -> Result<Option<PackRestore>, RemoteError> {
        if self.config.mode != RemoteTransportMode::Pack || self.disabled() {
            return Ok(None);
        }
        let not_writable =
            RemoteError::Failure("The local cache store must be writable to restore a pack.");
        if !store.writable() {
            return Err(not_writable);
        }
        self.attempt(false, |client, deadline| {
            drop(
                store
                    .lock_cache(Duration::ZERO)
                    .map_err(|error| match error.kind {
                        std::io::ErrorKind::PermissionDenied
                        | std::io::ErrorKind::ReadOnlyFilesystem => not_writable,
                        _ => LOCAL_STORE,
                    })?,
            );
            let deadline = if client.config.gha {
                deadline.min(client.host.monotonic() + gha::RESTORE_TIMEOUT)
            } else {
                deadline
            };
            let key = client.pack_key(toolchain, build_identity, false)?;
            let bytes = if client.config.gha {
                client.gha_pull(&key, ARCHIVE_BYTES, deadline)?
            } else {
                client.request(
                    &pack_path(toolchain, key.version()),
                    Method::Get,
                    ARCHIVE_BYTES,
                    deadline,
                )?
            };
            let Some(bytes) = bytes else { return Ok(None) };
            let mut report = PackRestore {
                bytes: bytes.len(),
                ..PackRestore::default()
            };
            let bundle = decode(&bytes, &LIMITS)?;
            drop(bytes);
            client.admit_pack(store, &bundle, &mut report, deadline)?;
            Ok(Some(report))
        })
    }

    /// Export selected content-keyed entries and save a single portable pack.
    ///
    /// Call after a successful configure that produced new entries. Include any
    /// previously restored entries that the next run should also receive.
    /// Use a deterministic portable gzip tar encoder for `encode`. The caller
    /// selects portable configure entries by key. Pass `Probe` for try-compile
    /// probes, and `Configure` for compiler ID, platform queries, or toolchain
    /// evidence. Return the bytes uploaded, or `None` when the save is skipped.
    pub fn push_pack(
        &mut self,
        store: &Store<'_>,
        toolchain: Digest,
        build_identity: &str,
        entries: &[(CacheEntryKind, Digest)],
        encode: impl FnOnce(&ProbeBundle, &ArchiveLimits) -> Result<Vec<u8>, RemoteError>,
    ) -> Result<Option<usize>, RemoteError> {
        if self.config.mode != RemoteTransportMode::Pack
            || !self.can_write()
            || entries.is_empty()
            || (self.config.gha && GHA_SAVE_STARTED.load(Ordering::Relaxed))
            || !store.readable().map_err(|_| LOCAL_STORE)?
        {
            return Ok(None);
        }
        self.attempt(true, |client, deadline| {
            let deadline = if client.config.gha {
                deadline.min(client.host.monotonic() + gha::SAVE_TIMEOUT)
            } else {
                deadline
            };
            let key = client.pack_key(toolchain, build_identity, true)?;
            let bundle = client.collect_pack(store, entries, deadline)?;
            if bundle.entries.is_empty() {
                return Ok(None);
            }
            let bytes = encode(&bundle, &LIMITS)?;
            drop(bundle);
            if bytes.len() > ARCHIVE_BYTES {
                return Err(RESPONSE_LIMIT);
            }
            if client.config.gha {
                client.check_deadline(deadline)?;
                if GHA_SAVE_STARTED.swap(true, Ordering::Relaxed) {
                    return Ok(None);
                }
                if !client.gha_push(store, &key, &bytes, deadline)? {
                    return Ok(None);
                }
            } else {
                client.with_upload(store, &bytes, |method| {
                    client.request(
                        &pack_path(toolchain, key.version()),
                        method,
                        64 * 1024,
                        deadline,
                    )
                })?;
            }
            Ok(Some(bytes.len()))
        })
    }

    fn pack_key(
        &self,
        toolchain: Digest,
        identity: &str,
        save: bool,
    ) -> Result<GhaCacheKey, RemoteError> {
        let run_id = if self.config.gha {
            self.host
                .env_get(b"GITHUB_RUN_ID")
                .map(String::try_from)
                .transpose()
                .map_err(|_| RemoteError::Setting("GITHUB_RUN_ID"))?
        } else {
            None
        };
        let run_id = match run_id.as_deref() {
            Some(id) => id,
            None if save && self.config.gha => return Err(RemoteError::Setting("GITHUB_RUN_ID")),
            None => "lookup",
        };
        GhaCacheKey::new(toolchain, run_id, identity)
    }

    fn check_deadline(&self, deadline: Duration) -> Result<(), RemoteError> {
        if self.host.monotonic() >= deadline {
            return Err(super::BUDGET);
        }
        Ok(())
    }

    pub(super) fn collect_pack(
        &self,
        store: &Store<'_>,
        entries: &[(CacheEntryKind, Digest)],
        deadline: Duration,
    ) -> Result<ProbeBundle, RemoteError> {
        if entries.len() >= LIMITS.members {
            return Err(RESPONSE_LIMIT);
        }
        let mut manifest = CacheManifest::default();
        let mut bundle = ProbeBundle::default();
        let mut budget = EntryBudget::new(&LIMITS);
        let mut packed = 0u64;
        let mut decoded = 0u64;
        let mut sizes = BTreeMap::new();
        for (kind, key) in entries.iter().copied().collect::<BTreeSet<_>>() {
            self.check_deadline(deadline)?;
            if kind.object_path().is_none() {
                return Err(INVALID_PACK);
            }
            let Some(frame) = read_frame(
                store,
                &store.entry_path(kind.domain(), key),
                super::FRAME_BYTES,
            )?
            else {
                continue;
            };
            budget.charge(&frame).map_err(|_| RESPONSE_LIMIT)?;
            let entry = decode_entry::<Value>(kind, key, &frame, None)?;
            if !payload_valid(kind, &entry)
                || (kind == CacheEntryKind::Configure && entry.trace.is_empty())
                || verify_trace(store.host, &entry.trace) != VerifyOutcome::Hit
            {
                continue;
            }
            let pin = ManifestEntry {
                kind,
                key,
                frame_sha256: Digest::hash(&frame),
                blobs: super::sorted_blobs(entry.blobs),
            };
            let mut remaining = super::PROBE_BLOB_BYTES;
            let mut pending = Vec::new();
            for digest in &pin.blobs {
                if let Some(size) = sizes.get(digest) {
                    remaining = remaining.checked_sub(*size).ok_or(RESPONSE_LIMIT)?;
                    continue;
                }
                let Some(blob) = read_frame(store, &store.blob_path(*digest), remaining)? else {
                    break;
                };
                let size = decode_blob(&blob, *digest, &mut remaining)?;
                pending.push((*digest, blob, size));
            }
            if pin
                .blobs
                .iter()
                .filter(|digest| !sizes.contains_key(*digest))
                .count()
                != pending.len()
            {
                continue;
            }
            packed = packed.saturating_add(frame.len() as u64);
            for (digest, blob, size) in pending {
                packed = packed.saturating_add(blob.len() as u64);
                decoded = decoded.saturating_add(size as u64);
                if packed > LIMITS.total_bytes || decoded > LIMITS.decoded_bytes {
                    return Err(RESPONSE_LIMIT);
                }
                sizes.insert(digest, size);
                bundle.blobs.insert(digest, blob);
            }
            if packed > LIMITS.total_bytes || bundle.entries.insert(key, frame).is_some() {
                return Err(INVALID_PACK);
            }
            if let Some(secret) = &self.signing_key {
                manifest
                    .tags
                    .insert(key, entry_tag(secret, key, pin.frame_sha256, &entry.trace));
            }
            manifest.insert(pin)?;
        }
        bundle.manifest = manifest.to_json()?;
        check_sizes(&bundle)?;
        Ok(bundle)
    }

    fn admit_pack(
        &self,
        store: &Store<'_>,
        bundle: &ProbeBundle,
        report: &mut PackRestore,
        deadline: Duration,
    ) -> Result<(), RemoteError> {
        check_sizes(bundle)?;
        let manifest = CacheManifest::from_json(&bundle.manifest)?;
        let keys: BTreeSet<_> = manifest.entries().iter().map(|entry| entry.key).collect();
        let referenced: BTreeSet<_> = manifest
            .entries()
            .iter()
            .flat_map(|entry| entry.blobs.iter().copied())
            .collect();
        if manifest.entries().len() != keys.len()
            || !bundle.entries.keys().eq(keys.iter())
            || !bundle.blobs.keys().eq(referenced.iter())
            || manifest.tags.keys().any(|key| !keys.contains(key))
        {
            return Err(INVALID_PACK);
        }
        let mut budget = EntryBudget::new(&LIMITS);
        for frame in bundle.entries.values() {
            budget.charge(frame).map_err(|_| RESPONSE_LIMIT)?;
        }
        let mut sizes = BTreeMap::new();
        let mut decoded = 0u64;
        for (digest, frame) in &bundle.blobs {
            self.check_deadline(deadline)?;
            let mut remaining = super::PROBE_BLOB_BYTES;
            let size = decode_blob(frame, *digest, &mut remaining)?;
            decoded = decoded.saturating_add(size as u64);
            if decoded > LIMITS.decoded_bytes {
                return Err(RESPONSE_LIMIT);
            }
            sizes.insert(*digest, size);
        }
        let mut ready = Vec::new();
        for pin in manifest.entries() {
            self.check_deadline(deadline)?;
            if pin.kind.object_path().is_none() {
                return Err(INVALID_PACK);
            }
            let frame = bundle.entries.get(&pin.key).ok_or(INVALID_PACK)?;
            let entry = decode_entry::<Value>(pin.kind, pin.key, frame, Some(pin))?;
            let size = pin.blobs.iter().try_fold(0usize, |total, digest| {
                sizes.get(digest).and_then(|size| total.checked_add(*size))
            });
            if !payload_valid(pin.kind, &entry)
                || !size.is_some_and(|size| size <= super::PROBE_BLOB_BYTES)
            {
                return Err(INVALID_PACK);
            }
            if let Some(secret) = &self.signing_key {
                let expected = entry_tag(secret, pin.key, pin.frame_sha256, &entry.trace);
                if !manifest
                    .tags
                    .get(&pin.key)
                    .is_some_and(|tag| tags_equal(tag.as_bytes(), expected.as_bytes()))
                {
                    return Err(INVALID_TAG);
                }
            }
            if (pin.kind != CacheEntryKind::Configure || !entry.trace.is_empty())
                && verify_trace(store.host, &entry.trace) == VerifyOutcome::Hit
            {
                ready.push((pin, frame));
            } else {
                report.skipped += 1;
            }
        }
        // Publish entries only after all members pass the pack checks.
        for (pin, frame) in ready {
            self.check_deadline(deadline)?;
            let locked = store.lock_cache(Duration::ZERO).map_err(|_| LOCAL_STORE)?;
            let path = store.entry_path(pin.kind.domain(), pin.key);
            let live = read_frame(store, &path, super::FRAME_BYTES)?;
            // Check the pin under the publication lock. Keep an existing frame
            // if it differs, even when the remote frame has valid authentication.
            if !match &live {
                Some(live) => live == frame,
                None => self.config.trust != RemoteTrust::Pinned,
            } {
                report.skipped += 1;
                continue;
            }
            for digest in &pin.blobs {
                self.check_deadline(deadline)?;
                let blob = bundle.blobs.get(digest).ok_or(INVALID_PACK)?;
                let size = sizes.get(digest).copied().ok_or(INVALID_PACK)?;
                locked
                    .put_blob(*digest, &store.blob_path(*digest), blob, size)
                    .map_err(|_| LOCAL_STORE)?;
            }
            if live.is_none() {
                locked
                    .publish(&path, frame, false)
                    .map_err(|_| LOCAL_STORE)?;
            }
            report.accepted += 1;
        }
        Ok(())
    }
}

fn check_sizes(bundle: &ProbeBundle) -> Result<(), RemoteError> {
    let frames = bundle.entries.values().chain(bundle.blobs.values());
    let total = frames
        .clone()
        .fold(bundle.manifest.len() as u64, |sum, frame| {
            sum.saturating_add(frame.len() as u64)
        });
    if bundle.manifest.len() as u64 > LIMITS.manifest_bytes
        || bundle
            .entries
            .len()
            .saturating_add(bundle.blobs.len())
            .saturating_add(1)
            > LIMITS.members
        || total > LIMITS.total_bytes
        || frames
            .clone()
            .any(|frame| frame.len() as u64 > LIMITS.member_bytes)
    {
        return Err(RESPONSE_LIMIT);
    }
    Ok(())
}

fn payload_valid(kind: CacheEntryKind, entry: &crate::Entry<Value>) -> bool {
    kind != CacheEntryKind::Probe || probe_payload_valid(entry)
}

pub(super) fn pack_path(toolchain: Digest, version: Digest) -> String {
    format!("packs/v1/{toolchain}/{version}.tar.gz")
}

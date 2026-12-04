// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote cache objects and packs over HTTP, S3, or GitHub Actions Cache v2.

#![forbid(unsafe_code)]

use std::{
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use wefti_base::BString;
use wefti_base::curl::{CurlConfig, CurlOption};
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, RunRequest, WriteMode, path,
};
use wefti_json::FromJson;

use crate::{Digest, Entry, InputStamp, NEXT_TEMP, StagingFile, Store, VerifyOutcome, frame};

mod gha;
mod manifest;
mod pack;
mod trust;

pub use gha::GhaCacheKey;
pub use pack::{PackRestore, RemoteBackend, RemoteDiagnostic, RemoteTransportMode};
pub use trust::{RemoteTrust, entry_tag, hmac_sha256, tags_equal};

pub use manifest::{
    CacheEntryKind, CacheManifest, ManifestEntry, decode_entry, export_blob, export_entry,
};

use manifest::{attach_blobs, sorted_blobs, valid_record};
pub(crate) use manifest::{decode_blob, read_frame};
use trust::signing_key;

const PROBE_BLOB_BYTES: usize = 16 * 1024 * 1024;
const SESSION_BLOB_BYTES: usize = 64 * 1024 * 1024;
const MAX_AUTH_BYTES: usize = 8 * 1024;
const EXPORT_TIMEOUT_SETTING: &str = "WEFTI_CACHE_REMOTE_EXPORT_TIMEOUT";
const FRAME_BYTES: usize = frame::ENTRY_LIMIT;
type FrameResult = Result<Option<Vec<u8>>, RemoteError>;
const RESPONSE_LIMIT: RemoteError =
    RemoteError::Failure("The remote response exceeds the size limit.");
const LOCAL_STORE: RemoteError =
    RemoteError::Failure("Cannot access local cache data. Check WEFTI_CACHE_DIR.");
const TIMEOUT: RemoteError = RemoteError::Failure("The remote request timed out.");
const BUDGET: RemoteError = RemoteError::Failure("The remote cache time limit expired.");

/// Remote write policy. Both modes permit reads.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RemoteAccess {
    /// Fetch entries from the remote cache.
    #[default]
    ReadOnly,
    /// Fetch and publish entries and blobs.
    ReadWrite,
}
/// Authentication settings. Values are read from the host for each request.
#[derive(Clone)]
pub enum RemoteAuth {
    /// Send no credentials.
    Anonymous,
    /// Read a bearer token from WEFTI_CACHE_REMOTE_TOKEN.
    Bearer,
    /// Read a value from WEFTI_CACHE_REMOTE_TOKEN for the named HTTP header.
    Header(String),
    /// Sign requests to an S3 HTTPS endpoint. The value is the AWS region.
    S3(String),
}
/// Address and limits for an optional remote cache.
#[derive(Clone)]
pub struct RemoteCacheConfig {
    endpoint: String,
    gha: bool,
    /// Evidence required to accept a remote entry.
    pub trust: RemoteTrust,
    /// Transfer individual objects or one portable pack.
    pub mode: RemoteTransportMode,
    /// Whether publication is enabled.
    pub access: RemoteAccess,
    /// Source of the optional credentials.
    pub auth: RemoteAuth,
    /// Trusted absolute curl executable. The default uses the system installation.
    pub curl_path: Option<PathBuf>,
    /// Permit publication of the complete probe capture and artifact bytes.
    pub export_captured_output: bool,
    /// Maximum cumulative time spent on remote cache work in one configure.
    pub session_timeout: Duration,
    /// Maximum cumulative time for one export job. The default is 300 seconds.
    pub export_timeout: Duration,
}
impl RemoteCacheConfig {
    /// Use an HTTP or HTTPS origin or base path without URL user info, query, or fragment.
    pub fn new(endpoint: &str) -> Result<Self, RemoteError> {
        let invalid = RemoteError::Setting("WEFTI_CACHE_REMOTE");
        let (scheme, rest) = endpoint.split_once("://").ok_or(invalid)?;
        let host = rest.split('/').next().unwrap_or_default();
        if !matches!(scheme, "http" | "https")
            || endpoint.len() > 4096
            || host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
            || endpoint
                .bytes()
                .any(|b| !b.is_ascii_graphic() || b"?#\\@\"".contains(&b))
        {
            return Err(invalid);
        }
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').into(),
            gha: false,
            trust: RemoteTrust::Pinned,
            mode: RemoteTransportMode::Objects,
            access: RemoteAccess::ReadOnly,
            auth: RemoteAuth::Anonymous,
            curl_path: None,
            export_captured_output: false,
            session_timeout: Duration::from_secs(3),
            export_timeout: Duration::from_secs(300),
        })
    }
    /// Read remote settings. An explicit endpoint takes priority over GitHub Actions detection.
    ///
    /// Both offline switches disable all backends. Use [`Self::detection_notice`] to
    /// report a runner that supplies only the retired GitHub Actions Cache v1 URL.
    pub fn from_host(host: &dyn Host) -> Result<Option<Self>, RemoteError> {
        if offline(host) {
            return Ok(None);
        }
        let env = |key: &[u8]| host.env_get(key);
        let enabled = |key: &[u8]| env(key).is_some_and(|s| s == "1");
        let text = |key: &'static str| {
            env(key.as_bytes())
                .and_then(|value| String::try_from(value).ok())
                .ok_or(RemoteError::Setting(key))
        };
        let explicit = env(b"WEFTI_CACHE_REMOTE").filter(|s| !s.is_empty());
        let gha = explicit.is_none() && gha::enabled(host);
        let (endpoint, setting) = if gha {
            (env(b"ACTIONS_RESULTS_URL"), "ACTIONS_RESULTS_URL")
        } else {
            (explicit, "WEFTI_CACHE_REMOTE")
        };
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        let invalid = RemoteError::Setting(setting);
        let url = std::str::from_utf8(&endpoint).map_err(|_| invalid)?;
        if !url.starts_with("https://") {
            return Err(invalid);
        }
        let mut config = Self::new(url).map_err(|_| invalid)?;
        config.gha = gha;
        if gha {
            gha::validate_results_url(url)?;
            config.session_timeout = gha::RESTORE_TIMEOUT;
            config.export_timeout = gha::SAVE_TIMEOUT;
        }
        if gha::can_save(host) && (gha || enabled(b"WEFTI_CACHE_REMOTE_WRITE")) {
            config.access = RemoteAccess::ReadWrite;
        }
        config.trust = match env(b"WEFTI_CACHE_REMOTE_TRUST")
            .as_ref()
            .map(|value| value.as_slice())
        {
            None if gha => RemoteTrust::Scoped,
            None | Some(b"pinned") => RemoteTrust::Pinned,
            Some(b"scoped") if gha => RemoteTrust::Scoped,
            Some(b"signed") if signing_key(host).is_some() => RemoteTrust::Signed,
            Some(b"signed") => RemoteTrust::Pinned,
            _ => return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_TRUST")),
        };
        config.mode = match env(b"WEFTI_CACHE_REMOTE_MODE")
            .as_ref()
            .map(|value| value.as_slice())
        {
            None if gha => RemoteTransportMode::Pack,
            None | Some(b"objects") if !gha => RemoteTransportMode::Objects,
            Some(b"pack") => RemoteTransportMode::Pack,
            _ => return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_MODE")),
        };
        if env(EXPORT_TIMEOUT_SETTING.as_bytes()).is_some() {
            const INVALID_TIMEOUT: RemoteError = RemoteError::Setting(EXPORT_TIMEOUT_SETTING);
            let seconds = text(EXPORT_TIMEOUT_SETTING)?
                .parse()
                .map_err(|_| INVALID_TIMEOUT)?;
            config.export_timeout = Duration::from_secs(seconds);
            if seconds == 0 {
                return Err(INVALID_TIMEOUT);
            }
        }
        config.export_captured_output = !captured_output_disabled(host)
            && (gha || enabled(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT"));
        config.curl_path = env(b"WEFTI_CACHE_REMOTE_CURL").map(|s| path::to_native(&s));
        if gha {
            return Ok(Some(config));
        }
        config.auth = match env(b"WEFTI_CACHE_REMOTE_AUTH")
            .unwrap_or_default()
            .as_slice()
        {
            b"" | b"anonymous" => RemoteAuth::Anonymous,
            b"bearer" => RemoteAuth::Bearer,
            b"header" => RemoteAuth::Header(text("WEFTI_CACHE_REMOTE_HEADER")?),
            b"s3" => RemoteAuth::S3(text("AWS_REGION")?),
            _ => return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_AUTH")),
        };
        Ok(Some(config))
    }

    /// Return a fixed notice when the runner supplies only the retired Cache v1 URL.
    pub fn detection_notice(host: &dyn Host) -> Option<&'static str> {
        (!offline(host)
            && !gha::disabled(host)
            && !has_env(host, b"WEFTI_CACHE_REMOTE")
            && !has_env(host, b"ACTIONS_RESULTS_URL")
            && has_env(host, b"ACTIONS_CACHE_URL"))
        .then_some("GitHub Actions Cache v1 is retired. Set ACTIONS_RESULTS_URL and ACTIONS_RUNTIME_TOKEN to use Cache v2.")
    }

    /// Return the configured backend, endpoint host, trust level, and transport.
    pub fn diagnostic(&self) -> RemoteDiagnostic {
        let backend = if self.gha {
            RemoteBackend::GitHubActions
        } else if matches!(self.auth, RemoteAuth::S3(_)) {
            RemoteBackend::S3
        } else {
            RemoteBackend::Http
        };
        let authority = self
            .endpoint
            .split_once("://")
            .map(|(_, rest)| rest)
            .and_then(|rest| rest.split('/').next())
            .unwrap_or_default();
        RemoteDiagnostic {
            backend,
            trust: self.trust,
            mode: self.mode,
            endpoint_host: authority.into(),
        }
    }
}

/// Read the local pin and validate its trace before requesting a missing remote blob.
pub fn local_probe_pin<T: FromJson>(
    store: &Store<'_>,
    key: Digest,
) -> Result<Option<(ManifestEntry, Entry<T>)>, RemoteError> {
    let Some((pin, frame)) = export_entry(store, CacheEntryKind::Probe, key)? else {
        return Ok(None);
    };
    let entry = decode_entry(CacheEntryKind::Probe, key, &frame, Some(&pin))?;
    if crate::verify_trace(store.host, &entry.trace) != crate::VerifyOutcome::Hit {
        return Ok(None);
    }
    Ok(Some((pin, entry)))
}
fn has_env(host: &dyn Host, key: &[u8]) -> bool {
    host.env_get(key).is_some_and(|value| !value.is_empty())
}

fn offline(host: &dyn Host) -> bool {
    [b"WEFTI_OFFLINE".as_slice(), b"WEFTI_FETCH_OFFLINE"]
        .iter()
        .any(|key| host.env_get(key).is_some_and(|value| value == "1"))
}

fn captured_output_disabled(host: &dyn Host) -> bool {
    host.env_get(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT")
        .is_some_and(|value| matches!(value.as_slice(), b"0" | b"false" | b"off"))
}

fn resolve(
    host: &dyn Host,
    path: Option<&Path>,
    setting: &'static str,
    check: impl FnOnce(&Path, &wefti_host::Metadata) -> bool,
) -> Result<PathBuf, RemoteError> {
    let invalid = RemoteError::Setting(setting);
    let path = path.filter(|p| p.is_absolute()).ok_or(invalid)?;
    let path = host.canonicalize(path).map_err(|_| invalid)?;
    host.metadata_fresh(&path, Follow::No)
        .ok()
        .filter(|meta| check(&path, meta))
        .map(|_| path)
        .ok_or(invalid)
}
fn valid_header(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !("host content-length transfer-encoding connection expect proxy-authorization proxy-connection trailer upgrade te"
            .split_ascii_whitespace().any(|reserved| name.eq_ignore_ascii_case(reserved)))
}
/// Safe reason for a cache miss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemoteError {
    /// Invalid configuration setting.
    Setting(&'static str),
    /// Safe fixed description of a local or remote failure.
    Failure(&'static str),
    /// The endpoint returned an unexpected HTTP status.
    HttpStatus(u16),
}
impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Setting(name) => write!(f, "Invalid or missing {name}."),
            Self::Failure(reason) => f.write_str(reason),
            Self::HttpStatus(status) => write!(f, "The remote cache returned HTTP {status}."),
        }
    }
}
impl std::error::Error for RemoteError {}
/// Optional remote cache scoped to one configure or export job.
pub struct RemoteStoreClient<'a> {
    host: &'a dyn Host,
    config: RemoteCacheConfig,
    curl: PathBuf,
    signing_key: Option<BString>,
    read_time_left: Duration,
    export_time_left: Duration,
    blob_bytes: usize,
    failures: u32,
    diagnostic: Option<RemoteError>,
}
impl<'a> RemoteStoreClient<'a> {
    /// Create a client with bounded process capture and verify its HTTPS and curl settings.
    pub fn new(host: &'a dyn Host, mut config: RemoteCacheConfig) -> Result<Self, RemoteError> {
        if config.trust == RemoteTrust::Scoped && !config.gha {
            return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_TRUST"));
        }
        let signing_key = (config.trust == RemoteTrust::Signed)
            .then(|| signing_key(host))
            .flatten();
        if config.trust == RemoteTrust::Signed && signing_key.is_none() {
            config.trust = RemoteTrust::Pinned;
        }
        let host_path = config
            .endpoint
            .split_once("://")
            .is_some_and(|(_, rest)| rest.contains('/'));
        let sends_secrets = host_path || !matches!(config.auth, RemoteAuth::Anonymous);
        if (sends_secrets || config.access == RemoteAccess::ReadWrite)
            && !config.endpoint.starts_with("https://")
        {
            return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE (HTTPS required)"));
        }
        if config.export_timeout.is_zero() {
            return Err(RemoteError::Setting(EXPORT_TIMEOUT_SETTING));
        }
        let windows = host.system().sysname == "Windows";
        let default = if windows {
            "C:/Windows/System32/curl.exe"
        } else {
            "/usr/bin/curl"
        };
        let curl = config.curl_path.as_deref().or(Some(Path::new(default)));
        let curl = resolve(host, curl, "WEFTI_CACHE_REMOTE_CURL", |_, m| {
            m.kind == FileKind::File && (windows || m.mode & 0o111 != 0)
        })?;
        if config.session_timeout.is_zero() {
            return Err(RemoteError::Setting("session_timeout"));
        }
        Ok(Self {
            host,
            curl,
            signing_key,
            read_time_left: config.session_timeout,
            export_time_left: config.export_timeout,
            config,
            blob_bytes: SESSION_BLOB_BYTES,
            failures: 0,
            diagnostic: None,
        })
    }
    /// Return whether the client has stopped sending requests for this configure.
    pub fn circuit_is_open(&self) -> bool {
        self.failures >= 2
    }
    /// Return the fallback diagnostic once. Treat failed operations as local probe misses.
    pub fn take_diagnostic(&mut self) -> Option<String> {
        self.diagnostic.take().map(|reason| {
            format!("WEFTI_CACHE_REMOTE disabled. {reason} Configure will use local probes.")
        })
    }
    /// Read a probe. In pinned mode, supply its trusted pin and locally verified trace.
    /// In every mode, check the domain-specific payload and artifacts in `validate`.
    pub fn get_probe<T: FromJson>(
        &mut self,
        store: &Store<'_>,
        key: Digest,
        pin: Option<&ManifestEntry>,
        local_trace: &[InputStamp],
        validate: impl FnOnce(&Entry<T>) -> bool,
    ) -> Result<Option<Entry<T>>, RemoteError> {
        let pinned = self.config.trust == RemoteTrust::Pinned;
        self.fetch_entry(store, CacheEntryKind::Probe, key, pin, |entry| {
            (!pinned || entry.trace == local_trace) && validate(entry)
        })
    }

    /// Read a probe or content-keyed configure entry from the object backend.
    ///
    /// Pinned mode requires an identical local frame. A hit always requires a fresh
    /// local trace check and acceptance by the domain-specific `validate` callback.
    pub fn get_entry<T: FromJson>(
        &mut self,
        store: &Store<'_>,
        kind: CacheEntryKind,
        key: Digest,
        validate: impl FnOnce(&Entry<T>) -> bool,
    ) -> Result<Option<Entry<T>>, RemoteError> {
        if !self.objects_enabled(kind) {
            return Ok(None);
        }
        let pin = if self.config.trust == RemoteTrust::Pinned {
            if !store.readable().map_err(|_| LOCAL_STORE)? {
                return Ok(None);
            }
            export_entry(store, kind, key)?.map(|(pin, _)| pin)
        } else {
            None
        };
        self.fetch_entry(store, kind, key, pin.as_ref(), validate)
    }

    fn objects_enabled(&self, kind: CacheEntryKind) -> bool {
        self.config.mode == RemoteTransportMode::Objects && kind.object_path().is_some()
    }

    fn fetch_entry<T: FromJson>(
        &mut self,
        store: &Store<'_>,
        kind: CacheEntryKind,
        key: Digest,
        pin: Option<&ManifestEntry>,
        validate: impl FnOnce(&Entry<T>) -> bool,
    ) -> Result<Option<Entry<T>>, RemoteError> {
        let Some(prefix) = kind.object_path().filter(|_| self.objects_enabled(kind)) else {
            return Ok(None);
        };
        let pin = pin.filter(|pin| pin.identity() == (kind, key) && valid_record(pin));
        if (self.config.trust == RemoteTrust::Pinned && pin.is_none())
            || !(store.readable().map_err(|_| LOCAL_STORE)? || store.writable())
        {
            return Ok(None);
        }
        self.attempt(false, |client, deadline| {
            let Some(encoded) = client.request(
                &format!("{prefix}/{key}.entry"),
                Method::Get,
                frame::disk_limit(FRAME_BYTES) as usize,
                deadline,
            )?
            else {
                return Ok(None);
            };
            let entry: Entry<T> = decode_entry(kind, key, &encoded, pin)?;
            if kind == CacheEntryKind::Configure && entry.trace.is_empty() {
                return Ok(None);
            }
            let manifest = ManifestEntry {
                kind,
                key,
                frame_sha256: Digest::hash(&encoded),
                blobs: sorted_blobs(entry.blobs.clone()),
            };
            if let Some(secret) = &client.signing_key {
                let Some(bytes) = client.request(
                    &signature_path(prefix, &manifest),
                    Method::Get,
                    32,
                    deadline,
                )?
                else {
                    return Ok(None);
                };
                let expected = entry_tag(secret, key, manifest.frame_sha256, &entry.trace);
                if !<&[u8; 32]>::try_from(bytes.as_slice())
                    .is_ok_and(|tag| tags_equal(tag, expected.as_bytes()))
                {
                    return Err(INVALID_TAG);
                }
            }
            if crate::verify_trace(store.host, &entry.trace) != VerifyOutcome::Hit
                || !validate(&entry)
            {
                return Ok(None);
            }
            let budget = client.blob_bytes.min(PROBE_BLOB_BYTES);
            let mut remaining = budget;
            let ready = attach_blobs(store, &manifest, &encoded, &mut remaining, |digest, cap| {
                client.request(
                    &format!("blobs/sha256/{digest}.blob"),
                    Method::Get,
                    frame::disk_limit(cap) as usize,
                    deadline,
                )
            });
            client.blob_bytes -= budget - remaining;
            Ok(ready?.then_some(entry))
        })
    }

    /// Publish a local probe and its blobs when both remote write settings permit it.
    pub fn put_probe(&mut self, store: &Store<'_>, key: Digest) -> Result<bool, RemoteError> {
        self.put_entry(store, CacheEntryKind::Probe, key)
    }

    /// Publish a local probe or content-keyed configure entry and its blobs.
    ///
    /// The caller selects portable configure results. Both remote write settings
    /// must permit publication. An entry with a stale trace is skipped.
    pub fn put_entry(
        &mut self,
        store: &Store<'_>,
        kind: CacheEntryKind,
        key: Digest,
    ) -> Result<bool, RemoteError> {
        let Some(prefix) = kind.object_path().filter(|_| self.objects_enabled(kind)) else {
            return Ok(false);
        };
        if !self.can_write() || !store.writable() || !store.readable().map_err(|_| LOCAL_STORE)? {
            return Ok(false);
        }
        self.attempt(true, |client, deadline| {
            let Some((pin, encoded)) = export_entry(store, kind, key).map_err(|_| LOCAL_STORE)?
            else {
                return Ok(None);
            };
            let entry = decode_entry::<wefti_json::Value>(kind, key, &encoded, Some(&pin))?;
            if crate::verify_trace(store.host, &entry.trace) != VerifyOutcome::Hit {
                return Ok(None);
            }
            let mut remaining = PROBE_BLOB_BYTES;
            for &digest in &pin.blobs {
                let Some(blob) = read_frame(store, &store.blob_path(digest), remaining)? else {
                    return Ok(None);
                };
                decode_blob(&blob, digest, &mut remaining).map_err(|_| LOCAL_STORE)?;
                client.upload_object(
                    store,
                    &format!("blobs/sha256/{digest}.blob"),
                    &blob,
                    deadline,
                )?;
            }
            if let Some(secret) = &client.signing_key {
                let tag = entry_tag(secret, key, pin.frame_sha256, &entry.trace);
                client.upload_object(
                    store,
                    &signature_path(prefix, &pin),
                    tag.as_bytes(),
                    deadline,
                )?;
            }
            client.upload_object(store, &format!("{prefix}/{key}.entry"), &encoded, deadline)?;
            Ok(Some(()))
        })
        .map(|result| result.is_some())
    }

    fn can_write(&self) -> bool {
        self.config.export_captured_output
            && self.config.access == RemoteAccess::ReadWrite
            && gha::can_save(self.host)
            && !captured_output_disabled(self.host)
    }

    fn attempt<T>(
        &mut self,
        export: bool,
        operation: impl FnOnce(&mut Self, Duration) -> Result<Option<T>, RemoteError>,
    ) -> Result<Option<T>, RemoteError> {
        if self.circuit_is_open() || self.disabled() {
            return Ok(None);
        }
        let start = self.host.monotonic();
        let budget = if export {
            self.export_time_left
        } else {
            self.read_time_left
        };
        let mut result = operation(self, start.saturating_add(budget));
        let remaining = budget.saturating_sub(self.host.monotonic().saturating_sub(start));
        if export {
            self.export_time_left = remaining;
        } else {
            self.read_time_left = remaining;
        }
        // A local error uses time and leaves the remote failure count unchanged.
        if matches!(result, Err(LOCAL_STORE)) {
            return result;
        }
        if remaining.is_zero() {
            result = Err(BUDGET);
        }
        match &result {
            Ok(Some(_)) => self.failures = 0,
            Ok(None) => {}
            Err(RemoteError::Setting(_) | RemoteError::HttpStatus(401 | 403) | BUDGET) => {
                self.failures = 2
            }
            Err(_) => self.failures += 1,
        }
        if self.failures >= 2 {
            self.diagnostic = result.as_ref().err().copied();
        }
        result
    }
    fn disabled(&self) -> bool {
        offline(self.host) || (self.config.gha && gha::disabled(self.host))
    }

    fn upload_object(
        &self,
        store: &Store<'_>,
        suffix: &str,
        bytes: &[u8],
        deadline: Duration,
    ) -> Result<(), RemoteError> {
        let timeout = Duration::from_secs(1 + bytes.len().div_ceil(128 * 1024) as u64);
        self.with_upload(store, bytes, |method| {
            self.request(
                suffix,
                method,
                FRAME_BYTES,
                deadline.min(self.host.monotonic() + timeout),
            )
            .map(|_| ())
        })
    }

    fn with_upload<T>(
        &self,
        store: &Store<'_>,
        bytes: &[u8],
        send: impl FnOnce(Method<'_>) -> Result<T, RemoteError>,
    ) -> Result<T, RemoteError> {
        store.ensure_root().map_err(|_| LOCAL_STORE)?;
        let scratch = store.config.root.join("tmp");
        store.ensure_dir(&scratch).map_err(|_| LOCAL_STORE)?;
        let path = temporary_path(self.host, &scratch);
        let _cleanup = stage(self.host, &path, bytes).map_err(|_| LOCAL_STORE)?;
        send(Method::Put(&path))
    }

    fn request(
        &self,
        suffix: &str,
        method: Method<'_>,
        limit: usize,
        deadline: Duration,
    ) -> FrameResult {
        let config = &self.config;
        let mut args = Vec::new();
        let input = credentials(self.host, &config.auth, &mut args)?;
        let url = format!("{}/{suffix}", config.endpoint);
        let timeout =
            if matches!(method, Method::Get) && config.mode == RemoteTransportMode::Objects {
                deadline.min(self.host.monotonic() + Duration::from_secs(1))
            } else {
                deadline
            };
        self.transfer(&url, method, limit, timeout, input, args)
    }

    fn transfer(
        &self,
        url: &str,
        method: Method<'_>,
        limit: usize,
        deadline: Duration,
        mut input: CurlConfig,
        options: Vec<BString>,
    ) -> FrameResult {
        let time = deadline.saturating_sub(self.host.monotonic());
        if time.is_zero() {
            return Err(BUDGET);
        }
        let connect_timeout =
            if self.config.mode == RemoteTransportMode::Pack || matches!(method, Method::Put(_)) {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(300)
            };
        let mut args = curl_flags(time, connect_timeout, url.starts_with("https://"));
        if matches!(method, Method::Head) {
            // A HEAD response can declare a large object size and carry no body.
            args.push("--head".into());
        } else {
            args.extend(["--max-filesize".into(), limit.to_string().into()]);
        }
        match method {
            Method::Get | Method::Head => {}
            Method::Put(path) => args.extend(["--upload-file".into(), path::from_native(path)]),
            Method::Post(body) => args.extend(["--data-binary".into(), BString::from(body)]),
        }
        args.extend(options);
        input
            .push(CurlOption::Url, &[url.as_bytes()])
            .map_err(|_| RemoteError::Failure("The cache URL is invalid."))?;
        args.extend(["--config".into(), "-".into()]);
        let stdin = Input::Bytes(input.into_bytes());
        let env = "SystemRoot HTTPS_PROXY https_proxy HTTP_PROXY http_proxy NO_PROXY no_proxy SSL_CERT_FILE CURL_CA_BUNDLE"
            .split_ascii_whitespace()
            .filter_map(|key| self.host.env_get(key.as_bytes()).map(|value| (key.into(), value)))
            .collect();
        let time = time.min(deadline.saturating_sub(self.host.monotonic()));
        if time.is_zero() {
            return Err(BUDGET);
        }
        let program = path::from_native(&self.curl);
        let cwd = self
            .curl
            .parent()
            .ok_or(RemoteError::Setting("WEFTI_CACHE_REMOTE_CURL"))?;
        let request = RunRequest {
            pipeline: vec![CommandSpec { program, args }],
            cwd: cwd.to_owned(),
            env,
            stdin,
            stdout: Output::Capture,
            stderr: Output::Null,
            timeout: Some(time),
            tee: false,
            default_error_mode: false,
        };
        let result = self
            .host
            .run_bounded(&request, limit + 3)
            .map_err(|error| match error.kind {
                ErrorKind::TimedOut => TIMEOUT,
                ErrorKind::FileTooLarge => RESPONSE_LIMIT,
                _ => RemoteError::Failure("The host could not run curl or capture its response."),
            })?;
        match result.results.as_slice() {
            [ProcessResult::Exited(0)] => response(result.stdout, limit, method),
            [ProcessResult::TimedOut | ProcessResult::Exited(28)] => Err(TIMEOUT),
            [ProcessResult::Exited(63)] => Err(RESPONSE_LIMIT),
            [ProcessResult::SpawnFailed(_)] => Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_CURL")),
            result => Err(RemoteError::Failure(match result {
                [ProcessResult::Exited(35 | 51 | 58..=60 | 77 | 83 | 90 | 91)] => {
                    "Curl TLS verification failed."
                }
                [ProcessResult::Exited(5)] => {
                    "Curl could not resolve the proxy. Check HTTPS_PROXY and HTTP_PROXY."
                }
                [ProcessResult::Exited(6)] => "Curl could not resolve the cache host.",
                [ProcessResult::Exited(7)] => {
                    "Curl could not connect. Check the cache endpoint and HTTPS_PROXY, HTTP_PROXY, and NO_PROXY."
                }
                _ => "Curl could not complete the transfer.",
            })),
        }
    }
}
#[derive(Clone, Copy)]
enum Method<'a> {
    Get,
    Head,
    Put(&'a Path),
    Post(&'a [u8]),
}

const INVALID_TAG: RemoteError = RemoteError::Failure("Remote entry authentication failed.");

fn signature_path(prefix: &str, entry: &ManifestEntry) -> String {
    format!("{prefix}/{}-{}.hmac", entry.key, entry.frame_sha256)
}

fn response(mut bytes: Vec<u8>, limit: usize, method: Method<'_>) -> FrameResult {
    let error = RemoteError::Failure("Curl returned no valid HTTP status.");
    let tail = bytes.len().checked_sub(3).ok_or(error)?;
    let status = bytes
        .get(tail..)
        .filter(|b| b.iter().all(u8::is_ascii_digit))
        .and_then(|code| std::str::from_utf8(code).ok()?.parse::<u16>().ok())
        .ok_or(error)?;
    if tail > limit {
        return Err(RESPONSE_LIMIT);
    }
    bytes.truncate(tail);
    match (method, status) {
        (Method::Get, 200) | (Method::Head | Method::Put(_) | Method::Post(_), 200..=299) => {
            Ok(Some(bytes))
        }
        (Method::Get | Method::Head, 404) => Ok(None),
        (_, 100..=599) => Err(RemoteError::HttpStatus(status)),
        _ => Err(error),
    }
}
fn curl_flags(time: Duration, connect_timeout: Duration, https: bool) -> Vec<BString> {
    let duration = |time: Duration| format!("{:.6}", time.as_secs_f64().max(0.001));
    let protocol = if https { "=https" } else { "=http,https" };
    let flags = "--disable --globoff --silent --write-out %{http_code} --proto";
    let mut args: Vec<_> = flags.split_ascii_whitespace().map(BString::from).collect();
    args.push(protocol.into());
    for (flag, value) in [
        ("--connect-timeout", duration(time.min(connect_timeout))),
        ("--max-time", duration(time)),
    ] {
        args.extend([BString::from(flag), value.into()]);
    }
    args
}
fn stage<'a>(
    host: &'a dyn Host,
    path: &'a Path,
    bytes: &[u8],
) -> wefti_host::HostResult<StagingFile<'a>> {
    if let Err(error) = host.write(path, bytes, WriteMode::CreateNew) {
        if error.kind != ErrorKind::AlreadyExists {
            let _ = host.remove_file(path);
        }
        return Err(error);
    }
    Ok(StagingFile {
        host,
        path,
        armed: true,
    })
}
fn temporary_path(host: &dyn Host, dir: &Path) -> PathBuf {
    let now = host.now();
    let pid = host.system().pid;
    let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("remote-{pid}-{}-{}-{serial}", now.secs, now.nanos))
}
fn secret(host: &dyn Host, key: &'static str) -> Result<BString, RemoteError> {
    match host.env_get(key.as_bytes()) {
        Some(value)
            if !value.is_empty()
                && value.len() <= MAX_AUTH_BYTES
                && value.iter().all(|b| b.is_ascii_graphic() || *b == b' ') =>
        {
            Ok(value)
        }
        _ => Err(RemoteError::Setting(key)),
    }
}

/// Build the curl config for the credentials of `auth`. A header value with CR or LF is
/// refused.
fn credentials(
    host: &dyn Host,
    auth: &RemoteAuth,
    args: &mut Vec<BString>,
) -> Result<CurlConfig, RemoteError> {
    let mut config = CurlConfig::default();
    match auth {
        RemoteAuth::Anonymous => {}
        RemoteAuth::Bearer | RemoteAuth::Header(_) => {
            let token = secret(host, "WEFTI_CACHE_REMOTE_TOKEN")?;
            let name = match auth {
                RemoteAuth::Header(name) if valid_header(name) => name.as_bytes(),
                RemoteAuth::Header(_) => {
                    return Err(RemoteError::Setting("WEFTI_CACHE_REMOTE_HEADER"));
                }
                _ => b"Authorization",
            };
            let scheme = if matches!(auth, RemoteAuth::Bearer) {
                b"Bearer ".as_slice()
            } else {
                b""
            };
            config
                .push_header(&[name, b": ", scheme, &token].concat())
                .map_err(|_| RemoteError::Setting("WEFTI_CACHE_REMOTE_TOKEN"))?;
        }
        RemoteAuth::S3(region) => {
            if region.is_empty()
                || region.len() > 64
                || !region
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err(RemoteError::Setting("AWS_REGION"));
            }
            let access = secret(host, "AWS_ACCESS_KEY_ID")?;
            let password = secret(host, "AWS_SECRET_ACCESS_KEY")?;
            if access.contains(&b':') {
                return Err(RemoteError::Setting("AWS_ACCESS_KEY_ID"));
            }
            config
                .push(CurlOption::User, &[&access, b":", &password])
                .map_err(|_| RemoteError::Setting("AWS_SECRET_ACCESS_KEY"))?;
            if host
                .env_get(b"AWS_SESSION_TOKEN")
                .is_some_and(|value| !value.is_empty())
            {
                let token = secret(host, "AWS_SESSION_TOKEN")?;
                config
                    .push_header(&[b"x-amz-security-token: ".as_slice(), &token].concat())
                    .map_err(|_| RemoteError::Setting("AWS_SESSION_TOKEN"))?;
            }
            args.extend(["--aws-sigv4".into(), format!("aws:amz:{region}:s3").into()]);
        }
    }
    Ok(config)
}
/// Curl runs that a test host recorded.
#[cfg(test)]
type Recorded = std::sync::Arc<std::sync::Mutex<Vec<RunRequest>>>;

/// A host with a curl executable whose runs are recorded.
#[cfg(test)]
fn recording_client(
    token: &[u8],
) -> Result<(wefti_host::PureHost, Recorded), Box<dyn std::error::Error>> {
    let root = Path::new(if cfg!(windows) { "C:/" } else { "/" });
    let curl = root.join("bin/curl");
    let host = wefti_host::PureHost::new(root.to_owned(), root.join("bin/wefti"));
    host.seed_file(&curl, b"")?;
    host.set_permissions(&curl, 0o700)?;
    host.env_set(b"WEFTI_CACHE_REMOTE_TOKEN", Some(token));
    let requests = Recorded::default();
    let recorded = std::sync::Arc::clone(&requests);
    host.set_command_handler(move |_, request, _| {
        recorded
            .lock()
            .map_err(|_| wefti_host::HostError::unsupported("The recorder is poisoned."))?
            .push(request.clone());
        Ok(wefti_host::RunOutput {
            results: vec![ProcessResult::Exited(0)],
            stdout: b"404".to_vec(),
            ..wefti_host::RunOutput::default()
        })
    })?;
    Ok((host, requests))
}

#[test]
fn remote_requests_send_the_url_and_credentials_on_standard_input()
-> Result<(), Box<dyn std::error::Error>> {
    for (auth, header) in [
        (RemoteAuth::Bearer, "Authorization: Bearer s3cret"),
        (
            RemoteAuth::Header("X-Cache-Key".into()),
            "X-Cache-Key: s3cret",
        ),
    ] {
        let (host, requests) = recording_client(b"s3cret")?;
        let mut config = RemoteCacheConfig::new("https://cache.invalid/base")?;
        config.auth = auth;
        config.curl_path =
            Some(Path::new(if cfg!(windows) { "C:/" } else { "/" }).join("bin/curl"));
        let client = RemoteStoreClient::new(&host, config)?;
        let deadline = host.monotonic() + Duration::from_secs(1);
        let _ = client.request("probe/v1/key.entry", Method::Get, 1024, deadline);
        let requests = requests
            .lock()
            .map_err(|_| "Request recorder is unavailable.")?;
        let [request] = requests.as_slice() else {
            return Err("Expected one curl run.".into());
        };
        let [command] = request.pipeline.as_slice() else {
            return Err("Expected one command.".into());
        };
        assert_eq!(
            command.args.first().map(AsRef::as_ref),
            Some(b"--disable".as_slice())
        );
        assert!(
            command
                .args
                .windows(2)
                .any(|pair| pair == ["--config", "-"])
        );
        for arg in &command.args {
            let text = String::from_utf8_lossy(arg);
            assert!(
                !text.contains("s3cret") && !text.contains("cache.invalid"),
                "{text}"
            );
        }
        let Input::Bytes(stdin) = &request.stdin else {
            return Err("Expected the config on standard input.".into());
        };
        let stdin = String::from_utf8_lossy(stdin);
        assert!(
            stdin.contains(&format!("header = \"{header}\"\n")),
            "{stdin}"
        );
        assert!(
            stdin.contains("url = \"https://cache.invalid/base/probe/v1/key.entry\"\n"),
            "{stdin}"
        );
    }
    Ok(())
}

#[test]
fn remote_credentials_refuse_header_line_breaks() {
    let host = wefti_host::PureHost::default();
    for token in [b"a\r\nX-Injected: 1".as_slice(), b"a\nb"] {
        host.env_set(b"WEFTI_CACHE_REMOTE_TOKEN", Some(token));
        assert_eq!(
            credentials(&host, &RemoteAuth::Bearer, &mut Vec::new()).err(),
            Some(RemoteError::Setting("WEFTI_CACHE_REMOTE_TOKEN"))
        );
    }
    let mut config = CurlConfig::default();
    assert!(config.push_header(b"Name: a\r\nb").is_err());
    assert!(config.as_bytes().is_empty());
}

#[test]
fn local_errors_charge_the_active_budget() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(if cfg!(windows) { "C:/" } else { "/" });
    let curl = root.join("bin/curl");
    let host = wefti_host::PureHost::new(root.to_owned(), root.join("bin/wefti"));
    host.seed_file(&curl, b"")?;
    host.set_permissions(&curl, 0o700)?;
    let mut config = RemoteCacheConfig::new("https://cache.invalid")?;
    config.curl_path = Some(curl);
    config.session_timeout = Duration::from_secs(2);
    config.export_timeout = Duration::from_secs(3);
    let mut client = RemoteStoreClient::new(&host, config)?;
    assert_eq!(
        client.attempt::<()>(false, |_, _| Err(TIMEOUT)),
        Err(TIMEOUT)
    );
    let fail_locally = |client: &mut RemoteStoreClient<'_>, _| {
        client.host.sleep(Duration::from_secs(2));
        Err(LOCAL_STORE)
    };

    assert_eq!(client.attempt::<()>(true, fail_locally), Err(LOCAL_STORE));
    assert_eq!(client.export_time_left, Duration::from_secs(1));
    assert_eq!(client.read_time_left, Duration::from_secs(2));
    assert_eq!(client.attempt::<()>(false, fail_locally), Err(LOCAL_STORE));
    assert_eq!(client.read_time_left, Duration::ZERO);
    assert_eq!(client.export_time_left, Duration::from_secs(1));
    assert_eq!(client.failures, 1);
    assert!(client.take_diagnostic().is_none());
    Ok(())
}

#[cfg(test)]
mod tests;

// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{net::Ipv6Addr, time::Duration};

use wefti_base::curl::CurlConfig;
use wefti_host::Host;
use wefti_json::{ToJson, Value, object, parse, req, write_compact};

use super::{FrameResult, Method, RemoteError, RemoteStoreClient, has_env, secret};
use crate::{Digest, STORE_READ_OPTIONS, Store};

pub(super) const RESTORE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const SAVE_TIMEOUT: Duration = Duration::from_secs(30);
const JSON_BYTES: usize = 64 * 1024;
const SERVICE_PATH: &str = "twirp/github.actions.results.api.v1.CacheService";
const INVALID_RESPONSE: RemoteError =
    RemoteError::Failure("Invalid GitHub Actions Cache v2 response.");
const TOKEN: &str = "ACTIONS_RUNTIME_TOKEN";

pub(super) fn disabled(host: &dyn Host) -> bool {
    host.env_get(b"WEFTI_CACHE_GHA")
        .is_some_and(|value| value == "off")
}

pub(super) fn enabled(host: &dyn Host) -> bool {
    !disabled(host) && has_env(host, b"ACTIONS_RESULTS_URL") && has_env(host, TOKEN.as_bytes())
}

pub(super) fn can_save(host: &dyn Host) -> bool {
    let event = host.env_get(b"GITHUB_EVENT_NAME");
    let write = host.env_get(b"WEFTI_CACHE_REMOTE_WRITE");
    match event.as_ref().map(|event| event.as_slice()) {
        Some(b"pull_request_target" | b"workflow_run") => false,
        Some(b"pull_request") => write.is_some_and(|write| write == "1"),
        _ => !write.is_some_and(|write| write == "0"),
    }
}

pub(super) fn validate_results_url(url: &str) -> Result<(), RemoteError> {
    validate_https(url).ok_or(RemoteError::Setting("ACTIONS_RESULTS_URL"))
}

// Restrict the authority to DNS names, IPv4, or bracketed IPv6, with an optional port.
fn validate_https(url: &str) -> Option<()> {
    let rest = url.strip_prefix("https://")?;
    if url.len() > 8192
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/?[]!$&'()*+,;=%".contains(&b))
    {
        return None;
    }
    let authority = rest.split(['/', '?']).next()?;
    let port = if let Some(ip) = authority.strip_prefix('[') {
        let (ip, port) = ip.split_once(']')?;
        ip.parse::<Ipv6Addr>().ok()?;
        if port.is_empty() {
            None
        } else {
            Some(port.strip_prefix(':')?)
        }
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.len() > 253
            || !host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        port
    };
    if let Some(port) = port
        && (!port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().ok()? == 0)
    {
        return None;
    }
    let mut bytes = rest.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' && !(bytes.next()?.is_ascii_hexdigit() && bytes.next()?.is_ascii_hexdigit())
        {
            return None;
        }
    }
    Some(())
}

/// Key, restore prefix, and version for a GitHub Actions cache pack.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GhaCacheKey {
    /// Immutable key for this run.
    key: String,
    /// Prefix used to restore a pack from an earlier run with the same toolchain.
    restore_prefix: String,
    /// Digest of the Wefti build identity and portable pack schema.
    version: Digest,
}

impl GhaCacheKey {
    /// Return the immutable key for this run.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Return the prefix used to restore an earlier pack.
    pub fn restore_prefix(&self) -> &str {
        &self.restore_prefix
    }

    /// Return the digest of the build identity and pack schema.
    pub const fn version(&self) -> Digest {
        self.version
    }

    /// Derive the values from a toolchain fingerprint, run ID, and Wefti build identity.
    pub fn new(toolchain: Digest, run_id: &str, build_identity: &str) -> Result<Self, RemoteError> {
        if run_id.is_empty()
            || run_id.len() > 128
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(RemoteError::Setting("GITHUB_RUN_ID"));
        }
        let restore_prefix = format!("wefti-probe-v1-{toolchain}-");
        let key = format!("{restore_prefix}{run_id}");
        let version = Digest::hash(format!("wefti-portable-pack-v1\0{build_identity}").as_bytes());
        Ok(Self {
            key,
            restore_prefix,
            version,
        })
    }
}

impl RemoteStoreClient<'_> {
    fn gha_rpc(&self, method: &str, body: Value, deadline: Duration) -> Result<Value, RemoteError> {
        let url = format!("{}/{SERVICE_PATH}/{method}", self.config.endpoint);
        let token = secret(self.host, TOKEN)?;
        let mut config = CurlConfig::default();
        config
            .push_header(b"Content-Type: application/json")
            .map_err(|_| INVALID_RESPONSE)?;
        config
            .push_header(&[b"Authorization: Bearer ".as_slice(), &token].concat())
            .map_err(|_| RemoteError::Setting(TOKEN))?;
        let body = write_compact(&body);
        let bytes = self
            .transfer(
                &url,
                Method::Post(body.as_slice()),
                JSON_BYTES,
                deadline,
                config,
                Vec::new(),
            )?
            .ok_or(INVALID_RESPONSE)?;
        parse(&bytes, &STORE_READ_OPTIONS).map_err(|_| INVALID_RESPONSE)
    }

    pub(super) fn gha_download_url(
        &self,
        key: &GhaCacheKey,
        deadline: Duration,
    ) -> Result<Option<String>, RemoteError> {
        let response = self.gha_rpc(
            "GetCacheEntryDownloadURL",
            Value::object_from([
                ("key", key.key.to_json()),
                ("restore_keys", [key.restore_prefix.clone()].to_json()),
                ("version", key.version.to_json()),
            ]),
            deadline,
        )?;
        let obj = object(&response).map_err(|_| INVALID_RESPONSE)?;
        if !req::<bool>(obj, "ok").map_err(|_| INVALID_RESPONSE)? {
            return Ok(None);
        }
        let matched: String = req(obj, "matched_key").map_err(|_| INVALID_RESPONSE)?;
        if !matched
            .strip_prefix(&key.restore_prefix)
            .is_some_and(|suffix| !suffix.is_empty() && matched.len() <= 512)
        {
            return Err(INVALID_RESPONSE);
        }
        let url: String = req(obj, "signed_download_url").map_err(|_| INVALID_RESPONSE)?;
        validate_https(&url).ok_or(INVALID_RESPONSE)?;
        Ok(Some(url))
    }

    pub(super) fn gha_pull(
        &self,
        key: &GhaCacheKey,
        limit: usize,
        deadline: Duration,
    ) -> FrameResult {
        let Some(url) = self.gha_download_url(key, deadline)? else {
            return Ok(None);
        };
        self.transfer(
            &url,
            Method::Get,
            limit,
            deadline,
            CurlConfig::default(),
            Vec::new(),
        )
    }

    pub(super) fn gha_push(
        &self,
        store: &Store<'_>,
        key: &GhaCacheKey,
        bytes: &[u8],
        deadline: Duration,
    ) -> Result<bool, RemoteError> {
        let response = self.gha_rpc(
            "CreateCacheEntry",
            Value::object_from([
                ("key", key.key.to_json()),
                ("version", key.version.to_json()),
            ]),
            deadline,
        )?;
        let obj = object(&response).map_err(|_| INVALID_RESPONSE)?;
        if !req::<bool>(obj, "ok").map_err(|_| INVALID_RESPONSE)? {
            return Ok(false);
        }
        let url: String = req(obj, "signed_upload_url").map_err(|_| INVALID_RESPONSE)?;
        validate_https(&url).ok_or(INVALID_RESPONSE)?;
        let mut config = CurlConfig::default();
        config
            .push_header(b"x-ms-blob-type: BlockBlob")
            .map_err(|_| INVALID_RESPONSE)?;
        config
            .push_header(b"x-ms-version: 2021-12-02")
            .map_err(|_| INVALID_RESPONSE)?;
        self.with_upload(store, bytes, |method| {
            self.transfer(&url, method, JSON_BYTES, deadline, config, Vec::new())
        })?;

        let response = self.gha_rpc(
            "FinalizeCacheEntryUpload",
            Value::object_from([
                ("key", key.key.to_json()),
                ("version", key.version.to_json()),
                ("size_bytes", bytes.len().to_string().to_json()),
            ]),
            deadline,
        )?;
        let obj = object(&response).map_err(|_| INVALID_RESPONSE)?;
        if !req::<bool>(obj, "ok").map_err(|_| INVALID_RESPONSE)? {
            return Err(RemoteError::Failure(
                "GitHub Actions Cache could not finalize the upload.",
            ));
        }
        let entry_id: String = req(obj, "entry_id").map_err(|_| INVALID_RESPONSE)?;
        if !entry_id.parse::<u64>().is_ok_and(|id| id > 0) {
            return Err(INVALID_RESPONSE);
        }
        Ok(true)
    }
}

#[test]
fn signed_blob_url_requires_https_and_valid_authority() {
    assert!(
        validate_https("https://cache.blob.core.windows.net/container/cache?sig=abc%2Fdef")
            .is_some()
    );
    assert!(validate_https("https://[::1]:443/cache").is_some());
    for url in [
        "http://cache.example/path",
        "https://cache.example:0/",
        "https://cache.example@other.example/",
        "https://cache.example\\/other.example",
        "https://cache.example/#fragment",
        "https://cache.example/z%1",
        "https://cache.example/z\n",
        "https:///blob",
        "https://%63ache.example/",
    ] {
        assert!(validate_https(url).is_none(), "{url}");
    }
}

#[test]
fn save_rejects_an_insecure_upload_url_before_sending_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let (host, requests) = super::recording_client(b"")?;
    host.env_set(b"ACTIONS_RESULTS_URL", Some(b"https://results.example/"));
    host.env_set(TOKEN.as_bytes(), Some(b"token"));
    let mut config = super::RemoteCacheConfig::from_host(&host)?.ok_or("Expected Cache v2.")?;
    config.curl_path = Some(host.initial_cwd().join("bin/curl"));
    let recorder = std::sync::Arc::clone(&requests);
    host.set_command_handler(move |_, request, _| {
        recorder
            .lock()
            .map_err(|_| wefti_host::HostError::unsupported("Request recorder is unavailable."))?
            .push(request.clone());
        Ok(wefti_host::RunOutput {
            results: vec![wefti_host::ProcessResult::Exited(0)],
            stdout: br#"{"ok":true,"signed_upload_url":"http://azure.example/write"}200"#.to_vec(),
            ..wefti_host::RunOutput::default()
        })
    })?;
    let client = RemoteStoreClient::new(&host, config)?;
    let store = Store::new(
        &host,
        crate::StoreConfig::new(host.initial_cwd().join("cache")),
    )?;
    let key = GhaCacheKey::new(Digest::hash(b"toolchain"), "42", "identity")?;
    assert_eq!(
        client.gha_push(&store, &key, b"fixture", host.monotonic() + SAVE_TIMEOUT),
        Err(INVALID_RESPONSE)
    );
    let requests = requests
        .lock()
        .map_err(|_| "Request recorder is unavailable.")?;
    assert_eq!(requests.len(), 1);
    Ok(())
}

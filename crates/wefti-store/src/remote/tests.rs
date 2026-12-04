// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use wefti_host::{HostError, PureHost, RunOutput};
use wefti_json::{ToJson, Value, object, parse, req};

use super::*;
use crate::{ArchiveLimits, Domain, ProbeBundle, STORE_READ_OPTIONS, StoreConfig, StoreMode};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const BUILD: &str = "test-build";
const RUNTIME_TOKEN: &[u8] = b"runner-private-token";
const PACK_BYTES: &[u8] = b"fixture archive bytes";

fn configure_gha(host: &PureHost) {
    host.env_set(
        b"ACTIONS_RESULTS_URL",
        Some(b"https://results.example/base/"),
    );
    host.env_set(b"ACTIONS_RUNTIME_TOKEN", Some(RUNTIME_TOKEN));
    host.env_set(b"GITHUB_RUN_ID", Some(b"42"));
}

fn recorded_host() -> Result<(PureHost, Recorded), Box<dyn std::error::Error>> {
    let (host, requests) = recording_client(b"test-cache-token")?;
    let curl = path::from_native(&host.initial_cwd().join("bin/curl"));
    host.env_set(b"WEFTI_CACHE_REMOTE_CURL", Some(curl.as_slice()));
    Ok((host, requests))
}

fn client(host: &PureHost) -> Result<RemoteStoreClient<'_>, Box<dyn std::error::Error>> {
    let config = RemoteCacheConfig::from_host(host)?.ok_or("Expected a remote configuration.")?;
    Ok(RemoteStoreClient::new(host, config)?)
}

fn store<'a>(host: &'a PureHost, directory: &str) -> Result<Store<'a>, HostError> {
    Store::new(host, StoreConfig::new(host.initial_cwd().join(directory)))
}

fn reply(body: &[u8], code: &[u8]) -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Exited(0)],
        stdout: [body, code].concat(),
        ..RunOutput::default()
    }
}

fn replies(
    host: &PureHost,
    requests: &Recorded,
    output: impl IntoIterator<Item = RunOutput>,
) -> Result<(), HostError> {
    let recorded = Arc::clone(requests);
    let queue = Mutex::new(output.into_iter().collect::<VecDeque<_>>());
    host.set_command_handler(move |host, request, _| {
        if let Some(args) = request.pipeline.first().map(|cmd| &cmd.args) {
            for pair in args.windows(2) {
                if let [flag, path] = pair
                    && *flag == "--upload-file"
                    && request_input(request).contains("url = \"https://azure.example")
                    && host.read(
                        &wefti_host::path::to_native(path),
                        wefti_host::ReadRange::All { limit: 1024 },
                    )? != PACK_BYTES
                {
                    return Err(HostError::unsupported("Unexpected staged upload data."));
                }
            }
        }
        recorded
            .lock()
            .map_err(|_| HostError::unsupported("Request recorder is unavailable."))?
            .push(request.clone());
        queue
            .lock()
            .map_err(|_| HostError::unsupported("Response queue is unavailable."))?
            .pop_front()
            .ok_or_else(|| HostError::unsupported("Unexpected curl request."))
    })
}

fn request_input(request: &RunRequest) -> String {
    match &request.stdin {
        Input::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    }
}

fn rpc_body(request: &RunRequest) -> Result<Value, Box<dyn std::error::Error>> {
    let args = &request
        .pipeline
        .first()
        .ok_or("Expected a curl command.")?
        .args;
    let body = args
        .windows(2)
        .find_map(|pair| match pair {
            [flag, body] if *flag == "--data-binary" => Some(body),
            _ => None,
        })
        .ok_or("Expected a Twirp request body.")?;
    Ok(parse(body, &STORE_READ_OPTIONS)?)
}

fn probe_payload(blob: Digest) -> Value {
    let artifact = Value::object_from([
        ("blob", blob.to_json()),
        ("relative_path", "program".to_json()),
        ("mode", 0o755i32.to_json()),
    ]);
    let outcome = Value::object_from([
        ("max_start_depth", 0i32.to_json()),
        ("compiled", true.to_json()),
        ("exit_code", 0i32.to_json()),
        ("output", "probe".to_json()),
        ("artifact", artifact),
        ("diagnostics", Value::Array(Vec::new())),
    ]);
    Value::object_from([("outcome", outcome), ("checks", Value::Array(Vec::new()))])
}

fn configure_entry(payload: &str) -> Entry<String> {
    Entry {
        trace: vec![InputStamp::EnvVar {
            name: b"CC".to_vec(),
            digest: Some(Digest::hash(b"cc")),
        }],
        blobs: Vec::new(),
        payload: payload.into(),
    }
}

#[test]
fn signed_objects_accept_a_cold_entry_but_reject_a_tampered_frame_and_stale_trace() -> TestResult {
    let (host, requests) = recorded_host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
    host.env_set(b"WEFTI_CACHE_REMOTE_KEY", Some(b"shared-key"));
    host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
    host.env_set(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", Some(b"1"));
    host.env_set(b"CC", Some(b"cc"));
    let key = Domain::ConfigureV1.key(b"compiler ID");
    let source = store(&host, "source")?;
    let cold = store(&host, "cold")?;
    let entry = configure_entry("compiler ID result");
    source.put_entry(Domain::ConfigureV1, key, &entry)?;
    let (pin, frame) =
        export_entry(&source, CacheEntryKind::Configure, key)?.ok_or("Missing entry.")?;
    let tag = entry_tag(b"shared-key", key, pin.frame_sha256, &entry.trace);

    replies(&host, &requests, [reply(b"", b"201"), reply(b"", b"201")])?;
    assert!(client(&host)?.put_entry(&source, CacheEntryKind::Configure, key)?);
    {
        let runs = requests
            .lock()
            .map_err(|_| "Request recorder is unavailable.")?;
        let [signature, entry] = runs.as_slice() else {
            return Err("Expected two uploads.".into());
        };
        assert!(request_input(signature).contains(&signature_path("configure/v1", &pin)));
        assert!(request_input(entry).contains(&format!("configure/v1/{key}.entry")));
    }

    replies(
        &host,
        &requests,
        [reply(&frame, b"200"), reply(tag.as_bytes(), b"200")],
    )?;
    let got =
        client(&host)?.get_entry::<String>(&cold, CacheEntryKind::Configure, key, |candidate| {
            candidate == &entry
        })?;
    assert_eq!(got, Some(entry));

    let other = store(&host, "other")?;
    other.put_entry(
        Domain::ConfigureV1,
        key,
        &configure_entry("tampered payload"),
    )?;
    let (_, tampered) =
        export_entry(&other, CacheEntryKind::Configure, key)?.ok_or("Missing entry.")?;
    replies(
        &host,
        &requests,
        [reply(&tampered, b"200"), reply(tag.as_bytes(), b"200")],
    )?;
    assert_eq!(
        client(&host)?.get_entry::<String>(&cold, CacheEntryKind::Configure, key, |_| true),
        Err(INVALID_TAG)
    );

    host.env_set(b"CC", Some(b"other-cc"));
    replies(
        &host,
        &requests,
        [reply(&frame, b"200"), reply(tag.as_bytes(), b"200")],
    )?;
    assert!(
        client(&host)?
            .get_entry::<String>(&cold, CacheEntryKind::Configure, key, |_| true)?
            .is_none()
    );
    Ok(())
}

#[test]
fn signed_without_a_secret_uses_pinned_trust() -> TestResult {
    let (host, requests) = recorded_host()?;
    configure_gha(&host);
    host.env_set(b"GITHUB_EVENT_NAME", Some(b"pull_request_target"));
    let target_cfg =
        RemoteCacheConfig::from_host(&host)?.ok_or("Expected GitHub Actions Cache.")?;
    assert_eq!(target_cfg.access, RemoteAccess::ReadOnly);
    host.env_set(b"GITHUB_EVENT_NAME", Some(b"pull_request"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
    let config = RemoteCacheConfig::from_host(&host)?.ok_or("Expected GitHub Actions Cache.")?;
    assert_eq!(config.trust, RemoteTrust::Pinned);
    assert_eq!(config.access, RemoteAccess::ReadOnly);
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
    let cold = store(&host, "cold")?;
    let key = Domain::ConfigureV1.key(b"compiler ID");
    assert!(
        client(&host)?
            .get_entry::<String>(&cold, CacheEntryKind::Configure, key, |_| true)?
            .is_none()
    );
    assert!(
        requests
            .lock()
            .map_err(|_| "Request recorder is unavailable.")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn protected_events_keep_all_backends_read_only() -> TestResult {
    let (host, _) = recorded_host()?;
    configure_gha(&host);
    host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
    for endpoint in [None, Some(b"https://cache.example".as_slice())] {
        host.env_set(b"WEFTI_CACHE_REMOTE", endpoint);
        host.env_set(b"GITHUB_EVENT_NAME", Some(b"pull_request"));
        host.env_set(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", Some(b"1"));
        let already_configured = client(&host)?;
        assert!(already_configured.can_write());
        for event in [b"pull_request_target".as_slice(), b"workflow_run"] {
            host.env_set(b"GITHUB_EVENT_NAME", Some(event));
            let config = RemoteCacheConfig::from_host(&host)?.ok_or("Expected a remote cache.")?;
            assert_eq!(config.access, RemoteAccess::ReadOnly);
            assert!(!already_configured.can_write());
        }
    }
    Ok(())
}

#[test]
fn gha_honors_captured_output_opt_out() -> TestResult {
    let (host, _) = recorded_host()?;
    configure_gha(&host);
    let enabled = client(&host)?;
    assert!(enabled.can_write());
    for setting in [b"0".as_slice(), b"false", b"off"] {
        host.env_set(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", Some(setting));
        let config = RemoteCacheConfig::from_host(&host)?.ok_or("Expected a remote cache.")?;
        assert!(!config.export_captured_output);
        assert!(!enabled.can_write());
        assert!(!client(&host)?.can_write());
    }
    Ok(())
}

#[test]
fn packs_round_trip_over_http_s3_and_gha() -> TestResult {
    for backend in [
        RemoteBackend::Http,
        RemoteBackend::S3,
        RemoteBackend::GitHubActions,
    ] {
        let (host, requests) = recorded_host()?;
        let gha = backend == RemoteBackend::GitHubActions;
        if gha {
            configure_gha(&host);
        } else {
            host.env_set(
                b"WEFTI_CACHE_REMOTE",
                Some(b"https://cache.example/private-path"),
            );
            host.env_set(b"WEFTI_CACHE_REMOTE_MODE", Some(b"pack"));
            host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
            host.env_set(b"WEFTI_CACHE_REMOTE_KEY", Some(b"pack-secret"));
            host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
            host.env_set(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", Some(b"1"));
        }
        if backend == RemoteBackend::S3 {
            host.env_set(b"WEFTI_CACHE_REMOTE_AUTH", Some(b"s3"));
            host.env_set(b"AWS_REGION", Some(b"us-east-1"));
            host.env_set(b"AWS_ACCESS_KEY_ID", Some(b"access-id"));
            host.env_set(b"AWS_SECRET_ACCESS_KEY", Some(b"access-secret"));
        }

        let source = store(&host, "source")?;
        let cold = store(&host, "cold")?;
        let probe_key = Domain::ProbeV1.key(b"probe input");
        let configure_key = Domain::ConfigureV1.key(b"toolchain evidence");
        let blob = source.put_blob(b"probe artifact")?;
        let probe = Entry {
            trace: vec![],
            blobs: vec![blob],
            payload: probe_payload(blob),
        };
        let evidence = configure_entry("toolchain evidence");
        host.env_set(b"CC", Some(b"cc"));
        source.put_entry(Domain::ProbeV1, probe_key, &probe)?;
        source.put_entry(Domain::ConfigureV1, configure_key, &evidence)?;
        let toolchain = Digest::hash(b"toolchain");
        let keys = [
            (CacheEntryKind::Configure, configure_key),
            (CacheEntryKind::Probe, probe_key),
        ];
        let cache_key = GhaCacheKey::new(toolchain, "42", BUILD)?;
        let matched = format!("{}41", cache_key.restore_prefix());
        let download = format!(
            r#"{{"ok":true,"signed_download_url":"https://azure.example/cache?sig=private","matched_key":"{matched}"}}"#
        );
        replies(
            &host,
            &requests,
            if gha {
                vec![
                reply(br#"{"ok":true,"signed_upload_url":"https://azure.example/cache?sig=private"}"#, b"200"),
                reply(b"", b"201"),
                reply(br#"{"ok":true,"entry_id":"70"}"#, b"200"),
                reply(download.as_bytes(), b"200"),
                reply(PACK_BYTES, b"200"),
            ]
            } else {
                vec![reply(b"", b"201"), reply(PACK_BYTES, b"200")]
            },
        )?;

        let mut client = client(&host)?;
        let diagnostic = client.diagnostic();
        assert_eq!(diagnostic.backend, backend);
        assert_eq!(diagnostic.mode, RemoteTransportMode::Pack);
        assert_eq!(
            diagnostic.endpoint_host,
            if gha {
                "results.example"
            } else {
                "cache.example"
            }
        );
        assert_eq!(
            diagnostic.trust,
            if gha {
                RemoteTrust::Scoped
            } else {
                RemoteTrust::Signed
            }
        );
        let mut captured = None;
        assert_eq!(
            client.push_pack(&source, toolchain, BUILD, &keys, |bundle, limits| {
                assert_eq!(*limits, ArchiveLimits::DEFAULT);
                captured = Some(bundle.clone());
                Ok(PACK_BYTES.to_vec())
            })?,
            Some(PACK_BYTES.len())
        );
        let bundle = captured.ok_or("Expected an encoded bundle.")?;
        let report = client
            .pull_pack(&cold, toolchain, BUILD, |bytes, limits| {
                assert_eq!(bytes, PACK_BYTES);
                assert_eq!(*limits, ArchiveLimits::DEFAULT);
                Ok(bundle)
            })?
            .ok_or("Expected a pack hit.")?;
        assert_eq!(
            report,
            PackRestore {
                bytes: PACK_BYTES.len(),
                accepted: 2,
                skipped: 0
            }
        );
        assert_eq!(
            cold.get_entry::<Value>(Domain::ProbeV1, probe_key)?,
            Some(probe)
        );
        assert_eq!(
            cold.get_entry::<String>(Domain::ConfigureV1, configure_key)?,
            Some(evidence)
        );
        assert_eq!(
            cold.get_blob(blob)?.as_deref(),
            Some(b"probe artifact".as_slice())
        );

        if gha {
            assert!(
                client
                    .push_pack(&source, toolchain, BUILD, &keys, |_, _| Err(INVALID_TAG))?
                    .is_none()
            );
        }
        let requests = requests
            .lock()
            .map_err(|_| "Request recorder is unavailable.")?;
        if let [create, upload, finalize, lookup, download] = requests.as_slice() {
            for (request, method, timeout) in [
                (create, "CreateCacheEntry", gha::SAVE_TIMEOUT),
                (finalize, "FinalizeCacheEntryUpload", gha::SAVE_TIMEOUT),
                (lookup, "GetCacheEntryDownloadURL", gha::RESTORE_TIMEOUT),
            ] {
                let input = request_input(request);
                assert!(input.contains(&format!("https://results.example/base/twirp/github.actions.results.api.v1.CacheService/{method}")));
                assert!(input.contains("Authorization: Bearer runner-private-token"));
                assert!(request.timeout.is_some_and(|t| t <= timeout));
                let body = rpc_body(request)?;
                let obj = object(&body)?;
                assert_eq!(req::<String>(obj, "key")?, cache_key.key());
                assert_eq!(req::<Digest>(obj, "version")?, cache_key.version());
                match method {
                    "FinalizeCacheEntryUpload" => assert_eq!(
                        req::<String>(obj, "size_bytes")?,
                        PACK_BYTES.len().to_string()
                    ),
                    "GetCacheEntryDownloadURL" => assert_eq!(
                        req::<Vec<String>>(obj, "restore_keys")?,
                        [cache_key.restore_prefix()]
                    ),
                    _ => {}
                }
            }
            for request in [upload, download] {
                let input = request_input(request);
                assert!(input.contains("https://azure.example/cache?sig=private"));
                assert!(!input.contains("Authorization"));
                assert!(!input.contains("runner-private-token"));
            }
            assert!(request_input(upload).contains("x-ms-blob-type: BlockBlob"));
            for request in requests.iter() {
                assert!(!request.env.iter().any(|(_, value)| value == RUNTIME_TOKEN));
                for arg in request.pipeline.iter().flat_map(|command| &command.args) {
                    assert!(!String::from_utf8_lossy(arg).contains("private"));
                }
            }
        } else if let [upload, download] = requests.as_slice() {
            for request in [upload, download] {
                assert!(request_input(request).contains(&format!(
                    "https://cache.example/private-path/{}",
                    pack::pack_path(toolchain, cache_key.version())
                )));
                if backend == RemoteBackend::S3 {
                    assert!(request_input(request).contains("user = \"access-id:access-secret\""));
                    assert!(
                        request
                            .pipeline
                            .iter()
                            .flat_map(|cmd| &cmd.args)
                            .any(|arg| *arg == "--aws-sigv4")
                    );
                }
            }
        } else {
            return Err("Unexpected number of cache requests.".into());
        }
        assert_eq!(requests.len(), if gha { 5 } else { 2 });
    }
    Ok(())
}

#[test]
fn gha_miss_bad_url_and_size_limit_stop_restore() -> TestResult {
    let (host, requests) = recorded_host()?;
    configure_gha(&host);
    let target = store(&host, "cold")?;
    let toolchain = Digest::hash(b"toolchain");
    let key = GhaCacheKey::new(toolchain, "42", BUILD)?;
    let mut client = client(&host)?;
    replies(
        &host,
        &requests,
        [reply(
            br#"{"ok":false,"matched_key":"","signed_download_url":""}"#,
            b"200",
        )],
    )?;
    assert!(
        client
            .pull_pack(&target, toolchain, BUILD, |_, _| Err(INVALID_TAG))?
            .is_none()
    );

    let response = |url| {
        format!(
            r#"{{"ok":true,"signed_download_url":"{url}","matched_key":"{}"}}"#,
            key.key()
        )
    };
    replies(
        &host,
        &requests,
        [reply(
            response("http://azure.example/cache").as_bytes(),
            b"200",
        )],
    )?;
    assert!(matches!(
        client.pull_pack(&target, toolchain, BUILD, |_, _| Err(INVALID_TAG)),
        Err(RemoteError::Failure(
            "Invalid GitHub Actions Cache v2 response."
        ))
    ));
    replies(
        &host,
        &requests,
        [
            reply(response("https://azure.example/cache").as_bytes(), b"200"),
            RunOutput {
                results: vec![ProcessResult::Exited(63)],
                ..RunOutput::default()
            },
        ],
    )?;
    assert_eq!(
        client.pull_pack(&target, toolchain, BUILD, |_, _| Err(INVALID_TAG)),
        Err(RESPONSE_LIMIT)
    );
    let requests = requests
        .lock()
        .map_err(|_| "Request recorder is unavailable.")?;
    assert_eq!(requests.len(), 4);
    let args = &requests
        .last()
        .and_then(|request| request.pipeline.first())
        .ok_or("Missing download command.")?
        .args;
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--max-filesize", "268435456"])
    );
    Ok(())
}

#[test]
fn retired_v1_and_offline_gha_make_no_requests() -> TestResult {
    let (host, requests) = recorded_host()?;
    host.env_set(
        b"ACTIONS_CACHE_URL",
        Some(b"https://legacy.example/private"),
    );
    host.env_set(b"ACTIONS_RUNTIME_TOKEN", Some(RUNTIME_TOKEN));
    assert!(RemoteCacheConfig::from_host(&host)?.is_none());
    assert!(
        RemoteCacheConfig::detection_notice(&host).is_some_and(|notice| notice.contains("retired"))
    );
    configure_gha(&host);
    let mut client = client(&host)?;
    let toolchain = Digest::hash(b"toolchain");
    for (setting, value) in [
        (b"WEFTI_OFFLINE".as_slice(), b"1".as_slice()),
        (b"WEFTI_FETCH_OFFLINE", b"1"),
        (b"WEFTI_CACHE_GHA", b"off"),
    ] {
        host.env_set(setting, Some(value));
        assert!(RemoteCacheConfig::from_host(&host)?.is_none());
        assert!(client.probe_remote(toolchain, BUILD)?.is_none());
        host.env_set(setting, None);
    }
    assert!(
        requests
            .lock()
            .map_err(|_| "Request recorder is unavailable.")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn pinned_pack_only_repairs_a_local_pin() -> TestResult {
    let (host, requests) = recorded_host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
    host.env_set(b"WEFTI_CACHE_REMOTE_MODE", Some(b"pack"));
    let source = store(&host, "source")?;
    let target = store(&host, "target")?;
    let key = Domain::ConfigureV1.key(b"platform query");
    let blob = source.put_blob(b"fixture blob")?;
    host.env_set(b"CC", Some(b"cc"));
    let entry = Entry {
        blobs: vec![blob],
        ..configure_entry("platform query")
    };
    source.put_entry(Domain::ConfigureV1, key, &entry)?;
    let mut client = client(&host)?;
    let toolchain = Digest::hash(b"toolchain");
    let bundle = client.collect_pack(
        &source,
        &[(CacheEntryKind::Configure, key)],
        Duration::from_secs(5),
    )?;
    replies(
        &host,
        &requests,
        [reply(PACK_BYTES, b"200"), reply(PACK_BYTES, b"200")],
    )?;
    let restore = |client: &mut RemoteStoreClient<'_>| {
        client.pull_pack(&target, toolchain, BUILD, |_, _| Ok(bundle.clone()))
    };
    assert_eq!(restore(&mut client)?.map(|report| report.skipped), Some(1));
    assert!(
        target
            .get_entry::<String>(Domain::ConfigureV1, key)?
            .is_none()
    );
    assert!(target.get_blob(blob)?.is_none());
    target.put_blob(b"fixture blob")?;
    target.put_entry(Domain::ConfigureV1, key, &entry)?;
    host.remove_file(&target.blob_path(blob))?;
    assert_eq!(restore(&mut client)?.map(|report| report.accepted), Some(1));
    assert_eq!(
        target.get_blob(blob)?.as_deref(),
        Some(b"fixture blob".as_slice())
    );
    Ok(())
}

#[test]
fn pack_restore_requires_a_writable_local_store() -> TestResult {
    let (host, requests) = recorded_host()?;
    configure_gha(&host);
    let mut config = StoreConfig::new(host.initial_cwd().join("target"));
    config.mode = StoreMode::ReadOnly;
    let target = Store::new(&host, config)?;
    let result = client(&host)?.pull_pack(&target, Digest::hash(b"toolchain"), BUILD, |_, _| {
        Err(RemoteError::Failure("Unexpected pack response."))
    });
    assert_eq!(
        result,
        Err(RemoteError::Failure(
            "The local cache store must be writable to restore a pack."
        ))
    );
    assert!(
        requests
            .lock()
            .map_err(|_| "Request recorder failed.")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn signed_pack_skips_a_configure_entry_without_input_stamps() -> TestResult {
    let (host, requests) = recorded_host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
    host.env_set(b"WEFTI_CACHE_REMOTE_MODE", Some(b"pack"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
    host.env_set(b"WEFTI_CACHE_REMOTE_KEY", Some(b"pack-secret"));
    let source = store(&host, "source")?;
    let target = store(&host, "target")?;
    let key = Domain::ConfigureV1.key(b"empty trace");
    source.put_entry(
        Domain::ConfigureV1,
        key,
        &Entry {
            trace: Vec::new(),
            blobs: Vec::new(),
            payload: String::from("unverified result"),
        },
    )?;
    let (record, frame) = export_entry(&source, CacheEntryKind::Configure, key)?
        .ok_or("Expected a configure entry.")?;
    let mut manifest = CacheManifest::default();
    manifest.tags.insert(
        key,
        entry_tag(b"pack-secret", key, record.frame_sha256, &[]),
    );
    manifest.insert(record)?;
    let mut bundle = ProbeBundle {
        manifest: manifest.to_json()?,
        ..ProbeBundle::default()
    };
    bundle.entries.insert(key, frame);
    replies(&host, &requests, [reply(PACK_BYTES, b"200")])?;
    let report = client(&host)?
        .pull_pack(&target, Digest::hash(b"toolchain"), BUILD, |_, _| {
            Ok(bundle)
        })?
        .ok_or("Expected a pack response.")?;
    assert_eq!((report.accepted, report.skipped), (0, 1));
    assert!(
        target
            .get_entry::<String>(Domain::ConfigureV1, key)?
            .is_none()
    );
    Ok(())
}

#[test]
fn signed_pack_checks_all_tags_before_publication() -> TestResult {
    let (host, requests) = recorded_host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
    host.env_set(b"WEFTI_CACHE_REMOTE_MODE", Some(b"pack"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
    host.env_set(b"WEFTI_CACHE_REMOTE_KEY", Some(b"pack-secret"));
    host.env_set(b"CC", Some(b"cc"));
    let source = store(&host, "source")?;
    let target = store(&host, "target")?;
    let toolchain = Digest::hash(b"toolchain");
    let (first, second) = (
        Domain::ConfigureV1.key(b"compiler ID"),
        Domain::ConfigureV1.key(b"platform query"),
    );
    let entry = configure_entry("result");
    let keys = [
        (CacheEntryKind::Configure, first),
        (CacheEntryKind::Configure, second),
    ];
    for (_, key) in keys {
        source.put_entry(Domain::ConfigureV1, key, &entry)?;
    }
    let mut client = client(&host)?;
    let deadline = host.monotonic() + Duration::from_secs(5);
    let bundle = client.collect_pack(&source, &keys, deadline)?;
    let ordered = client.collect_pack(
        &source,
        &keys.into_iter().rev().collect::<Vec<_>>(),
        deadline,
    )?;
    assert_eq!(bundle.manifest, ordered.manifest);
    let mut tampered = bundle.clone();
    let mut manifest = CacheManifest::from_json(&tampered.manifest)?;
    manifest
        .tags
        .insert(first.max(second), Digest::hash(b"invalid tag"));
    tampered.manifest = manifest.to_json()?;
    replies(
        &host,
        &requests,
        [reply(PACK_BYTES, b"200"), reply(PACK_BYTES, b"200")],
    )?;
    assert_eq!(
        client.pull_pack(&target, toolchain, BUILD, |_, _| Ok(tampered)),
        Err(INVALID_TAG)
    );
    for (_, key) in keys {
        assert!(
            target
                .get_entry::<String>(Domain::ConfigureV1, key)?
                .is_none()
        );
    }
    host.env_set(b"CC", Some(b"other compiler"));
    let report = client
        .pull_pack(&target, toolchain, BUILD, |_, _| Ok(bundle))?
        .ok_or("Expected a pack response.")?;
    assert_eq!(report.accepted, 0);
    assert_eq!(report.skipped, 2);
    Ok(())
}

#[test]
fn connectivity_probe_checks_only_the_service() -> TestResult {
    let (host, requests) = recorded_host()?;
    let toolchain = Digest::hash(b"toolchain");
    configure_gha(&host);
    replies(
        &host,
        &requests,
        [reply(br#"{"ok":false}"#, b"200"), reply(b"", b"404")],
    )?;
    assert_eq!(
        client(&host)?
            .probe_remote(toolchain, BUILD)?
            .map(|item| item.backend),
        Some(RemoteBackend::GitHubActions)
    );
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example/base"));
    host.env_set(b"WEFTI_CACHE_REMOTE_AUTH", Some(b"bearer"));
    assert_eq!(
        client(&host)?
            .probe_remote(toolchain, BUILD)?
            .map(|item| item.backend),
        Some(RemoteBackend::Http)
    );
    let requests = requests
        .lock()
        .map_err(|_| "Request recorder is unavailable.")?;
    let [gha, http] = requests.as_slice() else {
        return Err("Expected two connectivity requests.".into());
    };
    assert!(request_input(gha).contains("/GetCacheEntryDownloadURL"));
    assert!(request_input(http).contains("Authorization: Bearer test-cache-token"));
    assert!(
        http.pipeline
            .iter()
            .flat_map(|cmd| &cmd.args)
            .any(|arg| *arg == "--head")
    );
    Ok(())
}

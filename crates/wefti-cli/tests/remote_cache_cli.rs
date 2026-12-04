// SPDX-License-Identifier: MIT OR Apache-2.0

//! Remote cache commands through the native CLI, with a recorded curl transport.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use wefti_base::BString;
use wefti_host::{Host, HostError, Input, ProcessResult, PureHost, RunOutput, Stream, path};
use wefti_json::Value;
use wefti_store::{Domain, Entry, InputStamp, Store, StoreConfig};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const TOKEN: &str = "private-cache-token";
const KEY: &str = "private-signing-key";
const AWS: &str = "private-aws-key";

fn host() -> wefti_host::HostResult<Arc<PureHost>> {
    let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
    let host = Arc::new(PureHost::new(root.clone(), root.join("wefti")));
    let curl = root.join("bin/curl");
    host.seed_file(&curl, b"curl fixture")?;
    host.set_permissions(&curl, 0o755)?;
    host.env_set(b"WEFTI_CACHE_DIR", Some(b"remote-store"));
    host.env_set(b"WEFTI_CACHE_REMOTE_CURL", Some(&path::from_native(&curl)));
    Ok(host)
}

fn cache(host: &Arc<PureHost>, action: &str) -> (i32, String) {
    let mut result = String::new();
    let streams = [Stream::Stdout, Stream::Stderr];
    let before = streams.map(|stream| host.stream_bytes(stream).len());
    let args = [BString::from("wefti"), "cache".into(), action.into()];
    let code = wefti_cli::run(&args, host.clone());
    for (stream, offset) in streams.into_iter().zip(before) {
        let bytes = host.stream_bytes(stream);
        result.push_str(&String::from_utf8_lossy(
            bytes.get(offset..).unwrap_or_default(),
        ));
    }
    assert!(!result.contains(TOKEN));
    assert!(!result.contains(KEY));
    assert!(!result.contains(AWS));
    (code, result)
}

fn response(body: &[u8], status: &[u8]) -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Exited(0)],
        stdout: [body, status].concat(),
        // The remote client must discard curl diagnostics even on failure.
        stderr: TOKEN.as_bytes().to_vec(),
    }
}

#[test]
fn status_reports_each_backend_and_omits_credentials() -> TestResult {
    let host = host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE_KEY", Some(KEY.as_bytes()));
    host.env_set(b"WEFTI_CACHE_REMOTE_TOKEN", Some(TOKEN.as_bytes()));
    host.env_set(b"AWS_SECRET_ACCESS_KEY", Some(AWS.as_bytes()));
    let (code, off) = cache(&host, "status");
    assert_eq!(code, 0, "{off}");
    assert!(off.contains("remote:\n  backend: off"));

    host.env_set(
        b"WEFTI_CACHE_REMOTE",
        Some(b"https://objects.example/private-prefix"),
    );
    host.env_set(b"WEFTI_CACHE_REMOTE_AUTH", Some(b"bearer"));
    let (code, http) = cache(&host, "status");
    assert_eq!(code, 0, "{http}");
    for field in [
        "backend: http",
        "endpoint: objects.example",
        "trust: pinned",
        "mode: objects",
        "access: read-only",
    ] {
        assert!(http.contains(field), "{http}");
    }
    assert!(!http.contains("private-prefix"));

    host.env_set(b"WEFTI_CACHE_REMOTE_AUTH", Some(b"s3"));
    host.env_set(b"AWS_REGION", Some(b"eu-west-2"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", Some(b"signed"));
    let (code, s3) = cache(&host, "status");
    assert_eq!(code, 0, "{s3}");
    assert!(s3.contains("backend: s3") && s3.contains("trust: signed"));

    host.env_set(b"WEFTI_CACHE_REMOTE", None);
    host.env_set(b"WEFTI_CACHE_REMOTE_TRUST", None);
    host.env_set(
        b"ACTIONS_RESULTS_URL",
        Some(b"https://results.example/base/"),
    );
    host.env_set(b"ACTIONS_RUNTIME_TOKEN", Some(TOKEN.as_bytes()));
    let (code, gha) = cache(&host, "status");
    assert_eq!(code, 0, "{gha}");
    for field in [
        "backend: gha",
        "trust: scoped",
        "mode: pack",
        "access: read-write",
    ] {
        assert!(gha.contains(field), "{gha}");
    }
    host.env_set(b"GITHUB_EVENT_NAME", Some(b"pull_request_target"));
    host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
    let (code, readonly) = cache(&host, "status");
    assert_eq!(code, 0, "{readonly}");
    assert!(readonly.contains("access: read-only"));
    Ok(())
}

#[test]
fn remote_uses_one_authenticated_probe_and_reports_failure_safely() -> TestResult {
    let host = host()?;
    host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://objects.example"));
    host.env_set(b"WEFTI_CACHE_REMOTE_AUTH", Some(b"bearer"));
    host.env_set(b"WEFTI_CACHE_REMOTE_TOKEN", Some(TOKEN.as_bytes()));
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    host.set_command_handler(move |_, request, _| {
        let cmd = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected curl."))?;
        let Input::Bytes(stdin) = &request.stdin else {
            return Err(HostError::unsupported("Expected curl settings."));
        };
        let configured = String::from_utf8_lossy(stdin);
        assert!(configured.contains(TOKEN));
        assert!(!cmd.args.iter().any(|arg| arg == TOKEN));
        assert!(!request.env.iter().any(|(_, value)| value == TOKEN));
        assert!(cmd.args.iter().any(|arg| arg == "--head"));
        Ok(response(
            b"",
            match seen.fetch_add(1, Ordering::Relaxed) {
                0 => b"404",
                1 => b"401",
                _ => b"500",
            },
        ))
    })?;
    let (code, reachable) = cache(&host, "remote");
    assert_eq!(code, 0, "{reachable}");
    assert!(reachable.contains("probe: reachable"));
    let (code, denied) = cache(&host, "remote");
    assert_eq!(code, 1, "{denied}");
    assert!(denied.contains("unauthenticated"));
    let (code, failed) = cache(&host, "remote");
    assert_eq!(code, 1, "{failed}");
    assert!(failed.contains("HTTP 500"));
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    Ok(())
}

#[test]
fn signed_pack_round_trip_checks_stamps_and_obeys_offline_and_write_guards() -> TestResult {
    let host = host()?;
    for (name, value) in [
        ("WEFTI_CACHE_REMOTE", "https://objects.example"),
        ("WEFTI_CACHE_REMOTE_AUTH", "bearer"),
        ("WEFTI_CACHE_REMOTE_TOKEN", TOKEN),
        ("WEFTI_CACHE_REMOTE_TRUST", "signed"),
        ("WEFTI_CACHE_REMOTE_KEY", KEY),
        ("WEFTI_CACHE_REMOTE_WRITE", "1"),
        ("WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", "1"),
    ] {
        host.env_set(name.as_bytes(), Some(value.as_bytes()));
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let remote = Mutex::new(None::<(String, Vec<u8>)>);
    host.set_command_handler(move |host, request, _| {
        seen.fetch_add(1, Ordering::Relaxed);
        let cmd = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected curl."))?;
        let Input::Bytes(stdin) = &request.stdin else {
            return Err(HostError::unsupported("Expected curl settings."));
        };
        let configured = String::from_utf8_lossy(stdin);
        assert!(configured.contains(TOKEN));
        assert!(!configured.contains(KEY));
        let url = configured
            .lines()
            .find_map(|line| line.strip_prefix("url = "))
            .ok_or_else(|| HostError::unsupported("Expected the remote URL."))?;
        assert!(url.contains("packs/v1/"));
        let mut remote = remote
            .lock()
            .map_err(|_| HostError::unsupported("Fixture lock failed."))?;
        let upload = cmd.args.windows(2).find_map(|pair| match pair {
            [flag, file] if flag == "--upload-file" => Some(file),
            _ => None,
        });
        if let Some(file) = upload {
            *remote = Some((
                url.to_owned(),
                host.read_regular(&path::to_native(file), 1 << 20)?,
            ));
            return Ok(response(b"", b"201"));
        }
        match &*remote {
            Some((saved_url, bytes)) if saved_url == url => Ok(response(bytes, b"200")),
            _ => Ok(response(b"", b"404")),
        }
    })?;
    let compiler = host.initial_cwd().join("compiler");
    host.seed_file(&compiler, b"compiler version 1")?;
    let source = Store::new(
        host.as_ref(),
        StoreConfig::new(host.initial_cwd().join("remote-store")),
    )?;
    let trace = vec![InputStamp::FileHash {
        path: compiler.clone(),
        digest: wefti_store::file_digest(host.as_ref(), &compiler)?,
    }];
    let configure = Domain::ConfigureV1.key(b"platform compiler");
    let local = Domain::ConfigureV1.key(b"local environment");
    let probe = Domain::ProbeV1.key(b"probe");
    source.put_entry(
        Domain::ConfigureV1,
        configure,
        &Entry {
            trace: trace.clone(),
            blobs: Vec::new(),
            payload: Value::object_from([
                ("kind", Value::string("platform query")),
                ("schema", Value::string("wefti cross-tree facts v1")),
                ("body", Value::string("platform result")),
            ]),
        },
    )?;
    source.put_entry(
        Domain::ConfigureV1,
        local,
        &Entry {
            trace: Vec::new(),
            blobs: Vec::new(),
            payload: Value::object_from([("env", Value::string(KEY))]),
        },
    )?;
    let outcome = Value::object_from([
        ("max_start_depth", Value::UInt(0)),
        ("compiled", Value::Bool(false)),
        ("exit_code", Value::Int(1)),
        ("output", Value::string("probe output")),
        ("artifact", Value::Null),
        ("diagnostics", Value::Array(Vec::new())),
    ]);
    source.put_entry(
        Domain::ProbeV1,
        probe,
        &Entry {
            trace,
            blobs: Vec::new(),
            payload: Value::object_from([
                ("outcome", outcome),
                ("checks", Value::Array(Vec::new())),
            ]),
        },
    )?;

    host.env_set(b"GITHUB_EVENT_NAME", Some(b"pull_request_target"));
    let (code, denied) = cache(&host, "push");
    assert_eq!(code, 1, "{denied}");
    assert!(denied.contains("writes are disabled"), "{denied}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    host.env_set(b"GITHUB_EVENT_NAME", None);
    let (code, pushed) = cache(&host, "push");
    assert_eq!(code, 0, "{pushed}");
    assert!(
        pushed.contains("Uploaded") && pushed.contains("Key: packs/v1/"),
        "{pushed}"
    );

    let cold = host.initial_cwd().join("cold");
    host.env_set(b"WEFTI_CACHE_DIR", Some(&path::from_native(&cold)));
    let (code, pulled) = cache(&host, "pull");
    assert_eq!(code, 0, "{pulled}");
    assert!(
        pulled.contains("Verified entries in the local cache: 2. Skipped: 0"),
        "{pulled}"
    );
    let target = Store::new(host.as_ref(), StoreConfig::new(cold))?;
    assert!(
        target
            .get_entry::<Value>(Domain::ConfigureV1, configure)?
            .is_some()
    );
    assert!(target.get_entry::<Value>(Domain::ProbeV1, probe)?.is_some());
    assert!(
        target
            .get_entry::<Value>(Domain::ConfigureV1, local)?
            .is_none()
    );
    let (_, status) = cache(&host, "status");
    assert!(status.contains("last restore: restored") && status.contains("2 accepted"));

    host.env_set(b"WEFTI_CACHE_DIR", Some(b"stale"));
    host.seed_file(&compiler, b"compiler version 2")?;
    let (code, stale) = cache(&host, "pull");
    assert_eq!(code, 0, "{stale}");
    assert!(
        stale.contains("Verified entries in the local cache: 0. Skipped: 2"),
        "{stale}"
    );
    host.env_set(b"WEFTI_PROBE_CACHE", Some(b"readonly"));
    let (code, read_only) = cache(&host, "pull");
    assert_eq!(code, 1, "{read_only}");
    assert!(
        read_only.contains("The local cache store must be writable"),
        "{read_only}"
    );
    host.env_set(b"WEFTI_PROBE_CACHE", None);
    for flag in [b"WEFTI_OFFLINE".as_slice(), b"WEFTI_FETCH_OFFLINE"] {
        host.env_set(flag, Some(b"1"));
        for action in ["pull", "push"] {
            let (code, offline) = cache(&host, action);
            assert_eq!(code, 1, "{offline}");
            assert!(offline.contains("Remote cache access is disabled"));
        }
        host.env_set(flag, None);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    Ok(())
}

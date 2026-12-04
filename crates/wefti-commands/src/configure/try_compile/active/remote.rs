use std::io::ErrorKind;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wefti_host::{Host, WriteMode};
use wefti_json::Value;
use wefti_store::remote::{
    CacheEntryKind, RemoteAccess, RemoteCacheConfig, RemoteError, RemoteStoreClient,
    RemoteTransportMode, RemoteTrust, local_probe_pin,
};
use wefti_store::{Digest, Entry, Store, StoreConfig, StoreMode};

use super::super::cache::{CachedProbe, ObservedOutcome, decode_outcome, verify_remote_payload};
use super::super::plan::{ProbeRecipe, compute_probe_key};

pub(in crate::configure) struct RemoteProbe {
    config: RemoteCacheConfig,
    state: Mutex<Session>,
}

#[derive(Default)]
struct Session {
    time_left: Duration,
    failures: u32,
    hits: u64,
    misses: u64,
    saves: u64,
}

impl RemoteProbe {
    pub(super) fn new(host: &dyn Host) -> Option<Self> {
        if !host.supports_process_execution() {
            return None;
        }
        let config = RemoteCacheConfig::from_host(host).ok()??;
        if config.mode != RemoteTransportMode::Objects {
            return None;
        }
        let state = Mutex::new(Session {
            time_left: config.session_timeout,
            ..Session::default()
        });
        Some(Self { config, state })
    }

    pub(super) fn get(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        recipe: &ProbeRecipe,
    ) -> Option<ObservedOutcome> {
        let store = Store::new(host, config.clone()).ok()?;
        let key = compute_probe_key(recipe);
        self.lookup(host, |client| {
            let pinned = if self.config.trust == RemoteTrust::Pinned {
                let Some((pin, local)) = local_probe_pin::<CachedProbe>(&store, key)? else {
                    return Ok(None);
                };
                if !verify_remote_payload(host, recipe, &local) {
                    return Ok(None);
                }
                Some((pin, local.trace))
            } else {
                None
            };
            let (pin, trace) = pinned.as_ref().map_or((None, &[][..]), |(pin, trace)| {
                (Some(pin), trace.as_slice())
            });
            let entry = client.get_probe::<CachedProbe>(&store, key, pin, trace, |entry| {
                verify_remote_payload(host, recipe, entry)
            })?;
            Ok(entry.and_then(|entry| decode_outcome(host, &store, recipe, &entry)))
        })
    }

    pub(super) fn put(&self, host: &dyn Host, config: &StoreConfig, recipe: &ProbeRecipe) {
        self.publish(
            host,
            config,
            CacheEntryKind::Probe,
            compute_probe_key(recipe),
        );
    }

    pub(in crate::configure) fn get_configure(
        &self,
        host: &dyn Host,
        store: &Store<'_>,
        key: Digest,
        validate: impl FnOnce(&Entry<Value>) -> bool,
    ) -> Option<Entry<Value>> {
        self.lookup(host, |client| {
            client.get_entry(store, CacheEntryKind::Configure, key, validate)
        })
    }

    pub(in crate::configure) fn put_configure(
        &self,
        host: &dyn Host,
        config: &StoreConfig,
        key: Digest,
    ) {
        self.publish(host, config, CacheEntryKind::Configure, key);
    }

    fn publish(&self, host: &dyn Host, config: &StoreConfig, kind: CacheEntryKind, key: Digest) {
        if self.config.access != RemoteAccess::ReadWrite || !self.config.export_captured_output {
            return;
        }
        let Some(store) = Store::new(host, config.clone()).ok() else {
            return;
        };
        self.with_client(
            host,
            |client| {
                client
                    .put_entry(&store, kind, key)
                    .map(|saved| saved.then_some(()))
            },
            |state, saved| state.saves = state.saves.saturating_add(u64::from(saved)),
        );
    }

    fn lookup<T>(
        &self,
        host: &dyn Host,
        operation: impl FnOnce(&mut RemoteStoreClient<'_>) -> Result<Option<T>, RemoteError>,
    ) -> Option<T> {
        self.with_client(host, operation, |state, hit| {
            if hit {
                state.hits = state.hits.saturating_add(1);
            } else {
                state.misses = state.misses.saturating_add(1);
            }
        })
    }

    fn with_client<T>(
        &self,
        host: &dyn Host,
        operation: impl FnOnce(&mut RemoteStoreClient<'_>) -> Result<Option<T>, RemoteError>,
        record: impl FnOnce(&mut Session, bool),
    ) -> Option<T> {
        let mut state = self.state.lock().ok()?;
        if state.time_left.is_zero() || state.failures >= 2 {
            return None;
        }
        let mut config = self.config.clone();
        config.session_timeout = state.time_left;
        config.export_timeout = config.export_timeout.min(state.time_left);
        let mut client = RemoteStoreClient::new(host, config).ok()?;
        let start = host.monotonic();
        let result = operation(&mut client);
        state.time_left = state
            .time_left
            .saturating_sub(host.monotonic().saturating_sub(start));
        if client.circuit_is_open() {
            state.failures = 2;
        } else if result.is_err() {
            state.failures += 1;
        } else if matches!(result, Ok(Some(_))) {
            state.failures = 0;
        }
        let result = result.ok().flatten();
        record(&mut state, result.is_some());
        result
    }

    pub(super) fn record_session(&self, host: &dyn Host, config: &StoreConfig) {
        let Ok(state) = self.state.lock() else { return };
        if config.mode != StoreMode::ReadWrite
            || (state.hits == 0 && state.misses == 0 && state.saves == 0)
        {
            return;
        }
        let Ok(store) = Store::new(host, config.clone()) else {
            return;
        };
        let dir = store.root();
        if wefti_store::ensure_private_dir(host, dir).is_err() {
            return;
        }
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let now = host.now();
        let temp = dir.join(format!(
            ".remote-objects.{}.{}.{}.{}.tmp",
            host.system().pid,
            now.secs,
            now.nanos,
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let record = format!("{} {} {}", state.hits, state.misses, state.saves);
        match host.write(&temp, record.as_bytes(), WriteMode::CreateNew) {
            Ok(()) => {
                if host.rename(&temp, &dir.join("remote-objects-v1")).is_err() {
                    let _ = host.remove_file(&temp);
                }
            }
            Err(error) if error.kind == ErrorKind::AlreadyExists => {}
            Err(_) => {
                let _ = host.remove_file(&temp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wefti_host::{HostError, HostResult, PureHost};
    use wefti_store::StoreMode;

    use super::*;
    use crate::configure::try_compile::{
        cache::{ProbeCache, test_support::recipe},
        journal::{JournalHost, JournalMode},
    };

    #[test]
    fn requires_a_local_pin_and_both_upload_settings() -> HostResult<()> {
        let host = PureHost::default();
        let curl = Path::new(if cfg!(windows) {
            "C:/Windows/System32/curl.exe"
        } else {
            "/usr/bin/curl"
        });
        host.seed_file(curl, b"curl fixture")?;
        host.set_permissions(curl, 0o755)?;
        // `PureHost` reports a Unix system on every platform, so name the fixture.
        host.env_set(
            b"WEFTI_CACHE_REMOTE_CURL",
            Some(wefti_host::path::from_native(curl).as_slice()),
        );
        let runs = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&runs);
        host.set_command_handler(move |_, _, _| {
            seen.fetch_add(1, Ordering::Relaxed);
            Err(HostError::unsupported("Remote service unavailable."))
        })?;
        host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"http://localhost"));
        assert!(RemoteProbe::new(&host).is_none());
        host.env_set(b"WEFTI_CACHE_REMOTE", Some(b"https://cache.example"));
        host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
        let write_only = RemoteProbe::new(&host)
            .ok_or_else(|| HostError::unsupported("Expected cache settings."))?;
        host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", None);
        host.env_set(b"WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", Some(b"1"));
        let export_only = RemoteProbe::new(&host)
            .ok_or_else(|| HostError::unsupported("Expected cache settings."))?;
        host.env_set(b"WEFTI_CACHE_REMOTE_WRITE", Some(b"1"));
        let enabled = RemoteProbe::new(&host)
            .ok_or_else(|| HostError::unsupported("Expected cache settings."))?;
        host.env_set(b"WEFTI_FETCH_OFFLINE", Some(b"1"));
        assert!(RemoteProbe::new(&host).is_none());
        host.env_set(b"WEFTI_FETCH_OFFLINE", None);

        let root = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let scratch = root.join("build/scratch");
        host.create_dir_all(&scratch)?;
        let config = StoreConfig::new(root.join("cache"));
        let recipe = recipe(&host, root)?;
        let cache = ProbeCache::new(StoreMode::ReadWrite);
        assert!(enabled.get(&host, &config, &recipe).is_none());
        let journal = JournalHost::new(&host, &scratch, JournalMode::Observe, None)?.finish();
        let outcome = ObservedOutcome {
            max_start_depth: u32::MAX,
            compiled: true,
            exit_code: 0,
            output: b"probe output".to_vec(),
            artifact: None,
            diagnostics: Vec::new(),
        };
        assert!(
            cache
                .publish(&host, &config, &recipe, &outcome, &journal)
                .available()
        );
        write_only.put(&host, &config, &recipe);
        export_only.put(&host, &config, &recipe);
        assert_eq!(runs.load(Ordering::Relaxed), 0);
        enabled.put(&host, &config, &recipe);
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        assert_eq!(cache.lookup(&host, &config, &recipe), Some(outcome));
        Ok(())
    }
}

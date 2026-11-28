// SPDX-License-Identifier: MIT OR Apache-2.0

//! Start the Darwin platform queries when a configure session starts.
//!
//! `Darwin-Initialize.cmake` and `Darwin.cmake` run these queries in sequence
//! in every configure. A started query runs once for each environment in
//! which the session asks it. The module uses its result only for an equal query key
//! (the same program, earlier `PATH` misses, arguments, environment, and error
//! stream), an unchanged executable, and an unchanged platform state. Otherwise the
//! module runs its own query.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rcmake_base::BString;
use rcmake_host::{CommandSpec, Host, Input, Output, RunRequest};
use rcmake_store::Digest;

use super::{ObservedLaunch, PlatformQueries, Query, launch_observed, query};
use crate::configure::try_compile::plan::process_environment;

type Started = (Query, JoinHandle<ObservedLaunch>);

/// Queries that started before the platform modules reached them.
#[derive(Default)]
pub(super) struct Prefetched(Mutex<Vec<Started>>);

impl Prefetched {
    /// Wait for a started query with the same key and matching executable digest.
    pub(super) fn take(&self, key: &Query, expected_program: Digest) -> Option<ObservedLaunch> {
        let handle = {
            let mut pending = self.0.lock().ok()?;
            let index = pending.iter().position(|(started, _)| started == key)?;
            pending.swap_remove(index).1
        };
        handle
            .join()
            .ok()
            .filter(|observed| observed.program_digest == Some(expected_program))
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn push_completed(&self, key: Query, observed: ObservedLaunch) {
        if let Ok(mut pending) = self.0.lock() {
            pending.push((key, std::thread::spawn(move || observed)));
        }
    }
}

impl Drop for Prefetched {
    fn drop(&mut self) {
        if let Ok(pending) = self.0.get_mut() {
            for (_, handle) in pending.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

/// Locale variables that CMake sets to `C` around compiler identification and ABI
/// detection (`CMakeDetermineCompilerId.cmake`, `CMakeDetermineCompilerABI.cmake`).
const PROBE_LOCALE: [&str; 3] = ["LC_ALL", "LC_MESSAGES", "LANG"];

/// Return the environments in which a configure session asks platform queries.
///
/// The session starts in `environment`. CMake then sets the probe locale to `C`
/// and later restores each variable, which leaves an absent variable present and
/// empty on POSIX hosts. Journaled try-compile children ask their queries with
/// shell metadata removed (`process_environment`). Other callers ask with the
/// complete environment.
fn query_environments(
    environment: &[(BString, BString)],
    journaled_probes: bool,
) -> Vec<Vec<(BString, BString)>> {
    let with = |value: Option<&[u8]>| -> Vec<(BString, BString)> {
        let mut map: BTreeMap<BString, BString> = environment.iter().cloned().collect();
        for name in PROBE_LOCALE {
            match value {
                Some(value) => {
                    map.insert(name.into(), value.into());
                }
                None => {
                    map.entry(name.into()).or_default();
                }
            }
        }
        map.into_iter().collect()
    };
    let probe = with(Some(b"C"));
    let restored = if cfg!(windows) {
        environment.to_vec()
    } else {
        with(None)
    };
    let processed = |mut environment: Vec<(BString, BString)>| {
        process_environment(&mut environment);
        environment
    };
    let mut environments = vec![environment.to_vec(), restored.clone()];
    if journaled_probes {
        environments.extend([processed(probe), processed(restored)]);
    } else {
        environments.push(probe);
    }
    environments
}

impl PlatformQueries {
    /// Start the queries that the Darwin platform modules run, in each environment
    /// that the session asks them in.
    ///
    /// A later query takes a started result only for an equal key and an equal
    /// program digest, so an unused result changes nothing.
    pub(in crate::configure) fn prefetch(
        &self,
        host: &Arc<dyn Host>,
        warm_replay: bool,
        journaled_probes: bool,
    ) {
        let cwd = host.initial_cwd();
        let Ok(mut pending) = self.1.0.lock() else {
            return;
        };
        for env in query_environments(&host.env_all(), journaled_probes) {
            for (program, args, stderr, receipt) in [
                (
                    "xcode-select",
                    ["-print-path"].as_slice(),
                    Output::Capture,
                    false,
                ),
                (
                    "sysctl",
                    &["-q", "hw.optional.arm64"],
                    Output::Capture,
                    true,
                ),
                ("xcrun", &["--show-sdk-path"], Output::Capture, false),
                ("sw_vers", &["-productVersion"], Output::Inherit, true),
                ("brew", &["--prefix"], Output::Inherit, false),
                ("/usr/bin/uname", &["-r"], Output::Null, true),
                ("/usr/bin/uname", &["-m"], Output::Null, false),
            ] {
                if warm_replay && receipt {
                    continue;
                }
                let request = RunRequest {
                    pipeline: vec![CommandSpec {
                        program: program.into(),
                        args: args.iter().map(|&arg| arg.into()).collect(),
                    }],
                    cwd: cwd.clone(),
                    env: env.clone(),
                    stdin: Input::Inherit,
                    stdout: Output::Capture,
                    stderr,
                    timeout: None,
                    tee: false,
                    default_error_mode: false,
                };
                let Some(key) = query(host.as_ref(), &request).filter(|key| !key.is_absent())
                else {
                    continue;
                };
                if pending.iter().any(|(started, _)| *started == key) {
                    continue;
                }
                let worker = Arc::clone(host);
                let digests = self.3.clone();
                let started = key.clone();
                if let Ok(handle) = std::thread::Builder::new()
                    .name("rcmake-platform-query".into())
                    .spawn(move || {
                        launch_observed(digests.as_deref(), worker.as_ref(), &started, &request)
                    })
                {
                    pending.push((key, handle));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(BString, BString)> {
        items
            .iter()
            .map(|&(name, value)| (name.into(), value.into()))
            .collect()
    }

    #[test]
    fn query_environments_follow_the_cmake_locale_changes() {
        let start = pairs(&[("HOME", "/home"), ("LANG", "en_US.UTF-8"), ("PWD", "/work")]);
        let probe = pairs(&[
            ("HOME", "/home"),
            ("LANG", "C"),
            ("LC_ALL", "C"),
            ("LC_MESSAGES", "C"),
        ]);
        let restored = if cfg!(windows) {
            start.clone()
        } else {
            pairs(&[
                ("HOME", "/home"),
                ("LANG", "en_US.UTF-8"),
                ("LC_ALL", ""),
                ("LC_MESSAGES", ""),
                ("PWD", "/work"),
            ])
        };
        let mut restored_processed = restored.clone();
        process_environment(&mut restored_processed);

        assert_eq!(
            query_environments(&start, true),
            vec![
                start.clone(),
                restored.clone(),
                probe.clone(),
                restored_processed
            ]
        );
        let mut probe_complete = probe;
        probe_complete.push(("PWD".into(), "/work".into()));
        assert_eq!(
            query_environments(&start, false),
            vec![start, restored, probe_complete]
        );
    }
}

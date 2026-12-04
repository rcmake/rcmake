// SPDX-License-Identifier: MIT OR Apache-2.0

//! Start the Darwin platform queries when a configure session starts.
//!
//! `Darwin-Initialize.cmake` and `Darwin.cmake` run these queries in sequence
//! in every configure. A started query runs once for each environment in
//! which the session asks it. The module uses its result only for an equal query key
//! (the same program, earlier `PATH` misses, arguments, environment, and error
//! stream), an unchanged executable, and an unchanged platform state. Otherwise the
//! module runs its own query.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use wefti_host::{CommandSpec, Host, Input, Output, RunRequest};
use wefti_store::{Digest, TraceMemo};

use super::{
    CrossTree, ObservedLaunch, PlatformQueries, Query, launch_observed, program_digest, query,
    shared,
};

type Started = (Query, Option<RunRequest>, JoinHandle<ObservedLaunch>);

/// Queries that started before the platform modules reached them.
#[derive(Default)]
pub(super) struct Prefetched(Mutex<Vec<Started>>);

impl Prefetched {
    /// Wait for a started query with the same key and matching executable digest.
    pub(super) fn take(
        &self,
        key: &Query,
        expected_program: Digest,
        request: &RunRequest,
    ) -> Option<ObservedLaunch> {
        let handle = {
            let mut pending = self.0.lock().ok()?;
            let index = pending.iter().position(|(started, exact, _)| {
                started == key
                    && exact.as_ref().is_none_or(|prediction| {
                        request.timeout.is_none()
                            && prediction.pipeline == request.pipeline
                            && prediction.cwd == request.cwd
                            && prediction.env == request.env
                    })
            })?;
            pending.swap_remove(index).2
        };
        handle
            .join()
            .ok()
            .filter(|observed| observed.program_digest == Some(expected_program))
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn push_completed(&self, key: Query, observed: ObservedLaunch) {
        if let Ok(mut pending) = self.0.lock() {
            pending.push((key, None, std::thread::spawn(move || observed)));
        }
    }
}

impl Drop for Prefetched {
    fn drop(&mut self) {
        // A poisoned lock still gives its workers, so none outlives the session.
        let pending = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        for (_, _, handle) in pending.drain(..) {
            let _ = handle.join();
        }
    }
}

impl PlatformQueries {
    /// Start the default SDK query as soon as the configure session exists.
    pub(in crate::configure) fn prefetch_sdk(&self, host: &Arc<dyn Host>) {
        self.prefetch_matching(host, false, true);
    }

    /// Start the Darwin platform queries and the restored-locale Homebrew query.
    ///
    /// A later query takes a started result only for an equal key and an equal
    /// program digest, so an unused result changes nothing.
    pub(in crate::configure) fn prefetch(&self, host: &Arc<dyn Host>, warm_replay: bool) {
        self.prefetch_matching(host, warm_replay, false);
    }

    fn prefetch_matching(&self, host: &Arc<dyn Host>, warm_replay: bool, sdk_only: bool) {
        if super::remote_objects_configured(host.as_ref()) {
            // The session checks remote facts when the requesting module runs.
            return;
        }
        let cwd = host.initial_cwd();
        let Ok(mut pending) = self.1.0.lock() else {
            return;
        };
        let mut env = host.env_all();
        env.sort_unstable();
        // The probe runtime does not exist yet, so read the cross-tree facts with a
        // read-only handle. The module takes such a result only if the facts of its
        // session are active.
        let facts = self
            .3
            .as_ref()
            .and_then(|memo| CrossTree::detached_reader(Arc::clone(host), Arc::clone(memo)));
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
            if (warm_replay && receipt) || (sdk_only && program != "xcrun") {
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
                timeout: Some(std::time::Duration::from_secs(60)),
                tee: false,
                default_error_mode: false,
            };
            if program == "brew" {
                let mut restored = request.clone();
                // CMake restores absent compiler-ID locale variables to empty values.
                for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
                    if !restored.env.iter().any(|(key, _)| key == name) {
                        restored.env.push((name.into(), Default::default()));
                    }
                }
                restored
                    .env
                    .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                self.start_query(host, &mut pending, facts.as_ref(), restored);
            }
            self.start_query(host, &mut pending, facts.as_ref(), request);
        }
    }

    fn start_query(
        &self,
        host: &Arc<dyn Host>,
        pending: &mut Vec<Started>,
        facts: Option<&CrossTree>,
        request: RunRequest,
    ) {
        let Some(key) = query(host.as_ref(), &request).filter(|key| !key.is_absent()) else {
            return;
        };
        if !known_program(host.as_ref(), &key.program) {
            return;
        }
        if pending.iter().any(|(started, _, _)| *started == key) {
            return;
        }
        if self.2.is_some()
            && let Ok(executable) = program_digest(self.memo(), host.as_ref(), &key.program)
            && self
                .replay(host.as_ref(), &key, executable, &request)
                .is_some()
        {
            return;
        }
        let exact = (key.program == Path::new("/usr/bin/xcrun")
            && matches!(key.args.as_slice(), [flag] if flag == "--show-sdk-path"))
        .then(|| request.clone());
        let worker = Arc::clone(host);
        let digests = self.3.clone();
        let started = key.clone();
        let facts = facts.cloned();
        if let Ok(handle) = std::thread::Builder::new()
            .name("wefti-platform-query".into())
            .spawn(move || {
                stored_or_launch(
                    digests.as_deref(),
                    worker.as_ref(),
                    facts.as_ref(),
                    &started,
                    &request,
                )
            })
        {
            pending.push((key, exact, handle));
        }
    }
}

/// Return the cross-tree fact of `key`, or run the query.
fn stored_or_launch(
    digests: Option<&TraceMemo>,
    host: &dyn Host,
    facts: Option<&CrossTree>,
    key: &Query,
    request: &RunRequest,
) -> ObservedLaunch {
    if let Some(facts) = facts
        && let Ok(executable) = program_digest(digests, host, &key.program)
        && let Some((output, state)) = shared::stored(facts, host, key, executable, request)
    {
        return ObservedLaunch {
            output: Ok(output),
            program_digest: Some(executable),
            state_digest: Some(state),
            stored: true,
        };
    }
    launch_observed(digests, host, key, request)
}

const HOMEBREW_LAUNCHERS: &[&str] = &[
    "/opt/homebrew/bin/brew",
    "/usr/local/bin/brew",
    "/usr/local/Homebrew/bin/brew",
];
const HOMEBREW_SCRIPTS: &[&str] = &[
    "/opt/homebrew/Library/Homebrew/brew.sh",
    "/usr/local/Homebrew/Library/Homebrew/brew.sh",
];

/// Return `true` when `selected` is a Homebrew launcher at a standard prefix that
/// resolves to a launcher or to the Homebrew script.
pub(super) fn is_homebrew_launcher(host: &dyn Host, selected: &Path) -> bool {
    let contains = |paths: &[&str], path: &Path| paths.iter().any(|&item| path == Path::new(item));
    contains(HOMEBREW_LAUNCHERS, selected)
        && host.canonicalize(selected).is_ok_and(|canonical| {
            contains(HOMEBREW_LAUNCHERS, &canonical) || contains(HOMEBREW_SCRIPTS, &canonical)
        })
}

fn known_program(host: &dyn Host, selected: &Path) -> bool {
    const SYSTEM_PROGRAMS: &[&str] = &[
        "/usr/bin/xcode-select",
        "/usr/sbin/sysctl",
        "/usr/bin/xcrun",
        "/usr/bin/sw_vers",
        "/usr/bin/uname",
    ];
    let contains = |paths: &[&str], path: &Path| paths.iter().any(|&item| path == Path::new(item));
    let homebrew = contains(HOMEBREW_LAUNCHERS, selected);
    if !homebrew && !contains(SYSTEM_PROGRAMS, selected) {
        return false;
    }
    host.canonicalize(selected).is_ok_and(|canonical| {
        if homebrew {
            contains(HOMEBREW_LAUNCHERS, &canonical) || contains(HOMEBREW_SCRIPTS, &canonical)
        } else {
            canonical == selected
        }
    })
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use wefti_host::{HostError, HostResult, ProcessResult, PureHost, RunOutput};
    use wefti_store::file_digest;

    #[test]
    fn sdk_prefetch_requires_the_original_argv_cwd_and_environment() -> HostResult<()> {
        let host = Arc::new(PureHost::default());
        let program = Path::new("/usr/bin/xcrun");
        let sdk = Path::new("/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk");
        host.seed_file(program, b"xcrun")?;
        host.set_permissions(program, 0o755)?;
        host.create_dir_all(sdk)?;
        host.env_set(b"PATH", Some(b"/usr/bin"));
        host.set_command_handler(move |_, _, _| {
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: format!("{}\n", sdk.display()).into_bytes(),
                stderr: Vec::new(),
            })
        })?;
        let queries = PlatformQueries::default();
        let live: Arc<dyn Host> = host.clone();
        queries.prefetch_sdk(&live);
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "xcrun".into(),
                args: vec!["--show-sdk-path".into()],
            }],
            cwd: host.initial_cwd(),
            env: host.env_all(),
            stdin: Input::Inherit,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: None,
            tee: false,
            default_error_mode: false,
        };
        let key = query(host.as_ref(), &request)
            .ok_or_else(|| HostError::unsupported("Expected the SDK query key."))?;
        let digest = file_digest(host.as_ref(), program)?;
        let mut changed_env = request.clone();
        changed_env.env.push(("CC".into(), "/usr/bin/cc".into()));
        let changed_cwd = RunRequest {
            cwd: "/other".into(),
            ..request.clone()
        };
        let changed_argv = RunRequest {
            pipeline: vec![CommandSpec {
                program: "/usr/bin/xcrun".into(),
                args: vec!["--show-sdk-path".into()],
            }],
            ..request.clone()
        };
        for changed in [&changed_env, &changed_cwd, &changed_argv] {
            assert!(queries.1.take(&key, digest, changed).is_none());
        }
        let observed = queries
            .1
            .take(&key, digest, &request)
            .ok_or_else(|| HostError::unsupported("Expected the prefetched SDK result."))?;
        assert_eq!(observed.output?.results, [ProcessResult::Exited(0)]);
        Ok(())
    }

    #[test]
    fn path_shadowed_homebrew_is_not_prefetched() -> HostResult<()> {
        let host = Arc::new(PureHost::default());
        for brew in ["/tmp/shadow/bin/brew", "/opt/homebrew/bin/brew"] {
            let brew = Path::new(brew);
            host.seed_file(brew, b"brew")?;
            host.set_permissions(brew, 0o755)?;
        }
        host.env_set(b"PATH", Some(b"/tmp/shadow/bin:/opt/homebrew/bin"));
        let queries = PlatformQueries::default();
        let dyn_host: Arc<dyn Host> = host;
        queries.prefetch(&dyn_host, false);
        assert!(queries.1.0.lock().expect("pending queries").is_empty());
        Ok(())
    }

    #[test]
    fn path_shadowed_homebrew_symlink_is_not_prefetched() -> HostResult<()> {
        let host = Arc::new(PureHost::default());
        let brew = Path::new("/opt/homebrew/bin/brew");
        host.seed_file(brew, b"brew")?;
        host.set_permissions(brew, 0o755)?;
        host.create_dir_all(Path::new("/tmp/shadow/bin"))?;
        host.symlink(brew, Path::new("/tmp/shadow/bin/brew"))?;
        host.env_set(b"PATH", Some(b"/tmp/shadow/bin:/opt/homebrew/bin"));
        let queries = PlatformQueries::default();
        let dyn_host: Arc<dyn Host> = host;
        queries.prefetch(&dyn_host, false);
        assert!(queries.1.0.lock().expect("pending queries").is_empty());
        Ok(())
    }

    #[test]
    fn homebrew_prefetch_covers_restored_empty_locales() -> HostResult<()> {
        let host = Arc::new(PureHost::default());
        let brew = Path::new("/opt/homebrew/bin/brew");
        let script = Path::new("/opt/homebrew/Library/Homebrew/brew.sh");
        host.seed_file(script, b"brew")?;
        host.set_permissions(script, 0o755)?;
        host.create_dir_all(Path::new("/opt/homebrew/bin"))?;
        host.symlink(script, brew)?;
        host.env_set(b"PATH", Some(b"/opt/homebrew/bin"));
        host.env_set(b"LANG", Some(b"en_US.UTF-8"));
        host.set_command_handler(|_, request, _| {
            assert_eq!(request.pipeline[0].program, "/opt/homebrew/bin/brew");
            let empty_locale = |name: &str| {
                request
                    .env
                    .iter()
                    .any(|(key, value)| key == name && value.is_empty())
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: if empty_locale("LC_ALL") && empty_locale("LC_MESSAGES") {
                    b"/opt/homebrew/restored\n".to_vec()
                } else {
                    b"/opt/homebrew/initial\n".to_vec()
                },
                ..RunOutput::default()
            })
        })?;
        let queries = PlatformQueries::default();
        let dyn_host: Arc<dyn Host> = host.clone();
        queries.prefetch(&dyn_host, false);

        let digest = file_digest(host.as_ref(), brew)
            .map_err(|err| HostError::unsupported(err.to_string()))?;
        let mut request = RunRequest {
            pipeline: vec![CommandSpec {
                program: "brew".into(),
                args: vec!["--prefix".into()],
            }],
            cwd: host.initial_cwd(),
            env: host.env_all(),
            stdin: Input::Inherit,
            stdout: Output::Capture,
            stderr: Output::Inherit,
            timeout: None,
            tee: false,
            default_error_mode: false,
        };
        let take = |request: &RunRequest| -> HostResult<Vec<u8>> {
            let key = query(host.as_ref(), request)
                .ok_or_else(|| HostError::unsupported("Expected a Homebrew query key."))?;
            let observed = queries
                .1
                .take(&key, digest, request)
                .ok_or_else(|| HostError::unsupported("Expected a prefetched Homebrew result."))?;
            Ok(observed.output?.stdout)
        };
        assert_eq!(take(&request)?, b"/opt/homebrew/initial\n");
        host.env_set(b"LC_ALL", Some(b""));
        host.env_set(b"LC_MESSAGES", Some(b""));
        request.env = host.env_all();
        assert_eq!(take(&request)?, b"/opt/homebrew/restored\n");
        Ok(())
    }
}

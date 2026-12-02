use std::{collections::BTreeMap, time::Duration};

use wefti_base::{BString, ByteSlice, truth};
use wefti_host::{
    CommandSpec, Host, Input, Output, ProcessResult, RunRequest,
    path::{from_native, to_native},
};
use wefti_model::{ProjectModel, Target, TargetKind};

use super::{InstallAction, InstallActionKind, definition};

/// The strip tools of one install lowering session.
pub(super) struct Tools<'a> {
    host: Option<&'a dyn Host>,
    /// The `strip -u -r` probe results of this session, for each probe key.
    /// A probe that did not run to an exit is not kept.
    apple_syntax: BTreeMap<ProbeKey, bool>,
}

impl<'a> Tools<'a> {
    pub(super) fn new(host: Option<&'a dyn Host>) -> Self {
        Self {
            host: host.filter(|host| host.system().sysname == b"Darwin"),
            apple_syntax: BTreeMap::new(),
        }
    }

    pub(super) fn action(
        &mut self,
        model: &ProjectModel,
        target: &Target,
        action: &InstallAction,
        name: BString,
    ) -> Option<InstallAction> {
        if !matches!(
            target.kind,
            TargetKind::Executable | TargetKind::SharedLibrary | TargetKind::ModuleLibrary
        ) {
            return None;
        }
        let program = definition(model, target.dir, b"CMAKE_STRIP")
            .filter(|program| !truth::is_off(program))?;
        let mut flags = Vec::new();
        if super::super::is_darwin(model, target.dir) {
            if target.kind != TargetKind::Executable {
                flags.push("-x".into());
            } else if let Some(host) = self.host
                && self.uses_apple_syntax(host, program)
            {
                flags.extend(["-u".into(), "-r".into()]);
            }
        }
        Some(InstallAction {
            kind: InstallActionKind::Strip {
                program: program.clone(),
                flags,
                name,
            },
            ..action.clone()
        })
    }

    /// Return whether `program` uses the Apple `strip` syntax, from the
    /// session cache when this session already probed an equal key.
    fn uses_apple_syntax(&mut self, host: &dyn Host, program: &BString) -> bool {
        let key = probe_key(host, program);
        if let Some(&found) = self.apple_syntax.get(&key) {
            return found;
        }
        let Some(found) = apple_strip(host, program) else {
            return false;
        };
        self.apple_syntax.insert(key, found);
        found
    }
}

/// The cache key of one `strip -u -r` probe: the inputs that can change the
/// result.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ProbeKey {
    /// The `CMAKE_STRIP` value.
    program: BString,
    /// The working directory of the probe, only when it can change the result.
    cwd: Option<BString>,
    /// The `PATH` value, which selects a relative program.
    path: Option<BString>,
}

/// Return the probe key of `program`.
///
/// As CMake, the probe runs in the initial working directory of the process
/// (`host.initial_cwd()`), not in a binary directory. `strip -u -r` takes no
/// file operand, so the working directory can change the result only through
/// program lookup: a relative program or a relative `PATH` entry. The other
/// environment variables are the same for all probes of one session, because
/// each probe uses `host.env_all()`.
fn probe_key(host: &dyn Host, program: &BString) -> ProbeKey {
    let path = host.env_get(b"PATH");
    let cwd_relevant = !to_native(program).is_absolute()
        || path.as_ref().is_some_and(|path| {
            std::env::split_paths(to_native(path).as_os_str()).any(|entry| !entry.is_absolute())
        });
    ProbeKey {
        program: program.clone(),
        cwd: cwd_relevant.then(|| from_native(&host.initial_cwd())),
        path,
    }
}

/// Run `strip -u -r` in the initial working directory and return whether the
/// output is the Apple `strip` error for a missing file operand. Return `None`
/// when the process did not start or did not exit normally.
fn apple_strip(host: &dyn Host, program: &BString) -> Option<bool> {
    let output = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.clone(),
                    args: vec!["-u".into(), "-r".into()],
                }],
                cwd: host.initial_cwd(),
                env: host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(Duration::from_secs(5)),
                tee: false,
                default_error_mode: false,
            },
            4096,
        )
        .ok()?;
    let [ProcessResult::Exited(code)] = output.results.as_slice() else {
        return None;
    };
    Some(
        *code != 0
            && output.stderr.starts_with(b"fatal error: /")
            && output
                .stderr
                .contains_str(b"/usr/bin/strip: no files specified"),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use wefti_host::{HostError, PureHost, RunOutput};

    use super::*;

    /// Return a host whose `strip` gives the Apple error when `apple` is
    /// true, count the probes in `runs`, and keep each probe directory in
    /// `dirs`.
    fn host_in(
        cwd: &str,
        apple: bool,
        runs: &Arc<AtomicUsize>,
        dirs: &Arc<Mutex<Vec<PathBuf>>>,
    ) -> Result<PureHost, HostError> {
        let host = PureHost::new(cwd.into(), "/bin/wefti".into());
        let runs = Arc::clone(runs);
        let dirs = Arc::clone(dirs);
        host.set_command_handler(move |_, request, _| {
            runs.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut dirs) = dirs.lock() {
                dirs.push(request.cwd.clone());
            }
            let stderr: &[u8] = if apple {
                b"fatal error: /usr/bin/strip: no files specified\n"
            } else {
                b"usage: strip [options] file\n"
            };
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(1)],
                stdout: Vec::new(),
                stderr: stderr.into(),
            })
        })?;
        Ok(host)
    }

    fn host(apple: bool, runs: &Arc<AtomicUsize>) -> Result<PureHost, HostError> {
        host_in("/work", apple, runs, &Arc::default())
    }

    #[test]
    fn strip_probe_cache_belongs_to_one_session() -> Result<(), Box<dyn std::error::Error>> {
        let program = BString::from("/usr/bin/strip");
        let apple_runs = Arc::new(AtomicUsize::new(0));
        let other_runs = Arc::new(AtomicUsize::new(0));
        let apple = host(true, &apple_runs)?;
        let other = host(false, &other_runs)?;
        // Two sessions with the same program path and opposite probe results,
        // used in turn, never take a result from each other.
        for _ in 0..2 {
            let mut apple_session = Tools::new(None);
            let mut other_session = Tools::new(None);
            for _ in 0..2 {
                assert!(apple_session.uses_apple_syntax(&apple, &program));
                assert!(!other_session.uses_apple_syntax(&other, &program));
            }
        }
        assert_eq!(apple_runs.load(Ordering::SeqCst), 2);
        assert_eq!(other_runs.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn strip_probe_runs_in_the_initial_working_directory() -> Result<(), Box<dyn std::error::Error>>
    {
        let runs = Arc::new(AtomicUsize::new(0));
        let dirs = Arc::new(Mutex::new(Vec::new()));
        let host = host_in("/home/user/project", true, &runs, &dirs)?;
        host.env_set(b"PATH", Some(b"/usr/bin:/bin"));
        let mut session = Tools::new(None);
        for program in ["/usr/bin/strip", "strip"] {
            assert!(session.uses_apple_syntax(&host, &BString::from(program)));
        }
        let dirs = dirs.lock().map_err(|_| "lock")?.clone();
        assert_eq!(dirs, [host.initial_cwd(), host.initial_cwd()]);
        assert_eq!(
            dirs.first().map(PathBuf::as_path),
            Some(Path::new("/home/user/project"))
        );
        Ok(())
    }

    #[test]
    fn strip_probe_key_holds_the_cwd_only_when_lookup_can_use_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let runs = Arc::new(AtomicUsize::new(0));
        let host = host(true, &runs)?;
        host.env_set(b"PATH", Some(b"/usr/bin:/bin"));
        let absolute = BString::from("/usr/bin/strip");
        let relative = BString::from("strip");
        assert_eq!(probe_key(&host, &absolute).cwd, None);
        assert_eq!(probe_key(&host, &relative).cwd, Some("/work".into()));
        host.env_set(b"PATH", Some(b"/usr/bin:tools"));
        assert_eq!(probe_key(&host, &absolute).cwd, Some("/work".into()));
        assert_eq!(
            probe_key(&host, &absolute).path,
            Some("/usr/bin:tools".into())
        );

        // Each program is probed one time in a session.
        let mut session = Tools::new(None);
        for _ in 0..3 {
            assert!(session.uses_apple_syntax(&host, &absolute));
            assert!(session.uses_apple_syntax(&host, &relative));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn strip_probe_that_does_not_start_is_not_kept() {
        // A host without a command handler cannot start the probe.
        let host = PureHost::default();
        let program = BString::from("/usr/bin/strip");
        let mut session = Tools::new(None);
        assert_eq!(apple_strip(&host, &program), None);
        assert!(!session.uses_apple_syntax(&host, &program));
        assert!(session.apple_syntax.is_empty());
    }
}

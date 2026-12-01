use std::{collections::BTreeMap, time::Duration};

use wefti_base::{BString, ByteSlice, truth};
use wefti_host::{CommandSpec, Host, Input, Output, ProcessResult, RunRequest, path::to_native};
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
                && self.uses_apple_syntax(host, program, &model.dir(target.dir).binary_dir)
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
    fn uses_apple_syntax(&mut self, host: &dyn Host, program: &BString, binary: &[u8]) -> bool {
        let key = probe_key(host, program, binary);
        if let Some(&found) = self.apple_syntax.get(&key) {
            return found;
        }
        let Some(found) = apple_strip(host, program, binary) else {
            return false;
        };
        self.apple_syntax.insert(key, found);
        found
    }
}

/// The cache key of one `strip -u -r` probe: the program and, only when the
/// working directory can change the result, the working directory.
type ProbeKey = (BString, Option<BString>);

/// Return the probe key of `program` in the working directory `binary`.
///
/// `strip -u -r` takes no file operand, so the working directory can change
/// the result only through program lookup. An absolute program with no
/// relative `PATH` entry gives the same result in each directory. The
/// environment is the same for all probes of one session, because each probe
/// uses `host.env_all()`.
fn probe_key(host: &dyn Host, program: &BString, binary: &[u8]) -> ProbeKey {
    let cwd_relevant = !to_native(program).is_absolute()
        || host.env_get(b"PATH").is_some_and(|path| {
            std::env::split_paths(to_native(&path).as_os_str()).any(|entry| !entry.is_absolute())
        });
    (program.clone(), cwd_relevant.then(|| BString::from(binary)))
}

/// Run `strip -u -r` and return whether the output is the Apple `strip`
/// error for a missing file operand. Return `None` when the process did not
/// start or did not exit normally.
fn apple_strip(host: &dyn Host, program: &BString, binary: &[u8]) -> Option<bool> {
    let output = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: program.clone(),
                    args: vec!["-u".into(), "-r".into()],
                }],
                cwd: to_native(binary),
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

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use wefti_host::{HostError, PureHost, RunOutput};

    use super::*;

    /// Return a host whose `strip` gives the Apple error when `apple` is
    /// true, and count the probes in `runs`.
    fn host(apple: bool, runs: &Arc<AtomicUsize>) -> Result<PureHost, HostError> {
        let host = PureHost::default();
        let runs = Arc::clone(runs);
        host.set_command_handler(move |_, _, _| {
            runs.fetch_add(1, Ordering::SeqCst);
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
                assert!(apple_session.uses_apple_syntax(&apple, &program, b"/build"));
                assert!(!other_session.uses_apple_syntax(&other, &program, b"/build"));
            }
            // An absolute program is not probed again in another directory.
            assert!(apple_session.uses_apple_syntax(&apple, &program, b"/build/sub"));
        }
        assert_eq!(apple_runs.load(Ordering::SeqCst), 2);
        assert_eq!(other_runs.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn absolute_strip_probes_once_and_relative_strip_probes_per_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let runs = Arc::new(AtomicUsize::new(0));
        let host = host(true, &runs)?;
        host.env_set(b"PATH", Some(b"/usr/bin:/bin"));
        let absolute = BString::from("/usr/bin/strip");
        let relative = BString::from("strip");
        let mut session = Tools::new(None);
        for dir in [&b"/build/a"[..], b"/build/b", b"/build/a"] {
            assert!(session.uses_apple_syntax(&host, &absolute, dir));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        for dir in [&b"/build/a"[..], b"/build/b", b"/build/a"] {
            assert!(session.uses_apple_syntax(&host, &relative, dir));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn relative_path_entry_keeps_absolute_strip_per_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let runs = Arc::new(AtomicUsize::new(0));
        let host = host(true, &runs)?;
        host.env_set(b"PATH", Some(b"/usr/bin:tools"));
        let absolute = BString::from("/usr/bin/strip");
        let mut session = Tools::new(None);
        assert!(session.uses_apple_syntax(&host, &absolute, b"/build/a"));
        assert!(session.uses_apple_syntax(&host, &absolute, b"/build/b"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn strip_probe_that_does_not_start_is_not_kept() {
        // A host without a command handler cannot start the probe.
        let host = PureHost::default();
        let program = BString::from("/usr/bin/strip");
        let mut session = Tools::new(None);
        assert_eq!(apple_strip(&host, &program, b"/build"), None);
        assert!(!session.uses_apple_syntax(&host, &program, b"/build"));
        assert!(session.apple_syntax.is_empty());
    }
}

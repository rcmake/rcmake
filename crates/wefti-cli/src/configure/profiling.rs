use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wefti_eval::Interp;
use wefti_host::Host;

use crate::options::{Options, extensions::ProfileRequest};
use crate::persona::Persona;
use crate::profile::{self, PhaseTimer, ProfilePhase, ProfileRecorder, Recorder};

use super::Exit;

pub(super) struct Profilers {
    legacy: Option<(Arc<Recorder>, PathBuf)>,
    native: Option<(Arc<ProfileRecorder>, PathBuf)>,
    keep_cache: bool,
}

impl Profilers {
    pub(super) fn new(host: &dyn Host, opts: &Options, build: &Path) -> Self {
        let legacy = opts
            .profile_output
            .as_ref()
            .map(|path| (Arc::new(Recorder::new(host)), path.clone()));
        let native = if opts.persona == Persona::Native && !opts.view {
            opts.extensions
                .profile
                .clone()
                .or_else(|| ProfileRequest::from_env(host))
                .map(|req| {
                    (
                        Arc::new(ProfileRecorder::new()),
                        req.output_directory(build, host),
                    )
                })
        } else {
            None
        };
        let keep_cache = native.is_some() && keep_cache(host, opts);
        Self {
            legacy,
            native,
            keep_cache,
        }
    }

    pub(super) fn observes_commands(&self) -> bool {
        self.legacy.is_some() || (self.native.is_some() && !self.keep_cache)
    }

    pub(super) fn attach(&self, interp: &mut Interp) {
        profile::attach_profilers(
            interp,
            self.legacy.as_ref().map(|(recorder, _)| recorder),
            self.native
                .as_ref()
                .filter(|_| !self.keep_cache)
                .map(|(recorder, _)| recorder),
        );
        if let Some((recorder, _)) = &self.native {
            let recorder = Arc::clone(recorder);
            interp.set_eval_phase_profiler(Arc::new(move |phase, start, end| {
                let phase = match phase {
                    wefti_eval::EvalPhase::Parse => ProfilePhase::Parse,
                    wefti_eval::EvalPhase::Probes => ProfilePhase::Probes,
                    wefti_eval::EvalPhase::JournalEncode => ProfilePhase::JournalEncode,
                };
                recorder.record_phase(phase, start, end);
            }));
        }
    }

    pub(super) fn phases(&self) -> PhaseTimer<'_> {
        PhaseTimer(self.native.as_ref().map(|(recorder, _)| recorder.as_ref()))
    }

    pub(super) fn measure<T>(
        &self,
        host: &dyn Host,
        phase: ProfilePhase,
        run: impl FnOnce() -> T,
    ) -> T {
        self.phases().measure(host, phase, run)
    }

    pub(super) fn measure_listfile<T>(
        &self,
        host: &dyn Host,
        file: &Path,
        run: impl FnOnce() -> T,
    ) -> T {
        let Some((recorder, _)) = &self.native else {
            return run();
        };
        let start = host.monotonic();
        let output = run();
        let elapsed = host.monotonic().saturating_sub(start);
        let file = wefti_host::path::from_native_cmake(file);
        recorder.record(profile::ProfileSample {
            name: &file,
            file: &file,
            start,
            elapsed,
            line: 0,
            depth: 0,
            kind: profile::ProfileKind::ListFile,
        });
        output
    }

    pub(super) fn write(&self, host: &dyn Host, start: Duration) -> Result<(), Exit> {
        let error = |err| Exit::Message(format!("Could not write profiling output: {err}"));
        if let Some((recorder, path)) = &self.legacy {
            recorder.write(host, path).map_err(error)?;
        }
        if let Some((recorder, dir)) = &self.native {
            recorder
                .write(host, dir, host.monotonic().saturating_sub(start))
                .map_err(error)?;
        }
        Ok(())
    }
}

fn keep_cache(host: &dyn Host, opts: &Options) -> bool {
    opts.profile_keep_cache
        || host
            .env_get(b"WEFTI_PROFILE_KEEP_CACHE")
            .is_some_and(|value| value == "1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn keep_cache_environment_disables_only_native_command_observation() {
        let host = PureHost::default();
        let mut opts = Options {
            persona: Persona::Native,
            ..Options::default()
        };
        let build = host.initial_cwd().join("build");
        opts.extensions.profile = Some(ProfileRequest::BuildDefault);
        let profilers = Profilers::new(&host, &opts, &build);
        assert!(profilers.observes_commands());
        assert_eq!(
            super::super::speed::settings(&host, &opts, profilers.observes_commands())
                .0
                .probe_cache,
            wefti_eval::ProbeCacheMode::Off,
        );
        host.env_set(b"WEFTI_PROFILE_KEEP_CACHE", Some(b"0"));
        assert!(Profilers::new(&host, &opts, &build).observes_commands());
        host.env_set(b"WEFTI_PROFILE_KEEP_CACHE", Some(b"1"));
        let profilers = Profilers::new(&host, &opts, &build);
        assert!(!profilers.observes_commands());
        assert!(profilers.phases().0.is_some());
        assert_eq!(
            super::super::speed::settings(&host, &opts, profilers.observes_commands())
                .0
                .probe_cache,
            wefti_eval::ProbeCacheMode::ReadWrite,
        );
        opts.profile_output = Some(build.join("legacy.json"));
        assert!(Profilers::new(&host, &opts, &build).observes_commands());
    }
}

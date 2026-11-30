// SPDX-License-Identifier: MIT OR Apache-2.0

//! Exact-binding receipts for the run step of `try_run`.
//!
//! The key binds the build tree, the executable content, the entries of its
//! directory, the arguments, the environment, the working directory, the output
//! mode, and the operating system build. The certifying run allows the process
//! to read only the system roots and the executable itself. It allows no child
//! process and no write. The executable content and the directory entries must
//! match the key before the certifying runs and after them, so an executable
//! that changes during the runs stores no receipt.

use std::path::Path;
use std::sync::Arc;

use rcmake_eval::Cx;
use rcmake_host::sandbox::SeatbeltProfile;
use rcmake_host::{HostResult, Output, RunOutput, RunRequest, path};
use rcmake_store::{Domain, InputStamp, KeyHasher};

use super::super::active::ProbeRuntime;
use super::super::cache::receipts::{self, ReceiptPlan, ReceiptUse};

/// Run the `try_run` executable through the receipt store.
///
/// Return `None` if receipts are not active, so the caller runs the request live.
pub(super) fn run(
    cx: &Cx<'_>,
    request: &RunRequest,
    artifact: &Path,
    probe_dir: Option<&Path>,
    live: &mut dyn FnMut() -> HostResult<RunOutput>,
) -> Option<HostResult<RunOutput>> {
    run_with_use(cx, request, artifact, probe_dir, live).map(|(output, _)| output)
}

/// Like [`run`], and also report how the request ran.
pub(in crate::configure) fn run_with_use(
    cx: &Cx<'_>,
    request: &RunRequest,
    artifact: &Path,
    probe_dir: Option<&Path>,
    live: &mut dyn FnMut() -> HostResult<RunOutput>,
) -> Option<(HostResult<RunOutput>, ReceiptUse)> {
    if !receipts::active(cx) {
        return None;
    }
    let runtime = cx.session_data::<Arc<ProbeRuntime>>()?;
    let host = runtime.live_host().as_ref();
    let [command] = request.pipeline.as_slice() else {
        return None;
    };
    let executable = host.canonicalize(artifact).ok()?;
    let directory = executable.parent()?.to_path_buf();
    let probe_dir = probe_dir.and_then(|dir| host.canonicalize(dir).ok());
    let build = host.canonicalize(runtime.build_dir()).ok()?;

    let executable_digest = rcmake_store::file_digest(host, &executable).ok()?;
    let directory_digest = rcmake_store::directory_digest(host, &directory).ok()?;
    let mut key = KeyHasher::new(Domain::ConfigureV1);
    key.field(0, b"try_run receipt v2");
    key.field(1, path::from_native(&build).as_slice());
    key.field(2, executable_digest.as_bytes());
    key.field(3, directory_digest.as_bytes());
    // A scratch directory has a new random name in each configure run, so the
    // key names the executable relative to the test project directory.
    match probe_dir
        .as_deref()
        .and_then(|dir| executable.strip_prefix(dir).ok())
    {
        Some(relative) => key.field(4, path::from_native(relative).as_slice()),
        None => key.field(5, path::from_native(&executable).as_slice()),
    }
    for arg in &command.args {
        key.field(6, arg);
    }
    key.field(7, path::from_native(&request.cwd).as_slice());
    key.field(8, receipts::environment_digest(&request.env).as_bytes());
    key.field(9, &[u8::from(request.stderr == Output::SharedWithStdout)]);
    key.field(10, &receipts::timeout_field(request.timeout));
    receipts::add_system(&mut key, host);

    // Output that names the scratch directory changes in each configure run.
    let scratch_name = probe_dir
        .as_deref()
        .and_then(Path::file_name)
        .map(|name| name.as_encoded_bytes().to_vec())
        .filter(|name| name.starts_with(b"TryCompile-"));
    let forbidden: Vec<Vec<u8>> = probe_dir
        .iter()
        .map(|dir| path::from_native(dir).to_vec())
        .chain(scratch_name)
        .chain([command.program.to_vec()])
        .collect();
    receipts::run(
        cx,
        key.finish(),
        request,
        |_| {
            let mut profile = SeatbeltProfile::new();
            profile.allow_exec(&executable).ok()?;
            profile.allow_list(&directory).ok()?;
            Some(ReceiptPlan {
                stamps: Vec::new(),
                checks: vec![
                    InputStamp::FileHash {
                        path: executable.clone(),
                        digest: executable_digest,
                    },
                    InputStamp::DirEntries {
                        path: directory.clone(),
                        digest: directory_digest,
                    },
                ],
                profile,
                forbidden,
            })
        },
        live,
    )
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::cell::Cell;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use rcmake_base::BString;
    use rcmake_eval::{Interp, InterpConfig, ProbeCacheMode, RunMode, Services};
    use rcmake_host::sandbox::{SandboxAvailability, availability};
    use rcmake_host::{
        CommandSpec, Host, HostResult, Input, NativeHost, Output, ProcessResult, RunOutput,
        RunRequest, WriteMode, path,
    };

    use super::super::super::active::ProbeRuntime;
    use super::ReceiptUse;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct Session {
        host: Arc<NativeHost>,
        interp: Interp,
        dir: PathBuf,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = self.host.remove_dir_all(&self.dir);
        }
    }

    fn session(name: &str) -> Result<Option<Session>, Box<dyn std::error::Error>> {
        let host = Arc::new(NativeHost::new()?);
        if availability(host.as_ref()) == SandboxAvailability::Unavailable {
            return Ok(None);
        }
        let base = host.canonicalize(&std::env::temp_dir())?;
        let dir = base.join(format!("rcmake-tryrun-{name}-{}", host.system().pid));
        let _ = host.remove_dir_all(&dir);
        host.create_dir_all(&dir.join("build"))?;
        let dir = host.canonicalize(&dir)?;
        host.env_set(
            b"RCMAKE_PROBE_CACHE_DIR",
            Some(&path::from_native(&dir.join("store"))),
        );
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::ReadWrite;
        let runtime = ProbeRuntime::new(host.clone(), &dir, &dir.join("build"), &services, None)
            .ok_or("no probe runtime")?;
        let mut interp = Interp::new(
            InterpConfig::new(
                host.clone(),
                RunMode::Script,
                "/share/cmake",
                "/bin/cmake",
                dir.clone(),
            ),
            crate::register_all,
        );
        interp.add_session_data(Arc::new(runtime));
        Ok(Some(Session { host, interp, dir }))
    }

    impl Session {
        /// Build `source` as `<scratch>/cmTC_00001`, like a `try_run` test project.
        fn build(&self, scratch: &str, compiler: &str, source: &str) -> Option<PathBuf> {
            let dir = self.dir.join("build/CMakeFiles/CMakeScratch").join(scratch);
            self.host.create_dir_all(&dir).ok()?;
            let file = dir.join(if compiler.ends_with("++") {
                "src.cxx"
            } else {
                "src.c"
            });
            self.host
                .write(&file, source.as_bytes(), WriteMode::Truncate)
                .ok()?;
            let program = dir.join("cmTC_00001");
            let output = self
                .host
                .run_bounded(
                    &RunRequest {
                        pipeline: vec![CommandSpec {
                            program: compiler.into(),
                            args: vec![
                                "-O2".into(),
                                "-o".into(),
                                path::from_native(&program),
                                path::from_native(&file),
                            ],
                        }],
                        cwd: dir.clone(),
                        env: self.host.env_all(),
                        stdin: Input::Null,
                        stdout: Output::Capture,
                        stderr: Output::Capture,
                        timeout: Some(Duration::from_secs(120)),
                        tee: false,
                        default_error_mode: false,
                    },
                    1 << 20,
                )
                .ok()?;
            (output.results == [ProcessResult::Exited(0)]).then_some(program)
        }

        fn request(&self, program: &Path, args: &[&str]) -> RunRequest {
            RunRequest {
                pipeline: vec![CommandSpec {
                    program: path::from_native(program),
                    args: args.iter().map(|arg| BString::from(*arg)).collect(),
                }],
                cwd: self.dir.join("build"),
                env: self.host.env_all(),
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::SharedWithStdout,
                timeout: Some(Duration::from_secs(120)),
                tee: false,
                default_error_mode: false,
            }
        }

        /// Run like `try_run`, and count the live runs.
        fn run(
            &mut self,
            request: &RunRequest,
            live_runs: &Cell<usize>,
        ) -> (RunOutput, ReceiptUse) {
            let host = Arc::clone(&self.host);
            let mut live = || -> HostResult<RunOutput> {
                live_runs.set(live_runs.get() + 1);
                host.run(request, &mut |_, _| {})
            };
            let [command] = request.pipeline.as_slice() else {
                return (RunOutput::default(), ReceiptUse::Live);
            };
            let artifact = path::to_native(&command.program);
            let probe_dir = artifact.parent().map(Path::to_path_buf);
            let cx = self.interp.cx();
            match super::run_with_use(&cx, request, &artifact, probe_dir.as_deref(), &mut live) {
                Some((output, used)) => (output.unwrap_or_default(), used),
                None => (RunOutput::default(), ReceiptUse::Live),
            }
        }
    }

    const ERRC: &str = "#include <cerrno>\n#include <iostream>\n#include <system_error>\n\
        static std::string m(int e){return std::make_error_code(static_cast<std::errc>(e)).message();}\n\
        int main(){std::cout<<m(ENOENT)<<';'<<m(EISDIR)<<';'<<m(EINVAL)<<';'<<m(EACCES);return 0;}\n";

    #[test]
    fn pure_try_run_replays_with_no_process_and_misses_on_changes() -> TestResult {
        let Some(mut session) = session("pure")? else {
            return Ok(());
        };
        let Some(program) = session.build("TryCompile-aaaaaa", "/usr/bin/c++", ERRC) else {
            return Ok(());
        };
        let request = session.request(&program, &[]);
        let expected = session.host.run_bounded(&request, 1 << 20)?;
        let runs = Cell::new(0);

        let (first, used) = session.run(&request, &runs);
        assert_eq!((used, runs.get()), (ReceiptUse::Recorded, 1));
        assert_eq!(first, expected);
        let (second, used) = session.run(&request, &runs);
        assert_eq!((used, runs.get()), (ReceiptUse::Replayed, 1));
        assert_eq!(second, expected);

        // The same executable in a new scratch directory still replays.
        let moved = session
            .build("TryCompile-bbbbbb", "/usr/bin/c++", ERRC)
            .ok_or("cannot build")?;
        let moved_request = session.request(&moved, &[]);
        let (third, used) = session.run(&moved_request, &runs);
        if session
            .host
            .read(&moved, rcmake_host::ReadRange::All { limit: 1 << 24 })?
            == session
                .host
                .read(&program, rcmake_host::ReadRange::All { limit: 1 << 24 })?
        {
            assert_eq!((used, runs.get()), (ReceiptUse::Replayed, 1));
        }
        assert_eq!(third, expected);

        // Other arguments, another environment, or another executable miss.
        let with_args = session.request(&program, &["x"]);
        assert_eq!(session.run(&with_args, &runs).1, ReceiptUse::Recorded);
        let mut with_env = request.clone();
        with_env
            .env
            .push(("RCMAKE_RECEIPT_TEST".into(), "1".into()));
        assert_eq!(session.run(&with_env, &runs).1, ReceiptUse::Recorded);
        let changed = session
            .build(
                "TryCompile-aaaaaa",
                "/usr/bin/cc",
                "#include <stdio.h>\nint main(void){puts(\"changed\");return 0;}\n",
            )
            .ok_or("cannot build")?;
        let (fourth, used) = session.run(&session.request(&changed, &[]), &runs);
        assert_eq!(used, ReceiptUse::Recorded);
        assert_eq!(fourth.stdout, b"changed\n");
        Ok(())
    }

    #[test]
    fn t39_try_run_reading_an_external_file_runs_live_and_stores_no_receipt() -> TestResult {
        let Some(mut session) = session("t39")? else {
            return Ok(());
        };
        let external = session.dir.join("external.txt");
        session.host.write(&external, b"one", WriteMode::Truncate)?;
        let source = format!(
            "#include <stdio.h>\nint main(void){{FILE*f=fopen(\"{}\",\"r\");\
             if(!f){{puts(\"absent\");return 0;}}char b[64];size_t n=fread(b,1,63,f);\
             b[n]=0;fputs(b,stdout);return 0;}}\n",
            external.display()
        );
        let Some(program) = session.build("TryCompile-cccccc", "/usr/bin/cc", &source) else {
            return Ok(());
        };
        let request = session.request(&program, &[]);
        let runs = Cell::new(0);
        let (first, used) = session.run(&request, &runs);
        // The sandboxed run was denied. The live run gives the file content.
        assert_eq!(
            (first.stdout.as_slice(), used),
            (&b"one"[..], ReceiptUse::Recorded)
        );
        session.host.write(&external, b"two", WriteMode::Truncate)?;
        let (second, used) = session.run(&request, &runs);
        assert_eq!(
            (second.stdout.as_slice(), used),
            (&b"two"[..], ReceiptUse::Declined)
        );
        assert_eq!(runs.get(), 2);
        Ok(())
    }

    #[test]
    fn try_run_output_with_the_scratch_name_is_never_replayed() -> TestResult {
        let Some(mut session) = session("argv")? else {
            return Ok(());
        };
        let Some(program) = session.build(
            "TryCompile-dddddd",
            "/usr/bin/cc",
            "#include <stdio.h>\nint main(int c,char**v){puts(v[0]);return 0;}\n",
        ) else {
            return Ok(());
        };
        let request = session.request(&program, &[]);
        let runs = Cell::new(0);
        assert_eq!(session.run(&request, &runs).1, ReceiptUse::Recorded);
        assert_eq!(session.run(&request, &runs).1, ReceiptUse::Declined);
        Ok(())
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rcmake_base::BString;
use rcmake_eval::{Interp, InterpConfig, ProbeCacheMode, RunMode, Services};
use rcmake_host::{
    Host, HostResult, ProcessResult, PureHost, ReadRange, RunOutput, SystemInfo, WriteMode,
};

use super::super::super::try_compile::active::ProbeRuntime;
use super::{
    git_arguments_admitted, installation_prefix, is_python_name, python_arguments_admitted,
    python_environment_admitted, python_name_chains, python_snippet_admitted, python_version,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// What a simulated program prints. The last argument is the profile text of
/// a sandboxed run, or `None` for a live run.
type Behavior = dyn Fn(&PureHost, &str, &[BString], Option<&str>) -> RunOutput + Send + Sync;

/// What a simulated program prints, from its working directory and environment.
/// The last argument is `true` for a sandboxed run.
type RequestBehavior = dyn Fn(&rcmake_host::RunRequest, bool) -> RunOutput + Send + Sync;

/// A [`Behavior`] that also sees the request.
type FullBehavior = dyn Fn(&PureHost, &str, &[BString], Option<&str>, &rcmake_host::RunRequest) -> RunOutput
    + Send
    + Sync;

/// The working directories of the sandboxed runs.
type SandboxDirs = Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>;

struct Fixture {
    host: Arc<PureHost>,
    interp: Interp,
    live: Arc<AtomicUsize>,
    sandboxed: Arc<AtomicUsize>,
    /// Live runs that kept an inherited standard error.
    inherited: Arc<AtomicUsize>,
}

fn ok(stdout: &[u8]) -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Exited(0)],
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    }
}

fn killed() -> RunOutput {
    RunOutput {
        results: vec![ProcessResult::Signaled(9)],
        ..RunOutput::default()
    }
}

impl Fixture {
    fn new(behavior: Arc<Behavior>) -> HostResult<Self> {
        Self::with(behavior, true, "Darwin")
    }

    fn seeing_requests(behavior: Arc<RequestBehavior>) -> HostResult<Self> {
        Self::build(
            Arc::new(move |_, _, _, sandbox, request| behavior(request, sandbox.is_some())),
            true,
            "Darwin",
        )
    }

    fn with(behavior: Arc<Behavior>, native_cache: bool, sysname: &str) -> HostResult<Self> {
        Self::build(
            Arc::new(move |host, program, args, sandbox, _| behavior(host, program, args, sandbox)),
            native_cache,
            sysname,
        )
    }

    fn build(behavior: Arc<FullBehavior>, native_cache: bool, sysname: &str) -> HostResult<Self> {
        let host = Arc::new(PureHost::default());
        host.set_system(SystemInfo {
            sysname: sysname.into(),
            release: "27.0.0".into(),
            version: "Darwin Kernel Version 27.0.0".into(),
            machine: "arm64".into(),
            hostname: "test".into(),
            cpu_count: 4,
            physical_cpu_count: 0,
            total_memory: 16 << 30,
            pid: 1,
        })?;
        host.seed_file(Path::new("/usr/bin/sandbox-exec"), b"launcher")?;
        host.set_permissions(Path::new("/usr/bin/sandbox-exec"), 0o755)?;
        host.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/store"));
        host.env_set(b"HOME", Some(b"/home/user"));
        host.env_set(
            b"PATH",
            Some(b"/opt/py/3.12.1/bin:/opt/git/2.50.0/bin:/opt/tools:/usr/bin:/bin"),
        );
        let live = Arc::new(AtomicUsize::new(0));
        let sandboxed = Arc::new(AtomicUsize::new(0));
        let inherited = Arc::new(AtomicUsize::new(0));
        let (live_count, sandbox_count) = (Arc::clone(&live), Arc::clone(&sandboxed));
        let inherited_count = Arc::clone(&inherited);
        host.set_command_handler(move |host, request, _| {
            let Some(command) = request.pipeline.first() else {
                return Ok(RunOutput::default());
            };
            if command.program == "/usr/bin/sandbox-exec" {
                sandbox_count.fetch_add(1, Ordering::Relaxed);
                // The certifying run never inherits a stream or reads input.
                assert_ne!(request.stderr, rcmake_host::Output::Inherit);
                assert_eq!(request.stdin, rcmake_host::Input::Null);
                let [flag, profile, separator, program, args @ ..] = command.args.as_slice() else {
                    return Ok(killed());
                };
                assert_eq!(flag, "-p");
                assert_eq!(separator, "--");
                let profile = std::str::from_utf8(profile).unwrap_or_default();
                let program = std::str::from_utf8(program).unwrap_or_default();
                return Ok(behavior(host, program, args, Some(profile), request));
            }
            live_count.fetch_add(1, Ordering::Relaxed);
            if request.stderr == rcmake_host::Output::Inherit {
                inherited_count.fetch_add(1, Ordering::Relaxed);
            }
            let program = std::str::from_utf8(&command.program).unwrap_or_default();
            Ok(behavior(host, program, &command.args, None, request))
        })?;
        let mut interp = Interp::new(
            InterpConfig::new(
                host.clone(),
                RunMode::Script,
                "/share/cmake",
                "/bin/cmake",
                "/work",
            ),
            crate::register_all,
        );
        if native_cache {
            let mut services = Services::default();
            services.speed.probe_cache = ProbeCacheMode::ReadWrite;
            let runtime = ProbeRuntime::new(
                host.clone(),
                Path::new("/work"),
                Path::new("/work/build"),
                &services,
                None,
            )
            .ok_or_else(|| rcmake_host::HostError::unsupported("no probe runtime"))?;
            interp.add_session_data(Arc::new(runtime));
        }
        Ok(Self {
            host,
            interp,
            live,
            sandboxed,
            inherited,
        })
    }

    fn program(&self, path: &str) -> HostResult<()> {
        self.host.seed_file(Path::new(path), b"program")?;
        self.host.set_permissions(Path::new(path), 0o755)
    }

    /// Run `script` and return the value of `OUT` and the process counts.
    fn run(&mut self, script: &str) -> Result<(BString, usize, usize), Box<dyn std::error::Error>> {
        let file = Path::new("/work/check.cmake");
        self.host
            .write(file, script.as_bytes(), WriteMode::Truncate)?;
        let live = self.live.load(Ordering::Relaxed);
        let sandboxed = self.sandboxed.load(Ordering::Relaxed);
        let outcome = self.interp.run_script(file);
        assert_eq!(outcome.exit_code, 0);
        Ok((
            self.interp.cx().var_or_empty(b"OUT"),
            self.live.load(Ordering::Relaxed) - live,
            self.sandboxed.load(Ordering::Relaxed) - sandboxed,
        ))
    }
}

const PY: &str = "/opt/py/3.12.1/bin/python3.12";

fn python_behavior() -> Arc<Behavior> {
    Arc::new(|host, program, args, sandbox| {
        if !program.ends_with("python3.12") {
            return killed();
        }
        if let Some(profile) = sandbox
            && !profile.contains("(subpath \"/opt/py/3.12.1\")")
        {
            return killed();
        }
        let venv = host
            .read(
                Path::new("/opt/py/3.12.1/pyvenv.cfg"),
                ReadRange::All { limit: 4096 },
            )
            .unwrap_or_default();
        let path = host.env_get(b"PYTHONPATH").unwrap_or_default();
        let mut out = b"3.12.1".to_vec();
        out.extend_from_slice(&venv);
        out.extend_from_slice(&path);
        // An import of `mymod` from the first `PYTHONPATH` directory reads the
        // module file. The sandbox allows the read only in a read tree.
        if let Some(dir) = path
            .split(|byte| *byte == b':')
            .next()
            .filter(|dir| !dir.is_empty())
        {
            let dir = String::from_utf8_lossy(dir).into_owned();
            let module = Path::new(&dir).join("mymod.py");
            if let Ok(text) = host.read(&module, ReadRange::All { limit: 4096 }) {
                if let Some(profile) = sandbox
                    && !profile.contains(&format!("(subpath \"{dir}\")"))
                {
                    return killed();
                }
                out.extend_from_slice(&text);
            }
        }
        assert!(args.first().is_some_and(|arg| arg == "-c"));
        ok(&out)
    })
}

const PYTHON: &str = "execute_process(COMMAND python3.12 -c \"import sys; print(sys.version)\" \
                      OUTPUT_VARIABLE OUT RESULT_VARIABLE RV)\n";

fn python_fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let fixture = Fixture::new(python_behavior())?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/lib/python3.12/os.py"), b"")?;
    Ok(fixture)
}

#[test]
fn python_receipts_replay_and_miss_on_pyvenv_and_pythonpath() -> TestResult {
    let mut fixture = python_fixture()?;
    fixture.host.seed_file(
        Path::new("/opt/py/3.12.1/lib/python3.12/site-packages/extra.pth"),
        b"/opt/extra\n",
    )?;

    // The first run certifies: one sandboxed run and one live run.
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1".into(), 1, 1));
    // The receipt replays with no process.
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1".into(), 0, 0));

    // T41: a new `pyvenv.cfg` misses, and so does an edit of it.
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/pyvenv.cfg"), b"home = /a\n")?;
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1home = /a\n".into(), 1, 1));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1home = /a\n".into(), 0, 0));
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/pyvenv.cfg"), b"home = /b\n")?;
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1home = /b\n".into(), 1, 1));

    // T42: a new `PYTHONPATH` misses.
    fixture.host.create_dir_all(Path::new("/p"))?;
    fixture.host.env_set(b"PYTHONPATH", Some(b"/p"));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1home = /b\n/p".into(), 1, 1));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1home = /b\n/p".into(), 0, 0));

    // An edit of a `.pth` file misses.
    fixture.host.seed_file(
        Path::new("/opt/py/3.12.1/lib/python3.12/site-packages/extra.pth"),
        b"/opt/other\n",
    )?;
    assert_eq!(fixture.run(PYTHON)?.1, 1);
    // A new module in `site-packages` misses, although the directory is in
    // the installation tree.
    fixture.host.seed_file(
        Path::new("/opt/py/3.12.1/lib/python3.12/site-packages/new.py"),
        b"",
    )?;
    assert_eq!(fixture.run(PYTHON)?.1, 1);
    assert_eq!(fixture.run(PYTHON)?.1, 0);
    // So does an edit of an existing module there.
    fixture.host.seed_file(
        Path::new("/opt/py/3.12.1/lib/python3.12/site-packages/new.py"),
        b"x = 1\n",
    )?;
    assert_eq!(fixture.run(PYTHON)?.1, 1);
    Ok(())
}

/// An `execute_process` of `snippet` in the working directory `dir`.
fn python_in(dir: &str, snippet: &str) -> String {
    format!(
        "execute_process(COMMAND python3.12 -c \"{snippet}\" WORKING_DIRECTORY {dir} \
         OUTPUT_VARIABLE OUT RESULT_VARIABLE RV)\n"
    )
}

#[test]
fn python_receipts_share_build_directories_and_miss_on_an_importable_entry() -> TestResult {
    let mut fixture = python_fixture()?;
    for dir in ["/work/b1", "/work/b2", "/work/b3", "/work/b4"] {
        fixture.host.create_dir_all(Path::new(dir))?;
    }
    let version = "import sys; print(sys.version)";
    assert_eq!(
        fixture.run(&python_in("/work/b1", version))?,
        ("3.12.1".into(), 1, 1)
    );
    // Another build directory with entries that Python cannot import, and other
    // shell session variables, share the receipt.
    fixture
        .host
        .seed_file(Path::new("/work/b2/CMakeCache.txt"), b"")?;
    fixture.host.env_set(b"PWD", Some(b"/somewhere/else"));
    fixture.host.env_set(b"OLDPWD", Some(b"/old"));
    fixture.host.env_set(b"SHLVL", Some(b"3"));
    assert_eq!(
        fixture.run(&python_in("/work/b2", version))?,
        ("3.12.1".into(), 0, 0)
    );
    // A module that can shadow an import gives another key.
    fixture.host.seed_file(Path::new("/work/b2/sys.py"), b"")?;
    assert_eq!(fixture.run(&python_in("/work/b2", version))?.1, 1);
    fixture.host.seed_file(Path::new("/work/b3/foo.so"), b"")?;
    assert_eq!(fixture.run(&python_in("/work/b3", version))?.1, 1);
    // A package directory without `__init__.py` that the snippet does not name
    // keeps the key free of the directory, but one that it names binds it.
    fixture
        .host
        .create_dir_all(Path::new("/work/b1/CMakeFiles"))?;
    fixture
        .host
        .create_dir_all(Path::new("/work/b4/CMakeFiles"))?;
    assert_eq!(fixture.run(&python_in("/work/b1", version))?.1, 1);
    assert_eq!(fixture.run(&python_in("/work/b4", version))?.1, 0);
    let named = "import CMakeFiles; print(sys.version)";
    assert_eq!(fixture.run(&python_in("/work/b1", named))?.1, 1);
    assert_eq!(fixture.run(&python_in("/work/b1", named))?.1, 0);
    assert_eq!(fixture.run(&python_in("/work/b4", named))?.1, 1);
    Ok(())
}

#[test]
fn python_snippets_that_read_the_location_bind_the_directory_and_environment() -> TestResult {
    let mut fixture = python_fixture()?;
    for dir in ["/work/b1", "/work/b2"] {
        fixture.host.create_dir_all(Path::new(dir))?;
    }
    for snippet in [
        "import os; print(os.getcwd())",
        "import os; print(os.environ.get('PWD'))",
        "import posixpath; print(posixpath.abspath('x'))",
    ] {
        assert_eq!(
            fixture.run(&python_in("/work/b1", snippet))?.1,
            1,
            "{snippet}"
        );
        assert_eq!(
            fixture.run(&python_in("/work/b1", snippet))?.1,
            0,
            "{snippet}"
        );
        // Another working directory misses.
        assert_eq!(
            fixture.run(&python_in("/work/b2", snippet))?.1,
            1,
            "{snippet}"
        );
        // So does another value of a shell session variable.
        fixture.host.env_set(b"OLDPWD", Some(snippet.as_bytes()));
        assert_eq!(
            fixture.run(&python_in("/work/b1", snippet))?.1,
            1,
            "{snippet}"
        );
    }
    assert!(super::python_location_names(&["-V".into()]).is_some());
    assert!(
        super::python_location_names(&["-c".into(), "import os; os.getcwdb()".into()]).is_none()
    );
    Ok(())
}

#[test]
fn links_into_a_versioned_keg_stamp_the_link_and_read_the_keg_tree() -> TestResult {
    use rcmake_store::{InputStamp, TreePolicy};

    let host = PureHost::default();
    let keg = Path::new("/opt/homebrew/Cellar/numpy/2.3.4_1");
    let site = Path::new("/opt/homebrew/lib/python3.12/site-packages");
    host.create_dir_all(site)?;
    for index in 0..8 {
        let file = keg.join(format!("lib/python3.12/site-packages/m{index}.py"));
        host.seed_file(&file, b"module")?;
        host.symlink(
            Path::new(&format!(
                "../../../Cellar/numpy/2.3.4_1/lib/python3.12/site-packages/m{index}.py"
            )),
            &site.join(format!("m{index}.py")),
        )?;
    }
    host.seed_file(Path::new("/opt/homebrew/mutable.py"), b"m")?;
    host.symlink(Path::new("../../../mutable.py"), &site.join("mutable.py"))?;
    let mut profile = rcmake_host::sandbox::SeatbeltProfile::new();
    let mut stamps = Vec::new();
    let mut budget = super::ModuleBudget {
        entries: super::MAX_MODULE_ENTRIES,
        bytes: super::MAX_MODULE_BYTES,
    };
    let memo = rcmake_store::TraceMemo::default();
    super::allow_module_tree(
        &host,
        &memo,
        site,
        Path::new("/opt/py/3.12.1"),
        &mut profile,
        &mut stamps,
        &mut budget,
    )
    .ok_or("no module tree")?;
    let rendered = profile.render();
    // One read tree for the keg, and no rule for each file in it.
    assert!(
        rendered.contains("(subpath \"/opt/homebrew/Cellar/numpy/2.3.4_1\")"),
        "{rendered}"
    );
    assert!(!rendered.contains("m3.py"), "{rendered}");
    // The link outside a keg keeps its file rule and its content stamp.
    assert!(rendered.contains("/opt/homebrew/mutable.py"), "{rendered}");
    let links = stamps
        .iter()
        .filter(|stamp| {
            matches!(
                stamp,
                InputStamp::TreeListing {
                    policy: TreePolicy::RootLink,
                    ..
                }
            )
        })
        .count();
    assert_eq!(links, 8);
    assert!(stamps.iter().any(|stamp| matches!(stamp,
        InputStamp::DirEntries { path, .. } if path == keg)));
    let hashed: Vec<&Path> = stamps
        .iter()
        .filter_map(|stamp| match stamp {
            InputStamp::FileHash { path, .. } => Some(path.as_path()),
            _ => None,
        })
        .collect();
    assert_eq!(hashed, [site.join("mutable.py").as_path()]);
    // The stamps hold now, and a new link target misses.
    assert_eq!(
        rcmake_store::verify_trace(&host, &stamps),
        rcmake_store::VerifyOutcome::Hit
    );
    host.remove_file(&site.join("m3.py"))?;
    host.symlink(Path::new("../../../mutable.py"), &site.join("m3.py"))?;
    assert_ne!(
        rcmake_store::verify_trace(&host, &stamps),
        rcmake_store::VerifyOutcome::Hit
    );

    assert_eq!(
        super::versioned_keg(Path::new("/usr/local/Cellar/git/2.55.0/bin/git")),
        Some(Path::new("/usr/local/Cellar/git/2.55.0").to_path_buf())
    );
    for unversioned in [
        "/opt/homebrew/Cellar/git/HEAD-1234/bin/git",
        "/opt/homebrew/Cellar/git/2.55.0",
        "/opt/homebrew/lib/git",
    ] {
        assert_eq!(
            super::versioned_keg(Path::new(unversioned)),
            None,
            "{unversioned}"
        );
    }
    Ok(())
}

/// A `python3.12 -c` request in `cwd`.
fn python_request(host: &PureHost, cwd: &str) -> rcmake_host::RunRequest {
    rcmake_host::RunRequest {
        pipeline: vec![rcmake_host::CommandSpec {
            program: PY.into(),
            args: vec!["-c".into(), "import sys; print(sys.version)".into()],
        }],
        cwd: cwd.into(),
        env: host.env_all(),
        stdin: rcmake_host::Input::Null,
        stdout: rcmake_host::Output::Capture,
        stderr: rcmake_host::Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    }
}

#[test]
fn python_import_plans_forbid_the_working_directory_and_need_its_listing() -> TestResult {
    let fixture = python_fixture()?;
    let host = fixture.host.as_ref();
    host.create_dir_all(Path::new("/work/real"))?;
    host.symlink(Path::new("/work/real"), Path::new("/work/link"))?;
    let program = super::Program {
        found: PY.into(),
        canonical: PY.into(),
        missing: Vec::new(),
    };
    let memo = rcmake_store::TraceMemo::default();
    let request = python_request(host, "/work/link");
    let [command] = request.pipeline.as_slice() else {
        return Err("no command".into());
    };
    let location = super::Location::of(host, &super::Family::Python, &request, &command.args);
    assert!(matches!(
        location,
        super::Location::Imports {
            imports: Some(_),
            ..
        }
    ));
    let plan =
        super::python_plan(host, &memo, &program, &request, &location, None).ok_or("no plan")?;
    // Both spellings of the working directory decline a receipt.
    assert!(plan.forbidden.contains(&b"/work/link".to_vec()));
    assert!(plan.forbidden.contains(&b"/work/real".to_vec()));

    // A working directory that cannot be listed gets no plan.
    let unlisted = super::Location::Imports {
        cwd: "/work/link".into(),
        imports: None,
        relocated: false,
    };
    assert!(super::python_plan(host, &memo, &program, &request, &unlisted, None).is_none());
    assert!(super::python_imports(host, Path::new("/work/absent")).is_none());
    Ok(())
}

#[test]
fn python_output_with_the_working_directory_never_replays() -> TestResult {
    // The snippet reads the working directory in a way that the snippet rules
    // cannot see, such as `site.makepath('.')`.
    let mut fixture = Fixture::new(Arc::new(|_, program, _, _| {
        if program.ends_with("python3.12") {
            ok(b"/work/real\n")
        } else {
            killed()
        }
    }))?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/lib/python3.12/os.py"), b"")?;
    fixture.host.create_dir_all(Path::new("/work/real"))?;
    fixture
        .host
        .symlink(Path::new("/work/real"), Path::new("/work/link"))?;
    // The working directory is a link, and the output names its target. The
    // first run certifies and declines. The second run is live only.
    let version = python_in("/work/link", "import sys; print(sys.version)");
    assert_eq!(fixture.run(&version)?.1, 1);
    let (out, live, sandboxed) = fixture.run(&version)?;
    assert_eq!(
        (out.as_slice(), live, sandboxed),
        (&b"/work/real\n"[..], 1, 0)
    );
    Ok(())
}

#[test]
fn python_imports_list_distribution_metadata_and_eggs() {
    let entry = |name: &str, kind| rcmake_host::DirEntry {
        name: name.into(),
        kind,
    };
    for importable in [
        entry("foo-1.0.dist-info", rcmake_host::FileKind::Dir),
        entry("foo-1.0.egg-info", rcmake_host::FileKind::Dir),
        entry("foo-1.0.egg-info", rcmake_host::FileKind::File),
        entry("foo-1.0-py3.12.egg", rcmake_host::FileKind::File),
        entry("foo-1.0-py3.12.egg", rcmake_host::FileKind::Dir),
    ] {
        assert!(
            super::python_importable(&importable),
            "{:?}",
            importable.name
        );
    }
    for other in [
        entry("CMakeCache.txt", rcmake_host::FileKind::File),
        entry("foo-1.0.tar.gz", rcmake_host::FileKind::File),
        entry("build.ninja", rcmake_host::FileKind::File),
    ] {
        assert!(!super::python_importable(&other), "{:?}", other.name);
    }
}

#[test]
fn a_new_install_receipt_of_a_collapsed_keg_misses() -> TestResult {
    let host = PureHost::default();
    let keg = Path::new("/opt/homebrew/Cellar/numpy/2.3.4");
    let site = Path::new("/opt/homebrew/lib/python3.12/site-packages");
    host.create_dir_all(site)?;
    host.seed_file(&keg.join("lib/python3.12/site-packages/m.py"), b"module")?;
    host.seed_file(&keg.join("INSTALL_RECEIPT.json"), b"{\"time\":1}")?;
    host.symlink(
        Path::new("../../../Cellar/numpy/2.3.4/lib/python3.12/site-packages/m.py"),
        &site.join("m.py"),
    )?;
    let mut profile = rcmake_host::sandbox::SeatbeltProfile::new();
    let mut stamps = Vec::new();
    let mut budget = super::ModuleBudget {
        entries: super::MAX_MODULE_ENTRIES,
        bytes: super::MAX_MODULE_BYTES,
    };
    let memo = rcmake_store::TraceMemo::default();
    super::allow_module_tree(
        &host,
        &memo,
        site,
        Path::new("/opt/py/3.12.1"),
        &mut profile,
        &mut stamps,
        &mut budget,
    )
    .ok_or("no module tree")?;
    assert_eq!(
        rcmake_store::verify_trace(&host, &stamps),
        rcmake_store::VerifyOutcome::Hit
    );
    // `brew reinstall` of the same version writes a new receipt file only.
    host.seed_file(&keg.join("INSTALL_RECEIPT.json"), b"{\"time\":2}")?;
    assert_ne!(
        rcmake_store::verify_trace(&host, &stamps),
        rcmake_store::VerifyOutcome::Hit
    );
    Ok(())
}

#[test]
fn a_cold_miss_returns_the_live_result_and_certifies_in_the_background() -> TestResult {
    use std::sync::{Condvar, Mutex, PoisonError};

    // Each sandboxed run waits until the test opens `gate`.
    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let inner = python_behavior();
    let wait = Arc::clone(&gate);
    let mut fixture = Fixture::new(Arc::new(move |host, program, args, sandbox| {
        if sandbox.is_some() {
            let (open, changed) = &*wait;
            let mut open = open.lock().unwrap_or_else(PoisonError::into_inner);
            while !*open {
                open = changed.wait(open).unwrap_or_else(PoisonError::into_inner);
            }
        }
        inner(host, program, args, sandbox)
    }))?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/lib/python3.12/os.py"), b"")?;
    let runtime = fixture
        .interp
        .cx()
        .session_data::<Arc<ProbeRuntime>>()
        .cloned()
        .ok_or("no probe runtime")?;
    let certifier = runtime.certifier();
    certifier.set_foreground(false);
    let set_gate = |value: bool| {
        let (open, changed) = &*gate;
        *open.lock().unwrap_or_else(PoisonError::into_inner) = value;
        changed.notify_all();
    };

    // The live result returns, and the background thread stores the receipt.
    assert_eq!(fixture.run(PYTHON)?.0, BString::from("3.12.1"));
    certifier.join();
    assert_eq!(fixture.sandboxed.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1".into(), 0, 0));

    // The end of the configure does not wait for a sandboxed run. The running
    // certification and the queued one store nothing.
    set_gate(false);
    let first = python_in("/work", "import sys; print(sys.prefix)");
    let second = python_in("/work", "import sys; print(sys.platform)");
    assert_eq!(fixture.run(&first)?.1, 1);
    assert_eq!(fixture.run(&second)?.1, 1);
    certifier.finish(std::time::Duration::ZERO);
    set_gate(true);
    certifier.set_foreground(true);
    for script in [&first, &second] {
        assert_eq!(fixture.run(script)?.1, 1);
        assert_eq!(
            fixture.run(script)?.1,
            1,
            "a stopped certifier stored a receipt"
        );
    }
    Ok(())
}

/// A fixture whose Python prints `print` of the request, and that records the
/// working directories of the sandboxed runs.
fn python_seeing(
    print: impl Fn(&rcmake_host::RunRequest) -> Vec<u8> + Send + Sync + 'static,
) -> Result<(Fixture, SandboxDirs), Box<dyn std::error::Error>> {
    let sandbox_dirs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&sandbox_dirs);
    let fixture = Fixture::seeing_requests(Arc::new(move |request, sandboxed| {
        if sandboxed {
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.cwd.clone());
        }
        ok(&print(request))
    }))?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/lib/python3.12/os.py"), b"")?;
    fixture.host.env_set(b"PWD", Some(b"/home/user"));
    fixture.host.env_set(b"SHLVL", Some(b"2"));
    for dir in ["/work/b1", "/work/build-two"] {
        fixture.host.create_dir_all(Path::new(dir))?;
    }
    Ok((fixture, sandbox_dirs))
}

#[test]
fn output_that_measures_the_working_directory_never_replays_in_another_directory() -> TestResult {
    let length = |request: &rcmake_host::RunRequest| {
        format!("{}\n", request.cwd.as_os_str().len()).into_bytes()
    };
    // A snippet that names `getcwd` binds the directory in the key.
    let (mut fixture, _) = python_seeing(length)?;
    let named = "import os; print(len(os.getcwd()))";
    assert_eq!(fixture.run(&python_in("/work/b1", named))?.0, "8\n");
    assert_eq!(
        fixture.run(&python_in("/work/build-two", named))?,
        ("15\n".into(), 1, 1)
    );
    // A snippet that reads the directory in a way the rules cannot see, such
    // as `site.makepath('.')`. The certifying run starts in an empty directory
    // with a path of another length, so the receipt is declined.
    let (mut fixture, sandbox_dirs) = python_seeing(length)?;
    let hidden = "import sys; print(sys.version)";
    assert_eq!(
        fixture.run(&python_in("/work/b1", hidden))?,
        ("8\n".into(), 1, 1)
    );
    assert_eq!(
        fixture.run(&python_in("/work/build-two", hidden))?,
        ("15\n".into(), 1, 0)
    );
    assert_eq!(
        fixture.run(&python_in("/work/b1", hidden))?,
        ("8\n".into(), 1, 0)
    );
    let dirs = sandbox_dirs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let [dir] = dirs.as_slice() else {
        return Err(format!("sandboxed runs: {dirs:?}").into());
    };
    assert!(dir.starts_with("/store/tmp"), "{dir:?}");
    assert!(
        dir.file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"receipt-cwd-"))
    );
    assert_ne!(dir.as_os_str().len(), "/work/b1".len());
    // The certifier removed the directory.
    assert!(
        fixture
            .host
            .read_dir(Path::new("/store/tmp"))
            .unwrap_or_default()
            .is_empty()
    );
    Ok(())
}

#[test]
fn output_that_reads_a_shell_session_variable_never_replays() -> TestResult {
    for name in ["PWD", "SHLVL", "OLDPWD", "_"] {
        let variable = BString::from(name);
        let (mut fixture, _) = python_seeing(move |request| {
            request
                .env
                .iter()
                .find(|(key, _)| *key == variable)
                .map(|(_, value)| value.to_vec())
                .unwrap_or_default()
        })?;
        // The snippet reads the variable in a way the rules cannot see.
        let hidden = python_in("/work/b1", "import sys; print(sys.version)");
        assert_eq!(fixture.run(&hidden)?.1, 1, "{name}");
        let (_, live, sandboxed) = fixture.run(&hidden)?;
        assert_eq!((live, sandboxed), (1, 0), "{name}");
    }
    // A snippet that names `environ` binds the exact environment in the key.
    let (mut fixture, _) = python_seeing(|request| {
        request
            .env
            .iter()
            .find(|(key, _)| key == "PWD")
            .map(|(_, value)| value.to_vec())
            .unwrap_or_default()
    })?;
    let named = python_in("/work/b1", "import os; print(os.environ.get('PWD', ''))");
    assert_eq!(fixture.run(&named)?, ("/home/user".into(), 1, 1));
    assert_eq!(fixture.run(&named)?, ("/home/user".into(), 0, 0));
    fixture.host.env_set(b"PWD", Some(b"/elsewhere"));
    assert_eq!(fixture.run(&named)?, ("/elsewhere".into(), 1, 1));
    Ok(())
}

#[test]
fn a_query_that_reads_no_location_replays_in_other_empty_build_directories() -> TestResult {
    let (mut fixture, sandbox_dirs) = python_seeing(|_| b"(3, 12)\n".to_vec())?;
    let version = "import sys; print(sys.version_info[:2])";
    assert_eq!(
        fixture.run(&python_in("/work/b1", version))?,
        ("(3, 12)\n".into(), 1, 1)
    );
    // Another build directory, with a path of another length and other shell
    // session variables, replays with no process.
    fixture.host.env_set(b"PWD", Some(b"/work/build-two"));
    fixture.host.env_set(b"SHLVL", Some(b"5"));
    assert_eq!(
        fixture.run(&python_in("/work/build-two", version))?,
        ("(3, 12)\n".into(), 0, 0)
    );
    let dirs = sandbox_dirs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        dirs.iter().all(|dir| dir.starts_with("/store/tmp")),
        "{dirs:?}"
    );
    Ok(())
}

#[test]
fn oversized_live_output_is_never_queued_for_certification() -> TestResult {
    let big = rcmake_eval::journal::MAX_PROCESS_RECEIPT_BYTES + 1;
    let mut fixture = Fixture::new(Arc::new(move |_, program, _, _| {
        if program.ends_with("python3.12") {
            ok(&vec![b'x'; big])
        } else {
            killed()
        }
    }))?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/opt/py/3.12.1/lib/python3.12/os.py"), b"")?;
    let runtime = fixture
        .interp
        .cx()
        .session_data::<Arc<ProbeRuntime>>()
        .cloned()
        .ok_or("no probe runtime")?;
    // In the foreground and in the background, the output above the limit
    // starts no sandboxed run and stores no receipt.
    for foreground in [true, false] {
        runtime.certifier().set_foreground(foreground);
        let (out, live, _) = fixture.run(PYTHON)?;
        assert_eq!((out.len(), live), (big, 1));
        runtime.certifier().join();
        assert_eq!(fixture.sandboxed.load(Ordering::Relaxed), 0);
    }
    Ok(())
}

#[test]
fn an_edit_of_a_module_in_pythonpath_misses_and_shows_the_new_output() -> TestResult {
    let mut fixture = python_fixture()?;
    fixture.host.seed_file(Path::new("/p/mymod.py"), b"one")?;
    fixture.host.env_set(b"PYTHONPATH", Some(b"/p"));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/pone".into(), 1, 1));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/pone".into(), 0, 0));
    // The directory entries stay the same. Only the file content changes.
    fixture.host.seed_file(Path::new("/p/mymod.py"), b"two")?;
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/ptwo".into(), 1, 1));
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/ptwo".into(), 0, 0));
    Ok(())
}

#[test]
fn a_module_directory_over_the_budget_gets_only_a_listing() -> TestResult {
    let mut fixture = python_fixture()?;
    for index in 0..super::MAX_MODULE_ENTRIES {
        fixture
            .host
            .seed_file(&Path::new("/big").join(format!("m{index}.py")), b"")?;
    }
    fixture.host.seed_file(Path::new("/big/mymod.py"), b"one")?;
    fixture.host.env_set(b"PYTHONPATH", Some(b"/big"));
    // The import reads an unstamped file, so the sandbox stops it. The live
    // result is the result, and the receipt is declined.
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/bigone".into(), 1, 1));
    fixture.host.seed_file(Path::new("/big/mymod.py"), b"two")?;
    assert_eq!(fixture.run(PYTHON)?, ("3.12.1/bigtwo".into(), 1, 0));
    Ok(())
}

#[test]
fn python_environments_that_read_unstamped_files_run_live() -> TestResult {
    let mut fixture = python_fixture()?;
    for (name, value) in [
        (&b"PYTHONHOME"[..], &b"/opt/home"[..]),
        (b"PYTHONUSERBASE", b"/opt/user"),
        (b"PYTHONSTARTUP", b"/opt/startup.py"),
        (b"DYLD_INSERT_LIBRARIES", b"/opt/inject.dylib"),
        (b"LD_PRELOAD", b"/opt/inject.so"),
    ] {
        fixture.host.env_set(name, Some(value));
        for _ in 0..2 {
            let (_, live, sandboxed) = fixture.run(PYTHON)?;
            assert_eq!(
                (live, sandboxed),
                (1, 0),
                "{}",
                String::from_utf8_lossy(name)
            );
        }
        fixture.host.env_set(name, None);
    }
    // More `PYTHONPATH` entries than the limit fail closed: no receipt.
    let long: Vec<String> = (0..=super::MAX_PTH_FILES)
        .map(|index| format!("/p{index}"))
        .collect();
    fixture
        .host
        .env_set(b"PYTHONPATH", Some(long.join(":").as_bytes()));
    for _ in 0..2 {
        let (_, live, sandboxed) = fixture.run(PYTHON)?;
        assert_eq!((live, sandboxed), (1, 0));
    }
    Ok(())
}

#[test]
fn an_inherited_standard_error_stays_inherited_in_live_runs() -> TestResult {
    // The sandboxed run writes a warning. The live run sends it to the
    // inherited stream, so the two runs disagree and the receipt is declined.
    let behavior: Arc<Behavior> = Arc::new(|_, _, _, sandbox| RunOutput {
        results: vec![ProcessResult::Exited(0)],
        stdout: b"3.12.1".to_vec(),
        stderr: if sandbox.is_some() {
            b"warning\n".to_vec()
        } else {
            Vec::new()
        },
    });
    let mut fixture = Fixture::new(behavior)?;
    fixture.program(PY)?;
    let script = "execute_process(COMMAND python3.12 -c \"import sys\" OUTPUT_VARIABLE OUT)\n";
    assert_eq!(fixture.run(script)?, ("3.12.1".into(), 1, 1));
    assert_eq!(fixture.run(script)?, ("3.12.1".into(), 1, 0));
    assert_eq!(fixture.inherited.load(Ordering::Relaxed), 2);

    // A query that writes nothing to standard error replays.
    let mut fixture = python_fixture()?;
    assert_eq!(fixture.run(script)?.1, 1);
    assert_eq!(fixture.run(script)?.1, 0);
    assert_eq!(fixture.inherited.load(Ordering::Relaxed), 1);
    Ok(())
}

fn git_behavior() -> Arc<Behavior> {
    Arc::new(|host, program, args, sandbox| {
        if !program.ends_with("git") {
            return killed();
        }
        if let Some(profile) = sandbox
            && !(profile.contains("(subpath \"/work/repo/.git/refs\")")
                && profile.contains("(literal \"/work/repo/.git/HEAD\")"))
        {
            return killed();
        }
        let tags = host
            .read_dir(Path::new("/work/repo/.git/refs/tags"))
            .unwrap_or_default();
        let latest = tags
            .iter()
            .map(|entry| entry.name.clone())
            .max()
            .unwrap_or_default();
        match args.first().map(|arg| &arg[..]) {
            Some(b"describe") => ok(&latest),
            Some(b"rev-parse") => ok(&host
                .read(
                    Path::new("/work/repo/.git/refs/heads/main"),
                    ReadRange::All { limit: 64 },
                )
                .unwrap_or_default()),
            _ => killed(),
        }
    })
}

const GIT: &str = "/opt/git/2.50.0/bin/git";

fn git_fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let fixture = Fixture::new(git_behavior())?;
    fixture.program(GIT)?;
    for (file, text) in [
        ("HEAD", "ref: refs/heads/main\n"),
        ("config", "[core]\n"),
        ("index", "index\n"),
        ("refs/heads/main", "1111\n"),
        ("refs/tags/v1", "1111\n"),
        ("objects/info/packs", "\n"),
    ] {
        fixture
            .host
            .seed_file(&Path::new("/work/repo/.git").join(file), text.as_bytes())?;
    }
    Ok(fixture)
}

#[test]
fn git_receipts_miss_on_a_new_tag_or_commit_and_never_cache_dirty() -> TestResult {
    let mut fixture = git_fixture()?;
    let describe = "execute_process(COMMAND git describe --tags WORKING_DIRECTORY /work/repo \
                    OUTPUT_VARIABLE OUT)\n";
    assert_eq!(fixture.run(describe)?, ("v1".into(), 1, 1));
    assert_eq!(fixture.run(describe)?, ("v1".into(), 0, 0));
    // T40: a new tag misses at once and gives the new tag.
    fixture
        .host
        .seed_file(Path::new("/work/repo/.git/refs/tags/v2"), b"2222\n")?;
    assert_eq!(fixture.run(describe)?, ("v2".into(), 1, 1));
    assert_eq!(fixture.run(describe)?, ("v2".into(), 0, 0));

    // A new commit changes the branch file.
    let head = "execute_process(COMMAND git rev-parse HEAD WORKING_DIRECTORY /work/repo/sub \
                OUTPUT_VARIABLE OUT)\n";
    fixture.host.create_dir_all(Path::new("/work/repo/sub"))?;
    assert_eq!(fixture.run(head)?, ("1111\n".into(), 1, 1));
    assert_eq!(fixture.run(head)?, ("1111\n".into(), 0, 0));
    fixture
        .host
        .seed_file(Path::new("/work/repo/.git/refs/heads/main"), b"3333\n")?;
    assert_eq!(fixture.run(head)?, ("3333\n".into(), 1, 1));
    // A worktree configuration file that appears misses.
    fixture
        .host
        .seed_file(Path::new("/work/repo/.git/config.worktree"), b"[core]\n")?;
    assert_eq!(fixture.run(head)?.2, 1);
    // A migration to a reference table misses, and gets no receipt.
    fixture
        .host
        .seed_file(Path::new("/work/repo/.git/reftable/tables.list"), b"\n")?;
    assert_eq!(fixture.run(head)?, ("3333\n".into(), 1, 0));
    fixture
        .host
        .remove_dir_all(Path::new("/work/repo/.git/reftable"))?;
    // A new nested repository between the directory and the repository misses.
    fixture
        .host
        .seed_file(Path::new("/work/repo/sub/.git"), b"gitdir: ../.git\n")?;
    assert_eq!(fixture.run(head)?.2, 1);

    // `--dirty` reads the working tree, so it always runs live.
    let dirty = "execute_process(COMMAND git describe --tags --dirty WORKING_DIRECTORY /work/repo \
                 OUTPUT_VARIABLE OUT)\n";
    for _ in 0..2 {
        assert_eq!(fixture.run(dirty)?, ("v2".into(), 1, 0));
    }
    Ok(())
}

#[test]
fn git_profiles_allow_only_stamped_repository_files() -> TestResult {
    let fixture = git_fixture()?;
    // `HEAD` is a link: its target content is stamped.
    fixture
        .host
        .seed_file(Path::new("/work/heads/HEAD"), b"ref: refs/heads/main\n")?;
    fixture
        .host
        .remove_file(Path::new("/work/repo/.git/HEAD"))?;
    fixture.host.symlink(
        Path::new("/work/heads/HEAD"),
        Path::new("/work/repo/.git/HEAD"),
    )?;
    let program = super::Program {
        found: GIT.into(),
        canonical: GIT.into(),
        missing: Vec::new(),
    };
    let request = rcmake_host::RunRequest {
        pipeline: vec![rcmake_host::CommandSpec {
            program: GIT.into(),
            args: vec!["rev-parse".into(), "HEAD".into()],
        }],
        cwd: "/work/repo".into(),
        env: vec![("HOME".into(), "/home/user".into())],
        stdin: rcmake_host::Input::Null,
        stdout: rcmake_host::Output::Capture,
        stderr: rcmake_host::Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    let plan = super::git_plan(
        fixture.host.as_ref(),
        &rcmake_store::TraceMemo::default(),
        &program,
        &request,
    )
    .ok_or("no plan")?;
    let profile = plan.profile.render();
    for allowed in [
        "(literal \"/work/repo/.git/config\")",
        "(literal \"/work/heads/HEAD\")",
        "(subpath \"/work/repo/.git/refs\")",
        "(subpath \"/work/repo/.git/objects\")",
    ] {
        assert!(profile.contains(allowed), "{allowed}\n{profile}");
    }
    // No read tree of the repository directory, so `git` cannot read the
    // index, the logs, or another file.
    for denied in [
        "(subpath \"/work/repo/.git\")",
        "\"/work/repo/.git/index\"",
        "\"/work/repo/.git/logs",
    ] {
        assert!(!profile.contains(denied), "{denied}\n{profile}");
    }
    // `git` reads the link with `lstat`.
    let metadata = profile
        .lines()
        .find(|line| line.starts_with("(allow file-read-metadata "))
        .unwrap_or_default();
    assert!(metadata.contains("(literal \"/work/repo/.git/HEAD\")"));
    let stamped = |path: &str| {
        plan.stamps.iter().any(|stamp| match stamp {
            rcmake_store::InputStamp::FileHash { path: stamped, .. }
            | rcmake_store::InputStamp::Missing { path: stamped } => stamped == Path::new(path),
            _ => false,
        })
    };
    for path in [
        "/work/repo/.git/HEAD",
        "/work/repo/.git/config.worktree",
        "/work/repo/.git/reftable",
        "/work/repo/.git/packed-refs",
        "/work/repo/.git/refs/heads/main",
    ] {
        assert!(stamped(path), "{path}");
    }
    assert!(!stamped("/work/repo/.git/index"));

    // A reference table gets no plan.
    fixture
        .host
        .create_dir_all(Path::new("/work/repo/.git/reftable"))?;
    assert!(
        super::git_plan(
            fixture.host.as_ref(),
            &rcmake_store::TraceMemo::default(),
            &program,
            &request
        )
        .is_none()
    );
    Ok(())
}

#[test]
fn cmake_scripts_and_tools_never_get_receipts() -> TestResult {
    let mut fixture = Fixture::new(Arc::new(|_, _, _, _| ok(b"done")))?;
    for program in [
        "/bin/cmake",
        "/opt/tools/rcmake",
        "/opt/tools/ctest",
        "/opt/tools/cpack",
        "/opt/tools/date",
        "/opt/tools/cat",
        "/bin/sh",
        "/usr/bin/env",
    ] {
        fixture.program(program)?;
    }
    fixture
        .host
        .seed_file(Path::new("/work/script.cmake"), b"")?;
    fixture.host.seed_file(Path::new("/work/input.txt"), b"")?;
    // T15: `cmake -P` and `rcmake -P` run live each time and never in the
    // sandbox. No other program than `python` and `git` gets a receipt.
    for command in [
        "/bin/cmake -P /work/script.cmake",
        "/opt/tools/rcmake -P /work/script.cmake",
        "/opt/tools/ctest --version",
        "/opt/tools/cpack --version",
        "date",
        "/opt/tools/cat /work/input.txt",
        "sh -c \"uname -m\"",
        "/bin/sh /work/script.cmake",
        "/usr/bin/env cmake --version",
    ] {
        let script = format!("execute_process(COMMAND {command} OUTPUT_VARIABLE OUT)\n");
        for _ in 0..2 {
            assert_eq!(fixture.run(&script)?, ("done".into(), 1, 0), "{command}");
        }
    }
    Ok(())
}

#[test]
fn a_denied_read_gets_a_declined_receipt_and_runs_live() -> TestResult {
    // The interpreter reads a file that its profile does not name. The
    // sandbox stops it.
    let behavior: Arc<Behavior> = Arc::new(|host, _, _, sandbox| {
        if sandbox.is_some() {
            return killed();
        }
        ok(&host
            .read(
                Path::new("/work/external.txt"),
                ReadRange::All { limit: 64 },
            )
            .unwrap_or_default())
    });
    let mut fixture = Fixture::new(behavior)?;
    fixture.program(PY)?;
    fixture
        .host
        .seed_file(Path::new("/work/external.txt"), b"one")?;
    assert_eq!(fixture.run(PYTHON)?, ("one".into(), 1, 1));
    // The declined receipt skips the sandbox. The edit shows at once.
    fixture
        .host
        .seed_file(Path::new("/work/external.txt"), b"two")?;
    assert_eq!(fixture.run(PYTHON)?, ("two".into(), 1, 0));
    Ok(())
}

#[test]
fn a_host_without_processes_never_uses_receipts() -> TestResult {
    let fixture = python_fixture()?;
    // The probe runtime keeps the process host, but the configure host
    // refuses processes, as `NoProcessHost` does for a dry run.
    let mut interp = Interp::new(
        InterpConfig::new(
            Arc::new(rcmake_host::no_process::NoProcessHost::from_shared(
                fixture.host.clone(),
            )),
            RunMode::Script,
            "/share/cmake",
            "/bin/cmake",
            "/work",
        ),
        crate::register_all,
    );
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    let runtime = ProbeRuntime::new(
        fixture.host.clone(),
        Path::new("/work"),
        Path::new("/work/build"),
        &services,
        None,
    )
    .ok_or_else(|| rcmake_host::HostError::unsupported("no probe runtime"))?;
    interp.add_session_data(Arc::new(runtime));
    let request = rcmake_host::RunRequest {
        pipeline: vec![rcmake_host::CommandSpec {
            program: PY.into(),
            args: vec!["-c".into(), "import sys".into()],
        }],
        cwd: "/work".into(),
        env: fixture.host.env_all(),
        stdin: rcmake_host::Input::Null,
        stdout: rcmake_host::Output::Capture,
        stderr: rcmake_host::Output::Capture,
        timeout: None,
        tee: false,
        default_error_mode: false,
    };
    assert!(super::run(&interp.cx(), &request).is_none());
    assert_eq!(fixture.sandboxed.load(Ordering::Relaxed), 0);
    assert_eq!(fixture.live.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn files_echo_and_inactive_sessions_run_live() -> TestResult {
    let behavior: Arc<Behavior> = Arc::new(|_, _, _, _| ok(b"same"));
    let mut fixture = Fixture::new(Arc::clone(&behavior))?;
    fixture.program(PY)?;
    fixture.host.seed_file(Path::new("/work/in.txt"), b"")?;
    let query = "python3.12 -c \"import sys\"";
    for script in [
        format!("execute_process(COMMAND {query} OUTPUT_FILE /work/out.txt)\n"),
        format!("execute_process(COMMAND {query} OUTPUT_VARIABLE OUT ERROR_FILE /work/err.txt)\n"),
        format!("execute_process(COMMAND {query} OUTPUT_VARIABLE OUT INPUT_FILE /work/in.txt)\n"),
        format!("execute_process(COMMAND {query} OUTPUT_VARIABLE OUT ECHO_OUTPUT_VARIABLE)\n"),
        format!("execute_process(COMMAND {query} COMMAND {query} OUTPUT_VARIABLE OUT)\n"),
    ] {
        for _ in 0..2 {
            let (_, live, sandboxed) = fixture.run(&script)?;
            assert_eq!((live > 0, sandboxed), (true, 0), "{script}");
        }
    }
    let script = format!("execute_process(COMMAND {query} OUTPUT_VARIABLE OUT)\n");
    for (native_cache, sysname) in [(false, "Darwin"), (true, "Linux")] {
        let mut fixture = Fixture::with(Arc::clone(&behavior), native_cache, sysname)?;
        fixture.program(PY)?;
        for _ in 0..2 {
            assert_eq!(fixture.run(&script)?, ("same".into(), 1, 0));
        }
    }
    Ok(())
}

#[test]
fn argument_rules_admit_only_read_only_queries() {
    let args = |list: &[&str]| {
        list.iter()
            .map(|arg| BString::from(*arg))
            .collect::<Vec<_>>()
    };
    let env = Vec::new();
    for admitted in [
        &["describe", "--tags", "--always"][..],
        &["rev-parse", "HEAD"],
        &["rev-parse", "--short", "HEAD"],
        &["rev-parse", "--git-dir"],
        &["symbolic-ref", "--short", "HEAD"],
        &["show-ref", "--tags"],
        &["log", "-1", "--format=%H"],
        &["log", "-1", "--pretty=format:%h:%s"],
        &["log", "-n", "1", "--format=%cd", "--date=iso"],
        &["log", "-1", "--format=%ad", "--date=iso-strict"],
        &["log", "-1", "--format=%ct", "--date=unix"],
        &["log", "-1", "--oneline"],
        &["log", "-1", "--date=short"],
    ] {
        assert!(
            git_arguments_admitted(&args(admitted), &env),
            "{admitted:?}"
        );
    }
    for refused in [
        &["describe", "--dirty"][..],
        &["describe", "--tags", "--dirty=-modified"],
        &["describe", "--tags", "--DIRTY"],
        &["describe", "--broken"],
        &["commit", "-m", "x"],
        &["checkout", "main"],
        &["add", "."],
        &["fetch"],
        &["tag", "v3"],
        &["show", "HEAD"],
        &["symbolic-ref", "HEAD", "refs/heads/other"],
        &["log", "--format=%H"],
        &["log", "-1", "--date=relative"],
        &["log", "-1", "--date=human"],
        &["log", "-1", "--date=iso-local"],
        &["log", "-1", "--date=format:%Y"],
        &["log", "-1", "--date", "iso"],
        &["log", "-1", "--format=%cr"],
        &["log", "-1", "--format=%ah"],
        &["log", "-1", "--format=%ch"],
        &["log", "-1", "--format=%(describe:dirty)"],
        &["log", "-1", "--format=%(describe:tags,dirty)"],
        // A date follows `log.date` without an explicit fixed format.
        &["log", "-1", "--format=%ad"],
        &["log", "-1", "--format=%cD"],
        &["log", "-1"],
        &["log", "-1", "--pretty=fuller"],
        &["log", "-1", "--stdin"],
        &["rev-parse", "--since=2.weeks.ago"],
        &["rev-parse", ":file.txt"],
        &["rev-parse", "HEAD:file.txt"],
        &["rev-parse", "HEAD@{0}"],
        &["rev-parse", "@{upstream}"],
        &["rev-parse", "--parseopt"],
        &["show-ref", "--exclude-existing"],
        &[],
    ] {
        assert!(!git_arguments_admitted(&args(refused), &env), "{refused:?}");
    }
    let git_dir = vec![(BString::from("GIT_DIR"), BString::from("/other/.git"))];
    assert!(!git_arguments_admitted(
        &args(&["rev-parse", "HEAD"]),
        &git_dir
    ));

    for admitted in [
        &["-c", "import sys; print(sys.version)"][..],
        &["-E", "-c", "import sysconfig; print(sysconfig.get_paths())"],
        &["-V"],
        &["--version"],
    ] {
        assert!(python_arguments_admitted(&args(admitted)), "{admitted:?}");
    }
    for refused in [
        &["-c", "import time; print(time.time())"][..],
        &["-c", "print(open('/work/x').read())"],
        &["-c", "import subprocess"],
        &["-m", "venv", "/work/venv"],
        &["/work/script.py"],
        &["-c"],
    ] {
        assert!(!python_arguments_admitted(&args(refused)), "{refused:?}");
    }
    for name in ["python", "python3", "python3.14"] {
        assert!(is_python_name(name), "{name}");
    }
    for name in ["pythonw", "python-config", "python3-config", "ipython"] {
        assert!(!is_python_name(name), "{name}");
    }
    assert_eq!(python_version("python3.14"), Some("3.14"));
    assert_eq!(python_version("python3"), None);
    assert_eq!(python_version("python3.x"), None);
    for versioned in [
        "/opt/homebrew/Cellar/git/2.55.0/bin/git",
        "/opt/homebrew/Cellar/python@3.14/3.14.6/Frameworks/Python.framework/Versions/3.14/bin/python3.14",
        "/Users/me/.pyenv/versions/3.12.1/bin/python3.12",
    ] {
        let program = Path::new(versioned);
        assert_eq!(
            installation_prefix(program),
            program
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
            "{versioned}"
        );
    }
    for shared in [
        "/usr/bin/git",
        "/usr/local/bin/python3.12",
        "/opt/homebrew/bin/git",
        "/opt/py/git",
        // A prefix that names no version can change in place.
        "/opt/py/bin/python3.12",
        "/opt/miniconda3/bin/python3",
    ] {
        assert_eq!(installation_prefix(Path::new(shared)), None, "{shared}");
    }
}

/// Real `-c` snippets of the bundled `FindPython/Support.cmake`.
const FIND_PYTHON_SNIPPETS: &[&str] = &[
    "import sys; sys.stdout.write('.'.join([str(x) for x in sys.version_info[:3]]))",
    "import sys; sys.stdout.write(str(sys.version_info[0]))",
    "import sys, struct; sys.stdout.write(str(struct.calcsize('P')))",
    "import sys, sysconfig; sys.stdout.write(sysconfig.get_platform())",
    "import sys; sys.stdout.write(str(sys.maxsize > 2**32))",
    "import sys; import sysconfig; sys.stdout.write(sysconfig.get_platform())",
    "import sys; sys.stdout.write(sys.copyright)",
    "\nimport sys\ntry:\n    import sysconfig\n    sys.stdout.write(';'.join([\n        \
     sysconfig.get_config_var('base') or '',\n        \
     sysconfig.get_config_var('installed_base') or '',\n    ]))\n\
     except Exception:\n    from distutils import sysconfig\n    \
     sys.stdout.write(';'.join([\n        sysconfig.PREFIX,\n        sysconfig.EXEC_PREFIX,\n    ]))\n",
    "\nimport sys\ntry:\n    import sysconfig\n    sys.stdout.write(';'.join([\n        \
     sysconfig.get_path('platinclude'),\n        sysconfig.get_path('platinclude', sys.argv[1]),\n        \
     sysconfig.get_path('include'),\n        sysconfig.get_path('include', sys.argv[1]),\n    ]))\n\
     except Exception:\n    from distutils import sysconfig\n    \
     sys.stdout.write(sysconfig.get_python_inc(plat_specific=True))\n",
    "\nimport sys\ntry:\n    import sysconfig\n    \
     sys.stdout.write(sysconfig.get_config_var('EXT_SUFFIX') or '')\n\
     except Exception:\n    from distutils import sysconfig\n    \
     sys.stdout.write(sysconfig.get_config_var('EXT_SUFFIX') or '')\n",
    "\nimport sys\nimport sysconfig\ntry:\n    \
     sys.stdout.write(sysconfig.get_config_var('ABIFLAGS'))\n\
     except Exception:\n    \
     sys.stdout.write('t' if sysconfig.get_config_var('Py_GIL_DISABLED') == 1 else '<none>')\n",
    "\nimport sys\nif sys.version_info >= (3, 10):\n    import sysconfig\n    \
     sys.stdout.write(';'.join([\n        sysconfig.get_path('stdlib'),\n        \
     sysconfig.get_path('platstdlib'),\n        sysconfig.get_path('purelib'),\n        \
     sysconfig.get_path('platlib'),\n    ]))\n",
    "\nimport sys\ntry:\n    import numpy\n    sys.stdout.write(numpy.get_include())\n\
     except Exception:\n    pass\n",
    "\nimport sys\ntry:\n    import numpy\n    sys.stdout.write(numpy.__version__)\n\
     except Exception:\n    pass\n",
    "import platform; print(platform.machine(), platform.python_implementation())",
    "import sys; sys.stdout.write(sys.prefix + ';' + ';'.join(sys.path))",
];

#[test]
fn python_snippets_admit_find_python_queries_and_refuse_bypasses() {
    for snippet in FIND_PYTHON_SNIPPETS {
        assert!(python_snippet_admitted(snippet), "{snippet}");
    }
    for refused in [
        // Whitespace, a line continuation, or parentheses before `(` or
        // around `.` hide nothing.
        "print(open ('/work/x').read())",
        "print(open\t('/work/x'))",
        "import os; os . read(0, 10)",
        "import os; os.\\\nread(0, 10)",
        "import os; (os\n.stat)('/work/x')",
        "f = open; f('/work/x')",
        "exec('print(1)')",
        "eval('1')",
        "compile('1', 'f', 'exec')",
        "getattr(__builtins__, 'open')('/work/x')",
        "import builtins; builtins.open('/work/x')",
        "__import__('os').listdir('/')",
        "import importlib; importlib.import_module('os')",
        // `FindPython` checks ABI suffixes with `importlib.machinery`, which
        // stays live.
        "import sys\nimport importlib.machinery\nsys.stdout.write(';'.join(importlib.machinery.EXTENSION_SUFFIXES))",
        "import ctypes",
        "import shutil; shutil.which('cc')",
        "import tempfile",
        "import pathlib; pathlib.Path('/x').read_text()",
        "import io",
        "import sys; sys.stdin.read()",
        "print(input())",
        "import os; os.read(0, 1)",
        "import os; os.access('/x', os.R_OK)",
        "import os; os.readlink('/x')",
        "import os; os.stat('/x')",
        "import os; os.lstat('/x')",
        "import os; os.path.join('a', 'b')",
        "from os import path",
        "from os import (path)",
        "from os import getcwd, path as p",
        "import os.path as p",
        "import os; os.getppid()",
        "import os; os.getloadavg()",
        "import os as o; o.listdir('/')",
        "import os as o; o.path.exists('/x')",
        "import datetime",
        "import random",
        "import uuid",
        "import socket",
        "import urllib.request",
        "import http.client",
        "import subprocess",
        "import os; os.popen('ls')",
        "import os; os.system('ls')",
        "import os; os.fork()",
        "import os; os.posix_spawn('/bin/ls', [], {})",
        "import os; os.spawnv(0, '/bin/ls', [])",
        "import os; os.execv('/bin/ls', [])",
        "import glob",
        "import os; os.scandir('/')",
        "import os; os.walk('/')",
        "import sys; sys.modules['os'].read(0, 1)",
        "().__class__.__base__.__subclasses__()",
        "import platform; platform.node()",
        "import platform; print(platform.uname())",
        "import operator; operator.attrgetter('x')",
        "vars(object)",
        // Python normalizes other letters in names, such as a full-width `open`.
        "\u{ff4f}pen('/x')",
    ] {
        assert!(!python_snippet_admitted(refused), "{refused:?}");
    }
    assert!(
        python_name_chains("from os import path, sep as s")
            .contains(&vec!["os".to_owned(), "path".to_owned()])
    );
    let env = |name: &str, value: &str| vec![(BString::from(name), BString::from(value))];
    assert!(python_environment_admitted(&env("PYTHONPATH", "/p")));
    assert!(python_environment_admitted(&env("PYTHONHOME", "")));
    for name in ["PYTHONHOME", "PYTHONUSERBASE", "PYTHONSTARTUP"] {
        assert!(!python_environment_admitted(&env(name, "/x")), "{name}");
    }
}

#[cfg(target_os = "macos")]
mod native;

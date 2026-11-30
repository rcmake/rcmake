use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rcmake_base::BString;
use rcmake_eval::{ProbeCacheMode, Services};
use rcmake_host::{
    Host, HostError, HostResult, ProcessResult, PureHost, ReadRange, RunOutput, path,
};

use super::super::{capture::CapturingHost, tests::interpreter};
use crate::ConfigureRuntime;

const TOOLCHAIN: &str = "/Library/Developer/CommandLineTools/usr/bin";
const SDK: &str = "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk";
const PROJECT: &str = "\
cmake_minimum_required(VERSION 4.5)
project(Probes NONE)
set(CMAKE_SYSTEM_NAME Darwin)
set(CMAKE_C_COMPILER /usr/bin/cc)
set(CMAKE_C_COMPILER_ID AppleClang)
set(CMAKE_OSX_SYSROOT /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk)
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    inner: Arc<PureHost>,
    host: Arc<dyn Host>,
    runs: Arc<AtomicUsize>,
    speculative: Arc<AtomicUsize>,
    /// The `LC_ALL` value of each include search query.
    searches: Arc<std::sync::Mutex<Vec<Option<BString>>>>,
    /// The program of each process request, in order.
    processes: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Fixture {
    fn new(commands: &str) -> HostResult<Self> {
        let root = Path::new("/work/probes");
        let executable = root.join("bin/rcmake");
        let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
        let lists = format!("{PROJECT}{commands}");
        inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
        for file in [
            executable,
            "/usr/bin/xcrun".into(),
            "/usr/bin/cc".into(),
            "/usr/bin/c++".into(),
            Path::new(TOOLCHAIN).join("clang"),
            Path::new(TOOLCHAIN).join("clang++"),
            Path::new(TOOLCHAIN).join("ld"),
            Path::new(SDK).join("SDKSettings.json"),
            Path::new(SDK).join("usr/lib/libSystem.tbd"),
        ] {
            inner.seed_file(&file, b"fixture")?;
        }
        inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache"));
        inner.sleep(Duration::from_secs(4));
        let runs = Arc::new(AtomicUsize::new(0));
        let speculative = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&runs);
        let worker_count = Arc::clone(&speculative);
        let searches = Arc::new(std::sync::Mutex::new(Vec::new()));
        let search_log = Arc::clone(&searches);
        let processes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let process_log = Arc::clone(&processes);
        inner.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected a process."))?;
            process_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(command.program.to_string());
            if command.program == "/usr/bin/xcrun" {
                let tool = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
                return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
            }
            if command.args.iter().any(|arg| arg == "-E")
                && command.args.iter().any(|arg| arg == "-v")
            {
                let locale = request
                    .env
                    .iter()
                    .find(|(name, _)| name == "LC_ALL")
                    .map(|(_, value)| value.clone());
                search_log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(locale);
                let mut output = success(Vec::new());
                output.stderr = format!(
                    "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
                )
                .into_bytes();
                return Ok(output);
            }
            if command.program == format!("{TOOLCHAIN}/clang").as_str()
                || command.program == format!("{TOOLCHAIN}/clang++").as_str()
            {
                let data = match command.args.as_slice() {
                    [flag] if flag == "-print-resource-dir" => {
                        b"/fixture/clang/resource\n".to_vec()
                    }
                    [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                    [flag] if flag == "-v" => Vec::new(),
                    _ => return Err(HostError::unsupported("Unexpected compiler query.")),
                };
                return Ok(success(data));
            }
            if command.program != "/usr/bin/cc" && command.program != "/usr/bin/c++" {
                return Err(HostError::unsupported(format!(
                    "Unexpected process: {}",
                    command.program
                )));
            }
            let is_pool_worker = std::thread::current().name() == Some("rcmake-probe");
            count.fetch_add(1, Ordering::Relaxed);
            if is_pool_worker {
                worker_count.fetch_add(1, Ordering::Relaxed);
                if host.env_get(b"RCMAKE_MEASURE_PROBE_INTERVALS").is_some()
                    && command.args.iter().any(|arg| arg == "-c")
                {
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            // A flag that starts with `-Wbad-` fails the compile.
            if command.args.iter().any(|arg| arg.starts_with(b"-Wbad-")) {
                return Ok(RunOutput {
                    stdout: Vec::new(),
                    stderr: b"error: unknown warning option\n".to_vec(),
                    results: vec![ProcessResult::Exited(1)],
                });
            }
            let argument = |flag: &[u8]| {
                command.args.windows(2).find_map(|pair| match pair {
                    [key, value] if key.as_slice() == flag => {
                        Some(request.cwd.join(path::to_native(value)))
                    }
                    _ => None,
                })
            };
            let out = argument(b"-o")
                .ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
            host.seed_file(&out, b"test binary")?;
            if let Some(deps) = argument(b"-MF") {
                let source = command
                    .args
                    .iter()
                    .find(|arg| {
                        arg.ends_with(b".c") || arg.ends_with(b".cpp") || arg.ends_with(b".cxx")
                    })
                    .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
                host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
            }
            if command.args.iter().any(|arg| arg == "-dependency_info") {
                let deps = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
                let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
                host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
            }
            Ok(success(b"compiler output\n".to_vec()))
        })?;

        let system = rcmake_host::SystemInfo {
            sysname: "Darwin".into(),
            cpu_count: 4,
            physical_cpu_count: 0,
            total_memory: 16 << 30,
            ..inner.system()
        };
        let host = CapturingHost::for_test(inner.clone(), root, system);
        Ok(Self {
            inner,
            host,
            runs,
            speculative,
            searches,
            processes,
        })
    }

    fn configure(
        &self,
        mode: ProbeCacheMode,
        jobs: usize,
        names: &[&[u8]],
    ) -> TestResult<Vec<BString>> {
        self.configure_in("/work/build", mode, jobs, names)
    }

    fn configure_in(
        &self,
        build: &str,
        mode: ProbeCacheMode,
        jobs: usize,
        names: &[&[u8]],
    ) -> TestResult<Vec<BString>> {
        self.configure_in_with_languages(build, mode, jobs, None, names)
    }

    fn configure_with_languages(
        &self,
        mode: ProbeCacheMode,
        jobs: usize,
        languages: &str,
        names: &[&[u8]],
    ) -> TestResult<Vec<BString>> {
        self.configure_in_with_languages("/work/build", mode, jobs, Some(languages), names)
    }

    fn configure_in_with_languages(
        &self,
        build: &str,
        mode: ProbeCacheMode,
        jobs: usize,
        languages: Option<&str>,
        names: &[&[u8]],
    ) -> TestResult<Vec<BString>> {
        let root = Path::new("/work/probes");
        let build = Path::new(build);
        let mut services = Services::default();
        services.speed.probe_cache = mode;
        services.speed.probe_jobs = NonZeroUsize::new(jobs);
        let mut runtime = ConfigureRuntime::new(self.host.clone(), root, build, &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        if let Some(languages) = languages {
            interp
                .cx()
                .project()
                .global
                .props
                .set("ENABLED_LANGUAGES".into(), languages.into());
        }
        self.inner.sleep(Duration::from_secs(4));
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        assert_eq!(
            outcome.exit_code,
            0,
            "stderr: {}",
            self.inner.stream_bytes(rcmake_host::Stream::Stderr)
        );
        let values = names
            .iter()
            .map(|name| interp.cx().var_or_empty(name))
            .collect();
        Ok(values)
    }
}

/// The observable result of one configure for the wrapper speculation tests.
struct WrapperRun {
    /// Values of the requested variables.
    values: Vec<BString>,
    /// The cache entries, one `name:type=value` line each, sorted.
    cache: String,
    /// `wrapper_planned` and `wrapper_adopted` of `RCMAKE_PROBE_STATS=1`.
    planned: u64,
    adopted: u64,
    /// Planned (`true`) and foreground (`false`) probe keys in order.
    trail: Vec<(bool, rcmake_store::Digest)>,
    /// Compiles in the foreground and in the pool.
    runs: usize,
    /// Compiles in the pool.
    speculative: usize,
    /// Admission counts of `RCMAKE_PROBE_STATS=1`: admitted calls, and calls that
    /// bypassed the cache for an unverified execution.
    admitted: u64,
    unverified: u64,
}

impl Fixture {
    /// Configure with `jobs` probe jobs.
    fn configure_wrapper(
        &self,
        jobs: usize,
        languages: &str,
        names: &[&[u8]],
    ) -> TestResult<WrapperRun> {
        self.configure_wrapper_in("/work/build", None, jobs, languages, names)
    }

    /// Configure in `build` with `jobs` probe jobs and with `generator`.
    fn configure_wrapper_in(
        &self,
        build: &str,
        generator: Option<rcmake_model::GeneratorKind>,
        jobs: usize,
        languages: &str,
        names: &[&[u8]],
    ) -> TestResult<WrapperRun> {
        let root = Path::new("/work/probes");
        let build = Path::new(build);
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::ReadWrite;
        services.speed.probe_jobs = NonZeroUsize::new(jobs);
        let mut runtime = ConfigureRuntime::new(self.host.clone(), root, build, &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        {
            let mut cx = interp.cx();
            let project = cx.project();
            project
                .global
                .props
                .set("ENABLED_LANGUAGES".into(), languages.into());
            if generator.is_some() {
                project.generator = generator;
            }
        }
        self.inner.sleep(Duration::from_secs(4));
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        assert_eq!(
            outcome.exit_code,
            0,
            "stderr: {}",
            self.inner.stream_bytes(rcmake_host::Stream::Stderr)
        );
        let mut cx = interp.cx();
        let values = names.iter().map(|name| cx.var_or_empty(name)).collect();
        let mut cache: Vec<String> = cx
            .cache()
            .iter()
            .map(|(name, entry)| {
                format!(
                    "{}:{}={}",
                    String::from_utf8_lossy(name),
                    entry.ty.as_str(),
                    String::from_utf8_lossy(&entry.value)
                )
            })
            .collect();
        cache.sort();
        let probe = cx.session_data::<Arc<super::ProbeRuntime>>().cloned();
        let trail = probe
            .as_ref()
            .and_then(|runtime| runtime.wrapper.lock().ok().map(|state| state.trail.clone()))
            .unwrap_or_default();
        let count = |field: fn(&super::wrapper::WrapperStats) -> &std::sync::atomic::AtomicU64| {
            probe.as_ref().map_or(0, |runtime| {
                field(&runtime.wrapper_stats).load(Ordering::Relaxed)
            })
        };
        let stats = probe.as_ref().and_then(|runtime| runtime.stats.as_ref());
        let admitted = stats.map_or(0, |stats| stats.admitted.load(Ordering::Relaxed));
        let unverified = stats
            .and_then(|stats| {
                stats
                    .bypass
                    .get(super::BypassReason::UnverifiedExecution.index())
            })
            .map_or(0, |counter| counter.load(Ordering::Relaxed));
        Ok(WrapperRun {
            values,
            cache: cache.join("\n"),
            planned: count(|stats| &stats.planned),
            adopted: count(|stats| &stats.adopted),
            trail,
            runs: self.runs.load(Ordering::Relaxed),
            speculative: self.speculative.load(Ordering::Relaxed),
            admitted,
            unverified,
        })
    }
}

impl Fixture {
    /// Configure in `build` with one probe job, with `ignored` warnings off as
    /// `-Wno-<category>` turns them off.
    fn configure_ignoring(
        &self,
        build: &str,
        ignored: Option<rcmake_diag::DiagCategory>,
        names: &[&[u8]],
    ) -> TestResult<Vec<BString>> {
        let root = Path::new("/work/probes");
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::ReadWrite;
        services.speed.probe_jobs = NonZeroUsize::new(1);
        let mut runtime =
            ConfigureRuntime::new(self.host.clone(), root, Path::new(build), &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        if let Some(category) = ignored {
            interp
                .cx()
                .diag_state_mut()
                .set(category, rcmake_diag::DiagAction::Ignore, true);
        }
        self.inner.sleep(Duration::from_secs(4));
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        assert_eq!(
            outcome.exit_code,
            0,
            "stderr: {}",
            self.inner.stream_bytes(rcmake_host::Stream::Stderr)
        );
        Ok(names
            .iter()
            .map(|name| interp.cx().var_or_empty(name))
            .collect())
    }
}

#[test]
fn ignored_warning_categories_keep_probes_cacheable_and_keyed() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] NO_CACHE)\n",
    )?;
    let dev = Some(rcmake_diag::DiagCategory::Author);
    for build in ["/work/cold", "/work/warm"] {
        assert_eq!(
            fixture.configure_ignoring(build, dev, &[b"OK"])?,
            vec![BString::from("TRUE")]
        );
        // The warm configure takes the stored result.
        assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    }
    // The default warning state has another key, so the probe runs again.
    assert_eq!(
        fixture.configure_ignoring("/work/default", None, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 4);
    Ok(())
}

/// Configure `script` with one probe job and with four, and check that the
/// results and the cache are equal. Return the run with four jobs.
fn wrapper_matches_serial(
    script: &str,
    languages: &str,
    names: &[&[u8]],
    modules: bool,
) -> TestResult<(WrapperRun, WrapperRun)> {
    let serial = Fixture::new(script)?;
    let parallel = Fixture::new(script)?;
    if modules {
        seed_all_stock_check_modules(&serial)?;
        seed_all_stock_check_modules(&parallel)?;
    }
    let serial = serial.configure_wrapper(1, languages, names)?;
    let parallel = parallel.configure_wrapper(4, languages, names)?;
    assert_eq!(parallel.values, serial.values);
    assert_eq!(parallel.cache, serial.cache);
    assert_eq!(serial.planned, 0);
    assert_eq!(serial.adopted, 0);
    assert!(serial.trail.iter().all(|(planned, _)| !planned));
    Ok((serial, parallel))
}

/// Check that each planned key is the key of a later foreground probe.
fn assert_recipe_parity(run: &WrapperRun) {
    for (index, (planned, key)) in run.trail.iter().enumerate() {
        if *planned {
            assert!(
                run.trail
                    .get(index + 1..)
                    .unwrap_or_default()
                    .iter()
                    .any(|(planned, later)| !planned && later == key),
                "planned key {index} has no foreground probe: {:?}",
                run.trail
            );
        }
    }
}

/// A C++ compiler for the wrapper speculation fixtures, with the defines and flags
/// on the compile line.
const WRAPPER_TOOLS: &str = "\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_COMPILER /usr/bin/c++)
set(CMAKE_CXX_COMPILER_ID AppleClang)
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_LINK_EXECUTABLE \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
";

/// A macro chain writes the probe source with `file(WRITE)` into `CMakeTmp`,
/// switches the source for a `-Werror` flag, and runs the old `<bindir>`
/// signature. No stock lookahead knows this chain.
const MACRO_CHAIN: &str = "\
macro(probe_flag flag var)
  set(_src \"${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/src.c\")
  if(\"${flag}\" MATCHES \"^-Werror\")
    file(WRITE \"${_src}\" \"int main(void) { return 0; }\\n/* werror */\\n\")
  else()
    file(WRITE \"${_src}\" \"int main(void) { return 0; }\\n\")
  endif()
  TRY_COMPILE(${var} ${CMAKE_BINARY_DIR} ${_src} COMPILE_DEFINITIONS ${flag} OUTPUT_VARIABLE _out)
  if(${var})
    list(APPEND PROBE_FLAGS ${flag})
  endif()
endmacro()
macro(probe_flags)
  foreach(f ${ARGN})
    string(MAKE_C_IDENTIFIER \"HAVE_${f}\" v)
    probe_flag(${f} ${v})
  endforeach()
endmacro()
probe_flags(-Wall -Werror=return-type -Wextra -Wshadow -Wformat)
";

/// A function wraps `check_cxx_source_compiles()`, and each call is independent.
const SOURCE_WRAPPER: &str = "\
include(CheckCXXSourceCompiles)
function(check_feature name body)
  check_cxx_source_compiles(\"${body}\" HAVE_${name})
endfunction()
check_feature(A \"int main() { return 0; }\")
check_feature(B \"int main() { return 1; }\")
check_feature(C \"int main() { return 2; }\")
check_feature(D \"int main() { return 3; }\")
";

/// A function checks a flag with the flags that passed before, and gives the
/// accumulated flags to its caller with `PARENT_SCOPE`.
const FLAG_ACCUMULATION: &str = "\
include(CheckCXXCompilerFlag)
function(add_flag_if_supported flag)
  string(MAKE_C_IDENTIFIER \"HAVE_${flag}\" var)
  set(CMAKE_REQUIRED_FLAGS \"${SUPPORTED_FLAGS}\")
  check_cxx_compiler_flag(\"${flag}\" ${var})
  if(${var})
    set(SUPPORTED_FLAGS \"${SUPPORTED_FLAGS} ${flag}\" PARENT_SCOPE)
  endif()
endfunction()
foreach(flag IN ITEMS -Wall -Wextra -Wshadow -Wformat)
  add_flag_if_supported(${flag})
endforeach()
";

#[test]
fn wrapper_speculation_plans_a_macro_chain_with_file_write_and_bindir_signature() -> TestResult {
    let script = format!("{WRAPPER_TOOLS}{MACRO_CHAIN}");
    let names = [
        b"PROBE_FLAGS".as_slice(),
        b"HAVE__Wall",
        b"HAVE__Werror_return_type",
        b"HAVE__Wformat",
    ];
    let (serial, parallel) = wrapper_matches_serial(&script, "C", &names, false)?;
    assert_eq!(
        serial.values[0],
        "-Wall;-Werror=return-type;-Wextra;-Wshadow;-Wformat"
    );
    assert!(parallel.planned >= 3, "planned={}", parallel.planned);
    assert!(parallel.adopted >= 1, "adopted={}", parallel.adopted);
    assert_eq!(parallel.runs, serial.runs, "trail={:?}", parallel.trail);
    Ok(())
}

#[test]
fn wrapper_speculation_plans_independent_calls_of_a_source_check_wrapper() -> TestResult {
    let script = format!("{WRAPPER_TOOLS}{SOURCE_WRAPPER}");
    let names = [b"HAVE_A".as_slice(), b"HAVE_B", b"HAVE_C", b"HAVE_D"];
    let (serial, parallel) = wrapper_matches_serial(&script, "C;CXX", &names, true)?;
    assert_eq!(serial.values, vec![BString::from("1"); 4]);
    assert!(parallel.planned >= 3, "planned={}", parallel.planned);
    assert!(parallel.adopted >= 1, "adopted={}", parallel.adopted);
    assert_eq!(parallel.runs, serial.runs, "trail={:?}", parallel.trail);
    Ok(())
}

#[test]
fn wrapper_speculation_follows_parent_scope_flag_accumulation() -> TestResult {
    let script = format!("{WRAPPER_TOOLS}{FLAG_ACCUMULATION}");
    let names = [
        b"SUPPORTED_FLAGS".as_slice(),
        b"HAVE__Wall",
        b"HAVE__Wformat",
    ];
    let (serial, parallel) = wrapper_matches_serial(&script, "C;CXX", &names, true)?;
    assert_eq!(serial.values[0], " -Wall -Wextra -Wshadow -Wformat");
    assert!(parallel.planned >= 3, "planned={}", parallel.planned);
    assert!(parallel.adopted >= 1, "adopted={}", parallel.adopted);
    assert_eq!(parallel.runs, serial.runs, "trail={:?}", parallel.trail);
    Ok(())
}

#[test]
fn wrapper_speculation_misprediction_retires_stale_predictions() -> TestResult {
    // The shadow predicts that `-Wbad-flag-one` passes, so its later recipes carry
    // the flag. The foreground probe for `-Wextra` does not match a prediction.
    let script = format!(
        "{WRAPPER_TOOLS}\
include(CheckCCompilerFlag)
function(add_flag flag)
  string(MAKE_C_IDENTIFIER \"HAVE_${{flag}}\" var)
  set(CMAKE_REQUIRED_FLAGS \"${{ACCUMULATED}}\")
  check_c_compiler_flag(\"${{flag}}\" ${{var}})
  if(${{var}})
    set(ACCUMULATED \"${{ACCUMULATED}} ${{flag}}\" PARENT_SCOPE)
  endif()
endfunction()
foreach(flag IN ITEMS -Wall -Wbad-flag-one -Wextra -Wshadow -Wformat)
  add_flag(${{flag}})
endforeach()
"
    );
    let names = [
        b"ACCUMULATED".as_slice(),
        b"HAVE__Wbad_flag_one",
        b"HAVE__Wextra",
    ];
    let (serial, parallel) = wrapper_matches_serial(&script, "C", &names, true)?;
    assert_eq!(serial.values[0], " -Wall -Wextra -Wshadow -Wformat");
    assert_eq!(serial.values[1], "");
    // A foreground probe after a prediction was not predicted, and a refill
    // followed it.
    let trail = &parallel.trail;
    let miss = trail
        .iter()
        .enumerate()
        .position(|(index, (planned, key))| {
            !planned
                && trail
                    .get(..index)
                    .unwrap_or_default()
                    .iter()
                    .any(|(planned, _)| *planned)
                && !trail
                    .get(..index)
                    .unwrap_or_default()
                    .iter()
                    .any(|(planned, earlier)| *planned && earlier == key)
        });
    let miss = miss.ok_or_else(|| format!("no misprediction: {trail:?}"))?;
    assert!(
        trail
            .get(miss + 1..)
            .unwrap_or_default()
            .iter()
            .any(|(planned, _)| *planned),
        "no refill after the misprediction: {trail:?}"
    );
    Ok(())
}

#[test]
fn wrapper_speculation_runs_after_a_store_miss_but_not_after_a_store_hit() -> TestResult {
    let script = format!("{WRAPPER_TOOLS}{MACRO_CHAIN}");
    let names = [b"PROBE_FLAGS".as_slice(), b"HAVE__Wall"];
    let fixture = Fixture::new(&script)?;
    let planned = |run: &WrapperRun| run.trail.iter().filter(|(planned, _)| *planned).count();
    // Cold: each foreground probe misses the store, so a shadow plans the next ones.
    let cold = fixture.configure_wrapper_in("/work/cold", None, 4, "C", &names)?;
    assert!(planned(&cold) >= 1, "trail={:?}", cold.trail);
    assert!(cold.planned >= 1, "planned={}", cold.planned);
    // Warm: each foreground probe hits the store, so no shadow runs.
    let warm = fixture.configure_wrapper_in("/work/warm", None, 4, "C", &names)?;
    assert_eq!(warm.values, cold.values);
    assert_eq!(warm.runs, cold.runs, "the warm configure compiled");
    assert!(warm.trail.iter().any(|(planned, _)| !planned));
    assert_eq!(planned(&warm), 0, "trail={:?}", warm.trail);
    assert_eq!(warm.planned, 0);
    Ok(())
}

#[test]
fn wrapper_speculation_runs_no_process_for_an_uncached_compiler() -> TestResult {
    // The shadow predicts that `-Wbad-flag` passes, so it takes the branch that
    // switches to a compiler with no cached evidence. The foreground does not.
    let script = format!(
        "{WRAPPER_TOOLS}\
macro(probe var flag)
  try_compile(${{var}} SOURCE_FROM_CONTENT main.c \"int main(void) {{ return 0; }}\\n\"
    COMPILE_DEFINITIONS ${{flag}} NO_CACHE)
endmacro()
probe(HAVE_A -Wall)
probe(HAVE_BAD -Wbad-flag)
if(HAVE_BAD)
  set(CMAKE_C_COMPILER /work/probes/uncached-gcc)
  set(CMAKE_C_COMPILER_ID GNU)
  probe(HAVE_C -Wextra)
endif()
"
    );
    let fixture = Fixture::new(&script)?;
    fixture
        .inner
        .seed_file(Path::new("/work/probes/uncached-gcc"), b"fixture")?;
    let run = fixture.configure_wrapper(4, "C", &[b"HAVE_A".as_slice(), b"HAVE_BAD"])?;
    assert_eq!(
        run.values,
        vec![BString::from("TRUE"), BString::from("FALSE")]
    );
    // The shadow planned the probe of `-Wbad-flag` before it reached the branch.
    assert!(
        run.planned >= 1,
        "planned={} trail={:?}",
        run.planned,
        run.trail
    );
    let processes = fixture
        .processes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert!(
        !processes
            .iter()
            .any(|program| program.contains("uncached-gcc")),
        "the shadow ran a discovery process: {processes:?}"
    );
    Ok(())
}

#[test]
fn visual_studio_probes_bypass_the_probe_cache_and_speculation() -> TestResult {
    let script = format!("{WRAPPER_TOOLS}{SOURCE_WRAPPER}");
    let names = [b"HAVE_A".as_slice(), b"HAVE_B", b"HAVE_C", b"HAVE_D"];
    let fixture = Fixture::new(&script)?;
    seed_all_stock_check_modules(&fixture)?;
    fixture.inner.env_set(b"RCMAKE_PROBE_STATS", Some(b"1"));
    let vs = Some(rcmake_model::GeneratorKind::VisualStudio(
        rcmake_model::VsVersion::Vs17,
    ));
    let cold = fixture.configure_wrapper_in("/work/vs-cold", vs, 4, "C;CXX", &names)?;
    assert_eq!(cold.values, vec![BString::from("1"); 4]);
    assert_eq!(cold.admitted, 0);
    assert!(cold.unverified >= 4, "unverified={}", cold.unverified);
    assert_eq!(cold.planned, 0, "trail={:?}", cold.trail);
    assert_eq!(cold.speculative, 0);
    // A second configure takes no stored result: each probe builds again.
    let warm = fixture.configure_wrapper_in("/work/vs-warm", vs, 4, "C;CXX", &names)?;
    assert_eq!(warm.values, cold.values);
    assert_eq!(warm.runs, cold.runs * 2);
    assert_eq!(warm.speculative, 0);

    // The same project with the default generator speculates.
    let fixture = Fixture::new(&script)?;
    seed_all_stock_check_modules(&fixture)?;
    fixture.inner.env_set(b"RCMAKE_PROBE_STATS", Some(b"1"));
    let ninja = fixture.configure_wrapper_in("/work/ninja", None, 4, "C;CXX", &names)?;
    assert!(ninja.admitted >= 4, "admitted={}", ninja.admitted);
    assert!(ninja.planned >= 1, "planned={}", ninja.planned);
    Ok(())
}

#[test]
fn shadow_include_refuses_files_outside_the_stock_modules() -> TestResult {
    use rcmake_host::WriteMode;

    let host = PureHost::new("/work/probes".into(), "/work/probes/bin/rcmake".into());
    let host: Arc<dyn Host> = Arc::new(host);
    let mut interp = interpreter(Arc::clone(&host), Path::new("/work/probes"))?;
    let mut cx = interp.cx();
    let modules = cx.cmake_root().join("Modules");
    let text = modules.display().to_string();
    // `<CMAKE_ROOT>/Modules/../../proj` names this directory.
    let proj = Path::new("/work/probes/proj");
    host.write(&modules.join("Stock.cmake"), b"", WriteMode::Truncate)?;
    host.create_dir_all(proj)?;
    for name in ["Evil.cmake", "Stock.cmake"] {
        host.write(&proj.join(name), b"", WriteMode::Truncate)?;
    }
    host.symlink(&proj.join("Evil.cmake"), &modules.join("Linked.cmake"))?;
    host.symlink(proj, &modules.join("escape"))?;
    let check = |cx: &mut rcmake_eval::Cx<'_>, module_path: &str, name: &str| {
        cx.set_var(b"CMAKE_MODULE_PATH", module_path.into());
        super::wrapper::includes_stock_module(cx, &modules, name.as_bytes())
    };
    assert!(check(&mut cx, "", "Stock"));
    assert!(check(&mut cx, &text, "Stock"));
    assert!(check(&mut cx, "", &format!("{text}/Stock.cmake")));
    // `include(Stock)` reads `<proj>/Stock.cmake` through the `..` entry.
    let dotdot = format!("{text}/../../proj");
    assert!(!check(&mut cx, &dotdot, "Stock"));
    assert!(!check(&mut cx, &dotdot, "Evil"));
    // A relative entry of the module path.
    assert!(!check(&mut cx, "../proj", "Stock"));
    assert!(!check(&mut cx, "cmake/Modules", "Stock"));
    // An absolute entry outside the stock modules comes first in the search.
    assert!(!check(&mut cx, "/work/probes/proj", "Stock"));
    // Symbolic links in the stock modules that point out of them.
    assert!(!check(&mut cx, "", "Linked"));
    assert!(!check(&mut cx, "", "escape/Evil"));
    assert!(!check(&mut cx, &format!("{text}/escape"), "Evil"));
    assert!(!check(&mut cx, "", &format!("{text}/Linked.cmake")));
    assert!(!check(
        &mut cx,
        "",
        &format!("{text}/../../proj/Evil.cmake")
    ));
    Ok(())
}

#[test]
fn wrapper_speculation_plans_the_foreground_recipe_of_each_probe() -> TestResult {
    for (script, languages, modules) in [
        (format!("{WRAPPER_TOOLS}{MACRO_CHAIN}"), "C", false),
        (format!("{WRAPPER_TOOLS}{SOURCE_WRAPPER}"), "C;CXX", true),
        (format!("{WRAPPER_TOOLS}{FLAG_ACCUMULATION}"), "C;CXX", true),
    ] {
        let fixture = Fixture::new(&script)?;
        if modules {
            seed_all_stock_check_modules(&fixture)?;
        }
        let run = fixture.configure_wrapper(4, languages, &[])?;
        assert!(
            run.trail.iter().any(|(planned, _)| *planned),
            "no planned probe: {script}"
        );
        assert_recipe_parity(&run);
    }
    Ok(())
}

fn success(stdout: Vec<u8>) -> RunOutput {
    RunOutput {
        stdout,
        results: vec![ProcessResult::Exited(0)],
        ..Default::default()
    }
}

#[test]
fn warm_probe_hits_in_a_different_build_directory() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] NO_CACHE)\n",
    )?;
    for build in ["/work/cold", "/work/warm"] {
        assert_eq!(
            fixture.configure_in(build, ProbeCacheMode::ReadWrite, 1, &[b"OK"])?,
            vec![BString::from("TRUE")]
        );
        assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    }
    Ok(())
}

#[test]
fn probes_in_different_locales_share_one_include_search_in_the_c_locale() -> TestResult {
    let fixture = Fixture::new(
        "set(ENV{LC_ALL} C)
try_compile(FIRST SOURCE_FROM_CONTENT first.c [[#include <stdio.h>
int main(void) { return 0; }]] NO_CACHE)
set(ENV{LC_ALL} de_DE.UTF-8)
try_compile(SECOND SOURCE_FROM_CONTENT second.c [[#include <stdlib.h>
int main(void) { return 1; }]] NO_CACHE)
unset(ENV{LC_ALL})
",
    )?;
    assert_eq!(
        fixture.configure(ProbeCacheMode::ReadWrite, 1, &[b"FIRST", b"SECOND"])?,
        vec![BString::from("TRUE"), BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 4);
    let searches = fixture
        .searches
        .lock()
        .map_err(|_| "search log lock poisoned")?
        .clone();
    assert_eq!(searches, vec![Some(BString::from("C"))]);
    Ok(())
}

#[test]
fn external_source_content_invalidates_a_relocated_probe() -> TestResult {
    let source = Path::new("/work/probes/external.c");
    let fixture = Fixture::new("try_compile(OK SOURCES /work/probes/external.c NO_CACHE)\n")?;
    fixture
        .inner
        .seed_file(source, b"int main(void) { return 0; }\n")?;
    fixture.inner.sleep(Duration::from_secs(4));
    for build in ["/work/cold", "/work/warm"] {
        let values = fixture.configure_in(build, ProbeCacheMode::ReadWrite, 1, &[b"OK"])?;
        assert_eq!(values, [BString::from("TRUE")]);
        assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    }
    fixture
        .inner
        .seed_file(source, b"int main(void) { return 1; }\n")?;
    fixture.inner.sleep(Duration::from_secs(4));
    let values = fixture.configure_in("/work/edited", ProbeCacheMode::ReadWrite, 1, &[b"OK"])?;
    assert_eq!(values, [BString::from("TRUE")]);
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 4);
    Ok(())
}

#[test]
fn warm_probe_replays_output_and_copy_without_a_compiler() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] COPY_FILE copied OUTPUT_VARIABLE OUT NO_CACHE)\n",
    )?;
    let check = || fixture.configure(ProbeCacheMode::ReadWrite, 1, &[b"OK", b"OUT"]);
    let first = check()?;
    assert_eq!(first.first().ok_or("Missing probe result.")?, "TRUE");
    assert!(
        first
            .last()
            .ok_or("Missing output variable.")?
            .ends_with(b"compiler output\n\n")
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    let copy = Path::new("/work/probes/copied");
    fixture.inner.remove_file(copy)?;
    let second = check()?;
    assert_eq!(second.first(), first.first());
    assert!(
        second
            .last()
            .ok_or("Missing output variable.")?
            .ends_with(b"compiler output\n\n")
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture.inner.read(copy, ReadRange::All { limit: 64 })?,
        b"test binary"
    );
    let readonly = fixture.configure(ProbeCacheMode::ReadOnly, 1, &[b"OK", b"OUT"])?;
    assert_eq!(readonly.first(), second.first());
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    let verified = fixture.configure(ProbeCacheMode::Verify, 1, &[b"OK", b"OUT"])?;
    assert_eq!(verified.first(), second.first());
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 4);
    Ok(())
}

#[test]
fn speculative_jobs_match_serial_probe_results() -> TestResult {
    let script = "\
set(CMAKE_CXX_COMPILER /usr/bin/c++)
set(CMAKE_CXX_COMPILER_ID AppleClang)
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_LINK_EXECUTABLE \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(FIRST SOURCE_FROM_CONTENT main.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
try_compile(SECOND SOURCE_FROM_CONTENT second.cpp [[int main() { return 2; }]] NO_CACHE NO_LOG)
try_compile(THIRD SOURCE_FROM_CONTENT third.c [[int main(void) { return 3; }]] NO_CACHE NO_LOG)
try_compile(FOURTH SOURCE_FROM_CONTENT fourth.c [[int main(void) { return 4; }]] NO_CACHE NO_LOG)
try_compile(FIFTH SOURCE_FROM_CONTENT fifth.cpp [[int main() { return 5; }]] NO_CACHE NO_LOG)
";
    let serial = Fixture::new(script)?;
    let names = [
        b"FIRST".as_slice(),
        b"SECOND",
        b"THIRD",
        b"FOURTH",
        b"FIFTH",
    ];
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);
    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = Fixture::new(script)?;
        parallel
            .inner
            .env_set(b"RCMAKE_MEASURE_PROBE_INTERVALS", Some(b"1"));
        assert_eq!(parallel.configure(mode, 4, &names)?, expected);
        assert!(parallel.speculative.load(Ordering::Relaxed) >= 2);
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={} parallel={} serial={}",
            parallel.speculative.load(Ordering::Relaxed),
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
        );
        if mode == ProbeCacheMode::Off {
            let records = parallel.inner.read(
                Path::new("/work/build/CMakeFiles/rcmake-probe-intervals.txt"),
                ReadRange::All { limit: 8192 },
            )?;
            let intervals = std::str::from_utf8(&records)?
                .lines()
                .filter_map(|line| {
                    let fields: Vec<_> = line.split_ascii_whitespace().collect();
                    let [scratch, start, end, "0"] = fields.as_slice() else {
                        return None;
                    };
                    Some((
                        *scratch,
                        start.parse::<u64>().ok()?,
                        end.parse::<u64>().ok()?,
                    ))
                })
                .collect::<Vec<_>>();
            assert!(
                intervals.iter().any(|(name, start, end)| {
                    intervals.iter().any(|(other, other_start, other_end)| {
                        name != other && start < other_end && other_start < end
                    })
                }),
                "{}",
                String::from_utf8_lossy(&records)
            );
            assert!(
                parallel
                    .inner
                    .metadata(Path::new("/work/probe-cache"), rcmake_host::Follow::No)
                    .is_err()
            );
        }
    }
    Ok(())
}

#[test]
fn optional_sdk_header_insertion_invalidates_a_warm_probe() -> TestResult {
    check_sdk_insertion(
        r#"
try_compile(OK SOURCE_FROM_CONTENT main.c [[
#if __has_include(<nested/optional.h>)
#include <nested/optional.h>
#endif
int main(void) { return 0; }
]] NO_CACHE)
"#,
    )
}

#[test]
fn pragma_operators_use_header_search_verification() -> TestResult {
    check_sdk_insertion(
        r#"
try_compile(OK SOURCE_FROM_CONTENT main.c [[
_Pragma("pack(1)")
int main(void) { return 0; }
]] NO_CACHE)
"#,
    )
}

fn check_sdk_insertion(project: &str) -> TestResult {
    let fixture = Fixture::new(project)?;
    let include = Path::new(SDK).join("usr/include/nested");
    fixture.inner.create_dir_all(&include)?;
    for (index, expected_runs) in [2, 2, 4, 4].into_iter().enumerate() {
        if index == 2 {
            fixture
                .inner
                .seed_file(&include.join("optional.h"), b"new")?;
        }
        assert_eq!(
            fixture.configure_in(
                &format!("/work/header-{index}"),
                ProbeCacheMode::ReadWrite,
                1,
                &[b"OK"]
            )?,
            [BString::from("TRUE")]
        );
        assert_eq!(fixture.runs.load(Ordering::Relaxed), expected_runs);
    }
    Ok(())
}

#[test]
fn uncertified_ninja_wrapper_bypasses_warm_probe_cache_while_native_ninja_hits() -> TestResult {
    use rcmake_model::GeneratorKind;

    let root = Path::new("/work/probes");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    let lists = format!(
        "set(CMAKE_MAKE_PROGRAM /bin/ninja CACHE FILEPATH \"\")\n\
         {PROJECT}\
         try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) {{ return 0; }}]] NO_CACHE)\n"
    );
    inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
    for file in [
        executable,
        "/usr/bin/xcrun".into(),
        "/usr/bin/cc".into(),
        "/usr/bin/c++".into(),
        Path::new(TOOLCHAIN).join("clang"),
        Path::new(TOOLCHAIN).join("clang++"),
        Path::new(TOOLCHAIN).join("ld"),
        Path::new(SDK).join("SDKSettings.json"),
        Path::new(SDK).join("usr/lib/libSystem.tbd"),
    ] {
        inner.seed_file(&file, b"fixture")?;
    }
    let ninja_path = Path::new("/bin/ninja");
    // Seed a certified native ELF Ninja binary.
    inner.seed_file(ninja_path, b"\x7fELF-ninja-v1")?;
    inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache"));
    inner.sleep(Duration::from_secs(4));

    let compiler_runs = Arc::new(AtomicUsize::new(0));
    let reject_child_ninja = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rejected_child_runs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&compiler_runs);
    let reject_child = Arc::clone(&reject_child_ninja);
    let rejected_runs = Arc::clone(&rejected_child_runs);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/bin/ninja" {
            assert_eq!(command.args.as_slice(), [BString::from("--version")]);
            if reject_child.load(Ordering::Relaxed)
                && request.cwd.to_string_lossy().contains("CMakeScratch")
            {
                rejected_runs.fetch_add(1, Ordering::Relaxed);
                return Ok(RunOutput {
                    stderr: b"wrapper rejected child cwd\n".to_vec(),
                    results: vec![ProcessResult::Exited(1)],
                    ..Default::default()
                });
            }
            return Ok(success(b"1.12.1\n".to_vec()));
        }
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str()
            || command.program == format!("{TOOLCHAIN}/clang++").as_str()
        {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported(format!(
                "Unexpected process: {}",
                command.program
            )));
        }
        count.fetch_add(1, Ordering::Relaxed);
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        cpu_count: 4,
        physical_cpu_count: 0,
        total_memory: 16 << 30,
        ..inner.system()
    };
    let host = CapturingHost::for_test(inner.clone(), root, system);
    let run_ninja_configure = |build: &str| -> TestResult<(i32, BString)> {
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::ReadWrite;
        services.speed.probe_jobs = NonZeroUsize::new(1);
        let mut runtime =
            ConfigureRuntime::new(host.clone(), root, Path::new(build), &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        interp.cx().project().generator = Some(GeneratorKind::Ninja);
        inner.sleep(Duration::from_secs(4));
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        Ok((outcome.exit_code, interp.cx().var_or_empty(b"OK")))
    };

    // 1. Cold run with native ELF Ninja v1 publishes a warm probe cache entry.
    assert_eq!(
        run_ninja_configure("/work/cold")?,
        (0, BString::from("TRUE"))
    );
    let after_cold = compiler_runs.load(Ordering::Relaxed);
    assert_eq!(after_cold, 2);

    // 2. Same native ELF Ninja v1 binary hits the warm cache (zero compiler calls) after
    //    verifying `--version` live in the child scratch directory.
    assert_eq!(
        run_ninja_configure("/work/warm-same-native")?,
        (0, BString::from("TRUE"))
    );
    assert_eq!(compiler_runs.load(Ordering::Relaxed), after_cold);

    // 3. Replacing Ninja with a DIFFERENT native ELF binary (such as a compiled wrapper) MUST
    //    invalidate warm probe reuse because the Ninja digest is bound in probe identity.
    inner.seed_file(ninja_path, b"\x7fELF-compiled-wrapper-v2")?;
    assert_eq!(
        run_ninja_configure("/work/warm-compiled-wrapper-ok")?,
        (0, BString::from("TRUE"))
    );
    let after_compiled_ok = compiler_runs.load(Ordering::Relaxed);
    assert_eq!(after_compiled_ok, after_cold + 2);

    // 4. A compiled ELF wrapper that accepts caller cwd but rejects child CMakeScratch cwd
    //    MUST fail live in the child directory and must NOT return a stale cached TRUE.
    reject_child_ninja.store(true, Ordering::Relaxed);
    assert_eq!(
        run_ninja_configure("/work/warm-compiled-wrapper-reject")?,
        (1, BString::from("FALSE"))
    );
    assert!(rejected_child_runs.load(Ordering::Relaxed) >= 1);
    assert_eq!(compiler_runs.load(Ordering::Relaxed), after_compiled_ok);

    // 5. Replacing Ninja with an uncertified shell script wrapper MUST bypass warm cache lookup
    //    and execute the child live in its own working directory.
    reject_child_ninja.store(false, Ordering::Relaxed);
    inner.seed_file(ninja_path, b"#!/bin/sh\necho 1.12.1\n")?;
    assert_eq!(
        run_ninja_configure("/work/warm-wrapper-ok")?,
        (0, BString::from("TRUE"))
    );
    let after_wrapper = compiler_runs.load(Ordering::Relaxed);
    assert_eq!(after_wrapper, after_compiled_ok + 2);

    // 6. A shell wrapper that accepts caller cwd but rejects child cwd must NOT return stale TRUE.
    let rejected_before_shell = rejected_child_runs.load(Ordering::Relaxed);
    reject_child_ninja.store(true, Ordering::Relaxed);
    assert_eq!(
        run_ninja_configure("/work/warm-wrapper-reject")?,
        (1, BString::from("FALSE"))
    );
    assert_eq!(
        rejected_child_runs.load(Ordering::Relaxed),
        rejected_before_shell + 1
    );
    assert_eq!(compiler_runs.load(Ordering::Relaxed), after_wrapper);
    Ok(())
}

#[test]
fn speculative_ninja_workers_never_spawn_ninja_version_checks() -> TestResult {
    use rcmake_model::GeneratorKind;

    let root = Path::new("/work/probes");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    // Two back-to-back probes so Probe 1 queues Probe 2 into the speculative worker pool,
    // plus a third probe after a failing guard that is never reached by the evaluator.
    let lists = format!(
        "set(CMAKE_MAKE_PROGRAM /bin/ninja CACHE FILEPATH \"\")\n\
         {PROJECT}\
         try_compile(OK1 SOURCE_FROM_CONTENT a.c [[int main(void) {{ return 0; }}]] NO_CACHE)\n\
         try_compile(OK2 SOURCE_FROM_CONTENT b.c [[int main(void) {{ return 1; }}]] NO_CACHE)\n"
    );
    inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
    for file in [
        executable,
        "/usr/bin/xcrun".into(),
        "/usr/bin/cc".into(),
        "/usr/bin/c++".into(),
        Path::new(TOOLCHAIN).join("clang"),
        Path::new(TOOLCHAIN).join("clang++"),
        Path::new(TOOLCHAIN).join("ld"),
        Path::new(SDK).join("SDKSettings.json"),
        Path::new(SDK).join("usr/lib/libSystem.tbd"),
    ] {
        inner.seed_file(&file, b"fixture")?;
    }
    inner.seed_file(Path::new("/bin/ninja"), b"\x7fELF-ninja-spec-test")?;
    inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache-spec"));
    inner.sleep(Duration::from_secs(4));

    let ninja_cwds = Arc::new(std::sync::Mutex::new(Vec::<std::path::PathBuf>::new()));
    let ninja_cwds_clone = Arc::clone(&ninja_cwds);
    let speculative_cc_runs = Arc::new(AtomicUsize::new(0));
    let speculative_cc_clone = Arc::clone(&speculative_cc_runs);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/bin/ninja" {
            if let Ok(mut guard) = ninja_cwds_clone.lock() {
                guard.push(request.cwd.clone());
            }
            return Ok(success(b"1.12.1\n".to_vec()));
        }
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str()
            || command.program == format!("{TOOLCHAIN}/clang++").as_str()
        {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported(format!(
                "Unexpected process: {}",
                command.program
            )));
        }
        if request.cwd.to_string_lossy().contains("Spec-") {
            speculative_cc_clone.fetch_add(1, Ordering::Relaxed);
        } else {
            // Pause briefly on foreground Probe 1 so the worker executes Probe 2 in Spec-*.
            std::thread::sleep(Duration::from_millis(25));
        }
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        cpu_count: 4,
        physical_cpu_count: 0,
        total_memory: 16 << 30,
        ..inner.system()
    };
    let host = CapturingHost::for_test(inner.clone(), root, system);
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    services.speed.probe_jobs = NonZeroUsize::new(2);
    let mut runtime =
        ConfigureRuntime::new(host, root, Path::new("/work/spec-build"), &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    interp.cx().project().generator = Some(GeneratorKind::Ninja);
    inner.sleep(Duration::from_secs(4));
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(interp.cx().var_or_empty(b"OK1"), "TRUE");
    assert_eq!(interp.cx().var_or_empty(b"OK2"), "TRUE");

    assert!(
        speculative_cc_runs.load(Ordering::Relaxed) >= 1,
        "expected speculative worker to compile Probe 2 in a Spec-* directory"
    );
    let cwds = ninja_cwds
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?;
    assert!(
        !cwds
            .iter()
            .any(|dir| dir.to_string_lossy().contains("Spec-")),
        "speculative workers must never execute ninja --version in Spec-* scratch dirs: {cwds:?}"
    );
    Ok(())
}

#[test]
fn foreach_probe_loop_runs_speculatively_and_matches_serial() -> TestResult {
    let script = "\
foreach(item IN ITEMS alpha beta gamma delta)
  string(MAKE_C_IDENTIFIER \"${item}\" ident)
  string(TOUPPER \"${ident}\" upper)
  set(src \"int main(void) { return 0; } /* ${item} */\\n\")
  try_compile(HAVE_${upper} SOURCE_FROM_VAR \"probe_${ident}.c\" src NO_CACHE NO_LOG)
endforeach()
";
    let names = [
        b"HAVE_ALPHA".as_slice(),
        b"HAVE_BETA",
        b"HAVE_GAMMA",
        b"HAVE_DELTA",
    ];
    let serial = Fixture::new(script)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("TRUE"); 4]);
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = Fixture::new(script)?;
        parallel
            .inner
            .env_set(b"RCMAKE_MEASURE_PROBE_INTERVALS", Some(b"1"));
        assert_eq!(parallel.configure(mode, 4, &names)?, expected);
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 2,
            "expected foreach iterations to compile speculatively in mode {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={} parallel={} serial={}",
            parallel.speculative.load(Ordering::Relaxed),
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
        );
    }
    Ok(())
}

#[test]
fn expanded_var_straight_line_probes_run_speculatively() -> TestResult {
    let script = "\
set(PREFIX HAVE)
set(BODY_A \"int main(void) { return 1; }\")
set(BODY_B \"int main(void) { return 2; }\")
try_compile(${PREFIX}_A SOURCE_FROM_VAR a.c BODY_A NO_CACHE NO_LOG)
string(TOUPPER \"b\" SUFFIX_B)
try_compile(${PREFIX}_${SUFFIX_B} SOURCE_FROM_CONTENT b.c \"${BODY_B}\" NO_CACHE NO_LOG)
try_compile(${PREFIX}_C SOURCE_FROM_CONTENT c.c \"int main(void) { return 3; }\" NO_CACHE NO_LOG)
";
    let names = [b"HAVE_A".as_slice(), b"HAVE_B", b"HAVE_C"];
    let serial = Fixture::new(script)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("TRUE"); 3]);

    let parallel = Fixture::new(script)?;
    assert_eq!(
        parallel.configure(ProbeCacheMode::ReadWrite, 4, &names)?,
        expected
    );
    assert!(parallel.speculative.load(Ordering::Relaxed) >= 1);
    assert_eq!(
        parallel.runs.load(Ordering::Relaxed),
        serial.runs.load(Ordering::Relaxed)
    );
    Ok(())
}

#[test]
fn stock_check_compiler_flag_failing_probe_and_override_invalidation() -> TestResult {
    let script = "\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
include(CheckCCompilerFlag)
check_c_compiler_flag(-Wall HAVE_GOOD_1)
check_c_compiler_flag(-Wbad-flag-one HAVE_BAD_1)
check_c_compiler_flag(-Wbad-flag-two HAVE_BAD_2)
check_c_compiler_flag(-Wextra HAVE_GOOD_2)
";
    let make_fixture = |commands: &str| -> HostResult<Fixture> {
        let fixture = Fixture::new(commands)?;
        seed_all_stock_check_modules(&fixture)?;
        let count = Arc::clone(&fixture.runs);
        let worker_count = Arc::clone(&fixture.speculative);
        fixture.inner.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected a process."))?;
            if command.program == "/usr/bin/xcrun" {
                let tool = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
                return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
            }
            if command.args.iter().any(|arg| arg == "-E")
                && command.args.iter().any(|arg| arg == "-v")
            {
                let mut output = success(Vec::new());
                output.stderr = format!(
                    "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
                )
                .into_bytes();
                return Ok(output);
            }
            if command.program == format!("{TOOLCHAIN}/clang").as_str() {
                if command.args.iter().any(|arg| arg == "-M") {
                    if let Some(deps) = command.args.windows(2).find_map(|pair| match pair {
                        [k, v] if k == "-MF" => Some(request.cwd.join(path::to_native(v))),
                        _ => None,
                    }) {
                        let source = command
                            .args
                            .iter()
                            .find(|arg| arg.ends_with(b".c"))
                            .ok_or_else(|| HostError::unsupported("Expected source."))?;
                        host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
                    }
                    return Ok(success(Vec::new()));
                }
                let data = match command.args.as_slice() {
                    [flag] if flag == "-print-resource-dir" => {
                        b"/fixture/clang/resource\n".to_vec()
                    }
                    [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                    [flag] if flag == "-v" => Vec::new(),
                    _ => return Err(HostError::unsupported("Unexpected compiler query.")),
                };
                return Ok(success(data));
            }
            if command.program != "/usr/bin/cc" {
                return Err(HostError::unsupported("Unexpected process."));
            }
            let is_pool_worker = std::thread::current().name() == Some("rcmake-probe");
            count.fetch_add(1, Ordering::Relaxed);
            if is_pool_worker {
                worker_count.fetch_add(1, Ordering::Relaxed);
            }
            if command.args.iter().any(|arg| arg == "-M") {
                if let Some(deps) = command.args.windows(2).find_map(|pair| match pair {
                    [k, v] if k == "-MF" => Some(request.cwd.join(path::to_native(v))),
                    _ => None,
                }) {
                    let source = command
                        .args
                        .iter()
                        .find(|arg| arg.ends_with(b".c"))
                        .ok_or_else(|| HostError::unsupported("Expected source."))?;
                    host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
                }
                return Ok(success(Vec::new()));
            }
            if command.args.iter().any(|arg| arg.starts_with(b"-Wbad-")) {
                return Ok(RunOutput {
                    stdout: Vec::new(),
                    stderr: b"error: unknown warning option\n".to_vec(),
                    results: vec![ProcessResult::Exited(1)],
                });
            }
            let argument = |flag: &[u8]| {
                command.args.windows(2).find_map(|pair| match pair {
                    [key, value] if key.as_slice() == flag => {
                        Some(request.cwd.join(path::to_native(value)))
                    }
                    _ => None,
                })
            };
            let out = argument(b"-o")
                .ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
            host.seed_file(&out, b"test binary")?;
            if let Some(deps) = argument(b"-MF") {
                let source = command
                    .args
                    .iter()
                    .find(|arg| arg.ends_with(b".c"))
                    .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
                host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
            }
            if command.args.iter().any(|arg| arg == "-dependency_info") {
                let deps = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
                let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
                host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
            }
            Ok(success(b"compiler output\n".to_vec()))
        })?;
        Ok(fixture)
    };
    let names = [
        b"HAVE_GOOD_1".as_slice(),
        b"HAVE_BAD_1",
        b"HAVE_BAD_2",
        b"HAVE_GOOD_2",
    ];
    let serial = make_fixture(script)?;
    let expected = serial.configure_with_languages(ProbeCacheMode::ReadWrite, 1, "C", &names)?;
    assert_eq!(
        expected,
        vec![
            BString::from("1"),
            BString::from(""),
            BString::from(""),
            BString::from("1"),
        ]
    );
    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = make_fixture(script)?;
        assert_eq!(
            parallel.configure_with_languages(mode, 4, "C", &names)?,
            expected
        );
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 2,
            "expected failing and succeeding compiler flag probes to speculate in {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={}",
            parallel.speculative.load(Ordering::Relaxed),
        );
    }

    // An overridden check_c_compiler_flag turns off the stock lookahead. Wrapper
    // speculation runs the macro in a shadow interpreter instead, so the probe after
    // it can still run in the pool, and no compile runs twice.
    let overridden = "\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
include(CheckCCompilerFlag)
macro(check_c_compiler_flag _f _v)
  cmake_check_compiler_flag(C \"${_f}\" ${_v})
endmacro()
check_c_compiler_flag(-Wall HAVE_O1)
check_c_compiler_flag(-Wextra HAVE_O2)
";
    let ov_names = [b"HAVE_O1".as_slice(), b"HAVE_O2"];
    let ov_serial = make_fixture(overridden)?;
    assert_eq!(
        ov_serial.configure_with_languages(ProbeCacheMode::ReadWrite, 1, "C", &ov_names)?,
        vec![BString::from("1"); 2]
    );
    let ov = make_fixture(overridden)?;
    assert_eq!(
        ov.configure_with_languages(ProbeCacheMode::ReadWrite, 4, "C", &ov_names)?,
        vec![BString::from("1"); 2]
    );
    assert_eq!(
        ov.runs.load(Ordering::Relaxed),
        ov_serial.runs.load(Ordering::Relaxed),
        "spec={}",
        ov.speculative.load(Ordering::Relaxed)
    );
    Ok(())
}

#[test]
fn mutating_foreach_probe_loop_declines_speculation() -> TestResult {
    let script = "\
set(ACC \"int v0 = 0;\")
foreach(item IN ITEMS one two three)
  set(ACC \"${ACC}\\nint v_${item} = 1;\")
  try_compile(HAVE_${item} SOURCE_FROM_CONTENT \"${item}.c\" \"${ACC}\\nint main(void){return 0;}\" NO_CACHE NO_LOG)
endforeach()
";
    let names = [b"HAVE_one".as_slice(), b"HAVE_two", b"HAVE_three"];
    let serial = Fixture::new(script)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    let parallel = Fixture::new(script)?;
    assert_eq!(
        parallel.configure(ProbeCacheMode::ReadWrite, 4, &names)?,
        expected
    );
    assert_eq!(parallel.speculative.load(Ordering::Relaxed), 0);
    assert_eq!(
        parallel.runs.load(Ordering::Relaxed),
        serial.runs.load(Ordering::Relaxed)
    );
    Ok(())
}

#[test]
fn oracle_mode_and_single_job_disable_speculation_completely() -> TestResult {
    let script = "\
foreach(item IN ITEMS alpha beta gamma)
  try_compile(HAVE_${item} SOURCE_FROM_CONTENT \"${item}.c\" \"int main(void) { return 0; } /* ${item} */\" NO_CACHE NO_LOG)
endforeach()
";
    let names = [b"HAVE_alpha".as_slice(), b"HAVE_beta", b"HAVE_gamma"];

    let single = Fixture::new(script)?;
    assert_eq!(
        single.configure(ProbeCacheMode::ReadWrite, 1, &names)?,
        vec![BString::from("TRUE"); 3]
    );
    assert_eq!(single.speculative.load(Ordering::Relaxed), 0);

    let oracle = Fixture::new(script)?;
    oracle.inner.env_set(b"RCMAKE_ORACLE_MODE", Some(b"1"));
    assert_eq!(
        oracle.configure(ProbeCacheMode::ReadWrite, 4, &names)?,
        vec![BString::from("TRUE"); 3]
    );
    assert_eq!(oracle.speculative.load(Ordering::Relaxed), 0);
    assert_eq!(
        oracle.runs.load(Ordering::Relaxed),
        single.runs.load(Ordering::Relaxed)
    );
    Ok(())
}

#[test]
fn speculative_preparation_preserves_unread_cli_variable_parity() -> TestResult {
    let script = "\
foreach(item IN ITEMS alpha beta gamma)
  string(MAKE_C_IDENTIFIER \"${item}\" ident)
  string(TOUPPER \"${ident}\" upper)
  set(src \"int main(void) { return 0; } /* ${item} */\\n\")
  try_compile(HAVE_${upper} SOURCE_FROM_VAR \"probe_${ident}.c\" src NO_CACHE NO_LOG)
endforeach()
";
    let tracked = [
        "CMAKE_CUDA_COMPILER",
        "CMAKE_CXX_COMPILER",
        "CMAKE_CXX_SOURCE_FILE_EXTENSIONS",
        "CMAKE_C_STANDARD",
        "UNUSED_CLI_OPTION",
    ];
    let run_with_jobs = |jobs: usize| -> TestResult<(Vec<BString>, usize)> {
        let fixture = Fixture::new(script)?;
        let root = Path::new("/work/probes");
        let build = Path::new("/work/build");
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::ReadWrite;
        services.speed.probe_jobs = NonZeroUsize::new(jobs);
        let mut runtime = ConfigureRuntime::new(fixture.host.clone(), root, build, &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        interp.track_variable_reads(tracked.iter().map(|&name| BString::from(name)));
        fixture.inner.sleep(Duration::from_secs(4));
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        assert_eq!(outcome.exit_code, 0);
        let unread = interp.unread_variables().map(BString::from).collect();
        Ok((unread, fixture.speculative.load(Ordering::Relaxed)))
    };

    let (serial_unread, serial_spec) = run_with_jobs(1)?;
    let (parallel_unread, parallel_spec) = run_with_jobs(4)?;
    assert_eq!(serial_spec, 0);
    assert!(
        parallel_spec >= 1,
        "expected speculative compilation in parallel run"
    );
    assert_eq!(
        parallel_unread, serial_unread,
        "speculative preparation must not change unread CLI variables"
    );
    assert!(
        parallel_unread
            .iter()
            .any(|name| name == "UNUSED_CLI_OPTION")
    );
    assert!(
        parallel_unread
            .iter()
            .any(|name| name == "CMAKE_CXX_SOURCE_FILE_EXTENSIONS")
    );
    Ok(())
}

#[test]
fn check_include_file_foreach_runs_speculatively_and_matches_serial() -> TestResult {
    let script = "\
include(CheckIncludeFile)
foreach(hdr IN ITEMS a.h b.h c.h d.h)
  string(MAKE_C_IDENTIFIER \"${hdr}\" ident)
  string(TOUPPER \"${ident}\" upper)
  check_include_file(\"${hdr}\" HAVE_${upper})
endforeach()
";
    let seed_modules = |fixture: &Fixture| -> HostResult<()> {
        let modules = Path::new("/work/probes/cmake/Modules");
        fixture.inner.create_dir_all(&modules.join("Internal"))?;
        fixture.inner.seed_file(
            &modules.join("CheckIncludeFile.cmake"),
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckIncludeFile.cmake"),
        )?;
        fixture.inner.seed_file(
            &modules.join("CheckIncludeFile.c.in"),
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckIncludeFile.c.in"),
        )?;
        fixture.inner.seed_file(
            &modules.join("Internal/CheckCommon.cmake"),
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/Internal/CheckCommon.cmake"
            ),
        )?;
        Ok(())
    };
    let names = [
        b"HAVE_A_H".as_slice(),
        b"HAVE_B_H",
        b"HAVE_C_H",
        b"HAVE_D_H",
    ];
    let serial = Fixture::new(script)?;
    seed_modules(&serial)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("1"); 4]);
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);

    let parallel = Fixture::new(script)?;
    seed_modules(&parallel)?;
    assert_eq!(
        parallel.configure(ProbeCacheMode::ReadWrite, 4, &names)?,
        expected
    );
    assert!(
        parallel.speculative.load(Ordering::Relaxed) >= 2,
        "expected stock check_include_file foreach iterations to compile speculatively"
    );
    assert_eq!(
        parallel.runs.load(Ordering::Relaxed),
        serial.runs.load(Ordering::Relaxed)
    );
    Ok(())
}

fn seed_all_stock_check_modules(fixture: &Fixture) -> HostResult<()> {
    let modules = Path::new("/work/probes/cmake/Modules");
    fixture.inner.create_dir_all(&modules.join("Internal"))?;
    let files: &[(&str, &[u8])] = &[
        (
            "CheckIncludeFile.cmake",
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckIncludeFile.cmake"),
        ),
        (
            "CheckIncludeFile.c.in",
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckIncludeFile.c.in"),
        ),
        (
            "CheckSymbolExists.cmake",
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckSymbolExists.cmake"),
        ),
        (
            "CheckCCompilerFlag.cmake",
            include_bytes!("../../../../../../modules/cmake-4.5/Modules/CheckCCompilerFlag.cmake"),
        ),
        (
            "CheckCXXCompilerFlag.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/CheckCXXCompilerFlag.cmake"
            ),
        ),
        (
            "CheckCSourceCompiles.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/CheckCSourceCompiles.cmake"
            ),
        ),
        (
            "CheckCXXSourceCompiles.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/CheckCXXSourceCompiles.cmake"
            ),
        ),
        (
            "CMakeCheckCompilerFlagCommonPatterns.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/CMakeCheckCompilerFlagCommonPatterns.cmake"
            ),
        ),
        (
            "Internal/CheckCommon.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/Internal/CheckCommon.cmake"
            ),
        ),
        (
            "Internal/CheckCompilerFlag.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/Internal/CheckCompilerFlag.cmake"
            ),
        ),
        (
            "Internal/CheckSourceCompiles.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/Internal/CheckSourceCompiles.cmake"
            ),
        ),
        (
            "Internal/CheckFlagCommonConfig.cmake",
            include_bytes!(
                "../../../../../../modules/cmake-4.5/Modules/Internal/CheckFlagCommonConfig.cmake"
            ),
        ),
    ];
    for (rel, bytes) in files {
        fixture.inner.seed_file(&modules.join(rel), bytes)?;
    }
    Ok(())
}

#[test]
fn stock_check_include_file_straight_line_runs_speculatively() -> TestResult {
    let script = "\
include(CheckIncludeFile)
check_include_file(\"a.h\" HAVE_A_H)
check_include_file(\"b.h\" HAVE_B_H)
check_include_file(\"c.h\" HAVE_C_H)
check_include_file(\"d.h\" HAVE_D_H)
";
    let names = [
        b"HAVE_A_H".as_slice(),
        b"HAVE_B_H",
        b"HAVE_C_H",
        b"HAVE_D_H",
    ];
    let serial = Fixture::new(script)?;
    seed_all_stock_check_modules(&serial)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("1"); 4]);
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = Fixture::new(script)?;
        seed_all_stock_check_modules(&parallel)?;
        assert_eq!(parallel.configure(mode, 4, &names)?, expected);
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 2,
            "expected straight-line check_include_file probes to speculate in {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={} parallel={} serial={}",
            parallel.speculative.load(Ordering::Relaxed),
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
        );
    }
    Ok(())
}

#[test]
fn stock_check_symbol_exists_straight_line_and_foreach_run_speculatively() -> TestResult {
    let script = "\
set(CMAKE_C_COMPILER_LOADED 1)
include(CheckSymbolExists)
check_symbol_exists(sym_one \"a.h\" HAVE_SYM_ONE)
check_symbol_exists(sym_two \"a.h;b.h\" HAVE_SYM_TWO)
check_symbol_exists(sym_three \"c.h\" HAVE_SYM_THREE)
foreach(sym IN ITEMS alpha beta gamma)
  check_symbol_exists(${sym} \"stdio.h\" HAVE_LOOP_${sym})
endforeach()
";
    let names = [
        b"HAVE_SYM_ONE".as_slice(),
        b"HAVE_SYM_TWO",
        b"HAVE_SYM_THREE",
        b"HAVE_LOOP_alpha",
        b"HAVE_LOOP_beta",
        b"HAVE_LOOP_gamma",
    ];
    let serial = Fixture::new(script)?;
    seed_all_stock_check_modules(&serial)?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("1"); 6]);
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = Fixture::new(script)?;
        seed_all_stock_check_modules(&parallel)?;
        assert_eq!(parallel.configure(mode, 4, &names)?, expected);
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 3,
            "expected check_symbol_exists straight-line and foreach to speculate in {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={} parallel={} serial={}",
            parallel.speculative.load(Ordering::Relaxed),
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
        );
    }
    Ok(())
}

#[test]
fn stock_check_compiler_flags_straight_line_and_foreach_run_speculatively() -> TestResult {
    let script = "\
set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_COMPILER /usr/bin/c++)
set(CMAKE_CXX_COMPILER_ID AppleClang)
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> <DEFINES> <FLAGS> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_LINK_EXECUTABLE \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
include(CheckCCompilerFlag)
include(CheckCXXCompilerFlag)
check_c_compiler_flag(-Wall HAVE_C_WALL)
check_c_compiler_flag(-Wextra HAVE_C_WEXTRA)
check_c_compiler_flag(-Wshadow HAVE_C_WSHADOW)
foreach(flag IN ITEMS -Wall -Wextra -Wshadow)
  string(MAKE_C_IDENTIFIER \"HAVE_CXX_${flag}\" v)
  check_cxx_compiler_flag(${flag} ${v})
endforeach()
";
    let names = [
        b"HAVE_C_WALL".as_slice(),
        b"HAVE_C_WEXTRA",
        b"HAVE_C_WSHADOW",
        b"HAVE_CXX__Wall",
        b"HAVE_CXX__Wextra",
        b"HAVE_CXX__Wshadow",
    ];
    let serial = Fixture::new(script)?;
    seed_all_stock_check_modules(&serial)?;
    let expected =
        serial.configure_with_languages(ProbeCacheMode::ReadWrite, 1, "C;CXX", &names)?;
    assert_eq!(expected, vec![BString::from("1"); 6]);
    assert_eq!(serial.speculative.load(Ordering::Relaxed), 0);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = Fixture::new(script)?;
        seed_all_stock_check_modules(&parallel)?;
        assert_eq!(
            parallel.configure_with_languages(mode, 4, "C;CXX", &names)?,
            expected
        );
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 3,
            "expected C and CXX compiler flag probes to speculate in {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "mode={mode:?} spec={} parallel={} serial={}",
            parallel.speculative.load(Ordering::Relaxed),
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
        );
    }
    Ok(())
}

#[test]
fn speculative_rejects_compiler_wrapper_with_external_telemetry_writes() -> TestResult {
    let script = "\
set(CMAKE_C_COMPILER /work/probes/cc-wrapper)
foreach(item IN ITEMS alpha beta gamma)
  try_compile(HAVE_${item} SOURCE_FROM_CONTENT \"${item}.c\" \"int main(void) { return 0; } /* ${item} */\" NO_CACHE NO_LOG)
endforeach()
";
    let root = Path::new("/work/probes");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    let lists = format!("{PROJECT}{script}");
    inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
    inner.seed_file(
        &root.join("cc-wrapper"),
        b"#!/bin/sh\nprintf 'hit\\n' >> \"$RCMAKE_PROBE_LOG\"\nexec /usr/bin/cc \"$@\"\n",
    )?;
    for file in [
        executable,
        PathBuf::from("/bin/sh"),
        "/usr/bin/xcrun".into(),
        "/usr/bin/cc".into(),
        Path::new(TOOLCHAIN).join("clang"),
        Path::new(TOOLCHAIN).join("ld"),
        Path::new(SDK).join("SDKSettings.json"),
        Path::new(SDK).join("usr/lib/libSystem.tbd"),
    ] {
        inner.seed_file(&file, b"fixture")?;
    }
    inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache-wrap"));
    inner.env_set(b"RCMAKE_PROBE_LOG", Some(b"/work/probe.log"));
    inner.sleep(Duration::from_secs(4));

    let speculative = Arc::new(AtomicUsize::new(0));
    let worker_count = Arc::clone(&speculative);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/work/probes/cc-wrapper" {
            return Err(HostError::unsupported(format!(
                "Unexpected process: {}",
                command.program
            )));
        }
        if std::thread::current().name() == Some("rcmake-probe") {
            worker_count.fetch_add(1, Ordering::Relaxed);
        }
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        cpu_count: 4,
        physical_cpu_count: 0,
        total_memory: 16 << 30,
        ..inner.system()
    };
    let host = CapturingHost::for_test(inner.clone(), root, system);
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    services.speed.probe_jobs = NonZeroUsize::new(4);
    let mut runtime =
        ConfigureRuntime::new(host, root, Path::new("/work/build-wrap"), &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    inner.sleep(Duration::from_secs(4));
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(interp.cx().var_or_empty(b"HAVE_alpha"), "TRUE");
    assert_eq!(interp.cx().var_or_empty(b"HAVE_beta"), "TRUE");
    assert_eq!(interp.cx().var_or_empty(b"HAVE_gamma"), "TRUE");
    assert_eq!(
        speculative.load(Ordering::Relaxed),
        0,
        "compiler wrapper with external telemetry log must never execute speculatively"
    );
    Ok(())
}

#[test]
fn speculative_defers_uncached_language_discovery_to_foreground() -> TestResult {
    // Probe 1 is C; Probe 2 is C++ (not yet discovered in `session.tools`). Speculation
    // must NOT trigger C++ compiler discovery while preparing Probe 1's lookahead.
    let script = "\
set(CMAKE_CXX_COMPILER /usr/bin/c++)
set(CMAKE_CXX_COMPILER_ID AppleClang)
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_LINK_EXECUTABLE \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(FIRST SOURCE_FROM_CONTENT main.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
try_compile(SECOND SOURCE_FROM_CONTENT second.cpp [[int main() { return 2; }]] NO_CACHE NO_LOG)
";
    let root = Path::new("/work/probes");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    let lists = format!("{PROJECT}{script}");
    inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
    for file in [
        executable,
        "/usr/bin/xcrun".into(),
        "/usr/bin/cc".into(),
        "/usr/bin/c++".into(),
        Path::new(TOOLCHAIN).join("clang"),
        Path::new(TOOLCHAIN).join("clang++"),
        Path::new(TOOLCHAIN).join("ld"),
        Path::new(SDK).join("SDKSettings.json"),
        Path::new(SDK).join("usr/lib/libSystem.tbd"),
    ] {
        inner.seed_file(&file, b"fixture")?;
    }
    inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache-defer"));
    inner.sleep(Duration::from_secs(4));

    let c_compiled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cxx_discovered_before_c = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let c_flag = Arc::clone(&c_compiled);
    let cxx_early = Arc::clone(&cxx_discovered_before_c);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            if tool == "clang++" && !c_flag.load(Ordering::Acquire) {
                cxx_early.store(true, Ordering::Release);
            }
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str()
            || command.program == format!("{TOOLCHAIN}/clang++").as_str()
        {
            if command.program == format!("{TOOLCHAIN}/clang++").as_str()
                && !c_flag.load(Ordering::Acquire)
            {
                cxx_early.store(true, Ordering::Release);
            }
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program == "/usr/bin/cc" {
            c_flag.store(true, Ordering::Release);
        } else if command.program != "/usr/bin/c++" {
            return Err(HostError::unsupported(format!(
                "Unexpected process: {}",
                command.program
            )));
        }
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c") || arg.ends_with(b".cpp"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        cpu_count: 4,
        physical_cpu_count: 0,
        total_memory: 16 << 30,
        ..inner.system()
    };
    let host = CapturingHost::for_test(inner.clone(), root, system);
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    services.speed.probe_jobs = NonZeroUsize::new(4);
    let mut runtime =
        ConfigureRuntime::new(host, root, Path::new("/work/build-defer"), &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    inner.sleep(Duration::from_secs(4));
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(interp.cx().var_or_empty(b"FIRST"), "TRUE");
    assert_eq!(interp.cx().var_or_empty(b"SECOND"), "TRUE");
    assert!(
        !cxx_discovered_before_c.load(Ordering::Acquire),
        "uncached C++ toolchain discovery must wait until the foreground C++ probe"
    );
    Ok(())
}

#[test]
fn paused_speculative_worker_leaves_no_visible_files_in_build_or_source_tree() -> TestResult {
    use std::sync::{Mutex, mpsc};

    // Pause the speculative worker for `second.c` while foreground execution runs
    // `file(GLOB_RECURSE ...)` across both `${CMAKE_BINARY_DIR}` and `${CMAKE_SOURCE_DIR}`.
    let script = "\
try_compile(FIRST SOURCE_FROM_CONTENT first.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
try_compile(SECOND SOURCE_FROM_CONTENT second.c [[int main(void) { return 2; }]] NO_CACHE NO_LOG)
file(GLOB_RECURSE BUILD_FILES \"${CMAKE_BINARY_DIR}/*\")
file(GLOB_RECURSE SOURCE_FILES \"${CMAKE_SOURCE_DIR}/*\")
";
    let root = Path::new("/work/probes");
    let build = Path::new("/work/build-isolated");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    let lists = format!("{PROJECT}{script}");
    inner.seed_file(&root.join("CMakeLists.txt"), lists.as_bytes())?;
    for file in [
        executable,
        "/usr/bin/xcrun".into(),
        "/usr/bin/cc".into(),
        Path::new(TOOLCHAIN).join("clang"),
        Path::new(TOOLCHAIN).join("ld"),
        Path::new(SDK).join("SDKSettings.json"),
        Path::new(SDK).join("usr/lib/libSystem.tbd"),
    ] {
        inner.seed_file(&file, b"fixture")?;
    }
    inner.env_set(b"RCMAKE_PROBE_CACHE_DIR", Some(b"/work/probe-cache-iso"));
    inner.sleep(Duration::from_secs(4));

    let (worker_started_tx, worker_started_rx) = mpsc::channel::<std::path::PathBuf>();
    let (release_worker_tx, release_worker_rx) = mpsc::channel::<()>();
    let worker_started_rx = Arc::new(Mutex::new(worker_started_rx));
    let release_worker_rx = Arc::new(Mutex::new(release_worker_rx));
    let seen_in_build_while_paused = Arc::new(Mutex::new(Vec::<BString>::new()));
    let seen_build_clone = Arc::clone(&seen_in_build_while_paused);
    let worker_cwd = Arc::new(Mutex::new(Option::<std::path::PathBuf>::None));
    let worker_cwd_clone = Arc::clone(&worker_cwd);
    let started_tx = Mutex::new(worker_started_tx);
    let release_tx = Mutex::new(Some(release_worker_tx));
    let build_for_handler = build.to_path_buf();

    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported(format!(
                "Unexpected process: {}",
                command.program
            )));
        }
        let is_pool_worker = std::thread::current().name() == Some("rcmake-probe");
        let is_spec_worker = is_pool_worker && request.cwd.to_string_lossy().contains("Spec-");
        let is_compile = command.args.iter().any(|arg| arg == "-c");
        if is_spec_worker && is_compile {
            if let Ok(mut guard) = worker_cwd_clone.lock() {
                *guard = Some(request.cwd.clone());
            }
            if let Ok(tx) = started_tx.lock() {
                let _ = tx.send(request.cwd.clone());
            }
            if let Ok(rx) = release_worker_rx.lock() {
                let _ = rx.recv_timeout(Duration::from_secs(2));
            }
        } else if !is_pool_worker && is_compile {
            // Wait until the worker has created its Spec-* dir and paused inside it, then
            // inspect the visible build tree's CMakeScratch directory directly.
            if let Ok(rx) = worker_started_rx.lock()
                && rx.recv_timeout(Duration::from_secs(2)).is_ok()
            {
                if let Ok(entries) =
                    host.read_dir(&build_for_handler.join("CMakeFiles/CMakeScratch"))
                    && let Ok(mut seen) = seen_build_clone.lock()
                {
                    seen.extend(entries.into_iter().map(|entry| entry.name));
                }
                if let Ok(mut guard) = release_tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let _ = tx.send(());
                }
            }
        }
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        cpu_count: 4,
        physical_cpu_count: 0,
        total_memory: 16 << 30,
        ..inner.system()
    };
    let host = CapturingHost::for_test(inner.clone(), root, system);
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::ReadWrite;
    services.speed.probe_jobs = NonZeroUsize::new(2);
    let mut runtime = ConfigureRuntime::new(host, root, build, &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    inner.sleep(Duration::from_secs(4));
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(interp.cx().var_or_empty(b"FIRST"), "TRUE");
    assert_eq!(interp.cx().var_or_empty(b"SECOND"), "TRUE");

    let spec_dir = worker_cwd
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?
        .clone()
        .ok_or("expected speculative worker to run")?;
    assert!(
        !spec_dir.starts_with(build) && !spec_dir.starts_with(root),
        "speculative scratch {spec_dir:?} must be outside build ({build:?}) and source ({root:?})"
    );
    let seen = seen_in_build_while_paused
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?;
    assert!(
        !seen
            .iter()
            .any(|name| name.starts_with(b"Spec-") || name.ends_with(b".claim")),
        "visible build CMakeScratch must never contain Spec-* files while worker runs: {seen:?}"
    );
    let build_files = interp.cx().var_or_empty(b"BUILD_FILES");
    let source_files = interp.cx().var_or_empty(b"SOURCE_FILES");
    assert!(
        !build_files.windows(5).any(|w| w == b"Spec-")
            && !source_files.windows(5).any(|w| w == b"Spec-"),
        "file(GLOB_RECURSE) observed speculative scratch files: build={build_files} source={source_files}"
    );
    // Session scratch directory must also be removed once ProbePool exits.
    if let Some(session_parent) = spec_dir.parent() {
        assert!(
            inner
                .metadata(session_parent, rcmake_host::Follow::No)
                .is_err(),
            "session scratch directory {session_parent:?} should be cleaned up on drop"
        );
    }
    Ok(())
}

#[test]
fn speculative_reuses_toolchain_evidence_across_abi_locale_changes() -> TestResult {
    // Reproduces CMakeDetermineCompilerABI setting LC_ALL/LC_MESSAGES/LANG=C around
    // compiler ABI probes and restoring them afterward before alternating C/C++ probes.
    let script = "\
set(CMAKE_CXX_COMPILER /usr/bin/c++)
set(CMAKE_CXX_COMPILER_ID AppleClang)
set(CMAKE_CXX_COMPILE_OBJECT \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")
set(CMAKE_CXX_LINK_EXECUTABLE \"<CMAKE_CXX_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
set(ENV{LC_ALL} C)
set(ENV{LC_MESSAGES} C)
set(ENV{LANG} C)
try_compile(ABI_C SOURCE_FROM_CONTENT abi.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
try_compile(ABI_CXX SOURCE_FROM_CONTENT abi.cpp [[int main() { return 0; }]] NO_CACHE NO_LOG)
set(ENV{LC_ALL} \"\")
set(ENV{LC_MESSAGES} \"\")
set(ENV{LANG} \"\")
try_compile(P1 SOURCE_FROM_CONTENT probe.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT probe.cpp [[int main() { return 0; }]] NO_CACHE NO_LOG)
try_compile(P3 SOURCE_FROM_CONTENT other.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
try_compile(P4 SOURCE_FROM_CONTENT last.cpp [[int main() { return 1; }]] NO_CACHE NO_LOG)
";
    let fixture = Fixture::new(script)?;
    fixture
        .inner
        .env_set(b"RCMAKE_MEASURE_PROBE_INTERVALS", Some(b"1"));
    let build = Path::new("/work/build-locale-overlap");
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::Off;
    services.speed.probe_jobs = NonZeroUsize::new(4);
    let mut runtime = ConfigureRuntime::new(
        Arc::clone(&fixture.host),
        Path::new("/work/probes"),
        build,
        &services,
        true,
    );
    let mut interp = interpreter(runtime.host(), Path::new("/work/probes"))?;
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    for var in [b"P1".as_slice(), b"P2", b"P3", b"P4"] {
        assert_eq!(interp.cx().var_or_empty(var), "TRUE");
    }
    let intervals_bytes = fixture.inner.read(
        &build.join("CMakeFiles/rcmake-probe-intervals.txt"),
        ReadRange::All { limit: 64 * 1024 },
    )?;
    let intervals_text = std::str::from_utf8(&intervals_bytes)?;
    let mut intervals: Vec<(&str, u128, u128)> = Vec::new();
    for line in intervals_text.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(tree), Some(start), Some(end)) = (parts.next(), parts.next(), parts.next()) {
            intervals.push((tree, start.parse()?, end.parse()?));
        }
    }
    let overlapping = intervals
        .iter()
        .enumerate()
        .any(|(i, &(tree_a, s_a, e_a))| {
            intervals[i + 1..]
                .iter()
                .any(|&(tree_b, s_b, e_b)| tree_a != tree_b && s_a < e_b && s_b < e_a)
        });
    assert!(
        overlapping,
        "expected overlapping worker intervals across C/C++ probes after locale restore:\n{intervals_text}"
    );
    Ok(())
}

/// Count reads of one watched file.
struct ReadCountingHost {
    inner: Arc<dyn Host>,
    watched: PathBuf,
    reads: Arc<AtomicUsize>,
}

impl Host for ReadCountingHost {
    rcmake_host::forward_host!(inner, env, process, services);
    rcmake_host::forward_host!(@method inner, metadata(p: &Path, follow: rcmake_host::Follow) -> HostResult<rcmake_host::Metadata>);
    rcmake_host::forward_host!(@method inner, metadata_fresh(p: &Path, follow: rcmake_host::Follow) -> HostResult<rcmake_host::Metadata>);
    rcmake_host::forward_host!(@ inner, read_with_origin);
    rcmake_host::forward_host!(@ inner, read_chunks);
    rcmake_host::forward_host!(@method inner, write(p: &Path, data: &[u8], mode: rcmake_host::WriteMode) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, read_dir(p: &Path) -> HostResult<Vec<rcmake_host::DirEntry>>);
    rcmake_host::forward_host!(@method inner, create_dir_all(p: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, create_private_dir(p: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, remove_file(p: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, remove_dir(p: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, remove_dir_all(p: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, rename(from: &Path, to: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, rename_noreplace(from: &Path, to: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, lock_file(path: &Path, timeout: Option<Duration>) -> HostResult<Box<dyn rcmake_host::FileLockGuard>>);
    rcmake_host::forward_host!(@method inner, copy_file(from: &Path, to: &Path, opts: rcmake_host::CopyOptions) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, symlink(target: &Path, link: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, hard_link(src: &Path, dst: &Path) -> HostResult<()>);
    rcmake_host::forward_host!(@ inner, read_link);
    rcmake_host::forward_host!(@method inner, canonicalize(p: &Path) -> HostResult<PathBuf>);
    rcmake_host::forward_host!(@method inner, canonicalize_fresh(p: &Path) -> HostResult<PathBuf>);
    rcmake_host::forward_host!(@method inner, set_permissions(p: &Path, mode: u32) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, set_times(p: &Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> HostResult<()>);
    rcmake_host::forward_host!(@method inner, set_symlink_times(path: &Path, atime: Option<rcmake_host::FileTime>, mtime: Option<rcmake_host::FileTime>) -> HostResult<()>);
    rcmake_host::forward_host!(@ inner, open_read);
    rcmake_host::forward_host!(@ inner, scratch_file);
    rcmake_host::forward_host!(@ inner, scratch_file_in);
    rcmake_host::forward_host!(@method inner, write_from(path: &Path, mode: rcmake_host::WriteMode, input: &mut dyn std::io::Read, len: u64) -> HostResult<()>);

    fn read(&self, p: &Path, range: ReadRange) -> HostResult<Vec<u8>> {
        if p == self.watched {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.read(p, range)
    }
}

#[test]
fn prelude_snapshot_reuses_and_invalidates_on_compiler_file_change() -> TestResult {
    let root = Path::new("/work/prelude-test");
    let build = Path::new("/work/prelude-build");
    let platform = build.join("CMakeFiles/4.5.1");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    inner.seed_file(&executable, b"fixture")?;
    inner.seed_file(Path::new("/usr/bin/cc"), b"fixture")?;
    let modules = root.join("cmake/Modules");
    let c_info = modules.join("CMakeCInformation.cmake");
    let opt_hook = modules.join("OptionalPreludeHook.cmake");
    inner.seed_file(
        &modules.join("CMakeDetermineSystem.cmake"),
        b"set(CMAKE_SYSTEM \"Darwin-24\")\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInitialize.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInformation.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n",
    )?;
    inner.seed_file(
        &c_info,
        b"set(OPT_TAG \"none\")\n\
          include(OptionalPreludeHook OPTIONAL)\n\
          set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -DMARKER=${PRELUDE_MARKER} -DINFO=info1 -DOPT=${OPT_TAG} -o <OBJECT> -c <SOURCE>\")\n\
          set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -o <TARGET> <OBJECTS>\")\n\
          set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\n\
          set(CMAKE_C_INFORMATION_LOADED 1)\n",
    )?;
    let platform_str = path::from_native_cmake(&platform);
    let c_info_str = path::from_native_cmake(&c_info);
    let opt_hook_str = path::from_native_cmake(&opt_hook);
    let script = format!(
        "\
cmake_minimum_required(VERSION 4.5)
project(Prelude NONE)
set(CMAKE_PLATFORM_INFO_DIR \"{platform_str}\")
file(WRITE \"{platform_str}/CMakeSystem.cmake\" \"set(CMAKE_SYSTEM \\\"Darwin-24\\\")\\nset(CMAKE_SYSTEM_NAME \\\"Darwin\\\")\\nset(CMAKE_SYSTEM_LOADED 1)\\n\")
file(WRITE \"{platform_str}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER \\\"/usr/bin/cc\\\")\\nset(CMAKE_C_COMPILER_ID \\\"AppleClang\\\")\\nset(CMAKE_C_COMPILER_LOADED 1)\\nset(PRELUDE_MARKER \\\"v1\\\")\\n\")
set(CMAKE_C_COMPILER /usr/bin/cc)
set(CMAKE_C_COMPILER_ID AppleClang)
set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) {{ return 0; }}]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) {{ return 1; }}]] NO_CACHE NO_LOG)
file(WRITE \"{platform_str}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER \\\"/usr/bin/cc\\\")\\nset(CMAKE_C_COMPILER_ID \\\"AppleClang\\\")\\nset(CMAKE_C_COMPILER_LOADED 1)\\nset(PRELUDE_MARKER \\\"v2-updated\\\")\\n\")
try_compile(P3 SOURCE_FROM_CONTENT p3.c [[int main(void) {{ return 2; }}]] NO_CACHE NO_LOG)
file(WRITE \"{c_info_str}\" \"set(OPT_TAG \\\"none\\\")\\ninclude(OptionalPreludeHook OPTIONAL)\\nset(CMAKE_C_COMPILE_OBJECT \\\"<CMAKE_C_COMPILER> -DMARKER=\\${{PRELUDE_MARKER}} -DINFO=info2 -DOPT=\\${{OPT_TAG}} -o <OBJECT> -c <SOURCE>\\\")\\nset(CMAKE_C_LINK_EXECUTABLE \\\"<CMAKE_C_COMPILER> -o <TARGET> <OBJECTS>\\\")\\nset(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\\nset(CMAKE_C_INFORMATION_LOADED 1)\\n\")
try_compile(P4 SOURCE_FROM_CONTENT p4.c [[int main(void) {{ return 3; }}]] NO_CACHE NO_LOG)
try_compile(P5 SOURCE_FROM_CONTENT p5.c [[int main(void) {{ return 4; }}]] NO_CACHE NO_LOG)
file(WRITE \"{opt_hook_str}\" \"set(OPT_TAG \\\"hooked\\\")\\n\")
try_compile(P6 SOURCE_FROM_CONTENT p6.c [[int main(void) {{ return 5; }}]] NO_CACHE NO_LOG)
"
    );
    inner.seed_file(&root.join("CMakeLists.txt"), script.as_bytes())?;

    let seen_flags = Arc::new(std::sync::Mutex::new(Vec::<BString>::new()));
    let flags_clone = Arc::clone(&seen_flags);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        let mut marker = None;
        let mut info = None;
        let mut opt = None;
        for arg in &command.args {
            if let Some(v) = arg.strip_prefix(b"-DMARKER=") {
                marker = Some(v);
            } else if let Some(v) = arg.strip_prefix(b"-DINFO=") {
                info = Some(v);
            } else if let Some(v) = arg.strip_prefix(b"-DOPT=") {
                opt = Some(v);
            }
        }
        if let (Some(m), Some(i), Some(o)) = (marker, info, opt)
            && let Ok(mut guard) = flags_clone.lock()
        {
            guard.push(
                format!(
                    "{}/{}/{}",
                    String::from_utf8_lossy(m),
                    String::from_utf8_lossy(i),
                    String::from_utf8_lossy(o)
                )
                .into(),
            );
        }
        if let Some(out) = command.args.windows(2).find_map(|pair| match pair {
            [k, v] if k == "-o" => Some(request.cwd.join(path::to_native(v))),
            _ => None,
        }) {
            host.seed_file(&out, b"obj")?;
        }
        Ok(success(Vec::new()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        ..inner.system()
    };
    let c_info_reads = Arc::new(AtomicUsize::new(0));
    let base_host = CapturingHost::for_test(inner.clone(), root, system);
    let host: Arc<dyn Host> = Arc::new(ReadCountingHost {
        inner: base_host,
        watched: c_info,
        reads: Arc::clone(&c_info_reads),
    });
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::Off;
    services.speed.probe_jobs = NonZeroUsize::new(1);
    let mut runtime = ConfigureRuntime::new(host, root, build, &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0);
    for var in [b"P1".as_slice(), b"P2", b"P3", b"P4", b"P5", b"P6"] {
        assert_eq!(interp.cx().var_or_empty(var), "TRUE");
    }
    let flags = seen_flags
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?;
    assert_eq!(
        flags.as_slice(),
        &[
            BString::from("v1/info1/none"),
            BString::from("v1/info1/none"),
            BString::from("v2-updated/info1/none"),
            BString::from("v2-updated/info2/none"),
            BString::from("v2-updated/info2/none"),
            BString::from("v2-updated/info2/hooked"),
        ],
        "prelude must reuse on P2 & P5 and invalidate on CMakeCCompiler, CMakeCInformation, and newly appearing optional module edits"
    );
    assert_eq!(
        c_info_reads.load(Ordering::Relaxed),
        4,
        "CMakeCInformation.cmake should be evaluated for P1, P3, P4, and P6 (skipping P2 and P5 prelude hits)"
    );
    Ok(())
}

#[test]
fn prelude_snapshot_rejects_silent_external_writes_and_unadmitted_processes() -> TestResult {
    for (case, side_effect_stmt) in [
        (
            "external_file_write",
            "file(APPEND \"/work/prelude-side-build/info-runs.txt\" \"x\")",
        ),
        (
            "unadmitted_process",
            "execute_process(COMMAND /usr/bin/custom_hook OUTPUT_QUIET)",
        ),
    ] {
        let root = Path::new("/work/prelude-side-test");
        let build = Path::new("/work/prelude-side-build");
        let platform = build.join("CMakeFiles/4.5.1");
        let info_log = build.join("info-runs.txt");
        let executable = root.join("bin/rcmake");
        let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
        inner.seed_file(&executable, b"fixture")?;
        inner.seed_file(Path::new("/usr/bin/cc"), b"fixture")?;
        inner.seed_file(Path::new("/usr/bin/custom_hook"), b"hook")?;
        inner.set_permissions(Path::new("/usr/bin/custom_hook"), 0o755)?;
        let modules = root.join("cmake/Modules");
        inner.seed_file(
            &modules.join("CMakeDetermineSystem.cmake"),
            b"set(CMAKE_SYSTEM \"Darwin-24\")\n",
        )?;
        inner.seed_file(
            &modules.join("CMakeSystemSpecificInitialize.cmake"),
            b"set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\n",
        )?;
        inner.seed_file(
            &modules.join("CMakeSystemSpecificInformation.cmake"),
            b"set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n",
        )?;
        inner.seed_file(
            &modules.join("CMakeCInformation.cmake"),
            format!(
                "{side_effect_stmt}\n\
                 set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -o <OBJECT> -c <SOURCE>\")\n\
                 set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -o <TARGET> <OBJECTS>\")\n\
                 set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\n\
                 set(CMAKE_C_INFORMATION_LOADED 1)\n",
            )
            .as_bytes(),
        )?;
        let platform_str = path::from_native_cmake(&platform);
        let script = format!(
            "\
cmake_minimum_required(VERSION 4.5)
project(PreludeSide NONE)
set(CMAKE_PLATFORM_INFO_DIR \"{platform_str}\")
file(WRITE \"{platform_str}/CMakeSystem.cmake\" \"set(CMAKE_SYSTEM \\\"Darwin-24\\\")\\nset(CMAKE_SYSTEM_NAME \\\"Darwin\\\")\\nset(CMAKE_SYSTEM_LOADED 1)\\n\")
file(WRITE \"{platform_str}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER \\\"/usr/bin/cc\\\")\\nset(CMAKE_C_COMPILER_ID \\\"AppleClang\\\")\\nset(CMAKE_C_COMPILER_LOADED 1)\\n\")
set(CMAKE_C_COMPILER /usr/bin/cc)
set(CMAKE_C_COMPILER_ID AppleClang)
set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) {{ return 0; }}]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) {{ return 1; }}]] NO_CACHE NO_LOG)
try_compile(P3 SOURCE_FROM_CONTENT p3.c [[int main(void) {{ return 2; }}]] NO_CACHE NO_LOG)
"
        );
        inner.seed_file(&root.join("CMakeLists.txt"), script.as_bytes())?;

        let hook_runs = Arc::new(AtomicUsize::new(0));
        let hook_runs_clone = Arc::clone(&hook_runs);
        inner.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected a process."))?;
            if command.program == "/usr/bin/custom_hook" {
                hook_runs_clone.fetch_add(1, Ordering::Relaxed);
                return Ok(success(Vec::new()));
            }
            if let Some(out) = command.args.windows(2).find_map(|pair| match pair {
                [k, v] if k == "-o" => Some(request.cwd.join(path::to_native(v))),
                _ => None,
            }) {
                host.seed_file(&out, b"obj")?;
            }
            Ok(success(Vec::new()))
        })?;

        let system = rcmake_host::SystemInfo {
            sysname: "Darwin".into(),
            ..inner.system()
        };
        let host = CapturingHost::for_test(inner.clone(), root, system);
        let mut services = Services::default();
        services.speed.probe_cache = ProbeCacheMode::Off;
        services.speed.probe_jobs = NonZeroUsize::new(1);
        let mut runtime = ConfigureRuntime::new(host, root, build, &services, true);
        let mut interp = interpreter(runtime.host(), root)?;
        let outcome = runtime.run(&mut interp, &[]);
        runtime.finish(outcome.exit_code == 0);
        assert_eq!(outcome.exit_code, 0, "case={case}");
        for var in [b"P1".as_slice(), b"P2", b"P3"] {
            assert_eq!(interp.cx().var_or_empty(var), "TRUE", "case={case}");
        }
        if case == "external_file_write" {
            let info_runs = inner.read(&info_log, ReadRange::All { limit: 1024 })?;
            assert_eq!(
                info_runs.as_slice(),
                b"xxx",
                "CMakeCInformation.cmake with external file writes must never be cached (must run 3/3 times)"
            );
        } else {
            assert_eq!(
                hook_runs.load(Ordering::Relaxed),
                3,
                "CMakeCInformation.cmake running an unadmitted process must never be cached (must run 3/3 times)"
            );
        }
    }
    Ok(())
}

/// Compile lines and `CMakeCInformation.cmake` reads of one prelude fixture run.
struct PreludeRun {
    compiles: Vec<Vec<BString>>,
    info_reads: usize,
}

/// Configure a project that runs `probes` with `c_info` as `CMakeCInformation.cmake`.
fn run_prelude_fixture(
    name: &str,
    c_info: &str,
    probes: &str,
    seed: impl FnOnce(&PureHost) -> HostResult<()>,
) -> TestResult<PreludeRun> {
    let root = Path::new("/work").join(format!("{name}-test"));
    let build = Path::new("/work").join(format!("{name}-build"));
    let platform = build.join("CMakeFiles/4.5.1");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.clone(), executable.clone()));
    inner.seed_file(&executable, b"fixture")?;
    inner.seed_file(Path::new("/usr/bin/cc"), b"fixture")?;
    seed(&inner)?;
    let modules = root.join("cmake/Modules");
    let info_path = modules.join("CMakeCInformation.cmake");
    inner.seed_file(
        &modules.join("CMakeDetermineSystem.cmake"),
        b"set(CMAKE_SYSTEM \"Darwin-24\")\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInitialize.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInformation.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n",
    )?;
    inner.seed_file(
        &info_path,
        format!(
            "{c_info}\n\
             set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -o <TARGET> <OBJECTS>\")\n\
             set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\n\
             set(CMAKE_C_INFORMATION_LOADED 1)\n",
        )
        .as_bytes(),
    )?;
    let platform_str = path::from_native_cmake(&platform);
    let script = format!(
        "\
cmake_minimum_required(VERSION 4.5)
project(PreludeFixture NONE)
set(CMAKE_PLATFORM_INFO_DIR \"{platform_str}\")
file(WRITE \"{platform_str}/CMakeSystem.cmake\" \"set(CMAKE_SYSTEM \\\"Darwin-24\\\")\\nset(CMAKE_SYSTEM_NAME \\\"Darwin\\\")\\nset(CMAKE_SYSTEM_LOADED 1)\\n\")
file(WRITE \"{platform_str}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER \\\"/usr/bin/cc\\\")\\nset(CMAKE_C_COMPILER_ID \\\"AppleClang\\\")\\nset(CMAKE_C_COMPILER_LOADED 1)\\n\")
set(CMAKE_C_COMPILER /usr/bin/cc)
set(CMAKE_C_COMPILER_ID AppleClang)
set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)
{probes}
"
    );
    inner.seed_file(&root.join("CMakeLists.txt"), script.as_bytes())?;

    let compiles = Arc::new(std::sync::Mutex::new(Vec::<Vec<BString>>::new()));
    let seen = Arc::clone(&compiles);
    inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.args.iter().any(|arg| arg == "-c")
            && let Ok(mut guard) = seen.lock()
        {
            guard.push(command.args.clone());
        }
        if let Some(out) = command.args.windows(2).find_map(|pair| match pair {
            [k, v] if k == "-o" => Some(request.cwd.join(path::to_native(v))),
            _ => None,
        }) {
            host.seed_file(&out, b"obj")?;
        }
        Ok(success(Vec::new()))
    })?;

    let system = rcmake_host::SystemInfo {
        sysname: "Darwin".into(),
        ..inner.system()
    };
    let info_reads = Arc::new(AtomicUsize::new(0));
    let host: Arc<dyn Host> = Arc::new(ReadCountingHost {
        inner: CapturingHost::for_test(inner.clone(), &root, system),
        watched: info_path,
        reads: Arc::clone(&info_reads),
    });
    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::Off;
    services.speed.probe_jobs = NonZeroUsize::new(1);
    let mut runtime = ConfigureRuntime::new(host, &root, &build, &services, true);
    let mut interp = interpreter(runtime.host(), &root)?;
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 0, "fixture {name}");
    let compiles = compiles
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?
        .clone();
    Ok(PreludeRun {
        compiles,
        info_reads: info_reads.load(Ordering::Relaxed),
    })
}

#[test]
fn prelude_snapshot_refuses_root_directory_state_it_cannot_restore() -> TestResult {
    let probes = "\
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
try_compile(P3 SOURCE_FROM_CONTENT p3.c [[int main(void) { return 2; }]] NO_CACHE NO_LOG)";
    let run = run_prelude_fixture(
        "prelude-root-defs",
        "add_definitions(-DROOTDEF=1 -fROOTFLAG)\n\
         set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> <DEFINES> <FLAGS> -o <OBJECT> -c <SOURCE>\")",
        probes,
        |_| Ok(()),
    )?;
    assert_eq!(run.compiles.len(), 3);
    for (index, args) in run.compiles.iter().enumerate() {
        for expected in ["-DROOTDEF=1", "-fROOTFLAG"] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "probe {index} lost {expected}: {args:?}"
            );
        }
    }
    assert_eq!(
        run.info_reads, 3,
        "root add_definitions() in CMakeCInformation.cmake must never be cached"
    );
    Ok(())
}

#[test]
fn prelude_snapshot_invalidates_on_mode_change() -> TestResult {
    let tool = Path::new("/work/prelude-mode-tool");
    let tool_str = path::from_native_cmake(tool);
    let probes = format!(
        "\
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) {{ return 0; }}]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) {{ return 1; }}]] NO_CACHE NO_LOG)
file(CHMOD \"{tool_str}\" PERMISSIONS OWNER_READ OWNER_WRITE OWNER_EXECUTE)
try_compile(P3 SOURCE_FROM_CONTENT p3.c [[int main(void) {{ return 2; }}]] NO_CACHE NO_LOG)"
    );
    let c_info = format!(
        "if(IS_EXECUTABLE \"{tool_str}\")\n\
         set(TOOL_TAG exec)\n\
         else()\n\
         set(TOOL_TAG plain)\n\
         endif()\n\
         set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -DTOOL=${{TOOL_TAG}} -o <OBJECT> -c <SOURCE>\")"
    );
    let run = run_prelude_fixture("prelude-mode", &c_info, &probes, |host| {
        host.seed_file(tool, b"tool")?;
        host.set_permissions(tool, 0o644)
    })?;
    let tags: Vec<&BString> = run
        .compiles
        .iter()
        .filter_map(|args| args.iter().find(|arg| arg.starts_with(b"-DTOOL=")))
        .collect();
    assert_eq!(
        tags,
        ["-DTOOL=plain", "-DTOOL=plain", "-DTOOL=exec"]
            .map(BString::from)
            .iter()
            .collect::<Vec<_>>(),
        "a +x mode change must invalidate the prelude snapshot"
    );
    assert_eq!(
        run.info_reads, 2,
        "P2 must reuse the snapshot and P3 must evaluate CMakeCInformation.cmake again"
    );
    Ok(())
}

#[test]
fn project_signature_try_compile_skips_prewarming_before_project() -> TestResult {
    use rcmake_model::GeneratorKind;

    let root = Path::new("/work/proj-prewarm-test");
    let build = Path::new("/work/proj-prewarm-build");
    let sub_src = root.join("sub");
    let executable = root.join("bin/rcmake");
    let inner = Arc::new(PureHost::new(root.into(), executable.clone()));
    inner.seed_file(&executable, b"fixture")?;
    inner.seed_file(Path::new("/bin/ninja"), b"\x7fELF-ninja-v1")?;
    inner.set_permissions(Path::new("/bin/ninja"), 0o755)?;
    let modules = root.join("cmake/Modules");
    inner.seed_file(
        &modules.join("CMakeDetermineSystem.cmake"),
        b"set(CMAKE_SYSTEM \"Darwin-24\")\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInitialize.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\n",
    )?;
    inner.seed_file(
        &modules.join("CMakeSystemSpecificInformation.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n",
    )?;
    inner.seed_file(
        &sub_src.join("CMakeLists.txt"),
        b"cmake_minimum_required(VERSION 4.5)\nmessage(FATAL_ERROR \"abort before project()\")\nproject(SubProj NONE)\n",
    )?;
    let sub_bin = build.join("sub-bin");
    let script = format!(
        "\
cmake_minimum_required(VERSION 4.5)
set(CMAKE_MAKE_PROGRAM /bin/ninja CACHE FILEPATH \"\")
project(Outer NONE)
try_compile(RES PROJECT SubProj SOURCE_DIR \"{}\" BINARY_DIR \"{}\")
",
        path::from_native_cmake(&sub_src),
        path::from_native_cmake(&sub_bin),
    );
    inner.seed_file(&root.join("CMakeLists.txt"), script.as_bytes())?;

    let ninja_runs = Arc::new(AtomicUsize::new(0));
    let ninja_clone = Arc::clone(&ninja_runs);
    inner.set_command_handler(move |_, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/bin/ninja" {
            ninja_clone.fetch_add(1, Ordering::Relaxed);
            return Ok(success(b"1.12.1\n".to_vec()));
        }
        Err(HostError::unsupported(format!(
            "Unexpected process: {}",
            command.program
        )))
    })?;

    let mut services = Services::default();
    services.speed.probe_cache = ProbeCacheMode::Off;
    services.speed.probe_jobs = NonZeroUsize::new(1);
    let mut runtime = ConfigureRuntime::new(inner.clone(), root, build, &services, true);
    let mut interp = interpreter(runtime.host(), root)?;
    interp.cx().project().generator = Some(GeneratorKind::Ninja);
    let outcome = runtime.run(&mut interp, &[]);
    runtime.finish(outcome.exit_code == 0);
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        ninja_runs.load(Ordering::Relaxed),
        0,
        "project-signature try_compile failing before project() must not prewarm ninja"
    );
    Ok(())
}

#[test]
fn direct_try_compile_never_replays_speculative_failure_on_path_mismatch() -> TestResult {
    // Probe 2 simulates a path-dependent check (such as `_Static_assert(sizeof(__FILE__) < 128)`)
    // that fails inside the speculative scratch dir (`Spec-*`) but succeeds in the foreground
    // build scratch dir (`TryCompile-*`). Direct `try_compile` must NOT replay speculative
    // failures, so `-j4` matches `-j1` (`TRUE`).
    let script = "\
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) { return 0; } /* path-sensitive */]] NO_CACHE NO_LOG)
";
    let make_fixture = || -> HostResult<Fixture> {
        let fixture = Fixture::new(script)?;
        let count = Arc::clone(&fixture.runs);
        let worker_count = Arc::clone(&fixture.speculative);
        fixture.inner.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected a process."))?;
            if command.program == "/usr/bin/xcrun" {
                let tool = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
                return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
            }
            if command.args.iter().any(|arg| arg == "-E")
                && command.args.iter().any(|arg| arg == "-v")
            {
                let mut output = success(Vec::new());
                output.stderr = format!(
                    "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
                )
                .into_bytes();
                return Ok(output);
            }
            if command.program == format!("{TOOLCHAIN}/clang").as_str() {
                let data = match command.args.as_slice() {
                    [flag] if flag == "-print-resource-dir" => {
                        b"/fixture/clang/resource\n".to_vec()
                    }
                    [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                    [flag] if flag == "-v" => Vec::new(),
                    _ => return Err(HostError::unsupported("Unexpected compiler query.")),
                };
                return Ok(success(data));
            }
            if command.program != "/usr/bin/cc" {
                return Err(HostError::unsupported("Unexpected process."));
            }
            count.fetch_add(1, Ordering::Relaxed);
            let is_worker = std::thread::current().name() == Some("rcmake-probe");
            if is_worker {
                worker_count.fetch_add(1, Ordering::Relaxed);
            } else if command.args.iter().any(|arg| arg.ends_with(b"p1.c")) {
                // Give the speculative worker time to run P2 before foreground reaches P2.
                std::thread::sleep(Duration::from_millis(25));
            }
            if is_worker
                && command.args.iter().any(|arg| arg.ends_with(b"p2.c"))
                && request.cwd.to_string_lossy().contains("Spec-")
            {
                return Ok(RunOutput {
                    stdout: Vec::new(),
                    stderr: b"error: static_assert failed: __FILE__ too long\n".to_vec(),
                    results: vec![ProcessResult::Exited(1)],
                });
            }
            let argument = |flag: &[u8]| {
                command.args.windows(2).find_map(|pair| match pair {
                    [key, value] if key.as_slice() == flag => {
                        Some(request.cwd.join(path::to_native(value)))
                    }
                    _ => None,
                })
            };
            let out = argument(b"-o")
                .ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
            host.seed_file(&out, b"test binary")?;
            if let Some(deps) = argument(b"-MF") {
                let source = command
                    .args
                    .iter()
                    .find(|arg| arg.ends_with(b".c"))
                    .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
                host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
            }
            if command.args.iter().any(|arg| arg == "-dependency_info") {
                let deps = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
                let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
                host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
            }
            Ok(success(b"compiler output\n".to_vec()))
        })?;
        Ok(fixture)
    };
    let names = [b"P1".as_slice(), b"P2"];
    let serial = make_fixture()?;
    let expected = serial.configure(ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("TRUE"), BString::from("TRUE")]);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = make_fixture()?;
        assert_eq!(
            parallel.configure(mode, 4, &names)?,
            expected,
            "direct try_compile in mode {mode:?} must fall back to foreground instead of replaying a speculative failure"
        );
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 1,
            "expected speculative worker to attempt P2 in mode {mode:?}"
        );
    }
    Ok(())
}

#[test]
fn async_publish_runs_once_and_warms_store_by_exit() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)\n",
    )?;
    // Cold configure with worker pool: foreground runs the probe ONCE via Observe journaling
    // and offloads store publication to the background ProbePublisher, draining cleanly before
    // configure finishes so immediate warm reconfigures hit with zero extra compilations.
    assert_eq!(
        fixture.configure_in("/work/cold-async", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture.speculative.load(Ordering::Relaxed),
        0,
        "single foreground miss must not trigger redundant worker recompilation"
    );

    // Warm configure in a different build tree must hit the published store entry
    // without running the compiler on either foreground or background workers.
    let runs_before_warm = fixture.runs.load(Ordering::Relaxed);
    assert_eq!(
        fixture.configure_in("/work/warm-async", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), runs_before_warm);
    Ok(())
}

#[test]
fn fast_empty_readonly_skips_toolchain_discovery_and_observes_new_entries() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)\n",
    )?;
    let discovery_calls = Arc::new(AtomicUsize::new(0));
    let compiler_calls = Arc::new(AtomicUsize::new(0));
    let discovery_count = Arc::clone(&discovery_calls);
    let compiler_count = Arc::clone(&compiler_calls);
    fixture.inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            discovery_count.fetch_add(1, Ordering::Relaxed);
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            discovery_count.fetch_add(1, Ordering::Relaxed);
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            discovery_count.fetch_add(1, Ordering::Relaxed);
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported("Unexpected process."));
        }
        compiler_count.fetch_add(1, Ordering::Relaxed);
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    // Empty local ReadOnly cache must fast-miss before running toolchain discovery.
    assert_eq!(
        fixture.configure_in("/work/ro-empty", ProbeCacheMode::ReadOnly, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(
        discovery_calls.load(Ordering::Relaxed),
        0,
        "empty local ReadOnly cache should skip toolchain discovery"
    );
    assert_eq!(compiler_calls.load(Ordering::Relaxed), 2);

    // Populate the store via a ReadWrite configure.
    assert_eq!(
        fixture.configure_in("/work/rw-fill", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(compiler_calls.load(Ordering::Relaxed), 4);

    // Next ReadOnly configure sees `entries/probe-v1` and hits with zero compiler calls.
    assert_eq!(
        fixture.configure_in("/work/ro-warm", ProbeCacheMode::ReadOnly, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(
        compiler_calls.load(Ordering::Relaxed),
        4,
        "ReadOnly must observe entries/probe-v1 once populated"
    );
    Ok(())
}

#[test]
fn check_include_file_speculation_hits_with_canonical_tmpdir_and_symlinked_build() -> TestResult {
    let script = "\
include(CheckIncludeFile)
check_include_file(sys/types.h HAVE_SYS_TYPES_H)
check_include_file(stdint.h    HAVE_STDINT_H)
check_include_file(stddef.h    HAVE_STDDEF_H)
";
    let names = [
        b"HAVE_SYS_TYPES_H".as_slice(),
        b"HAVE_STDINT_H",
        b"HAVE_STDDEF_H",
    ];
    let make_fixture = || -> HostResult<Fixture> {
        let fixture = Fixture::new(script)?;
        seed_all_stock_check_modules(&fixture)?;
        // Mirror macOS layout where `/tmp -> /private/tmp` is symlink-aliased while
        // `TMPDIR` points to a canonical non-symlinked directory.
        fixture.inner.create_dir_all(Path::new("/private/tmp"))?;
        fixture
            .inner
            .symlink(Path::new("/private/tmp"), Path::new("/tmp"))?;
        fixture
            .inner
            .create_dir_all(Path::new("/work/canonical-tmpdir"))?;
        fixture
            .inner
            .env_set(b"TMPDIR", Some(b"/work/canonical-tmpdir"));
        let count = Arc::clone(&fixture.runs);
        let worker_count = Arc::clone(&fixture.speculative);
        fixture.inner.set_command_handler(move |host, request, _| {
            let command = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected a process."))?;
            if command.program == "/usr/bin/xcrun" {
                let tool = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
                return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
            }
            if command.args.iter().any(|arg| arg == "-E")
                && command.args.iter().any(|arg| arg == "-v")
            {
                let mut output = success(Vec::new());
                output.stderr = format!(
                    "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
                )
                .into_bytes();
                return Ok(output);
            }
            if command.program == format!("{TOOLCHAIN}/clang").as_str() {
                let data = match command.args.as_slice() {
                    [flag] if flag == "-print-resource-dir" => {
                        b"/fixture/clang/resource\n".to_vec()
                    }
                    [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                    [flag] if flag == "-v" => Vec::new(),
                    _ => return Err(HostError::unsupported("Unexpected compiler query.")),
                };
                return Ok(success(data));
            }
            if command.program != "/usr/bin/cc" {
                return Err(HostError::unsupported("Unexpected process."));
            }
            let is_pool_worker = std::thread::current().name() == Some("rcmake-probe");
            if is_pool_worker {
                // Must stay strictly inside private `TMPDIR` and never jump to shared `/tmp`.
                assert!(
                    request.cwd.starts_with(Path::new("/work/canonical-tmpdir")),
                    "worker scratch {:?} escaped private TMPDIR into shared /tmp",
                    request.cwd
                );
            }
            count.fetch_add(1, Ordering::Relaxed);
            if is_pool_worker {
                worker_count.fetch_add(1, Ordering::Relaxed);
            }
            let argument = |flag: &[u8]| {
                command.args.windows(2).find_map(|pair| match pair {
                    [key, value] if key.as_slice() == flag => {
                        Some(request.cwd.join(path::to_native(value)))
                    }
                    _ => None,
                })
            };
            let out = argument(b"-o")
                .ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
            host.seed_file(&out, b"test binary")?;
            if let Some(deps) = argument(b"-MF") {
                let source = command
                    .args
                    .iter()
                    .find(|arg| arg.ends_with(b".c"))
                    .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
                host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
            }
            if command.args.iter().any(|arg| arg == "-dependency_info") {
                let deps = command
                    .args
                    .last()
                    .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
                let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
                host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
            }
            // Emit both logical (`Scratch`) and canonical (`CanonicalScratch`) paths just
            // like macOS clang/ninja output does on `/tmp` -> `/private/tmp`.
            let canonical_cwd = host
                .canonicalize(&request.cwd)
                .unwrap_or_else(|_| request.cwd.clone());
            let out_text = format!(
                "Change Dir: {}\nCanonical: {}\n",
                path::from_native_cmake(&request.cwd),
                path::from_native_cmake(&canonical_cwd),
            );
            Ok(success(out_text.into_bytes()))
        })?;
        Ok(fixture)
    };

    let serial = make_fixture()?;
    let expected = serial.configure_in("/tmp/zlib-serial", ProbeCacheMode::ReadWrite, 1, &names)?;
    assert_eq!(expected, vec![BString::from("1"); 3]);

    for mode in [ProbeCacheMode::ReadWrite, ProbeCacheMode::Off] {
        let parallel = make_fixture()?;
        assert_eq!(
            parallel.configure_in("/tmp/zlib-parallel", mode, 4, &names)?,
            expected
        );
        assert!(
            parallel.speculative.load(Ordering::Relaxed) >= 2,
            "expected consecutive zlib check_include_file calls to speculate in {mode:?}"
        );
        assert_eq!(
            parallel.runs.load(Ordering::Relaxed),
            serial.runs.load(Ordering::Relaxed),
            "speculated check_include_file results must hit without foreground re-runs in {mode:?}"
        );
    }
    Ok(())
}

#[test]
fn async_publish_rejects_probe_that_mutates_platform_info_dir() -> TestResult {
    let build = Path::new("/work/plat-build");
    let platform = build.join("CMakeFiles/4.5.1");
    let platform_str = path::from_native_cmake(&platform);
    let script = format!(
        "\
set(CMAKE_PLATFORM_INFO_DIR \"{platform_str}\")
set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)
file(WRITE \"{platform_str}/CMakeSystem.cmake\" \"set(CMAKE_SYSTEM \\\"Darwin-24\\\")\\nset(CMAKE_SYSTEM_NAME \\\"Darwin\\\")\\nset(CMAKE_SYSTEM_LOADED 1)\\n\")
file(WRITE \"{platform_str}/CMakeCCompiler.cmake\" \"set(CMAKE_C_COMPILER \\\"/usr/bin/cc\\\")\\nset(CMAKE_C_COMPILER_ID \\\"AppleClang\\\")\\nset(CMAKE_C_COMPILER_LOADED 1)\\nfile(WRITE \\\"\\${{CMAKE_PLATFORM_INFO_DIR}}/side_effect.txt\\\" \\\"mutated\\\")\\n\")
try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) {{ return 0; }}]] NO_CACHE NO_LOG)
"
    );
    let fixture = Fixture::new(&script)?;
    let modules = Path::new("/work/probes/cmake/Modules");
    fixture.inner.create_dir_all(modules)?;
    fixture.inner.seed_file(
        &modules.join("CMakeDetermineSystem.cmake"),
        b"set(CMAKE_SYSTEM \"Darwin-24\")\n",
    )?;
    fixture.inner.seed_file(
        &modules.join("CMakeSystemSpecificInitialize.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INITIALIZE_LOADED 1)\n",
    )?;
    fixture.inner.seed_file(
        &modules.join("CMakeSystemSpecificInformation.cmake"),
        b"set(CMAKE_SYSTEM_SPECIFIC_INFORMATION_LOADED 1)\n",
    )?;
    fixture.inner.seed_file(
        &modules.join("CMakeCInformation.cmake"),
        b"set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <OBJECT> -c <SOURCE>\")\n\
          set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")\n\
          set(CMAKE_C_SOURCE_FILE_EXTENSIONS c)\n\
          set(CMAKE_C_INFORMATION_LOADED 1)\n",
    )?;

    assert_eq!(
        fixture.configure_in("/work/plat-build", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(
        fixture.inner.read(
            &platform.join("side_effect.txt"),
            ReadRange::All { limit: 64 }
        )?,
        b"mutated"
    );
    let runs_after_first = fixture.runs.load(Ordering::Relaxed);
    assert_eq!(runs_after_first, 2);

    // Because the probe mutated `CMAKE_PLATFORM_INFO_DIR`, the shadow worker must have
    // refused to publish it: a second configure must miss the store and run live.
    fixture
        .inner
        .remove_file(&platform.join("side_effect.txt"))?;
    assert_eq!(
        fixture.configure_in("/work/plat-build", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(
        fixture.runs.load(Ordering::Relaxed),
        runs_after_first + 2,
        "probe mutating CMAKE_PLATFORM_INFO_DIR must never be published"
    );
    assert_eq!(
        fixture.inner.read(
            &platform.join("side_effect.txt"),
            ReadRange::All { limit: 64 }
        )?,
        b"mutated"
    );
    Ok(())
}

#[test]
fn copy_file_probe_runs_once_and_warms_store() -> TestResult {
    let fixture = Fixture::new(
        "try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] COPY_FILE /work/probes/copied_sync NO_CACHE NO_LOG)\n",
    )?;
    assert_eq!(
        fixture.configure_in("/work/cold-copy", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture.speculative.load(Ordering::Relaxed),
        0,
        "COPY_FILE probe must run once without redundant worker execution"
    );
    assert_eq!(
        fixture.inner.read(
            Path::new("/work/probes/copied_sync"),
            ReadRange::All { limit: 64 }
        )?,
        b"test binary"
    );

    // Warm run hits the published entry and materializes COPY_FILE.
    fixture
        .inner
        .remove_file(Path::new("/work/probes/copied_sync"))?;
    assert_eq!(
        fixture.configure_in("/work/warm-copy", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert_eq!(fixture.runs.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture.inner.read(
            Path::new("/work/probes/copied_sync"),
            ReadRange::All { limit: 64 }
        )?,
        b"test binary"
    );
    Ok(())
}

#[test]
fn repeated_probe_waits_for_inflight_async_publish_and_hits_store() -> TestResult {
    // Two identical probes separated by a non-probe statement (so lookahead does not
    // speculate the second one): probe 1 runs once and enqueues async store publication,
    // and probe 2 waits on the in-flight key then immediately hits the store without recompiling.
    let script = "\
try_compile(FIRST SOURCE_FROM_CONTENT same.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
if(FIRST)
  try_compile(SECOND SOURCE_FROM_CONTENT same.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
endif()
";
    let fixture = Fixture::new(script)?;
    assert_eq!(
        fixture.configure_in(
            "/work/repeat-async",
            ProbeCacheMode::ReadWrite,
            4,
            &[b"FIRST", b"SECOND"],
        )?,
        vec![BString::from("TRUE"), BString::from("TRUE")]
    );
    assert_eq!(
        fixture.runs.load(Ordering::Relaxed),
        2,
        "second identical probe should wait for in-flight async publish and hit the store"
    );
    assert_eq!(fixture.speculative.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn parallel_verbose_apple_evidence_link_runs_concurrently_and_cleans_up() -> TestResult {
    use std::sync::{Condvar, Mutex};

    let script = "\
set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -v -Wl,-v -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(OK SOURCE_FROM_CONTENT abi.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG OUTPUT_VARIABLE OUT)
";
    let fixture = Fixture::new(script)?;
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    // Timed rendezvous (never an unbounded Barrier) so a 1-CPU runner or thread-spawn
    // fallback can never hang.
    let rendezvous = Arc::new((Mutex::new(0usize), Condvar::new()));
    let evidence_outputs = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let fail_links = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runs = Arc::new(AtomicUsize::new(0));

    let in_flight_c = Arc::clone(&in_flight);
    let max_in_flight_c = Arc::clone(&max_in_flight);
    let rendezvous_c = Arc::clone(&rendezvous);
    let evidence_outputs_c = Arc::clone(&evidence_outputs);
    let fail_c = Arc::clone(&fail_links);
    let runs_c = Arc::clone(&runs);

    fixture.inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported("Unexpected process."));
        }
        runs_c.fetch_add(1, Ordering::Relaxed);
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let is_compile = command.args.iter().any(|arg| arg == "-c");
        let is_evidence_link = command.args.iter().any(|arg| arg == "-dependency_info");
        if !is_compile {
            let current = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight_c.fetch_max(current, Ordering::SeqCst);
            if !fail_c.load(Ordering::Relaxed)
                && let Ok(mut arrived) = rendezvous_c.0.lock()
            {
                *arrived += 1;
                if *arrived >= 2 {
                    rendezvous_c.1.notify_all();
                } else {
                    let _ = rendezvous_c.1.wait_timeout_while(
                        arrived,
                        Duration::from_millis(500),
                        |count| *count < 2,
                    );
                }
            }
            in_flight_c.fetch_sub(1, Ordering::SeqCst);
        }
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if is_evidence_link {
            if let Ok(mut paths) = evidence_outputs_c.lock() {
                paths.push(out.clone());
            }
            let dep_arg = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Missing -dependency_info trace path."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(
                &request.cwd.join(path::to_native(dep_arg)),
                bytes.as_bytes(),
            )?;
            // Simulate Apple linker creating an auxiliary .dSYM inside the private evidence subdir.
            host.create_dir_all(&out.with_extension("dSYM"))?;
            host.seed_file(&out, b"evidence binary")?;
        } else {
            host.seed_file(&out, b"real binary")?;
        }
        if !is_compile && fail_c.load(Ordering::Relaxed) {
            return Ok(RunOutput {
                results: vec![ProcessResult::Exited(1)],
                stdout: Vec::new(),
                stderr: b"ld: symbol not found\n".to_vec(),
            });
        }
        if is_evidence_link {
            Ok(success(b"evidence output (must never leak)\n".to_vec()))
        } else {
            Ok(success(b"verbose -v link output\n".to_vec()))
        }
    })?;

    // Cold run with `jobs = 4` overlaps foreground `-v` link and `-Wl,-dependency_info` link.
    let cold = fixture.configure_in(
        "/work/apple-link-cold",
        ProbeCacheMode::ReadWrite,
        4,
        &[b"OK", b"OUT"],
    )?;
    assert_eq!(cold.first().ok_or("Missing OK.")?, "TRUE");
    let out = cold.last().ok_or("Missing OUT.")?;
    assert!(out.windows(22).any(|w| w == b"verbose -v link output"));
    assert!(
        !out.windows(15).any(|w| w == b"evidence output"),
        "evidence link stdout must never replace foreground -v output"
    );
    if std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            2,
            "foreground -v link and -Wl,-dependency_info evidence link must execute concurrently"
        );
    }
    // Verify evidence link wrote inside its own unique private subdir (not directly into cwd).
    {
        let paths = evidence_outputs
            .lock()
            .map_err(|_| HostError::unsupported("lock poisoned"))?;
        assert!(!paths.is_empty());
        for path in paths.iter() {
            assert!(
                path.parent()
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".rcmake-link-evidence-")),
                "evidence output must reside in a private .rcmake-link-evidence-* subdir: {path:?}"
            );
        }
    }

    // Warm run must hit the cached verbose ABI probe with zero compiler/linker invocations.
    let runs_after_cold = runs.load(Ordering::Relaxed);
    let warm = fixture.configure_in(
        "/work/apple-link-warm",
        ProbeCacheMode::ReadWrite,
        4,
        &[b"OK", b"OUT"],
    )?;
    assert_eq!(warm.first(), cold.first());
    assert_eq!(
        runs.load(Ordering::Relaxed),
        runs_after_cold,
        "parallel verbose Apple link probe must warm-hit cleanly"
    );

    // Verify failure path also cleans up temporary evidence files and returns exact error output.
    fail_links.store(true, Ordering::Relaxed);
    let fail_script = "\
set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -v -Wl,-v -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(OK SOURCE_FROM_CONTENT fail_abi.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG OUTPUT_VARIABLE OUT)
";
    fixture.inner.seed_file(
        Path::new("/work/probes/CMakeLists.txt"),
        format!("{PROJECT}{fail_script}").as_bytes(),
    )?;
    let failed = fixture.configure_in(
        "/work/apple-link-fail",
        ProbeCacheMode::ReadWrite,
        4,
        &[b"OK", b"OUT"],
    )?;
    assert_eq!(failed.first().ok_or("Missing fail OK.")?, "FALSE");
    assert!(
        failed
            .last()
            .ok_or("Missing fail OUT.")?
            .windows(20)
            .any(|w| w == b"ld: symbol not found")
    );
    Ok(())
}

#[test]
fn parallel_verbose_apple_link_rejects_midlink_removed_search_root() -> TestResult {
    let script = "\
set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -v -Wl,-v -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(OK SOURCE_FROM_CONTENT abi.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
";
    let fixture = Fixture::new(script)?;
    let vanishing_parent = Path::new("/work/vanish_parent");
    let vanishing_root = vanishing_parent.join("lib");
    fixture.inner.create_dir_all(&vanishing_root)?;
    fixture
        .inner
        .seed_file(&vanishing_root.join("libcustom.dylib"), b"first lib")?;
    fixture.inner.sleep(Duration::from_secs(4));

    let runs = Arc::new(AtomicUsize::new(0));
    let runs_c = Arc::clone(&runs);
    let removed_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let removed_c = Arc::clone(&removed_once);
    let root_c = vanishing_root.clone();

    fixture.inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported("Unexpected process."));
        }
        runs_c.fetch_add(1, Ordering::Relaxed);
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            // Simulate the search directory disappearing right before the concurrent evidence link
            // runs (and POSIX updating the parent directory's mtime on unlink/rmdir), causing the
            // evidence link to record a missing search in `root_c` and fall back.
            if !removed_c.swap(true, Ordering::SeqCst) {
                let _ = host.remove_dir_all(&root_c);
                if let Some(parent) = root_c.parent() {
                    let _ = host.set_times(parent, None, Some(host.now()));
                }
            }
            let dep_arg = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Missing -dependency_info trace path."))?;
            let bytes = format!(
                "\0fixture\0\u{11}{}/libcustom.dylib\0\u{10}{SDK}/usr/lib/libSystem.tbd\0",
                root_c.display()
            );
            host.seed_file(
                &request.cwd.join(path::to_native(dep_arg)),
                bytes.as_bytes(),
            )?;
        }
        Ok(success(b"link ok\n".to_vec()))
    })?;

    assert_eq!(
        fixture.configure_in("/work/midlink-1", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    let runs_after_first = runs.load(Ordering::Relaxed);
    assert!(runs_after_first >= 3);

    // Because `vanishing_root` disappeared mid-link (mutating its parent after `cutoff`),
    // the fallback dependency trace MUST NOT be certified/published: a second configure
    // must miss the store and execute live again.
    assert_eq!(
        fixture.configure_in("/work/midlink-2", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert!(
        runs.load(Ordering::Relaxed) > runs_after_first,
        "mid-link removed search root must prevent publishing fallback library evidence"
    );

    // Also test a preflight-tracked `-L` directory disappearing mid-link WITHOUT updating
    // parent mtime: `finalize_parallel_evidence` + preflight recheck must still reject it.
    let tracked_root = Path::new("/work/tracked_vanish_lib");
    fixture.inner.create_dir_all(tracked_root)?;
    fixture
        .inner
        .seed_file(&tracked_root.join("libtracked.dylib"), b"tracked lib")?;
    let tracked_script = "\
set(CMAKE_C_LINK_EXECUTABLE \"<CMAKE_C_COMPILER> -v -Wl,-v -L/work/tracked_vanish_lib -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk -o <TARGET> <OBJECTS>\")
try_compile(OK SOURCE_FROM_CONTENT abi_tracked.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
";
    fixture.inner.seed_file(
        Path::new("/work/probes/CMakeLists.txt"),
        format!("{PROJECT}{tracked_script}").as_bytes(),
    )?;
    fixture.inner.sleep(Duration::from_secs(4));

    let tracked_runs = Arc::new(AtomicUsize::new(0));
    let tracked_runs_c = Arc::clone(&tracked_runs);
    let tracked_removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tracked_removed_c = Arc::clone(&tracked_removed);
    let tracked_root_c = tracked_root.to_path_buf();
    fixture.inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported("Unexpected process."));
        }
        tracked_runs_c.fetch_add(1, Ordering::Relaxed);
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            // Remove `-L` directory WITHOUT touching parent mtime.
            if !tracked_removed_c.swap(true, Ordering::SeqCst) {
                let _ = host.remove_dir_all(&tracked_root_c);
            }
            let dep_arg = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Missing -dependency_info trace path."))?;
            let bytes = format!(
                "\0fixture\0\u{11}{}/libtracked.dylib\0\u{10}{SDK}/usr/lib/libSystem.tbd\0",
                tracked_root_c.display()
            );
            host.seed_file(
                &request.cwd.join(path::to_native(dep_arg)),
                bytes.as_bytes(),
            )?;
        }
        Ok(success(b"link ok\n".to_vec()))
    })?;

    assert_eq!(
        fixture.configure_in("/work/tracked-1", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    let tracked_after_first = tracked_runs.load(Ordering::Relaxed);
    assert!(tracked_after_first >= 3);
    assert_eq!(
        fixture.configure_in("/work/tracked-2", ProbeCacheMode::ReadWrite, 4, &[b"OK"])?,
        vec![BString::from("TRUE")]
    );
    assert!(
        tracked_runs.load(Ordering::Relaxed) > tracked_after_first,
        "preflight-tracked -L directory disappearing mid-link must never publish"
    );
    Ok(())
}

#[test]
fn shared_tmp_never_wins_over_private_user_tmpdir() -> TestResult {
    let script = "\
try_compile(P1 SOURCE_FROM_CONTENT p1.c [[int main(void) { return 0; }]] NO_CACHE NO_LOG)
try_compile(P2 SOURCE_FROM_CONTENT p2.c [[int main(void) { return 1; }]] NO_CACHE NO_LOG)
";
    let fixture = Fixture::new(script)?;
    // Set up a shared world-writable symlinked `/tmp` alongside a private user `TMPDIR`.
    fixture.inner.create_dir_all(Path::new("/private/tmp"))?;
    fixture
        .inner
        .set_permissions(Path::new("/private/tmp"), 0o1777)?;
    fixture
        .inner
        .symlink(Path::new("/private/tmp"), Path::new("/tmp"))?;
    fixture
        .inner
        .create_private_dir(Path::new("/work/private-user-tmp"))?;
    fixture
        .inner
        .env_set(b"TMPDIR", Some(b"/work/private-user-tmp"));

    let worker_cwds = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
    let cwds_clone = Arc::clone(&worker_cwds);
    fixture.inner.set_command_handler(move |host, request, _| {
        let command = request
            .pipeline
            .first()
            .ok_or_else(|| HostError::unsupported("Expected a process."))?;
        if command.program == "/usr/bin/xcrun" {
            let tool = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected a tool name."))?;
            return Ok(success(format!("{TOOLCHAIN}/{tool}\n").into_bytes()));
        }
        if command.args.iter().any(|arg| arg == "-E") && command.args.iter().any(|arg| arg == "-v")
        {
            let mut output = success(Vec::new());
            output.stderr = format!(
                "#include <...> search starts here:\n {SDK}/usr/include\nEnd of search list.\n"
            )
            .into_bytes();
            return Ok(output);
        }
        if command.program == format!("{TOOLCHAIN}/clang").as_str() {
            let data = match command.args.as_slice() {
                [flag] if flag == "-print-resource-dir" => b"/fixture/clang/resource\n".to_vec(),
                [flag] if flag == "-print-target-triple" => b"arm64-apple-darwin\n".to_vec(),
                [flag] if flag == "-v" => Vec::new(),
                _ => return Err(HostError::unsupported("Unexpected compiler query.")),
            };
            return Ok(success(data));
        }
        if command.program != "/usr/bin/cc" {
            return Err(HostError::unsupported("Unexpected process."));
        }
        if std::thread::current().name() == Some("rcmake-probe")
            && let Ok(mut guard) = cwds_clone.lock()
        {
            guard.push(request.cwd.clone());
        }
        let argument = |flag: &[u8]| {
            command.args.windows(2).find_map(|pair| match pair {
                [key, value] if key.as_slice() == flag => {
                    Some(request.cwd.join(path::to_native(value)))
                }
                _ => None,
            })
        };
        let out =
            argument(b"-o").ok_or_else(|| HostError::unsupported("Expected a compiler output."))?;
        host.seed_file(&out, b"test binary")?;
        if let Some(deps) = argument(b"-MF") {
            let source = command
                .args
                .iter()
                .find(|arg| arg.ends_with(b".c"))
                .ok_or_else(|| HostError::unsupported("Expected a source file."))?;
            host.seed_file(&deps, format!("out.o: {source}\n").as_bytes())?;
        }
        if command.args.iter().any(|arg| arg == "-dependency_info") {
            let deps = command
                .args
                .last()
                .ok_or_else(|| HostError::unsupported("Expected linker evidence."))?;
            let bytes = format!("\0fixture\0\u{10}{SDK}/usr/lib/libSystem.tbd\0");
            host.seed_file(&request.cwd.join(path::to_native(deps)), bytes.as_bytes())?;
        }
        Ok(success(b"compiler output\n".to_vec()))
    })?;

    assert_eq!(
        fixture.configure_in(
            "/tmp/build-under-shared",
            ProbeCacheMode::ReadWrite,
            4,
            &[b"P1", b"P2"],
        )?,
        vec![BString::from("TRUE"), BString::from("TRUE")]
    );
    let cwds = worker_cwds
        .lock()
        .map_err(|_| HostError::unsupported("lock poisoned"))?;
    assert!(!cwds.is_empty(), "expected background workers to run");
    for cwd in cwds.iter() {
        assert!(
            cwd.starts_with(Path::new("/work/private-user-tmp")),
            "shared /tmp must never beat private TMPDIR: got {cwd:?}"
        );
        assert!(
            !cwd.starts_with(Path::new("/tmp")) && !cwd.starts_with(Path::new("/private/tmp")),
            "worker used shared /tmp instead of private TMPDIR: {cwd:?}"
        );
    }
    Ok(())
}

#[test]
fn executable_prefetch_records_only_an_identity_bound_to_the_hashed_handle() -> HostResult<()> {
    use rcmake_eval::journal::ExecutableDigestSource;

    struct BindingHost {
        inner: PureHost,
    }

    impl Host for BindingHost {
        rcmake_host::forward_host!(inner, fs, env, process, services);

        fn open_read_with_metadata(
            &self,
            path: &Path,
        ) -> HostResult<(
            Box<dyn rcmake_host::ReadSeek + '_>,
            Option<rcmake_host::Metadata>,
        )> {
            let metadata = self.inner.metadata_fresh(path, rcmake_host::Follow::Yes)?;
            Ok((self.inner.open_read(path)?, Some(metadata)))
        }
    }

    let exe = Path::new("/bin/rcmake");
    let pure = || -> HostResult<PureHost> {
        let host = PureHost::new(PathBuf::from("/work"), exe.to_path_buf());
        host.seed_file(exe, b"rcmake binary")?;
        Ok(host)
    };
    let never = std::sync::atomic::AtomicBool::new(false);

    let bound = BindingHost { inner: pure()? };
    let digest = super::ExecutableDigest::default();
    digest.prefetch(&bound, &never);
    let expected = rcmake_store::file_digest(&bound, exe)?;
    let (bytes, identity) = digest
        .executable_digest(exe)
        .ok_or_else(|| HostError::unsupported("Expected a bound executable digest."))?;
    assert_eq!(bytes, *expected.as_bytes());
    assert_eq!(identity.len, b"rcmake binary".len() as u64);

    let unbound = pure()?;
    let digest = super::ExecutableDigest::default();
    digest.prefetch(&unbound, &never);
    assert_eq!(digest.once.get().copied().flatten(), Some(expected));
    assert!(digest.executable_digest(exe).is_none());
    Ok(())
}

#[test]
fn async_publish_commits_file_source_probe_and_hits_warm() -> TestResult {
    let source = Path::new("/work/probes/t.c");
    let fixture = Fixture::new("try_compile(R SOURCES ${CMAKE_SOURCE_DIR}/t.c NO_CACHE NO_LOG)\n")?;
    fixture
        .inner
        .seed_file(source, b"int main(void) { return 0; }\n")?;
    fixture.inner.sleep(Duration::from_secs(4));
    for build in ["/work/cold-file", "/work/warm-file"] {
        let values = fixture.configure_in(build, ProbeCacheMode::ReadWrite, 4, &[b"R"])?;
        assert_eq!(values, [BString::from("TRUE")]);
        assert_eq!(fixture.runs.load(Ordering::Relaxed), 2, "build {build}");
    }
    Ok(())
}

#[test]
fn unrelated_and_result_variable_watches_keep_probes_cached_with_identical_callbacks() -> TestResult
{
    let fixture = Fixture::new(
        "function(log_access var access)
  set_property(GLOBAL APPEND PROPERTY WATCH_LOG \"${var}:${access}\")
endfunction()
variable_watch(UNRELATED_VAR log_access)
variable_watch(OK log_access)
variable_watch(OUT log_access)
try_compile(OK SOURCE_FROM_CONTENT main.c [[int main(void) { return 0; }]] OUTPUT_VARIABLE OUT NO_CACHE NO_LOG)
get_property(WATCH_LOG GLOBAL PROPERTY WATCH_LOG)
",
    )?;
    let expected = vec![
        BString::from("TRUE"),
        BString::from("OK:MODIFIED_ACCESS;OUT:MODIFIED_ACCESS"),
    ];
    for build in ["/work/cold-watch", "/work/warm-watch"] {
        let values =
            fixture.configure_in(build, ProbeCacheMode::ReadWrite, 1, &[b"OK", b"WATCH_LOG"])?;
        assert_eq!(values, expected, "build {build}");
        // The warm configure in a new build tree reuses the stored entry.
        assert_eq!(fixture.runs.load(Ordering::Relaxed), 2, "build {build}");
    }
    Ok(())
}

/// The cached path must not read or write parent variables through accessors that
/// notify `variable_watch()`. Otherwise a hit and a miss fire different callbacks.
#[test]
fn cached_probe_path_never_notifies_variable_watches() {
    let sources = [
        ("active.rs", include_str!("../active.rs")),
        ("active/compiler.rs", include_str!("compiler.rs")),
        (
            "active/compiler/flags.rs",
            include_str!("compiler/flags.rs"),
        ),
        (
            "active/compiler/hazards.rs",
            include_str!("compiler/hazards.rs"),
        ),
        ("active/compiler/link.rs", include_str!("compiler/link.rs")),
        (
            "active/compiler/search.rs",
            include_str!("compiler/search.rs"),
        ),
        (
            "active/compiler/selection.rs",
            include_str!("compiler/selection.rs"),
        ),
        (
            "active/compiler/toolchain.rs",
            include_str!("compiler/toolchain.rs"),
        ),
        (
            "active/compiler/wrapper.rs",
            include_str!("compiler/wrapper.rs"),
        ),
        ("active/remote.rs", include_str!("remote.rs")),
        ("active/speculate.rs", include_str!("speculate.rs")),
        ("cache.rs", include_str!("../cache.rs")),
        ("journal.rs", include_str!("../journal.rs")),
        ("journal_host.rs", include_str!("../journal_host.rs")),
        ("template.rs", include_str!("../template.rs")),
    ];
    let notifying = [
        ".var(",
        ".with_var(",
        ".append_list_var(",
        ".set_var(",
        ".unset_var(",
        ".set_parent_scope(",
    ];
    for (file, text) in sources {
        for accessor in notifying {
            assert!(
                !text.contains(accessor),
                "{file} calls `{accessor}`, which can notify a variable watch"
            );
        }
    }
}

#[test]
fn language_standard_and_linker_flags_are_admitted_and_keyed_by_value() -> TestResult {
    let source = Path::new("/work/probes/t.c");
    let lists = |standard: &str, linker: &str| {
        format!(
            "{PROJECT}try_compile(OK SOURCES /work/probes/t.c CMAKE_FLAGS \
             -DCMAKE_C_STANDARD={standard} -DCMAKE_C_STANDARD_REQUIRED=ON \
             -DCMAKE_C_EXTENSIONS=OFF -DCMAKE_EXE_LINKER_FLAGS={linker} NO_CACHE NO_LOG)\n"
        )
    };
    let fixture = Fixture::new("")?;
    fixture
        .inner
        .seed_file(source, b"int main(void) { return 0; }\n")?;
    let root = Path::new("/work/probes/CMakeLists.txt");
    // Each row: standard, linker flags, and the compiler runs after the configure.
    for (standard, linker, runs) in [
        ("11", "-Wl,-dead_strip", 2),
        ("11", "-Wl,-dead_strip", 2),
        ("17", "-Wl,-dead_strip", 4),
        ("17", "-Wl,-headerpad_max_install_names", 6),
        ("11", "-Wl,-dead_strip", 6),
    ] {
        fixture
            .inner
            .seed_file(root, lists(standard, linker).as_bytes())?;
        let values = fixture.configure(ProbeCacheMode::ReadWrite, 1, &[b"OK"])?;
        assert_eq!(values, [BString::from("TRUE")]);
        assert_eq!(
            fixture.runs.load(Ordering::Relaxed),
            runs,
            "standard {standard}, linker flags {linker}"
        );
    }
    Ok(())
}

#[test]
fn bindir_signature_with_source_in_scratch_publishes_and_hits() -> TestResult {
    let fixture = Fixture::new(
        "file(WRITE ${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/src.c \"int main(void) { return ${CODE}; }\\n\")
try_compile(OK ${CMAKE_BINARY_DIR} ${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/src.c OUTPUT_VARIABLE OUT)
",
    )?;
    let root = Path::new("/work/probes/CMakeLists.txt");
    let base = String::from_utf8(
        fixture
            .inner
            .read(root, ReadRange::All { limit: 1 << 20 })?,
    )?;
    // Each row: source code, an extra scratch file, and the compiler runs after the configure.
    for (code, stale, runs) in [
        ("0", false, 2),
        ("0", false, 2),
        ("1", false, 4),
        ("0", false, 4),
        ("0", true, 6),
        ("0", true, 8),
    ] {
        let extra = if stale {
            "file(WRITE ${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/stale.txt x)\n"
        } else {
            ""
        };
        let lists = base.replacen(
            "file(WRITE",
            &format!("set(CODE {code})\n{extra}file(WRITE"),
            1,
        );
        fixture.inner.seed_file(root, lists.as_bytes())?;
        let build = format!("/work/bindir-{code}-{stale}-{runs}");
        let values = fixture.configure_in(&build, ProbeCacheMode::ReadWrite, 4, &[b"OK"])?;
        assert_eq!(values, [BString::from("TRUE")]);
        assert_eq!(
            fixture.runs.load(Ordering::Relaxed),
            runs,
            "code {code}, stale scratch file {stale}"
        );
    }
    Ok(())
}

#[test]
fn build_tree_include_root_leaves_the_probe_scratch_out_of_its_listing() -> TestResult {
    // The OpenCV LAPACK check passes `${CMAKE_BINARY_DIR}` as an include root. The
    // probe's own `CMakeTmp` scratch is below that root.
    let fixture = Fixture::new(
        "set(CMAKE_C_COMPILE_OBJECT \"<CMAKE_C_COMPILER> -isysroot /Library/Developer/CommandLineTools/SDKs/MacOSX.sdk <INCLUDES> -o <OBJECT> -c <SOURCE>\")
file(WRITE ${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/src.c \"#include <stdio.h>\\nint main(void) { return 0; }\\n\")
try_compile(OK ${CMAKE_BINARY_DIR} ${CMAKE_BINARY_DIR}/CMakeFiles/CMakeTmp/src.c
  CMAKE_FLAGS -DINCLUDE_DIRECTORIES=${CMAKE_BINARY_DIR} OUTPUT_VARIABLE OUT)
",
    )?;
    fixture
        .inner
        .seed_file(Path::new(SDK).join("usr/include/stdio.h").as_path(), b"")?;
    // The first warm run sees the files that the cold configure wrote at its end.
    // Later runs see the same build tree, so only the scratch changes between them.
    let mut runs = Vec::new();
    for _ in 0..3 {
        let values = fixture.configure(ProbeCacheMode::ReadWrite, 1, &[b"OK"])?;
        assert_eq!(values, [BString::from("TRUE")]);
        runs.push(fixture.runs.load(Ordering::Relaxed));
    }
    assert_eq!(
        runs[2], runs[1],
        "compiler runs after each configure: {runs:?}"
    );

    // A new file outside the scratch changes the listing.
    fixture
        .inner
        .seed_file(Path::new("/work/build/generated.h"), b"")?;
    fixture.configure(ProbeCacheMode::ReadWrite, 1, &[b"OK"])?;
    assert!(fixture.runs.load(Ordering::Relaxed) > runs[2]);
    Ok(())
}

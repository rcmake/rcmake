use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use wefti_base::BString;
use wefti_eval::Cx;
use wefti_host::{
    FileKind, FileTime, Follow, Host, ProcessResult, ReadRange, RunOutput, RunRequest, path,
};
use wefti_store::{Digest, InputStamp, Trace, TraceMemo, VerifyOutcome};

use crate::configure::build_tool_facts::{BuildToolFacts, VerifiedNinja};
use crate::configure::platform_queries::{PlatformQueries, RecordedQueries};

use super::super::journal::{DependencyClosure, ProcessVerifier, SearchObservation, depfile};
use super::super::plan::{
    CachedEnv, locale_neutral_environment, process_environment, process_environment_fingerprint,
};

mod flags;
mod hazards;
mod link;
mod search;
mod selection;
mod toolchain;
mod wrapper;

use flags::{
    Flags, admit_linker_args, admit_wl_flag, attached_search, library_file, private_path, pure_flag,
};
use hazards::source_hazards;
use link::{driver_only_failure, link_dependencies};
use search::SearchMemo;
pub(super) use selection::ProbeCompiler;
use toolchain::{Family, ToolchainEvidence, query_in, query_in_exited};
pub(in crate::configure) use toolchain::{ReuseWarningReason, compiler_reuse_warning};

const LINK_TRACE: &str = ".wefti-link-dependencies";
const GNU_LINK_TRACE: &str = "-Wl,--dependency-file=.wefti-link-dependencies";
const COMPILE_TRACE: &str = ".wefti-compile-dependencies";
const MSVC_TRACE: &str = ".wefti-source-dependencies.json";
const FAILURE_TRACE: &str = ".wefti-failed-dependencies";

pub(super) fn admit_source(name: &[u8], source: &[u8]) -> bool {
    flags::source_language(name).is_some()
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(byte))
        && !source.contains(&0)
        && source_hazards(source)
}

pub(super) fn source_language(name: &[u8]) -> Option<bool> {
    flags::source_language(name)
}

enum NinjaEvidence {
    /// Non-Ninja generator: no Ninja version verification applies.
    NotRequired,
    /// `CMAKE_MAKE_PROGRAM` verified as a certified native Ninja >= 1.3 binary
    /// under an admitted environment, eligible for probe caching and replay.
    Certified(Box<VerifiedNinja>),
    /// Uncertified (for example a script wrapper or non-admitted environment) or
    /// invalid Ninja: bypass probe cache lookup and speculation, falling back to
    /// live child execution.
    Uncertified,
}

/// Verify the active Ninja executable live in `probe_cwd` and return replayable evidence
/// only when it is a native binary under an admitted environment. Uncertified wrappers or
/// binaries that fail in `probe_cwd` decline probe-cache lookup and speculation so the
/// child executes live in its own directory.
fn ninja_snapshot(
    host: &dyn Host,
    cx: &mut Cx<'_>,
    memo: &TraceMemo,
    probe_cwd: &Path,
    env: &CachedEnv,
) -> NinjaEvidence {
    if !matches!(
        cx.project().generator,
        Some(wefti_model::GeneratorKind::Ninja | wefti_model::GeneratorKind::NinjaMultiConfig)
    ) {
        return NinjaEvidence::NotRequired;
    }
    let program = path::to_native(&cx.var_or_empty(b"CMAKE_MAKE_PROGRAM"));
    if !program.is_absolute() {
        return NinjaEvidence::Uncertified;
    }
    let native = env.admitted
        && host
            .canonicalize(&program)
            .ok()
            .is_some_and(|canonical| super::native_ninja(host, &canonical));
    if !native {
        return NinjaEvidence::Uncertified;
    }
    let Ok(digest) = memo.file_digest(host, &program) else {
        return NinjaEvidence::Uncertified;
    };
    let cwd = probe_cwd.to_path_buf();
    let raw_env = env.raw.to_vec();
    let verified = if let Some(facts) = cx.session_data::<Arc<BuildToolFacts>>() {
        facts.sample_screened_ninja(host, Some(memo), &program, digest, raw_env, cwd)
    } else {
        BuildToolFacts::default().sample_screened_ninja(
            host,
            Some(memo),
            &program,
            digest,
            raw_env,
            cwd,
        )
    };
    match verified {
        Some(verified) => NinjaEvidence::Certified(Box::new(verified)),
        None => NinjaEvidence::Uncertified,
    }
}

/// Copy the platform queries that a try-compile child can reuse.
fn platform_snapshot(host: &dyn Host, cx: &Cx<'_>, env: &CachedEnv) -> RecordedQueries {
    let mut environment = env.raw.to_vec();
    process_environment(&mut environment);
    cx.session_data::<Arc<PlatformQueries>>()
        .and_then(|memo| {
            memo.refresh(host, &environment);
            memo.snapshot(host, &environment)
        })
        .unwrap_or_default()
}

pub(in crate::configure) fn admit_environment(environment: &[(BString, BString)]) -> bool {
    !environment.iter().any(|(name, value)| {
        let name = name.to_ascii_uppercase();
        !value.is_empty()
            && (matches!(
                name.as_slice(),
                b"COMPILER_PATH"
                    | b"CCC_OVERRIDE_OPTIONS"
                    | b"GCC_EXEC_PREFIX"
                    | b"TOOLCHAINS"
                    | b"DEPENDENCIES_OUTPUT"
                    | b"SUNPRO_DEPENDENCIES"
                    | b"VS_UNICODE_OUTPUT"
                    | b"LD_PRELOAD"
                    | b"LD_AUDIT"
                    | b"LD_LIBRARY_PATH"
                    | b"BASH_ENV"
                    | b"ENV"
                    | b"SHELLOPTS"
                    | b"BASHOPTS"
            ) || [
                b"DYLD_".as_slice(),
                b"LD_TRACE_",
                b"CLANG_CONFIG_FILE_",
                b"BASH_FUNC_",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix)))
    })
}

pub(super) fn admit_cmake_flag(flag: &[u8]) -> bool {
    // The option changes only warnings about unused cache entries.
    if flag.is_empty() || flag == b"--no-warn-unused-cli" {
        return true;
    }
    let Some(define) = flag.strip_prefix(b"-D") else {
        return false;
    };
    let mut parts = define.splitn(2, |&byte| byte == b'=');
    let (Some(name), Some(value)) = (parts.next(), parts.next()) else {
        return false;
    };
    let key = name.split(|&byte| byte == b':').next().unwrap_or_default();
    if key == b"CMAKE_SKIP_RPATH" {
        return wefti_base::truth::is_on(value) || wefti_base::truth::is_off(value);
    }
    // The language standard settings only select compile flags of the test project.
    // The process verifier still checks each compiler and linker argument.
    let language_setting = key.strip_prefix(b"CMAKE_").is_some_and(|rest| {
        [
            b"_STANDARD".as_slice(),
            b"_STANDARD_REQUIRED",
            b"_EXTENSIONS",
        ]
        .iter()
        .any(|suffix| {
            rest.strip_suffix(*suffix).is_some_and(|language| {
                matches!(
                    language,
                    b"C" | b"CXX" | b"OBJC" | b"OBJCXX" | b"CUDA" | b"HIP"
                )
            })
        })
    });
    language_setting
        || matches!(
            key,
            b"COMPILE_DEFINITIONS"
                | b"INCLUDE_DIRECTORIES"
                | b"LINK_DIRECTORIES"
                | b"CMAKE_C_FLAGS"
                | b"CMAKE_CXX_FLAGS"
                | b"CMAKE_C_STANDARD_LIBRARIES"
                | b"CMAKE_CXX_STANDARD_LIBRARIES"
                | b"EXE_LINKER_FLAGS"
                | b"CMAKE_EXE_LINKER_FLAGS"
                | b"CMAKE_SHARED_LINKER_FLAGS"
                | b"CMAKE_MODULE_LINKER_FLAGS"
                | b"CMAKE_STATIC_LINKER_FLAGS"
        )
}

/// Admit one `COMPILE_DEFINITIONS` item.
///
/// The probe project splits each item into command words. Simple words split
/// at white space in the same way.
pub(super) fn admit_definition(flag: &[u8]) -> bool {
    if flag.iter().any(u8::is_ascii_whitespace) {
        return !flag.iter().any(|byte| b"\"'\\".contains(byte))
            && flag
                .split(u8::is_ascii_whitespace)
                .filter(|word| !word.is_empty())
                .all(admit_definition_word);
    }
    admit_definition_word(flag)
}

fn admit_definition_word(flag: &[u8]) -> bool {
    matches!(
        flag,
        b"-v" | b"-Wl,-v" | b"-pie" | b"-no-pie" | b"-nopie" | b"-rdynamic"
    ) || pure_flag(flag)
        || admit_wl_flag(flag)
        || attached_search(flag).is_some()
        || matches!(
            flag,
            b"-I"
                | b"-isystem"
                | b"-iquote"
                | b"-idirafter"
                | b"-F"
                | b"-iframework"
                | b"-D"
                | b"-U"
        )
}

pub(super) fn admit_link(flag: &[u8]) -> bool {
    admit_framework_item(flag)
        || flag.starts_with(b"-l")
        || flag.starts_with(b"-L")
        || matches!(
            flag,
            b"-framework" | b"-Xlinker" | b"-pie" | b"-no-pie" | b"-nopie" | b"-rdynamic"
        )
        || admit_wl_flag(flag)
        || flag.strip_prefix(b"LINKER:").is_some_and(admit_linker_args)
        || pure_flag(flag)
        || flag
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_+.-:".contains(byte))
        || (path::to_native(flag).is_absolute() && library_file(flag))
}

/// Admit `-framework <Name>` as one `LINK_LIBRARIES` item.
///
/// The generated link line splits the item into the two words that
/// `flags::classify` verifies. Other framework options stay out, because
/// `classify` does not accept them.
fn admit_framework_item(flag: &[u8]) -> bool {
    // Only a space or a tab separates the words. A line break or a form feed
    // stays in the name, so `library_name` rejects it.
    let mut words = flag
        .split(|&byte| matches!(byte, b' ' | b'\t'))
        .filter(|word| !word.is_empty());
    matches!(
        (words.next(), words.next(), words.next()),
        (Some(b"-framework"), Some(name), None)
            if flags::library_name(name) && !name.starts_with(b".")
    )
}

type ToolKey = (PathBuf, PathBuf, BString, bool, Digest);

/// Evidence counters that `WEFTI_PROBE_STATS=1` reports.
///
/// The counters count the second processes that collect dependency evidence,
/// and the canonical path lookups of the closure checks.
#[derive(Default)]
pub(super) struct EvidenceStats {
    /// Second links for a verbose (`-v`) link.
    verbose_link: AtomicU64,
    /// Second links for an Apple link that did not find a library.
    failed_link_relink: AtomicU64,
    /// `-E -M -MG` passes for a failed compile.
    failed_compile_preprocess: AtomicU64,
    /// Failed Apple links without evidence. These results are not cached.
    failed_link_no_evidence: AtomicU64,
    /// Failed compiles that used the depfile of the compile.
    failed_compile_depfile: AtomicU64,
    /// Failed compiles that the driver rejected before the compiler ran.
    driver_only_failure: AtomicU64,
    /// Wall time in nanoseconds of the second processes.
    secondary_ns: AtomicU64,
    /// Canonical path lookups of the sealed root and header coverage checks.
    closure_canonicalize: AtomicU64,
    /// The part of [`Self::closure_canonicalize`] that the sealed root check made.
    sealed_canonicalize: AtomicU64,
}

impl EvidenceStats {
    fn count(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Format the one-line evidence summary.
    pub(super) fn summary(&self) -> String {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        format!(
            "-- Probe evidence: verbose_link={} failed_link_relink={} \
             failed_compile_preprocess={} failed_link_no_evidence={} \
             failed_compile_depfile={} driver_only_failure={} secondary_ns={} \
             closure_canonicalize={} sealed_canonicalize={}\n",
            load(&self.verbose_link),
            load(&self.failed_link_relink),
            load(&self.failed_compile_preprocess),
            load(&self.failed_link_no_evidence),
            load(&self.failed_compile_depfile),
            load(&self.driver_only_failure),
            load(&self.secondary_ns),
            load(&self.closure_canonicalize),
            load(&self.sealed_canonicalize),
        )
    }
}

pub(super) use toolchain::AppleToolQueries;

/// Predict the search flags of the first compile of each language in
/// `languages`, where `false` is C and `true` is C++.
pub(super) fn predicted_first_searches(
    cx: &Cx<'_>,
    languages: &[bool],
) -> Vec<(bool, Vec<BString>)> {
    languages
        .iter()
        .filter_map(|&cxx| search::predicted_first_search(cx, cxx).map(|search| (cxx, search)))
        .collect()
}

/// Start include search queries in the session memo before a compile asks
/// for them. A consumer takes a result only for an equal key.
#[derive(Clone)]
pub(super) struct SearchPrefetch(Arc<SearchMemo>);

impl SearchPrefetch {
    pub(super) fn start(
        &self,
        host: &Arc<dyn Host>,
        driver: &Path,
        search: Vec<BString>,
        cxx: bool,
        environment: &[(BString, BString)],
    ) {
        self.0.prefetch(host, driver, search, cxx, environment);
    }
}

impl SessionEvidence {
    pub(super) fn search_prefetch(&self) -> SearchPrefetch {
        SearchPrefetch(Arc::clone(&self.searches))
    }

    /// Read and store the toolchain facts of this session in `facts`.
    pub(super) fn attach_crosstree(
        &self,
        facts: &crate::configure::try_compile::crosstree::CrossTree,
    ) {
        self.apple_tools.attach_crosstree(facts);
        self.searches.attach_crosstree(facts);
    }
}

#[derive(Default)]
pub(super) struct SessionEvidence {
    tools: Mutex<BTreeMap<ToolKey, Arc<ToolchainEvidence>>>,
    searches: Arc<SearchMemo>,
    pub(super) apple_tools: Arc<AppleToolQueries>,
    pub(super) stats: Arc<EvidenceStats>,
    /// The evidence of the last foreground selection. A shadow interpreter takes
    /// its platform and Ninja facts.
    reference: Mutex<Option<Arc<CompilerEvidence>>>,
}

#[derive(Clone)]
pub(super) struct CompilerEvidence {
    host: Arc<dyn Host>,
    program: PathBuf,
    memo: Arc<TraceMemo>,
    toolchain: Arc<ToolchainEvidence>,
    archive: BTreeMap<PathBuf, InputStamp>,
    searches: Arc<SearchMemo>,
    cxx: bool,
    external_source: Option<(PathBuf, Digest)>,
    platform: RecordedQueries,
    live_platform: Arc<Mutex<RecordedQueries>>,
    ninja: Option<VerifiedNinja>,
    stats: Arc<EvidenceStats>,
    /// Depfiles that `instrument` could not remove before a compile.
    stale_traces: Arc<Mutex<BTreeSet<PathBuf>>>,
}

impl CompilerEvidence {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        host: Arc<dyn Host>,
        cx: &mut Cx<'_>,
        session: &SessionEvidence,
        name: &[u8],
        memo: &Arc<TraceMemo>,
        external_source: Option<(PathBuf, Digest)>,
        probe_cwd: &Path,
        env: &CachedEnv,
    ) -> Option<Self> {
        let cxx = flags::source_language(name)?;
        let language: &[u8] = if cxx { b"CXX" } else { b"C" };
        let compiler_var = |suffix: &[u8]| cx.var_or_empty(&[b"CMAKE_", language, suffix].concat());
        if !compiler_var(b"_COMPILER_LAUNCHER").is_empty() {
            return None;
        }
        let id = compiler_var(b"_COMPILER_ID");
        let family = Family::from_id(&id)?;
        if family == Family::Msvc && !msvc_dependency_version(&compiler_var(b"_COMPILER_VERSION")) {
            return None;
        }
        let program = path::to_native(&compiler_var(b"_COMPILER"));
        let sdk = path::to_native(&cx.var_or_empty(b"_CMAKE_OSX_SYSROOT_PATH"));
        let sdk = if sdk.is_absolute() {
            sdk
        } else {
            path::to_native(&cx.var_or_empty(b"CMAKE_OSX_SYSROOT"))
        };
        let key = (program.clone(), sdk.clone(), id, cxx, env.tool_fingerprint);
        let mut tools = session.tools.lock().ok()?;
        if tools.get(&key).is_some_and(|toolchain| {
            memo.verify(host.as_ref(), &toolchain.tools) != VerifyOutcome::Hit
        }) {
            tools.remove(&key);
            session.searches.clear();
        }
        let (toolchain, platform) = if let Some(toolchain) = tools.get(&key) {
            (Arc::clone(toolchain), None)
        } else {
            let previous = (family == Family::AppleClang)
                .then(|| {
                    tools.iter().find_map(|(other, evidence)| {
                        (other.2 == key.2 && other.3 != cxx && other.4 == key.4)
                            .then_some(evidence.as_ref())
                    })
                })
                .flatten();
            let facts = session.searches.crosstree();
            let fact = facts.and_then(|facts| {
                ToolchainEvidence::fact_key(facts, family, &program, &sdk, cxx, &env.raw)
            });
            // Discovery and the platform samples are independent system queries.
            let (toolchain, platform) = crate::configure::concurrent::join(
                || {
                    if let (Some(facts), Some(fact)) = (facts, &fact)
                        && let Some(stored) = ToolchainEvidence::stored(
                            facts,
                            fact,
                            family,
                            &program,
                            Arc::clone(memo),
                        )
                    {
                        return Some(stored);
                    }
                    let found = ToolchainEvidence::discover(
                        host.as_ref(),
                        family,
                        &program,
                        &sdk,
                        cxx,
                        Arc::clone(memo),
                        previous,
                        &session.apple_tools,
                    )?;
                    if let (Some(facts), Some(fact)) = (facts, &fact) {
                        found.store(facts, fact);
                    }
                    Some(found)
                },
                || platform_snapshot(host.as_ref(), cx, env),
            );
            let toolchain = Arc::new(toolchain.flatten()?);
            if tools.len() < 32 {
                tools.insert(key, Arc::clone(&toolchain));
            }
            (toolchain, Some(platform))
        };
        drop(tools);
        if toolchain.family != Family::Msvc
            && cx.services().speed.probe_cache != wefti_eval::ProbeCacheMode::Verify
            && let Some(search) = search::predicted_first_search(cx, cxx)
        {
            // The first compile of a language waits for this query in `preflight`.
            // Start it now so that it overlaps the child configure.
            session
                .searches
                .prefetch(&host, &toolchain.driver, search, cxx, &env.raw);
        }
        let mut archive = BTreeMap::new();
        if cx.var_or_empty(b"CMAKE_TRY_COMPILE_TARGET_TYPE") == "STATIC_LIBRARY" {
            for variable in [b"CMAKE_AR".as_slice(), b"CMAKE_RANLIB"] {
                let file = path::to_native(&cx.var_or_empty(variable));
                if file.as_os_str().is_empty() {
                    continue;
                }
                if !file.is_absolute() {
                    return None;
                }
                archive.insert(
                    file.clone(),
                    InputStamp::FileHash {
                        digest: memo.file_digest(host.as_ref(), &file).ok()?,
                        path: file,
                    },
                );
            }
        }
        let platform = platform.unwrap_or_else(|| platform_snapshot(host.as_ref(), cx, env));
        let ninja = match ninja_snapshot(host.as_ref(), cx, memo, probe_cwd, env) {
            NinjaEvidence::NotRequired => None,
            NinjaEvidence::Certified(verified) => Some(*verified),
            NinjaEvidence::Uncertified => return None,
        };
        Some(Self {
            host,
            program,
            memo: Arc::clone(memo),
            toolchain,
            archive,
            searches: Arc::clone(&session.searches),
            cxx,
            external_source,
            platform,
            live_platform: Arc::default(),
            ninja,
            stats: Arc::clone(&session.stats),
            stale_traces: Arc::default(),
        })
    }

    /// Rebind the already-observed foreground Ninja evidence to `scratch` for a
    /// speculative worker without spawning Ninja before or during speculation.
    ///
    /// A speculative result stays in memory until the main thread actually reaches the
    /// probe, verifies Ninja live in the real child scratch directory, and matches both
    /// binary digest and version against the speculative recipe key.
    pub(super) fn rebind_ninja_for_speculation(&self, scratch: &Path) -> Self {
        let mut updated = self.clone();
        if let Some(ninja) = &mut updated.ninja {
            ninja.cwd = scratch.to_path_buf();
        }
        updated
    }

    pub(super) fn verified_ninja(&self) -> Option<&VerifiedNinja> {
        self.ninja.as_ref()
    }

    pub(super) fn cxx(&self) -> bool {
        self.cxx
    }

    pub(super) fn has_external_source(&self) -> bool {
        self.external_source.is_some()
    }

    /// Return whether every process executed under this compiler evidence confines its writes
    /// to private scratch space (rejecting wrappers that append external telemetry logs).
    pub(super) fn confines_speculative_writes(&self) -> bool {
        self.toolchain.telemetry.is_empty()
    }

    /// Build compiler evidence for a speculative candidate strictly from already-cached,
    /// write-confined toolchain evidence without running compiler discovery or mutating
    /// foreground variable access state, session tool/search memos, platform queries, or
    /// Ninja verification state.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_speculative(
        host: Arc<dyn Host>,
        cx: &Cx<'_>,
        session: &SessionEvidence,
        name: &[u8],
        memo: &Arc<TraceMemo>,
        reference: &Self,
        external_source: Option<(PathBuf, Digest)>,
        env: &CachedEnv,
    ) -> Option<Self> {
        let cxx = flags::source_language(name)?;
        let language: &[u8] = if cxx { b"CXX" } else { b"C" };
        let peek_var = |var: &[u8]| cx.peek_var(var).map_or(&[][..], |value| value.as_slice());
        let compiler_var = |suffix: &[u8]| {
            let var = [b"CMAKE_", language, suffix].concat();
            cx.peek_var(&var).cloned().unwrap_or_default()
        };
        if !compiler_var(b"_COMPILER_LAUNCHER").is_empty() {
            return None;
        }
        let id = compiler_var(b"_COMPILER_ID");
        let family = Family::from_id(&id)?;
        if family == Family::Msvc && !msvc_dependency_version(&compiler_var(b"_COMPILER_VERSION")) {
            return None;
        }
        let program = path::to_native(&compiler_var(b"_COMPILER"));
        let sdk = path::to_native(peek_var(b"_CMAKE_OSX_SYSROOT_PATH"));
        let sdk = if sdk.is_absolute() {
            sdk
        } else {
            path::to_native(peek_var(b"CMAKE_OSX_SYSROOT"))
        };
        let key = (program.clone(), sdk.clone(), id, cxx, env.tool_fingerprint);
        // Require already-verified cached toolchain evidence; defer discovery to foreground.
        let toolchain = {
            let tools = session.tools.lock().ok()?;
            tools.get(&key).and_then(|toolchain| {
                (memo.verify(host.as_ref(), &toolchain.tools) == VerifyOutcome::Hit)
                    .then(|| Arc::clone(toolchain))
            })
        }?;
        if !toolchain.telemetry.is_empty() {
            return None;
        }
        let mut archive = BTreeMap::new();
        if peek_var(b"CMAKE_TRY_COMPILE_TARGET_TYPE") == b"STATIC_LIBRARY" {
            for variable in [b"CMAKE_AR".as_slice(), b"CMAKE_RANLIB"] {
                let file = path::to_native(peek_var(variable));
                if file.as_os_str().is_empty() {
                    continue;
                }
                if !file.is_absolute() {
                    return None;
                }
                archive.insert(
                    file.clone(),
                    InputStamp::FileHash {
                        digest: memo.file_digest(host.as_ref(), &file).ok()?,
                        path: file,
                    },
                );
            }
        }
        Some(Self {
            host,
            program,
            memo: Arc::clone(memo),
            toolchain,
            archive,
            searches: Arc::default(),
            cxx,
            external_source,
            platform: reference.platform.clone(),
            live_platform: Arc::default(),
            ninja: reference.ninja.clone(),
            stats: Arc::clone(&session.stats),
            stale_traces: Arc::default(),
        })
    }

    pub(super) fn identity(&self) -> BTreeMap<BString, Digest> {
        let mut identity: BTreeMap<_, _> = self
            .toolchain
            .tools
            .iter()
            .chain(self.archive.values())
            .filter_map(|stamp| match stamp {
                InputStamp::FileHash { path: file, digest } => {
                    Some((path::from_native(file), *digest))
                }
                InputStamp::Missing { path: file } => {
                    Some((path::from_native(file), Digest::hash(b"missing file")))
                }
                _ => None,
            })
            .chain(self.toolchain.identities.iter().cloned())
            .collect();
        identity.insert("platform-queries".into(), self.platform.identity());
        if let Some(ninja) = &self.ninja {
            identity.insert(path::from_native(&ninja.program), ninja.digest);
            identity.insert("ninja-version".into(), Digest::hash(&ninja.version));
        }
        if let Some((file, digest)) = &self.external_source {
            identity.insert(path::from_native(file), *digest);
        }
        identity
    }

    fn classify(&self, request: &RunRequest) -> Option<Flags> {
        let [cmd] = request.pipeline.as_slice() else {
            return None;
        };
        if path::to_native(&cmd.program) != self.program || !admit_environment(&request.env) {
            return None;
        }
        if !self.check_telemetry(request) {
            return None;
        }
        let options;
        let args = if self.toolchain.family == Family::Msvc {
            options = msvc_environment_args(request, &cmd.args)?;
            &options
        } else {
            &cmd.args
        };
        let flags = flags::classify(
            args,
            &request.cwd,
            self.toolchain.family,
            self.external_source
                .as_ref()
                .map(|(file, _)| file.as_path()),
        )?;
        if flags.source.is_none() && !self.toolchain.link_trace {
            return None;
        }
        if let Some(sdk) = &self.toolchain.sdk {
            for pair in flags.search.windows(2) {
                if let [key, value] = pair
                    && matches!(key.as_slice(), b"-isysroot" | b"--sysroot")
                    && self.host.canonicalize(&path::to_native(value)).as_ref() != Ok(sdk)
                {
                    return None;
                }
            }
        }
        Some(flags)
    }

    fn check_telemetry(&self, request: &RunRequest) -> bool {
        self.toolchain.telemetry.iter().all(|value| {
            let expanded = value
                .strip_prefix(b"\"$")
                .and_then(|word| word.strip_suffix(b"\""));
            let value = match expanded {
                Some(name) => {
                    let name = name
                        .strip_prefix(b"{")
                        .and_then(|word| word.strip_suffix(b"}"))
                        .unwrap_or(name);
                    let Some((_, value)) =
                        request.env.iter().find(|(key, _)| key.as_slice() == name)
                    else {
                        return false;
                    };
                    value
                }
                None => value,
            };
            let output = path::to_native(value);
            let Some(parent) = output
                .parent()
                .and_then(|directory| self.host.canonicalize(directory).ok())
            else {
                return false;
            };
            let Some(cwd) = self.host.canonicalize(&request.cwd).ok() else {
                return false;
            };
            output.is_absolute()
                && !parent.starts_with(cwd)
                && (self
                    .host
                    .metadata(&output, Follow::No)
                    .is_ok_and(|stat| stat.kind == FileKind::File && stat.nlink == 1)
                    || self
                        .host
                        .metadata(&output, Follow::No)
                        .is_err_and(|error| error.kind == ErrorKind::NotFound))
        })
    }

    fn archive_inputs(&self, request: &RunRequest) -> Option<Vec<PathBuf>> {
        let [cmd] = request.pipeline.as_slice() else {
            return None;
        };
        let program = path::to_native(&cmd.program);
        self.archive.get(&program)?;
        let name = program.file_stem()?.to_str()?;
        if name.eq_ignore_ascii_case("lib") && self.toolchain.family == Family::Msvc {
            if request.env.iter().any(|(name, value)| {
                !value.is_empty()
                    && [b"LINK".as_slice(), b"_LINK_"]
                        .iter()
                        .any(|key| name.eq_ignore_ascii_case(key))
            }) {
                return None;
            }
            let mut output = false;
            let mut inputs = Vec::new();
            for arg in &cmd.args {
                if let Some(file) = arg
                    .strip_prefix(b"/OUT:")
                    .or_else(|| arg.strip_prefix(b"/out:"))
                {
                    output = private_path(&request.cwd, &path::to_native(file));
                } else if arg == "/nologo" {
                    continue;
                } else if arg.ends_with(b".obj")
                    && private_path(&request.cwd, &path::to_native(arg))
                {
                    inputs.push(request.cwd.join(path::to_native(arg)));
                } else {
                    return None;
                }
            }
            return (output && !inputs.is_empty()).then_some(inputs);
        }
        let inputs = if matches!(name, "ar" | "llvm-ar" | "gcc-ar") {
            let [operation, output, inputs @ ..] = cmd.args.as_slice() else {
                return None;
            };
            if !matches!(
                operation.as_slice(),
                b"qc" | b"q" | b"rc" | b"rcs" | b"-qc" | b"qcD"
            ) || !private_path(&request.cwd, &path::to_native(output))
                || inputs.is_empty()
            {
                return None;
            }
            inputs
        } else if name == "libtool" && self.toolchain.family == Family::AppleClang {
            let [mode, option, output, inputs @ ..] = cmd.args.as_slice() else {
                return None;
            };
            if mode != "-static"
                || option != "-o"
                || inputs.is_empty()
                || !private_path(&request.cwd, &path::to_native(output))
            {
                return None;
            }
            inputs
        } else if matches!(name, "ranlib" | "llvm-ranlib" | "gcc-ranlib") && cmd.args.len() == 1 {
            &cmd.args
        } else {
            return None;
        };
        inputs
            .iter()
            .map(|input| {
                let file = path::to_native(input);
                (private_path(&request.cwd, &file)
                    && (input.ends_with(b".o") || input.ends_with(b".a")))
                .then(|| request.cwd.join(file))
            })
            .collect()
    }
}

fn msvc_dependency_version(version: &[u8]) -> bool {
    let number = |part| std::str::from_utf8(part).ok()?.parse::<u64>().ok();
    let mut parts = version.split(|&byte| byte == b'.').filter_map(number);
    matches!(
        (parts.next(), parts.next()),
        (Some(19), Some(27..)) | (Some(20..), Some(_))
    )
}

fn msvc_environment_args(request: &RunRequest, args: &[BString]) -> Option<Vec<BString>> {
    let parse = |key: &[u8]| {
        let Some((_, value)) = request
            .env
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
        else {
            return Some(Vec::new());
        };
        if value
            .iter()
            .any(|byte| matches!(byte, b'"' | b'#' | 0 | b'\r' | b'\n'))
        {
            return None;
        }
        Some(
            value
                .split(u8::is_ascii_whitespace)
                .filter(|word| !word.is_empty())
                .map(BString::from)
                .collect(),
        )
    };
    let mut options = parse(b"CL")?;
    options.extend_from_slice(args);
    options.extend(parse(b"_CL_")?);
    Some(options)
}

impl ProcessVerifier for CompilerEvidence {
    fn recorded_platform_query(&self, request: &RunRequest) -> Option<RunOutput> {
        self.platform_query_observation(request, false)
            .map(|(output, _)| output)
    }

    fn platform_query_observation(
        &self,
        request: &RunRequest,
        allow_live: bool,
    ) -> Option<(RunOutput, Vec<InputStamp>)> {
        if let Some(hit) = self.platform.get_with_stamps(self.host.as_ref(), request) {
            return Some(hit);
        }
        if let Some(ninja) = &self.ninja
            && admit_environment(&request.env)
            && ninja.matches(request)
        {
            return Some((
                ninja.output.clone(),
                vec![InputStamp::FileHash {
                    path: ninja.program.clone(),
                    digest: ninja.digest,
                }],
            ));
        }
        if !allow_live {
            return None;
        }
        let mut live = self
            .live_platform
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = live.get_with_stamps(self.host.as_ref(), request) {
            return Some(hit);
        }
        crate::configure::platform_queries::run_verified_live(
            self.host.as_ref(),
            Some(self.memo.as_ref()),
            &mut live,
            &self.platform,
            request,
        )
    }

    fn instrument(&self, request: &mut RunRequest) {
        let Some(flags) = self.classify(request) else {
            return;
        };
        if flags.source.is_some() {
            self.remove_stale_trace(request, &flags);
        }
        let Some(command) = request.pipeline.first_mut() else {
            return;
        };
        if flags.source.is_some() {
            // A verbose driver prints its commands, so it gets no private
            // option. Without a build depfile, the probe is not published.
            if flags.depfile.is_none() && !flags.verbose {
                if self.toolchain.family == Family::Msvc {
                    command
                        .args
                        .extend(["/sourceDependencies".into(), MSVC_TRACE.into()]);
                } else {
                    command
                        .args
                        .extend(["-MD".into(), "-MF".into(), COMPILE_TRACE.into()]);
                }
            }
        } else if flags.verbose {
            // The driver prints a verbose link command. A second link in
            // `dependencies` collects the evidence.
        } else if self.toolchain.family == Family::AppleClang {
            command.args.extend([
                "-Xlinker".into(),
                "-dependency_info".into(),
                "-Xlinker".into(),
                LINK_TRACE.into(),
            ]);
        } else {
            command.args.push(GNU_LINK_TRACE.into());
        }
    }

    fn preflight(&self, request: &RunRequest) -> Option<Trace> {
        let mut tools = self.toolchain.tools.clone();
        if let Some(ninja) = &self.ninja {
            tools.push(InputStamp::FileHash {
                path: ninja.program.clone(),
                digest: ninja.digest,
            });
        }
        if let Some((path, digest)) = &self.external_source {
            tools.push(InputStamp::FileHash {
                path: path.clone(),
                digest: *digest,
            });
        }
        if self.archive_inputs(request).is_some() {
            tools.extend(self.archive.values().cloned());
            return Some(tools);
        }
        let original = strip_instrumentation(request);
        let flags = self.classify(&original)?;
        for directory in self.search_directories(&original, &flags)? {
            if flags.source.is_none()
                && flags.frameworks
                && self.toolchain.family == Family::AppleClang
                && directory == Path::new(search::FRAMEWORK_ROOT)
                && let Some(stamps) = self.framework_root_coverage(&directory, &original)?
            {
                tools.extend(stamps);
                continue;
            }
            if let Some(stamp) = self.coverage(&directory, &request.cwd, flags.source.is_some())? {
                tools.push(stamp);
            }
        }
        Some(tools)
    }

    fn confines_writes(&self, request: &RunRequest) -> bool {
        // A compiler wrapper can write telemetry to an external path.
        self.toolchain.telemetry.is_empty()
            && (request
                .pipeline
                .first()
                .is_some_and(|command| path::to_native(&command.program) == self.program)
                || self.archive_inputs(request).is_some())
    }

    fn is_probe_compile(&self, request: &RunRequest) -> bool {
        self.classify(&strip_instrumentation(request))
            .is_some_and(|flags| flags.source.is_some())
    }

    fn prepare_parallel_evidence<'a>(
        &'a self,
        request: &RunRequest,
    ) -> Option<Box<dyn FnOnce() -> Option<DependencyClosure> + Send + 'a>> {
        if self.toolchain.family != Family::AppleClang || self.archive_inputs(request).is_some() {
            return None;
        }
        let original = strip_instrumentation(request);
        let flags = self.classify(&original)?;
        if flags.source.is_some() || !flags.verbose {
            return None;
        }
        self.prepare_verbose_apple_link(&original, &flags)
    }

    fn finalize_parallel_evidence(
        &self,
        _request: &RunRequest,
        output: &RunOutput,
        preflight: &[InputStamp],
        mut evidence: DependencyClosure,
    ) -> Option<DependencyClosure> {
        if output.results.as_slice() != [ProcessResult::Exited(0)] {
            return None;
        }
        // Re-verify preflight search-directory and tool stamps after BOTH concurrent links
        // finish so a search directory disappearing mid-link cannot certify a fallback library.
        if self.memo.verify(self.host.as_ref(), preflight) != VerifyOutcome::Hit {
            return None;
        }
        evidence
            .searches
            .retain(|search| !self.in_sealed_root(&search.root));
        for search in &evidence.searches {
            if !search.found {
                let existed_before = preflight.iter().any(|stamp| match stamp {
                    InputStamp::DirEntries { path, .. }
                    | InputStamp::TreeListing { path, .. }
                    | InputStamp::FileHash { path, .. }
                    | InputStamp::FileStat { path, .. }
                    | InputStamp::NegativeLookup { root: path, .. } => path == &search.root,
                    InputStamp::Missing { .. } | InputStamp::EnvVar { .. } => false,
                });
                if existed_before
                    && self
                        .host
                        .metadata_fresh(&search.root, Follow::Yes)
                        .is_err_and(|error| error.kind == ErrorKind::NotFound)
                {
                    return None;
                }
            }
        }
        Some(evidence)
    }

    fn dependencies(
        &self,
        request: &RunRequest,
        output: &RunOutput,
        preflight: &[InputStamp],
    ) -> Option<DependencyClosure> {
        self.verified_dependencies(request, output, preflight, None)
    }

    fn dependencies_since(
        &self,
        request: &RunRequest,
        output: &RunOutput,
        preflight: &[InputStamp],
        spawn: FileTime,
    ) -> Option<DependencyClosure> {
        self.verified_dependencies(request, output, preflight, Some(spawn))
    }
}

impl CompilerEvidence {
    fn verified_dependencies(
        &self,
        request: &RunRequest,
        output: &RunOutput,
        preflight: &[InputStamp],
        spawn: Option<FileTime>,
    ) -> Option<DependencyClosure> {
        let mut closure = self.closure(request, output, spawn)?;
        if self.archive_inputs(request).is_some() {
            return Some(closure);
        }
        let original = strip_instrumentation(request);
        let flags = self.classify(&original)?;
        if let Some(source) = &flags.source {
            let source = request.cwd.join(path::to_native(source));
            if !closure.files.iter().all(|file| {
                file == &source || self.header_is_covered(file, &request.cwd, preflight)
            }) {
                return None;
            }
        } else {
            closure
                .searches
                .retain(|search| !self.in_sealed_root(&search.root));
        }
        Some(closure)
    }
}

impl CompilerEvidence {
    fn closure(
        &self,
        request: &RunRequest,
        output: &RunOutput,
        spawn: Option<FileTime>,
    ) -> Option<DependencyClosure> {
        let success = output.results.as_slice() == [ProcessResult::Exited(0)];
        if let Some(inputs) = self.archive_inputs(request) {
            return success.then_some(DependencyClosure {
                files: inputs.into_iter().collect(),
                searches: Vec::new(),
            });
        }
        let original = strip_instrumentation(request);
        let flags = self.classify(&original)?;
        if let Some(source) = &flags.source {
            if !success {
                return self.failed_compile(request, &flags, source, output, spawn);
            }
            let trace = flags.depfile.unwrap_or_else(|| {
                request.cwd.join(if self.toolchain.family == Family::Msvc {
                    MSVC_TRACE
                } else {
                    COMPILE_TRACE
                })
            });
            let bytes = self
                .host
                .read(&trace, ReadRange::All { limit: 1 << 20 })
                .ok()?;
            let files = if self.toolchain.family == Family::Msvc {
                depfile::msvc_dependencies(&bytes, &request.cwd)?
            } else {
                depfile::make_dependencies(&bytes, &request.cwd)?
            };
            if !files
                .iter()
                .all(|file| self.admit_dependency_source(file, &request.cwd))
            {
                return None;
            }
            return Some(DependencyClosure {
                files,
                searches: Vec::new(),
            });
        }
        if flags.verbose {
            return (success && self.toolchain.family == Family::AppleClang)
                .then(|| self.verbose_apple_link(&original, &flags))
                .flatten();
        }
        let bytes = match self.host.read(
            &request.cwd.join(LINK_TRACE),
            ReadRange::All { limit: 1 << 20 },
        ) {
            Ok(bytes) => bytes,
            Err(error)
                if !success
                    && error.kind == ErrorKind::NotFound
                    && self.toolchain.family == Family::AppleClang =>
            {
                return self.failed_apple_link(&original, &flags, output);
            }
            Err(_) => return None,
        };
        let mut closure = if self.toolchain.family == Family::AppleClang {
            link_dependencies(&bytes, &request.cwd)?
        } else {
            DependencyClosure {
                files: depfile::make_dependencies(&bytes, &request.cwd)?,
                searches: Vec::new(),
            }
        };
        closure.files.extend(flags.inputs);
        Some(closure)
    }
}

impl CompilerEvidence {
    /// Return the dependency closure of a failed compile.
    ///
    /// Use the evidence of the compile itself when it is complete. Otherwise run
    /// a second `-E -M -MG` pass.
    fn failed_compile(
        &self,
        request: &RunRequest,
        flags: &Flags,
        source: &[u8],
        output: &RunOutput,
        spawn: Option<FileTime>,
    ) -> Option<DependencyClosure> {
        if matches!(self.toolchain.family, Family::Clang | Family::AppleClang)
            && driver_only_failure(output)
        {
            // The driver rejected the command before the compiler read a file.
            // The source keeps the closure from holding only tools. The key
            // binds the private source.
            EvidenceStats::count(&self.stats.driver_only_failure);
            return Some(DependencyClosure {
                files: BTreeSet::from([request.cwd.join(path::to_native(source))]),
                searches: Vec::new(),
            });
        }
        if let Some(closure) = spawn
            .and_then(|spawn| self.failed_compile_depfile(request, flags, source, output, spawn))
        {
            EvidenceStats::count(&self.stats.failed_compile_depfile);
            return Some(closure);
        }
        EvidenceStats::count(&self.stats.failed_compile_preprocess);
        let original = strip_instrumentation(request);
        self.timed(|| self.failure_dependencies(&original, source))
    }

    /// Read the depfile that the failed compile wrote.
    ///
    /// The preprocessor reads its files in a fixed order. If no file that it read
    /// changes, it stops at the same point with the same diagnostics. Thus the
    /// files that a fresh, complete depfile lists are a closure of the failure.
    /// Clang removes the depfile when a header is missing, and GCC writes none
    /// after an error. Those cases use the second pass.
    ///
    /// These cases also use the second pass:
    ///
    /// - The output reports a missing input. The depfile can omit the
    ///   search that failed.
    /// - The command has more than one `-arch`. The driver runs one compile
    ///   for each architecture, and a failed compile can leave the depfile of
    ///   another architecture.
    /// - The depfile ends in a line continuation, so it can be truncated.
    /// - `instrument` could not remove an old depfile before the compile.
    fn failed_compile_depfile(
        &self,
        request: &RunRequest,
        flags: &Flags,
        source: &[u8],
        output: &RunOutput,
        spawn: FileTime,
    ) -> Option<DependencyClosure> {
        if self.toolchain.family == Family::Msvc
            || depfile::missing_input_diagnostic(output)
            || flags.search.iter().filter(|arg| *arg == "-arch").count() > 1
        {
            return None;
        }
        let trace = compile_trace(request, flags)?;
        if self.stale_traces().remove(&trace) {
            return None;
        }
        let metadata = self.host.metadata_fresh(&trace, Follow::No).ok()?;
        let cutoff = time_nanos(spawn)
            .saturating_sub(i128::try_from(self.timestamp_granularity().as_nanos()).ok()?);
        if metadata.kind != FileKind::File || time_nanos(metadata.mtime) < cutoff {
            return None;
        }
        let bytes = self
            .host
            .read(&trace, ReadRange::All { limit: 1 << 20 })
            .ok()?;
        if !bytes.ends_with(b"\n") || bytes.ends_with(b"\\\n") || bytes.ends_with(b"\\\r\n") {
            return None;
        }
        let files = depfile::make_dependencies(&bytes, &request.cwd)?;
        let source = request.cwd.join(path::to_native(source));
        if !files.contains(&source)
            || !files
                .iter()
                .all(|file| self.admit_dependency_source(file, &request.cwd))
        {
            return None;
        }
        Some(DependencyClosure {
            files,
            searches: Vec::new(),
        })
    }

    /// Run `query` and add its wall time to the evidence counters.
    fn timed<T>(&self, query: impl FnOnce() -> T) -> T {
        let start = self.host.monotonic();
        let value = query();
        let elapsed = self.host.monotonic().saturating_sub(start);
        self.stats.secondary_ns.fetch_add(
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        value
    }

    fn failure_dependencies(
        &self,
        request: &RunRequest,
        source: &[u8],
    ) -> Option<DependencyClosure> {
        if self.toolchain.family == Family::Msvc {
            return None;
        }
        let command = request.pipeline.first()?;
        let mut args = Vec::new();
        let mut arguments = command.args.iter();
        while let Some(arg) = arguments.next() {
            match arg.as_slice() {
                b"-MF" | b"-MQ" | b"-MT" | b"-o" => {
                    arguments.next()?;
                }
                b"-MD" | b"-MMD" | b"-c" => {}
                _ if arg.as_slice() == source => {}
                _ => args.push(arg.clone()),
            }
        }
        args.extend([
            "-E".into(),
            "-M".into(),
            "-MG".into(),
            "-MF".into(),
            FAILURE_TRACE.into(),
            "-o".into(),
            if cfg!(windows) {
                "NUL".into()
            } else {
                "/dev/null".into()
            },
            source.into(),
        ]);
        let trace = request.cwd.join(FAILURE_TRACE);
        let source_path = request.cwd.join(path::to_native(source));
        let mut files = BTreeSet::new();
        let mut searches = Vec::new();
        for prefix in &self.toolchain.prefixes {
            let options: Vec<_> = prefix.iter().chain(&args).cloned().collect();
            if self.host.metadata(&trace, Follow::No).is_ok() {
                self.host.remove_file(&trace).ok()?;
            }
            let (code, output) = query_in_exited(
                self.host.as_ref(),
                &self.toolchain.driver,
                &options,
                &request.cwd,
                request.env.clone(),
            )?;
            if code != 0 && !is_explicit_hash_error_only(&output.stderr) {
                return None;
            }
            let bytes = self
                .host
                .read(&trace, ReadRange::All { limit: 1 << 20 })
                .ok()?;
            // A non-zero `-E -M -MG` exit must produce a complete, newline-terminated
            // depfile covering the probe source so truncated writes are never trusted.
            if code != 0 && !bytes.ends_with(b"\n") {
                return None;
            }
            let deps = depfile::make_dependencies(&bytes, &request.cwd)?;
            if code != 0 && !deps.contains(&source_path) {
                return None;
            }
            for file in deps {
                match self.host.metadata(&file, Follow::Yes) {
                    Ok(stat) if stat.kind == FileKind::File => {
                        if !self.admit_dependency_source(&file, &request.cwd) {
                            return None;
                        }
                        files.insert(file);
                    }
                    Err(error) if error.kind == ErrorKind::NotFound => {
                        let relative = file.strip_prefix(&request.cwd).ok();
                        let (root, relative) = if let Some(relative) = relative {
                            (request.cwd.clone(), relative.to_owned())
                        } else {
                            (file.parent()?.to_owned(), PathBuf::from(file.file_name()?))
                        };
                        if !relative
                            .components()
                            .all(|component| matches!(component, Component::Normal(_)))
                        {
                            return None;
                        }
                        searches.push(SearchObservation {
                            root,
                            relative,
                            found: false,
                        });
                    }
                    _ => return None,
                }
            }
        }
        Some(DependencyClosure { files, searches })
    }

    fn admit_dependency_source(&self, file: &Path, scratch: &Path) -> bool {
        if private_path(scratch, file)
            || file
                .file_name()
                .is_some_and(|name| name == "SDKSettings.json")
        {
            return true;
        }
        // Installed toolchain headers use the same trust boundary as the compiler.
        if self.in_sealed_root(file) {
            return true;
        }
        self.host
            .read(file, ReadRange::All { limit: 1 << 20 })
            .is_ok_and(|bytes| source_hazards(&bytes))
    }

    fn in_sealed_root(&self, file: &Path) -> bool {
        let sealed = |file: &Path| {
            self.toolchain
                .sealed
                .iter()
                .any(|root| file.starts_with(root))
        };
        // The fast path skips the canonical lookup only for plain names below
        // a sealed root. A `..` component, as in `.../MacOSX.sdk/../../evil.h`,
        // can leave the root, so that path needs the canonical lookup.
        let plain = self.toolchain.sealed.iter().any(|root| {
            file.strip_prefix(root).is_ok_and(|rest| {
                rest.components()
                    .all(|part| matches!(part, Component::Normal(_)))
            })
        });
        if plain {
            return true;
        }
        EvidenceStats::count(&self.stats.sealed_canonicalize);
        self.canonicalize_counted(file)
            .is_ok_and(|canonical| sealed(&canonical))
    }

    /// Canonicalize a path for a closure check and count the lookup.
    fn canonicalize_counted(&self, file: &Path) -> wefti_host::HostResult<PathBuf> {
        EvidenceStats::count(&self.stats.closure_canonicalize);
        self.host.canonicalize(file)
    }

    /// Remove the depfile of an earlier compile before this compile starts.
    ///
    /// A failed compile can leave no depfile. Then an old depfile at the same
    /// path must not look like evidence of this compile. If the removal fails,
    /// remember the path, so that [`Self::failed_compile_depfile`] ignores it.
    fn remove_stale_trace(&self, request: &RunRequest, flags: &Flags) {
        if self.toolchain.family == Family::Msvc {
            return;
        }
        let Some(trace) = compile_trace(request, flags) else {
            return;
        };
        match self.host.remove_file(&trace) {
            Err(error) if error.kind != ErrorKind::NotFound => {
                self.stale_traces().insert(trace);
            }
            _ => {
                self.stale_traces().remove(&trace);
            }
        }
    }

    fn stale_traces(&self) -> std::sync::MutexGuard<'_, BTreeSet<PathBuf>> {
        self.stale_traces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Return the depfile path of a compile that is not MSVC.
///
/// `instrument` adds the private depfile only to a compile without a build
/// depfile that is not verbose.
fn compile_trace(request: &RunRequest, flags: &Flags) -> Option<PathBuf> {
    match &flags.depfile {
        Some(depfile) => Some(depfile.clone()),
        None if !flags.verbose => Some(request.cwd.join(COMPILE_TRACE)),
        None => None,
    }
}

fn time_nanos(time: FileTime) -> i128 {
    i128::from(time.secs) * 1_000_000_000 + i128::from(time.nanos)
}

fn strip_instrumentation(request: &RunRequest) -> std::borrow::Cow<'_, RunRequest> {
    let Some(command) = request.pipeline.first() else {
        return std::borrow::Cow::Borrowed(request);
    };
    let strip = match command.args.as_slice() {
        [.., a, b, c, d]
            if a == "-Xlinker" && b == "-dependency_info" && c == "-Xlinker" && d == LINK_TRACE =>
        {
            4
        }
        [.., a, b, c] if a == "-MD" && b == "-MF" && c == COMPILE_TRACE => 3,
        [.., a, b] if a == "/sourceDependencies" && b == MSVC_TRACE => 2,
        [.., a] if a == GNU_LINK_TRACE => 1,
        _ => return std::borrow::Cow::Borrowed(request),
    };
    let mut request = request.clone();
    if let Some(command) = request.pipeline.first_mut() {
        command
            .args
            .truncate(command.args.len().saturating_sub(strip));
    }
    std::borrow::Cow::Owned(request)
}

/// Return whether preprocessor `stderr` proves every error diagnostic came strictly
/// from an explicit `#error` directive (with no `fatal error:`, syntax error, missing
/// header error, or unrecognized option).
fn is_explicit_hash_error_only(stderr: &[u8]) -> bool {
    let mut saw_hash_error = false;
    let mut awaiting_source_snippet = false;
    for line in stderr.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line
            .windows(b"fatal error:".len())
            .any(|window| window == b"fatal error:")
        {
            return false;
        }
        if let Some(after_error) = error_diagnostic_tail(line) {
            if awaiting_source_snippet {
                return false;
            }
            if is_hash_error_directive(after_error) {
                saw_hash_error = true;
            } else {
                awaiting_source_snippet = true;
            }
        } else if awaiting_source_snippet && let Some(code) = caret_source_line(line) {
            if is_hash_error_directive(code) {
                saw_hash_error = true;
                awaiting_source_snippet = false;
            } else {
                return false;
            }
        }
    }
    saw_hash_error && !awaiting_source_snippet
}

fn error_diagnostic_tail(line: &[u8]) -> Option<&[u8]> {
    if let Some(tail) = line.strip_prefix(b"error:") {
        return Some(tail);
    }
    const MARKER: &[u8] = b": error:";
    let pos = line
        .windows(MARKER.len())
        .position(|window| window == MARKER)?;
    line.get(pos + MARKER.len()..)
}

fn caret_source_line(line: &[u8]) -> Option<&[u8]> {
    let bar = line.iter().position(|&byte| byte == b'|')?;
    let prefix = line.get(..bar)?.trim_ascii();
    if prefix.is_empty() || !prefix.iter().all(u8::is_ascii_digit) {
        return None;
    }
    line.get(bar + 1..)
}

fn is_hash_error_directive(code: &[u8]) -> bool {
    let Some(after_hash) = code.trim_ascii_start().strip_prefix(b"#") else {
        return false;
    };
    let Some(rest) = after_hash.trim_ascii_start().strip_prefix(b"error") else {
        return false;
    };
    rest.first()
        .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_probe_options_are_admitted_with_their_words() {
        assert!(admit_definition(b"-v -Wl,-v"));
        assert!(admit_definition(b"-DNAME=1"));
        assert!(!admit_definition(b"-DNAME=\"a b\""));
        assert!(!admit_definition(b"-v -Wl,-force_load,/lib.a"));
        assert!(admit_cmake_flag(b"--no-warn-unused-cli"));
        assert!(admit_cmake_flag(b"-DCMAKE_C_STANDARD_LIBRARIES="));
        assert!(admit_cmake_flag(b"-DEXE_LINKER_FLAGS=-v -Wl,-v"));
        assert!(!admit_cmake_flag(b"-DCMAKE_TOOLCHAIN_FILE=/x.cmake"));
        assert!(!admit_cmake_flag(b"--trace"));
        let cwd = Path::new("/work/scratch");
        let link = ["-v", "-Wl,-v", "probe.o", "-o", "probe"].map(BString::from);
        let flags = flags::classify(&link, cwd, Family::AppleClang, None);
        assert!(flags.is_some_and(|flags| flags.verbose && flags.source.is_none()));
    }

    #[test]
    fn search_environment_remains_in_the_probe_key() {
        let first = [(BString::from("INCLUDE"), BString::from("C:/sdk/Include"))];
        let second = [(BString::from("INCLUDE"), BString::from("C:/vc/include"))];
        assert!(admit_environment(&first));
        assert!(admit_environment(&second));
        assert_ne!(
            process_environment_fingerprint(&first),
            process_environment_fingerprint(&second)
        );
    }

    #[test]
    fn admit_link_accepts_safe_qtbase_flags_and_rejects_unsafe_ones() {
        for safe in [
            b"-fPIE".as_slice(),
            b"-fPIC",
            b"-Xlinker",
            b"-pie",
            b"-no_pie",
            b"-no-pie",
            b"-Wl,-pie",
            b"-Wl,-no_pie",
            b"-Wl,-undefined,error",
            b"-Wl,--no-undefined",
            b"-Wl,-dead_strip",
            b"-Wl,--gc-sections",
            b"-Wl,--fatal-warnings,--enable-new-dtags",
            b"-Wl,--fatal-warnings,--gdb-index",
            b"-Wl,--fatal-warnings,-z,relro,-z,now",
            b"-Wl,-z,ignore",
            b"LINKER:--no-undefined",
            b"LINKER:-undefined,error",
            b"-framework",
            b"-lm",
            b"-L/usr/lib",
        ] {
            assert!(
                admit_link(safe),
                "expected safe link flag to be admitted: {}",
                String::from_utf8_lossy(safe)
            );
        }
        for unsafe_flag in [
            b"-Wl,-T,linker.ld".as_slice(),
            b"-Wl,--script=linker.ld",
            b"-Wl,--version-script=/tmp/ver.map",
            b"-Wl,@rsp",
            b"-Wl,-force_load,/tmp/libfoo.a",
            b"-Wl,-o,/tmp/out",
            b"-Wl,--plugin=/tmp/p.so",
            b"-Wl,-dependency_info,/tmp/dep",
            b"-Wl,--build-id=uuid",
            b"-Wl,-rpath,/tmp/lib",
            b"LINKER:-T,script.ld",
            b"LINKER:@rsp",
        ] {
            assert!(
                !admit_link(unsafe_flag),
                "expected unsafe link flag to be rejected: {}",
                String::from_utf8_lossy(unsafe_flag)
            );
        }
    }

    #[test]
    fn admit_link_accepts_one_plain_framework_item() {
        assert!(admit_link(b"-framework Accelerate"));
        assert!(admit_link(b"-framework\tAccelerate"));
        for rejected in [
            b"-framework  A B".as_slice(),
            b"-framework ../x",
            b"-framework ..",
            b"-framework A/B",
            b"-weak_framework A",
            b"-needed_framework A",
            b"-framework A -lm",
            b"-framework\nAccelerate",
            b"-framework\rAccelerate",
            b"-framework\x0cAccelerate",
            b"-framework \nAccelerate",
        ] {
            assert!(
                !admit_link(rejected),
                "expected framework item to be rejected: {}",
                String::from_utf8_lossy(rejected)
            );
        }
    }

    #[test]
    fn driver_failure_grammar_accepts_only_driver_errors_and_warnings() {
        let failed = |stderr: &str| RunOutput {
            results: vec![ProcessResult::Exited(1)],
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        for accepted in [
            "clang: error: unknown argument: '-mavx2-bogus'\n",
            "clang++: error: unknown argument: '-fbogus-zz'\nclang++: error: unknown argument: '-mfoo=1'\n",
            "clang: error: unknown argument '-fno-rttii'; did you mean '-fno-rtti'?\n",
            "clang++: error: unsupported option '-mfpu=' for target 'arm64-apple-darwin27.0.0'\n",
            "clang: warning: argument unused during compilation: '-L/x' [-Wunused-command-line-argument]\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: optimization flag '-ffoo' is not supported [-Wignored-optimization-argument]\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: unknown warning option '-Wfoo'; did you mean '-Wfor'? [-Wunknown-warning-option]\nclang: error: unknown argument: '-x86'\n",
        ] {
            assert!(driver_only_failure(&failed(accepted)), "{accepted}");
        }
        for rejected in [
            "",
            "clang: warning: optimization flag '-ffoo' is not supported\n",
            "clang: warning: no such sysroot directory: '/x'\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: No such file or directory: '/x'\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: cannot find the SDK: '/x'\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: using sysroot for 'MacOSX' but targeting 'iPhone' [-Wincompatible-sysroot]\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: argument unused during compilation: '-L/x' [-Wunused-command-line-argument] extra\nclang: error: unknown argument: '-x86'\n",
            "clang: warning: argument unused during compilation: 'x' \nclang: error: unknown argument: '-x86'\n",
            "clang: error: unknown argument: '-mavx2-bogus'\nprobe.c:1:10: fatal error: 'x.h' file not found\n",
            "clang: error: unsupported argument 'nonsense' to option '-march='\n",
            "clang: error: argument unused during compilation: '-L/x' [-Werror,-Wunused-command-line-argument]\n",
            "clang: error: unknown argument: '-mavx2-bogus' extra\n",
            "clang: error: unknown argument: ''\n",
            "gcc: error: unrecognized command-line option '-mavx2-bogus'\n",
            "error: unknown argument: '-x'\n",
        ] {
            assert!(!driver_only_failure(&failed(rejected)), "{rejected}");
        }
    }

    #[test]
    fn failure_stderr_check_accepts_only_explicit_hash_error_diagnostics() {
        // Clang caret-style `#error` and `#  error`.
        assert!(is_explicit_hash_error_only(
            b"/work/src.cxx:3:2: error: Intel CET not available\n    3 | #  error Intel CET not available\n      |  ^\n1 error generated.\n"
        ));
        assert!(is_explicit_hash_error_only(
            b"/work/src.cxx:3:2: error: \n    3 | #error\n      |  ^\n1 error generated.\n"
        ));
        // GCC style `error: #error ...`.
        assert!(is_explicit_hash_error_only(
            b"/work/src.cxx:3:2: error: #error not glibc\n"
        ));
        // Reject missing-header fatal error, syntax error, unknown option, and truncation.
        assert!(!is_explicit_hash_error_only(
            b"/work/src.cxx:1:10: fatal error: 'missing.h' file not found\n"
        ));
        assert!(!is_explicit_hash_error_only(
            b"/work/src.cxx:2:5: error: invalid preprocessing directive\n    2 | #if (\n      |     ^\n"
        ));
        assert!(!is_explicit_hash_error_only(
            b"clang: error: unsupported option '-fbad'\n"
        ));
        assert!(!is_explicit_hash_error_only(
            b"/work/src.cxx:3:2: error: truncated before caret\n"
        ));
        assert!(!is_explicit_hash_error_only(b""));
    }

    #[cfg(unix)]
    mod failed_compile {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        use wefti_host::{HostResult, PureHost};
        use wefti_store::TreePolicy;

        use super::*;

        type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

        const SDK: &str = "/sdk/SDKs/MacOSX27.0.sdk";
        const DRIVER: &str = "/toolchain/usr/bin/clang";
        const SCRATCH: &str = "/work/scratch";

        /// A host that counts every process and runs `-E -M -MG` passes with `deps`.
        struct Probe {
            host: Arc<PureHost>,
            evidence: CompilerEvidence,
            processes: Arc<AtomicUsize>,
        }

        impl Probe {
            fn new(failure_deps: Option<&'static str>) -> TestResult<Self> {
                let host = Arc::new(PureHost::new(SCRATCH.into(), "/work/bin/wefti".into()));
                host.create_dir_all(Path::new(SCRATCH))?;
                host.seed_file(
                    &Path::new(SDK).join("usr/include/stdio.h"),
                    b"int puts(const char *);\n",
                )?;
                host.seed_file(Path::new(DRIVER), b"driver")?;
                host.seed_file(Path::new("/usr/bin/cc"), b"shim")?;
                host.seed_file(
                    &Path::new(SCRATCH).join("probe.c"),
                    b"#include <stdio.h>\nint main(void) { return missing; }\n",
                )?;
                let processes = Arc::new(AtomicUsize::new(0));
                let count = Arc::clone(&processes);
                host.set_command_handler(move |host, request, _| {
                    count.fetch_add(1, Ordering::Relaxed);
                    let command = request
                        .pipeline
                        .first()
                        .ok_or_else(|| wefti_host::HostError::unsupported("Expected a process."))?;
                    let deps = failure_deps
                        .filter(|_| command.args.iter().any(|arg| arg == "-MG"))
                        .ok_or_else(|| wefti_host::HostError::unsupported("Unexpected process."))?;
                    host.seed_file(&request.cwd.join(FAILURE_TRACE), deps.as_bytes())?;
                    Ok(RunOutput {
                        results: vec![ProcessResult::Exited(0)],
                        ..RunOutput::default()
                    })
                })?;
                let memo = Arc::new(TraceMemo::default());
                let mut toolchain = ToolchainEvidence::empty(
                    Family::AppleClang,
                    Path::new(DRIVER),
                    Arc::clone(&memo),
                );
                toolchain.sdk = Some(PathBuf::from(SDK));
                toolchain.sealed = vec![PathBuf::from(SDK)];
                toolchain.link_trace = true;
                let evidence = CompilerEvidence {
                    host: host.clone(),
                    program: PathBuf::from("/usr/bin/cc"),
                    memo,
                    toolchain: Arc::new(toolchain),
                    archive: BTreeMap::new(),
                    searches: Arc::default(),
                    cxx: false,
                    external_source: None,
                    platform: RecordedQueries::default(),
                    live_platform: Arc::default(),
                    ninja: None,
                    stats: Arc::default(),
                    stale_traces: Arc::default(),
                };
                Ok(Self {
                    host,
                    evidence,
                    processes,
                })
            }

            /// The instrumented compile request of the probe.
            fn request(&self) -> RunRequest {
                self.request_with(&["-isysroot", SDK, "-o", "probe.o", "-c", "probe.c"])
            }

            /// The compile request with `args`, as `instrument` changed it
            /// before the compile started.
            fn request_with(&self, args: &[&str]) -> RunRequest {
                let mut request = Self::plain_request(args);
                if let Some(command) = request.pipeline.first_mut() {
                    command
                        .args
                        .extend(["-MD".into(), "-MF".into(), COMPILE_TRACE.into()]);
                }
                request
            }

            /// A request with `args` that `instrument` did not change.
            fn plain_request(args: &[&str]) -> RunRequest {
                RunRequest {
                    pipeline: vec![wefti_host::CommandSpec {
                        program: "/usr/bin/cc".into(),
                        args: args.iter().map(|arg| BString::from(*arg)).collect(),
                    }],
                    cwd: PathBuf::from(SCRATCH),
                    env: Vec::new(),
                    stdin: wefti_host::Input::Null,
                    stdout: wefti_host::Output::Capture,
                    stderr: wefti_host::Output::Capture,
                    timeout: None,
                    tee: false,
                    default_error_mode: false,
                }
            }

            fn depfile(&self, content: &str) -> HostResult<()> {
                self.host
                    .seed_file(&Path::new(SCRATCH).join(COMPILE_TRACE), content.as_bytes())
            }

            fn closure(&self, stderr: &str, spawn: FileTime) -> Option<DependencyClosure> {
                self.closure_of(&self.request(), stderr, spawn)
            }

            fn closure_of(
                &self,
                request: &RunRequest,
                stderr: &str,
                spawn: FileTime,
            ) -> Option<DependencyClosure> {
                let output = RunOutput {
                    results: vec![ProcessResult::Exited(1)],
                    stdout: Vec::new(),
                    stderr: stderr.as_bytes().to_vec(),
                };
                // The coverage check reads only the listing roots of the preflight.
                let preflight = [InputStamp::TreeListing {
                    path: Path::new(SDK).join("usr/include"),
                    digest: Digest::hash(b"listing"),
                    policy: TreePolicy::Sdk,
                }];
                self.evidence
                    .dependencies_since(request, &output, &preflight, spawn)
            }

            fn depfile_hits(&self) -> u64 {
                self.evidence
                    .stats
                    .failed_compile_depfile
                    .load(Ordering::Relaxed)
            }

            fn processes(&self) -> usize {
                self.processes.load(Ordering::Relaxed)
            }
        }

        fn source() -> PathBuf {
            Path::new(SCRATCH).join("probe.c")
        }

        fn header() -> PathBuf {
            Path::new(SDK).join("usr/include/stdio.h")
        }

        const SEMANTIC: &str = "probe.c:2:28: error: use of undeclared identifier 'missing'\n";

        #[test]
        fn fresh_depfile_of_a_failed_compile_needs_no_second_process() -> TestResult {
            let probe = Probe::new(None)?;
            let spawn = probe.host.now();
            probe.depfile(&format!("probe.o: probe.c {SDK}/usr/include/stdio.h\n"))?;
            let closure = probe.closure(SEMANTIC, spawn).ok_or("expected a closure")?;
            assert_eq!(closure.files, BTreeSet::from([source(), header()]));
            assert!(closure.searches.is_empty());
            assert_eq!(probe.processes(), 0);
            assert_eq!(
                probe
                    .evidence
                    .stats
                    .failed_compile_depfile
                    .load(Ordering::Relaxed),
                1
            );
            assert_eq!(
                probe
                    .evidence
                    .stats
                    .failed_compile_preprocess
                    .load(Ordering::Relaxed),
                0
            );
            Ok(())
        }

        #[test]
        fn stale_or_incomplete_depfile_falls_back_to_the_preprocessor() -> TestResult {
            let probe = Probe::new(Some("probe.o: probe.c\n"))?;
            probe.depfile(&format!("probe.o: probe.c {SDK}/usr/include/stdio.h\n"))?;
            probe.host.sleep(Duration::from_secs(10));
            let closure = probe
                .closure(SEMANTIC, probe.host.now())
                .ok_or("expected a closure")?;
            assert_eq!(closure.files, BTreeSet::from([source()]));
            assert_eq!(probe.processes(), 1);

            // A depfile without its final newline is incomplete.
            let spawn = probe.host.now();
            probe.depfile(&format!("probe.o: probe.c {SDK}/usr/include/stdio.h"))?;
            let closure = probe.closure(SEMANTIC, spawn).ok_or("expected a closure")?;
            assert_eq!(closure.files, BTreeSet::from([source()]));
            assert_eq!(probe.processes(), 2);

            // A depfile that does not list the probe source belongs to another compile.
            let spawn = probe.host.now();
            probe.depfile(&format!("other.o: other.c {SDK}/usr/include/stdio.h\n"))?;
            probe.closure(SEMANTIC, spawn).ok_or("expected a closure")?;
            assert_eq!(probe.processes(), 3);
            assert_eq!(
                probe
                    .evidence
                    .stats
                    .failed_compile_depfile
                    .load(Ordering::Relaxed),
                0
            );
            Ok(())
        }

        #[test]
        fn missing_header_uses_the_second_pass_and_records_the_search() -> TestResult {
            let probe = Probe::new(Some("probe.o: probe.c nosuch_hdr.h\n"))?;
            let spawn = probe.host.now();
            let closure = probe
                .closure(
                    "probe.c:1:10: fatal error: 'nosuch_hdr.h' file not found\n",
                    spawn,
                )
                .ok_or("expected a closure")?;
            assert_eq!(probe.processes(), 1);
            assert_eq!(closure.files, BTreeSet::from([source()]));
            assert!(closure.searches.iter().any(|search| {
                search.root == Path::new(SCRATCH)
                    && search.relative == Path::new("nosuch_hdr.h")
                    && !search.found
            }));
            Ok(())
        }

        #[test]
        fn driver_only_failure_binds_the_source_without_a_second_process() -> TestResult {
            let probe = Probe::new(None)?;
            let spawn = probe.host.now();
            let closure = probe
                .closure("clang: error: unknown argument: '-mavx2-bogus'\n", spawn)
                .ok_or("expected a closure")?;
            assert_eq!(closure.files, BTreeSet::from([source()]));
            assert!(closure.searches.is_empty());
            assert_eq!(probe.processes(), 0);
            // A mixed diagnostic needs the second pass, which this host refuses.
            assert!(
                probe
                    .closure(
                        "clang: error: unknown argument: '-x'\nprobe.c:1:1: error: expected ';'\n",
                        spawn
                    )
                    .is_none()
            );
            assert_eq!(probe.processes(), 1);
            Ok(())
        }

        #[test]
        fn unsafe_depfiles_of_a_failed_compile_use_the_second_pass() -> TestResult {
            let complete = format!("probe.o: probe.c {SDK}/usr/include/stdio.h\n");
            let probe = Probe::new(Some("probe.o: probe.c\n"))?;

            // A missing input can leave the failed search out of the depfile.
            let spawn = probe.host.now();
            probe.depfile(&complete)?;
            probe
                .closure("probe.c:1:10: fatal error: 'x.h' file not found\n", spawn)
                .ok_or("expected a closure")?;
            assert_eq!(probe.processes(), 1);

            // With two architectures, the depfile can belong to the other one.
            let spawn = probe.host.now();
            probe.depfile(&complete)?;
            let request = probe.request_with(&[
                "-isysroot",
                SDK,
                "-arch",
                "arm64",
                "-arch",
                "x86_64",
                "-o",
                "probe.o",
                "-c",
                "probe.c",
            ]);
            probe
                .closure_of(&request, SEMANTIC, spawn)
                .ok_or("expected a closure")?;
            assert_eq!(probe.processes(), 2);

            // A final line continuation can mark a truncated depfile.
            for truncated in [
                format!("probe.o: probe.c {SDK}/usr/include/stdio.h \\\n"),
                format!("probe.o: probe.c {SDK}/usr/include/stdio.h \\\r\n"),
            ] {
                let spawn = probe.host.now();
                probe.depfile(&truncated)?;
                probe.closure(SEMANTIC, spawn).ok_or("expected a closure")?;
            }
            assert_eq!(probe.processes(), 4);
            assert_eq!(probe.depfile_hits(), 0);

            // One architecture and a complete depfile need no second pass.
            let spawn = probe.host.now();
            probe.depfile(&complete)?;
            let request = probe.request_with(&[
                "-isysroot",
                SDK,
                "-arch",
                "arm64",
                "-o",
                "probe.o",
                "-c",
                "probe.c",
            ]);
            probe
                .closure_of(&request, SEMANTIC, spawn)
                .ok_or("expected a closure")?;
            assert_eq!(probe.processes(), 4);
            assert_eq!(probe.depfile_hits(), 1);
            Ok(())
        }

        #[test]
        fn instrument_removes_the_depfile_of_an_earlier_compile() -> TestResult {
            let probe = Probe::new(Some("probe.o: probe.c\n"))?;
            let spawn = probe.host.now();
            // An earlier compile left a complete depfile with a fresh time.
            probe.depfile(&format!("probe.o: probe.c {SDK}/usr/include/stdio.h\n"))?;
            let mut request =
                Probe::plain_request(&["-isysroot", SDK, "-o", "probe.o", "-c", "probe.c"]);
            probe.evidence.instrument(&mut request);
            assert!(
                probe
                    .host
                    .metadata(&Path::new(SCRATCH).join(COMPILE_TRACE), Follow::No)
                    .is_err_and(|error| error.kind == ErrorKind::NotFound)
            );
            // The failed compile wrote no depfile, so the second pass runs.
            let closure = probe
                .closure_of(&request, SEMANTIC, spawn)
                .ok_or("expected a closure")?;
            assert_eq!(closure.files, BTreeSet::from([source()]));
            assert_eq!(probe.processes(), 1);
            assert_eq!(probe.depfile_hits(), 0);
            Ok(())
        }

        #[test]
        fn excluded_subtrees_stay_uncovered_under_a_root_link() -> TestResult {
            let probe = Probe::new(None)?;
            let host = &probe.host;
            // macOS resolves `/tmp` to `/private/tmp`.
            host.create_dir_all(Path::new("/private/tmp/build/probe"))?;
            host.symlink(Path::new("private/tmp"), Path::new("/tmp"))?;
            host.seed_file(Path::new("/private/tmp/build/probe/x.h"), b"")?;
            host.seed_file(Path::new("/private/tmp/build/include/a.h"), b"")?;
            let root = Path::new("/tmp/build");
            let trace = [InputStamp::TreeListing {
                path: root.to_owned(),
                digest: Digest::hash(b"listing"),
                policy: TreePolicy::Excluding(vec![root.join("probe")]),
            }];
            let scratch = Path::new(SCRATCH);
            assert!(probe.evidence.header_is_covered(
                Path::new("/private/tmp/build/include/a.h"),
                scratch,
                &trace
            ));
            for excluded in ["/private/tmp/build/probe/x.h", "/tmp/build/probe/x.h"] {
                assert!(
                    !probe
                        .evidence
                        .header_is_covered(Path::new(excluded), scratch, &trace),
                    "{excluded}"
                );
            }
            Ok(())
        }

        #[test]
        fn shallow_framework_root_admits_a_framework_from_the_sdk() -> TestResult {
            let probe = Probe::new(None)?;
            let host = &probe.host;
            // A third-party bundle with the usual directory link.
            let foo = Path::new(search::FRAMEWORK_ROOT).join("Foo.framework");
            host.seed_file(&foo.join("Versions/A/Foo"), b"")?;
            host.symlink(Path::new("A"), &foo.join("Versions/Current"))?;
            host.symlink(Path::new("Versions/Current/Foo"), &foo.join("Foo"))?;
            host.seed_file(&Path::new(SCRATCH).join("probe.o"), b"object")?;
            let request = Probe::plain_request(&[
                "-isysroot",
                SDK,
                "probe.o",
                "-o",
                "probe",
                "-framework",
                "Accelerate",
            ]);
            let tools = probe
                .evidence
                .preflight(&request)
                .ok_or("expected a preflight")?;
            let root = PathBuf::from(search::FRAMEWORK_ROOT);
            assert!(tools.iter().any(
                |stamp| matches!(stamp, InputStamp::DirEntries { path, .. } if *path == root)
            ));
            assert!(tools.iter().any(|stamp| matches!(
                stamp,
                InputStamp::NegativeLookup { root: path, relative, .. }
                    if *path == root && relative == Path::new("Accelerate.framework")
            )));
            assert_eq!(
                probe.evidence.memo.verify(host.as_ref(), &tools),
                VerifyOutcome::Hit
            );

            // A change inside another bundle does not matter.
            host.seed_file(&foo.join("Versions/A/Headers/foo.h"), b"")?;
            assert_eq!(
                probe.evidence.memo.verify(host.as_ref(), &tools),
                VerifyOutcome::Hit
            );

            // A new `Accelerate.framework` can change the link.
            host.create_dir_all(&root.join("Accelerate.framework"))?;
            assert_ne!(
                probe.evidence.memo.verify(host.as_ref(), &tools),
                VerifyOutcome::Hit
            );
            assert!(probe.evidence.preflight(&request).is_none());
            Ok(())
        }

        #[test]
        fn sdk_link_alias_is_sealed_and_its_target_is_stamped() -> TestResult {
            let host = PureHost::default();
            let sdks = Path::new("/sdk/SDKs");
            let canonical = sdks.join("MacOSX27.0.sdk");
            host.seed_file(&canonical.join("usr/include/stdio.h"), b"")?;
            host.create_dir_all(&sdks.join("MacOSX26.5.sdk"))?;
            let alias = sdks.join("MacOSX.sdk");
            host.symlink(Path::new("MacOSX27.0.sdk"), &alias)?;
            let memo = Arc::new(TraceMemo::default());
            let mut toolchain =
                ToolchainEvidence::empty(Family::AppleClang, Path::new(DRIVER), Arc::clone(&memo));
            assert_eq!(
                toolchain.sdk_alias(&host, &alias, &canonical),
                Some(alias.clone())
            );
            assert_eq!(memo.verify(&host, &toolchain.tools), VerifyOutcome::Hit);

            // The canonical path, a relative path, and a link to another SDK are no aliases.
            let mut other =
                ToolchainEvidence::empty(Family::AppleClang, Path::new(DRIVER), Arc::clone(&memo));
            assert_eq!(other.sdk_alias(&host, &canonical, &canonical), None);
            assert_eq!(
                other.sdk_alias(&host, Path::new("MacOSX.sdk"), &canonical),
                None
            );
            assert_eq!(
                other.sdk_alias(&host, &alias, &sdks.join("MacOSX26.5.sdk")),
                None
            );
            assert!(other.tools.is_empty());

            // A changed link target invalidates the toolchain.
            host.remove_file(&alias)?;
            host.symlink(Path::new("MacOSX26.5.sdk"), &alias)?;
            assert_ne!(memo.verify(&host, &toolchain.tools), VerifyOutcome::Hit);
            Ok(())
        }

        #[test]
        fn files_under_the_sealed_alias_need_no_canonical_lookup() -> TestResult {
            let probe = Probe::new(None)?;
            let mut toolchain = ToolchainEvidence::empty(
                Family::AppleClang,
                Path::new(DRIVER),
                Arc::clone(&probe.evidence.memo),
            );
            toolchain.sealed = vec![PathBuf::from(SDK), PathBuf::from("/sdk/SDKs/MacOSX.sdk")];
            let evidence = CompilerEvidence {
                toolchain: Arc::new(toolchain),
                stats: Arc::default(),
                ..probe.evidence.clone()
            };
            assert!(
                evidence.in_sealed_root(Path::new("/sdk/SDKs/MacOSX.sdk/usr/lib/libSystem.tbd"))
            );
            assert_eq!(
                evidence.stats.sealed_canonicalize.load(Ordering::Relaxed),
                0
            );
            assert_eq!(
                evidence.stats.closure_canonicalize.load(Ordering::Relaxed),
                0
            );
            assert!(!evidence.in_sealed_root(Path::new("/elsewhere/lib.tbd")));
            assert_eq!(
                evidence.stats.sealed_canonicalize.load(Ordering::Relaxed),
                1
            );
            assert_eq!(
                evidence.stats.closure_canonicalize.load(Ordering::Relaxed),
                1
            );
            // A `..` below a sealed root can leave the root. The canonical
            // lookup decides.
            probe.host.seed_file(Path::new("/etc/passwd"), b"root")?;
            for escape in [
                "/sdk/SDKs/MacOSX.sdk/../../../../etc/passwd",
                "/sdk/SDKs/MacOSX27.0.sdk/usr/../../../../etc/passwd",
            ] {
                assert!(!evidence.in_sealed_root(Path::new(escape)), "{escape}");
            }
            assert_eq!(
                evidence.stats.sealed_canonicalize.load(Ordering::Relaxed),
                3
            );
            Ok(())
        }
    }
}

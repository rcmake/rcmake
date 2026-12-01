// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, HostResult, Input, Output, ProcessResult, RunOutput,
    RunRequest, path,
};
use wefti_store::{Digest, InputStamp, Trace, TraceMemo, VerifyOutcome};

use super::wrapper::Wrapper;
use crate::configure::concurrent::{self, Job};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Family {
    AppleClang,
    Clang,
    Gnu,
    Msvc,
}

impl Family {
    pub(super) fn from_id(id: &[u8]) -> Option<Self> {
        match id {
            b"AppleClang" => Some(Self::AppleClang),
            b"Clang" => Some(Self::Clang),
            b"GNU" => Some(Self::Gnu),
            b"MSVC" => Some(Self::Msvc),
            _ => None,
        }
    }
}

pub(super) fn apple_selection(host: &dyn Host, env: &[(BString, BString)]) -> Option<Digest> {
    let program = Path::new("/usr/bin/xcrun");
    let state =
        crate::configure::platform_queries::compute_input_state_digest(host, program, &[], env)?;
    let mut key = wefti_store::KeyHasher::new(wefti_store::Domain::ProbeV1);
    key.field(0, state.as_bytes());
    for path in [
        program,
        Path::new("/var/select/developer_dir"),
        Path::new("/var/db/xcode_select_link"),
        Path::new("/usr/share/xcode-select/xcode_dir_link"),
    ] {
        match host.metadata_fresh(path, Follow::No) {
            Ok(meta) => {
                let stamp = wefti_store::FastStat::from(&meta);
                key.field(1, format!("{stamp:?}:{:?}", meta.ctime).as_bytes());
            }
            Err(error) if error.kind == ErrorKind::NotFound => key.field(1, b"missing"),
            Err(_) => return None,
        }
    }
    Some(key.finish())
}

type AppleQueryKey = (&'static [&'static str], Digest, Digest);
type AppleQueryResult = Arc<OnceLock<Option<PathBuf>>>;

/// The driver, its digest, and the digest of the full environment of one set
/// of Clang driver queries.
type ClangQueryKey = (PathBuf, Digest, Digest);
type ClangQueryResult = Arc<OnceLock<Option<Arc<ClangQueries>>>>;

/// Session memo shared by Apple toolchain discovery and prefetch.
#[derive(Default)]
pub(in crate::configure::try_compile) struct AppleToolQueries(
    Mutex<BTreeMap<AppleQueryKey, AppleQueryResult>>,
    /// The Clang driver queries, which a prefetch can start while compiler
    /// identification runs.
    Mutex<BTreeMap<ClangQueryKey, ClangQueryResult>>,
);

impl AppleToolQueries {
    pub(in crate::configure::try_compile) fn resolve(
        &self,
        host: &dyn Host,
        words: &'static [&'static str],
    ) -> Option<PathBuf> {
        let program = Path::new("/usr/bin/xcrun");
        let args: Vec<BString> = words.iter().copied().map(Into::into).collect();
        let env = host.env_all();
        let state = || apple_selection(host, &env);
        let run = || {
            let output = query_in(host, program, &args, &host.initial_cwd(), env.clone())?;
            let raw = path::to_native(output.stdout.trim_ascii());
            raw.is_absolute()
                .then(|| host.canonicalize_fresh(&raw).ok())
                .flatten()
        };
        let Some(before) = state() else { return run() };
        let environment: Vec<_> = env
            .iter()
            .filter(|(name, _)| !super::super::super::plan::is_locale_variable(name))
            .cloned()
            .collect();
        let key = (
            words,
            before,
            super::super::super::plan::process_environment_fingerprint(&environment),
        );
        let slot = {
            let mut cache = self.0.lock().ok()?;
            if cache.len() >= 32 && !cache.contains_key(&key) {
                cache.clear();
            }
            Arc::clone(cache.entry(key).or_default())
        };
        let result = slot.get_or_init(run).clone();
        if result.is_none() || state() != Some(before) {
            if let Ok(mut cache) = self.0.lock()
                && cache
                    .get(&key)
                    .is_some_and(|entry| Arc::ptr_eq(entry, &slot))
            {
                cache.remove(&key);
            }
            return None;
        }
        result
    }

    /// Run the Clang driver queries of `driver` one time for each driver
    /// digest and environment, and share the result with a running prefetch.
    ///
    /// The queries read only the driver binary and the environment. The key
    /// holds the digest of each, and the digest is read again after the
    /// queries, so a driver that changes during the queries gives no result.
    fn clang_queries(
        &self,
        host: &dyn Host,
        driver: &Path,
        memo: &TraceMemo,
    ) -> Option<Arc<ClangQueries>> {
        let env = host.env_all();
        let digest = memo.file_digest(host, driver).ok()?;
        let key = (driver.to_path_buf(), digest, full_environment_digest(&env));
        let slot = {
            let mut cache = self.1.lock().ok()?;
            if cache.len() >= 16 && !cache.contains_key(&key) {
                cache.clear();
            }
            Arc::clone(cache.entry(key.clone()).or_default())
        };
        let result = slot
            .get_or_init(|| {
                let queries = query_all(host, driver, env)?;
                (memo.file_digest(host, driver).ok() == Some(digest)).then(|| Arc::new(queries))
            })
            .clone();
        if result.is_none()
            && let Ok(mut cache) = self.1.lock()
            && cache
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &slot))
        {
            // A failed query runs again on the next request.
            cache.remove(&key);
        }
        result
    }

    /// Start the Clang driver queries of `driver` for a later
    /// [`ToolchainEvidence::discover`]. A changed driver or environment gives
    /// another key, so an unused result changes nothing.
    pub(in crate::configure::try_compile) fn prefetch_clang(
        &self,
        host: &dyn Host,
        driver: &Path,
        memo: &TraceMemo,
    ) {
        let _ = self.clang_queries(host, driver, memo);
    }
}

/// Hash every environment variable. The Clang driver queries receive the
/// whole environment, so each variable is part of their key.
///
/// POSIX treats a locale variable with an empty value as unset, so such a
/// variable is not part of the key. Compiler identification restores absent
/// locale variables as empty values, and a prefetch before it then has the
/// same key.
fn full_environment_digest(env: &[(BString, BString)]) -> Digest {
    let mut sorted: Vec<&(BString, BString)> = env
        .iter()
        .filter(|(name, value)| {
            !(value.is_empty() && super::super::super::plan::is_locale_variable(name))
        })
        .collect();
    sorted.sort_unstable();
    let mut key = wefti_store::KeyHasher::new(wefti_store::Domain::ProbeV1);
    key.field(0, b"clang driver query environment");
    for (name, value) in sorted {
        key.field(1, name);
        key.field(2, value);
    }
    key.finish()
}

pub(super) struct ToolchainEvidence {
    pub(super) family: Family,
    pub(super) driver: PathBuf,
    pub(super) sdk: Option<PathBuf>,
    pub(super) sealed: Vec<PathBuf>,
    pub(super) tools: Trace,
    pub(super) telemetry: Vec<BString>,
    pub(super) prefixes: Vec<Vec<BString>>,
    pub(super) link_trace: bool,
    pub(super) identities: Vec<(BString, Digest)>,
    memo: Arc<TraceMemo>,
    apple_queries: Option<AppleQueries>,
}

struct AppleQueries {
    driver: PathBuf,
    linker: PathBuf,
    clang: Arc<ClangQueries>,
}

impl ToolchainEvidence {
    pub(super) fn empty(family: Family, program: &Path, memo: Arc<TraceMemo>) -> Self {
        Self {
            family,
            driver: program.to_owned(),
            sdk: None,
            sealed: Vec::new(),
            tools: Vec::new(),
            telemetry: Vec::new(),
            prefixes: vec![Vec::new()],
            link_trace: false,
            identities: Vec::new(),
            memo,
            apple_queries: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn discover(
        host: &dyn Host,
        family: Family,
        program: &Path,
        sdk: &Path,
        cxx: bool,
        memo: Arc<TraceMemo>,
        previous: Option<&Self>,
        apple_tools: &AppleToolQueries,
    ) -> Option<Self> {
        if !program.is_absolute() {
            return None;
        }
        let mut evidence = Self::empty(family, program, memo);
        for depth in 0..=2 {
            let driver = evidence.driver.clone();
            if excluded_launcher(&driver) {
                return None;
            }
            evidence.stamp(host, &driver, false)?;
            let Some(wrapper) = wrapper_step(host, &driver, depth, evidence.prefixes.len()).ok()?
            else {
                break;
            };
            evidence.stamp(host, &wrapper.interpreter, false)?;
            if let Some(interpreter) = wrapper.env_program {
                evidence.stamp(host, &interpreter, false)?;
            }
            evidence.telemetry.extend(wrapper.telemetry);
            evidence.prefixes = wrapper
                .prefixes
                .into_iter()
                .flat_map(|prefix| {
                    evidence
                        .prefixes
                        .iter()
                        .map(move |outer| prefix.iter().chain(outer).cloned().collect())
                })
                .collect();
            evidence.driver = wrapper.target;
        }

        match family {
            Family::AppleClang => evidence.apple(host, sdk, cxx, previous, apple_tools)?,
            Family::Clang => evidence.clang(host, cxx)?,
            Family::Gnu => evidence.gnu(host, cxx)?,
            Family::Msvc => evidence.msvc(host)?,
        }
        Some(evidence)
    }

    fn apple(
        &mut self,
        host: &dyn Host,
        requested_sdk: &Path,
        cxx: bool,
        previous: Option<&Self>,
        apple_tools: &AppleToolQueries,
    ) -> Option<()> {
        if host.system().sysname != "Darwin" {
            return None;
        }
        let driver_query: &[_] = if cxx {
            &["--find", "clang++"]
        } else {
            &["--find", "clang"]
        };
        let jobs: Vec<Job<'_, Option<PathBuf>>> = vec![
            Box::new(|| {
                if requested_sdk.is_absolute() {
                    return host.canonicalize(requested_sdk).ok();
                }
                apple_tools.resolve(host, &["--show-sdk-path"])
            }),
            Box::new(|| apple_tools.resolve(host, driver_query)),
            Box::new(|| apple_tools.resolve(host, &["--find", "ld"])),
        ];
        let [Some(Some(sdk)), Some(Some(driver)), Some(Some(linker))] =
            <[_; 3]>::try_from(concurrent::run_all(jobs)).ok()?
        else {
            return None;
        };
        if !vendor_sdk(&sdk) {
            return None;
        }
        if !vendor_tools(&driver) || driver.parent() != linker.parent() {
            return None;
        }
        if !matches_apple_driver(host, &self.driver, Some(&driver), cxx) {
            return None;
        }
        let settings = sdk.join("SDKSettings.json");
        let files = [
            driver.as_path(),
            linker.as_path(),
            Path::new("/usr/bin/xcrun"),
            settings.as_path(),
        ];
        // Hash the compiler files while the compiler answers its queries.
        let memo = Arc::clone(&self.memo);
        let (digests, queries) = concurrent::join(
            move || files.map(|file| digest(&memo, host, file)),
            || {
                // Both discovery calls query the canonical driver. Check the old
                // inputs before reusing its answers. Stamp the C++ configuration
                // candidates separately below.
                if let Some(previous) = previous
                    && previous.sdk.as_ref() == Some(&sdk)
                    && let Some(queries) = &previous.apple_queries
                    && queries.driver == driver
                    && queries.linker == linker
                    && self.memo.verify(host, &previous.tools) == VerifyOutcome::Hit
                {
                    return Some(Arc::clone(&queries.clang));
                }
                apple_tools.clang_queries(host, &driver, &self.memo)
            },
        );
        for (file, digest) in files.into_iter().zip(digests?) {
            self.record(host, file, false, digest)?;
        }
        self.sealed.push(sdk.clone());
        if let Some(alias) = self.sdk_alias(host, requested_sdk, &sdk) {
            self.sealed.push(alias);
        }
        self.sdk = Some(sdk);
        self.link_trace = true;
        self.sealed
            .push(driver.parent()?.parent()?.parent()?.to_path_buf());
        let clang = queries?;
        self.clang_configuration(host, &driver, cxx, &clang)?;
        self.apple_queries = Some(AppleQueries {
            driver,
            linker,
            clang,
        });
        Some(())
    }

    /// Return the link spelling of the SDK that the project selected, if any.
    ///
    /// The driver and the linker report SDK files with the spelling of
    /// `CMAKE_OSX_SYSROOT`, for example `.../SDKs/MacOSX.sdk`, which is a link
    /// to the canonical `MacOSX27.0.sdk`. With the alias in the sealed roots, a
    /// prefix test replaces a canonical lookup for each reported file.
    ///
    /// Accept only a link in a canonical directory whose target is `sdk`
    /// itself. Stamp the link target, so that a changed link invalidates the
    /// toolchain. Without an accepted alias, the canonical lookup stays.
    pub(super) fn sdk_alias(
        &mut self,
        host: &dyn Host,
        requested: &Path,
        sdk: &Path,
    ) -> Option<PathBuf> {
        if !requested.is_absolute()
            || requested == sdk
            || !host
                .metadata(requested, Follow::No)
                .is_ok_and(|stat| stat.kind == FileKind::Symlink)
        {
            return None;
        }
        let parent = requested.parent()?;
        let canonical_parent = host
            .canonicalize(parent)
            .is_ok_and(|canonical| canonical == parent);
        let target = host
            .read_link(requested)
            .ok()
            .filter(|target| parent.join(target) == sdk);
        let (true, Some(target)) = (canonical_parent, target) else {
            return None;
        };
        // Stamp the target that this check read. A second read could see a
        // link that changed after the check.
        let digest = wefti_store::TreePolicy::root_link_target_digest(&target);
        let stamp = InputStamp::TreeListing {
            path: requested.to_owned(),
            digest,
            policy: wefti_store::TreePolicy::RootLink,
        };
        if !self.tools.contains(&stamp) {
            self.tools.push(stamp);
        }
        Some(requested.to_owned())
    }

    fn clang(&mut self, host: &dyn Host, cxx: bool) -> Option<()> {
        let driver = self.driver.clone();
        let version = query(host, &driver, &["--version".into()])?;
        if !version.stdout.starts_with(b"clang version ") {
            return None;
        }
        let linker = program_query(host, &driver, "ld")?;
        self.stamp(host, &linker, false)?;
        self.link_trace = linker_dependency_file(host, &linker);
        let queries = ClangQueries::run(host, &driver)?;
        self.clang_configuration(host, &driver, cxx, &queries)
    }

    fn clang_configuration(
        &mut self,
        host: &dyn Host,
        driver: &Path,
        cxx: bool,
        queries: &ClangQueries,
    ) -> Option<()> {
        let ClangQueries {
            resource,
            triple,
            verbose,
        } = queries;
        if !resource.is_absolute() {
            return None;
        }
        self.identities.push((
            "resource directory".into(),
            Digest::hash(&path::from_native(resource)),
        ));
        let triple = std::str::from_utf8(triple.stdout.trim_ascii()).ok()?;
        if triple.is_empty()
            || !triple
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return None;
        }
        let mut directories = vec![
            driver.parent()?.to_path_buf(),
            self.driver.parent()?.to_path_buf(),
        ];
        for line in verbose.stderr.split(|&byte| byte == b'\n') {
            let line = line.trim_ascii();
            for label in [
                b"System configuration file directory: ".as_slice(),
                b"User configuration file directory: ",
                b"System configuration file directory:".as_slice(),
                b"User configuration file directory:",
            ] {
                if let Some(value) = line.strip_prefix(label).map(<[u8]>::trim_ascii) {
                    let directory = path::to_native(value);
                    if directory.is_absolute() {
                        directories.push(directory);
                    }
                }
            }
            if let Some(value) = line.strip_prefix(b"Configuration file: ") {
                self.stamp(host, &path::to_native(value), false)?;
            }
        }
        directories.sort_unstable();
        directories.dedup();
        let mode = if cxx { "clang++" } else { "clang" };
        for directory in directories {
            for candidate in [
                format!("{triple}-{mode}.cfg"),
                format!("{triple}.cfg"),
                format!("{mode}.cfg"),
                "clang.cfg".into(),
            ] {
                self.stamp(host, &directory.join(candidate), true)?;
            }
        }
        Some(())
    }

    fn gnu(&mut self, host: &dyn Host, cxx: bool) -> Option<()> {
        let driver = self.driver.clone();
        for flag in ["-dumpfullversion", "-dumpmachine", "-print-sysroot"] {
            let result = query(host, &driver, &[flag.into()])?;
            self.identities
                .push((flag.into(), Digest::hash(result.stdout.trim_ascii())));
        }
        let frontend = if cxx { "cc1plus" } else { "cc1" };
        for name in [frontend, "as", "collect2"] {
            self.stamp(host, &program_query(host, &driver, name)?, false)?;
        }
        let linker = program_query(host, &driver, "ld")?;
        self.stamp(host, &linker, false)?;
        self.link_trace = linker_dependency_file(host, &linker);
        let libgcc = query_path(host, &driver, "-print-libgcc-file-name")?;
        self.stamp(host, &libgcc, false)?;
        let specs = query_path(host, &driver, "-print-file-name=specs")?;
        if specs.is_absolute() {
            self.stamp(host, &specs, false)?;
        } else if specs == Path::new("specs") {
            self.stamp(host, &libgcc.parent()?.join("specs"), true)?;
        } else {
            return None;
        }
        Some(())
    }

    fn msvc(&mut self, host: &dyn Host) -> Option<()> {
        if host.system().sysname != "Windows"
            || !self
                .driver
                .file_name()?
                .to_str()?
                .eq_ignore_ascii_case("cl.exe")
        {
            return None;
        }
        let directory = self.driver.parent()?.to_owned();
        for name in [
            "c1.dll",
            "c1xx.dll",
            "c2.dll",
            "link.exe",
            "lib.exe",
            "mspdbcore.dll",
        ] {
            self.stamp(host, &directory.join(name), false)?;
        }
        for entry in host.read_dir(&directory).ok()? {
            if entry.name.starts_with(b"msobj") && entry.name.ends_with(b".dll") {
                self.stamp(host, &directory.join(path::to_native(&entry.name)), false)?;
            }
        }
        let vc = path::to_native(&host.env_get(b"VCToolsInstallDir")?);
        let sdk = path::to_native(&host.env_get(b"WindowsSdkDir")?);
        let version = path::to_native(&host.env_get(b"WindowsSDKVersion")?);
        let sdk_version = sdk.join("Include").join(&version);
        self.stamp(host, &sdk_version.join("SDKManifest.xml"), false)?;
        self.stamp(
            host,
            &vc.parent()?
                .parent()?
                .parent()?
                .join("Auxiliary/Build/Microsoft.VCToolsVersion.default.txt"),
            false,
        )?;
        self.sealed.extend([
            host.canonicalize(&vc).ok()?,
            host.canonicalize(&sdk_version).ok()?,
        ]);
        Some(())
    }

    fn stamp(&mut self, host: &dyn Host, path: &Path, optional: bool) -> Option<()> {
        let digest = digest(&self.memo, host, path);
        self.record(host, path, optional, digest)
    }

    fn record(
        &mut self,
        host: &dyn Host,
        path: &Path,
        optional: bool,
        digest: Option<HostResult<Digest>>,
    ) -> Option<()> {
        let stamp = match digest? {
            Ok(digest) => InputStamp::FileHash {
                path: path.to_owned(),
                digest,
            },
            Err(error)
                if optional
                    && error.kind == ErrorKind::NotFound
                    && host
                        .metadata(path, Follow::No)
                        .is_err_and(|error| error.kind == ErrorKind::NotFound) =>
            {
                InputStamp::Missing {
                    path: path.to_owned(),
                }
            }
            Err(_) => return None,
        };
        if !self.tools.contains(&stamp) {
            self.tools.push(stamp);
        }
        Some(())
    }
}

/// Hash one toolchain file. Return `None` for a relative path.
fn digest(memo: &TraceMemo, host: &dyn Host, path: &Path) -> Option<HostResult<Digest>> {
    if !path.is_absolute() {
        return None;
    }
    let binary = path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("dll")
    });
    Some(if binary {
        memo.tool_digest(host, path)
    } else {
        memo.file_digest(host, path)
    })
}

/// Outputs of the Clang driver queries that identify its configuration.
struct ClangQueries {
    resource: PathBuf,
    triple: RunOutput,
    verbose: RunOutput,
}

impl ClangQueries {
    /// Run the independent driver queries at the same time.
    fn run(host: &dyn Host, driver: &Path) -> Option<Self> {
        query_all(host, driver, host.env_all())
    }
}

/// Run the Clang driver queries of `driver` at the same time in `env`.
fn query_all(host: &dyn Host, driver: &Path, env: Vec<(BString, BString)>) -> Option<ClangQueries> {
    let cwd = host.initial_cwd();
    let (cwd, env) = (&cwd, &env);
    {
        let outputs = concurrent::run_all(
            ["-print-resource-dir", "-print-target-triple", "-v"]
                .into_iter()
                .map(|flag| -> Job<'_, Option<RunOutput>> {
                    Box::new(move || query_in(host, driver, &[flag.into()], cwd, env.clone()))
                })
                .collect(),
        );
        let [
            Some(Some(resource)),
            Some(Some(triple)),
            Some(Some(verbose)),
        ] = <[_; 3]>::try_from(outputs).ok()?
        else {
            return None;
        };
        Some(ClangQueries {
            resource: path::to_native(resource.stdout.trim_ascii()),
            triple,
            verbose,
        })
    }
}

fn starts_with_shebang(host: &dyn Host, path: &Path) -> Option<bool> {
    let magic = host
        .read(
            path,
            wefti_host::ReadRange::Slice {
                offset: 0,
                len: Some(2),
            },
        )
        .ok()?;
    Some(magic == b"#!")
}

fn excluded_launcher(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| {
            stem.eq_ignore_ascii_case("ccache") || stem.eq_ignore_ascii_case("sccache")
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::configure) enum ReuseWarningReason {
    ExcludedLauncher,
    WrapperChainTooDeep,
    WrapperTooManyArgLists,
    UnverifiableWrapperScript,
    UnreadableWrapper,
    UnverifiedAppleDriver,
}

fn wrapper_step(
    host: &dyn Host,
    driver: &Path,
    depth: usize,
    prefixes: usize,
) -> Result<Option<Wrapper>, ReuseWarningReason> {
    match Wrapper::read(host, driver) {
        Some(_) if depth == 2 => Err(ReuseWarningReason::WrapperChainTooDeep),
        Some(wrapper) if prefixes.saturating_mul(wrapper.prefixes.len()) > 8 => {
            Err(ReuseWarningReason::WrapperTooManyArgLists)
        }
        Some(wrapper) => Ok(Some(wrapper)),
        None => match starts_with_shebang(host, driver) {
            Some(false) => Ok(None),
            Some(true) => Err(ReuseWarningReason::UnverifiableWrapperScript),
            None => Err(ReuseWarningReason::UnreadableWrapper),
        },
    }
}

fn matches_apple_driver(
    host: &dyn Host,
    program: &Path,
    canonical_driver: Option<&Path>,
    cxx: bool,
) -> bool {
    let (shim, clang) = if cxx {
        ("/usr/bin/c++", "/usr/bin/clang++")
    } else {
        ("/usr/bin/cc", "/usr/bin/clang")
    };
    program == Path::new(shim)
        || program == Path::new(clang)
        || canonical_driver
            .is_some_and(|driver| host.canonicalize(program).is_ok_and(|path| path == driver))
}

pub(in crate::configure) fn compiler_reuse_warning(
    host: &dyn Host,
    program: &Path,
    cxx: bool,
) -> Option<ReuseWarningReason> {
    let mut driver = program.to_owned();
    let mut prefixes = 1;
    for depth in 0..=2 {
        if excluded_launcher(&driver) {
            return Some(ReuseWarningReason::ExcludedLauncher);
        }
        match wrapper_step(host, &driver, depth, prefixes) {
            Ok(Some(wrapper)) => {
                prefixes *= wrapper.prefixes.len();
                driver = wrapper.target;
            }
            Ok(None) => break,
            Err(reason) => return Some(reason),
        }
    }
    if host.system().sysname == "Darwin" {
        let developer = super::super::apple_developer_dir(host);
        let clang = if cxx { "clang++" } else { "clang" };
        let canonical = ["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"]
            .into_iter()
            .filter_map(|directory| {
                host.canonicalize(&developer.join(directory).join(clang))
                    .ok()
            })
            .find(|driver| vendor_tools(driver));
        if !matches_apple_driver(host, &driver, canonical.as_deref(), cxx) {
            return Some(ReuseWarningReason::UnverifiedAppleDriver);
        }
    }
    None
}

fn linker_dependency_file(host: &dyn Host, linker: &Path) -> bool {
    query(host, linker, &["--help".into()]).is_some_and(|output| {
        output
            .stdout
            .windows(b"--dependency-file".len())
            .any(|word| word == b"--dependency-file")
    })
}

pub(super) fn query(host: &dyn Host, program: &Path, args: &[BString]) -> Option<RunOutput> {
    query_in(host, program, args, &host.initial_cwd(), host.env_all())
}

pub(super) fn query_in(
    host: &dyn Host,
    program: &Path,
    args: &[BString],
    cwd: &Path,
    env: Vec<(BString, BString)>,
) -> Option<RunOutput> {
    query_in_timeout(host, program, args, cwd, env, Duration::from_secs(4))
}

pub(super) fn query_in_timeout(
    host: &dyn Host,
    program: &Path,
    args: &[BString],
    cwd: &Path,
    env: Vec<(BString, BString)>,
    timeout: Duration,
) -> Option<RunOutput> {
    let (code, output) = query_in_exited_timeout(host, program, args, cwd, env, timeout)?;
    (code == 0).then_some(output)
}

pub(super) fn query_in_exited(
    host: &dyn Host,
    program: &Path,
    args: &[BString],
    cwd: &Path,
    env: Vec<(BString, BString)>,
) -> Option<(i32, RunOutput)> {
    query_in_exited_timeout(host, program, args, cwd, env, Duration::from_secs(4))
}

fn query_in_exited_timeout(
    host: &dyn Host,
    program: &Path,
    args: &[BString],
    cwd: &Path,
    mut env: Vec<(BString, BString)>,
    timeout: Duration,
) -> Option<(i32, RunOutput)> {
    super::super::super::plan::process_environment(&mut env);
    let output = host
        .run_bounded(
            &RunRequest {
                pipeline: vec![CommandSpec {
                    program: path::from_native(program),
                    args: args.to_vec(),
                }],
                cwd: cwd.to_owned(),
                env,
                stdin: Input::Null,
                stdout: Output::Capture,
                stderr: Output::Capture,
                timeout: Some(timeout),
                tee: false,
                default_error_mode: false,
            },
            1 << 20,
        )
        .ok()?;
    let code = match output.results.as_slice() {
        [ProcessResult::Exited(code)] => *code,
        _ => return None,
    };
    Some((code, output))
}

fn query_path(host: &dyn Host, program: &Path, flag: &str) -> Option<PathBuf> {
    let output = query(host, program, &[flag.into()])?;
    Some(path::to_native(output.stdout.trim_ascii()))
}

fn program_query(host: &dyn Host, driver: &Path, name: &str) -> Option<PathBuf> {
    let program = query_path(host, driver, &format!("-print-prog-name={name}"))?;
    if program.is_absolute() {
        return Some(program);
    }
    if program.as_os_str() != name {
        return None;
    }
    let search = path::to_native(&host.env_get(b"PATH")?);
    std::env::split_paths(&search).find_map(|directory| {
        let file = directory.join(&program);
        (file.is_absolute()
            && host
                .metadata(&file, Follow::Yes)
                .is_ok_and(|stat| stat.kind == FileKind::File && stat.mode & 0o111 != 0))
        .then_some(file)
    })
}

fn vendor_tools(path: &Path) -> bool {
    path.starts_with(
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin",
    ) || path.starts_with("/Library/Developer/CommandLineTools/usr/bin")
}

fn vendor_sdk(path: &Path) -> bool {
    path.starts_with("/Library/Developer/CommandLineTools/SDKs")
        || path.starts_with(
            "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs",
        )
}

#[cfg(test)]
mod tests {
    use wefti_host::{HostError, HostResult, PureHost};
    use wefti_store::{VerifyOutcome, verify_trace};

    use super::*;

    fn fixture(family: Family) -> HostResult<(PureHost, PathBuf, PathBuf)> {
        let root = PathBuf::from(if cfg!(windows) {
            "C:/work/tools"
        } else {
            "/work/tools"
        });
        let driver = root.join(if family == Family::Gnu {
            "gcc"
        } else {
            "clang"
        });
        let changed = root.join(if family == Family::Gnu {
            "specs"
        } else {
            "clang.cfg"
        });
        let host = PureHost::new(root.clone(), driver.clone());
        for file in ["clang", "gcc", "ld", "cc1", "as", "collect2", "libgcc.a"] {
            host.seed_file(&root.join(file), b"fixture tool")?;
        }
        host.set_command_handler(move |host, request, _| {
            let [command] = request.pipeline.as_slice() else {
                return Err(HostError::unsupported("Expected one tool command."));
            };
            let [flag] = command.args.as_slice() else {
                return Err(HostError::unsupported("Expected one tool option."));
            };
            let absolute =
                |name: &[u8]| path::from_native(&root.join(path::to_native(name))).to_vec();
            let stdout = match flag.as_slice() {
                b"--version" => b"clang version 21.0.0\n".to_vec(),
                b"--help" => b"--dependency-file FILE\n".to_vec(),
                b"-dumpfullversion" => b"14.1.0\n".to_vec(),
                b"-dumpmachine" | b"-print-target-triple" => b"arm64-linux-gnu\n".to_vec(),
                b"-v" | b"-print-sysroot" => Vec::new(),
                b"-print-resource-dir" => absolute(b"resource"),
                b"-print-libgcc-file-name" => absolute(b"libgcc.a"),
                b"-print-file-name=specs"
                    if host.metadata(&root.join("specs"), Follow::No).is_ok() =>
                {
                    absolute(b"specs")
                }
                b"-print-file-name=specs" => b"specs\n".to_vec(),
                value if value.starts_with(b"-print-prog-name=") => {
                    absolute(value.strip_prefix(b"-print-prog-name=").unwrap_or_default())
                }
                _ => return Err(HostError::unsupported("Unexpected tool option.")),
            };
            Ok(RunOutput {
                stdout,
                results: vec![ProcessResult::Exited(0)],
                ..Default::default()
            })
        })?;
        Ok((host, driver, changed))
    }

    fn assert_invalidated(family: Family) -> HostResult<()> {
        let (host, driver, changed) = fixture(family)?;
        let discover = || {
            ToolchainEvidence::discover(
                &host,
                family,
                &driver,
                Path::new(""),
                false,
                Arc::default(),
                None,
                &AppleToolQueries::default(),
            )
            .ok_or_else(|| HostError::unsupported("Expected toolchain evidence."))
        };
        let original = discover()?;
        assert!(original.tools.contains(&InputStamp::Missing {
            path: changed.clone()
        }));
        host.seed_file(
            &changed,
            if family == Family::Gnu {
                b"*cc1:\n"
            } else {
                b"-DNEW=1\n"
            },
        )?;
        assert_ne!(verify_trace(&host, &original.tools), VerifyOutcome::Hit);
        assert!(discover()?.tools.iter().any(|stamp| matches!(stamp,
            InputStamp::FileHash { path, .. } if path == &changed)));
        Ok(())
    }

    #[test]
    fn discovers_a_new_driver_configuration_file() -> HostResult<()> {
        assert_invalidated(Family::Clang)
    }

    #[test]
    fn discovers_a_new_gcc_specs_file() -> HostResult<()> {
        assert_invalidated(Family::Gnu)
    }
}

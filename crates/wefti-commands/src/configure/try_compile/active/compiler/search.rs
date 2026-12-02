// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use wefti_json::Value;
use wefti_store::{TreePolicy, directory_digest, path_from_json, path_to_json};

use crate::configure::try_compile::crosstree::{self, CrossTree, FactKey};

/// The framework directory that an Apple link searches by default.
pub(super) const FRAMEWORK_ROOT: &str = "/Library/Frameworks";

impl CompilerEvidence {
    pub(super) fn search_directories(
        &self,
        request: &RunRequest,
        flags: &Flags,
    ) -> Option<BTreeSet<PathBuf>> {
        let compile = flags.source.is_some();
        if let Some(source) = &flags.source
            && self.toolchain.family == Family::AppleClang
        {
            let file = request.cwd.join(path::to_native(source));
            let bytes = self
                .host
                .read(&file, ReadRange::All { limit: 1 << 20 })
                .ok()?;
            if !bytes
                .iter()
                .any(|byte| matches!(byte, b'#' | b'%' | b'?' | b'\\'))
                && !bytes
                    .windows(b"_Pragma".len())
                    .any(|word| word == b"_Pragma")
                && !bytes
                    .windows(b"__pragma".len())
                    .any(|word| word == b"__pragma")
                && (!self.cxx || !bytes.windows(b"import".len()).any(|word| word == b"import"))
            {
                return Some(BTreeSet::new());
            }
        }
        let mut directories: BTreeSet<_> = if compile {
            flags.include_directories.iter()
        } else {
            flags.library_directories.iter()
        }
        .cloned()
        .collect();
        if compile && let Some((file, _)) = &self.external_source {
            directories.insert(file.parent()?.to_owned());
        }
        let env = &request.env;
        for (name, value) in env {
            let name = name.to_ascii_uppercase();
            if if compile {
                matches!(
                    name.as_slice(),
                    b"CPATH"
                        | b"C_INCLUDE_PATH"
                        | b"CPLUS_INCLUDE_PATH"
                        | b"OBJC_INCLUDE_PATH"
                        | b"INCLUDE"
                )
            } else {
                matches!(name.as_slice(), b"LIBRARY_PATH" | b"LIB" | b"LIBPATH")
            } {
                for directory in std::env::split_paths(&path::to_native(value)) {
                    directories.insert(request.cwd.join(directory));
                }
            }
        }
        if self.toolchain.family == Family::Msvc {
            for variable in &flags.search {
                let name = variable.strip_prefix(b"/external:env:")?;
                let value = env
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))?
                    .1
                    .clone();
                directories.extend(
                    std::env::split_paths(&path::to_native(&value))
                        .map(|file| request.cwd.join(file)),
                );
            }
        } else if compile {
            let search = flags.search.clone();
            for pair in search.windows(2) {
                if let [key, value] = pair
                    && matches!(
                        key.as_slice(),
                        b"-I" | b"-isystem" | b"-iquote" | b"-idirafter" | b"-F" | b"-iframework"
                    )
                    && !path::to_native(value).is_absolute()
                {
                    return None;
                }
            }
            let search = search_query_args(search, self.cxx);
            let query_env = locale_neutral_environment(env);
            let key = search_key(&self.toolchain.driver, &search, &query_env);
            let mut memo = self.searches.ready.lock().ok()?;
            let session_hit = match memo.get(&key) {
                Some((paths, present)) => {
                    (availability(self.host.as_ref(), paths)? == *present).then(|| paths.clone())
                }
                None => None,
            };
            let fact = session_hit.is_none().then(|| {
                self.searches.fact_key(
                    self.host.as_ref(),
                    &self.toolchain.driver,
                    &search,
                    &query_env,
                    env,
                )
            });
            let fact = fact.flatten();
            let found = if let Some(paths) = session_hit {
                paths
            } else if let Some((paths, present)) = fact
                .as_ref()
                .and_then(|fact| self.searches.stored(self.host.as_ref(), fact))
            {
                if memo.len() < 128 {
                    memo.insert(key, (paths.clone(), present));
                }
                paths
            } else {
                let prefetched = self.searches.take_pending(&key);
                let paths = match prefetched {
                    Some(paths) => paths,
                    None => {
                        let output = query_in(
                            self.host.as_ref(),
                            &self.toolchain.driver,
                            &search,
                            &request.cwd,
                            query_env,
                        )?;
                        include_searches(&output.stderr)?
                    }
                };
                if let Some(fact) = &fact {
                    self.store_search(fact, &paths);
                }
                if memo.len() < 128 {
                    memo.insert(
                        key,
                        (paths.clone(), availability(self.host.as_ref(), &paths)?),
                    );
                }
                paths
            };
            directories.extend(found);
        } else if self.toolchain.family == Family::AppleClang {
            directories.insert(PathBuf::from("/usr/local/lib"));
            if flags.frameworks {
                directories.insert(PathBuf::from(FRAMEWORK_ROOT));
            }
        } else {
            let mut args = link_search_query_args(&flags.search);
            args.push("-print-search-dirs".into());
            let output = query_in(
                self.host.as_ref(),
                &self.toolchain.driver,
                &args,
                &request.cwd,
                env.clone(),
            )?;
            let locations = output
                .stdout
                .split(|&byte| byte == b'\n')
                .find_map(|line| line.strip_prefix(b"libraries: ="))?;
            directories.extend(std::env::split_paths(&path::to_native(locations)));
        }
        Some(directories)
    }

    pub(super) fn coverage(
        &self,
        directory: &Path,
        scratch: &Path,
        compile: bool,
    ) -> Option<Option<InputStamp>> {
        if directory == scratch || private_path(scratch, directory) {
            return Some(None);
        }
        let stamp = match self.host.canonicalize(directory) {
            Ok(canonical)
                if self
                    .toolchain
                    .sealed
                    .iter()
                    .any(|root| canonical.starts_with(root)) =>
            {
                if !compile {
                    return Some(None);
                }
                InputStamp::TreeListing {
                    path: directory.to_owned(),
                    policy: TreePolicy::Sdk,
                    digest: self.memo.sdk_digest(self.host.as_ref(), directory).ok()?,
                }
            }
            Ok(_) => self.ordinary_coverage(directory, scratch)?,
            Err(error)
                if error.kind == ErrorKind::NotFound
                    && self
                        .host
                        .metadata(directory, Follow::No)
                        .is_err_and(|error| error.kind == ErrorKind::NotFound) =>
            {
                InputStamp::Missing {
                    path: directory.to_owned(),
                }
            }
            Err(_) => return None,
        };
        Some(Some(stamp))
    }

    /// Stamp the top level of the default framework directory for a link.
    ///
    /// Framework bundles hold directory links, such as `Versions/Current`, so
    /// an ordinary listing of [`FRAMEWORK_ROOT`] fails. A link with
    /// `-framework <Name>` looks only for `<Name>.framework` at the top level.
    /// Thus, when no requested bundle is present, the immediate entries of the
    /// directory decide the search. Stamp those entries and one negative
    /// lookup for each requested bundle. The bundles of other frameworks stay
    /// out of the stamp.
    ///
    /// Return `None` when a requested bundle is present, because the linker
    /// can use it. Return `Some(None)` when the directory is not a plain
    /// directory, so that the caller uses [`Self::coverage`].
    pub(super) fn framework_root_coverage(
        &self,
        directory: &Path,
        request: &RunRequest,
    ) -> Option<Option<Vec<InputStamp>>> {
        let host = self.host.as_ref();
        match host.metadata_fresh(directory, Follow::No) {
            Ok(metadata) if metadata.kind == FileKind::Dir => {}
            _ => return Some(None),
        }
        let names = framework_names(request)?;
        let listing = directory_digest(host, directory).ok()?;
        let mut stamps = vec![InputStamp::DirEntries {
            path: directory.to_owned(),
            digest: listing,
        }];
        for name in names {
            let relative = path::to_native(&[name.as_slice(), b".framework"].concat());
            // A lookup through the file system also finds another case spelling.
            if !host
                .metadata_fresh(&directory.join(&relative), Follow::No)
                .is_err_and(|error| error.kind == ErrorKind::NotFound)
            {
                return None;
            }
            stamps.push(InputStamp::NegativeLookup {
                root: directory.to_owned(),
                relative,
                deepest: directory.to_owned(),
                listing,
            });
        }
        // A bundle added during the checks changes the listing.
        (directory_digest(host, directory).ok()? == listing).then_some(Some(stamps))
    }

    /// Stamp the listing of an ordinary search directory.
    ///
    /// When the probe scratch is below `directory`, for example for
    /// `INCLUDE_DIRECTORIES=${CMAKE_BINARY_DIR}`, leave the scratch out of the
    /// listing. The scratch is private and the probe key binds its content, so
    /// the exclusion is sound. Thus the probe's own files do not change the stamp.
    fn ordinary_coverage(&self, directory: &Path, scratch: &Path) -> Option<InputStamp> {
        if scratch.starts_with(directory) {
            let exclude = vec![scratch.to_owned()];
            if let Ok(digest) =
                self.memo
                    .tree_digest_excluding(self.host.as_ref(), directory, &exclude)
            {
                return Some(InputStamp::TreeListing {
                    path: directory.to_owned(),
                    policy: TreePolicy::Excluding(exclude),
                    digest,
                });
            }
        }
        Some(InputStamp::TreeListing {
            path: directory.to_owned(),
            policy: TreePolicy::Ordinary,
            digest: self.memo.tree_digest(self.host.as_ref(), directory).ok()?,
        })
    }

    pub(super) fn header_is_covered(
        &self,
        file: &Path,
        scratch: &Path,
        trace: &[InputStamp],
    ) -> bool {
        if private_path(scratch, file)
            || trace
                .iter()
                .any(|stamp| matches!(stamp, InputStamp::FileHash { path, .. } if path == file))
        {
            return true;
        }
        if let Some(sdk) = &self.toolchain.sdk
            && file
                .file_name()
                .is_some_and(|name| name == "SDKSettings.json")
            && self.canonicalize_counted(file).as_ref() == Ok(&sdk.join("SDKSettings.json"))
        {
            // AppleClang reports the SDK metadata with its driver-selected spelling.
            // Toolchain discovery already stamped the canonical SDK metadata.
            return true;
        }
        let Some(parent) = file.parent() else {
            return false;
        };
        // A link stamp covers no file below the link.
        let roots = trace.iter().filter_map(|stamp| match stamp {
            InputStamp::TreeListing { path, policy, .. } if *policy != TreePolicy::RootLink => {
                Some((path, policy))
            }
            _ => None,
        });
        let Ok(resolved) = self.canonicalize_counted(file) else {
            return false;
        };
        let Some(resolved_parent) = resolved.parent() else {
            return false;
        };
        let quoted_parent = self.canonicalize_counted(parent).ok();
        roots.into_iter().any(|(root, policy)| {
            let resolved_root = self.canonicalize_counted(root).ok();
            // A listing does not cover its excluded subtrees.
            if let TreePolicy::Excluding(excluded) = policy
                && excluded.iter().any(|path| {
                    self.excludes(root, resolved_root.as_deref(), path, file, &resolved)
                })
            {
                return false;
            }
            let canonical_covered = resolved_root
                .as_ref()
                .is_some_and(|root| resolved_parent.starts_with(root));
            // An SDK graph follows directory links. A file link can change the
            // parent used for a quoted include, which needs its own coverage.
            if parent.starts_with(root) {
                return canonical_covered || quoted_parent.as_deref() == Some(resolved_parent);
            }
            canonical_covered && quoted_parent.as_deref() == Some(resolved_parent)
        })
    }
}

impl CompilerEvidence {
    /// Return whether the excluded subtree `excluded` of the listing at `root`
    /// can hold `file`, which resolves to `resolved`.
    ///
    /// Compare each spelling of the subtree: the recorded path, its canonical
    /// path, and the path below the canonical root. For example, macOS
    /// resolves `/tmp` to `/private/tmp`. Return `true` when a spelling cannot
    /// be resolved, so that an unknown subtree never counts as covered.
    fn excludes(
        &self,
        root: &Path,
        resolved_root: Option<&Path>,
        excluded: &Path,
        file: &Path,
        resolved: &Path,
    ) -> bool {
        if within(file, excluded) || within(resolved, excluded) {
            return true;
        }
        match self.canonicalize_counted(excluded) {
            Ok(canonical) if within(resolved, &canonical) => return true,
            Ok(_) => {}
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(_) => return true,
        }
        let (Some(resolved_root), Ok(rest)) = (resolved_root, excluded.strip_prefix(root)) else {
            return true;
        };
        within(resolved, &resolved_root.join(rest))
    }
}

/// Return the names of the `-framework <Name>` options of a link.
///
/// Return `None` for a name that is not a plain library name.
fn framework_names(request: &RunRequest) -> Option<Vec<BString>> {
    let args = &request.pipeline.first()?.args;
    let mut names = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "-framework" {
            let name = words.next()?;
            if !flags::library_name(name) || name.starts_with(b".") {
                return None;
            }
            names.push(name.clone());
        }
    }
    Some(names)
}

/// Return whether `path` is `prefix` or below it.
///
/// On macOS and Windows the default file systems ignore case, so the test
/// ignores ASCII case there. It is used only to reject coverage, so a wider
/// match is safe.
fn within(path: &Path, prefix: &Path) -> bool {
    if !cfg!(any(windows, target_os = "macos")) {
        return path.starts_with(prefix);
    }
    let mut parts = path.components();
    prefix.components().all(|expected| {
        parts.next().is_some_and(|part| {
            part.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(expected.as_os_str().as_encoded_bytes())
        })
    })
}

/// Include search lists keyed by driver, query arguments, and locale-neutral environment.
///
/// `pending` holds queries that started before the first compile asked for them. A
/// consumer takes a pending result only for an identical key, so a wrong prediction
/// only costs one background query.
#[derive(Default)]
pub(super) struct SearchMemo {
    ready: Mutex<BTreeMap<SearchKey, SearchResult>>,
    pending: Mutex<BTreeMap<SearchKey, PendingSearch>>,
    /// The cross-tree facts of the session, if they are active.
    facts: std::sync::OnceLock<CrossTree>,
}

impl CompilerEvidence {
    /// Store the search list of one query with the toolchain trace, so that a
    /// configure in another build directory reuses it while the driver, its
    /// configuration files, and the SDK stay the same.
    fn store_search(&self, fact: &FactKey, paths: &[PathBuf]) {
        let Some(facts) = self.searches.facts.get() else {
            return;
        };
        let Some(present) = availability(self.host.as_ref(), paths) else {
            return;
        };
        let Ok(digest) = self
            .memo
            .file_digest(self.host.as_ref(), &self.toolchain.driver)
        else {
            return;
        };
        let mut trace = self.toolchain.tools.clone();
        let driver = InputStamp::FileHash {
            path: self.toolchain.driver.clone(),
            digest,
        };
        if !trace.contains(&driver) {
            trace.push(driver);
        }
        facts.put(fact, trace, search_fact(paths, &present), Vec::new());
    }
}

/// Encode a search list and the availability of each directory.
fn search_fact(paths: &[PathBuf], present: &[bool]) -> Value {
    Value::object_from([
        (
            "paths",
            Value::array_from(paths.iter().map(|path| path_to_json(path))),
        ),
        (
            "present",
            Value::array_from(present.iter().map(|&value| Value::Bool(value))),
        ),
    ])
}

type SearchKey = (PathBuf, Vec<BString>, Digest);
/// Search directories and whether each one existed when it was recorded.
type SearchResult = (Vec<PathBuf>, Vec<bool>);
type PendingSearch = std::thread::JoinHandle<Option<Vec<PathBuf>>>;

impl SearchMemo {
    /// Forget every result, for example after the toolchain changed.
    ///
    /// Wait for each running query, so that no worker outlives the memo or the
    /// toolchain state that started it.
    pub(super) fn clear(&self) {
        self.ready
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.join_pending();
    }

    /// Join every running query. A poisoned lock still gives its workers, so none leaks.
    fn join_pending(&self) {
        let workers = std::mem::take(
            &mut *self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for worker in workers.into_values() {
            let _ = worker.join();
        }
    }

    /// Start the include search query for `search` in the background.
    ///
    /// Do nothing when a result or a running query already exists for the same key.
    pub(super) fn prefetch(
        &self,
        host: &Arc<dyn Host>,
        driver: &Path,
        search: Vec<BString>,
        cxx: bool,
        environment: &[(BString, BString)],
    ) {
        let args = search_query_args(search, cxx);
        let query_env = locale_neutral_environment(environment);
        let key = search_key(driver, &args, &query_env);
        if self
            .ready
            .lock()
            .map_or(true, |ready| ready.contains_key(&key))
        {
            return;
        }
        if let Some(fact) = self.fact_key(host.as_ref(), driver, &args, &query_env, environment)
            && let Some(found) = self.stored(host.as_ref(), &fact)
        {
            if let Ok(mut ready) = self.ready.lock()
                && ready.len() < 128
            {
                ready.insert(key, found);
            }
            return;
        }
        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        if pending.contains_key(&key) || pending.len() >= 8 {
            return;
        }
        let worker_host = Arc::clone(host);
        let program = driver.to_path_buf();
        let worker = std::thread::Builder::new()
            .name("wefti-search-prefetch".into())
            .spawn(move || {
                let cwd = worker_host.initial_cwd();
                let output = query_in(worker_host.as_ref(), &program, &args, &cwd, query_env)?;
                include_searches(&output.stderr)
            });
        if let Ok(worker) = worker {
            pending.insert(key, worker);
        }
    }

    /// Return the cross-tree facts of the session, if they are active.
    pub(super) fn crosstree(&self) -> Option<&CrossTree> {
        self.facts.get()
    }

    /// Read and store search lists in the cross-tree facts `facts`.
    pub(super) fn attach_crosstree(&self, facts: &CrossTree) {
        let _ = self.facts.set(facts.clone());
    }

    /// Return the cross-tree key of one include search query, if the facts are
    /// active. On Darwin, the key also holds the Xcode selection, because the
    /// driver finds its default SDK through it.
    fn fact_key(
        &self,
        host: &dyn Host,
        driver: &Path,
        args: &[BString],
        query_env: &[(BString, BString)],
        environment: &[(BString, BString)],
    ) -> Option<FactKey> {
        let facts = self.facts.get()?;
        let selection = if host.system().sysname == "Darwin" {
            toolchain::apple_selection(host, environment)?
        } else {
            Digest::hash(b"no Apple selection")
        };
        Some(
            facts
                .key("include search")
                .path(driver)
                .list(args)
                .digest(crosstree::environment_digest(query_env, true))
                .digest(selection)
                .finish(),
        )
    }

    /// Return a stored search list whose directories still have the recorded
    /// availability. The store checks the toolchain trace.
    fn stored(&self, host: &dyn Host, fact: &FactKey) -> Option<SearchResult> {
        let body = self.facts.get()?.get(fact)?;
        let paths = body
            .get("paths")?
            .as_array()?
            .iter()
            .map(|path| path_from_json(path).ok().filter(|path| path.is_absolute()))
            .collect::<Option<Vec<_>>>()?;
        let present = body
            .get("present")?
            .as_array()?
            .iter()
            .map(|value| match value {
                Value::Bool(value) => Some(*value),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        (paths.len() <= 1024 && availability(host, &paths)? == present).then_some((paths, present))
    }

    fn take_pending(&self, key: &SearchKey) -> Option<Vec<PathBuf>> {
        let worker = self.pending.lock().ok()?.remove(key)?;
        worker.join().ok().flatten()
    }
}

impl Drop for SearchMemo {
    fn drop(&mut self) {
        self.join_pending();
    }
}

/// Return the `-E -v` query arguments for the search flags of one compile.
fn search_query_args(mut search: Vec<BString>, cxx: bool) -> Vec<BString> {
    search.extend([
        "-x".into(),
        if cxx { "c++".into() } else { "c".into() },
        "-E".into(),
        "-v".into(),
        "-".into(),
    ]);
    search
}

fn search_key(driver: &Path, args: &[BString], query_env: &[(BString, BString)]) -> SearchKey {
    (
        driver.to_path_buf(),
        args.to_vec(),
        process_environment_fingerprint(query_env),
    )
}

/// Predict the search flags of the first compile of a language, the ABI probe.
///
/// A try-compile child puts the language flags first and then one `-arch` pair for
/// each Apple architecture (`wefti-resolve` `lower::apple::arch::flags`). Return
/// `None` when a flag or setting could add another search flag, so that no
/// prediction is made.
pub(super) fn predicted_first_search(cx: &Cx<'_>, cxx: bool) -> Option<Vec<BString>> {
    let language: &[u8] = if cxx { b"CXX" } else { b"C" };
    let language_var = |suffix: &[u8]| cx.var_or_empty(&[b"CMAKE_", language, suffix].concat());
    if !language_var(b"_FLAGS").iter().all(u8::is_ascii_whitespace)
        || !language_var(b"_COMPILER_TARGET").is_empty()
        || !language_var(b"_COMPILER_APPLE_SYSROOT_REQUIRED").is_empty()
        || !cx.var_or_empty(b"CMAKE_SYSROOT").is_empty()
    {
        return None;
    }
    if cx.var_or_empty(b"CMAKE_SYSTEM_NAME") != "Darwin" {
        return (!cx.var_is_on(b"APPLE")).then(Vec::new);
    }
    if !cx.var_or_empty(b"CMAKE_OSX_SYSROOT").is_empty()
        || !cx.var_or_empty(b"CMAKE_OSX_DEPLOYMENT_TARGET").is_empty()
    {
        return None;
    }
    let mut architectures = cx.var_or_empty(b"CMAKE_OSX_ARCHITECTURES");
    if architectures.is_empty() {
        architectures = cx.var_or_empty(b"_CMAKE_APPLE_ARCHS_DEFAULT");
    }
    let mut search = Vec::new();
    for arch in architectures
        .split(|&byte| byte == b';')
        .filter(|arch| !arch.is_empty())
    {
        if !matches!(arch, b"arm64" | b"arm64e" | b"x86_64" | b"x86_64h") {
            return None;
        }
        search.extend([BString::from("-arch"), BString::from(arch)]);
    }
    Some(search)
}

fn availability(host: &dyn Host, paths: &[PathBuf]) -> Option<Vec<bool>> {
    paths
        .iter()
        .map(|path| match host.metadata(path, Follow::Yes) {
            Ok(stat) if stat.kind == FileKind::Dir => Some(true),
            Err(error) if error.kind == ErrorKind::NotFound => Some(false),
            _ => None,
        })
        .collect()
}

fn include_searches(output: &[u8]) -> Option<Vec<PathBuf>> {
    let mut searching = false;
    let mut found = false;
    let mut paths = BTreeSet::new();
    for line in output.split(|&byte| byte == b'\n').map(<[u8]>::trim_ascii) {
        if line.starts_with(b"#include ") && line.ends_with(b" search starts here:") {
            searching = true;
        } else if line == b"End of search list." {
            searching = false;
            found = true;
        } else if searching || line.starts_with(b"ignoring nonexistent directory ") {
            let value = if searching {
                line.strip_suffix(b" (framework directory)").unwrap_or(line)
            } else {
                line.strip_prefix(b"ignoring nonexistent directory \"")?
                    .strip_suffix(b"\"")?
            };
            let directory = path::to_native(value);
            if !directory.is_absolute() {
                return None;
            }
            paths.insert(directory);
        }
    }
    found.then(|| paths.into_iter().collect())
}

/// Forward sysroot, target, and stdlib flags from `flags.search` to
/// `-print-search-dirs` so GNU/Clang link search directories track `--sysroot`.
fn link_search_query_args(search: &[BString]) -> Vec<BString> {
    let mut args = Vec::new();
    let mut iter = search.iter();
    while let Some(arg) = iter.next() {
        match arg.as_slice() {
            b"--sysroot" => {
                if let Some(value) = iter.next() {
                    args.push(BString::from(
                        [b"--sysroot=".as_slice(), value.as_slice()].concat(),
                    ));
                }
            }
            b"-isysroot" => {
                if let Some(value) = iter.next() {
                    args.push(arg.clone());
                    args.push(value.clone());
                }
            }
            b"-I" | b"-iquote" | b"-isystem" | b"-idirafter" | b"-F" | b"-iframework"
            | b"-arch" => {
                let _ = iter.next();
            }
            value if value.starts_with(b"-m") || value.starts_with(b"-stdlib=") => {
                args.push(arg.clone());
            }
            _ => {}
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_poisoned_memo_still_joins_its_workers() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let memo = Arc::new(SearchMemo::default());
        let worker = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            flag.store(true, Ordering::SeqCst);
            None
        });
        let key = (PathBuf::from("/cc"), Vec::new(), Digest::hash(b"env"));
        memo.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, worker);
        let poisoner = Arc::clone(&memo);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.pending.lock();
            panic!("poison the pending lock");
        })
        .join();
        assert!(memo.pending.is_poisoned());
        drop(Arc::into_inner(memo));
        assert!(finished.load(Ordering::SeqCst));
    }

    #[test]
    fn prefetched_include_search_serves_only_an_identical_key() -> wefti_host::HostResult<()> {
        use wefti_host::{ProcessResult, PureHost};

        // The parser keeps only directories that are absolute on the host.
        let include = if cfg!(windows) {
            "C:/sdk/usr/include"
        } else {
            "/sdk/usr/include"
        };
        let host = Arc::new(PureHost::default());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        host.set_command_handler(move |_, request, _| {
            let thread = std::thread::current().name().map(str::to_owned);
            let locale: Vec<_> = request
                .env
                .iter()
                .filter(|(name, _)| name.starts_with(b"LC_") || name == "LANG")
                .cloned()
                .collect();
            if let Ok(mut seen) = record.lock() {
                seen.push((thread, locale));
            }
            Ok(RunOutput {
                stderr: format!(
                    "#include <...> search starts here:\n {include}\nEnd of search list.\n"
                )
                .into_bytes(),
                results: vec![ProcessResult::Exited(0)],
                ..Default::default()
            })
        })?;
        let host_dyn: Arc<dyn Host> = host.clone();
        let driver = Path::new("/usr/bin/cc");
        let arm64 = || vec![BString::from("-arch"), BString::from("arm64")];
        let user = [
            (BString::from("LANG"), BString::from("de_DE.UTF-8")),
            (BString::from("PATH"), BString::from("/usr/bin")),
        ];
        let probe = [
            (BString::from("LANG"), BString::from("C")),
            (BString::from("LC_ALL"), BString::from("C")),
            (BString::from("PATH"), BString::from("/usr/bin")),
        ];
        let key = |search: Vec<BString>, env: &[(BString, BString)]| {
            search_key(
                driver,
                &search_query_args(search, false),
                &locale_neutral_environment(env),
            )
        };

        let memo = SearchMemo::default();
        memo.prefetch(&host_dyn, driver, arm64(), false, &user);
        let other = vec![BString::from("-arch"), BString::from("x86_64")];
        assert_eq!(memo.take_pending(&key(other, &probe)), None);
        assert_eq!(
            memo.take_pending(&key(arm64(), &probe)),
            Some(vec![PathBuf::from(include)])
        );
        assert_eq!(memo.take_pending(&key(arm64(), &probe)), None);

        let seen = seen
            .lock()
            .map_err(|_| wefti_host::HostError::unsupported("lock poisoned"))?;
        let c = || BString::from("C");
        assert_eq!(
            *seen,
            vec![(
                Some("wefti-search-prefetch".to_owned()),
                vec![
                    ("LANG".into(), c()),
                    ("LC_ALL".into(), c()),
                    ("LC_MESSAGES".into(), c())
                ]
            )]
        );
        Ok(())
    }

    #[test]
    fn clearing_or_dropping_the_memo_waits_for_running_queries() -> wefti_host::HostResult<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use wefti_host::{ProcessResult, PureHost};

        let host = Arc::new(PureHost::default());
        let finished = Arc::new(AtomicUsize::new(0));
        let done = Arc::clone(&finished);
        host.set_command_handler(move |_, _, _| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            done.fetch_add(1, Ordering::SeqCst);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                ..Default::default()
            })
        })?;
        let host_dyn: Arc<dyn Host> = host.clone();
        let driver = Path::new("/usr/bin/cc");
        let environment = [(BString::from("PATH"), BString::from("/usr/bin"))];

        let memo = SearchMemo::default();
        memo.prefetch(&host_dyn, driver, Vec::new(), false, &environment);
        memo.clear();
        assert_eq!(finished.load(Ordering::SeqCst), 1);

        memo.prefetch(&host_dyn, driver, Vec::new(), true, &environment);
        drop(memo);
        assert_eq!(finished.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn print_search_dirs_forwards_attached_and_detached_sysroot() {
        let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        for raw in [
            ["probe.o", "-o", "probe", "--sysroot=/custom/sysroot"].as_slice(),
            ["probe.o", "-o", "probe", "--sysroot", "/custom/sysroot"].as_slice(),
        ] {
            let argv: Vec<_> = raw.iter().copied().map(BString::from).collect();
            let classified = flags::classify(&argv, cwd, Family::Gnu, None);
            assert!(classified.is_some(), "{raw:?}");
            if let Some(classified) = classified {
                let forwarded = link_search_query_args(&classified.search);
                assert_eq!(forwarded, vec![BString::from("--sysroot=/custom/sysroot")]);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod crosstree_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wefti_eval::ProbeCacheMode;
    use wefti_host::{HostError, HostResult};

    use super::*;
    use crate::configure::try_compile::crosstree::test_support::{darwin_host, program, runtime};

    const DRIVER: &str = "/tools/clang";

    #[test]
    fn a_stored_search_list_serves_a_new_session_until_a_directory_appears() -> HostResult<()> {
        let host = darwin_host()?;
        program(&host, DRIVER, b"clang")?;
        host.create_dir_all(Path::new("/sdk/usr/include"))?;
        let spawns = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&spawns);
        host.set_command_handler(move |_, _, _| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stderr: b"ignoring nonexistent directory \"/usr/local/include\"\n\
                          #include <...> search starts here:\n /sdk/usr/include\n\
                          End of search list.\n"
                    .to_vec(),
                ..RunOutput::default()
            })
        })?;
        let live: Arc<dyn Host> = host.clone();
        let driver = Path::new(DRIVER);
        let env = host.env_all();
        let args = search_query_args(Vec::new(), false);
        let query_env = locale_neutral_environment(&env);
        let key = search_key(driver, &args, &query_env);
        let session = |build: &str| -> HostResult<SearchMemo> {
            let memo = SearchMemo::default();
            let facts = runtime(&host, build, ProbeCacheMode::ReadWrite)?
                .crosstree()
                .ok_or_else(|| HostError::unsupported("no facts"))?;
            memo.attach_crosstree(&facts);
            Ok(memo)
        };
        // The first session stores the list with the driver stamp.
        let first = session("/work/b1")?;
        let fact = first
            .fact_key(host.as_ref(), driver, &args, &query_env, &env)
            .ok_or_else(|| HostError::unsupported("no key"))?;
        let paths = vec![
            PathBuf::from("/sdk/usr/include"),
            PathBuf::from("/usr/local/include"),
        ];
        let present = availability(host.as_ref(), &paths)
            .ok_or_else(|| HostError::unsupported("no availability"))?;
        assert_eq!(present, [true, false]);
        let trace = vec![InputStamp::FileHash {
            path: driver.to_path_buf(),
            digest: wefti_store::file_digest(host.as_ref(), driver)?,
        }];
        assert!(first.facts.get().is_some_and(|facts| facts.put(
            &fact,
            trace,
            search_fact(&paths, &present),
            Vec::new()
        )));
        // The prefetch of a new session takes the stored list and starts no query.
        let second = session("/work/b2")?;
        second.prefetch(&live, driver, Vec::new(), false, &env);
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        let ready = second
            .ready
            .lock()
            .map_err(|_| HostError::unsupported("poisoned"))?;
        assert_eq!(
            ready.get(&key).map(|(paths, _)| paths.clone()),
            Some(paths.clone())
        );
        drop(ready);
        // A directory that the driver ignored now exists, so the query runs again.
        host.create_dir_all(Path::new("/usr/local/include"))?;
        let third = session("/work/b3")?;
        third.prefetch(&live, driver, Vec::new(), false, &env);
        assert!(third.take_pending(&key).is_some());
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        // A changed driver also runs the query again.
        host.remove_dir_all(Path::new("/usr/local/include"))?;
        program(&host, DRIVER, b"clang v2")?;
        let fourth = session("/work/b4")?;
        fourth.prefetch(&live, driver, Vec::new(), false, &env);
        assert!(fourth.take_pending(&key).is_some());
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
        Ok(())
    }
}

//! Find the config packages that are installed on the host.
//!
//! The scan follows the config mode search procedure of `find_package()`.
//! It has fixed limits, so a very large prefix cannot stop the server.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use wefti_host::{DirEntry, FileKind, Follow, Host, ReadRange, path::to_native};

use crate::PackageHints;

const MAX_PREFIXES: usize = 64;
const MAX_PACKAGE_DIRS: usize = 512;
const MAX_DIRECTORY_READS: usize = 4096;
const MAX_DIRECTORY_ENTRIES: usize = 8192;
const MAX_PACKAGES: usize = 2048;
const MAX_SCAN_TIME: Duration = Duration::from_secs(1);
const MAX_CACHE_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// A repeated completion uses the previous scan for this long.
const SCAN_LIFETIME: Duration = Duration::from_secs(30);

const LIBRARY_DIRS: [&str; 5] = ["lib", "lib64", "lib32", "libx32", "share"];

/// Package names and the config file of each one.
pub(crate) type Installed = BTreeMap<String, PathBuf>;

#[derive(Clone, PartialEq, Eq)]
struct Prefix {
    path: PathBuf,
    /// The prefix can hold one directory for each application (`<prefix>/<name>*/`).
    application_dirs: bool,
}

/// The locations that one scan reads.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct SearchInputs {
    package_dirs: Vec<(String, PathBuf)>,
    prefixes: Vec<Prefix>,
}

impl SearchInputs {
    fn prefix(&mut self, path: PathBuf, application_dirs: bool) {
        if path.is_absolute()
            && path.parent().is_some()
            && self.prefixes.len() < MAX_PREFIXES
            && !self.prefixes.iter().any(|prefix| prefix.path == path)
        {
            self.prefixes.push(Prefix {
                path,
                application_dirs,
            });
        }
    }
}

/// Add the package search entries of a `CMakeCache.txt` file to `hints`.
pub(crate) fn read_cache_hints(host: &dyn Host, build_dir: &Path, hints: &mut PackageHints) {
    let path = build_dir.join("CMakeCache.txt");
    let Some(bytes) = read_file(host, &path, MAX_CACHE_FILE_BYTES) else {
        return;
    };
    for line in String::from_utf8_lossy(&bytes).lines() {
        let line = line.trim_start();
        if line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some((name, _)) = key.rsplit_once(':') else {
            continue;
        };
        hints.add(name.trim_matches('"'), value.trim_end());
    }
}

fn read_file(host: &dyn Host, path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = host.metadata(path, Follow::Yes).ok()?;
    if meta.kind != FileKind::File || meta.len > limit {
        return None;
    }
    host.read(path, ReadRange::All { limit }).ok()
}

/// Select the search locations from the project hints and the host environment.
///
/// The order is the order of `find_package()`: `<Package>_DIR`, then
/// `CMAKE_PREFIX_PATH`, then `PATH`, then the system prefixes.
pub(crate) fn search_inputs(host: &dyn Host, hints: &PackageHints) -> SearchInputs {
    let mut inputs = SearchInputs::default();
    let mut seen = BTreeSet::new();
    for (name, dir) in &hints.package_dirs {
        let path = to_native(dir.as_bytes());
        if path.is_absolute()
            && inputs.package_dirs.len() < MAX_PACKAGE_DIRS
            && seen.insert((name.clone(), path.clone()))
        {
            inputs.package_dirs.push((name.clone(), path));
        }
    }
    for path in &hints.prefix_paths {
        inputs.prefix(to_native(path.as_bytes()), true);
    }
    let separator = if cfg!(windows) { b';' } else { b':' };
    let list = |key: &[u8]| {
        host.env_get(key)
            .map(|value| {
                value
                    .split(|&byte| byte == separator)
                    .filter(|part| !part.is_empty())
                    .map(to_native)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    for path in list(b"CMAKE_PREFIX_PATH") {
        inputs.prefix(path, true);
    }
    // `find_package()` uses the parent of each `bin` or `sbin` directory in `PATH`.
    for path in list(b"PATH") {
        let is_bin = path
            .file_name()
            .is_some_and(|name| name == "bin" || name == "sbin");
        let prefix = if is_bin {
            path.parent().map(Path::to_owned)
        } else {
            Some(path)
        };
        if let Some(prefix) = prefix {
            inputs.prefix(prefix, false);
        }
    }
    for key in [
        b"ProgramW6432".as_slice(),
        b"ProgramFiles",
        b"ProgramFiles(x86)",
    ] {
        if let Some(path) = host.env_get(key) {
            inputs.prefix(to_native(&path), true);
        }
    }
    for path in ["/opt/homebrew", "/usr/local", "/usr", "/opt/local", "/sw"] {
        inputs.prefix(PathBuf::from(path), false);
    }
    inputs
}

/// The result of the previous scan.
#[derive(Default)]
pub(crate) struct PackageCache {
    scan: Option<(SearchInputs, Duration, Arc<Installed>)>,
}

impl PackageCache {
    /// Forget the previous scan.
    pub(crate) fn clear(&mut self) {
        self.scan = None;
    }

    /// Get the installed packages. Scan again if the inputs changed or the scan is old.
    pub(crate) fn installed(&mut self, host: &dyn Host, inputs: SearchInputs) -> Arc<Installed> {
        let now = host.monotonic();
        if let Some((previous, time, installed)) = &self.scan
            && *previous == inputs
            && now.saturating_sub(*time) < SCAN_LIFETIME
        {
            return Arc::clone(installed);
        }
        let installed = Arc::new(scan(host, &inputs));
        self.scan = Some((inputs, now, Arc::clone(&installed)));
        installed
    }
}

/// Get the package name that a config file name declares.
fn config_name(file: &str) -> Option<&str> {
    file.strip_suffix("Config.cmake")
        .or_else(|| file.strip_suffix("-config.cmake"))
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.+".contains(&byte))
        })
}

/// `find_package()` reads `<name>*/` directories only if they start with the package name.
fn starts_with_name(directory: &str, name: &str) -> bool {
    directory
        .get(..name.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(name))
}

struct Entry {
    name: String,
    kind: FileKind,
}

impl Entry {
    fn may_be_directory(&self) -> bool {
        match self.kind {
            FileKind::Dir => true,
            // A symbolic link to a library file is not a directory.
            FileKind::Symlink => ![".so", ".dylib", ".a", ".tbd"]
                .iter()
                .any(|suffix| self.name.ends_with(suffix) || self.name.contains(".so.")),
            _ => false,
        }
    }

    fn is_cmake_dir(&self) -> bool {
        self.may_be_directory() && matches!(self.name.as_str(), "cmake" | "CMake")
    }
}

struct Scan<'a> {
    host: &'a dyn Host,
    start: Duration,
    reads_left: usize,
    found: Installed,
}

impl Scan<'_> {
    fn exhausted(&self) -> bool {
        self.reads_left == 0
            || self.found.len() >= MAX_PACKAGES
            || self.host.monotonic().saturating_sub(self.start) > MAX_SCAN_TIME
    }

    /// List a directory in name order. A missing directory has no entries.
    fn list(&mut self, dir: &Path) -> Vec<Entry> {
        if self.exhausted() {
            return Vec::new();
        }
        self.reads_left -= 1;
        let Ok((entries, _)) = self.host.read_dir_bounded(dir, MAX_DIRECTORY_ENTRIES) else {
            return Vec::new();
        };
        let mut entries: Vec<_> = entries
            .into_iter()
            .filter_map(|DirEntry { name, kind }| {
                let name = String::from_utf8(name.to_vec()).ok()?;
                Some(Entry { name, kind })
            })
            .collect();
        wefti_base::sort::sort_unstable_by_dyn(&mut entries, &mut |left, right| {
            left.name.cmp(&right.name)
        });
        entries
    }

    fn add(&mut self, name: &str, path: PathBuf) {
        if self.found.len() < MAX_PACKAGES {
            self.found.entry(name.to_owned()).or_insert(path);
        }
    }

    /// Add the config files of `dir` and return its entries.
    fn configs(&mut self, dir: &Path, accept: impl Fn(&str) -> bool) -> Vec<Entry> {
        let entries = self.list(dir);
        for entry in &entries {
            if entry.kind != FileKind::Dir
                && let Some(name) = config_name(&entry.name)
                && accept(name)
            {
                self.add(name, dir.join(&entry.name));
            }
        }
        entries
    }

    /// Read `<name>*/` and `<name>*/(cmake|CMake)/`. Return the entries of `<name>*/`.
    fn package_dir(&mut self, parent: &Path, directory: &str) -> Vec<Entry> {
        let dir = parent.join(directory);
        let accept = |name: &str| starts_with_name(directory, name);
        let entries = self.configs(&dir, accept);
        for entry in entries.iter().filter(|entry| entry.is_cmake_dir()) {
            self.configs(&dir.join(&entry.name), accept);
        }
        entries
    }

    /// Read `<dir>/cmake/<name>*/`.
    fn cmake_packages(&mut self, dir: &Path) {
        let root = dir.join("cmake");
        for entry in self.list(&root) {
            if entry.may_be_directory() {
                let accept = |name: &str| starts_with_name(&entry.name, name);
                self.configs(&root.join(&entry.name), accept);
            }
        }
    }

    fn library_dirs(&mut self, prefix: &Path) -> Vec<PathBuf> {
        let mut dirs: Vec<_> = LIBRARY_DIRS.iter().map(|dir| prefix.join(dir)).collect();
        // Debian multiarch directories, such as `lib/x86_64-linux-gnu`.
        let lib = prefix.join("lib");
        dirs.extend(
            self.list(&lib)
                .into_iter()
                .filter(|entry| entry.may_be_directory() && entry.name.contains("-linux-"))
                .map(|entry| lib.join(entry.name)),
        );
        dirs
    }
}

/// Scan the inputs. Read the most probable locations of every prefix first, so
/// that a scan limit removes only the less probable locations.
fn scan(host: &dyn Host, inputs: &SearchInputs) -> Installed {
    let mut scan = Scan {
        host,
        start: host.monotonic(),
        reads_left: MAX_DIRECTORY_READS,
        found: Installed::new(),
    };
    for (package, dir) in &inputs.package_dirs {
        for entry in scan.list(dir) {
            if entry.kind != FileKind::Dir
                && config_name(&entry.name).is_some_and(|name| name.eq_ignore_ascii_case(package))
            {
                scan.add(package, dir.join(&entry.name));
            }
        }
    }
    let mut library_dirs = Vec::new();
    for prefix in &inputs.prefixes {
        // Do not read the subdirectories of a prefix that does not exist.
        if !host
            .metadata(&prefix.path, Follow::Yes)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
        {
            continue;
        }
        for entry in scan.configs(&prefix.path, |_| true) {
            if entry.is_cmake_dir() {
                scan.configs(&prefix.path.join(entry.name), |_| true);
            }
        }
        let dirs = scan.library_dirs(&prefix.path);
        for dir in &dirs {
            scan.cmake_packages(dir);
        }
        library_dirs.extend(dirs);
    }
    for prefix in inputs.prefixes.iter().filter(|p| p.application_dirs) {
        for child in scan.list(&prefix.path) {
            if !child.may_be_directory() || LIBRARY_DIRS.contains(&child.name.as_str()) {
                continue;
            }
            let dir = prefix.path.join(&child.name);
            for entry in scan.package_dir(&prefix.path, &child.name) {
                if entry.may_be_directory() && LIBRARY_DIRS.contains(&entry.name.as_str()) {
                    scan.cmake_packages(&dir.join(entry.name));
                }
            }
        }
    }
    for dir in &library_dirs {
        for child in scan.list(dir) {
            if child.may_be_directory() && child.name != "cmake" {
                scan.package_dir(dir, &child.name);
            }
        }
    }
    scan.found
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use wefti_host::PureHost;

    use super::*;

    fn seed(host: &PureHost, path: &str) {
        host.seed_file(Path::new(path), b"").unwrap();
    }

    fn found(host: &PureHost, hints: &PackageHints) -> Vec<(String, String)> {
        scan(host, &search_inputs(host, hints))
            .into_iter()
            .map(|(name, path)| (name, path.display().to_string()))
            .collect()
    }

    #[test]
    fn finds_both_config_spellings_in_the_search_layouts() {
        let host = PureHost::default();
        for path in [
            "/deps/lib/cmake/Foo-1.2/FooConfig.cmake",
            "/deps/lib/cmake/Foo-1.2/FooConfigVersion.cmake",
            "/deps/share/bar/bar-config.cmake",
            "/deps/share/bar/bar-config-version.cmake",
            "/deps/lib64/Nested/cmake/NestedConfig.cmake",
            "/deps/lib/x86_64-linux-gnu/cmake/Arch/ArchConfig.cmake",
            "/deps/App/lib/cmake/App/AppConfig.cmake",
            // A directory name that does not start with the package name is not searched.
            "/deps/lib/cmake/Other/UnrelatedConfig.cmake",
            "/usr/local/lib/cmake/System/SystemConfig.cmake",
        ] {
            seed(&host, path);
        }
        host.env_set(b"CMAKE_PREFIX_PATH", Some(b"/absent:/deps"));
        let names: Vec<_> = found(&host, &PackageHints::default())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["App", "Arch", "Foo", "Nested", "System", "bar"]);
    }

    #[test]
    fn package_dir_has_priority_and_keeps_the_project_spelling() {
        let host = PureHost::default();
        seed(&host, "/direct/zed-config.cmake");
        seed(&host, "/deps/lib/cmake/zed/zed-config.cmake");
        seed(&host, "/work/build/ignored/OtherConfig.cmake");
        host.seed_file(
            Path::new("/work/build/CMakeCache.txt"),
            concat!(
                "# comment\n",
                "//help\n",
                "Zed_DIR:PATH=/direct\n",
                "Missing_DIR:PATH=Missing_DIR-NOTFOUND\n",
                "Demo_SOURCE_DIR:STATIC=/work/build/ignored\n",
                "CMAKE_PREFIX_PATH:STRING=/deps\n",
            )
            .as_bytes(),
        )
        .unwrap();
        let mut hints = PackageHints::default();
        read_cache_hints(&host, Path::new("/work/build"), &mut hints);
        assert_eq!(
            found(&host, &hints),
            [
                ("Zed".to_owned(), "/direct/zed-config.cmake".to_owned()),
                (
                    "zed".to_owned(),
                    "/deps/lib/cmake/zed/zed-config.cmake".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn stops_at_the_directory_read_limit() {
        let host = PureHost::default();
        for index in 0..MAX_DIRECTORY_READS + 64 {
            seed(
                &host,
                &format!("/deps/lib/cmake/p{index:05}/p{index:05}Config.cmake"),
            );
        }
        let mut hints = PackageHints::default();
        hints.add("CMAKE_PREFIX_PATH", "/deps");
        let count = found(&host, &hints).len();
        assert!(
            count > 0 && count <= MAX_PACKAGES.min(MAX_DIRECTORY_READS),
            "{count}"
        );
    }

    #[test]
    fn a_repeated_request_uses_the_previous_scan() {
        let host = PureHost::default();
        seed(&host, "/usr/lib/cmake/One/OneConfig.cmake");
        let mut cache = PackageCache::default();
        let inputs = search_inputs(&host, &PackageHints::default());
        let first = cache.installed(&host, inputs.clone());
        seed(&host, "/usr/lib/cmake/Two/TwoConfig.cmake");
        assert!(Arc::ptr_eq(&first, &cache.installed(&host, inputs.clone())));
        cache.clear();
        assert_eq!(cache.installed(&host, inputs).len(), 2);
    }
}

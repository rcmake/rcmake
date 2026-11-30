//! Select the build directory and cache that the evaluated language server uses.

use std::path::{Path, PathBuf};

use rcmake_host::{FileKind, Follow, Host, path::to_native};
use rcmake_language_tools::config::LspConfig;
use rcmake_model::Cache;
use rcmake_presets::{EnvSnapshot, PresetKind};

use crate::settings::LspSettings;

/// Directory name of the private build directory used when no build directory is found.
pub const FALLBACK_BUILD_DIR: &str = ".rcmake-lsp";

/// Maximum number of `out/build/*` and `cmake-build-*` candidates that discovery checks.
const MAX_CANDIDATES: usize = 64;

/// The rule that selected a build directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildSource {
    /// The client setting `buildDirectory` or `configurePreset`.
    ClientSetting,
    /// The `[lsp]` table of the workspace `.rcmake.toml` file.
    WorkspaceConfig,
    /// A configure preset from `CMakePresets.json` or `CMakeUserPresets.json`.
    Preset(String),
    /// A configured build directory below the workspace root.
    Discovered,
    /// The private fallback directory with an empty cache.
    Fallback,
}

/// Build directory, cache, and options for one workspace root.
#[derive(Clone, Debug)]
pub struct BuildContext {
    /// Workspace root (the top-level source directory) of the evaluator.
    pub root: PathBuf,
    /// Absolute build directory.
    pub build_dir: PathBuf,
    /// Entries read from `<build_dir>/CMakeCache.txt`. Empty if the file does not exist.
    pub cache: Cache,
    /// The rule that selected the build directory.
    pub source: BuildSource,
    /// The cache exists and its `CMAKE_HOME_DIRECTORY` is the workspace root.
    pub configured: bool,
    /// Dim inactive `if()` branches.
    pub dim_inactive_branches: bool,
    /// Explicit `compile_commands.json` synchronization setting, if any.
    pub sync_compile_commands: Option<bool>,
}

impl PartialEq for BuildContext {
    fn eq(&self, other: &Self) -> bool {
        self.same_request(other)
            && self.dim_inactive_branches == other.dim_inactive_branches
            && self.sync_compile_commands == other.sync_compile_commands
    }
}

impl BuildContext {
    /// Select a build directory for `root` and read its cache.
    ///
    /// The rules, in priority order:
    /// 1. the client settings `buildDirectory` and `configurePreset`,
    /// 2. the `[lsp]` table of `.rcmake.toml` (`build_dir` and `preset`),
    /// 3. a configure preset whose `binaryDir` contains `CMakeCache.txt`, or the
    ///    only visible configure preset,
    /// 4. a configured `build`, `out/build/*`, or `cmake-build-*` directory whose
    ///    cache names `root` as `CMAKE_HOME_DIRECTORY` (the newest cache wins),
    /// 5. `<root>/.rcmake-lsp` with an empty cache.
    #[must_use]
    pub fn discover(
        host: &dyn Host,
        root: &Path,
        settings: &LspSettings,
        config: &LspConfig,
    ) -> Self {
        let (build_dir, source) = select(host, root, settings, config)
            .unwrap_or_else(|| (root.join(FALLBACK_BUILD_DIR), BuildSource::Fallback));
        let cache = if source == BuildSource::Fallback {
            Cache::default()
        } else {
            rcmake_api::load_cache(host, &build_dir).unwrap_or_default()
        };
        let configured = source != BuildSource::Fallback && home_matches(host, &cache, root);
        Self {
            root: root.to_path_buf(),
            build_dir,
            cache,
            source,
            configured,
            dim_inactive_branches: settings
                .dim_inactive_branches
                .or(config.dim_inactive_branches)
                .unwrap_or(true),
            sync_compile_commands: settings
                .sync_compile_commands_on_save
                .or(config.sync_compile_commands),
        }
    }

    /// Return whether a save can write `<build_dir>/compile_commands.json`.
    ///
    /// The build directory must be configured for this workspace and the
    /// setting must not be `false`. The cache must turn on
    /// `CMAKE_EXPORT_COMPILE_COMMANDS`, the file must already exist, or the
    /// setting must be `true`.
    #[must_use]
    pub fn compile_commands_eligible(&self, host: &dyn Host) -> bool {
        if !self.configured || self.sync_compile_commands == Some(false) {
            return false;
        }
        self.sync_compile_commands == Some(true)
            || self
                .cache
                .get(b"CMAKE_EXPORT_COMPILE_COMMANDS")
                .is_some_and(|entry| rcmake_base::truth::is_on(&entry.value))
            || is_file(host, &self.build_dir.join("compile_commands.json"))
    }

    /// Return whether both contexts give the evaluator the same configure request.
    ///
    /// The request uses the root, the build directory, the selection rule,
    /// the configured state, and the cache. Editor-only options such as
    /// [Self::dim_inactive_branches] do not change the request.
    #[must_use]
    pub fn same_request(&self, other: &Self) -> bool {
        self.root == other.root
            && self.build_dir == other.build_dir
            && self.source == other.source
            && self.configured == other.configured
            && self.cache == other.cache
    }

    /// Check the build directory again on disk before a write into it.
    ///
    /// Return `true` only if the build directory is a directory and not a
    /// symbolic link, and its current `CMakeCache.txt` still names
    /// [Self::root] as `CMAKE_HOME_DIRECTORY`.
    #[must_use]
    pub fn still_configured(&self, host: &dyn Host) -> bool {
        host.metadata(&self.build_dir, Follow::No)
            .is_ok_and(|meta| meta.kind == FileKind::Dir)
            && rcmake_api::load_cache(host, &self.build_dir)
                .is_ok_and(|cache| home_matches(host, &cache, &self.root))
    }
}

fn select(
    host: &dyn Host,
    root: &Path,
    settings: &LspSettings,
    config: &LspConfig,
) -> Option<(PathBuf, BuildSource)> {
    let named = |dir: &Option<String>, preset: &Option<String>, source: BuildSource| {
        if let Some(dir) = dir {
            return Some((absolute(root, dir), source));
        }
        let preset = preset.as_deref()?;
        preset_dir(host, root, preset).map(|dir| (dir, source))
    };
    if let Some(found) = named(
        &settings.build_directory,
        &settings.configure_preset,
        BuildSource::ClientSetting,
    ) {
        return Some(found);
    }
    if let Some(found) = named(
        &config.build_dir,
        &config.preset,
        BuildSource::WorkspaceConfig,
    ) {
        return Some(found);
    }
    if let Some(found) = presets(host, root) {
        return Some(found);
    }
    discovered(host, root).map(|dir| (dir, BuildSource::Discovered))
}

fn absolute(root: &Path, dir: &str) -> PathBuf {
    let native = to_native(dir.as_bytes());
    if native.has_root() {
        native
    } else {
        root.join(native)
    }
}

fn preset_dir(host: &dyn Host, root: &Path, name: &str) -> Option<PathBuf> {
    let presets = rcmake_presets::load(root, host).ok()?;
    let env = EnvSnapshot::from_host(host);
    let preset = presets
        .resolve(PresetKind::Configure, name.as_bytes(), &env)
        .ok()?;
    let dir = preset.binary_dir.filter(|dir| !dir.is_empty())?;
    Some(absolute(root, &String::from_utf8_lossy(&dir)))
}

fn presets(host: &dyn Host, root: &Path) -> Option<(PathBuf, BuildSource)> {
    let presets = rcmake_presets::load(root, host).ok()?;
    let env = EnvSnapshot::from_host(host);
    let visible = presets.list_visible(PresetKind::Configure, &env);
    let mut candidates = Vec::new();
    for summary in visible.iter().take(MAX_CANDIDATES) {
        let Ok(preset) = presets.resolve(PresetKind::Configure, &summary.name, &env) else {
            continue;
        };
        let Some(dir) = preset.binary_dir.filter(|dir| !dir.is_empty()) else {
            continue;
        };
        let name = String::from_utf8_lossy(&summary.name).into_owned();
        candidates.push((absolute(root, &String::from_utf8_lossy(&dir)), name));
    }
    let configured = candidates
        .iter()
        .filter_map(|(dir, name)| {
            let stamp = host
                .metadata(&dir.join("CMakeCache.txt"), Follow::Yes)
                .ok()
                .filter(|meta| meta.kind == FileKind::File)?
                .mtime;
            Some((stamp, dir, name))
        })
        .max_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(left.1)));
    if let Some((_, dir, name)) = configured {
        return Some((dir.clone(), BuildSource::Preset(name.clone())));
    }
    match candidates.as_slice() {
        [(dir, name)] => Some((dir.clone(), BuildSource::Preset(name.clone()))),
        _ => None,
    }
}

fn discovered(host: &dyn Host, root: &Path) -> Option<PathBuf> {
    let mut candidates = vec![root.join("build")];
    let children = |dir: &Path, prefix: &str| -> Vec<PathBuf> {
        host.read_dir_bounded(dir, MAX_CANDIDATES * 4)
            .map(|(entries, _)| entries)
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                entry.kind == FileKind::Dir && entry.name.starts_with(prefix.as_bytes())
            })
            .take(MAX_CANDIDATES)
            .map(|entry| dir.join(to_native(&entry.name)))
            .collect()
    };
    candidates.extend(children(&root.join("out/build"), ""));
    candidates.extend(children(root, "cmake-build-"));
    candidates
        .into_iter()
        .filter_map(|dir| {
            let stamp = host
                .metadata(&dir.join("CMakeCache.txt"), Follow::Yes)
                .ok()
                .filter(|meta| meta.kind == FileKind::File)?
                .mtime;
            let cache = rcmake_api::load_cache(host, &dir).ok()?;
            home_matches(host, &cache, root).then_some((stamp, dir))
        })
        .max_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)))
        .map(|(_, dir)| dir)
}

fn home_matches(host: &dyn Host, cache: &Cache, root: &Path) -> bool {
    let Some(home) = cache
        .get(b"CMAKE_HOME_DIRECTORY")
        .filter(|entry| !entry.value.is_empty())
    else {
        return false;
    };
    let home = to_native(&home.value);
    if home == root {
        return true;
    }
    match (host.canonicalize(&home), host.canonicalize(root)) {
        (Ok(home), Ok(root)) => home == root,
        _ => false,
    }
}

fn is_file(host: &dyn Host, path: &Path) -> bool {
    host.metadata(path, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
}

#[cfg(test)]
mod tests {
    use rcmake_host::{PureHost, WriteMode};

    use super::*;

    fn host() -> (PureHost, PathBuf) {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        (PureHost::new(root.clone(), root.join("bin/rcmake")), root)
    }

    fn configure(host: &PureHost, dir: &Path, home: &Path) {
        let text = format!(
            "CMAKE_HOME_DIRECTORY:INTERNAL={}\nCMAKE_BUILD_TYPE:STRING=Debug\n",
            rcmake_host::path::from_native_cmake(home)
        );
        let _ = host.create_dir_all(dir);
        let _ = host.write(
            &dir.join("CMakeCache.txt"),
            text.as_bytes(),
            WriteMode::Truncate,
        );
    }

    #[test]
    fn falls_back_to_the_private_directory() {
        let (host, root) = host();
        let context =
            BuildContext::discover(&host, &root, &LspSettings::default(), &LspConfig::default());
        assert_eq!(context.source, BuildSource::Fallback);
        assert_eq!(context.build_dir, root.join(FALLBACK_BUILD_DIR));
        assert!(!context.configured);
        assert!(context.dim_inactive_branches);
    }

    #[test]
    fn applies_the_priority_order() {
        let (host, root) = host();
        let other = root.join("elsewhere");
        configure(&host, &root.join("build"), &root);
        configure(&host, &root.join("cmake-build-debug"), &other);
        let none = LspSettings::default();
        let empty = LspConfig::default();
        let context = BuildContext::discover(&host, &root, &none, &empty);
        assert_eq!(context.source, BuildSource::Discovered);
        assert_eq!(context.build_dir, root.join("build"));
        assert!(context.configured);
        assert_eq!(
            context
                .cache
                .get(b"CMAKE_BUILD_TYPE")
                .map(|entry| entry.value.as_slice()),
            Some(b"Debug".as_slice())
        );

        let _ = host.write(
            &root.join("CMakePresets.json"),
            br#"{"version": 3, "configurePresets": [{"name": "dev", "binaryDir": "${sourceDir}/out/dev"}]}"#,
            WriteMode::Truncate,
        );
        let context = BuildContext::discover(&host, &root, &none, &empty);
        assert_eq!(context.source, BuildSource::Preset("dev".into()));
        assert_eq!(context.build_dir, root.join("out/dev"));
        assert!(!context.configured);

        let config = LspConfig {
            build_dir: Some("from-config".into()),
            dim_inactive_branches: Some(false),
            ..LspConfig::default()
        };
        let context = BuildContext::discover(&host, &root, &none, &config);
        assert_eq!(context.source, BuildSource::WorkspaceConfig);
        assert_eq!(context.build_dir, root.join("from-config"));
        assert!(!context.dim_inactive_branches);

        let client = LspSettings {
            build_directory: Some("build".into()),
            dim_inactive_branches: Some(true),
            ..LspSettings::default()
        };
        let context = BuildContext::discover(&host, &root, &client, &config);
        assert_eq!(context.source, BuildSource::ClientSetting);
        assert_eq!(context.build_dir, root.join("build"));
        assert!(context.configured);
        assert!(context.dim_inactive_branches);

        let client = LspSettings {
            configure_preset: Some("dev".into()),
            ..LspSettings::default()
        };
        let context = BuildContext::discover(&host, &root, &client, &config);
        assert_eq!(context.source, BuildSource::ClientSetting);
        assert_eq!(context.build_dir, root.join("out/dev"));
    }

    #[test]
    fn checks_compile_commands_eligibility() {
        let (host, root) = host();
        configure(&host, &root.join("build"), &root);
        let mut context =
            BuildContext::discover(&host, &root, &LspSettings::default(), &LspConfig::default());
        assert!(!context.compile_commands_eligible(&host));
        let _ = host.write(
            &root.join("build/compile_commands.json"),
            b"[]",
            WriteMode::Truncate,
        );
        assert!(context.compile_commands_eligible(&host));
        context.sync_compile_commands = Some(false);
        assert!(!context.compile_commands_eligible(&host));
        context.configured = false;
        context.sync_compile_commands = Some(true);
        assert!(!context.compile_commands_eligible(&host));
    }

    #[test]
    fn checks_the_live_cache_and_refuses_a_linked_build_directory() {
        let (host, root) = host();
        configure(&host, &root.join("build"), &root);
        let context =
            BuildContext::discover(&host, &root, &LspSettings::default(), &LspConfig::default());
        assert!(context.still_configured(&host));
        configure(&host, &root.join("build"), &root.join("elsewhere"));
        assert!(!context.still_configured(&host));

        configure(&host, &root.join("real"), &root);
        let _ = host.symlink(&root.join("real"), &root.join("linked"));
        let linked = LspSettings {
            build_directory: Some("linked".into()),
            ..LspSettings::default()
        };
        let context = BuildContext::discover(&host, &root, &linked, &LspConfig::default());
        assert!(context.configured);
        assert!(!context.still_configured(&host));
    }

    #[test]
    fn editor_options_do_not_change_the_request() {
        let (host, root) = host();
        let context =
            BuildContext::discover(&host, &root, &LspSettings::default(), &LspConfig::default());
        let mut toggled = context.clone();
        toggled.dim_inactive_branches = !context.dim_inactive_branches;
        toggled.sync_compile_commands = Some(false);
        assert!(context.same_request(&toggled));
        assert_ne!(context, toggled);
        toggled.build_dir = root.join("other");
        assert!(!context.same_request(&toggled));
    }
}

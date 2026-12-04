use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use wefti_archive::{PortableLimits, PortableName, read_portable_checked, write_portable};
use wefti_base::BString;
use wefti_eval::ProbeCacheMode;
use wefti_host::{
    FileKind, Follow, Host, HostError, HostResult, ReadRange, Stream, WriteMode,
    discover_cmake_root, path,
};
use wefti_store::remote::{
    CacheEntryKind, CacheManifest, GhaCacheKey, ManifestEntry, PackRestore, RemoteAccess,
    RemoteBackend, RemoteCacheConfig, RemoteError, RemoteStoreClient, RemoteTransportMode,
    decode_entry, export_entry,
};
use wefti_store::{
    ArchiveLimits, Digest, Domain, EntryBudget, ImportError, ImportReport, ImportTrust, KeyHasher,
    ProbeBundle, Store, StoreConfig, StoreMode, ensure_private_dir, verify_private_dir,
};

use crate::{configure::speed, options::Options, persona::Persona};

fn open(host: &dyn Host) -> HostResult<Store<'_>> {
    let mut config = StoreConfig::from_host(host);
    if let Some(root) = host
        .env_get(b"WEFTI_PROBE_CACHE_DIR")
        .filter(|value| !value.is_empty())
    {
        config.root = host.initial_cwd().join(path::to_native(&root));
        // A Windows path such as `\cache` has a root but no drive prefix. It names
        // a directory on the current drive, so it is a fixed location too.
        if config.root.has_root() {
            config.mode = StoreMode::ReadWrite;
        }
    }
    Store::new(host, config)
}

const CACHE_USAGE: &str = "Usage: wefti cache [status|dir|clear|remote|pull|push|export <file>|import <file> [--sha256 <hex>]]\n";

const CACHE_HELP: &str = "\
Usage: wefti cache [status|dir|clear|remote|pull|push|export <file>|import <file> [--sha256 <hex>]]
  status  Show cache size, entry counts, and remote settings (default).
  dir     Print the cache directory.
  clear   Remove cache entries and blobs.
  remote  Show remote settings and test the connection.
  pull    Restore a pack from the remote cache.
  push    Save a pack to the remote cache.
  export  Write the probe entries to a portable archive.
  import  Read probe entries from a portable archive.
Put -- before a file name that starts with -.
";

const CACHE_ENV_HELP: &str = "\
Set WEFTI_CACHE_DIR to select the cache directory.
Set WEFTI_PROBE_CACHE_DIR to use another probe cache directory. It has priority.
";

/// Return the help text of `action`, or `None` for an unknown action.
fn action_help(action: Option<&[u8]>) -> Option<&'static str> {
    Some(match action {
        None => CACHE_HELP,
        Some(b"status") => {
            "Usage: wefti cache status\nShow cache size, entry counts, and remote settings.\n"
        }
        Some(b"dir") => "Usage: wefti cache dir\nPrint the cache directory.\n",
        Some(b"clear") => "Usage: wefti cache clear\nRemove cache entries and blobs.\n",
        Some(b"remote") => {
            "Usage: wefti cache remote\nShow remote settings and test the connection.\n"
        }
        Some(b"pull") => "Usage: wefti cache pull\nRestore a pack and verify its entries.\n",
        Some(b"push") => {
            "Usage: wefti cache push\nSave verified probe and configure entries to a remote pack.\n"
        }
        Some(b"export") => {
            "\
Usage: wefti cache export [--] <file>
Write the probe entries and their blobs to a gzip tar archive.
The archive contains compiler paths, arguments, and captured compiler output.
"
        }
        Some(b"import") => {
            "\
Usage: wefti cache import [--sha256 <hex>] [--] <file>
Read probe entries from an archive made by wefti cache export.
With a matching --sha256 digest, the entries are used directly.
Without it, the entries are kept as candidates and are not used for cache hits.
"
        }
        Some(_) => return None,
    })
}

/// Write a usage error with its reason and return exit code 2.
fn usage_error(host: &dyn Host, command: &str, reason: &str, usage: &str) -> i32 {
    host.write_out(
        Stream::Stderr,
        format!("wefti {command}: {reason}\n{usage}").as_bytes(),
    );
    2
}

/// Return whether a help flag appears before the first `--`.
fn asks_for_help(args: &[BString]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_slice() != b"--")
        .any(|arg| is_help(arg))
}

pub(crate) fn cache(args: &[BString], host: &dyn Host) -> i32 {
    if asks_for_help(args) {
        let action = args
            .first()
            .filter(|arg| !is_help(arg))
            .map(|arg| arg.as_slice());
        let Some(help) = action_help(action) else {
            let reason = format!(
                "Unknown action {}.",
                String::from_utf8_lossy(action.unwrap_or_default())
            );
            return usage_error(host, "cache", &reason, CACHE_USAGE);
        };
        host.write_out(Stream::Stdout, help.as_bytes());
        host.write_out(Stream::Stdout, CACHE_ENV_HELP.as_bytes());
        return 0;
    }
    let action = match Action::parse(args) {
        Ok(action) => action,
        Err(reason) => return usage_error(host, "cache", &reason, CACHE_USAGE),
    };
    if matches!(action, Action::Remote) {
        return show_remote(host);
    }
    if matches!(action, Action::Pull | Action::Push) && is_offline(host) {
        host.write_out(
            Stream::Stderr,
            format!("wefti cache: {OFFLINE}\n").as_bytes(),
        );
        return 1;
    }
    let result = open(host).and_then(|store| {
        let root = store.root();
        if root.as_os_str().is_empty() {
            return Ok(Err("No cache directory is configured.".to_owned()));
        }
        let shown = path::from_native_cmake(root);
        Ok(match action {
            Action::Dir => Ok(format!("{shown}\n")),
            Action::Clear => {
                let report = store.clear()?;
                Ok(format!(
                    "Removed {} entries and {} blobs. Reclaimed {} bytes.\n",
                    report.entries_removed, report.blobs_removed, report.bytes_removed
                ))
            }
            Action::Status => {
                let mut text = format!("Cache directory: {shown}\n{}", inventory(&store)?);
                let settings = RemoteCacheConfig::from_host(host);
                text.push_str(&remote_settings(host, &settings));
                append_remote_history(host, root, &mut text);
                Ok(text)
            }
            Action::Pull => pull(host, &store),
            Action::Push => push(host, &store),
            Action::Remote => Ok(String::new()),
            Action::Export(file) => export(host, &store, file),
            Action::Import { file, sha256 } => import(host, &store, file, sha256),
        })
    });
    match result {
        Ok(Ok(text)) => {
            host.write_out(Stream::Stdout, text.as_bytes());
            0
        }
        Ok(Err(message)) => {
            host.write_out(
                Stream::Stderr,
                format!("wefti cache: {message}\n").as_bytes(),
            );
            1
        }
        Err(error) => {
            host.write_out(Stream::Stderr, format!("wefti cache: {error}\n").as_bytes());
            1
        }
    }
}

enum Action<'a> {
    Status,
    Dir,
    Clear,
    Remote,
    Pull,
    Push,
    Export(&'a [u8]),
    Import {
        file: &'a [u8],
        sha256: Option<&'a [u8]>,
    },
}

impl<'a> Action<'a> {
    /// Parse the action and its operands. Return the reason for a usage error.
    fn parse(args: &'a [BString]) -> Result<Self, String> {
        let Some((action, rest)) = args.split_first() else {
            return Ok(Self::Status);
        };
        let simple = |parsed: Self| {
            if rest.is_empty() {
                Ok(parsed)
            } else {
                Err(format!(
                    "{} takes no arguments.",
                    String::from_utf8_lossy(action)
                ))
            }
        };
        match action.as_slice() {
            b"status" => simple(Self::Status),
            b"dir" => simple(Self::Dir),
            b"clear" => simple(Self::Clear),
            b"remote" => simple(Self::Remote),
            b"pull" => simple(Self::Pull),
            b"push" => simple(Self::Push),
            b"export" => {
                let mut parsed = Operands::default();
                parsed.parse(rest, false)?;
                Ok(Self::Export(
                    parsed.file.ok_or("export needs a file name.")?,
                ))
            }
            b"import" => {
                let mut parsed = Operands::default();
                parsed.parse(rest, true)?;
                Ok(Self::Import {
                    file: parsed.file.ok_or("import needs a file name.")?,
                    sha256: parsed.sha256,
                })
            }
            other => Err(format!(
                "Unknown action {}.",
                String::from_utf8_lossy(other)
            )),
        }
    }
}

/// File and digest operands of `export` and `import`.
#[derive(Default)]
struct Operands<'a> {
    file: Option<&'a [u8]>,
    sha256: Option<&'a [u8]>,
}

impl<'a> Operands<'a> {
    /// Read `args`. A value that starts with `-` is a file only after `--`, so an
    /// option is never written as a file.
    fn parse(&mut self, args: &'a [BString], digest: bool) -> Result<(), String> {
        let mut args = args.iter();
        let mut options = true;
        while let Some(arg) = args.next() {
            let arg = arg.as_slice();
            if options && arg == b"--" {
                options = false;
                continue;
            }
            if options && digest && arg == b"--sha256" {
                let value = args.next().map(|arg| arg.as_slice());
                self.digest(value.filter(|value| !value.starts_with(b"-")))?;
            } else if options && digest && arg.starts_with(b"--sha256=") {
                self.digest(arg.strip_prefix(b"--sha256="))?;
            } else if options && arg.starts_with(b"-") {
                return Err(format!(
                    "Unknown option {}. Put -- before a file name that starts with -.",
                    String::from_utf8_lossy(arg)
                ));
            } else if arg.is_empty() {
                return Err("The file name is empty.".into());
            } else if self.file.is_some() {
                return Err("Give one file name.".into());
            } else {
                self.file = Some(arg);
            }
        }
        Ok(())
    }

    fn digest(&mut self, value: Option<&'a [u8]>) -> Result<(), String> {
        if self.sha256.is_some() {
            return Err("Give --sha256 once.".into());
        }
        self.sha256 = Some(
            value
                .filter(|value| !value.is_empty())
                .ok_or("--sha256 needs a value.")?,
        );
        Ok(())
    }
}

/// The archive limits of `wefti cache export` and `wefti cache import`.
const LIMITS: ArchiveLimits = ArchiveLimits::DEFAULT;

/// The archive reader and writer form of [`LIMITS`].
fn portable_limits(limits: &ArchiveLimits) -> PortableLimits {
    PortableLimits {
        archive_bytes: limits.archive_bytes,
        tar_bytes: limits.tar_bytes,
        member_bytes: limits.member_bytes,
        manifest_bytes: limits.manifest_bytes,
        total_bytes: limits.total_bytes,
        members: limits.members,
    }
}

/// Read an archive and collect its members into a bundle.
///
/// Each entry is charged against the shared decoded entry budget as soon as the
/// reader reaches it, before any entry is decompressed.
fn read_bundle(archive: &[u8], limits: &ArchiveLimits) -> Result<ProbeBundle, String> {
    let mut entries = EntryBudget::new(limits);
    let mut charge = |member: &wefti_archive::PortableMember| match member.name {
        PortableName::Entry(_) => entries
            .charge(&member.data)
            .map(drop)
            .map_err(|error| error.to_string()),
        _ => Ok(()),
    };
    let members = read_portable_checked(archive, &portable_limits(limits), &mut charge)
        .map_err(|error| format!("Invalid archive: {error} Nothing was imported."))?;
    let mut bundle = ProbeBundle::default();
    for member in members {
        match member.name {
            PortableName::Manifest => bundle.manifest = member.data,
            PortableName::Entry(key) => {
                bundle.entries.insert(Digest::from_bytes(key), member.data);
            }
            PortableName::Blob(digest) => {
                bundle.blobs.insert(Digest::from_bytes(digest), member.data);
            }
        }
    }
    Ok(bundle)
}

/// Write the verified probe entries of `store` to a portable archive at `file`.
///
/// The archive must pass the same checks as `wefti cache import` before it
/// replaces the destination. It is written to a temporary file in the
/// destination directory and renamed after it is complete.
fn export(host: &dyn Host, store: &Store<'_>, file: &[u8]) -> Result<String, String> {
    let destination = host.initial_cwd().join(path::to_native(file));
    let (Some(parent), Some(name)) = (destination.parent(), destination.file_name()) else {
        return Err("The export destination must name a file.".into());
    };
    let parent = host
        .canonicalize(parent)
        .map_err(|_| format!("The directory {} does not exist.", parent.display()))?;
    if parent.starts_with(store.root()) {
        return Err("Choose an export destination outside the cache directory.".into());
    }
    let destination = parent.join(name);
    if host
        .metadata(&destination, Follow::No)
        .is_ok_and(|meta| meta.kind != FileKind::File)
    {
        return Err(format!(
            "{} exists and is not a regular file.",
            destination.display()
        ));
    }
    let export = store
        .export_probes(&LIMITS)
        .map_err(|error| error.to_string())?;
    let manifest = export
        .manifest
        .to_json()
        .map_err(|error| error.to_string())?;
    let mut members = vec![(PortableName::Manifest, manifest.as_slice())];
    members.extend(
        export
            .entries
            .iter()
            .map(|(key, frame)| (PortableName::Entry(*key.as_bytes()), frame.as_slice())),
    );
    members.extend(
        export
            .blobs
            .iter()
            .map(|(digest, frame)| (PortableName::Blob(*digest.as_bytes()), frame.as_slice())),
    );
    let archive = write_portable(&members, &portable_limits(&LIMITS))
        .map_err(|error| format!("{error} Nothing was exported."))?;
    read_bundle(&archive, &LIMITS)
        .and_then(|bundle| bundle.check(&LIMITS).map_err(|error| error.to_string()))
        .map_err(|error| {
            format!("The archive does not pass the import checks: {error} Nothing was exported.")
        })?;
    replace_file(host, &destination, &archive).map_err(|error| error.to_string())?;
    let mut text = format!(
        "Exported {} probe entries and {} blobs to {}.\nSHA-256: {}\n",
        export.entries.len(),
        export.blobs.len(),
        path::from_native_cmake(&destination),
        Digest::hash(&archive)
    );
    let skipped = export.skipped;
    if skipped.total() > 0 {
        text.push_str(&format!(
            "Skipped {} entries: {} stale, {} invalid, {} with missing blobs, {} over the size limit.\n",
            skipped.total(),
            skipped.stale,
            skipped.invalid,
            skipped.missing_blob,
            skipped.over_budget
        ));
    }
    Ok(text)
}

/// Check a portable archive and import its probe entries into `store`.
fn import(
    host: &dyn Host,
    store: &Store<'_>,
    file: &[u8],
    sha256: Option<&[u8]>,
) -> Result<String, String> {
    let expected = match sha256 {
        None => None,
        Some(hex) => Some(
            std::str::from_utf8(hex)
                .ok()
                .and_then(Digest::from_hex)
                .ok_or("--sha256 needs 64 hexadecimal digits.")?,
        ),
    };
    let source = host.initial_cwd().join(path::to_native(file));
    let limits = portable_limits(&LIMITS);
    let meta = host
        .metadata(&source, Follow::Yes)
        .map_err(|error| error.to_string())?;
    if meta.kind != FileKind::File {
        return Err(format!("{} is not a regular file.", source.display()));
    }
    if meta.len > limits.archive_bytes {
        return Err(format!(
            "The archive exceeds {} bytes.",
            limits.archive_bytes
        ));
    }
    // Check and parse one private copy, so a concurrent change cannot alter it.
    let archive = host
        .read(
            &source,
            ReadRange::All {
                limit: limits.archive_bytes,
            },
        )
        .map_err(|error| error.to_string())?;
    let actual = Digest::hash(&archive);
    let trust = match expected {
        Some(expected) if expected != actual => {
            return Err(format!(
                "The archive SHA-256 is {actual}, but --sha256 is {expected}. Nothing was imported."
            ));
        }
        Some(_) => ImportTrust::Trusted,
        None => ImportTrust::Untrusted,
    };
    let bundle = read_bundle(&archive, &LIMITS)?;
    let shown = path::from_native_cmake(&source);
    let report = store
        .import_probes(&bundle, trust, &LIMITS)
        .map_err(|error| match error {
            ImportError::Invalid(reason) => {
                format!("Invalid archive: {reason} Nothing was imported.")
            }
            ImportError::Store { error, completed } => format!(
                "{}The import stopped: {error}\nRun the same import again to finish it.",
                import_counts(&completed, &shown)
            ),
        })?;
    let mut text = import_counts(&report, &shown);
    if trust == ImportTrust::Untrusted && report.staged > 0 {
        text.push_str(
            "No --sha256 digest was given. Staged entries are not used for cache hits. \
             They can restore missing blobs of matching local entries.\n",
        );
    }
    Ok(text)
}

/// Replace `file` with `bytes` through a new temporary file in the same directory.
///
/// The temporary file gets a unique name and is created exclusively, so an existing
/// path or link is never opened. On failure, only that temporary file is removed.
pub(crate) fn replace_file(host: &dyn Host, file: &Path, bytes: &[u8]) -> HostResult<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Err(HostError::unsupported("The destination must name a file."));
    };
    let pid = host.system().pid;
    let mut last = None;
    for _ in 0..16 {
        let now = host.now();
        let temp = dir.join(format!(
            ".{}.{pid}.{}{:09}.{}.tmp",
            name.to_string_lossy(),
            now.secs,
            now.nanos,
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match host.write(&temp, bytes, WriteMode::CreateNew) {
            Ok(()) => {}
            Err(error) if error.kind == std::io::ErrorKind::AlreadyExists => {
                last = Some(error);
                continue;
            }
            Err(error) => {
                let _ = host.remove_file(&temp);
                return Err(error);
            }
        }
        return host.rename(&temp, file).inspect_err(|_| {
            let _ = host.remove_file(&temp);
        });
    }
    Err(last.unwrap_or_else(|| HostError::unsupported("No temporary file name is free.")))
}

fn import_counts(report: &ImportReport, source: &BString) -> String {
    format!(
        "Imported {} probe entries and {} blobs from {source}.\nUnchanged: {}. Recovered: {}. Staged: {}. Conflicts: {}.\n",
        report.entries_published,
        report.blobs_published,
        report.unchanged,
        report.recovered,
        report.staged,
        report.conflicts
    )
}

fn is_help(flag: &[u8]) -> bool {
    matches!(flag, b"-h" | b"--help")
}

fn inventory(store: &Store<'_>) -> HostResult<String> {
    let stats = store.stats()?;
    let mut text = format!(
        "Size: {} bytes\nEntries: {}\nBlobs: {}\n",
        stats.bytes, stats.entries, stats.blobs
    );
    if stats.candidates > 0 {
        text.push_str(&format!("Import candidates: {}\n", stats.candidates));
    }
    Ok(text)
}

const OFFLINE: &str = "Remote cache access is disabled by WEFTI_OFFLINE or WEFTI_FETCH_OFFLINE.";
const NO_REMOTE: &str = "No remote cache is configured.";
const READ_ONLY: &str = "Remote cache writes are disabled.";
const LAST_PULL: &str = "remote-pull-v1";
const LAST_PUSH: &str = "remote-push-v1";

fn is_offline(host: &dyn Host) -> bool {
    [b"WEFTI_OFFLINE".as_slice(), b"WEFTI_FETCH_OFFLINE"]
        .iter()
        .any(|key| host.env_get(key).is_some_and(|value| value == "1"))
}

fn can_save(config: &RemoteCacheConfig) -> bool {
    config.access == RemoteAccess::ReadWrite && config.export_captured_output
}

fn remote_settings(
    host: &dyn Host,
    config: &Result<Option<RemoteCacheConfig>, RemoteError>,
) -> String {
    let mut output = String::from("remote:\n");
    match config {
        Ok(Some(config)) => {
            let diagnostic = config.diagnostic();
            let backend = match diagnostic.backend {
                RemoteBackend::GitHubActions => "gha",
                backend => backend.as_str(),
            };
            let access = if can_save(config) {
                "read-write"
            } else {
                "read-only"
            };
            let _ = writeln!(
                output,
                "  backend: {}\n  endpoint: {}\n  trust: {}\n  mode: {}\n  access: {access}",
                backend,
                diagnostic.endpoint_host,
                diagnostic.trust.as_str(),
                diagnostic.mode.as_str(),
            );
        }
        Ok(None) => output.push_str("  backend: off\n"),
        Err(error) => {
            let _ = writeln!(output, "  configuration error: {error}");
        }
    }
    let _ = writeln!(
        output,
        "  offline: {}",
        if is_offline(host) { "yes" } else { "no" }
    );
    if let Some(notice) = RemoteCacheConfig::detection_notice(host) {
        let _ = writeln!(output, "  {notice}");
    }
    output
}

fn show_remote(host: &dyn Host) -> i32 {
    let config = RemoteCacheConfig::from_host(host);
    host.write_out(Stream::Stdout, remote_settings(host, &config).as_bytes());
    let result = config.and_then(|config| {
        let Some(config) = config else {
            return Ok(None);
        };
        let mut client = RemoteStoreClient::new(host, config)?;
        let pack = PackIdentity::new(host);
        client.probe_remote(pack.toolchain, &pack.build)
    });
    let (code, status) = match result {
        Ok(Some(_)) => (0, "reachable".to_owned()),
        Ok(None) if is_offline(host) => (0, OFFLINE.to_owned()),
        Ok(None) => (0, NO_REMOTE.to_owned()),
        Err(RemoteError::HttpStatus(401 | 403)) => {
            (1, "unauthenticated or access denied".to_owned())
        }
        Err(error) => (1, format!("error. {error}")),
    };
    host.write_out(Stream::Stdout, format!("  probe: {status}\n").as_bytes());
    code
}

struct PackIdentity {
    toolchain: Digest,
    build: String,
}

impl PackIdentity {
    fn new(host: &dyn Host) -> Self {
        let system = host.system();
        let mut key = KeyHasher::new(Domain::ConfigureV1);
        key.field(0, b"remote pack toolchain v1");
        key.field(1, &system.sysname);
        key.field(2, &system.machine);
        for (tag, name) in [(3, b"CMAKE_GENERATOR".as_slice()), (4, b"CC"), (5, b"CXX")] {
            key.field(tag, &host.env_get(name).unwrap_or_default());
        }
        for (tag, name) in [(6, "cc"), (7, "c++")] {
            if let Some(compiler) = path::executable_on_absolute_path(host, name)
                && let Ok(digest) = wefti_store::file_digest(host, &compiler)
            {
                key.field(tag, digest.as_bytes());
            }
        }
        if let Some(scope) = host.env_get(b"WEFTI_CACHE_REMOTE_SCOPE") {
            key.field(8, &scope);
        }
        let build = wefti_base::build_id::build_identity()
            .map(Digest::from_bytes)
            .or_else(|| wefti_store::file_digest(host, &host.current_exe().ok()?).ok())
            .map_or_else(|| env!("CARGO_PKG_VERSION").to_owned(), Digest::to_hex);
        Self {
            toolchain: key.finish(),
            build,
        }
    }

    fn save_key(&self, host: &dyn Host, backend: RemoteBackend) -> Result<String, RemoteError> {
        let run_id = if backend == RemoteBackend::GitHubActions {
            host.env_get(b"GITHUB_RUN_ID")
                .and_then(|id| String::try_from(id).ok())
                .ok_or(RemoteError::Setting("GITHUB_RUN_ID"))?
        } else {
            "lookup".to_owned()
        };
        let key = GhaCacheKey::new(self.toolchain, &run_id, &self.build)?;
        if backend == RemoteBackend::GitHubActions {
            Ok(key.key().to_owned())
        } else {
            Ok(format!(
                "packs/v1/{}/{}.tar.gz",
                self.toolchain,
                key.version()
            ))
        }
    }
}

fn pack_config(host: &dyn Host) -> Result<RemoteCacheConfig, String> {
    let mut config = RemoteCacheConfig::from_host(host)
        .map_err(|error| error.to_string())?
        .ok_or(NO_REMOTE)?;
    config.mode = RemoteTransportMode::Pack;
    Ok(config)
}

fn pull(host: &dyn Host, store: &Store<'_>) -> Result<String, String> {
    if host
        .env_get(b"WEFTI_PROBE_CACHE")
        .is_some_and(|mode| mode == "readonly")
    {
        return Err("The local cache store must be writable to restore a pack.".into());
    }
    let config = pack_config(host)?;
    restore_pack(host, store, config, &PackIdentity::new(host))
        .map(|report| {
            report.map_or_else(
            || "No remote pack was found.\n".into(),
            |report| format!(
                "Verified entries in the local cache: {}. Skipped: {}. Downloaded: {} bytes.\n",
                report.accepted, report.skipped, report.bytes
            ),
        )
        })
        .map_err(|error| error.to_string())
}

fn push(host: &dyn Host, store: &Store<'_>) -> Result<String, String> {
    let config = pack_config(host)?;
    if !can_save(&config) {
        return Err(READ_ONLY.into());
    }
    let pack = PackIdentity::new(host);
    let key = pack
        .save_key(host, config.diagnostic().backend)
        .map_err(|error| error.to_string())?;
    let entries = pack_entries(host, store).map_err(|error| error.to_string())?;
    save_pack(host, store, config, &pack, entries, None)
        .map(|saved| {
            saved.map_or_else(
                || "No eligible remote pack was uploaded.\n".into(),
                |bytes| format!("Uploaded {bytes} bytes. Key: {key}\n"),
            )
        })
        .map_err(|error| error.to_string())
}

fn restore_pack(
    host: &dyn Host,
    store: &Store<'_>,
    config: RemoteCacheConfig,
    pack: &PackIdentity,
) -> Result<Option<PackRestore>, RemoteError> {
    let result = RemoteStoreClient::new(host, config)
        .and_then(|mut client| client.pull_pack(store, pack.toolchain, &pack.build, decode_pack));
    let record = match result {
        Ok(Some(report)) => format!(
            "restored {} {} {}",
            report.bytes, report.accepted, report.skipped
        ),
        Ok(None) => "miss 0 0 0".into(),
        Err(_) => "error 0 0 0".into(),
    };
    record_pack(host, store, LAST_PULL, &record);
    result
}

const INVALID_PACK: RemoteError = RemoteError::Failure("Invalid remote pack.");

fn decode_pack(bytes: &[u8], limits: &ArchiveLimits) -> Result<ProbeBundle, RemoteError> {
    let bundle = read_bundle(bytes, limits).map_err(|_| INVALID_PACK)?;
    let manifest = CacheManifest::from_json(&bundle.manifest)?;
    for entry in manifest.entries() {
        let frame = bundle.entries.get(&entry.key).ok_or(INVALID_PACK)?;
        if !portable_pack_entry(entry, frame)? {
            return Err(RemoteError::Failure(
                "The pack contains a local-only cache entry.",
            ));
        }
    }
    Ok(bundle)
}

fn encode_pack(bundle: &ProbeBundle, limits: &ArchiveLimits) -> Result<Vec<u8>, RemoteError> {
    let mut members = vec![(PortableName::Manifest, bundle.manifest.as_slice())];
    members.extend(
        bundle
            .entries
            .iter()
            .map(|(key, frame)| (PortableName::Entry(*key.as_bytes()), frame.as_slice())),
    );
    members.extend(
        bundle
            .blobs
            .iter()
            .map(|(key, frame)| (PortableName::Blob(*key.as_bytes()), frame.as_slice())),
    );
    write_portable(&members, &portable_limits(limits)).map_err(|_| {
        RemoteError::Failure("Could not encode the remote pack within the size limit.")
    })
}

fn portable_pack_entry(record: &ManifestEntry, frame: &[u8]) -> Result<bool, RemoteError> {
    use wefti_json::Value;

    match record.kind {
        CacheEntryKind::Probe => Ok(true),
        CacheEntryKind::Fetch => Ok(false),
        CacheEntryKind::Configure => {
            let entry = decode_entry::<Value>(record.kind, record.key, frame, Some(record))?;
            // ConfigureV1 also holds environment snapshots and local process receipts.
            let Value::Object(fields) = entry.payload else {
                return Ok(false);
            };
            Ok(fields.len() == 3
                && fields.contains_key(b"body".as_slice())
                && fields.get(b"schema".as_slice()).and_then(Value::as_bytes)
                    == Some(b"wefti cross-tree facts v1")
                && matches!(
                    fields.get(b"kind".as_slice()).and_then(Value::as_str),
                    Some(
                        "compiler id"
                            | "platform query"
                            | "ninja --version"
                            | "include search"
                            | "xcrun resolve"
                            | "clang driver queries"
                            | "toolchain evidence"
                    )
                ))
        }
    }
}

// Store publication replaces the file. A hit can change only its timestamp.
type PackEntries = BTreeMap<(CacheEntryKind, Digest), (u64, u64, u64)>;

fn pack_entries(host: &dyn Host, store: &Store<'_>) -> HostResult<PackEntries> {
    let mut entries = PackEntries::new();
    let root = store.root();
    if let Err(error) = verify_private_dir(host, root) {
        return if error.kind == ErrorKind::NotFound {
            Ok(entries)
        } else {
            Err(error)
        };
    }
    for (kind, domain) in [
        (CacheEntryKind::Probe, Domain::ProbeV1),
        (CacheEntryKind::Configure, Domain::ConfigureV1),
    ] {
        let directory = root.join("entries").join(domain.as_str());
        let Some(shards) = pack_directory(host, &directory, 256)? else {
            continue;
        };
        for shard in shards {
            if shard.kind != FileKind::Dir
                || shard.name.len() != 2
                || !shard
                    .name
                    .iter()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                continue;
            }
            let directory = directory.join(path::to_native(&shard.name));
            let Some(files) = pack_directory(host, &directory, LIMITS.members - 1 - entries.len())?
            else {
                continue;
            };
            for file in files {
                if file.kind != FileKind::File || !file.name.starts_with(&shard.name) {
                    continue;
                }
                let Some(key) = file
                    .name
                    .strip_suffix(b".entry")
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .and_then(Digest::from_hex)
                else {
                    continue;
                };
                if let Ok(meta) =
                    host.metadata_fresh(&directory.join(path::to_native(&file.name)), Follow::No)
                    && meta.kind == FileKind::File
                {
                    entries.insert((kind, key), (meta.dev, meta.ino, meta.len));
                }
            }
        }
    }
    Ok(entries)
}

fn pack_directory(
    host: &dyn Host,
    dir: &Path,
    limit: usize,
) -> HostResult<Option<Vec<wefti_host::DirEntry>>> {
    match verify_private_dir(host, dir) {
        Ok(_) => {}
        Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let (entries, truncated) = host.read_dir_bounded(dir, limit)?;
    if truncated {
        return Err(HostError::unsupported(
            "Too many local cache files for a remote pack.",
        ));
    }
    Ok(Some(entries))
}

fn save_pack(
    host: &dyn Host,
    store: &Store<'_>,
    mut config: RemoteCacheConfig,
    pack: &PackIdentity,
    entries: PackEntries,
    before: Option<&PackEntries>,
) -> Result<Option<usize>, RemoteError> {
    let deadline = host.monotonic().saturating_add(config.export_timeout);
    let eligible: Vec<_> = entries
        .into_iter()
        .take_while(|_| host.monotonic() < deadline)
        .filter(|&((kind, key), _)| {
            export_entry(store, kind, key).is_ok_and(|entry| {
                entry
                    .is_some_and(|(record, frame)| portable_pack_entry(&record, &frame) == Ok(true))
            })
        })
        .collect();
    config.export_timeout = deadline.saturating_sub(host.monotonic());
    if config.export_timeout.is_zero() {
        record_pack(host, store, LAST_PUSH, "error 0");
        return Err(RemoteError::Failure("The remote cache time limit expired."));
    }
    if before.is_some_and(|before| {
        eligible
            .iter()
            .all(|(key, stamp)| before.get(key) == Some(stamp))
    }) {
        return Ok(None);
    }
    let keys: Vec<_> = eligible.into_iter().map(|(key, _)| key).collect();
    let result = RemoteStoreClient::new(host, config).and_then(|mut client| {
        client.push_pack(store, pack.toolchain, &pack.build, &keys, encode_pack)
    });
    let record = match result {
        Ok(Some(bytes)) => format!("saved {bytes}"),
        Ok(None) => "skipped 0".into(),
        Err(_) => "error 0".into(),
    };
    record_pack(host, store, LAST_PUSH, &record);
    result
}

fn record_pack(host: &dyn Host, store: &Store<'_>, name: &str, value: &str) {
    if ensure_private_dir(host, store.root()).is_ok() {
        let _ = replace_file(host, &store.root().join(name), value.as_bytes());
    }
}

fn read_remote_record(host: &dyn Host, root: &Path, name: &str) -> Option<String> {
    String::from_utf8(host.read_regular(&root.join(name), 128).ok()?).ok()
}

fn append_remote_history(host: &dyn Host, root: &Path, text: &mut String) {
    if verify_private_dir(host, root).is_err() {
        return;
    }
    if let Some(record) = read_remote_record(host, root, LAST_PULL) {
        let fields: Vec<_> = record.split_ascii_whitespace().collect();
        if let [
            state @ ("restored" | "miss" | "error"),
            bytes,
            accepted,
            skipped,
        ] = fields.as_slice()
            && let (Ok(bytes), Ok(accepted), Ok(skipped)) = (
                bytes.parse::<u64>(),
                accepted.parse::<u64>(),
                skipped.parse::<u64>(),
            )
        {
            let _ = writeln!(
                text,
                "  last restore: {state}, {bytes} bytes, {accepted} accepted, {skipped} skipped"
            );
        }
    }
    if let Some(record) = read_remote_record(host, root, LAST_PUSH) {
        let fields: Vec<_> = record.split_ascii_whitespace().collect();
        if let [state @ ("saved" | "skipped" | "error"), bytes] = fields.as_slice()
            && let Ok(bytes) = bytes.parse::<u64>()
        {
            let _ = writeln!(text, "  last save: {state}, {bytes} bytes");
        }
    }
    if let Some(record) = read_remote_record(host, root, "remote-objects-v1") {
        let fields: Vec<_> = record.split_ascii_whitespace().collect();
        if let [hits, misses, saves] = fields.as_slice()
            && let (Ok(hits), Ok(misses), Ok(saves)) = (
                hits.parse::<u64>(),
                misses.parse::<u64>(),
                saves.parse::<u64>(),
            )
        {
            let _ = writeln!(
                text,
                "  last object session: {hits} hits, {misses} misses, {saves} saves"
            );
        }
    }
}

/// One pack restore and, after a successful configure with new entries, one save.
pub(crate) struct ConfigurePack<'a> {
    store: Store<'a>,
    config: RemoteCacheConfig,
    pack: PackIdentity,
    before: Option<PackEntries>,
}

impl<'a> ConfigurePack<'a> {
    pub(crate) fn start(host: &'a dyn Host, mode: ProbeCacheMode) -> Option<Self> {
        if mode != ProbeCacheMode::ReadWrite
            || crate::persona::oracle_mode(host)
            || !host.supports_process_execution()
        {
            return None;
        }
        let config = RemoteCacheConfig::from_host(host)
            .ok()
            .flatten()
            .filter(|config| config.mode == RemoteTransportMode::Pack)?;
        let store = open(host)
            .ok()
            .filter(|store| !store.root().as_os_str().is_empty())?;
        static RESTORE_STARTED: AtomicBool = AtomicBool::new(false);
        if RESTORE_STARTED.swap(true, Ordering::Relaxed) {
            return None;
        }
        let pack = PackIdentity::new(host);
        let _ = restore_pack(host, &store, config.clone(), &pack);
        let before = can_save(&config)
            .then(|| pack_entries(host, &store).ok())
            .flatten();
        Some(Self {
            store,
            config,
            pack,
            before,
        })
    }

    pub(crate) fn finish(self, host: &dyn Host) {
        if let Some(before) = self.before
            && let Ok(after) = pack_entries(host, &self.store)
            && after
                .iter()
                .any(|(key, stamp)| before.get(key) != Some(stamp))
        {
            let _ = save_pack(
                host,
                &self.store,
                self.config,
                &self.pack,
                after,
                Some(&before),
            );
        }
    }
}

const DOCTOR_USAGE: &str = "Usage: wefti doctor [-B <build>]\n";

const DOCTOR_HELP: &str = "\
Usage: wefti doctor [-B <build>]
Show the CMake root, available tools, and probe cache status.
With -B, also compare the build directory with its last successful configure.
-B accepts -B <build>, -B<build>, and -B=<build>.
Exit status
  0  The report has no problem.
  1  The build directory is not configured, or it changed after the last configure.
  2  Invalid arguments.
";

/// Return the `-B` directory of `wefti doctor`, or the reason for a usage error.
fn doctor_build(args: &[BString]) -> Result<Option<&[u8]>, String> {
    let dir = match args {
        [] => return Ok(None),
        [flag, dir] if flag == b"-B" => dir.as_slice(),
        [arg] if arg.starts_with(b"-B") => {
            let rest = arg.get(2..).unwrap_or_default();
            rest.strip_prefix(b"=").unwrap_or(rest)
        }
        [arg, ..] if !arg.starts_with(b"-B") => {
            return Err(format!(
                "Unknown argument {}.",
                String::from_utf8_lossy(arg)
            ));
        }
        _ => return Err("Give -B once, with one build directory.".into()),
    };
    if dir.is_empty() {
        return Err("-B needs a build directory.".into());
    }
    Ok(Some(dir))
}

pub(crate) fn doctor(argv0: Option<&BString>, args: &[BString], host: &dyn Host) -> i32 {
    if asks_for_help(args) {
        host.write_out(Stream::Stdout, DOCTOR_HELP.as_bytes());
        return 0;
    }
    let build = match doctor_build(args) {
        Ok(build) => build,
        Err(reason) => return usage_error(host, "doctor", &reason, DOCTOR_USAGE),
    };

    let (_, root) = discover_cmake_root(host, argv0);
    let root = root
        .as_deref()
        .map_or_else(|| "Unavailable".into(), path::from_native_cmake);
    let mut text = format!(
        "wefti {}\nPersona: native\nCMAKE_ROOT: {root}\n",
        env!("CARGO_PKG_VERSION"),
    );

    let opts = Options {
        persona: Persona::Native,
        ..Options::default()
    };
    let mode = match speed::settings(host, &opts, false).0.probe_cache {
        ProbeCacheMode::Off => "off",
        ProbeCacheMode::ReadWrite => "read-write",
        ProbeCacheMode::ReadOnly => "read-only",
        ProbeCacheMode::Verify => "verify",
    };
    match open(host) {
        Ok(store) if !store.root().as_os_str().is_empty() => {
            let directory = path::from_native_cmake(store.root());
            let _ = writeln!(
                text,
                "Probe cache directory: {directory}\nProbe cache mode: {mode}"
            );
            match inventory(&store) {
                Ok(stats) => text.push_str(&stats),
                Err(error) => {
                    let _ = writeln!(text, "Probe cache status: {error}");
                }
            }
            #[cfg(any(unix, windows))]
            if mode != "off" {
                for warning in [
                    wefti_commands::sysctl_path_warning(host),
                    wefti_commands::compiler_reuse_warning(host, false),
                    wefti_commands::compiler_reuse_warning(host, true),
                ]
                .into_iter()
                .flatten()
                {
                    let _ = writeln!(text, "Warning: {warning}");
                }
            }
        }
        Ok(_) => text.push_str("Probe cache directory: Unavailable\nProbe cache mode: off\n"),
        Err(error) => {
            let _ = writeln!(text, "Probe cache status: {error}");
        }
    }

    let remote = RemoteCacheConfig::from_host(host);
    if !matches!(remote, Ok(None)) || RemoteCacheConfig::detection_notice(host).is_some() {
        text.push_str(&remote_settings(host, &remote));
    }
    for tool in ["cc", "c++", "clang", "gcc", "ninja", "make"] {
        let found = path::executable_on_absolute_path(host, tool);
        let location = found
            .as_deref()
            .map_or_else(|| "Unavailable".into(), path::from_native_cmake);
        let _ = writeln!(text, "{tool}: {location}");
    }

    let mut overrides: Vec<_> = host
        .env_all()
        .into_iter()
        .filter_map(|(name, _)| name.starts_with(b"WEFTI_").then_some(name))
        .collect();
    overrides.sort_unstable();
    let _ = writeln!(
        text,
        "WEFTI_* overrides: {}",
        if overrides.is_empty() {
            "None".to_owned()
        } else {
            overrides
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let code = build.map_or(0, |dir| {
        text.push('\n');
        let dir = host.initial_cwd().join(path::to_native(dir));
        crate::drift::doctor(host, &dir, &mut text)
    });
    host.write_out(Stream::Stdout, text.as_bytes());
    code
}

#[cfg(test)]
mod tests {

    use super::*;
    use wefti_host::{Follow, PureHost};

    #[test]
    fn native_subcommand_help_uses_stdout_without_accessing_the_store() {
        for flag in ["-h", "--help"] {
            for action in [None, Some("dir"), Some("status"), Some("clear")] {
                let host = PureHost::default();
                let store = host.initial_cwd().join("missing-store");
                host.env_set(b"WEFTI_CACHE_DIR", Some(&path::from_native(&store)));
                let args = action
                    .into_iter()
                    .chain([flag])
                    .map(BString::from)
                    .collect::<Vec<_>>();
                assert_eq!(cache(&args, &host), 0);
                assert!(
                    host.stream_bytes(Stream::Stdout)
                        .starts_with(b"Usage: wefti cache")
                );
                assert!(host.stream_bytes(Stream::Stderr).is_empty());
                assert!(host.metadata(&store, Follow::Yes).is_err());
            }
            let host = PureHost::default();
            assert_eq!(doctor(None, &[flag.into()], &host), 0);
            assert!(
                host.stream_bytes(Stream::Stdout)
                    .starts_with(b"Usage: wefti doctor")
            );
            assert!(host.stream_bytes(Stream::Stderr).is_empty());
        }
    }

    #[test]
    fn unknown_cache_action_with_help_is_a_usage_error() {
        let host = PureHost::default();
        assert_eq!(cache(&["unknown".into(), "--help".into()], &host), 2);
        assert!(host.stream_bytes(Stream::Stdout).is_empty());
        assert!(
            host.stream_bytes(Stream::Stderr)
                .starts_with(b"wefti cache: Unknown action unknown.\nUsage: wefti cache")
        );
    }

    #[test]
    fn help_is_accepted_in_any_position() {
        for args in [
            &["export", "file", "--help"][..],
            &["export", "-h", "file"],
            &["import", "file", "--sha256", "x", "--help"],
        ] {
            let host = PureHost::default();
            let args: Vec<BString> = args.iter().copied().map(BString::from).collect();
            assert_eq!(cache(&args, &host), 0, "{args:?}");
            let out = host.stream_bytes(Stream::Stdout).to_string();
            assert!(out.starts_with("Usage: wefti cache "), "{out}");
            assert!(out.contains("WEFTI_PROBE_CACHE_DIR"), "{out}");
        }
        let host = PureHost::default();
        let args: Vec<BString> = ["--", "-h"].into_iter().map(BString::from).collect();
        assert_eq!(cache(&args, &host), 2, "-h after -- is an operand");
        for args in [&["-B", "dir", "--help"][..], &["--help", "-B", "dir"]] {
            let host = PureHost::default();
            let args: Vec<BString> = args.iter().copied().map(BString::from).collect();
            assert_eq!(doctor(None, &args, &host), 0);
            let out = host.stream_bytes(Stream::Stdout).to_string();
            assert!(out.contains("Exit status"), "{out}");
        }
    }

    fn test_host() -> PureHost {
        let root = std::path::PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        PureHost::new(root.clone(), root.join("bin/wefti"))
    }

    #[test]
    fn dash_operands_need_a_separator_and_errors_name_the_reason() -> HostResult<()> {
        let host = test_host();
        seeded_store(&host, "producer")?;
        let (code, _, err) = run(&host, &["export", "--json"]);
        assert_eq!(code, 2);
        assert!(
            err.starts_with("wefti cache: Unknown option --json."),
            "{err}"
        );
        assert!(
            host.metadata(&host.initial_cwd().join("--json"), Follow::No)
                .is_err(),
            "an option is never written as a file"
        );
        let (code, out, err) = run(&host, &["export", "--", "-dash.tar.gz"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.starts_with("Exported 1 probe entries"), "{out}");
        for (args, reason) in [
            (&["export"][..], "export needs a file name."),
            (&["export", "a", "b"], "Give one file name."),
            (&["import", "a", "--sha256"], "--sha256 needs a value."),
            (
                &["import", "a", "--sha256", "b", "--sha256", "c"],
                "Give --sha256 once.",
            ),
            (&["status", "x"], "status takes no arguments."),
            (&["unknown"], "Unknown action unknown."),
        ] {
            let (code, _, err) = run(&host, args);
            assert_eq!(code, 2, "{args:?}");
            assert!(
                err.starts_with(&format!("wefti cache: {reason}\n")),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn doctor_skips_reuse_warnings_when_probe_cache_is_off() -> HostResult<()> {
        for (has_store, cache_off, expects_warning) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let host = PureHost::default();
            let mut system = host.system();
            system.sysname = "Darwin".into();
            host.set_system(system)?;
            if has_store {
                let directory = host.initial_cwd().join("cache");
                host.env_set(b"WEFTI_CACHE_DIR", Some(&path::from_native(&directory)));
            }
            if cache_off {
                host.env_set(b"WEFTI_PROBE_CACHE", Some(b"off"));
            }
            assert_eq!(doctor(None, &[], &host), 0);
            let output = host.stream_bytes(Stream::Stdout).to_string();
            assert_eq!(
                output.contains("PATH does not include /usr/sbin"),
                expects_warning
            );
        }
        Ok(())
    }

    fn run(host: &PureHost, args: &[&str]) -> (i32, String, String) {
        let before_out = host.stream_bytes(Stream::Stdout).len();
        let before_err = host.stream_bytes(Stream::Stderr).len();
        let args: Vec<BString> = args.iter().copied().map(BString::from).collect();
        let code = cache(&args, host);
        let tail = |stream, before: usize| {
            host.stream_bytes(stream)
                .get(before..)
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default()
        };
        (
            code,
            tail(Stream::Stdout, before_out),
            tail(Stream::Stderr, before_err),
        )
    }

    /// A compiled probe payload whose artifact is `blob`.
    fn probe_payload(blob: Digest) -> wefti_json::Value {
        use wefti_json::{ToJson, Value};
        let artifact = Value::object_from([
            ("blob", blob.to_json()),
            ("relative_path", "a.out".to_json()),
            ("mode", 0o755u32.to_json()),
        ]);
        let outcome = Value::object_from([
            ("max_start_depth", 0u32.to_json()),
            ("compiled", true.to_json()),
            ("exit_code", 0i32.to_json()),
            ("output", "probe".to_json()),
            ("artifact", artifact),
            ("diagnostics", Value::Array(Vec::new())),
        ]);
        Value::object_from([("outcome", outcome), ("checks", Value::Array(Vec::new()))])
    }

    #[test]
    fn replace_file_never_opens_an_existing_path_and_cleans_only_its_own_file() -> HostResult<()> {
        let host = PureHost::default();
        let dir = Path::new("/work/out");
        let destination = dir.join("probes.tar.gz");
        let pid = host.system().pid;
        let old_name = dir.join(format!(".probes.tar.gz.{pid}.tmp"));
        let target = Path::new("/work/target");
        host.seed_file(target, b"keep")?;
        host.create_dir_all(dir)?;
        host.symlink(target, &old_name)?;

        replace_file(&host, &destination, b"first")?;
        replace_file(&host, &destination, b"second")?;
        let read = |file: &Path| host.read(file, ReadRange::All { limit: 64 });
        assert_eq!(read(&destination)?, b"second");
        assert_eq!(read(target)?, b"keep");
        let names: Vec<_> = host
            .read_dir(dir)?
            .into_iter()
            .map(|entry| entry.name.to_string())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");

        // A failed rename removes the new temporary file and nothing else.
        let blocked = dir.join("blocked");
        host.create_dir_all(&blocked.join("child"))?;
        assert!(replace_file(&host, &blocked, b"data").is_err());
        assert_eq!(host.read_dir(dir)?.len(), 3);
        assert_eq!(read(target)?, b"keep");
        Ok(())
    }

    fn seeded_store(host: &PureHost, dir: &str) -> HostResult<wefti_store::Digest> {
        use wefti_store::{Domain, Entry};
        let root = path::from_native_cmake(&host.initial_cwd().join(dir));
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(root.as_slice()));
        let store = open(host)?;
        let blob = store.put_blob(b"artifact")?;
        let key = Domain::ProbeV1.key(b"probe");
        let entry = Entry {
            trace: Vec::new(),
            blobs: vec![blob],
            payload: probe_payload(blob),
        };
        store.put_entry(Domain::ProbeV1, key, &entry)?;
        Ok(key)
    }

    #[test]
    fn gha_remote_probe_authenticates_without_printing_the_token() -> HostResult<()> {
        use wefti_host::{Input, ProcessResult, RunOutput};

        let host = test_host();
        let curl = host.initial_cwd().join("bin/curl");
        host.seed_file(&curl, b"curl")?;
        host.set_permissions(&curl, 0o755)?;
        host.env_set(b"WEFTI_CACHE_REMOTE_CURL", Some(&path::from_native(&curl)));
        host.env_set(b"ACTIONS_RUNTIME_TOKEN", Some(b"runner secret"));
        host.env_set(b"ACTIONS_RESULTS_URL", Some(b"https://results.example/"));
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let seen = calls.clone();
        host.set_command_handler(move |_, request, _| {
            seen.fetch_add(1, Ordering::Relaxed);
            let Input::Bytes(stdin) = &request.stdin else {
                return Err(HostError::unsupported("Expected curl settings."));
            };
            let text = String::from_utf8_lossy(stdin);
            assert!(text.contains("GetCacheEntryDownloadURL"));
            assert!(text.contains("Authorization: Bearer runner secret"));
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: br#"{"ok":false}200"#.to_vec(),
                ..RunOutput::default()
            })
        })?;
        let (code, out, err) = run(&host, &["remote"]);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("backend: gha") && out.contains("probe: reachable"));
        assert!(!out.contains("runner secret") && !err.contains("runner secret"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn configure_pack_saves_only_after_new_entries() -> HostResult<()> {
        use wefti_host::{ProcessResult, RunOutput};

        let host = test_host();
        let cache_root = host.initial_cwd().join("cache");
        let curl = host.initial_cwd().join("bin/curl");
        host.seed_file(&curl, b"curl")?;
        host.set_permissions(&curl, 0o755)?;
        host.env_set(b"WEFTI_CACHE_REMOTE_CURL", Some(&path::from_native(&curl)));
        host.env_set(
            b"WEFTI_PROBE_CACHE_DIR",
            Some(&path::from_native(&cache_root)),
        );
        for (name, value) in [
            ("WEFTI_CACHE_REMOTE", "https://cache.example"),
            ("WEFTI_CACHE_REMOTE_MODE", "pack"),
            ("WEFTI_CACHE_REMOTE_WRITE", "1"),
            ("WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT", "1"),
        ] {
            host.env_set(name.as_bytes(), Some(value.as_bytes()));
        }
        let calls = std::sync::Arc::new(AtomicU64::new(0));
        let seen = calls.clone();
        host.set_command_handler(move |_, request, _| {
            let cmd = request
                .pipeline
                .first()
                .ok_or_else(|| HostError::unsupported("Expected curl."))?;
            let upload = cmd.args.iter().any(|arg| arg == "--upload-file");
            seen.fetch_add(if upload { 10 } else { 1 }, Ordering::Relaxed);
            Ok(RunOutput {
                results: vec![ProcessResult::Exited(0)],
                stdout: if upload { b"201" } else { b"404" }.to_vec(),
                ..RunOutput::default()
            })
        })?;
        assert!(ConfigurePack::start(&host, ProbeCacheMode::Off).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let pack = ConfigurePack::start(&host, ProbeCacheMode::ReadWrite)
            .ok_or_else(|| HostError::unsupported("Expected a pack session."))?;
        assert!(ConfigurePack::start(&host, ProbeCacheMode::ReadWrite).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(pack.before.as_ref(), Some(&PackEntries::new()));
        pack.store.put_entry(
            Domain::ConfigureV1,
            Domain::ConfigureV1.key(b"new fact"),
            &wefti_store::Entry {
                trace: vec![wefti_store::InputStamp::EnvVar {
                    name: b"CC".to_vec(),
                    digest: None,
                }],
                blobs: Vec::new(),
                payload: wefti_json::Value::object_from([
                    ("kind", wefti_json::Value::string("toolchain evidence")),
                    (
                        "schema",
                        wefti_json::Value::string("wefti cross-tree facts v1"),
                    ),
                    ("body", wefti_json::Value::Null),
                ]),
            },
        )?;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        pack.finish(&host);
        assert_eq!(calls.load(Ordering::Relaxed), 11);
        let (code, summary, err) = run(&host, &["status"]);
        assert_eq!(code, 0, "{err}");
        assert!(summary.contains("last restore: miss") && summary.contains("last save: saved"));
        Ok(())
    }

    #[test]
    fn remote_packs_reject_local_only_configure_entries() -> Result<(), Box<dyn std::error::Error>>
    {
        let host = test_host();
        let store = Store::new(&host, StoreConfig::new(host.initial_cwd().join("fixture")))?;
        let key = Domain::ConfigureV1.key(b"local environment result");
        store.put_entry(
            Domain::ConfigureV1,
            key,
            &wefti_store::Entry {
                trace: Vec::new(),
                blobs: Vec::new(),
                payload: wefti_json::Value::object_from([(
                    "env",
                    wefti_json::Value::string("local"),
                )]),
            },
        )?;
        let (record, frame) = export_entry(&store, CacheEntryKind::Configure, key)?
            .ok_or("Expected a local entry.")?;
        let mut manifest = CacheManifest::default();
        manifest.insert(record)?;
        let bundle = ProbeBundle {
            manifest: manifest.to_json()?,
            entries: BTreeMap::from([(key, frame)]),
            ..ProbeBundle::default()
        };
        let encoded = encode_pack(&bundle, &LIMITS)?;
        assert!(matches!(
            decode_pack(&encoded, &LIMITS),
            Err(RemoteError::Failure(
                "The pack contains a local-only cache entry."
            ))
        ));
        Ok(())
    }

    #[test]
    fn cache_export_and_trusted_import_round_trip_through_an_empty_store() -> HostResult<()> {
        let host = test_host();
        let key = seeded_store(&host, "producer")?;
        let (code, out, err) = run(&host, &["export", "probes.tar.gz"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.starts_with("Exported 1 probe entries and 1 blobs to "),
            "{out}"
        );
        let digest = out
            .lines()
            .find_map(|line| line.strip_prefix("SHA-256: "))
            .unwrap_or_default()
            .to_owned();
        let archive = host.read(
            &host.initial_cwd().join("probes.tar.gz"),
            ReadRange::All { limit: 1 << 20 },
        )?;
        assert_eq!(wefti_store::Digest::hash(&archive).to_hex(), digest);

        let consumer = host.initial_cwd().join("consumer");
        let consumer_env = path::from_native_cmake(&consumer);
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(consumer_env.as_slice()));
        let wrong = "0".repeat(64);
        let (code, _, err) = run(&host, &["import", "probes.tar.gz", "--sha256", &wrong]);
        assert_eq!(code, 1);
        assert!(err.contains("Nothing was imported."), "{err}");
        assert!(host.metadata(&consumer, Follow::No).is_err());

        let flag = format!("--sha256={digest}");
        let (code, out, err) = run(&host, &["import", &flag, "probes.tar.gz"]);
        assert_eq!(code, 0, "{err}");
        assert!(
            out.starts_with("Imported 1 probe entries and 1 blobs"),
            "{out}"
        );
        let store = open(&host)?;
        assert!(
            store
                .get_entry::<wefti_json::Value>(wefti_store::Domain::ProbeV1, key)?
                .is_some()
        );
        let (_, out, _) = run(&host, &["import", "probes.tar.gz", "--sha256", &digest]);
        assert!(
            out.contains("Imported 0 probe entries and 0 blobs"),
            "{out}"
        );
        assert!(out.contains("Unchanged: 1."), "{out}");
        Ok(())
    }

    #[test]
    fn cache_import_without_a_digest_stages_candidates_only() -> HostResult<()> {
        let host = test_host();
        let key = seeded_store(&host, "producer")?;
        assert_eq!(run(&host, &["export", "probes.tar.gz"]).0, 0);
        let consumer = path::from_native_cmake(&host.initial_cwd().join("consumer"));
        host.env_set(b"WEFTI_PROBE_CACHE_DIR", Some(consumer.as_slice()));
        let (code, out, _) = run(&host, &["import", "probes.tar.gz"]);
        assert_eq!(code, 0);
        assert!(out.contains("Staged: 1."), "{out}");
        assert!(out.contains("not used for cache hits"), "{out}");
        let store = open(&host)?;
        assert!(
            store
                .get_entry::<wefti_json::Value>(wefti_store::Domain::ProbeV1, key)?
                .is_none()
        );
        let (_, status, _) = run(&host, &[]);
        assert!(status.contains("Entries: 0\n"), "{status}");
        assert!(status.contains("Import candidates: 2\n"), "{status}");
        Ok(())
    }

    #[test]
    fn cache_export_and_import_reject_bad_operands() -> HostResult<()> {
        let host = test_host();
        seeded_store(&host, "producer")?;
        let inside = path::from_native_cmake(&host.initial_cwd().join("producer/probes.tar.gz"));
        let inside_str = String::from_utf8_lossy(&inside).into_owned();
        let (code, _, err) = run(&host, &["export", &inside_str]);
        assert_eq!(code, 1);
        assert!(err.contains("outside the cache directory"), "{err}");
        for args in [
            &["export"][..],
            &["export", "a", "b"],
            &["import"],
            &["import", "a", "--sha256"],
            &["import", "a", "--sha256", "b", "--sha256", "c"],
            &["import", "a", "--unknown"],
        ] {
            assert_eq!(run(&host, args).0, 2, "{args:?}");
        }
        let (code, _, err) = run(&host, &["import", "missing.tar.gz", "--sha256", "xyz"]);
        assert_eq!(code, 1);
        assert!(err.contains("64 hexadecimal digits"), "{err}");
        host.seed_file(&host.initial_cwd().join("bad.tar.gz"), b"not an archive")?;
        let (code, _, err) = run(&host, &["import", "bad.tar.gz"]);
        assert_eq!(code, 1);
        assert!(err.contains("Invalid archive"), "{err}");
        Ok(())
    }

    #[test]
    fn doctor_accepts_every_build_directory_form() {
        for args in [&["-B", "missing"][..], &["-Bmissing"], &["-B=missing"]] {
            let host = PureHost::default();
            let args: Vec<BString> = args.iter().copied().map(BString::from).collect();
            assert_eq!(doctor(None, &args, &host), 1);
            let out = host.stream_bytes(Stream::Stdout).to_string();
            assert!(out.contains("Build directory: /work/missing"), "{out}");
            assert!(out.contains("no CMakeCache.txt found"), "{out}");
        }
        for args in [
            &["-B"][..],
            &["-B", ""],
            &["-B="],
            &["--build", "x"],
            &["-B", "a", "b"],
        ] {
            let host = PureHost::default();
            let args: Vec<BString> = args.iter().copied().map(BString::from).collect();
            assert_eq!(doctor(None, &args, &host), 2);
        }
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Observe FetchContent declarations and match transfers from bundled population code.

#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

mod archive;
#[cfg(all(feature = "native", any(unix, windows)))]
mod frozen;
mod git;
mod runtime;
pub(crate) use archive::prepare_archive;
pub(crate) use git::{after_process, before_process};
pub(crate) use runtime::FetchRuntime;
pub(crate) use runtime::{check_unmatched_url, check_upload};

use wefti_base::{
    BString,
    hash::HashAlgo,
    list::{self, Empty},
};
use wefti_eval::{FetchLockMode, Services};
use wefti_expr::ExpandedArg;
use wefti_host::Host;

use wefti_fetch::{
    ContentHash, GitClone, GitEntry, LockEntry, LockMode, PrefetchSource, classify_git_checkout,
    classify_git_clone,
};

/// The source selected by a FetchContent declaration.
#[derive(Clone, Eq, PartialEq)]
pub(crate) enum DeclaredSource {
    /// One or more archive mirrors.
    Archive {
        /// Full ordered list of download URLs.
        urls: Vec<String>,
        /// Original URL_HASH or equivalent URL_MD5, when supplied.
        hash: Option<String>,
    },
    /// A Git repository and its checkout settings.
    Git {
        /// Repository as supplied to FetchContent_Declare.
        repository: String,
        /// Requested tag, branch, or full commit ID.
        tag: Option<String>,
        /// Whether the declaration requests a shallow clone.
        shallow: bool,
        /// An absent list means the standard template may update all submodules.
        submodules: Option<Vec<BString>>,
    },
    /// A local, custom, or other source with no standard transfer bridge.
    Other,
}
/// The first declaration of one dependency in a configure.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct DeclaredFetch {
    /// ASCII-lowercased dependency name.
    pub(crate) name: String,
    /// Declared source.
    pub(crate) source: DeclaredSource,
    /// Whether DOWNLOAD_COMMAND occurs, including an explicitly empty command.
    pub(crate) custom_download: bool,
    /// Nonempty SOURCE_DIR specified in the declaration.
    pub(crate) source_dir: Option<BString>,
    transfer_settings: bool,
    no_extract: bool,
    custom_update: bool,
    package_lookup: bool,
}
impl DeclaredFetch {
    /// Return the explicit Git pin if the tag is a full commit ID.
    pub(crate) fn git_commit(&self) -> Option<&str> {
        match &self.source {
            DeclaredSource::Git { tag: Some(tag), .. }
                if tag.len() == 40 && tag.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Some(tag)
            }
            _ => None,
        }
    }
    fn supported(&self) -> bool {
        !self.custom_download && !self.custom_update
    }
}
/// Parse a valid, expanded bundled FetchContent_Declare call.
pub(crate) fn parse_fetchcontent_declare(args: &[ExpandedArg]) -> Option<DeclaredFetch> {
    let (name, args) = args.split_first()?;
    let name = text(&name.value)
        .filter(|name| name.len() <= 256)?
        .to_ascii_lowercase();
    let package_args = args.iter().any(|arg| arg.value == "FIND_PACKAGE_ARGS");
    let override_package = args.iter().any(|arg| arg.value == "OVERRIDE_FIND_PACKAGE");
    if package_args && override_package {
        return None;
    }
    let options = declaration_options(args);
    let one = |key: &[u8]| match options.get(key)?.as_slice() {
        [value] => Some(*value),
        _ => None,
    };
    let custom_download = options.contains_key(b"DOWNLOAD_COMMAND".as_slice());
    let custom_update = options.contains_key(b"UPDATE_COMMAND".as_slice());
    let archive = options.get(b"URL".as_slice());
    let git = options.contains_key(b"GIT_REPOSITORY".as_slice());
    let other_vcs = "SVN_REPOSITORY HG_REPOSITORY CVS_REPOSITORY"
        .split_ascii_whitespace()
        .any(|key| options.contains_key(key.as_bytes()));
    let source = match (archive, git, other_vcs) {
        (Some(urls), false, false) => {
            let urls: Vec<_> = urls
                .iter()
                .flat_map(|url| list::iter(url, Empty::Drop))
                .map(|url| text(&url).map(str::to_owned))
                .collect::<Option<_>>()?;
            if urls.is_empty() {
                return None;
            }
            let url_hash = options.get(b"URL_HASH".as_slice()).map(Vec::as_slice);
            let hash = match url_hash {
                Some([value]) if !value.is_empty() => Some(text(value)?.to_owned()),
                None | Some([_]) => match one(b"URL_MD5").filter(|value| !value.is_empty()) {
                    Some(value) => Some(format!("MD5={}", text(value)?)),
                    None => None,
                },
                Some(_) => return None,
            };
            if let Some(hash) = &hash {
                parse_hash(hash)?;
            }
            DeclaredSource::Archive { urls, hash }
        }
        (None, true, false) => DeclaredSource::Git {
            repository: text(one(b"GIT_REPOSITORY")?)?.into(),
            tag: one(b"GIT_TAG").and_then(|tag| text(tag)).map(str::to_owned),
            shallow: one(b"GIT_SHALLOW").is_some_and(|value| !wefti_base::truth::is_off(value)),
            submodules: options.get(b"GIT_SUBMODULES".as_slice()).map(|values| {
                values
                    .iter()
                    .flat_map(|value| list::split(value, Empty::Drop))
                    .collect()
            }),
        },
        _ => DeclaredSource::Other,
    };
    let transfer_settings = concat!(
        "TIMEOUT INACTIVITY_TIMEOUT HTTP_USERNAME HTTP_PASSWORD HTTP_HEADER TLS_VERSION ",
        "TLS_VERIFY TLS_CAINFO NETRC NETRC_FILE GIT_CONFIG GIT_SHALLOW GIT_REMOTE_NAME",
    )
    .split_ascii_whitespace()
    .any(|key| options.contains_key(key.as_bytes()));
    Some(DeclaredFetch {
        name,
        source,
        custom_download,
        source_dir: one(b"SOURCE_DIR").filter(|path| !path.is_empty()).cloned(),
        transfer_settings,
        no_extract: one(b"DOWNLOAD_NO_EXTRACT")
            .is_some_and(|value| wefti_base::truth::is_on(value)),
        custom_update,
        package_lookup: package_args || override_package,
    })
}
fn declaration_options(args: &[ExpandedArg]) -> BTreeMap<&[u8], Vec<&BString>> {
    let mut options = BTreeMap::<&[u8], Vec<&BString>>::new();
    let mut key = None;
    for arg in args {
        let value = &arg.value;
        if value == "FIND_PACKAGE_ARGS" {
            break;
        }
        if is_option(value) {
            key = Some(value.as_slice());
            options.entry(value).or_default();
        } else if let Some(key) = key {
            options.entry(key).or_default().push(value);
        }
    }
    options
}
fn text(value: &[u8]) -> Option<&str> {
    let value = std::str::from_utf8(value).ok()?;
    (!value.is_empty() && !value.chars().any(char::is_control)).then_some(value)
}
fn parse_hash(spec: &str) -> Option<(HashAlgo, &str)> {
    let (name, hex) = spec.split_once('=')?;
    let algorithm = HashAlgo::parse(name.as_bytes())?;
    (hex.len() == algorithm.hex_digest(b"").len() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((algorithm, hex))
}
fn is_option(value: &[u8]) -> bool {
    // Keep this list in sync with the bundled ExternalProject option parser.
    const KEYWORDS: &str = "
        PREFIX TMP_DIR STAMP_DIR LOG_DIR DOWNLOAD_DIR SOURCE_DIR BINARY_DIR INSTALL_DIR SUBBUILD_DIR DOWNLOAD_COMMAND URL URL_HASH URL_MD5 DOWNLOAD_NAME DOWNLOAD_EXTRACT_TIMESTAMP
        DOWNLOAD_NO_EXTRACT DOWNLOAD_NO_PROGRESS TIMEOUT INACTIVITY_TIMEOUT HTTP_USERNAME HTTP_PASSWORD HTTP_HEADER TLS_VERSION TLS_VERIFY TLS_CAINFO NETRC
        NETRC_FILE GIT_REPOSITORY GIT_TAG GIT_REMOTE_NAME GIT_SUBMODULES GIT_SUBMODULES_RECURSE GIT_SHALLOW GIT_PROGRESS GIT_CONFIG GIT_REMOTE_UPDATE_STRATEGY
        SVN_REPOSITORY SVN_REVISION SVN_USERNAME SVN_PASSWORD SVN_TRUST_CERT HG_REPOSITORY HG_TAG CVS_REPOSITORY CVS_MODULE CVS_TAG UPDATE_COMMAND UPDATE_DISCONNECTED
        PATCH_COMMAND CONFIGURE_COMMAND CONFIGURE_ENVIRONMENT_MODIFICATION CMAKE_COMMAND CMAKE_GENERATOR CMAKE_GENERATOR_PLATFORM CMAKE_GENERATOR_TOOLSET
        CMAKE_GENERATOR_INSTANCE CMAKE_ARGS CMAKE_CACHE_ARGS CMAKE_CACHE_DEFAULT_ARGS SOURCE_SUBDIR CONFIGURE_HANDLED_BY_BUILD BUILD_COMMAND BUILD_ENVIRONMENT_MODIFICATION
        BUILD_IN_SOURCE BUILD_ALWAYS BUILD_BYPRODUCTS BUILD_JOB_SERVER_AWARE INSTALL_COMMAND INSTALL_ENVIRONMENT_MODIFICATION INSTALL_BYPRODUCTS INSTALL_JOB_SERVER_AWARE
        TEST_COMMAND TEST_ENVIRONMENT_MODIFICATION TEST_BEFORE_INSTALL TEST_AFTER_INSTALL TEST_EXCLUDE_FROM_MAIN LOG_DOWNLOAD LOG_UPDATE LOG_PATCH LOG_CONFIGURE
        LOG_BUILD LOG_INSTALL LOG_TEST LOG_MERGED_STDOUTERR LOG_OUTPUT_ON_FAILURE USES_TERMINAL_DOWNLOAD USES_TERMINAL_UPDATE USES_TERMINAL_PATCH USES_TERMINAL_CONFIGURE
        USES_TERMINAL_BUILD USES_TERMINAL_INSTALL USES_TERMINAL_TEST DEPENDS EXCLUDE_FROM_ALL STEP_TARGETS INDEPENDENT_STEP_TARGETS LIST_SEPARATOR EXTERNALPROJECT_INTERNAL_ARGUMENT_SEPARATOR
        SYSTEM OVERRIDE_FIND_PACKAGE
    ";
    KEYWORDS
        .split_ascii_whitespace()
        .any(|key| key.as_bytes() == value)
}
/// A configure-local index of FetchContent declarations and requested fetch rules.
pub(crate) struct FetchSession {
    declarations: BTreeMap<String, DeclaredFetch>,
    credentials: BTreeSet<String>,
    mode: FetchLockMode,
    offline: bool,
    prefetch: bool,
}
/// Population identity after the hook verifies the bundled call and command source.
#[derive(Clone, Copy)]
pub(crate) struct PopulationSite<'a> {
    /// Dependency name from the enclosing bundled call.
    pub(crate) dependency: &'a str,
    /// Whether FETCHCONTENT_SOURCE_DIR_<NAME> currently overrides population.
    pub(crate) source_override: bool,
    /// Repository resolved by the bundled CMP0150 logic for a relative declaration.
    pub(crate) effective_git_repository: Option<&'a str>,
}
impl FetchSession {
    /// Start a session with the evaluator settings and the Host offline setting.
    pub(crate) fn new(services: &Services, host: &dyn Host) -> Self {
        Self {
            declarations: BTreeMap::new(),
            credentials: BTreeSet::new(),
            mode: services.speed.fetch_lock,
            offline: host
                .env_get(b"WEFTI_FETCH_OFFLINE")
                .is_some_and(|value| value == "1"),
            prefetch: services.speed.fetch_prefetch,
        }
    }
    /// Record an expanded bundled FetchContent_Declare call. The first valid declaration wins.
    pub(crate) fn observe(
        &mut self,
        args: &[ExpandedArg],
    ) -> Result<Option<&DeclaredFetch>, BlockedFetch> {
        let Some((name, options)) = args.split_first() else {
            return Ok(None);
        };
        let Some(name) = text(&name.value).filter(|name| name.len() <= 256) else {
            return Ok(None);
        };
        let name = name.to_ascii_lowercase();
        if self.declarations.contains_key(&name) || self.credentials.contains(&name) {
            return Ok(None);
        }
        if declaration_options(options)
            .iter()
            .any(|(&key, values)| values.iter().any(|value| credentialed_option(key, value)))
        {
            self.credentials.insert(name.clone());
            return self.unportable(&name);
        }
        let Some(declaration) = parse_fetchcontent_declare(args) else {
            return Ok(None);
        };
        let std::collections::btree_map::Entry::Vacant(slot) =
            self.declarations.entry(declaration.name.clone())
        else {
            return Ok(None);
        };
        Ok(Some(slot.insert(declaration)))
    }
    fn unportable<T>(&self, name: &str) -> Result<Option<T>, BlockedFetch> {
        if self.persists_or_enforces() {
            Err(BlockedFetch {
                dependency: safe_name(name),
                endpoint: None,
                reason: BlockReason::CredentialedSource,
                offline: self.offline,
            })
        } else {
            Ok(None)
        }
    }
    fn skipped_source<T>(&self, dependency: &str, source: &str) -> Result<Option<T>, BlockedFetch> {
        if LockEntry::source_has_credentials(source) {
            self.unportable(dependency)
        } else {
            Ok(None)
        }
    }
    fn persists_or_enforces(&self) -> bool {
        self.offline || matches!(self.mode, FetchLockMode::Update | FetchLockMode::Frozen)
    }
    /// Find the observed declaration by its case-insensitive name.
    pub(crate) fn get(&self, name: &str) -> Option<&DeclaredFetch> {
        self.declarations.get(&name.to_ascii_lowercase())
    }
    /// Match a bundled file(DOWNLOAD) by dependency, URL, and hash.
    /// Pass the arguments after the URL. Stop on error.
    pub(crate) fn match_archive<'a>(
        &'a self,
        site: PopulationSite<'_>,
        url: &'a str,
        args: &'a [&'a [u8]],
    ) -> Result<Option<ArchiveTransfer<'a>>, BlockedFetch> {
        if credential_options(args) {
            return self.unportable(site.dependency);
        }
        if !portable_source(url) {
            return self.skipped_source(site.dependency, url);
        }
        let Some(declaration) = self.for_transfer(site) else {
            return Ok(None);
        };
        let DeclaredSource::Archive { urls, hash } = &declaration.source else {
            return Ok(None);
        };
        if !urls.iter().any(|candidate| candidate == url)
            || !matches_transfer_hash(hash.as_deref(), args)
        {
            return Ok(None);
        }
        Ok(Some(ArchiveTransfer {
            dependency: &declaration.name,
            urls,
            declared_hash: hash.as_deref(),
            url,
            args,
        }))
    }
    /// Reject unenforced transfers in Offline or Frozen mode.
    pub(crate) fn blocked(
        &self,
        site: PopulationSite<'_>,
        failure: BlockReason,
    ) -> Option<BlockedFetch> {
        if site.source_override || !(self.offline || self.mode == FetchLockMode::Frozen) {
            return None;
        }
        let endpoint = match self
            .get(site.dependency)
            .map(|declaration| &declaration.source)
        {
            Some(DeclaredSource::Archive { urls, .. }) => urls.first().map(String::as_str),
            Some(DeclaredSource::Git { repository, .. }) => Some(repository.as_str()),
            _ => None,
        };
        Some(BlockedFetch {
            dependency: safe_name(site.dependency),
            endpoint: endpoint.and_then(sanitize_url),
            reason: failure,
            offline: self.offline,
        })
    }
    fn for_transfer(&self, site: PopulationSite<'_>) -> Option<&DeclaredFetch> {
        let declaration = self.get(site.dependency)?;
        (!site.source_override && declaration.supported()).then_some(declaration)
    }
}
/// Arguments required for an archive cache lookup and the original transfer.
pub(crate) struct ArchiveTransfer<'a> {
    /// Dependency name used by the fetch lockfile.
    pub(crate) dependency: &'a str,
    /// All URLs in declaration order.
    pub(crate) urls: &'a [String],
    /// Original declared hash, when present.
    pub(crate) declared_hash: Option<&'a str>,
    /// Endpoint selected by this download attempt.
    pub(crate) url: &'a str,
    /// Original arguments after the URL, including the destination.
    pub(crate) args: &'a [&'a [u8]],
}
fn matches_transfer_hash(declared: Option<&str>, args: &[&[u8]]) -> bool {
    const OPTIONS: &str = "STATUS LOG TIMEOUT INACTIVITY_TIMEOUT TLS_VERIFY TLS_CAINFO TLS_VERSION NETRC NETRC_FILE HTTPHEADER";
    let Some((_, options)) = args.split_first().filter(|(path, _)| !path.is_empty()) else {
        return false;
    };
    let mut options = options.iter().copied();
    let mut actual = None;
    while let Some(option) = options.next() {
        if option == b"SHOW_PROGRESS" {
            continue;
        }
        let Some(value) = options.next() else {
            return false;
        };
        actual = match option {
            b"EXPECTED_HASH" if actual.is_none() => text(value).and_then(parse_hash),
            b"EXPECTED_MD5" if actual.is_none() => text(value).map(|hex| (HashAlgo::Md5, hex)),
            _ if OPTIONS
                .split_ascii_whitespace()
                .any(|key| key.as_bytes() == option) =>
            {
                continue;
            }
            _ => return false,
        };
        if actual.is_none() {
            return false;
        }
    }
    // The bundled script checks URL_HASH itself after file(DOWNLOAD) returns.
    actual.is_none_or(|(actual_algo, actual_hex)| {
        declared
            .and_then(parse_hash)
            .is_some_and(|(algo, hex)| algo == actual_algo && hex.eq_ignore_ascii_case(actual_hex))
    })
}
/// Reason a FetchContent transfer cannot proceed under the requested mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockReason {
    /// A content pin is required.
    Unpinned,
    /// The transfer would run custom or unsupported population code.
    Unsupported,
    /// The declaration cannot be written to a portable lockfile without secrets.
    CredentialedSource,
    /// The exact ordered source or checkout differs from the lockfile.
    LockMismatch,
    /// The expected content is absent from the local cache.
    CacheMiss,
    /// Git update cannot run with an enforced fetch pin.
    GitUpdate,
    /// Submodule transfer requires separate pins.
    GitSubmodules,
    /// A sub-build bypasses the direct population checks.
    SubBuild,
}
/// A diagnostic safe to display without the original transfer arguments or process output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BlockedFetch {
    dependency: String,
    endpoint: Option<String>,
    reason: BlockReason,
    offline: bool,
}
impl fmt::Display for BlockedFetch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match (self.reason, self.offline) {
            (BlockReason::CredentialedSource, _) => "FetchContent",
            (_, true) => "Offline fetch",
            _ => "Frozen fetch",
        };
        write!(formatter, "{mode} blocked for {}.", self.dependency)?;
        if let Some(endpoint) = &self.endpoint {
            write!(formatter, " Source {endpoint}.")?;
        }
        let source_var = source_dir_variable(&self.dependency);
        match self.reason {
            BlockReason::Unpinned => formatter.write_str(
                " Set URL_HASH for an archive, use a full Git commit ID, or record the pin with --fetch-lock=update.",
            ),
            BlockReason::Unsupported => write!(
                formatter,
                " This transfer cannot enforce a fetch pin. Set {source_var} to a pre-populated directory."
            ),
            BlockReason::CredentialedSource => write!(
                formatter,
                " Use a public source identity without credentials. Use a credential helper, a private netrc file, or a prepared {source_var} directory."
            ),
            BlockReason::GitUpdate => write!(
                formatter,
                " Git update requires network access outside the fetch pin. Use the locked checkout or a prepared {source_var} directory."
            ),
            BlockReason::GitSubmodules => write!(
                formatter,
                " Git submodule transfer requires separate pins. Use a prepared {source_var} directory."
            ),
            BlockReason::SubBuild => write!(
                formatter,
                " CMP0168 OLD runs a sub-build outside direct fetch checks. Set CMP0168 to NEW or use a prepared {source_var} directory."
            ),
            BlockReason::LockMismatch => formatter.write_str(
                " Restore wefti-fetch.lock or verify the source change and run --fetch-lock=update.",
            ),
            BlockReason::CacheMiss => formatter.write_str(
                " Seed the local fetch cache with the locked content or retry online if permitted.",
            ),
        }
    }
}
impl std::error::Error for BlockedFetch {}
fn safe_name(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
    {
        value.into()
    } else {
        "<dependency>".into()
    }
}
/// Build the `FETCHCONTENT_SOURCE_DIR_<UPPER>` variable name (matches `hermetic.rs`).
fn source_dir_variable(dependency: &str) -> String {
    let safe = safe_name(dependency);
    if safe == "<dependency>" || safe.is_empty() {
        "FETCHCONTENT_SOURCE_DIR_<NAME>".into()
    } else {
        format!("FETCHCONTENT_SOURCE_DIR_{}", safe.to_ascii_uppercase())
    }
}
/// Return a diagnostic URL identity without user info, path, query, or fragment.
pub(crate) fn sanitize_url(url: &str) -> Option<String> {
    LockEntry::display_endpoint(url)
}
fn credentialed_option(key: &[u8], value: &[u8]) -> bool {
    match key {
        b"URL" => list::iter(value, Empty::Drop)
            .any(|url| std::str::from_utf8(&url).is_ok_and(LockEntry::source_has_credentials)),
        b"GIT_REPOSITORY" | b"SVN_REPOSITORY" | b"HG_REPOSITORY" | b"CVS_REPOSITORY" => {
            std::str::from_utf8(value).is_ok_and(LockEntry::source_has_credentials)
        }
        b"HTTP_HEADER" => list::iter(value, Empty::Drop).any(|header| credential_header(&header)),
        b"HTTP_USERNAME" | b"HTTP_PASSWORD" | b"SVN_USERNAME" | b"SVN_PASSWORD" => {
            !value.is_empty()
        }
        b"GIT_CONFIG" => credential_git_config(value),
        _ => false,
    }
}
fn credential_git_config(value: &[u8]) -> bool {
    let value = value.to_ascii_lowercase();
    value.starts_with(b"url.")
        || (value.starts_with(b"http.") && value.windows(11).any(|part| part == b"extraheader"))
}
fn credential_header(value: &[u8]) -> bool {
    let name = value.split(|&b| b == b':').next().unwrap_or_default();
    value.starts_with(b"@")
        || secret_name(&String::from_utf8_lossy(name.trim_ascii()))
        || value.iter().any(u8::is_ascii_control)
}
fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    const MARKERS: &str = "token secret password passwd credential authorization api-key api_key apikey signature cookie";
    MARKERS
        .split_ascii_whitespace()
        .any(|marker| name.contains(marker))
}
fn credential_options(args: &[&[u8]]) -> bool {
    args.windows(2).any(|pair| match pair {
        [b"USERPWD", _] => true,
        [b"HTTPHEADER", value] => credential_header(value),
        _ => false,
    })
}
fn relative_repo(repository: &str) -> bool {
    repository.starts_with("../") && portable_source(repository)
}
/// Check a public archive or Git identity before transport or lockfile use.
pub(crate) fn portable_source(source: &str) -> bool {
    LockEntry::is_portable_source(source)
}
/// Convert the evaluator mode explicitly so the two defaults do not affect each other.
pub(crate) const fn lock_mode(mode: FetchLockMode) -> LockMode {
    match mode {
        FetchLockMode::Off => LockMode::Off,
        FetchLockMode::Auto => LockMode::Auto,
        FetchLockMode::Update => LockMode::Update,
        FetchLockMode::Frozen => LockMode::Frozen,
    }
}
/// Recognized Git commands from the bundled clone template.
pub(crate) enum GitTransfer<'a> {
    /// A clone of the observed repository with the original template options.
    Clone(GitClone<'a>),
    /// Checkout of the declared tag or commit.
    Checkout,
}
impl FetchSession {
    fn prefetch_source(&self, declaration: &DeclaredFetch) -> Option<PrefetchSource> {
        if !self.prefetch
            || self.offline
            || self.mode == FetchLockMode::Frozen
            || declaration.package_lookup
            || !declaration.supported()
            || declaration.transfer_settings
        {
            return None;
        }
        match &declaration.source {
            DeclaredSource::Archive {
                urls,
                hash: Some(hash),
            } => {
                let url = urls.first().filter(|url| portable_source(url))?.clone();
                Some(PrefetchSource::Url {
                    url,
                    hash: ContentHash::parse(hash).ok()?,
                })
            }
            DeclaredSource::Git { repository, .. }
                if portable_source(repository)
                    && (std::path::Path::new(repository).is_absolute()
                        || repository
                            .split_once(':')
                            .is_some_and(|(authority, _)| !authority.contains('/'))) =>
            {
                Some(PrefetchSource::Git {
                    repository: repository.clone(),
                    commit: declaration.git_commit()?.to_ascii_lowercase(),
                })
            }
            _ => None,
        }
    }
    /// Match a bundled Git clone or checkout. The hook verifies its working directory.
    pub(crate) fn match_git<'a>(
        &self,
        site: PopulationSite<'_>,
        program: &[u8],
        git_executable: &[u8],
        args: &'a [BString],
    ) -> Result<Option<GitTransfer<'a>>, BlockedFetch> {
        if program.is_empty() || program != git_executable {
            return Ok(None);
        }
        if args.iter().any(|value| credential_git_config(value))
            || args.iter().any(|value| value == "clone")
                && matches!(args, [.., repository, _] if credentialed_option(b"GIT_REPOSITORY", repository))
        {
            return self.unportable(site.dependency);
        }
        let Some(declaration) = self.for_transfer(site) else {
            return Ok(None);
        };
        let DeclaredSource::Git {
            repository, tag, ..
        } = &declaration.source
        else {
            return Ok(None);
        };
        let repository = match (relative_repo(repository), site.effective_git_repository) {
            (true, Some(effective)) => effective,
            (true, None) => return Ok(None),
            (false, _) => repository,
        };
        if !portable_source(repository) {
            return self.skipped_source(site.dependency, repository);
        }
        Ok(if let Some(clone) = classify_git_clone(args) {
            GitEntry::same_repository(repository, clone.repository)
                .then_some(GitTransfer::Clone(clone))
        } else {
            (classify_git_checkout(args) == Some(tag.as_deref().unwrap_or("master")))
                .then_some(GitTransfer::Checkout)
        })
    }
}
impl ArchiveTransfer<'_> {
    fn is_portable(&self) -> bool {
        self.urls.iter().all(|url| portable_source(url))
            && portable_source(self.url)
            && !credential_options(self.args)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use wefti_syntax::ArgKind;
    const SITE: PopulationSite<'static> = PopulationSite {
        dependency: "pkg",
        source_override: false,
        effective_git_repository: None,
    };
    fn args(values: &[&str]) -> Vec<ExpandedArg> {
        values
            .iter()
            .map(|value| ExpandedArg {
                value: (*value).into(),
                kind: ArgKind::Quoted,
                line: 1,
            })
            .collect()
    }
    #[test]
    fn maps_file_urls_with_and_without_a_drive_letter() {
        use archive::local_url_path;
        assert_eq!(local_url_path("file:///work/a.tgz"), Some("/work/a.tgz"));
        assert_eq!(
            local_url_path("file:///C:/work/a.tgz"),
            Some("C:/work/a.tgz")
        );
        assert_eq!(
            local_url_path("file://C:/work/a.tgz"),
            Some("C:/work/a.tgz")
        );
        assert_eq!(local_url_path("relative/a.tgz"), Some("relative/a.tgz"));
        assert_eq!(local_url_path("https://example.org/a.tgz"), None);
    }
    #[test]
    fn parses_mirrors_and_md5_with_an_explicit_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        let host = wefti_host::PureHost::default();
        let mut session = FetchSession::new(&Services::default(), &host);
        session.mode = FetchLockMode::Frozen;
        let url = "https://example.org/b";
        let md5 = "900150983cd24fb0d6963f7d28e17f72";
        let mirrors = format!("https://example.org/a;{url}");
        let destination = if cfg!(windows) {
            "C:/destination"
        } else {
            "/destination"
        };
        let input = args(&[
            "Pkg",
            "URL",
            &mirrors,
            "URL_MD5",
            md5,
            "SOURCE_DIR",
            destination,
        ]);
        assert!(session.observe(&input)?.is_some());
        assert!(session.observe(&input)?.is_none());
        let transfer = session
            .match_archive(SITE, url, &[b"archive"])?
            .ok_or("missing transfer")?;
        assert_eq!(transfer.urls, ["https://example.org/a", url]);
        assert_eq!(transfer.declared_hash, Some(format!("MD5={md5}").as_str()));
        let options = [b"file".as_slice(), b"HTTPHEADER", b"authorization: private"];
        assert!(session.match_archive(SITE, url, &options).is_err());
        assert!(session.blocked(SITE, BlockReason::GitSubmodules).is_some());
        session.mode = FetchLockMode::Off;
        assert!(session.match_archive(SITE, url, &options)?.is_none());
        Ok(())
    }
    #[test]
    fn allows_public_source_identities() {
        let urls = [
            "https://github.com/huggingface/tokenizers",
            "https://gitlab.gnome.org/GNOME/libsecret.git",
            "https://github.com/cookiecutter/cookiecutter",
            "https://codeload.github.com/fmtlib/fmt/tar.gz/40626af88bd7df9a5fb80be7b25ac85b122d6c21",
            "https://gitlab.gnome.org/GNOME/libsecret/-/archive/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/libsecret.tar.gz",
            "https://github.com/adoptium/temurin17-binaries/releases/tag/jdk-17.0.16%2B8",
        ];
        assert!(urls.into_iter().all(portable_source));
    }

    #[test]
    fn blocked_fetch_formats_real_source_dir_variable_without_placeholders() {
        let blocked = BlockedFetch {
            dependency: "dep".into(),
            endpoint: sanitize_url("file:///tmp/work/dep.tar.gz"),
            reason: BlockReason::Unsupported,
            offline: false,
        };
        let rendered = blocked.to_string();
        assert!(rendered.contains("FETCHCONTENT_SOURCE_DIR_DEP"));
        assert!(rendered.contains("file://…/dep.tar.gz"));
        assert!(!rendered.contains("<NAME>"));
        assert!(!rendered.contains("<source>"));

        let no_endpoint = BlockedFetch {
            dependency: "dep".into(),
            endpoint: None,
            reason: BlockReason::Unsupported,
            offline: false,
        };
        let rendered_none = no_endpoint.to_string();
        assert!(rendered_none.contains("FETCHCONTENT_SOURCE_DIR_DEP"));
        assert!(!rendered_none.contains("Source "));
        assert!(!rendered_none.contains("<NAME>"));
        assert!(!rendered_none.contains("<source>"));
    }
}

#[cfg(test)]
mod activation_tests;

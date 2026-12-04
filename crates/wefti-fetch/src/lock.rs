use std::{
    borrow::Cow,
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use wefti_host::{Follow, Host, ReadRange, path::to_native};
use wefti_json::{
    FieldError, FromJson, Object, ReadOptions, ToJson, Value, array_bounded, deny_unknown, object,
    opt, opt_or_else, parse, req, req_value, write_pretty_utf8,
};
use wefti_store::Digest;

use crate::{
    ArchiveCache, ArchiveResult, ContentHash, FetchError, GitMirror, LockMode,
    archive::confirmed,
    atomic_write,
    error::{has_url_suffix, sanitized_url},
    git::is_commit,
    invalid,
};

/// Name of the unified project lockfile.
pub const LOCK_FILE_NAME: &str = "wefti.lock";
/// Name of the fetch lockfile used before the unified schema.
pub const LEGACY_LOCK_FILE_NAME: &str = "wefti-fetch.lock";
const SCHEMA: &str = "wefti.lock.v1";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
const MAX_URLS: usize = 32;
const LOCK_READ_OPTIONS: ReadOptions = ReadOptions {
    allow_comments: false,
    dup_keys_last_wins: false,
};

fn sha256_name() -> String {
    "SHA256".into()
}

/// A locked archive and its source URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlEntry {
    /// Primary URL followed by fallback URLs in declaration order.
    pub urls: Vec<String>,
    /// SHA-256 content digest.
    pub sha256: Digest,
    /// Lockfile digest algorithm. Version 1 accepts only `SHA256`.
    pub algo: String,
    /// Size of the archive in bytes.
    pub size: u64,
}

impl UrlEntry {
    /// Record the identity of downloaded archive bytes.
    pub fn from_bytes(urls: Vec<String>, bytes: &[u8]) -> Self {
        Self::from_digest(urls, Digest::hash(bytes), bytes.len() as u64)
    }

    /// Record the SHA-256 digest and length of a verified archive.
    pub fn from_digest(urls: Vec<String>, sha256: Digest, size: u64) -> Self {
        Self {
            urls,
            sha256,
            algo: sha256_name(),
            size,
        }
    }

    fn to_object_entries(&self) -> Vec<(&'static str, Value)> {
        let mut entries = vec![
            ("urls", self.urls.to_json()),
            ("sha256", Value::string(self.sha256.to_hex())),
            ("size", self.size.to_json()),
        ];
        if self.algo != "SHA256" {
            entries.push(("algo", self.algo.to_json()));
        }
        entries
    }

    fn from_object(obj: &Object, allowed: &[&str]) -> Result<Self, FieldError> {
        deny_unknown(obj, allowed)?;
        let urls =
            array_bounded(req_value(obj, "urls")?, MAX_URLS).map_err(|err| err.in_field("urls"))?;
        let hex =
            wefti_json::str(req_value(obj, "sha256")?).map_err(|err| err.in_field("sha256"))?;
        let sha256 = Digest::from_hex(hex)
            .ok_or_else(|| FieldError::invalid("Expected 64 hex digits.").in_field("sha256"))?;
        let algo = opt_or_else(obj, "algo", sha256_name)?;
        let size = req(obj, "size")?;
        Ok(Self {
            urls,
            sha256,
            algo,
            size,
        })
    }
}

impl ToJson for UrlEntry {
    fn to_json(&self) -> Value {
        Value::object_from(self.to_object_entries())
    }
}

impl FromJson for UrlEntry {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        Self::from_object(object(value)?, &["urls", "sha256", "algo", "size"])
    }
}

/// A locked Git source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitEntry {
    /// Git repository URL.
    pub repository: String,
    /// Tag, branch, or commit specified by the project.
    pub tag: Option<String>,
    /// Full 40-digit Git commit ID.
    pub commit: String,
}

impl GitEntry {
    /// Compare repository spellings with the same Git transport identity.
    pub fn same_repository(left: &str, right: &str) -> bool {
        fn identity(repository: &str) -> String {
            let (scheme, host, path) = source_parts(repository);
            let host = host.to_ascii_lowercase();
            match scheme {
                "" => repository.into(),
                "ssh" if !repository.contains("://") && !path.starts_with('/') => {
                    format!("{host}:{path}")
                }
                _ => format!("{scheme}://{host}{path}"),
            }
        }
        identity(left) == identity(right)
    }

    fn to_object_entries(&self) -> Vec<(&'static str, Value)> {
        let mut entries = vec![
            ("repository", self.repository.to_json()),
            ("commit", self.commit.to_json()),
        ];
        if let Some(tag) = &self.tag {
            entries.push(("tag", tag.to_json()));
        }
        entries
    }

    fn from_object(obj: &Object, allowed: &[&str]) -> Result<Self, FieldError> {
        deny_unknown(obj, allowed)?;
        Ok(Self {
            repository: req(obj, "repository")?,
            tag: opt(obj, "tag")?,
            commit: req(obj, "commit")?,
        })
    }
}

impl ToJson for GitEntry {
    fn to_json(&self) -> Value {
        Value::object_from(self.to_object_entries())
    }
}

impl FromJson for GitEntry {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        Self::from_object(object(value)?, &["repository", "tag", "commit"])
    }
}

/// A dependency in a version 1 lockfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockEntry {
    /// Archive source.
    Url(UrlEntry),
    /// Git source.
    Git(GitEntry),
}

impl ToJson for LockEntry {
    fn to_json(&self) -> Value {
        let entries = match self {
            Self::Url(entry) => {
                let mut entries = entry.to_object_entries();
                entries.push(("kind", Value::string("url")));
                entries
            }
            Self::Git(entry) => {
                let mut entries = entry.to_object_entries();
                entries.push(("kind", Value::string("git")));
                entries
            }
        };
        Value::object_from(entries)
    }
}

impl FromJson for LockEntry {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        let kind = wefti_json::str(req_value(obj, "kind")?).map_err(|err| err.in_field("kind"))?;
        match kind {
            "url" => UrlEntry::from_object(obj, &["kind", "urls", "sha256", "algo", "size"])
                .map(Self::Url),
            "git" => {
                GitEntry::from_object(obj, &["kind", "repository", "tag", "commit"]).map(Self::Git)
            }
            other => Err(
                FieldError::invalid(format!("unknown lock entry kind '{other}'")).in_field("kind"),
            ),
        }
    }
}

impl LockEntry {
    /// Check whether the source can be stored as a public lockfile identity.
    pub fn is_portable_source(source: &str) -> bool {
        if !valid_text(source) || source.starts_with('-') || Self::source_has_credentials(source) {
            return false;
        }
        let (scheme, host, path) = source_parts(source);
        let valid = match scheme {
            "" => {
                !path.contains(':')
                    || path.starts_with('/')
                    || matches!(path.as_bytes(), [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
                    || rooted_unc(path)
            }
            "file" => {
                matches!(host, "" | "localhost")
                    || (matches!(host.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic())
                        && path.starts_with('/'))
            }
            "ssh" => valid_host(&percent_decode(ssh_host(host))),
            "http" | "https" | "ftp" | "ftps" | "git" => valid_host(&percent_decode(host)),
            _ => false,
        };
        valid && (scheme.is_empty() || !path.contains('\\'))
    }

    /// Check whether a declared HTTPS archive URL is public and has no parent path segment.
    #[must_use]
    pub fn is_public_https_archive(url: &str) -> bool {
        let (scheme, _, path) = source_parts(url);
        scheme == "https"
            && Self::is_portable_source(url)
            && !percent_decode(path)
                .split(['/', '\\'])
                .any(|segment| segment == "..")
    }

    /// Check for user info, URL suffixes, and recognized credential forms.
    pub fn source_has_credentials(source: &str) -> bool {
        let (scheme, authority, path) = source_parts(source);
        let host = if scheme == "ssh" {
            ssh_host(authority)
        } else {
            authority
        };
        let decoded = percent_decode(host);
        decoded.contains(['@', '/', '\\'])
            || decoded.matches(':').count() > host.matches(':').count()
            || decoded.split(':').any(token_segment)
            || (!scheme.is_empty() && path.contains(['?', '#']))
            || percent_decode(path).split(['/', '\\', ';']).any(|segment| {
                segment
                    .split_once('=')
                    .is_some_and(|(name, _)| credential_key(name))
                    || segment.split('=').any(token_segment)
            })
    }

    /// Return a safe scheme/host or local file basename for diagnostics, or `None` if unavailable.
    pub fn display_endpoint(source: &str) -> Option<String> {
        let (scheme, authority, path) = source_parts(source);
        if scheme == "file" {
            let clean = path.split(['?', '#']).next().unwrap_or(path);
            let base = clean.rsplit(['/', '\\']).find(|part| !part.is_empty())?;
            if base
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            {
                return Some(format!("file://…/{base}"));
            }
            return None;
        }
        let host = authority.rsplit('@').next().unwrap_or_default();
        if matches!(scheme, "https" | "http" | "ftp" | "ftps" | "ssh" | "git")
            && valid_host(host)
            && !host.split(':').any(token_segment)
        {
            Some(format!("{scheme}://{host}"))
        } else {
            None
        }
    }

    /// Return the scheme and host for diagnostics, or a placeholder if the host is invalid.
    pub fn source_endpoint(source: &str) -> String {
        Self::display_endpoint(source).unwrap_or_else(|| "<source>".into())
    }

    fn redact_legacy_identity(&mut self) {
        // Older version 1 lockfiles may contain transport credentials.
        match self {
            Self::Url(entry) => {
                for url in &mut entry.urls {
                    if valid_text(url) {
                        *url = transport_identity(url);
                    }
                }
            }
            Self::Git(entry) if valid_text(&entry.repository) => {
                entry.repository = transport_identity(&entry.repository);
            }
            Self::Git(_) => {}
        }
    }

    fn validate(&self) -> bool {
        match self {
            Self::Url(entry) => {
                entry.algo == "SHA256"
                    && !entry.urls.is_empty()
                    && entry.urls.len() <= MAX_URLS
                    && entry.urls.iter().all(|url| Self::is_portable_source(url))
            }
            Self::Git(entry) => {
                Self::is_portable_source(&entry.repository)
                    && entry.tag.as_deref().is_none_or(valid_text)
                    && is_commit(&entry.commit)
            }
        }
    }
}

fn valid_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 8192 && !value.chars().any(char::is_control)
}

fn rooted_unc(path: &str) -> bool {
    let mut parts = path.split(['/', '\\']);
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(""), Some(""), Some(server), Some(share)) if !server.is_empty() && !share.is_empty())
}

fn source_parts(source: &str) -> (&str, &str, &str) {
    if let Some((scheme, rest)) = source.split_once("://") {
        let (host, path) = rest.split_at(rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len()));
        return (scheme, host, path);
    }
    if let Some((host, path)) = source.split_once(':')
        && !host.contains(['/', '\\'])
        && host.len() > 1
        && !path.starts_with(':')
        && !path.is_empty()
    {
        return ("ssh", host, path);
    }
    ("", "", source)
}

fn ssh_host(host: &str) -> &str {
    host.strip_prefix("git@").unwrap_or(host)
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
}

fn percent_decode(value: &str) -> Cow<'_, str> {
    let Some((head, tail)) = value.split_once('%') else {
        return Cow::Borrowed(value);
    };
    let mut decoded = String::from(head);
    for part in tail.split('%') {
        if let Some((hex, rest)) = part.split_at_checked(2)
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(char::from(byte));
            decoded.push_str(rest);
        } else {
            decoded.push('%');
            decoded.push_str(part);
        }
    }
    Cow::Owned(decoded)
}

fn credential_key(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "token"
            | "access_token"
            | "auth_token"
            | "private_token"
            | "password"
            | "passwd"
            | "secret"
            | "credential"
            | "authorization"
            | "api-key"
            | "api_key"
            | "apikey"
            | "signature"
            | "cookie"
    )
}

fn token_segment(segment: &str) -> bool {
    let bare = segment.split_once('.').map_or(segment, |(head, _)| head);
    for (prefix, len, extra) in [
        ("ghp_", 36, ""),
        ("gho_", 36, ""),
        ("ghu_", 36, ""),
        ("ghs_", 36, ""),
        ("ghr_", 36, ""),
        ("github_pat_", 82, "_"),
        ("glpat-", 20, "-_"),
    ] {
        if let Some(token) = bare.strip_prefix(prefix) {
            return token.len() == len
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || extra.as_bytes().contains(&b));
        }
    }
    let base64url = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    let mut parts = segment.split('.');
    matches!((parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(header), Some(payload), Some(signature), None)
            if header.starts_with("eyJ") && base64url(header) && base64url(payload) && base64url(signature))
}

fn transport_identity(source: &str) -> String {
    // Older callers can supply user info for transport. Validate the public identity again.
    if LockEntry::is_portable_source(source) {
        source.to_owned()
    } else {
        sanitized_url(source)
    }
}

fn portable_urls(urls: &[&str]) -> Result<Vec<String>, &'static str> {
    if urls.is_empty() || urls.len() > MAX_URLS || urls.iter().any(|url| !valid_text(url)) {
        return Err("Supply a valid ordered URL declaration.");
    }
    let urls = urls
        .iter()
        .map(|url| transport_identity(url))
        .collect::<Vec<_>>();
    if urls.iter().all(|url| LockEntry::is_portable_source(url)) {
        Ok(urls)
    } else {
        Err("Supply a portable URL identity and pass credentials through the transport.")
    }
}

fn valid_name(name: &str) -> bool {
    name.len() <= 256 && valid_text(name) && name == name.to_ascii_lowercase()
}

/// A dependency declared by the native dependency commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredEntry {
    /// Dependency name as written in CMake.
    pub name: String,
    /// Dependency source, such as a GitHub shorthand, HTTPS URL, or find package.
    pub spec: String,
    /// Library name passed to `target_link_libraries`.
    pub link_target: Option<String>,
    /// Project target to which the library is linked.
    pub cmake_target: Option<String>,
    /// Link visibility in CMake.
    pub visibility: String,
    /// Components passed to `find_package`.
    pub components: Vec<String>,
    /// Full Git commit used in the declaration.
    pub pinned_commit: Option<String>,
    /// Git ref supplied by the user or registry.
    pub tag: Option<String>,
    /// SHA-256 digest used in an archive declaration.
    pub sha256: Option<String>,
}

impl ToJson for DeclaredEntry {
    fn to_json(&self) -> Value {
        let mut fields = vec![
            ("name", self.name.to_json()),
            ("spec", self.spec.to_json()),
            ("visibility", self.visibility.to_json()),
        ];
        for (key, value) in [
            ("link_target", &self.link_target),
            ("cmake_target", &self.cmake_target),
            ("pinned_commit", &self.pinned_commit),
            ("tag", &self.tag),
            ("sha256", &self.sha256),
        ] {
            if let Some(value) = value {
                fields.push((key, value.to_json()));
            }
        }
        if !self.components.is_empty() {
            fields.push(("components", self.components.to_json()));
        }
        Value::object_from(fields)
    }
}

impl FromJson for DeclaredEntry {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(
            obj,
            &[
                "name",
                "spec",
                "link_target",
                "cmake_target",
                "visibility",
                "components",
                "pinned_commit",
                "tag",
                "sha256",
            ],
        )?;
        Ok(Self {
            name: req(obj, "name")?,
            spec: req(obj, "spec")?,
            link_target: opt(obj, "link_target")?,
            cmake_target: opt(obj, "cmake_target")?,
            visibility: req(obj, "visibility")?,
            components: opt_or_else(obj, "components", Vec::new)?,
            pinned_commit: opt(obj, "pinned_commit")?,
            tag: opt(obj, "tag")?,
            sha256: opt(obj, "sha256")?,
        })
    }
}

impl DeclaredEntry {
    fn validate(&self, key: &str) -> bool {
        valid_name(key)
            && self.name.eq_ignore_ascii_case(key)
            && valid_text(&self.spec)
            && (!self.spec.contains("://") || LockEntry::is_public_https_archive(&self.spec))
            && matches!(self.visibility.as_str(), "PRIVATE" | "PUBLIC" | "INTERFACE")
            && self.components.len() <= MAX_ENTRIES
            && self.components.iter().all(|part| valid_text(part))
            && [&self.link_target, &self.cmake_target, &self.tag]
                .into_iter()
                .all(|field| field.as_deref().is_none_or(valid_text))
            && self.pinned_commit.as_deref().is_none_or(is_commit)
            && self.sha256.as_deref().is_none_or(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    }
}

/// Version 1 project lockfile. Dependency names are ASCII case-insensitive.
#[derive(Clone, Debug, Eq)]
pub struct LockFile {
    version: u32,
    unified: bool,
    entries: BTreeMap<String, LockEntry>,
    /// Dependencies recorded by the native dependency commands, keyed by lowercase name.
    pub declared: BTreeMap<String, DeclaredEntry>,
    /// Whether the native dependency commands inserted the FetchContent include.
    pub added_fetch_content_include: bool,
}

impl PartialEq for LockFile {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.entries == other.entries
            && self.declared == other.declared
            && self.added_fetch_content_include == other.added_fetch_content_include
    }
}

impl Default for LockFile {
    fn default() -> Self {
        Self {
            version: 1,
            unified: false,
            entries: BTreeMap::new(),
            declared: BTreeMap::new(),
            added_fetch_content_include: false,
        }
    }
}

impl ToJson for LockFile {
    fn to_json(&self) -> Value {
        let mut fields = vec![
            ("version", self.version.to_json()),
            ("entries", self.entries.to_json()),
        ];
        if self.unified || !self.declared.is_empty() || self.added_fetch_content_include {
            fields.push(("schema", SCHEMA.to_json()));
            fields.push(("declared", self.declared.to_json()));
        }
        if self.added_fetch_content_include {
            fields.push(("added_fetch_content_include", true.to_json()));
        }
        Value::object_from(fields)
    }
}

impl FromJson for LockFile {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let obj = object(value)?;
        deny_unknown(
            obj,
            &[
                "schema",
                "version",
                "entries",
                "declared",
                "added_fetch_content_include",
            ],
        )?;
        let schema: Option<String> = opt(obj, "schema")?;
        let unified = match schema.as_deref() {
            None => false,
            Some(SCHEMA) => true,
            Some(_) => {
                return Err(
                    FieldError::invalid("Unsupported project lockfile schema.").in_field("schema")
                );
            }
        };
        let version: u32 = if unified {
            opt_or_else(obj, "version", || 1)?
        } else {
            req(obj, "version")?
        };
        let declared: BTreeMap<String, DeclaredEntry> =
            opt_or_else(obj, "declared", BTreeMap::new)?;
        let added_fetch_content_include =
            opt_or_else(obj, "added_fetch_content_include", || false)?;
        validate_declared(&declared)
            .map_err(|error| FieldError::invalid(error.to_string()).in_field("declared"))?;
        if !unified && (!declared.is_empty() || added_fetch_content_include) {
            return Err(
                FieldError::invalid("Declared dependencies require the unified schema.")
                    .in_field("schema"),
            );
        }
        let entries_obj =
            object(req_value(obj, "entries")?).map_err(|err| err.in_field("entries"))?;
        if entries_obj.len() > MAX_ENTRIES {
            return Err(
                FieldError::invalid("Fetch lockfile exceeds the entry limit.").in_field("entries"),
            );
        }
        let mut file = Self {
            version,
            unified,
            entries: BTreeMap::new(),
            declared,
            added_fetch_content_include,
        };
        for (raw_key, raw_entry) in entries_obj {
            let raw_name = std::str::from_utf8(raw_key.as_slice()).map_err(|_| {
                FieldError::invalid("Dependency name is not valid UTF-8.").in_field("entries")
            })?;
            let name = raw_name.to_ascii_lowercase();
            if file.get(&name).is_some() {
                return Err(
                    FieldError::invalid("Duplicate fetch dependency name.").in_field("entries")
                );
            }
            let mut entry = LockEntry::from_json(raw_entry)
                .map_err(|err| err.in_field(raw_name).in_field("entries"))?;
            entry.redact_legacy_identity();
            file.insert(&name, entry).map_err(|err| {
                FieldError::invalid(err.to_string())
                    .in_field(raw_name)
                    .in_field("entries")
            })?;
        }
        Ok(file)
    }
}

impl LockFile {
    /// Parse bounded, versioned JSON and reject unknown or duplicate fields.
    pub fn parse(bytes: &[u8]) -> Result<Self, FetchError> {
        if bytes.len() > MAX_BYTES {
            return Err(invalid("Fetch lockfile exceeds the size limit."));
        }
        if std::str::from_utf8(bytes).is_err() {
            return Err(invalid("Invalid fetch lockfile: input is not valid UTF-8."));
        }
        let value = parse(bytes, &LOCK_READ_OPTIONS).map_err(|error| {
            invalid(format!(
                "Invalid fetch lockfile at line {}, column {} ({}).",
                error.line, error.column, error.message,
            ))
        })?;
        let file = Self::from_json(&value)
            .map_err(|error| invalid(format!("Invalid fetch lockfile ({error}).")))?;
        if file.version != 1 {
            return Err(invalid("Unsupported fetch lockfile version."));
        }
        Ok(file)
    }

    /// Serialize with sorted keys and a final line feed.
    pub fn to_json(&self) -> Result<Vec<u8>, FetchError> {
        validate_declared(&self.declared)?;
        let value = <Self as ToJson>::to_json(self);
        let mut bytes: Vec<u8> = write_pretty_utf8(&value)
            .map_err(|error| invalid(error.to_string()))?
            .into();
        bytes.push(b'\n');
        if bytes.len() > MAX_BYTES {
            return Err(invalid("Fetch lockfile exceeds the size limit."));
        }
        Ok(bytes)
    }

    /// Read the unified lockfile, or the legacy file if the unified file is absent.
    pub fn load_project(host: &dyn Host, source_dir: &Path) -> Result<Option<Self>, FetchError> {
        project_lock(host, source_dir).map(|(_, file)| file)
    }

    /// Publish the unified lockfile if the project lock still matches `original`.
    ///
    /// Remove an empty lockfile. If this update migrates a legacy lockfile, remove it
    /// after the new file is in place.
    pub fn save_project(
        &self,
        host: &dyn Host,
        source_dir: &Path,
        original: Option<&Self>,
    ) -> Result<(), FetchError> {
        let path = source_dir.join(LOCK_FILE_NAME);
        let _guard = lock_for_write(host, &path)?;
        let legacy = source_dir.join(LEGACY_LOCK_FILE_NAME);
        let current = read(host, &path)?;
        let _legacy_guard = current
            .is_none()
            .then(|| lock_for_write(host, &legacy))
            .transpose()?;
        let migrating = current.is_none();
        let previous = if migrating {
            read(host, &legacy)?
        } else {
            current
        };
        if previous.as_ref() != original {
            return Err(FetchError::Lock {
                path,
                dependency: None,
                detail: "The project lockfile changed. Run the command again.".into(),
            });
        }
        if self.entries.is_empty()
            && self.declared.is_empty()
            && !self.added_fetch_content_include
            && (migrating || lock_absent(host, &legacy)?)
        {
            return if migrating {
                remove_lock(host, &legacy)
            } else {
                remove_lock(host, &path)
            };
        }

        let mut unified = self.clone();
        unified.unified = true;
        atomic_write(host, &path, &unified.to_json()?)
            .map_err(|error| write_error(&path, error))?;
        if migrating
            && previous.is_some()
            && let Err(error) = remove_lock(host, &legacy)
        {
            remove_lock(host, &path)?;
            return Err(error);
        }
        Ok(())
    }

    /// Remove a resolved fetch pin if it matches the pin in a native declaration.
    pub fn remove_declared_fetch_entry(&mut self, declared: &DeclaredEntry) {
        let owned = match self.get(&declared.name) {
            Some(LockEntry::Git(entry)) => {
                declared.pinned_commit.as_deref() == Some(entry.commit.as_str())
                    && entry.tag.as_deref() == Some(entry.commit.as_str())
            }
            Some(LockEntry::Url(entry)) => {
                entry.urls.as_slice() == [declared.spec.as_str()]
                    && declared.sha256.as_deref().and_then(Digest::from_hex) == Some(entry.sha256)
            }
            None => false,
        };
        if owned {
            self.entries.remove(&declared.name.to_ascii_lowercase());
        }
    }

    /// Look up a dependency by its declaration name.
    pub fn get(&self, name: &str) -> Option<&LockEntry> {
        self.entries.get(&name.to_ascii_lowercase())
    }

    /// Insert or replace a dependency after validation.
    pub fn insert(&mut self, name: &str, entry: LockEntry) -> Result<(), FetchError> {
        let name = name.to_ascii_lowercase();
        if !valid_name(&name) || !entry.validate() {
            return Err(invalid("Invalid fetch lock entry."));
        }
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&name) {
            return Err(invalid("Fetch lockfile exceeds the entry limit."));
        }
        self.entries.insert(name, entry);
        Ok(())
    }
}

fn validate_declared(entries: &BTreeMap<String, DeclaredEntry>) -> Result<(), FetchError> {
    if entries.len() > MAX_ENTRIES {
        return Err(invalid(
            "Project lockfile exceeds the declared dependency limit.",
        ));
    }
    if entries.iter().any(|(key, entry)| !entry.validate(key)) {
        return Err(invalid(
            "Invalid declared dependency in the project lockfile.",
        ));
    }
    Ok(())
}

fn project_lock(
    host: &dyn Host,
    source_dir: &Path,
) -> Result<(PathBuf, Option<LockFile>), FetchError> {
    let unified = source_dir.join(LOCK_FILE_NAME);
    if let Some(file) = read(host, &unified)? {
        return Ok((unified, Some(file)));
    }
    // A fetch-only project can continue to use the legacy schema during migration.
    let legacy = source_dir.join(LEGACY_LOCK_FILE_NAME);
    let file = read(host, &legacy)?;
    Ok((legacy, file))
}

fn write_error(path: &Path, cause: FetchError) -> FetchError {
    FetchError::LockWrite {
        path: path.to_owned(),
        cause: Box::new(cause),
    }
}

fn lock_for_write(
    host: &dyn Host,
    path: &Path,
) -> Result<Box<dyn wefti_host::FileLockGuard>, FetchError> {
    host.lock_file(
        &path.with_added_extension("guard"),
        Some(Duration::from_secs(10)),
    )
    .map_err(|error| write_error(path, error.into()))
}

fn lock_absent(host: &dyn Host, path: &Path) -> Result<bool, FetchError> {
    match host.metadata(path, Follow::No) {
        Ok(_) => Ok(false),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(true),
        Err(error) => Err(write_error(path, error.into())),
    }
}

fn remove_lock(host: &dyn Host, path: &Path) -> Result<(), FetchError> {
    match host.remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(write_error(path, error.into())),
    }
}

/// Outcome of committing recorded updates from a [`LockSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReport {
    /// Lockfile path evaluated by this session.
    pub path: PathBuf,
    /// Whether the lockfile on disk was created or updated.
    pub written: bool,
    /// Lowercase dependency names recorded by this session.
    pub pinned: Vec<String>,
}

/// Lockfile state for one configure. Call [Self::commit] after a successful configure.
pub struct LockSession<'a> {
    host: LockHost<'a>,
    mode: LockMode,
    path: PathBuf,
    project: Option<PathBuf>,
    original: LockFile,
    updates: LockFile,
}

enum LockHost<'a> {
    Borrowed(&'a dyn Host),
    Shared(Arc<dyn Host>),
}

impl LockHost<'_> {
    fn host(&self) -> &dyn Host {
        match self {
            Self::Borrowed(host) => *host,
            Self::Shared(host) => host.as_ref(),
        }
    }
}

impl LockSession<'static> {
    /// Keep the host and lockfile snapshot for the duration of a configure.
    pub fn open_shared(
        host: Arc<dyn Host>,
        source_dir: &Path,
        mode: LockMode,
    ) -> Result<Self, FetchError> {
        Self::open_with(LockHost::Shared(host), source_dir, mode)
    }
}

impl<'a> LockSession<'a> {
    /// Read the lockfile at a project path or the host's `WEFTI_FETCH_LOCK_FILE` override.
    pub fn open(host: &'a dyn Host, source_dir: &Path, mode: LockMode) -> Result<Self, FetchError> {
        Self::open_with(LockHost::Borrowed(host), source_dir, mode)
    }

    fn open_with(
        host: LockHost<'a>,
        source_dir: &Path,
        mode: LockMode,
    ) -> Result<Self, FetchError> {
        let fs = host.host();
        let override_path = fs
            .env_get(b"WEFTI_FETCH_LOCK_FILE")
            .filter(|value| !value.is_empty())
            .map(|value| source_dir.join(to_native(&value)));
        let (path, file) = match (&override_path, mode) {
            (Some(path), LockMode::Off) => (path.clone(), None),
            (Some(path), _) => (path.clone(), read(fs, path)?),
            (None, LockMode::Off) => (source_dir.join(LOCK_FILE_NAME), None),
            (None, _) => project_lock(fs, source_dir)?,
        };
        if mode == LockMode::Frozen && file.is_none() {
            return Err(FetchError::Lock {
                path,
                dependency: None,
                detail: "Frozen mode requires a project lockfile.".into(),
            });
        }
        Ok(Self {
            host,
            mode,
            path,
            project: override_path.is_none().then(|| source_dir.to_owned()),
            original: file.unwrap_or_default(),
            updates: LockFile::default(),
        })
    }

    /// Return the lockfile as read at the start of the configure.
    pub fn snapshot(&self) -> &LockFile {
        &self.original
    }

    /// Return the pinned commit for a matching declaration in frozen mode.
    pub fn git_pin(
        &self,
        name: &str,
        repository: &str,
        tag: Option<&str>,
    ) -> Result<Option<&str>, FetchError> {
        if self.mode != LockMode::Frozen {
            return Ok(None);
        }
        let identity = transport_identity(repository);
        let endpoint = LockEntry::source_endpoint(repository);
        match self.original.get(name) {
            Some(LockEntry::Git(entry))
                if valid_text(repository)
                    && !has_url_suffix(repository)
                    && LockEntry::is_portable_source(&identity)
                    && (entry.repository == identity
                        || entry.repository == sanitized_url(&identity))
                    && entry.tag.as_deref() == tag =>
            {
                Ok(Some(&entry.commit))
            }
            Some(LockEntry::Git(entry)) => {
                let locked = LockEntry::source_endpoint(&entry.repository);
                Err(self.lock_error(name, format!(
                    "The Git repository or tag at {endpoint} differs from the lock entry at {locked}."
                )))
            }
            _ => Err(self.lock_error(
                name,
                format!("No Git entry matches the source at {endpoint}."),
            )),
        }
    }

    /// Record the checked-out Git commit in update mode.
    pub fn record_git(
        &mut self,
        mirror: &GitMirror<'_>,
        name: &str,
        repository: &str,
        tag: Option<&str>,
        source_dir: &Path,
    ) -> Result<(), FetchError> {
        if self.mode != LockMode::Update {
            return Ok(());
        }
        self.record_git_commit(name, repository, tag, &mirror.head(source_dir)?)
    }

    /// Record a commit that the caller verified in the configured checkout.
    pub fn record_git_commit(
        &mut self,
        name: &str,
        repository: &str,
        tag: Option<&str>,
        commit: &str,
    ) -> Result<(), FetchError> {
        if self.mode == LockMode::Update {
            let identity = transport_identity(repository);
            if !valid_text(repository)
                || has_url_suffix(repository)
                || !LockEntry::is_portable_source(&identity)
            {
                return Err(self.lock_error(
                    name,
                    "Supply a portable repository URL. Pass credentials through Git.",
                ));
            }
            self.updates.insert(
                name,
                LockEntry::Git(GitEntry {
                    repository: identity,
                    tag: tag.map(str::to_owned),
                    commit: commit.to_ascii_lowercase(),
                }),
            )?;
        }
        Ok(())
    }

    /// Fetch one archive URL with the current lock mode.
    ///
    /// Auto mode returns a warning with successful bytes when a lock hash differs.
    /// Update mode records the result. Frozen mode rejects differences.
    pub fn fetch_archive(
        &mut self,
        cache: &ArchiveCache<'_>,
        name: &str,
        url: &str,
        expected: Option<&ContentHash>,
    ) -> Result<(ArchiveResult, Option<FetchError>), FetchError> {
        self.fetch_archive_with(cache, name, url, expected, || cache.download(url))
    }

    /// Apply the lock mode with a caller-provided download operation for one URL.
    pub fn fetch_archive_with(
        &mut self,
        cache: &ArchiveCache<'_>,
        name: &str,
        url: &str,
        expected: Option<&ContentHash>,
        download: impl FnOnce() -> Result<Vec<u8>, FetchError>,
    ) -> Result<(ArchiveResult, Option<FetchError>), FetchError> {
        let mut download = Some(download);
        self.fetch_archive_urls_with(cache, name, &[url], expected, |_| {
            let run = download
                .take()
                .ok_or_else(|| invalid("The transport has already run."))?;
            run()
        })
    }

    /// Fetch the ordered URL declaration with the built-in curl transport.
    pub fn fetch_archive_urls(
        &mut self,
        cache: &ArchiveCache<'_>,
        name: &str,
        urls: &[&str],
        expected: Option<&ContentHash>,
    ) -> Result<(ArchiveResult, Option<FetchError>), FetchError> {
        self.fetch_archive_urls_with(cache, name, urls, expected, |url| cache.download(url))
    }

    /// Apply the lock mode to the complete ordered URL declaration.
    ///
    /// Frozen mode checks the declaration before cache lookup or transport.
    /// On a cache miss, the transport receives each original URL in order
    /// until an endpoint returns verified bytes. Supply the project's transfer
    /// settings in the transport closure.
    pub fn fetch_archive_urls_with(
        &mut self,
        cache: &ArchiveCache<'_>,
        name: &str,
        urls: &[&str],
        expected: Option<&ContentHash>,
        download: impl FnMut(&str) -> Result<Vec<u8>, FetchError>,
    ) -> Result<(ArchiveResult, Option<FetchError>), FetchError> {
        let identities = portable_urls(urls).map_err(|reason| self.lock_error(name, reason))?;
        if matches!(self.mode, LockMode::Update | LockMode::Frozen)
            && urls.iter().any(|url| has_url_suffix(url))
        {
            return Err(self.lock_error(name,
                "Use URLs without queries or fragments in a fetch lock entry. Pass credentials through the transport."
            ));
        }
        let lock = match self.original.get(name) {
            Some(LockEntry::Url(entry)) if entry.urls == identities => Some(entry),
            Some(LockEntry::Url(entry)) if self.mode == LockMode::Frozen => {
                return Err(self.lock_error(
                    name,
                    format!(
                        "The declared URLs at {:?} differ from the locked URLs at {:?}.",
                        urls.iter()
                            .map(|url| LockEntry::source_endpoint(url))
                            .collect::<Vec<_>>(),
                        entry
                            .urls
                            .iter()
                            .map(|url| LockEntry::source_endpoint(url))
                            .collect::<Vec<_>>(),
                    ),
                ));
            }
            _ if self.mode == LockMode::Frozen => {
                return Err(self.lock_error(
                    name,
                    format!(
                        "No archive entry matches the declared URLs at {:?}.",
                        urls.iter()
                            .map(|url| LockEntry::source_endpoint(url))
                            .collect::<Vec<_>>(),
                    ),
                ));
            }
            _ => None,
        };

        let pin = lock.map(|entry| ContentHash::sha256(entry.sha256));
        let mut hashes = Vec::new();
        let mut size = None;
        if self.mode == LockMode::Frozen
            || (self.mode == LockMode::Auto && expected.is_none() && cache.is_cache_only())
        {
            hashes.extend(pin.as_ref());
            size = lock.map(|entry| entry.size);
        }
        hashes.extend(expected);
        let mut context = cache.context(urls, &hashes);
        context.dependency = Some(name.into());
        if let Some(pin) = &pin {
            context.lockfile = Some(self.path.clone());
            if !context.expected.contains(&pin.identity()) && expected.is_none() {
                context.expected.push(pin.identity());
            }
            if expected.is_none() {
                context.recovery = "Check the cache and mirrors. Restore the locked content or run --fetch-lock=update if the change is intentional.";
            }
        }
        let mut result = cache
            .fetch_candidates(urls, &hashes, size, download)
            .map_err(|cause| context.clone().error(cause))?;
        let warning = if self.mode == LockMode::Auto && expected.is_none() {
            pin.as_ref()
                .and_then(|pin| pin.verify(&result.bytes).err())
                .or_else(|| lock.and_then(|entry| verify_size(entry, &result.bytes).err()))
                .map(|cause| context.clone().error(cause))
        } else {
            None
        };
        if self.mode == LockMode::Update {
            let entry = UrlEntry::from_bytes(identities, &result.bytes);
            if expected.is_none() {
                match cache
                    .insert_verified(urls, &[&ContentHash::sha256(entry.sha256)], &result.bytes)
                    .and_then(confirmed)
                {
                    Ok(()) => result.offline_seeded = true,
                    Err(error) => result.cache_warning = Some(error),
                }
            }
            self.updates.insert(name, LockEntry::Url(entry))?;
        }
        result.cache_warning = result.cache_warning.map(|cause| context.error(cause));
        Ok((result, warning))
    }

    fn lock_error(&self, name: &str, detail: impl Into<String>) -> FetchError {
        FetchError::Lock {
            path: self.path.clone(),
            dependency: Some(name.into()),
            detail: detail.into(),
        }
    }

    /// Stage a validated update that was populated outside this crate.
    pub fn record(&mut self, name: &str, entry: LockEntry) -> Result<(), FetchError> {
        if self.mode == LockMode::Update {
            self.updates.insert(name, entry)?;
        }
        Ok(())
    }

    /// Publish recorded entries atomically and preserve other concurrent updates.
    pub fn commit(self) -> Result<CommitReport, FetchError> {
        if self.mode != LockMode::Update || self.updates.entries.is_empty() {
            return Ok(CommitReport {
                path: self.path,
                written: false,
                pinned: Vec::new(),
            });
        }
        let pinned: Vec<String> = self.updates.entries.keys().cloned().collect();
        let host = self.host.host();
        let unified = self.project.as_ref().map(|dir| dir.join(LOCK_FILE_NAME));
        let _project_guard = unified
            .as_deref()
            .map(|path| lock_for_write(host, path))
            .transpose()?;
        let (path, current) = match &self.project {
            Some(dir) => project_lock(host, dir)?,
            None => (self.path, None),
        };
        let _guard = (unified.as_ref() != Some(&path))
            .then(|| lock_for_write(host, &path))
            .transpose()?;
        let mut current = if unified.as_ref() == Some(&path) {
            current.unwrap_or_default()
        } else {
            read(host, &path)?.unwrap_or_default()
        };
        if path.file_name().is_some_and(|name| name == LOCK_FILE_NAME) {
            current.unified = true;
        }
        let mut changed = false;
        for (name, entry) in self.updates.entries {
            let committed = current.get(&name);
            if committed == Some(&entry) {
                continue;
            }
            if committed != self.original.get(&name) {
                return Err(FetchError::LockConflict {
                    path,
                    dependency: name,
                });
            }
            current.insert(&name, entry)?;
            changed = true;
        }
        if changed {
            let bytes = current
                .to_json()
                .map_err(|error| write_error(&path, error))?;
            atomic_write(host, &path, &bytes).map_err(|error| write_error(&path, error))?;
        }
        Ok(CommitReport {
            path,
            written: changed,
            pinned,
        })
    }
}

fn verify_size(entry: &UrlEntry, bytes: &[u8]) -> Result<(), FetchError> {
    if bytes.len() as u64 != entry.size {
        return Err(invalid("Archive size differs from the fetch lock entry."));
    }
    Ok(())
}

fn read(host: &dyn Host, path: &Path) -> Result<Option<LockFile>, FetchError> {
    match host.read(
        path,
        ReadRange::All {
            limit: MAX_BYTES as u64,
        },
    ) {
        Ok(bytes) => LockFile::parse(&bytes)
            .map(Some)
            .map_err(|error| FetchError::Lock {
                path: path.to_owned(),
                dependency: None,
                detail: error.to_string(),
            }),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(cause) => Err(FetchError::LockRead {
            path: path.to_owned(),
            cause,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;
    use wefti_store::{Store, StoreConfig};

    const COMMIT: &str = "40626af88bd7df9a5fb80be7b25ac85b122d6c21";

    #[test]
    fn unified_project_lock_round_trip_and_precedence() -> Result<(), FetchError> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = PureHost::new(root.clone(), root.join("wefti"));
        let legacy = root.join(LEGACY_LOCK_FILE_NAME);
        let unified = root.join(LOCK_FILE_NAME);
        let mut initial = LockFile::default();
        initial.insert(
            "old",
            LockEntry::Git(GitEntry {
                repository: "https://example.invalid/old.git".into(),
                tag: None,
                commit: COMMIT.into(),
            }),
        )?;
        host.seed_file(&legacy, &initial.to_json()?)?;
        assert_eq!(LockFile::load_project(&host, &root)?, Some(initial.clone()));

        let mut file = initial.clone();
        file.declared.insert(
            "fmt".into(),
            DeclaredEntry {
                name: "fmt".into(),
                spec: "gh:fmtlib/fmt@11.2.0".into(),
                link_target: Some("fmt::fmt".into()),
                cmake_target: Some("app".into()),
                visibility: "PUBLIC".into(),
                components: vec![],
                pinned_commit: Some(COMMIT.into()),
                tag: Some("11.2.0".into()),
                sha256: None,
            },
        );
        file.added_fetch_content_include = true;
        assert_eq!(LockFile::parse(&file.to_json()?)?, file);
        file.save_project(&host, &root, Some(&initial))?;
        assert!(read(&host, &legacy)?.is_none());
        let bytes = host.read(
            &unified,
            ReadRange::All {
                limit: MAX_BYTES as u64,
            },
        )?;
        assert!(String::from_utf8_lossy(&bytes).contains("wefti.lock.v1"));

        host.seed_file(&legacy, b"invalid legacy lock")?;
        let mut session = LockSession::open(&host, &root, LockMode::Update)?;
        assert_eq!(session.snapshot(), &file);
        session.record(
            "archive",
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["https://example.invalid/archive.zip".into()],
                b"archive",
            )),
        )?;
        assert_eq!(session.commit()?.path, unified);
        let current = LockFile::load_project(&host, &root)?.unwrap_or_default();
        assert_eq!(current.declared, file.declared);
        assert!(current.get("archive").is_some());
        Ok(())
    }

    #[test]
    fn fetch_session_opened_before_migration_writes_to_unified_lock() -> Result<(), FetchError> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = PureHost::new(root.clone(), root.join("wefti"));
        let legacy = root.join(LEGACY_LOCK_FILE_NAME);
        let old = LockFile::default();
        host.seed_file(&legacy, &old.to_json()?)?;
        let mut session = LockSession::open(&host, &root, LockMode::Update)?;
        let entry = LockEntry::Url(UrlEntry::from_bytes(
            vec!["https://example.invalid/archive.zip".into()],
            b"archive",
        ));
        let mut updated = old.clone();
        updated.insert("another", entry.clone())?;
        updated.save_project(&host, &root, Some(&old))?;
        session.record("archive", entry.clone())?;
        assert_eq!(session.commit()?.path, root.join(LOCK_FILE_NAME));
        assert!(read(&host, &legacy)?.is_none());
        let current = LockFile::load_project(&host, &root)?.unwrap_or_default();
        assert_eq!(current.get("archive"), Some(&entry));
        assert_eq!(current.get("another"), Some(&entry));
        Ok(())
    }

    #[test]
    fn lock_keeps_public_sources_and_rejects_credential_paths() -> Result<(), FetchError> {
        let mut lock = LockFile::default();
        let public = vec![
            "https://github.com/huggingface/tokenizers".into(),
            "https://gitlab.gnome.org/GNOME/libsecret.git".into(),
            format!("https://codeload.github.com/fmtlib/fmt/tar.gz/{COMMIT}"),
            "https://example.invalid/release/jdk-17.0.16%2B8".into(),
            "file://C:/fetch-test/origin/payload".into(),
        ];
        assert!(!LockEntry::is_portable_source(
            "file://evil.example/payload"
        ));
        let entry = LockEntry::Url(UrlEntry::from_bytes(public, b"archive"));
        lock.insert("public", entry)?;
        assert_eq!(LockFile::parse(&lock.to_json()?)?, lock);

        let token = format!(
            "https://example.invalid/download/ghp_{}.tar.gz",
            "A".repeat(36)
        );
        for source in [
            "https://example.invalid/download/access_token%3Dprivate/archive.tar.gz",
            "https://example.invalid/100%/download/%67lpat-0123456789abcdefghij",
            token.as_str(),
        ] {
            assert!(LockEntry::source_has_credentials(source));
            assert!(!LockEntry::is_portable_source(source));
            assert_eq!(
                LockEntry::source_endpoint(source),
                "https://example.invalid"
            );
            let archive = LockEntry::Url(UrlEntry::from_bytes(vec![source.into()], b"archive"));
            let git = LockEntry::Git(GitEntry {
                repository: source.into(),
                tag: None,
                commit: COMMIT.into(),
            });
            assert!(lock.insert("private", archive).is_err());
            assert!(lock.insert("private", git).is_err());
        }
        assert!(lock.get("private").is_none());
        Ok(())
    }

    #[test]
    fn lexical_lock_paths_round_trip_on_every_host() -> Result<(), FetchError> {
        let mut lock = LockFile::default();
        let paths = [
            r"C:\SDK\archive.tgz",
            "C:/SDK/archive.tgz",
            r"\\server\share\archive.tgz",
            "//server/share/archive.tgz",
            "/opt/data/a:b/archive.tgz",
            "archives/local.tar",
            "file://localhost/work/archive.tgz",
            "git@example.org:team/archive.tgz",
        ];
        lock.insert(
            "dep",
            LockEntry::Url(UrlEntry::from_bytes(
                paths.map(str::to_owned).to_vec(),
                b"data",
            )),
        )?;
        assert_eq!(LockFile::parse(&lock.to_json()?)?, lock);
        assert!(!LockEntry::is_portable_source("C:archive.tar"));
        assert!(!LockEntry::is_portable_source(
            "https://name:password@example.org/archive.tar"
        ));
        Ok(())
    }

    #[test]
    fn concurrent_lock_updates_merge_disjoint_names_and_reject_a_changed_pin()
    -> Result<(), FetchError> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = PureHost::new(root.clone(), root.join("wefti"));
        let mut first = LockSession::open(&host, &root, LockMode::Update)?;
        let mut second = LockSession::open(&host, &root, LockMode::Update)?;
        let mut third = LockSession::open(&host, &root, LockMode::Update)?;
        let lock_path = root.join("wefti-fetch.lock");
        let entry = |bytes: &[u8]| {
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["file:///work/archive".into()],
                bytes,
            ))
        };
        first.record("dep", entry(b"first"))?;
        second.record("dep", entry(b"second"))?;
        third.record("other", entry(b"third"))?;
        first.commit()?;
        assert!(
            matches!(second.commit(), Err(FetchError::LockConflict { path, dependency })
            if path == lock_path && dependency == "dep")
        );
        third.commit()?;
        let lock = read(&host, &lock_path)?.unwrap_or_default();
        assert_eq!(lock.get("dep"), Some(&entry(b"first")));
        assert_eq!(lock.get("other"), Some(&entry(b"third")));
        Ok(())
    }

    #[test]
    fn guard_failure_reports_the_lockfile_and_preserves_the_original() -> Result<(), FetchError> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = PureHost::new(root.clone(), root.join("wefti"));
        let lock_path = root.join("wefti-fetch.lock");
        let old = LockFile::default().to_json()?;
        host.seed_file(&lock_path, &old)?;
        let mut lock = LockSession::open(&host, &root, LockMode::Update)?;
        lock.record(
            "dep",
            LockEntry::Url(UrlEntry::from_bytes(
                vec!["file:///work/archive".into()],
                b"data",
            )),
        )?;
        host.create_dir_all(&lock_path.with_added_extension("guard"))?;
        assert!(
            matches!(lock.commit(), Err(FetchError::LockWrite { path, .. }) if path == lock_path)
        );
        assert_eq!(host.read(&lock_path, ReadRange::All { limit: 1024 })?, old);
        Ok(())
    }

    #[test]
    fn lock_update_rejects_credential_paths_before_download() -> Result<(), FetchError> {
        let root = PathBuf::from(if cfg!(windows) { "C:/work" } else { "/work" });
        let host = PureHost::new(root.clone(), root.join("tools").join("wefti"));
        let store = Store::new(&host, StoreConfig::new(root.join("cache")))?;
        let cache = ArchiveCache::new(&host, &store);
        let mut lock = LockSession::open(&host, &root, LockMode::Update)?;
        let mut called = false;
        let source = "https://example.invalid/download/access_token%3Dprivate/archive.tar.gz";
        let result = lock.fetch_archive_with(&cache, "dep", source, None, || {
            called = true;
            Ok(b"archive".to_vec())
        });
        assert!(!called);
        assert!(
            matches!(result, Err(FetchError::Lock { detail, .. }) if !detail.contains("private"))
        );
        Ok(())
    }

    #[test]
    fn display_endpoint_formats_file_basenames_and_strips_credentials() {
        assert_eq!(
            LockEntry::display_endpoint("file:///tmp/sandbox/dep.tar.gz"),
            Some("file://…/dep.tar.gz".into())
        );
        assert_eq!(
            LockEntry::display_endpoint("https://u:p@example.org/x/y.tar.gz"),
            Some("https://example.org".into())
        );
        assert_eq!(
            LockEntry::display_endpoint("file:///tmp/bad space.tgz"),
            None
        );
        assert_eq!(LockEntry::display_endpoint("/plain/local/path"), None);
    }
}

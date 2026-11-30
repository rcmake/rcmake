//! Resolve `CPACK_APK_MAVEN_DEPENDENCIES` the way Gradle resolves the runtime
//! classpath of an Android application, and download the artifacts.
//!
//! The Gradle module metadata (`.module`) is used when a repository has it.
//! Otherwise the POM is used. The highest requested version wins, in the order
//! of Gradle. Constraints can raise a version or give one. An exclusion applies
//! below a module when it applies on every path to that module.
//!
//! Local repositories are read through the host. Other repositories are read
//! with `file(DOWNLOAD)`, so its network rules apply.
//!
//! All metadata is untrusted. A coordinate or file name that would leave the
//! cache directory is an error.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use rcmake_base::hash::HashAlgo;
use rcmake_base::{BString, ByteSlice};
use rcmake_eval::Interp;
use rcmake_host::path::{from_native_cmake, to_native};
use rcmake_json::{ReadOptions, Value};

use super::super::installer::is_windows_host;
use super::{Failure, Module, Session};
use crate::config::{absolute, script};

/// Largest POM or module metadata file.
const METADATA_LIMIT: u64 = 8 * 1024 * 1024;
/// Largest `.sha1` file.
const CHECKSUM_LIMIT: u64 = 64 * 1024;
/// Largest number of walks of the dependency graph.
const WALK_LIMIT: usize = 100;
/// Largest number of dependency requests in one walk.
const REQUEST_LIMIT: usize = 100_000;
/// Largest number of exclusions that apply below one module.
const EXCLUDE_LIMIT: usize = 1000;
/// Largest length of a value after its properties are replaced.
const VALUE_LIMIT: usize = 4096;

fn fail(session: &Session<'_>, line: u32, message: String) -> Failure {
    session.fail_in(Module::Maven, line, message)
}

fn too_large(session: &Session<'_>) -> Failure {
    fail(
        session,
        736,
        "CPack APK: The Maven dependency graph is too large.".to_owned(),
    )
}

// ---------------------------------------------------------------------------
// Versions

/// Split a version at `.`, `-`, `_`, `+`, and where digits and other bytes meet.
fn version_parts(version: &[u8]) -> Vec<&[u8]> {
    version
        .split(|byte| matches!(byte, b'.' | b'-' | b'_' | b'+'))
        .flat_map(|piece| {
            piece.chunk_by(|left, right| left.is_ascii_digit() == right.is_ascii_digit())
        })
        .collect()
}

/// Numbers are above all qualifiers. `dev` is below the other qualifiers.
fn rank(part: &[u8]) -> u8 {
    if part.first().is_some_and(u8::is_ascii_digit) {
        return 8;
    }
    match part.to_ascii_lowercase().as_slice() {
        b"dev" => 0,
        b"rc" => 2,
        b"snapshot" => 3,
        b"final" => 4,
        b"ga" => 5,
        b"release" => 6,
        b"sp" => 7,
        _ => 1,
    }
}

fn compare_numbers(left: &[u8], right: &[u8]) -> Ordering {
    let strip = |digits: &[u8]| {
        let zeros = digits.iter().take_while(|byte| **byte == b'0').count();
        digits.get(zeros..).unwrap_or_default().to_vec()
    };
    let (left, right) = (strip(left), strip(right));
    left.len().cmp(&right.len()).then_with(|| left.cmp(&right))
}

/// The version order of Gradle: `1.0-alpha` < `1.0` < `1.0.1`.
fn compare_versions(left: &[u8], right: &[u8]) -> Ordering {
    let (left, right) = (version_parts(left), version_parts(right));
    for (a, b) in left.iter().zip(&right) {
        let (rank_a, rank_b) = (rank(a), rank(b));
        let order = rank_a.cmp(&rank_b).then_with(|| match rank_a {
            8 => compare_numbers(a, b),
            1 => a.cmp(b),
            _ => Ordering::Equal,
        });
        if order != Ordering::Equal {
            return order;
        }
    }
    // The longer version is higher if its next part is a number.
    let number = |part: &&[u8]| part.first().is_some_and(u8::is_ascii_digit);
    match left.len().cmp(&right.len()) {
        Ordering::Equal => Ordering::Equal,
        Ordering::Greater if left.get(right.len()).is_some_and(number) => Ordering::Greater,
        Ordering::Greater => Ordering::Less,
        Ordering::Less if right.get(left.len()).is_some_and(number) => Ordering::Less,
        Ordering::Less => Ordering::Greater,
    }
}

/// `true` if `a` is higher than `b`, or `b` is empty.
fn higher(a: &[u8], b: &[u8]) -> bool {
    b.is_empty() || compare_versions(a, b) == Ordering::Greater
}

/// Remove the brackets of a single version, and reject version ranges.
fn plain_version(session: &Session<'_>, version: &[u8], context: &str) -> Result<BString, Failure> {
    let plain = version
        .strip_prefix(b"[")
        .and_then(|inner| inner.strip_suffix(b"]"))
        .filter(|inner| !inner.contains(&b','))
        .unwrap_or(version);
    if plain.iter().any(|byte| b"[](),".contains(byte)) {
        return Err(fail(
            session,
            121,
            format!(
                "CPack APK: {context} requires the version range '{}'.  Version ranges are not supported.",
                version.as_bstr()
            ),
        ));
    }
    Ok(plain.into())
}

// ---------------------------------------------------------------------------
// Coordinates and metadata

/// A `group:artifact` pair.
type Name = (BString, BString);
/// Exclusions, in which either part may be `*`.
type Excludes = Vec<Name>;

fn show(name: &Name) -> String {
    format!("{}:{}", name.0, name.1)
}

fn excluded(name: &Name, excludes: &Excludes) -> bool {
    let matches = |pattern: &BString, value: &BString| pattern == "*" || pattern == value;
    excludes
        .iter()
        .any(|(group, artifact)| matches(group, &name.0) && matches(artifact, &name.1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Library,
    /// A platform, such as a BOM, which only gives versions.
    Platform,
}

#[derive(Clone, Debug)]
struct Request {
    kind: Kind,
    name: Name,
    /// Empty when the requester gives none.
    version: BString,
    excludes: Excludes,
}

struct Artifact {
    /// File name relative to the directory of the module version.
    name: BString,
    checksum: Option<(HashAlgo, String)>,
}

/// What the metadata of one module version declares.
#[derive(Default)]
struct Metadata {
    dependencies: Vec<Request>,
    /// Dependency constraints with their versions.
    constraints: Vec<(Name, BString)>,
    /// The module version that this one moved to.
    redirect: Option<(Name, BString)>,
    files: Vec<std::rc::Rc<Artifact>>,
}

/// Split `<group>:<artifact>:<version>`.
fn split_coordinates(session: &Session<'_>, text: &[u8]) -> Result<(Name, BString), Failure> {
    let parts: Vec<&[u8]> = text.split(|byte| *byte == b':').collect();
    match parts.as_slice() {
        [group, artifact, version] => Ok((
            (BString::from(*group), BString::from(*artifact)),
            BString::from(*version),
        )),
        _ => Err(fail(
            session,
            105,
            format!(
                "CPack APK: '{}' is not of the form <group>:<artifact>:<version>.",
                text.as_bstr()
            ),
        )),
    }
}

// ---------------------------------------------------------------------------
// Repositories

/// A relative path that stays below the directory it starts in (before and after percent-decoding).
fn contained_raw(path: &[u8]) -> bool {
    !path.iter().any(|byte| matches!(byte, 0 | b'\\' | b':'))
        && path
            .split(|byte| *byte == b'/')
            .all(|part| !matches!(part, b"" | b"." | b".."))
}

fn contained(path: &[u8]) -> bool {
    contained_raw(path) && contained_raw(&percent_decode(path))
}

fn percent_decode(text: &[u8]) -> Vec<u8> {
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while let Some(&byte) = text.get(at) {
        if byte == b'%'
            && let Some(high) = text.get(at + 1).copied().and_then(hex)
            && let Some(low) = text.get(at + 2).copied().and_then(hex)
            && let Ok(value) = u8::try_from(high * 16 + low)
        {
            out.push(value);
            at += 3;
            continue;
        }
        out.push(byte);
        at += 1;
    }
    out
}

/// The URL of a repository entry. A local directory is a repository as well.
fn repository_url(session: &Session<'_>, entry: &[u8]) -> BString {
    let scheme = entry.find("://").is_some_and(|end| {
        entry.get(..end).is_some_and(|scheme| {
            scheme.first().is_some_and(u8::is_ascii_alphabetic)
                && scheme
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(byte))
        })
    });
    let mut url = BString::default();
    if scheme {
        url.extend_from_slice(entry);
    } else {
        let path = from_native_cmake(&absolute(&session.cwd, entry));
        url.extend_from_slice(b"file://");
        if !path.starts_with(b"/") {
            url.push(b'/');
        }
        url.extend_from_slice(&path);
    }
    while url.ends_with(b"/") {
        url.pop();
    }
    url
}

/// The local path of a `file:` URL.
fn local_path(session: &Session<'_>, url: &[u8]) -> Option<PathBuf> {
    let rest = url.strip_prefix(b"file://")?;
    let rest = rest.strip_prefix(b"localhost").unwrap_or(rest);
    let mut path = percent_decode(rest);
    // `/C:/...` names a drive on Windows.
    if is_windows_host(session.host) && path.get(2) == Some(&b':') && path.first() == Some(&b'/') {
        path.remove(0);
    }
    let path = to_native(&path);
    (path.is_absolute() || path.has_root()).then_some(path)
}

fn file_hash(
    session: &Session<'_>,
    path: &std::path::Path,
    algorithm: HashAlgo,
) -> Result<String, Failure> {
    let mut hasher = algorithm.hasher();
    session
        .host
        .read_chunks(path, &mut |chunk| hasher.update(chunk))?;
    Ok(hasher.finish_hex())
}

struct Repositories<'s, 'h> {
    session: &'s Session<'h>,
    interp: &'s mut Interp,
    urls: Vec<BString>,
    cache: PathBuf,
}

impl Repositories<'_, '_> {
    /// Copy or download `url` to `file`. `false` when the repository lacks it.
    fn transfer(&mut self, url: &[u8], file: &std::path::Path) -> Result<bool, Failure> {
        let session = self.session;
        if url.starts_with(b"file://") {
            let Some(source) = local_path(session, url).filter(|path| session.is_file(path)) else {
                return Ok(false);
            };
            session.copy_file(&source, file)?;
            return Ok(true);
        }
        let command = session.work.join("maven-download.cmake");
        session.host.write(
            &command,
            b"file(DOWNLOAD \"${_RCMAKE_APK_URL}\" \"${_RCMAKE_APK_FILE}\" STATUS _RCMAKE_APK_STATUS)\n",
            rcmake_host::WriteMode::Truncate,
        )?;
        let mut cx = self.interp.cx();
        cx.set_var(b"_RCMAKE_APK_URL", url.into());
        cx.set_var(b"_RCMAKE_APK_FILE", from_native_cmake(file));
        cx.unset_var(b"_RCMAKE_APK_STATUS");
        script(self.interp, &command)?;
        let mut cx = self.interp.cx();
        let status = cx.var_or_empty(b"_RCMAKE_APK_STATUS");
        for name in [
            b"_RCMAKE_APK_URL".as_slice(),
            b"_RCMAKE_APK_FILE",
            b"_RCMAKE_APK_STATUS",
        ] {
            cx.unset_var(name);
        }
        Ok(status.starts_with(b"0;"))
    }

    /// Download `url` to `file` unless the file exists, and check its hash.
    fn download(
        &mut self,
        url: &[u8],
        file: &std::path::Path,
        checksum: Option<&(HashAlgo, String)>,
    ) -> Result<bool, Failure> {
        let session = self.session;
        if session.exists(file) {
            return Ok(true);
        }
        let mut part = file.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        if let Some(parent) = file.parent() {
            session.host.create_dir_all(parent)?;
        }
        if !self.transfer(url, &part)? {
            crate::stage::remove_entry(session.host, &part)?;
            return Ok(false);
        }
        if let Some((algorithm, expected)) = checksum {
            let actual = file_hash(session, &part, *algorithm)?;
            if actual != *expected {
                crate::stage::remove_entry(session.host, &part)?;
                let name = if *algorithm == HashAlgo::Sha1 {
                    "SHA1"
                } else {
                    "SHA256"
                };
                return Err(fail(
                    session,
                    66,
                    format!(
                        "CPack APK: The file downloaded from\n  {}\ndoes not have the {name} hash the repository publishes.\n  Expected: {expected}\n  Actual:   {actual}",
                        url.as_bstr()
                    ),
                ));
            }
        }
        session.host.rename(&part, file)?;
        // Repositories are tried in turn, so only a success is reported.
        session.status(format_args!("CPack APK: Downloaded {}", url.as_bstr()));
        Ok(true)
    }

    /// Get a file of a module version from the first repository that has it.
    fn fetch(
        &mut self,
        name: &Name,
        version: &[u8],
        file: &[u8],
        checksum: Option<&(HashAlgo, String)>,
    ) -> Result<Option<PathBuf>, Failure> {
        let group = name.0.replace(".", "/");
        let relative = [group.as_slice(), &name.1, version, file].join(&b'/');
        if !contained(&relative) {
            return Err(fail(
                self.session,
                84,
                format!(
                    "CPack APK: Unsafe Maven repository path '{}'.",
                    relative.as_bstr()
                ),
            ));
        }
        let path = self.cache.join(to_native(&relative));
        for index in 0..self.urls.len() {
            let Some(repository) = self.urls.get(index) else {
                break;
            };
            let url = [repository.as_slice(), &relative].join(&b'/');
            if self.download(&url, &path, checksum)? {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// Read the module metadata, or else the POM, of a module version.
    fn metadata(
        &mut self,
        kind: Kind,
        name: &Name,
        version: &BString,
    ) -> Result<Metadata, Failure> {
        let session = self.session;
        let base = format!("{}-{version}", name.1);
        let coordinates = format!("{}:{version}", show(name));
        let module = format!("{base}.module");
        if let Some(path) = self.fetch(name, version, module.as_bytes(), None)? {
            let json = session.read(&path, METADATA_LIMIT)?;
            return module_metadata(session, &json, kind, &coordinates);
        }
        let pom = format!("{base}.pom");
        let Some(path) = self.fetch(name, version, pom.as_bytes(), None)? else {
            let repositories = self
                .urls
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(fail(
                session,
                707,
                format!(
                    "CPack APK: The Maven artifact '{coordinates}' was not found in any of: {repositories}"
                ),
            ));
        };
        let content = session.read(&path, METADATA_LIMIT)?;
        let (mut metadata, packaging) = pom_metadata(session, &content, kind, name, version)?;
        if let Some(packaging) = packaging {
            let mut file = BString::from(base);
            file.push(b'.');
            file.extend_from_slice(&packaging);
            let mut sha1_name = file.clone();
            sha1_name.extend_from_slice(b".sha1");
            let checksum = match self.fetch(name, version, &sha1_name, None)? {
                Some(path) => sha1_line(&session.read(&path, CHECKSUM_LIMIT)?)
                    .map(|hash| (HashAlgo::Sha1, hash)),
                None => None,
            };
            metadata.files.push(std::rc::Rc::new(Artifact {
                name: file,
                checksum,
            }));
        }
        Ok(metadata)
    }
}

/// The hash at the start of the first line that starts with one.
fn sha1_line(content: &[u8]) -> Option<String> {
    content.lines().find_map(|line| {
        let hash: String = line
            .iter()
            .take_while(|byte| byte.is_ascii_hexdigit())
            .map(|byte| char::from(byte.to_ascii_lowercase()))
            .collect();
        (!hash.is_empty()).then_some(hash)
    })
}

// ---------------------------------------------------------------------------
// Gradle module metadata

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a [u8]> {
    value.get(key)?.as_bytes()
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).unwrap_or_default()
}

/// The variant that Gradle picks for the runtime classpath of an Android application.
fn select_variant(variants: &[Value], kind: Kind) -> Option<&Value> {
    let mut best = None;
    let mut best_score = 0;
    for variant in variants {
        let attribute = |name: &str| {
            variant
                .get("attributes")
                .and_then(|attributes| text(attributes, name))
                .unwrap_or_default()
        };
        if attribute("org.gradle.usage") != b"java-runtime" {
            continue;
        }
        let category = attribute("org.gradle.category");
        match kind {
            Kind::Platform if !matches!(category, b"platform" | b"enforced-platform") => continue,
            Kind::Library if !category.is_empty() && category != b"library" => continue,
            _ => {}
        }
        let mut score = 2;
        match attribute("org.jetbrains.kotlin.platform.type") {
            b"androidJvm" => score += 8,
            b"jvm" => score += 4,
            b"" => {}
            // Kotlin/Native, JavaScript, WebAssembly, or common metadata.
            _ => continue,
        }
        if attribute("org.gradle.jvm.environment") == b"android" {
            score += 2;
        }
        // The application is packaged for release.
        if matches!(
            attribute("com.android.build.api.attributes.BuildTypeAttr"),
            b"" | b"release"
        ) {
            score += 1;
        }
        if score > best_score {
            best = Some(variant);
            best_score = score;
        }
    }
    best
}

fn module_metadata(
    session: &Session<'_>,
    json: &[u8],
    kind: Kind,
    coordinates: &str,
) -> Result<Metadata, Failure> {
    let invalid = |detail: &str| {
        fail(
            session,
            281,
            format!("CPack APK: Invalid module metadata of '{coordinates}': {detail}"),
        )
    };
    let root = rcmake_json::parse(json, &ReadOptions::default())
        .map_err(|err| invalid(&err.to_string()))?;
    let variants = root
        .get("variants")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("no 'variants' array"))?;
    let Some(variant) = select_variant(variants, kind) else {
        let what = if kind == Kind::Platform {
            "platform variant"
        } else {
            "variant"
        };
        return Err(fail(
            session,
            350,
            format!(
                "CPack APK: The Maven module '{coordinates}' has no {what} for the Java runtime."
            ),
        ));
    };
    let required = |value: &Value, key: &str| {
        text(value, key)
            .map(BString::from)
            .ok_or_else(|| invalid(&format!("no '{key}' member")))
    };
    let name_of = |value: &Value| -> Result<Name, Failure> {
        Ok((required(value, "group")?, required(value, "module")?))
    };
    let mut metadata = Metadata::default();
    if let Some(target) = variant.get("available-at") {
        metadata.redirect = Some((name_of(target)?, required(target, "version")?));
        return Ok(metadata);
    }
    let context = format!("The Maven module '{coordinates}'");
    let version_of = |value: &Value| -> Result<BString, Failure> {
        let version = value.get("version").and_then(|version| {
            ["strictly", "requires", "prefers"]
                .iter()
                .find_map(|key| text(version, key))
        });
        match version.filter(|version| !version.is_empty()) {
            Some(version) => plain_version(session, version, &context),
            None => Ok(BString::default()),
        }
    };
    for dependency in items(variant, "dependencies") {
        let name = name_of(dependency)?;
        let category = dependency
            .get("attributes")
            .and_then(|attributes| text(attributes, "org.gradle.category"));
        let kind = if category.is_some_and(|category| category.contains_str("platform")) {
            Kind::Platform
        } else {
            Kind::Library
        };
        let excludes = items(dependency, "excludes")
            .iter()
            .map(|exclude| {
                let part = |key| BString::from(text(exclude, key).unwrap_or(b"*"));
                (part("group"), part("module"))
            })
            .collect();
        metadata.dependencies.push(Request {
            kind,
            name,
            version: version_of(dependency)?,
            excludes,
        });
    }
    for constraint in items(variant, "dependencyConstraints") {
        let name = name_of(constraint)?;
        // A constraint that only rejects versions does not raise one.
        let version = version_of(constraint)?;
        if !version.is_empty() {
            metadata.constraints.push((name, version));
        }
    }
    for file in items(variant, "files") {
        metadata.files.push(std::rc::Rc::new(Artifact {
            name: required(file, "url")?,
            checksum: Some((
                HashAlgo::Sha256,
                required(file, "sha256")?.to_string().to_ascii_lowercase(),
            )),
        }));
    }
    Ok(metadata)
}

// ---------------------------------------------------------------------------
// POM

/// Remove each text from `open` to the next `close`.
fn remove_sections(xml: &[u8], open: &str, close: &str) -> Vec<u8> {
    let mut kept = Vec::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find(open) {
        let tail = rest.get(start..).unwrap_or_default();
        let Some(end) = tail.find(close) else {
            break;
        };
        kept.extend_from_slice(rest.get(..start).unwrap_or_default());
        rest = tail.get(end + close.len()..).unwrap_or_default();
    }
    kept.extend_from_slice(rest);
    kept
}

/// The contents of each element `tag`, in order.
fn elements<'a>(xml: &'a [u8], tag: &str) -> Vec<&'a [u8]> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = rest.get(start + open.len()..).unwrap_or_default();
        let end = rest.find(&close).unwrap_or(rest.len());
        found.push(rest.get(..end).unwrap_or_default());
        rest = rest.get(end..).unwrap_or_default();
    }
    found
}

/// The content of the first element `tag`, or an empty string.
fn element<'a>(xml: &'a [u8], tag: &str) -> &'a [u8] {
    let open = format!("<{tag}>");
    let Some(start) = xml.find(&open) else {
        return b"";
    };
    let rest = xml.get(start + open.len()..).unwrap_or_default();
    let end = rest.find(format!("</{tag}>")).unwrap_or(rest.len());
    rest.get(..end).unwrap_or_default()
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

/// The text of the first `<tag>` element that holds one word. Each candidate
/// is scanned only up to the end of its word.
fn word<'a>(xml: &'a [u8], tag: &str) -> Option<&'a [u8]> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let skip = |text: &'a [u8]| {
        let count = text.iter().take_while(|byte| is_space(**byte)).count();
        text.get(count..).unwrap_or_default()
    };
    xml.find_iter(&open).find_map(|start| {
        let rest = skip(xml.get(start + open.len()..)?);
        let length = rest
            .iter()
            .take_while(|byte| !is_space(**byte) && **byte != b'<')
            .count();
        let (value, tail) = rest.split_at_checked(length)?;
        skip(tail).starts_with(close.as_bytes()).then_some(value)
    })
}

/// One `<dependency>` element, before its properties are replaced.
struct Declaration {
    group: BString,
    artifact: BString,
    version: BString,
    scope: BString,
    optional: bool,
    excludes: Excludes,
}

fn declarations(xml: &[u8]) -> Vec<Declaration> {
    elements(xml, "dependency")
        .into_iter()
        .map(|chunk| {
            let excludes = elements(element(chunk, "exclusions"), "exclusion")
                .into_iter()
                .map(|exclusion| {
                    let part = |tag| {
                        BString::from(
                            word(exclusion, tag)
                                .filter(|value| !value.is_empty())
                                .unwrap_or(b"*"),
                        )
                    };
                    (part("groupId"), part("artifactId"))
                })
                .collect();
            let chunk = remove_sections(chunk, "<exclusions>", "</exclusions>");
            let value = |tag| BString::from(word(&chunk, tag).unwrap_or_default());
            Declaration {
                group: value("groupId"),
                artifact: value("artifactId"),
                version: value("version"),
                scope: value("scope"),
                optional: value("optional") == "true",
                excludes,
            }
        })
        .collect()
}

/// The POM that values are replaced in.
struct Pom<'a, 'h> {
    session: &'a Session<'h>,
    properties: &'a [u8],
    name: &'a Name,
    version: &'a BString,
}

impl Pom<'_, '_> {
    fn coordinates(&self) -> String {
        format!("{}:{}", show(self.name), self.version)
    }

    /// Replace the properties in the `what` of `dependency`. Only the properties
    /// of this POM are known, not those of parent POMs.
    fn replace(&self, value: &[u8], dependency: &str, what: &str) -> Result<BString, Failure> {
        let mut value = value.to_vec();
        for _ in 0..64 {
            let Some(start) = value.find("${") else {
                return Ok(value.into());
            };
            let Some(length) = value.get(start + 2..).and_then(|rest| rest.find("}")) else {
                return Ok(value.into());
            };
            let property = value
                .get(start + 2..start + 2 + length)
                .unwrap_or_default()
                .to_vec();
            let builtin = property
                .strip_prefix(b"project.")
                .or_else(|| property.strip_prefix(b"pom."))
                .unwrap_or(&property);
            let replacement: Option<Vec<u8>> = match builtin {
                b"groupId" => Some(self.name.0.to_vec()),
                b"artifactId" => Some(self.name.1.to_vec()),
                b"version" => Some(self.version.to_vec()),
                _ => std::str::from_utf8(&property).ok().and_then(|tag| {
                    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
                    let start = self.properties.find(open.as_bytes())? + open.len();
                    let rest = self.properties.get(start..)?;
                    let text = rest.get(..rest.find(close.as_bytes())?)?;
                    let text = text.trim_with(|c| c.is_ascii() && is_space(c as u8));
                    (!text.is_empty() && !text.contains(&b'<')).then(|| text.to_vec())
                }),
            };
            let Some(replacement) = replacement else {
                return Err(fail(
                    self.session,
                    526,
                    format!(
                        "CPack APK: The {what} of '{dependency}' in the POM of '{}' refers to the unknown property '{}'.  Parent POMs are not supported.",
                        self.coordinates(),
                        property.as_bstr()
                    ),
                ));
            };
            let reference = [b"${", property.as_slice(), b"}"].concat();
            value = value.replace(&reference, &replacement);
            if value.len() > VALUE_LIMIT {
                break;
            }
        }
        Err(fail(
            self.session,
            526,
            format!(
                "CPack APK: The {what} of '{dependency}' in the POM of '{}' has properties that refer to each other.",
                self.coordinates()
            ),
        ))
    }

    /// Modules often name the group of their siblings `${project.groupId}`.
    fn name_of(&self, group: &[u8], artifact: &[u8]) -> Result<Name, Failure> {
        let raw = format!("{}:{}", group.as_bstr(), artifact.as_bstr());
        Ok((
            self.replace(group, &raw, "group")?,
            self.replace(artifact, &raw, "artifact")?,
        ))
    }

    fn version_of(&self, value: &[u8], name: &Name) -> Result<BString, Failure> {
        let value = self.replace(value, &show(name), "version")?;
        if value.is_empty() {
            return Ok(value);
        }
        let context = format!("The POM of '{}'", self.coordinates());
        plain_version(self.session, &value, &context)
    }
}

/// The metadata of a POM, and the extension of its artifact when it has one.
fn pom_metadata(
    session: &Session<'_>,
    content: &[u8],
    kind: Kind,
    name: &Name,
    version: &BString,
) -> Result<(Metadata, Option<BString>), Failure> {
    // Only the elements of the project count, not those in comments, profiles,
    // or the build, such as the dependencies of plugins.
    let mut content = remove_sections(content, "<!--", "-->");
    for tag in ["profiles", "build", "reporting"] {
        content = remove_sections(&content, &format!("<{tag}>"), &format!("</{tag}>"));
    }
    let properties = element(&content, "properties").to_vec();
    let management = element(&content, "dependencyManagement").to_vec();
    let content = remove_sections(
        &content,
        "<dependencyManagement>",
        "</dependencyManagement>",
    );
    let pom = Pom {
        session,
        properties: &properties,
        name,
        version,
    };
    let mut metadata = Metadata::default();
    // The versions of the dependencies that do not give one.
    let mut managed = BTreeMap::new();
    for entry in declarations(&management) {
        let dependency = pom.name_of(&entry.group, &entry.artifact)?;
        if kind == Kind::Platform {
            let version = pom.version_of(&entry.version, &dependency)?;
            if version.is_empty() {
                continue;
            }
            if entry.scope == "import" {
                metadata.dependencies.push(Request {
                    kind: Kind::Platform,
                    name: dependency,
                    version,
                    excludes: Vec::new(),
                });
            } else {
                metadata.constraints.push((dependency, version));
            }
        } else if entry.scope != "import" {
            managed.insert(dependency, entry.version);
        }
    }
    if kind == Kind::Platform {
        return Ok((metadata, None));
    }
    for entry in declarations(&content) {
        let dependency = pom.name_of(&entry.group, &entry.artifact)?;
        let excludes = entry
            .excludes
            .iter()
            .map(|(group, artifact)| pom.name_of(group, artifact))
            .collect::<Result<Vec<_>, _>>()?;
        if !(entry.scope.is_empty() || entry.scope == "compile" || entry.scope == "runtime")
            || entry.optional
        {
            continue;
        }
        let mut given = entry.version;
        if given.is_empty() {
            given = managed.get(&dependency).cloned().unwrap_or_default();
        }
        let given = pom.version_of(&given, &dependency)?;
        if given.is_empty() {
            return Err(fail(
                session,
                651,
                format!(
                    "CPack APK: The POM of '{}' does not give the version of '{}'.  Parent POMs and imported BOMs are not supported.",
                    pom.coordinates(),
                    show(&dependency)
                ),
            ));
        }
        metadata.dependencies.push(Request {
            kind: Kind::Library,
            name: dependency,
            version: given,
            excludes,
        });
    }
    let packaging = content
        .find("<packaging>")
        .and_then(|start| content.get(start + "<packaging>".len()..))
        .map_or(&b"jar"[..], |rest| {
            let skipped = rest.iter().take_while(|byte| is_space(**byte)).count();
            let rest = rest.get(skipped..).unwrap_or_default();
            let end = rest
                .iter()
                .position(|byte| is_space(*byte) || *byte == b'<')
                .unwrap_or(rest.len());
            rest.get(..end).unwrap_or_default()
        });
    let packaging = match packaging {
        b"pom" => None,
        b"bundle" => Some("jar".into()),
        other => Some(other.into()),
    };
    Ok((metadata, packaging))
}

// ---------------------------------------------------------------------------
// Resolution

/// The versions known for one module.
#[derive(Clone, Default)]
struct Versions {
    /// The highest version selected in this walk.
    selected: BString,
    /// The highest constraint that applies in this walk.
    constraint: BString,
    /// The highest version that this walk requested.
    requested: BString,
    /// The highest constraint that this walk saw.
    constrained: BString,
}

/// What a walk starts from: the requests and constraints of the walk before.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Floor {
    requested: BString,
    constrained: BString,
}

fn raise(version: &mut BString, candidate: &BString) -> bool {
    let raised = higher(candidate, version);
    if raised {
        version.clone_from(candidate);
    }
    raised
}

/// A selected file: its module, version, and description.
type Selected = (Name, BString, std::rc::Rc<Artifact>);

struct Graph<'s, 'h, 'r> {
    repositories: &'r mut Repositories<'s, 'h>,
    floors: BTreeMap<Name, Floor>,
    /// Exclusions that apply below a module. They only shrink.
    excludes: BTreeMap<(Kind, Name), Excludes>,
    metadata: BTreeMap<(Kind, Name, BString), std::rc::Rc<Metadata>>,
}

/// The state of one walk.
#[derive(Default)]
struct Walk {
    versions: BTreeMap<Name, Versions>,
    visited: BTreeSet<(Kind, Name)>,
    visited_names: BTreeSet<Name>,
    files: Vec<Selected>,
    queue: VecDeque<Request>,
    pending: Vec<Request>,
    again: bool,
}

impl Graph<'_, '_, '_> {
    fn visit(&mut self, walk: &mut Walk, request: Request) -> Result<(), Failure> {
        let Request {
            kind,
            name,
            version,
            excludes: incoming,
        } = request.clone();
        let versions = walk.versions.entry(name.clone()).or_default();
        if !version.is_empty() {
            raise(&mut versions.requested, &version);
        }
        let constraint = versions.constraint.clone();
        for candidate in [&version, &constraint] {
            if !candidate.is_empty()
                && raise(&mut versions.selected, candidate)
                && walk.visited_names.contains(&name)
            {
                walk.again = true;
            }
        }
        let selected = versions.selected.clone();

        let node = (kind, name.clone());
        match self.excludes.get_mut(&node) {
            None => {
                self.excludes.insert(node.clone(), incoming);
            }
            Some(known) => {
                let before = known.len();
                known.retain(|exclude| incoming.contains(exclude));
                if known.len() != before && walk.visited.contains(&node) {
                    walk.again = true;
                }
            }
        }
        if walk.visited.contains(&node) {
            return Ok(());
        }
        if selected.is_empty() {
            // A platform or a constraint may give the version later.
            walk.pending.push(request);
            return Ok(());
        }
        walk.visited.insert(node.clone());
        walk.visited_names.insert(name.clone());

        let key = (kind, name.clone(), selected.clone());
        let metadata = match self.metadata.get(&key) {
            Some(metadata) => metadata.clone(),
            None => {
                let metadata =
                    std::rc::Rc::new(self.repositories.metadata(kind, &name, &selected)?);
                self.metadata.insert(key, metadata.clone());
                metadata
            }
        };
        for (target, version) in &metadata.constraints {
            let versions = walk.versions.entry(target.clone()).or_default();
            raise(&mut versions.constrained, version);
            if raise(&mut versions.constraint, version)
                && walk.visited_names.contains(target)
                && higher(version, &versions.selected)
            {
                walk.again = true;
            }
        }
        let excludes = self.excludes.get(&node).cloned().unwrap_or_default();
        for dependency in &metadata.dependencies {
            if excluded(&dependency.name, &excludes) {
                continue;
            }
            let mut below = excludes.clone();
            for exclude in &dependency.excludes {
                if !below.contains(exclude) {
                    below.push(exclude.clone());
                }
            }
            if below.len() > EXCLUDE_LIMIT || walk.queue.len() >= REQUEST_LIMIT {
                return Err(too_large(self.repositories.session));
            }
            walk.queue.push_back(Request {
                excludes: below,
                ..dependency.clone()
            });
        }
        if let Some((target, version)) = &metadata.redirect {
            walk.queue.push_back(Request {
                kind,
                name: target.clone(),
                version: version.clone(),
                excludes,
            });
        }
        walk.files.extend(
            metadata
                .files
                .iter()
                .map(|file| (name.clone(), selected.clone(), file.clone())),
        );
        Ok(())
    }

    /// Walk the graph once from the dependencies of the configuration.
    fn walk(&mut self, roots: &[Request]) -> Result<Walk, Failure> {
        let mut walk = Walk {
            queue: roots.iter().cloned().collect(),
            ..Walk::default()
        };
        for (name, floor) in &self.floors {
            walk.versions.insert(
                name.clone(),
                Versions {
                    selected: floor.requested.clone(),
                    constraint: floor.constrained.clone(),
                    ..Versions::default()
                },
            );
        }
        let mut requests = 0_usize;
        while !walk.queue.is_empty() {
            while let Some(request) = walk.queue.pop_front() {
                requests += 1;
                if requests > REQUEST_LIMIT {
                    return Err(too_large(self.repositories.session));
                }
                self.visit(&mut walk, request)?;
            }
            // Modules without a version may have one now.
            let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut walk.pending)
                .into_iter()
                .partition(|request| {
                    walk.versions.get(&request.name).is_some_and(|versions| {
                        !versions.selected.is_empty() || !versions.constraint.is_empty()
                    })
                });
            walk.queue.extend(ready);
            walk.pending = waiting;
        }
        Ok(walk)
    }

    /// Walk until the versions and exclusions are stable.
    fn resolve(&mut self, roots: &[Request]) -> Result<Vec<Selected>, Failure> {
        let session = self.repositories.session;
        // Should the versions cycle, they are only raised from then on.
        let mut monotonic = false;
        let mut states = BTreeSet::new();
        for _ in 0..WALK_LIMIT {
            let mut walk = self.walk(roots)?;
            let mut changed = false;
            for (name, versions) in &walk.versions {
                let floor = self.floors.entry(name.clone()).or_default();
                let mut next = Floor {
                    requested: versions.requested.clone(),
                    constrained: versions.constrained.clone(),
                };
                if monotonic {
                    if higher(&floor.requested, &next.requested) {
                        next.requested.clone_from(&floor.requested);
                    }
                    if higher(&floor.constrained, &next.constrained) {
                        next.constrained.clone_from(&floor.constrained);
                    }
                }
                if next != *floor {
                    *floor = next;
                    changed = true;
                }
            }
            if changed {
                walk.again = true;
                if !monotonic && !states.insert(self.floors.clone()) {
                    monotonic = true;
                }
            }
            if walk.again {
                continue;
            }
            if walk.pending.is_empty() {
                return Ok(walk.files);
            }
            let mut modules = Vec::new();
            for request in &walk.pending {
                let module = show(&request.name);
                if !modules.contains(&module) {
                    modules.push(module);
                }
            }
            return Err(fail(
                session,
                950,
                format!(
                    "CPack APK: The Maven artifacts\n  {}\nare required without a version, and no platform or dependency constraint gives one.",
                    modules.join("\n  ")
                ),
            ));
        }
        Err(fail(
            session,
            747,
            "CPack APK: The Maven dependency versions do not become stable.".to_owned(),
        ))
    }
}

/// Resolve the dependencies and return the downloaded `.jar` and `.aar` files.
pub(super) fn resolve(session: &Session<'_>, interp: &mut Interp) -> Result<Vec<PathBuf>, Failure> {
    let dependencies = session.list(b"CPACK_APK_MAVEN_DEPENDENCIES");
    let listed = dependencies
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    session.status(format_args!(
        "CPack APK: Resolving Maven dependencies: {listed}"
    ));

    let entries = if session.defined(b"CPACK_APK_MAVEN_REPOSITORIES") {
        session.list(b"CPACK_APK_MAVEN_REPOSITORIES")
    } else {
        vec![
            "https://maven.google.com".into(),
            "https://repo.maven.apache.org/maven2".into(),
        ]
    };
    let urls = entries
        .iter()
        .map(|entry| repository_url(session, entry))
        .collect();
    // Next to the top level directory, which is removed after packaging.
    // The cache may not exist yet, and `d8` runs in the work directory.
    let cache = match session.truthy(b"CPACK_APK_MAVEN_CACHE_DIRECTORY") {
        Some(directory) => absolute(&session.cwd, directory),
        None => absolute(&session.cwd, session.var(b"CPACK_PACKAGE_DIRECTORY"))
            .join("_CPack_Packages/maven"),
    };
    let mut repositories = Repositories {
        session,
        interp,
        urls,
        cache,
    };
    let roots = dependencies
        .iter()
        .map(|coordinates| {
            let (name, version) = split_coordinates(session, coordinates)?;
            Ok(Request {
                kind: Kind::Library,
                name,
                version,
                excludes: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    let selected = Graph {
        repositories: &mut repositories,
        floors: BTreeMap::new(),
        excludes: BTreeMap::new(),
        metadata: BTreeMap::new(),
    }
    .resolve(&roots)?;

    let mut archives = Vec::new();
    for (name, version, file) in selected {
        let Some(path) = repositories.fetch(&name, &version, &file.name, file.checksum.as_ref())?
        else {
            return Err(fail(
                session,
                966,
                format!(
                    "CPack APK: '{}' of the Maven artifact '{}:{version}' could not be downloaded.",
                    file.name,
                    show(&name)
                ),
            ));
        };
        // A module may publish other files than code archives.
        let path_text = from_native_cmake(&path);
        if path_text.ends_with(b".aar") || path_text.ends_with(b".jar") {
            session.debug(format_args!("Maven dependency: {path_text}"));
            archives.push(path);
        }
    }
    Ok(archives)
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{compare_versions, contained, percent_decode, remove_sections, word};

    #[test]
    fn versions_order_like_gradle() {
        let ascending = [
            "1.0-dev",
            "1.0-alpha01",
            "1.0-beta01",
            "1.0-rc01",
            "1.0-snapshot",
            "1.0-final",
            "1.0-ga",
            "1.0-release",
            "1.0-sp1",
            "1.0",
            "1.0.1",
            "1.0.10",
            "1.1",
            "2.0-beta01",
            "2.0",
            "100000000000000000000.0",
        ];
        for (index, left) in ascending.iter().enumerate() {
            for (other, right) in ascending.iter().enumerate() {
                assert_eq!(
                    compare_versions(left.as_bytes(), right.as_bytes()),
                    index.cmp(&other),
                    "{left} {right}"
                );
            }
        }
        assert_eq!(compare_versions(b"1.0RC1", b"1.0-rc-1"), Ordering::Equal);
        assert_eq!(compare_versions(b"1.01", b"1.1"), Ordering::Equal);
    }

    #[test]
    fn repository_paths_cannot_escape_the_cache() {
        for path in ["a/b/1.0/b-1.0.jar", "a/b/1.0/sub/x.jar"] {
            assert!(contained(path.as_bytes()), "{path}");
        }
        for path in [
            "a/../b",
            "/etc/passwd",
            "a//b",
            "a/b/../../c",
            "a\\..\\b",
            "c:/x",
            "a/./b",
            "a/",
            "%2e%2e/%2e%2e/x",
            "%2e%2e%2fx",
            "a%00b",
        ] {
            assert!(!contained(path.as_bytes()), "{path}");
        }
    }

    #[test]
    fn word_elements_hold_one_trimmed_word() {
        let xml = b"<v>a b</v><v> 1.0\n</v><v>2</v>";
        assert_eq!(word(xml, "v"), Some(&b"1.0"[..]));
        assert_eq!(word(b"<v></v>", "v"), Some(&b""[..]));
        assert_eq!(word(b"<v><x/></v>", "v"), None);
        assert_eq!(word(&b"<v>".repeat(100_000), "v"), None);
    }

    #[test]
    fn text_helpers_decode_and_remove() {
        assert_eq!(percent_decode(b"/a%20b%2Fc%zz%"), b"/a b/c%zz%");
        assert_eq!(
            remove_sections(b"a<!--x-->b<!--y", "<!--", "-->"),
            b"ab<!--y"
        );
    }
}

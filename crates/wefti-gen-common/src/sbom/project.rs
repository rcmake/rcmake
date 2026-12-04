// SPDX-License-Identifier: MIT OR Apache-2.0

//! Inventory and SPDX output for a configured project.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use wefti_base::BString;
use wefti_json::{Value, write_styled};

use super::{Object, array, object, text};
use crate::GenError;

/// Components and configuration details of a project.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectInventory {
    /// Project name.
    pub name: String,
    /// Project version, if available.
    pub version: Option<String>,
    /// Absolute source directory.
    pub source_dir: String,
    /// Absolute build directory.
    pub build_dir: String,
    /// Generator used for the build.
    pub generator: Option<String>,
    /// Dependencies recorded in the project lockfile.
    pub dependencies: Vec<FetchDependency>,
    /// Results of the recorded package searches.
    pub packages: Vec<FoundPackage>,
    /// Compilers used for the build.
    pub compilers: Vec<Compiler>,
    /// Explicit creation time in seconds since the Unix epoch.
    pub source_date_epoch: Option<i64>,
}

/// A dependency recorded in the project lockfile.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct FetchDependency {
    /// Declaration name.
    pub name: String,
    /// Source specification used in the declaration.
    pub spec: Option<String>,
    /// Git repository or primary archive URL.
    pub url: Option<String>,
    /// Full Git commit identifier.
    pub commit_sha: Option<String>,
    /// Git reference used in the declaration.
    pub tag: Option<String>,
    /// Archive SHA-256 digest.
    pub sha256: Option<String>,
    /// Archive size in bytes.
    pub size: Option<u64>,
    /// CMake target used to link the dependency.
    pub link_target: Option<String>,
    /// Package URL, if the source has a known package identity.
    pub purl: Option<String>,
}

impl FetchDependency {
    pub(super) fn version(&self) -> Option<&str> {
        self.tag.as_deref().or(self.commit_sha.as_deref())
    }
}

/// The result of a `find_package` call.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct FoundPackage {
    /// Package name.
    pub name: String,
    /// Resolved package version.
    pub version: Option<String>,
    /// File selected by the package search.
    pub config_file: Option<String>,
    /// Search or selection mode.
    pub mode: Option<String>,
    /// Whether the package search succeeded.
    pub found: bool,
}

/// A compiler used by the configured project.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Compiler {
    /// CMake language name.
    pub language: String,
    /// Compiler identifier from CMake.
    pub id: Option<String>,
    /// Compiler version.
    pub version: Option<String>,
    /// Compiler executable path.
    pub path: String,
    /// Compiler executable SHA-256 digest.
    pub digest: Option<String>,
}

impl Compiler {
    pub(super) fn name(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.language)
    }
}

pub(super) fn sorted<T: Ord>(values: &[T]) -> impl Iterator<Item = &T> {
    values.iter().collect::<BTreeSet<_>>().into_iter()
}

pub(super) fn timestamp(epoch: Option<i64>) -> Result<Option<String>, GenError> {
    epoch
        .map(|seconds| {
            let time = jiff::Timestamp::from_second(seconds).map_err(|_| {
                GenError::Invalid("SOURCE_DATE_EPOCH is outside the timestamp range.".into())
            })?;
            if !(0..=9999).contains(&time.to_zoned(jiff::tz::TimeZone::UTC).year()) {
                return Err(GenError::Invalid(
                    "SOURCE_DATE_EPOCH is outside the calendar range.".into(),
                ));
            }
            Ok(time.to_string())
        })
        .transpose()
}

pub(super) fn json(value: &Value) -> BString {
    let mut bytes = write_styled(value, "  ");
    bytes.push(b'\n');
    bytes
}

fn field(out: &mut Object, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        out.insert(key.into(), text(value));
    }
}

fn uri_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

const CREATION: &str = "_:wefti-creation";
const WEFTI_AGENT: &str = "https://github.com/wefti";
const WEFTI_TOOL: &str = "https://github.com/wefti/wefti";

fn element(id: &str, kind: &str) -> Object {
    Object::from([
        ("creationInfo".into(), text(CREATION)),
        ("spdxId".into(), text(id)),
        ("type".into(), text(kind)),
    ])
}

fn package(id: &str, name: &str, version: Option<&str>, purpose: &str) -> Object {
    let mut result = element(id, "software_Package");
    result.insert("name".into(), text(name));
    result.insert("software_primaryPurpose".into(), text(purpose));
    field(&mut result, "software_packageVersion", version);
    result
}

fn external_identifier(kind: &str, identifier: &str) -> Value {
    object([
        ("type", text("ExternalIdentifier")),
        ("externalIdentifierType", text(kind)),
        ("identifier", text(identifier)),
    ])
}

fn hash(out: &mut Object, digest: Option<&str>) {
    if let Some(digest) = digest {
        out.insert(
            "verifiedUsing".into(),
            array([object([
                ("type", text("Hash")),
                ("algorithm", text("sha256")),
                ("hashValue", text(digest)),
            ])]),
        );
    }
}

fn relationship(id: &str, kind: &str, from: &str, to: impl IntoIterator<Item = Value>) -> Value {
    let mut result = element(id, "Relationship");
    result.extend([
        ("relationshipType".into(), text(kind)),
        ("from".into(), text(from)),
        ("to".into(), array(to)),
    ]);
    Value::Object(result)
}

/// Render the project inventory as SPDX 3.0.1 JSON-LD.
///
/// Use the Unix epoch as the creation date if the inventory has no explicit epoch.
///
/// # Errors
///
/// Return an error if the epoch cannot be represented in the output format.
pub fn render_spdx(inventory: &ProjectInventory) -> Result<BString, GenError> {
    let namespace = format!(
        "urn:wefti:project:{}:{}",
        uri_segment(&inventory.name),
        uri_segment(&inventory.build_dir)
    );
    let id = |suffix| format!("{namespace}#{suffix}");
    let project_id = id("project");
    let created = timestamp(inventory.source_date_epoch)?;
    let creation = Object::from([
        ("@id".into(), text(CREATION)),
        ("type".into(), text("CreationInfo")),
        ("specVersion".into(), text("3.0.1")),
        ("createdBy".into(), array([text(WEFTI_AGENT)])),
        ("createdUsing".into(), array([text(WEFTI_TOOL)])),
        (
            "created".into(),
            text(created.as_deref().unwrap_or("1970-01-01T00:00:00Z")),
        ),
    ]);
    let mut agent = element(WEFTI_AGENT, "Organization");
    agent.insert("name".into(), text("Wefti project"));
    let mut tool = element(WEFTI_TOOL, "Tool");
    tool.insert("name".into(), text("Wefti"));

    let mut project = package(
        &project_id,
        &inventory.name,
        inventory.version.as_deref(),
        "application",
    );
    let mut source_info = format!(
        "Source directory: {}\nBuild directory: {}",
        inventory.source_dir, inventory.build_dir
    );
    if let Some(generator) = &inventory.generator {
        let _ = write!(source_info, "\nGenerator: {generator}");
    }
    project.insert("software_sourceInfo".into(), text(source_info));

    let mut elements = Vec::new();
    let mut depends_on = Vec::new();
    let mut build_tools = Vec::new();
    for (index, dependency) in sorted(&inventory.dependencies).enumerate() {
        let dependency_id = format!("{namespace}#fetch-{index:04}");
        let mut node = package(
            &dependency_id,
            &dependency.name,
            dependency.version(),
            "library",
        );
        field(
            &mut node,
            "software_downloadLocation",
            dependency.url.as_deref(),
        );
        field(&mut node, "software_packageUrl", dependency.purl.as_deref());
        field(&mut node, "software_sourceInfo", dependency.spec.as_deref());
        hash(&mut node, dependency.sha256.as_deref());
        let mut identifiers = Vec::new();
        if let Some(commit) = &dependency.commit_sha {
            identifiers.push(external_identifier(
                "gitoid",
                &format!("gitoid:commit:sha1:{commit}"),
            ));
        }
        if let Some(purl) = &dependency.purl {
            identifiers.push(external_identifier("packageUrl", purl));
        }
        if !identifiers.is_empty() {
            node.insert("externalIdentifier".into(), array(identifiers));
        }
        elements.push(Value::Object(node));
        depends_on.push(text(dependency_id));
    }
    for (index, found) in sorted(&inventory.packages).enumerate() {
        let package_id = format!("{namespace}#package-{index:04}");
        let mut node = package(
            &package_id,
            &found.name,
            found.version.as_deref(),
            "library",
        );
        field(
            &mut node,
            "software_sourceInfo",
            found.config_file.as_deref(),
        );
        let message = if found.found {
            "Package found."
        } else {
            "Package search did not succeed."
        };
        let comment = found.mode.as_ref().map_or_else(
            || message.into(),
            |mode| format!("{message} Search mode: {mode}."),
        );
        node.insert("comment".into(), text(comment));
        elements.push(Value::Object(node));
        if found.found {
            depends_on.push(text(package_id));
        }
    }
    for (index, compiler) in sorted(&inventory.compilers).enumerate() {
        let compiler_id = format!("{namespace}#compiler-{index:04}");
        let mut node = package(
            &compiler_id,
            compiler.name(),
            compiler.version.as_deref(),
            "application",
        );
        node.insert(
            "software_sourceInfo".into(),
            text(format!(
                "{} compiler at {}",
                compiler.language, compiler.path
            )),
        );
        hash(&mut node, compiler.digest.as_deref());
        elements.push(Value::Object(node));
        build_tools.push(text(compiler_id));
    }
    if !depends_on.is_empty() {
        elements.push(relationship(
            &id("depends-on"),
            "dependsOn",
            &project_id,
            depends_on,
        ));
    }
    if !build_tools.is_empty() {
        elements.push(relationship(
            &id("uses-tool"),
            "usesTool",
            &project_id,
            build_tools,
        ));
    }
    elements.sort_by(|left, right| {
        left.get("spdxId")
            .and_then(Value::as_str)
            .cmp(&right.get("spdxId").and_then(Value::as_str))
    });

    let mut document = element(&id("document"), "SpdxDocument");
    let mut document_elements = vec![WEFTI_AGENT, WEFTI_TOOL, project_id.as_str()];
    document_elements.extend(
        elements
            .iter()
            .filter_map(|node| node.get("spdxId")?.as_str()),
    );
    document_elements.sort_unstable();
    document.extend([
        ("name".into(), text(inventory.name.as_str())),
        (
            "profileConformance".into(),
            array([text("core"), text("software")]),
        ),
        ("rootElement".into(), array([text(project_id.as_str())])),
        (
            "element".into(),
            array(document_elements.into_iter().map(text)),
        ),
    ]);
    Ok(json(&object([
        (
            "@context",
            text("https://spdx.org/rdf/3.0.1/spdx-context.jsonld"),
        ),
        (
            "@graph",
            array(
                [
                    Value::Object(creation),
                    Value::Object(document),
                    Value::Object(agent),
                    Value::Object(tool),
                    Value::Object(project),
                ]
                .into_iter()
                .chain(elements),
            ),
        ),
    ])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sbom::cyclonedx::render_cyclonedx;
    use wefti_json::{ReadOptions, parse};

    const SHA256: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn inventory() -> ProjectInventory {
        ProjectInventory {
            name: "demo project".into(),
            version: Some("1.2.3".into()),
            source_dir: "/src".into(),
            build_dir: "/build".into(),
            generator: Some("Ninja".into()),
            dependencies: vec![
                FetchDependency {
                    name: "zipped".into(),
                    url: Some("https://example.invalid/zip.tar.gz".into()),
                    sha256: Some(SHA256.into()),
                    size: Some(4096),
                    ..FetchDependency::default()
                },
                FetchDependency {
                    name: "gitlib".into(),
                    url: Some("https://github.com/example/gitlib.git".into()),
                    commit_sha: Some(COMMIT.into()),
                    purl: Some(format!("pkg:github/example/gitlib@{COMMIT}")),
                    ..FetchDependency::default()
                },
            ],
            packages: vec![
                FoundPackage {
                    name: "ZLIB".into(),
                    version: Some("1.3.1".into()),
                    mode: Some("config".into()),
                    config_file: Some("/opt/zlib/ZLIBConfig.cmake".into()),
                    found: true,
                },
                FoundPackage {
                    name: "NotFound".into(),
                    ..FoundPackage::default()
                },
            ],
            compilers: vec![
                Compiler {
                    language: "CXX".into(),
                    id: Some("Clang".into()),
                    version: Some("18.0.0".into()),
                    path: "/usr/bin/clang++".into(),
                    digest: Some(SHA256.into()),
                },
                Compiler {
                    language: "C".into(),
                    path: "/usr/bin/cc".into(),
                    ..Compiler::default()
                },
            ],
            source_date_epoch: None,
        }
    }

    fn list<'a>(node: &'a Value, key: &str) -> &'a [Value] {
        node.get(key).and_then(Value::as_array).expect("array")
    }

    fn string<'a>(node: &'a Value, key: &str) -> &'a str {
        node.get(key).and_then(Value::as_str).expect("string")
    }

    #[test]
    fn both_formats_are_byte_identical_after_reordering_and_deduplication() {
        let before = inventory();
        let mut after = before.clone();
        after.dependencies.reverse();
        after.dependencies.push(before.dependencies[0].clone());
        after.packages.reverse();
        after.compilers.reverse();
        for render in [render_spdx, render_cyclonedx] {
            assert_eq!(
                render(&before).expect("document"),
                render(&after).expect("document")
            );
        }
    }

    #[test]
    fn spdx_package_and_relationship_fields_use_the_context_terms() {
        let json = render_spdx(&inventory()).expect("SPDX");
        let doc = parse(&json, &ReadOptions::default()).expect("JSON");
        assert_eq!(
            string(&doc, "@context"),
            "https://spdx.org/rdf/3.0.1/spdx-context.jsonld"
        );
        let graph = list(&doc, "@graph");
        let nodes = |kind| {
            graph
                .iter()
                .filter(move |node| string(node, "type") == kind)
        };
        let creation = nodes("CreationInfo").next().expect("creation info");
        assert_eq!(string(creation, "specVersion"), "3.0.1");
        assert_eq!(string(creation, "created"), "1970-01-01T00:00:00Z");
        let document = nodes("SpdxDocument").next().expect("document");
        assert_eq!(list(document, "rootElement").len(), 1);
        assert!(
            list(document, "element")
                .windows(2)
                .all(|pair| pair[0].as_str() < pair[1].as_str())
        );
        let packages: Vec<_> = nodes("software_Package").collect();
        assert_eq!(packages.len(), 7);
        let git = packages
            .iter()
            .find(|node| string(node, "name") == "gitlib")
            .expect("git");
        let identifiers = list(git, "externalIdentifier");
        assert_eq!(string(&identifiers[0], "externalIdentifierType"), "gitoid");
        assert_eq!(
            string(&identifiers[0], "identifier"),
            format!("gitoid:commit:sha1:{COMMIT}")
        );
        assert_eq!(
            string(&identifiers[1], "externalIdentifierType"),
            "packageUrl"
        );
        let archive = packages
            .iter()
            .find(|node| string(node, "name") == "zipped")
            .expect("archive");
        let hash = &list(archive, "verifiedUsing")[0];
        assert_eq!(string(hash, "algorithm"), "sha256");
        assert_eq!(string(hash, "hashValue"), SHA256);
        let depends = nodes("Relationship")
            .find(|node| string(node, "relationshipType") == "dependsOn")
            .expect("dependsOn");
        assert_eq!(list(depends, "to").len(), 3);
        let tools = nodes("Relationship")
            .find(|node| string(node, "relationshipType") == "usesTool")
            .expect("usesTool");
        assert_eq!(list(tools, "to").len(), 2);
    }

    #[test]
    fn cyclonedx_components_tools_and_edges_have_sorted_references() {
        let json = render_cyclonedx(&inventory()).expect("CycloneDX");
        let doc = parse(&json, &ReadOptions::default()).expect("JSON");
        assert_eq!(string(&doc, "bomFormat"), "CycloneDX");
        assert_eq!(string(&doc, "specVersion"), "1.6");
        assert_eq!(doc.get("version").and_then(Value::as_u64), Some(1));
        let components = list(&doc, "components");
        assert_eq!(string(&components[0], "name"), "gitlib");
        assert_eq!(
            string(&list(&components[0], "externalReferences")[0], "type"),
            "vcs"
        );
        assert_eq!(
            string(&list(&components[1], "externalReferences")[0], "type"),
            "distribution"
        );
        assert_eq!(string(&list(&components[1], "hashes")[0], "alg"), "SHA-256");
        let metadata = doc.get("metadata").expect("metadata");
        assert!(metadata.get("timestamp").is_none());
        let tools = list(metadata.get("tools").expect("tools"), "components");
        assert!(tools.iter().any(|tool| string(tool, "name") == "Wefti"));
        assert_eq!(tools.len(), 3);
        let edges = list(&doc, "dependencies");
        assert!(
            edges
                .windows(2)
                .all(|pair| string(&pair[0], "ref") < string(&pair[1], "ref"))
        );
        let root = edges
            .iter()
            .find(|node| string(node, "ref") == "project")
            .expect("root");
        assert_eq!(list(root, "dependsOn").len(), 5);
    }

    #[test]
    fn explicit_epoch_sets_both_timestamps_and_rejects_out_of_range_values() {
        let mut inventory = inventory();
        inventory.source_date_epoch = Some(1);
        let spdx = render_spdx(&inventory).expect("SPDX");
        let cdx = render_cyclonedx(&inventory).expect("CycloneDX");
        assert!(
            spdx.to_string()
                .contains(r#""created" : "1970-01-01T00:00:01Z""#)
        );
        assert!(
            cdx.to_string()
                .contains(r#""timestamp" : "1970-01-01T00:00:01Z""#)
        );
        inventory.source_date_epoch = Some(i64::MAX);
        assert!(render_spdx(&inventory).is_err());
        assert!(render_cyclonedx(&inventory).is_err());
    }
}

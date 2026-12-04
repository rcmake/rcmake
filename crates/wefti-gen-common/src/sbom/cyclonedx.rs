// SPDX-License-Identifier: MIT OR Apache-2.0

//! CycloneDX 1.6 JSON output for a configured project.

use std::collections::BTreeMap;

use wefti_base::BString;
use wefti_json::Value;

use super::project::{ProjectInventory, json, sorted, timestamp};
use super::{Object, array, object, text};
use crate::GenError;

fn component(
    reference: &str,
    kind: &str,
    name: &str,
    version: Option<&str>,
    digest: Option<&str>,
) -> Object {
    let mut result = Object::from([
        ("bom-ref".into(), text(reference)),
        ("type".into(), text(kind)),
        ("name".into(), text(name)),
    ]);
    if let Some(version) = version {
        result.insert("version".into(), text(version));
    }
    if let Some(digest) = digest {
        result.insert(
            "hashes".into(),
            array([object([
                ("alg", text("SHA-256")),
                ("content", text(digest)),
            ])]),
        );
    }
    result
}

fn properties<const N: usize>(values: [(&str, Option<&str>); N]) -> Value {
    array(
        values.into_iter().filter_map(|(name, value)| {
            Some(object([("name", text(name)), ("value", text(value?))]))
        }),
    )
}

/// Render the project inventory as CycloneDX 1.6 JSON.
///
/// # Errors
///
/// Return an error if the epoch cannot be represented in the output format.
pub fn render_cyclonedx(inventory: &ProjectInventory) -> Result<BString, GenError> {
    let mut project = component(
        "project",
        "application",
        &inventory.name,
        inventory.version.as_deref(),
        None,
    );
    project.insert(
        "properties".into(),
        properties([
            ("wefti:build-dir", Some(&inventory.build_dir)),
            ("wefti:generator", inventory.generator.as_deref()),
            ("wefti:source-dir", Some(&inventory.source_dir)),
        ]),
    );

    let mut tools = BTreeMap::new();
    tools.insert(
        "tool-wefti".into(),
        component(
            "tool-wefti",
            "application",
            "Wefti",
            Some(env!("CARGO_PKG_VERSION")),
            None,
        ),
    );
    let mut components = BTreeMap::new();
    let mut edges = BTreeMap::new();
    let mut project_edges = Vec::new();

    for (index, dependency) in sorted(&inventory.dependencies).enumerate() {
        let reference = format!("fetch-{index:04}");
        let mut node = component(
            &reference,
            "library",
            &dependency.name,
            dependency.version(),
            dependency.sha256.as_deref(),
        );
        if let Some(purl) = &dependency.purl {
            node.insert("purl".into(), text(purl.as_str()));
        }
        if let Some(url) = &dependency.url {
            let kind = if dependency.commit_sha.is_some() || dependency.tag.is_some() {
                "vcs"
            } else {
                "distribution"
            };
            node.insert(
                "externalReferences".into(),
                array([object([("type", text(kind)), ("url", text(url.as_str()))])]),
            );
        }
        node.insert(
            "properties".into(),
            properties([
                ("wefti:commit", dependency.commit_sha.as_deref()),
                ("wefti:link-target", dependency.link_target.as_deref()),
                (
                    "wefti:size",
                    dependency.size.map(|size| size.to_string()).as_deref(),
                ),
                ("wefti:spec", dependency.spec.as_deref()),
            ]),
        );
        edges.insert(reference.clone(), Vec::new());
        project_edges.push(reference.clone());
        components.insert(reference, node);
    }
    for (index, found) in sorted(&inventory.packages).enumerate() {
        let reference = format!("package-{index:04}");
        let mut node = component(
            &reference,
            "library",
            &found.name,
            found.version.as_deref(),
            None,
        );
        node.insert(
            "properties".into(),
            properties([
                ("wefti:config-file", found.config_file.as_deref()),
                (
                    "wefti:found",
                    Some(if found.found { "true" } else { "false" }),
                ),
                ("wefti:search-mode", found.mode.as_deref()),
            ]),
        );
        if found.found {
            project_edges.push(reference.clone());
        }
        edges.insert(reference.clone(), Vec::new());
        components.insert(reference, node);
    }
    for (index, compiler) in sorted(&inventory.compilers).enumerate() {
        let reference = format!("compiler-{index:04}");
        let mut node = component(
            &reference,
            "application",
            compiler.name(),
            compiler.version.as_deref(),
            compiler.digest.as_deref(),
        );
        node.insert(
            "properties".into(),
            properties([
                ("wefti:language", Some(&compiler.language)),
                ("wefti:path", Some(&compiler.path)),
            ]),
        );
        edges.insert(reference.clone(), Vec::new());
        project_edges.push(reference.clone());
        tools.insert(reference, node);
    }
    project_edges.sort_unstable();
    edges.insert("project".into(), project_edges);

    let mut metadata = Object::from([
        ("component".into(), Value::Object(project)),
        (
            "tools".into(),
            object([("components", array(tools.into_values().map(Value::Object)))]),
        ),
    ]);
    if let Some(stamp) = timestamp(inventory.source_date_epoch)? {
        metadata.insert("timestamp".into(), text(stamp));
    }
    Ok(json(&object([
        (
            "$schema",
            text("https://cyclonedx.org/schema/bom-1.6.schema.json"),
        ),
        ("bomFormat", text("CycloneDX")),
        ("specVersion", text("1.6")),
        ("version", Value::UInt(1)),
        ("metadata", Value::Object(metadata)),
        (
            "components",
            array(components.into_values().map(Value::Object)),
        ),
        (
            "dependencies",
            array(edges.into_iter().map(|(reference, dependencies)| {
                object([
                    ("ref", text(reference)),
                    ("dependsOn", array(dependencies.into_iter().map(text))),
                ])
            })),
        ),
    ])))
}

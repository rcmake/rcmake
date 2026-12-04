//! SPDX 3.0.1 JSON-LD software bill of materials.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use wefti_base::{BString, list};
use wefti_genex::{ConfigId, EvalContext, GenexNode, PreprocessMode, TargetHandle, UsageTraversal};
use wefti_json::{Value, write_styled};
use wefti_model::{
    DirId, ExportKind, InstallKind, ProjectMetadata, ProjectModel, SbomSpec, Target, TargetId,
    TargetKind,
};
use wefti_resolve::{GenerationResult, usage::UsageResolver};

use crate::{
    GenError,
    export::provenance::{
        author_warnings_enabled, component, exports, generation_error, generator_diagnostic,
        imported_package, imported_version, package_variable, unknown_import,
    },
};

/// CycloneDX output for a configured project.
pub mod cyclonedx;
/// Inventory and SPDX output for a configured project.
pub mod project;

type Object = BTreeMap<BString, Value>;
const CREATION_INFO: &str = "_:Build#CreationInfo";

/// Render an SPDX document for one configuration. Use an empty name for `noconfig`.
///
/// # Errors
///
/// Return an error for an invalid format, export set, or link expression.
pub fn render_sbom(
    model: &ProjectModel,
    result: &GenerationResult,
    spec: &SbomSpec,
    config: &[u8],
) -> Result<BString, GenError> {
    render_for_tree(
        model,
        result,
        spec,
        DirId::ROOT,
        config,
        PreprocessMode::Build,
        0,
    )
    .map(|output| output.contents)
}

pub(crate) fn validate_format(format: &[u8]) -> Result<(), GenError> {
    if valid_format(format) {
        return Ok(());
    }
    Err(generation_error([format!(
        r#"CMAKE_INSTALL_SBOM_FORMATS given invalid format "{}"."#,
        BString::from(format),
    )
    .into()]))
}

fn valid_format(format: &[u8]) -> bool {
    matches!(
        format,
        b"" | b"spdx" | b"spdx-3.0+json" | b"spdx-3.0.1+json"
    )
}

pub(crate) fn with_project_metadata(model: &ProjectModel, dir: DirId, spec: &SbomSpec) -> SbomSpec {
    let current = model.definition(dir, b"PROJECT_NAME");
    let project = match &spec.project {
        ProjectMetadata::Named(name) => Some(name),
        ProjectMetadata::Current => current.filter(|name| *name == &spec.name),
        ProjectMetadata::None => None,
    };
    let mut spec = spec.clone();
    if let Some(project) = project {
        let field = |suffix: &[u8]| {
            model
                .definition(dir, &[project.as_slice(), b"_", suffix].concat())
                .filter(|value| !value.is_empty())
                .cloned()
        };
        let license = field(b"SPDX_LICENSE").or_else(|| field(b"LICENSE"));
        spec.data_license = spec.data_license.or_else(|| license.clone());
        spec.default_license = spec.default_license.or(license);
        spec.version = spec.version.or_else(|| field(b"VERSION"));
        spec.description = spec.description.or_else(|| field(b"DESCRIPTION"));
        spec.homepage_url = spec.homepage_url.or_else(|| field(b"HOMEPAGE_URL"));
    }
    spec
}

pub(crate) struct SbomOutput {
    pub(crate) contents: BString,
    pub(crate) warnings: BTreeSet<BString>,
}

pub(crate) fn render_for_tree(
    model: &ProjectModel,
    result: &GenerationResult,
    spec: &SbomSpec,
    dir: DirId,
    config: &[u8],
    mode: PreprocessMode,
    epoch_seconds: i64,
) -> Result<SbomOutput, GenError> {
    if let Some(format) = &spec.format
        && !valid_format(format)
    {
        return Err(GenError::Invalid(
            format!(r#"SBOM given invalid format "{format}"."#).into(),
        ));
    }
    let explicit_default_license = spec.default_license.is_some();
    let spec = with_project_metadata(model, dir, spec);
    let mut roots = BTreeSet::new();
    let mut queue = VecDeque::new();
    for set in &spec.exports {
        let members = model
            .exports
            .get(set)
            .ok_or_else(|| GenError::Invalid(format!("Unknown export set \"{set}\".").into()))?;
        for &id in &members.targets {
            if roots.insert(id) {
                queue.push_back(id);
            }
        }
    }
    let created = jiff::Timestamp::from_second(epoch_seconds)
        .map_err(|error| GenError::Invalid(error.to_string().into()))?
        .to_string();
    let creation = object([
        ("@id", text(CREATION_INFO)),
        (
            "comment",
            text("This SBOM was generated from the CMakeLists.txt File"),
        ),
        ("created", text(created.as_str())),
        (
            "createdBy",
            array([text("https://gitlab.kitware.com/cmake/cmake")]),
        ),
        ("specVersion", text("3.0.1")),
        ("type", text("CreationInfo")),
    ]);
    let mut document = node(&spec.name, "SPDXDocument", "SpdxDocument");
    document.insert("name".into(), text(spec.name.clone()));
    document.insert(
        "profileConformance".into(),
        array([text("core"), text("software")]),
    );
    optional(&mut document, "description", spec.description.as_ref());
    if let Some(license) = spec.data_license.as_ref().filter(|value| !value.is_empty()) {
        document.insert(
            "dataLicense".into(),
            license_expression(&spec.name, "DataLicenseExpression", license),
        );
    }
    let mut usage = UsageResolver::new(model);
    let mut link_languages: HashMap<TargetId, &BString> = HashMap::new();
    for facts in &result.targets {
        if facts.config.matches(config)
            && let Some(link) = &facts.link
        {
            link_languages.entry(facts.id).or_insert(&link.language);
        }
    }
    let sbom_owners = build_sbom_owners(model, mode);
    let mut visited = BTreeSet::new();
    let mut dependencies_seen = BTreeSet::new();
    let mut identities = BTreeMap::new();
    let mut warnings = BTreeSet::new();
    let mut root_elements = Vec::new();
    let mut elements = Vec::new();
    let mut imported_relationships = Vec::new();
    let mut relationships = Vec::new();
    while let Some(id) = queue.pop_front() {
        if !visited.insert(id) {
            continue;
        }
        let target = model
            .target(id)
            .ok_or_else(|| GenError::Invalid("Unknown SBOM target.".into()))?;
        let is_root = roots.contains(&id);
        let identity = identities
            .get(&id)
            .cloned()
            .unwrap_or_else(|| Identity::local(target));
        let name = &identity.name;
        if is_root {
            root_elements.push(package(model, target, &identity, &spec, true, &created));
        } else if identity.bare {
            continue;
        }

        let links = target_links(model, &link_languages, &mut usage, id, target, config, mode)?;
        let mut dependencies = Vec::new();
        let mut shared = Vec::new();
        let mut seen_deps = HashSet::new();
        let mut seen_shared = HashSet::new();
        for (lookup, link) in links {
            if let Some(dependency) = model.find_target(lookup, &link) {
                if dependency == id {
                    continue;
                }
                if let Some(dependency_target) = model.target(dependency) {
                    if !identities.contains_key(&dependency) && !roots.contains(&dependency) {
                        let identity = dependency_identity(
                            model,
                            result,
                            &sbom_owners,
                            dependency,
                            dependency_target,
                            target,
                            mode,
                            &mut warnings,
                        )?;
                        identities.insert(dependency, identity);
                    }
                    let identity = identities
                        .get(&dependency)
                        .cloned()
                        .unwrap_or_else(|| Identity::local(dependency_target));
                    if !roots.contains(&dependency)
                        && dependencies_seen.insert(identity.name.clone())
                    {
                        elements.push(package(
                            model,
                            dependency_target,
                            &identity,
                            &spec,
                            false,
                            &created,
                        ));
                    }
                    queue.push_back(dependency);
                    if dependency_target.kind == TargetKind::UnknownLibrary {
                        continue;
                    }
                    let package_urn = urn(&identity.name, "Package");
                    let (group, seen_group) = if dependency_target.kind == TargetKind::SharedLibrary
                    {
                        (&mut shared, &mut seen_shared)
                    } else {
                        (&mut dependencies, &mut seen_deps)
                    };
                    if seen_group.insert(package_urn.clone()) {
                        group.push(text(package_urn));
                    }
                }
            } else if !link.starts_with(b"-") && dependencies_seen.insert(link.clone()) {
                let mut package = node(&link, "Package", "software_Package");
                package.insert("name".into(), text(link));
                elements.push(Value::Object(package));
            }
        }
        let relationships = if target.is_imported() {
            &mut imported_relationships
        } else {
            &mut relationships
        };
        if !dependencies.is_empty() {
            relationships.push(relationship(
                name,
                "StaticRelationship",
                "dependsOn",
                dependencies,
                Some("Required Build-Time Libraries"),
            ));
        }
        if !shared.is_empty() {
            relationships.push(relationship(
                name,
                "SharedRelationship",
                "dependsOn",
                shared,
                Some("Required Run-Time Libraries"),
            ));
        }
        if let Some(license) = target
            .props
            .get(b"SPDX_LICENSE")
            .or_else(|| {
                is_root
                    .then(|| {
                        if explicit_default_license {
                            spec.default_license.as_ref()
                        } else {
                            target_license(model, target, &spec)
                        }
                    })
                    .flatten()
            })
            .filter(|value| !value.is_empty())
        {
            relationships.push(relationship(
                name,
                "DeclaredLicenseRelationship",
                "hasDeclaredLicense",
                vec![license_expression(name, "LicenseExpression", license)],
                None,
            ));
        }
    }
    if !elements.is_empty() {
        document.insert("element".into(), array(elements));
    }
    document.insert("rootElement".into(), array(root_elements));
    let graph = [creation, Value::Object(document)]
        .into_iter()
        .chain(imported_relationships)
        .chain(relationships);
    let contents = write_styled(
        &object([
            (
                "@context",
                text("https://spdx.org/rdf/3.0.1/spdx-context.jsonld"),
            ),
            ("@graph", array(graph)),
        ]),
        "  ",
    );
    Ok(SbomOutput { contents, warnings })
}

fn target_links(
    model: &ProjectModel,
    link_languages: &HashMap<TargetId, &BString>,
    usage: &mut UsageResolver<'_>,
    id: TargetId,
    target: &Target,
    config: &[u8],
    mode: PreprocessMode,
) -> Result<Vec<(DirId, BString)>, GenError> {
    let handle = TargetHandle(id.index() as u32);
    let mut context = EvalContext {
        config: ConfigId(config.into()),
        head: Some(handle),
        current: Some(handle),
        traversal: UsageTraversal::Link,
        link_language: link_languages.get(&id).map(|language| (*language).clone()),
        ..EvalContext::default()
    };
    let mut links = Vec::new();
    for (items, property) in [
        (&target.usage.link_libraries, b"LINK_LIBRARIES".as_slice()),
        (
            &target.usage.interface_link_libraries,
            b"INTERFACE_LINK_LIBRARIES",
        ),
    ] {
        context.site.property = Some(property.into());
        let entries: Vec<_> = items.as_ref().map_or_else(
            || {
                target
                    .props
                    .get(property)
                    .into_iter()
                    .map(|value| (target.dir, value))
                    .collect()
            },
            |items| {
                items
                    .iter()
                    .map(|item| (item.lookup_dir, &item.text.value))
                    .collect()
            },
        );
        for (dir, value) in entries {
            let ast = wefti_genex::parse(value)
                .map_err(|error| GenError::Invalid(error.to_string().into()))?;
            let mut ast = wefti_genex::strip(&ast, mode);
            if !prepare_link_nodes(&mut ast.nodes) {
                return Err(generation_error([format!(
                    r#"Property "{}" of target "{}" contains a generator expression that is not allowed for SBOM generation."#,
                    BString::from(property), target.name,
                ).into()]));
            }
            let (value, _) = wefti_genex::evaluate(&ast, &context, &mut usage.host(dir))
                .map_err(|error| GenError::Invalid(error.to_string().into()))?;
            links.extend(
                list::split(&value, list::Empty::Drop)
                    .into_iter()
                    .filter(|link| {
                        ![
                            b"<LINK_LIBRARY:".as_slice(),
                            b"</LINK_LIBRARY:",
                            b"<LINK_GROUP:",
                            b"</LINK_GROUP:",
                        ]
                        .iter()
                        .any(|marker| link.starts_with(marker))
                    })
                    .map(|link| (dir, link)),
            );
        }
    }
    // Imported targets can refer to a target with the same name in another directory.
    links.retain(|(dir, link)| model.find_target(*dir, link) != Some(id));
    Ok(links)
}

fn prepare_link_nodes(nodes: &mut [GenexNode]) -> bool {
    for node in nodes {
        let GenexNode::Expr(expr) = node else {
            continue;
        };
        if let [GenexNode::Text(name)] = expr.identifier.as_mut_slice() {
            match name.as_slice() {
                b"COMPILE_ONLY" => *name = "LINK_ONLY".into(),
                b"TARGET_PROPERTY"
                    if expr.params.as_ref().is_some_and(|params| params.len() == 1) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        if !prepare_link_nodes(&mut expr.identifier)
            || expr
                .params
                .iter_mut()
                .flatten()
                .any(|param| !prepare_link_nodes(param))
        {
            return false;
        }
    }
    true
}

#[derive(Clone)]
struct Identity {
    name: BString,
    origin: Option<BString>,
    bare: bool,
}

impl Identity {
    fn local(target: &Target) -> Self {
        Self {
            name: target.name.clone(),
            origin: None,
            bare: false,
        }
    }

    fn external(origin: &[u8], component: &[u8]) -> Self {
        Self {
            name: [origin, b":", component].concat().into(),
            origin: Some(origin.into()),
            bare: false,
        }
    }
}

fn build_sbom_owners(model: &ProjectModel, mode: PreprocessMode) -> HashMap<TargetId, &BString> {
    let mut owners = HashMap::new();
    let specs: Box<dyn Iterator<Item = &SbomSpec>> = if mode == PreprocessMode::Install {
        Box::new(model.installs.iter().filter_map(|rule| match &rule.kind {
            InstallKind::Sbom(spec) => Some(spec.as_ref()),
            _ => None,
        }))
    } else {
        Box::new(
            model
                .build_exports
                .iter()
                .filter_map(|rule| match &rule.kind {
                    ExportKind::Sbom(spec) => Some(spec),
                    _ => None,
                }),
        )
    };
    for spec in specs {
        for set_name in &spec.exports {
            if let Some(set) = model.exports.get(set_name) {
                for &target_id in &set.targets {
                    owners.entry(target_id).or_insert(&spec.name);
                }
            }
        }
    }
    owners
}

#[allow(clippy::too_many_arguments)]
fn dependency_identity(
    model: &ProjectModel,
    result: &GenerationResult,
    sbom_owners: &HashMap<TargetId, &BString>,
    id: TargetId,
    target: &Target,
    consumer: &Target,
    mode: PreprocessMode,
    warnings: &mut BTreeSet<BString>,
) -> Result<Identity, GenError> {
    if target.is_imported() {
        if let Some(package) = imported_package(model, target) {
            let namespace = [package, b"::"].concat();
            return Ok(Identity::external(package, &component(target, &namespace)));
        }
        if author_warnings_enabled(model) {
            warnings.insert(generator_diagnostic(unknown_import(consumer, target), true));
        }
        return Ok(Identity {
            bare: true,
            ..Identity::local(target)
        });
    }
    let candidates = exports(model, result, id, mode)?;
    if let Some(first) = candidates.first() {
        let multiple_sets = candidates.iter().any(|other| other.set != first.set);
        if multiple_sets
            || candidates
                .iter()
                .any(|other| other.namespace != first.namespace)
        {
            let files = candidates
                .iter()
                .map(|entry| entry.file.as_slice())
                .collect::<Vec<_>>()
                .join(b", ".as_slice());
            let reason = if multiple_sets {
                "that is in multiple export sets"
            } else {
                "that is in an export set which is exported multiple times with different namespaces"
            };
            return Err(generation_error([format!(
                "Target \"{}\" references target \"{}\" {reason}: {}.\nAn SBOM cannot attribute a dependency exported in more than one export set or with more than one namespace.  Consider consolidating the exports of the \"{}\" target to a single export.",
                consumer.name, target.name, BString::from(files), target.name,
            ).into()]));
        }
        if let Some(origin) = first.namespace.strip_suffix(b"::") {
            return Ok(Identity::external(
                origin,
                &component(target, &first.namespace),
            ));
        }
        if author_warnings_enabled(model) {
            warnings.insert(generator_diagnostic(format!(
                r#"Target "{}" references target "{}", whose export does not use the standard namespace separator.  The dependency will be recorded by its bare target name without provenance."#,
                consumer.name, target.name,
            ), true));
        }
        return Ok(Identity {
            bare: true,
            ..Identity::local(target)
        });
    }
    if let Some(&spec_name) = sbom_owners.get(&id) {
        return Ok(Identity::external(spec_name, &component(target, b"")));
    }
    Ok(Identity::local(target))
}

fn target_license<'a>(
    model: &'a ProjectModel,
    target: &Target,
    spec: &'a SbomSpec,
) -> Option<&'a BString> {
    if spec.project != ProjectMetadata::None
        && let Some(project) = target
            .props
            .get(b"_WEFTI_TARGET_PROJECT_NAME")
            .filter(|name| !name.is_empty())
        && let Some(license) = package_variable(model, target.dir, project, b"_SPDX_LICENSE")
    {
        return Some(license);
    }
    spec.default_license.as_ref()
}

fn package(
    model: &ProjectModel,
    target: &Target,
    identity: &Identity,
    spec: &SbomSpec,
    root: bool,
    created: &str,
) -> Value {
    let name = &identity.name;
    let mut package = node(name, "Package", "software_Package");
    package.insert("name".into(), text(name.clone()));
    if let Some(origin) = &identity.origin {
        let mut organization = node(origin, "Organization", "Organization");
        organization.insert("name".into(), text(origin.clone()));
        package.insert("originatedBy".into(), array([Value::Object(organization)]));
        package.insert("builtTime".into(), text(created));
        package.insert(
            "externalRef".into(),
            array([object([
                ("externalRefType", text("buildSystem")),
                ("locator", text(format!("cmake:find_package({origin})"))),
                ("type", text("ExternalRef")),
            ])]),
        );
    } else if !identity.bare {
        let purpose = if target.kind == TargetKind::Executable {
            "application"
        } else {
            "library"
        };
        package.insert("software_primaryPurpose".into(), text(purpose));
    }
    optional(
        &mut package,
        "software_packageVersion",
        target
            .props
            .get(b"VERSION")
            .or_else(|| {
                identity
                    .origin
                    .as_ref()
                    .and_then(|origin| imported_version(model, target, origin))
            })
            .or_else(|| root.then_some(spec.version.as_ref()).flatten()),
    );
    if root {
        optional(
            &mut package,
            "software_homePage",
            spec.homepage_url.as_ref(),
        );
        optional(
            &mut package,
            "software_downloadLocation",
            spec.package_url.as_ref(),
        );
    }
    Value::Object(package)
}

fn relationship(
    name: &[u8],
    id: &str,
    kind: &str,
    to: Vec<Value>,
    description: Option<&str>,
) -> Value {
    let mut relationship = node(name, id, "Relationship");
    relationship.insert("from".into(), text(urn(name, "Package")));
    relationship.insert("relationshipType".into(), text(kind));
    relationship.insert("to".into(), array(to));
    if let Some(description) = description {
        relationship.insert("description".into(), text(description));
    }
    Value::Object(relationship)
}

fn license_expression(name: &[u8], id: &str, license: &BString) -> Value {
    let mut expression = node(name, id, "simplelicensing_LicenseExpression");
    expression.insert(
        "simplelicensing_licenseExpression".into(),
        text(license.clone()),
    );
    Value::Object(expression)
}

fn node(name: &[u8], id: &str, kind: &str) -> Object {
    BTreeMap::from([
        ("creationInfo".into(), text(CREATION_INFO)),
        ("spdxId".into(), text(urn(name, id))),
        ("type".into(), text(kind)),
    ])
}

fn urn(name: &[u8], id: &str) -> BString {
    [b"urn:", name, b"#", id.as_bytes()].concat().into()
}

fn optional(out: &mut Object, field: &str, value: Option<&BString>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        out.insert(field.into(), text(value.clone()));
    }
}

fn text(value: impl Into<BString>) -> Value {
    Value::string(value)
}

fn array(values: impl IntoIterator<Item = Value>) -> Value {
    Value::Array(values.into_iter().collect())
}

fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

#[cfg(test)]
mod tests;

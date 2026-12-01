//! Convert resolved build facts to an Xcode project.

mod bundle;
mod config;
pub(crate) mod link;
mod sources;
mod targets;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
};

use wefti_base::{BString, truth};
use wefti_gen_common::{
    GenError,
    ide::{
        IdeProject, UtilityKind, UtilityTarget, first_config_dependencies, project_roots,
        targets_for_root_indexed, utility_targets, xcode_force_linker_source,
    },
};
use wefti_host::{Host, path::to_native};
use wefti_model::{
    CustomCommandKind, DirId, GeneratorKind, ProjectModel, Target, TargetEvent, TargetId,
    TargetKind,
};
use wefti_resolve::{
    BuildGraph, GenerationResult, GraphTarget, ResolvedTarget,
    ide::{IdeCustomPhase, XcodeConfigFiles},
};

use crate::{
    file_name, ids,
    object::{Attrs, Isa, Objects, Reference, Value, attrs, list},
    phases, plist, scheme, settings, text, workspace, write_file,
};

use sources::Group;

pub(crate) struct XcodeIndices<'a> {
    pub(crate) resolved: HashMap<(TargetId, &'a [u8]), &'a ResolvedTarget>,
    pub(crate) first_config_deps: HashMap<TargetId, Vec<TargetId>>,
    pub(crate) graph_by_config: HashMap<&'a [u8], &'a BuildGraph>,
    pub(crate) graph_target: HashMap<(&'a [u8], &'a [u8]), &'a GraphTarget>,
    pub(crate) first_graph_in_all: HashMap<&'a [u8], bool>,
    pub(crate) objlib_objects: HashMap<(&'a [u8], &'a [u8]), Vec<TargetId>>,
    pub(crate) output_rule_verbatim: Vec<bool>,
    pub(crate) target_events: HashMap<TargetId, Vec<(IdeCustomPhase, bool)>>,
    pub(crate) guid_keys: BTreeMap<String, (Isa, String)>,
}

impl<'a> XcodeIndices<'a> {
    pub(crate) fn new(
        model: &'a ProjectModel,
        result: &'a GenerationResult,
        utilities: &[UtilityTarget],
    ) -> Self {
        let mut resolved = HashMap::with_capacity(result.targets.len());
        let mut objlib_objects: HashMap<(&'a [u8], &'a [u8]), Vec<TargetId>> = HashMap::new();
        for target in &result.targets {
            resolved.insert((target.id, target.config.0.as_slice()), target);
            if target.metadata.kind == TargetKind::ObjectLibrary {
                for unit in &target.compile_units {
                    objlib_objects
                        .entry((target.config.0.as_slice(), unit.object.as_slice()))
                        .or_default()
                        .push(target.id);
                }
            }
        }
        let first_config_deps = first_config_dependencies(result);
        let mut graph_by_config: HashMap<&'a [u8], &'a BuildGraph> =
            HashMap::with_capacity(result.graphs.len());
        let mut graph_target: HashMap<(&'a [u8], &'a [u8]), &'a GraphTarget> = HashMap::new();
        for graph in &result.graphs {
            let cfg = graph.config.0.as_slice();
            if let std::collections::hash_map::Entry::Vacant(entry) = graph_by_config.entry(cfg) {
                entry.insert(graph);
                for item in &graph.targets {
                    graph_target
                        .entry((cfg, item.name.as_slice()))
                        .or_insert(item);
                }
            }
        }
        let mut first_graph_in_all = HashMap::new();
        if let Some(first_graph) = result.graphs.first() {
            first_graph_in_all.reserve(first_graph.targets.len());
            for item in &first_graph.targets {
                first_graph_in_all
                    .entry(item.name.as_slice())
                    .or_insert(item.in_all);
            }
        }
        let mut output_rule_verbatim = Vec::new();
        let mut target_events: HashMap<TargetId, Vec<(IdeCustomPhase, bool)>> = HashMap::new();
        for (_, command) in model.commands() {
            match command.kind {
                CustomCommandKind::Output => output_rule_verbatim.push(command.verbatim),
                CustomCommandKind::Utility(id) => {
                    target_events
                        .entry(id)
                        .or_default()
                        .push((IdeCustomPhase::Rule, !command.verbatim));
                }
                CustomCommandKind::TargetEvent { target: id, event } => {
                    let phase = match event {
                        TargetEvent::PreBuild => IdeCustomPhase::PreBuild,
                        TargetEvent::PreLink => IdeCustomPhase::PreLink,
                        TargetEvent::PostBuild => IdeCustomPhase::PostBuild,
                    };
                    target_events
                        .entry(id)
                        .or_default()
                        .push((phase, !command.verbatim));
                }
            }
        }
        Self {
            resolved,
            first_config_deps,
            graph_by_config,
            graph_target,
            first_graph_in_all,
            objlib_objects,
            output_rule_verbatim,
            target_events,
            guid_keys: guid_keys(model, utilities),
        }
    }
}

struct Project<'a> {
    result: &'a GenerationResult,
    model: &'a ProjectModel,
    host: &'a dyn Host,
    bin: &'a Path,
    path: PathBuf,
    configs: Vec<String>,
    default_config: String,
    upgrade: String,
    objects: Objects,
    indices: &'a XcodeIndices<'a>,
    config_sources: BTreeMap<String, XcodeConfigFiles<'a>>,
}

struct TargetEntry<'a> {
    id: TargetId,
    raw: &'a Target,
    reference: Reference,
    isa: Isa,
    product: settings::Product,
    product_ref: Option<Reference>,
}

pub(crate) fn cmake(result: &GenerationResult, model: &ProjectModel) -> String {
    command(
        model,
        result.metadata.cmake_command.as_ref(),
        b"CMAKE_COMMAND",
        "wefti",
    )
}

fn command(
    model: &ProjectModel,
    value: Option<&wefti_base::BString>,
    key: &[u8],
    fallback: &str,
) -> String {
    value
        .or_else(|| model.definition(DirId::ROOT, key))
        .filter(|value| !value.is_empty())
        .map_or_else(|| fallback.into(), |value| text(value))
}

fn target_key(name: &str) -> String {
    format!("target/{name}")
}
fn target_cache_key(name: &str) -> String {
    format!("{name}_GUID_CMAKE")
}
fn project_key(name: &str) -> String {
    format!("project/{name}")
}
fn project_cache_key(name: &str) -> String {
    format!("PROJECT_{name}_GUID_CMAKE")
}

fn target_type(model: &ProjectModel, target: &Target) -> Option<Isa> {
    if !model.is_in_build_system(target) {
        return None;
    }
    match target.kind {
        TargetKind::Utility | TargetKind::GlobalTarget | TargetKind::InterfaceLibrary => {
            Some(Isa::PBXAggregateTarget)
        }
        _ => Some(Isa::PBXNativeTarget),
    }
}

pub(crate) fn populate_guid_cache(model: &mut ProjectModel, host: &dyn Host) {
    for project in project_roots(GeneratorKind::Xcode, model) {
        let name = text(&project.name);
        ids::store(
            &mut model.cache,
            project_cache_key(&name),
            Isa::PBXProject,
            &project_key(&name),
        );
    }
    let utilities = utility_targets(GeneratorKind::Xcode, model, host);
    for (name, (isa, key)) in guid_keys(model, &utilities) {
        ids::store(&mut model.cache, target_cache_key(&name), isa, &key);
    }
}

/// The key that hashes to the first stored `<target>_GUID_CMAKE` of each target.
///
/// CMake generates the projects in project-name order, and the first project that
/// creates a target stores its GUID. That project's top binary directory is the root:
///
/// - a native target hashes `PBXNativeTarget:<name>:<curbin/name relative to root>`;
/// - an aggregate target hashes `PBXAggregateTarget:<name>:<absolute curbin>/<name>`.
///
/// The generator creates the utility targets in the top directory of each project.
fn guid_keys(model: &ProjectModel, utilities: &[UtilityTarget]) -> BTreeMap<String, (Isa, String)> {
    let mut projects: Vec<(BString, Vec<DirId>)> = Vec::new();
    for project in project_roots(GeneratorKind::Xcode, model) {
        match projects.iter_mut().find(|(name, _)| *name == project.name) {
            Some((_, dirs)) => dirs.push(project.dir),
            None => projects.push((project.name, vec![project.dir])),
        }
    }
    wefti_base::sort::sort_by_dyn(&mut projects, &mut |a, b| a.0.cmp(&b.0));
    let mut out = BTreeMap::new();
    for (_, dirs) in projects {
        let Some(&root) = dirs.first() else {
            continue;
        };
        let root_bin = text(&model.dir(root).binary_dir);
        for (_, target) in model.targets() {
            let Some(isa) = target_type(model, target) else {
                continue;
            };
            if target.is_imported() || !model.ancestors(target.dir).any(|dir| dirs.contains(&dir)) {
                continue;
            }
            let name = text(&target.name);
            let curbin = text(&model.dir(target.dir).binary_dir);
            let key = guid_key(isa, &name, &curbin, &root_bin);
            out.entry(name).or_insert((isa, key));
        }
        for utility in utilities {
            let name = text(&utility.name);
            let key = guid_key(Isa::PBXAggregateTarget, &name, &root_bin, &root_bin);
            out.entry(name).or_insert((Isa::PBXAggregateTarget, key));
        }
    }
    out
}

fn guid_key(isa: Isa, name: &str, curbin: &str, root_bin: &str) -> String {
    let path = format!("{}/{name}", curbin.trim_end_matches('/'));
    if !matches!(isa, Isa::PBXNativeTarget) {
        return format!("PBXAggregateTarget:{name}:{path}");
    }
    let root = root_bin.trim_end_matches('/');
    // A path outside the root becomes the root itself, as in CMake.
    let relative = path
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(root_bin);
    format!("PBXNativeTarget:{name}:{relative}")
}

pub(crate) fn generate(
    result: &GenerationResult,
    model: &ProjectModel,
    host: &dyn Host,
    (bin, out): (&Path, &Path),
    root: &IdeProject,
    utilities: &[UtilityTarget],
    indices: &XcodeIndices<'_>,
) -> Result<(), GenError> {
    let name = text(&root.name);
    let path = out.join(format!("{}.xcodeproj", file_name(&name)?));
    let configs = if result.configs.is_empty() {
        GeneratorKind::Xcode
            .default_configuration_types()
            .iter()
            .map(|s| (*s).into())
            .collect()
    } else {
        result
            .configs
            .iter()
            .map(|cfg| text(&cfg.0))
            .collect::<Vec<_>>()
    };
    let default_config = configs
        .iter()
        .find(|name| *name == "Debug")
        .or_else(|| configs.first())
        .cloned()
        .unwrap_or_default();
    let upgrade = model.definition(DirId::ROOT, b"XCODE_VERSION").map_or_else(
        || "1200".into(),
        |version| {
            let version = text(version);
            let mut parts = version.split('.');
            let major = parts
                .next()
                .and_then(|part| part.parse::<u32>().ok())
                .unwrap_or(12);
            let minor = parts
                .next()
                .and_then(|part| part.parse::<u32>().ok())
                .unwrap_or(0);
            format!(
                "{:04}",
                major
                    .saturating_mul(100)
                    .saturating_add(minor.saturating_mul(10))
            )
        },
    );
    let mut project = Project {
        result,
        model,
        host,
        bin,
        path,
        configs,
        default_config,
        upgrade,
        objects: Objects::default(),
        indices,
        config_sources: BTreeMap::new(),
    };
    project.write(root, &name, out, utilities)
}

impl Project<'_> {
    fn write(
        &mut self,
        root: &IdeProject,
        name: &str,
        out: &Path,
        utilities: &[UtilityTarget],
    ) -> Result<(), GenError> {
        let key = project_key(name);
        let project_ref = self.objects.reserve(
            Isa::PBXProject,
            &key,
            "Project object",
            ids::cached(&self.model.cache, &project_cache_key(name)),
        )?;
        let mut targets = Vec::new();
        let mut products = Vec::new();
        let first_config = self.configs.first().cloned().unwrap_or_default();
        for id in targets_for_root_indexed(self.model, &self.indices.first_config_deps, root.dir) {
            if let Some(raw) = self.model.target(id)
                && let Some(isa) = target_type(self.model, raw)
            {
                let reference = self.reserve_target(isa, &text(&raw.name))?;
                let facts = self
                    .indices
                    .resolved
                    .get(&(id, first_config.as_bytes()))
                    .copied();
                let product =
                    settings::Product::new(self.model, raw, facts, &first_config, self.bin);
                let product_ref = if matches!(isa, Isa::PBXNativeTarget) {
                    let file = file_ref(
                        &mut self.objects,
                        &format!("product/{}", reference.comment),
                        &product.file(),
                        ("explicitFileType", product.types().1),
                        "BUILT_PRODUCTS_DIR",
                    )?;
                    products.push(file.clone());
                    Some(file)
                } else {
                    None
                };
                targets.push(TargetEntry {
                    id,
                    raw,
                    reference,
                    isa,
                    product,
                    product_ref,
                });
            }
        }
        let target_by_id: HashMap<TargetId, usize> = targets
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id, index))
            .collect();
        let mut utility_refs = Vec::new();
        for utility in utilities {
            utility_refs.push((
                utility.kind,
                self.reserve_target(Isa::PBXAggregateTarget, &text(&utility.name))?,
            ));
        }
        let all = utility_refs
            .iter()
            .find(|(kind, _)| *kind == UtilityKind::AllBuild)
            .map(|(_, r)| r);
        let zero = utility_refs
            .iter()
            .find(|(kind, _)| *kind == UtilityKind::ZeroCheck)
            .map(|(_, r)| r);
        self.validate_custom_command_owners(root.dir, &targets)?;
        let mut tree = Group::default();
        let project_settings = self.project_settings(root.dir, &key, &mut tree)?;
        for target in &targets {
            let resolved = |id: TargetId| {
                self.indices
                    .resolved
                    .get(&(id, first_config.as_bytes()))
                    .copied()
            };
            if let Some(force) = resolved(target.id)
                .and_then(|facts| xcode_force_linker_source(self.model, facts, &resolved))
            {
                write_file(self.host, &to_native(&force.path), "\n")?;
            }
            let group = self.target(target, &targets, &target_by_id, &project_ref, zero)?;
            let folder = target
                .raw
                .props
                .get(b"FOLDER")
                .map_or_else(String::new, |s| text(s));
            tree.add(&folder, group)?;
        }
        let products = group(&mut self.objects, "group/products", "Products", products)?;
        let listfile = to_native(&self.model.dir(root.dir).source_dir).join("CMakeLists.txt");
        let listfile = file_ref(
            &mut self.objects,
            "project/listfile",
            &listfile.to_string_lossy(),
            ("explicitFileType", "sourcecode.text"),
            "<absolute>",
        )?;
        tree.push(group(
            &mut self.objects,
            "group/rules",
            "CMake Rules",
            vec![listfile],
        )?);
        tree.push(products.clone());
        let main = tree.finish(&mut self.objects, "group/main", "")?;
        let cmake = cmake(self.result, self.model);
        let ctest = command(
            self.model,
            self.result.metadata.ctest_command.as_ref(),
            b"CMAKE_CTEST_COMMAND",
            "wefti-ctest",
        );
        let cpack = command(self.model, None, b"CMAKE_CPACK_COMMAND", "wefti-cpack");
        for (kind, reference) in &utility_refs {
            let key = target_key(&reference.comment);
            let mut dependencies = Vec::new();
            if *kind != UtilityKind::ZeroCheck {
                dependencies.extend(zero);
            }
            match kind {
                UtilityKind::AllBuild => dependencies.extend(
                    targets
                        .iter()
                        .filter(|target| self.in_all(target))
                        .map(|target| &target.reference),
                ),
                UtilityKind::Install | UtilityKind::Package => dependencies.extend(all),
                _ => {}
            }
            let deps = self.dependencies(&key, &project_ref, dependencies)?;
            let script = phases::utility(
                *kind,
                self.bin,
                if *kind == UtilityKind::ZeroCheck {
                    self.bin
                } else {
                    out
                },
                &self.configs,
                &cmake,
                (&ctest, &self.result.metadata.ctest_arguments),
                &cpack,
            );
            let phase = script.shell(
                &mut self.objects,
                &format!("{key}/phase/utility"),
                &format!("Generate CMakeFiles/{}", reference.comment),
                &self.configs,
            )?;
            let config_list = self.config_list(
                &key,
                &reference.comment,
                Isa::PBXAggregateTarget,
                self.configs.iter().map(|_| (Attrs::new(), None)).collect(),
            )?;
            self.objects.insert(
                Isa::PBXAggregateTarget,
                reference,
                target_fields(reference, config_list, phase, deps),
            );
            if *kind == UtilityKind::AllBuild
                && self
                    .model
                    .definition(root.dir, b"CMAKE_XCODE_GENERATE_SCHEME")
                    .is_some_and(|value| truth::is_on(value))
            {
                let target = Target::new(
                    reference.comment.as_str().into(),
                    TargetKind::Utility,
                    wefti_model::TargetOrigin::Normal,
                    root.dir,
                    Default::default(),
                    Default::default(),
                );
                scheme::write(
                    self.host,
                    &self.path,
                    &target,
                    reference,
                    &reference.comment,
                    &self.default_config,
                    &self.upgrade,
                )?;
            }
        }
        let mut project_targets = targets
            .into_iter()
            .map(|target| target.reference)
            .chain(utility_refs.into_iter().map(|(_, reference)| reference))
            .collect::<Vec<_>>();
        project_targets.sort_by_cached_key(|r| (r.comment.to_ascii_lowercase(), r.comment.clone()));
        let config_list = self.config_list(&key, name, Isa::PBXProject, project_settings)?;
        let development_region = self
            .model
            .definition(root.dir, b"CMAKE_XCODE_ATTRIBUTE_developmentRegion")
            .map_or_else(|| "English".into(), |value| text(value).trim().to_owned());
        let known_regions = self
            .model
            .definition(root.dir, b"CMAKE_XCODE_ATTRIBUTE_knownRegions")
            .map_or_else(
                || vec!["en".into(), "Base".into()],
                |value| {
                    text(value)
                        .split(',')
                        .map(str::trim)
                        .filter(|region| !region.is_empty())
                        .map(str::to_owned)
                        .collect()
                },
            );
        self.objects.insert(
            Isa::PBXProject,
            &project_ref,
            attrs([
                (
                    "attributes",
                    Value::Dict(attrs([
                        ("BuildIndependentTargetsInParallel", "YES".into()),
                        ("LastUpgradeCheck", self.upgrade.clone().into()),
                    ])),
                ),
                ("buildConfigurationList", config_list.into()),
                ("compatibilityVersion", "Xcode 3.2".into()),
                ("developmentRegion", development_region.into()),
                ("hasScannedForEncodings", "0".into()),
                ("knownRegions", Value::ListRow(known_regions)),
                ("mainGroup", main.into()),
                ("productRefGroup", products.into()),
                (
                    "projectDirPath",
                    text(&self.model.dir(root.dir).source_dir).into(),
                ),
                ("projectRoot", "".into()),
                ("targets", list(project_targets)),
            ]),
        );
        write_file(
            self.host,
            &self.path.join("project.pbxproj"),
            &plist::encode(&self.objects, &project_ref),
        )?;
        workspace::write(self.host, &self.path)
    }

    fn reserve_target(&mut self, isa: Isa, name: &str) -> Result<Reference, GenError> {
        file_name(name)?;
        let cached = ids::cached(&self.model.cache, &target_cache_key(name)).map(str::to_owned);
        let id = cached.or_else(|| {
            self.indices
                .guid_keys
                .get(name)
                .map(|(isa, key)| ids::generate(*isa, key))
        });
        self.objects
            .reserve(isa, &target_key(name), name, id.as_deref())
    }

    fn in_all(&self, target: &TargetEntry<'_>) -> bool {
        if let Some(&in_all) = self
            .indices
            .first_graph_in_all
            .get(target.raw.name.as_slice())
        {
            return in_all;
        }
        if settings::on(target.raw, b"EXCLUDE_FROM_ALL") {
            return false;
        }
        !self.model.dir_excluded_from_all(target.raw.dir)
    }

    fn config_list(
        &mut self,
        key: &str,
        name: &str,
        isa: Isa,
        settings: Vec<(Attrs, Option<Reference>)>,
    ) -> Result<Reference, GenError> {
        let configs = self
            .configs
            .iter()
            .zip(settings)
            .map(|(config, (settings, base_config))| {
                let mut fields = attrs([
                    ("buildSettings", Value::Dict(settings)),
                    ("name", config.as_str().into()),
                ]);
                if let Some(reference) = base_config {
                    fields.insert("baseConfigurationReference".into(), reference.into());
                }
                self.objects.add(
                    Isa::XCBuildConfiguration,
                    &format!("{key}/config/{config}"),
                    config,
                    fields,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.objects.add(
            Isa::XCConfigurationList,
            &format!("{key}/configs"),
            &format!("Build configuration list for {} \"{name}\"", isa.name()),
            attrs([
                ("buildConfigurations", list(configs)),
                ("defaultConfigurationIsVisible", "0".into()),
                (
                    "defaultConfigurationName",
                    self.default_config.clone().into(),
                ),
            ]),
        )
    }

    fn dependencies<'a>(
        &mut self,
        key: &str,
        project: &Reference,
        refs: impl IntoIterator<Item = &'a Reference>,
    ) -> Result<Vec<Reference>, GenError> {
        let mut seen = BTreeSet::new();
        let mut dependencies = Vec::new();
        for target in refs {
            if !seen.insert(&target.id) {
                continue;
            }
            let dep_key = format!("{key}/dep/{}", target.comment);
            let proxy = self.objects.add(
                Isa::PBXContainerItemProxy,
                &format!("{dep_key}/proxy"),
                "PBXContainerItemProxy",
                attrs([
                    ("containerPortal", project.clone().into()),
                    ("proxyType", "1".into()),
                    ("remoteGlobalIDString", target.id.clone().into()),
                    ("remoteInfo", target.comment.clone().into()),
                ]),
            )?;
            dependencies.push(self.objects.add(
                Isa::PBXTargetDependency,
                &dep_key,
                "PBXTargetDependency",
                attrs([
                    ("target", target.clone().into()),
                    ("targetProxy", proxy.into()),
                ]),
            )?);
        }
        Ok(dependencies)
    }
}

fn target_fields(
    reference: &Reference,
    configs: Reference,
    phases: impl IntoIterator<Item = Reference>,
    deps: Vec<Reference>,
) -> Attrs {
    attrs([
        ("buildConfigurationList", configs.into()),
        ("buildPhases", list(phases)),
        ("dependencies", list(deps)),
        ("name", reference.comment.clone().into()),
        ("productName", reference.comment.clone().into()),
    ])
}

fn group(
    objects: &mut Objects,
    key: &str,
    name: &str,
    children: Vec<Reference>,
) -> Result<Reference, GenError> {
    let mut attributes = attrs([
        ("children", list(children)),
        ("sourceTree", "<group>".into()),
    ]);
    if !name.is_empty() {
        attributes.insert("name".into(), name.into());
    }
    objects.add(Isa::PBXGroup, key, name, attributes)
}

fn file_ref(
    objects: &mut Objects,
    key: &str,
    path: &str,
    file_type: (&str, &str),
    tree: &str,
) -> Result<Reference, GenError> {
    let name = Path::new(path)
        .file_name()
        .map_or(path.into(), |v| v.to_string_lossy());
    objects.add(
        Isa::PBXFileReference,
        key,
        &name,
        attrs([
            (file_type.0, file_type.1.into()),
            ("name", name.to_string().into()),
            ("path", path.into()),
            ("sourceTree", tree.into()),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use wefti_diag::PolicyMap;
    use wefti_model::TargetOrigin;

    use super::*;

    fn add(model: &mut ProjectModel, name: &str, kind: TargetKind, dir: DirId) {
        let target = Target::new(
            name.into(),
            kind,
            TargetOrigin::Normal,
            dir,
            Default::default(),
            PolicyMap::default(),
        );
        assert!(model.add_target(target).is_ok());
    }

    #[test]
    fn guid_keys_hash_to_the_cmake_target_guids() {
        // Values from the cache of CMake 4.5.1 for a one-target project.
        let bin = "/private/tmp/wefti-p0e-xcode/w1/run/build";
        let native = guid_key(Isa::PBXNativeTarget, "hello", bin, bin);
        assert_eq!(native, "PBXNativeTarget:hello:hello");
        assert_eq!(
            ids::generate(Isa::PBXNativeTarget, &native),
            "2FC9FD4B0C3250BF82320C63"
        );
        let aggregate = guid_key(Isa::PBXAggregateTarget, "ALL_BUILD", bin, bin);
        assert_eq!(
            aggregate,
            format!("PBXAggregateTarget:ALL_BUILD:{bin}/ALL_BUILD")
        );
        assert_eq!(
            ids::generate(Isa::PBXAggregateTarget, &aggregate),
            "A08FB55BD7A4034A7A3D6144"
        );
    }

    #[test]
    fn guid_keys_use_the_first_project_by_name() {
        let mut model = ProjectModel::default();
        model.set_root_dirs("/src".into(), "/out".into());
        model
            .dir_mut(DirId::ROOT)
            .vars
            .insert("PROJECT_NAME".into(), "Top".into());
        let sub = model
            .add_directory(
                DirId::ROOT,
                "/src/sub".into(),
                "/out/sub".into(),
                Default::default(),
            )
            .expect("subdirectory");
        for (key, value) in [("PROJECT_NAME", "Sub"), ("PROJECT_SOURCE_DIR", "/src/sub")] {
            model.dir_mut(sub).vars.insert(key.into(), value.into());
        }
        let lib = model
            .add_directory(
                sub,
                "/src/sub/lib".into(),
                "/out/sub/lib".into(),
                Default::default(),
            )
            .expect("nested directory");
        add(&mut model, "app", TargetKind::Executable, DirId::ROOT);
        add(&mut model, "core", TargetKind::StaticLibrary, lib);
        add(&mut model, "docs", TargetKind::Utility, lib);
        let utilities = [UtilityTarget {
            name: "ALL_BUILD".into(),
            kind: UtilityKind::AllBuild,
        }];
        let keys = guid_keys(&model, &utilities);
        let key = |name: &str| keys.get(name).map(|(_, key)| key.as_str());
        assert_eq!(key("app"), Some("PBXNativeTarget:app:app"));
        // "Sub" sorts before "Top": its top directory is the root of `core`.
        assert_eq!(key("core"), Some("PBXNativeTarget:core:lib/core"));
        assert_eq!(
            key("docs"),
            Some("PBXAggregateTarget:docs:/out/sub/lib/docs")
        );
        assert_eq!(
            key("ALL_BUILD"),
            Some("PBXAggregateTarget:ALL_BUILD:/out/sub/ALL_BUILD")
        );
    }

    #[test]
    fn a_native_target_outside_the_root_hashes_the_root() {
        assert_eq!(
            guid_key(Isa::PBXNativeTarget, "dep", "/out/other", "/out/sub"),
            "PBXNativeTarget:dep:/out/sub"
        );
    }
}

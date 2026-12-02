//! Load the file graph and merge preset inheritance.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{FileKind, Follow, Host, ReadRange, path};
use wefti_json::{ReadOptions, Value};

use crate::condition::Condition;
use crate::expand;
use crate::location::{self, Span};
use crate::schema::{self, Field, Fields, Origin, Reader};
use crate::settings::{
    BuildSettings, ConfigureSettings, PackageSettings, TestSettings, WorkflowSettings,
};
use crate::{
    CmakeVersion, EnvSnapshot, PresetFile, PresetKind, PresetSettings, PresetSummary, Presets,
    PresetsError,
};

const PROJECT: &str = "CMakePresets.json";
const USER: &str = "CMakeUserPresets.json";
const MAX_FILES: usize = 256;
const MAX_PRESETS: usize = 4096;
/// Estimated bytes for all fields that inheritance materializes.
const MAX_MERGED_BYTES: usize = 512 * 1024 * 1024;
const ENTRY_COST: usize = 160;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct GraphLimits {
    pub(crate) merge_bytes: usize,
    pub(crate) total_bytes: u64,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            merge_bytes: MAX_MERGED_BYTES,
            total_bytes: MAX_TOTAL_BYTES,
        }
    }
}

struct MergeBudget {
    left: usize,
}

impl MergeBudget {
    fn charge_bytes(&mut self, bytes: usize) -> Result<(), PresetsError> {
        self.left = self
            .left
            .checked_sub(bytes)
            .ok_or_else(|| PresetsError::new("Preset inheritance is too large to resolve"))?;
        Ok(())
    }

    fn charge(&mut self, key: &[u8]) -> Result<(), PresetsError> {
        self.charge_bytes(ENTRY_COST.saturating_add(key.len().saturating_mul(2)))
    }

    fn charge_value(&mut self, value: &Value) -> Result<(), PresetsError> {
        let mut stack = vec![value];
        while let Some(current) = stack.pop() {
            match current {
                Value::Null | Value::Bool(_) | Value::Int(_) | Value::UInt(_) | Value::Real(_) => {
                    self.charge_bytes(16)?;
                }
                Value::String(bytes) => {
                    self.charge_bytes(24usize.saturating_add(bytes.len()))?;
                }
                Value::Array(items) => {
                    self.charge_bytes(24usize.saturating_add(items.len().saturating_mul(24)))?;
                    for item in items {
                        stack.push(item);
                    }
                }
                Value::Object(map) => {
                    self.charge_bytes(
                        24usize.saturating_add(map.len().saturating_mul(ENTRY_COST)),
                    )?;
                    for (key, member) in map {
                        self.charge_bytes(key.len())?;
                        stack.push(member);
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub(crate) summary: PresetSummary,
    pub(crate) hidden: bool,
    pub(crate) source: Arc<Origin>,
    pub(crate) fields: Fields,
    pub(crate) condition: Option<Arc<(Condition, Arc<Value>)>>,
    pub(crate) vendor: Option<BTreeMap<BString, Value>>,
    offset: Option<usize>,
    pub(crate) inherits: Vec<BString>,
}

impl Record {
    fn parse(kind: PresetKind, field: &Field) -> Result<Self, PresetsError> {
        let mut reader = Reader::object(field, "Preset")?;
        let name_field = reader.required("name")?;
        let name =
            schema::literal(&name_field).map_err(|_| name_field.invalid("Invalid Preset Name"))?;
        if name.is_empty() {
            return Err(name_field.invalid("Invalid Preset Name"));
        }
        let display_name = reader.optional("displayName", 1, 13, &mut schema::literal)?;
        let description = reader.optional("description", 1, 13, &mut schema::literal)?;
        let vendor = reader
            .take("vendor", 1, 13)?
            .as_ref()
            .map(|field| {
                schema::object(field)
                    .cloned()
                    .map_err(|_| field.invalid("Invalid preset"))
            })
            .transpose()?;
        let mut condition = None;
        let (hidden, inherits) = if kind == PresetKind::Workflow {
            (false, Vec::new())
        } else {
            if let Some(field) = reader.take("condition", 3, 13)? {
                condition = Some(Arc::new((Condition::parse(&field, &name, 0)?, field.value)));
            }
            let hidden = reader
                .optional("hidden", 1, 13, &mut schema::literal)?
                .unwrap_or(false);
            let inherits = reader
                .take("inherits", 1, 13)?
                .as_ref()
                .map(|field| {
                    schema::string_or_array(field, &mut schema::literal)
                        .map_err(|_| field.invalid("Invalid preset"))
                })
                .transpose()?
                .unwrap_or_default();
            (hidden, inherits)
        };
        let mut fields = reader.into_fields();
        if kind == PresetKind::Configure {
            for key in [b"architecture".as_slice(), b"toolset"] {
                if let Some(field) = fields.get_mut(key)
                    && matches!(field.value.as_ref(), Value::String(_))
                {
                    let members = Fields::from([("value".into(), field.clone())]);
                    field.value = Arc::new(Value::Object(BTreeMap::new()));
                    field.members = Some(Arc::new(members));
                }
            }
        }
        let record = Self {
            summary: PresetSummary {
                kind,
                name,
                display_name,
                description,
            },
            hidden,
            source: Arc::clone(&field.source),
            fields,
            condition,
            vendor,
            offset: field.offset(),
            inherits,
        };
        record.read(&mut schema::literal)?;
        if let Some(environment) = record.fields.get(b"environment".as_slice()) {
            for (key, field) in
                schema::fields(environment).map_err(|_| environment.invalid("Invalid preset"))?
            {
                if key.is_empty() {
                    return Err(record.invalid("Empty environment variable names are not allowed"));
                }
                if !matches!(field.value.as_ref(), Value::Null) {
                    schema::text(&field).map_err(|_| field.invalid("Invalid preset"))?;
                }
            }
        }
        Ok(record)
    }

    pub(crate) fn read(
        &self,
        expand: &mut schema::Expand<'_>,
    ) -> Result<PresetSettings, PresetsError> {
        let mut reader = Reader::new(self.fields.clone(), &self.source, "Preset", self.offset)
            .with_preset(&self.summary.name);
        if self.summary.kind != PresetKind::Workflow {
            reader.take("environment", 1, 13)?;
        }
        if matches!(
            self.summary.kind,
            PresetKind::Build | PresetKind::Test | PresetKind::Package
        ) {
            reader.optional::<BString>("configurePreset", 1, 13, expand)?;
            reader.optional::<bool>("inheritConfigureEnvironment", 1, 13, expand)?;
        }
        let settings = match self.summary.kind {
            PresetKind::Configure => {
                PresetSettings::Configure(Box::new(ConfigureSettings::read(&mut reader, expand)?))
            }
            PresetKind::Build => PresetSettings::Build(BuildSettings::read(&mut reader, expand)?),
            PresetKind::Test => {
                PresetSettings::Test(Box::new(TestSettings::read(&mut reader, expand)?))
            }
            PresetKind::Package => {
                PresetSettings::Package(PackageSettings::read(&mut reader, expand)?)
            }
            PresetKind::Workflow => {
                PresetSettings::Workflow(WorkflowSettings::read(&mut reader, expand)?)
            }
        };
        reader.finish()?;
        Ok(settings)
    }

    pub(crate) fn invalid(&self, message: &str) -> PresetsError {
        let kind = self.summary.kind.label();
        let name = &self.summary.name;
        let base = format!("Invalid {kind} preset: \"{name}\"");
        PresetsError::new(if message.is_empty() {
            base
        } else {
            format!("{base}: {message}")
        })
    }
}

struct FileGraph<'a> {
    host: &'a dyn Host,
    values: Option<BTreeMap<PathBuf, &'a Value>>,
    env: EnvSnapshot,
    file_paths: BTreeMap<PathBuf, PathBuf>,
    reachable: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    presets: Presets,
    count: usize,
    bytes_left: Cell<u64>,
    merge_budget: usize,
}

struct Document {
    value: Value,
    text: Option<Arc<[u8]>>,
}

pub(crate) fn load(
    source_dir: &Path,
    host: &dyn Host,
    values: Option<&BTreeMap<PathBuf, Value>>,
    entry: Option<&Path>,
) -> Result<Presets, PresetsError> {
    load_with_limits(source_dir, host, values, entry, GraphLimits::default())
}

pub(crate) fn load_with_limits(
    source_dir: &Path,
    host: &dyn Host,
    values: Option<&BTreeMap<PathBuf, Value>>,
    entry: Option<&Path>,
    limits: GraphLimits,
) -> Result<Presets, PresetsError> {
    let source_dir = if source_dir.is_absolute() {
        source_dir.to_path_buf()
    } else {
        host.initial_cwd().join(source_dir)
    };
    let source_dir = normalize(&source_dir);
    load_graph(&source_dir, host, values, entry, limits).map_err(|error| {
        if values.is_some() {
            error
        } else {
            PresetsError::new(format!(
                "Could not read presets from {}:\n{error}",
                path::from_native_cmake(&source_dir)
            ))
        }
    })
}

fn load_graph(
    source_dir: &Path,
    host: &dyn Host,
    values: Option<&BTreeMap<PathBuf, Value>>,
    entry: Option<&Path>,
    limits: GraphLimits,
) -> Result<Presets, PresetsError> {
    let mut graph = FileGraph::new(host, source_dir, values, limits);
    let project = graph.presets.source_dir.join(PROJECT);
    let user = graph.presets.source_dir.join(USER);
    let roots = if let Some(entry) = entry {
        let entry = if entry.has_root() {
            normalize(entry)
        } else {
            normalize(&host.initial_cwd().join(entry))
        };
        vec![graph.visit(&entry, None, None, 0)?]
    } else {
        let user_value = graph.read(&user)?;
        if let Some(user_value) = user_value {
            graph.visit(&user, Some(user_value), Some(project.clone()), 0)?;
            vec![project, user]
        } else {
            vec![graph.visit(&project, None, None, 0)?]
        }
    };
    graph.presets.version = roots
        .iter()
        .filter_map(|path| graph.file_paths.get(&graph.identity(path)))
        .filter_map(|path| graph.presets.files.get(path).map(|file| file.version))
        .max()
        .unwrap_or_default();
    graph.merge()?;
    graph.presets.validate_references(&graph.reachable)?;
    graph.presets.reachable = graph.reachable;
    if values.is_none() {
        graph.presets.validate_expansions(&graph.env)?;
    }
    Ok(graph.presets)
}

pub(crate) fn watched_files(
    source: &Path,
    host: &dyn Host,
    admit: impl Fn(&Path) -> bool,
) -> BTreeSet<PathBuf> {
    let Ok(canonical) = host.canonicalize_fresh(source) else {
        return BTreeSet::new();
    };
    let mut graph = FileGraph::new(host, source, None, GraphLimits::default());
    let mut files = BTreeSet::new();
    for root in [PROJECT, USER] {
        graph.watch(&source.join(root), &canonical, &admit, &mut files, 0);
    }
    files
}

impl<'a> FileGraph<'a> {
    fn new(
        host: &'a dyn Host,
        source_dir: &Path,
        values: Option<&'a BTreeMap<PathBuf, Value>>,
        limits: GraphLimits,
    ) -> Self {
        Self {
            host,
            values: values.map(|values| {
                values
                    .iter()
                    .map(|(path, value)| (normalize(&source_dir.join(path)), value))
                    .collect()
            }),
            env: EnvSnapshot::from_host(host),
            file_paths: BTreeMap::new(),
            reachable: BTreeMap::new(),
            presets: Presets {
                source_dir: source_dir.to_path_buf(),
                host_system: host.system().sysname,
                ..Presets::default()
            },
            count: 0,
            bytes_left: Cell::new(limits.total_bytes),
            merge_budget: limits.merge_bytes,
        }
    }

    fn include_path(&self, file: &Path, include: &Field) -> Result<PathBuf, PresetsError> {
        let text = expand::include_path(&self.presets, include, &self.env)
            .map_err(|_| include.invalid("Invalid \"include\" field"))?;
        let dir = file.parent().unwrap_or(&self.presets.source_dir);
        let native = path::to_native(text.as_slice());
        Ok(if native.has_root() {
            normalize(&native)
        } else {
            normalize(&dir.join(native))
        })
    }

    fn watch(
        &mut self,
        file: &Path,
        source: &Path,
        admit: &impl Fn(&Path) -> bool,
        files: &mut BTreeSet<PathBuf>,
        depth: usize,
    ) {
        if depth >= schema::MAX_DEPTH
            || self.file_paths.len() >= MAX_FILES
            || !file.starts_with(&self.presets.source_dir)
            || !admit(file)
        {
            return;
        }
        let canonical = self.host.canonicalize_fresh(file);
        let identity = canonical.as_deref().unwrap_or(file);
        if self.file_paths.contains_key(identity) {
            return;
        }
        self.file_paths
            .insert(identity.to_path_buf(), file.to_path_buf());
        let Ok(canonical) = canonical else {
            return;
        };
        if !canonical.starts_with(source)
            || !admit(&canonical)
            || !self
                .host
                .metadata_fresh(&canonical, Follow::No)
                .is_ok_and(|meta| meta.kind == FileKind::File)
        {
            return;
        }
        files.insert(file.to_path_buf());
        let Ok(Some(document)) = self.read(file) else {
            return;
        };
        let Ok(root) = read_root(file, document) else {
            return;
        };
        let Ok(mut reader) = Reader::object(&root, "root object") else {
            return;
        };
        let Ok(Some(includes)) = reader.take("include", 4, 13) else {
            return;
        };
        let Ok(includes) = schema::array(&includes) else {
            return;
        };
        for include in includes {
            if self.file_paths.len() >= MAX_FILES {
                break;
            }
            if let Ok(included) = self.include_path(file, &include) {
                self.watch(&self.host_path(&included), source, admit, files, depth + 1);
            }
        }
    }

    fn read(&self, path: &Path) -> Result<Option<Document>, PresetsError> {
        if let Some(values) = &self.values {
            return values
                .get(path)
                .map(|value| {
                    schema::check_tree(value)?;
                    Ok(Document {
                        value: (*value).clone(),
                        text: None,
                    })
                })
                .transpose();
        }
        let host_path = self.host_path(path);
        let metadata = match self.host.metadata(&host_path, Follow::Yes) {
            Ok(metadata) => metadata,
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(PresetsError::new(format!(
                    "Could not read {}: {error}",
                    path::from_native_cmake(path)
                )));
            }
        };
        if metadata.kind != FileKind::File {
            return Err(PresetsError::new(format!(
                "Could not read {}: Expected a regular file",
                path::from_native_cmake(path)
            )));
        }
        let left = self.bytes_left.get();
        let capped_by_total = left < schema::MAX_FILE_SIZE;
        let limit = schema::MAX_FILE_SIZE.min(left);
        let bytes = self
            .host
            .read(&host_path, ReadRange::All { limit })
            .map_err(|error| {
                if capped_by_total && error.kind == ErrorKind::FileTooLarge {
                    PresetsError::new("Presets files exceed the 64 MiB total size limit")
                } else {
                    PresetsError::new(format!(
                        "Could not read {}: {error}",
                        path::from_native_cmake(path)
                    ))
                }
            })?;
        let read_len = bytes.len() as u64;
        if read_len > left {
            return Err(PresetsError::new(
                "Presets files exceed the 64 MiB total size limit",
            ));
        }
        self.bytes_left.set(left - read_len);
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if bytes.is_empty() {
            return Err(PresetsError::new("A JSON document cannot be empty"));
        }
        let options = ReadOptions {
            allow_comments: false,
            dup_keys_last_wins: false,
        };
        let value = wefti_json::parse(bytes, &options)
            .map_err(|error| location::syntax_error(path, bytes, &error))?;
        if !matches!(value, Value::Object(_) | Value::Array(_)) {
            return Err(location::diagnostic(
                path,
                bytes,
                0,
                location::EXPECT_CONTAINER,
            ));
        }
        schema::check_tree(&value)?;
        Ok(Some(Document {
            value,
            text: Some(Arc::from(bytes)),
        }))
    }

    fn identity(&self, path: &Path) -> PathBuf {
        if self.values.is_some() {
            path.to_path_buf()
        } else {
            self.host
                .canonicalize(&self.host_path(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    }

    /// Return the spelling of `path` for host calls. Messages keep `path` itself.
    fn host_path(&self, path: &Path) -> PathBuf {
        on_cwd_drive(
            &path::from_native(path),
            &path::from_native(&self.host.initial_cwd()),
        )
        .map_or_else(
            || path.to_path_buf(),
            |qualified| path::to_native(&qualified),
        )
    }

    fn visit(
        &mut self,
        path: &Path,
        value: Option<Document>,
        implicit: Option<PathBuf>,
        depth: usize,
    ) -> Result<PathBuf, PresetsError> {
        schema::depth(depth, "Preset include graph")?;
        let identity = self.identity(path);
        if let Some(known_path) = self.file_paths.get(&identity) {
            if self.reachable.contains_key(known_path) {
                return Ok(known_path.clone());
            }
            return Err(PresetsError::new(format!(
                "Cyclic include among presets files: {}",
                path::from_native_cmake(path)
            )));
        }
        if self.file_paths.len() >= MAX_FILES {
            return Err(PresetsError::new("Too many presets files"));
        }
        self.file_paths.insert(identity, path.to_path_buf());
        let value = match value {
            Some(value) => value,
            None => self.read(path)?.ok_or_else(|| file_not_found(path))?,
        };
        let root = read_root(path, value)?;
        let source = &root.source;
        let mut reader = Reader::object(&root, "root object")?;
        let minimum = reader
            .take("cmakeMinimumRequired", 1, 13)?
            .as_ref()
            .map(minimum_version)
            .transpose()?;
        let schema_uri = reader.optional("$schema", 8, 13, &mut schema::literal)?;
        let vendor = reader
            .take("vendor", 1, 13)?
            .as_ref()
            .map(|field| {
                schema::object(field)
                    .cloned()
                    .map_err(|_| field.invalid("Invalid root object"))
            })
            .transpose()?
            .unwrap_or_default();
        let includes = reader.take("include", 4, 13)?;
        for (kind, key) in PresetKind::ARRAYS {
            let version = match kind {
                PresetKind::Configure => 1,
                PresetKind::Build | PresetKind::Test => 2,
                PresetKind::Package | PresetKind::Workflow => 6,
            };
            if let Some(field) = reader.take(key, version, 13)? {
                for item in schema::array(&field)
                    .map_err(|_| field.invalid(format_args!("Invalid \"{key}\" field")))?
                {
                    self.insert(kind, &item)?;
                }
            }
        }
        reader.finish()?;

        let mut reachable = BTreeSet::from([path.to_path_buf()]);
        if let Some(includes) = &includes {
            for include in schema::array(includes)
                .map_err(|_| includes.invalid("Invalid \"include\" field"))?
            {
                let included = self.include_path(path, &include)?;
                let included = self.visit(&included, None, None, depth + 1)?;
                reachable.extend(self.reachable.get(&included).into_iter().flatten().cloned());
            }
        }
        if let Some(project) = implicit
            && let Some(value) = self.read(&project)?
        {
            let project = self.visit(&project, Some(value), None, depth + 1)?;
            reachable.extend(self.reachable.get(&project).into_iter().flatten().cloned());
        }
        self.presets.files.insert(
            path.to_path_buf(),
            PresetFile {
                version: source.version,
                cmake_minimum_required: minimum,
                schema_uri,
                vendor,
            },
        );
        self.reachable.insert(path.to_path_buf(), reachable);
        Ok(path.to_path_buf())
    }

    fn insert(&mut self, kind: PresetKind, field: &Field) -> Result<(), PresetsError> {
        self.count += 1;
        if self.count > MAX_PRESETS {
            return Err(PresetsError::new("Too many presets"));
        }
        let record = Record::parse(kind, field)?;
        let name = &record.summary.name;
        let records = self.presets.records.entry(kind).or_default();
        if records.contains_key(name) {
            return Err(PresetsError::new(format!("Duplicate preset: \"{name}\"")));
        }
        records.insert(name.clone(), record);
        Ok(())
    }

    fn merge(&mut self) -> Result<(), PresetsError> {
        let mut budget = MergeBudget {
            left: self.merge_budget,
        };
        for (kind, records) in &mut self.presets.records {
            let mut merger = Inheritance {
                kind: *kind,
                records,
                reachable: &self.reachable,
                merged: BTreeMap::new(),
                visiting: BTreeSet::new(),
                budget: &mut budget,
            };
            // CMake resolves inheritance in name order and lists presets in file order.
            let names: BTreeSet<_> = records.keys().cloned().collect();
            for name in names {
                merger.merge(&name, 0)?;
            }
            let merged = merger.merged;
            for (name, record) in records {
                if let Some(value) = merged.get(name) {
                    *record = value.clone();
                }
            }
        }
        Ok(())
    }
}

struct Inheritance<'a> {
    kind: PresetKind,
    records: &'a indexmap::IndexMap<BString, Record>,
    reachable: &'a BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    merged: BTreeMap<BString, Record>,
    visiting: BTreeSet<BString>,
    budget: &'a mut MergeBudget,
}

impl Inheritance<'_> {
    fn merge(&mut self, name: &BString, depth: usize) -> Result<(), PresetsError> {
        schema::depth(depth, "Preset inheritance graph")?;
        if self.merged.contains_key(name) {
            return Ok(());
        }
        if !self.visiting.insert(name.clone()) {
            let kind = self.kind.label();
            return Err(PresetsError::new(format!(
                "Cyclic preset inheritance for {kind} preset \"{name}\""
            )));
        }
        let mut record = self
            .records
            .get(name)
            .cloned()
            .ok_or_else(|| PresetsError::new("Invalid Preset"))?;
        for parent in &record.inherits {
            self.budget.charge(parent)?;
            let inherited = self.records.get(parent).ok_or_else(|| {
                record.invalid(&format!("Could not find inherited preset \"{parent}\""))
            })?;
            if !reachable(self.reachable, &record.source, &inherited.source) {
                let kind = self.kind.title();
                return Err(PresetsError::new(format!(
                    "{kind} preset \"{name}\" inherits preset \"{parent}\", but \"{parent}\" is not reachable from the preset's file"
                )));
            }
            self.merge(parent, depth + 1)?;
            if let Some(inherited) = self.merged.get(parent) {
                merge_fields(&mut record.fields, &inherited.fields, "", self.budget)?;
                if record.condition.is_none()
                    && let Some(condition) = &inherited.condition
                    && !matches!(condition.0, Condition::Null)
                {
                    record.condition = Some(Arc::clone(condition));
                }
            }
        }
        self.visiting.remove(name);
        self.merged.insert(name.clone(), record);
        Ok(())
    }
}

fn alias_key(prefix: &str, key: &[u8]) -> Option<&'static [u8]> {
    match (prefix, key) {
        ("warnings" | "errors", b"dev") => Some(b"author"),
        ("warnings" | "errors", b"author") => Some(b"dev"),
        _ => None,
    }
}

fn is_nested_key(prefix: &str, key: &[u8]) -> bool {
    matches!(
        (prefix, key),
        (
            "",
            b"environment"
                | b"cacheVariables"
                | b"variables"
                | b"architecture"
                | b"toolset"
                | b"warnings"
                | b"errors"
                | b"debug"
                | b"trace"
                | b"output"
                | b"filter"
                | b"execution"
        ) | ("filter", b"include" | b"exclude")
    )
}

fn is_empty_value(value: &Value) -> bool {
    match value {
        Value::String(value) => value.is_empty(),
        Value::Array(value) => value.is_empty(),
        _ => false,
    }
}

fn materialize_own(own: &Field, budget: &mut MergeBudget) -> Result<Fields, PresetsError> {
    if let Some(members) = &own.members {
        for key in members.keys() {
            budget.charge(key)?;
        }
        return Ok(members.as_ref().clone());
    }
    for (key, value) in schema::object(own)? {
        budget.charge(key)?;
        budget.charge_value(value)?;
    }
    schema::fields(own)
}

fn merge_fields(
    child: &mut Fields,
    parent: &Fields,
    prefix: &str,
    budget: &mut MergeBudget,
) -> Result<(), PresetsError> {
    for (key, value) in parent {
        budget.charge(key)?;
        if key.as_slice() == b"$comment"
            && !matches!(prefix, "cacheVariables" | "environment" | "variables")
        {
            continue;
        }
        if alias_key(prefix, key.as_slice()).is_some_and(|alias| child.contains_key(alias)) {
            continue;
        }
        let Some(own) = child.get_mut(key) else {
            child.insert(key.clone(), value.clone());
            continue;
        };
        let is_map = matches!(prefix, "environment" | "cacheVariables" | "variables");
        if !is_map
            && is_empty_value(own.value.as_ref())
            && !matches!((prefix, key.as_slice()), ("execution", b"jobs"))
        {
            *own = value.clone();
        } else if is_nested_key(prefix, key.as_slice()) {
            let mut fields = materialize_own(own, budget)?;
            let key_name = key.to_string();
            if let Some(parent_members) = &value.members {
                merge_fields(&mut fields, parent_members.as_ref(), &key_name, budget)?;
            } else {
                let parent_map = schema::object(value)?;
                merge_object_fields(
                    &mut fields,
                    parent_map,
                    &value.source,
                    value.span(),
                    &key_name,
                    budget,
                )?;
            }
            own.members = Some(Arc::new(fields));
        }
    }
    Ok(())
}

fn merge_object_fields(
    child: &mut Fields,
    parent: &BTreeMap<BString, Value>,
    source: &Arc<Origin>,
    parent_span: Option<&Arc<Span>>,
    prefix: &str,
    budget: &mut MergeBudget,
) -> Result<(), PresetsError> {
    for (key, value) in parent {
        budget.charge(key)?;
        if key.as_slice() == b"$comment"
            && !matches!(prefix, "cacheVariables" | "environment" | "variables")
        {
            continue;
        }
        if alias_key(prefix, key.as_slice()).is_some_and(|alias| child.contains_key(alias)) {
            continue;
        }
        let Some(own) = child.get_mut(key) else {
            budget.charge_value(value)?;
            child.insert(
                key.clone(),
                Field::member(source, parent_span, key, value.clone()),
            );
            continue;
        };
        let is_map = matches!(prefix, "environment" | "cacheVariables" | "variables");
        if !is_map
            && is_empty_value(own.value.as_ref())
            && !matches!((prefix, key.as_slice()), ("execution", b"jobs"))
        {
            budget.charge_value(value)?;
            *own = Field::member(source, parent_span, key, value.clone());
        } else if is_nested_key(prefix, key.as_slice()) {
            let mut fields = materialize_own(own, budget)?;
            let sub_span = parent_span.and_then(|span| span.member(key.as_slice()));
            let Value::Object(sub_map) = value else {
                return Err(if source.text.is_some() && matches!(value, Value::Null) {
                    PresetsError::new("Expected an object")
                } else {
                    source.invalid(
                        sub_span.as_ref().map(|span| span.start),
                        "Expected an object",
                    )
                });
            };
            let key_name = key.to_string();
            merge_object_fields(
                &mut fields,
                sub_map,
                source,
                sub_span.as_ref(),
                &key_name,
                budget,
            )?;
            own.members = Some(Arc::new(fields));
        }
    }
    Ok(())
}

pub(crate) fn reachable(
    graph: &BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    from: &Origin,
    to: &Origin,
) -> bool {
    graph
        .get(&from.path)
        .is_some_and(|files| files.contains(&to.path))
}

fn read_root(path: &Path, document: Document) -> Result<Field, PresetsError> {
    let span = document.text.as_deref().and_then(Span::scan);
    let mut source = Arc::new(Origin {
        path: path.to_path_buf(),
        text: document.text,
        version: 0,
    });
    let Value::Object(mut root) = document.value else {
        return Err(source.invalid(span.as_ref().map(|span| span.start), "Invalid root object"));
    };
    let version_offset = span
        .as_ref()
        .and_then(|span| span.member(b"version"))
        .map(|span| span.start);
    let version = match root.remove(b"version".as_slice()) {
        Some(Value::Int(version)) if i32::try_from(version).is_ok() => version as i32,
        Some(Value::UInt(version)) if i32::try_from(version).is_ok() => version as i32,
        Some(Value::Real(version))
            if version.fract() == 0.0
                && version >= f64::from(i32::MIN)
                && version <= f64::from(i32::MAX) =>
        {
            version as i32
        }
        Some(Value::Null) => return Err(PresetsError::new("Invalid \"version\" field")),
        Some(_) => return Err(source.invalid(version_offset, "Invalid \"version\" field")),
        None => return Err(PresetsError::new("No \"version\" field")),
    };
    let version = u32::try_from(version)
        .ok()
        .filter(|version| (1..=13).contains(version))
        .ok_or_else(|| {
            source.invalid(
                version_offset,
                format_args!("Unrecognized \"version\" {version}: must be >=1 and <=13"),
            )
        })?;
    Arc::make_mut(&mut source).version = version;
    Ok(Field::new(&source, Value::Object(root), span))
}

fn minimum_version(field: &Field) -> Result<CmakeVersion, PresetsError> {
    let mut reader = Reader::object(field, "cmakeMinimumRequired")
        .map_err(|_| field.invalid("Invalid \"cmakeMinimumRequired\""))?;
    let components = schema::fields(field)?;
    let read_component = |key: &str, reader: &mut Reader<'_>| -> Result<u32, PresetsError> {
        let Some(field) = reader.take(key, 1, 13)? else {
            return Ok(0);
        };
        use crate::schema::Decode;
        u32::decode(&field, &mut schema::literal)
            .map_err(|_| field.invalid("Invalid \"version\" field"))
    };
    let version = CmakeVersion {
        major: read_component("major", &mut reader)?,
        minor: read_component("minor", &mut reader)?,
        patch: read_component("patch", &mut reader)?,
    };
    reader.finish()?;
    let minimum = [
        (version.major, 4, "major"),
        (version.minor, 5, "minor"),
        (version.patch, 1, "patch"),
    ];
    for (actual, available, component) in minimum {
        match actual.cmp(&available) {
            std::cmp::Ordering::Greater => {
                let location = components.get(component.as_bytes()).unwrap_or(field);
                return Err(location.invalid(format_args!(
                    "\"cmakeMinimumRequired\" {component} version {actual} must be less than {available}"
                )));
            }
            std::cmp::Ordering::Less => break,
            std::cmp::Ordering::Equal => {}
        }
    }
    Ok(version)
}

/// Return an absolute spelling of `path` for host calls when Windows resolves `path`
/// against the working directory `cwd`, as `GetFullPathNameW` does when CMake opens a file.
///
/// - A rooted path without a drive, such as `/dir/file` or `\dir\file`, is on the drive
///   of `cwd`.
/// - A drive-relative path, such as `D:file`, is relative to `cwd` when `cwd` is on drive
///   `D:`, and relative to the root `D:/` otherwise.
///
/// UNC paths, absolute drive paths, relative paths, and a `cwd` without a drive give `None`.
/// Messages keep the original spelling, as in CMake.
fn on_cwd_drive(path: &[u8], cwd: &[u8]) -> Option<BString> {
    let separator = |byte: Option<&u8>| matches!(byte, Some(b'/' | b'\\'));
    let drive = |bytes: &[u8]| {
        bytes
            .get(..2)
            .filter(|drive| {
                drive.first().is_some_and(u8::is_ascii_alphabetic) && drive.get(1) == Some(&b':')
            })
            .map(<[u8]>::to_vec)
    };
    let cwd_drive = drive(cwd)?;
    if separator(path.first()) {
        return (!separator(path.get(1))).then(|| [cwd_drive.as_slice(), path].concat().into());
    }
    let path_drive = drive(path)?;
    let rest = path.get(2..).unwrap_or_default();
    if separator(rest.first()) {
        return None;
    }
    let base = if path_drive.eq_ignore_ascii_case(&cwd_drive) {
        cwd.to_vec()
    } else {
        [path_drive.as_slice(), b"/"].concat()
    };
    if rest.is_empty() {
        return Some(base.into());
    }
    let joint: &[u8] = if separator(base.last()) { b"" } else { b"/" };
    Some([base.as_slice(), joint, rest].concat().into())
}

fn file_not_found(path: &Path) -> PresetsError {
    PresetsError::new(format!("File not found: {}", path::from_native_cmake(path)))
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            _ => result.push(component),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::PureHost;

    #[test]
    fn rooted_path_without_a_drive_uses_the_drive_of_the_working_directory() {
        assert_eq!(
            on_cwd_drive(b"/nonexistent/path/presets.json", b"D:/a/wefti"),
            Some("D:/nonexistent/path/presets.json".into())
        );
        assert_eq!(
            on_cwd_drive(b"\\nonexistent\\presets.json", b"c:\\work"),
            Some("c:\\nonexistent\\presets.json".into())
        );
    }

    #[test]
    fn drive_relative_path_uses_the_working_directory_of_that_drive() {
        assert_eq!(
            on_cwd_drive(b"D:presets.json", b"D:/a/wefti"),
            Some("D:/a/wefti/presets.json".into())
        );
        assert_eq!(
            on_cwd_drive(b"d:sub/presets.json", b"D:\\work\\"),
            Some("D:\\work\\sub/presets.json".into())
        );
        assert_eq!(on_cwd_drive(b"D:", b"D:/a"), Some("D:/a".into()));
        // Another drive has no working directory for this process: Windows uses its root.
        assert_eq!(
            on_cwd_drive(b"E:presets.json", b"D:/a/wefti"),
            Some("E:/presets.json".into())
        );
    }

    #[test]
    fn other_paths_keep_their_spelling_for_host_calls() {
        for path in [
            b"//server/share/presets.json".as_slice(),
            b"\\\\server\\share\\presets.json",
            b"C:/src/presets.json",
            b"src/presets.json",
            b"",
        ] {
            assert_eq!(on_cwd_drive(path, b"D:/a/wefti"), None);
        }
        assert_eq!(
            on_cwd_drive(b"/nonexistent/presets.json", b"/home/user"),
            None
        );
    }

    #[test]
    fn rooted_missing_presets_file_preserves_leading_slash_in_error() {
        let host = PureHost::default();
        let Err(err) = load(
            Path::new("/project"),
            &host,
            None,
            Some(Path::new("/nonexistent/path/presets.json")),
        ) else {
            panic!("missing presets file must fail");
        };
        assert!(
            err.message
                .ends_with("File not found: /nonexistent/path/presets.json"),
            "{}",
            err.message
        );
    }
}

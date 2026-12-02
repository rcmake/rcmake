//! Source paths and their build-time producers.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};

use indexmap::{IndexMap, IndexSet};
use wefti_base::{BString, list, path_lex::Lexical, truth};
use wefti_diag::{
    Backtrace, DiagCategory, Diagnostic, Effect, FrameKind, Location, MessageKind, PolicyId,
    PolicyStatus, RenderOptions, render,
};
use wefti_genex::{ConfigId, EvalContext, EvalSite, evaluate, parse};
use wefti_host::{FileKind, Follow, Host, Stream, path::to_native};
use wefti_model::{
    BT, DirId, Directory, FileSetKind, ProjectModel, PropertyMap, Target, TargetId, TargetKind,
};

use crate::{
    CompileGroup, InterfaceInclude, ResolveError, ResolvedTarget,
    target::FileSetMember,
    usage::{self, UsageResolver},
};

mod generated;
pub(crate) use generated::traced_sources;

#[derive(Clone, Copy)]
enum SourceUsage {
    Options,
    Definitions,
    Includes,
}

impl SourceUsage {
    const ALL: [Self; 3] = [Self::Options, Self::Definitions, Self::Includes];

    fn property(self) -> &'static [u8] {
        match self {
            Self::Options => b"COMPILE_OPTIONS",
            Self::Definitions => b"COMPILE_DEFINITIONS",
            Self::Includes => b"INCLUDE_DIRECTORIES",
        }
    }

    fn apply(
        self,
        group: &mut CompileGroup,
        source_values: Vec<BT<BString>>,
        set_values: Vec<BT<BString>>,
    ) {
        match self {
            Self::Options => group
                .flags
                .extend(source_values.into_iter().chain(set_values)),
            Self::Definitions => {
                if !source_values.is_empty() || !set_values.is_empty() {
                    group.source_define_start = Some(group.defines.len());
                    group
                        .defines
                        .extend(source_values.into_iter().chain(set_values).filter_map(
                            |mut entry| {
                                if let Some(value) = entry.value.strip_prefix(b"-D") {
                                    entry.value = value.into();
                                }
                                (!entry.value.is_empty()).then_some(entry)
                            },
                        ));
                }
            }
            Self::Includes => {
                let mut seen = IndexSet::new();
                let mut includes = Vec::new();
                for mut path in set_values.into_iter().chain(source_values) {
                    path.value = normalize_include_path(&path.value);
                    if seen.insert(path.value.clone()) {
                        includes.push(InterfaceInclude {
                            path,
                            system: false,
                        });
                    }
                }
                group.source_include_count = includes.len();
                includes.extend(
                    std::mem::take(&mut group.includes)
                        .into_iter()
                        .filter(|entry| seen.insert(entry.path.value.clone())),
                );
                group.includes = includes;
            }
        }
    }
}

fn normalize_include_path(path: &[u8]) -> BString {
    let mut normalized = Lexical::new(path).normalize();
    while normalized.len() > 1 && normalized.ends_with(b"/") && !normalized.ends_with(b":/") {
        normalized.pop();
    }
    normalized
}

fn config_definition_property(config: &ConfigId) -> Vec<u8> {
    [
        b"COMPILE_DEFINITIONS_".as_slice(),
        &config.0.to_ascii_uppercase(),
    ]
    .concat()
}

pub(crate) fn has_source_compile_properties(
    props: SourceProperties<'_>,
    config: &ConfigId,
) -> bool {
    if props.is_empty() {
        return false;
    }
    props.get(b"COMPILE_FLAGS").is_some()
        || (!config.0.is_empty() && props.get(&config_definition_property(config)).is_some())
        || SourceUsage::ALL
            .into_iter()
            .any(|usage| props.get(usage.property()).is_some())
}

pub(crate) fn apply_compile_properties(
    usage: &mut UsageResolver<'_>,
    target: TargetId,
    ctx: &EvalContext,
    source: &BT<BString>,
    member: Option<&FileSetMember<'_>>,
    source_props: SourceProperties<'_>,
    group: &mut CompileGroup,
) -> Result<(), ResolveError> {
    let mut ctx = ctx.clone();
    ctx.head = Some(usage::handle(target));
    let flag_start = group.flags.len();
    if let Some(value) = source_props.get(b"COMPILE_FLAGS") {
        let entry = BT::new(value.clone(), Backtrace::default());
        let flags = usage.eval_source_compile_flags(target, &entry, &ctx)?;
        // CMake appends source-level `COMPILE_FLAGS` even when empty, which emits
        // an empty `compileCommandFragments` entry and splits the compile group.
        group.flags.push(BT::new(
            [b"SHELL:".as_slice(), flags.as_slice()].concat().into(),
            Backtrace::default(),
        ));
    }
    for field in SourceUsage::ALL {
        let name = field.property();
        if matches!(field, SourceUsage::Options) {
            for entry in source_props.tracked_entries(name) {
                let items =
                    usage.file_set_paths(target, name, std::slice::from_ref(&entry), &ctx)?;
                let start = group.flags.len();
                if items.is_empty() {
                    // CMake records an empty `compileCommandFragments` entry with the
                    // `set_source_files_properties` backtrace even when the value or
                    // generator expression evaluates to empty, splitting the compile group.
                    group
                        .flags
                        .push(BT::new(BString::from("SHELL:"), entry.backtrace));
                } else {
                    group.flags.extend(items);
                }
                group
                    .source_option_groups
                    .push((start, group.flags.len() - start));
            }
            if let Some(member) = member {
                let owner = member.set.target;
                let key = if owner == target {
                    name.into()
                } else {
                    [b"INTERFACE_", name].concat()
                };
                for entry in property_entries(&member.set.props, &key) {
                    let items =
                        usage.file_set_paths(owner, &key, std::slice::from_ref(&entry), &ctx)?;
                    if !items.is_empty() {
                        let start = group.flags.len();
                        group.flags.extend(items);
                        group
                            .source_option_groups
                            .push((start, group.flags.len() - start));
                    }
                }
            }
            continue;
        }
        let source_entries = source_props.tracked_entries(name);
        let mut source_values = if source_entries.is_empty() {
            Vec::new()
        } else {
            usage.file_set_paths(target, name, &source_entries, &ctx)?
        };
        let xcode_per_config_include = matches!(field, SourceUsage::Includes)
            && usage.ide() == Some(crate::ide::IdeFlavor::Xcode)
            && source_entries.iter().any(|entry| {
                let v = entry.value.as_slice();
                v.windows(9).any(|w| w == b"$<CONFIG>" || w == b"$<CONFIG:")
                    || v.windows(16).any(|w| w == b"$<CONFIGURATION>")
            });
        if matches!(field, SourceUsage::Includes)
            && !xcode_per_config_include
            && let Some(include) = source_values
                .iter()
                .find(|entry| !crate::file_is_full_path(&entry.value))
        {
            let file = BString::from(Lexical::new(&source.value).filename());
            let body = BString::from(format!(
                "Found relative path while evaluating include directories of \"{file}\":\n  \"{}\"",
                include.value
            ));
            if let Some(paths) = usage.source_paths() {
                paths.emit_with_base(
                    paths.root_source_dir.clone(),
                    MessageKind::Error,
                    Location::FileLine {
                        file: absolute_path(source_props.source_dir, b"CMakeLists.txt")
                            .as_slice()
                            .into(),
                        line: 0,
                    },
                    body.clone(),
                );
                return Err(ResolveError::Reported(body));
            }
            return Err(ResolveError::Message(body));
        }
        if matches!(field, SourceUsage::Definitions) && !ctx.config.0.is_empty() {
            let key = config_definition_property(&ctx.config);
            let configured = source_props
                .get(&key)
                .into_iter()
                .map(|value| BT::new(value.clone(), Backtrace::default()))
                .collect::<Vec<_>>();
            source_values.extend(usage.file_set_paths(target, &key, &configured, &ctx)?);
        }
        let set_values = if let Some(member) = member {
            let owner = member.set.target;
            let key = if owner == target {
                name.into()
            } else {
                [b"INTERFACE_", name].concat()
            };
            let entries = property_entries(&member.set.props, &key);
            if entries.is_empty() {
                Vec::new()
            } else {
                usage.file_set_paths(owner, &key, &entries, &ctx)?
            }
        } else {
            Vec::new()
        };
        field.apply(group, source_values, set_values);
    }
    if group.flags.len() > flag_start {
        group.source_flag_start = Some(flag_start);
    }
    Ok(())
}

pub(crate) fn language_for_extension(
    model: &ProjectModel,
    dir: DirId,
    extension: &[u8],
) -> Option<BString> {
    let extension = extension.strip_prefix(b".").unwrap_or(extension);
    let registry = model.languages();
    if let Some(language) = registry.language_for_extension(extension) {
        return Some(language.clone());
    }
    let definition = |key: &[u8]| crate::lower::definition(model, dir, key);
    let defaults = [
        "C", "CXX", "OBJC", "OBJCXX", "ASM", "Fortran", "CUDA", "HIP", "Swift", "RC",
    ];
    let enabled = model.global.props.get(b"ENABLED_LANGUAGES");
    let languages = enabled.map_or_else(
        || defaults.iter().map(|lang| BString::from(*lang)).collect(),
        |value| list::split(value, list::Empty::Drop),
    );
    let mut ignored = registry.is_ignored(extension);
    for language in languages.iter().rev() {
        let key = [b"CMAKE_", language.as_slice(), b"_SOURCE_FILE_EXTENSIONS"].concat();
        if definition(&key)
            .is_some_and(|value| list::iter(value, list::Empty::Drop).any(|item| item == extension))
        {
            return Some(language.clone());
        }
        let key = [b"CMAKE_", language.as_slice(), b"_IGNORE_EXTENSIONS"].concat();
        ignored |= definition(&key).is_some_and(|value| {
            list::iter(value, list::Empty::Drop).any(|item| item == extension)
        });
    }
    if ignored {
        return None;
    }
    // CMake maps an extension only to an enabled language. A source with no
    // enabled language is not compiled, for example AUTOMOC's
    // mocs_compilation.cpp in a C-only project.
    defaults
        .into_iter()
        .filter(|language| languages.iter().any(|enabled| enabled == language))
        .find(|language| {
            if *language == "RC" {
                return extension.eq_ignore_ascii_case(b"rc")
                    && definition(b"CMAKE_RC_COMPILER")
                        .is_some_and(|compiler| !truth::is_off(compiler));
            }
            let key = format!("CMAKE_{language}_SOURCE_FILE_EXTENSIONS");
            if definition(key.as_bytes()).is_some() {
                return false;
            }
            match *language {
                "C" => extension == b"c",
                "CXX" => matches!(
                    extension,
                    b"C" | b"cc" | b"cpp" | b"CPP" | b"cxx" | b"c++" | b"ixx" | b"cppm"
                ),
                "OBJC" => extension == b"m",
                "OBJCXX" => extension == b"mm",
                "ASM" => matches!(extension, b"s" | b"S" | b"asm"),
                "Fortran" => matches!(extension, b"f" | b"F" | b"f90" | b"F90"),
                "CUDA" => extension == b"cu",
                "HIP" => extension == b"hip",
                "Swift" => extension == b"swift",
                _ => false,
            }
        })
        .map(BString::from)
}

pub(crate) fn append_compile_flags(
    flags: &mut Vec<BT<BString>>,
    value: &[u8],
    backtrace: Backtrace,
) {
    if !value.is_empty() {
        flags.push(BT::new([b"SHELL:", value].concat().into(), backtrace));
    }
}

#[derive(Default)]
pub(crate) struct TargetInputs {
    pub(crate) link_languages: IndexSet<BString>,
    pub(crate) xcframework_inputs: IndexSet<BString>,
    pub(crate) sources: IndexSet<BString>,
    pub(crate) objects: IndexSet<BString>,
    pub(crate) sources_without_pch: IndexSet<BString>,
    pub(crate) position_independent: Option<bool>,
    pub(crate) standard_requirements: IndexMap<BString, &'static [u8]>,
    pub(crate) unity_groups: IndexMap<BString, Option<BString>>,
    /// Sources that a unity file includes, each with the language of its unity file.
    pub(crate) unity_members: IndexMap<BString, BString>,
    pub(crate) file_set_order: Option<crate::FileSetOrder>,
    /// The absolute path of the Rust main crate root. The link step compiles it,
    /// so it has no compile unit (`SourceKindRustMainCrateRoot`).
    pub(crate) rust_main_crate_root: Option<BString>,
}

pub(crate) enum DiagEvent {
    WriteOut(Stream, Vec<u8>),
    ExtensionWarning {
        key: (BString, BString),
        bytes: BString,
    },
    Missing {
        key: (BString, BString),
        bytes: BString,
    },
    WarningOnce(BString),
    FileSetWarning {
        key: (DirId, BString, BString, usize),
        bytes: BString,
    },
}

#[derive(Default)]
pub(crate) struct DiagBuffer(Mutex<Vec<DiagEvent>>);

impl DiagBuffer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn push(&self, event: DiagEvent) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }

    pub(crate) fn take_events(&self) -> Vec<DiagEvent> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// Host adapter that forwards all read-only operations and buffers `write_out`
/// calls into a per-target [`DiagBuffer`] so parallel workers never interleave stderr.
pub(crate) struct BufferedHost<'a> {
    inner: &'a dyn Host,
    events: &'a DiagBuffer,
}

impl<'a> BufferedHost<'a> {
    pub(crate) fn new(inner: &'a dyn Host, events: &'a DiagBuffer) -> Self {
        Self { inner, events }
    }
}

impl Host for BufferedHost<'_> {
    wefti_host::forward_host!(inner, fs, env, process);

    fn registry_host_view(&self) -> Option<wefti_host::RegistryView> {
        self.inner.registry_host_view()
    }

    fn registry_value(
        &self,
        root: wefti_host::RegistryRoot,
        subkey: &[u8],
        name: Option<&[u8]>,
        view: wefti_host::RegistryView,
    ) -> wefti_host::HostResult<Option<BString>> {
        self.inner.registry_value(root, subkey, name, view)
    }

    fn write_out(&self, stream: Stream, bytes: &[u8]) {
        self.events
            .push(DiagEvent::WriteOut(stream, bytes.to_vec()));
    }

    fn read_stdin(&self, limit: u64) -> wefti_host::HostResult<Vec<u8>> {
        self.inner.read_stdin(limit)
    }

    fn is_terminal(&self, stream: Stream) -> bool {
        self.inner.is_terminal(stream)
    }

    fn terminal_width(&self, stream: Stream) -> Option<usize> {
        self.inner.terminal_width(stream)
    }

    fn now(&self) -> wefti_host::FileTime {
        self.inner.now()
    }

    fn now_for_cache(&self) -> wefti_host::FileTime {
        self.inner.now_for_cache()
    }

    fn note_clock_content(&self) {
        self.inner.note_clock_content();
    }

    fn monotonic(&self) -> core::time::Duration {
        self.inner.monotonic()
    }

    fn sleep(&self, duration: core::time::Duration) {
        self.inner.sleep(duration);
    }

    fn time_zone(&self) -> wefti_host::TimeZone {
        self.inner.time_zone()
    }

    fn current_exe(&self) -> wefti_host::HostResult<std::path::PathBuf> {
        self.inner.current_exe()
    }

    fn initial_cwd(&self) -> std::path::PathBuf {
        self.inner.initial_cwd()
    }

    fn system(&self) -> wefti_host::SystemInfo {
        self.inner.system()
    }

    fn effective_uid(&self) -> Option<u32> {
        self.inner.effective_uid()
    }
}

const KNOWN_EXTENSIONS: &[&[u8]] = &[
    b"c", b"C", b"c++", b"cc", b"cpp", b"cxx", b"cu", b"mpp", b"m", b"M", b"mm", b"ixx", b"cppm",
    b"ccm", b"cxxm", b"c++m", b"h", b"hh", b"h++", b"hm", b"hpp", b"hxx", b"in", b"txx", b"f",
    b"F", b"for", b"f77", b"f90", b"f95", b"f03", b"hip", b"ispc",
];

fn ambiguous_source_names(dir: &Directory) -> bool {
    dir.final_policies.is_none_or(|policies| {
        policies.get(PolicyId::new(115)) != PolicyStatus::New
            || policies.get(PolicyId::new(187)) != PolicyStatus::New
    })
}

fn known_extension_offset(name: &[u8]) -> Option<usize> {
    let dot = name.iter().rposition(|&byte| byte == b'.')?;
    KNOWN_EXTENSIONS
        .contains(&name.get(dot + 1..)?)
        .then_some(dot)
}

/// Return whether `name` has an extension recognized as a known source or header
/// extension (`cmSourceFileLocation::UpdateExtension`).
pub(crate) fn is_known_extension(model: &ProjectModel, dir: DirId, name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&byte| byte == b'.') else {
        return false;
    };
    let Some(ext) = name.get(dot + 1..) else {
        return false;
    };
    KNOWN_EXTENSIONS.contains(&ext) || language_for_extension(model, dir, ext).is_some()
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum SourceRecord {
    Absolute(BString),
    Relative(BString),
}

impl SourceRecord {
    fn path(&self) -> &[u8] {
        match self {
            Self::Absolute(path) | Self::Relative(path) => path,
        }
    }
}

/// The directory property that lists the sources of a directory in
/// registration order. Each entry is a tag byte and a path, and a NUL byte
/// ends each entry. Tag `A` marks an absolute path and tag `R` marks a path
/// relative to the source directory.
const SOURCE_ORDER: &[u8] = b"\0wefti-source-order";

/// The first absolute registration position of each path in the source order
/// of one directory (`cmMakefile::SourceFileSearchIndex`).
///
/// A lookup is then a hash lookup, not a walk of the whole order list. The
/// index borrows the order list from the model that it was made from, so that
/// a check against a directory of the same model compares two addresses.
#[derive(Debug)]
struct SourceOrder<'a> {
    /// The property value that this index was made from.
    order: &'a [u8],
    /// The first position of each `A` entry after normalization.
    absolute: HashMap<BString, usize>,
}

impl<'a> SourceOrder<'a> {
    fn new(order: &'a [u8]) -> Self {
        let mut absolute = HashMap::new();
        for (position, entry) in order.split(|&byte| byte == 0).enumerate() {
            if let Some((b'A', path)) = entry.split_first()
                && !path.is_empty()
            {
                absolute
                    .entry(Lexical::new(path).normalize())
                    .or_insert(position);
            }
        }
        Self { order, absolute }
    }

    /// Return whether this index was made from `order`.
    ///
    /// A directory of the model that the index was made from has the same
    /// order list at the same address, so the first check is an address and
    /// length check. Another model can have an equal copy, which a byte
    /// comparison then accepts.
    fn is_for(&self, order: &[u8]) -> bool {
        let same_slice = self.order.as_ptr() == order.as_ptr() && self.order.len() == order.len();
        same_slice || self.order == order
    }

    /// Return the directory that binds a relative source with these two
    /// candidate paths.
    ///
    /// An `R` entry does not count. CMake keeps the directory of a relative
    /// source ambiguous and binds it to the first absolute registration of
    /// either path, before or after it (`cmSourceFileLocation::Matches` and
    /// `Update`).
    fn binding(&self, source_path: &[u8], binary_path: &[u8]) -> Binding {
        match (
            self.absolute.get(source_path),
            self.absolute.get(binary_path),
        ) {
            (Some(&source), Some(&binary)) if binary < source => Binding::Binary,
            (Some(_), _) => Binding::Source,
            (None, Some(_)) => Binding::Binary,
            (None, None) => Binding::Unbound,
        }
    }
}

/// The directory that the first absolute registration gives a relative source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Binding {
    /// The source-tree path is registered first.
    Source,
    /// The build-tree path is registered first.
    Binary,
    /// Neither path has an absolute registration, so the location stays
    /// ambiguous until `cmSourceFile::FindFullPath` searches for it.
    Unbound,
}

impl SourceIndex<'_> {
    /// Return the binding of a relative source in the source order of `dir`
    /// (see [`SourceOrder::binding`]), or `None` when `dir` has no order list.
    ///
    /// Use the index from [`SourcePaths::index_source_records`] when the
    /// directory still has the order list that the index was made from.
    /// Otherwise make an index for this call.
    fn registered_binding(
        &self,
        dir: &Directory,
        source_path: &[u8],
        binary_path: &[u8],
    ) -> Option<Binding> {
        let order = dir.props.get(SOURCE_ORDER)?;
        Some(
            match self
                .source_order
                .get(&dir.binary_dir)
                .filter(|index| index.is_for(order))
            {
                Some(index) => index.binding(source_path, binary_path),
                None => SourceOrder::new(order).binding(source_path, binary_path),
            },
        )
    }
}

enum AmbiguousMatch {
    None,
    Found(BString),
    Missing { identity: BString, display: BString },
}

fn index_source_record(
    records: &mut IndexMap<BString, IndexSet<SourceRecord>>,
    dir: &Directory,
    record: SourceRecord,
) {
    let path = record.path();
    let name = Lexical::new(path).filename();
    let stem = match known_extension_offset(name) {
        Some(dot) => name.get(..dot).unwrap_or(name),
        None => {
            let is_generated = match &record {
                SourceRecord::Absolute(abs) => dir.generated_sources.contains(abs),
                SourceRecord::Relative(rel) => {
                    dir.generated_sources
                        .contains(&absolute_path(&dir.binary_dir, rel))
                        || dir
                            .generated_sources
                            .contains(&absolute_path(&dir.source_dir, rel))
                }
            };
            if !is_generated {
                return;
            }
            name
        }
    };
    records.entry(stem.into()).or_default().insert(record);
}

fn matches_source_name(path: &[u8], base: &[u8]) -> bool {
    path == base
        || path
            .strip_prefix(base)
            .and_then(|suffix| suffix.strip_prefix(b"."))
            .is_some_and(|ext| KNOWN_EXTENSIONS.contains(&ext))
}

/// Read-only pre-indexed source and target facts shared across parallel workers.
pub(crate) struct SourceIndex<'a> {
    pub(crate) xcframeworks: crate::xcframework::Plists,
    pub(crate) ide: Option<crate::ide::IdeFlavor>,
    pub(crate) collect_source_errors: bool,
    pub(crate) ninja_cxx_dyndep: OnceLock<Option<bool>>,
    pub(crate) generator_facts: Option<&'a dyn crate::GeneratorFacts>,
    root_source_dir: Option<BString>,
    source_records: IndexMap<BString, IndexMap<BString, IndexSet<SourceRecord>>>,
    ambiguous_prop_bindings: IndexMap<BString, IndexMap<BString, BString>>,
    absolute_sources: IndexMap<BString, IndexSet<BString>>,
    /// The source registration order of each directory that has one, keyed
    /// by binary directory. [`SourcePaths::index_source_records`] builds it.
    source_order: IndexMap<BString, SourceOrder<'a>>,
    pub(super) generated: IndexMap<BString, IndexSet<BString>>,
    custom_outputs: IndexMap<DirId, IndexSet<BString>>,
    pub(crate) output_source_reads: IndexMap<BString, IndexSet<TargetId>>,
    objects: IndexMap<BString, TargetId>,
    header_only: IndexMap<DirId, IndexSet<BString>>,
    pub(crate) unity: Option<crate::unity::UnityPlan>,
    /// Whether a Mach-O file uses `@rpath`, for each path and file stamp that
    /// this resolve read. All workers of the resolve share it.
    macho_rpath: Mutex<BTreeMap<(BString, FileStamp), bool>>,
    /// Whether a library file has a SONAME, for each path and file stamp that
    /// this resolve read. All workers of the resolve share it.
    soname_guess: Mutex<BTreeMap<(BString, FileStamp), bool>>,
    /// The file names that the build creates in each directory, for each
    /// configuration that this resolve asked for. All workers of the resolve
    /// share it.
    build_outputs: Mutex<HashMap<ConfigId, Arc<BuildOutputs>>>,
    /// The real path of each directory that this resolve canonicalized. All
    /// workers of the resolve share it, so each directory is resolved once.
    canonical_dirs: Mutex<HashMap<BString, BString>>,
    /// The implicit link directories of each directory and link language, as
    /// written and as real paths. All workers of the resolve share them.
    implicit_link_dirs: Mutex<HashMap<(DirId, BString), Arc<ImplicitLinkDirs>>>,
    /// The file kind of each source path that a lookup read, while a phase that
    /// writes no source file keeps it (see [`SourcePaths::set_stat_memo`]).
    /// `None` when no such phase runs. All workers of the resolve share it.
    stat_memo: Mutex<Option<HashMap<BString, Option<FileKind>>>>,
    /// The configuration of the last `index_objects` call, cleared when the
    /// source records change. It does not track the other inputs of
    /// `index_objects`; see [`SourcePaths::objects_config`].
    objects_config: Option<ConfigId>,
}

/// The file names that the build creates, keyed by directory
/// (`cmGlobalGenerator::GetDirectoryContent` without the disk content).
pub(crate) type BuildOutputs = HashMap<BString, std::collections::HashSet<BString>>;

/// The implicit link directories of one directory and link language: the
/// normalized paths and their real paths.
pub(crate) type ImplicitLinkDirs = (IndexSet<BString>, IndexSet<BString>);

/// The facts that change when a file changes: length, device, inode,
/// modification time, and status change time.
type FileStamp = (
    u64,
    u64,
    u64,
    wefti_host::FileTime,
    Option<wefti_host::FileTime>,
);

enum SourceIndexStorage<'a> {
    Owned(Box<SourceIndex<'a>>),
    Shared(&'a SourceIndex<'a>),
}

pub(crate) struct SourcePaths<'a> {
    pub(crate) host: &'a dyn Host,
    index: SourceIndexStorage<'a>,
    extension_warnings: RefCell<IndexSet<(BString, BString)>>,
    missing: RefCell<IndexSet<(BString, BString)>>,
    /// Rendered generation warnings, so that a repeated evaluation warns once.
    warnings: RefCell<IndexSet<BString>>,
    file_set_warnings: RefCell<IndexSet<(DirId, BString, BString, usize)>>,
    buffered_events: Option<&'a DiagBuffer>,
}

impl<'a> Deref for SourcePaths<'a> {
    type Target = SourceIndex<'a>;

    fn deref(&self) -> &Self::Target {
        match &self.index {
            SourceIndexStorage::Owned(index) => index,
            SourceIndexStorage::Shared(index) => index,
        }
    }
}

impl<'a> SourcePaths<'a> {
    pub(crate) fn new(host: &'a dyn Host) -> Self {
        Self {
            host,
            index: SourceIndexStorage::Owned(Box::new(SourceIndex {
                xcframeworks: crate::xcframework::Plists::default(),
                ide: None,
                collect_source_errors: true,
                ninja_cxx_dyndep: OnceLock::new(),
                generator_facts: None,
                root_source_dir: None,
                source_records: IndexMap::new(),
                ambiguous_prop_bindings: IndexMap::new(),
                absolute_sources: IndexMap::new(),
                source_order: IndexMap::new(),
                generated: IndexMap::new(),
                custom_outputs: IndexMap::new(),
                output_source_reads: IndexMap::new(),
                objects: IndexMap::new(),
                header_only: IndexMap::new(),
                unity: None,
                macho_rpath: Mutex::default(),
                soname_guess: Mutex::default(),
                build_outputs: Mutex::default(),
                canonical_dirs: Mutex::default(),
                implicit_link_dirs: Mutex::default(),
                stat_memo: Mutex::default(),
                objects_config: None,
            })),
            extension_warnings: RefCell::default(),
            missing: RefCell::default(),
            warnings: RefCell::default(),
            file_set_warnings: RefCell::default(),
            buffered_events: None,
        }
    }

    pub(crate) fn shared_index(&self) -> &SourceIndex<'a> {
        self
    }

    pub(crate) fn for_worker<'w>(
        host: &'w dyn Host,
        index: &'w SourceIndex<'w>,
        events: &'w DiagBuffer,
    ) -> SourcePaths<'w> {
        SourcePaths {
            host,
            index: SourceIndexStorage::Shared(index),
            extension_warnings: RefCell::default(),
            missing: RefCell::default(),
            warnings: RefCell::default(),
            file_set_warnings: RefCell::default(),
            buffered_events: Some(events),
        }
    }

    pub(crate) fn reset_local_dedup(&self) {
        self.extension_warnings.borrow_mut().clear();
        self.missing.borrow_mut().clear();
        self.warnings.borrow_mut().clear();
        self.file_set_warnings.borrow_mut().clear();
    }

    pub(crate) fn replay_events(&self, events: Vec<DiagEvent>) {
        for event in events {
            match event {
                DiagEvent::WriteOut(stream, bytes) => {
                    self.host.write_out(stream, &bytes);
                }
                DiagEvent::ExtensionWarning { key, bytes } => {
                    if self.extension_warnings.borrow_mut().insert(key) {
                        self.host.write_out(Stream::Stderr, &bytes);
                    }
                }
                DiagEvent::Missing { key, bytes } => {
                    if self.missing.borrow_mut().insert(key) {
                        self.host.write_out(Stream::Stderr, &bytes);
                    }
                }
                DiagEvent::WarningOnce(text) => {
                    if self.warnings.borrow_mut().insert(text.clone()) {
                        self.host.write_out(Stream::Stderr, &text);
                    }
                }
                DiagEvent::FileSetWarning { key, bytes } => {
                    if self.file_set_warnings.borrow_mut().insert(key) {
                        self.host.write_out(Stream::Stderr, &bytes);
                    }
                }
            }
        }
    }

    pub(super) fn index_mut(&mut self) -> Option<&mut SourceIndex<'a>> {
        match &mut self.index {
            SourceIndexStorage::Owned(index) => Some(index),
            SourceIndexStorage::Shared(_) => None,
        }
    }

    pub(crate) fn set_ide(&mut self, ide: Option<crate::ide::IdeFlavor>) {
        if let Some(index) = self.index_mut() {
            index.ide = ide;
        }
    }

    pub(crate) fn set_generator_facts(&mut self, facts: Option<&'a dyn crate::GeneratorFacts>) {
        if let Some(index) = self.index_mut() {
            index.generator_facts = facts;
        }
    }

    pub(crate) fn set_collect_source_errors(&mut self, collect: bool) {
        if let Some(index) = self.index_mut() {
            index.collect_source_errors = collect;
        }
    }

    pub(crate) fn set_unity(&mut self, unity: Option<crate::unity::UnityPlan>) {
        if let Some(index) = self.index_mut() {
            index.unity = unity;
        }
    }

    pub(crate) fn mark_header_only(&mut self, dir: DirId, path: BString) {
        if let Some(index) = self.index_mut() {
            index.header_only.entry(dir).or_default().insert(path);
        }
    }

    /// Return whether any source is marked header-only.
    pub(crate) fn has_header_only(&self) -> bool {
        !self.header_only.is_empty()
    }

    pub(crate) fn is_header_only(&self, dir: DirId, path: &[u8]) -> bool {
        self.header_only
            .get(&dir)
            .is_some_and(|paths| paths.contains(path))
    }

    /// Index the source records of `model`.
    ///
    /// The source order index borrows from `model`, so `model` must live as
    /// long as these source paths.
    pub(crate) fn index_source_records(&mut self, model: &'a ProjectModel) {
        let SourceIndexStorage::Owned(index) = &mut self.index else {
            return;
        };
        let host = self.host;
        index.objects_config = None;
        index.root_source_dir = Some(model.dir(DirId::ROOT).source_dir.clone());
        index.ambiguous_prop_bindings.clear();
        index.source_order.clear();
        for (_, dir) in model.dirs() {
            if let Some(order) = dir.props.get(SOURCE_ORDER) {
                index
                    .source_order
                    .insert(dir.binary_dir.clone(), SourceOrder::new(order));
            }
        }
        for (_, dir) in model.dirs().filter(|(_, dir)| ambiguous_source_names(dir)) {
            let records = index
                .source_records
                .entry(dir.binary_dir.clone())
                .or_default();
            if let Some(order) = dir.props.get(SOURCE_ORDER) {
                for entry in order.split(|&byte| byte == 0) {
                    let Some((&tag, path)) = entry.split_first() else {
                        continue;
                    };
                    if path.is_empty() {
                        continue;
                    }
                    let record = match tag {
                        b'R' => SourceRecord::Relative(path.into()),
                        b'A' => SourceRecord::Absolute(path.into()),
                        _ => continue,
                    };
                    index_source_record(records, dir, record);
                }
            }
            for (path, props) in &dir.source_props {
                let record = if let Some(resolved) = props.get(b"\0wefti-source-location") {
                    SourceRecord::Absolute(resolved.clone())
                } else if props.get(b"\0wefti-source-binary-alternative").is_some() {
                    if let Some(relative) =
                        Lexical::new(path).relative(Lexical::new(&dir.source_dir))
                    {
                        SourceRecord::Relative(relative)
                    } else {
                        SourceRecord::Absolute(path.clone())
                    }
                } else {
                    SourceRecord::Absolute(path.clone())
                };
                index_source_record(records, dir, record);
            }
        }
        for (_, target) in model.targets() {
            let dir = model.dir(target.dir);
            let absolute = index
                .absolute_sources
                .entry(dir.binary_dir.clone())
                .or_default();
            let mut records = index.source_records.get_mut(&dir.binary_dir);
            for path in target
                .sources
                .iter()
                .flat_map(|entry| list::iter(&entry.value, list::Empty::Drop))
                .filter(|path| !path.windows(2).any(|part| part == b"$<"))
            {
                let is_absolute = Lexical::new(&path).absolute();
                if !is_absolute && records.is_none() {
                    continue;
                }
                let resolved = absolute_path(&dir.source_dir, &path);
                if let Some(records) = &mut records {
                    let record = if is_absolute {
                        SourceRecord::Absolute(resolved.clone())
                    } else {
                        SourceRecord::Relative(Lexical::new(&path).normalize())
                    };
                    index_source_record(records, dir, record);
                }
                if is_absolute {
                    absolute.insert(resolved);
                }
            }
        }
        bind_ambiguous_properties(model, host, index);
    }

    pub(crate) fn properties<'d>(
        &self,
        dir: &'d Directory,
        source: &BString,
    ) -> SourceProperties<'d> {
        let mut props = properties(dir, source);
        if ambiguous_source_names(dir)
            && let Some(bindings) = self.ambiguous_prop_bindings.get(&dir.binary_dir)
        {
            if let Some(stem_key) = bindings.get(source) {
                props.stem = dir.source_props.get(stem_key);
            }
            let binary = Lexical::new(&dir.binary_dir);
            let source_lex = Lexical::new(source);
            if binary.prefix(source_lex)
                && let Some(relative) = source_lex.relative(binary)
                && let Some(stem_key) = bindings.get(&absolute_path(&dir.source_dir, &relative))
            {
                props.stem_relative = dir.source_props.get(stem_key);
            }
        }
        props
    }

    pub(crate) fn index_generated(
        &mut self,
        model: &ProjectModel,
        config: &ConfigId,
    ) -> Result<(), ResolveError> {
        if let Some(index) = self.index_mut() {
            index.generated.clear();
            index.custom_outputs.clear();
            index.output_source_reads.clear();
        }
        let mut usage = UsageResolver::new(model).with_ide(self.ide);
        let mut errors = Vec::new();
        for (_, command) in model.commands() {
            let (outputs, byproducts) = match crate::lower::checked_command_outputs(
                model, command, config, &mut usage, self.host,
            ) {
                Ok(paths) => paths,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let dir = model.dir(command.dir);
            let is_output_command = command.kind == wefti_model::CustomCommandKind::Output;
            if let Some(index) = self.index_mut() {
                for path in outputs.into_iter().chain(byproducts) {
                    if is_output_command {
                        index
                            .custom_outputs
                            .entry(command.dir)
                            .or_default()
                            .insert(path.clone());
                    }
                    index
                        .generated
                        .entry(path)
                        .or_default()
                        .insert(dir.binary_dir.clone());
                }
            }
        }
        crate::lower::custom::combine_errors(errors)?;
        if let Some(index) = self.index_mut() {
            for (_, dir) in model.dirs() {
                for path in &dir.generated_sources {
                    index
                        .generated
                        .entry(path.clone())
                        .or_default()
                        .insert(dir.binary_dir.clone());
                }
            }
        }
        self.index_file_generations(model, config, &mut usage)?;
        Ok(())
    }

    pub(crate) fn is_custom_output_in_dir(&self, dir: DirId, path: &[u8]) -> bool {
        self.custom_outputs
            .get(&dir)
            .is_some_and(|outputs| outputs.contains(path))
    }

    pub(crate) fn index_objects(&mut self, model: &ProjectModel, config: &ConfigId) {
        if let Some(index) = self.index_mut() {
            index.objects.clear();
        }
        let objects = {
            // The object index stays empty until this build ends, so each
            // target and configuration gives one object list during it.
            let usage = UsageResolver::with_source_paths(model, self).with_objects_memo();
            model
                .targets()
                .filter(|(_, target)| {
                    target.kind.compiles_objects()
                        && (!target.is_imported() || target.kind == TargetKind::ObjectLibrary)
                })
                .filter_map(|(id, _)| Some((id, usage.target_objects(id, config, None)?)))
                .flat_map(|(id, objects)| {
                    list::split(&objects, list::Empty::Drop)
                        .into_iter()
                        .map(move |path| (Lexical::new(&path).normalize(), id))
                })
                .collect()
        };
        if let Some(index) = self.index_mut() {
            index.objects = objects;
            index.objects_config = Some(config.clone());
        }
    }

    /// Return the configuration of the last [`Self::index_objects`] call,
    /// unless the source records changed after it.
    ///
    /// The object index also depends on the model, the generated-file index,
    /// the unity plan, and the header-only marks. A caller that reuses the
    /// index must make sure that these did not change.
    pub(crate) fn objects_config(&self) -> Option<&ConfigId> {
        self.objects_config.as_ref()
    }

    /// Return `probe(host, path)`: whether the library file `path` has a
    /// SONAME.
    ///
    /// Keep the result for this resolve, keyed by the path and its file stamp,
    /// so that each library file is read once. A result is kept only when the
    /// file has metadata and the stamp did not change during the probe. A
    /// missing file is probed each time, because it can be a dangling symbolic
    /// link.
    pub(crate) fn guess_soname(
        &self,
        path: &[u8],
        probe: impl FnOnce(&dyn Host, &[u8]) -> bool,
    ) -> bool {
        let native = to_native(path);
        let stamp = || {
            self.host
                .metadata(&native, Follow::Yes)
                .ok()
                .map(|metadata| {
                    (
                        metadata.len,
                        metadata.dev,
                        metadata.ino,
                        metadata.mtime,
                        metadata.ctime,
                    )
                })
        };
        let Some(before) = stamp() else {
            return probe(self.host, path);
        };
        let key = (BString::from(path), before);
        if let Some(found) = self
            .soname_guess
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).copied())
        {
            return found;
        }
        let found = probe(self.host, path);
        if stamp() == Some(key.1)
            && let Ok(mut cache) = self.soname_guess.lock()
        {
            cache.insert(key, found);
        }
        found
    }

    /// Return `probe(path)` for the native form of `path`, or `false` when
    /// the probe could not read the file.
    ///
    /// Keep the result for this resolve, keyed by the path and its file
    /// stamp, so that each Mach-O file is read once. A result is kept only
    /// when the file has metadata, the probe read it without error, and the
    /// stamp did not change during the read.
    pub(crate) fn macho_uses_rpath(
        &self,
        path: &[u8],
        probe: impl FnOnce(&dyn Host, &std::path::Path) -> Option<bool>,
    ) -> bool {
        let native = to_native(path);
        let stamp = || {
            self.host
                .metadata(&native, Follow::Yes)
                .ok()
                .map(|metadata| {
                    (
                        metadata.len,
                        metadata.dev,
                        metadata.ino,
                        metadata.mtime,
                        metadata.ctime,
                    )
                })
        };
        // A file without metadata does not exist, so it cannot use `@rpath`.
        // Do not open it: a link step can name a library that is not built yet.
        let Some(before) = stamp() else {
            return false;
        };
        let key = (BString::from(path), before);
        if let Some(found) = self
            .macho_rpath
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).copied())
        {
            return found;
        }
        let Some(found) = probe(self.host, &native) else {
            return false;
        };
        if stamp() == Some(key.1)
            && let Ok(mut cache) = self.macho_rpath.lock()
        {
            cache.insert(key, found);
        }
        found
    }

    /// Keep the file kind of each source path that a lookup reads, or stop and
    /// forget them. Turn it on only for a phase that writes no source file and
    /// no directory, so that a kept result stays true for the phase.
    pub(crate) fn set_stat_memo(&self, on: bool) {
        if let Ok(mut memo) = self.stat_memo.lock() {
            *memo = on.then(HashMap::new);
        }
    }

    /// Return the kind of the file at `path` after symbolic links, or `None`
    /// when it has no metadata.
    fn file_kind(&self, path: &[u8]) -> Option<FileKind> {
        let lookup = || {
            self.host
                .metadata(&to_native(path), Follow::Yes)
                .ok()
                .map(|metadata| metadata.kind)
        };
        // `None` when no memo is active, `Some(None)` for a path not read yet.
        let kept = self
            .stat_memo
            .lock()
            .ok()
            .and_then(|memo| memo.as_ref().map(|memo| memo.get(path).copied()));
        match kept {
            None => return lookup(),
            Some(Some(kind)) => return kind,
            Some(None) => {}
        }
        // Read the file without the lock, so other workers do not wait.
        let kind = lookup();
        if let Ok(mut memo) = self.stat_memo.lock()
            && let Some(memo) = memo.as_mut()
        {
            memo.insert(path.into(), kind);
        }
        kind
    }

    /// Return the real path of `dir` without trailing slashes, or `dir` when it
    /// cannot be resolved. Keep the result for this resolve.
    pub(crate) fn canonical_dir(&self, dir: &[u8]) -> BString {
        if let Some(found) = self
            .canonical_dirs
            .lock()
            .ok()
            .and_then(|cache| cache.get(dir).cloned())
        {
            return found;
        }
        let real = self.host.canonicalize(&to_native(dir)).map_or_else(
            |_| BString::from(dir),
            |real| {
                crate::lower::without_trailing_slashes(&wefti_host::path::from_native_cmake(&real))
                    .into()
            },
        );
        if let Ok(mut cache) = self.canonical_dirs.lock() {
            cache.insert(dir.into(), real.clone());
        }
        real
    }

    /// Return the file names that the build creates in each directory for
    /// `config`. `compute` gives them on the first request of this resolve.
    pub(crate) fn build_outputs(
        &self,
        config: &ConfigId,
        compute: impl FnOnce() -> BuildOutputs,
    ) -> Arc<BuildOutputs> {
        if let Some(found) = self
            .build_outputs
            .lock()
            .ok()
            .and_then(|cache| cache.get(config).cloned())
        {
            return found;
        }
        let computed = Arc::new(compute());
        match self.build_outputs.lock() {
            Ok(mut cache) => Arc::clone(cache.entry(config.clone()).or_insert(computed)),
            Err(_) => computed,
        }
    }

    /// Return the implicit link directories of `dir` and `language`. `compute`
    /// gives them on the first request of this resolve.
    pub(crate) fn implicit_link_dirs(
        &self,
        dir: DirId,
        language: &[u8],
        compute: impl FnOnce() -> ImplicitLinkDirs,
    ) -> Arc<ImplicitLinkDirs> {
        let key = (dir, BString::from(language));
        if let Some(found) = self
            .implicit_link_dirs
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).cloned())
        {
            return found;
        }
        // Compute without the lock, so other workers do not wait for the
        // filesystem. Two workers can compute the same equal value.
        let computed = Arc::new(compute());
        match self.implicit_link_dirs.lock() {
            Ok(mut cache) => Arc::clone(cache.entry(key).or_insert(computed)),
            Err(_) => computed,
        }
    }

    pub(crate) fn object_owner(&self, path: &[u8]) -> Option<TargetId> {
        self.objects.get(&Lexical::new(path).normalize()).copied()
    }

    pub(crate) fn is_generated(&self, dir: &Directory, source: &[u8]) -> bool {
        [&dir.source_dir, &dir.binary_dir]
            .into_iter()
            .map(|base| absolute_path(base, source))
            .any(|path| self.generated_in(dir, &path))
    }

    fn generated_in(&self, dir: &Directory, path: &[u8]) -> bool {
        source_flag(dir, path, b"GENERATED")
            || self.generated.get(path).is_some_and(|producers| {
                producers.contains(&dir.binary_dir)
                    || dir.final_policies.is_some_and(|policies| {
                        [PolicyId::new(118), PolicyId::new(163)]
                            .into_iter()
                            .any(|policy| policies.get(policy) == PolicyStatus::New)
                    })
            })
    }

    pub(crate) fn find(&self, dir: &Directory, source: &[u8]) -> Option<BString> {
        let source_path = absolute_path(&dir.source_dir, source);
        let binary_path = absolute_path(&dir.binary_dir, source);
        match self.lookup_ambiguous_record(dir, source, &source_path, &binary_path) {
            AmbiguousMatch::Found(found) => return Some(found),
            AmbiguousMatch::Missing { .. } => return None,
            AmbiguousMatch::None => {}
        }
        self.find_non_ambiguous(dir, source, &source_path, &binary_path)
    }

    fn find_non_ambiguous(
        &self,
        dir: &Directory,
        source: &[u8],
        source_path: &BString,
        binary_path: &BString,
    ) -> Option<BString> {
        // In CMake's `cmMakefile::SourceFileSearchIndex`, a source file
        // registered by its absolute source-tree path before a same-named
        // build-tree path wins for relative (bare) lookups, while explicitly
        // qualified build-tree paths still resolve to `binary_path`.
        if !Lexical::new(source).absolute()
            && source_path != binary_path
            && !self.generated_in(dir, source_path)
            && matches!(
                self.file_kind(source_path),
                Some(FileKind::File | FileKind::Dir)
            )
        {
            let explicit_prop_before =
                dir.source_props
                    .get_full(source_path)
                    .is_some_and(|(src_idx, _, src_props)| {
                        src_props.get(b"\0wefti-source-absolute").is_some()
                            && src_props
                                .get(b"\0wefti-source-binary-alternative")
                                .is_none()
                            && dir
                                .source_props
                                .get_index_of(binary_path)
                                .is_none_or(|bin_idx| src_idx < bin_idx)
                    });
            let binding = self.registered_binding(dir, source_path, binary_path);
            let absolute_target_source_before = self
                .absolute_sources
                .get(&dir.binary_dir)
                .is_some_and(|paths| {
                    paths.get_index_of(source_path).is_some_and(|src_idx| {
                        paths
                            .get_index_of(binary_path)
                            .is_none_or(|bin_idx| src_idx < bin_idx)
                    })
                });
            // The target-only index does not see other registrations. When the
            // directory's source order binds the build tree first (for example a
            // `GENERATED` property set before the target), that order wins, as the
            // first matching `cmSourceFile` of `cmMakefile::GetSource` does.
            if explicit_prop_before
                || binding == Some(Binding::Source)
                || (absolute_target_source_before && binding != Some(Binding::Binary))
            {
                return Some(source_path.clone());
            }
            // `cmSourceFile::FindFullPath` searches an unbound relative source
            // in the source tree first. A build-tree file that another
            // directory generates does not displace it.
            if binding == Some(Binding::Unbound)
                && !generated_at_binary_alternative(dir, source_path, binary_path)
            {
                return Some(source_path.clone());
            }
        }
        if self.generated_in(dir, binary_path)
            || self.objects.contains_key(binary_path)
            || generated_at_binary_alternative(dir, source_path, binary_path)
        {
            return Some(binary_path.clone());
        }
        if let Some(path) = dir
            .source_props
            .get(source_path)
            .and_then(|props| props.get(b"\0wefti-source-location"))
            && (self.generated_in(dir, path)
                || self.objects.contains_key(path)
                || matches!(self.file_kind(path), Some(FileKind::File | FileKind::Dir)))
        {
            return Some(path.clone());
        }
        if self.generated_in(dir, source_path) || self.objects.contains_key(source_path) {
            return Some(source_path.clone());
        }
        [source_path, binary_path]
            .into_iter()
            .find(|path| matches!(self.file_kind(path), Some(FileKind::File | FileKind::Dir)))
            .cloned()
    }

    /// Look up the first registered source matching an extensionless spelling.
    ///
    /// Mirrors CMake's `cmMakefile::GetSource`: searches registered `cmSourceFile`
    /// records in directory creation order and binds to the first match, even if
    /// that record does not exist on disk.
    fn lookup_ambiguous_record(
        &self,
        dir: &Directory,
        source: &[u8],
        source_path: &BString,
        binary_path: &BString,
    ) -> AmbiguousMatch {
        let file_name = Lexical::new(source).filename();
        if !ambiguous_source_names(dir) || known_extension_offset(file_name).is_some() {
            return AmbiguousMatch::None;
        }
        // A relative extensionless name is exact if it exists in the source tree.
        if self.file_kind(source_path) == Some(FileKind::File) {
            return AmbiguousMatch::None;
        }
        let is_abs_lookup = Lexical::new(source).absolute();
        let matches = |candidate: &[u8]| {
            matches_source_name(candidate, source_path)
                || matches_source_name(candidate, binary_path)
        };
        let exists = |path: &[u8]| self.file_kind(path) == Some(FileKind::File);
        let first = self
            .source_records
            .get(&dir.binary_dir)
            .and_then(|records| records.get(file_name))
            .into_iter()
            .flatten()
            .find(|record| match record {
                SourceRecord::Absolute(abs) => matches(abs),
                SourceRecord::Relative(rel) => {
                    matches(&absolute_path(&dir.source_dir, rel))
                        || matches(&absolute_path(&dir.binary_dir, rel))
                }
            });
        if let Some(record) = first {
            return match record {
                SourceRecord::Absolute(abs) => {
                    if self.generated_in(dir, abs) || self.objects.contains_key(abs) || exists(abs)
                    {
                        AmbiguousMatch::Found(abs.clone())
                    } else {
                        AmbiguousMatch::Missing {
                            identity: abs.clone(),
                            display: abs.clone(),
                        }
                    }
                }
                SourceRecord::Relative(rel) => {
                    let rec_src = absolute_path(&dir.source_dir, rel);
                    let rec_bin = absolute_path(&dir.binary_dir, rel);
                    if is_abs_lookup {
                        let target = if matches_source_name(&rec_src, source_path) {
                            rec_src
                        } else {
                            rec_bin
                        };
                        if self.generated_in(dir, &target)
                            || self.objects.contains_key(&target)
                            || exists(&target)
                        {
                            AmbiguousMatch::Found(target)
                        } else {
                            AmbiguousMatch::Missing {
                                identity: target.clone(),
                                display: target,
                            }
                        }
                    } else if self.generated_in(dir, &rec_bin)
                        || self.objects.contains_key(&rec_bin)
                        || generated_at_binary_alternative(dir, &rec_src, &rec_bin)
                    {
                        AmbiguousMatch::Found(rec_bin)
                    } else if self.generated_in(dir, &rec_src)
                        || self.objects.contains_key(&rec_src)
                        || exists(&rec_src)
                    {
                        AmbiguousMatch::Found(rec_src)
                    } else if exists(&rec_bin) {
                        AmbiguousMatch::Found(rec_bin)
                    } else {
                        AmbiguousMatch::Missing {
                            identity: rec_src,
                            display: rel.clone(),
                        }
                    }
                }
            };
        }
        if let Some(found) = self
            .generated
            .keys()
            .find(|path| matches(path) && self.generated_in(dir, path))
        {
            return AmbiguousMatch::Found(found.clone());
        }
        AmbiguousMatch::None
    }

    fn missing_identity(&self, dir: &Directory, source: &[u8]) -> (BString, BString) {
        let source_path = absolute_path(&dir.source_dir, source);
        if Lexical::new(source).absolute() {
            return (source_path.clone(), source_path);
        }
        let binary_path = absolute_path(&dir.binary_dir, source);
        let props = |path: &BString| {
            dir.source_props
                .get_full(path)
                .filter(|(_, _, props)| props.get(b"\0wefti-source-absolute").is_some())
        };
        let recorded = [props(&source_path), props(&binary_path)]
            .into_iter()
            .flatten()
            .min_by_key(|(index, _, _)| *index)
            .map(|(_, path, _)| path)
            .or_else(|| {
                let paths = self.absolute_sources.get(&dir.binary_dir)?;
                [&source_path, &binary_path]
                    .into_iter()
                    .filter_map(|path| Some((paths.get_index_of(path)?, path)))
                    .min_by_key(|(index, _)| *index)
                    .map(|(_, path)| path)
            });
        match recorded {
            Some(path) => (path.clone(), path.clone()),
            None => (source_path, source.into()),
        }
    }

    pub(crate) fn is_directory(&self, path: &[u8]) -> bool {
        self.file_kind(path) == Some(FileKind::Dir)
    }

    pub(crate) fn missing_sources(&self) -> bool {
        !self.missing.borrow().is_empty()
    }

    pub(crate) fn resolve_at(
        &self,
        model: &ProjectModel,
        dir: &Directory,
        source: &BT<BString>,
    ) -> Result<Option<BString>, ResolveError> {
        let source_path = absolute_path(&dir.source_dir, &source.value);
        let binary_path = absolute_path(&dir.binary_dir, &source.value);
        let ambiguous_missing =
            match self.lookup_ambiguous_record(dir, &source.value, &source_path, &binary_path) {
                AmbiguousMatch::Found(found) => return Ok(Some(found)),
                AmbiguousMatch::Missing { identity, display } => Some((identity, display)),
                AmbiguousMatch::None => {
                    if let Some(found) =
                        self.find_non_ambiguous(dir, &source.value, &source_path, &binary_path)
                    {
                        return Ok(Some(found));
                    }
                    None
                }
            };
        const EXTENSIONS: &str = "c C c++ cc cpp cxx cu mpp m M mm ixx cppm ccm cxxm c++m h hh h++ hm hpp hxx in txx f F for f77 f90 f95 f03 hip ispc";
        let policy = PolicyId::new(115);
        let status = dir
            .final_policies
            .map_or(PolicyStatus::New, |policies| policies.get(policy));
        let (identity, display_path) = ambiguous_missing
            .clone()
            .unwrap_or_else(|| self.missing_identity(dir, &source.value));
        let mut body: BString = [b"Cannot find source file:\n  ", display_path.as_slice()]
            .concat()
            .into();
        if status != PolicyStatus::New {
            let extensions = EXTENSIONS.split_ascii_whitespace();
            if ambiguous_missing.is_none() {
                for base in [&dir.source_dir, &dir.binary_dir] {
                    let path = absolute_path(base, &source.value);
                    for extension in extensions.clone() {
                        let candidate: BString = [path.as_slice(), b".", extension.as_bytes()]
                            .concat()
                            .into();
                        if self.generated_in(dir, &candidate)
                            || self.file_kind(&candidate) == Some(FileKind::File)
                        {
                            let warning_key = (dir.binary_dir.clone(), identity);
                            if status == PolicyStatus::Warn
                                && self
                                    .extension_warnings
                                    .borrow_mut()
                                    .insert(warning_key.clone())
                            {
                                let warning = Diagnostic {
                                    annotations: None,
                                    kind: MessageKind::AuthorWarning,
                                    effect: Effect::None,
                                    category: Some(DiagCategory::Policy),
                                    policy: Some(policy),
                                    location: generation_source_location(Location::Backtrace(
                                        source.backtrace.clone(),
                                    )),
                                    body: format!("Policy CMP0115 is not set: Source file extensions must be explicit.  Run \"cmake --help-policy CMP0115\" for policy details.  Use the cmake_policy command to set the policy and suppress this warning.\nFile:\n  {candidate}").into(),
                                };
                                let rendered = render(
                                    &warning,
                                    &RenderOptions {
                                        relative_base: Some(
                                            model.dir(DirId::ROOT).source_dir.clone(),
                                        ),
                                        ..RenderOptions::default()
                                    },
                                );
                                if let Some(events) = self.buffered_events {
                                    events.push(DiagEvent::ExtensionWarning {
                                        key: warning_key,
                                        bytes: rendered,
                                    });
                                } else {
                                    self.host.write_out(Stream::Stderr, &rendered);
                                }
                            }
                            return Ok(Some(candidate));
                        }
                    }
                }
            }
            body.extend_from_slice(b"\nTried extensions");
            for extension in extensions {
                body.extend_from_slice(b" .");
                body.extend_from_slice(extension.as_bytes());
            }
        }
        if source.value == "FILE_SET" {
            body.extend_from_slice(
                b"\nHint: the FILE_SET keyword may only appear after a visibility specifier or another FILE_SET within the target_sources() command.",
            );
        }
        if !self.collect_source_errors {
            return Err(ResolveError::Message(body));
        }
        let missing_key = (dir.binary_dir.clone(), identity);
        if self.missing.borrow_mut().insert(missing_key.clone()) {
            let frames: Vec<_> = source
                .backtrace
                .frames()
                .take_while(|frame| Some(*frame) != dir.backtrace.top())
                .collect();
            let trace = frames
                .into_iter()
                .rev()
                .fold(Backtrace::default(), |trace, frame| {
                    trace.push(frame.clone())
                });
            let rendered = render_diagnostic(
                Some(model.dir(DirId::ROOT).source_dir.clone()),
                MessageKind::Error,
                Location::Backtrace(trace),
                body,
            );
            if let Some(events) = self.buffered_events {
                events.push(DiagEvent::Missing {
                    key: missing_key,
                    bytes: rendered,
                });
            } else {
                self.host.write_out(Stream::Stderr, &rendered);
            }
        }
        Ok(None)
    }

    pub(crate) fn emit_file_set_warning(
        &self,
        model: &ProjectModel,
        policy: PolicyId,
        target: &wefti_model::Target,
        body: &BString,
        occurrence: usize,
    ) {
        let key = (target.dir, target.name.clone(), body.clone(), occurrence);
        if !self.file_set_warnings.borrow_mut().insert(key.clone()) {
            return;
        }
        let Some(rendered) =
            crate::pipeline::render_policy_warning(model, policy, target, &body.to_string())
        else {
            return;
        };
        if let Some(events) = self.buffered_events {
            events.push(DiagEvent::FileSetWarning {
                key,
                bytes: rendered,
            });
        } else {
            self.host.write_out(Stream::Stderr, &rendered);
        }
    }

    pub(crate) fn emit(
        &self,
        model: &ProjectModel,
        kind: MessageKind,
        location: Location,
        body: BString,
    ) {
        self.emit_with_base(
            Some(model.dir(DirId::ROOT).source_dir.clone()),
            kind,
            location,
            body,
        );
    }

    /// Write a warning once, even when evaluation repeats for each configuration.
    pub(crate) fn warn_once(
        &self,
        model: &ProjectModel,
        kind: MessageKind,
        policy: Option<wefti_diag::PolicyId>,
        location: Location,
        body: BString,
    ) {
        if let Some(text) = self.render_once(model, kind, policy, location, body) {
            self.emit_rendered_warning_once(text);
        }
    }

    pub(crate) fn emit_rendered_warning_once(&self, text: BString) {
        if let Some(events) = self.buffered_events {
            events.push(DiagEvent::WarningOnce(text));
        } else {
            self.host.write_out(Stream::Stderr, &text);
        }
    }

    /// Render a warning, or return `None` when this run already reported the same text.
    pub(crate) fn render_once(
        &self,
        model: &ProjectModel,
        kind: MessageKind,
        policy: Option<wefti_diag::PolicyId>,
        location: Location,
        body: BString,
    ) -> Option<BString> {
        let options = RenderOptions {
            relative_base: Some(model.dir(DirId::ROOT).source_dir.clone()),
            ..RenderOptions::default()
        };
        let diagnostic = Diagnostic {
            annotations: None,
            kind,
            effect: Effect::None,
            category: policy.map(|_| wefti_diag::DiagCategory::Policy),
            policy,
            location: generation_source_location(location),
            body,
        };
        let text = render(&diagnostic, &options);
        self.warnings
            .borrow_mut()
            .insert(text.clone())
            .then_some(text)
    }

    fn emit_with_base(
        &self,
        relative_base: Option<BString>,
        kind: MessageKind,
        location: Location,
        body: BString,
    ) {
        let rendered = render_diagnostic(relative_base, kind, location, body);
        self.host.write_out(Stream::Stderr, &rendered);
    }

    pub(crate) fn target_error(
        &self,
        model: &ProjectModel,
        target: &Target,
        body: BString,
    ) -> ResolveError {
        self.emit(
            model,
            MessageKind::Error,
            Location::Backtrace(target.backtrace.clone()),
            body.clone(),
        );
        ResolveError::Reported(body)
    }
}

pub(crate) fn assign_file_set_source_groups(
    model: &ProjectModel,
    target: &Target,
    facts: &mut ResolvedTarget,
) {
    let Some(ide) = &mut facts.ide else {
        return;
    };
    for source in &mut ide.sources {
        let Some(name) = &source.file_set else {
            continue;
        };
        if let Some(group) = target
            .file_sets
            .iter()
            .filter_map(|&id| model.file_set(id))
            .find(|set| &set.name == name)
            .and_then(|set| {
                set.props
                    .get(b"SOURCE_GROUP")
                    .or_else(|| set.props.get(b"\0source_group_file_set"))
            })
        {
            source.group.clone_from(group);
        }
    }
}

pub(crate) fn validate_object_sources(
    model: &ProjectModel,
    paths: &SourcePaths<'_>,
    usage: &mut UsageResolver<'_>,
    target: &Target,
    facts: &ResolvedTarget,
    inputs: &TargetInputs,
    ctx: &EvalContext,
) -> Result<(), ResolveError> {
    if target.kind != TargetKind::ObjectLibrary {
        return Ok(());
    }
    let dir = model.dir(target.dir);
    let mut invalid = inputs
        .sources
        .iter()
        .filter(|source| {
            let extension = Lexical::new(source).stem_extension(true).1;
            (extension.eq_ignore_ascii_case(b".def") || extension.eq_ignore_ascii_case(b".idl"))
                && !external_object(dir, source)
                && !properties(dir, source)
                    .get(b"HEADER_FILE_ONLY")
                    .is_some_and(|value| truth::is_on(value))
                && !facts
                    .compile_units
                    .iter()
                    .any(|unit| unit.source.value == **source)
        })
        .collect::<IndexSet<_>>();
    if invalid.is_empty() {
        return Ok(());
    }
    for (_, set, _) in usage.source_file_sets(facts.id, ctx)? {
        if set.kind == FileSetKind::Headers
            && let Some(owner) = model.target(set.target)
        {
            let owner_dir = model.dir(owner.dir);
            for file in usage.file_set_target_sources(set, ctx)? {
                if let Some(path) = paths.find(owner_dir, &file.value) {
                    invalid.shift_remove(&path);
                }
            }
        }
    }
    if invalid.is_empty() {
        return Ok(());
    }
    let mut body = BString::from(format!("OBJECT library \"{}\" contains:", target.name));
    for source in invalid {
        body.extend_from_slice(b"\n  ");
        body.extend_from_slice(Lexical::new(source).filename());
    }
    body.extend_from_slice(b"\nbut may contain only sources that compile, header files, and other files that would not affect linking of a normal library.");
    Err(paths.target_error(model, target, body))
}

pub(crate) fn external_object(dir: &Directory, path: &BString) -> bool {
    source_flag(dir, path, b"EXTERNAL_OBJECT")
        || matches!(Lexical::new(path).stem_extension(true).1, b".o" | b".obj")
}

#[derive(Clone, Copy)]
pub(crate) struct SourceProperties<'a> {
    source_dir: &'a BString,
    path: Option<&'a PropertyMap>,
    relative: Option<&'a PropertyMap>,
    stem: Option<&'a PropertyMap>,
    stem_relative: Option<&'a PropertyMap>,
}

impl<'a> SourceProperties<'a> {
    pub(crate) fn is_empty(self) -> bool {
        self.path.is_none()
            && self.relative.is_none()
            && self.stem.is_none()
            && self.stem_relative.is_none()
    }

    pub(crate) fn get(self, name: &[u8]) -> Option<&'a BString> {
        self.path
            .and_then(|props| props.get(name))
            .or_else(|| self.relative.and_then(|props| props.get(name)))
            .or_else(|| self.stem.and_then(|props| props.get(name)))
            .or_else(|| self.stem_relative.and_then(|props| props.get(name)))
    }

    pub(crate) fn tracked_entries(self, name: &[u8]) -> Vec<BT<BString>> {
        let props = self
            .path
            .filter(|props| props.get(name).is_some())
            .or_else(|| self.relative.filter(|props| props.get(name).is_some()))
            .or_else(|| self.stem.filter(|props| props.get(name).is_some()))
            .or_else(|| self.stem_relative.filter(|props| props.get(name).is_some()));
        props.map_or_else(Vec::new, |props| property_entries(props, name))
    }
}

fn property_entries(props: &PropertyMap, name: &[u8]) -> Vec<BT<BString>> {
    if let Some(entries) = props.tracked_entries(name) {
        entries.to_vec()
    } else if let Some(value) = props.get(name) {
        vec![BT::new(value.clone(), Backtrace::default())]
    } else {
        Vec::new()
    }
}

fn bind_ambiguous_properties(model: &ProjectModel, host: &dyn Host, index: &mut SourceIndex<'_>) {
    let exists = |path: &[u8]| {
        host.metadata(&to_native(path), Follow::Yes)
            .is_ok_and(|metadata| metadata.kind == FileKind::File)
    };
    for (_, dir) in model.dirs().filter(|(_, dir)| ambiguous_source_names(dir)) {
        let records = index.source_records.get(&dir.binary_dir);
        let mut dir_bindings = IndexMap::new();
        for prop_key in dir.source_props.keys() {
            let filename = Lexical::new(prop_key).filename();
            if filename.is_empty()
                || known_extension_offset(filename).is_some()
                || dir.generated_sources.contains(prop_key)
                || exists(prop_key)
            {
                continue;
            }
            let matched_record = records
                .and_then(|map| map.get(filename))
                .into_iter()
                .flatten()
                .find_map(|record| match record {
                    SourceRecord::Absolute(abs) => {
                        (abs != prop_key && matches_source_name(abs, prop_key)).then(|| abs.clone())
                    }
                    SourceRecord::Relative(rel) => {
                        let rec_src = absolute_path(&dir.source_dir, rel);
                        if rec_src != *prop_key && matches_source_name(&rec_src, prop_key) {
                            return Some(rec_src);
                        }
                        let rec_bin = absolute_path(&dir.binary_dir, rel);
                        (rec_bin != *prop_key && matches_source_name(&rec_bin, prop_key))
                            .then_some(rec_bin)
                    }
                });
            let concrete = matched_record.or_else(|| {
                KNOWN_EXTENSIONS.iter().find_map(|&ext| {
                    let candidate: BString = [prop_key.as_slice(), b".", ext].concat().into();
                    (dir.generated_sources.contains(&candidate) || exists(&candidate))
                        .then_some(candidate)
                })
            });
            if let Some(concrete) = concrete {
                dir_bindings
                    .entry(concrete)
                    .or_insert_with(|| prop_key.clone());
            }
        }
        if !dir_bindings.is_empty() {
            index
                .ambiguous_prop_bindings
                .insert(dir.binary_dir.clone(), dir_bindings);
        }
    }
}

pub(crate) fn properties<'a>(dir: &'a Directory, source: &BString) -> SourceProperties<'a> {
    let relative = |path: &[u8]| {
        let binary = Lexical::new(&dir.binary_dir);
        let source = Lexical::new(path);
        if !binary.prefix(source) {
            return None;
        }
        // A property may use the relative name of a source in the build tree.
        let relative = source.relative(binary)?;
        dir.source_props
            .get(&absolute_path(&dir.source_dir, &relative))
    };
    SourceProperties {
        source_dir: &dir.source_dir,
        path: dir.source_props.get(source),
        relative: relative(source),
        stem: None,
        stem_relative: None,
    }
}

fn source_flag(dir: &Directory, source: &[u8], property: &[u8]) -> bool {
    dir.source_props
        .get(source)
        .and_then(|props| props.get(property))
        .is_some_and(|value| truth::is_on(value))
}

fn generated_at_binary_alternative(dir: &Directory, source: &[u8], binary: &BString) -> bool {
    dir.source_props.get(source).is_some_and(|props| {
        props.get(b"\0wefti-source-binary-alternative") == Some(binary)
            && props
                .get(b"GENERATED")
                .is_some_and(|value| truth::is_on(value))
    })
}

pub(crate) fn absolute_path(base: &[u8], path: &[u8]) -> BString {
    Lexical::new(&Lexical::new(base).append(path)).normalize()
}

pub(crate) fn custom_object_name(
    model: &ProjectModel,
    dir: DirId,
    source: &[u8],
) -> Result<BString, crate::ResolveError> {
    object_property(model, dir, source, b"OBJECT_NAME", None)
}

pub(crate) fn install_object_name(
    model: &ProjectModel,
    dir: DirId,
    source: &[u8],
    config: &ConfigId,
) -> Result<BString, ResolveError> {
    object_property(model, dir, source, b"INSTALL_OBJECT_NAME", Some(config))
}

fn object_property(
    model: &ProjectModel,
    dir: DirId,
    source: &[u8],
    property: &[u8],
    config: Option<&ConfigId>,
) -> Result<BString, ResolveError> {
    let properties = properties(model.dir(dir), &source.into());
    let Some(raw) = properties.get(property) else {
        return Ok(BString::default());
    };
    let mut usage = crate::usage::UsageResolver::new(model);
    let ctx = EvalContext {
        config: config.cloned().unwrap_or_default(),
        site: EvalSite {
            property: Some(property.into()),
            ..EvalSite::default()
        },
        ..EvalContext::default()
    };
    let ast = parse(raw).map_err(wefti_genex::GenexError::without_location)?;
    let (name, flags) = evaluate(&ast, &ctx, &mut usage.host(dir))
        .map_err(wefti_genex::GenexError::without_location)?;
    let path = Lexical::new(&name);
    let reason = if flags.head_sensitive
        || flags.link_language_sensitive
        || (config.is_none() && flags.context_sensitive)
    {
        format!(
            "contains a context-sensitive condition which is not supported ({}).",
            raw
        )
    } else if path.absolute() || !path.root_name().is_empty() {
        format!("resolves to an absolute path which is not supported:\n  {name}")
    } else if path.components().any(|part| part == b"..") {
        format!("contains an invalid component ({name}).")
    } else {
        return Ok(name);
    };
    Err(crate::ResolveError::Message(
        format!(
            "The \"{}\" property for\n  {}\n{reason}",
            BString::from(property),
            BString::from(source)
        )
        .into(),
    ))
}

fn render_diagnostic(
    relative_base: Option<BString>,
    kind: MessageKind,
    location: Location,
    body: BString,
) -> BString {
    let options = RenderOptions {
        relative_base,
        ..RenderOptions::default()
    };
    let diagnostic = Diagnostic {
        annotations: None,
        kind,
        effect: Effect::None,
        category: None,
        policy: None,
        location: generation_source_location(location),
        body,
    };
    render(&diagnostic, &options)
}

pub(crate) fn generation_source_location(location: Location) -> Location {
    match location {
        Location::Backtrace(trace) => {
            let frames: Vec<_> = trace
                .frames()
                .enumerate()
                .filter(|(index, frame)| *index == 0 || frame.kind != FrameKind::ModuleInclude)
                .map(|(_, frame)| frame)
                .collect();
            Location::Backtrace(
                frames
                    .into_iter()
                    .rev()
                    .fold(Backtrace::default(), |trace, frame| {
                        trace.push(frame.clone())
                    }),
            )
        }
        other => other,
    }
}

#[cfg(test)]
#[test]
fn source_record_matches_stem_only_under_compatible_policies()
-> Result<(), Box<dyn std::error::Error>> {
    use wefti_model::TargetOrigin;

    let host = wefti_host::PureHost::new(to_native(b"/src"), to_native(b"/bin/cmake"));
    for path in [
        b"/build/ordered.cxx".as_slice(),
        b"/src/ordered.cxx",
        b"/src/registered.cxx",
        b"/src/unregistered.cxx",
        b"/src/exact",
        b"/src/exact.cxx",
    ] {
        host.seed_file(&to_native(path), b"")?;
    }
    let mut model = ProjectModel::default();
    let dir = model.dir_mut(DirId::ROOT);
    dir.source_dir = "/src".into();
    dir.binary_dir = "/build".into();
    let mut policies = wefti_diag::PolicyMap::default();
    policies.set(PolicyId::new(115), PolicyStatus::New)?;
    dir.source_props
        .entry("/build/ordered.cxx".into())
        .or_default();
    dir.source_props
        .entry("/src/ordered.cxx".into())
        .or_default();
    dir.final_policies = Some(policies);
    let mut target = Target::new(
        "target".into(),
        TargetKind::ObjectLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target.sources.push(BT::new(
        "registered.cxx;registered;exact.cxx".into(),
        Default::default(),
    ));
    model.add_target(target)?;
    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    let dir = model.dir(DirId::ROOT);
    assert_eq!(
        paths.find(dir, b"registered"),
        paths.find(dir, b"registered.cxx")
    );
    assert_eq!(
        paths.find(dir, b"ordered"),
        Some("/build/ordered.cxx".into())
    );
    assert_eq!(paths.find(dir, b"unregistered"), None);
    assert_eq!(paths.find(dir, b"exact"), Some("/src/exact".into()));
    let mut strict = dir.clone();
    policies.set(PolicyId::new(187), PolicyStatus::New)?;
    strict.final_policies = Some(policies);
    assert_eq!(paths.find(&strict, b"registered"), None);
    assert_eq!(
        paths.find(&strict, b"registered.cxx"),
        Some("/src/registered.cxx".into())
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn extensionless_lookup_uses_directory_registration_order_and_binds_missing_first_record()
-> Result<(), Box<dyn std::error::Error>> {
    use wefti_model::TargetOrigin;

    let host = wefti_host::PureHost::new(to_native(b"/src"), to_native(b"/bin/cmake"));
    for path in [
        b"/src/foo.cxx".as_slice(),
        b"/src/foo.c",
        b"/src/missing.cxx",
        b"/build/gen.cxx",
        b"/src/gen.c",
    ] {
        host.seed_file(&to_native(path), b"")?;
    }

    let mut model = ProjectModel::default();
    let dir = model.dir_mut(DirId::ROOT);
    dir.source_dir = "/src".into();
    dir.binary_dir = "/build".into();
    let mut policies = wefti_diag::PolicyMap::default();
    policies.set(PolicyId::new(115), PolicyStatus::New)?;
    dir.final_policies = Some(policies);

    // Registration order mirrors:
    //   add_executable(a foo.cxx)
    //   set_source_files_properties(foo.c PROPERTIES ...)
    //   set_source_files_properties(missing.c PROPERTIES ...)
    //   add_executable(b missing.cxx)
    //   add_executable(c gen.cxx)
    //   set_source_files_properties(gen.c PROPERTIES ...)
    dir.props.set(
        b"\0wefti-source-order".as_slice().into(),
        b"Rfoo.cxx\0Rfoo.c\0Rmissing.c\0Rmissing.cxx\0Rgen.cxx\0Rgen.c\0"
            .as_slice()
            .into(),
    );
    dir.source_props
        .entry("/src/foo.c".into())
        .or_default()
        .set(
            b"\0wefti-source-binary-alternative".as_slice().into(),
            "/build/foo.c".into(),
        );
    dir.source_props
        .entry("/src/missing.c".into())
        .or_default()
        .set(
            b"\0wefti-source-binary-alternative".as_slice().into(),
            "/build/missing.c".into(),
        );
    dir.source_props
        .entry("/src/gen.c".into())
        .or_default()
        .set(
            b"\0wefti-source-binary-alternative".as_slice().into(),
            "/build/gen.c".into(),
        );

    let mut target = Target::new(
        "target".into(),
        TargetKind::ObjectLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Default::default(),
        Default::default(),
    );
    target.sources.push(BT::new(
        "foo.cxx;missing.cxx;gen.cxx".into(),
        Default::default(),
    ));
    model.add_target(target)?;

    let mut paths = SourcePaths::new(&host);
    paths.set_collect_source_errors(false);
    paths.index_source_records(&model);
    let dir = model.dir(DirId::ROOT);

    // 1. Target source registered before source_props wins over later source_props.
    assert_eq!(paths.find(dir, b"foo"), Some("/src/foo.cxx".into()));

    // 2. Relative target source existing only in binary dir wins over later source_props.
    assert_eq!(paths.find(dir, b"gen"), Some("/build/gen.cxx".into()));

    // 3. First matching registered record (`missing.c`) is NOT skipped even when absent on disk,
    //    and resolve_at reports `missing.c` rather than falling through to `missing.cxx`.
    assert_eq!(paths.find(dir, b"missing"), None);
    let err = paths
        .resolve_at(&model, dir, &BT::new("missing".into(), Default::default()))
        .unwrap_err();
    assert!(
        err.to_string().contains("missing.c"),
        "expected missing.c diagnostic, got: {err}"
    );

    // Even under CMP0115 OLD, the bound missing record is reported instead of resolving missing.cxx.
    let mut old_dir = dir.clone();
    let mut old_policies = wefti_diag::PolicyMap::default();
    old_policies.set(PolicyId::new(115), PolicyStatus::Old)?;
    old_dir.final_policies = Some(old_policies);
    let err = paths
        .resolve_at(
            &model,
            &old_dir,
            &BT::new("missing".into(), Default::default()),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("missing.c"),
        "expected missing.c diagnostic under CMP0115 OLD, got: {err}"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn normalize_include_path_strips_trailing_slash_and_keeps_roots() {
    assert_eq!(
        normalize_include_path(b"/src/third_party/pocketfft/"),
        "/src/third_party/pocketfft"
    );
    assert_eq!(normalize_include_path(b"/"), "/");
    assert_eq!(normalize_include_path(b"C:/"), "C:/");
}

#[cfg(test)]
#[test]
fn relative_generated_source_prefers_binary_dir_unless_source_record_is_absolute()
-> Result<(), Box<dyn std::error::Error>> {
    let host = wefti_host::PureHost::default();
    host.seed_file(std::path::Path::new("/src/shared.hh"), b"// source copy\n")?;
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model.mark_generated(DirId::ROOT, "/build/shared.hh".into());
    // Non-absolute property record on `/src/shared.hh` must NOT shadow `/build/shared.hh`.
    model
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/shared.hh".into())
        .or_default()
        .set("HEADER_FILE_ONLY".into(), "ON".into());
    let mut paths = SourcePaths::new(&host);
    paths.index_generated(&model, &ConfigId::default())?;
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"shared.hh"),
        Some(BString::from("/build/shared.hh"))
    );

    // An explicitly bound absolute source record recorded before the generated output wins.
    let mut model2 = ProjectModel::default();
    model2.set_root_dirs("/src".into(), "/build".into());
    model2
        .dir_mut(DirId::ROOT)
        .source_props
        .entry("/src/shared.hh".into())
        .or_default()
        .set("\0wefti-source-absolute".into(), "1".into());
    model2.mark_generated(DirId::ROOT, "/build/shared.hh".into());
    let mut paths2 = SourcePaths::new(&host);
    paths2.index_generated(&model2, &ConfigId::default())?;
    assert_eq!(
        paths2.find(model2.dir(DirId::ROOT), b"shared.hh"),
        Some(BString::from("/src/shared.hh"))
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn macho_rpath_probe_runs_once_for_each_file_of_a_resolve() -> Result<(), Box<dyn std::error::Error>>
{
    use std::cell::Cell;

    let host = wefti_host::PureHost::default();
    host.seed_file(std::path::Path::new("/lib/libA.dylib"), b"A")?;
    host.seed_file(std::path::Path::new("/lib/libB.dylib"), b"B")?;
    host.seed_file(std::path::Path::new("/lib/libC.dylib"), b"C")?;
    let paths = SourcePaths::new(&host);
    let calls = Cell::new(0);
    let probe = |_: &dyn Host, path: &std::path::Path| {
        calls.set(calls.get() + 1);
        // `libC.dylib` stands for a file that the probe cannot read.
        (!path.ends_with("libC.dylib")).then(|| path.ends_with("libA.dylib"))
    };
    for _ in 0..3 {
        assert!(paths.macho_uses_rpath(b"/lib/libA.dylib", probe));
        assert!(!paths.macho_uses_rpath(b"/lib/libB.dylib", probe));
    }
    assert_eq!(calls.get(), 2);
    // A file without metadata does not exist and is not opened.
    assert!(!paths.macho_uses_rpath(b"/lib/missing.dylib", probe));
    assert!(!paths.macho_uses_rpath(b"/lib/missing.dylib", probe));
    assert_eq!(calls.get(), 2);
    // A failed read is probed again each time.
    assert!(!paths.macho_uses_rpath(b"/lib/libC.dylib", probe));
    assert!(!paths.macho_uses_rpath(b"/lib/libC.dylib", probe));
    assert_eq!(calls.get(), 4);
    // A changed file has a new stamp and is probed again.
    host.seed_file(std::path::Path::new("/lib/libA.dylib"), b"A changed")?;
    assert!(paths.macho_uses_rpath(b"/lib/libA.dylib", probe));
    assert_eq!(calls.get(), 5);
    Ok(())
}

#[cfg(test)]
#[test]
fn object_index_records_its_configuration_until_the_source_records_change() {
    let host = wefti_host::PureHost::default();
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let mut paths = SourcePaths::new(&host);
    let debug = ConfigId("Debug".into());
    assert_eq!(paths.objects_config(), None);
    paths.index_objects(&model, &debug);
    assert_eq!(paths.objects_config(), Some(&debug));
    paths.index_source_records(&model);
    assert_eq!(paths.objects_config(), None);
    assert!(!paths.has_header_only());
    paths.mark_header_only(DirId::ROOT, "/src/a.h".into());
    assert!(paths.has_header_only());
}

/// The walk of the source order list that [`SourceOrder`] replaces. Tests use
/// it as the reference result.
#[cfg(test)]
fn source_order_walk(order: &[u8], source_path: &[u8], binary_path: &[u8]) -> Binding {
    for entry in order.split(|&byte| byte == 0) {
        if let Some((b'A', path)) = entry.split_first()
            && !path.is_empty()
        {
            let normalized = Lexical::new(path).normalize();
            if normalized == source_path {
                return Binding::Source;
            }
            if normalized == binary_path {
                return Binding::Binary;
            }
        }
    }
    Binding::Unbound
}

#[cfg(test)]
#[test]
fn source_order_index_matches_the_order_walk() {
    let orders: &[&[u8]] = &[
        b"",
        b"Rfoo.c\0A/build/foo.c\0",
        b"A/build/foo.c\0Rfoo.c\0",
        b"A/build//foo.c\0A/src/./foo.c\0",
        b"A/src/./foo.c\0A/build//foo.c\0",
        b"Rsub/../foo.c\0A/build/foo.c\0",
        b"R/build/foo.c\0A/src/foo.c\0",
        b"R/build/foo.c\0A/build/foo.c\0Rfoo.c\0",
        b"\0\0A\0R\0Xfoo.c\0Rfoo.c",
        b"A/build/foo.c\0Rfoo.c\0A/build/foo.c\0Rfoo.c\0",
        b"Rbar.c\0A/build/bar.c\0Rfoo.c\0",
        b"A/build/bar.c\0A/src/bar.c\0A/build/foo.c\0",
    ];
    let paths: &[&[u8]] = &[
        b"/src/foo.c",
        b"/build/foo.c",
        b"/src/bar.c",
        b"/build/bar.c",
        b"/elsewhere/foo.c",
    ];
    for order in orders {
        let index = SourceOrder::new(order);
        for source in paths {
            for binary in paths {
                assert_eq!(
                    index.binding(source, binary),
                    source_order_walk(order, source, binary),
                    "order {:?}, source {:?}, binary {:?}",
                    BString::from(*order),
                    BString::from(*source),
                    BString::from(*binary),
                );
            }
        }
    }
    // CMake 4.5.1 binds a relative source to the first absolute registration
    // of either path, so an earlier `R` entry does not make the source tree win.
    let relative_then_binary = SourceOrder::new(b"Rfoo.c\0A/build/foo.c\0");
    assert_eq!(
        relative_then_binary.binding(b"/src/foo.c", b"/build/foo.c"),
        Binding::Binary
    );
    let source_then_binary = SourceOrder::new(b"A/src/foo.c\0Rfoo.c\0A/build/foo.c\0");
    assert_eq!(
        source_then_binary.binding(b"/src/foo.c", b"/build/foo.c"),
        Binding::Source
    );
    let binary_then_source = SourceOrder::new(b"A/build/foo.c\0Rfoo.c\0A/src/foo.c\0");
    assert_eq!(
        binary_then_source.binding(b"/src/foo.c", b"/build/foo.c"),
        Binding::Binary
    );
    let relative_only = SourceOrder::new(b"Rfoo.c\0");
    assert_eq!(
        relative_only.binding(b"/src/foo.c", b"/build/foo.c"),
        Binding::Unbound
    );
    // An `R` entry that names the binary path does not stand for it.
    let relative_binary = SourceOrder::new(b"R/build/foo.c\0A/src/foo.c\0");
    assert_eq!(
        relative_binary.binding(b"/src/foo.c", b"/build/foo.c"),
        Binding::Source
    );
}

#[cfg(test)]
#[test]
fn source_order_lookup_uses_the_index_only_while_the_order_is_unchanged() {
    let host = wefti_host::PureHost::default();
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model.dir_mut(DirId::ROOT).props.set(
        SOURCE_ORDER.into(),
        b"A/src/foo.c\0A/build/foo.c\0".as_slice().into(),
    );
    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    assert_eq!(paths.source_order.len(), 1);
    let dir = model.dir(DirId::ROOT);
    assert_eq!(
        paths.registered_binding(dir, b"/src/foo.c", b"/build/foo.c"),
        Some(Binding::Source)
    );

    // A directory whose order list differs from the indexed one gets its own
    // index for the call.
    let mut changed = dir.clone();
    changed.props.set(
        SOURCE_ORDER.into(),
        b"A/build/foo.c\0A/src/foo.c\0".as_slice().into(),
    );
    assert_eq!(
        paths.registered_binding(&changed, b"/src/foo.c", b"/build/foo.c"),
        Some(Binding::Binary)
    );

    // A directory without an order list registers nothing.
    let mut empty = dir.clone();
    empty.props.unset(SOURCE_ORDER);
    assert_eq!(
        paths.registered_binding(&empty, b"/src/foo.c", b"/build/foo.c"),
        None
    );

    // The index accepts the directory it was made from and an equal copy at
    // another address.
    let index = paths.source_order.get(&dir.binary_dir);
    let order_of = |dir: &Directory| dir.props.get(SOURCE_ORDER).cloned().unwrap_or_default();
    let same = dir.props.get(SOURCE_ORDER);
    assert!(same.is_some_and(|order| index.is_some_and(|index| index.is_for(order))));
    let copy = dir.clone();
    assert!(index.is_some_and(|index| index.is_for(&order_of(&copy))));
}

#[cfg(test)]
#[test]
fn relative_source_binds_to_a_later_generated_build_tree_path()
-> Result<(), Box<dyn std::error::Error>> {
    let host = wefti_host::PureHost::new(to_native(b"/src"), to_native(b"/bin/cmake"));
    host.seed_file(&to_native(b"/src/intern/shared.hh"), b"")?;
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let dir = model.dir_mut(DirId::ROOT);
    // add_library(lib intern/shared.hh)
    // set_source_files_properties(${CMAKE_CURRENT_BINARY_DIR}/intern/shared.hh
    //   PROPERTIES GENERATED TRUE)
    // add_library(shaders intern/shared.hh)
    dir.props.set(
        SOURCE_ORDER.into(),
        b"Rintern/shared.hh\0A/build/intern/shared.hh\0Rintern/shared.hh\0"
            .as_slice()
            .into(),
    );
    dir.source_props
        .entry("/build/intern/shared.hh".into())
        .or_default()
        .set("GENERATED".into(), "TRUE".into());
    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"intern/shared.hh"),
        Some("/build/intern/shared.hh".into())
    );

    // An absolute source-tree registration before the build-tree one keeps
    // the source tree.
    let dir = model.dir_mut(DirId::ROOT);
    dir.props.set(
        SOURCE_ORDER.into(),
        b"A/src/intern/shared.hh\0Rintern/shared.hh\0A/build/intern/shared.hh\0"
            .as_slice()
            .into(),
    );
    dir.source_props
        .shift_insert(0, "/src/intern/shared.hh".into(), PropertyMap::default());
    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"intern/shared.hh"),
        Some("/src/intern/shared.hh".into())
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn earlier_generated_build_tree_registration_wins_over_a_later_absolute_target_source()
-> Result<(), Box<dyn std::error::Error>> {
    use wefti_model::{Target, TargetKind, TargetOrigin};

    let host = wefti_host::PureHost::new(to_native(b"/src"), to_native(b"/bin/cmake"));
    host.seed_file(&to_native(b"/src/intern/shared.hh"), b"")?;
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let mut policies = wefti_diag::PolicyMap::default();
    policies.set(PolicyId::new(163), PolicyStatus::New)?;
    let root = model.dir_mut(DirId::ROOT);
    root.final_policies = Some(policies);
    // set_source_files_properties(${CMAKE_CURRENT_BINARY_DIR}/intern/shared.hh
    //   PROPERTIES GENERATED TRUE)
    // add_library(lib ${CMAKE_CURRENT_SOURCE_DIR}/intern/shared.hh intern/shared.hh)
    root.props.set(
        SOURCE_ORDER.into(),
        b"A/build/intern/shared.hh\0A/src/intern/shared.hh\0Rintern/shared.hh\0"
            .as_slice()
            .into(),
    );
    root.source_props
        .entry("/build/intern/shared.hh".into())
        .or_default()
        .set("GENERATED".into(), "TRUE".into());
    let mut target = Target::new(
        "lib".into(),
        TargetKind::StaticLibrary,
        TargetOrigin::Normal,
        DirId::ROOT,
        Backtrace::default(),
        Default::default(),
    );
    for source in ["/src/intern/shared.hh", "intern/shared.hh"] {
        target
            .sources
            .push(BT::new(source.into(), Backtrace::default()));
    }
    model.add_target(target)?;

    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"intern/shared.hh"),
        Some("/build/intern/shared.hh".into())
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn unbound_relative_source_keeps_the_source_tree_over_another_directorys_output()
-> Result<(), Box<dyn std::error::Error>> {
    use wefti_model::{CustomCommand, CustomCommandKind};

    let host = wefti_host::PureHost::new(to_native(b"/src"), to_native(b"/bin/cmake"));
    host.seed_file(&to_native(b"/src/intern/shared.hh"), b"")?;
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let mut policies = wefti_diag::PolicyMap::default();
    policies.set(PolicyId::new(163), PolicyStatus::New)?;
    let root = model.dir_mut(DirId::ROOT);
    root.final_policies = Some(policies);
    // add_library(lib intern/shared.hh)
    root.props.set(
        SOURCE_ORDER.into(),
        b"Rintern/shared.hh\0".as_slice().into(),
    );
    // A subdirectory generates a file of the same name in the top build tree.
    let sub = model.add_directory(
        DirId::ROOT,
        "/src/sub".into(),
        "/build/sub".into(),
        Backtrace::default(),
    )?;
    let mut command = CustomCommand::new(
        sub,
        CustomCommandKind::Output,
        Backtrace::default(),
        policies,
    );
    command.outputs = vec![BT::new(
        "/build/intern/shared.hh".into(),
        Backtrace::default(),
    )];
    model.add_command(command)?;
    model.mark_generated(sub, "/build/intern/shared.hh".into());

    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    paths.index_generated(&model, &ConfigId::default())?;
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"intern/shared.hh"),
        Some("/src/intern/shared.hh".into()),
        "CMP0163 NEW does not let another directory's output displace a local source"
    );

    // A local build-tree registration that marks the file GENERATED binds it.
    let root = model.dir_mut(DirId::ROOT);
    root.props.set(
        SOURCE_ORDER.into(),
        b"Rintern/shared.hh\0A/build/intern/shared.hh\0"
            .as_slice()
            .into(),
    );
    root.source_props
        .entry("/build/intern/shared.hh".into())
        .or_default()
        .set("GENERATED".into(), "TRUE".into());
    let mut paths = SourcePaths::new(&host);
    paths.index_source_records(&model);
    paths.index_generated(&model, &ConfigId::default())?;
    assert_eq!(
        paths.find(model.dir(DirId::ROOT), b"intern/shared.hh"),
        Some("/build/intern/shared.hh".into())
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn implicit_link_directories_resolve_once_for_each_directory_and_language()
-> Result<(), Box<dyn std::error::Error>> {
    use std::cell::Cell;

    let host = wefti_host::PureHost::default();
    host.create_dir_all(std::path::Path::new("/sdk/usr/lib"))?;
    let paths = SourcePaths::new(&host);
    assert_eq!(paths.canonical_dir(b"/sdk/usr/lib/"), "/sdk/usr/lib");
    // The resolve keeps the first result, so a later change does not cost a
    // second walk of the path.
    host.remove_dir_all(std::path::Path::new("/sdk"))?;
    assert_eq!(paths.canonical_dir(b"/sdk/usr/lib/"), "/sdk/usr/lib");

    let computed = Cell::new(0);
    let compute = || {
        computed.set(computed.get() + 1);
        (
            IndexSet::from_iter([BString::from("/lib")]),
            IndexSet::from_iter([BString::from("/usr/lib")]),
        )
    };
    let first = paths.implicit_link_dirs(DirId::ROOT, b"C", compute);
    let second = paths.implicit_link_dirs(DirId::ROOT, b"C", compute);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(computed.get(), 1);
    paths.implicit_link_dirs(DirId::ROOT, b"CXX", compute);
    assert_eq!(computed.get(), 2);
    Ok(())
}

#[cfg(test)]
#[test]
fn stat_memo_keeps_source_lookups_only_while_it_is_on() -> Result<(), Box<dyn std::error::Error>> {
    let host = wefti_host::PureHost::default();
    host.seed_file(std::path::Path::new("/src/a.c"), b"")?;
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    let paths = SourcePaths::new(&host);
    let dir = model.dir(DirId::ROOT);
    paths.set_stat_memo(true);
    assert_eq!(paths.find(dir, b"a.c"), Some(BString::from("/src/a.c")));
    assert_eq!(paths.find(dir, b"b.c"), None);
    // The memo answers from the first lookups, without the filesystem.
    host.remove_file(std::path::Path::new("/src/a.c"))?;
    host.seed_file(std::path::Path::new("/src/b.c"), b"")?;
    assert_eq!(paths.find(dir, b"a.c"), Some(BString::from("/src/a.c")));
    assert_eq!(paths.find(dir, b"b.c"), None);
    // Without the memo, each lookup reads the filesystem again.
    paths.set_stat_memo(false);
    assert_eq!(paths.find(dir, b"a.c"), None);
    assert_eq!(paths.find(dir, b"b.c"), Some(BString::from("/src/b.c")));
    Ok(())
}

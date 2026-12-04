//! Domain digests of the final configure state for a generation skip (F0).
//!
//! After a configure, [`Interp::compute_generation_digests`] digests the state that
//! the generator reads, split in five domains. The unit archive keeps the digests of
//! the configure that it describes. A later configure compares its digests with
//! them in [`Interp::can_skip_generation`].

use std::io::ErrorKind;
use std::path::Path;

use wefti_base::BString;
use wefti_host::{FileKind, Host, ReadRange, path};
use wefti_model::{
    BT, CustomCommand, DirId, Directory, InstallRule, LinkItem, ProjectModel, SourceGroupDef,
    TargetBinding, TestEntry, UsageProps,
};

use super::JournalDigest;
use super::archive::{ArchiveError, Reader, Writer};
use super::effects::{CacheRecord, pack_policies};
use super::setup::target_keys;
use super::trace::JournalHasher;
use crate::Interp;

/// Prefix of the `file(GENERATE)` request ledger in the global properties.
const FILE_GENERATE_PREFIX: &[u8] = b"_WEFTI_FILE_GENERATE_";

/// Most `file(GENERATE)` requests that the digest examines. A ledger with more
/// requests makes the `file(GENERATE)` domain volatile.
pub const MAX_FILEGEN_REQUESTS: usize = 1 << 16;

/// Largest `file(GENERATE)` `INPUT` file that the digest reads.
const MAX_FILEGEN_INPUT_BYTES: u64 = 16 << 20;

/// Most entries of the File API query directory or of one client query directory
/// that the digest examines.
const MAX_QUERY_ENTRIES: usize = 4096;

/// Largest File API query file that the digest reads.
const MAX_QUERY_FILE_BYTES: u64 = 1 << 20;

/// Direct link interface properties. The model keeps the origin of each entry
/// apart from the property value.
const DIRECT_LINK_PROPERTIES: [&[u8]; 2] = [
    b"INTERFACE_LINK_LIBRARIES_DIRECT",
    b"INTERFACE_LINK_LIBRARIES_DIRECT_EXCLUDE",
];

/// Domain-split digests of the final configure state for F0 generation skip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationDomainDigests {
    /// Targets, directories (without their listfiles), global properties (without
    /// the `file(GENERATE)` ledger), source properties, tests, installs, exports,
    /// custom commands.
    pub build: [u8; 32],
    /// The listfiles of each directory: the inputs of the rule that runs the
    /// configure again (`RERUN_CMAKE`) and of the File API `cmakeFiles` reply.
    pub rerun: [u8; 32],
    /// Generator name, platform, toolset, configurations, toolchain cache entries,
    /// File API query set, and the Wefti executable.
    pub generator: [u8; 32],
    /// Cache entries digest (`CMakeCache.txt`).
    pub cache: [u8; 32],
    /// `_WEFTI_FILE_GENERATE_*` ledger digest.
    pub filegen: [u8; 32],
    /// Whether any `file(GENERATE)` request references a target generator expression
    /// (`$<TARGET_...>`).
    pub filegen_has_target_genex: bool,
    /// Whether the `filegen` digest cannot hold all inputs of the `file(GENERATE)`
    /// requests: an `INPUT` file that only the generation can name (a path with a
    /// generator expression), an `INPUT` file that the digest cannot read, or a
    /// malformed ledger. The `filegen` digest holds the content of each other `INPUT`
    /// file.
    pub filegen_volatile: bool,
    /// Whether the `generator` digest cannot hold the File API query set: a query
    /// file that the digest cannot read, a query file above the size limit, or too
    /// many query entries.
    pub generator_volatile: bool,
}

impl GenerationDomainDigests {
    pub(super) fn write(&self, out: &mut Writer) {
        out.digest(&self.build);
        out.digest(&self.rerun);
        out.digest(&self.generator);
        out.digest(&self.cache);
        out.digest(&self.filegen);
        out.bool(self.filegen_has_target_genex);
        out.bool(self.filegen_volatile);
        out.bool(self.generator_volatile);
    }

    pub(super) fn read(input: &mut Reader<'_>) -> Result<Self, ArchiveError> {
        Ok(Self {
            build: input.digest()?,
            rerun: input.digest()?,
            generator: input.digest()?,
            cache: input.digest()?,
            filegen: input.digest()?,
            filegen_has_target_genex: input.bool()?,
            filegen_volatile: input.bool()?,
            generator_volatile: input.bool()?,
        })
    }
}

/// What the generator must do after an incremental configure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationSkipDecision {
    /// Run the complete generation.
    Full,
    /// No domain changed: skip the generation.
    SkipAll,
    /// Only the `file(GENERATE)` ledger changed, and no request references a target
    /// generator expression: write the `file(GENERATE)` outputs only.
    FileGenerateOnly,
}

fn sorted_props(hash: &mut JournalHasher, tag: u8, props: &wefti_model::PropertyMap) {
    let mut names = props.names();
    names.sort_unstable();
    hash.usize(tag, names.len());
    for name in names {
        hash.field(tag, &name);
        hash.opt_bytes(tag, props.get(&name).map(|value| value.as_slice()));
    }
}

/// Add a list of values with their backtraces.
fn hash_bt_list(hash: &mut JournalHasher, tag: u8, entries: &[BT<BString>]) {
    hash.usize(tag, entries.len());
    for entry in entries {
        hash.field(tag, &entry.value);
        hash.backtrace(tag, &entry.backtrace);
    }
}

/// Add a byte-string list.
fn hash_strings<'a>(
    hash: &mut JournalHasher,
    tag: u8,
    items: impl ExactSizeIterator<Item = &'a BString>,
) {
    hash.usize(tag, items.len());
    for item in items {
        hash.field(tag, item);
    }
}

fn hash_usage(hash: &mut JournalHasher, tag: u8, usage: &UsageProps) {
    let UsageProps {
        fields,
        link_libraries,
        interface_link_libraries,
    } = usage;
    hash.usize(tag, fields.len());
    for (field, entries) in fields {
        hash.debug_stream(tag, field);
        hash_bt_list(hash, tag, entries);
    }
    for items in [link_libraries, interface_link_libraries] {
        let Some(items) = items else {
            hash.u8(tag, 0);
            continue;
        };
        hash.u8(tag, 1);
        hash.usize(tag, items.len());
        for item in items {
            let LinkItem {
                text,
                lookup_dir,
                opens_lookup_scope,
                closes_lookup_scope,
                scope,
            } = item;
            hash.field(tag, &text.value);
            hash.backtrace(tag, &text.backtrace);
            hash.usize(tag, lookup_dir.index());
            hash.bool(tag, *opens_lookup_scope);
            hash.bool(tag, *closes_lookup_scope);
            hash.debug_stream(tag, scope);
        }
    }
}

/// Add the source group tree in depth-first creation order.
fn hash_source_groups(hash: &mut JournalHasher, tag: u8, groups: &[SourceGroupDef]) {
    let mut stack: Vec<&[SourceGroupDef]> = vec![groups];
    while let Some(level) = stack.pop() {
        let Some((group, rest)) = level.split_first() else {
            hash.u8(tag, 0);
            continue;
        };
        stack.push(rest);
        let SourceGroupDef {
            name,
            regex,
            files,
            children,
        } = group;
        hash.u8(tag, 1);
        hash.field(tag, name);
        hash.opt_bytes(tag, regex.as_ref().map(|regex| regex.as_slice()));
        hash_strings(hash, tag, files.iter());
        stack.push(children);
    }
}

fn hash_directory(hash: &mut JournalHasher, project: &ProjectModel, id: DirId, dir: &Directory) {
    let Directory {
        parent,
        children,
        install_position,
        source_dir,
        binary_dir,
        backtrace,
        props,
        usage,
        define_flags,
        source_groups,
        source_props,
        generated_sources,
        exclude_from_all,
        listfiles: _,
        final_policies,
        targets,
        local_targets,
        tests,
        discoveries,
        vars,
    } = dir;
    hash.usize(2, id.index());
    hash.usize(
        3,
        parent.map_or(0, |parent| parent.index().saturating_add(1)),
    );
    hash.usize(3, children.len());
    for child in children {
        hash.usize(3, child.index());
    }
    hash.usize(3, *install_position);
    hash.field(4, source_dir);
    hash.field(5, binary_dir);
    hash.backtrace(6, backtrace);
    sorted_props(hash, 7, props);
    hash_usage(hash, 8, usage);
    hash.field(9, define_flags);
    hash_source_groups(hash, 10, source_groups);
    let mut sources: Vec<_> = source_props.iter().collect();
    sources.sort_unstable_by(|a, b| a.0.cmp(b.0));
    for (source, props) in sources {
        hash.field(11, source);
        sorted_props(hash, 12, props);
    }
    hash_strings(hash, 13, generated_sources.iter());
    hash.bool(14, *exclude_from_all);
    match final_policies {
        None => hash.u8(16, 0),
        Some(policies) => hash.field(16, &pack_policies(policies)),
    }
    hash.usize(17, targets.len());
    for target in targets {
        hash.usize(17, target.index());
    }
    hash.usize(18, local_targets.len());
    for (name, binding) in local_targets {
        hash.field(18, name);
        let (kind, target) = match binding {
            TargetBinding::Target(target) => (1, target),
            TargetBinding::Alias(target) => (2, target),
        };
        hash.u8(18, kind);
        hash.usize(18, target.index());
    }
    hash.usize(19, tests.len());
    for (name, test) in tests {
        hash.field(19, name);
        hash.usize(19, test.index());
    }
    hash.usize(20, discoveries.len());
    for test in discoveries {
        hash.usize(20, test.index());
    }
    // The digest of the visible variables. It uses cached shard digests, so most
    // directories need no merged map.
    hash.field(21, &vars.visible_digest());
    for rule in project.directory_rules(id) {
        hash.field(23, rule);
        if let Some(props) = project.custom_rule(id, rule) {
            sorted_props(hash, 24, props);
        }
    }
}

fn hash_command(hash: &mut JournalHasher, command: &CustomCommand) {
    let CustomCommand {
        dir,
        kind,
        backtrace,
        policies,
        outputs,
        byproducts,
        depends,
        main_dependency,
        command_lines,
        working_directory,
        comment,
        depfile,
        job_pool,
        implicit_depends,
        verbatim,
        uses_terminal,
        command_expand_lists,
        job_server_aware,
        codegen,
    } = command;
    hash.usize(30, dir.index());
    hash.debug_stream(30, kind);
    hash.backtrace(30, backtrace);
    hash.field(30, &pack_policies(policies));
    hash_bt_list(hash, 30, outputs);
    hash_bt_list(hash, 30, byproducts);
    hash_bt_list(hash, 30, depends);
    hash.opt_bytes(30, main_dependency.as_ref().map(|value| value.as_slice()));
    hash.usize(30, command_lines.len());
    for line in command_lines {
        hash_strings(hash, 30, line.iter());
    }
    for value in [working_directory, comment, depfile, job_pool] {
        hash.opt_bytes(30, value.as_ref().map(|value| value.as_slice()));
    }
    hash.usize(30, implicit_depends.len());
    for (language, file) in implicit_depends {
        hash.field(30, language);
        hash.field(30, file);
    }
    for flag in [
        verbatim,
        uses_terminal,
        command_expand_lists,
        job_server_aware,
        codegen,
    ] {
        hash.bool(30, *flag);
    }
}

fn hash_test(hash: &mut JournalHasher, test: &TestEntry) {
    let TestEntry {
        name,
        dir,
        backtrace,
        command,
        configurations,
        working_directory,
        command_expand_lists,
        old_style,
        policies,
        props,
        build_depends,
        kind,
    } = test;
    hash.field(34, name);
    hash.usize(34, dir.index());
    hash.backtrace(34, backtrace);
    hash_strings(hash, 34, command.iter());
    hash_strings(hash, 34, configurations.iter());
    hash.opt_bytes(34, working_directory.as_ref().map(|value| value.as_slice()));
    hash.bool(34, *command_expand_lists);
    hash.bool(34, *old_style);
    hash.field(34, &pack_policies(policies));
    sorted_props(hash, 34, props);
    hash_bt_list(hash, 34, build_depends);
    hash.debug_stream(34, kind);
}

fn hash_install(hash: &mut JournalHasher, rule: &InstallRule) {
    let InstallRule {
        dir,
        backtrace,
        kind,
        options,
    } = rule;
    hash.usize(35, dir.index());
    hash.backtrace(35, backtrace);
    hash.debug_stream(35, kind);
    hash.debug_stream(35, options);
}

/// Digest of the listfiles of each directory, in directory order.
pub(super) fn rerun_digest(project: &ProjectModel) -> [u8; 32] {
    let mut hash = JournalHasher::new(b"f0-rerun");
    for (id, dir) in project.dirs() {
        hash.usize(1, id.index());
        hash_strings(&mut hash, 2, dir.listfiles.iter());
    }
    *hash.finish().as_bytes()
}

pub(super) fn build_digest(project: &ProjectModel) -> [u8; 32] {
    build_layout(project, Some(target_keys(project).digest()))
}

fn build_layout(project: &ProjectModel, targets: Option<JournalDigest>) -> [u8; 32] {
    let mut hash = JournalHasher::new(b"f0-build");
    if let Some(targets) = targets {
        hash.field(1, targets.as_bytes());
    } else {
        for (name, binding) in project.global_target_bindings() {
            hash.field(1, name);
            hash.debug_stream(1, &binding);
        }
    }
    // The target keys hold the joined value of each direct link property, but not the
    // origin of each entry, which the generator reports.
    for (id, target) in project.targets() {
        for (tag, name) in DIRECT_LINK_PROPERTIES.iter().enumerate() {
            if let Some(entries) = target.direct_link_entries(name) {
                hash.usize(47, id.index());
                hash.usize(48, tag);
                hash.debug_stream(49, &entries);
            }
        }
    }
    for (id, dir) in project.dirs() {
        hash_directory(&mut hash, project, id, dir);
    }
    let global = &project.global;
    let mut names = global.props.names();
    names.sort_unstable();
    for name in names {
        if name.starts_with(FILE_GENERATE_PREFIX) {
            continue;
        }
        hash.field(25, &name);
        hash.opt_bytes(26, global.props.get(&name).map(|value| value.as_slice()));
    }
    hash.debug_stream(27, &global.defined_props);
    hash.debug_stream(28, &global.instrumentation);
    for (id, command) in project.commands() {
        hash.usize(29, id.index());
        hash_command(&mut hash, command);
    }
    for (_, target) in project.targets() {
        for id in &target.file_sets {
            hash.usize(31, id.index());
            if let Some(set) = project.file_set(*id) {
                hash.debug_stream(32, set);
            }
            hash.debug_stream(46, &project.file_set_rule_dir(*id));
        }
    }
    for (id, dir) in project.dirs() {
        for test in dir.tests.values().chain(&dir.discoveries) {
            hash.usize(33, id.index());
            if let Some(entry) = project.test(*test) {
                hash_test(&mut hash, entry);
            }
        }
    }
    hash.usize(35, project.installs.len());
    for rule in &project.installs {
        hash_install(&mut hash, rule);
    }
    hash.debug_stream(36, &project.runtime_dependency_installs);
    hash.debug_stream(37, &project.unnamed_runtime_dependencies);
    hash.debug_stream(38, &project.install_props);
    hash.debug_stream(39, &project.exports);
    hash.debug_stream(40, &project.build_exports);
    hash.debug_stream(41, &project.export_xcframeworks);
    hash.debug_stream(42, &project.export_dependencies);
    hash.debug_stream(43, &project.package_lookups);
    hash.debug_stream(44, &project.glob_checks);
    hash.debug_stream(45, &project.property_prints);
    *hash.finish().as_bytes()
}

fn cache_digest(project: &ProjectModel, filter: impl Fn(&[u8]) -> bool) -> [u8; 32] {
    let mut entries: Vec<_> = project
        .cache
        .iter()
        .filter(|(name, _)| filter(name))
        .collect();
    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut hash = JournalHasher::new(b"f0-cache");
    hash.usize(1, entries.len());
    for (name, entry) in entries {
        hash.field(2, name);
        hash.field(3, CacheRecord::digest_of(entry).as_bytes());
    }
    *hash.finish().as_bytes()
}

/// What [`hash_filegen_inputs`] found in the `INPUT` files.
#[derive(Default)]
struct FilegenInputs {
    /// The digest cannot hold each `INPUT` file.
    volatile: bool,
    /// An `INPUT` file holds a target generator expression.
    target_genex: bool,
}

/// `true` when `bytes` holds a target generator expression (`$<TARGET...`).
fn holds_target_genex(bytes: &[u8]) -> bool {
    bytes
        .windows(b"$<TARGET".len())
        .any(|window| window == b"$<TARGET")
}

/// `true` when the ledger property `name` holds an argument of a request
/// (`_WEFTI_FILE_GENERATE_<n>_ARG<k>`).
fn is_filegen_argument(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(FILE_GENERATE_PREFIX) else {
        return false;
    };
    let digits = |bytes: &[u8]| !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit);
    rest.iter()
        .position(|byte| *byte == b'_')
        .and_then(|at| Some((rest.get(..at)?, rest.get(at + 1..)?)))
        .is_some_and(|(request, field)| {
            digits(request) && field.strip_prefix(b"ARG").is_some_and(digits)
        })
}

/// Add the content of the `INPUT` file of each `file(GENERATE)` request to `hash`.
fn hash_filegen_inputs(
    project: &ProjectModel,
    host: Option<&dyn Host>,
    hash: &mut JournalHasher,
) -> FilegenInputs {
    let mut found = FilegenInputs::default();
    let props = &project.global.props;
    let get = |key: String| props.get(key.as_bytes());
    let count = match get(format!(
        "{}COUNT",
        String::from_utf8_lossy(FILE_GENERATE_PREFIX)
    )) {
        None => 0,
        Some(count) => match std::str::from_utf8(count)
            .ok()
            .and_then(|count| count.parse::<usize>().ok())
        {
            Some(count) if count <= MAX_FILEGEN_REQUESTS => count,
            _ => {
                found.volatile = true;
                return found;
            }
        },
    };
    let dirs: Vec<&[u8]> = project
        .dirs()
        .map(|(_, dir)| dir.source_dir.as_slice())
        .collect();
    for request in 0..count {
        let section = format!("_WEFTI_FILE_GENERATE_{request}");
        // Each recorded request has an argument count. A missing one is a ledger
        // that the generation cannot read as the digest does.
        if get(format!("{section}_ARGC")).is_none() {
            found.volatile = true;
            return found;
        }
        if get(format!("{section}_ARG2")).map(|kind| kind.as_slice()) != Some(b"INPUT") {
            continue;
        }
        let Some(input) = get(format!("{section}_ARG3")) else {
            found.volatile = true;
            return found;
        };
        let Some(host) = host.filter(|_| !input.windows(2).any(|pair| pair == b"$<")) else {
            found.volatile = true;
            return found;
        };
        let native = path::to_native(input);
        let file = if native.is_absolute() {
            native
        } else {
            let directory = get(format!("{section}_DIRECTORY"))
                .and_then(|index| std::str::from_utf8(index).ok()?.parse::<usize>().ok());
            let new = get(format!("{section}_CMP0070")).map(|v| v.as_slice()) == Some(b"New");
            match (new, directory.and_then(|index| dirs.get(index))) {
                (true, Some(source)) => path::to_native(source).join(native),
                (true, None) => {
                    found.volatile = true;
                    return found;
                }
                (false, _) => host.initial_cwd().join(native),
            }
        };
        hash.usize(3, request);
        match host.read(
            &file,
            ReadRange::All {
                limit: MAX_FILEGEN_INPUT_BYTES,
            },
        ) {
            Ok(bytes) => {
                found.target_genex |= holds_target_genex(&bytes);
                hash.field(4, JournalDigest::hash(&bytes).as_bytes());
            }
            Err(error) if error.kind == ErrorKind::NotFound => hash.u8(4, 0),
            // A file above the size limit or a file that the host cannot read can
            // change without a change of the digest.
            Err(_) => found.volatile = true,
        }
    }
    found
}

/// Add a File API query file to `hash`. Return `false` when the digest cannot hold
/// the file.
fn hash_query_file(host: &dyn Host, file: &Path, hash: &mut JournalHasher) -> bool {
    match host.read(
        file,
        ReadRange::All {
            limit: MAX_QUERY_FILE_BYTES,
        },
    ) {
        Ok(bytes) => {
            hash.field(8, JournalDigest::hash(&bytes).as_bytes());
            true
        }
        Err(_) => false,
    }
}

/// Add the File API query set under `query` to `hash`: the name and type of each
/// entry, the content of each query file, and the entries and files of each client
/// query directory. Return `false` when the digest cannot hold the query set.
fn hash_query_set(host: &dyn Host, query: &Path, hash: &mut JournalHasher) -> bool {
    let kind_tag = |kind| match kind {
        FileKind::File => 1_u8,
        FileKind::Dir => 2,
        FileKind::Symlink => 3,
        FileKind::Other => 4,
    };
    let mut entries = match host.read_dir(query) {
        Ok(entries) => entries,
        Err(error) if error.kind == ErrorKind::NotFound => {
            hash.u8(6, 0);
            return true;
        }
        Err(_) => return false,
    };
    if entries.len() > MAX_QUERY_ENTRIES {
        return false;
    }
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    hash.usize(6, entries.len());
    for entry in entries {
        hash.field(7, &entry.name);
        hash.u8(7, kind_tag(entry.kind));
        let child = query.join(path::to_native(&entry.name));
        match entry.kind {
            FileKind::File => {
                if !hash_query_file(host, &child, hash) {
                    return false;
                }
            }
            FileKind::Dir if entry.name.starts_with(b"client-") => {
                let Ok(mut files) = host.read_dir(&child) else {
                    return false;
                };
                if files.len() > MAX_QUERY_ENTRIES {
                    return false;
                }
                files.sort_unstable_by(|left, right| left.name.cmp(&right.name));
                hash.usize(9, files.len());
                for file in files {
                    hash.field(10, &file.name);
                    hash.u8(10, kind_tag(file.kind));
                    match file.kind {
                        FileKind::File => {
                            let path = child.join(path::to_native(&file.name));
                            if !hash_query_file(host, &path, hash) {
                                return false;
                            }
                        }
                        FileKind::Dir => {}
                        // A link can point anywhere: the digest cannot follow it.
                        FileKind::Symlink | FileKind::Other => return false,
                    }
                }
            }
            FileKind::Dir => {}
            FileKind::Symlink | FileKind::Other => return false,
        }
    }
    true
}

impl Interp {
    /// Hash the generation inputs shared by all targets, for partial resolution.
    ///
    /// Return `None` if a variable read can run a command callback.
    #[must_use]
    pub fn leaf_generation_layout(&self) -> Option<[u8; 32]> {
        self.hooks
            .watches
            .is_empty()
            .then(|| build_layout(&self.project, None))
    }

    /// Domain-split digests of the final configure state. Compute them after
    /// configure and compare them with [`Self::previous_generation_digests`].
    #[must_use]
    pub fn compute_generation_digests(&self) -> GenerationDomainDigests {
        let project: &ProjectModel = &self.project;
        let mut generator = JournalHasher::new(b"f0-generator");
        generator.debug_stream(1, &project.generator);
        generator.debug_stream(2, &project.generator_spec);
        generator.debug_stream(3, project.languages());
        generator.field(
            4,
            &cache_digest(project, |name| name.starts_with(b"CMAKE_")),
        );
        generator.field(
            5,
            self.replay
                .executable
                .map_or([0_u8; 32], |digest| *digest.as_bytes())
                .as_slice(),
        );
        let query = path::to_native(&project.dir(wefti_model::DirId::ROOT).binary_dir)
            .join(".cmake/api/v1/query");
        let base_host = self.replay.base_host();
        let host: &dyn Host = base_host
            .as_deref()
            .unwrap_or_else(|| self.config.host.as_ref());
        let generator_volatile = !hash_query_set(host, &query, &mut generator);
        let mut filegen = JournalHasher::new(b"f0-filegen");
        let mut names = project.global.props.names();
        names.sort_unstable();
        let mut has_target_genex = false;
        for name in names {
            if !name.starts_with(FILE_GENERATE_PREFIX) {
                continue;
            }
            let value = project.global.props.get(&name);
            // A `TARGET` option evaluates the request in the context of a target.
            has_target_genex |= value.is_some_and(|value| {
                holds_target_genex(value)
                    || (value.as_slice() == b"TARGET" && is_filegen_argument(&name))
            });
            filegen.field(1, &name);
            filegen.opt_bytes(2, value.map(|value| value.as_slice()));
        }
        let inputs = hash_filegen_inputs(project, Some(host), &mut filegen);
        GenerationDomainDigests {
            build: build_digest(project),
            rerun: rerun_digest(project),
            generator: *generator.finish().as_bytes(),
            cache: cache_digest(project, |_| true),
            filegen: *filegen.finish().as_bytes(),
            filegen_has_target_genex: has_target_genex || inputs.target_genex,
            filegen_volatile: inputs.volatile,
            generator_volatile,
        }
    }

    /// The generation digests that the replay manifest of the previous configure
    /// keeps, if the last incremental configure read one.
    #[must_use]
    pub fn previous_generation_digests(&self) -> Option<&GenerationDomainDigests> {
        self.replay.previous_generation.as_ref()
    }

    /// Decide whether the generation after the last incremental configure can be
    /// skipped.
    ///
    /// Soundness preconditions for [`GenerationSkipDecision::SkipAll`] and
    /// [`GenerationSkipDecision::FileGenerateOnly`]: the last configure was an
    /// incremental configure that succeeded with a unit archive, the archive of the
    /// previous configure held generation digests, setup allowed replay, no shadow
    /// check failed, the generator digest holds the whole File API query set, and the
    /// build, rerun, generator, and cache domains equal the previous ones. A changed cache
    /// gives [`GenerationSkipDecision::Full`], because the File API cache reply and
    /// the generate-time cache reads depend on it. `FileGenerateOnly` also needs that
    /// no `file(GENERATE)` request references a target generator expression.
    #[must_use]
    pub fn can_skip_generation(&self) -> GenerationSkipDecision {
        let Some(previous) = self.replay.previous_generation.as_ref() else {
            return GenerationSkipDecision::Full;
        };
        if !self.replay.generation_ready
            || self.replay.setup_miss_reason().is_some()
            || !self.replay.shadow_failures.is_empty()
        {
            return GenerationSkipDecision::Full;
        }
        let current = self.compute_generation_digests();
        if current.generator_volatile
            || previous.build != current.build
            || previous.rerun != current.rerun
            || previous.generator != current.generator
            || previous.cache != current.cache
        {
            return GenerationSkipDecision::Full;
        }
        if previous.filegen == current.filegen && !current.filegen_volatile {
            return GenerationSkipDecision::SkipAll;
        }
        if current.filegen_has_target_genex || previous.filegen_has_target_genex {
            GenerationSkipDecision::Full
        } else {
            GenerationSkipDecision::FileGenerateOnly
        }
    }
}

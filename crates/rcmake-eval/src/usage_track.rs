//! Opt-in usage tracking for `rcmake unused`.
//!
//! The tracker is active only when [`Services::track_usage`](crate::Services) is
//! `true`. It records two kinds of data:
//!
//! - one [`PackageEffectRecord`] for each `find_package()` call in a project listfile;
//! - the variables, commands, and targets that project listfiles refer to.
//!
//! A project listfile is a file below the top-level source directory and not below
//! the top-level build directory. Every collection has a fixed limit, so a very large
//! project cannot make the tracker use unbounded memory. A collection that reached
//! its limit sets a `truncated` flag.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};

use rcmake_base::BString;
use rcmake_expr::ExpandedArg;
use rcmake_model::{DirId, TargetId, TargetOrigin, UsageField};
use rcmake_syntax::Argument;

use crate::{Cx, Interp, VarOp};

/// Maximum number of names in each project reference set.
pub const MAX_USAGE_NAMES: usize = 65_536;
/// Maximum number of package records.
pub const MAX_PACKAGE_RECORDS: usize = 4_096;
/// Maximum number of names in each set of one package record.
pub const MAX_PACKAGE_NAMES: usize = 4_096;
/// Maximum number of recorded project-local variable writes.
pub const MAX_LOCAL_WRITES: usize = 65_536;
/// Maximum number of recorded project listfiles.
pub const MAX_PROJECT_FILES: usize = 16_384;

/// The listfile position of a recorded event.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct UsageSite {
    /// Absolute listfile path with forward slashes.
    pub file: BString,
    /// One-based line number, or `0` when unknown.
    pub line: u32,
}

/// The effects of one `find_package()` call in a project listfile.
///
/// Nested calls (for example `find_dependency()` in a package configuration file)
/// do not get a record. Their effects belong to the record of the outer call.
#[derive(Clone, Debug, Default)]
pub struct PackageEffectRecord {
    /// Package name as written in the call.
    pub name: BString,
    /// Position of the `find_package()` call.
    pub call_site: UsageSite,
    /// Whether the call was `REQUIRED`, directly or through
    /// `CMAKE_REQUIRE_FIND_PACKAGE_<name>`.
    pub required: bool,
    /// Whether `<name>_FOUND` was true after the call.
    pub found: bool,
    /// Targets that the call created, including targets of nested calls.
    pub created_targets: BTreeSet<TargetId>,
    /// Alias names that the call created.
    pub created_aliases: BTreeSet<BString>,
    /// Normal and cache variables that the call set, without bookkeeping names
    /// such as `<name>_FOUND`, `<name>_DIR`, `*_VERSION*`, and `CMAKE_*`.
    pub created_vars: BTreeSet<BString>,
    /// Functions and macros that the call defined (lowercase names).
    pub created_callables: BTreeSet<BString>,
    /// Whether the call changed state that other code can use without a reference
    /// to the package (for example `CMAKE_MODULE_PATH` or a directory property).
    pub has_side_effects: bool,
    /// One short description for each side effect.
    pub side_effect_reasons: Vec<BString>,
    /// Created variables that later code read. This includes `*_FOUND` results
    /// that a project listfile read.
    pub read_created_vars: BTreeSet<BString>,
    /// Created functions and macros that later code called (lowercase names).
    pub called_created_callables: BTreeSet<BString>,
    /// Whether a set of this record reached [`MAX_PACKAGE_NAMES`].
    pub truncated: bool,
}

impl PackageEffectRecord {
    /// Return whether a later read of a created variable or a later call of a
    /// created command was recorded.
    #[must_use]
    pub fn has_recorded_use(&self) -> bool {
        !self.read_created_vars.is_empty() || !self.called_created_callables.is_empty()
    }
}

/// One `set(<name> <value>...)` call in a project listfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalVarWrite {
    /// Variable name.
    pub name: BString,
    /// Position of the `set()` call.
    pub site: UsageSite,
    /// Whether any code read the variable after this write.
    pub read: bool,
}

/// All usage data of one evaluation.
#[derive(Clone, Debug, Default)]
pub struct UsageSnapshot {
    /// Records of `find_package()` calls in project listfiles, in call order.
    pub packages: Vec<PackageEffectRecord>,
    /// Variables that project listfiles read outside `find_package()` calls.
    pub read_vars: BTreeSet<BString>,
    /// Functions and macros that project listfiles called (lowercase names).
    pub called_callables: BTreeSet<BString>,
    /// Targets that project listfiles referred to by name.
    pub referenced_targets: BTreeSet<TargetId>,
    /// Target and alias names that project listfiles referred to.
    pub referenced_target_names: BTreeSet<BString>,
    /// Project-local `set()` writes, in evaluation order.
    pub local_var_writes: Vec<LocalVarWrite>,
    /// Project listfiles with a nested variable reference such as `${${name}}`,
    /// or with `cmake_language(EVAL CODE ...)`.
    pub files_with_dynamic_var_reads: BTreeSet<BString>,
    /// Project listfiles that ran.
    pub project_files: BTreeSet<BString>,
    /// Whether a project reference set or list reached its limit.
    pub truncated: bool,
}

/// Directory state that a package call can change, counted before the call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct DirectoryCounts {
    fields: [usize; 6],
    links: usize,
    define_flags: usize,
}

const DIRECTORY_FIELDS: [UsageField; 6] = [
    UsageField::IncludeDirectories,
    UsageField::CompileDefinitions,
    UsageField::CompileOptions,
    UsageField::LinkOptions,
    UsageField::LinkDirectories,
    UsageField::PrecompileHeaders,
];

/// Model counts before the outermost project `find_package()` call.
struct OpenRecord {
    record: PackageEffectRecord,
    dir: DirId,
    targets: usize,
    global_names: usize,
    local_names: usize,
    tests: usize,
    installs: usize,
    exports: usize,
    build_exports: usize,
    directory: DirectoryCounts,
    cmake_before: BTreeMap<BString, Option<BString>>,
    found_vars: BTreeSet<BString>,
}

struct PackageFrame {
    name: BString,
    listfile_depth: usize,
    open: Option<Box<OpenRecord>>,
}

#[derive(Clone, Copy)]
struct Watch {
    record: usize,
    project_only: bool,
}

/// Mutable tracker state. The interpreter holds it behind a mutex because reads
/// arrive through shared references.
#[derive(Default)]
pub(crate) struct UsageTracker {
    snapshot: UsageSnapshot,
    frames: Vec<PackageFrame>,
    watched_vars: HashMap<BString, Vec<Watch>>,
    watched_callables: HashMap<BString, Vec<usize>>,
    pending_writes: HashMap<BString, Vec<usize>>,
}

/// Shared tracker slot of an interpreter.
pub(crate) type UsageSlot = Option<Box<Mutex<UsageTracker>>>;

/// Create the tracker slot for the requested services.
pub(crate) fn new_slot(track_usage: bool) -> UsageSlot {
    track_usage.then(|| Box::new(Mutex::new(UsageTracker::default())))
}

fn insert_capped(set: &mut BTreeSet<BString>, name: &[u8], cap: usize) -> bool {
    if set.contains(name) {
        return true;
    }
    if set.len() >= cap {
        return false;
    }
    set.insert(BString::from(name));
    true
}

/// Return whether `file` is `root` or a path below it, on a component boundary.
fn is_under(file: &[u8], root: &[u8]) -> bool {
    let root = root.strip_suffix(b"/").unwrap_or(root);
    !root.is_empty()
        && file
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}

/// Return whether a variable name is bookkeeping data of `find_package()`, of the
/// package file mechanism, or a `CMAKE_*` setting.
#[must_use]
pub fn is_bookkeeping_var(name: &[u8]) -> bool {
    const SUFFIXES: [&[u8]; 6] = [
        b"_FOUND",
        b"_DIR",
        b"_CONFIG",
        b"_CONSIDERED_CONFIGS",
        b"_CONSIDERED_VERSIONS",
        b"_NOT_FOUND_MESSAGE",
    ];
    const PREFIXES: [&[u8]; 4] = [b"CMAKE_", b"FIND_PACKAGE_", b"PACKAGE_", b"_CMAKE_"];
    SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        || contains(name, b"_VERSION")
        || contains(name, b"_FIND_")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Return whether a `CMAKE_*` variable is changed by every package call, so that a
/// change to it is not a side effect.
fn is_transient_cmake_var(name: &[u8]) -> bool {
    name.starts_with(b"CMAKE_CURRENT_")
        || name.starts_with(b"CMAKE_FIND_PACKAGE_")
        || name == b"CMAKE_PARENT_LIST_FILE"
}

/// Return whether a project-local variable name is excluded from unused reports.
fn is_reportable_local(name: &[u8]) -> bool {
    const PREFIXES: [&[u8]; 5] = [b"CMAKE_", b"PROJECT_", b"CTEST_", b"CPACK_", b"_"];
    const SUFFIXES: [&[u8]; 2] = [b"_ROOT", b"_DIR"];
    const IMPLICIT: [&[u8]; 6] = [
        b"BUILD_SHARED_LIBS",
        b"BUILD_TESTING",
        b"EXECUTABLE_OUTPUT_PATH",
        b"LIBRARY_OUTPUT_PATH",
        b"ARGC",
        b"ARGV",
    ];
    !name.is_empty()
        && !PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        && !SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        && !IMPLICIT.contains(&name)
        && !name.starts_with(b"ARGV")
}

/// Return whether a raw argument holds a variable reference inside another one,
/// such as `${${name}}` or `${prefix_${name}}`.
fn has_nested_reference(text: &[u8]) -> bool {
    const OPENERS: [&[u8]; 3] = [b"${", b"$ENV{", b"$CACHE{"];
    let mut depth = 0usize;
    let mut rest = text;
    while let Some(&byte) = rest.first() {
        if let Some(opener) = OPENERS.iter().find(|opener| rest.starts_with(opener)) {
            if depth > 0 {
                return true;
            }
            depth += 1;
            rest = rest.get(opener.len()..).unwrap_or_default();
            continue;
        }
        if byte == b'}' {
            depth = depth.saturating_sub(1);
        }
        rest = rest.get(1..).unwrap_or_default();
    }
    false
}

/// Return whether a byte can be part of a target name token.
fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'+' | b'-' | b'/')
}

/// Split a value into candidate target names. A `::` pair stays in the name, so
/// `$<TARGET_FILE:Pkg::lib>` gives `TARGET_FILE` and `Pkg::lib`.
pub(crate) fn name_tokens(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    value
        .split(|&byte| !(is_name_byte(byte) || byte == b':'))
        .flat_map(split_single_colons)
        .filter(|token| !token.is_empty() && !token.starts_with(b":") && !token.ends_with(b":"))
}

/// Split a chunk at each `:` that is not part of `::`.
fn split_single_colons(chunk: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (position, &byte) in chunk.iter().enumerate() {
        if byte != b':' {
            continue;
        }
        let previous = position.checked_sub(1).and_then(|index| chunk.get(index)) == Some(&b':');
        let next = chunk.get(position + 1) == Some(&b':');
        if !previous && !next {
            parts.extend(chunk.get(start..position));
            start = position + 1;
        }
    }
    parts.extend(chunk.get(start..));
    parts
}

impl UsageTracker {
    fn innermost_package(&self) -> Option<&[u8]> {
        self.frames.last().map(|frame| frame.name.as_slice())
    }

    fn mark_pending_read(&mut self, name: &[u8]) {
        if let Some(indices) = self.pending_writes.remove(name) {
            for index in indices {
                if let Some(write) = self.snapshot.local_var_writes.get_mut(index) {
                    write.read = true;
                }
            }
        }
    }

    fn mark_watched_var(&mut self, name: &[u8], project: bool) {
        let Some(watches) = self.watched_vars.get(name) else {
            return;
        };
        let inner = self.frames.last().map(|frame| frame.name.clone());
        for watch in watches.clone() {
            if watch.project_only && !project {
                continue;
            }
            let Some(record) = self.snapshot.packages.get_mut(watch.record) else {
                continue;
            };
            if inner.as_ref().is_some_and(|inner| *inner == record.name) {
                continue;
            }
            if !insert_capped(&mut record.read_created_vars, name, MAX_PACKAGE_NAMES) {
                record.truncated = true;
            }
        }
    }

    fn open_record(&mut self) -> Option<&mut OpenRecord> {
        self.frames.first_mut()?.open.as_deref_mut()
    }

    fn note_target_name(&mut self, name: &[u8], id: TargetId) {
        self.snapshot.referenced_targets.insert(id);
        if !insert_capped(
            &mut self.snapshot.referenced_target_names,
            name,
            MAX_USAGE_NAMES,
        ) {
            self.snapshot.truncated = true;
        }
    }
}

impl Interp {
    fn usage_lock(&self) -> Option<MutexGuard<'_, UsageTracker>> {
        self.usage
            .as_ref()
            .map(|slot| slot.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Return whether `file` is a project listfile.
    fn is_project_file(&self, file: &[u8]) -> bool {
        let root = self.project.dir(DirId::ROOT);
        if !is_under(file, &root.source_dir) {
            return false;
        }
        let binary = root.binary_dir.as_slice();
        binary == root.source_dir.as_slice()
            || !is_under(binary, &root.source_dir)
            || !is_under(file, binary)
    }

    /// Return the current command position when it is in a project listfile.
    fn project_site(&self) -> Option<UsageSite> {
        let frame = self.bt.top()?;
        self.is_project_file(&frame.file).then(|| UsageSite {
            file: BString::from(frame.file.as_ref()),
            line: frame.line,
        })
    }

    /// Record a variable read. Every read path of the interpreter calls this.
    pub(crate) fn note_usage_read(&self, name: &[u8]) {
        if self.usage.is_none() || self.trace_expanding {
            return;
        }
        let project = self.project_site().is_some();
        let listfiles = self.listfiles.len();
        let Some(mut tracker) = self.usage_lock() else {
            return;
        };
        tracker.mark_pending_read(name);
        // The `find_package()` command itself reads its own result variables.
        if tracker
            .frames
            .last()
            .is_some_and(|frame| frame.listfile_depth == listfiles)
        {
            return;
        }
        tracker.mark_watched_var(name, project);
        if project && tracker.frames.is_empty() {
            let snapshot = &mut tracker.snapshot;
            if !insert_capped(&mut snapshot.read_vars, name, MAX_USAGE_NAMES) {
                snapshot.truncated = true;
            }
        }
    }

    /// Record a variable write before the interpreter applies it.
    pub(crate) fn note_usage_write(&self, name: &[u8], op: VarOp, new: Option<&[u8]>) {
        if self.usage.is_none() {
            return;
        }
        let in_package = self
            .usage_lock()
            .is_some_and(|tracker| tracker.open_record_present());
        if in_package {
            let before = (name.starts_with(b"CMAKE_") && !is_transient_cmake_var(name))
                .then(|| self.visible_value(name));
            let Some(mut tracker) = self.usage_lock() else {
                return;
            };
            let Some(open) = tracker.open_record() else {
                return;
            };
            if let Some(before) = before {
                open.cmake_before
                    .entry(BString::from(name))
                    .or_insert(before);
            } else if name.ends_with(b"_FOUND") {
                // `*_FOUND` results are watched for project reads only.
                insert_capped(&mut open.found_vars, name, MAX_PACKAGE_NAMES);
            } else if !is_bookkeeping_var(name)
                && !insert_capped(&mut open.record.created_vars, name, MAX_PACKAGE_NAMES)
            {
                open.record.truncated = true;
            }
            return;
        }
        let is_set_command = op == VarOp::Set
            && new.is_some()
            && self
                .bt
                .top()
                .and_then(|frame| frame.name.as_deref())
                .is_some_and(|command| command.eq_ignore_ascii_case(b"set"));
        if !is_set_command || !is_reportable_local(name) {
            return;
        }
        let Some(site) = self.project_site() else {
            return;
        };
        let Some(mut tracker) = self.usage_lock() else {
            return;
        };
        if !tracker.frames.is_empty() {
            return;
        }
        let tracker = &mut *tracker;
        if tracker.snapshot.local_var_writes.len() >= MAX_LOCAL_WRITES {
            tracker.snapshot.truncated = true;
            return;
        }
        let index = tracker.snapshot.local_var_writes.len();
        tracker.snapshot.local_var_writes.push(LocalVarWrite {
            name: BString::from(name),
            site,
            read: false,
        });
        tracker
            .pending_writes
            .entry(BString::from(name))
            .or_default()
            .push(index);
    }

    /// Return the visible value of `name` without recording a read.
    fn visible_value(&self, name: &[u8]) -> Option<BString> {
        self.vars
            .get(name)
            .or_else(|| self.project.cache.get(name).map(|entry| &entry.value))
            .cloned()
    }

    /// Record a command call and the target names in its arguments.
    pub(crate) fn note_usage_command(&self, lower: &[u8], user: bool, args: &[ExpandedArg]) {
        if self.usage.is_none() {
            return;
        }
        let project = self.project_site().is_some();
        let dir = self.current_dir_id();
        let Some(mut tracker) = self.usage_lock() else {
            return;
        };
        let tracker = &mut *tracker;
        if user {
            if let Some(records) = tracker.watched_callables.get(lower).cloned() {
                let inner = tracker.innermost_package().map(BString::from);
                for index in records {
                    if let Some(record) = tracker.snapshot.packages.get_mut(index)
                        && inner.as_ref().is_none_or(|inner| *inner != record.name)
                        && !insert_capped(
                            &mut record.called_created_callables,
                            lower,
                            MAX_PACKAGE_NAMES,
                        )
                    {
                        record.truncated = true;
                    }
                }
            }
            if project
                && tracker.frames.is_empty()
                && !insert_capped(
                    &mut tracker.snapshot.called_callables,
                    lower,
                    MAX_USAGE_NAMES,
                )
            {
                tracker.snapshot.truncated = true;
            }
        }
        if !project || !tracker.frames.is_empty() || lower == b"find_package" {
            return;
        }
        for arg in args {
            for token in name_tokens(&arg.value) {
                if let Some(binding) = self.project.lookup_target(dir, token) {
                    tracker.note_target_name(token, binding.id());
                }
            }
        }
    }

    /// Record dynamic variable references in the raw arguments of a project command.
    pub(crate) fn note_usage_raw(&self, lower: &[u8], args: &[Argument]) {
        if self.usage.is_none() {
            return;
        }
        let Some(site) = self.project_site() else {
            return;
        };
        let dynamic = (lower == b"cmake_language"
            && args.first().is_some_and(|arg| arg.text == b"EVAL"))
            || args.iter().any(|arg| has_nested_reference(&arg.text));
        if !dynamic {
            return;
        }
        if let Some(mut tracker) = self.usage_lock()
            && !insert_capped(
                &mut tracker.snapshot.files_with_dynamic_var_reads,
                &site.file,
                MAX_PROJECT_FILES,
            )
        {
            tracker.snapshot.truncated = true;
        }
    }

    /// Record a function or macro definition.
    pub(crate) fn note_usage_callable_defined(&self, lower: &[u8]) {
        if let Some(mut tracker) = self.usage_lock()
            && let Some(open) = tracker.open_record()
            && !insert_capped(&mut open.record.created_callables, lower, MAX_PACKAGE_NAMES)
        {
            open.record.truncated = true;
        }
    }

    /// Record an `if(TARGET <name>)` test.
    pub(crate) fn note_usage_target_test(&self, name: &[u8]) {
        if self.usage.is_none() || self.project_site().is_none() {
            return;
        }
        let Some(id) = self.project.find_target(self.current_dir_id(), name) else {
            return;
        };
        if let Some(mut tracker) = self.usage_lock()
            && tracker.frames.is_empty()
        {
            tracker.note_target_name(name, id);
        }
    }

    /// Record a listfile that starts to run.
    pub(crate) fn note_usage_file(&self, abs: &[u8]) {
        if self.usage.is_none() || !self.is_project_file(abs) {
            return;
        }
        if let Some(mut tracker) = self.usage_lock()
            && tracker.frames.is_empty()
            && !insert_capped(&mut tracker.snapshot.project_files, abs, MAX_PROJECT_FILES)
        {
            tracker.snapshot.truncated = true;
        }
    }

    fn directory_counts(&self, dir: DirId) -> DirectoryCounts {
        let directory = self.project.dir(dir);
        DirectoryCounts {
            fields: DIRECTORY_FIELDS.map(|field| directory.usage.entries(field).len()),
            links: directory.usage.link_libraries.as_ref().map_or(0, Vec::len),
            define_flags: directory.define_flags.len(),
        }
    }

    fn test_count(&self) -> usize {
        self.project.dirs().map(|(_, dir)| dir.tests.len()).sum()
    }

    /// Return the usage data and stop tracking.
    pub fn take_usage(&mut self) -> Option<UsageSnapshot> {
        let slot = self.usage.take()?;
        let tracker = slot.into_inner().unwrap_or_else(PoisonError::into_inner);
        Some(tracker.snapshot)
    }
}

impl UsageTracker {
    fn open_record_present(&self) -> bool {
        self.frames
            .first()
            .is_some_and(|frame| frame.open.is_some())
    }
}

impl Cx<'_> {
    /// Return whether the session records usage data for `rcmake unused`.
    #[must_use]
    pub fn tracks_usage(&self) -> bool {
        self.interp.usage.is_some()
    }

    /// Start the usage record of a `find_package(<name>)` call.
    ///
    /// Call [`Self::end_package_usage`] after the call, also when it fails. The
    /// call gets a record only if it is in a project listfile and no other
    /// `find_package()` call is active.
    pub fn begin_package_usage(&mut self, name: &[u8]) {
        if self.interp.usage.is_none() {
            return;
        }
        let interp = &*self.interp;
        let top_level = interp
            .usage_lock()
            .is_some_and(|tracker| tracker.frames.is_empty());
        let site = interp.project_site();
        let open = match site {
            Some(call_site) if top_level => {
                let dir = interp.current_dir_id();
                Some(Box::new(OpenRecord {
                    record: PackageEffectRecord {
                        name: BString::from(name),
                        call_site,
                        ..PackageEffectRecord::default()
                    },
                    dir,
                    targets: interp.project.targets().count(),
                    global_names: interp.project.global_target_bindings().count(),
                    local_names: interp.project.dir(dir).local_targets.len(),
                    tests: interp.test_count(),
                    installs: interp.project.installs.len(),
                    exports: interp.project.exports.len(),
                    build_exports: interp.project.build_exports.len(),
                    directory: interp.directory_counts(dir),
                    cmake_before: BTreeMap::new(),
                    found_vars: BTreeSet::new(),
                }))
            }
            _ => None,
        };
        let listfile_depth = interp.listfiles.len();
        if let Some(mut tracker) = interp.usage_lock() {
            tracker.frames.push(PackageFrame {
                name: BString::from(name),
                listfile_depth,
                open,
            });
        }
    }

    /// Finish the usage record that [`Self::begin_package_usage`] started.
    pub fn end_package_usage(&mut self, found: bool, required: bool) {
        if self.interp.usage.is_none() {
            return;
        }
        let interp = &*self.interp;
        let frame = interp
            .usage_lock()
            .and_then(|mut tracker| tracker.frames.pop());
        let Some(open) = frame.and_then(|frame| frame.open) else {
            return;
        };
        let OpenRecord {
            mut record,
            dir,
            targets,
            global_names,
            local_names,
            tests,
            installs,
            exports,
            build_exports,
            directory,
            cmake_before,
            found_vars,
        } = *open;
        record.found = found;
        record.required = required;
        let model = &interp.project;
        let mut reasons = Vec::new();
        for (id, target) in model.targets().skip(targets) {
            record.created_targets.insert(id);
            if target.origin == TargetOrigin::Normal {
                reasons.push(format!("creates the build target {}", target.name));
            }
        }
        let aliases = model.global_target_bindings().skip(global_names).chain(
            model
                .dir(dir)
                .local_targets
                .iter()
                .skip(local_names)
                .map(|(name, binding)| (name, *binding)),
        );
        for (name, binding) in aliases {
            if matches!(binding, rcmake_model::TargetBinding::Alias(_))
                && !insert_capped(&mut record.created_aliases, name, MAX_PACKAGE_NAMES)
            {
                record.truncated = true;
            }
        }
        for (name, before) in &cmake_before {
            if interp.visible_value(name) != *before {
                reasons.push(format!("changes {name}"));
            }
        }
        let after = interp.directory_counts(dir);
        for ((field, now), before) in DIRECTORY_FIELDS
            .iter()
            .zip(after.fields)
            .zip(directory.fields)
        {
            if now != before {
                reasons.push(format!("changes the directory property {}", field.name()));
            }
        }
        if after.links != directory.links {
            reasons.push("changes the directory property LINK_LIBRARIES".to_owned());
        }
        if after.define_flags != directory.define_flags {
            reasons.push("adds directory compile definitions".to_owned());
        }
        if interp.test_count() != tests {
            reasons.push("adds tests".to_owned());
        }
        if model.installs.len() != installs {
            reasons.push("adds install rules".to_owned());
        }
        if model.exports.len() != exports || model.build_exports.len() != build_exports {
            reasons.push("adds export rules".to_owned());
        }
        record.has_side_effects = !reasons.is_empty();
        record.side_effect_reasons = reasons.into_iter().map(BString::from).collect();
        let Some(mut tracker) = interp.usage_lock() else {
            return;
        };
        let tracker = &mut *tracker;
        if tracker.snapshot.packages.len() >= MAX_PACKAGE_RECORDS {
            tracker.snapshot.truncated = true;
            return;
        }
        let index = tracker.snapshot.packages.len();
        for name in &record.created_vars {
            tracker
                .watched_vars
                .entry(name.clone())
                .or_default()
                .push(Watch {
                    record: index,
                    project_only: false,
                });
        }
        for name in found_vars {
            tracker.watched_vars.entry(name).or_default().push(Watch {
                record: index,
                project_only: true,
            });
        }
        for name in &record.created_callables {
            tracker
                .watched_callables
                .entry(name.clone())
                .or_default()
                .push(index);
        }
        tracker.snapshot.packages.push(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_tokens_keep_namespaces_and_split_generator_expressions() {
        let tokens: Vec<_> = name_tokens(b"$<TARGET_FILE:Pkg::lib>;app,-lm x:y")
            .map(BString::from)
            .collect();
        assert_eq!(
            tokens,
            ["TARGET_FILE", "Pkg::lib", "app", "-lm", "x", "y"].map(BString::from)
        );
        assert_eq!(name_tokens(b"").count(), 0);
        assert_eq!(name_tokens(b"::").count(), 0);
    }

    #[test]
    fn nested_references_are_dynamic() {
        assert!(has_nested_reference(b"${${name}}"));
        assert!(has_nested_reference(b"${prefix_${name}_SUFFIX}"));
        assert!(has_nested_reference(b"$ENV{${name}}"));
        assert!(!has_nested_reference(b"${a}${b}"));
        assert!(!has_nested_reference(b"${a}_${b}"));
        assert!(!has_nested_reference(b"plain"));
    }

    #[test]
    fn bookkeeping_and_reportable_names() {
        for name in [
            "ZLIB_FOUND",
            "ZLIB_DIR",
            "ZLIB_VERSION_STRING",
            "ZLIB_FIND_REQUIRED",
            "CMAKE_MODULE_PATH",
            "PACKAGE_PREFIX_DIR",
        ] {
            assert!(is_bookkeeping_var(name.as_bytes()), "{name}");
        }
        assert!(!is_bookkeeping_var(b"ZLIB_INCLUDE_DIRS"));
        assert!(is_reportable_local(b"MY_SOURCES"));
        for name in [
            "CMAKE_CXX_STANDARD",
            "_tmp",
            "PROJECT_X",
            "Foo_ROOT",
            "ARGV0",
        ] {
            assert!(!is_reportable_local(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn paths_match_on_component_boundaries() {
        assert!(is_under(b"/src/CMakeLists.txt", b"/src"));
        assert!(is_under(b"/src", b"/src/"));
        assert!(!is_under(b"/src2/CMakeLists.txt", b"/src"));
        assert!(!is_under(b"/src/x", b""));
    }

    #[test]
    fn caps_stop_insertion() {
        let mut set = BTreeSet::new();
        assert!(insert_capped(&mut set, b"a", 1));
        assert!(insert_capped(&mut set, b"a", 1));
        assert!(!insert_capped(&mut set, b"b", 1));
        assert_eq!(set.len(), 1);
    }
}

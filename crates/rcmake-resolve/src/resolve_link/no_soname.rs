//! Link a shared library by name when it has no built-in SONAME.
//!
//! When `CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME` is on (for example on Linux),
//! the linker records the path of a shared library that has no `DT_SONAME`.
//! The program then needs that exact path at run time. CMake prevents this:
//! it links such a library as `-l<name>` and adds `-L<dir>` when the linker
//! does not search the directory implicitly. The full path stays a build
//! dependency and a runtime search path input.
//!
//! This follows `cmComputeLinkInformation::CheckSharedLibNoSOName`,
//! `AddSharedLibNoSOName`, and `AddTargetItem`, `cmSystemTools::GuessLibrarySOName`,
//! and the library constraints of `cmOrderDirectories`.

use std::{cell::OnceCell, collections::HashMap, sync::Arc};

use rcmake_base::{BString, list, path_lex::Lexical, truth};
use rcmake_genex::ConfigId;
use rcmake_host::{FileKind, Follow, Host, ReadRange, path::from_native, path::to_native};
use rcmake_model::{DirId, ProjectModel, Target, TargetKind};

use crate::{
    lower,
    sources::{BuildOutputs, SourcePaths},
    usage::{ResolvedLinkItem, ResolvedLinkKind},
};

/// ELF file type of a shared object (`ET_DYN`).
const ET_DYN: u16 = 3;

/// A link item that CMake links by name because the library has no SONAME.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NoSoName {
    /// Full path of the library file, for example `/usr/lib/libm.so`.
    pub(crate) file: BString,
    /// Name that the linker searches for, for example `m` for `-lm`.
    pub(crate) name: BString,
}

/// Return whether `CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME` is on in `dir`.
pub(crate) fn enabled(model: &ProjectModel, dir: DirId) -> bool {
    lower::definition(model, dir, b"CMAKE_PLATFORM_USES_PATH_WHEN_NO_SONAME")
        .is_some_and(|value| truth::is_on(value))
}

/// Return how CMake links `item` by name, or `None` if CMake links it by path.
///
/// The caller checks [`enabled`] first. A full path to a shared library is
/// linked by name when [`guess_soname`] finds no SONAME. An imported `SHARED`
/// target is linked by name when its `IMPORTED_NO_SONAME` is true. A
/// `$<LINK_LIBRARY:...>` feature does not change this.
pub(crate) fn link_by_name(
    model: &ProjectModel,
    paths: &SourcePaths<'_>,
    config: &ConfigId,
    dir: DirId,
    item: &ResolvedLinkItem,
) -> Option<NoSoName> {
    let names = LibraryNames::new(model, dir);
    match &item.kind {
        ResolvedLinkKind::Raw => {
            let file = item.text.value.as_slice();
            let path = Lexical::new(file);
            // `cmComputeLinkInformation::AddItem` calls `AddFullItem` for an
            // item that `cmSystemTools::FileIsFullPath` accepts. A leading `/`
            // is a full path on every host, also on Windows.
            if !crate::usage::paths::usage_path_is_full(model, paths, dir, file)
                || file.starts_with(b"-")
                || file.starts_with(b"LINKER:")
                || file.starts_with(b"SHELL:")
                || (lower::is_darwin(model, dir) && is_framework_path(file))
            {
                return None;
            }
            let name = names.shared_name(path.filename())?;
            let native = to_native(file);
            let directory = paths
                .host
                .metadata(&native, Follow::Yes)
                .is_ok_and(|metadata| metadata.kind == FileKind::Dir);
            if directory || paths.guess_soname(file, guess_soname) {
                return None;
            }
            Some(NoSoName {
                file: file.into(),
                name: name.into(),
            })
        }
        ResolvedLinkKind::Library(id) => {
            let target = model.target(*id)?;
            if !imported_without_soname(target, config) {
                return None;
            }
            let file = lower::compute_artifacts(model, target, config).linker_file?;
            let name = names.link_name(Lexical::new(&file).filename()).into();
            Some(NoSoName { file, name })
        }
        _ => None,
    }
}

/// Return whether `target` is an imported `SHARED` library marked
/// `IMPORTED_NO_SONAME` (`cmGeneratorTarget::IsImportedSharedLibWithoutSOName`).
fn imported_without_soname(target: &Target, config: &ConfigId) -> bool {
    use crate::usage::artifacts::{imported_for_config, imported_property};
    if !target.is_imported() || target.kind != TargetKind::SharedLibrary {
        return false;
    }
    let Some((_, selected)) = imported_property(target, b"IMPORTED_LOCATION", config)
        .or_else(|| imported_property(target, b"IMPORTED_IMPLIB", config))
    else {
        return false;
    };
    imported_for_config(target, b"IMPORTED_NO_SONAME", &selected)
        .or_else(|| imported_for_config(target, b"IMPORTED_NO_SONAME", b""))
        .is_some_and(|value| truth::is_on(&value))
}

fn is_framework_path(file: &[u8]) -> bool {
    let file = file.strip_suffix(b"/").unwrap_or(file);
    file.ends_with(b".framework")
        || file
            .windows(b".framework/".len())
            .any(|part| part == b".framework/")
}

/// Return whether `cmSystemTools::GuessLibrarySOName` finds a SONAME for `file`.
///
/// 1. A valid ELF file has a SONAME only if it is a shared object with a
///    `DT_SONAME` entry. The symbolic link rule does not apply to it.
/// 2. Otherwise, for example for a truncated ELF file, `file` has a SONAME
///    only if it is a symbolic link to a bare
///    file name that starts with the name of `file` and is longer. For example,
///    `libfoo.so -> libfoo.so.1` has the SONAME `libfoo.so.1`.
///
/// A missing file, a GNU ld text script, and any other file have no SONAME.
pub(crate) fn guess_soname(host: &dyn Host, file: &[u8]) -> bool {
    let native = to_native(file);
    if let Some(found) = elf_soname(host, &native) {
        return found;
    }
    let is_symlink = host
        .metadata(&native, Follow::No)
        .is_ok_and(|metadata| metadata.kind == FileKind::Symlink);
    if !is_symlink {
        return false;
    }
    let Ok(target) = host.read_link(&native) else {
        return false;
    };
    let target = from_native(&target);
    if target.contains(&b'/') || target.contains(&b'\\') {
        return false;
    }
    let name = Lexical::new(file).filename();
    target.len() > name.len() && target.starts_with(name)
}

/// The most section headers that `cmELF` reads (`kMaxSections`).
const MAX_SECTIONS: u64 = 65_536;
/// The largest `DYNAMIC` section that `cmELF` reads (`kMaxSectionSize`).
const MAX_SECTION_SIZE: u64 = 256 * 1024 * 1024;
/// The most `DYNAMIC` entries that `cmELF` reads (`kMaxDynamicEntries`).
const MAX_DYNAMIC_ENTRIES: u64 = 1024 * 1024;
/// The largest number of bytes that one read of an ELF table requests.
const CHUNK_BYTES: u64 = 64 * 1024;
/// ELF section type of the dynamic linking table (`SHT_DYNAMIC`).
const SHT_DYNAMIC: u64 = 6;
/// Dynamic table tag of the shared object name (`DT_SONAME`).
const DT_SONAME: u64 = 14;

/// Return whether a valid ELF file has a SONAME, or `None` if `native` is not a
/// valid ELF file (`cmELF::Valid` and `cmELF::GetSOName`).
///
/// This reads only the headers, the `DYNAMIC` section, and the SONAME string.
/// Each read covers at most [`CHUNK_BYTES`] and one table entry. Like `cmELF`,
/// it finds the `DYNAMIC` section and its string table through the section
/// headers:
///
/// 1. The file is valid when it has an ELF identification, a known file type,
///    and readable section headers.
/// 2. A valid file has a SONAME only when it is a shared object (`ET_DYN`) and
///    its last `SHT_DYNAMIC` section has a readable `DT_SONAME` entry.
fn elf_soname(host: &dyn Host, native: &std::path::Path) -> Option<bool> {
    let elf = Elf::open(host, native)?;
    let sections = elf.sections()?;
    if elf.kind != ET_DYN {
        return Some(false);
    }
    Some(elf.has_soname(&sections).is_some())
}

/// The layout of an ELF file: 32-bit or 64-bit, and the byte order.
struct Elf<'a> {
    host: &'a dyn Host,
    native: &'a std::path::Path,
    /// The file is 64-bit (`ELFCLASS64`).
    wide: bool,
    /// The file is big-endian (`ELFDATA2MSB`).
    big: bool,
    /// The ELF file type (`e_type`).
    kind: u16,
    /// The file offset of the section headers (`e_shoff`).
    section_offset: u64,
    /// The distance between two section headers (`e_shentsize`).
    section_stride: u64,
    /// The number of section headers (`e_shnum`).
    section_count: u64,
}

/// The fields of one section header that the SONAME check uses.
struct Section {
    kind: u64,
    offset: u64,
    size: u64,
    link: u64,
    entry_size: u64,
}

/// The section headers of a valid ELF file.
struct Sections {
    /// The number of section headers that `cmELF` keeps.
    count: u64,
    /// The index of the last `SHT_DYNAMIC` section.
    dynamic: Option<u64>,
}

impl<'a> Elf<'a> {
    /// Read the ELF identification and the main header of `native`.
    fn open(host: &'a dyn Host, native: &'a std::path::Path) -> Option<Self> {
        let ident = read_exact(host, native, 0, 16)?;
        let [0x7f, b'E', b'L', b'F', class, data, ..] = ident.as_slice() else {
            return None;
        };
        let big = match data {
            1 => false,
            2 => true,
            _ => return None,
        };
        let wide = match class {
            1 => false,
            2 => true,
            _ => return None,
        };
        let mut elf = Self {
            host,
            native,
            wide,
            big,
            kind: 0,
            section_offset: 0,
            section_stride: 0,
            section_count: 0,
        };
        let header = elf.read(0, if wide { 64 } else { 52 })?;
        let field = |(narrow, wide_at): (usize, usize), size| {
            elf.word(&header, if wide { wide_at } else { narrow }, size)
        };
        let kind = u16::try_from(field((16, 16), 2)?).ok()?;
        // `cmELF` rejects `ET_NONE` and the unknown types.
        if !matches!(kind, 1..=4 | 0xfe00..=0xffff) {
            return None;
        }
        let section_offset = field((32, 40), if wide { 8 } else { 4 })?;
        let section_stride = field((46, 58), 2)?;
        let section_count = field((48, 60), 2)?;
        elf.kind = kind;
        elf.section_offset = section_offset;
        elf.section_stride = section_stride;
        elf.section_count = section_count;
        Some(elf)
    }

    /// Return the size of one section header (`sizeof(ELF_Shdr)`).
    const fn section_size(&self) -> u64 {
        if self.wide { 64 } else { 40 }
    }

    /// Return the size of one dynamic table entry (`sizeof(ELF_Dyn)`).
    const fn dynamic_size(&self) -> u64 {
        if self.wide { 16 } else { 8 }
    }

    /// Return the file offset of section header `index`.
    fn section_at(&self, index: u64) -> Option<u64> {
        self.section_offset
            .checked_add(self.section_stride.checked_mul(index)?)
    }

    /// Read section header `index`.
    fn section(&self, index: u64) -> Option<Section> {
        let bytes = self.read(self.section_at(index)?, self.section_size())?;
        self.parse_section(&bytes)
    }

    fn parse_section(&self, bytes: &[u8]) -> Option<Section> {
        let (wide, size) = (self.wide, if self.wide { 8 } else { 4 });
        let field = |narrow: usize, wide_at: usize, size| {
            self.word(bytes, if wide { wide_at } else { narrow }, size)
        };
        Some(Section {
            kind: field(4, 4, 4)?,
            offset: field(16, 24, size)?,
            size: field(20, 32, size)?,
            link: field(24, 40, 4)?,
            entry_size: field(36, 56, size)?,
        })
    }

    /// Check that every section header is readable, and find the last
    /// `SHT_DYNAMIC` section, like the `cmELF` constructor.
    fn sections(&self) -> Option<Sections> {
        let first = self.section(0)?;
        // Section header 0 extends the count of a file with many sections.
        let count = self
            .section_count
            .saturating_add(first.size)
            .clamp(1, MAX_SECTIONS);
        if self.kind != ET_DYN {
            // Only the readability matters. The headers are in file order, so
            // all of them are readable when the last one is.
            self.read(self.section_at(count - 1)?, self.section_size())?;
            return Some(Sections {
                count,
                dynamic: None,
            });
        }
        let mut dynamic = (first.kind == SHT_DYNAMIC).then_some(0);
        self.scan(1, count, |index, bytes| {
            if self
                .parse_section(bytes)
                .is_some_and(|section| section.kind == SHT_DYNAMIC)
            {
                dynamic = Some(index);
            }
            true
        })?;
        Some(Sections { count, dynamic })
    }

    /// Return `Some` when the `DYNAMIC` section has a `DT_SONAME` entry with a
    /// readable string (`GetDynamicSectionString`).
    fn has_soname(&self, sections: &Sections) -> Option<()> {
        let dynamic = self.section(sections.dynamic?)?;
        if dynamic.entry_size == 0 || dynamic.size > MAX_SECTION_SIZE {
            return None;
        }
        let count = dynamic.size / dynamic.entry_size;
        if count > MAX_DYNAMIC_ENTRIES {
            return None;
        }
        // `cmELF` reads every entry, so an unreadable last entry hides the
        // SONAME.
        if let Some(last) = count.checked_sub(1) {
            let at = dynamic
                .offset
                .checked_add(dynamic.entry_size.checked_mul(last)?)?;
            self.read(at, self.dynamic_size())?;
        }
        if dynamic.link >= sections.count {
            return None;
        }
        let size = if self.wide { 8 } else { 4 };
        let mut value = None;
        self.scan_from(
            dynamic.offset,
            count,
            dynamic.entry_size,
            self.dynamic_size(),
            |_, bytes| {
                if self.word(bytes, 0, size) == Some(DT_SONAME) {
                    value = self.word(bytes, size, size);
                    return false;
                }
                true
            },
        )?;
        let value = value?;
        let strings = self.section(dynamic.link)?;
        if value >= strings.size {
            return None;
        }
        self.string_is_readable(strings.offset.checked_add(value)?, strings.size - value)
    }

    /// Return whether `cmELF` reads the string at `offset` without reaching
    /// the end of the file. It reads at most `limit` bytes: the string, its
    /// terminators, and the first byte after them.
    fn string_is_readable(&self, offset: u64, limit: u64) -> Option<()> {
        let mut done = 0;
        let mut terminated = false;
        while done < limit {
            let want = (limit - done).min(CHUNK_BYTES);
            let bytes = read_up_to(self.host, self.native, offset.checked_add(done)?, want)?;
            for &byte in &bytes {
                if terminated && byte != 0 {
                    return Some(());
                }
                terminated |= byte == 0;
            }
            if (bytes.len() as u64) < want {
                return None;
            }
            done += want;
        }
        Some(())
    }

    /// Call `visit` for section headers `start..count`. Return `None` if a
    /// header is unreadable.
    fn scan(
        &self,
        start: u64,
        count: u64,
        mut visit: impl FnMut(u64, &[u8]) -> bool,
    ) -> Option<()> {
        let base = self.section_at(start)?;
        let (stride, size) = (self.section_stride, self.section_size());
        self.scan_from(
            base,
            count.saturating_sub(start),
            stride,
            size,
            |index, bytes| visit(index + start, bytes),
        )
    }

    /// Call `visit` for `count` entries of `size` bytes, each `stride` bytes
    /// after the one before, from the file offset `base`, until it returns
    /// `false`. Return `None` if an entry is unreadable.
    fn scan_from(
        &self,
        base: u64,
        count: u64,
        stride: u64,
        size: u64,
        mut visit: impl FnMut(u64, &[u8]) -> bool,
    ) -> Option<()> {
        let per_read = (CHUNK_BYTES / stride.max(size)).max(1);
        let mut index = 0;
        while index < count {
            let batch = per_read.min(count - index);
            let at = base.checked_add(stride.checked_mul(index)?)?;
            let span = stride.checked_mul(batch - 1)?.checked_add(size)?;
            let bytes = self.read(at, span)?;
            for offset in 0..batch {
                let from = usize::try_from(stride * offset).ok()?;
                let entry = bytes.get(from..from + usize::try_from(size).ok()?)?;
                if !visit(index + offset, entry) {
                    return Some(());
                }
            }
            index += batch;
        }
        Some(())
    }

    fn read(&self, offset: u64, len: u64) -> Option<Vec<u8>> {
        read_exact(self.host, self.native, offset, len)
    }

    /// Read the `size`-byte unsigned field at `at` in the file byte order.
    fn word(&self, bytes: &[u8], at: usize, size: usize) -> Option<u64> {
        let field = bytes.get(at..at.checked_add(size)?)?;
        let fold = |value: u64, &byte: &u8| (value << 8) | u64::from(byte);
        Some(if self.big {
            field.iter().fold(0, fold)
        } else {
            field.iter().rev().fold(0, fold)
        })
    }
}

/// Read exactly `len` bytes at `offset`, or return `None`.
fn read_exact(host: &dyn Host, native: &std::path::Path, offset: u64, len: u64) -> Option<Vec<u8>> {
    let bytes = read_up_to(host, native, offset, len)?;
    (bytes.len() as u64 == len).then_some(bytes)
}

/// Read at most `len` bytes at `offset`. Return `None` on a read error.
fn read_up_to(host: &dyn Host, native: &std::path::Path, offset: u64, len: u64) -> Option<Vec<u8>> {
    host.read(
        native,
        ReadRange::Slice {
            offset,
            len: Some(len),
        },
    )
    .ok()
}

/// One linker search directory (`-L<dir>`) in the order of [`search_order`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SearchDir {
    /// The `LINK_DIRECTORIES` entry at this index.
    User(usize),
    /// A directory that only a library linked by name needs.
    Library(BString),
}

/// The linker search directories of one link step, before they are ordered.
pub(crate) struct SearchPaths<'a> {
    /// The `LINK_DIRECTORIES` entries.
    pub(crate) user: Vec<&'a [u8]>,
    /// The files of the libraries linked by name, without repeats, in link
    /// order.
    pub(crate) libraries: &'a [BString],
}

/// Return the linker search directories in the order of
/// `cmOrderDirectories::GetOrderedDirectories`.
///
/// The directories start in their original order: the `LINK_DIRECTORIES`
/// entries, then the directories of the libraries linked by name. A library in
/// an implicit link directory adds no directory. A directory conflicts with a
/// library when it holds another file that the linker can find for that
/// library: a file with the same name, or with the same base name and another
/// link extension, for example `libbar.a` for `libbar.so`. The directory of a
/// library moves before each directory that conflicts with it. If the
/// constraints form a cycle, CMake warns and keeps a partial order. This
/// function keeps the same order without the warning.
pub(crate) fn search_order(
    model: &ProjectModel,
    paths: &SourcePaths<'_>,
    target: &Target,
    config: &ConfigId,
    language: &[u8],
    search: &SearchPaths<'_>,
) -> Vec<SearchDir> {
    let implicit = lower::implicit_directories(model, target, language, Some(paths));
    let mut dirs: Vec<(BString, SearchDir)> = Vec::new();
    let mut index: HashMap<BString, usize> = HashMap::new();
    for (at, dir) in search.user.iter().enumerate() {
        index.entry(BString::from(*dir)).or_insert(dirs.len());
        dirs.push((BString::from(*dir), SearchDir::User(at)));
    }
    let mut constraints = Vec::new();
    for file in search.libraries {
        let dir = BString::from(Lexical::new(file).parent());
        if implicit.contains(&dir) {
            continue;
        }
        let at = *index.entry(dir.clone()).or_insert_with(|| {
            dirs.push((dir.clone(), SearchDir::Library(dir.clone())));
            dirs.len() - 1
        });
        constraints.push((at, file));
    }
    if dirs.len() > 1 && !constraints.is_empty() {
        let conflicts = Conflicts {
            model,
            paths,
            config,
            names: LibraryNames::new(model, target.dir),
            outputs: OnceCell::new(),
        };
        let mut before: Vec<Vec<usize>> = vec![Vec::new(); dirs.len()];
        for (constraint, file) in constraints {
            let Some((own, _)) = dirs.get(constraint) else {
                continue;
            };
            let own = paths.canonical_dir(own);
            for (at, (dir, _)) in dirs.iter().enumerate() {
                if paths.canonical_dir(dir) != own
                    && conflicts.find(dir, file)
                    && let Some(edges) = before.get_mut(at)
                {
                    edges.push(constraint);
                }
            }
        }
        for edges in &mut before {
            edges.sort_unstable();
            edges.dedup();
        }
        let order = depth_first_order(&before);
        let mut dirs: Vec<_> = dirs.into_iter().map(Some).collect();
        return order
            .into_iter()
            .filter_map(|at| dirs.get_mut(at).and_then(Option::take))
            .map(|(_, dir)| dir)
            .collect();
    }
    dirs.into_iter().map(|(_, dir)| dir).collect()
}

/// Return the nodes `0..before.len()` in the order of
/// `cmOrderDirectories::OrderDirectories`: walk the nodes in order, and emit
/// each node after the nodes that `before` says must come first. A cycle edge
/// is skipped.
fn depth_first_order(before: &[Vec<usize>]) -> Vec<usize> {
    let mut seen = vec![false; before.len()];
    let mut order = Vec::with_capacity(before.len());
    for root in 0..before.len() {
        if seen.get(root) != Some(&false) {
            continue;
        }
        if let Some(slot) = seen.get_mut(root) {
            *slot = true;
        }
        let mut stack = vec![(root, 0)];
        while let Some((node, next)) = stack.last_mut() {
            let node = *node;
            if let Some(&first) = before.get(node).and_then(|edges| edges.get(*next)) {
                *next += 1;
                if let Some(slot) = seen.get_mut(first)
                    && !*slot
                {
                    *slot = true;
                    stack.push((first, 0));
                }
            } else {
                stack.pop();
                order.push(node);
            }
        }
    }
    order
}

/// The conflict test of `cmOrderDirectoriesConstraintLibrary::FindConflict`.
struct Conflicts<'a, 'paths> {
    model: &'a ProjectModel,
    paths: &'a SourcePaths<'paths>,
    config: &'a ConfigId,
    names: LibraryNames,
    /// The files that the build creates, computed on first use.
    outputs: OnceCell<Arc<BuildOutputs>>,
}

impl Conflicts<'_, '_> {
    /// Return whether the linker can find another file for the library `file`
    /// in `dir`.
    fn find(&self, dir: &[u8], file: &[u8]) -> bool {
        let name = Lexical::new(file).filename();
        if self.may_conflict(dir, name, file) {
            return true;
        }
        let Some((base, extension)) = self.names.remove_extension(name) else {
            return false;
        };
        self.names
            .any
            .iter()
            .filter(|other| other.as_slice() != extension)
            .any(|other| self.may_conflict(dir, &[base, other.as_slice()].concat(), file))
    }

    /// Return whether `dir/name` is a file other than `file`, or a file that
    /// the build creates (`cmOrderDirectoriesConstraint::FileMayConflict`).
    fn may_conflict(&self, dir: &[u8], name: &[u8], file: &[u8]) -> bool {
        let host = self.paths.host;
        let candidate = to_native(&[dir, b"/", name].concat());
        match host.metadata(&candidate, Follow::Yes) {
            Ok(found) if found.kind != FileKind::Dir => host
                .metadata(&to_native(file), Follow::Yes)
                .map_or(true, |own| (own.dev, own.ino) != (found.dev, found.ino)),
            _ => self
                .outputs
                .get_or_init(|| {
                    self.paths
                        .build_outputs(self.config, || build_outputs(self.model, self.config))
                })
                .get(dir)
                .is_some_and(|names| names.contains(name)),
        }
    }
}

/// Return the files that the build creates for `config`, keyed by directory
/// (`cmGeneratorTarget::ComputeTargetManifest`).
fn build_outputs(model: &ProjectModel, config: &ConfigId) -> BuildOutputs {
    let mut outputs = BuildOutputs::new();
    for (_, target) in model.targets() {
        let builds = matches!(
            target.kind,
            TargetKind::Executable
                | TargetKind::StaticLibrary
                | TargetKind::SharedLibrary
                | TargetKind::ModuleLibrary
        );
        if !builds || target.is_imported() {
            continue;
        }
        let artifacts = lower::compute_artifacts(model, target, config);
        for file in [
            artifacts.file,
            artifacts.linker_file,
            artifacts.soname_file,
            artifacts.import_file,
            artifacts.pdb_file,
        ]
        .into_iter()
        .flatten()
        {
            let path = Lexical::new(&file);
            outputs
                .entry(path.parent().into())
                .or_default()
                .insert(path.filename().into());
        }
    }
    outputs
}

/// The library file name patterns of
/// `cmComputeLinkInformation::ComputeItemParserInfo`.
///
/// Each pattern is `^(<prefix>|)([^/:]*)(<extension>)$`. The shared pattern
/// also accepts version numbers after the extension, for example `.so.1.2`.
struct LibraryNames {
    prefixes: Vec<BString>,
    shared: Vec<BString>,
    archive: Vec<BString>,
    any: Vec<BString>,
    openbsd: bool,
}

impl LibraryNames {
    fn new(model: &ProjectModel, dir: DirId) -> Self {
        let value = |key: &[u8]| -> BString {
            lower::definition(model, dir, key).map_or_else(BString::default, Clone::clone)
        };
        let values = |key: &[u8]| -> Vec<BString> {
            lower::definition(model, dir, key)
                .map_or_else(Vec::new, |value| list::split(value, list::Empty::Drop))
        };
        let mut prefixes = vec![
            value(b"CMAKE_STATIC_LIBRARY_PREFIX"),
            value(b"CMAKE_SHARED_LIBRARY_PREFIX"),
        ];
        // `LinkPrefixes` is a `std::set`: sorted and unique.
        prefixes.retain(|prefix| !prefix.is_empty());
        prefixes.sort();
        prefixes.dedup();
        let import = value(b"CMAKE_IMPORT_LIBRARY_SUFFIX");
        let archive = value(b"CMAKE_STATIC_LIBRARY_SUFFIX");
        let shared = value(b"CMAKE_SHARED_LIBRARY_SUFFIX");
        let link = value(b"CMAKE_LINK_LIBRARY_SUFFIX");
        let extra_shared = values(b"CMAKE_EXTRA_SHARED_LIBRARY_SUFFIXES");
        let any = [import.clone(), archive.clone(), shared.clone(), link]
            .into_iter()
            .chain(values(b"CMAKE_EXTRA_LINK_EXTENSIONS"))
            .chain(extra_shared.iter().cloned())
            .filter(|extension| !extension.is_empty())
            .collect();
        let shared = [import, shared]
            .into_iter()
            .chain(extra_shared)
            .filter(|extension| !extension.is_empty())
            .collect();
        let archive = [archive]
            .into_iter()
            .filter(|extension| !extension.is_empty())
            .collect();
        let openbsd = model
            .global
            .props
            .get(b"FIND_LIBRARY_USE_OPENBSD_VERSIONING")
            .is_some_and(|value| truth::is_on(value));
        Self {
            prefixes,
            shared,
            archive,
            any,
            openbsd,
        }
    }

    /// Return the library name in a shared library file name
    /// (`ExtractSharedLibraryName` match 2), for example `m` for `libm.so`.
    fn shared_name<'v>(&self, file: &'v [u8]) -> Option<&'v [u8]> {
        library_name(&self.prefixes, &self.shared, true, file)
    }

    /// Split the library file name `file` into its base name and link
    /// extension (`cmOrderDirectories::RemoveLibraryExtension`), for example
    /// `libbar` and `.so` for `libbar.so`. A version after the extension, as
    /// in `libbar.so.1`, matches only on OpenBSD.
    fn remove_extension<'v>(&self, file: &'v [u8]) -> Option<(&'v [u8], &[u8])> {
        (0..=file.len()).rev().find_map(|end| {
            let (base, tail) = file.split_at(end);
            self.any.iter().find_map(|extension| {
                let version = tail.strip_prefix(extension.as_slice())?;
                (version.is_empty() || (self.openbsd && is_version(version)))
                    .then_some((base, extension.as_slice()))
            })
        })
    }

    /// Return the name that `cmComputeLinkInformation::AddUserItem` gives the
    /// linker for the file name `file`.
    fn link_name<'v>(&self, file: &'v [u8]) -> &'v [u8] {
        self.shared_name(file)
            .or_else(|| library_name(&self.prefixes, &self.archive, self.openbsd, file))
            .or_else(|| library_name(&self.prefixes, &self.any, self.openbsd, file))
            .unwrap_or(file)
    }
}

/// Match `file` against `^(<prefixes>|)([^/:]*)(<extensions>)(\.[0-9]+)*$` and
/// return match 2. Without `versioned`, the pattern has no `(\.[0-9]+)*` part.
///
/// The regular expression tries each prefix before the empty prefix, and it
/// takes the longest name that leaves a valid extension.
fn library_name<'v>(
    prefixes: &[BString],
    extensions: &[BString],
    versioned: bool,
    file: &'v [u8],
) -> Option<&'v [u8]> {
    if extensions.is_empty() {
        return None;
    }
    let tail_matches = |tail: &[u8]| {
        extensions.iter().any(|extension| {
            tail.strip_prefix(extension.as_slice())
                .is_some_and(|version| version.is_empty() || (versioned && is_version(version)))
        })
    };
    let empty = BString::default();
    prefixes.iter().chain([&empty]).find_map(|prefix| {
        let rest = file.strip_prefix(prefix.as_slice())?;
        (0..=rest.len()).rev().find_map(|end| {
            let (name, tail) = rest.split_at(end);
            (!name.contains(&b'/') && !name.contains(&b':') && tail_matches(tail)).then_some(name)
        })
    })
}

/// Return whether `text` matches `(\.[0-9]+)+`.
fn is_version(text: &[u8]) -> bool {
    text.strip_prefix(b".").is_some_and(|text| {
        text.split(|&byte| byte == b'.')
            .all(|part| !part.is_empty() && part.iter().all(u8::is_ascii_digit))
    })
}

/// Return a minimal 64-bit little-endian ELF image of type `kind`, with a
/// `DT_SONAME` entry if `soname` is given.
#[cfg(test)]
pub(crate) fn elf_fixture(kind: u16, soname: Option<&[u8]>) -> Vec<u8> {
    elf_image(true, false, kind, soname)
}

/// Return a minimal ELF image of type `kind`, with a `DT_SONAME` entry if
/// `soname` is given. `wide` selects 64-bit, and `big` selects big-endian.
///
/// The layout is the ELF header, three section headers at `0x40` (null,
/// `.dynamic`, `.dynstr`), the dynamic table at [`FIXTURE_DYNAMIC_AT`], and
/// the string table at [`FIXTURE_STRINGS_AT`].
#[cfg(test)]
fn elf_image(wide: bool, big: bool, kind: u16, soname: Option<&[u8]>) -> Vec<u8> {
    const SECTIONS_AT: usize = 0x40;
    let word = if wide { 8 } else { 4 };
    let strings = [b"\0".as_slice(), soname.unwrap_or_default(), b"\0"].concat();
    let mut dynamic = vec![
        (5_u64, FIXTURE_STRINGS_AT as u64),
        (10, strings.len() as u64),
    ];
    if soname.is_some() {
        dynamic.push((DT_SONAME, 1));
    }
    dynamic.push((0, 0));
    let mut bytes = vec![0_u8; FIXTURE_STRINGS_AT + strings.len()];
    let mut put = |at: usize, value: u64, size: usize| {
        let all = if big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        let field = if big { &all[8 - size..] } else { &all[..size] };
        if let Some(slot) = bytes.get_mut(at..at + size) {
            slot.copy_from_slice(field);
        }
    };
    let (shoff_at, shentsize_at, section_size) = if wide { (40, 58, 64) } else { (32, 46, 40) };
    let ident = [
        0x7f,
        b'E',
        b'L',
        b'F',
        1 + u8::from(wide),
        1 + u8::from(big),
        1,
    ];
    for (at, byte) in ident.into_iter().enumerate() {
        put(at, u64::from(byte), 1);
    }
    put(16, u64::from(kind), 2);
    put(18, 62, 2);
    put(20, 1, 4);
    put(shoff_at, SECTIONS_AT as u64, word);
    put(shentsize_at, section_size as u64, 2);
    put(shentsize_at + 2, 3, 2);
    // Section 1 is `.dynamic` (`SHT_DYNAMIC`), linked to section 2.
    let dynamic_size = (dynamic.len() * 2 * word) as u64;
    let section = |index: usize| SECTIONS_AT + index * section_size;
    let (offset_at, size_at, link_at, entsize_at) = if wide {
        (24, 32, 40, 56)
    } else {
        (16, 20, 24, 36)
    };
    put(section(1) + 4, SHT_DYNAMIC, 4);
    put(section(1) + offset_at, FIXTURE_DYNAMIC_AT as u64, word);
    put(section(1) + size_at, dynamic_size, word);
    put(section(1) + link_at, 2, 4);
    put(section(1) + entsize_at, (2 * word) as u64, word);
    // Section 2 is `.dynstr` (`SHT_STRTAB`).
    put(section(2) + 4, 3, 4);
    put(section(2) + offset_at, FIXTURE_STRINGS_AT as u64, word);
    put(section(2) + size_at, strings.len() as u64, word);
    for (index, (tag, value)) in dynamic.into_iter().enumerate() {
        put(FIXTURE_DYNAMIC_AT + index * 2 * word, tag, word);
        put(FIXTURE_DYNAMIC_AT + (index * 2 + 1) * word, value, word);
    }
    bytes.splice(FIXTURE_STRINGS_AT.., strings);
    bytes
}

/// The file offset of the dynamic table in [`elf_image`].
#[cfg(test)]
const FIXTURE_DYNAMIC_AT: usize = 0x100;

/// The file offset of the string table in [`elf_image`].
#[cfg(test)]
const FIXTURE_STRINGS_AT: usize = 0x140;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rcmake_host::PureHost;

    use super::*;

    fn bytes(text: &str) -> BString {
        text.into()
    }

    #[test]
    fn soname_guess_follows_guess_library_soname() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        let dir = Path::new("/lib");
        host.seed_file(&dir.join("libscript.so"), b"INPUT(-lm)\n")?;
        host.seed_file(
            &dir.join("libwith.so"),
            &elf_fixture(ET_DYN, Some(b"libwith.so.1")),
        )?;
        host.seed_file(&dir.join("libwithout.so"), &elf_fixture(ET_DYN, None))?;
        host.seed_file(&dir.join("libexec.so"), &elf_fixture(2, Some(b"x")))?;
        host.seed_file(&dir.join("libelf.so.1"), &elf_fixture(ET_DYN, None))?;
        host.symlink(Path::new("libbaz.so.1"), &dir.join("libbaz.so"))?;
        host.symlink(Path::new("other.so"), &dir.join("libqux.so"))?;
        host.symlink(Path::new("./libpath.so.1"), &dir.join("libpath.so"))?;
        host.symlink(Path::new("libsame.so"), &dir.join("libsame.so"))?;
        host.symlink(Path::new("libelf.so.1"), &dir.join("libelf.so"))?;
        let guess = |file: &str| guess_soname(&host, file.as_bytes());
        // A valid ELF shared object has a SONAME only with `DT_SONAME`.
        assert!(guess("/lib/libwith.so"));
        assert!(!guess("/lib/libwithout.so"));
        // `cmELF::GetSOName` reads only shared objects.
        assert!(!guess("/lib/libexec.so"));
        // For a valid ELF target, the symbolic link rule does not apply.
        assert!(!guess("/lib/libelf.so"));
        // A link to a longer bare name with the same start is a guessed SONAME,
        // even if the link target does not exist.
        assert!(guess("/lib/libbaz.so"));
        assert!(!guess("/lib/libqux.so"));
        assert!(!guess("/lib/libpath.so"));
        assert!(!guess("/lib/libsame.so"));
        // A GNU ld script and a missing file have no SONAME.
        assert!(!guess("/lib/libscript.so"));
        assert!(!guess("/lib/libmissing.so"));
        Ok(())
    }

    #[test]
    fn elf_soname_reads_each_class_and_byte_order() -> Result<(), Box<dyn std::error::Error>> {
        let host = PureHost::default();
        for wide in [false, true] {
            for big in [false, true] {
                let case = format!("wide={wide} big={big}");
                let with = Path::new("/lib/libwith.so");
                let without = Path::new("/lib/libwithout.so");
                let program = Path::new("/lib/program");
                host.seed_file(with, &elf_image(wide, big, ET_DYN, Some(b"libwith.so.1")))?;
                host.seed_file(without, &elf_image(wide, big, ET_DYN, None))?;
                host.seed_file(program, &elf_image(wide, big, 2, Some(b"x")))?;
                assert_eq!(elf_soname(&host, with), Some(true), "{case}");
                assert_eq!(elf_soname(&host, without), Some(false), "{case}");
                // `cmELF::GetSOName` reads only shared objects.
                assert_eq!(elf_soname(&host, program), Some(false), "{case}");
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_elf_files_follow_cmelf() -> Result<(), Box<dyn std::error::Error>> {
        let image = elf_image(true, false, ET_DYN, Some(b"libx.so.1"));
        let patched = |at: usize, value: &[u8]| {
            let mut bytes = image.clone();
            if let Some(slot) = bytes.get_mut(at..at + value.len()) {
                slot.copy_from_slice(value);
            }
            bytes
        };
        // Section 1 starts at `0x80`. Its size field is at `0x80 + 32`.
        let huge = (MAX_SECTION_SIZE + 16).to_le_bytes();
        let cases = [
            (
                "short header",
                image.get(..40).unwrap_or_default().to_vec(),
                None,
            ),
            (
                "cut section headers",
                image.get(..0xc0).unwrap_or_default().to_vec(),
                None,
            ),
            ("no type", patched(16, &[0, 0]), None),
            ("unknown type", patched(16, &[5, 0]), None),
            ("bad class", patched(4, &[3]), None),
            ("bad byte order", patched(5, &[0]), None),
            // A valid ELF file without a readable dynamic table or SONAME
            // string has no SONAME.
            (
                "cut dynamic table",
                image.get(..0x100).unwrap_or_default().to_vec(),
                Some(false),
            ),
            (
                "cut soname",
                image.get(..image.len() - 3).unwrap_or_default().to_vec(),
                Some(false),
            ),
            ("huge dynamic table", patched(0xa0, &huge), Some(false)),
            ("no entry size", patched(0x80 + 56, &[0; 8]), Some(false)),
            (
                "bad string table index",
                patched(0x80 + 40, &[9, 0, 0, 0]),
                Some(false),
            ),
        ];
        let host = PureHost::default();
        for (case, bytes, expected) in cases {
            let file = Path::new("/lib/libx.so");
            host.seed_file(file, &bytes)?;
            assert_eq!(elf_soname(&host, file), expected, "{case}");
        }
        Ok(())
    }

    #[test]
    fn malformed_elf_files_use_the_symlink_rule() -> Result<(), Box<dyn std::error::Error>> {
        let image = elf_image(true, false, ET_DYN, Some(b"libx.so.1"));
        let host = PureHost::default();
        let dir = Path::new("/lib");
        host.seed_file(
            &dir.join("libcut.so.1"),
            image.get(..0xc0).unwrap_or_default(),
        )?;
        host.symlink(Path::new("libcut.so.1"), &dir.join("libcut.so"))?;
        host.seed_file(
            &dir.join("libvalid.so.1"),
            image.get(..0x100).unwrap_or_default(),
        )?;
        host.symlink(Path::new("libvalid.so.1"), &dir.join("libvalid.so"))?;
        // `cmELF` rejects the cut section headers, so the link name decides.
        assert!(guess_soname(&host, b"/lib/libcut.so"));
        // A valid ELF file without a SONAME does not use the link name.
        assert!(!guess_soname(&host, b"/lib/libvalid.so"));
        Ok(())
    }

    #[test]
    fn directories_follow_their_constraints_depth_first() {
        // No constraint keeps the original order.
        assert_eq!(depth_first_order(&[vec![], vec![], vec![]]), [0, 1, 2]);
        // Node 2 must come before node 0.
        assert_eq!(depth_first_order(&[vec![2], vec![], vec![]]), [2, 0, 1]);
        // A cycle keeps a partial order.
        assert_eq!(depth_first_order(&[vec![1], vec![0]]), [1, 0]);
    }

    #[test]
    fn library_extensions_are_removed_like_cmake() {
        let names = |openbsd| LibraryNames {
            prefixes: vec![bytes("lib")],
            shared: vec![bytes(".so")],
            archive: vec![bytes(".a")],
            any: vec![bytes(".a"), bytes(".so")],
            openbsd,
        };
        let split = |openbsd, file: &str| {
            names(openbsd)
                .remove_extension(file.as_bytes())
                .map(|(base, extension)| {
                    (
                        String::from_utf8_lossy(base).into_owned(),
                        String::from_utf8_lossy(extension).into_owned(),
                    )
                })
        };
        assert_eq!(
            split(false, "libbar.so"),
            Some(("libbar".into(), ".so".into()))
        );
        assert_eq!(
            split(false, "libbar.a"),
            Some(("libbar".into(), ".a".into()))
        );
        assert_eq!(split(false, "libbar.so.1"), None);
        assert_eq!(
            split(true, "libbar.so.1.2"),
            Some(("libbar".into(), ".so".into()))
        );
        assert_eq!(split(false, "libbar.dll"), None);
    }

    #[test]
    fn shared_names_follow_the_cmake_pattern() {
        let prefixes = [bytes("lib")];
        let shared = [bytes(".so")];
        let name = |file: &str| {
            library_name(&prefixes, &shared, true, file.as_bytes())
                .map(|name| String::from_utf8_lossy(name).into_owned())
        };
        assert_eq!(name("libm.so").as_deref(), Some("m"));
        assert_eq!(name("libver.so.1.2").as_deref(), Some("ver"));
        assert_eq!(name("plain.so").as_deref(), Some("plain"));
        assert_eq!(name("libfoo.so.so").as_deref(), Some("foo.so"));
        assert_eq!(name("libfoo.so.x"), None);
        assert_eq!(name("librt.a"), None);
        assert_eq!(name("libc:x.so"), None);
    }

    #[test]
    fn static_names_have_no_version_except_on_openbsd() {
        let prefixes = [bytes("lib")];
        let archive = [bytes(".a")];
        assert_eq!(
            library_name(&prefixes, &archive, false, b"libz.a"),
            Some(b"z".as_slice())
        );
        assert_eq!(library_name(&prefixes, &archive, false, b"libz.a.1"), None);
        assert_eq!(
            library_name(&prefixes, &archive, true, b"libz.a.1"),
            Some(b"z".as_slice())
        );
    }
}

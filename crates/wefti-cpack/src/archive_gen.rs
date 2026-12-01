//! Generators for tar, ZIP, 7-Zip, and self-extracting archives.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use wefti_archive::{
    ArchiveFormat, CreateOptions, SevenZipCompression, ZipCompression, create_archive,
    create_prefixed_gzip_tar,
};
use wefti_base::BString;
use wefti_base::parse_source_date_epoch;
use wefti_host::path::to_native;
use wefti_host::{FileKind, Host};

use crate::config::CpackConfig;

mod stgz;

use crate::{
    ComponentGrouping, ComponentMembers, CpackError, InstalledComponent, PackageContext,
    PackageGenerator, error, safe_name,
};

/// Archive format of an [`ArchiveGenerator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    /// `TGZ`: gzip-compressed tar.
    Tgz,
    /// `TXZ`: xz-compressed tar.
    Txz,
    /// `TZST`: zstd-compressed tar.
    Tzst,
    /// `TBZ2`: bzip2-compressed tar.
    Tbz2,
    /// `TZ`: LZW-compressed tar (`compress`).
    Tz,
    /// `TAR`: uncompressed tar.
    Tar,
    /// `ZIP`.
    Zip,
    /// ZIP with deflate compression.
    ZipDeflate,
    /// ZIP without compression.
    ZipStore,
    /// ZIP with bzip2 compression.
    ZipBzip2,
    /// ZIP with LZMA compression.
    ZipLzma,
    /// ZIP with LZMA2 compression.
    ZipLzma2,
    /// ZIP with Zstandard compression.
    ZipZstd,
    /// 7-Zip with the selected compression method.
    SevenZip(SevenZipCompression),
    /// The default 7-Zip generator.
    SevenZipDefault,
    /// Self-extracting gzip tar.
    Stgz,
}

impl ArchiveKind {
    /// All archive generators.
    pub const ALL: [Self; 22] = [
        Self::Tgz,
        Self::Txz,
        Self::Tzst,
        Self::Tbz2,
        Self::Tz,
        Self::Tar,
        Self::Zip,
        Self::ZipDeflate,
        Self::ZipStore,
        Self::ZipBzip2,
        Self::ZipLzma,
        Self::ZipLzma2,
        Self::ZipZstd,
        Self::SevenZipDefault,
        Self::SevenZip(SevenZipCompression::Store),
        Self::SevenZip(SevenZipCompression::Deflate),
        Self::SevenZip(SevenZipCompression::Bzip2),
        Self::SevenZip(SevenZipCompression::Lzma),
        Self::SevenZip(SevenZipCompression::Lzma2),
        Self::SevenZip(SevenZipCompression::Zstd),
        Self::SevenZip(SevenZipCompression::Ppmd),
        Self::Stgz,
    ];

    /// Generator name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tgz => "TGZ",
            Self::Txz => "TXZ",
            Self::Tzst => "TZST",
            Self::Tbz2 => "TBZ2",
            Self::Tz => "TZ",
            Self::Tar => "TAR",
            Self::Zip => "ZIP",
            Self::ZipDeflate => "ZIP_DEFLATE",
            Self::ZipStore => "ZIP_STORE",
            Self::ZipBzip2 => "ZIP_BZ2",
            Self::ZipLzma => "ZIP_LZMA",
            Self::ZipLzma2 => "ZIP_LZMA2",
            Self::ZipZstd => "ZIP_ZSTD",
            Self::SevenZipDefault => "7Z",
            Self::SevenZip(compression) => match compression {
                SevenZipCompression::Store => "7Z_STORE",
                SevenZipCompression::Deflate => "7Z_DEFLATE",
                SevenZipCompression::Bzip2 => "7Z_BZ2",
                SevenZipCompression::Lzma => "7Z_LZMA",
                SevenZipCompression::Lzma2 => "7Z_LZMA2",
                SevenZipCompression::Zstd => "7Z_ZSTD",
                SevenZipCompression::Ppmd => "7Z_PPMD",
            },
            Self::Stgz => "STGZ",
        }
    }

    /// Package file extension.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Tgz => ".tar.gz",
            Self::Txz => ".tar.xz",
            Self::Tzst => ".tar.zst",
            Self::Tbz2 => ".tar.bz2",
            Self::Tz => ".tar.Z",
            Self::Tar => ".tar",
            Self::Zip
            | Self::ZipDeflate
            | Self::ZipStore
            | Self::ZipBzip2
            | Self::ZipLzma
            | Self::ZipLzma2
            | Self::ZipZstd => ".zip",
            Self::SevenZipDefault | Self::SevenZip(_) => ".7z",
            Self::Stgz => ".sh",
        }
    }

    const fn format(self, threads: u32) -> ArchiveFormat {
        match self {
            Self::Tgz => ArchiveFormat::TarGz,
            Self::Txz => ArchiveFormat::TarXz,
            Self::Tzst => ArchiveFormat::TarZstd,
            Self::Tbz2 => ArchiveFormat::TarBz2,
            Self::Tz => ArchiveFormat::TarZ,
            Self::Tar => ArchiveFormat::Tar,
            Self::Zip | Self::ZipDeflate => ArchiveFormat::Zip,
            Self::ZipStore => ArchiveFormat::ZipStored,
            Self::ZipBzip2 => ArchiveFormat::ZipCompressed(ZipCompression::Bzip2),
            Self::ZipLzma => ArchiveFormat::ZipCompressed(ZipCompression::Lzma),
            Self::ZipLzma2 => ArchiveFormat::ZipCompressed(ZipCompression::Xz),
            Self::ZipZstd => ArchiveFormat::ZipCompressed(ZipCompression::Zstd),
            Self::SevenZipDefault => ArchiveFormat::SevenZip {
                compression: SevenZipCompression::Lzma,
                threads,
            },
            Self::SevenZip(compression) => ArchiveFormat::SevenZip {
                compression,
                threads,
            },
            Self::Stgz => ArchiveFormat::TarGz,
        }
    }
}

/// A CPack archive generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveGenerator {
    /// Archive format.
    pub kind: ArchiveKind,
}

impl PackageGenerator for ArchiveGenerator {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn extension(&self) -> &'static str {
        self.kind.extension()
    }

    fn package(&self, cx: &PackageContext<'_>) -> Result<Vec<PathBuf>, CpackError> {
        self.package_with(cx, None)
    }

    fn package_from_stage(
        &self,
        cx: &PackageContext<'_>,
        members: &ComponentMembers,
    ) -> Result<Vec<PathBuf>, CpackError> {
        self.package_with(cx, Some(members))
    }
}

impl ArchiveGenerator {
    fn package_with(
        &self,
        cx: &PackageContext<'_>,
        members: Option<&ComponentMembers>,
    ) -> Result<Vec<PathBuf>, CpackError> {
        let cfg = CpackConfig {
            vars: cx.vars.clone(),
        };
        let archive_name = cfg
            .get(b"CPACK_ARCHIVE_FILE_NAME")
            .filter(|name| archive_name_is_set(name))
            .unwrap_or(cx.file_name);
        let extension = cfg
            .get(b"CPACK_ARCHIVE_FILE_EXTENSION")
            .filter(|ext| !ext.is_empty())
            .map_or_else(
                || self.extension().into(),
                |ext| {
                    if ext.starts_with(b".") {
                        BString::from(ext)
                    } else {
                        format!(".{}", BString::from(ext)).into()
                    }
                },
            );
        let compression_level = cfg
            .get(b"CPACK_ARCHIVE_COMPRESSION_LEVEL")
            .or_else(|| cfg.get(b"CPACK_COMPRESSION_LEVEL"))
            .map(|level| level_number(level, "CPACK_ARCHIVE_COMPRESSION_LEVEL"))
            .transpose()?;
        let threads = cfg
            .get(b"CPACK_ARCHIVE_THREADS")
            .or_else(|| cfg.get(b"CPACK_THREADS"))
            .map(|value| level_number::<i32>(value, "CPACK_ARCHIVE_THREADS"))
            .transpose()?
            .unwrap_or(1)
            .unsigned_abs();
        // CPack uses zero for times before the Unix epoch.
        let mtime = cx
            .host
            .env_get(b"SOURCE_DATE_EPOCH")
            .and_then(|value| parse_source_date_epoch(&value))
            .map(|epoch| u64::try_from(epoch).unwrap_or_default());
        let options = CreateOptions {
            format: self.kind.format(threads),
            mtime,
            compression_level,
            verbose: false,
        };
        let header = (self.kind == ArchiveKind::Stgz)
            .then(|| stgz::header(cx, &cfg))
            .transpose()?;
        let header = header.as_ref().map(|header| header.as_slice());
        let _canon_work = cx.expected_work_root()?;
        let canon_staging = cx.expected_staging_root()?;
        // Components that the install recorded do not depend on the configuration that
        // the pre-build scripts leave.
        let archives = match members.filter(|members| !members.is_empty()) {
            Some(members) => recorded_archives(cx, &cfg, archive_name, self.name(), members)?,
            None => component_archives(&cfg, archive_name, self.name())?,
        };
        if archives.is_empty() {
            crate::source::validate_staged_tree(
                cx.host,
                cx.staging_dir,
                &canon_staging,
                &[],
                crate::source::SymlinkPolicy::PreserveLiteral,
                false,
            )?;
            let (base, inputs) = if header.is_none()
                && (cfg.get(b"CPACK_INCLUDE_TOPLEVEL_DIRECTORY").is_none()
                    || cfg.on(b"CPACK_INCLUDE_TOPLEVEL_DIRECTORY"))
            {
                let parent = cx
                    .staging_dir
                    .parent()
                    .ok_or_else(|| error("Missing parent directory for the staging directory"))?;
                let prefix = safe_name(cx.file_name)?;
                let inputs = children(cx.host, cx.staging_dir)?
                    .into_iter()
                    .map(|child| prefix.join(child))
                    .collect();
                (parent.to_owned(), inputs)
            } else {
                (
                    cx.staging_dir.to_owned(),
                    children(cx.host, cx.staging_dir)?,
                )
            };
            let path = archive_path(cx, archive_name, &extension)?;
            write_archive(cx, &path, &base, &inputs, &options, header)?;
            return Ok(vec![path]);
        }

        let mut used_paths = BTreeSet::new();
        let paths = archives
            .iter()
            .map(|archive| {
                let path = archive_path(cx, &archive.name, &extension)?;
                if !used_paths.insert(path.clone()) {
                    return Err(error(format!(
                        "Duplicate CPack archive name: {}",
                        path.display()
                    )));
                }
                Ok(path)
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (archive, path) in archives.iter().zip(&paths) {
            let output = ArchiveOutput {
                path,
                options: &options,
                header,
            };
            match &archive.source {
                ArchiveSource::Live(roots) => {
                    let prefix = component_prefix(cx, &cfg)?;
                    write_component_archive(cx, &canon_staging, &output, &prefix, roots)?;
                }
                ArchiveSource::Recorded(roots) => {
                    write_recorded_archive(cx, &canon_staging, &output, roots)?;
                }
            }
        }
        Ok(paths)
    }
}

struct ArchiveOutput<'a> {
    path: &'a Path,
    options: &'a CreateOptions,
    header: Option<&'a [u8]>,
}

struct ComponentArchive {
    name: BString,
    source: ArchiveSource,
}

enum ArchiveSource {
    /// Component roots relative to the staging directory, scanned when packaging.
    Live(Vec<PathBuf>),
    /// Recorded archive paths below each component directory.
    Recorded(Vec<RecordedRoot>),
}

struct RecordedRoot {
    dir: PathBuf,
    expected_canon: Option<PathBuf>,
    paths: Vec<PathBuf>,
}

/// Group the recorded components according to `CPACK_COMPONENTS_GROUPING`. CPack reads each
/// component from `<staging>/<component>` and adds its prefix to each recorded path.
fn recorded_archives(
    cx: &PackageContext<'_>,
    cfg: &CpackConfig,
    base: &[u8],
    generator: &str,
    members: &[InstalledComponent],
) -> Result<Vec<ComponentArchive>, CpackError> {
    let prefix = recorded_prefix(cx, cfg)?;
    let root = |component: &InstalledComponent| {
        let dir = cx
            .staging_dir
            .join(crate::stage::component_dir(&component.name));
        let expected_canon = component
            .staged_roots
            .iter()
            .find(|staged| staged.root == dir && !staged.canon_root.as_os_str().is_empty())
            .map(|staged| staged.canon_root.clone());
        RecordedRoot {
            dir,
            expected_canon,
            paths: component
                .files
                .iter()
                .map(|file| prefix.join(file))
                .collect(),
        }
    };
    let grouping = crate::stage::grouping(cfg);
    if grouping == ComponentGrouping::AllComponentsInOne {
        let mut components = members.iter().collect::<Vec<_>>();
        wefti_base::sort::sort_by_dyn(&mut components, &mut |left, right| {
            left.name.cmp(&right.name)
        });
        return Ok(vec![ComponentArchive {
            name: base.into(),
            source: ArchiveSource::Recorded(components.into_iter().map(&root).collect()),
        }]);
    }
    let mut groups: BTreeMap<&[u8], Vec<RecordedRoot>> = BTreeMap::new();
    let mut singles: BTreeMap<&[u8], RecordedRoot> = BTreeMap::new();
    for component in members {
        match component
            .group
            .as_ref()
            .filter(|_| grouping == ComponentGrouping::OnePerGroup)
        {
            Some(group) => groups
                .entry(group.as_slice())
                .or_default()
                .push(root(component)),
            None => {
                singles.insert(component.name.as_slice(), root(component));
            }
        }
    }
    Ok(groups
        .into_iter()
        .map(|(group, roots)| ComponentArchive {
            name: component_archive_name(cfg, base, group, generator, "COMPONENT_GROUP"),
            source: ArchiveSource::Recorded(roots),
        })
        .chain(singles.into_iter().map(|(name, root)| ComponentArchive {
            name: component_archive_name(cfg, base, name, generator, "COMPONENT"),
            source: ArchiveSource::Recorded(vec![root]),
        }))
        .collect())
}

/// CPack adds the top-level directory and an absolute packaging prefix without its
/// leading slash.
fn recorded_prefix(cx: &PackageContext<'_>, cfg: &CpackConfig) -> Result<PathBuf, CpackError> {
    let mut prefix = if cfg.on(b"CPACK_COMPONENT_INCLUDE_TOPLEVEL_DIRECTORY") {
        safe_name(cx.file_name)?
    } else {
        PathBuf::new()
    };
    if let Some(install) = cfg
        .get(b"CPACK_PACKAGING_INSTALL_PREFIX")
        .and_then(|value| value.strip_prefix(b"/"))
        .filter(|value| !value.is_empty())
    {
        prefix.extend(crate::stage::relative_install_path(install)?.iter());
    }
    Ok(prefix)
}

fn component_archives(
    cfg: &CpackConfig,
    base: &[u8],
    generator: &str,
) -> Result<Vec<ComponentArchive>, CpackError> {
    let grouping = crate::stage::grouping(cfg);
    let mut seen = BTreeSet::new();
    let mut groups: BTreeMap<BString, Vec<PathBuf>> = BTreeMap::new();
    let mut singles: BTreeMap<BString, Vec<PathBuf>> = BTreeMap::new();
    let projects = cfg.list(b"CPACK_INSTALL_CMAKE_PROJECTS");
    for [_, _, selection, subdir] in projects.as_chunks::<4>().0 {
        let components = crate::stage::package_components(cfg, selection);
        if components.is_empty() {
            continue;
        }
        let subdir = crate::stage::relative_install_path(subdir)?;
        for component in components {
            let root = subdir.join(crate::stage::component_dir(&component));
            if !seen.insert((component.clone(), root.clone())) {
                continue;
            }
            if grouping == ComponentGrouping::OnePerGroup
                && let Some(group) = crate::stage::component_group(cfg, &component)
            {
                groups.entry(group.into()).or_default().push(root);
            } else {
                singles.entry(component).or_default().push(root);
            }
        }
    }
    if grouping == ComponentGrouping::AllComponentsInOne && !singles.is_empty() {
        return Ok(vec![ComponentArchive {
            name: base.into(),
            source: ArchiveSource::Live(singles.into_values().flatten().collect()),
        }]);
    }
    Ok(groups
        .into_iter()
        .map(|(group, roots)| ComponentArchive {
            name: component_archive_name(cfg, base, &group, generator, "COMPONENT_GROUP"),
            source: ArchiveSource::Live(roots),
        })
        .chain(
            singles
                .into_iter()
                .map(|(component, roots)| ComponentArchive {
                    name: component_archive_name(cfg, base, &component, generator, "COMPONENT"),
                    source: ArchiveSource::Live(roots),
                }),
        )
        .collect())
}

fn component_archive_name(
    cfg: &CpackConfig,
    base: &[u8],
    name: &[u8],
    generator: &str,
    scope: &str,
) -> BString {
    let upper = BString::from(name.to_ascii_uppercase());
    let variable = format!("CPACK_ARCHIVE_{upper}_FILE_NAME");
    if let Some(name) = cfg
        .get(variable.as_bytes())
        .filter(|name| archive_name_is_set(name))
    {
        return name.into();
    }
    let display = format!("CPACK_{generator}_USE_DISPLAY_NAME_IN_FILENAME");
    let suffix = if cfg.on(display.as_bytes()) {
        let variable = format!("CPACK_{scope}_{upper}_DISPLAY_NAME");
        cfg.get(variable.as_bytes()).unwrap_or(name)
    } else {
        name
    };
    [base, b"-", suffix].concat().into()
}

fn archive_name_is_set(name: &[u8]) -> bool {
    !name.is_empty() && name != b"NOTFOUND" && !name.ends_with(b"-NOTFOUND")
}

fn component_workspace(cx: &PackageContext<'_>) -> Result<PathBuf, CpackError> {
    static NEXT_WORKSPACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..100 {
        let index = NEXT_WORKSPACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = cx.staging_dir.join(format!(
            ".wefti-components-{}-{index}",
            cx.host.system().pid
        ));
        match cx.host.create_private_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(error("Cannot create a CPack component workspace"))
}

fn component_prefix(cx: &PackageContext<'_>, cfg: &CpackConfig) -> Result<PathBuf, CpackError> {
    let mut prefix = if cfg.on(b"CPACK_COMPONENT_INCLUDE_TOPLEVEL_DIRECTORY") {
        safe_name(cx.file_name)?
    } else {
        PathBuf::new()
    };
    let install_prefix = crate::stage::project_install_prefix(cfg);
    prefix.extend(crate::stage::relative_install_path(install_prefix)?.iter());
    Ok(prefix)
}

fn component_root(
    cx: &PackageContext<'_>,
    canon_staging: &Path,
    root: &Path,
    expected_canon: Option<&Path>,
) -> Result<PathBuf, CpackError> {
    let rel = root.strip_prefix(cx.staging_dir).map_err(|_| {
        error(format!(
            "Failed to change working directory to {}",
            root.display()
        ))
    })?;
    if !rel.as_os_str().is_empty() {
        let kind = crate::source::verify_contained_path(
            cx.host,
            cx.staging_dir,
            canon_staging,
            rel,
            crate::source::SymlinkPolicy::Reject,
            false,
        )
        .map_err(|err| {
            error(format!(
                "Failed to change working directory to {}: {err}",
                root.display()
            ))
        })?;
        if kind != FileKind::Dir {
            return Err(error(format!(
                "Failed to change working directory to {}",
                root.display()
            )));
        }
    }
    let canon_root = match expected_canon {
        Some(expected) => crate::source::verify_expected_root(cx.host, root, expected)?,
        None => crate::source::canonical_checked_root(cx.host, root).map_err(|err| {
            error(format!(
                "Failed to change working directory to {}: {err}",
                root.display()
            ))
        })?,
    };
    if !canon_root.starts_with(canon_staging) {
        return Err(error(format!(
            "CPack component staging root escapes staging directory: {}",
            root.display()
        )));
    }
    Ok(canon_root)
}

fn write_component_archive(
    cx: &PackageContext<'_>,
    canon_staging: &Path,
    output: &ArchiveOutput<'_>,
    prefix: &Path,
    roots: &[PathBuf],
) -> Result<(), CpackError> {
    let ArchiveOutput {
        path,
        options,
        header,
    } = *output;
    let Some((first, rest)) = roots.split_first() else {
        return Err(error("CPack component group is empty"));
    };
    let first = cx.staging_dir.join(first);
    let component_inputs = |root: &Path| -> Result<Vec<PathBuf>, CpackError> {
        let canon_root = component_root(cx, canon_staging, root, None)?;
        let start = if !prefix.as_os_str().is_empty() {
            let kind = crate::source::verify_contained_path(
                cx.host,
                root,
                &canon_root,
                prefix,
                crate::source::SymlinkPolicy::Reject,
                false,
            )?;
            if kind != FileKind::Dir {
                return Err(error(format!(
                    "CPack expected an install prefix directory at {}",
                    root.join(prefix).display()
                )));
            }
            root.join(prefix)
        } else {
            root.to_owned()
        };
        crate::source::validate_dir_subtree(
            cx.host,
            root,
            &canon_root,
            &start,
            crate::source::SymlinkPolicy::PreserveLiteral,
            false,
        )?;
        Ok(children(cx.host, &start)?
            .into_iter()
            .map(|file| prefix.join(file))
            .collect())
    };
    if rest.is_empty() {
        let inputs = component_inputs(&first)?;
        return write_archive(cx, path, &first, &inputs, options, header);
    }
    let merged = component_workspace(cx)?;
    let result: Result<(), CpackError> = (|| {
        let mut seen = BTreeSet::new();
        let mut inputs = Vec::new();
        for root in std::iter::once(first).chain(rest.iter().map(|root| cx.staging_dir.join(root)))
        {
            inputs.extend(
                component_inputs(&root)?
                    .into_iter()
                    .filter(|file| seen.insert(file.clone())),
            );
            crate::source::merge_component(cx.host, &root, &merged)?;
        }
        write_archive(cx, path, &merged, &inputs, options, header)
    })();
    let cleanup = cx.host.remove_dir_all(&merged);
    result?;
    cleanup?;
    Ok(())
}

/// Archive only the paths that the component installs recorded, with their current data.
fn write_recorded_archive(
    cx: &PackageContext<'_>,
    canon_staging: &Path,
    output: &ArchiveOutput<'_>,
    roots: &[RecordedRoot],
) -> Result<(), CpackError> {
    let sets = roots
        .iter()
        .map(|root| root.paths.iter().cloned().collect::<BTreeSet<_>>())
        .collect::<Vec<_>>();
    let mut members = BTreeSet::new();
    let mut canon_roots = Vec::with_capacity(roots.len());
    let mut complete = true;
    for (root, recorded) in roots.iter().zip(&sets) {
        let canon_root =
            component_root(cx, canon_staging, &root.dir, root.expected_canon.as_deref())?;
        complete &= check_recorded(cx.host, &root.dir, &canon_root, recorded)?;
        canon_roots.push(canon_root);
        members.extend(recorded.iter().cloned());
    }
    let inputs = top_members(&members, roots.iter().flat_map(|root| &root.paths));
    if complete && let [root] = roots {
        return write_archive(
            cx,
            output.path,
            &root.dir,
            &inputs,
            output.options,
            output.header,
        );
    }
    let merged = component_workspace(cx)?;
    let result: Result<(), CpackError> = (|| {
        for ((root, recorded), canon_root) in roots.iter().zip(&sets).zip(&canon_roots) {
            crate::source::merge_recorded(cx.host, &root.dir, canon_root, recorded, &merged)?;
        }
        write_archive(
            cx,
            output.path,
            &merged,
            &inputs,
            output.options,
            output.header,
        )
    })();
    let cleanup = cx.host.remove_dir_all(&merged);
    result?;
    cleanup?;
    Ok(())
}

/// Check that each recorded path exists below real directories inside `root` and that any
/// payload symlinks stay within `root`. Returns whether every child of each recorded
/// directory is also recorded.
fn check_recorded(
    host: &dyn Host,
    root: &Path,
    canon_root: &Path,
    recorded: &BTreeSet<PathBuf>,
) -> Result<bool, CpackError> {
    let mut complete = true;
    for member in recorded {
        let kind = crate::source::verify_contained_path(
            host,
            root,
            canon_root,
            member,
            crate::source::SymlinkPolicy::PreserveLiteral,
            false,
        )?;
        if kind == FileKind::Dir {
            let path = root.join(member);
            complete &= children(host, &path)?
                .iter()
                .all(|child| recorded.contains(&member.join(child)));
        }
    }
    Ok(complete)
}

/// List the recorded paths without a recorded ancestor in recorded order. The archive
/// adds each recorded directory with its recorded children.
fn top_members<'a>(
    members: &BTreeSet<PathBuf>,
    ordered: impl Iterator<Item = &'a PathBuf>,
) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    ordered
        .filter(|path| {
            path.ancestors()
                .skip(1)
                .all(|ancestor| !members.contains(ancestor))
                && seen.insert(*path)
        })
        .cloned()
        .collect()
}

fn level_number<T: std::str::FromStr>(value: &[u8], variable: &str) -> Result<T, CpackError> {
    std::str::from_utf8(value)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .ok_or_else(|| {
            error(format!(
                "Invalid numeric value for {variable}: {}",
                BString::from(value)
            ))
        })
}

fn children(host: &dyn Host, path: &Path) -> Result<Vec<PathBuf>, CpackError> {
    let mut entries = host.read_dir(path)?;
    wefti_base::sort::sort_unstable_by_dyn(&mut entries, &mut |left, right| {
        left.name.cmp(&right.name)
    });
    Ok(entries
        .into_iter()
        .filter(|entry| !entry.name.starts_with(b"._"))
        .map(|entry| to_native(&entry.name))
        .collect())
}

fn archive_path(
    cx: &PackageContext<'_>,
    name: &[u8],
    extension: &[u8],
) -> Result<PathBuf, CpackError> {
    let name = [name, extension].concat();
    Ok(cx.output_dir.join(safe_name(&name)?))
}

fn write_archive(
    cx: &PackageContext<'_>,
    path: &Path,
    base: &Path,
    inputs: &[PathBuf],
    options: &CreateOptions,
    header: Option<&[u8]>,
) -> Result<(), CpackError> {
    crate::stage::clear_output_file(cx.host, path)?;
    if let Some(header) = header {
        create_prefixed_gzip_tar(cx.host, path, base, inputs, options, header)
            .map_err(|err| error(err.message))?;
        cx.host.set_permissions(path, 0o755)?;
    } else {
        create_archive(cx.host, path, base, inputs, options).map_err(|err| error(err.message))?;
    }
    Ok(())
}

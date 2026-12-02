//! The programs and directories that a generation skip may run.
//!
//! A sidecar is a file in the build tree. Its checksum finds an accidental
//! change, but not a deliberate one. Thus a skip runs no program and uses no
//! working directory only because the sidecar names it. Each query process
//! ([`Query`]) and the Ninja `restat` run must use a program that the live
//! configure state names. A query must use the live build or source directory,
//! a directory below either one, or the exact initial working directory.
//! Otherwise, a full generation runs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use wefti_base::{BString, list, truth};
use wefti_gen_ninja::RerunManifestInfo;
use wefti_genex::ConfigId;
use wefti_host::{Host, path};
use wefti_model::{DirId, ProjectModel, TargetKind};

use super::observe::Query;

/// Variables that name a tool that the generation queries: the `strip` of the
/// install rules and the Ninja program.
const TOOL_VARIABLES: &[&[u8]] = &[b"CMAKE_STRIP", b"CMAKE_MAKE_PROGRAM"];

/// Target properties that name a Qt tool of `AUTOGEN`.
const TOOL_PROPERTIES: &[&[u8]] = &[
    b"AUTOMOC_EXECUTABLE",
    b"AUTORCC_EXECUTABLE",
    b"AUTOUIC_EXECUTABLE",
];

/// Names of the Qt tool targets of `AUTOGEN`, as `Qt<N>::<tool>` or as the
/// targets of a Qt build.
const QT_TOOLS: &[&str] = &["moc", "rcc", "uic"];

/// The programs and directories of the live configure state.
pub(super) struct TrustedQueries {
    /// Each tool path that the live state names.
    programs: BTreeSet<BString>,
    /// The program of the Ninja `restat` run, as the generation selects it.
    make_program: Option<BString>,
    /// The live build directory and the live source directory.
    roots: Vec<PathBuf>,
    /// The initial working directory, when it is an absolute path.
    initial_cwd: Option<PathBuf>,
}

impl TrustedQueries {
    /// Collect the tools and directories of the live `model`. `bin` is the build
    /// directory of this configure.
    pub(super) fn new(model: &ProjectModel, host: &dyn Host, bin: &Path) -> Self {
        let mut programs = BTreeSet::new();
        let mut add = |value: &BString| {
            if !value.is_empty() && !truth::is_off(value) {
                programs.insert(value.clone());
            }
        };
        for (id, _) in model.dirs() {
            for name in TOOL_VARIABLES {
                if let Some(value) = definition(model, id, name) {
                    add(value);
                }
            }
        }
        let mut configs = vec![ConfigId::default()];
        for name in [&b"CMAKE_CONFIGURATION_TYPES"[..], b"CMAKE_BUILD_TYPE"] {
            if let Some(value) = definition(model, DirId::ROOT, name) {
                configs.extend(
                    list::split(value, list::Empty::Drop)
                        .into_iter()
                        .map(ConfigId),
                );
            }
        }
        for (_, target) in model.targets() {
            for name in TOOL_PROPERTIES {
                // A value with a generator expression is not a path to compare.
                if let Some(value) = target.props.get(name)
                    && !value.windows(2).any(|pair| pair == b"$<")
                {
                    add(value);
                }
            }
            let tool = target
                .name
                .rsplit(|byte| *byte == b':')
                .next()
                .unwrap_or_default();
            if target.kind == TargetKind::Executable
                && QT_TOOLS.iter().any(|name| tool == name.as_bytes())
            {
                for config in &configs {
                    if let Some(file) =
                        wefti_resolve::lower::compute_artifacts(model, target, config).file
                    {
                        add(&file);
                    }
                }
            }
        }
        // `Programs::new` of the Ninja generator: the variable, else the
        // environment.
        let make_program = model
            .definition(DirId::ROOT, b"CMAKE_MAKE_PROGRAM")
            .filter(|value| !value.is_empty())
            .cloned()
            .or_else(|| {
                host.env_get(b"CMAKE_MAKE_PROGRAM")
                    .filter(|value| !value.is_empty())
            });
        let root = model.dir(DirId::ROOT);
        let roots = [
            Some(bin.to_path_buf()),
            Some(path::to_native(&root.binary_dir)),
            Some(path::to_native(&root.source_dir)),
        ]
        .into_iter()
        .flatten()
        .filter(|dir| dir.is_absolute())
        .collect();
        Self {
            programs,
            make_program,
            roots,
            initial_cwd: initial_cwd(host),
        }
    }

    /// Collect the tools and directories of a configure that did not evaluate the
    /// listfiles (R0): the tool variables of `cache`, the build directory `bin`,
    /// and the source directory `source`. A tool that only a listfile names is not
    /// trusted, so a skip that runs it falls back to a full configure.
    pub(super) fn from_cache(
        cache: &wefti_model::Cache,
        host: &dyn Host,
        bin: &Path,
        source: &Path,
    ) -> Self {
        let value = |name: &[u8]| {
            cache
                .get(name)
                .map(|entry| entry.value.clone())
                .filter(|value| !value.is_empty() && !truth::is_off(value))
        };
        let programs = TOOL_VARIABLES
            .iter()
            .filter_map(|name| value(name))
            .collect();
        let make_program = value(b"CMAKE_MAKE_PROGRAM").or_else(|| {
            host.env_get(b"CMAKE_MAKE_PROGRAM")
                .filter(|value| !value.is_empty())
        });
        let roots = [bin, source]
            .into_iter()
            .filter(|dir| dir.is_absolute())
            .map(Path::to_path_buf)
            .collect();
        Self {
            programs,
            make_program,
            roots,
            initial_cwd: initial_cwd(host),
        }
    }

    /// Return `true` if `query` runs a live tool in a live directory.
    pub(super) fn admits(&self, query: &Query) -> bool {
        self.programs.contains(query.program()) && self.inside_roots(query.cwd())
    }

    /// Return `true` if the `restat` run of `rerun` runs the live make program.
    pub(super) fn admits_restat(&self, rerun: &RerunManifestInfo) -> bool {
        rerun
            .programs
            .first()
            .is_none_or(|program| self.make_program.as_ref() == Some(program))
    }

    /// Return `true` if `dir` is within a live root or is the initial working directory.
    fn inside_roots(&self, dir: &Path) -> bool {
        absolute_without_dot_components(dir)
            && (self.initial_cwd.as_deref() == Some(dir)
                || self.roots.iter().any(|root| dir.starts_with(root)))
    }
}

fn initial_cwd(host: &dyn Host) -> Option<PathBuf> {
    let dir = host.initial_cwd();
    absolute_without_dot_components(&dir).then_some(dir)
}

fn absolute_without_dot_components(dir: &Path) -> bool {
    // Path::components omits interior `.` components.
    dir.is_absolute()
        && !dir
            .as_os_str()
            .as_encoded_bytes()
            .split(|&byte| byte == b'/' || (cfg!(windows) && byte == b'\\'))
            .any(|part| matches!(part, b"." | b".."))
}

/// The value of the variable `name` in the directory `dir`: its definition, or
/// a directory or global property of the same name, as the generation reads it.
fn definition<'a>(model: &'a ProjectModel, dir: DirId, name: &[u8]) -> Option<&'a BString> {
    model
        .definition(dir, name)
        .or_else(|| {
            model
                .ancestors(dir)
                .find_map(|ancestor| model.dir(ancestor).props.get(name))
        })
        .or_else(|| model.global.props.get(name))
}

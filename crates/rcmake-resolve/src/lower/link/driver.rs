use std::borrow::Cow;

use indexmap::IndexSet;
use rcmake_base::{BString, ByteSlice, list, shell::quote, truth};
use rcmake_genex::ConfigId;
use rcmake_host::{ReadRange, WriteMode, path};
use rcmake_model::{DirId, ProjectModel, Target, TargetKind};

use crate::{
    ArtifactSet, Invocation, ResolveError,
    lower::{
        artifacts::build_relative,
        definition, join, object_dir,
        policy_flags::Flags,
        shell::{direct, join_words, simple_args, windows_arguments, windows_host},
    },
    usage::UsageResolver,
    usage::link_options::{Wrapper, shell_arguments},
};

pub(super) struct LinkerDriver<'a> {
    wrapper: Wrapper<'a>,
    windows: bool,
}

impl<'a> LinkerDriver<'a> {
    pub(super) fn new(model: &'a ProjectModel, target: &Target, language: &[u8]) -> Self {
        Self {
            wrapper: Wrapper::new(model, target, language, b"LINKER"),
            windows: windows_host(model, target.dir),
        }
    }

    fn quote_arg(&self, arg: &[u8]) -> BString {
        if self.windows {
            quote(arg)
        } else {
            super::super::shell::cmake_posix_quote(arg)
        }
    }

    pub(super) fn driver_flags(&self, flags: &[u8]) -> BString {
        if self.windows {
            join_words(windows_arguments(flags).iter().map(|arg| quote(arg)))
        } else {
            flags.into()
        }
    }

    pub(super) fn flag_string(&self, flags: &[u8]) -> Result<BString, ResolveError> {
        let args = if self.windows {
            Some(windows_arguments(flags))
        } else {
            simple_args(flags)
        };
        let Some(args) = args else {
            return Ok(flags.into());
        };
        args.iter()
            .map(|arg| {
                if arg.starts_with(b"LINKER:") {
                    self.argument(arg)
                } else {
                    Ok(self.quote_arg(arg))
                }
            })
            .collect::<Result<Vec<_>, _>>()
            .map(join_words)
    }

    pub(super) fn depfile_flags(
        &self,
        flags: &[u8],
        path: &[u8],
    ) -> Result<Vec<BString>, ResolveError> {
        list::split(flags, list::Empty::Drop)
            .into_iter()
            .map(|flag| {
                let args = if flag.starts_with(b"LINKER:") {
                    self.wrapper.expand(&flag)?
                } else if self.windows {
                    windows_arguments(&flag)
                } else {
                    simple_args(&flag).unwrap_or_else(|| vec![flag])
                };
                Ok(join_words(args.iter().map(|arg| {
                    self.quote_arg(&arg.replace(b"<DEP_FILE>", path))
                })))
            })
            .collect()
    }

    pub(super) fn argument(&self, argument: &[u8]) -> Result<BString, ResolveError> {
        if let Some(payload) = argument.strip_prefix(b"SHELL:") {
            let mut args = Vec::new();
            for word in shell_arguments(payload) {
                args.extend(self.wrapper.expand(&word)?);
            }
            return Ok(join_words(args.iter().map(|arg| self.quote_arg(arg))));
        }
        if !argument.starts_with(b"LINKER:") {
            return Ok(argument.into());
        }
        self.wrapper
            .expand(argument)
            .map(|args| join_words(args.iter().map(|arg| self.quote_arg(arg))))
    }
}

pub(super) fn without_empty_output_flags<'a>(
    template: &'a [u8],
    artifacts: &ArtifactSet,
) -> Cow<'a, [u8]> {
    let mut rule = Cow::Borrowed(template);
    for (suffix, output) in [
        (b"pdb:<TARGET_PDB>".as_slice(), &artifacts.pdb_file),
        (b"implib:<TARGET_IMPLIB>", &artifacts.import_file),
    ] {
        if output.is_none() {
            for prefix in [b"/".as_slice(), b"-"] {
                for suffix in [suffix.to_vec(), suffix.to_ascii_uppercase()] {
                    let flag = [prefix, &suffix].concat();
                    if rule.find(&flag).is_some() {
                        rule = Cow::Owned(rule.replace(&flag, b""));
                    }
                }
            }
        }
    }
    rule
}

#[derive(Default)]
pub(super) struct DefinitionFile {
    pub(super) flag: Option<BString>,
    pub(super) invocation: Option<Invocation>,
    pub(super) inputs: Vec<BString>,
}

pub(super) fn target_definition_files(
    model: &ProjectModel,
    target: &Target,
    sources: Option<&IndexSet<BString>>,
    dll_platform: bool,
) -> Vec<BString> {
    let eligible = match target.kind {
        TargetKind::SharedLibrary | TargetKind::ModuleLibrary => true,
        TargetKind::Executable => {
            dll_platform
                || target
                    .props
                    .get(b"ENABLE_EXPORTS")
                    .is_some_and(|value| truth::is_on(value))
        }
        _ => false,
    };
    if !eligible {
        return Vec::new();
    }
    let directory = model.dir(target.dir);
    let fallback;
    let sources = if let Some(sources) = sources {
        sources
    } else {
        fallback = target
            .sources
            .iter()
            .map(|source| join(&directory.source_dir, &source.value))
            .collect::<IndexSet<_>>();
        &fallback
    };
    sources
        .iter()
        .filter(|path| {
            path.last_chunk::<4>()
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".def"))
                && !crate::sources::properties(directory, path)
                    .get(b"HEADER_FILE_ONLY")
                    .is_some_and(|value| truth::is_on(value))
        })
        .map(|path| build_relative(model, path))
        .collect()
}

pub(super) fn definition_file(
    model: &ProjectModel,
    target: &Target,
    config: &ConfigId,
    usage: &UsageResolver<'_>,
    sources: Option<&IndexSet<BString>>,
    objects: &[BString],
    language: &[u8],
) -> Result<DefinitionFile, ResolveError> {
    let eligible = matches!(
        target.kind,
        TargetKind::SharedLibrary | TargetKind::ModuleLibrary
    ) || (target.kind == TargetKind::Executable
        && target
            .props
            .get(b"ENABLE_EXPORTS")
            .is_some_and(|value| truth::is_on(value)));
    if !eligible {
        return Ok(DefinitionFile::default());
    }
    let Some(flag) = definition(
        model,
        target.dir,
        &[b"CMAKE_", language, b"_LINK_DEF_FILE_FLAG"].concat(),
    )
    .or_else(|| definition(model, target.dir, b"CMAKE_LINK_DEF_FILE_FLAG"))
    .filter(|flag| !flag.is_empty()) else {
        return Ok(DefinitionFile::default());
    };
    let mut result = DefinitionFile {
        inputs: target_definition_files(model, target, sources, true),
        ..DefinitionFile::default()
    };
    let export_all = target
        .props
        .get(b"WINDOWS_EXPORT_ALL_SYMBOLS")
        .is_some_and(|value| truth::is_on(value))
        && definition(
            model,
            target.dir,
            b"CMAKE_SUPPORT_WINDOWS_EXPORT_ALL_SYMBOLS",
        )
        .is_none_or(|value| truth::is_on(value));
    let generated = result.inputs.len() > 1 || export_all;
    let file = if generated
        && matches!(
            usage.ide(),
            None | Some(crate::ide::IdeFlavor::VisualStudio)
        )
        && let Some(paths) = usage.source_paths()
    {
        let dir = object_dir(model, target, config);
        let file = join(&dir, b"exports.def");
        let list = join(&dir, b"exports.def.objs");
        let content = objects
            .iter()
            .filter(|path| {
                export_all
                    && path
                        .last_chunk::<4>()
                        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".obj"))
            })
            .chain(&result.inputs)
            .map(|path| path.as_slice())
            .collect::<Vec<_>>()
            .join(&b'\n');
        let full = join(&model.dir(DirId::ROOT).binary_dir, &list);
        write_definition_list(paths.host, &full, &content)?;
        let cmake = definition(model, target.dir, b"CMAKE_COMMAND")
            .map_or_else(|| "cmake".into(), Clone::clone);
        let mut argv = vec![
            cmake,
            "-E".into(),
            "__create_def".into(),
            file.clone(),
            list.clone(),
        ];
        let allow_nm = if matches!(
            model.generator,
            Some(rcmake_model::GeneratorKind::VisualStudio(_))
        ) || usage.ide() == Some(crate::ide::IdeFlavor::VisualStudio)
        {
            vs_is_clang_cl_toolset(model, target)
        } else {
            true
        };
        if allow_nm
            && let Some(nm) =
                definition(model, target.dir, b"CMAKE_NM").filter(|nm| !truth::is_off(nm))
        {
            argv.push([b"--nm=", nm.as_slice()].concat().into());
        }
        result.inputs.push(list);
        result.invocation = Some(direct(argv, None));
        Some(file)
    } else {
        result.inputs.first().cloned()
    };
    result.flag = file.map(|file| quote(&[flag.as_slice(), &file].concat()));
    Ok(result)
}

fn write_definition_list(
    host: &dyn rcmake_host::Host,
    path: &[u8],
    content: &[u8],
) -> Result<(), ResolveError> {
    let path = path::to_native(path);
    let limit = u64::try_from(content.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    if host
        .read(&path, ReadRange::All { limit })
        .is_ok_and(|old| old == content)
    {
        return Ok(());
    }
    let result = (|| {
        if let Some(parent) = path.parent() {
            host.create_dir_all(parent)?;
        }
        host.write(&path, content, WriteMode::Truncate)
    })();
    result.map_err(|error| {
        ResolveError::Message(format!("Cannot write {}: {error}", path.display()).into())
    })
}

pub(super) struct ArchiveCommands {
    pub(super) invocations: Vec<Invocation>,
    pub(super) skip_launcher_prefix: usize,
}

pub(super) fn archive_commands(
    output: &BString,
    objects: &[BString],
    cmake: BString,
    policy: &Flags<'_>,
    (ipo, msvc, ninja, darwin): (bool, bool, bool, bool),
    template: Option<&BString>,
    expand: impl Fn(&[u8], &[BString]) -> Vec<Invocation>,
) -> ArchiveCommands {
    let mut commands = Vec::new();
    let mut skip_launcher_prefix = 0;
    let archive = |key: &[u8]| {
        ipo.then(|| policy.option(&[key, b"_IPO"].concat()))
            .flatten()
            .or_else(|| policy.option(key))
    };
    if let Some(template) = template.filter(|_| {
        !(ipo
            && policy.option(b"CREATE_STATIC_LIBRARY_IPO").is_none()
            && policy.option(b"ARCHIVE_CREATE_IPO").is_some())
    }) {
        // `cmNinjaNormalTargetGenerator::ComputeLinkCmd` uses the direct
        // `CMAKE_<LANG>_CREATE_STATIC_LIBRARY` rule without prepending `rm -f`
        // or appending `touch`. Makefile generators still remove any stale archive.
        if !msvc && !ninja {
            commands.push(direct(
                vec![cmake, "-E".into(), "rm".into(), "-f".into(), output.clone()],
                None,
            ));
            skip_launcher_prefix = 1;
        }
        commands.extend(expand(template, objects));
    } else if msvc && archive(b"ARCHIVE_CREATE").is_none() {
        commands.extend(expand(
            b"<CMAKE_AR> /nologo <LINK_FLAGS> /out:<TARGET> <OBJECTS>",
            objects,
        ));
    } else {
        if !msvc {
            commands.push(direct(
                vec![
                    cmake.clone(),
                    "-E".into(),
                    "rm".into(),
                    "-f".into(),
                    output.clone(),
                ],
                None,
            ));
            skip_launcher_prefix = 1;
        }
        let create = archive(b"ARCHIVE_CREATE").map_or(
            b"<CMAKE_AR> qc <TARGET> <LINK_FLAGS> <OBJECTS>".as_slice(),
            |v| v.as_slice(),
        );
        // The Ninja generator never splits an archive: it runs the create rule once
        // (`cmNinjaNormalTargetGenerator`). The Makefile generator appends batches.
        let append = if ninja {
            b"".as_slice()
        } else {
            archive(b"ARCHIVE_APPEND").map_or(
                b"<CMAKE_AR> q <TARGET> <LINK_FLAGS> <OBJECTS>".as_slice(),
                |v| v.as_slice(),
            )
        };
        let finish = archive(b"ARCHIVE_FINISH")
            .map_or(b"<CMAKE_RANLIB> <TARGET>".as_slice(), |v| v.as_slice());
        commands.extend(archive_invocations(expand, create, append, finish, objects));
        if ninja && darwin {
            commands.push(direct(
                vec![cmake, "-E".into(), "touch".into(), output.clone()],
                None,
            ));
        }
    }
    ArchiveCommands {
        invocations: commands,
        skip_launcher_prefix,
    }
}

fn archive_invocations(
    expand: impl Fn(&[u8], &[BString]) -> Vec<Invocation>,
    create: &[u8],
    append: &[u8],
    finish: &[u8],
    objects: &[BString],
) -> Vec<Invocation> {
    // Leave space for the rest of the command and the environment.
    const OBJECT_BYTES: usize = 32 * 1024;
    let mut start = 0;
    let mut bytes = 0;
    let mut commands = Vec::new();
    if !append.is_empty() {
        for (index, object) in objects.iter().enumerate() {
            let size = quote(object).len() + 1;
            if index > start && bytes + size > OBJECT_BYTES {
                if let Some(chunk) = objects.get(start..index) {
                    commands.extend(expand(if start == 0 { create } else { append }, chunk));
                }
                start = index;
                bytes = 0;
            }
            bytes += size;
        }
    }
    commands.extend(expand(
        if start == 0 { create } else { append },
        objects.get(start..).unwrap_or_default(),
    ));
    for command in &mut commands {
        if let Some(response) = &mut command.link_response {
            response.archive_batch = true;
        }
    }
    commands.extend(expand(finish, &[]));
    commands
}

pub(super) fn deduplicate_darwin_flags(flags: &mut [BString]) {
    let mut seen = IndexSet::new();
    for flag in flags {
        let Some(args) = simple_args(flag) else {
            continue;
        };
        let filtered: Vec<_> = args
            .iter()
            .filter(|arg| {
                !matches!(
                    arg.as_slice(),
                    b"-Wl,-search_paths_first" | b"-Wl,-headerpad_max_install_names"
                ) || seen.insert((*arg).clone())
            })
            .collect();
        if filtered.len() != args.len() {
            *flag = join_words(filtered.into_iter().map(|arg| quote(arg)));
        }
    }
}

fn vs_is_clang_cl_toolset(model: &ProjectModel, target: &Target) -> bool {
    let toolset = definition(model, target.dir, b"CMAKE_VS_PLATFORM_TOOLSET")
        .filter(|value| !value.is_empty())
        .or_else(|| match &model.generator_spec.parsed {
            rcmake_model::ParsedToolset::Vs(vs) => {
                vs.name.as_ref().filter(|value| !value.is_empty())
            }
            _ => None,
        });
    let Some(toolset) = toolset else {
        return false;
    };
    is_clang_cl_toolset_name(toolset)
}

fn is_clang_cl_toolset_name(toolset: &[u8]) -> bool {
    // Matches `cmGlobalVisualStudio10Generator::IsClangClToolset`:
    // `^[Ll][Ll][Vv][Mm](_v[0-9]+(_xp)?)?$` or `^[Cc][Ll][Aa][Nn][Gg]([Cc][Ll]$|_[0-9])`.
    if let Some(rest) = toolset
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case(b"llvm"))
        .and_then(|_| toolset.get(4..))
    {
        if rest.is_empty() {
            return true;
        }
        if let Some(after_v) = rest.strip_prefix(b"_v") {
            let digits = after_v
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if digits > 0 && matches!(after_v.get(digits..), Some(b"" | b"_xp")) {
                return true;
            }
        }
    }
    if let Some(rest) = toolset
        .get(..5)
        .filter(|prefix| prefix.eq_ignore_ascii_case(b"clang"))
        .and_then(|_| toolset.get(5..))
    {
        return rest.eq_ignore_ascii_case(b"cl")
            || (rest.first() == Some(&b'_') && rest.get(1).is_some_and(u8::is_ascii_digit));
    }
    false
}

/// Whether a link-line argument has the form of a file that the link step depends on.
///
/// The form alone cannot tell a file from a plain library name: MSVC spells the name
/// `other` as `other.lib`. The caller removes the spellings of plain names.
pub(super) fn library_file(arg: &[u8]) -> bool {
    let library_extension = arg.ends_with(b".a")
        || arg.ends_with(b".o")
        || arg.ends_with(b".tbd")
        || arg.last_chunk::<4>().is_some_and(|ext| {
            ext.eq_ignore_ascii_case(b".lib") || ext.eq_ignore_ascii_case(b".obj")
        })
        || shared_library(arg);
    let slash_switch = arg.starts_with(b"/")
        && arg
            .get(1..)
            .and_then(|rest| rest.split(|&byte| byte == b'/' || byte == b'\\').next())
            .is_some_and(|first| first.contains(&b':'));
    !arg.starts_with(b"-")
        && !slash_switch
        && (!arg.starts_with(b"/")
            || arg.get(1..).is_some_and(|arg| {
                arg.contains(&b'/') || (!arg.contains(&b':') && library_extension)
            }))
        && (arg.contains(&b'/') || arg.contains(&b'\\') || library_extension)
}

pub(in crate::lower) fn shared_library(name: &[u8]) -> bool {
    name.ends_with(b".dylib")
        || name.ends_with(b".so")
        || name.windows(4).any(|part| part == b".so.")
}

#[cfg(test)]
mod tests {
    use super::library_file;

    #[test]
    fn build_root_msvc_files_have_the_form_of_files() {
        for arg in ["foo.obj", "foo.lib", "OTHER.LIB"] {
            assert!(library_file(arg.as_bytes()), "{arg}");
        }
    }

    #[test]
    fn msvc_library_paths_are_file_dependencies() {
        for arg in [
            "./other.lib",
            "C:/path/other.lib",
            "C:\\path\\other.lib",
            "lib\\other.LIB",
            "CMakeFiles/obj.dir/a.c.obj",
        ] {
            assert!(library_file(arg.as_bytes()), "{arg}");
        }
    }

    #[test]
    fn flags_are_not_file_dependencies() {
        for arg in [
            "-lother",
            "-Wl,--whole-archive",
            "/LIBPATH:C:/lib",
            "/WHOLEARCHIVE:x.lib",
        ] {
            assert!(!library_file(arg.as_bytes()), "{arg}");
        }
    }

    #[test]
    fn unix_library_files_keep_their_classification() {
        for arg in [
            "libfoo.a",
            "libfoo.so",
            "libfoo.so.1",
            "libfoo.dylib",
            "/usr/lib/libz.tbd",
        ] {
            assert!(library_file(arg.as_bytes()), "{arg}");
        }
    }
}

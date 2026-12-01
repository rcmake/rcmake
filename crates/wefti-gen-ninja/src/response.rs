use std::{collections::HashMap, ops::Range};

use wefti_base::{BString, hash::HashAlgo, truth};
use wefti_host::Host;
use wefti_model::{DirId, ProjectModel};
use wefti_resolve::{GenerationResult, Invocation, LinkKind, LinkStep};

use crate::commands::windows_argument;
use crate::graph::Graph;
use crate::syntax::Ninja;

pub(crate) const COMPILE_MSVC: &[u8] = b"COMPILE_MSVC";

#[derive(Default)]
pub(super) struct Settings<'a> {
    pub(super) model: Option<&'a ProjectModel>,
    pub(super) result: Option<&'a GenerationResult>,
    pub(super) force: bool,
    /// The directory of each object and link output of the configuration.
    pub(crate) dirs: HashMap<&'a [u8], DirId>,
}

pub(super) struct Response {
    /// The response variant of the edge rule. `None` keeps the edge rule, and
    /// the edge then names its response file itself.
    pub(super) rule: Option<&'static [u8]>,
    pub(super) file: BString,
    pub(super) contents: BString,
    pub(super) command: Vec<u8>,
}

impl<'a> Graph<'a> {
    pub(crate) fn set_command_settings(
        &mut self,
        model: Option<&'a ProjectModel>,
        host: &dyn Host,
    ) {
        self.command_settings.model = model;
        self.command_settings.force = host.env_get(b"CMAKE_NINJA_FORCE_RESPONSE_FILE").is_some();
        if let (Some(model), Some(result)) = (model, self.command_settings.result) {
            for resolved in result
                .targets
                .iter()
                .filter(|target| target.config == self.input.config)
            {
                if let Some(target) = model.target(resolved.id) {
                    self.command_settings.dirs.extend(
                        resolved
                            .compile_units
                            .iter()
                            .map(|unit| unit.object.as_slice())
                            .chain(resolved.link.iter().map(|link| link.output.as_slice()))
                            .map(|output| (output, target.dir)),
                    );
                }
            }
        }
    }

    /// Return `true` if a compile step of this graph uses MSVC-style dependencies.
    ///
    /// A cross build on a non-Windows host can also use `/showIncludes`.
    pub(crate) fn uses_msvc_deps(&self) -> bool {
        self.input.steps.iter().any(|step| match step {
            wefti_resolve::BuildStep::Compile {
                object, invocation, ..
            } => self.msvc_deps(object, invocation),
            _ => false,
        })
    }

    pub(super) fn msvc_deps(&self, object: &BString, invocation: &Invocation) -> bool {
        if self.commands.raw_script(invocation).is_some_and(|script| {
            script
                .split(|&byte| byte.is_ascii_whitespace())
                .any(|arg| arg.eq_ignore_ascii_case(b"/showIncludes"))
        }) {
            return true;
        }
        let (dir, language) = self.compile_location(object);
        self.language_setting(dir, language, b"_DEPFILE_FORMAT")
            .map_or_else(
                || {
                    invocation.argv.iter().any(|arg| {
                        arg.eq_ignore_ascii_case(b"/showIncludes")
                            || arg.eq_ignore_ascii_case(b"-showIncludes")
                    }) || (invocation.argv.is_empty()
                        && invocation
                            .shell
                            .split(|&byte| byte.is_ascii_whitespace())
                            .any(|arg| {
                                arg.eq_ignore_ascii_case(b"/showIncludes")
                                    || arg.eq_ignore_ascii_case(b"-showIncludes")
                            }))
                },
                |format| format == b"msvc",
            )
    }

    pub(super) fn resource_dependency_scan(
        &self,
        object: &BString,
        source: &BString,
        invocation: &Invocation,
    ) -> Option<Invocation> {
        let (dir, language) = self.compile_location(object);
        let model = self.command_settings.model?;
        if !self.commands.windows()
            || language != b"RC"
            || !model
                .definition(dir, b"CMAKE_NINJA_CMCLDEPS_RC")
                .is_some_and(|value| truth::is_on(value))
        {
            return None;
        }
        let compiler = [b"CMAKE_C_COMPILER".as_slice(), b"CMAKE_CXX_COMPILER"]
            .into_iter()
            .find_map(|name| {
                model
                    .definition(dir, name)
                    .filter(|value| !truth::is_off(value))
            })?;
        let mut argv: Vec<BString> = [
            b"/nologo".as_slice(),
            b"/P",
            b"/FiNUL",
            b"/DRC_INVOKED",
            b"/showIncludes",
            b"/TC",
        ]
        .into_iter()
        .map(BString::from)
        .collect();
        argv.insert(0, compiler.clone());
        let mut flags = invocation.argv.iter().skip(1);
        while let Some(flag) = flags.next() {
            if let [
                b'/' | b'-',
                option @ (b'D' | b'd' | b'I' | b'i' | b'U' | b'u'),
                value @ ..,
            ] = flag.as_slice()
            {
                let option = option.to_ascii_uppercase();
                let value = if value.is_empty() {
                    flags.next()?.as_slice()
                } else {
                    value
                };
                argv.push([&[b'/', option], value].concat().into());
            }
        }
        argv.push(source.clone());
        Some(Invocation {
            argv,
            working_dir: invocation.working_dir.clone(),

            ..Default::default()
        })
    }

    pub(super) fn compile_response(
        &self,
        rule: &[u8],
        object: &BString,
        invocation: &Invocation,
        ordinary: &[u8],
    ) -> Option<Response> {
        let (dir, language) = self.compile_location(object);
        let argv = &invocation.argv;
        let msvc = argv.iter().any(|arg| msvc_compile_program(arg));
        if language == b"RC" || invocation.working_dir.is_some() {
            return None;
        }
        if !self.commands.windows() && !msvc {
            // CMake never selects a compile response file by command length.
            return if self.force_response(dir) {
                self.driver_compile_response(rule, object, invocation, ordinary)
            } else {
                None
            };
        }
        if !self.use_response(dir, ordinary) {
            return None;
        }
        let compiler = self.compiler_path(language);
        let program = argv.iter().position(|arg| {
            msvc_compile_program(arg) || compiler.is_some_and(|expected| same_tool(arg, expected))
        })?;
        let start = program + 1;
        let end = argv
            .iter()
            .enumerate()
            .skip(start)
            .find_map(|(index, arg)| {
                (arg.starts_with(b"/Fo") || matches!(arg.as_slice(), b"-o" | b"-c"))
                    .then_some(index)
            })?;
        let flag = self
            .language_setting(dir, language, b"_RESPONSE_FILE_FLAG")
            .filter(|flag| !flag.is_empty())
            .map_or(b"@".as_slice(), |value| value.as_slice());
        self.response(
            rule,
            object,
            std::slice::from_ref(invocation),
            (0, start..end, false),
            flag,
            msvc,
        )
    }

    fn compiler_path(&self, language: &[u8]) -> Option<&BString> {
        self.command_settings
            .result
            .and_then(|result| result.metadata.toolchains.get(language))
            .map(|toolchain| &toolchain.compiler_path)
    }

    /// Move `<DEFINES> <INCLUDES> <FLAGS>` of a POSIX compile command into the
    /// response file `<object>.rsp`, as the CMake compile rule does.
    ///
    /// The compiler, its first arguments, its target options, the dependency
    /// flags, and the source stay on the command line. The edit applies to the
    /// final command, so a launcher or wrapper before the compiler stays.
    fn driver_compile_response(
        &self,
        rule: &[u8],
        object: &BString,
        invocation: &Invocation,
        command: &[u8],
    ) -> Option<Response> {
        let (dir, language) = self.compile_location(object);
        let flag = self
            .language_setting(dir, language, b"_RESPONSE_FILE_FLAG")
            .filter(|flag| !flag.is_empty());
        if language == b"CUDA" && flag.is_none() {
            return None;
        }
        let flag = flag.map_or(b"@".as_slice(), |value| value.as_slice());
        let argv = &invocation.argv;
        let rendered;
        let shell = if invocation.shell.is_empty() {
            rendered = self.commands.argv(argv);
            rendered.as_slice()
        } else {
            invocation.shell.as_slice()
        };
        let words = posix_word_spans(shell);
        if words.len() != argv.len() {
            return None;
        }
        let program = match self.compiler_path(language) {
            Some(compiler) => argv.iter().position(|arg| same_tool(arg, compiler))?,
            None => 0,
        };
        let first = self.after_compiler_prefix(dir, language, argv, program + 1);
        let end = (first..argv.len()).find(|&index| {
            let is = |at: usize, names: &[&[u8]]| {
                argv.get(at)
                    .is_some_and(|arg| names.contains(&arg.as_slice()))
            };
            is(index, &[b"-o", b"-c"])
                || (is(index, &[b"-MD", b"-MMD"]) && is(index + 1, &[b"-MT", b"-MF", b"-MQ"]))
        })?;
        let before = words.get(first.checked_sub(1)?)?;
        let after = words.get(end)?;
        let segment = shell.get(before.end..after.start)?;
        let contents = segment.strip_prefix(b" ")?.strip_suffix(b" ")?;
        let needle = shell.get(before.start..after.end)?;
        let found = command
            .windows(needle.len())
            .position(|window| window == needle)?;
        let start = found + before.len();

        let file = self.node(&[object.as_slice(), b".rsp"].concat());
        let trimmed = flag.trim_ascii_end();
        let mut reference = b" ".to_vec();
        if trimmed.len() == flag.len() {
            self.commands
                .word(&[flag, file.as_slice()].concat(), &mut reference);
        } else {
            self.commands.word(trimmed, &mut reference);
            reference.push(b' ');
            self.commands.word(&file, &mut reference);
        }
        reference.push(b' ');
        let mut revised = command.to_vec();
        revised.splice(start..start + segment.len(), reference);
        Some(Response {
            rule: response_rule(rule),
            file,
            contents: contents.into(),
            command: revised,
        })
    }

    /// Skip the words that the CMake compile rule writes between the compiler and
    /// `<DEFINES>`: `CMAKE_<LANG>_COMPILER_ARG1` and the target options.
    fn after_compiler_prefix(
        &self,
        dir: DirId,
        language: &[u8],
        argv: &[BString],
        start: usize,
    ) -> usize {
        let setting = |suffix: &[u8]| {
            self.language_setting(dir, language, suffix)
                .filter(|value| !value.is_empty())
        };
        let mut next =
            start + setting(b"_COMPILER_ARG1").map_or(0, |value| posix_word_spans(value).len());
        for (option, value) in [
            (
                b"_COMPILE_OPTIONS_TARGET".as_slice(),
                b"_COMPILER_TARGET".as_slice(),
            ),
            (
                b"_COMPILE_OPTIONS_EXTERNAL_TOOLCHAIN",
                b"_COMPILER_EXTERNAL_TOOLCHAIN",
            ),
        ] {
            let (Some(option), Some(value)) = (setting(option), setting(value)) else {
                continue;
            };
            if argv.get(next) == Some(&[option.as_slice(), value].concat().into()) {
                next += 1;
            } else if argv.get(next).map(|arg| arg.as_slice()) == option.strip_suffix(b";")
                && argv.get(next + 1) == Some(value)
            {
                next += 2;
            }
        }
        next
    }

    /// Build a response-file invocation for a grouped Swift module or object action
    /// when `CMAKE_NINJA_FORCE_RESPONSE_FILE` is set or the command exceeds the budget.
    pub(super) fn swift_response(
        &self,
        action: &wefti_resolve::SwiftAction,
        invocations: &[Invocation],
        ordinary: &[u8],
    ) -> Option<Response> {
        let dir = action
            .outputs
            .first()
            .map_or(DirId::ROOT, |out| self.target_dir_for_output(out));
        if !self.use_response(dir, ordinary) {
            return None;
        }
        let file = action.rsp_file.as_slice();
        if let (Some(rsp_invocation), Some(rsp_args)) = (&action.rsp_invocation, &action.rsp_args) {
            let contents = if self.commands.windows() {
                let argv = wefti_resolve::lower::rule_arguments(rsp_args)?;
                let mut out = Vec::new();
                for arg in &argv {
                    if !out.is_empty() {
                        out.push(b' ');
                    }
                    windows_argument(arg, &mut out, false);
                }
                out.into()
            } else {
                rsp_args.clone()
            };
            if contents.is_empty() {
                return None;
            }
            return Some(Response {
                rule: Some(response_rule(b"COMPILE")?),
                file: self.node(file),
                contents,
                command: self.command_line(std::slice::from_ref(rsp_invocation), false),
            });
        }
        let [invocation] = invocations else {
            return None;
        };
        if invocation.working_dir.is_some() || invocation.argv.len() < 2 {
            return None;
        }
        let flag = self
            .language_setting(dir, b"Swift", b"_RESPONSE_FILE_FLAG")
            .filter(|flag| !flag.is_empty())
            .map_or(b"@".as_slice(), |value| value.as_slice());
        let command_file = self.commands.path(file);
        let mut revised = invocation.clone();
        let mut contents = Vec::new();
        for argument in invocation.argv.iter().skip(1) {
            if !contents.is_empty() {
                contents.push(b' ');
            }
            if self.commands.windows() {
                windows_argument(argument, &mut contents, false);
            } else {
                self.commands.word(argument, &mut contents);
            }
        }
        if contents.is_empty() {
            return None;
        }
        let trimmed = flag.trim_ascii_end();
        let reference = if trimmed.len() == flag.len() {
            vec![BString::from([flag, command_file.as_slice()].concat())]
        } else {
            vec![BString::from(trimmed), command_file]
        };
        revised.argv.splice(1.., reference);
        if !self.commands.windows() {
            revised.shell = self.commands.argv(&revised.argv).into();
        }
        Some(Response {
            rule: Some(response_rule(b"COMPILE")?),
            file: self.node(file),
            contents: contents.into(),
            command: self.command_line(std::slice::from_ref(&revised), false),
        })
    }

    pub(super) fn link_response(
        &self,
        rule: &[u8],
        step: &LinkStep,
        inputs: &[BString],
        invocations: &[Invocation],
        ordinary: &[u8],
    ) -> Option<Response> {
        let dir = self.target_dir_for_output(&step.output);
        let language = &step.language;
        if self.command_settings.model.is_some()
            || invocations
                .iter()
                .any(|invocation| invocation.link_response.is_some())
            || !self.use_response(dir, ordinary)
            || language == b"RC"
        {
            return None;
        }
        let archive = step.kind == LinkKind::StaticArchive;
        let msvc = invocations
            .iter()
            .any(|invocation| msvc_link_program(&invocation.argv).is_some());

        let flag = archive
            .then(|| self.language_setting(dir, language, b"_RESPONSE_FILE_ARCHIVE_FLAG"))
            .flatten()
            .or_else(|| self.language_setting(dir, language, b"_RESPONSE_FILE_LINK_FLAG"))
            .map_or(b"@".as_slice(), |value| value.as_slice());
        if flag.is_empty() {
            return None;
        }
        let library_response = !archive
            && self
                .language_setting(dir, language, b"_USE_RESPONSE_FILE_FOR_LIBRARIES")
                .is_none_or(|setting| truth::is_on(setting));
        let index_and_args = invocations
            .iter()
            .enumerate()
            .find_map(|(index, invocation)| {
                if invocation.working_dir.is_some() {
                    return None;
                }
                let argv = &invocation.argv;
                let (program, wrapped) = link_program(argv)?;
                let native = msvc_link_program(argv);
                if let Some(program) = native.filter(|_| library_response) {
                    return Some((index, program + 1..argv.len(), wrapped));
                }
                let start = argv
                    .iter()
                    .enumerate()
                    .skip(program + 1)
                    .find_map(|(index, arg)| inputs.contains(arg).then_some(index))?;
                let count = argv
                    .iter()
                    .skip(start)
                    .take_while(|arg| inputs.contains(arg))
                    .count();
                Some((index, start..start + count, wrapped))
            })?;
        self.response(rule, &step.output, invocations, index_and_args, flag, msvc)
    }

    fn response(
        &self,
        rule: &[u8],
        output: &[u8],
        invocations: &[Invocation],
        (index, range, wrapped): (usize, Range<usize>, bool),
        flag: &[u8],
        msvc: bool,
    ) -> Option<Response> {
        if range.is_empty() {
            return None;
        }
        let file = if wrapped {
            // The link wrapper passes response files in CMakeFiles through to the linker.
            let mut hash = HashAlgo::Sha3_512.hex_digest(output);
            hash.truncate(16);
            format!("CMakeFiles/link-{hash}.rsp").into_bytes()
        } else {
            [output, b".rsp"].concat()
        };
        let command_file = self.commands.path(&file);
        let mut revised = invocations.to_vec();
        let invocation = revised.get_mut(index)?;
        let mut contents = Vec::new();
        let mut retained = Vec::new();
        let mut next = false;
        for argument in invocation.argv.get(range.clone())? {
            if wrapped && (next || wrapper_control_argument(argument)) {
                retained.push(argument.clone());
                next = !next
                    && matches!(
                        argument.to_ascii_uppercase().as_slice(),
                        b"/OUT:" | b"-OUT:" | b"/FE" | b"-FE"
                    );
                continue;
            }
            if !contents.is_empty() {
                contents.push(b' ');
            }
            if msvc {
                windows_argument(argument, &mut contents, false);
            } else {
                self.commands.word(argument, &mut contents);
            }
        }
        if contents.is_empty() {
            return None;
        }
        let trimmed = flag.trim_ascii_end();
        let reference = if trimmed.len() == flag.len() {
            vec![BString::from([flag, command_file.as_slice()].concat())]
        } else {
            vec![BString::from(trimmed), command_file]
        };
        invocation
            .argv
            .splice(range, retained.into_iter().chain(reference));
        if !self.commands.windows() {
            invocation.shell = self.commands.argv(&invocation.argv).into();
        }
        Some(Response {
            rule: Some(response_rule(rule)?),
            file: self.node(&file),
            contents: contents.into(),
            command: self.command_line(&revised, false),
        })
    }

    pub(super) fn use_response(&self, dir: DirId, ordinary: &[u8]) -> bool {
        self.force_response(dir) || self.command_exceeds_budget(ordinary)
    }

    pub(super) fn force_response(&self, dir: DirId) -> bool {
        self.command_settings.force
            || self.command_settings.model.is_some_and(|model| {
                model
                    .definition(dir, b"CMAKE_NINJA_FORCE_RESPONSE_FILE")
                    .is_some()
            })
    }

    pub(super) fn command_exceeds_budget(&self, command: &[u8]) -> bool {
        if self.commands.windows() {
            String::from_utf8_lossy(command).encode_utf16().count()
                >= if self.commands.is_cmd(command) {
                    8180
                } else {
                    32756
                }
        } else {
            command.len() >= self.commands.posix_limit
        }
    }

    fn compile_location(&self, object: &BString) -> (DirId, &[u8]) {
        let language = self
            .compile_languages
            .get(object.as_slice())
            .copied()
            .unwrap_or_default();
        (self.target_dir_for_output(object), language)
    }

    pub(super) fn target_dir_for_output(&self, output: &BString) -> DirId {
        self.command_settings
            .dirs
            .get(output.as_slice())
            .copied()
            .unwrap_or(DirId::ROOT)
    }

    fn language_setting(&self, dir: DirId, language: &[u8], suffix: &[u8]) -> Option<&BString> {
        self.command_settings
            .model?
            .definition(dir, &[b"CMAKE_", language, suffix].concat())
    }
}

/// The byte range of each word of a POSIX shell command.
fn posix_word_spans(shell: &[u8]) -> Vec<Range<usize>> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, &byte) in shell.iter().enumerate() {
        if start.is_none() {
            if byte.is_ascii_whitespace() {
                continue;
            }
            start = Some(index);
        }
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(b'\''), _) => {}
            (_, b'\\') => escaped = true,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, _) if byte.is_ascii_whitespace() => {
                words.extend(start.take().map(|start| start..index));
            }
            _ => {}
        }
    }
    words.extend(start.map(|start| start..shell.len()));
    words
}

fn wrapper_control_argument(argument: &[u8]) -> bool {
    let Some(option) = argument
        .strip_prefix(b"/")
        .or_else(|| argument.strip_prefix(b"-"))
    else {
        return false;
    };
    let upper = option.to_ascii_uppercase();
    upper.starts_with(b"OUT:")
        || option.starts_with(b"Fe")
        || matches!(
            upper.as_slice(),
            b"FE" | b"MANIFEST:NO" | b"INCREMENTAL" | b"INCREMENTAL:YES" | b"INCREMENTAL:NO"
        )
}

fn same_tool(actual: &[u8], expected: &[u8]) -> bool {
    !expected.is_empty()
        && actual
            .iter()
            .map(|&b| {
                if b == b'\\' {
                    b'/'
                } else {
                    b.to_ascii_lowercase()
                }
            })
            .eq(expected.iter().map(|&b| {
                if b == b'\\' {
                    b'/'
                } else {
                    b.to_ascii_lowercase()
                }
            }))
}

fn tool_name(arg: &[u8]) -> &[u8] {
    arg.rsplit(|&b| matches!(b, b'/' | b'\\'))
        .next()
        .unwrap_or_default()
}

fn msvc_compile_program(arg: &[u8]) -> bool {
    [b"cl".as_slice(), b"cl.exe", b"clang-cl", b"clang-cl.exe"]
        .iter()
        .any(|name| tool_name(arg).eq_ignore_ascii_case(name))
}

fn link_program(argv: &[BString]) -> Option<(usize, bool)> {
    let wrapper = argv.windows(2).position(|pair| {
        matches!(pair, [option, helper] if option == b"-E" && matches!(helper.as_slice(), b"vs_link_exe" | b"vs_link_dll"))
    });
    let index = if let Some(wrapper) = wrapper {
        argv.iter()
            .enumerate()
            .skip(wrapper + 2)
            .find(|(_, arg)| *arg == b"--")?
            .0
            + 1
    } else {
        0
    };
    let name = tool_name(argv.get(index)?);
    let name = name.strip_suffix(b".exe").unwrap_or(name);
    let known = [
        b"link".as_slice(),
        b"lld-link",
        b"lib",
        b"llvm-lib",
        b"cc",
        b"c++",
        b"gcc",
        b"g++",
        b"clang",
        b"clang++",
        b"ar",
        b"llvm-ar",
        b"ld",
        b"ld.lld",
    ];
    known
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
        .then_some((index, wrapper.is_some()))
}

fn msvc_link_program(argv: &[BString]) -> Option<usize> {
    let (index, _) = link_program(argv)?;
    let name = tool_name(argv.get(index)?).to_ascii_lowercase();
    let name = name.strip_suffix(b".exe").unwrap_or(&name);
    matches!(name, b"link" | b"lld-link" | b"lib" | b"llvm-lib").then_some(index)
}

pub(super) fn response_rule(rule: &[u8]) -> Option<&'static [u8]> {
    RESPONSE_RULES
        .iter()
        .find(|(base, _, _)| *base == rule)
        .map(|entry| entry.1)
}

type Rule = (&'static [u8], &'static [u8], &'static [u8]);

const RESPONSE_RULES: &[Rule] = &[
    (b"COMPILE", b"COMPILE_RSP", b""),
    (
        b"COMPILE_DEPFILE",
        b"COMPILE_DEPFILE_RSP",
        b"  depfile = $DEP_FILE\n  deps = gcc\n",
    ),
    (COMPILE_MSVC, b"COMPILE_MSVC_RSP", b"  deps = msvc\n"),
    (b"CXX_COMPILE_SCANNED", b"CXX_COMPILE_SCANNED_RSP", b""),
    (
        b"CXX_COMPILE_SCANNED_DEPFILE",
        b"CXX_COMPILE_SCANNED_DEPFILE_RSP",
        b"  depfile = $DEP_FILE\n  deps = gcc\n",
    ),
    (b"LINK_EXECUTABLE", b"LINK_EXECUTABLE_RSP", b""),
    (b"LINK_SHARED_LIBRARY", b"LINK_SHARED_LIBRARY_RSP", b""),
    (b"LINK_MODULE_LIBRARY", b"LINK_MODULE_LIBRARY_RSP", b""),
    (
        b"LINK_DEPFILE",
        b"LINK_DEPFILE_RSP",
        b"  depfile = $DEP_FILE\n  deps = gcc\n",
    ),
    (b"STATIC_ARCHIVE", b"STATIC_ARCHIVE_RSP", b""),
];

/// The variant of a link rule that writes the explicit inputs of the edge to the
/// response file, one for each line, and then `$RSP_ARGS`.
pub(super) fn input_lines_rule(rule: &[u8]) -> Option<&'static [u8]> {
    INPUT_LINES_RULES
        .iter()
        .find(|(base, _, _)| *base == rule)
        .map(|entry| entry.1)
}

const INPUT_LINES_RULES: &[Rule] = &[
    (b"LINK_EXECUTABLE", b"LINK_EXECUTABLE_RSP_LINES", b""),
    (
        b"LINK_SHARED_LIBRARY",
        b"LINK_SHARED_LIBRARY_RSP_LINES",
        b"",
    ),
    (
        b"LINK_MODULE_LIBRARY",
        b"LINK_MODULE_LIBRARY_RSP_LINES",
        b"",
    ),
    (
        b"LINK_DEPFILE",
        b"LINK_DEPFILE_RSP_LINES",
        b"  depfile = $DEP_FILE\n  deps = gcc\n",
    ),
    (b"STATIC_ARCHIVE", b"STATIC_ARCHIVE_RSP_LINES", b""),
];

/// Encode a target name for a Ninja rule name (`cmGlobalNinjaGenerator::EncodeRuleName`).
/// Ninja rule names must match `[a-zA-Z0-9_.-]+`, so `.` and every other byte
/// become `.xx` in hexadecimal.
pub(crate) fn encode_rule_name(name: &[u8], out: &mut Vec<u8>) {
    for &byte in name {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') {
            out.push(byte);
        } else {
            out.extend_from_slice(format!(".{byte:02x}").as_bytes());
        }
    }
}

/// The compile rule of a Swift target
/// (`cmNinjaTargetGenerator::LanguageCompilerRule`): `Swift_COMPILER__<target>_unscanned_<config>`.
/// The target and the configuration are encoded with [`encode_rule_name`].
pub(crate) fn swift_compile_rule(target: &[u8], config: &[u8]) -> BString {
    let mut name = b"Swift_COMPILER__".to_vec();
    encode_rule_name(target, &mut name);
    name.extend_from_slice(b"_unscanned_");
    encode_rule_name(config, &mut name);
    name.into()
}

/// The link rule of a target that links with Swift
/// (`cmNinjaNormalTargetGenerator::LanguageLinkerRule`):
/// `Swift_<target type>_LINKER__<target>_<config>`. The target and the
/// configuration are encoded with [`encode_rule_name`].
pub(crate) fn swift_link_rule(kind: LinkKind, target: &[u8], config: &[u8]) -> BString {
    let kind: &[u8] = match kind {
        LinkKind::Executable => b"EXECUTABLE",
        LinkKind::SharedLibrary => b"SHARED_LIBRARY",
        LinkKind::ModuleLibrary => b"MODULE_LIBRARY",
        LinkKind::StaticArchive => b"STATIC_LIBRARY",
    };
    let mut name = b"Swift_".to_vec();
    name.extend_from_slice(kind);
    name.extend_from_slice(b"_LINKER__");
    encode_rule_name(target, &mut name);
    name.push(b'_');
    encode_rule_name(config, &mut name);
    name.into()
}

/// The `$DEFINES`, `$INCLUDES`, and `$FLAGS` bindings of a grouped Swift action.
pub(crate) struct SwiftVariables {
    pub(crate) defines: BString,
    pub(crate) includes: BString,
    pub(crate) flags: BString,
}

impl Graph<'_> {
    /// Split the response-file arguments of a Swift action into the CMake rule
    /// variables. The arguments are `<DEFINES> <INCLUDES> <FLAGS> <sources>`, and
    /// the flags start with `-emit-module` (module action) or `-c` (object
    /// action). Return `None` when the arguments do not have this form.
    pub(crate) fn swift_variables(
        &self,
        action: &wefti_resolve::SwiftAction,
    ) -> Option<SwiftVariables> {
        if self.commands.windows() {
            return None;
        }
        let argv = wefti_resolve::lower::rule_arguments(action.rsp_args.as_ref()?)?;
        let end = argv.len().checked_sub(action.sources.len())?;
        let first: &[u8] = match action.kind {
            wefti_resolve::SwiftActionKind::Module => b"-emit-module",
            wefti_resolve::SwiftActionKind::Objects | wefti_resolve::SwiftActionKind::Combined => {
                b"-c"
            }
        };
        let leading = argv.get(..end)?;
        let split = split_swift_leading(leading, first)?;
        let words = |args: &mut dyn Iterator<Item = &BString>| {
            let mut out = Vec::new();
            for arg in args {
                if !out.is_empty() {
                    out.push(b' ');
                }
                self.commands.word(arg, &mut out);
            }
            BString::from(out)
        };
        Some(SwiftVariables {
            defines: words(&mut split.defines.into_iter()),
            includes: words(&mut split.includes.into_iter()),
            flags: words(&mut leading.get(split.flags..)?.iter()),
        })
    }
}

/// The `<DEFINES>` and `<INCLUDES>` arguments of a Swift action, and the index of
/// the first `<FLAGS>` argument.
struct SwiftLeading<'a> {
    defines: Vec<&'a BString>,
    includes: Vec<&'a BString>,
    flags: usize,
}

/// Split the arguments before the sources of a Swift action at the flag `first`
/// (`-c` or `-emit-module`).
///
/// A `-D`, `-I`, `-F`, or `-Xcc` flag without an attached value takes the next
/// argument as its value. The value never starts the flags, and the value of `-I`
/// stays with `-I` even when it starts with `-D`. A define is `-D<symbol>` or
/// `-D <symbol>`. Every other argument before `first` is an include argument.
fn split_swift_leading<'a>(leading: &'a [BString], first: &[u8]) -> Option<SwiftLeading<'a>> {
    let mut defines = Vec::new();
    let mut includes = Vec::new();
    let mut index = 0;
    while let Some(arg) = leading.get(index) {
        if arg == first {
            return Some(SwiftLeading {
                defines,
                includes,
                flags: index,
            });
        }
        let target = if arg.starts_with(b"-D") {
            &mut defines
        } else {
            &mut includes
        };
        target.push(arg);
        index += 1;
        if matches!(arg.as_slice(), b"-D" | b"-I" | b"-F" | b"-Xcc") {
            target.push(leading.get(index)?);
            index += 1;
        }
    }
    None
}

/// Write the CMake-named compile and link rules of the Swift targets.
///
/// A compile rule writes its response file from `$DEFINES $INCLUDES $FLAGS $in`,
/// as the Swift rules of CMake do. A link rule keeps the response file of the
/// link edge, and has a depfile only when the link edge has one.
///
/// The compile rules are not written for a Windows shell or for a non-empty
/// `CMAKE_NINJA_OUTPUT_PATH_PREFIX`, because no Swift action uses them there
/// (see [`Graph::swift_variables`]).
pub(super) fn emit_swift_rules(ninja: &mut Ninja, result: &GenerationResult, compile: bool) {
    let mut emitted = std::collections::HashSet::new();
    for graph in &result.graphs {
        let config = graph.config.0.as_slice();
        for target in &graph.targets {
            for &step_index in &target.steps {
                let rule = if graph.swift_actions.contains_key(&step_index) {
                    if !compile {
                        continue;
                    }
                    (swift_compile_rule(&target.name, config), None)
                } else if let Some(wefti_resolve::BuildStep::Link { step, .. }) =
                    graph.steps.get(step_index)
                    && step.language == b"Swift"
                {
                    (
                        swift_link_rule(step.kind, &target.name, config),
                        Some(graph.link_depfiles.contains_key(&step.output)),
                    )
                } else {
                    continue;
                };
                if !emitted.insert(rule.0.clone()) {
                    continue;
                }
                ninja.0.extend_from_slice(b"\nrule ");
                ninja.0.extend_from_slice(&rule.0);
                ninja.0.extend_from_slice(
                    b"\n  command = $COMMAND\n  description = $DESC\n  rspfile = $RSP_FILE\n",
                );
                match rule.1 {
                    None => ninja
                        .0
                        .extend_from_slice(b"  rspfile_content = $DEFINES $INCLUDES $FLAGS $in\n"),
                    Some(depfile) => {
                        ninja
                            .0
                            .extend_from_slice(b"  rspfile_content = $RSP_ARGS\n");
                        if depfile {
                            ninja
                                .0
                                .extend_from_slice(b"  depfile = $DEP_FILE\n  deps = gcc\n");
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn emit_rules(ninja: &mut Ninja) {
    ninja.0.extend_from_slice(
        b"\nrule COMPILE_MSVC\n  command = $COMMAND\n  description = $DESC\n  deps = msvc\n",
    );
    let rules = RESPONSE_RULES
        .iter()
        .map(|rule| (rule, b"$RSP_ARGS".as_slice()))
        .chain(
            INPUT_LINES_RULES
                .iter()
                .map(|rule| (rule, b"$in_newline$RSP_ARGS".as_slice())),
        );
    for ((_, rule, deps), contents) in rules {
        ninja.0.extend_from_slice(b"\nrule ");
        ninja.0.extend_from_slice(rule);
        ninja.0.extend_from_slice(
            b"\n  command = $COMMAND\n  description = $DESC\n  rspfile = $RSP_FILE\n  rspfile_content = ",
        );
        ninja.0.extend_from_slice(contents);
        ninja.0.push(b'\n');
        ninja.0.extend_from_slice(deps);
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use wefti_base::BString;
    use wefti_gen_common::GenError;
    use wefti_resolve::{BuildGraph, Invocation, SwiftAction, SwiftActionKind};

    use super::*;

    fn args(text: &[&str]) -> Vec<BString> {
        text.iter().map(|arg| BString::from(*arg)).collect()
    }

    fn texts(args: &[&BString]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn forced_manifest(step: wefti_resolve::BuildStep) -> Result<String, GenError> {
        let input = BuildGraph {
            steps: vec![step],
            targets: vec![wefti_resolve::GraphTarget {
                name: "app".into(),
                steps: vec![0],
                in_all: true,
                ..Default::default()
            }],
            ..BuildGraph::default()
        };
        let result = GenerationResult {
            graphs: vec![input],
            ..GenerationResult::default()
        };
        let build = Path::new("/work/build");
        let host = wefti_host::PureHost::default();
        // CMake tests only that the variable exists, so an empty value forces.
        host.env_set(b"CMAKE_NINJA_FORCE_RESPONSE_FILE", Some(b""));
        crate::generate_single_config(&result, &host, build)?;
        Ok(crate::tests::read(&host, "build.ninja"))
    }

    #[cfg(not(windows))]
    #[test]
    fn forced_posix_compile_moves_only_flags_into_the_response_file() -> Result<(), GenError> {
        let shell = "env cc  -DA='x y' -I/inc -O2 -MD -MT a.o -MF a.o.d -o a.o -c /src/a.c";
        let argv = [
            "env", "cc", "-DA=x y", "-I/inc", "-O2", "-MD", "-MT", "a.o", "-MF", "a.o.d", "-o",
            "a.o", "-c", "/src/a.c",
        ];
        let build = forced_manifest(wefti_resolve::BuildStep::Compile {
            object: "a.o".into(),
            byproducts: Vec::new(),
            source: "/src/a.c".into(),
            compile_input: None,
            invocation: Invocation {
                argv: args(&argv),
                shell: shell.into(),
                ..Invocation::default()
            },
            depfile: Some("a.o.d".into()),
            modmap: None,
            dyndep: None,
        });
        // Without toolchain facts the first word is the compiler.
        let build = build?;
        assert!(
            build.contains("  COMMAND = env @a.o.rsp -MD -MT a.o"),
            "{build}"
        );
        assert!(build.contains("build a.o: COMPILE_DEPFILE_RSP "), "{build}");
        assert!(build.contains("  RSP_FILE = a.o.rsp\n"), "{build}");
        assert!(
            build.contains("  RSP_ARGS = cc  -DA='x y' -I/inc -O2\n"),
            "{build}"
        );
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn forced_posix_link_writes_objects_and_libraries_in_cmake_form() -> Result<(), GenError> {
        use wefti_resolve::{LinkResponse, LinkStep, ResponseQuoting, ResponseRole, ResponseSpan};

        let shell = "cc -O2 a.o b.o -o app  -L/lib  libx.a";
        let span = |role, argv: Range<usize>, text: &str| -> Option<ResponseSpan> {
            let start = shell.find(text)?;
            Some(ResponseSpan {
                role,
                argv,
                shell: start..start + text.len(),
            })
        };
        for (libraries, command, contents) in [
            (
                None,
                "cc -O2 @CMakeFiles/app.rsp -o app && :",
                "$  -L/lib  libx.a",
            ),
            (
                Some(false),
                "cc -O2 @CMakeFiles/app.rsp -o app  -L/lib  libx.a && :",
                "",
            ),
        ] {
            let spans = [
                span(ResponseRole::Objects, 2..4, "a.o b.o"),
                span(ResponseRole::Libraries, 6..8, "-L/lib  libx.a"),
            ];
            let build = forced_manifest(wefti_resolve::BuildStep::Link {
                inputs: args(&["a.o", "b.o"]),
                implicit_inputs: Vec::new(),
                step: LinkStep {
                    kind: LinkKind::Executable,
                    language: "C".into(),
                    fragments: Vec::new(),
                    output: "app".into(),
                },
                invocations: vec![Invocation {
                    argv: args(&["cc", "-O2", "a.o", "b.o", "-o", "app", "-L/lib", "libx.a"]),
                    shell: shell.into(),
                    working_dir: None,
                    link_response: Some(Box::new(LinkResponse {
                        flag: "@".into(),
                        quoting: ResponseQuoting::Gnu,
                        objects: None,
                        libraries,
                        spans: spans.into_iter().flatten().collect(),
                        archive_batch: false,
                    })),
                }],
            })?;
            assert!(
                build.contains("build app: LINK_EXECUTABLE_RSP_LINES a.o b.o\n"),
                "{build}"
            );
            assert!(build.contains(command), "{build}");
            assert!(
                build.contains("  RSP_FILE = CMakeFiles/app.rsp\n"),
                "{build}"
            );
            assert!(
                build.contains(&format!("  RSP_ARGS = {contents}\n")),
                "{build}"
            );
        }
        Ok(())
    }

    #[test]
    fn posix_word_spans_keep_quoted_and_escaped_spaces_in_one_word() {
        let shell = br#"  cc -DA='x y' -DB="a \" b" c\ d  "#;
        let words: Vec<_> = posix_word_spans(shell)
            .into_iter()
            .filter_map(|range| shell.get(range))
            .collect();
        assert_eq!(
            words,
            [b"cc".as_slice(), b"-DA='x y'", br#"-DB="a \" b""#, br"c\ d",]
        );
    }

    #[test]
    fn swift_split_keeps_flag_values_with_their_flags() -> Result<(), &'static str> {
        // The value of `-I` starts with `-D`, and a define is two arguments.
        let leading = args(&["-D", "FOO", "-DBAR", "-I", "-Dinc", "-I/abs", "-c", "-g"]);
        let split = split_swift_leading(&leading, b"-c").ok_or("no -c flag")?;
        assert_eq!(texts(&split.defines), ["-D", "FOO", "-DBAR"]);
        assert_eq!(texts(&split.includes), ["-I", "-Dinc", "-I/abs"]);
        assert_eq!(split.flags, 6);

        // The value of `-I` is `-c` or `-emit-module`. The real flag comes later.
        let leading = args(&["-I", "-c", "-c", "-module-name", "m"]);
        let split = split_swift_leading(&leading, b"-c").ok_or("no -c flag")?;
        assert_eq!(texts(&split.includes), ["-I", "-c"]);
        assert!(split.defines.is_empty());
        assert_eq!(split.flags, 2);
        let leading = args(&["-I", "-emit-module", "-emit-module", "-c"]);
        let split = split_swift_leading(&leading, b"-emit-module").ok_or("no flag")?;
        assert_eq!(texts(&split.includes), ["-I", "-emit-module"]);
        assert_eq!(split.flags, 2);

        // No flag, or a flag without its value, is not the expected form.
        assert!(split_swift_leading(&args(&["-I", "-c"]), b"-c").is_none());
        assert!(split_swift_leading(&args(&["-DX", "-I"]), b"-c").is_none());
        Ok(())
    }

    #[test]
    fn swift_rule_names_encode_the_configuration() {
        assert_eq!(
            swift_compile_rule(b"app", b"Rel With+Debug"),
            "Swift_COMPILER__app_unscanned_Rel.20With.2bDebug"
        );
        assert_eq!(
            swift_link_rule(LinkKind::Executable, b"app", b"Rel With+Debug"),
            "Swift_EXECUTABLE_LINKER__app_Rel.20With.2bDebug"
        );
        assert_eq!(
            swift_compile_rule(b"app", b"Debug"),
            "Swift_COMPILER__app_unscanned_Debug"
        );
    }

    #[test]
    fn swift_response_retains_multi_command_wrappers_and_moves_only_compiler_args()
    -> Result<(), GenError> {
        let input = BuildGraph::default();
        let build = Path::new(if cfg!(windows) { "C:/build" } else { "/build" });
        let mut graph = Graph::new(&input, &BTreeMap::new(), build, None)?;
        graph.command_settings.force = true;

        let action = SwiftAction {
            kind: SwiftActionKind::Objects,
            module_name: "demo".into(),
            sources: vec!["../src/a.swift".into()],
            abs_sources: vec!["/src/a.swift".into()],
            outputs: vec!["CMakeFiles/demo.dir/a.swift.o".into()],
            implicit_inputs: Vec::new(),
            order_only_inputs: Vec::new(),
            description: "Building Swift Module 'demo' objects with 1 source".into(),
            rsp_file: "CMakeFiles/demo.dir/demo.o.swift.rsp".into(),
            rsp_invocation: Some(Invocation {
                shell: "rule-wrap setup && rule-wrap ccache swiftc -j 4 @CMakeFiles/demo.dir/demo.o.swift.rsp && rule-wrap post".into(),
                ..Invocation::default()
            }),
            rsp_args: Some("-DFLAG -I /inc -c -module-name demo /src/a.swift".into()),
            single_output: false,
            restat: true,
        };
        let ordinary_inv = Invocation {
            shell: "rule-wrap setup && rule-wrap ccache swiftc -j 4 -DFLAG -I /inc -c -module-name demo /src/a.swift && rule-wrap post".into(),
            ..Invocation::default()
        };
        let ordinary = graph.command_line(std::slice::from_ref(&ordinary_inv), false);
        let resp = graph
            .swift_response(&action, std::slice::from_ref(&ordinary_inv), &ordinary)
            .expect("expected Swift response file");
        assert_eq!(resp.rule, Some(b"COMPILE_RSP".as_slice()));
        assert_eq!(
            resp.file,
            BString::from("CMakeFiles/demo.dir/demo.o.swift.rsp")
        );
        let cmd = String::from_utf8_lossy(&resp.command);
        assert!(cmd.contains("rule-wrap setup"), "{cmd}");
        assert!(
            cmd.contains("rule-wrap ccache swiftc -j 4 @CMakeFiles/demo.dir/demo.o.swift.rsp"),
            "{cmd}"
        );
        assert!(cmd.contains("rule-wrap post"), "{cmd}");
        assert!(!cmd.contains("/src/a.swift"), "{cmd}");
        let args = String::from_utf8_lossy(&resp.contents);
        assert!(args.contains("-DFLAG"), "{args}");
        assert!(args.contains("/src/a.swift"), "{args}");
        assert!(!args.contains("rule-wrap"), "{args}");
        Ok(())
    }
}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wefti_base::{BString, list};
use wefti_gen_common::ide::{BuildRequest, Jobs as BuildJobs};
use wefti_host::{
    CommandSpec, FileKind, Follow, Host, Input, Output, ProcessResult, RunRequest, Stream, path,
};
use wefti_model::GeneratorKind;
use wefti_presets::{
    BuildSettings, EnvSnapshot, PackageReferences, PresetKind, PresetSettings, ResolvedPreset,
};

use crate::options::{split_flag, take_value, unknown_mode_option};
use crate::persona::Persona;
use crate::presets::{self, Listing};
use crate::{CommandExit, cache, resolve_cli_path};

const USAGE: &str = "Usage: cmake --build <dir>             [options] [-- [native-options]]
       cmake --build --preset <preset> [options] [-- [native-options]]
Options:
  <dir>          = Project binary directory to be built.
  --preset <preset>, --preset=<preset>
                 = Specify a build preset.
  --presets-file <file>, --presets-file=<file>
                 = Specify the path to a presets file.
  --list-presets[=defined]
                 = List available or all defined build presets.
  --parallel [<jobs>], -j [<jobs>]
                 = Build in parallel using the given number of jobs.\x20
                   If <jobs> is omitted the native build tool's\x20
                   default number is used.
                   The CMAKE_BUILD_PARALLEL_LEVEL environment variable
                   specifies a default parallel level when this option
                   is not given.
  -t <tgt>..., --target <tgt>...
                 = Build <tgt> instead of default targets.
  --config <cfg> = For multi-configuration tools, choose <cfg>.
  --clean-first  = Build target 'clean' first, then build.
                   (To clean only, use --target 'clean'.)
  --resolve-package-references={on|only|off}
                 = Restore/resolve package references during build.
  -v, --verbose  = Enable verbose output - if supported - including
                   the build commands to be executed.\x20
  --             = Pass remaining options to the native tool.
";

const FLAGS: &[&[u8]] = &[
    b"--preset",
    b"--presets-file",
    b"--list-presets",
    b"--parallel",
    b"--target",
    b"--config",
    b"--clean-first",
    b"--resolve-package-references",
    b"--verbose",
    b"-j",
    b"-t",
    b"-v",
];

#[derive(Default)]
struct Options {
    dir: Option<PathBuf>,
    preset: Option<BString>,
    presets_file: Option<PathBuf>,
    list_presets: Option<Listing>,
    jobs: Option<Jobs>,
    targets: Vec<BString>,
    config: Option<BString>,
    clean_first: bool,
    verbose: bool,
    native: Vec<BString>,
    /// `--resolve-package-references`, or the preset value when it is absent.
    /// Only the Visual Studio generators use it.
    resolve_packages: Option<PackageReferences>,
}

#[derive(Clone, Copy)]
enum Jobs {
    Default,
    Count(u32),
}

fn usage(host: &dyn Host, persona: crate::persona::Persona, message: &str) -> i32 {
    if !message.is_empty() {
        host.write_out(Stream::Stderr, message.as_bytes());
        host.write_out(Stream::Stderr, b"\n");
    }
    let usage = persona.usage(USAGE);
    let usage = if persona == crate::persona::Persona::Native {
        std::borrow::Cow::Owned(usage.replace("       cmake --build", "       wefti --build"))
    } else {
        usage
    };
    host.write_out(Stream::Stderr, usage.as_bytes());
    1
}

pub(crate) fn invalid_value(flag: &[u8]) -> String {
    format!(
        "CMake Error: Invalid value used with {}",
        String::from_utf8_lossy(flag)
    )
}

pub(crate) fn job_count(value: &[u8]) -> Result<u32, &'static str> {
    let text = std::str::from_utf8(value).map_err(|_| "invalid")?;
    let count = text.parse::<i64>().map_err(|err| match err.kind() {
        std::num::IntErrorKind::PosOverflow => "The <jobs> value is too large.",
        _ => "invalid",
    })?;
    if count == 0 {
        return Err("The <jobs> value requires a positive integer argument.");
    }
    if count < 0 {
        return Err("invalid");
    }
    if count > i64::from(i32::MAX) {
        return Err("The <jobs> value is too large.");
    }
    u32::try_from(count).map_err(|_| "invalid")
}

fn parse_jobs(flag: &[u8], value: &[u8], env: bool) -> Result<Jobs, String> {
    if value.is_empty() {
        return Ok(Jobs::Default);
    }
    job_count(value).map(Jobs::Count).map_err(|err| {
        let flag = String::from_utf8_lossy(flag);
        let value = String::from_utf8_lossy(value);
        let label = if env {
            format!("'{flag}' environment variable\n")
        } else {
            format!("'{flag}' ")
        };
        if err == "invalid" {
            format!("{label}invalid number '{value}' given.\n")
        } else {
            format!("{err}\n")
        }
    })
}

fn parse(host: &dyn Host, args: &[BString]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut args = args.iter().map(|arg| arg.as_slice()).peekable();
    opts.dir = take_value(&mut args)
        .filter(|arg| !arg.is_empty())
        .map(|dir| resolve_cli_path(host, dir));
    while let Some(arg) = args.next() {
        if arg == b"--" {
            opts.native.extend(args.map(BString::from));
            break;
        }
        let (mut flag, mut inline) = split_flag(arg, b'=');
        if let Some(target) = flag
            .strip_prefix(b"-t ")
            .filter(|value| !value.trim_ascii().is_empty())
            && inline.is_none()
        {
            flag = b"-t";
            inline = Some(target.trim_ascii());
        }
        if let Some((job_flag, suffix)) = [b"--parallel".as_slice(), b"-j"]
            .into_iter()
            .find_map(|name| flag.strip_prefix(name).map(|tail| (name, tail)))
        {
            if inline == Some(b"") {
                return Err(invalid_value(job_flag));
            }
            let value = if suffix.is_empty() {
                inline.or_else(|| {
                    args.next_if(|arg| {
                        !arg.starts_with(b"-") || arg.get(1).is_some_and(u8::is_ascii_digit)
                    })
                })
            } else {
                Some(suffix)
            };
            opts.jobs = Some(parse_jobs(job_flag, value.unwrap_or_default(), false)?);
            continue;
        }
        let mut required = |missing: Option<&str>| {
            inline
                .or_else(|| take_value(&mut args))
                .filter(|value| !value.is_empty())
                .ok_or_else(|| missing.map_or_else(|| invalid_value(flag), str::to_owned))
        };
        match flag {
            b"--preset" => {
                opts.preset =
                    Some(required(Some("CMake Error: No preset specified for --preset"))?.into());
            }
            b"--presets-file" => {
                let value = required(Some("CMake Error: No file specified for --presets-file"))?;
                opts.presets_file = Some(resolve_cli_path(host, value));
            }
            b"--list-presets" => {
                let value = inline.or_else(|| take_value(&mut args));
                opts.list_presets = Some(
                    Listing::for_kind(PresetKind::Build, value)
                        .map_err(|err| format!("CMake Error: {err}"))?,
                );
            }
            b"--config" => {
                // `cmCommandLineArgument`: reject attached `--config=`, accept separate
                // `--config ""` as unset (`None`) so single-config `$<CONFIG>` passes.
                let value = match inline {
                    Some(value) if !value.is_empty() => value,
                    Some(_) => return Err(invalid_value(flag)),
                    None => take_value(&mut args).ok_or_else(|| invalid_value(flag))?,
                };
                opts.config = (!value.is_empty()).then(|| value.into());
            }
            b"--target" | b"-t" => {
                // An attached value is one argument. Separate values join
                // with `;` into one CMake list, as in `cmCommandLineArgument`.
                let attached = inline.is_some();
                let mut targets = BString::from(required(None)?);
                while !attached && let Some(next) = take_value(&mut args) {
                    targets.push(b';');
                    targets.extend_from_slice(next);
                }
                opts.targets
                    .extend(list::split(&targets, list::Empty::Drop));
            }
            b"--resolve-package-references" => {
                let mode = inline.or_else(|| take_value(&mut args)).and_then(|mode| {
                    [
                        (b"on".as_slice(), PackageReferences::On),
                        (b"only", PackageReferences::Only),
                        (b"off", PackageReferences::Off),
                    ]
                    .into_iter()
                    .find_map(|(name, value)| name.eq_ignore_ascii_case(mode).then_some(value))
                });
                let Some(mode) = mode else {
                    return Err(String::new());
                };
                opts.resolve_packages = Some(mode);
            }
            b"--clean-first" if inline.is_none() => opts.clean_first = true,
            b"-v" | b"--verbose" if inline.is_none() => opts.verbose = true,
            _ => return Err(unknown_mode_option(arg, FLAGS)),
        }
    }
    Ok(opts)
}

impl Options {
    fn apply_preset(&mut self, settings: BuildSettings) -> Result<(), &'static str> {
        // The preset fills a parallel level that the command line and the
        // environment leave unset or at the native default.
        if matches!(self.jobs, None | Some(Jobs::Default))
            && let Some(count) = settings.jobs
        {
            let jobs = match i32::try_from(count) {
                Ok(0) => Jobs::Default,
                Ok(_) => Jobs::Count(count),
                Err(_) => return Err("The build preset \"jobs\" value is too large."),
            };
            self.jobs = Some(jobs);
        }
        if self.targets.is_empty() {
            self.targets = settings.targets.unwrap_or_default();
        }
        if self.config.is_none() {
            self.config = settings.configuration;
        }
        self.clean_first |= settings.clean_first.unwrap_or(false);
        if self.resolve_packages.is_none() {
            self.resolve_packages = settings.resolve_package_references;
        }
        self.verbose |= settings.verbose.unwrap_or(false);
        // Native tool arguments from the command line replace the preset list.
        if self.native.is_empty()
            && let Some(native) = settings.native_tool_options
        {
            self.native = native;
        }
        Ok(())
    }
}

fn preset_source(host: &dyn Host, dir: Option<&Path>) -> PathBuf {
    let Some(dir) = dir else {
        return host.initial_cwd();
    };
    cache::load(host, dir)
        .ok()
        .and_then(|cache| {
            cache
                .get(b"CMAKE_HOME_DIRECTORY")
                .map(|entry| path::to_native(&entry.value))
        })
        .unwrap_or_else(|| dir.to_path_buf())
}

fn resolve_preset(
    host: &dyn Host,
    persona: crate::persona::Persona,
    opts: &Options,
    name: &[u8],
) -> Result<ResolvedPreset, i32> {
    let custom = opts.presets_file.as_deref();
    if opts.dir.is_none() {
        return presets::resolve_for_mode(host, persona, PresetKind::Build, name, custom);
    }
    let source = preset_source(host, opts.dir.as_deref());
    let presets = presets::load(host, &source, custom)?;
    let env = EnvSnapshot::from_host(host);
    presets
        .resolve(PresetKind::Build, name, &env)
        .map_err(|error| {
            let missing = error.message.starts_with("No such ");
            crate::emit_cli_error(host, error.message);
            if missing {
                presets::suggest_preset(host, persona, &presets, &env, PresetKind::Build, name);
            }
            1
        })
}

pub(crate) fn run(
    argv: &[BString],
    args: &[BString],
    persona: crate::persona::Persona,
    host: &dyn Host,
) -> i32 {
    let mut opts = match parse(host, args) {
        Ok(opts) => opts,
        Err(message) => return usage(host, persona, &message),
    };
    if let Some(listing) = opts.list_presets {
        return presets::list(
            host,
            &preset_source(host, opts.dir.as_deref()),
            opts.presets_file.as_deref(),
            listing,
        );
    }

    let mut env: BTreeMap<_, _> = host.env_all().into_iter().collect();
    if opts.jobs.is_none()
        && let Some(value) = env.get(b"CMAKE_BUILD_PARALLEL_LEVEL".as_slice())
    {
        match parse_jobs(b"CMAKE_BUILD_PARALLEL_LEVEL", value, true) {
            Ok(jobs) => opts.jobs = Some(jobs),
            Err(message) => return usage(host, persona, &message),
        }
    }
    if let Some(name) = &opts.preset {
        let preset = match resolve_preset(host, persona, &opts, name) {
            Ok(preset) => preset,
            Err(code) => return code,
        };
        if opts.dir.is_none() {
            opts.dir = preset.binary_dir.map(|dir| resolve_cli_path(host, &dir));
        }
        if let PresetSettings::Build(settings) = preset.settings
            && let Err(message) = opts.apply_preset(settings)
        {
            crate::emit_cli_error(host, message);
            return 1;
        }
        for (key, value) in preset.environment {
            if let Some(value) = value {
                env.insert(key, value);
            } else {
                env.remove(&key);
            }
        }
    }
    let Some(dir) = opts.dir.as_deref() else {
        return usage(host, persona, "");
    };
    if opts.targets.iter().any(|target| target == b"clean")
        && opts.targets.iter().any(|target| target != b"clean")
    {
        return usage(
            host,
            persona,
            "Error: Building 'clean' and other targets together is not supported.",
        );
    }
    opts.verbose |= env.contains_key(b"VERBOSE".as_slice());
    crate::instrument_lifecycle(
        host,
        dir,
        argv,
        wefti_instrument::SnippetRole::CMakeBuild,
        wefti_instrument::Hook::PostCMakeBuild,
        || {
            if let Some(flag) = host.env_get(wefti_instrument::IN_CMAKE_BUILD_ENV) {
                env.insert(wefti_instrument::IN_CMAKE_BUILD_ENV.into(), flag);
            }
            dispatch(host, dir, &opts, persona, env.into_iter().collect())
        },
    )
}

fn error(host: &dyn Host, message: &str) -> CommandExit {
    host.write_out(Stream::Stderr, format!("Error: {message}\n").as_bytes());
    CommandExit::Code(1)
}

fn dispatch(
    host: &dyn Host,
    dir: &Path,
    opts: &Options,
    persona: Persona,
    env: Vec<(BString, BString)>,
) -> CommandExit {
    if !host
        .metadata(dir, Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::Dir)
    {
        return error(
            host,
            &format!("{} is not a directory", path::from_native_cmake(dir)),
        );
    }
    let cache_dir = cache_dir(host, dir);
    if !host
        .metadata(&cache_dir.join("CMakeCache.txt"), Follow::Yes)
        .is_ok_and(|meta| meta.kind == FileKind::File)
    {
        return error(host, "not a CMake build directory (missing CMakeCache.txt)");
    }
    let Ok(cache) = cache::load(host, &cache_dir) else {
        return error(host, "could not load cache");
    };
    let Some(generator) = cache.get(b"CMAKE_GENERATOR") else {
        return error(host, "could not find CMAKE_GENERATOR in Cache");
    };
    let Some(kind) = GeneratorKind::from_name(&generator.value) else {
        return error(
            host,
            &format!("could not create CMAKE_GENERATOR \"{}\"", generator.value),
        );
    };
    let cached = |key: &[u8]| {
        cache
            .get(key)
            .map(|entry| entry.value.clone())
            .unwrap_or_default()
    };
    let project_name = cached(b"CMAKE_PROJECT_NAME");
    // A Visual Studio configure caches neither `CMAKE_MAKE_PROGRAM` nor
    // `CMAKE_VS_PLATFORM_NAME`. `cmake::Build` applies the cached generator
    // instance and platform to the generator, as `cmake --build` does.
    let (make_program, platform) = match kind {
        GeneratorKind::VisualStudio(version) => {
            let make_program = cache.get(b"CMAKE_MAKE_PROGRAM").map_or_else(
                || wefti_commands::vs_msbuild(host, version, &cached(b"CMAKE_GENERATOR_INSTANCE")),
                |entry| entry.value.clone(),
            );
            let platform =
                wefti_model::parse_vs_platform(kind, &cached(b"CMAKE_GENERATOR_PLATFORM"))
                    .ok()
                    .and_then(|platform| platform.name)
                    .unwrap_or_default();
            (make_program, platform)
        }
        _ => (cached(b"CMAKE_MAKE_PROGRAM"), BString::default()),
    };
    let build_dir = path::from_native_cmake(dir);
    let request = BuildRequest {
        generator: kind,
        build_dir: &build_dir,
        project_name: &project_name,
        make_program: &make_program,
        config: opts.config.as_ref().map(|config| config.as_slice()),
        targets: &opts.targets,
        jobs: match opts.jobs {
            None => BuildJobs::None,
            Some(Jobs::Default) => BuildJobs::Default,
            Some(Jobs::Count(count)) => BuildJobs::Count(count),
        },
        clean_first: opts.clean_first,
        verbose: opts.verbose
            || matches!(kind, GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig)
                && wefti_base::truth::is_on(&cached(b"CMAKE_VERBOSE_MAKEFILE")),
        native_args: &opts.native,
        platform: &platform,
    };
    let ninja = matches!(kind, GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig);
    let unset = wefti_base::truth::is_off(&make_program);
    let fallback = ninja
        && persona == Persona::Native
        && (unset || !executable(host, dir, &make_program, &env));
    if fallback {
        host.write_out(
            Stream::Stderr,
            b"wefti: ninja not found; using the built-in executor\n",
        );
    }
    let compat_ninja = ninja && persona == Persona::Compat;
    let planned = match kind {
        GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig => {
            wefti_gen_ninja::build_commands(&request)
        }
        GeneratorKind::UnixMakefiles => wefti_gen_make::build_commands(&request),
        GeneratorKind::NMakeMakefiles => wefti_gen_make::build_commands_nmake(&request),
        #[cfg(any(target_os = "macos", feature = "xcode-cross"))]
        GeneratorKind::Xcode => wefti_gen_xcode::build::build_commands_with_workspace(
            &request,
            &cached(b"CMAKE_OSX_SYSROOT"),
            host,
        ),
        #[cfg(any(windows, feature = "vs-cross"))]
        GeneratorKind::VisualStudio(_) => wefti_gen_vs::build::build_commands_with_restore(
            &request,
            restore_mode(opts.resolve_packages),
            &cache,
            host,
        ),
        #[cfg(not(any(target_os = "macos", feature = "xcode-cross")))]
        GeneratorKind::Xcode => {
            return error(
                host,
                &format!("could not create CMAKE_GENERATOR \"{}\"", generator.value),
            );
        }
        #[cfg(not(any(windows, feature = "vs-cross")))]
        GeneratorKind::VisualStudio(_) => {
            return error(
                host,
                &format!("could not create CMAKE_GENERATOR \"{}\"", generator.value),
            );
        }
    };
    let commands = match planned {
        Ok(commands) => commands,
        Err(err) => return error(host, &err.to_string()),
    };
    // Run the commands in order. Stop at the first command that fails.
    let mut exit = CommandExit::Code(0);
    let clean_first = opts.clean_first && commands.len() > 1;
    for (index, command) in commands.into_iter().enumerate() {
        let Some((program, args)) = command.argv.split_first() else {
            continue;
        };
        let args = if matches!(kind, GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig)
            && let [flag, directory, rest @ ..] = args
            && flag == "-C"
            && directory == &command.working_dir
        {
            rest
        } else {
            args
        };
        let clean = clean_first && index == 0;
        let compat_error = |kind| {
            (compat_ninja
                && matches!(
                    kind,
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ))
            .then(|| ninja_spawn_error(host, &request, clean, kind))
        };
        exit = if fallback {
            CommandExit::Code(crate::build_cmd::fallback(
                &path::to_native(&command.working_dir),
                args,
                host,
                env.clone(),
            ))
        } else if compat_ninja && unset {
            ninja_spawn_error(
                host,
                &BuildRequest {
                    make_program: b"",
                    ..request
                },
                clean,
                unset_program_error(host, dir, &env),
            )
        } else {
            run_native(
                host,
                &RunRequest {
                    pipeline: vec![CommandSpec {
                        program: program.clone(),
                        args: args.to_vec(),
                    }],
                    cwd: path::to_native(&command.working_dir),
                    env: env.clone(),
                    stdin: Input::Inherit,
                    stdout: Output::Capture,
                    stderr: Output::Capture,
                    timeout: None,
                    tee: true,
                    default_error_mode: false,
                },
                compat_error,
            )
        };
        if exit.code() != 0 {
            return exit;
        }
    }
    exit
}

fn executable(host: &dyn Host, dir: &Path, program: &BString, env: &[(BString, BString)]) -> bool {
    let program = path::to_native(program);
    let windows = host.system().sysname.eq_ignore_ascii_case(b"Windows");
    let is_executable = |path: &Path| {
        let regular = |path: &Path| {
            host.metadata_fresh(path, Follow::Yes).is_ok_and(|meta| {
                meta.kind == FileKind::File && (windows || meta.mode & 0o111 != 0)
            })
        };
        regular(path)
            || (windows && path.extension().is_none() && regular(&path.with_extension("exe")))
    };
    if program.is_absolute() || program.components().count() > 1 {
        return is_executable(&dir.join(program));
    }
    path_entries(env, windows).is_some_and(|directories| {
        directories
            .into_iter()
            .any(|entry| is_executable(&dir.join(entry).join(&program)))
    })
}

fn path_entries(env: &[(BString, BString)], windows: bool) -> Option<Vec<PathBuf>> {
    let (_, value) = env
        .iter()
        .find(|(key, _)| key == "PATH" || (windows && key.eq_ignore_ascii_case(b"PATH")))?;
    #[cfg(any(unix, windows))]
    let directories = std::env::split_paths(&path::to_native(value)).collect();
    #[cfg(not(any(unix, windows)))]
    let directories = value
        .as_slice()
        .split(|&byte| byte == b':')
        .map(path::to_native)
        .collect();
    Some(directories)
}

fn unset_program_error(
    host: &dyn Host,
    dir: &Path,
    env: &[(BString, BString)],
) -> std::io::ErrorKind {
    use std::io::ErrorKind;
    let windows = host.system().sysname.eq_ignore_ascii_case(b"Windows");
    if windows {
        return ErrorKind::NotFound;
    }
    // An empty program resolves to each PATH directory itself. The OS reports
    // permission denied if any directory exists.
    let directories =
        path_entries(env, false).unwrap_or_else(|| vec!["/usr/bin".into(), "/bin".into()]);
    if directories
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty())
        .any(|path| {
            host.metadata(&dir.join(path), Follow::Yes)
                .is_ok_and(|meta| meta.kind == FileKind::Dir)
        })
    {
        ErrorKind::PermissionDenied
    } else {
        ErrorKind::NotFound
    }
}

fn ninja_spawn_error(
    host: &dyn Host,
    request: &BuildRequest<'_>,
    clean_first: bool,
    kind: std::io::ErrorKind,
) -> CommandExit {
    let problem = match kind {
        std::io::ErrorKind::PermissionDenied => "permission denied",
        _ => "no such file or directory",
    };
    let mut args = vec![String::from_utf8_lossy(request.make_program).into_owned()];
    if request.verbose {
        args.push("-v".into());
    }
    if let BuildJobs::Count(jobs) = request.jobs {
        args.extend(["-j".into(), jobs.to_string()]);
    }
    if request.generator == GeneratorKind::NinjaMultiConfig
        && let Some(config) = request.config.filter(|config| !config.is_empty())
    {
        args.extend([
            "-f".into(),
            format!("build-{}.ninja", String::from_utf8_lossy(config)),
        ]);
    }
    if clean_first {
        args.push("clean".into());
    } else {
        args.extend(
            request
                .native_args
                .iter()
                .chain(request.targets)
                .map(ToString::to_string),
        );
    }
    let reason = |command: &str| {
        if clean_first {
            "execution of make clean failed.".into()
        } else {
            format!("build tool execution failed, command was: {command}")
        }
    };
    if request.verbose {
        let command = args
            .iter()
            .map(|arg| {
                let escaped = arg.replace('"', r#"\""#);
                if arg.is_empty() || arg.contains([' ', '\t']) {
                    format!(r#""{escaped}""#)
                } else {
                    escaped
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let which = if clean_first {
            "Run Clean Command"
        } else {
            "Run Build Command(s)"
        };
        host.write_out(
            Stream::Stdout,
            format!(
                "Change Dir: '{}'\n\n{which}: {command}\n\nGenerator: {}\n",
                String::from_utf8_lossy(request.build_dir),
                reason(&command)
            )
            .as_bytes(),
        );
    }
    host.write_out(
        Stream::Stderr,
        format!(
            "{problem}\nCMake Error: Generator: {}\n",
            reason(&args.join(" "))
        )
        .as_bytes(),
    );
    CommandExit::Code(1)
}

/// Return the directory whose `CMakeCache.txt` a build of `requested` uses.
///
/// This is `cmake::FindCacheFile`: when `requested` has no cache but has a
/// `CMakeFiles` directory, the nearest ancestor with a cache is used. The
/// build itself still runs in `requested`.
pub(crate) fn cache_dir(host: &dyn Host, requested: &Path) -> PathBuf {
    let exists = |path: &Path| host.metadata(path, Follow::Yes).is_ok();
    if exists(&requested.join("CMakeCache.txt")) || !exists(&requested.join("CMakeFiles")) {
        return requested.to_path_buf();
    }
    requested
        .ancestors()
        .skip(1)
        .find(|dir| exists(&dir.join("CMakeCache.txt")))
        .unwrap_or(requested)
        .to_path_buf()
}

#[cfg(any(windows, feature = "vs-cross"))]
fn restore_mode(mode: Option<PackageReferences>) -> wefti_gen_vs::build::RestoreMode {
    use wefti_gen_vs::build::RestoreMode;
    match mode {
        None => RestoreMode::Default,
        Some(PackageReferences::On) => RestoreMode::On,
        Some(PackageReferences::Off) => RestoreMode::Off,
        Some(PackageReferences::Only) => RestoreMode::Only,
    }
}

fn run_native(
    host: &dyn Host,
    request: &RunRequest,
    spawn_error: impl Fn(std::io::ErrorKind) -> Option<CommandExit>,
) -> CommandExit {
    let result = host.run(request, &mut |stream, bytes| host.write_out(stream, bytes));
    match result {
        Ok(output) => match output.results.first() {
            Some(ProcessResult::Exited(code)) => CommandExit::Code(*code),
            Some(ProcessResult::Signaled(signal)) => CommandExit::Signal(*signal),
            Some(ProcessResult::SpawnFailed(err)) => {
                spawn_error(err.kind).unwrap_or_else(|| error(host, &err.to_string()))
            }
            _ => error(host, "build command did not complete"),
        },
        Err(err) => spawn_error(err.kind).unwrap_or_else(|| error(host, &err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use wefti_base::BString;
    use wefti_host::PureHost;

    use super::parse;

    #[test]
    fn build_config_accepts_separate_empty_value_and_rejects_attached_empty() {
        let host = PureHost::default();
        let args: Vec<BString> = ["build", "--config", "Release", "--config", ""]
            .into_iter()
            .map(BString::from)
            .collect();
        let opts = match parse(&host, &args) {
            Ok(opts) => opts,
            Err(message) => panic!("unexpected parse error: {message}"),
        };
        assert_eq!(opts.config, None);

        let args: Vec<BString> = ["build", "--config="]
            .into_iter()
            .map(BString::from)
            .collect();
        assert!(parse(&host, &args).is_err());

        let args: Vec<BString> = ["build", "--config", "Debug"]
            .into_iter()
            .map(BString::from)
            .collect();
        let opts = match parse(&host, &args) {
            Ok(opts) => opts,
            Err(message) => panic!("unexpected parse error: {message}"),
        };
        assert_eq!(opts.config, Some(BString::from("Debug")));
    }
}

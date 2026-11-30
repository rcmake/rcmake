// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::{Component, Path, PathBuf};

use rcmake_base::BString;
use rcmake_host::path;

use super::toolchain::Family;

pub(super) struct Flags {
    pub(super) source: Option<BString>,
    pub(super) inputs: Vec<PathBuf>,
    pub(super) depfile: Option<PathBuf>,
    pub(super) search: Vec<BString>,
    pub(super) include_directories: Vec<PathBuf>,
    pub(super) library_directories: Vec<PathBuf>,
    pub(super) frameworks: bool,
    /// The command asks the driver or linker to print its commands.
    pub(super) verbose: bool,
}

pub(super) fn classify(
    args: &[BString],
    cwd: &Path,
    family: Family,
    external_source: Option<&Path>,
) -> Option<Flags> {
    let mut flags = Flags {
        source: None,
        inputs: Vec::new(),
        depfile: None,
        search: Vec::new(),
        include_directories: Vec::new(),
        library_directories: Vec::new(),
        frameworks: false,
        verbose: false,
    };
    if family == Family::Msvc {
        return msvc(args, cwd, flags, external_source);
    }
    let mut args = args.iter();
    let mut compile = false;
    let mut output = false;
    let mut system_dependencies = true;
    while let Some(arg) = args.next() {
        match arg.as_slice() {
            b"-c" => compile = true,
            b"-o" | b"-MF" | b"-MT" | b"-MQ" => {
                let value = path::to_native(args.next()?);
                if !private_path(cwd, &value) {
                    return None;
                }
                output |= arg == "-o";
                if arg == "-MF" {
                    flags.depfile = Some(cwd.join(value));
                }
            }
            b"-I" | b"-iquote" | b"-isystem" | b"-idirafter" | b"-F" | b"-iframework" | b"-L" => {
                let value = args.next()?;
                search_path(&mut flags, arg, value, cwd)?;
            }
            b"-isysroot" | b"--sysroot" | b"-arch" => {
                let value = args.next()?;
                if arg == "-arch"
                    && !matches!(
                        value.as_slice(),
                        b"arm64" | b"arm64e" | b"x86_64" | b"x86_64h"
                    )
                {
                    return None;
                }
                flags.search.extend([arg.clone(), value.clone()]);
            }
            value if value.starts_with(b"--sysroot=") => {
                let sysroot = value.strip_prefix(b"--sysroot=")?;
                if sysroot.is_empty() || sysroot.contains(&0) {
                    return None;
                }
                flags
                    .search
                    .extend([BString::from("--sysroot"), BString::from(sysroot)]);
            }
            b"-D" | b"-U" => {
                let value = args.next()?;
                let combined = [arg.as_slice(), value.as_slice()].concat();
                if !pure_flag(&combined) {
                    return None;
                }
            }
            b"-Xlinker" => {
                let value = args.next()?;
                if is_safe_linker_flag(value) {
                    // Pure linker flag without external file inputs or side effects.
                } else if value.as_slice() == b"-z" {
                    if args.next()?.as_slice() != b"-Xlinker" || !is_safe_z_keyword(args.next()?) {
                        return None;
                    }
                } else if value.as_slice() == b"-undefined" {
                    if args.next()?.as_slice() != b"-Xlinker"
                        || !is_safe_undefined_mode(args.next()?)
                    {
                        return None;
                    }
                } else if is_safe_linker_version_flag(value) {
                    if args.next()?.as_slice() != b"-Xlinker" || !is_version_number(args.next()?) {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            b"-framework" => {
                if !library_name(args.next()?) {
                    return None;
                }
                flags.frameworks = true;
            }
            b"-v" | b"-Wl,-v" => flags.verbose = true,
            b"-MD" => system_dependencies = true,
            b"-MMD" => system_dependencies = false,
            b"-nostdinc" | b"-nostdinc++" => flags.search.push(arg.clone()),
            b"-pie" | b"-no-pie" | b"-nopie" | b"-rdynamic" => {}
            value if admit_wl_flag(value) => {}
            value if value.starts_with(b"-l") && library_name(value.strip_prefix(b"-l")?) => {}
            value if pure_flag(value) => {
                if value.starts_with(b"-std=")
                    || value.starts_with(b"-stdlib=")
                    || value.starts_with(b"-m")
                {
                    flags.search.push(arg.clone());
                }
            }
            value if attached_search(value).is_some() => {
                let (option, value) = attached_search(value)?;
                search_path(&mut flags, option, value, cwd)?;
            }
            value if !value.starts_with(b"-") => {
                let file = path::to_native(value);
                if source_language(value).is_some()
                    && (private_path(cwd, &file) || external_source == Some(file.as_path()))
                {
                    if flags.source.replace(arg.clone()).is_some() {
                        return None;
                    }
                } else if (value.ends_with(b".o") && private_path(cwd, &file))
                    || (file.is_absolute() && library_file(value))
                {
                    flags.inputs.push(cwd.join(file));
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    (system_dependencies
        && output
        && compile == flags.source.is_some()
        && (compile || !flags.inputs.is_empty()))
    .then_some(flags)
}

fn msvc(
    args: &[BString],
    cwd: &Path,
    mut flags: Flags,
    external_source: Option<&Path>,
) -> Option<Flags> {
    let mut args = args.iter();
    let mut compile = false;
    let mut output = false;
    while let Some(arg) = args.next() {
        let bytes = arg.as_slice();
        match bytes {
            b"/c" | b"-c" => compile = true,
            b"/I" | b"-I" | b"/external:I" => {
                let option = args.next()?;
                flags
                    .include_directories
                    .push(absolute_search(cwd, option)?);
            }
            b"/sourceDependencies" => {
                let file = path::to_native(args.next()?);
                if !private_path(cwd, &file) {
                    return None;
                }
                flags.depfile = Some(cwd.join(file));
            }
            b"/nologo" | b"/TP" | b"/TC" => {}
            value if value.starts_with(b"/Fo") || value.starts_with(b"-Fo") => {
                let file = path::to_native(value.get(3..)?);
                if !private_path(cwd, &file) {
                    return None;
                }
                output = true;
            }
            value if value.starts_with(b"/I") || value.starts_with(b"-I") => {
                flags
                    .include_directories
                    .push(absolute_search(cwd, value.get(2..)?)?);
            }
            value if value.starts_with(b"/external:I") => {
                flags
                    .include_directories
                    .push(absolute_search(cwd, value.strip_prefix(b"/external:I")?)?);
            }
            value if value.starts_with(b"/external:env:") => flags.search.push(value.into()),
            value
                if [b"/O".as_slice(), b"/W", b"/D", b"/EH", b"/std:", b"/Zc:"]
                    .iter()
                    .any(|prefix| value.starts_with(prefix)) => {}
            b"/MD" | b"/MDd" | b"/MT" | b"/MTd" => {}
            value
                if source_language(value).is_some()
                    && (private_path(cwd, &path::to_native(value))
                        || external_source == Some(path::to_native(value).as_path())) =>
            {
                if flags.source.replace(arg.clone()).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    (compile && output && flags.source.is_some()).then_some(flags)
}

pub(super) fn pure_flag(value: &[u8]) -> bool {
    if value.contains(&0) || value.contains(&b'\n') || value.contains(&b'\r') {
        return false;
    }
    if let Some(define) = value
        .strip_prefix(b"-D")
        .or_else(|| value.strip_prefix(b"-U"))
    {
        let mut parts = define.splitn(2, |&byte| byte == b'=');
        let name = parts.next().unwrap_or_default();
        let macro_value = parts.next();
        if value.starts_with(b"-U") && macro_value.is_some() {
            return false;
        }
        // Reject path/header delimiters in macro values so `-D FOO=<abs/header.h>` or
        // `-DFOO="header.h"` cannot pass an untracked path to `__has_include` / `#include`.
        if macro_value.is_some_and(|rhs| {
            rhs.iter()
                .any(|byte| matches!(byte, b'<' | b'>' | b'"' | b'/' | b'\\'))
        }) {
            return false;
        }
        return name.split_first().is_some_and(|(&first, rest)| {
            (first.is_ascii_alphabetic() || first == b'_')
                && rest
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        }) && ![
            b"_Pragma".as_slice(),
            b".incbin",
            b"__has_embed",
            b"\"/",
            b"../",
            b"__DATE__",
            b"__TIME__",
            b"__TIMESTAMP__",
        ]
        .iter()
        .any(|needle| value.windows(needle.len()).any(|part| part == *needle));
    }
    if value.starts_with(b"-W") {
        return ![b"-Wl,".as_slice(), b"-Wa,", b"-Wp,"]
            .iter()
            .any(|prefix| value.starts_with(prefix));
    }
    if let Some(minimum) = [
        b"-mmacosx-version-min=".as_slice(),
        b"-mmacos-version-min=",
        b"-miphoneos-version-min=",
        b"-mios-version-min=",
    ]
    .into_iter()
    .find_map(|prefix| value.strip_prefix(prefix))
    {
        return is_version_number(minimum);
    }
    matches!(
        value,
        b"-g"
            | b"-g0"
            | b"-g1"
            | b"-g2"
            | b"-g3"
            | b"-ggdb"
            | b"-ggdb0"
            | b"-ggdb1"
            | b"-ggdb2"
            | b"-ggdb3"
            | b"-gdwarf"
            | b"-gdwarf-2"
            | b"-gdwarf-3"
            | b"-gdwarf-4"
            | b"-gdwarf-5"
            | b"-O0"
            | b"-O1"
            | b"-O2"
            | b"-O3"
            | b"-Os"
            | b"-Oz"
            | b"-Og"
            | b"-Ofast"
            | b"-O"
            | b"-pthread"
            | b"-pthreads"
            | b"-pedantic"
            | b"-pedantic-errors"
            | b"-pipe"
            | b"-ansi"
            | b"-w"
            | b"-stdlib=libc++"
            | b"-stdlib=libstdc++"
            | b"-stdlib=platform"
            | b"-Qunused-arguments"
            | b"-fdiagnostics-show-option"
            | b"-fno-diagnostics-show-option"
    ) || codegen_flag(value)
        || value.strip_prefix(b"-std=").is_some_and(|name| {
            !name.is_empty()
                && name
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-".contains(byte))
        })
}

/// Return whether `value` is a `-Wl,...` argument whose comma-separated linker
/// options are all pure and side-effect-free (no linker scripts, plugins,
/// response files, extra search paths, or output redirects).
pub(super) fn admit_wl_flag(value: &[u8]) -> bool {
    value.strip_prefix(b"-Wl,").is_some_and(admit_linker_args)
}

/// Return whether every comma-separated linker option in `rest` is pure and
/// side-effect-free.
pub(super) fn admit_linker_args(rest: &[u8]) -> bool {
    if rest.is_empty() || rest.contains(&0) || rest.contains(&b'\n') || rest.contains(&b'\r') {
        return false;
    }
    let mut tokens = rest.split(|&byte| byte == b',');
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            return false;
        }
        if token == b"-z" {
            let Some(keyword) = tokens.next() else {
                return false;
            };
            if !is_safe_z_keyword(keyword) {
                return false;
            }
        } else if token == b"-undefined" {
            let Some(mode) = tokens.next() else {
                return false;
            };
            if !is_safe_undefined_mode(mode) {
                return false;
            }
        } else if is_safe_linker_version_flag(token) {
            let Some(version) = tokens.next() else {
                return false;
            };
            if !is_version_number(version) {
                return false;
            }
        } else if !is_safe_linker_flag(token) {
            return false;
        }
    }
    true
}

fn is_version_number(value: &[u8]) -> bool {
    !value.is_empty()
        && value.first().is_some_and(u8::is_ascii_digit)
        && value
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'.')
}

fn is_safe_linker_version_flag(token: &[u8]) -> bool {
    matches!(
        token,
        b"-macosx_version_min" | b"-macos_version_min" | b"-ios_version_min"
    )
}

fn is_safe_undefined_mode(mode: &[u8]) -> bool {
    matches!(
        mode,
        b"error" | b"warning" | b"suppress" | b"dynamic_lookup"
    )
}

fn is_safe_z_keyword(keyword: &[u8]) -> bool {
    matches!(
        keyword,
        b"relro"
            | b"norelro"
            | b"now"
            | b"lazy"
            | b"noexecstack"
            | b"execstack"
            | b"defs"
            | b"undefs"
            | b"origin"
            | b"nodelete"
            | b"nodlopen"
            | b"combreloc"
            | b"nocombreloc"
            | b"nocopyreloc"
            | b"ignore"
            | b"record"
            | b"separate-code"
            | b"noseparate-code"
            | b"ibt"
            | b"shstk"
            | b"ibtplt"
            | b"pack-relative-relocs"
            | b"nopack-relative-relocs"
            | b"muldefs"
            | b"text"
            | b"notext"
            | b"textoff"
            | b"global"
            | b"initfirst"
            | b"interpose"
            | b"loadfltr"
            | b"nodefaultlib"
            | b"nodump"
            | b"nop"
            | b"rodynamic"
            | b"start-stop-gc"
            | b"nostart-stop-gc"
            | b"unique-symbol"
            | b"nounique-symbol"
            | b"wxneeded"
            | b"cet-report=none"
            | b"cet-report=warning"
            | b"cet-report=error"
    )
}

/// Pure boolean/keyword linker options that never read untracked files, load
/// plugins, redirect outputs, or alter library search paths.
fn is_safe_linker_flag(token: &[u8]) -> bool {
    if token.strip_prefix(b"-z").is_some_and(is_safe_z_keyword) {
        return true;
    }
    matches!(
        token,
        b"-pie"
            | b"--pie"
            | b"-no_pie"
            | b"-no-pie"
            | b"--no-pie"
            | b"-nopie"
            | b"-search_paths_first"
            | b"-headerpad_max_install_names"
            | b"-dead_strip"
            | b"-dead_strip_dylibs"
            | b"-no_dead_strip_inits_and_terms"
            | b"-bind_at_load"
            | b"-twolevel_namespace"
            | b"-flat_namespace"
            | b"-no_compact_unwind"
            | b"-no_warn_duplicate_libraries"
            | b"-fixup_chains"
            | b"-no_fixup_chains"
            | b"-fatal_warnings"
            | b"-warn_commons"
            | b"-warn_compact_unwind"
            | b"-mark_dead_strippable_dylib"
            | b"-single_module"
            | b"-multi_module"
            | b"--as-needed"
            | b"--no-as-needed"
            | b"--no-undefined"
            | b"--allow-shlib-undefined"
            | b"--no-allow-shlib-undefined"
            | b"--unresolved-symbols=ignore-all"
            | b"--unresolved-symbols=report-all"
            | b"--unresolved-symbols=ignore-in-shared-libs"
            | b"--unresolved-symbols=ignore-in-object-files"
            | b"--gc-sections"
            | b"--no-gc-sections"
            | b"--icf=none"
            | b"--icf=safe"
            | b"--icf=all"
            | b"--enable-new-dtags"
            | b"--disable-new-dtags"
            | b"--gdb-index"
            | b"--no-gdb-index"
            | b"--fatal-warnings"
            | b"--no-fatal-warnings"
            | b"--warn-common"
            | b"--no-warn-common"
            | b"--export-dynamic"
            | b"--no-export-dynamic"
            | b"--eh-frame-hdr"
            | b"--no-eh-frame-hdr"
            | b"--build-id"
            | b"--build-id=none"
            | b"--build-id=sha1"
            | b"--build-id=md5"
            | b"--build-id=fast"
            | b"--build-id=tree"
            | b"--hash-style=gnu"
            | b"--hash-style=sysv"
            | b"--hash-style=both"
            | b"--compress-debug-sections=none"
            | b"--compress-debug-sections=zlib"
            | b"--compress-debug-sections=zstd"
            | b"-Bsymbolic"
            | b"-Bsymbolic-functions"
            | b"-Bsymbolic-non-weak-functions"
            | b"--Bsymbolic"
            | b"--Bsymbolic-functions"
            | b"--disable-auto-import"
            | b"--enable-auto-import"
            | b"--nxcompat"
            | b"--dynamicbase"
            | b"--high-entropy-va"
            | b"--tsaware"
            | b"--no-undefined-version"
            | b"--undefined-version"
            | b"--push-state"
            | b"--pop-state"
            | b"--start-group"
            | b"--end-group"
            | b"--whole-archive"
            | b"--no-whole-archive"
            | b"--rosegment"
            | b"--no-rosegment"
            | b"--pack-dyn-relocs=none"
            | b"--pack-dyn-relocs=android"
            | b"--pack-dyn-relocs=relr"
            | b"--pack-dyn-relocs=android+relr"
            | b"--relr"
            | b"--strip-all"
            | b"--strip-debug"
            | b"--discard-all"
            | b"--discard-locals"
            | b"--optimize-bb-jumps"
            | b"--relax"
            | b"--no-relax"
    )
}

/// Accept code generation options with no external inputs or outputs.
fn codegen_flag(flag: &[u8]) -> bool {
    if matches!(flag, b"-fPIC" | b"-fPIE" | b"-fno-PIC" | b"-fno-PIE") {
        return true;
    }
    let Some(body) = flag
        .strip_prefix(b"-f")
        .or_else(|| flag.strip_prefix(b"-m"))
    else {
        return false;
    };
    let body = body.strip_prefix(b"no-").unwrap_or(body);
    let mut parts = body.splitn(2, |&byte| byte == b'=');
    let name = parts.next().unwrap_or_default();
    let codegen_byte =
        |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+_.-".contains(byte);
    if !name
        .first()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        || !name.iter().all(codegen_byte)
        || parts.next().is_some_and(|value| {
            value.is_empty()
                || value.starts_with(b"-")
                || value
                    .split(|&byte| byte == b'+')
                    .any(|part| part == b"native")
                || !value.iter().all(codegen_byte)
        })
    {
        return false;
    }

    // These options can forward arguments, select other tools, read extra
    // files or CPU settings, or write files outside the normal outputs.
    const DENIED_PREFIXES: &[&[u8]] = &[
        b"auto-profile",
        b"build-session",
        b"cas",
        b"compare-debug",
        b"config",
        b"coverage",
        b"crash-diagnostics",
        b"cs-profile",
        b"debug",
        b"dependency",
        b"depscan",
        b"diagnostics-",
        b"dump",
        b"embed-bitcode",
        b"external-",
        b"file-compilation-dir",
        b"file-prefix-map",
        b"implicit-module",
        b"inventory",
        b"lto",
        b"load",
        b"macro-prefix-map",
        b"memory-profile",
        b"module",
        b"objc",
        b"offload",
        b"openacc",
        b"openmp",
        b"opt-info",
        b"pass-plugin",
        b"pch",
        b"plugin",
        b"prebuilt-module",
        b"profile",
        b"record",
        b"rtlib",
        b"sanitize",
        b"save-",
        b"split-dwarf",
        b"suite",
        b"sycl",
        b"system-",
        b"temporal-profile",
        b"test-coverage",
        b"thinlto",
        b"unwindlib",
        b"use-",
        b"xray",
    ];
    !matches!(
        name,
        b"integrated-as"
            | b"integrated-cc1"
            | b"ld-path"
            | b"linker"
            | b"driver-mode"
            | b"llvm"
            | b"mlir"
            | b"read-main-file-name"
            | b"object-file-name"
            | b"codegen-data-generate"
            | b"codegen-data-use"
            | b"deps-format"
    ) && (!DENIED_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || name == b"diagnostics-color")
}

#[cfg(test)]
mod codegen_tests {
    use super::pure_flag;

    /// Diagnostic text options that read and write no files stay pure.
    #[test]
    fn diagnostic_text_options_are_pure() {
        for flag in [
            "-fdiagnostics-show-option",
            "-fno-diagnostics-show-option",
            "-Qunused-arguments",
        ] {
            assert!(pure_flag(flag.as_bytes()), "{flag}");
        }
        for flag in [
            "-fdiagnostics-format=sarif",
            "-fdiagnostics-add-output=sarif:file=x",
            "-Qy",
        ] {
            assert!(!pure_flag(flag.as_bytes()), "{flag}");
        }
    }

    #[test]
    fn codegen_grammar_rejects_external_effects() {
        for flag in [
            "-fstrict-aliasing",
            "-fno-strict-aliasing",
            "-fvisibility=hidden",
            "-ffunction-sections",
            "-fno-omit-frame-pointer",
            "-mavx2",
            "-march=armv8.2-a",
            "-fmacro-backtrace-limit=0",
        ] {
            assert!(pure_flag(flag.as_bytes()), "{flag}");
        }
        for flag in [
            "-fplugin=/x.so",
            "-fno-plugin=relative",
            "-fuse-ld=lld",
            "-Xclang",
            "-march=native+sve",
            "-mcpu=native",
            "-fprofile-use",
            "-fauto-profile",
            "-fsanitize-ignorelist=x",
            "-fmodules-cache-path=x",
            "-fmodule-map-file=x",
            "-fbuild-session-file=x",
            "-flto=thin",
            "@rsp",
            "-fdebug-prefix-map=a=b",
            "-mllvm",
            "-fcas-path=cas",
            "-fopt-info=out",
            "-fprofile-arcs",
            "-fsanitize=address",
            "-fcodegen-data-use=data",
            "-fvisibility=-hidden",
            "-fcompare-debug",
            "-fcompare-debug=-fdump-tree-all",
            "-fuse-lipo",
            "-fuse-linker-plugin",
            "-fsycl",
            "-fdepscan",
            "-fcs-profile-generate",
            "-fmemory-profile",
            "-ftemporal-profile",
            "-ftest-coverage",
        ] {
            assert!(!pure_flag(flag.as_bytes()), "{flag}");
        }
    }
}

pub(super) fn attached_search(value: &[u8]) -> Option<(&'static [u8], &[u8])> {
    [
        b"-isystem".as_slice(),
        b"-iquote",
        b"-idirafter",
        b"-iframework",
        b"-I",
        b"-F",
        b"-L",
    ]
    .into_iter()
    .find_map(|prefix| {
        value
            .strip_prefix(prefix)
            .filter(|rest| !rest.is_empty())
            .map(|rest| (prefix, rest))
    })
}

fn search_path(flags: &mut Flags, arg: &[u8], value: &[u8], cwd: &Path) -> Option<()> {
    let directory = absolute_search(cwd, value)?;
    if arg == b"-L" {
        flags.library_directories.push(directory);
    } else {
        if matches!(arg, b"-F" | b"-iframework") {
            flags.library_directories.push(directory.clone());
        }
        flags.include_directories.push(directory);
        flags.search.extend([arg.into(), value.into()]);
    }
    Some(())
}

pub(super) fn absolute_search(cwd: &Path, value: &[u8]) -> Option<PathBuf> {
    let directory = path::to_native(value);
    if value.is_empty() || value.contains(&0) || value.starts_with(b"=") {
        return None;
    }
    if !directory.is_absolute() && !private_path(cwd, &directory) && directory != Path::new(".") {
        return None;
    }
    Some(cwd.join(directory))
}

pub(super) fn source_language(name: &[u8]) -> Option<bool> {
    if name.ends_with(b".c") {
        Some(false)
    } else if [b".C".as_slice(), b".cc", b".cpp", b".cxx", b".c++"]
        .iter()
        .any(|ext| name.ends_with(ext))
    {
        Some(true)
    } else {
        None
    }
}

/// Return whether `name` is a plain library or framework name, such as `m` or `Accelerate`.
pub(super) fn library_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-._".contains(byte))
}

pub(super) fn library_file(name: &[u8]) -> bool {
    [b".a".as_slice(), b".so", b".dylib", b".tbd", b".lib"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

pub(super) fn private_path(cwd: &Path, file: &Path) -> bool {
    cwd.join(file).strip_prefix(cwd).is_ok_and(|suffix| {
        !suffix.as_os_str().is_empty()
            && suffix
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_flags_must_keep_system_headers() {
        let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let command = |flags: &[&str]| {
            ["-c", "probe.c", "-o", "probe.o"]
                .into_iter()
                .chain(flags.iter().copied())
                .map(BString::from)
                .collect::<Vec<_>>()
        };
        for (flags, admitted) in [
            (&["-MMD"][..], false),
            (&["-MMD", "-MD"][..], true),
            (&["-MD", "-MMD"][..], false),
            (&["-MG"][..], false),
        ] {
            assert_eq!(
                classify(&command(flags), cwd, Family::Clang, None).is_some(),
                admitted
            );
        }
    }

    #[test]
    fn classify_admits_safe_pie_and_qtbase_compiler_linker_flags() {
        let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        // Path arguments must be absolute on the host.
        let sdk = if cfg!(windows) { "C:/SDK" } else { "/SDK" };
        let (frameworks, libs, sysroot) = (
            format!("-F{sdk}/Frameworks"),
            format!("-L{sdk}/lib"),
            format!("--sysroot={sdk}"),
        );
        let link = |extra: &[&str]| {
            ["probe.o", "-o", "probe"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(BString::from)
                .collect::<Vec<_>>()
        };
        for safe in [
            &["-fPIE", "-Xlinker", "-pie"][..],
            &["-Xlinker", "-no_pie"],
            &["-fPIE", "-pie"],
            &["-no-pie"],
            &["-fPIC", "-Wl,-pie"],
            &["-Wl,-undefined,error"],
            &["-Wl,--no-undefined"],
            &["-Wl,-dead_strip"],
            &["-Wl,--gc-sections"],
            &["-Wl,--fatal-warnings,--enable-new-dtags"],
            &["-Wl,--fatal-warnings,--gdb-index"],
            &["-Wl,--fatal-warnings,-z,relro,-z,now"],
            &["-Xlinker", "-z", "-Xlinker", "relro"],
            &["-Xlinker", "-undefined", "-Xlinker", "error"],
            &[
                "-arch",
                "arm64",
                "-isysroot",
                sdk,
                "-mmacosx-version-min=12.0",
                "-framework",
                "CoreFoundation",
                &frameworks,
                &libs,
                "-lz",
            ],
            &["-rdynamic", "-Wl,-Bsymbolic-functions"],
        ] {
            assert!(
                classify(&link(safe), cwd, Family::AppleClang, None).is_some(),
                "expected safe link flags to be admitted: {safe:?}"
            );
        }

        let compile = |extra: &[&str]| {
            ["-c", "probe.cxx", "-o", "probe.o"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(BString::from)
                .collect::<Vec<_>>()
        };
        for safe in [
            &["-fPIE", "-fPIC", "-std=gnu++20", "-O2", "-g2", "-Wall"][..],
            &["-D", "HAVE_FOO=1", "-U", "OLD_BAR"],
            &[&sysroot, "-arch", "arm64e", "-stdlib=libc++"],
            &[
                "-fcf-protection=full",
                "-fstack-protector-strong",
                "-ftrivial-auto-var-init=pattern",
                "-fvisibility=hidden",
                "-fvisibility-inlines-hidden",
            ],
        ] {
            assert!(
                classify(&compile(safe), cwd, Family::AppleClang, None).is_some(),
                "expected safe compile flags to be admitted: {safe:?}"
            );
        }
    }

    #[test]
    fn classify_rejects_unsafe_plugins_scripts_and_output_redirects() {
        let cwd = Path::new(if cfg!(windows) { "C:/work" } else { "/work" });
        let link = |extra: &[&str]| {
            ["probe.o", "-o", "probe"]
                .into_iter()
                .chain(extra.iter().copied())
                .map(BString::from)
                .collect::<Vec<_>>()
        };
        for unsafe_flags in [
            &["-fplugin=/tmp/evil.so"][..],
            &["-specs=/tmp/custom.specs"],
            &["-Wl,-T,/tmp/script.ld"],
            &["-Wl,--script=/tmp/script.ld"],
            &["-Wl,--version-script=/tmp/v.map"],
            &["-Wl,@/tmp/rsp"],
            &["-Wl,-o,/tmp/stolen"],
            &["-Wl,-force_load,/tmp/lib.a"],
            &["-Wl,--plugin=/tmp/p.so"],
            &["-Wl,--build-id=uuid"],
            &["-Wl,-rpath,/tmp/rpath"],
            &["-Wl,-z,../escape"],
            &["-Wl,-undefined,arbitrary"],
            &["-Xlinker", "-T"],
            &["-Xlinker", "@/tmp/rsp"],
            &["-Xlinker", "-dependency_info"],
            &["-Xlinker", "-o"],
            &["-Xlinker", "-z", "-Xlinker", "../bad"],
            &["-Xlinker", "-undefined", "-Xlinker", "bad"],
            &["-fuse-ld=lld"],
            &["-gsplit-dwarf"],
            &["-D", "BAD=\"/etc/passwd\""],
            &["-D", "FOO=<abs/header.h>"],
            &["-DFOO=<abs/header.h>"],
            &["-D", "FOO=\"header.h\""],
            &["-D", "FOO=sub/header.h"],
            &["-U", "FOO=1"],
        ] {
            assert!(
                classify(&link(unsafe_flags), cwd, Family::AppleClang, None).is_none(),
                "expected unsafe flags to be rejected: {unsafe_flags:?}"
            );
        }
    }
}

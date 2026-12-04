// SPDX-License-Identifier: MIT OR Apache-2.0

//! Native `wefti new` and `wefti init` project scaffolding commands (ADR-070).

#![forbid(unsafe_code)]

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wefti_base::BString;
use wefti_host::{FileKind, Follow, Host, HostResult, Stream, WriteMode};

mod templates;

const EXISTING_LISTFILE: &str =
    "CMakeLists.txt already exists. Move it or use a different directory.";
const OPTIONS: &str = "\
  --exe, --lib             Create an executable (default) or a static library.
  --lang c|cxx             Select C or C++ (default).
  --std 11|14|17|20|23     Set the language standard. Default: C17 or C++20.
  --test                   Add a test and enable CTest.
  --preset, --no-preset    Enable (default) or disable Ninja presets.
  -h, --help               Show this help.
";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Language {
    C,
    #[default]
    Cxx,
}

struct Project {
    name: String,
    library: bool,
    language: Language,
    standard: u8,
    test: bool,
    preset: bool,
}

impl Project {
    fn parse(args: &[BString], init: bool, cwd: &Path) -> Result<Self, String> {
        let mut name = None;
        let (mut library, mut standard, mut preset) = (None, None, None);
        let mut language = Language::default();
        let mut test = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .filter(|value| !value.is_empty() && !value.starts_with(b"-"))
                    .ok_or_else(|| format!("Supply a value for {arg}."))
            };
            match arg.as_slice() {
                b"--name" if init && name.is_none() => name = Some(value()?.clone()),
                b"--lib" | b"--exe" => {
                    let requested = arg == "--lib";
                    if library
                        .replace(requested)
                        .is_some_and(|old| old != requested)
                    {
                        return Err("Use one of --lib and --exe.".into());
                    }
                }
                b"--lang" => {
                    language = match value()?.as_slice() {
                        b"c" => Language::C,
                        b"cxx" => Language::Cxx,
                        _ => return Err("Use --lang c or --lang cxx.".into()),
                    };
                }
                b"--std" => {
                    standard = Some(match value()?.as_slice() {
                        b"11" => 11,
                        b"14" => 14,
                        b"17" => 17,
                        b"20" => 20,
                        b"23" => 23,
                        _ => return Err("Use --std 11, 14, 17, 20, or 23.".into()),
                    });
                }
                b"--preset" | b"--no-preset" => {
                    let requested = arg == "--preset";
                    if preset
                        .replace(requested)
                        .is_some_and(|old| old != requested)
                    {
                        return Err("Use one of --preset and --no-preset.".into());
                    }
                }
                b"--test" => test = true,
                _ if !init && name.is_none() && !arg.starts_with(b"-") => name = Some(arg.clone()),
                _ => return Err(format!("Unexpected argument {arg:?}.")),
            }
        }
        let name = match name {
            Some(name) => name.to_string(),
            None if init => cwd
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Supply a project name with --name.")?
                .to_owned(),
            None => return Err("Supply a project name.".into()),
        };
        if !valid_name(&name, test) {
            return Err(format!(
                "Invalid or reserved project name {name:?}. Use letters, digits, underscores, periods, plus signs, or hyphens."
            ));
        }
        let standard = standard.unwrap_or(if language == Language::C { 17 } else { 20 });
        if language == Language::C && matches!(standard, 14 | 20) {
            return Err("Use --std 11, 17, or 23 with --lang c.".into());
        }
        Ok(Self {
            name,
            library: library.unwrap_or(false),
            language,
            standard,
            test,
            preset: preset.unwrap_or(true),
        })
    }
}

fn valid_name(name: &str, test: bool) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    // Windows reserves these file names even with an extension.
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.ends_with(|c: char| c.is_ascii_digit());
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
        && !device
        && !matches!(
            name,
            "all"
                | "ALL_BUILD"
                | "help"
                | "install"
                | "INSTALL"
                | "preinstall"
                | "clean"
                | "edit_cache"
                | "rebuild_cache"
                | "ZERO_CHECK"
        )
        && !(test && matches!(name, "test" | "RUN_TESTS"))
}

/// Create a project in a new or empty directory.
pub(crate) fn run_new(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    run(args, host.as_ref(), false)
}

/// Create a project in the current directory.
pub(crate) fn run_init(_argv0: Option<&BString>, args: &[BString], host: Arc<dyn Host>) -> i32 {
    run(args, host.as_ref(), true)
}

fn run(args: &[BString], host: &dyn Host, init: bool) -> i32 {
    let command = if init { "init" } else { "new" };
    let usage = if init {
        "Usage: wefti init [--name <name>] [options]"
    } else {
        "Usage: wefti new <name> [options]"
    };
    if args
        .iter()
        .any(|arg| matches!(arg.as_slice(), b"-h" | b"--help"))
    {
        host.write_out(Stream::Stdout, format!("{usage}\n\n{OPTIONS}").as_bytes());
        return 0;
    }
    let cwd = host.initial_cwd();
    let report = |code, message| {
        host.write_out(
            Stream::Stderr,
            format!("wefti {command}: {message}\n").as_bytes(),
        );
        code
    };
    if init {
        match entry(host, &cwd.join("CMakeLists.txt")) {
            Ok(Some(_)) => return report(1, EXISTING_LISTFILE.into()),
            Ok(None) => {}
            Err(message) => return report(1, message),
        }
    }
    let project = match Project::parse(args, init, &cwd) {
        Ok(project) => project,
        Err(message) => return report(2, format!("{message} {usage}")),
    };
    let cwd = match host.canonicalize_fresh(&cwd) {
        Ok(cwd) => cwd,
        Err(error) => return report(1, error.to_string()),
    };
    let root = if init { cwd } else { cwd.join(&project.name) };
    match scaffold(host, &root, &project, init) {
        Ok(()) => {
            host.write_out(
                Stream::Stdout,
                format!("Created project in {}.\n", root.display()).as_bytes(),
            );
            0
        }
        Err(message) => report(1, message),
    }
}

fn scaffold(host: &dyn Host, root: &Path, project: &Project, init: bool) -> Result<(), String> {
    let destination = entry(host, root)?;
    if !init && let Some(kind) = destination {
        let empty = kind == FileKind::Dir
            && host
                .read_dir_bounded(root, 1)
                .map_err(|error| error.to_string())?
                .0
                .is_empty();
        if !empty {
            return Err(format!(
                "{} already exists. Select a new or empty directory.",
                root.display()
            ));
        }
    }

    let listfile = root.join("CMakeLists.txt");
    if entry(host, &listfile)?.is_some() {
        return Err(EXISTING_LISTFILE.into());
    }
    let files = templates::render(project)?;
    let mut dirs = Vec::new();
    let mut writes = Vec::new();
    for (relative, bytes) in files {
        let target = root.join(&relative);
        let mut parent = root.to_path_buf();
        for component in relative
            .iter()
            .take(relative.iter().count().saturating_sub(1))
        {
            parent.push(component);
            match entry(host, &parent)? {
                Some(FileKind::Dir) => {}
                Some(_) => return Err(format!("{} must be a directory.", parent.display())),
                None if !dirs.contains(&parent) => dirs.push(parent.clone()),
                None => {}
            }
        }
        if let Some(kind) = entry(host, &target)? {
            if init
                && kind == FileKind::File
                && (relative == Path::new(".gitignore") || relative == Path::new(".wefti.toml"))
            {
                continue;
            }
            return Err(format!(
                "{} already exists. Move it or use a different directory.",
                target.display()
            ));
        }
        writes.push((target, bytes));
    }

    let create_root = !init && destination.is_none();
    if create_root {
        let parent = root
            .parent()
            .ok_or("The project path must have a parent directory.")?;
        check_directory(host, parent)?;
        host.create_private_dir(root)
            .map_err(|error| error.to_string())?;
    }
    let anchor = ProjectDir::new(host, root)?;
    let result = write_files(&anchor, dirs, writes, |path, bytes| {
        host.write(path, bytes, WriteMode::CreateNew)
    });
    if result.is_err() && create_root && anchor.check(root).is_ok() {
        let _ = host.remove_dir(root);
    }
    result
}

struct ProjectDir<'a> {
    host: &'a dyn Host,
    root: &'a Path,
    identity: (u64, u64),
}

impl<'a> ProjectDir<'a> {
    fn new(host: &'a dyn Host, root: &'a Path) -> Result<Self, String> {
        let identity = check_directory(host, root)?;
        Ok(Self {
            host,
            root,
            identity,
        })
    }

    fn check(&self, dir: &Path) -> Result<(), String> {
        if !dir.starts_with(self.root) || check_directory(self.host, self.root)? != self.identity {
            return Err(format!(
                "The project directory changed at {}.",
                self.root.display()
            ));
        }
        check_directory(self.host, dir)?;
        Ok(())
    }

    fn check_parent(&self, path: &Path) -> Result<(), String> {
        let dir = path
            .parent()
            .ok_or("The project file must have a parent directory.")?;
        self.check(dir)
    }
}

fn check_directory(host: &dyn Host, dir: &Path) -> Result<(u64, u64), String> {
    let meta = host
        .metadata_fresh(dir, Follow::No)
        .map_err(|error| error.to_string())?;
    if meta.kind != FileKind::Dir
        || host
            .canonicalize_fresh(dir)
            .map_err(|error| error.to_string())?
            != dir
    {
        return Err(format!(
            "{} must resolve to the same directory.",
            dir.display()
        ));
    }
    Ok((meta.dev, meta.ino))
}

fn write_files(
    project: &ProjectDir<'_>,
    dirs: Vec<PathBuf>,
    writes: Vec<(PathBuf, Vec<u8>)>,
    create: impl Fn(&Path, &[u8]) -> HostResult<()>,
) -> Result<(), String> {
    let host = project.host;
    let mut created_dirs = Vec::new();
    let mut created_files = Vec::new();
    let result = (|| {
        for dir in dirs {
            project.check_parent(&dir)?;
            host.create_private_dir(&dir)
                .map_err(|error| error.to_string())?;
            created_dirs.push(dir);
        }
        for (file, bytes) in &writes {
            project.check_parent(file)?;
            // A failed write can still create a file.
            created_files.push(file);
            if let Err(error) = create(file, bytes) {
                if error.kind == ErrorKind::AlreadyExists {
                    created_files.pop();
                }
                return Err(format!("Cannot create {}. {error}", file.display()));
            }
        }
        Ok(())
    })();
    if result.is_err() {
        for file in created_files.into_iter().rev() {
            if project.check_parent(file).is_ok() {
                let _ = host.remove_file(file);
            }
        }
        for dir in created_dirs.into_iter().rev() {
            if project.check(&dir).is_ok() {
                let _ = host.remove_dir(&dir);
            }
        }
    }
    result
}

fn entry(host: &dyn Host, path: &Path) -> Result<Option<FileKind>, String> {
    match host.entry_kind(path, Follow::No) {
        Ok(kind) => Ok(Some(kind)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wefti_host::{HostResult, PureHost, ReadRange};
    use wefti_language_tools::config::LintConfig;
    use wefti_language_tools::fmt::{FormatLimits, FormatStyle, format_bytes};
    use wefti_language_tools::lint::{HostWorkspaceReader, LintLimits, lint_bytes};

    fn work() -> std::path::PathBuf {
        Path::new(if cfg!(windows) { "C:/work" } else { "/work" }).to_path_buf()
    }

    fn invoke(host: &dyn Host, args: &[&str], init: bool) -> i32 {
        run(
            &args.iter().copied().map(BString::from).collect::<Vec<_>>(),
            host,
            init,
        )
    }

    fn read(host: &dyn Host, path: &Path) -> HostResult<Vec<u8>> {
        host.read(path, ReadRange::All { limit: 64 * 1024 })
    }

    #[test]
    fn creates_default_executable_and_both_presets() -> Result<(), Box<dyn std::error::Error>> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        assert_eq!(invoke(&host, &["Demo"], false), 0);
        let root = work.join("Demo");
        assert!(read(&host, &root.join("src/main.cpp"))?.starts_with(b"#include"));
        let cmake = String::from_utf8(read(&host, &root.join("CMakeLists.txt"))?)?;
        assert!(cmake.contains("add_executable(Demo src/main.cpp)"));
        assert!(cmake.contains("cxx_std_20"));
        let presets = wefti_presets::load(&root, &host)?;
        for name in ["dev", "release"] {
            let preset = wefti_presets::resolve(
                &presets,
                wefti_presets::PresetKind::Configure,
                name.as_bytes(),
                &wefti_presets::EnvSnapshot::from_host(&host),
            )?;
            assert_eq!(preset.generator, Some("Ninja".into()));
            wefti_presets::resolve(
                &presets,
                wefti_presets::PresetKind::Build,
                name.as_bytes(),
                &wefti_presets::EnvSnapshot::from_host(&host),
            )?;
        }
        Ok(())
    }

    #[test]
    fn creates_a_c_library_and_test_without_presets() -> Result<(), Box<dyn std::error::Error>> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        let args = [
            "--name",
            "c-lib",
            "--lib",
            "--lang",
            "c",
            "--std",
            "11",
            "--test",
            "--no-preset",
        ];
        assert_eq!(invoke(&host, &args, true), 0);
        assert!(read(&host, &work.join("include/c-lib/c-lib.h"))?.starts_with(b"#ifndef"));
        assert!(read(&host, &work.join("src/c-lib.c"))?.starts_with(b"#include"));
        assert!(read(&host, &work.join("tests/c-lib_test.c"))?.starts_with(b"#include"));
        assert!(
            host.metadata(&work.join("CMakePresets.json"), Follow::No)
                .is_err()
        );
        let cmake = String::from_utf8(read(&host, &work.join("CMakeLists.txt"))?)?;
        assert!(cmake.contains("c_std_11"));
        assert!(cmake.contains("add_test(NAME c-lib_test COMMAND c-lib_test)"));
        Ok(())
    }

    #[test]
    fn generated_projects_are_formatted_and_pass_lint() -> Result<(), Box<dyn std::error::Error>> {
        for kind in ["--exe", "--lib"] {
            for lang in ["c", "cxx"] {
                let work = work();
                let host = PureHost::new(work.clone(), work.join("wefti"));
                assert_eq!(
                    invoke(
                        &host,
                        &["Demo", kind, "--lang", lang, "--test", "--preset"],
                        false
                    ),
                    0
                );
                let root = work.join("Demo");
                let cmake = root.join("CMakeLists.txt");
                let bytes = read(&host, &cmake)?;
                assert!(
                    !format_bytes(&bytes, &FormatStyle::default(), &FormatLimits::default())?
                        .changed()
                );
                let reader = HostWorkspaceReader::new(&host, vec![root.clone()], None);
                let findings = lint_bytes(
                    &cmake,
                    &bytes,
                    &LintConfig::default(),
                    &LintLimits::default(),
                    &reader,
                    Some(&root),
                )?
                .findings;
                assert!(findings.is_empty(), "{kind} {lang}: {findings:?}");
                let standard = if lang == "c" {
                    "c_std_17"
                } else {
                    "cxx_std_20"
                };
                let text = String::from_utf8(bytes)?;
                assert!(text.contains(standard));
                let minimum = if lang == "c" { "3.21" } else { "3.20" };
                assert!(
                    text.starts_with(&format!("cmake_minimum_required(VERSION {minimum}...4.5)"))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn refuses_existing_listfile_and_nonempty_new_directory() -> HostResult<()> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        host.seed_file(&work.join("CMakeLists.txt"), b"keep")?;
        host.seed_file(&work.join("Demo/keep"), b"keep")?;
        assert_eq!(invoke(&host, &["--name", "Keep"], true), 1);
        assert_eq!(invoke(&host, &["Demo"], false), 1);
        assert_eq!(read(&host, &work.join("CMakeLists.txt"))?, b"keep");
        assert_eq!(read(&host, &work.join("Demo/keep"))?, b"keep");
        assert!(
            host.metadata(&work.join("Demo/CMakeLists.txt"), Follow::No)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn init_uses_directory_name_and_preserves_user_settings() -> HostResult<()> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        host.seed_file(&work.join(".gitignore"), b"/custom\n")?;
        host.seed_file(&work.join(".wefti.toml"), b"# Keep this file.\n")?;
        assert_eq!(invoke(&host, &["--std", "23"], true), 0);
        assert_eq!(read(&host, &work.join(".gitignore"))?, b"/custom\n");
        assert_eq!(
            read(&host, &work.join(".wefti.toml"))?,
            b"# Keep this file.\n"
        );
        let cmake = read(&host, &work.join("CMakeLists.txt"))?;
        assert!(String::from_utf8_lossy(&cmake).contains("project(work LANGUAGES CXX)"));
        assert!(String::from_utf8_lossy(&cmake).contains("cxx_std_23"));
        Ok(())
    }

    #[test]
    fn cleans_up_after_create_new_writes_part_of_a_listfile()
    -> Result<(), Box<dyn std::error::Error>> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        let anchor = ProjectDir::new(&host, &work)?;
        let listfile = work.join("CMakeLists.txt");
        let result = write_files(
            &anchor,
            vec![],
            vec![(listfile.clone(), b"full".to_vec())],
            |path, _| {
                host.write(path, b"part", WriteMode::CreateNew)?;
                Err(wefti_host::HostError::from_io(
                    std::io::Error::other("Write failed."),
                    Some(path.to_path_buf()),
                ))
            },
        );
        assert!(result.is_err());
        assert!(entry(&host, &listfile)?.is_none());
        assert_eq!(invoke(&host, &["--name", "Demo"], true), 0);
        Ok(())
    }

    #[test]
    fn rollback_preserves_a_file_from_a_concurrent_creator()
    -> Result<(), Box<dyn std::error::Error>> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        let anchor = ProjectDir::new(&host, &work)?;
        let listfile = work.join("CMakeLists.txt");
        let result = write_files(
            &anchor,
            vec![],
            vec![(listfile.clone(), b"scaffold".to_vec())],
            |path, bytes| {
                host.write(path, b"new user file", WriteMode::CreateNew)?;
                host.write(path, bytes, WriteMode::CreateNew)
            },
        );
        assert!(result.is_err());
        assert_eq!(read(&host, &listfile)?, b"new user file");
        Ok(())
    }

    #[test]
    fn rollback_does_not_follow_a_replaced_parent() -> Result<(), Box<dyn std::error::Error>> {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        let parent = work.join("src");
        let outside = work.join("outside");
        host.seed_file(&outside.join("main.cpp"), b"keep this file")?;
        host.create_dir_all(&parent)?;
        let anchor = ProjectDir::new(&host, &work)?;
        let result = write_files(
            &anchor,
            vec![],
            vec![
                (parent.join("main.cpp"), b"scaffold".to_vec()),
                (work.join("CMakeLists.txt"), b"listfile".to_vec()),
            ],
            |path, bytes| {
                if path.ends_with("CMakeLists.txt") {
                    host.rename(&parent, &work.join("saved-src"))?;
                    host.symlink(&outside, &parent)?;
                    return Err(wefti_host::HostError::unsupported("Write failed."));
                }
                host.write(path, bytes, WriteMode::CreateNew)
            },
        );
        assert!(result.is_err());
        assert_eq!(read(&host, &outside.join("main.cpp"))?, b"keep this file");
        Ok(())
    }

    #[test]
    fn rejects_invalid_names_and_options() {
        let work = work();
        let host = PureHost::new(work.clone(), work.join("wefti"));
        for name in [
            "", ".", "..", "a/b", "a\\b", "a\nb", "a;b", "x::y", "clean", "NUL",
        ] {
            assert_eq!(invoke(&host, &[name], false), 2, "{name:?}");
        }
        for args in [
            &["App", "--std", "99"][..],
            &["App", "--lang", "c", "--std", "14"],
            &["App", "--lang", "c++"],
            &["App", "--lib", "--exe"],
            &["App", "--preset", "--no-preset"],
            &["test", "--test"],
        ] {
            assert_eq!(invoke(&host, args, false), 2, "{args:?}");
        }
        assert_eq!(invoke(&host, &["--help"], false), 0);
        assert_eq!(invoke(&host, &["-h"], true), 0);
    }
}

//! Tiny dependency-free launcher shim for Windows release packaging.
//!
//! Copies of this executable are shipped as `cmake.exe`, `ctest.exe`, `cpack.exe`,
//! `ccmake.exe`, and `wefti-lsp.exe` alongside the single full `wefti.exe` engine
//! binary so release archives do not duplicate the main executable six times.

#![forbid(unsafe_code)]
#![allow(clippy::disallowed_methods, clippy::exit)]

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

const ALLOWED_TOOLS: [&str; 5] = ["cmake", "ctest", "cpack", "ccmake", "wefti-lsp"];
const SHIM_TOOL_FLAG_PREFIX: &str = "--wefti-internal-shim-tool=";
const SHIM_ARGV0_FLAG: &str = "--wefti-internal-shim-argv0";

fn allowed_tool(path: &Path) -> Option<&'static str> {
    if !path
        .extension()
        .is_none_or(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    ALLOWED_TOOLS
        .into_iter()
        .find(|allowed| stem.eq_ignore_ascii_case(allowed))
}

const ENGINE_NAME: &str = if cfg!(windows) { "wefti.exe" } else { "wefti" };

fn sibling_engine(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.join(ENGINE_NAME))
}

/// Name of the sidecar file that holds the absolute path of the engine.
const TARGET_FILE_NAME: &str = "wefti.target";

/// Largest sidecar file that the launcher reads, in bytes.
const TARGET_FILE_LIMIT: u64 = 32 * 1024;

/// Return the engine path that sidecar `content` names.
///
/// The content is one path. Leading and trailing white space does not count.
/// An empty path, a relative path, and a path with a NUL byte give `None`.
fn parse_target(content: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(content).ok()?.trim();
    if text.is_empty() || text.contains('\0') {
        return None;
    }
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}

/// Read the `wefti.target` sidecar file that is next to `exe`.
fn read_target_file(exe: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let sidecar = exe.parent()?.join(TARGET_FILE_NAME);
    let file = std::fs::File::open(sidecar).ok()?;
    let mut content = Vec::new();
    file.take(TARGET_FILE_LIMIT)
        .read_to_end(&mut content)
        .ok()?;
    Some(content)
}

/// Find the engine that the `wefti.target` sidecar file names.
///
/// `is_engine` rejects a path that is not a file or that is the launcher itself.
fn sidecar_engine(exe: &Path, is_engine: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let target = parse_target(&read_target_file(exe)?)?;
    is_engine(&target).then_some(target)
}

/// Find the engine for `exe`.
///
/// The search order is:
/// 1. the path in a `wefti.target` sidecar file next to `exe`,
/// 2. an engine next to `exe`,
/// 3. an engine in an absolute directory of `path`.
///
/// A copy of a launcher, for example in a test tree or in
/// `%LOCALAPPDATA%\wefti\shims`, has no sibling engine.
/// `is_engine` rejects a candidate that is not a file or that is the
/// launcher itself, for example through a symbolic link.
fn find_engine(
    exe: &Path,
    path: Option<&OsStr>,
    is_engine: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(engine) = sidecar_engine(exe, &is_engine) {
        return Some(engine);
    }
    let sibling = sibling_engine(exe)?;
    if is_engine(&sibling) {
        return Some(sibling);
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(ENGINE_NAME))
        .find(|candidate| is_engine(candidate))
}

/// Return whether `candidate` is a file other than the launcher `exe`.
fn is_other_file(candidate: &Path, exe: &Path) -> bool {
    std::fs::metadata(candidate).is_ok_and(|meta| meta.is_file()) && !same_file(candidate, exe)
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn write_stderr(message: &str) {
    let _ = std::io::stderr().write_all(message.as_bytes());
}

fn exit_code_from_status(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return 128_i32.saturating_add(signal);
        }
    }
    1
}

fn main() {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            write_stderr(&format!(
                "wefti-shim: failed to locate current executable: {err}\n"
            ));
            std::process::exit(1);
        }
    };

    let Some(tool) = allowed_tool(&exe) else {
        let name = exe
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_else(|| exe.to_string_lossy());
        write_stderr(&format!(
            "wefti-shim: unsupported launcher name '{name}'; expected cmake, ctest, cpack, ccmake, or wefti-lsp\n"
        ));
        std::process::exit(1);
    };

    let Some(sibling) = sibling_engine(&exe) else {
        write_stderr(&format!(
            "{tool}: failed to determine parent directory for '{}'\n",
            exe.display()
        ));
        std::process::exit(1);
    };

    let path = std::env::var_os("PATH");
    let Some(engine) = find_engine(&exe, path.as_deref(), |candidate| {
        is_other_file(candidate, &exe)
    }) else {
        write_stderr(&format!(
            "{tool}: sibling engine '{}' was not found next to '{}' or on PATH\n",
            sibling.display(),
            exe.display()
        ));
        std::process::exit(1);
    };

    let mut raw_args = std::env::args_os();
    let orig_argv0: OsString = raw_args
        .next()
        .unwrap_or_else(|| exe.as_os_str().to_os_string());

    let mut tool_arg = String::with_capacity(SHIM_TOOL_FLAG_PREFIX.len() + tool.len());
    tool_arg.push_str(SHIM_TOOL_FLAG_PREFIX);
    tool_arg.push_str(tool);

    let mut command = Command::new(&engine);
    command
        .arg(tool_arg)
        .arg(SHIM_ARGV0_FLAG)
        .arg(orig_argv0)
        .arg("--")
        .args(raw_args);

    match command.status() {
        Ok(status) => std::process::exit(exit_code_from_status(status)),
        Err(err) => {
            write_stderr(&format!(
                "{tool}: failed to execute '{}': {err}\n",
                engine.display()
            ));
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_accepts_expected_names_case_insensitively() {
        for (input, expected) in [
            ("cmake", Some("cmake")),
            ("cmake.exe", Some("cmake")),
            ("CMAKE.EXE", Some("cmake")),
            ("/opt/wefti/bin/CTest.exe", Some("ctest")),
            ("cpack", Some("cpack")),
            ("CPACK.exe", Some("cpack")),
            ("ccmake", Some("ccmake")),
            ("CCMake.EXE", Some("ccmake")),
            ("/opt/wefti/bin/ccmake.exe", Some("ccmake")),
            ("wefti-lsp", Some("wefti-lsp")),
            ("WEFTI-LSP.EXE", Some("wefti-lsp")),
        ] {
            assert_eq!(allowed_tool(Path::new(input)), expected, "{input}");
        }
    }

    #[test]
    fn allowlist_rejects_other_names_and_extensions() {
        for input in [
            "wefti",
            "wefti.exe",
            "wefti-shim",
            "wefti-shim.exe",
            "wefti-verify.exe",
            "ccmake.com",
            "ccmake-gui.exe",
            "cmake-gui.exe",
            "cmake.bak",
            "cmake.exe.old",
            "evil",
            "",
        ] {
            assert_eq!(allowed_tool(Path::new(input)), None, "{input}");
        }
    }

    #[test]
    fn copied_launcher_finds_the_engine_in_an_absolute_path_directory()
    -> Result<(), std::env::JoinPathsError> {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        let stage = Path::new(root).join("stage").join("bin");
        let copy = Path::new(root).join("project").join("nested").join("bin");
        let launcher = copy.join(if cfg!(windows) { "cmake.exe" } else { "cmake" });
        let installed = stage.join(ENGINE_NAME);
        let path = std::env::join_paths([PathBuf::from("relative"), stage.clone()])?;
        let exists = |candidate: &Path| {
            candidate == installed || candidate == Path::new("relative").join(ENGINE_NAME)
        };

        assert_eq!(
            find_engine(&launcher, Some(path.as_os_str()), exists),
            Some(installed.clone()),
            "a relative PATH entry is skipped"
        );
        let beside = stage.join(if cfg!(windows) { "cmake.exe" } else { "cmake" });
        assert_eq!(
            find_engine(&beside, None, exists),
            Some(installed.clone()),
            "the sibling engine needs no PATH"
        );
        assert_eq!(find_engine(&launcher, None, exists), None);
        assert_eq!(
            find_engine(&launcher, Some(path.as_os_str()), |_| false),
            None
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn engine_link_back_to_the_launcher_is_skipped() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("wefti-shim-loop-{}", std::process::id()));
        let launcher_dir = root.join("launcher");
        let loop_dir = root.join("loop");
        let engine_dir = root.join("engine");
        for dir in [&launcher_dir, &loop_dir, &engine_dir] {
            std::fs::create_dir_all(dir)?;
        }
        let launcher = launcher_dir.join("cmake");
        std::fs::write(&launcher, b"launcher")?;
        std::os::unix::fs::symlink(&launcher, loop_dir.join(ENGINE_NAME))?;
        let engine = engine_dir.join(ENGINE_NAME);
        std::fs::write(&engine, b"engine")?;
        let is_engine = |candidate: &Path| is_other_file(candidate, &launcher);

        let only_loop = std::env::join_paths([&loop_dir]).map_err(std::io::Error::other)?;
        let found_loop = find_engine(&launcher, Some(only_loop.as_os_str()), is_engine);
        let both = std::env::join_paths([&loop_dir, &engine_dir]).map_err(std::io::Error::other)?;
        let found_engine = find_engine(&launcher, Some(both.as_os_str()), is_engine);
        std::os::unix::fs::symlink(&launcher, launcher_dir.join(ENGINE_NAME))?;
        let found_sibling = find_engine(&launcher, Some(both.as_os_str()), is_engine);
        std::fs::remove_dir_all(&root)?;

        assert_eq!(found_loop, None, "a link to the launcher is not an engine");
        assert_eq!(found_engine, Some(engine.clone()));
        assert_eq!(found_sibling, Some(engine), "a sibling link is skipped too");
        Ok(())
    }

    #[test]
    fn sibling_engine_uses_parent_directory() {
        let exe = Path::new("/install/bin/cmake.exe");
        let expected = if cfg!(windows) {
            PathBuf::from("/install/bin/wefti.exe")
        } else {
            PathBuf::from("/install/bin/wefti")
        };
        assert_eq!(sibling_engine(exe), Some(expected));
    }

    #[cfg(unix)]
    struct Sandbox(PathBuf);

    #[cfg(unix)]
    impl Sandbox {
        fn new(name: &str) -> std::io::Result<Self> {
            let root =
                std::env::temp_dir().join(format!("wefti-shim-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root)?;
            Ok(Self(root))
        }
    }

    #[cfg(unix)]
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn target_file_content_must_be_one_absolute_path() {
        let absolute = if cfg!(windows) {
            "C:\\tools\\wefti.exe"
        } else {
            "/opt/wefti/bin/wefti"
        };
        assert_eq!(
            parse_target(format!("  {absolute}\r\n").as_bytes()),
            Some(PathBuf::from(absolute))
        );
        for rejected in [
            b"".as_slice(),
            b" \r\n\t",
            b"relative/wefti",
            b"wefti",
            b"/opt/wefti\0/bin/wefti",
            b"/opt/\xff/wefti",
        ] {
            assert_eq!(parse_target(rejected), None, "{rejected:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn target_file_beats_the_sibling_engine_and_path() -> std::io::Result<()> {
        let sandbox = Sandbox::new("sidecar-order")?;
        let shims = sandbox.0.join("shims");
        let installed = sandbox.0.join("installed");
        let on_path = sandbox.0.join("on-path");
        for dir in [&shims, &installed, &on_path] {
            std::fs::create_dir_all(dir)?;
        }
        let launcher = shims.join("cmake");
        std::fs::write(&launcher, b"launcher")?;
        let engine = installed.join(ENGINE_NAME);
        std::fs::write(&engine, b"engine")?;
        std::fs::write(on_path.join(ENGINE_NAME), b"path engine")?;
        std::fs::write(shims.join(ENGINE_NAME), b"sibling engine")?;
        std::fs::write(
            shims.join(TARGET_FILE_NAME),
            format!("{}\n", engine.display()),
        )?;
        let path = std::env::join_paths([&on_path]).map_err(std::io::Error::other)?;
        let is_engine = |candidate: &Path| is_other_file(candidate, &launcher);

        let found = find_engine(&launcher, Some(path.as_os_str()), is_engine);
        assert_eq!(found, Some(engine.clone()), "the sidecar comes first");

        std::fs::remove_file(&engine)?;
        let fallback = find_engine(&launcher, Some(path.as_os_str()), is_engine);
        assert_eq!(
            fallback,
            Some(shims.join(ENGINE_NAME)),
            "a missing target falls back to the sibling"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_target_files_fall_back_to_path() -> std::io::Result<()> {
        let sandbox = Sandbox::new("sidecar-invalid")?;
        let shims = sandbox.0.join("shims");
        let on_path = sandbox.0.join("on-path");
        for dir in [&shims, &on_path] {
            std::fs::create_dir_all(dir)?;
        }
        let launcher = shims.join("cmake");
        std::fs::write(&launcher, b"launcher")?;
        let engine = on_path.join(ENGINE_NAME);
        std::fs::write(&engine, b"engine")?;
        let path = std::env::join_paths([&on_path]).map_err(std::io::Error::other)?;
        let is_engine = |candidate: &Path| is_other_file(candidate, &launcher);

        let directory = sandbox.0.join("a-directory");
        std::fs::create_dir_all(&directory)?;
        let directory_line = directory.display().to_string();
        for content in [
            "".to_owned(),
            "   \n".to_owned(),
            format!("relative/{ENGINE_NAME}"),
            "/missing/wefti".to_owned(),
            "/opt/wefti\0/wefti".to_owned(),
            directory_line,
            launcher.display().to_string(),
        ] {
            std::fs::write(shims.join(TARGET_FILE_NAME), content.as_bytes())?;
            assert_eq!(
                find_engine(&launcher, Some(path.as_os_str()), is_engine),
                Some(engine.clone()),
                "{content:?}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_or_unreadable_target_file_gives_no_sidecar_engine() -> std::io::Result<()> {
        let sandbox = Sandbox::new("sidecar-missing")?;
        let launcher = sandbox.0.join("cmake");
        std::fs::write(&launcher, b"launcher")?;
        assert_eq!(sidecar_engine(&launcher, |_| true), None);
        std::fs::create_dir_all(sandbox.0.join(TARGET_FILE_NAME))?;
        assert_eq!(sidecar_engine(&launcher, |_| true), None);
        Ok(())
    }
}

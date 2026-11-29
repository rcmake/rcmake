#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(super) use unix::run_pipeline;
#[cfg(windows)]
pub(super) use windows::run_pipeline;

/// Spell a Windows program path so that the spawner runs that exact file.
///
/// CMake spawns through libuv, which tries the literal file name before it
/// appends `.com` or `.exe`. Rust's `Command` can try adding `.exe` before it
/// passes the resolved path as the application name to `CreateProcessW`.
/// A trailing `.` keeps that lookup from selecting the usual `.exe` sibling.
/// Windows removes the trailing dot when it opens the file. Resolve paths
/// with a directory against the child working directory before spawning.
#[cfg(any(windows, test))]
fn exact_program_for(cwd: &Path, program: &[u8], is_file: impl FnOnce(&Path) -> bool) -> PathBuf {
    let native = crate::path::to_native(program);
    let Some(name) = program
        .iter()
        .rposition(|&byte| matches!(byte, b'/' | b'\\'))
        .and_then(|separator| program.get(separator + 1..))
    else {
        return native;
    };
    let path = cwd.join(native);
    if !name.is_empty() && !name.contains(&b'.') && is_file(&path) {
        let mut marked = path.into_os_string();
        marked.push(".");
        return marked.into();
    }
    path
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::exact_program_for;

    #[test]
    fn exact_program_marks_only_extensionless_files_with_a_directory() {
        let cwd = Path::new(if cfg!(windows) { "C:/child" } else { "/child" });
        let work = cwd.join("exe");
        let sub = cwd.join("sub/tool");
        let is_file = |path: &Path| path == work || path == sub;
        let spell = |program: &[u8]| exact_program_for(cwd, program, is_file);
        assert_eq!(spell(&crate::path::from_native(&work)), cwd.join("exe."));
        assert_eq!(spell(b"./exe"), cwd.join("exe."));
        assert_eq!(spell(b"sub/tool"), cwd.join("sub/tool."));
        #[cfg(windows)]
        assert_eq!(spell(br"sub\tool"), cwd.join("sub/tool."));
        assert_eq!(spell(b"./exe.exe"), cwd.join("exe.exe"));
        assert_eq!(spell(b"./missing"), cwd.join("missing"));
        assert_eq!(spell(b"exe"), Path::new("exe"));
    }
}

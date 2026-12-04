#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::run_pipeline;
#[cfg(windows)]
pub(super) use windows::{run_pipeline, run_pipeline_raw};

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::path::windows_exact_program;

    #[test]
    fn exact_program_marks_only_extensionless_files_with_a_directory() {
        let cwd = Path::new(if cfg!(windows) { "C:/child" } else { "/child" });
        let work = cwd.join("exe");
        let sub = cwd.join("sub/tool");
        let is_file = |path: &Path| path == work || path == sub;
        let spell = |program: &[u8]| windows_exact_program(cwd, program, is_file);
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

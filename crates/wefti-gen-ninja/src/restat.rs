//! Record new manifest times in the Ninja log after a regeneration.
//!
//! Ninja keeps the modification time of each output in `.ninja_log`. When a person
//! runs CMake again by hand, the manifests get new times, but the log keeps the old
//! times. Ninja then thinks that the rerun edge is dirty and runs CMake again. CMake
//! runs `ninja -t restat <outputs>` after it writes the manifests, so that the log
//! gets the new times. This module does the same.

use std::path::Path;
use std::time::Duration;

use wefti_base::BString;
use wefti_host::{CommandSpec, Follow, Host, Input, Output, RunRequest, path};

/// The longest command line for one `restat` run. CMake uses the same limit, because
/// a `.bat` wrapper of `ninja` on Windows accepts at most 8192 characters.
const MAX_COMMAND_BYTES: usize = 8000;

/// The fixed command bytes: the `-C` and `-t` flags and four separators.
const FIXED_ARG_BYTES: usize = 8;

/// The quote bytes that Windows can add around a path with a space: two quotes.
const QUOTE_BYTES: usize = 2;

/// The time limit for one `restat` run.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Run `<make program> -C <build dir> -t restat <outputs>` for the rerun edge outputs.
///
/// The run occurs only when `.ninja_log` exists, because Ninja has nothing to update
/// without the log. An output path prefix disables this operation. Wefti uses a
/// direct call for its build-tree shim. A failed restat does not stop generation.
pub(crate) fn restat_manifests(
    host: &dyn Host,
    build_dir: &Path,
    prefix: &[u8],
    programs: &[BString],
    outputs: &[BString],
) {
    let Some(program) = programs.first() else {
        return;
    };
    if !prefix.is_empty()
        || outputs.is_empty()
        || host
            .metadata(&build_dir.join(".ninja_log"), Follow::Yes)
            .is_err()
    {
        return;
    }
    if is_build_shim(host, build_dir, program) {
        let paths = outputs
            .iter()
            .map(|output| path::to_native(output))
            .collect::<Vec<_>>();
        let _ = wefti_ninja::tools::restat_paths(host, build_dir, &paths);
        return;
    }
    if !host.supports_process_execution() {
        return;
    }
    let directory = path::from_native_cmake(build_dir);
    for batch in batches(program.len() + directory.len(), outputs) {
        let mut args: Vec<BString> =
            vec!["-C".into(), directory.clone(), "-t".into(), "restat".into()];
        args.extend(batch.iter().cloned());
        let request = RunRequest {
            pipeline: vec![CommandSpec {
                program: program.clone(),
                args,
            }],
            cwd: build_dir.to_path_buf(),
            env: host.env_all(),
            stdin: Input::Null,
            stdout: Output::Capture,
            stderr: Output::Capture,
            timeout: Some(TIMEOUT),
            tee: false,
            default_error_mode: false,
        };
        let _ = host.run_bounded(&request, 64 * 1024);
    }
}

fn is_build_shim(host: &dyn Host, build_dir: &Path, program: &BString) -> bool {
    let windows = host.system().sysname.eq_ignore_ascii_case(b"Windows");
    let shim = build_dir.join(if windows {
        "CMakeFiles/wefti/bin/ninja.exe"
    } else {
        "CMakeFiles/wefti/bin/ninja"
    });
    if path::to_native(program) != shim {
        return false;
    }
    let Ok(engine) = host.current_exe() else {
        return false;
    };
    if let Ok(canonical) = host.canonicalize_fresh(&engine)
        && host
            .canonicalize_fresh(&shim)
            .is_ok_and(|path| path == canonical)
    {
        return true;
    }
    if windows
        && let (Ok(source), Ok(copy)) = (
            host.metadata_fresh(&engine, Follow::Yes),
            host.metadata_fresh(&shim, Follow::No),
        )
        && copy.kind == wefti_host::FileKind::File
        && (copy.len, copy.mtime) == (source.len, source.mtime)
    {
        let algorithm = wefti_base::hash::HashAlgo::Sha256;
        return path::hash_file(host, &engine, algorithm)
            .ok()
            .is_some_and(|digest| {
                path::hash_file(host, &shim, algorithm)
                    .is_ok_and(|shim_digest| shim_digest == digest)
            });
    }
    false
}

/// Split `outputs` into runs whose command lines stay below [`MAX_COMMAND_BYTES`].
/// Each run has at least one output.
///
/// The count is conservative: it adds quotes around each path (the program, the
/// build directory, and each output), because Windows quotes a path with a space.
fn batches(static_bytes: usize, outputs: &[BString]) -> Vec<&[BString]> {
    let start = static_bytes + 2 * QUOTE_BYTES + FIXED_ARG_BYTES + "restat ".len();
    let mut runs = Vec::new();
    let mut first = 0;
    let mut size = start;
    for (index, output) in outputs.iter().enumerate() {
        let next = size + output_bytes(output);
        if index > first && next >= MAX_COMMAND_BYTES {
            runs.extend(outputs.get(first..index));
            first = index;
            size = start + output_bytes(output);
        } else {
            size = next;
        }
    }
    runs.extend(outputs.get(first..));
    runs.retain(|run| !run.is_empty());
    runs
}

/// Return the command bytes of one output: a separator, the path, and two quotes.
fn output_bytes(output: &[u8]) -> usize {
    output.len() + 1 + QUOTE_BYTES
}

#[cfg(test)]
mod tests {
    use wefti_base::BString;

    use super::{MAX_COMMAND_BYTES, batches};

    #[cfg(unix)]
    #[test]
    fn restats_the_build_shim_in_process_and_runs_an_external_ninja()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::path::Path;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wefti_host::{Host, PureHost, ReadRange, RunOutput};

        let dir = Path::new("/b");
        let host = PureHost::new(dir.into(), "/wefti".into());
        host.seed_file(Path::new("/wefti"), b"wefti")?;
        let shim = dir.join("CMakeFiles/wefti/bin/ninja");
        host.create_dir_all(&dir.join("CMakeFiles/wefti/bin"))?;
        host.symlink(Path::new("/wefti"), &shim)?;
        host.seed_file(&dir.join("build.ninja"), b"build all: phony\n")?;
        let log = dir.join(".ninja_log");
        let starting = b"# ninja log v7\n0\t1\t-1\tbuild.ninja\t42\n";
        host.seed_file(&log, starting)?;
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::clone(&calls);
        host.set_command_handler(move |_, request, _| {
            recorded.fetch_add(1, Ordering::Relaxed);
            assert!(
                request
                    .pipeline
                    .first()
                    .is_some_and(|command| command.program == "/tools/ninja")
            );
            Ok(RunOutput::default())
        })?;
        let outputs = ["build.ninja".into()];
        super::restat_manifests(&host, dir, b"", &["/tools/ninja".into()], &outputs);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(host.read(&log, ReadRange::All { limit: 4096 })?, starting);
        super::restat_manifests(
            &host,
            dir,
            b"",
            &[wefti_host::path::from_native(&shim)],
            &outputs,
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let result = host.read(&log, ReadRange::All { limit: 4096 })?;
        assert_ne!(result, starting);
        assert!(result.ends_with(b"\tbuild.ninja\t42\n"));
        Ok(())
    }

    #[test]
    fn batches_keep_each_command_below_the_limit() {
        let outputs: Vec<BString> = (0..400)
            .map(|index| BString::from(format!("dir_{index:03}/cmake_install.cmake")))
            .collect();
        let runs = batches(40, &outputs);
        assert!(runs.len() > 1);
        assert_eq!(
            runs.iter().map(|run| run.len()).sum::<usize>(),
            outputs.len()
        );
        for run in &runs {
            // Count the quotes that Windows adds around each path with a space.
            let bytes: usize = run.iter().map(|output| output.len() + 3).sum();
            assert!(40 + 4 + 15 + bytes < MAX_COMMAND_BYTES);
        }
        assert_eq!(batches(40, &[]).len(), 0);
    }
}

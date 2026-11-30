//! Record new manifest times in the Ninja log after a regeneration.
//!
//! Ninja keeps the modification time of each output in `.ninja_log`. When a person
//! runs CMake again by hand, the manifests get new times, but the log keeps the old
//! times. Ninja then thinks that the rerun edge is dirty and runs CMake again. CMake
//! runs `ninja -t restat <outputs>` after it writes the manifests, so that the log
//! gets the new times. This module does the same.

use std::path::Path;
use std::time::Duration;

use rcmake_base::BString;
use rcmake_host::{CommandSpec, Follow, Host, Input, Output, RunRequest, path};

use crate::Programs;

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
/// without the log. It does not occur with an output path prefix (as in CMake), or
/// when the host cannot run processes. A failed run does not stop generation: an old
/// Ninja without the `restat` tool only causes one more regeneration.
pub(crate) fn restat_manifests(
    host: &dyn Host,
    build_dir: &Path,
    prefix: &[u8],
    programs: &Programs,
    outputs: &[BString],
) {
    let Some(program) = programs.make_program.as_ref() else {
        return;
    };
    if !prefix.is_empty()
        || outputs.is_empty()
        || !host.supports_process_execution()
        || host
            .metadata(&build_dir.join(".ninja_log"), Follow::Yes)
            .is_err()
    {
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
    use rcmake_base::BString;

    use super::{MAX_COMMAND_BYTES, batches};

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

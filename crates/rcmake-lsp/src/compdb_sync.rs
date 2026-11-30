//! Write `compile_commands.json` after the user saves a listfile.
//!
//! C and C++ language servers such as `clangd` read
//! `<build_dir>/compile_commands.json`. After a save, the language server
//! renders the compile database from the configure result that the evaluator
//! already produced and writes it only when the evaluation is valid and the
//! content changed.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rcmake_api::{ConfigureResult, WorkspaceIndex};
use rcmake_diag::{Effect, MessageKind};
use rcmake_host::{FileKind, Follow, Host, ReadRange, WriteMode};

use crate::build_context::BuildContext;

/// Time between the last save and the write.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Largest compile database that the sync compares or writes.
const MAX_DATABASE_BYTES: u64 = 256 * 1024 * 1024;

/// Number of temporary file names that one sync tries.
const MAX_TEMPORARY_ATTEMPTS: u32 = 16;

/// Counter that makes each temporary file name of this process unique.
static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Return whether a URI names `CMakeLists.txt` or a `*.cmake` file.
///
/// The check reads only the last URI path segment, so it gives the same result
/// on every host. For example, `file:///w/CMakeLists.txt` is a listfile URI
/// also on Windows.
#[must_use]
pub fn is_listfile_uri(uri: &str) -> bool {
    let Some(name) = crate::uri::file_name(uri) else {
        return false;
    };
    name == b"CMakeLists.txt"
        || name
            .len()
            .checked_sub(b".cmake".len())
            .filter(|&start| start > 0)
            .and_then(|start| name.get(start..))
            .is_some_and(|tail| tail.eq_ignore_ascii_case(b".cmake"))
}

/// Debounce state for save-triggered synchronization.
///
/// Times are monotonic durations, for example from `Host::monotonic`.
/// Only [Self::note_save] starts a sync. Edits that are not saved never start one.
#[derive(Clone, Copy, Debug, Default)]
pub struct SaveTrigger {
    due: Option<Duration>,
}

impl SaveTrigger {
    /// Record a save at `now`. A later save moves the due time.
    pub fn note_save(&mut self, now: Duration) {
        self.due = Some(now + SAVE_DEBOUNCE);
    }

    /// Return whether a save waits for synchronization.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.due.is_some()
    }

    /// Get the time until the pending sync is due, if a save is pending.
    #[must_use]
    pub fn wait(&self, now: Duration) -> Option<Duration> {
        self.due.map(|due| due.saturating_sub(now))
    }

    /// Cancel the pending save.
    ///
    /// Call this method when a buffer changes after the save. The next
    /// evaluation then includes text that is not saved, so it must not write
    /// the compile database.
    pub fn cancel(&mut self) {
        self.due = None;
    }

    /// Clear and return the pending save if its debounce time has passed.
    pub fn take_due(&mut self, now: Duration) -> bool {
        if self.due.is_some_and(|due| due <= now) {
            self.due = None;
            return true;
        }
        false
    }
}

/// Result of one synchronization attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The sync wrote a new compile database.
    Written {
        /// Number of bytes written.
        bytes: usize,
    },
    /// The compile database already had the same bytes.
    Unchanged,
    /// The sync is off for this build directory, or the workspace is not configured.
    Disabled,
    /// The sync did not write the file.
    Skipped(&'static str),
}

impl SyncOutcome {
    /// Get a log line for `window/logMessage`, if the outcome is of interest to the user.
    #[must_use]
    pub fn message(&self, path: &Path) -> Option<String> {
        match self {
            Self::Written { bytes } => Some(format!(
                "rcmake: updated {} ({bytes} bytes).",
                path.display()
            )),
            Self::Unchanged | Self::Disabled => None,
            Self::Skipped(reason) => Some(format!(
                "rcmake: did not update {}. {reason}",
                path.display()
            )),
        }
    }
}

/// Render the compile database from `result` and write it to the build directory.
///
/// `fresh` must be `true` only when `result` describes the saved buffers.
/// The sync writes nothing when the build directory is not eligible, the
/// result is partial or provisional, the result has no generation, or the
/// evaluation reported an error. It writes nothing when the file already has
/// the same bytes. Before the write, it checks again that the build directory
/// is a directory and not a symbolic link, and that its current cache names the
/// workspace root. It refuses a `compile_commands.json` that is a symbolic
/// link. It writes a new temporary file with a unique name and then renames
/// it, so that a reader never sees a partial file.
pub fn sync(
    host: &dyn Host,
    context: &BuildContext,
    result: &ConfigureResult,
    fresh: bool,
) -> SyncOutcome {
    if !context.compile_commands_eligible(host) {
        return SyncOutcome::Disabled;
    }
    if !fresh {
        return SyncOutcome::Skipped("The configure result is out of date.");
    }
    if result.completion.is_partial()
        || result
            .index
            .as_ref()
            .is_some_and(WorkspaceIndex::is_provisional)
    {
        return SyncOutcome::Skipped("The configure result is not complete.");
    }
    if result.diagnostics.iter().any(|diagnostic| {
        diagnostic.effect != Effect::None
            || matches!(
                diagnostic.kind,
                MessageKind::Error
                    | MessageKind::InternalError
                    | MessageKind::AuthorError
                    | MessageKind::DeprecationError
            )
    }) {
        return SyncOutcome::Skipped("Fix the configure errors first.");
    }
    let Some(generation) = result.generation.as_ref() else {
        return SyncOutcome::Skipped("The configure result has no build graph.");
    };
    let Some(graph) = generation.graphs.first() else {
        return SyncOutcome::Skipped("The configure result has no build graph.");
    };
    let Some(generator) = result.model.generator else {
        return SyncOutcome::Skipped("The configure result has no generator.");
    };
    let build_dir = rcmake_host::path::from_native_cmake(&context.build_dir);
    let Ok(rendered) = rcmake_gen_common::compile_commands::render_for_generator(
        generation, graph, &build_dir, generator,
    ) else {
        return SyncOutcome::Skipped("The generator does not support compile commands.");
    };
    if u64::try_from(rendered.len()).unwrap_or(u64::MAX) > MAX_DATABASE_BYTES {
        return SyncOutcome::Skipped("The compile database is too large.");
    }
    if !context.still_configured(host) {
        return SyncOutcome::Skipped(
            "The build directory is a symbolic link or is not configured for this workspace.",
        );
    }
    let path = context.build_dir.join("compile_commands.json");
    let existing = match host.metadata(&path, Follow::No) {
        Ok(meta) if meta.kind == FileKind::Symlink => {
            return SyncOutcome::Skipped("The compile database is a symbolic link.");
        }
        Ok(meta) => Some(meta),
        Err(error) if error.kind == ErrorKind::NotFound => None,
        Err(_) => return SyncOutcome::Skipped("Cannot read the compile database."),
    };
    let current = existing
        .filter(|meta| meta.kind == FileKind::File && meta.len == rendered.len() as u64)
        .and_then(|_| {
            host.read(
                &path,
                ReadRange::All {
                    limit: MAX_DATABASE_BYTES,
                },
            )
            .ok()
        });
    if current.as_deref() == Some(rendered.as_slice()) {
        return SyncOutcome::Unchanged;
    }
    let Some(temporary) = Temporary::create(host, &context.build_dir, &rendered) else {
        return SyncOutcome::Skipped("Cannot write the temporary file.");
    };
    if host.rename(temporary.path(), &path).is_err() {
        return SyncOutcome::Skipped("Cannot replace the compile database.");
    }
    temporary.disarm();
    SyncOutcome::Written {
        bytes: rendered.len(),
    }
}

/// A temporary file that this sync created. Drop removes the file.
struct Temporary<'a> {
    host: &'a dyn Host,
    path: Option<PathBuf>,
}

impl<'a> Temporary<'a> {
    /// Create a new hidden file with a unique name in `dir` and write `data` to it.
    ///
    /// The name has the process ID, the time, and a counter. The write never
    /// replaces a file that already exists.
    fn create(host: &'a dyn Host, dir: &Path, data: &[u8]) -> Option<Self> {
        let pid = host.system().pid;
        let now = host.now();
        for _ in 0..MAX_TEMPORARY_ATTEMPTS {
            let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                ".compile_commands.json.{pid}-{}-{}-{sequence}",
                now.secs, now.nanos
            ));
            // The guard owns the name from here, so that a failed write
            // removes a file that the write created.
            let file = Self {
                host,
                path: Some(path),
            };
            match host.write(file.path(), data, WriteMode::CreateNew) {
                Ok(()) => return Some(file),
                Err(error) if error.kind == ErrorKind::AlreadyExists => file.disarm(),
                Err(_) => return None,
            }
        }
        None
    }

    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or(Path::new(""))
    }

    /// Keep the file. Call this method after the rename moved the file.
    fn disarm(mut self) {
        self.path = None;
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = self.host.remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_listfile_uris() {
        assert!(is_listfile_uri("file:///w/CMakeLists.txt"));
        assert!(is_listfile_uri("file:///w/cmake/Deps.cmake"));
        assert!(!is_listfile_uri("file:///w/FooConfig.cmake.in"));
        assert!(!is_listfile_uri("file:///w/main.cpp"));
        assert!(!is_listfile_uri("file:///w/.cmake"));
        assert!(is_listfile_uri("file:///w/My%20Deps.cmake"));
        assert!(!is_listfile_uri("untitled:CMakeLists.txt"));
        assert!(is_listfile_uri("file:///C:/w/CMakeLists.txt"));
        assert!(is_listfile_uri("file:///c%3A/w/cmake/Deps.cmake"));
        assert!(!is_listfile_uri("file:///w/CMakeLists.txt?x"));
        assert!(!is_listfile_uri("file:///w/sub%2FCMakeLists.txt"));
    }

    #[test]
    fn a_save_is_due_after_the_debounce_time() {
        let start = Duration::from_secs(10);
        let mut trigger = SaveTrigger::default();
        assert!(!trigger.pending());
        assert!(!trigger.take_due(start + SAVE_DEBOUNCE));
        trigger.note_save(start);
        assert!(trigger.pending());
        assert!(!trigger.take_due(start + Duration::from_millis(100)));
        trigger.note_save(start + Duration::from_millis(400));
        assert!(!trigger.take_due(start + SAVE_DEBOUNCE));
        assert_eq!(
            trigger.wait(start + SAVE_DEBOUNCE),
            Some(Duration::from_millis(400))
        );
        assert!(trigger.take_due(start + Duration::from_millis(900)));
        assert!(!trigger.pending());
    }

    #[test]
    fn an_edit_after_a_save_cancels_the_sync() {
        let start = Duration::from_secs(10);
        let mut trigger = SaveTrigger::default();
        trigger.note_save(start);
        trigger.cancel();
        assert!(!trigger.pending());
        assert!(!trigger.take_due(start + SAVE_DEBOUNCE * 4));
        trigger.note_save(start + SAVE_DEBOUNCE);
        assert!(trigger.take_due(start + SAVE_DEBOUNCE * 2));
    }

    #[test]
    fn only_disabled_syncs_are_silent() {
        let path = Path::new("/w/build/compile_commands.json");
        assert_eq!(SyncOutcome::Disabled.message(path), None);
        assert!(SyncOutcome::Skipped("x").message(path).is_some());
    }
}

//! Record which `if()` branch bodies ran, so that an editor can dim the
//! branches that did not run under the current configuration.
//!
//! The evaluator records data only when `Services::track_branches` is set.
//! When the flag is not set, the interpreter holds no tracker and each `if()`
//! does one `Option` check.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use rcmake_base::BString;

use crate::{Interp, code::Code};

/// Maximum number of distinct branch bodies that one session records.
///
/// When the evaluator reaches this limit, it records no new branch bodies.
/// It continues to update the bodies that it already recorded. A body without
/// a record is never reported as inactive.
pub const MAX_BRANCH_RECORDS: usize = 32_768;

/// State of one branch body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BranchState {
    /// The evaluator reached the `if()` chain that contains this body.
    pub observed: bool,
    /// The body ran at least one time.
    pub taken: bool,
}

/// Branch bodies of `if()`, `elseif()`, and `else()` commands that the evaluator reached.
///
/// Each key is a listfile path and the byte span of one branch body in that
/// file. The span starts at the end of the branch command and stops at the
/// start of the next branch command of the same chain. A body that ran in any
/// call (for example in one of several calls of a function) stays taken.
#[derive(Clone, Debug, Default)]
pub struct BranchCoverage {
    records: BTreeMap<(Arc<[u8]>, u32, u32), BranchState>,
    truncated: bool,
}

impl BranchCoverage {
    /// Record one branch body. Merge the result with earlier records of the same body.
    pub fn observe(&mut self, file: &Arc<[u8]>, span: Range<u32>, taken: bool) {
        let key = (Arc::clone(file), span.start, span.end);
        if let Some(state) = self.records.get_mut(&key) {
            state.observed = true;
            state.taken |= taken;
            return;
        }
        if self.records.len() >= MAX_BRANCH_RECORDS {
            self.truncated = true;
            return;
        }
        self.records.insert(
            key,
            BranchState {
                observed: true,
                taken,
            },
        );
    }

    /// Return the number of recorded branch bodies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Return whether no branch body was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Return whether the record limit caused the evaluator to skip new bodies.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Get the state of one branch body, if the evaluator recorded it.
    #[must_use]
    pub fn state(&self, file: &[u8], span: Range<u32>) -> Option<BranchState> {
        self.records
            .get(&(Arc::from(file), span.start, span.end))
            .copied()
    }

    /// Get each body that the evaluator reached but never ran, in file and offset order.
    pub fn inactive(&self) -> impl Iterator<Item = (&[u8], Range<u32>)> {
        self.records
            .iter()
            .filter(|(_, state)| state.observed && !state.taken)
            .map(|((path, start, end), _)| (path.as_ref(), *start..*end))
    }

    /// Group the inactive bodies by file path.
    #[must_use]
    pub fn inactive_by_file(&self) -> BTreeMap<BString, Vec<Range<u32>>> {
        let mut grouped = BTreeMap::<BString, Vec<Range<u32>>>::new();
        for (path, span) in self.inactive() {
            grouped.entry(BString::from(path)).or_default().push(span);
        }
        grouped
    }
}

pub(crate) type BranchSlot = Option<Box<BranchCoverage>>;

pub(crate) fn new_slot(track_branches: bool) -> BranchSlot {
    track_branches.then(Box::default)
}

impl Interp {
    /// Record the bodies of the `if()` chain that starts at `opener`.
    ///
    /// `taken` is the index of the branch command whose body runs, or `None`
    /// when no body runs.
    pub(crate) fn note_branches(
        &mut self,
        code: &Code,
        opener: usize,
        end: usize,
        taken: Option<usize>,
    ) {
        let Some(coverage) = self.branches.as_deref_mut() else {
            return;
        };
        if code.file.is_empty() {
            return;
        }
        let mut branch = opener;
        // Each step moves forward, so the chain has at most `end - opener` branches.
        while branch < end {
            let stop = code.next_branch(branch);
            if stop <= branch {
                break;
            }
            let (Some(head), Some(next)) = (code.cmds.get(branch), code.cmds.get(stop)) else {
                break;
            };
            if let (Ok(start), Ok(finish)) =
                (u32::try_from(head.span.end), u32::try_from(next.span.start))
                && start <= finish
            {
                coverage.observe(&code.file, start..finish, taken == Some(branch));
            }
            branch = stop;
        }
    }

    /// Return the recorded branch coverage and stop recording.
    pub fn take_branch_coverage(&mut self) -> Option<BranchCoverage> {
        self.branches.take().map(|coverage| *coverage)
    }

    /// Return whether the session records branch coverage.
    #[must_use]
    pub fn tracks_branches(&self) -> bool {
        self.branches.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coverage_for(script: &str, track: bool) -> Option<BranchCoverage> {
        use std::path::{Path, PathBuf};

        use rcmake_host::PureHost;

        use crate::{InterpConfig, RunMode, Services};

        let host = Arc::new(PureHost::default());
        let path = Path::new("/work/script.cmake");
        host.seed_file(path, script.as_bytes()).ok()?;
        let mut config = InterpConfig::new(
            host,
            RunMode::Script,
            PathBuf::new(),
            "/usr/local/bin/cmake",
            "/work",
        );
        config.services = Arc::new(Services {
            track_branches: track,
            ..Services::default()
        });
        let mut interp = Interp::new(config, |_| {});
        let _ = interp.run_script(path);
        interp.take_branch_coverage()
    }

    fn inactive_text(script: &str) -> Vec<String> {
        let coverage = coverage_for(script, true).unwrap_or_default();
        coverage
            .inactive()
            .filter_map(|(_, span)| {
                script
                    .get(span.start as usize..span.end as usize)
                    .map(|text| text.trim().to_owned())
            })
            .collect()
    }

    #[test]
    fn the_flag_off_keeps_no_tracker() {
        assert!(coverage_for("if(ON)\nendif()\n", false).is_none());
    }

    #[test]
    fn a_true_condition_dims_the_else_body() {
        let script =
            "if(ON)\n  message(A)\nelseif(ON)\n  message(B)\nelse()\n  message(C)\nendif()\n";
        assert_eq!(inactive_text(script), ["message(B)", "message(C)"]);
    }

    #[test]
    fn a_false_chain_dims_every_body() {
        let script = "if(OFF)\n  message(A)\nelseif(OFF)\n  message(B)\nendif()\n";
        assert_eq!(inactive_text(script), ["message(A)", "message(B)"]);
    }

    #[test]
    fn a_function_that_takes_both_branches_dims_neither() {
        let script = "function(f x)\n  if(x)\n    message(A)\n  else()\n    message(B)\n  endif()\nendfunction()\nf(ON)\nf(OFF)\n";
        assert!(inactive_text(script).is_empty());
    }

    #[test]
    fn an_uncalled_function_dims_nothing() {
        let script = "function(f)\n  if(OFF)\n    message(A)\n  endif()\nendfunction()\n";
        assert!(inactive_text(script).is_empty());
    }

    #[test]
    fn a_nested_if_in_a_skipped_body_has_no_record() {
        let script = "if(OFF)\n  if(ON)\n    message(A)\n  endif()\nendif()\n";
        let coverage = coverage_for(script, true).unwrap_or_default();
        assert_eq!(coverage.len(), 1);
        assert_eq!(coverage.inactive().count(), 1);
    }

    #[test]
    fn taken_bits_merge_with_logical_or() {
        let file: Arc<[u8]> = Arc::from(b"/src/CMakeLists.txt".as_slice());
        let mut coverage = BranchCoverage::default();
        coverage.observe(&file, 10..20, false);
        coverage.observe(&file, 30..40, true);
        coverage.observe(&file, 10..20, true);
        coverage.observe(&file, 30..40, false);
        assert_eq!(coverage.inactive().count(), 0);
        assert_eq!(
            coverage.state(b"/src/CMakeLists.txt", 10..20),
            Some(BranchState {
                observed: true,
                taken: true
            })
        );
    }

    #[test]
    fn records_stop_at_the_limit_and_never_report_unrecorded_bodies() {
        let file: Arc<[u8]> = Arc::from(b"/src/a.cmake".as_slice());
        let mut coverage = BranchCoverage::default();
        for start in 0..u32::try_from(MAX_BRANCH_RECORDS).unwrap_or(u32::MAX) {
            coverage.observe(&file, start..start, false);
        }
        assert!(!coverage.is_truncated());
        coverage.observe(&file, u32::MAX - 1..u32::MAX, false);
        assert!(coverage.is_truncated());
        assert_eq!(coverage.len(), MAX_BRANCH_RECORDS);
        assert!(
            coverage
                .state(b"/src/a.cmake", u32::MAX - 1..u32::MAX)
                .is_none()
        );
    }
}

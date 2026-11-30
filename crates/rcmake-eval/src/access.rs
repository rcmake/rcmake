use std::sync::atomic::{AtomicBool, Ordering};

use rcmake_base::BString;

use crate::Interp;
use crate::scope::RECURSION_LIMIT;

pub(crate) struct NonStockVarGuard {
    name: BString,
    allowed_prefixes: Vec<BString>,
    triggered: AtomicBool,
}

impl Interp {
    /// Arm a read guard that flags any read of `name` executed outside `allowed_prefixes`.
    pub(crate) fn watch_non_stock_var_reads(
        &mut self,
        name: BString,
        allowed_prefixes: Vec<BString>,
    ) {
        self.non_stock_var_guard = Some(NonStockVarGuard {
            name,
            allowed_prefixes,
            triggered: AtomicBool::new(false),
        });
    }

    /// Disarm the non-stock variable read guard and return whether it triggered.
    pub(crate) fn take_non_stock_var_read_triggered(&mut self) -> bool {
        self.non_stock_var_guard
            .take()
            .is_some_and(|guard| guard.triggered.load(Ordering::Relaxed))
    }

    pub(crate) fn record_guarded_var_read(&self, name: &[u8]) {
        self.note_usage_read(name);
        let Some(guard) = &self.non_stock_var_guard else {
            return;
        };
        if guard.triggered.load(Ordering::Relaxed) || name != guard.name.as_slice() {
            return;
        }
        // Ignore reads from the outer try_compile harness before any module or listfile
        // is included (for example `enable_language` locating `CMakeSystem.cmake`).
        if self.listfiles.len() <= 1 {
            return;
        }
        let is_stock = |file: &[u8]| -> bool {
            let normalized;
            let candidate = if file.windows(2).any(|w| w == b"..") {
                normalized = rcmake_base::path_lex::Lexical::new(file).normalize();
                normalized.as_slice()
            } else {
                file
            };
            guard.allowed_prefixes.iter().any(|prefix| {
                if cfg!(windows) {
                    candidate
                        .get(..prefix.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                } else {
                    candidate.starts_with(prefix)
                }
            })
        };
        let current_is_stock = self.listfiles.last().is_some_and(|file| is_stock(file));
        let top_frame_is_stock = self.bt.top().is_none_or(|frame| is_stock(&frame.file));
        if !current_is_stock || !top_frame_is_stock {
            guard.triggered.store(true, Ordering::Relaxed);
        }
    }

    /// Restrict command-line find diagnostics to the named variables and packages.
    pub fn set_find_debug_filters(&mut self, variables: Vec<BString>, packages: Vec<BString>) {
        self.find_debug_variables = variables;
        self.find_debug_packages = packages;
    }

    /// Track the named variables and reset their access status.
    pub fn track_variable_reads(&mut self, names: impl IntoIterator<Item = BString>) {
        self.variable_access
            .extend(names.into_iter().map(|name| (name, AtomicBool::new(false))));
        self.refresh_variable_tracking();
    }

    /// Stop tracking the named variables.
    pub fn untrack_variable_reads(&mut self, names: impl IntoIterator<Item = BString>) {
        for name in names {
            self.variable_access.remove(&name);
        }
        self.refresh_variable_tracking();
    }

    fn refresh_variable_tracking(&mut self) {
        self.tracks_recursion_limit = self.variable_access.contains_key(RECURSION_LIMIT);
        let unread = self
            .variable_access
            .values()
            .filter(|used| !used.load(Ordering::Relaxed))
            .count();
        self.unread_tracked.store(unread, Ordering::Relaxed);
    }

    /// Return tracked variables with no normal read, write, removal, or cache write.
    pub fn unread_variables(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.variable_access
            .iter()
            .filter(|(_, used)| !used.load(Ordering::Relaxed))
            .map(|(name, _)| name.as_slice())
    }

    pub(crate) fn record_variable_access(&self, name: &[u8]) {
        if self.trace_expanding || self.variable_access.is_empty() {
            return;
        }
        // An active replay unit records each use, also of a variable that is already
        // used, so the fast path applies only without one.
        let units = self.unit_tracks_variable_use();
        if !units && self.unread_tracked.load(Ordering::Relaxed) == 0 {
            return;
        }
        let Some(used) = self.variable_access.get(name) else {
            return;
        };
        if units {
            self.note_unit_variable_use(name);
        }
        if !used.swap(true, Ordering::Relaxed) {
            self.unread_tracked.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

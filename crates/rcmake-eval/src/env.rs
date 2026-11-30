//! [`ExpandEnv`] and [`CondEnv`] implementations so that `rcmake_expr::expand_args` and
//! `rcmake_expr::eval_condition` read interpreter state directly.

use std::path::Path;
use std::sync::Arc;

use rcmake_base::BString;
use rcmake_diag::{
    DiagAction, DiagCategory, Diagnostic, Effect, Location, MessageKind, PolicyId, PolicyStatus,
};
use rcmake_expr::{CondEnv, ExpandEnv};
use rcmake_host::Host;
use rcmake_regex::{Captures, Regex, RegexError};

use crate::hooks::WatchAccess;
use crate::{Cx, Interp};

/// Expand variables in a command context.
pub struct CxEnv<'a, 'b> {
    /// Command context that supplies variable values.
    pub cx: &'a mut Cx<'b>,
    /// Override for the current line number.
    pub line: Option<u32>,
    /// Emit diagnostics for uninitialized variables when enabled.
    pub warn_missing: bool,
}

impl ExpandEnv for CxEnv<'_, '_> {
    fn var(&mut self, name: &[u8]) -> Option<BString> {
        self.cx.var(name)
    }

    fn var_ref(&mut self, name: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.cx.interp.observe_replay_variable_access(name);
        self.cx.interp.read_var_ref(name)
    }

    fn cache_var(&mut self, name: &[u8]) -> Option<BString> {
        self.cx.interp.record_guarded_var_read(name);
        self.cx.interp.note_unit_cache_read(name);
        self.cx
            .interp
            .project
            .cache
            .get(name)
            .map(|entry| entry.value.clone())
    }

    fn cache_var_ref(&mut self, name: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.cx.interp.record_guarded_var_read(name);
        self.cx.interp.note_unit_cache_read(name);
        self.cx
            .interp
            .project
            .cache
            .get(name)
            .map(|entry| std::borrow::Cow::Borrowed(entry.value.as_slice()))
    }

    fn env_var(&mut self, name: &[u8]) -> Option<BString> {
        self.cx.host().env_get(name)
    }

    fn missing_reference(&mut self, name: &[u8]) {
        if self.warn_missing {
            self.cx.warn_uninitialized(name);
        }
    }

    fn current_line(&self) -> u32 {
        self.line.unwrap_or_else(|| self.cx.current_line())
    }
}

impl ExpandEnv for Interp {
    fn var(&mut self, name: &[u8]) -> Option<BString> {
        if name == b"CMAKE_CURRENT_LIST_LINE" {
            // `--trace-expand` expands without a file context, so the variable is not
            // special there.
            if self.trace_expanding {
                return Some(self.read_var(name).unwrap_or_default());
            }
            if let Some(id) = &self.hooks.top_defer_id {
                let mut line = b"DEFERRED:".to_vec();
                line.extend_from_slice(id);
                return Some(BString::from(line));
            }
        }
        self.read_var(name)
    }

    fn var_ref(&mut self, name: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        if name == b"CMAKE_CURRENT_LIST_LINE" {
            if self.trace_expanding {
                return Some(
                    self.read_var_ref(name)
                        .unwrap_or(std::borrow::Cow::Borrowed(b"")),
                );
            }
            if let Some(id) = &self.hooks.top_defer_id {
                let mut line = b"DEFERRED:".to_vec();
                line.extend_from_slice(id);
                return Some(std::borrow::Cow::Owned(line));
            }
        }
        self.read_var_ref(name)
    }

    fn cache_var(&mut self, name: &[u8]) -> Option<BString> {
        self.record_guarded_var_read(name);
        self.note_unit_cache_read(name);
        self.project.cache.get(name).map(|e| e.value.clone())
    }

    fn cache_var_ref(&mut self, name: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.record_guarded_var_read(name);
        self.note_unit_cache_read(name);
        self.project
            .cache
            .get(name)
            .map(|e| std::borrow::Cow::Borrowed(e.value.as_slice()))
    }

    fn env_var(&mut self, name: &[u8]) -> Option<BString> {
        self.config.host.env_get(name)
    }

    fn missing_reference(&mut self, name: &[u8]) {
        self.warn_uninitialized(name, !self.trace_expanding);
    }

    fn current_line(&self) -> u32 {
        self.cur_line
    }
}

impl Interp {
    pub(crate) fn warn_uninitialized(&mut self, name: &[u8], has_source: bool) {
        let category = DiagCategory::Uninitialized;
        if self.diag_top().get(category) == DiagAction::Ignore || self.vars.lookup(name).is_some() {
            return;
        }
        let project_file = has_source
            && self.bt.top().is_some_and(|frame| {
                let file = rcmake_host::path::to_native(&frame.file);
                let root = self.project.dir(rcmake_model::DirId::ROOT);
                let source = rcmake_host::path::to_native(&root.source_dir);
                let binary = rcmake_host::path::to_native(&root.binary_dir);
                (file.starts_with(&source) || file.starts_with(&binary))
                    && (self.config.cmake_root.as_os_str().is_empty()
                        || !file.starts_with(&self.config.cmake_root))
                    && !file.starts_with(Path::new("/CMakeFiles"))
            });
        if self.check_system_vars || project_file {
            self.issue_here(
                MessageKind::Warning,
                Effect::None,
                Some(category),
                crate::util::cat(&[b"uninitialized variable '", name, b"'"]),
                true,
            );
        }
    }
}

impl CondEnv for Interp {
    fn is_defined(&mut self, name: &[u8]) -> bool {
        self.record_guarded_var_read(name);
        let defined = self.vars.get(name).is_some() || {
            self.note_unit_cache_read(name);
            self.project.cache.contains(name)
        };
        if !defined {
            self.fire_watches(name, WatchAccess::UnknownDefined, None);
        }
        defined
    }

    fn cache_defined(&mut self, name: &[u8]) -> bool {
        self.record_guarded_var_read(name);
        self.note_unit_cache_read(name);
        self.project.cache.contains(name)
    }

    fn env_defined(&mut self, name: &[u8]) -> bool {
        self.config.host.env_get(name).is_some()
    }

    fn command_exists(&self, name: &[u8]) -> bool {
        Interp::command_exists(self, name)
    }

    fn policy_known(&self, name: &[u8]) -> bool {
        PolicyId::parse(name).is_some()
    }

    fn diagnostic_known(&self, name: &[u8]) -> bool {
        DiagCategory::parse(name).is_some()
    }

    fn target_exists(&self, name: &[u8]) -> bool {
        self.note_usage_target_test(name);
        self.note_unit_target(name);
        self.project
            .find_target(self.current_dir_id(), name)
            .is_some()
    }

    fn test_exists(&self, name: &[u8]) -> bool {
        self.note_unit_test(name);
        self.project
            .find_test(self.current_dir_id(), name)
            .is_some()
    }

    fn rule_exists(&self, name: &[u8]) -> bool {
        self.mark_unit_opaque("custom rule query");
        self.project
            .custom_rule(self.current_dir_id(), name)
            .is_some()
    }

    fn policy(&self, id: PolicyId) -> PolicyStatus {
        self.policy_status(id)
    }

    fn host(&self) -> &dyn Host {
        self.config.host.as_ref()
    }

    fn base_dir(&self) -> &Path {
        &self.config.cwd
    }

    fn regex(&mut self, pattern: &[u8]) -> Result<Arc<Regex>, RegexError> {
        self.regex_cache.get_or_compile(pattern)
    }

    fn set_match_vars(&mut self, captures: Option<(&Captures, &[u8])>) {
        self.store_matches(captures);
    }

    fn warn(&mut self, mut diag: Diagnostic) {
        if matches!(diag.location, Location::None) {
            diag.location = Location::Backtrace(self.bt.clone());
        }
        let state = *self.diag_top();
        self.emit(&diag, &state);
    }
}

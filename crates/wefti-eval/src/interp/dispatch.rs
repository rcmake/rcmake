use std::{ops::Range, path::Path, sync::Arc};

use wefti_base::suggest::{Threshold, closest};
use wefti_base::{BString, fold_command_name, truth};
use wefti_diag::{
    Backtrace, DiagCategory, Diagnostic, Frame, FrameKind, Location, PolicyId, PolicyStatus,
};
use wefti_expr::{ArgumentBudget, CondEnv, CondError, ExpandEnv, ExpandedArg};
use wefti_host::Host;
use wefti_regex::{Captures, Regex, RegexError};
use wefti_syntax::{ArgKind, Argument, CommandInvocation};

use super::BodyMode;
use crate::code::Code;
use crate::hooks::display_line;
use crate::interp::IssueClass;
use crate::profiler::{CommandSample, SampleKind};
use crate::util::cat;
use crate::{
    CmdError, CmdResult, Command, Cx, FLOW_CONTROL, Flow, HARD_RECURSION_CEILING, Interp, RunMode,
    UserCommand, UserCommandKind,
};

/// Expansion environment of a command call and the argument bytes already expanded.
struct CommandExpansion<'a>(&'a mut Interp, usize, Option<InlayArgument>);

struct InlayArgument {
    file: Arc<[u8]>,
    source: Arc<[u8]>,
    start: usize,
    offsets: Vec<(usize, usize)>,
}

impl InlayArgument {
    fn new(interp: &Interp, arg: &Argument) -> Option<Self> {
        if interp.inlay_facts.is_none() || interp.trace_expanding || !arg.text.contains(&b'$') {
            return None;
        }
        let file = &interp.bt.top()?.file;
        let source = interp.sources.get(interp.sources.latest_file(file)?)?;
        let quoted = arg.kind == ArgKind::Quoted;
        let start = arg.span.start + usize::from(quoted);
        let end = arg.span.end.checked_sub(usize::from(quoted))?;
        let mut raw = source.text.get(start..end)?;
        let mut offsets = Vec::new();
        if raw != arg.text.as_slice() {
            // Map lexer bytes back to raw bytes. A quoted continuation removes both
            // the backslash and the newline. An escaped backslash consumes a pair.
            let mut escaped = false;
            let mut expected = arg.text.iter();
            while !raw.is_empty() {
                let offset = end - raw.len();
                let (byte, len) = match raw {
                    [b'\r', b'\n', ..] => (b'\n', 2),
                    [byte, ..] => (*byte, 1),
                    [] => break,
                };
                raw = raw.get(len..)?;
                if quoted && !escaped && byte == b'\\' {
                    if let Some(rest) = raw
                        .strip_prefix(b"\r\n")
                        .or_else(|| raw.strip_prefix(b"\n"))
                    {
                        raw = rest;
                        continue;
                    }
                    escaped = true;
                } else {
                    escaped = false;
                }
                if expected.next() != Some(&byte) || offsets.len() == 65_536 {
                    return None;
                }
                offsets.push((offset, offset + len));
            }
            if expected.next().is_some() {
                return None;
            }
        }
        Some(Self {
            file: Arc::clone(file),
            source: Arc::clone(&source.text),
            start,
            offsets,
        })
    }

    fn raw_span(&self, span: Range<usize>) -> Option<Range<usize>> {
        if self.offsets.is_empty() {
            return Some(self.start + span.start..self.start + span.end);
        }
        Some(self.offsets.get(span.start)?.0..self.offsets.get(span.end.checked_sub(1)?)?.1)
    }
}

#[derive(Default)]
struct PolicyAnchor {
    consumed: usize,
    expects_version: bool,
    anchor: Option<usize>,
}

impl PolicyAnchor {
    fn advance(&mut self, expanded: &[ExpandedArg], raw_end: usize) {
        for arg in expanded.iter().skip(self.consumed) {
            if self.expects_version {
                self.anchor = Some(raw_end);
                self.expects_version = false;
            } else {
                self.expects_version = arg.value == b"VERSION";
            }
        }
        self.consumed = expanded.len();
    }
}

impl ExpandEnv for CommandExpansion<'_> {
    fn var(&mut self, name: &[u8]) -> Option<BString> {
        self.0.observe_replay_variable_access(name);
        let value = self.0.var(name);
        self.0.warn_deprecated_variable(name);
        value
    }

    fn observes_variables(&self) -> bool {
        self.2.is_some()
    }

    fn observe_variable(&mut self, range: Range<usize>, value: Option<&[u8]>) {
        if let Some(arg) = &self.2
            && let Some(facts) = self.0.inlay_facts.as_deref_mut()
            && let Some(span) = arg.raw_span(range)
        {
            facts.observe(
                Arc::clone(&arg.file),
                Arc::clone(&arg.source),
                span.clone(),
                span.end,
                value.map(crate::services::InlayValue::variable),
            );
        }
    }

    fn cache_var(&mut self, name: &[u8]) -> Option<BString> {
        self.0.observe_replay_variable(name);
        self.0.cache_var(name)
    }

    fn env_var(&mut self, name: &[u8]) -> Option<BString> {
        self.0.observe_replay_env(name);
        self.0.env_var(name)
    }

    fn missing_reference(&mut self, name: &[u8]) {
        self.0.missing_reference(name);
    }

    fn current_line(&self) -> u32 {
        self.0.current_line()
    }

    fn argument_budget(&self) -> ArgumentBudget {
        let mut budget = self.0.argument_budget();
        budget.used_bytes = self.1;
        budget
    }
}

impl CondEnv for CommandExpansion<'_> {
    fn is_defined(&mut self, name: &[u8]) -> bool {
        self.0.observe_replay_variable(name);
        let defined = self.0.is_defined(name);
        if !defined {
            self.0.warn_deprecated_variable(name);
        }
        defined
    }

    fn cache_defined(&mut self, name: &[u8]) -> bool {
        self.0.observe_replay_variable(name);
        self.0.cache_defined(name)
    }

    fn env_defined(&mut self, name: &[u8]) -> bool {
        self.0.observe_replay_env(name);
        self.0.env_defined(name)
    }

    fn command_exists(&self, name: &[u8]) -> bool {
        self.0.command_exists(name)
    }

    fn policy_known(&self, name: &[u8]) -> bool {
        self.0.policy_known(name)
    }

    fn diagnostic_known(&self, name: &[u8]) -> bool {
        self.0.diagnostic_known(name)
    }

    fn target_exists(&self, name: &[u8]) -> bool {
        self.0.target_exists(name)
    }

    fn test_exists(&self, name: &[u8]) -> bool {
        self.0.test_exists(name)
    }

    fn rule_exists(&self, name: &[u8]) -> bool {
        self.0.rule_exists(name)
    }

    fn policy(&self, id: PolicyId) -> PolicyStatus {
        self.0.policy(id)
    }

    fn host(&self) -> &dyn Host {
        self.0.host()
    }

    fn base_dir(&self) -> &Path {
        self.0.base_dir()
    }

    fn regex(&mut self, pattern: &[u8]) -> Result<Arc<Regex>, RegexError> {
        self.0.regex(pattern)
    }

    fn set_match_vars(&mut self, captures: Option<(&Captures, &[u8])>) {
        self.0.set_match_vars(captures);
    }

    fn warn(&mut self, diag: Diagnostic) {
        self.0.warn(diag)
    }
}

/// Error text of commands that only close or continue a block.
fn unexpected_text(lower: &[u8]) -> Option<&'static str> {
    Some(match lower {
        b"else" => {
            "An ELSE command was found outside of a proper IF ENDIF structure. Or its arguments did not match the opening IF command."
        }
        b"elseif" => "An ELSEIF command was found outside of a proper IF ENDIF structure.",
        b"endforeach" => {
            "An ENDFOREACH command was found outside of a proper FOREACH ENDFOREACH structure. Or its arguments did not match the opening FOREACH command."
        }
        b"endfunction" => {
            "An ENDFUNCTION command was found outside of a proper FUNCTION ENDFUNCTION structure. Or its arguments did not match the opening FUNCTION command."
        }
        b"endif" => {
            "An ENDIF command was found outside of a proper IF ENDIF structure. Or its arguments did not match the opening IF command."
        }
        b"endmacro" => {
            "An ENDMACRO command was found outside of a proper MACRO ENDMACRO structure. Or its arguments did not match the opening MACRO command."
        }
        b"endwhile" => {
            "An ENDWHILE command was found outside of a proper WHILE ENDWHILE structure. Or its arguments did not match the opening WHILE command."
        }
        b"endblock" => {
            "An ENDBLOCK command was found outside of a proper BLOCK ENDBLOCK structure."
        }
        _ => return None,
    })
}

impl Interp {
    pub(crate) fn command_exists(&self, name: &[u8]) -> bool {
        let lower = fold_command_name(name);
        self.note_unit_command(&lower);
        FLOW_CONTROL.contains(&lower.as_slice())
            || self.scripted.contains_key(&lower)
            || self.registry.get_lower(&lower).is_some()
    }

    pub(crate) fn lookup_command(&self, lower: &[u8]) -> Option<Command> {
        if !self.scripted.is_empty()
            && let Some(cmd) = self.scripted.get(lower)
        {
            return Some(cmd.clone());
        }
        self.registry
            .get_lower(lower)
            .map(|b| Command::Builtin(b.func, b.flags, b.raw))
    }

    /// Sorted names of all known commands (`cmState::GetCommandNames`).
    fn command_names(&self) -> Vec<BString> {
        let mut names: Vec<BString> = FLOW_CONTROL.iter().map(|n| BString::from(*n)).collect();
        names.extend(self.registry.names().cloned());
        names.extend(self.scripted.keys().cloned());
        names.sort();
        names.dedup();
        names
    }

    /// `cmState::AddScriptedCommand`.
    pub(crate) fn add_scripted_command(&mut self, cmd: Arc<UserCommand>) -> bool {
        let lower = fold_command_name(&cmd.name);
        if FLOW_CONTROL.contains(&lower.as_slice()) {
            self.fatal_here(cat(&[
                b"Built-in flow control command \"",
                &lower,
                b"\" cannot be overridden.",
            ]));
            return false;
        }
        self.note_unit_define_before(&lower);
        let old = self.lookup_command(&lower);
        let renamed = old.is_some();
        if let Some(old) = old {
            self.scripted.insert(cat(&[b"_", &lower]), old);
        }
        self.note_usage_callable_defined(&lower);
        self.note_unit_define(&lower, &cmd, renamed);
        self.scripted.insert(lower, Command::User(cmd));
        true
    }

    pub(crate) fn recursion_limit(&self) -> u32 {
        use crate::scope::RECURSION_LIMIT;
        if self.tracks_recursion_limit {
            self.record_variable_access(RECURSION_LIMIT);
        }
        let configured = self
            .vars
            .recursion_limit()
            .unwrap_or_else(|| {
                if let Some(entry) = self.project.cache.get(RECURSION_LIMIT) {
                    self.parse_recursion_fallback(&entry.value)
                } else {
                    self.config
                        .host
                        .env_get(RECURSION_LIMIT)
                        .and_then(|value| self.parse_recursion_fallback(&value))
                }
            })
            .unwrap_or(self.config.limits.max_recursion);
        configured
            .min(HARD_RECURSION_CEILING)
            .min(self.config.limits.max_recursion_ceiling)
    }

    fn parse_recursion_fallback(&self, value: &[u8]) -> Option<u32> {
        let value = value.trim_ascii_start();
        let parse = || crate::scope::parse_recursion_limit(value);
        if value.len() > 64 {
            return parse();
        }
        let Ok(mut last) = self.recursion_fallback.try_lock() else {
            return parse();
        };
        if last.0.as_slice() != value {
            *last = (value.into(), parse());
        }
        last.1
    }

    /// Get the current backtrace with a new command frame using a pre-interned name.
    pub(crate) fn command_backtrace_arc(
        &self,
        file: &Arc<[u8]>,
        line: u32,
        name: Arc<[u8]>,
    ) -> Backtrace {
        self.bt.push(Frame {
            file: Arc::clone(file),
            line,
            name: Some(name),
            kind: FrameKind::Command,
        })
    }

    pub(crate) fn local_command_backtrace(&self) -> Backtrace {
        let count = self.depth.saturating_sub(self.dir_frame().trace_base) as usize;
        let frames: Vec<_> = self
            .bt
            .frames()
            .filter(|frame| frame.kind != FrameKind::ModuleInclude)
            .take(count)
            .cloned()
            .collect();
        frames
            .into_iter()
            .rev()
            .fold(Backtrace::default(), |trace, frame| trace.push(frame))
    }

    /// Run `f` with a call frame for `name` at `file:line` (`CallScope`), enforce the
    /// recursion limit, and convert command errors into diagnostics.
    pub(crate) fn with_command_frame(
        &mut self,
        file: &Arc<[u8]>,
        line: u32,
        name: &[u8],
        f: impl FnOnce(&mut Self) -> CmdResult,
    ) -> CmdResult {
        self.with_frame_arc(file, line, Arc::from(name), None, f)
    }

    /// [`Self::with_command_frame`] using a pre-interned command name.
    pub(crate) fn with_command_frame_arc(
        &mut self,
        file: &Arc<[u8]>,
        line: u32,
        name: Arc<[u8]>,
        f: impl FnOnce(&mut Self) -> CmdResult,
    ) -> CmdResult {
        self.with_frame_arc(file, line, name, None, f)
    }

    /// [`Self::with_command_frame_arc`] with an optional deferred-call identifier
    /// (`cmListFileContext::DeferId`).
    fn with_frame_arc(
        &mut self,
        file: &Arc<[u8]>,
        line: u32,
        name: Arc<[u8]>,
        defer_id: Option<BString>,
        f: impl FnOnce(&mut Self) -> CmdResult,
    ) -> CmdResult {
        self.with_frame_arc_inner(file, line, name, defer_id, true, f)
    }

    fn with_frame_arc_inner(
        &mut self,
        file: &Arc<[u8]>,
        line: u32,
        name: Arc<[u8]>,
        defer_id: Option<BString>,
        push_bt_frame: bool,
        f: impl FnOnce(&mut Self) -> CmdResult,
    ) -> CmdResult {
        if !self.take_step() {
            return Err(CmdError::Reported);
        }
        let saved_bt = push_bt_frame.then(|| {
            let bt = self.command_backtrace_arc(file, line, Arc::clone(&name));
            core::mem::replace(&mut self.bt, bt)
        });
        let saved_defer = core::mem::replace(&mut self.hooks.top_defer_id, defer_id);
        self.depth = self.depth.saturating_add(1);
        let saved_line = core::mem::replace(&mut self.cur_line, line);
        let saved_failed = core::mem::replace(&mut self.cmd_failed, false);
        // `CallScope` pushes the debugger frame before the recursion check.
        if self.debug_attached {
            self.debug_begin_command(file, line, &name);
        }

        let limit = self.recursion_limit();
        self.note_recursion_limit(limit);
        let audit = self.hermetic.clone();
        let _audit_site = audit.as_ref().map(|audit| {
            audit.enter(crate::hermetic::HermeticSite::new(
                &wefti_host::path::to_native(file),
                line,
            ))
        });
        let result = if audit
            .as_ref()
            .is_some_and(crate::hermetic::HermeticContext::denied)
        {
            self.fatal = true;
            Err(CmdError::Reported)
        } else if let Some(message) = crate::stack_guard::recursion_error(self.depth, limit) {
            self.recursion_exceeded = true;
            let local = self.local_command_backtrace();
            let backtrace = core::mem::replace(&mut self.bt, local);
            self.fatal_here(message);
            self.bt = backtrace;
            Err(CmdError::Reported)
        } else if let Some(profiler) = self.command_profiler.clone() {
            let folded = fold_command_name(&name);
            let kind = self.sample_kind(&folded);
            let depth = self.depth;
            let start = self.config.host.monotonic();
            let result = f(self);
            let elapsed = self.config.host.monotonic().saturating_sub(start);
            profiler(&CommandSample {
                name: &folded,
                file,
                line,
                depth,
                start,
                elapsed,
                kind,
            });
            result
        } else {
            f(self)
        };
        if audit
            .as_ref()
            .is_some_and(crate::hermetic::HermeticContext::denied)
        {
            self.fatal = true;
        }
        let result = if self.poll_cancel()
            || matches!(
                self.stop_reason,
                Some(crate::StopReason::StepBudgetExceeded { .. })
            ) {
            Err(CmdError::Reported)
        } else {
            self.finish_command(&name, result)
        };
        // The frame stays on the debugger stack through the command diagnostics.
        if self.debug_attached {
            self.debug_end_command();
        }

        self.cmd_failed = saved_failed;
        self.cur_line = saved_line;
        self.depth = self.depth.saturating_sub(1);
        self.hooks.top_defer_id = saved_defer;
        if let Some(saved_bt) = saved_bt {
            self.bt = saved_bt;
        }
        result
    }

    fn sample_kind(&self, name: &[u8]) -> SampleKind {
        match self.scripted.get(name) {
            Some(Command::User(command)) => match command.kind {
                UserCommandKind::Function => SampleKind::Function,
                UserCommandKind::Macro => SampleKind::Macro,
            },
            _ => SampleKind::Builtin,
        }
    }

    fn finish_command(&mut self, name: &[u8], result: CmdResult) -> CmdResult {
        let failed = match result {
            Err(CmdError::Status(text)) => {
                self.error_here(cat(&[name, b" ", &text]));
                true
            }
            Err(CmdError::Reported) => true,
            Ok(flow) => {
                if !self.cmd_failed {
                    return Ok(flow);
                }
                true
            }
        };
        if failed && self.config.mode == RunMode::Script {
            self.fatal = true;
        }
        Err(CmdError::Reported)
    }

    /// Argument limits for one command call from the configured limits.
    pub(crate) fn argument_budget(&self) -> ArgumentBudget {
        ArgumentBudget::new(
            self.config.limits.max_command_arguments,
            self.config.limits.max_command_argument_bytes,
        )
    }

    pub(crate) fn take_arg_buf(&mut self, min_cap: usize) -> Vec<ExpandedArg> {
        let mut buf = self.arg_bufs.pop().unwrap_or_default();
        buf.clear();
        if buf.capacity() < min_cap {
            buf.reserve(min_cap);
        }
        buf
    }

    pub(crate) fn recycle_arg_buf(&mut self, mut buf: Vec<ExpandedArg>) {
        if self.arg_bufs.len() < 16 && buf.capacity() <= 64 {
            buf.clear();
            self.arg_bufs.push(buf);
        }
    }

    /// Expand arguments into `out` with `wefti_expr::expand_args`, one argument at a time
    /// (`cmMakefile::ExpandArguments`).
    pub(crate) fn expand_into_buf(
        &mut self,
        args: &[Argument],
        out: &mut Vec<ExpandedArg>,
    ) -> Result<(), CmdError> {
        self.expand_with_policy_anchor(args, out, None)
    }

    fn expand_with_policy_anchor(
        &mut self,
        args: &[Argument],
        out: &mut Vec<ExpandedArg>,
        mut policy: Option<&mut PolicyAnchor>,
    ) -> Result<(), CmdError> {
        out.clear();
        // Condition and loop arguments, such as `if(${${name}})`, come here
        // without `exec_command`, so record dynamic references here.
        if self.usage.is_some() {
            self.note_usage_raw(b"", args);
        }
        let expand = self.frontend.expand;
        let mut failed = false;
        let mut budget = self.argument_budget();
        let max_literal = wefti_base::Limits::default().max_value_bytes;
        let mut raw_end = 0;
        for arg in args {
            if let Some(policy) = policy.as_deref_mut() {
                policy.advance(out, raw_end);
                raw_end = arg.span.end;
            }
            let text = arg.text.as_slice();
            if arg.kind == ArgKind::Bracket {
                if let Err(e) = budget.take(text.len()) {
                    self.fatal_here(e.message);
                    return Err(CmdError::Reported);
                }
                out.push(ExpandedArg {
                    value: arg.text.clone(),
                    kind: arg.kind,
                    line: arg.line,
                });
                continue;
            }
            // Literal arguments without variable references, escapes, or unquoted list
            // separators need no scanner pass or list splitting.
            if text.len() <= max_literal
                && !text.iter().any(|&b| {
                    matches!(b, b'$' | b'\\') || (b == b';' && arg.kind == ArgKind::Unquoted)
                })
            {
                if !text.is_empty() || arg.kind != ArgKind::Unquoted {
                    if let Err(e) = budget.take(text.len()) {
                        self.fatal_here(e.message);
                        return Err(CmdError::Reported);
                    }
                    out.push(ExpandedArg {
                        value: arg.text.clone(),
                        kind: arg.kind,
                        line: arg.line,
                    });
                }
                continue;
            }
            let before = out.len();
            let inlay = InlayArgument::new(self, arg);
            match expand(
                core::slice::from_ref(arg),
                &mut CommandExpansion(self, budget.used_bytes, inlay),
                out,
            ) {
                Ok(()) => {
                    let added = out.iter().skip(before).map(|arg| arg.value.len());
                    budget.used_bytes = added.fold(budget.used_bytes, usize::saturating_add);
                    budget.used_arguments = out.len();
                }
                // A resource limit stops the command before more arguments are expanded.
                Err(e) if e.is_resource_limit() => {
                    self.fatal_here(e.message);
                    return Err(CmdError::Reported);
                }
                Err(e) => {
                    let body = self.syntax_error_text(arg, e.message);
                    self.fatal_here(body);
                    failed = true;
                }
            }
        }
        if let Some(policy) = policy {
            policy.advance(out, raw_end);
        }
        if failed {
            Err(CmdError::Reported)
        } else {
            Ok(())
        }
    }

    /// Expand arguments with `wefti_expr::expand_args`, one argument at a time
    /// (`cmMakefile::ExpandArguments`). An expansion error is fatal and reads
    /// `Syntax error in cmake code at <file>:<line> when parsing string <arg> <error>`.
    pub(crate) fn expand(&mut self, args: &[Argument]) -> Result<Vec<ExpandedArg>, CmdError> {
        let mut out = Vec::with_capacity(args.len());
        self.expand_into_buf(args, &mut out)?;
        Ok(out)
    }

    pub(crate) fn eval_command_condition(
        &mut self,
        args: &[ExpandedArg],
    ) -> Result<bool, CondError> {
        self.observe_replay_condition(args);
        (self.frontend.cond)(args, &mut CommandExpansion(self, 0, None))
    }

    /// `ExpandVariablesInStringImpl` error text for an argument of the command on top of
    /// the backtrace.
    fn syntax_error_text(&self, arg: &Argument, message: BString) -> BString {
        const PREFIX: &[u8] = b"Syntax error in cmake code ";
        if message.starts_with(PREFIX) {
            return message;
        }
        let mut out = PREFIX.to_vec();
        if let Some(top) = self.bt.top() {
            out.extend_from_slice(b"at\n  ");
            out.extend_from_slice(&top.file);
            out.push(b':');
            out.extend_from_slice(display_line(arg.line).as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(b"when parsing string\n  ");
        out.extend_from_slice(&arg.text);
        out.push(b'\n');
        out.extend_from_slice(&message);
        BString::from(out)
    }

    /// Execute the ordinary command at index `i` of `code`.
    pub(crate) fn exec_command(&mut self, code: &Code, i: usize) -> CmdResult {
        let Some(cmd) = code.cmds.get(i) else {
            return Ok(Flow::Normal);
        };
        let saved = self.cur_cmd.replace((Arc::clone(&code.cmds), i));
        let result = self.with_command_frame_arc(&code.file, cmd.line, code.name_arc(i), |this| {
            this.dispatch(cmd, &code.file)
        });
        self.cur_cmd = saved;
        result
    }

    /// Execute the deferred call in `code` (one command) with identifier `id`.
    pub(crate) fn exec_deferred(&mut self, code: &Code, id: BString) {
        let Some(cmd) = code.cmds.first() else {
            return;
        };
        let saved = self.cur_cmd.replace((Arc::clone(&code.cmds), 0));
        let vars = self.push_list_file_vars(&code.file);
        if self.debug_attached {
            self.debug_note_raw_args(&cmd.args);
        }
        let _ = self.with_frame_arc(&code.file, cmd.line, code.name_arc(0), Some(id), |this| {
            this.dispatch(cmd, &code.file)
        });
        self.pop_list_file_vars(vars);
        self.cur_cmd = saved;
    }

    fn dispatch(&mut self, cmd: &CommandInvocation, file: &[u8]) -> CmdResult {
        if self.fatal {
            return Ok(Flow::Normal);
        }
        let lower = cmd.lower.as_slice();
        let command = self.lookup_command(lower);
        let unexpected = if lower.first() == Some(&b'e') {
            unexpected_text(lower)
        } else {
            None
        };
        if self.trace_enabled() && (command.is_some() || unexpected.is_some()) {
            self.trace_command(cmd, file, false);
        }
        if let Some(text) = unexpected {
            return Err(CmdError::Status(text.into()));
        }
        let Some(command) = command else {
            self.unknown_command(&cmd.name);
            return Err(CmdError::Reported);
        };
        // `expand_into_buf` records nested references. Commands that expand their
        // own arguments, and `cmake_language(EVAL)`, are recorded here.
        if self.usage.is_some()
            && (matches!(command, Command::Builtin(_, _, true)) || lower == b"cmake_language")
        {
            self.note_usage_raw(lower, &cmd.args);
        }
        if matches!(command, Command::Builtin(_, _, true)) {
            return self.invoke(lower, command, &[]);
        }
        let mut args = self.take_arg_buf(cmd.args.len());
        let mut policy = (self.inlay_facts.is_some() && lower == b"cmake_minimum_required")
            .then(PolicyAnchor::default);
        if let Err(err) = self.expand_with_policy_anchor(&cmd.args, &mut args, policy.as_mut()) {
            self.recycle_arg_buf(args);
            return Err(err);
        }
        self.note_replay_expansion(lower, &cmd.args, &args);
        if self
            .hermetic
            .as_ref()
            .is_some_and(crate::hermetic::HermeticContext::denied)
        {
            self.fatal = true;
            self.recycle_arg_buf(args);
            return Err(CmdError::Reported);
        }
        if self.hooks.running_deferred
            && lower == b"enable_language"
            && matches!(command, Command::Builtin(..))
        {
            self.error_here("Languages may not be enabled during deferred execution.".into());
            self.recycle_arg_buf(args);
            return Err(CmdError::Reported);
        }
        let result = if let Some(policy) = policy {
            let saved = self.policy_inlay_anchor;
            self.policy_inlay_anchor = policy.anchor;
            let result = self.invoke_observed(lower, command, &args);
            self.policy_inlay_anchor = saved;
            result
        } else {
            self.invoke_observed(lower, command, &args)
        };
        self.recycle_arg_buf(args);
        result
    }

    fn unknown_command(&mut self, name: &[u8]) {
        if let Some(dry) = &mut self.dry_run {
            // A shadow interpreter stops at the first command that it does not have.
            dry.unsupported
                .get_or_insert_with(|| fold_command_name(name));
            self.fatal = true;
            return;
        }
        let mut msg = cat(&[b"Unknown CMake command \"", name, b"\"."]);
        let names = self.command_names();
        if let Some(s) = closest(name, &names, Threshold::CmakeCommand) {
            msg.extend_from_slice(b"  Did you mean: \"");
            msg.extend_from_slice(s);
            msg.extend_from_slice(b"\"?");
        }
        self.fatal_here(msg);
    }

    fn invoke_observed(
        &mut self,
        name: &[u8],
        command: Command,
        args: &[ExpandedArg],
    ) -> CmdResult {
        if let Some(observer) = &self.expanded_observer
            && !matches!(command, Command::Builtin(_, _, true))
            && observer.names.contains(&name)
        {
            (observer.notify)(&mut self.cx(), args);
            if self.fatal {
                return Err(CmdError::Reported);
            }
        }
        self.invoke(name, command, args)
    }

    fn invoke(&mut self, name: &[u8], command: Command, args: &[ExpandedArg]) -> CmdResult {
        if self.usage.is_some() {
            self.note_usage_command(name, matches!(command, Command::User(_)), args);
        }
        match command {
            Command::Builtin(f, flags, _) => {
                if self.config.mode == RunMode::Script && !flags.scriptable {
                    return Err(CmdError::Status("command is not scriptable".into()));
                }
                if let Some(check) = self.registry.get_guard(name) {
                    check(&mut self.cx(), args)?;
                }
                if matches!(name, b"mark_as_advanced" | b"_mark_as_advanced") {
                    self.warn_missing_advanced_entries(args);
                }
                let legacy_deprecation = if matches!(name, b"cmake_policy" | b"_cmake_policy")
                    && matches!(args, [op, policy, status] if op.value == "SET" && status.value == "OLD"
                        && PolicyId::parse(&policy.value).is_some_and(|id| id.number() <= 161))
                    && self.policy_status(PolicyId::new(218)) != PolicyStatus::New
                {
                    let state = *self.diag_top();
                    let action = self.legacy_deprecation_action(false);
                    self.diag_top_mut()
                        .set(DiagCategory::Deprecated, action, false);
                    Some(state)
                } else {
                    None
                };
                // Install rules use this setting at the call site.
                let first_install = self.project.installs.len();
                let unit_scope = self.unit_check_builtin(name, args);
                let result = f(&mut Cx { interp: self }, args);
                self.unit_builtin_done(unit_scope);
                if let Some(state) = legacy_deprecation {
                    *self.diag_top_mut() = state;
                }
                if result.is_ok()
                    && matches!(name, b"set" | b"_set" | b"unset" | b"_unset")
                    && let Some(arg) = args.first()
                {
                    self.warn_deprecated_variable(&arg.value);
                }
                if first_install < self.project.installs.len()
                    && self
                        .bt
                        .top()
                        .and_then(|frame| frame.name.as_deref())
                        .is_some_and(|name| name.eq_ignore_ascii_case(b"install"))
                    && let Some(level) = self.lookup_var(b"CMAKE_INSTALL_MESSAGE").cloned()
                {
                    for index in first_install..self.project.installs.len() {
                        self.project.global.props.set(
                            format!("_WEFTI_INSTALL_{index}_MESSAGE").into(),
                            level.clone(),
                        );
                    }
                }
                result
            }
            Command::User(u) => {
                self.note_unit_command(name);
                let boundary = crate::journal::UnitBoundary::Call(&u, args);
                self.run_unit(boundary, Ok(Flow::Normal), |this| {
                    let result = match u.kind {
                        UserCommandKind::Function => this.call_function(&u, args),
                        UserCommandKind::Macro => this.call_macro(&u, args),
                    };
                    let ok = matches!(result, Ok(Flow::Normal));
                    (result, ok)
                })
            }
        }
    }

    fn warn_missing_advanced_entries(&mut self, args: &[ExpandedArg]) {
        let id = PolicyId::new(102);
        if self.policy_status(id) != PolicyStatus::Warn
            || !self
                .lookup_var(b"CMAKE_POLICY_WARNING_CMP0102")
                .map_or_else(|| self.trace_enabled(), |value| truth::is_on(value))
        {
            return;
        }
        let skip = args
            .first()
            .is_some_and(|arg| matches!(arg.value.as_slice(), b"CLEAR" | b"FORCE"));
        let mut warned = std::collections::BTreeSet::new();
        for arg in args.iter().skip(usize::from(skip)) {
            let name = arg.value.as_slice();
            if self.project.cache.contains(name) || !warned.insert(name) {
                continue;
            }
            self.issue_at(
                IssueClass::policy(id),
                Location::Backtrace(self.bt.clone()),
                cat(&[
                    b"Policy CMP0102 is not set: The variable named \"",
                    name,
                    b"\" is not in the cache. This results in an empty cache entry which is no longer created when policy CMP0102 is set to NEW. Run \"cmake --help-policy CMP0102\" for policy details. Use the cmake_policy command to set the policy and suppress this warning.",
                ]),
                true,
            );
        }
    }

    /// `Cx::call_command`: run a command with pre-expanded arguments under a frame.
    pub(crate) fn call_command(&mut self, name: &[u8], args: Vec<ExpandedArg>) -> CmdResult {
        self.call_command_with_frame(name, args, true)
    }

    /// `Cx::call_command_in_current_frame`: run a command with pre-expanded arguments
    /// using the normal execution scope without pushing a synthetic backtrace frame.
    pub(crate) fn call_command_in_current_frame(
        &mut self,
        name: &[u8],
        args: Vec<ExpandedArg>,
    ) -> CmdResult {
        self.call_command_with_frame(name, args, false)
    }

    fn call_command_with_frame(
        &mut self,
        name: &[u8],
        args: Vec<ExpandedArg>,
        push_bt_frame: bool,
    ) -> CmdResult {
        let lower = fold_command_name(name);
        let file = self
            .bt
            .top()
            .map_or_else(|| Arc::from(&b""[..]), |f| Arc::clone(&f.file));
        let line = self.cur_line;
        if crate::code::opener_end(&lower).is_some() || unexpected_text(&lower).is_some() {
            let err = CmdError::Status(cat(&[b"invalid command specified: ", name]));
            return if push_bt_frame {
                Err(err)
            } else {
                self.with_frame_arc_inner(&file, line, Arc::from(name), None, false, |_| Err(err))
            };
        }
        let Some(command) = self.lookup_command(&lower) else {
            if !push_bt_frame {
                return self.with_frame_arc_inner(
                    &file,
                    line,
                    Arc::from(name),
                    None,
                    false,
                    |this| {
                        this.unknown_command(name);
                        Err(CmdError::Reported)
                    },
                );
            }
            let saved = core::mem::take(&mut self.bt);
            let result = self.with_command_frame(&file, line, name, |this| {
                this.unknown_command(name);
                Err(CmdError::Reported)
            });
            self.bt = saved;
            return result;
        };
        // A command that expands its own arguments reads them from `cur_cmd`. The
        // arguments are expanded already, so pass them as bracket arguments.
        let raw = matches!(command, Command::Builtin(_, _, true)).then(|| {
            let args = args
                .iter()
                .map(|a| Argument {
                    kind: ArgKind::Bracket,
                    text: a.value.clone(),
                    line,
                    span: 0..0,
                })
                .collect();
            let cmd = CommandInvocation {
                name: BString::from(name),
                lower: lower.clone(),
                line,
                close_line: line,
                span: 0..0,
                args,
            };
            (Arc::from(vec![cmd]), 0)
        });
        if self.debug_attached {
            self.debug_note_values(args.iter().map(|arg| arg.value.clone()));
        }
        let args = if raw.is_some() { Vec::new() } else { args };
        let saved = core::mem::replace(&mut self.cur_cmd, raw);
        let result =
            self.with_frame_arc_inner(&file, line, Arc::from(name), None, push_bt_frame, |this| {
                this.invoke_observed(&lower, command, &args)
            });
        self.cur_cmd = saved;
        result
    }

    /// Run commands `start..end` of `code`.
    pub(crate) fn run_code(
        &mut self,
        code: &Code,
        start: usize,
        end: usize,
        mode: BodyMode,
    ) -> CmdResult {
        if mode == BodyMode::File && !self.fatal && !code.file.is_empty() {
            self.note_replay_executed_listfile(&code.file);
        }
        let mut i = start;
        while i < end {
            if self.fatal || self.over_budget() {
                return Err(CmdError::Reported);
            }
            let saved_end = core::mem::replace(&mut self.command_end, end);
            let (result, next) = self.exec_at(code, i);
            self.command_end = saved_end;
            i = next;
            if self.fatal {
                return Err(CmdError::Reported);
            }
            match result {
                Ok(Flow::Normal) => {}
                Ok(flow @ Flow::Return { .. }) => return Ok(flow),
                Ok(flow) => {
                    if mode != BodyMode::File {
                        return Ok(flow);
                    }
                }
                Err(e) => {
                    if matches!(mode, BodyMode::Function | BodyMode::Macro) {
                        return Err(e);
                    }
                }
            }
        }
        Ok(Flow::Normal)
    }

    /// Stop execution if the optional wall-clock budget has expired.
    pub(crate) fn over_budget(&mut self) -> bool {
        if self.poll_cancel() {
            return true;
        }
        let Some(budget) = self.config.limits.wall_budget else {
            return false;
        };
        if self.config.host.monotonic().saturating_sub(self.started) <= budget {
            return false;
        }
        self.fatal_here("Execution exceeded the configured wall-clock budget.".into());
        true
    }

    /// Execute the command at `i` and return the index of the next command.
    fn exec_at(&mut self, code: &Code, i: usize) -> (CmdResult, usize) {
        let Some(cmd) = code.cmds.get(i) else {
            return (Ok(Flow::Normal), i + 1);
        };
        if self.debug_attached {
            self.debug_note_raw_args(&cmd.args);
        }
        let result = match cmd.lower.as_slice() {
            b"if" => self.exec_if(code, i),
            b"foreach" => {
                let name = cmd.args.first().map(|arg| arg.text.as_slice());
                let before = self.capture_replay_foreach_var(name);
                let result = self.exec_foreach(code, i);
                self.finish_replay_foreach_var(name, before);
                result
            }
            b"while" => self.exec_while(code, i),
            b"function" => self.exec_define(code, i, UserCommandKind::Function),
            b"macro" => self.exec_define(code, i, UserCommandKind::Macro),
            b"block" => self.exec_block(code, i),
            _ => return (self.exec_command(code, i), i + 1),
        };
        match result {
            Ok(result) => (result, code.end_of(i).max(i) + 1),
            // The opener failed and did not open a block: run its body as ordinary
            // commands, so that the end command reports its own error.
            Err(e) => (Err(e), i + 1),
        }
    }
}

//! Built-in commands owned by the evaluator: `break`, `continue`, `return`, `include`,
//! `include_guard`, and `message`.

use rcmake_base::BString;
use rcmake_base::list::{Empty, split_into};
use rcmake_diag::{
    DiagAction, DiagCategory, Diagnostic, Effect, Location, MessageKind, PolicyId, PolicyStatus,
};
use rcmake_expr::ExpandedArg;
use rcmake_host::{FileKind, Stream};

use crate::interp::IssueClass;
use crate::util::cat;
use crate::util::collapse_full_path;
use crate::{CmdError, CmdFlags, CmdResult, Cx, Flow, IncludeOptions, Interp, LogLevel, Registry};

const SCRIPTABLE: CmdFlags = CmdFlags { scriptable: true };

/// Register the commands that this crate owns.
pub(crate) fn register_core(reg: &mut Registry) {
    reg.add("break", cmd_break, SCRIPTABLE);
    reg.add("continue", cmd_continue, SCRIPTABLE);
    reg.add("return", cmd_return, SCRIPTABLE);
    reg.add("include", cmd_include, SCRIPTABLE);
    reg.add("include_guard", cmd_include_guard, SCRIPTABLE);
    reg.add("message", cmd_message, SCRIPTABLE);
}

fn in_loop(interp: &Interp) -> bool {
    interp.loop_blocks.last().is_some_and(|&n| n > 0)
}

fn cmd_break(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if !in_loop(cx.interp) {
        cx.interp.error_here(
            "A BREAK command was found outside of a proper FOREACH or WHILE loop scope.".into(),
        );
        return Err(CmdError::Reported);
    }
    if !args.is_empty() {
        cx.interp
            .error_here("The BREAK command does not accept any arguments.".into());
        return Err(CmdError::Reported);
    }
    Ok(Flow::Break)
}

fn cmd_continue(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if !in_loop(cx.interp) {
        cx.interp.fatal_here(
            "A CONTINUE command was found outside of a proper FOREACH or WHILE loop scope.".into(),
        );
        return Err(CmdError::Reported);
    }
    if !args.is_empty() {
        cx.interp
            .fatal_here("The CONTINUE command does not accept any arguments.".into());
        return Err(CmdError::Reported);
    }
    Ok(Flow::Continue)
}

fn cmd_return(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let Some(first) = args.first() else {
        return Ok(Flow::Return { propagate: None });
    };
    match cx.policy(PolicyId::new(140)) {
        PolicyStatus::Warn => {
            cx.issue_policy_warning(
                PolicyId::new(140),
                b"",
                b"return() checks its arguments when the policy is set to NEW. Since the policy is not set the OLD behavior will be used so the arguments will be ignored.",
            );
            return Ok(Flow::Normal);
        }
        PolicyStatus::Old => return Ok(Flow::Normal),
        PolicyStatus::New => {}
    }
    if first.value.as_slice() != b"PROPAGATE" {
        cx.set_fatal();
        return Err(CmdError::Status(cat(&[
            b"called with unsupported argument \"",
            &first.value,
            b"\"",
        ])));
    }
    let names = args.iter().skip(1).map(|a| a.value.clone()).collect();
    Ok(Flow::Return {
        propagate: Some(names),
    })
}

/// Modules whose use is governed by a deprecation policy (`include()`).
const DEPRECATED_MODULES: [(&[u8], u16); 12] = [
    (b"CMakeDetermineVSServicePack", 196),
    (b"CMakeFindFrameworks", 173),
    (b"Dart", 145),
    (b"Documentation", 106),
    (b"FindBoost", 167),
    (b"FindCABLE", 191),
    (b"FindCUDA", 146),
    (b"FindDart", 145),
    (b"FindGCCXML", 188),
    (b"FindPythonInterp", 148),
    (b"FindPythonLibs", 148),
    (b"WriteCompilerDetectionHeader", 120),
];

fn is_full_path(p: &[u8]) -> bool {
    matches!(p.first(), Some(b'/' | b'\\')) || (p.len() >= 2 && p.get(1) == Some(&b':'))
}

impl Interp {
    pub(crate) fn warn_deprecated_variable(&mut self, name: &[u8]) {
        let id = PolicyId::new(218);
        if matches!(name, b"CMAKE_WARN_DEPRECATED" | b"CMAKE_ERROR_DEPRECATED")
            && self.policy_status(id) == PolicyStatus::Warn
        {
            self.issue_policy_warning(id, b"", b"");
        }
    }

    pub(crate) fn legacy_deprecation_action(&self, message: bool) -> DiagAction {
        let is_on = rcmake_base::truth::is_on;
        let error = self
            .lookup_var(b"CMAKE_ERROR_DEPRECATED")
            .is_some_and(|v| is_on(v));
        let silent = self
            .lookup_var(b"CMAKE_WARN_DEPRECATED")
            .is_some_and(|value| {
                let v = value.as_slice();
                !v.is_empty() && v != b"NOTFOUND" && !v.ends_with(b"-NOTFOUND") && !is_on(v)
            });
        match (message, error, silent) {
            (true, true, _) => DiagAction::FatalError,
            (_, _, true) => DiagAction::Ignore,
            (false, true, false) => DiagAction::SendError,
            _ => DiagAction::Warn,
        }
    }

    /// `cmMakefile::GetModulesFile`: returns `(path, system)`; `path` is empty when the
    /// module is not found.
    pub(crate) fn modules_file(&mut self, file: &[u8]) -> (BString, bool) {
        let current_in_mods = self
            .lookup_var(b"CMAKE_CURRENT_LIST_FILE")
            .is_some_and(|current| current.starts_with(&self.cmake_modules_prefix));
        if current_in_mods {
            let system = cat(&[&self.cmake_modules_prefix, file]);
            if self.exists(&system) {
                self.check_module_case_mismatch(&system);
                return (system, true);
            }
            if let Some((user, abs)) = self.find_in_module_path(file) {
                self.check_module_case_mismatch(&abs);
                return (user, false);
            }
            return (BString::default(), true);
        }
        if let Some((user, abs)) = self.find_in_module_path(file) {
            self.check_module_case_mismatch(&abs);
            return (user, false);
        }
        let system = cat(&[&self.cmake_modules_prefix, file]);
        if self.exists(&system) {
            self.check_module_case_mismatch(&system);
            return (system, true);
        }
        (BString::default(), true)
    }

    fn find_in_module_path(&self, file: &[u8]) -> Option<(BString, BString)> {
        let paths = self.lookup_var(b"CMAKE_MODULE_PATH")?;
        if paths.is_empty() {
            return None;
        }
        let mut cwd: Option<BString> = None;
        for dir in rcmake_base::list::iter(paths, Empty::Drop) {
            let mut candidate = if dir.contains(&b'\\') {
                crate::util::replace_all(&dir, b"\\", b"/")
            } else {
                let mut buf = Vec::with_capacity(dir.len() + 1 + file.len());
                buf.extend_from_slice(&dir);
                buf
            };
            candidate.push(b'/');
            candidate.extend_from_slice(file);
            let abs = if candidate.starts_with(b"/") {
                collapse_full_path(&candidate, b"/")
            } else {
                let base = cwd
                    .get_or_insert_with(|| rcmake_host::path::from_native_cmake(&self.config.cwd));
                collapse_full_path(&candidate, base)
            };
            if self.exists(&abs) {
                return Some((BString::from(candidate), abs));
            }
        }
        None
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn check_module_case_mismatch(&mut self, _abs: &[u8]) {}

    #[cfg(any(target_os = "macos", windows))]
    fn check_module_case_mismatch(&mut self, abs: &[u8]) {
        if self.hermetic.is_some() {
            return;
        }
        let Some(slash) = abs.iter().rposition(|&b| b == b'/') else {
            return;
        };
        let requested = abs.get(slash + 1..).unwrap_or_default();
        if requested.is_empty() {
            return;
        }
        let dir = crate::util::filename_path(abs);
        let native_dir = rcmake_host::path::to_native(&dir);
        let Ok(entries) = self.config.host.read_dir(&native_dir) else {
            return;
        };
        if entries
            .iter()
            .any(|entry| entry.name.as_slice() == requested)
        {
            return;
        }
        let Some(actual) = self.resolve_module_disk_name(abs, &native_dir, requested, entries)
        else {
            return;
        };
        let on_disk = if dir.ends_with(b"/") {
            cat(&[&dir, &actual])
        } else {
            cat(&[&dir, b"/", &actual])
        };
        let body = cat(&[
            b"The module name\n  ",
            requested,
            b"\ndoes not match the case of the module file name on disk\n  ",
            &on_disk,
            b"\nThis may fail on case-sensitive file systems.  Use the module name\n  ",
            &actual,
            b"\ninstead.",
        ]);
        self.issue_here(
            MessageKind::AuthorWarning,
            Effect::None,
            Some(DiagCategory::Author),
            body,
            true,
        );
    }

    #[cfg(any(target_os = "macos", windows))]
    fn resolve_module_disk_name(
        &self,
        abs: &[u8],
        native_dir: &std::path::Path,
        requested: &[u8],
        mut entries: Vec<rcmake_host::DirEntry>,
    ) -> Option<BString> {
        let host = self.config.host.as_ref();
        let req = host
            .metadata(&rcmake_host::path::to_native(abs), rcmake_host::Follow::No)
            .ok()?;
        let same_entry = |entry: &rcmake_host::DirEntry| -> bool {
            let path = native_dir.join(rcmake_host::path::to_native(&entry.name));
            host.metadata(&path, rcmake_host::Follow::No)
                .is_ok_and(|meta| {
                    meta.kind == req.kind && meta.dev == req.dev && meta.ino == req.ino
                })
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let requested_lower = std::str::from_utf8(requested).ok().map(str::to_lowercase);
        let case_matches = |name: &[u8]| -> bool {
            if name.eq_ignore_ascii_case(requested) {
                return true;
            }
            let Some(req_lower) = &requested_lower else {
                return false;
            };
            std::str::from_utf8(name)
                .ok()
                .is_some_and(|text| text.to_lowercase() == *req_lower)
        };
        for entry in &entries {
            if case_matches(&entry.name) && same_entry(entry) {
                return Some(entry.name.clone());
            }
        }
        if req.ino != 0 || req.dev != 0 {
            for entry in &entries {
                if (entry.kind == req.kind || entry.kind == FileKind::Other) && same_entry(entry) {
                    return Some(entry.name.clone());
                }
            }
        }
        None
    }
}

fn cmd_include(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if cx.interp.unwinding_package {
        return Err(CmdError::status("called while already in an UNWIND state"));
    }
    if args.is_empty() || args.len() > 4 {
        return Err(CmdError::Status(
            "called with wrong number of arguments.  include() only takes one file.".into(),
        ));
    }
    let mut optional = false;
    let mut options = IncludeOptions::default();
    let mut result_var: Option<BString> = None;
    let mut fname = args.first().map(|a| a.value.clone()).unwrap_or_default();
    let mut i = 1;
    while let Some(arg) = args.get(i) {
        match arg.value.as_slice() {
            b"OPTIONAL" => {
                if optional {
                    return Err(CmdError::Status(
                        "called with invalid arguments: OPTIONAL used twice".into(),
                    ));
                }
                optional = true;
            }
            b"RESULT_VARIABLE" => {
                if result_var.is_some() {
                    return Err(CmdError::Status(
                        "called with invalid arguments: only one result variable allowed".into(),
                    ));
                }
                i += 1;
                match args.get(i) {
                    Some(v) => result_var = Some(v.value.clone()),
                    None => {
                        return Err(CmdError::Status(
                            "called with no value for RESULT_VARIABLE.".into(),
                        ));
                    }
                }
            }
            b"NO_POLICY_SCOPE" => options.no_policy_scope = true,
            b"NO_DIAGNOSTIC_SCOPE" => options.no_diagnostic_scope = true,
            other => {
                if i > 1 {
                    return Err(CmdError::Status(cat(&[
                        b"called with invalid argument: ",
                        other,
                    ])));
                }
            }
        }
        i += 1;
    }
    let result_var = result_var.filter(|v| !v.is_empty());

    if fname.is_empty() {
        cx.issue(
            MessageKind::AuthorWarning,
            Effect::None,
            Some(DiagCategory::Author),
            "include() given empty file name (ignored).".into(),
        );
        return Ok(Flow::Normal);
    }

    if !is_full_path(&fname) {
        let module = cat(&[&fname, b".cmake"]);
        let (mut mfile, system) = cx.interp.modules_file(&module);
        if system
            && let Some(&(_, num)) = DEPRECATED_MODULES
                .iter()
                .find(|(m, _)| *m == fname.as_slice())
        {
            let id = PolicyId::new(num);
            match cx.policy(id) {
                PolicyStatus::Warn => {
                    let interp = &mut *cx.interp;
                    interp.issue_at(
                        IssueClass::policy(id),
                        Location::Backtrace(interp.local_command_backtrace()),
                        Interp::policy_warning_text(id),
                        true,
                    );
                }
                PolicyStatus::Old => {}
                PolicyStatus::New => mfile = BString::default(),
            }
        }
        if !mfile.is_empty() {
            fname = mfile;
        }
    }

    let base = cx.interp.current_source_dir_bytes();
    let abs = collapse_full_path(&fname, &base);
    if is_target_export(cx, &abs) {
        cx.interp.fatal_here(cat(&[
            b"The file\n  ", &abs,
            b"\nwas generated by the export() command.  It may not be used as the argument to the include() command.  Use ALIAS targets instead to refer to targets by alternative names.",
        ]));
        return Err(CmdError::Reported);
    }
    let kind = cx.interp.file_kind(&abs);
    let missing = kind.is_none();
    let is_dir = kind == Some(FileKind::Dir);
    if missing || is_dir {
        if let Some(var) = &result_var {
            cx.set_var(var, "NOTFOUND".into());
        }
        if optional {
            return Ok(Flow::Normal);
        }
        let what: &[u8] = if missing {
            b"could not find requested file:\n  "
        } else {
            b"requested file is a directory:\n  "
        };
        return Err(CmdError::Status(cat(&[what, &fname])));
    }

    let read = cx.interp.read_dependent_file(&abs, options);
    if let Some(var) = &result_var {
        let value = if read { abs.clone() } else { "NOTFOUND".into() };
        cx.set_var(var, value);
    }
    if !optional && !read && !cx.fatal_occurred() {
        return Err(CmdError::Status(cat(&[
            b"could not load requested file:\n  ",
            &fname,
        ])));
    }
    if read && cx.interp.unwinding_package {
        return Ok(Flow::Return { propagate: None });
    }
    Ok(Flow::Normal)
}

fn is_target_export(cx: &mut Cx<'_>, path: &[u8]) -> bool {
    let key = cat(&[b"_RCMAKE_TARGET_EXPORT_OUTPUT_", path]);
    cx.interp.note_unit_global_property(&key);
    cx.interp.project.global.props.get(&key).is_some()
}

fn cmd_include_guard(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    if args.len() > 1 {
        return Err(CmdError::Status(
            "given an invalid number of arguments. The command takes at most 1 argument.".into(),
        ));
    }
    #[derive(PartialEq)]
    enum Scope {
        Variable,
        Directory,
        Global,
    }
    let scope = match args.first().map(|a| a.value.as_slice()) {
        None => Scope::Variable,
        Some(b"DIRECTORY") => Scope::Directory,
        Some(b"GLOBAL") => Scope::Global,
        Some(other) => {
            return Err(CmdError::Status(cat(&[b"given an invalid scope: ", other])));
        }
    };
    let file = cx.current_list_file();
    let var = BString::from(format!(
        "__INCGUARD_{}__",
        rcmake_base::hash::HashAlgo::Md5.hex_digest(&file)
    ));
    let done = Ok(Flow::Return { propagate: None });
    match scope {
        Scope::Variable => {
            if cx.var_defined(&var) {
                return done;
            }
            cx.set_var(&var, "ON".into());
        }
        Scope::Directory => {
            let dir = cx.current_dir_id();
            let project = cx.project();
            if project
                .ancestors(dir)
                .any(|id| project.dir(id).props.get(&var).is_some())
            {
                return done;
            }
            cx.directory_props().set(var, "TRUE".into());
        }
        Scope::Global => {
            if cx.global().props.get(&var).is_some() {
                return done;
            }
            cx.global().props.set(var, "TRUE".into());
        }
    }
    Ok(Flow::Normal)
}

/// What `message()` does with its text.
enum Display {
    /// `cmMakefile::DisplayStatus`: `-- <text>` on stdout.
    Status,
    /// `CHECK_START`.
    CheckStart,
    /// `CHECK_PASS` / `CHECK_FAIL`.
    CheckResult(&'static str),
    /// An entry in the configure log.
    ConfigureLog,
    /// `NOTICE` and messages without a mode: raw text on stderr.
    Notice,
    /// Warnings and errors through the diagnostic engine.
    Diag {
        kind: MessageKind,
        effect: Effect,
        category: Option<(DiagCategory, DiagAction)>,
        fatal: bool,
    },
}

/// `IndentText` in `cmMessageCommand.cxx`.
fn indent_text(interp: &Interp, text: &[u8]) -> Vec<u8> {
    let mut parts = Vec::new();
    if let Some(v) = interp.lookup_var(b"CMAKE_MESSAGE_INDENT") {
        split_into(v, Empty::Drop, &mut parts);
    }
    let mut indent: Vec<u8> = parts.concat();
    let show = interp.show_log_context
        || interp
            .lookup_var(b"CMAKE_MESSAGE_CONTEXT_SHOW")
            .is_some_and(|v| rcmake_base::truth::is_on(v));
    if show {
        let mut ctx = Vec::new();
        if let Some(v) = interp.lookup_var(b"CMAKE_MESSAGE_CONTEXT") {
            split_into(v, Empty::Drop, &mut ctx);
        }
        if !ctx.is_empty() {
            let joined = ctx.join(&b'.');
            let mut prefix = cat(&[b"[", &joined, b"] "]).to_vec();
            prefix.extend_from_slice(&indent);
            indent = prefix;
        }
    }
    if indent.is_empty() {
        return text.to_vec();
    }
    let mut nl = vec![b'\n'];
    nl.extend_from_slice(&indent);
    let mut out = indent;
    out.extend_from_slice(&crate::util::replace_all(text, b"\n", &nl));
    out
}

fn display_status(interp: &Interp, text: &[u8]) {
    let mut out = b"-- ".to_vec();
    out.extend_from_slice(&indent_text(interp, text));
    out.push(b'\n');
    interp.config.host.write_out(Stream::Stdout, &out);
}

/// Display a diagnostic directly through the messenger (`DisplayMessage`), without
/// marking the current command as failed.
fn display_message(
    interp: &mut Interp,
    kind: MessageKind,
    effect: Effect,
    category: Option<(DiagCategory, DiagAction)>,
    body: BString,
) {
    let mut state = *interp.diag_top();
    if let Some((cat, action)) = category {
        state.set(cat, action, false);
    }
    let diag = Diagnostic {
        annotations: None,
        kind,
        effect,
        category: category.map(|(c, _)| c),
        policy: None,
        location: Location::Backtrace(interp.bt.clone()),
        body,
    };
    interp.emit(&diag, &state);
}

/// Map a diagnostic action to `(kind, effect, fatal)` for `AUTHOR_WARNING` and
/// `DEPRECATION`. Returns `None` for `IGNORE`.
fn category_display(
    action: DiagAction,
    warning: MessageKind,
    error: MessageKind,
) -> Option<(MessageKind, Effect, bool)> {
    match action {
        DiagAction::Ignore => None,
        DiagAction::Warn => Some((warning, Effect::None, false)),
        DiagAction::SendError => Some((error, Effect::SetError, false)),
        DiagAction::FatalError => Some((error, Effect::Fatal, true)),
    }
}

fn cmd_message(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let Some(first) = args.first() else {
        return Err(CmdError::Status(
            "called with incorrect number of arguments".into(),
        ));
    };
    let interp = &mut *cx.interp;
    let mut skip = 1;
    let (level, display) = match first.value.as_slice() {
        b"SEND_ERROR" => (
            LogLevel::Error,
            Display::Diag {
                kind: MessageKind::Error,
                effect: Effect::SetError,
                category: None,
                fatal: false,
            },
        ),
        b"FATAL_ERROR" => (
            LogLevel::Error,
            Display::Diag {
                kind: MessageKind::Error,
                effect: Effect::Fatal,
                category: None,
                fatal: true,
            },
        ),
        b"WARNING" => (
            LogLevel::Warning,
            Display::Diag {
                kind: MessageKind::Warning,
                effect: Effect::None,
                category: None,
                fatal: false,
            },
        ),
        b"AUTHOR_WARNING" => {
            let action = interp.diag_top().get(DiagCategory::Author);
            let Some((kind, effect, fatal)) =
                category_display(action, MessageKind::AuthorWarning, MessageKind::AuthorError)
            else {
                return Ok(Flow::Normal);
            };
            let level = if effect == Effect::None {
                LogLevel::Warning
            } else {
                LogLevel::Error
            };
            (
                level,
                Display::Diag {
                    kind,
                    effect,
                    category: Some((DiagCategory::Author, action)),
                    fatal,
                },
            )
        }
        b"DEPRECATION" => {
            let action = if interp.policy_status(PolicyId::new(218)) == PolicyStatus::New {
                interp.diag_top().get(DiagCategory::Deprecated)
            } else {
                interp.legacy_deprecation_action(true)
            };
            let Some((kind, effect, fatal)) = category_display(
                action,
                MessageKind::DeprecationWarning,
                MessageKind::DeprecationError,
            ) else {
                return Ok(Flow::Normal);
            };
            let level = if effect == Effect::None {
                LogLevel::Warning
            } else {
                LogLevel::Error
            };
            (
                level,
                Display::Diag {
                    kind,
                    effect,
                    category: Some((DiagCategory::Deprecated, action)),
                    fatal,
                },
            )
        }
        b"CHECK_START" => (LogLevel::Status, Display::CheckStart),
        b"CHECK_PASS" => (LogLevel::Status, Display::CheckResult("CHECK_PASS")),
        b"CHECK_FAIL" => (LogLevel::Status, Display::CheckResult("CHECK_FAIL")),
        b"CONFIGURE_LOG" => (LogLevel::Error, Display::ConfigureLog),
        b"STATUS" => (LogLevel::Status, Display::Status),
        b"VERBOSE" => (LogLevel::Verbose, Display::Status),
        b"DEBUG" => (LogLevel::Debug, Display::Status),
        b"TRACE" => (LogLevel::Trace, Display::Status),
        b"NOTICE" => (LogLevel::Notice, Display::Notice),
        _ => {
            skip = 0;
            (LogLevel::Notice, Display::Notice)
        }
    };

    if interp.log_level() < level {
        return Ok(Flow::Normal);
    }
    let text: Vec<u8> = args
        .iter()
        .skip(skip)
        .flat_map(|a| a.value.iter().copied())
        .collect();

    match display {
        Display::ConfigureLog => interp.log_configure_message(&text),
        Display::Status => display_status(interp, &text),
        Display::Notice => {
            let mut out = indent_text(interp, &text);
            out.push(b'\n');
            interp.config.host.write_out(Stream::Stderr, &out);
            if interp.has_debugger() {
                interp.debug_message(crate::debug::DebugMessageKind::Message, &text);
            }
        }
        Display::CheckStart => {
            display_status(interp, &text);
            interp.checks.push(BString::from(text));
        }
        Display::CheckResult(what) => match interp.checks.pop() {
            Some(top) => {
                let line = cat(&[&top, b" - ", &text]);
                display_status(interp, &line);
            }
            None => display_message(
                interp,
                MessageKind::AuthorWarning,
                Effect::None,
                Some((DiagCategory::Author, DiagAction::Warn)),
                cat(&[b"Ignored ", what.as_bytes(), b" without CHECK_START"]),
            ),
        },
        Display::Diag {
            kind,
            effect,
            category,
            fatal,
        } => {
            display_message(interp, kind, effect, category, BString::from(text));
            if fatal {
                interp.fatal = true;
            }
        }
    }
    Ok(Flow::Normal)
}

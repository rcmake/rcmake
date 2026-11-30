//! Tests for the shadow interpreter, continuations, and the probe call return hook.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rcmake_base::{BString, list};
use rcmake_expr::ExpandedArg;
use rcmake_host::{PureHost, Stream};

use super::*;
use crate::{CmdError, CmdFlags, CmdResult, Flow, RunMode};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FLAGS: CmdFlags = CmdFlags { scriptable: true };

/// `set(NAME VALUE... [PARENT_SCOPE])`.
fn set(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name, values @ ..] = args else {
        return Err(CmdError::status("Missing variable name."));
    };
    let (values, parent) = match values.split_last() {
        Some((last, rest)) if last.value == "PARENT_SCOPE" => (rest, true),
        _ => (values, false),
    };
    let value = list::join(values.iter().map(|arg| arg.value.as_slice()));
    if parent {
        cx.set_parent_scope(&name.value, Some(value));
    } else {
        cx.set_var(&name.value, value);
    }
    Ok(Flow::Normal)
}

/// `list(APPEND NAME ITEM...)`.
fn list_append(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [op, name, items @ ..] = args else {
        return Err(CmdError::status("Expected APPEND and a name."));
    };
    if op.value != "APPEND" {
        return Err(CmdError::status("Only APPEND is supported."));
    }
    let mut values: Vec<BString> = cx
        .var(&name.value)
        .filter(|value| !value.is_empty())
        .into_iter()
        .collect();
    values.extend(items.iter().map(|item| item.value.clone()));
    cx.set_var(
        &name.value,
        list::join(values.iter().map(|value| value.as_slice())),
    );
    Ok(Flow::Normal)
}

/// `try_compile(RESULT FLAG)`: a probe that always succeeds. In a dry run, it records
/// `FLAG|<value of FLAGS>` in the sink instead.
fn try_compile(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [result, flag] = args else {
        return Err(CmdError::status("Expected a result and a flag."));
    };
    if cx.is_dry_run() {
        let flags = cx.var(b"FLAGS").unwrap_or_default();
        let entry = format!(
            "{}|{}",
            String::from_utf8_lossy(&flag.value),
            String::from_utf8_lossy(&flags)
        );
        if let Some(planned) = cx.dry_run_data_mut::<Vec<String>>() {
            planned.push(entry);
        }
    }
    cx.note_probe();
    cx.set_var(&result.value, "1".into());
    Ok(Flow::Normal)
}

/// `add_library(...)`: a command that the shadow registry does not have.
fn add_library(_: &mut Cx<'_>, _: &[ExpandedArg]) -> CmdResult {
    Ok(Flow::Normal)
}

fn quiet(_: &mut Cx<'_>, _: &[ExpandedArg]) -> CmdResult {
    Ok(Flow::Normal)
}

/// `policy_new(NUMBER)`: set a policy to `NEW`.
fn policy_new(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [number] = args else {
        return Err(CmdError::status("Expected a policy number."));
    };
    let number = std::str::from_utf8(&number.value)
        .ok()
        .and_then(|text| text.parse::<u16>().ok())
        .ok_or_else(|| CmdError::status("Bad policy number."))?;
    cx.policies_mut()
        .set(
            rcmake_diag::PolicyId::new(number),
            rcmake_diag::PolicyStatus::New,
        )
        .map_err(|_| CmdError::status("Unknown policy."))?;
    Ok(Flow::Normal)
}

fn register(registry: &mut Registry) {
    registry.add("set", set, FLAGS);
    registry.add("policy_new", policy_new, FLAGS);
    registry.add("list", list_append, FLAGS);
    registry.add("try_compile", try_compile, FLAGS);
    registry.add("add_library", add_library, FLAGS);
}

fn shadow_registry() -> Arc<Registry> {
    let full = Interp::build_registry(register);
    let allow: &[&[u8]] = &[
        b"set",
        b"LIST",
        b"try_compile",
        b"break",
        b"continue",
        b"return",
    ];
    Arc::new(full.restricted(allow, &[(b"message", quiet)]))
}

fn config(host: &Arc<PureHost>) -> InterpConfig {
    InterpConfig::new(
        host.clone(),
        RunMode::Script,
        PathBuf::from("/share"),
        "/usr/local/bin/cmake",
        "/work",
    )
}

/// Foreground state that a dry run must not change.
#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    vars: Vec<(BString, BString)>,
    cache: Vec<(BString, BString)>,
    write_seq: u64,
    configure_log: Vec<u8>,
    stderr: Vec<u8>,
    stdout: Vec<u8>,
    checks: Vec<BString>,
    probe_epoch: u64,
    steps: u64,
    fatal: bool,
    errors: bool,
    commands: usize,
    targets: usize,
    frames: (usize, usize, usize),
}

fn fingerprint(cx: &Cx<'_>, host: &PureHost) -> Fingerprint {
    let interp = &*cx.interp;
    Fingerprint {
        vars: interp
            .vars
            .visible_in(interp.vars.depth())
            .into_iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        cache: interp
            .project
            .cache
            .iter()
            .map(|(name, entry)| (name.clone(), entry.value.clone()))
            .collect(),
        write_seq: interp.write_seq,
        configure_log: interp.configure_log.clone(),
        stderr: host.stream_bytes(Stream::Stderr).to_vec(),
        stdout: host.stream_bytes(Stream::Stdout).to_vec(),
        checks: interp.checks.clone(),
        probe_epoch: interp.probe_epoch,
        steps: interp.steps,
        fatal: interp.fatal,
        errors: interp.engine.error_occurred(),
        commands: interp.scripted.len(),
        targets: interp.project.targets().count(),
        frames: (
            interp.call_frames.len(),
            interp.flow_frames.len(),
            interp.foreach_frames.len(),
        ),
    }
}

/// One hook call.
#[derive(Debug)]
struct Event {
    callee: String,
    planned: Vec<String>,
    stop: DryRunStop,
    unchanged: bool,
}

/// A hook that runs the continuation in a shadow and records the planned probes.
struct Recorder {
    host: Arc<PureHost>,
    registry: Arc<Registry>,
    budget: DryRunBudget,
    max_value_bytes: usize,
    reenter: bool,
    events: Mutex<Vec<Event>>,
}

impl Recorder {
    fn new(host: &Arc<PureHost>) -> Self {
        Self {
            host: host.clone(),
            registry: shadow_registry(),
            budget: DryRunBudget::default(),
            max_value_bytes: rcmake_base::Limits::default().max_value_bytes,
            reenter: false,
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }
}

impl ProbeCallReturnHook for Recorder {
    fn probe_call_returned(&self, cx: &mut Cx<'_>, frame: &CallSiteFrame) {
        let callee = frame
            .command()
            .map(|cmd| String::from_utf8_lossy(&cmd.name).into_owned())
            .unwrap_or_default();
        let before = fingerprint(cx, &self.host);
        let continuation = cx.continuation_after(frame).unwrap_or_default();
        let Some(seed) = cx.dry_run_seed(8 << 20, 4 << 20) else {
            return;
        };
        let mut session = DryRunSession::new();
        session.set_sink(Vec::<String>::new());
        let mut config = config(&self.host);
        config.limits.max_value_bytes = self.max_value_bytes;
        let mut outcome = Interp::run_dry(
            config,
            Arc::clone(&self.registry),
            seed,
            &continuation,
            &self.budget,
            session,
        );
        let planned = outcome.take_sink::<Vec<String>>().unwrap_or_default();
        let unchanged = fingerprint(cx, &self.host) == before;
        if self.reenter {
            let _ = cx.eval_code(b"check_one(reentered)");
        }
        if let Ok(mut events) = self.events.lock() {
            events.push(Event {
                callee,
                planned,
                stop: outcome.stop,
                unchanged,
            });
        }
    }
}

/// Run `script` in the foreground with `recorder` as the hook. Return the events.
fn run(
    recorder: Recorder,
    script: &str,
) -> Result<(Vec<Event>, Interp), Box<dyn std::error::Error>> {
    let host = recorder.host.clone();
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(recorder);
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    let outcome = interp.run_script(&PathBuf::from("/work/script.cmake"));
    assert_eq!(
        outcome.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&host.stream_bytes(Stream::Stderr))
    );
    Ok((recorder.events(), interp))
}

fn planned(events: &[Event]) -> Vec<(&str, Vec<&str>)> {
    events
        .iter()
        .map(|event| {
            (
                event.callee.as_str(),
                event.planned.iter().map(String::as_str).collect(),
            )
        })
        .collect()
}

const CHECK_ONE: &str = "function(check_one f)\n  try_compile(R ${f})\nendfunction()\n";

#[test]
fn chained_macro_wrappers_accumulate_flags_in_the_shadow() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = "macro(check flag)\n  try_compile(HAVE ${flag})\n  if(HAVE)\n    \
                  list(APPEND FLAGS ${flag})\n  endif()\nendmacro()\nmacro(check_all)\n  \
                  check(-a)\n  check(-b)\n  check(-c)\nendmacro()\ncheck_all()\nset(DONE 1)\n";
    let (events, interp) = run(Recorder::new(&host), script)?;
    assert_eq!(
        planned(&events),
        [
            ("check", vec!["-b|-a", "-c|-a;-b"]),
            ("check", vec!["-c|-a;-b"]),
            ("check", vec![]),
            ("check_all", vec![]),
        ]
    );
    assert!(
        events
            .iter()
            .all(|event| event.stop == DryRunStop::Finished)
    );
    assert!(events.iter().all(|event| event.unchanged));
    // The foreground result does not depend on the shadow.
    assert_eq!(
        interp.vars.get(b"FLAGS").map(|v| v.to_vec()),
        Some(b"-a;-b;-c".to_vec())
    );
    assert_eq!(interp.probe_epoch, 3);
    Ok(())
}

#[test]
fn a_foreach_inside_a_macro_continues_with_its_remaining_iterations() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}macro(probe_each)\n  foreach(f IN ITEMS x y z)\n    check_one(${{f}})\n  \
         endforeach()\n  check_one(after)\nendmacro()\nprobe_each()\ncheck_one(last)\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    assert_eq!(
        planned(&events).first(),
        Some(&("check_one", vec!["y|", "z|", "after|", "last|"]))
    );
    assert_eq!(
        planned(&events).get(2),
        Some(&("check_one", vec!["after|", "last|"]))
    );
    Ok(())
}

#[test]
fn continuations_cross_nested_ifs_and_nested_loops() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}foreach(a IN ITEMS 1 2)\n  foreach(b RANGE 3 4)\n    if(1)\n      if(1)\n        \
         check_one(${{a}}${{b}})\n      endif()\n      check_one(${{a}}${{b}}-tail)\n    \
         endif()\n  endforeach()\nendforeach()\ncheck_one(end)\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    assert_eq!(
        planned(&events).first(),
        Some(&(
            "check_one",
            vec![
                "13-tail|", "14|", "14-tail|", "23|", "23-tail|", "24|", "24-tail|", "end|"
            ]
        ))
    );
    assert!(events.iter().all(|event| event.unchanged));
    Ok(())
}

#[test]
fn break_and_continue_in_the_continuation_follow_the_enclosing_loops() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}foreach(a IN ITEMS 1 2 3)\n  check_one(${{a}})\n  if(a STREQUAL 1)\n    \
         continue()\n  endif()\n  break()\nendforeach()\nset(i 0)\nwhile(i STREQUAL 0)\n  \
         set(i 1)\n  check_one(w)\nendwhile()\ncheck_one(end)\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    let planned = planned(&events);
    // After `1`, `continue()` runs `2`, which breaks the loop.
    assert_eq!(
        planned.first(),
        Some(&("check_one", vec!["2|", "w|", "end|"]))
    );
    // In the `while` body, the loop condition is checked again.
    assert_eq!(planned.get(2), Some(&("check_one", vec!["end|"])));
    Ok(())
}

#[test]
fn parent_scope_works_inside_shadow_functions() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}function(setp out)\n  set(${{out}} v PARENT_SCOPE)\nendfunction()\n\
         check_one(first)\nsetp(X)\ncheck_one(${{X}})\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    assert_eq!(planned(&events).first(), Some(&("check_one", vec!["v|"])));
    Ok(())
}

#[test]
fn the_shadow_stops_at_unsupported_commands_and_budgets() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}check_one(a)\ncheck_one(mid)\nadd_library(foo STATIC foo.c)\ncheck_one(b)\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    let first = events.first().ok_or("missing event")?;
    assert_eq!(first.planned, ["mid|"]);
    assert_eq!(first.stop, DryRunStop::Unsupported("add_library".into()));
    assert!(
        first.unchanged,
        "the shadow must not report the unknown command"
    );

    // An endless loop uses all steps.
    let host = Arc::new(PureHost::default());
    let mut recorder = Recorder::new(&host);
    recorder.budget.steps = 200;
    let script = format!("{CHECK_ONE}check_one(a)\nwhile(1)\n  set(X 1)\nendwhile()\n");
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(recorder);
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    // The foreground loop does not end either, so it runs with its own step budget.
    let mut services = crate::Services::clone(&interp.config.services);
    services.step_budget = Some(1000);
    interp.config.services = Arc::new(services);
    let _ = interp.run_script(&PathBuf::from("/work/script.cmake"));
    let events = recorder.events();
    let first = events.first().ok_or("missing event")?;
    assert_eq!(first.stop, DryRunStop::Budget);
    assert!(first.unchanged);

    // A growing value uses the live variable budget.
    let host = Arc::new(PureHost::default());
    let mut recorder = Recorder::new(&host);
    recorder.budget.live_bytes = 1 << 20;
    recorder.max_value_bytes = 64 << 20;
    let script = format!(
        "{CHECK_ONE}set(X 0123456789abcdef)\ncheck_one(a)\nforeach(i RANGE 40)\n  \
         set(X ${{X}}${{X}})\nendforeach()\n"
    );
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(recorder);
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    let _ = interp.run_script(&PathBuf::from("/work/script.cmake"));
    let events = recorder.events();
    assert_eq!(
        events.first().map(|event| &event.stop),
        Some(&DryRunStop::Budget)
    );
    Ok(())
}

#[test]
fn the_hook_fires_only_after_probes_and_never_recursively() -> TestResult {
    let host = Arc::new(PureHost::default());
    let mut recorder = Recorder::new(&host);
    recorder.reenter = true;
    let script = format!(
        "{CHECK_ONE}function(plain)\n  set(Y 1)\nendfunction()\nfunction(wrapper)\n  plain()\n  \
         check_one(w)\nendfunction()\nplain()\nwrapper()\n"
    );
    let (events, interp) = run(recorder, &script)?;
    // `plain()` ran no probe. The re-entered call inside the hook runs no hook.
    let callees: Vec<_> = events.iter().map(|event| event.callee.as_str()).collect();
    assert_eq!(callees, ["check_one", "wrapper"]);
    // Two foreground probes and one from each re-entered hook call.
    assert_eq!(interp.probe_epoch, 3);
    assert!(!interp.in_probe_hook);

    // A shadow interpreter counts no probes and runs no hook.
    let host = Arc::new(PureHost::default());
    let recorder = Arc::new(Recorder::new(&host));
    let mut shadow = Interp::new(config(&host), register);
    shadow.dry_run = Some(Box::new(DryRunState {
        unsupported: None,
        budget_hit: false,
        sink: None,
    }));
    shadow.set_probe_call_return_hook(Some(recorder.clone()));
    let script = format!("{CHECK_ONE}check_one(a)\n");
    assert!(shadow.eval_code(script.as_bytes()).is_ok());
    assert_eq!(shadow.probe_epoch, 0);
    assert!(recorder.events().is_empty());
    Ok(())
}

#[test]
fn a_dry_run_leaves_the_foreground_unchanged() -> TestResult {
    let host = Arc::new(PureHost::default());
    // The continuation writes variables, runs more probes, and reaches a command that
    // the shadow does not have.
    let script = format!(
        "{CHECK_ONE}set(FLAGS -x)\nforeach(f IN ITEMS a b c)\n  check_one(${{f}})\n  \
         list(APPEND FLAGS -${{f}})\n  message(STATUS hidden)\nendforeach()\n\
         undefined_command()\n"
    );
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(Recorder::new(&host));
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    let _ = interp.run_script(&PathBuf::from("/work/script.cmake"));
    let events = recorder.events();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|event| event.unchanged), "{events:?}");
    let first = events.first().ok_or("missing event")?;
    assert_eq!(first.planned, ["b|-x;-a", "c|-x;-a;-b"]);
    assert_eq!(
        first.stop,
        DryRunStop::Unsupported("undefined_command".into())
    );
    // The foreground reports its own errors once.
    let stderr = String::from_utf8_lossy(&host.stream_bytes(Stream::Stderr)).into_owned();
    assert_eq!(
        stderr.matches("Unknown CMake command").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&host.stream_bytes(Stream::Stdout))
            .matches("hidden")
            .count(),
        3
    );

    // A command that fails stops the shadow (a script stops at the first error).
    let host = Arc::new(PureHost::default());
    let script = format!("{CHECK_ONE}check_one(a)\ncheck_one(b)\nlist(BAD)\ncheck_one(c)\n");
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(Recorder::new(&host));
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    let _ = interp.run_script(&PathBuf::from("/work/script.cmake"));
    let events = recorder.events();
    let first = events.first().ok_or("missing event")?;
    assert_eq!(
        (first.planned.as_slice(), &first.stop),
        (&["b|".to_owned()][..], &DryRunStop::Error)
    );
    assert!(events.iter().all(|event| event.unchanged), "{events:?}");
    Ok(())
}

#[test]
fn may_reach_probe_scans_the_next_commands() -> TestResult {
    let host = Arc::new(PureHost::default());
    let mut interp = Interp::new(config(&host), register);
    let cx = interp.cx();
    let code = |text: &str| -> Result<Continuation, Box<dyn std::error::Error>> {
        let kind = rcmake_diag::source::SourceKind::File;
        let id = rcmake_diag::SourceMap::default()
            .add("x.cmake".into(), kind, Arc::from(text.as_bytes()))
            .ok_or("no source id")?;
        let parsed = crate::code::ParsedSource::parse(
            text.as_bytes(),
            id,
            kind,
            &rcmake_base::Limits::default(),
        );
        let code = parsed.code.map_err(|error| format!("{error:?}"))?;
        let mut out = Continuation::default();
        out.push_commands(&code, 0, usize::MAX);
        Ok(out)
    };
    assert!(!code("set(A 1)\nlist(APPEND A 2)\n")?.may_reach_probe(&cx));
    assert!(code("set(A 1)\ntry_compile(R x)\n")?.may_reach_probe(&cx));
    assert!(code("include(CheckCSourceCompiles)\n")?.may_reach_probe(&cx));
    assert!(code("not_defined_yet()\n")?.may_reach_probe(&cx));
    assert!(code("function(f)\nendfunction()\nf()\n")?.may_reach_probe(&cx));
    let far = format!("{}try_compile(R x)\n", "set(A 1)\n".repeat(70));
    assert!(!code(&far)?.may_reach_probe(&cx));
    Ok(())
}

#[test]
fn restricted_registries_keep_only_allowed_commands() {
    let full = Interp::build_registry(register);
    let restricted = full.restricted(&[b"SET", b"missing"], &[(b"message", quiet)]);
    let names: Vec<_> = restricted.names().cloned().collect();
    assert_eq!(names, [BString::from("message"), BString::from("set")]);
    assert!(restricted.get(b"Set").is_some());
    assert!(restricted.get(b"add_library").is_none());
}

#[test]
fn restricted_registries_dedupe_guards_and_take_expanded_override_arguments() {
    fn guard(_: &mut Cx<'_>, _: &[ExpandedArg]) -> Result<(), CmdError> {
        Ok(())
    }
    let mut full = Registry::default();
    register(&mut full);
    full.add_raw("message", quiet, FLAGS);
    full.guard("set", guard);
    let restricted = full.restricted(&[b"set", b"SET", b"Set"], &[(b"message", quiet)]);
    assert_eq!(restricted.guards.len(), 1);
    // The override replaces a raw command, so it takes expanded arguments.
    assert!(full.takes_raw_args(b"message"));
    assert!(!restricted.takes_raw_args(b"message"));
}

#[test]
fn the_recursion_budget_caps_a_large_seed_recursion_depth() -> TestResult {
    let host = Arc::new(PureHost::default());
    let mut interp = Interp::new(config(&host), register);
    let script = "set(CMAKE_MAXIMUM_RECURSION_DEPTH 10000)\n\
                  function(rec)\n  try_compile(R deeper)\n  rec()\nendfunction()\n";
    assert!(interp.eval_code(script.as_bytes()).is_ok());
    let seed = interp
        .cx()
        .dry_run_seed(8 << 20, 4 << 20)
        .ok_or("no seed")?;
    assert!(
        seed.vars()
            .iter()
            .any(|(name, value)| name == "CMAKE_MAXIMUM_RECURSION_DEPTH" && value == "10000")
    );
    let kind = rcmake_diag::source::SourceKind::File;
    let text = b"rec()\n";
    let id = rcmake_diag::SourceMap::default()
        .add("x.cmake".into(), kind, Arc::from(&text[..]))
        .ok_or("no source id")?;
    let parsed = crate::code::ParsedSource::parse(text, id, kind, &rcmake_base::Limits::default());
    let code = parsed.code.map_err(|error| format!("{error:?}"))?;
    let mut continuation = Continuation::default();
    continuation.push_commands(&code, 0, usize::MAX);
    // Enough steps for far more than 16 nested calls, but not enough for a native
    // stack overflow if the cap is missing.
    let budget = DryRunBudget {
        steps: 400,
        recursion: 16,
        ..DryRunBudget::default()
    };
    let mut session = DryRunSession::new();
    session.set_sink(Vec::<String>::new());
    let mut outcome = Interp::run_dry(
        config(&host),
        shadow_registry(),
        seed,
        &continuation,
        &budget,
        session,
    );
    let planned = outcome.take_sink::<Vec<String>>().unwrap_or_default();
    assert_eq!(outcome.stop, DryRunStop::Budget);
    assert!(!planned.is_empty());
    assert!(planned.len() <= 16, "{} nested calls", planned.len());
    Ok(())
}

#[test]
fn a_macro_that_ends_with_flow_control_runs_no_return_hook() -> TestResult {
    let host = Arc::new(PureHost::default());
    let script = format!(
        "{CHECK_ONE}macro(m_return)\n  try_compile(R r)\n  return()\nendmacro()\n\
         macro(m_break)\n  try_compile(R b)\n  break()\nendmacro()\n\
         macro(m_continue)\n  try_compile(R c)\n  continue()\nendmacro()\n\
         macro(m_plain)\n  try_compile(R p)\nendmacro()\n\
         function(f)\n  m_return()\n  set(UNREACHED 1)\nendfunction()\nf()\n\
         foreach(i IN ITEMS 1 2)\n  m_break()\nendforeach()\n\
         foreach(i IN ITEMS 1 2)\n  m_continue()\nendforeach()\nm_plain()\n"
    );
    let (events, _) = run(Recorder::new(&host), &script)?;
    let callees: Vec<_> = events.iter().map(|event| event.callee.as_str()).collect();
    // `f()` returns normally after its probe. The macros that end with `return()`,
    // `break()`, or `continue()` run no hook; the plain macro does.
    assert_eq!(callees, ["f", "m_plain"]);
    Ok(())
}

#[test]
fn a_seed_holds_the_targets_that_if_target_finds() -> TestResult {
    let host = Arc::new(PureHost::default());
    let mut interp = Interp::new(config(&host), register);
    let target = |name: &str, origin: TargetOrigin, dir: DirId| {
        Target::new(
            name.into(),
            TargetKind::InterfaceLibrary,
            origin,
            dir,
            Backtrace::default(),
            PolicyMap::default(),
        )
    };
    let local = TargetOrigin::Imported(rcmake_model::ImportedVisibility::Local);
    let project = &mut interp.project;
    project.add_target(target("real", TargetOrigin::Normal, DirId::ROOT))?;
    let imported = project.add_target(target("local_imported", local, DirId::ROOT))?;
    project.add_alias(DirId::ROOT, "local_alias".into(), imported)?;
    let sibling = project.add_directory(
        DirId::ROOT,
        "/src/sib".into(),
        "/bin/sib".into(),
        Backtrace::default(),
    )?;
    project.add_target(target("sibling_imported", local, sibling))?;
    let seed = interp
        .cx()
        .dry_run_seed(8 << 20, 4 << 20)
        .ok_or("no seed")?;
    let names: Vec<_> = seed.targets().iter().cloned().collect();
    assert_eq!(
        names,
        [
            BString::from("local_alias"),
            BString::from("local_imported"),
            BString::from("real"),
        ]
    );
    // The same names that `if(TARGET)` finds from the current directory.
    let visible = |name: &[u8]| interp.project.find_target(DirId::ROOT, name).is_some();
    assert!(names.iter().all(|name| visible(name)));
    assert!(!visible(b"sibling_imported"));
    Ok(())
}

#[test]
fn the_rest_of_a_foreach_restores_its_loop_variable() -> TestResult {
    // `after-<f>` shows the value after the loop, and `defined` shows `if(DEFINED f)`.
    let tail = "foreach(f IN ITEMS a b c)\n  check_one(${f})\n  if(f STREQUAL b)\n    \
                break()\n  endif()\nendforeach()\ntry_compile(R after-${f})\n\
                if(DEFINED f)\n  try_compile(R defined)\nendif()\n";
    let cases = [
        // `CMP0124` NEW: an unset loop variable is unset again after the loop.
        ("policy_new(124)\n", vec!["b|", "after-|"]),
        // `CMP0124` OLD: the variable is defined and empty after the loop.
        ("", vec!["b|", "after-|", "defined|"]),
        // A variable bound before the loop gets its value again.
        (
            "policy_new(124)\nset(f outer)\n",
            vec!["b|", "after-outer|", "defined|"],
        ),
    ];
    for (head, expected) in cases {
        let host = Arc::new(PureHost::default());
        let script = format!("{head}{CHECK_ONE}{tail}");
        let (events, _) = run(Recorder::new(&host), &script)?;
        let first = events.first().ok_or("missing event")?;
        assert_eq!(first.planned, expected, "{head}");
        assert_eq!(first.stop, DryRunStop::Finished, "{head}");
    }
    Ok(())
}

#[test]
fn zip_lists_with_many_unset_slots_use_the_iteration_byte_budget() -> TestResult {
    // One long list and many empty lists: each iteration binds many unset slots.
    let host = Arc::new(PureHost::default());
    let empty_lists: String = (0..64).map(|n| format!(" e{n}")).collect();
    let script = format!(
        "{CHECK_ONE}set(long {items})\nforeach(v{empty_lists} IN ZIP_LISTS long{empty_lists})\n  \
         check_one(x)\nendforeach()\n",
        items = vec!["i"; 2000].join(";")
    );
    host.seed_file(&PathBuf::from("/work/script.cmake"), script.as_bytes())?;
    let recorder = Arc::new(Recorder::new(&host));
    let mut interp = Interp::new(config(&host), register);
    interp.set_probe_call_return_hook(Some(recorder.clone()));
    let _ = interp.run_script(&PathBuf::from("/work/script.cmake"));
    let events = recorder.events();
    let first = events.first().ok_or("missing event")?;
    // 65 slots of `Option<BString>` per iteration: the remaining 1999 iterations
    // need more than `MAX_ITERATION_BYTES`, so the shadow stops early.
    let slot = std::mem::size_of::<Option<BString>>();
    let per_iteration = 65 * slot + 1;
    let fits = MAX_ITERATION_BYTES / per_iteration;
    assert!(fits < 1999);
    assert_eq!(first.planned.len(), fits);
    Ok(())
}

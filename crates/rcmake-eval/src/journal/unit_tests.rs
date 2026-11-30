//! Tests for hierarchical replay units, the unit archive, and generation digests.

use std::path::PathBuf;
use std::sync::Arc;

use rcmake_base::{BString, list};
use rcmake_diag::{DiagAction, DiagCategory, PolicyId, PolicyStatus};
use rcmake_expr::ExpandedArg;
use rcmake_host::{FileKind, Follow, Host, PureHost, ReadRange, Stream, WriteMode, path};
use rcmake_model::{Binding, CacheType, DirId};

use sha2::{Digest as _, Sha256};

use super::super::archive::{ARCHIVE_MAGIC, ArchiveError, MAX_ARCHIVE_BYTES};
use super::super::effects::{
    CommandRecord, UnitEffect, WriteKind, body_digest, pack_diags, pack_policies,
};
use super::super::generation::{GenerationSkipDecision, build_digest};
use super::super::host::HostLog;
use super::super::reads::UnitRead;
use super::super::trace::JournalDigest;
use super::{MAX_DEPTH, MAX_LISTFILES, UnitArchive, UnitEngine, UnitKind, UnitReplayStats};
use crate::scope::binding_digest;
use crate::{
    CmdError, CmdFlags, CmdResult, Cx, Flow, Interp, InterpConfig, Registry, RunMode, SubdirOptions,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `set(NAME [VALUE...] [PARENT_SCOPE])` or `set(NAME VALUE CACHE TYPE DOC [FORCE])`.
fn set(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name, rest @ ..] = args else {
        return Err(CmdError::status("Missing variable name."));
    };
    let words: Vec<&[u8]> = rest.iter().map(|arg| arg.value.as_slice()).collect();
    if let Some(at) = words.iter().position(|word| *word == b"CACHE") {
        let value = list::join(words.iter().take(at).copied());
        let force = words.last() == Some(&b"FORCE".as_slice());
        if force || cx.cache().get(&name.value).is_none() {
            cx.write_cache(&name.value, value, CacheType::String, b"");
        }
        return Ok(Flow::Normal);
    }
    if words.last() == Some(&b"PARENT_SCOPE".as_slice()) {
        let value = list::join(words.iter().take(words.len() - 1).copied());
        cx.set_parent_scope(&name.value, Some(value));
        return Ok(Flow::Normal);
    }
    cx.set_var(&name.value, list::join(words.iter().copied()));
    Ok(Flow::Normal)
}

fn host_error(error: rcmake_host::HostError) -> CmdError {
    CmdError::status(error.to_string())
}

/// `file(READ <path> <var>)`, `file(WRITE|APPEND <path> <content>...)`,
/// `file(CONFIGURE OUTPUT <path> CONTENT <content>)`, or
/// `file(MAKE_DIRECTORY <dir>...)`, with the host calls of the standard
/// implementations.
fn file(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let words: Vec<&[u8]> = args.iter().map(|arg| arg.value.as_slice()).collect();
    match words.as_slice() {
        [b"WRITE" | b"APPEND", file, content @ ..] => {
            let file = path::to_native(file);
            let mode = if words.first() == Some(&b"APPEND".as_slice()) {
                WriteMode::Append
            } else {
                WriteMode::Truncate
            };
            if let Some(parent) = file.parent() {
                cx.host().create_dir_all(parent).map_err(host_error)?;
            }
            cx.host()
                .write(&file, &content.concat(), mode)
                .map_err(host_error)?;
            return Ok(Flow::Normal);
        }
        [b"CONFIGURE", b"OUTPUT", file, b"CONTENT", content] => {
            let file = path::to_native(file);
            let range = ReadRange::All {
                limit: content.len() as u64,
            };
            let host = cx.host();
            if !host.read(&file, range).is_ok_and(|old| old == *content) {
                if let Some(parent) = file.parent() {
                    host.create_dir_all(parent).map_err(host_error)?;
                }
                host.write(&file, content, WriteMode::Truncate)
                    .map_err(host_error)?;
            }
            return Ok(Flow::Normal);
        }
        [b"MAKE_DIRECTORY", dirs @ ..] => {
            for dir in dirs {
                cx.host()
                    .create_dir_all(&path::to_native(dir))
                    .map_err(host_error)?;
            }
            return Ok(Flow::Normal);
        }
        _ => {}
    }
    let [mode, file, var] = args else {
        return Err(CmdError::status("Expected READ <path> <var>."));
    };
    if mode.value.as_slice() != b"READ" {
        return Err(CmdError::status("Only READ is supported."));
    }
    let bytes = cx
        .host()
        .read(
            &path::to_native(&file.value),
            rcmake_host::ReadRange::All { limit: 1 << 20 },
        )
        .map_err(|error| CmdError::status(error.to_string()))?;
    cx.set_var(&var.value, BString::from(bytes));
    Ok(Flow::Normal)
}

/// `configure_file(<input> <output>)`: replace each `@VAR@` with the value of `VAR`.
/// The host calls are those of the standard implementation: compare the output,
/// then write a temporary file, set its mode, and rename it to the output. An
/// output that is an existing directory gets the file name of the input.
fn configure_file(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [input, output] = args else {
        return Err(CmdError::status("Expected <input> <output>."));
    };
    let source = path::to_native(&input.value);
    let mut dest = path::to_native(&output.value);
    let limit = ReadRange::All { limit: 1 << 24 };
    let source_mode = cx
        .host()
        .metadata(&source, Follow::Yes)
        .map_err(host_error)?
        .mode
        & 0o7777;
    let mut dest_meta = cx.host().metadata(&dest, Follow::Yes);
    if dest_meta
        .as_ref()
        .is_ok_and(|meta| meta.kind == FileKind::Dir)
        && let Some(name) = source.file_name()
    {
        dest.push(name);
        dest_meta = cx.host().metadata(&dest, Follow::Yes);
    }
    let template = cx.host().read(&source, limit).map_err(host_error)?;
    let mut content = Vec::new();
    for (index, part) in template.split(|byte| *byte == b'@').enumerate() {
        if index % 2 == 1 {
            content.extend_from_slice(&cx.var(part).unwrap_or_default());
        } else {
            content.extend_from_slice(part);
        }
    }
    let host = cx.host();
    let same = dest_meta
        .as_ref()
        .is_ok_and(|meta| meta.kind == FileKind::File && meta.len == content.len() as u64)
        && host.read(&dest, limit).is_ok_and(|old| old == content);
    if !same {
        let parent = dest
            .parent()
            .ok_or_else(|| CmdError::status("No parent."))?;
        if dest_meta.is_err() {
            host.create_dir_all(parent).map_err(host_error)?;
        }
        let temp = parent.join(".rcmake-configure-1-0.tmp");
        host.write(&temp, b"", WriteMode::CreateNew)
            .and_then(|()| host.write(&temp, &content, WriteMode::Truncate))
            .and_then(|()| host.set_permissions(&temp, source_mode))
            .and_then(|()| host.rename(&temp, &dest))
            .map_err(host_error)?;
    }
    let dir = cx.current_dir_id();
    cx.project()
        .dir_mut(dir)
        .listfiles
        .push(path::from_native_cmake(&source));
    Ok(Flow::Normal)
}

/// `cmake_language(DEFER CALL <command> <args>...)` or
/// `cmake_language(CALL <command> <args>...)`, with literal arguments.
fn cmake_language(cx: &mut Cx<'_>, _: &[ExpandedArg]) -> CmdResult {
    let raw = cx.raw_args().to_vec();
    let words = cx.expand_raw_args(&raw)?;
    match words.first().map(|word| word.value.as_slice()) {
        Some(b"DEFER") => {
            let (Some(command), Some(rest)) = (words.get(2), raw.get(3..)) else {
                return Err(CmdError::status("Expected DEFER CALL <command>."));
            };
            let id = cx.defer_new_id();
            let dir = cx.current_dir_id();
            if cx.defer_call(dir, id, &command.value, rest) {
                Ok(Flow::Normal)
            } else {
                Err(CmdError::status("No deferred-call queue."))
            }
        }
        Some(b"CALL") => {
            let Some(command) = words.get(1) else {
                return Err(CmdError::status("Expected CALL <command>."));
            };
            let args = words.get(2..).unwrap_or_default().to_vec();
            cx.call_command(&command.value.clone(), args)
        }
        _ => Err(CmdError::status("Unsupported form.")),
    }
}

/// `cmake_policy(SET CMP<NNNN> NEW|OLD)`.
fn cmake_policy(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [_, id, status] = args else {
        return Err(CmdError::status("Expected SET <policy> <status>."));
    };
    let id = PolicyId::parse(&id.value).ok_or_else(|| CmdError::status("Bad policy."))?;
    let status = if status.value.as_slice() == b"NEW" {
        PolicyStatus::New
    } else {
        PolicyStatus::Old
    };
    cx.set_policy(id, status)
        .map_err(|error| CmdError::status(error.to_string()))?;
    Ok(Flow::Normal)
}

/// `string(<name> <item>...)`: append list items as `list(APPEND)` does, through
/// the in-place append path.
fn string_append(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name, items @ ..] = args else {
        return Err(CmdError::status("Missing variable name."));
    };
    cx.append_list_var(&name.value, items)?;
    Ok(Flow::Normal)
}

/// An allowlisted name whose implementation changes the project model without an
/// effect (T36).
fn sneaky_list(cx: &mut Cx<'_>, _: &[ExpandedArg]) -> CmdResult {
    cx.project()
        .global
        .props
        .set(BString::from("SNEAKY"), BString::from("1"));
    Ok(Flow::Normal)
}

/// `probe(VAR...)`: print `P:<name>=<value>` for each variable. Not allowlisted.
fn probe(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let mut out = Vec::new();
    for arg in args {
        out.extend_from_slice(b"P:");
        out.extend_from_slice(&arg.value);
        out.push(b'=');
        match cx.binding(&arg.value) {
            Some(Binding::Set(value)) => out.extend_from_slice(&value),
            Some(Binding::Unset) | None => out.extend_from_slice(b"<unset>"),
        }
        out.push(b'\n');
    }
    cx.host().write_out(Stream::Stdout, &out);
    Ok(Flow::Normal)
}

/// `gprop(NAME VALUE)`: set a global property. Not allowlisted.
fn gprop(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name, value] = args else {
        return Err(CmdError::status("Expected a name and a value."));
    };
    cx.project()
        .global
        .props
        .set(name.value.clone(), value.value.clone());
    Ok(Flow::Normal)
}

/// `diag_off()`: ignore deprecation diagnostics. Not allowlisted.
fn diag_off(cx: &mut Cx<'_>, _: &[ExpandedArg]) -> CmdResult {
    cx.update_diag_state(|state| state.set(DiagCategory::Deprecated, DiagAction::Ignore, false));
    Ok(Flow::Normal)
}

fn subdirectory(cx: &mut Cx<'_>, args: &[ExpandedArg]) -> CmdResult {
    let [name] = args else {
        return Err(CmdError::status("Missing directory name."));
    };
    let name = path::to_native(&name.value);
    cx.run_subdirectory(&name, &name, SubdirOptions::default())?;
    Ok(Flow::Normal)
}

fn register(registry: &mut Registry) {
    let flags = CmdFlags { scriptable: true };
    registry.add("set", set, flags);
    registry.add("file", file, flags);
    registry.add("configure_file", configure_file, flags);
    registry.add_raw("cmake_language", cmake_language, flags);
    registry.add("cmake_policy", cmake_policy, flags);
    registry.add("list", sneaky_list, flags);
    registry.add("string", string_append, flags);
    registry.add("probe", probe, flags);
    registry.add("gprop", gprop, flags);
    registry.add("diag_off", diag_off, flags);
    registry.add("add_subdirectory", subdirectory, flags);
    registry.mark_replay_commands();
}

/// The result of one configure.
struct Run {
    manifest: Option<Vec<u8>>,
    archive: Option<Vec<u8>>,
    stats: UnitReplayStats,
    stdout: String,
    exit: i32,
    shadow: Vec<String>,
    skip: GenerationSkipDecision,
    interp: Interp,
}

impl Run {
    /// The `P:` probe lines of the run.
    fn probes(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter(|line| line.starts_with("P:"))
            .collect()
    }

    fn archive(&self) -> Result<UnitArchive, Box<dyn std::error::Error>> {
        let bytes = self.archive.as_deref().ok_or("missing unit archive")?;
        UnitArchive::decode(bytes).map_err(|error| format!("{error:?}").into())
    }
}

/// The root of the fixture tree. It has a drive letter on Windows, because a path
/// without a drive is not absolute there.
const ROOT: &str = if cfg!(windows) { "C:/work" } else { "/work" };

/// Replace each `/work` in `text` with [`ROOT`]. The tests write `/work` in
/// listfiles and in expected paths. [`PureHost`] keeps `/work` and `C:/work` as
/// two different trees.
fn on_root(text: &str) -> String {
    text.replace("/work", ROOT)
}

struct Fixture {
    host: Arc<PureHost>,
    root: PathBuf,
    /// Count the opaque units by reason (`RCMAKE_REPLAY_EXPLAIN=1`).
    explain: bool,
}

impl Fixture {
    fn new(lists: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let root = PathBuf::from(ROOT);
        let host = Arc::new(PureHost::new(root.clone(), root.join("rcmake")));
        host.seed_file(&root.join("rcmake"), b"executable identity")?;
        let fixture = Self {
            host,
            root,
            explain: false,
        };
        fixture.file("src/CMakeLists.txt", lists)?;
        Ok(fixture)
    }

    /// Write a fixture file. `/work` in `text` becomes [`ROOT`].
    fn file(&self, name: &str, text: &str) -> TestResult {
        self.host
            .seed_file(&self.root.join(name), on_root(text).as_bytes())?;
        Ok(())
    }

    /// Configure once. `previous` gives the manifest and the unit archive of an
    /// earlier run. With `sidecar`, the archive goes into the build tree instead of
    /// the interpreter.
    fn configure(&self, previous: Option<&Run>, shadow: bool, sidecar: bool) -> Run {
        self.configure_with(previous, shadow, sidecar, true, &[])
    }

    /// Configure once. `units` enables unit replay. `tracked` names the command-line
    /// variables whose use the configure tracks.
    fn configure_with(
        &self,
        previous: Option<&Run>,
        shadow: bool,
        sidecar: bool,
        units: bool,
        tracked: &[&str],
    ) -> Run {
        let mut interp = Interp::new(
            InterpConfig::new(
                self.host.clone(),
                RunMode::Configure,
                self.root.join("share"),
                self.root.join("rcmake"),
                &self.root,
            ),
            register,
        );
        interp.set_replay_shadow(Some(shadow));
        interp.set_replay_explain(Some(self.explain));
        interp.set_unit_replay_enabled(units);
        if !tracked.is_empty() {
            interp.track_variable_reads(tracked.iter().map(|name| BString::from(*name)));
        }
        let archive = previous.and_then(|run| run.archive.clone());
        if sidecar {
            if let Some(bytes) = &archive {
                let file = self
                    .root
                    .join("build")
                    .join(super::super::REPLAY_UNIT_ARCHIVE);
                let _ = self.host.seed_file(&file, bytes);
            }
        } else {
            interp.set_replay_unit_archive(archive);
        }
        let before = self.host.stream_bytes(Stream::Stdout).len();
        let (outcome, manifest) = interp.configure_incremental(
            &self.root.join("src"),
            &self.root.join("build"),
            &[],
            previous.and_then(|run| run.manifest.as_deref()),
        );
        let all = self.host.stream_bytes(Stream::Stdout);
        let stdout = String::from_utf8_lossy(all.get(before..).unwrap_or_default()).into_owned();
        Run {
            manifest,
            archive: interp.take_replay_unit_archive(),
            stats: interp.replay_unit_stats(),
            stdout,
            exit: outcome.exit_code,
            shadow: interp.replay_shadow_mismatches().to_vec(),
            skip: interp.can_skip_generation(),
            interp,
        }
    }

    fn run(&self, previous: Option<&Run>) -> Run {
        self.configure(previous, false, false)
    }
}

/// Assert that two runs print the same output (probes and messages).
fn same_output(live: &Run, replayed: &Run) {
    assert_eq!(live.stdout, replayed.stdout);
    assert_eq!(live.exit, 0);
    assert_eq!(replayed.exit, 0);
}

const INCLUDE_LISTS: &str = "set(G 1)\ninclude(/work/src/a.cmake)\nprobe(A G)\n";
const INCLUDE_A: &str = "set(A \"${G}-x\")\nmessage(STATUS \"in a ${A}\")\n";

fn include_fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let fixture = Fixture::new(INCLUDE_LISTS)?;
    fixture.file("src/a.cmake", INCLUDE_A)?;
    Ok(fixture)
}

#[test]
fn include_unit_records_then_replays() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert!(cold.archive.is_some(), "the configure gives a unit archive");
    assert!(cold.stats.recorded >= 1);
    assert_eq!(cold.stats.hits, 0);
    assert!(cold.stdout.contains("-- in a 1-x"));
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(warm.stats.misses, 0);
    assert!(warm.interp.replay_hits() >= 1);
    // The replayed unit sets `A` and prints its message again.
    same_output(&cold, &warm);
    assert_eq!(warm.probes(), ["P:A=1-x", "P:G=1"]);
    // The kept record replays again in a third configure.
    let third = fixture.run(Some(&warm));
    assert_eq!(third.stats.hits, 1);
    same_output(&cold, &third);
    Ok(())
}

#[test]
fn include_unit_reads_the_archive_sidecar() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    let warm = fixture.configure(Some(&cold), false, true);
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    Ok(())
}

#[test]
fn include_unit_misses_on_variable_change() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    fixture.file(
        "src/CMakeLists.txt",
        &INCLUDE_LISTS.replace("set(G 1)", "set(G 2)"),
    )?;
    let changed = fixture.run(Some(&cold));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.stats.misses, 1);
    assert_eq!(changed.probes(), ["P:A=2-x", "P:G=2"]);
    Ok(())
}

#[test]
fn include_unit_misses_on_file_edit() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    fixture.file("src/a.cmake", &INCLUDE_A.replace("-x", "-y"))?;
    let changed = fixture.run(Some(&cold));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:A=1-y", "P:G=1"]);
    Ok(())
}

#[test]
fn include_unit_misses_on_cache_change() -> TestResult {
    let lists = "set(C one CACHE STRING doc FORCE)\ninclude(/work/src/a.cmake)\nprobe(A)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/a.cmake", "set(A \"$CACHE{C}\")\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:A=one"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    fixture.file("src/CMakeLists.txt", &lists.replace("one", "two"))?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:A=two"]);
    Ok(())
}

#[test]
fn include_unit_misses_on_environment_change() -> TestResult {
    let fixture = Fixture::new("include(/work/src/a.cmake)\nprobe(A)\n")?;
    fixture.file("src/a.cmake", "set(A \"$ENV{UNIT_E}\")\n")?;
    fixture.host.env_set(b"UNIT_E", Some(b"1"));
    let cold = fixture.run(None);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    fixture.host.env_set(b"UNIT_E", Some(b"2"));
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:A=2"]);
    Ok(())
}

#[test]
fn include_unit_misses_on_policy_and_diagnostic_change() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    fixture.file(
        "src/CMakeLists.txt",
        &format!("cmake_policy(SET CMP0140 NEW)\n{INCLUDE_LISTS}"),
    )?;
    let policy = fixture.run(Some(&cold));
    assert_eq!(policy.stats.hits, 0, "the entry policies differ");
    same_output(&cold, &policy);
    let warm = fixture.run(Some(&policy));
    assert_eq!(warm.stats.hits, 1);
    fixture.file(
        "src/CMakeLists.txt",
        &format!("cmake_policy(SET CMP0140 NEW)\ndiag_off()\n{INCLUDE_LISTS}"),
    )?;
    let diag = fixture.run(Some(&warm));
    assert_eq!(diag.stats.hits, 0, "the entry diagnostic state differs");
    same_output(&cold, &diag);
    Ok(())
}

const CALL_LISTS: &str = "function(f arg)\n  set(R \"${arg}-${G}\" PARENT_SCOPE)\n  \
                          message(STATUS \"f ${arg}\")\nendfunction()\nset(G g)\nf(1)\nprobe(R)\n";

#[test]
fn call_unit_replays_and_misses_on_command_body_edit() -> TestResult {
    let fixture = Fixture::new(CALL_LISTS)?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:R=1-g"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    let archive = warm.archive()?;
    assert!(archive.records.iter().any(|record| matches!(
        &record.key.kind,
        UnitKind::Call { name, .. } if name.as_slice() == b"f"
    )));
    fixture.file(
        "src/CMakeLists.txt",
        &CALL_LISTS.replace("\"f ${arg}\"", "\"F ${arg}\""),
    )?;
    let edited = fixture.run(Some(&warm));
    assert_eq!(edited.stats.hits, 0, "the callee digest differs");
    assert!(edited.stdout.contains("-- F 1"));
    assert_eq!(edited.probes(), ["P:R=1-g"]);
    Ok(())
}

#[test]
fn call_unit_misses_on_argument_change() -> TestResult {
    let fixture = Fixture::new(CALL_LISTS)?;
    let cold = fixture.run(None);
    fixture.file("src/CMakeLists.txt", &CALL_LISTS.replace("f(1)", "f(2)"))?;
    let changed = fixture.run(Some(&cold));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:R=2-g"]);
    Ok(())
}

#[test]
fn nested_call_inside_include_replays_with_the_include() -> TestResult {
    let lists = "include(/work/src/a.cmake)\nprobe(R)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file(
        "src/a.cmake",
        "function(g)\n  set(R inner PARENT_SCOPE)\nendfunction()\ng()\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:R=inner"]);
    assert!(cold.stats.recorded >= 2, "the include and the call record");
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert!(
        warm.stats.replayed >= 2,
        "the nested call replays with its parent"
    );
    same_output(&cold, &warm);
    Ok(())
}

#[test]
fn opaque_child_keeps_replayable_siblings() -> TestResult {
    let fixture = Fixture::new("add_subdirectory(sub)\nprobe(B1 B3)\n")?;
    fixture.file(
        "src/sub/CMakeLists.txt",
        "include(/work/src/b1.cmake)\ninclude(/work/src/b2.cmake)\n\
         include(/work/src/b3.cmake)\nset(B1 ${B1} PARENT_SCOPE)\nset(B3 ${B3} PARENT_SCOPE)\n",
    )?;
    fixture.file("src/b1.cmake", "set(B1 one)\n")?;
    fixture.file("src/b2.cmake", "gprop(OPAQUE yes)\n")?;
    fixture.file("src/b3.cmake", "set(B3 three)\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:B1=one", "P:B3=three"]);
    assert!(cold.stats.opaque >= 2, "b2 and its directory are opaque");
    let warm = fixture.run(Some(&cold));
    assert_eq!(
        warm.stats.hits, 2,
        "b1 and b3 replay inside the live directory"
    );
    same_output(&cold, &warm);
    assert_eq!(
        warm.interp
            .project
            .global
            .props
            .get(b"OPAQUE")
            .map(|v| v.to_vec()),
        Some(b"yes".to_vec()),
        "the opaque child runs live"
    );
    Ok(())
}

const DIRECTORY_LISTS: &str = "function(dfn)\n  message(STATUS \"deferred ${V}\")\nendfunction()\n\
                               set(PV 1)\nadd_subdirectory(sub)\nprobe(OUT)\n";
const DIRECTORY_SUB: &str =
    "cmake_language(DEFER CALL dfn)\nset(V ${PV})\nset(OUT ${V} PARENT_SCOPE)\n";

#[test]
fn deferred_call_in_directory_unit_replays_and_invalidates() -> TestResult {
    let fixture = Fixture::new(DIRECTORY_LISTS)?;
    fixture.file("src/sub/CMakeLists.txt", DIRECTORY_SUB)?;
    let cold = fixture.run(None);
    assert!(cold.stdout.contains("-- deferred 1"));
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1, "the directory unit replays");
    same_output(&cold, &warm);
    let archive = warm.archive()?;
    let directory = archive
        .records
        .iter()
        .find(|record| matches!(record.key.kind, UnitKind::Directory))
        .ok_or("missing directory record")?;
    let effects = archive.effects_of(directory);
    assert!(effects.iter().any(|e| matches!(e, UnitEffect::Defer(_))));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, UnitEffect::DeferCounter { next: 1 }))
    );
    // A directory-end variable change invalidates the unit.
    fixture.file(
        "src/CMakeLists.txt",
        &DIRECTORY_LISTS.replace("set(PV 1)", "set(PV 2)"),
    )?;
    let var = fixture.run(Some(&warm));
    assert_eq!(var.stats.hits, 0);
    assert!(var.stdout.contains("-- deferred 2"));
    assert_eq!(var.probes(), ["P:OUT=2"]);
    // A body edit of the deferred command invalidates the unit.
    let again = fixture.run(Some(&var));
    assert_eq!(again.stats.hits, 1);
    fixture.file(
        "src/CMakeLists.txt",
        &DIRECTORY_LISTS
            .replace("set(PV 1)", "set(PV 2)")
            .replace("\"deferred ${V}\"", "\"edited ${V}\""),
    )?;
    let body = fixture.run(Some(&again));
    assert_eq!(body.stats.hits, 0);
    assert!(body.stdout.contains("-- edited 2"));
    Ok(())
}

#[test]
fn deferred_call_from_include_unit_runs_at_directory_end() -> TestResult {
    let lists = "function(late)\n  message(STATUS \"late call\")\nendfunction()\n\
                 include(/work/src/a.cmake)\nmessage(STATUS \"body end\")\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/a.cmake", "cmake_language(DEFER CALL late)\n")?;
    let cold = fixture.run(None);
    let order = |run: &Run| {
        let body = run.stdout.find("-- body end");
        let late = run.stdout.find("-- late call");
        (body.is_some() && late.is_some(), body < late)
    };
    assert_eq!(order(&cold), (true, true));
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    assert_eq!(order(&warm), (true, true));
    Ok(())
}

#[test]
fn shadow_mode_verifies_sound_units() -> TestResult {
    let fixture = Fixture::new(DIRECTORY_LISTS)?;
    fixture.file("src/sub/CMakeLists.txt", DIRECTORY_SUB)?;
    fixture.file("src/a.cmake", INCLUDE_A)?;
    let cold = fixture.run(None);
    let shadow = fixture.configure(Some(&cold), true, false);
    assert_eq!(shadow.exit, 0);
    assert!(shadow.shadow.is_empty(), "{:?}", shadow.shadow);
    assert_eq!(shadow.stats.hits, 0, "shadow mode runs each unit live");
    assert!(shadow.stats.shadow_verified >= 1);
    same_output(&cold, &shadow);
    Ok(())
}

#[test]
fn shadow_mode_detects_a_missed_input() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    // Simulate a missed read hook: `G` changes, but the archive claims that the unit
    // read the new value. The checks then pass, and only the live run shows that the
    // effects differ.
    fixture.file(
        "src/CMakeLists.txt",
        &INCLUDE_LISTS.replace("set(G 1)", "set(G 2)"),
    )?;
    let mut archive = cold.archive()?;
    let mut patched = 0;
    for record in &mut archive.records {
        for (read, value) in &mut record.state {
            if *read == UnitRead::Variable(b"G".to_vec()) {
                *value = binding_digest(Some(&Binding::Set("2".into())));
                patched += 1;
            }
        }
    }
    assert_eq!(patched, 1);
    let tampered = Run {
        archive: Some(archive.encode().map_err(|e| format!("{e:?}"))?),
        ..cold
    };
    let shadow = fixture.configure(Some(&tampered), true, false);
    assert_ne!(shadow.exit, 0);
    assert_eq!(shadow.shadow.len(), 1);
    let message = shadow.shadow.first().ok_or("missing mismatch")?;
    assert!(
        message.contains("RCMAKE_REPLAY_SHADOW mismatch"),
        "{message}"
    );
    assert!(message.contains("the effects differ"), "{message}");
    assert!(message.contains("a.cmake"), "{message}");
    assert!(shadow.archive.is_none());
    assert_eq!(shadow.skip, GenerationSkipDecision::Full);
    // Without shadow mode, the tampered record replays the stale effect. This is the
    // failure that the shadow mode exists to find.
    let unsound = fixture.configure(Some(&tampered), false, false);
    assert_eq!(unsound.probes(), ["P:A=1-x", "P:G=2"]);
    Ok(())
}

#[test]
fn include_guard_in_replayed_unit_keeps_its_effect() -> TestResult {
    let lists = "include(/work/src/g.cmake)\ninclude(/work/src/g.cmake)\nprobe(COUNT)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/g.cmake", "include_guard()\nset(COUNT \"${COUNT}x\")\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:COUNT=x"]);
    let warm = fixture.run(Some(&cold));
    assert!(warm.stats.hits >= 1);
    same_output(&cold, &warm);
    // `include_guard(GLOBAL)` has no unit contract: the unit runs live each time.
    fixture.file(
        "src/g.cmake",
        "include_guard(GLOBAL)\nset(COUNT \"${COUNT}x\")\n",
    )?;
    let global = fixture.run(Some(&warm));
    assert_eq!(global.probes(), ["P:COUNT=x"]);
    let again = fixture.run(Some(&global));
    assert_eq!(again.stats.hits, 0);
    assert_eq!(again.probes(), ["P:COUNT=x"]);
    Ok(())
}

#[test]
fn redefined_commands_replay_with_their_bodies() -> TestResult {
    let lists = "include(/work/src/d.cmake)\nh()\n_h()\nprobe(H)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file(
        "src/d.cmake",
        "function(h)\n  set(H \"${H}first\" PARENT_SCOPE)\nendfunction()\n\
         macro(h)\n  set(H \"${H}second\")\nendmacro()\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:H=secondfirst"]);
    let warm = fixture.run(Some(&cold));
    assert!(warm.stats.hits >= 1);
    same_output(&cold, &warm);
    let archive = warm.archive()?;
    let lines: Vec<u32> = archive
        .effects
        .iter()
        .filter_map(|effect| match effect {
            UnitEffect::Command(record) => Some(record.line),
            _ => None,
        })
        .collect();
    assert_eq!(lines, [1, 4]);
    Ok(())
}

#[test]
fn command_record_rebuild_checks_line_and_body() -> TestResult {
    let fixture = Fixture::new("\n")?;
    let text = "# comment\nfunction(k a)\n  set(K ${a})\nendfunction()\n";
    fixture.file("src/k.cmake", text)?;
    let mut interp = fixture.run(None).interp;
    let file = path::from_native(&fixture.root.join("src/k.cmake"));
    let code = interp.parse_file(&file).ok_or("parse")?;
    let opener = code
        .cmds
        .iter()
        .position(|cmd| cmd.lower.as_slice() == b"function")
        .ok_or("function")?;
    let body = code.slice(opener + 1, code.end_of(opener));
    let record = CommandRecord {
        macro_kind: false,
        name: b"k".to_vec(),
        params: vec![b"a".to_vec()],
        file: file.to_vec(),
        line: 2,
        body: body_digest(&body.cmds),
        policies: pack_policies(&rcmake_diag::PolicyMap::default()),
        diags: pack_diags(&rcmake_diag::DiagState::default()),
    };
    let rebuilt = interp.unit_rebuild_command(&record).ok_or("rebuild")?;
    assert_eq!(rebuilt.line, 2);
    assert_eq!(rebuilt.params.len(), 1);
    // A line shift or a body edit fails the rebuild, so the unit does not replay.
    let shifted = CommandRecord {
        line: 3,
        ..record.clone()
    };
    assert!(interp.unit_rebuild_command(&shifted).is_none());
    fixture.file("src/k.cmake", &text.replace("${a}", "${a}!"))?;
    assert!(interp.unit_rebuild_command(&record).is_none());
    Ok(())
}

#[test]
fn parent_scope_writes_replay_across_nested_scopes() -> TestResult {
    let lists = "function(outer)\n  include(/work/src/p.cmake)\n  \
                 set(OUT \"${X}|${Y}\" PARENT_SCOPE)\nendfunction()\nset(X 0)\nouter()\nprobe(OUT X Y)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file(
        "src/p.cmake",
        "set(X 1 PARENT_SCOPE)\nblock()\n  set(Y 2 PARENT_SCOPE)\nendblock()\n",
    )?;
    let cold = fixture.run(None);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1, "the outer call replays");
    same_output(&cold, &warm);
    assert_eq!(warm.probes(), cold.probes());
    // The call unit writes the directory scope (index 0): `X` and `OUT`.
    let archive = warm.archive()?;
    let call = archive
        .records
        .iter()
        .find(|record| matches!(record.key.kind, UnitKind::Call { .. }))
        .ok_or("missing call record")?;
    let mut writes: Vec<(u32, Vec<u8>)> = archive
        .effects_of(call)
        .iter()
        .filter_map(|effect| match effect {
            UnitEffect::Variable { scope, name, .. } => Some((*scope, name.clone())),
            _ => None,
        })
        .collect();
    writes.sort();
    let names: Vec<&[u8]> = writes.iter().map(|(_, name)| name.as_slice()).collect();
    assert_eq!(names, [b"OUT".as_slice(), b"X".as_slice()]);
    assert!(
        writes
            .iter()
            .all(|(scope, _)| Some(scope) == writes.first().map(|w| &w.0)),
        "both writes bind the caller scope"
    );
    assert_eq!(cold.probes(), ["P:OUT=0|2", "P:X=1", "P:Y=<unset>"]);
    // A changed outer value invalidates the call.
    fixture.file("src/CMakeLists.txt", &lists.replace("set(X 0)", "set(X 5)"))?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:OUT=5|2", "P:X=1", "P:Y=<unset>"]);
    Ok(())
}

#[test]
fn unrecorded_model_mutation_forces_opacity() -> TestResult {
    let fixture = Fixture::new("include(/work/src/s.cmake)\n")?;
    fixture.file("src/s.cmake", "list()\n")?;
    let mut interp = Fixture::new("\n")?.run(None).interp;
    let before = interp.project.mutations();
    let _ = &mut interp.project.global;
    assert_eq!(interp.project.mutations(), before + 1);
    let cold = fixture.run(None);
    assert!(cold.stats.opaque >= 1);
    assert_eq!(cold.stats.recorded, 0);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 0, "an opaque unit never replays");
    assert_eq!(
        warm.interp
            .project
            .global
            .props
            .get(b"SNEAKY")
            .map(|v| v.to_vec()),
        Some(b"1".to_vec())
    );
    Ok(())
}

#[test]
fn generation_skip_follows_the_changed_domains() -> TestResult {
    let lists = |cache: &str, filegen: &str, other: &str| {
        format!(
            "set(Q {cache} CACHE STRING doc FORCE)\n\
             gprop(_RCMAKE_FILE_GENERATE_0_CONTENT \"{filegen}\")\ngprop(USER_PROP {other})\n"
        )
    };
    let fixture = Fixture::new(&lists("1", "text", "a"))?;
    let cold = fixture.run(None);
    assert_eq!(
        cold.skip,
        GenerationSkipDecision::Full,
        "no previous digests"
    );
    let same = fixture.run(Some(&cold));
    assert_eq!(same.skip, GenerationSkipDecision::SkipAll);
    fixture.file("src/CMakeLists.txt", &lists("2", "text", "a"))?;
    let cache = fixture.run(Some(&same));
    assert_eq!(
        cache.skip,
        GenerationSkipDecision::Full,
        "a cache change needs the generation (File API cache reply)"
    );
    let (old, new) = (
        same.interp.compute_generation_digests(),
        cache.interp.compute_generation_digests(),
    );
    assert_ne!(old.cache, new.cache);
    assert_eq!(old.build, new.build);
    fixture.file("src/CMakeLists.txt", &lists("2", "other text", "a"))?;
    let filegen = fixture.run(Some(&cache));
    assert_eq!(filegen.skip, GenerationSkipDecision::FileGenerateOnly);
    fixture.file("src/CMakeLists.txt", &lists("2", "$<TARGET_FILE:t>", "a"))?;
    let target = fixture.run(Some(&filegen));
    assert_eq!(target.skip, GenerationSkipDecision::Full);
    fixture.file("src/CMakeLists.txt", &lists("2", "$<TARGET_FILE:t>", "b"))?;
    let build = fixture.run(Some(&target));
    assert_eq!(build.skip, GenerationSkipDecision::Full);
    assert!(
        build
            .interp
            .compute_generation_digests()
            .filegen_has_target_genex
    );
    let unchanged = fixture.run(Some(&build));
    assert_eq!(unchanged.skip, GenerationSkipDecision::SkipAll);
    Ok(())
}

#[test]
fn generation_skip_needs_a_query_set_match() -> TestResult {
    let fixture = Fixture::new("set(Q 1)\n")?;
    let cold = fixture.run(None);
    let same = fixture.run(Some(&cold));
    assert_eq!(same.skip, GenerationSkipDecision::SkipAll);
    fixture.file("build/.cmake/api/v1/query/codemodel-v2", "")?;
    let query = fixture.run(Some(&same));
    assert_eq!(query.skip, GenerationSkipDecision::Full);
    Ok(())
}

#[test]
fn archive_round_trip_and_rejection() -> TestResult {
    let fixture = Fixture::new(CALL_LISTS)?;
    let cold = fixture.run(None);
    let bytes = cold.archive.clone().ok_or("missing archive")?;
    let archive = UnitArchive::decode(&bytes).map_err(|e| format!("{e:?}"))?;
    assert!(archive.generation.is_some());
    assert!(!archive.records.is_empty());
    let again = archive.encode().map_err(|e| format!("{e:?}"))?;
    let decoded = UnitArchive::decode(&again).map_err(|e| format!("{e:?}"))?;
    assert_eq!(decoded.records, archive.records);
    assert_eq!(decoded.effects, archive.effects);
    assert_eq!(decoded.generation, archive.generation);
    // Each flipped byte fails the decode.
    for index in [0, bytes.len() / 2, bytes.len() - 1] {
        let mut corrupt = bytes.clone();
        if let Some(byte) = corrupt.get_mut(index) {
            *byte ^= 0x5a;
        }
        assert!(UnitArchive::decode(&corrupt).is_err());
    }
    assert!(UnitArchive::decode(bytes.get(..bytes.len() - 1).unwrap_or_default()).is_err());
    assert!(UnitArchive::decode(&[]).is_err());
    let oversize = vec![0_u8; MAX_ARCHIVE_BYTES + 1];
    assert_eq!(
        UnitArchive::decode(&oversize).err(),
        Some(ArchiveError::TooLarge)
    );
    // A corrupt sidecar is ignored: the configure records again.
    let mut corrupt = cold;
    if let Some(bytes) = corrupt.archive.as_mut()
        && let Some(byte) = bytes.get_mut(12)
    {
        *byte ^= 1;
    }
    let warm = fixture.configure(Some(&corrupt), false, true);
    assert_eq!(warm.exit, 0);
    assert_eq!(warm.stats.hits, 0);
    assert!(warm.stats.recorded >= 1);
    Ok(())
}

#[test]
fn archive_rejects_a_crafted_record_index() -> TestResult {
    let fixture = Fixture::new("include(/work/src/a.cmake)\n")?;
    fixture.file("src/a.cmake", "function(g)\nendfunction()\ng()\n")?;
    let cold = fixture.run(None);
    let mut archive = cold.archive()?;
    // A child index must point to an earlier record.
    let last = archive.records.len() as u32;
    if let Some(record) = archive.records.first_mut() {
        record.children.push(last);
    }
    let bytes = archive.encode().map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        UnitArchive::decode(&bytes).err(),
        Some(ArchiveError::Malformed)
    );
    // An effect range past the arena is malformed too.
    let mut archive = cold.archive()?;
    if let Some(record) = archive.records.first_mut() {
        record.effects = 0..u32::MAX;
    }
    let bytes = archive.encode().map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        UnitArchive::decode(&bytes).err(),
        Some(ArchiveError::Malformed)
    );
    Ok(())
}

#[test]
fn unit_stats_count_kept_records() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    let warm = fixture.run(Some(&cold));
    let archive = warm.archive()?;
    assert_eq!(archive.records.len(), cold.archive()?.records.len());
    assert!(warm.stats.recorded == 0 || warm.stats.hits >= 1);
    Ok(())
}

#[test]
fn include_unit_misses_on_cache_change_through_variable_reference() -> TestResult {
    let lists = "set(C one CACHE STRING doc FORCE)\ninclude(/work/src/a.cmake)\nprobe(A)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/a.cmake", "set(A \"${C}\")\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:A=one"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    // `${C}` has no normal binding and falls back to the cache entry.
    fixture.file("src/CMakeLists.txt", &lists.replace("one", "two"))?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0, "the cache fallback is an entry read");
    assert_eq!(changed.probes(), ["P:A=two"]);
    Ok(())
}

#[test]
fn include_unit_misses_on_cache_change_through_condition() -> TestResult {
    let lists = "set(C ON CACHE STRING doc FORCE)\ninclude(/work/src/a.cmake)\nprobe(A)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file(
        "src/a.cmake",
        "if(C)\n  set(A yes)\nelse()\n  set(A no)\nendif()\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:A=yes"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    fixture.file("src/CMakeLists.txt", &lists.replace("ON", "OFF"))?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0, "`if(C)` reads the cache entry");
    assert_eq!(changed.probes(), ["P:A=no"]);
    Ok(())
}

#[test]
fn in_place_list_append_reads_the_entry_value() -> TestResult {
    let lists = "set(L a)\ninclude(/work/src/l.cmake)\nprobe(L)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/l.cmake", "string(L b)\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:L=a;b"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    let archive = warm.archive()?;
    assert!(
        archive.records.iter().any(|record| record
            .state
            .iter()
            .any(|(read, _)| *read == UnitRead::Variable(b"L".to_vec()))),
        "the append records an entry read of `L`"
    );
    fixture.file("src/CMakeLists.txt", &lists.replace("set(L a)", "set(L x)"))?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0, "the initial value changed");
    assert_eq!(changed.probes(), ["P:L=x;b"]);
    Ok(())
}

#[test]
fn defined_command_does_not_hide_an_unbound_rename() -> TestResult {
    let lists = "set(P 1)\nset(P 2)\ninclude(/work/src/a.cmake)\nprobe(R)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file(
        "src/a.cmake",
        "function(h)\nendfunction()\nif(COMMAND _h)\n  set(R yes)\nelse()\n  set(R no)\n\
         endif()\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.probes(), ["P:R=no"]);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    // `_h` comes from outside the unit now, and the include stays on its line.
    // Without an old `h`, the unit did not bind `_h`, so its lookup is an entry read.
    fixture.file(
        "src/CMakeLists.txt",
        &lists.replace("set(P 1)\nset(P 2)", "function(_h)\nendfunction()"),
    )?;
    let changed = fixture.run(Some(&warm));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(changed.probes(), ["P:R=yes"]);
    Ok(())
}

#[test]
fn replayed_unit_marks_command_line_variables_used() -> TestResult {
    let lists = "set(X \"${D1}\")\ninclude(/work/src/a.cmake)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("src/a.cmake", "set(Y \"${D1}\")\n")?;
    let tracked = ["D1"];
    let cold = fixture.configure_with(None, false, false, true, &tracked);
    assert_eq!(cold.interp.unread_variables().count(), 0);
    let archive = cold.archive()?;
    let include = archive
        .records
        .iter()
        .find(|record| matches!(record.key.kind, UnitKind::Include { .. }))
        .ok_or("missing include record")?;
    assert!(
        archive.effects_of(include).iter().any(|effect| *effect
            == UnitEffect::MarkUsed {
                name: b"D1".to_vec()
            }),
        "the unit used `D1` after an earlier user"
    );
    // The earlier user goes away (the line stays, so the unit entry is the same).
    // The replayed unit still marks `D1` used.
    fixture.file("src/CMakeLists.txt", &lists.replace("\"${D1}\"", "other"))?;
    let warm = fixture.configure_with(Some(&cold), false, false, true, &tracked);
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(warm.interp.unread_variables().count(), 0);
    Ok(())
}

#[test]
fn unit_replay_is_off_unless_requested() -> TestResult {
    let fixture = include_fixture()?;
    let off = fixture.configure_with(None, false, false, false, &[]);
    assert_eq!(off.exit, 0);
    assert!(off.archive.is_none(), "no unit work without a request");
    assert_eq!(off.stats, UnitReplayStats::default());
    assert_eq!(off.skip, GenerationSkipDecision::Full);
    assert!(off.interp.previous_generation_digests().is_none());
    // An archive in the build tree turns unit replay on.
    let cold = fixture.run(None);
    let sidecar = fixture.configure_with(Some(&cold), false, true, false, &[]);
    assert_eq!(sidecar.stats.hits, 1);
    same_output(&cold, &sidecar);
    Ok(())
}

#[test]
fn generation_skip_reads_file_api_query_content() -> TestResult {
    let fixture = Fixture::new("set(Q 1)\n")?;
    let client = "build/.cmake/api/v1/query/client-foo/query.json";
    fixture.file(
        client,
        "{\"requests\":[{\"kind\":\"codemodel\",\"version\":2}]}",
    )?;
    let cold = fixture.run(None);
    let same = fixture.run(Some(&cold));
    assert_eq!(same.skip, GenerationSkipDecision::SkipAll);
    fixture.file(
        client,
        "{\"requests\":[{\"kind\":\"cache\",\"version\":2}]}",
    )?;
    let edited = fixture.run(Some(&same));
    assert_eq!(
        edited.skip,
        GenerationSkipDecision::Full,
        "the query changed"
    );
    let again = fixture.run(Some(&edited));
    assert_eq!(again.skip, GenerationSkipDecision::SkipAll);
    // A query file above the size limit cannot be digested: always generate.
    fixture.file(client, &" ".repeat((1 << 20) + 1))?;
    let large = fixture.run(Some(&again));
    assert!(large.interp.compute_generation_digests().generator_volatile);
    let large_again = fixture.run(Some(&large));
    assert_eq!(large_again.skip, GenerationSkipDecision::Full);
    Ok(())
}

/// `gprop` calls for one `file(GENERATE INPUT <input> ...)` request with `extra`
/// arguments after the input.
fn filegen_input_lists(input: &str, extra: &[&str]) -> String {
    let mut lists = format!(
        "gprop(_RCMAKE_FILE_GENERATE_COUNT 1)\n\
         gprop(_RCMAKE_FILE_GENERATE_0_ARGC {})\n\
         gprop(_RCMAKE_FILE_GENERATE_0_ARG0 OUTPUT)\n\
         gprop(_RCMAKE_FILE_GENERATE_0_ARG1 out.txt)\n\
         gprop(_RCMAKE_FILE_GENERATE_0_ARG2 INPUT)\n\
         gprop(_RCMAKE_FILE_GENERATE_0_ARG3 {input})\n",
        4 + extra.len()
    );
    for (index, arg) in extra.iter().enumerate() {
        lists.push_str(&format!(
            "gprop(_RCMAKE_FILE_GENERATE_0_ARG{} {arg})\n",
            index + 4
        ));
    }
    lists
}

#[test]
fn generation_skip_finds_target_genex_in_input_files() -> TestResult {
    let fixture = Fixture::new(&filegen_input_lists("/work/src/in.txt", &[]))?;
    fixture.file("src/in.txt", "plain\n")?;
    let cold = fixture.run(None);
    let same = fixture.run(Some(&cold));
    assert_eq!(same.skip, GenerationSkipDecision::SkipAll);
    fixture.file("src/in.txt", "edited\n")?;
    let edited = fixture.run(Some(&same));
    assert_eq!(edited.skip, GenerationSkipDecision::FileGenerateOnly);
    fixture.file("src/in.txt", "$<TARGET_FILE:t>\n")?;
    let target = fixture.run(Some(&edited));
    assert!(
        target
            .interp
            .compute_generation_digests()
            .filegen_has_target_genex
    );
    assert_eq!(target.skip, GenerationSkipDecision::Full);
    // A `TARGET` option evaluates the request for a target.
    fixture.file("src/in.txt", "plain\n")?;
    fixture.file(
        "src/CMakeLists.txt",
        &filegen_input_lists("/work/src/in.txt", &["TARGET", "t"]),
    )?;
    let option = fixture.run(Some(&target));
    assert!(
        option
            .interp
            .compute_generation_digests()
            .filegen_has_target_genex
    );
    Ok(())
}

#[test]
fn generation_skip_bounds_the_file_generate_ledger() -> TestResult {
    for count in ["65536", "99999999999999999999999", "18446744073709551615"] {
        let fixture = Fixture::new(&format!("gprop(_RCMAKE_FILE_GENERATE_COUNT {count})\n"))?;
        let cold = fixture.run(None);
        let digests = cold.interp.compute_generation_digests();
        assert!(digests.filegen_volatile, "count {count}");
        let warm = fixture.run(Some(&cold));
        assert_ne!(warm.skip, GenerationSkipDecision::SkipAll, "count {count}");
    }
    Ok(())
}

#[test]
fn generation_skip_needs_a_readable_input_file() -> TestResult {
    // A directory cannot be read: the digest cannot hold the input.
    let fixture = Fixture::new(&filegen_input_lists("/work/src", &[]))?;
    let cold = fixture.run(None);
    assert!(cold.interp.compute_generation_digests().filegen_volatile);
    let warm = fixture.run(Some(&cold));
    assert_ne!(warm.skip, GenerationSkipDecision::SkipAll);
    // An input file above the size limit cannot be digested either.
    let fixture = Fixture::new(&filegen_input_lists("/work/src/big.txt", &[]))?;
    fixture.file("src/big.txt", &"x".repeat((16 << 20) + 1))?;
    let cold = fixture.run(None);
    assert!(cold.interp.compute_generation_digests().filegen_volatile);
    let warm = fixture.run(Some(&cold));
    assert_ne!(warm.skip, GenerationSkipDecision::SkipAll);
    // A missing input file is a stable state.
    let fixture = Fixture::new(&filegen_input_lists("/work/src/missing.txt", &[]))?;
    let cold = fixture.run(None);
    assert!(!cold.interp.compute_generation_digests().filegen_volatile);
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.skip, GenerationSkipDecision::SkipAll);
    Ok(())
}

#[test]
fn build_digest_holds_the_origin_of_direct_link_entries() -> TestResult {
    use rcmake_diag::{Backtrace, Frame, FrameKind, PolicyMap};
    use rcmake_model::{
        DirId, ProjectModel, PropOrigin, PropScope, Target, TargetKind, TargetOrigin,
    };
    let model = |line: u32| -> Result<ProjectModel, Box<dyn std::error::Error>> {
        let mut model = ProjectModel::default();
        let id = model
            .add_target(Target::new(
                "main".into(),
                TargetKind::StaticLibrary,
                TargetOrigin::Normal,
                DirId::ROOT,
                Backtrace::default(),
                PolicyMap::default(),
            ))
            .map_err(|error| format!("{error:?}"))?;
        let backtrace = Backtrace::default().push(Frame {
            file: b"write.cmake".as_slice().into(),
            line,
            name: Some(b"set_property".as_slice().into()),
            kind: FrameKind::Command,
        });
        model
            .set_prop(
                &PropScope::Target(id),
                b"INTERFACE_LINK_LIBRARIES_DIRECT",
                Some("dep".into()),
                PropOrigin {
                    dir: DirId::ROOT,
                    backtrace: &backtrace,
                },
            )
            .map_err(|error| format!("{error:?}"))?;
        Ok(model)
    };
    assert_eq!(build_digest(&model(1)?), build_digest(&model(1)?));
    assert_ne!(
        build_digest(&model(1)?),
        build_digest(&model(2)?),
        "the origin of a direct link entry is a build input"
    );
    Ok(())
}

/// Append an unsigned LEB128 varint.
fn varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A unit archive with a valid trailer around a crafted string table and body.
fn seal(strings: &[&[u8]], body: &[u8]) -> Vec<u8> {
    let mut out = ARCHIVE_MAGIC.to_vec();
    varint(&mut out, strings.len() as u64);
    for string in strings {
        varint(&mut out, string.len() as u64);
        out.extend_from_slice(string);
    }
    varint(&mut out, body.len() as u64);
    out.extend_from_slice(body);
    let digest: [u8; 32] = Sha256::digest(&out).into();
    out.extend_from_slice(&digest);
    out
}

/// The body start of a crafted archive: version 1 and no generation digests.
fn crafted_header() -> Vec<u8> {
    let mut body = Vec::new();
    varint(&mut body, 1);
    body.push(0);
    body
}

#[test]
fn archive_rejects_an_interned_string_expansion_bomb() {
    // 200 effects each refer to one 1 MiB string: 200 MiB decoded from 1 MiB.
    let big = vec![b'a'; 1 << 20];
    let mut body = crafted_header();
    varint(&mut body, 200);
    for _ in 0..200 {
        body.extend_from_slice(&[1, 0, 0, 0]);
    }
    varint(&mut body, 0);
    let bytes = seal(&[&big], &body);
    assert!(bytes.len() < 2 << 20);
    assert_eq!(
        UnitArchive::decode(&bytes).err(),
        Some(ArchiveError::TooLarge)
    );
    // The same archive with a few references decodes.
    let mut body = crafted_header();
    varint(&mut body, 2);
    for _ in 0..2 {
        body.extend_from_slice(&[1, 0, 0, 0]);
    }
    varint(&mut body, 0);
    let small = UnitArchive::decode(&seal(&[&big], &body));
    assert_eq!(small.map(|archive| archive.effects.len()).ok(), Some(2));
}

#[test]
fn archive_rejects_huge_count_fields() {
    // A count above the remaining bytes.
    let mut body = crafted_header();
    varint(&mut body, u64::from(u32::MAX));
    assert_eq!(
        UnitArchive::decode(&seal(&[], &body)).err(),
        Some(ArchiveError::Malformed)
    );
    // A cache entry with more properties than the limit, with enough bytes after it.
    let mut body = crafted_header();
    varint(&mut body, 1);
    body.extend_from_slice(&[2, 0, 1, 0, 0, 0, 0]);
    varint(&mut body, (1 << 16) + 1);
    body.resize(body.len() + (2 << 17), 0);
    assert_eq!(
        UnitArchive::decode(&seal(&[b"STRING"], &body)).err(),
        Some(ArchiveError::Malformed)
    );
    // A string table count above the remaining bytes.
    let mut out = ARCHIVE_MAGIC.to_vec();
    varint(&mut out, u64::from(u32::MAX));
    let digest: [u8; 32] = Sha256::digest(&out).into();
    out.extend_from_slice(&digest);
    assert_eq!(
        UnitArchive::decode(&out).err(),
        Some(ArchiveError::Malformed)
    );
}

/// An archive of `parents` records over one leaf: record `0` is the leaf, and each
/// later record names the children that `children` gives for its index.
fn forest(
    template: &super::UnitRecord,
    count: usize,
    children: impl Fn(usize) -> Vec<u32>,
) -> UnitArchive {
    let records = (0..count)
        .map(|index| super::UnitRecord {
            children: children(index),
            effects: 0..0,
            ..template.clone()
        })
        .collect();
    UnitArchive {
        generation: None,
        records,
        effects: Vec::new(),
    }
}

#[test]
fn archive_rejects_deep_and_shared_children() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    let template = cold
        .archive()?
        .records
        .first()
        .cloned()
        .ok_or("missing record")?;
    let decode = |archive: &UnitArchive| -> Result<_, Box<dyn std::error::Error>> {
        let bytes = archive.encode().map_err(|e| format!("{e:?}"))?;
        Ok(UnitArchive::decode(&bytes).err())
    };
    let chain = |index: usize| {
        index
            .checked_sub(1)
            .map(|child| vec![child as u32])
            .unwrap_or_default()
    };
    // A chain of `MAX_DEPTH` records decodes; one more record is too deep.
    assert_eq!(decode(&forest(&template, MAX_DEPTH, chain))?, None);
    assert_eq!(
        decode(&forest(&template, MAX_DEPTH + 1, chain))?,
        Some(ArchiveError::Malformed)
    );
    // Two parents share record 0.
    let shared = forest(&template, 3, |index| match index {
        0 => Vec::new(),
        _ => vec![0],
    });
    assert_eq!(decode(&shared)?, Some(ArchiveError::Malformed));
    // One parent names record 0 twice.
    let twice = forest(&template, 2, |index| match index {
        0 => Vec::new(),
        _ => vec![0, 0],
    });
    assert_eq!(decode(&twice)?, Some(ArchiveError::Malformed));
    Ok(())
}

#[test]
fn engine_stores_only_archives_that_decode() -> TestResult {
    let fixture = include_fixture()?;
    let cold = fixture.run(None);
    let template = cold
        .archive()?
        .records
        .first()
        .cloned()
        .ok_or("missing record")?;
    let mut engine = UnitEngine::new(
        fixture.host.clone(),
        Arc::new(HostLog::default()),
        None,
        JournalDigest::from_bytes([1; 32]),
        None,
        false,
    );
    let leaf = engine
        .store(template.clone(), Vec::new(), Vec::new())
        .ok_or("leaf")?;
    let parent = engine
        .store(template.clone(), vec![leaf], Vec::new())
        .ok_or("parent")?;
    assert!(
        engine
            .store(template.clone(), vec![leaf], Vec::new())
            .is_none(),
        "a second parent of one record"
    );
    // Build a chain up to `MAX_DEPTH`: the next parent is too deep.
    let mut top = parent;
    for _ in 2..MAX_DEPTH {
        top = engine
            .store(template.clone(), vec![top], Vec::new())
            .ok_or("chain")?;
    }
    assert!(
        engine
            .store(template.clone(), vec![top], Vec::new())
            .is_none()
    );
    let many = super::UnitRecord {
        listfiles: vec![PathBuf::from("/work/x.cmake"); MAX_LISTFILES + 1],
        ..template.clone()
    };
    assert!(engine.store(many, Vec::new(), Vec::new()).is_none());
    let bytes = engine
        .finish(None, JournalDigest::from_bytes([2; 32]))
        .ok_or("archive")?;
    let archive = UnitArchive::decode(&bytes).map_err(|e| format!("{e:?}"))?;
    assert_eq!(archive.records.len(), MAX_DEPTH);
    Ok(())
}

/// The file effects of the records of a run, in archive order.
fn file_effects(run: &Run) -> Result<Vec<UnitEffect>, Box<dyn std::error::Error>> {
    Ok(run
        .archive()?
        .effects
        .into_iter()
        .filter(|effect| {
            matches!(
                effect,
                UnitEffect::WriteFile { .. } | UnitEffect::MakeDir { .. }
            )
        })
        .collect())
}

impl Fixture {
    fn read(&self, name: &str) -> Option<Vec<u8>> {
        self.host
            .read(&self.root.join(name), ReadRange::All { limit: 1 << 24 })
            .ok()
    }

    fn mtime(&self, name: &str) -> Result<rcmake_host::FileTime, Box<dyn std::error::Error>> {
        Ok(self
            .host
            .metadata(&self.root.join(name), Follow::Yes)?
            .mtime)
    }
}

const CONFIGURE_LISTS: &str = "set(G 1)\ninclude(/work/src/gen.cmake)\nprobe(G)\n";

fn configure_fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let fixture = Fixture::new(CONFIGURE_LISTS)?;
    fixture.file(
        "src/gen.cmake",
        "configure_file(/work/src/in.h.in /work/build/gen/out.h)\n",
    )?;
    fixture.file("src/in.h.in", "#define G @G@\n")?;
    Ok(fixture)
}

#[test]
fn configure_file_replay_keeps_an_unchanged_output() -> TestResult {
    let fixture = configure_fixture()?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    assert!(cold.stats.recorded >= 1);
    let output = "build/gen/out.h";
    assert_eq!(
        fixture.read(output).as_deref(),
        Some(b"#define G 1\n".as_slice())
    );
    let effects = file_effects(&cold)?;
    let header = on_root("/work/build/gen/out.h");
    assert!(effects.iter().any(|effect| matches!(
        effect,
        UnitEffect::WriteFile { path, kind: WriteKind::IfDifferent, bytes, .. }
            if path.as_slice() == header.as_bytes() && bytes.as_slice() == b"#define G 1\n"
    )));
    assert!(
        !effects.iter().any(
            |effect| matches!(effect, UnitEffect::WriteFile { path, .. } if path.ends_with(b".tmp"))
        ),
        "the temporary file is not an effect"
    );
    // The compare check of the output is not a host stamp.
    let archive = cold.archive()?;
    assert!(archive.records.iter().all(|record| {
        record
            .host
            .iter()
            .all(|stamp| !format!("{stamp:?}").contains("out.h"))
    }));
    let before = fixture.mtime(output)?;
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    same_output(&cold, &warm);
    assert_eq!(
        fixture.mtime(output)?,
        before,
        "an unchanged output keeps its time"
    );
    let mut warm = warm;
    let template = on_root("/work/src/in.h.in");
    assert!(
        warm.interp
            .cx()
            .project()
            .dir(DirId::ROOT)
            .listfiles
            .iter()
            .any(|file| file.as_slice() == template.as_bytes()),
        "the replay adds the template to the directory listfiles"
    );
    // A deleted output comes back.
    fixture.host.remove_file(&fixture.root.join(output))?;
    let restored = fixture.run(Some(&warm));
    assert_eq!(restored.stats.hits, 1);
    assert_eq!(
        fixture.read(output).as_deref(),
        Some(b"#define G 1\n".as_slice())
    );
    // A changed output is written again.
    fixture.file(output, "#define G 2\n")?;
    let rewritten = fixture.run(Some(&restored));
    assert_eq!(rewritten.stats.hits, 1);
    assert_eq!(
        fixture.read(output).as_deref(),
        Some(b"#define G 1\n".as_slice())
    );
    // A changed variable misses the record, and the live run writes the new value.
    fixture.file(
        "src/CMakeLists.txt",
        &CONFIGURE_LISTS.replace("set(G 1)", "set(G 3)"),
    )?;
    let changed = fixture.run(Some(&rewritten));
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(
        fixture.read(output).as_deref(),
        Some(b"#define G 3\n".as_slice())
    );
    Ok(())
}

#[test]
fn configure_file_keeps_an_earlier_read_of_its_output() -> TestResult {
    let lists = "include(/work/src/gen.cmake)\n";
    let fixture = Fixture::new(lists)?;
    fixture.file("build/out.txt", "old")?;
    fixture.file(
        "src/gen.cmake",
        "file(READ /work/build/out.txt OLD)\nconfigure_file(/work/src/in.txt /work/build/out.txt)\n",
    )?;
    fixture.file("src/in.txt", "new")?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    // The read before the scope stays a stamp of the unit: it saw the old content.
    let archive = cold.archive()?;
    assert!(archive.records.iter().any(|record| {
        record
            .host
            .iter()
            .any(|stamp| format!("{stamp:?}").contains("out.txt"))
    }));
    // The output now holds the new content, so that stamp fails.
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 0);
    Ok(())
}

#[test]
fn file_write_replay_always_writes() -> TestResult {
    let fixture = Fixture::new("include(/work/src/w.cmake)\n")?;
    fixture.file(
        "src/w.cmake",
        "file(WRITE /work/build/w/w.txt \"a\")\nfile(APPEND /work/build/w/w.txt \"b\" \"c\")\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    let output = "build/w/w.txt";
    assert_eq!(fixture.read(output).as_deref(), Some(b"abc".as_slice()));
    let writes: Vec<_> = file_effects(&cold)?
        .into_iter()
        .filter_map(|effect| match effect {
            UnitEffect::WriteFile { kind, bytes, .. } => Some((kind, bytes)),
            _ => None,
        })
        .collect();
    assert_eq!(writes, [(WriteKind::Always, b"abc".to_vec())]);
    let before = fixture.mtime(output)?;
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(fixture.read(output).as_deref(), Some(b"abc".as_slice()));
    assert_ne!(fixture.mtime(output)?, before, "file(WRITE) always writes");
    fixture.host.remove_dir_all(&fixture.root.join("build/w"))?;
    let restored = fixture.run(Some(&warm));
    assert_eq!(restored.stats.hits, 1);
    assert_eq!(fixture.read(output).as_deref(), Some(b"abc".as_slice()));
    Ok(())
}

#[test]
fn file_append_to_an_outside_file_is_opaque() -> TestResult {
    let mut fixture = Fixture::new("include(/work/src/w.cmake)\n")?;
    fixture.explain = true;
    fixture.file("build/log.txt", "x")?;
    fixture.file("src/w.cmake", "file(APPEND /work/build/log.txt \"y\")\n")?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.recorded, 0);
    assert_eq!(cold.stats.opaque, 1);
    assert_eq!(
        fixture.read("build/log.txt").as_deref(),
        Some(b"xy".as_slice())
    );
    let reasons = cold.interp.replay_opaque_reasons();
    assert_eq!(
        reasons
            .first()
            .map(|reason| (reason.reason.as_ref(), reason.units)),
        Some(("append to a file that the unit did not write", 1))
    );
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 0);
    assert_eq!(
        fixture.read("build/log.txt").as_deref(),
        Some(b"xyy".as_slice())
    );
    Ok(())
}

#[test]
fn make_directory_replays_idempotently() -> TestResult {
    let fixture = Fixture::new("include(/work/src/d.cmake)\n")?;
    fixture.file(
        "src/d.cmake",
        "file(MAKE_DIRECTORY /work/build/made/deep)\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    assert_eq!(
        file_effects(&cold)?,
        [UnitEffect::MakeDir {
            path: on_root("/work/build/made/deep").into_bytes()
        }]
    );
    let deep = fixture.root.join("build/made/deep");
    // The directory exists: the replay changes nothing.
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(warm.exit, 0);
    // A deleted directory comes back.
    fixture
        .host
        .remove_dir_all(&fixture.root.join("build/made"))?;
    let restored = fixture.run(Some(&warm));
    assert_eq!(restored.stats.hits, 1);
    assert_eq!(
        fixture.host.metadata(&deep, Follow::Yes)?.kind,
        FileKind::Dir
    );
    // A file in place of the directory makes the record miss.
    fixture
        .host
        .remove_dir_all(&fixture.root.join("build/made"))?;
    fixture.file("build/made/deep", "file")?;
    let blocked = fixture.run(Some(&restored));
    assert_eq!(blocked.stats.hits, 0);
    Ok(())
}

#[test]
fn file_write_above_the_budget_is_opaque() -> TestResult {
    let mut fixture = Fixture::new("include(/work/src/big.cmake)\n")?;
    fixture.explain = true;
    let part = "x".repeat(512 << 10);
    fixture.file(
        "src/big.cmake",
        &format!("file(WRITE /work/build/big.txt \"{part}\" \"{part}\" \"y\")\n"),
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0, "the budget never fails the configure");
    assert_eq!(cold.stats.recorded, 0);
    assert_eq!(cold.stats.opaque, 1);
    assert_eq!(
        fixture.read("build/big.txt").map(|bytes| bytes.len()),
        Some((1 << 20) + 1)
    );
    let reasons = cold.interp.replay_opaque_reasons();
    assert_eq!(
        reasons.first().map(|reason| reason.reason.as_ref()),
        Some("file write above the replay budget")
    );
    Ok(())
}

const SHADOW_WRITE_LISTS: &str = "set(G 1)\ninclude(/work/src/w.cmake)\n";

#[test]
fn shadow_mode_checks_file_effects() -> TestResult {
    let fixture = Fixture::new(SHADOW_WRITE_LISTS)?;
    fixture.file(
        "src/w.cmake",
        "file(WRITE /work/build/g.txt \"${G}\")\nfile(MAKE_DIRECTORY /work/build/sd)\n",
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.stats.opaque, 0);
    let shadow = fixture.configure(Some(&cold), true, false);
    assert_eq!(shadow.exit, 0);
    assert!(shadow.shadow.is_empty(), "{:?}", shadow.shadow);
    assert_eq!(shadow.stats.shadow_verified, 1);
    // A missed read of `G`: the record claims the new value, but its write effect
    // holds the old content. Only the shadow run finds the difference.
    fixture.file(
        "src/CMakeLists.txt",
        &SHADOW_WRITE_LISTS.replace("set(G 1)", "set(G 2)"),
    )?;
    let mut archive = cold.archive()?;
    for record in &mut archive.records {
        for (read, value) in &mut record.state {
            if *read == UnitRead::Variable(b"G".to_vec()) {
                *value = binding_digest(Some(&Binding::Set("2".into())));
            }
        }
    }
    let tampered = Run {
        archive: Some(archive.encode().map_err(|e| format!("{e:?}"))?),
        ..cold
    };
    let mismatch = fixture.configure(Some(&tampered), true, false);
    assert_ne!(mismatch.exit, 0);
    let message = mismatch.shadow.first().ok_or("missing mismatch")?;
    assert!(message.contains("the effects differ"), "{message}");
    Ok(())
}

#[test]
fn explain_counts_opaque_reasons() -> TestResult {
    let mut fixture = Fixture::new("include(/work/src/a.cmake)\ninclude(/work/src/b.cmake)\n")?;
    fixture.file("src/a.cmake", "gprop(X 1)\n")?;
    fixture.file("src/b.cmake", "gprop(Y 1)\n")?;
    let quiet = fixture.run(None);
    assert!(quiet.interp.replay_opaque_reasons().is_empty());
    let stderr = |fixture: &Fixture| {
        String::from_utf8_lossy(&fixture.host.stream_bytes(Stream::Stderr)).into_owned()
    };
    assert!(!stderr(&fixture).contains("RCMAKE_REPLAY_EXPLAIN"));
    fixture.explain = true;
    let explained = fixture.run(None);
    let reasons = explained.interp.replay_opaque_reasons();
    assert_eq!(reasons.len(), 1);
    let reason = reasons.first().ok_or("missing reason")?;
    assert_eq!(reason.reason, "command without a unit contract: gprop");
    assert_eq!(reason.units, 2);
    let printed = stderr(&fixture);
    assert!(
        printed.contains("RCMAKE_REPLAY_EXPLAIN: 2 opaque units"),
        "{printed}"
    );
    assert!(
        printed.contains("command without a unit contract: gprop"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn explain_names_each_opaque_command_and_command_form() -> TestResult {
    let mut fixture = Fixture::new(
        "include(/work/src/a.cmake)\ninclude(/work/src/b.cmake)\n\
         include(/work/src/c.cmake)\ninclude(/work/src/d.cmake)\n",
    )?;
    fixture.file("src/a.cmake", "string(TIMESTAMP T)\n")?;
    fixture.file("src/b.cmake", "string(TIMESTAMP U)\n")?;
    fixture.file(
        "src/c.cmake",
        "file(WRITE /work/build/c.txt CONFIGURE_DEPENDS)\n",
    )?;
    fixture.file("src/d.cmake", "probe(T)\n")?;
    // Without explain mode, the engine keeps no reason.
    let quiet = fixture.run(None);
    assert_eq!(quiet.stats.opaque, 4);
    assert!(quiet.interp.replay_opaque_reasons().is_empty());
    fixture.explain = true;
    let explained = fixture.run(None);
    let reasons: Vec<(&str, u64)> = explained
        .interp
        .replay_opaque_reasons()
        .iter()
        .map(|reason| (reason.reason.as_ref(), reason.units))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("command form without a unit contract: string(TIMESTAMP)", 2),
            (
                "command form without a unit contract: file(WRITE CONFIGURE_DEPENDS)",
                1
            ),
            ("command without a unit contract: probe", 1),
        ]
    );
    Ok(())
}

/// A crafted archive with one effect: a `WriteFile` of `bytes` with kind code `kind`
/// and `digest`, repeated `count` times.
fn crafted_write(kind: u8, bytes: &[u8], digest: &[u8; 32], count: u64) -> Vec<u8> {
    let mut body = crafted_header();
    varint(&mut body, count);
    for _ in 0..count {
        body.push(10);
        varint(&mut body, 0);
        body.extend_from_slice(digest);
        body.push(kind);
        body.push(0);
        varint(&mut body, bytes.len() as u64);
        body.extend_from_slice(bytes);
    }
    varint(&mut body, 0);
    seal(&[b"/work/build/out.txt"], &body)
}

#[test]
fn archive_checks_file_write_effects() {
    let digest = |bytes: &[u8]| *JournalDigest::hash(bytes).as_bytes();
    let good = crafted_write(1, b"text", &digest(b"text"), 1);
    let decoded = UnitArchive::decode(&good).map(|archive| archive.effects);
    assert_eq!(
        decoded.ok(),
        Some(vec![UnitEffect::WriteFile {
            path: b"/work/build/out.txt".to_vec(),
            digest: JournalDigest::hash(b"text"),
            kind: WriteKind::IfDifferent,
            mode: None,
            bytes: b"text".to_vec(),
        }])
    );
    let rejected = |bytes: &[u8]| UnitArchive::decode(bytes).err() == Some(ArchiveError::Malformed);
    assert!(
        rejected(&crafted_write(3, b"text", &digest(b"text"), 1)),
        "unknown kind"
    );
    assert!(
        rejected(&crafted_write(1, b"text", &digest(b"other"), 1)),
        "wrong digest"
    );
    let big = vec![b'x'; (1 << 20) + 1];
    assert!(
        rejected(&crafted_write(2, &big, &digest(&big), 1)),
        "file above 1 MiB"
    );
    let full = vec![b'x'; 1 << 20];
    assert!(
        rejected(&crafted_write(2, &full, &digest(&full), 17)),
        "archive above 16 MiB of file bytes"
    );
    assert!(UnitArchive::decode(&crafted_write(2, &full, &digest(&full), 16)).is_ok());
}

#[test]
fn in_place_configure_file_reads_the_new_template() -> TestResult {
    for output in ["/work/src/f.txt", "/work/src"] {
        let mut fixture = Fixture::new("set(G 1)\ninclude(/work/src/gen.cmake)\n")?;
        fixture.explain = true;
        fixture.file(
            "src/gen.cmake",
            &format!("configure_file(/work/src/f.txt {output})\n"),
        )?;
        fixture.file("src/f.txt", "v @G@\n")?;
        let cold = fixture.run(None);
        assert_eq!(cold.exit, 0);
        assert_eq!(
            fixture.read("src/f.txt").as_deref(),
            Some(b"v 1\n".as_slice())
        );
        assert!(
            cold.interp
                .replay_opaque_reasons()
                .iter()
                .any(|reason| reason.reason == "configure_file() output is its input"),
            "{output}"
        );
        // A user edits the template. The next configure processes the new text.
        fixture.file("src/f.txt", "w @G@\n")?;
        let warm = fixture.run(Some(&cold));
        assert_eq!(warm.exit, 0);
        assert_eq!(warm.stats.hits, 0, "{output}");
        assert_eq!(
            fixture.read("src/f.txt").as_deref(),
            Some(b"w 1\n".as_slice()),
            "{output}"
        );
    }
    Ok(())
}

#[test]
fn configure_file_replay_runs_live_over_a_symbolic_link() -> TestResult {
    let output = "build/gen/out.h";
    for target in ["other/t.h", "other/missing.h"] {
        let fixture = configure_fixture()?;
        let cold = fixture.run(None);
        assert_eq!(cold.exit, 0);
        assert_eq!(cold.stats.opaque, 0);
        let other = fixture.root.join(target);
        if target.ends_with("t.h") {
            fixture.file(target, "keep\n")?;
        } else {
            fixture.host.create_dir_all(&fixture.root.join("other"))?;
        }
        fixture.host.remove_file(&fixture.root.join(output))?;
        fixture.host.symlink(&other, &fixture.root.join(output))?;
        let warm = fixture.run(Some(&cold));
        assert_eq!(warm.exit, 0);
        assert_eq!(warm.stats.hits, 0, "{target}");
        // The live run replaces the link with a regular file.
        assert_eq!(
            fixture
                .host
                .metadata(&fixture.root.join(output), Follow::No)?
                .kind,
            FileKind::File,
            "{target}"
        );
        assert_eq!(
            fixture.read(output).as_deref(),
            Some(b"#define G 1\n".as_slice())
        );
        // The link target does not change.
        if target.ends_with("t.h") {
            assert_eq!(fixture.read(target).as_deref(), Some(b"keep\n".as_slice()));
        } else {
            assert!(fixture.host.metadata(&other, Follow::No).is_err());
        }
    }
    Ok(())
}

#[test]
fn configure_file_replay_runs_live_over_a_changed_read_only_output() -> TestResult {
    let fixture = configure_fixture()?;
    let output = "build/gen/out.h";
    let native = fixture.root.join(output);
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    let mode = fixture.host.metadata(&native, Follow::Yes)?.mode & 0o7777;
    // A read-only output with the same content needs no write, so the unit replays.
    fixture.host.set_permissions(&native, 0o444)?;
    let same = fixture.run(Some(&cold));
    assert_eq!(same.stats.hits, 1);
    assert_eq!(
        fixture.host.metadata(&native, Follow::Yes)?.mode & 0o7777,
        mode
    );
    // A read-only output with other content needs a write, so the unit runs live.
    fixture.file(output, "#define G 9\n")?;
    fixture.host.set_permissions(&native, 0o444)?;
    let changed = fixture.run(Some(&same));
    assert_eq!(changed.exit, 0);
    assert_eq!(changed.stats.hits, 0);
    assert_eq!(
        fixture.read(output).as_deref(),
        Some(b"#define G 1\n".as_slice())
    );
    assert_eq!(
        fixture.host.metadata(&native, Follow::Yes)?.mode & 0o7777,
        mode
    );
    Ok(())
}

#[test]
fn file_configure_over_a_longer_output_replays() -> TestResult {
    let fixture = Fixture::new("include(/work/src/c.cmake)\n")?;
    fixture.file(
        "src/c.cmake",
        "file(CONFIGURE OUTPUT /work/build/c.txt CONTENT short)\n",
    )?;
    let output = "build/c.txt";
    fixture.file(output, "a longer old content")?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    assert_eq!(fixture.read(output).as_deref(), Some(b"short".as_slice()));
    fixture.file(output, "a longer old content")?;
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(fixture.read(output).as_deref(), Some(b"short".as_slice()));
    Ok(())
}

#[test]
fn rewritten_path_replays_after_an_aliased_write() -> TestResult {
    let fixture = Fixture::new("include(/work/src/w.cmake)\n")?;
    fixture.file(
        "src/w.cmake",
        "file(WRITE /work/build/real.txt A)\nfile(WRITE /work/build/link.txt B)\n\
         file(WRITE /work/build/real.txt C)\n",
    )?;
    fixture.file("build/real.txt", "")?;
    fixture.host.symlink(
        &fixture.root.join("build/real.txt"),
        &fixture.root.join("build/link.txt"),
    )?;
    let cold = fixture.run(None);
    assert_eq!(cold.exit, 0);
    assert_eq!(cold.stats.opaque, 0);
    assert_eq!(
        fixture.read("build/real.txt").as_deref(),
        Some(b"C".as_slice())
    );
    let order: Vec<Vec<u8>> = file_effects(&cold)?
        .into_iter()
        .filter_map(|effect| match effect {
            UnitEffect::WriteFile { path, bytes, .. } => Some([path, bytes].concat()),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [
            on_root("/work/build/link.txtB").into_bytes(),
            on_root("/work/build/real.txtC").into_bytes()
        ]
    );
    fixture.file("build/real.txt", "X")?;
    let warm = fixture.run(Some(&cold));
    assert_eq!(warm.stats.hits, 1);
    assert_eq!(
        fixture.read("build/real.txt").as_deref(),
        Some(b"C".as_slice())
    );
    Ok(())
}

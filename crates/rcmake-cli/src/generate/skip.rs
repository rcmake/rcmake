//! F0: skip the Ninja generation when its inputs did not change.
//!
//! A full Ninja generation that completes writes [`SIDECAR`]. The file holds:
//!
//! - the domain digests of the configure state ([`Interp::compute_generation_digests`]),
//! - the rerun edge data of the manifests ([`RerunManifestInfo`]),
//! - a stamp of each host observation of the generation: the files that it read or
//!   wrote, the entry kinds that it queried, the directories that it listed, and the
//!   environment variables that it read,
//! - the text that the generation wrote to the standard streams.
//!
//! A later configure skips the generation when the digests and all stamps are equal.
//! It then writes the recorded text again and refreshes the manifest times for the
//! Ninja rerun rule ([`rcmake_gen_ninja::refresh_after_skip`]).
//!
//! The file is removed before each full generation. It is written only after the
//! generation completes and `CMakeCache.txt` is saved, so a failed generation leaves
//! no file.

use std::path::{Path, PathBuf};

use rcmake_eval::Interp;
use rcmake_eval::journal::GenerationDomainDigests;
use rcmake_gen_ninja::RerunManifestInfo;
use rcmake_host::{Host, ReadRange, WriteMode, path};
use rcmake_model::{GeneratorKind, ProjectModel};

use crate::options::Options;
use crate::persona::Persona;

mod codec;
mod observe;
#[cfg(test)]
pub(in crate::generate) mod tests;
mod trust;

use codec::Sidecar;
pub(crate) use observe::Observer;
use observe::{Probe, Stamp, observe};
use trust::TrustedQueries;

/// The sidecar file, relative to the build directory.
pub(crate) const SIDECAR: &str = "CMakeFiles/rcmake/generation.v1.bin";

/// The measurement report of `RCMAKE_MEASURE_REPLAY=1`, relative to the build directory.
const MEASURE_FILE: &str = "CMakeFiles/rcmake/f0-result.v1.json";

/// The session conditions of a generation skip.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Gate {
    /// Why this session cannot skip the generation.
    blocked: Option<&'static str>,
    /// Whether a full generation of this session records a sidecar.
    record: bool,
    /// Whether to write the measurement report.
    measure: bool,
}

impl Gate {
    /// Return the gate of a configure session.
    ///
    /// `--fresh`, `--graphviz`, `RCMAKE_SKIP_GENERATION=0`, `RCMAKE_REPLAY=0`, and a
    /// configure without incremental evaluation prevent the skip. A full generation
    /// still records a sidecar for the next configure, because these conditions do
    /// not change the generated files. The compatible persona, the oracle mode, the
    /// Ninja fragment cache (`RCMAKE_INCREMENTAL_NINJA=1` and
    /// `RCMAKE_VERIFY_INCREMENTAL_GEN=1`), and instrumentation queries prevent both.
    pub(crate) fn new(
        host: &dyn Host,
        opts: &Options,
        incremental: bool,
        instrumented: bool,
    ) -> Self {
        let env_is = |name: &[u8], value: &[u8]| host.env_get(name).is_some_and(|v| v == value);
        let measure = env_is(b"RCMAKE_MEASURE_REPLAY", b"1");
        let excluded = if opts.persona != Persona::Native {
            Some("persona")
        } else if crate::persona::oracle_mode(host) {
            Some("oracle-mode")
        } else if env_is(b"RCMAKE_INCREMENTAL_NINJA", b"1") {
            Some("incremental-ninja")
        } else if env_is(b"RCMAKE_VERIFY_INCREMENTAL_GEN", b"1") {
            Some("verify-incremental")
        } else if instrumented {
            Some("instrumentation")
        } else {
            None
        };
        if excluded.is_some() {
            return Self {
                blocked: excluded,
                record: false,
                measure,
            };
        }
        let blocked = if opts.fresh {
            Some("fresh")
        } else if opts.graphviz.is_some() {
            Some("graphviz")
        } else if env_is(b"RCMAKE_SKIP_GENERATION", b"0") {
            Some("disabled")
        } else if env_is(b"RCMAKE_REPLAY", b"0") {
            Some("replay-disabled")
        } else if !incremental {
            Some("not-incremental")
        } else {
            None
        };
        Self {
            blocked,
            record: true,
            measure,
        }
    }
}

/// What the generation step does.
pub(crate) enum Plan {
    /// Run the full generation. Record no sidecar.
    Off,
    /// Run the full generation and record a sidecar.
    Record(Box<Recording>),
    /// Skip the generation with this sidecar, after [`apply`].
    Skip(Box<Candidate>),
}

/// The configure state of a full generation that records a sidecar.
pub(crate) struct Recording {
    generator: GeneratorKind,
    digests: GenerationDomainDigests,
    presentation: [u8; 32],
    /// Why the generation is full, for the measurement report.
    reason: &'static str,
    /// Whether to write the measurement report.
    measure: bool,
}

/// A sidecar whose digests and stamps match the current state.
pub(crate) struct Candidate {
    sidecar: Sidecar,
    measure: bool,
}

/// A sidecar to write after the generation completes and the cache is saved.
pub(crate) struct Pending {
    sidecar: Sidecar,
    /// Each probe, and the stamp of a file that the generation only read, from
    /// before its first read.
    probes: Vec<(Probe, Option<Stamp>)>,
    /// Why the generation was full, and whether to write the measurement report.
    reason: &'static str,
    measure: bool,
}

/// Decide whether the generation can be skipped.
///
/// Call this before the rule configurators run. Unless the result is
/// [`Plan::Skip`], the sidecar of the previous generation is removed.
pub(crate) fn plan(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    generator: GeneratorKind,
    gate: Gate,
) -> Plan {
    let decision = decide(interp, host, bin, generator, gate);
    match &decision {
        Ok(_) => {}
        Err((reason, _)) => {
            invalidate(host, bin);
            measure(host, bin, gate.measure, Some(reason));
        }
    }
    match decision {
        Ok(candidate) => Plan::Skip(candidate),
        Err((reason, Some(mut recording))) => {
            recording.reason = reason;
            Plan::Record(recording)
        }
        Err((_, None)) => Plan::Off,
    }
}

type Refusal = (&'static str, Option<Box<Recording>>);

fn decide(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    generator: GeneratorKind,
    gate: Gate,
) -> Result<Box<Candidate>, Refusal> {
    if !gate.record && gate.blocked.is_some() {
        return Err((gate.blocked.unwrap_or("off"), None));
    }
    eligible(interp, generator).map_err(|reason| (reason, None))?;
    let digests = interp.compute_generation_digests();
    if digests.generator_volatile {
        return Err(("generator-volatile", None));
    }
    if digests.filegen_volatile {
        return Err(("filegen-volatile", None));
    }
    let recording = Box::new(Recording {
        generator,
        digests,
        presentation: presentation_key(interp),
        reason: "",
        measure: gate.measure,
    });
    if let Some(reason) = gate.blocked {
        return Err((reason, Some(recording)));
    }
    let trusted = TrustedQueries::new(interp.cx().project(), host, bin);
    match matching_sidecar(host, bin, &recording, &trusted) {
        Ok(sidecar) => Ok(Box::new(Candidate {
            sidecar,
            measure: gate.measure,
        })),
        Err(reason) => Err((reason, Some(recording))),
    }
}

/// Return why the configure state cannot use a sidecar, if it cannot.
fn eligible(interp: &mut Interp, generator: GeneratorKind) -> Result<(), &'static str> {
    if !matches!(
        generator,
        GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig
    ) {
        return Err("generator");
    }
    if !interp.replay_shadow_mismatches().is_empty() {
        return Err("shadow-mismatch");
    }
    let mut cx = interp.cx();
    if cx.diag_engine().error_occurred() {
        return Err("errors");
    }
    let model: &ProjectModel = cx.project();
    if !model.property_prints.is_empty() {
        return Err("property-prints");
    }
    if has_rules(model) {
        return Err("rule-configurators");
    }
    Ok(())
}

/// Return `true` if a file set of the project has a custom rule. A rule
/// configurator runs CMake code during the generation step.
fn has_rules(model: &ProjectModel) -> bool {
    model.targets().any(|(_, target)| {
        target.file_sets.iter().any(|&id| {
            model
                .file_set(id)
                .is_some_and(|set| set.props.get(b"_RCMAKE_RULE").is_some())
        })
    })
}

/// The digest of the settings that change the text of a diagnostic.
fn presentation_key(interp: &mut Interp) -> [u8; 32] {
    let rich = interp.diag_engine().rich_options();
    let state = *interp.cx().diag_state();
    codec::sha256(format!("{rich:?}\n{state:?}").as_bytes())
}

/// Read the sidecar and compare it with the current state.
fn matching_sidecar(
    host: &dyn Host,
    bin: &Path,
    recording: &Recording,
    trusted: &TrustedQueries,
) -> Result<Sidecar, &'static str> {
    let file = bin.join(SIDECAR);
    let data = host
        .read(
            &file,
            ReadRange::All {
                limit: codec::MAX_FILE_BYTES,
            },
        )
        .map_err(|_| "no-sidecar")?;
    let sidecar = codec::decode(&data)?;
    if sidecar.generator != recording.generator {
        return Err("generator-changed");
    }
    if sidecar.presentation != recording.presentation {
        return Err("presentation");
    }
    let (old, new) = (&sidecar.digests, &recording.digests);
    for (domain, equal) in [
        ("digests-build", old.build == new.build),
        ("digests-generator", old.generator == new.generator),
        ("digests-cache", old.cache == new.cache),
        ("digests-filegen", old.filegen == new.filegen),
        ("digests", old == new),
    ] {
        if !equal {
            return Err(domain);
        }
    }
    // The sidecar is a file in the build tree. Before any process starts, each
    // program and working directory that it names must come from the live state.
    if !trusted.admits_restat(&sidecar.rerun) {
        return Err("restat-untrusted");
    }
    if sidecar.stamps.iter().any(|(probe, _)| match probe {
        Probe::Query(query) => !trusted.admits(query),
        _ => false,
    }) {
        return Err("query-untrusted");
    }
    // A cached query could give an old answer for a file that changed on disk.
    host.release_cache();
    if sidecar
        .stamps
        .iter()
        .any(|(probe, stamp)| observe(host, probe) != *stamp)
    {
        return Err("stamps");
    }
    Ok(sidecar)
}

/// Complete a skipped generation: save the cache, refresh the manifest times for
/// the Ninja rerun rule, update the sidecar, and write the recorded output again.
///
/// # Errors
///
/// Return the state for a full generation if the cache cannot be saved or the
/// manifest times cannot be refreshed. The sidecar is then removed.
pub(crate) fn apply(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    candidate: Candidate,
) -> Result<(), Box<Recording>> {
    let Candidate {
        mut sidecar,
        measure: measured,
    } = candidate;
    let refused = |reason: &'static str, sidecar: Sidecar| {
        invalidate(host, bin);
        measure(host, bin, measured, Some(reason));
        Box::new(Recording {
            generator: sidecar.generator,
            digests: sidecar.digests,
            presentation: sidecar.presentation,
            reason,
            measure: measured,
        })
    };
    // The rerun rule compares the manifests with `CMakeCache.txt`. The save keeps the
    // file when its bytes do not change.
    if crate::cache::save(host, bin, interp.cx().cache()).is_err() {
        return Err(refused("cache-save", sidecar));
    }
    if rcmake_gen_ninja::refresh_after_skip(host, bin, &sidecar.rerun).is_err() {
        return Err(refused("refresh", sidecar));
    }
    let reply_dir = bin.join(REPLY_DIR);
    if republish_reply_index(host, &reply_dir, &mut sidecar).is_none() {
        return Err(refused("reply-index", sidecar));
    }
    // The refresh can change the manifest times, and a new reply index replaces the
    // old one. Stamp these files again.
    let manifests: Vec<PathBuf> = sidecar
        .rerun
        .manifests
        .iter()
        .map(|node| node_path(bin, node))
        .collect();
    for (probe, stamp) in &mut sidecar.stamps {
        let changed = match probe {
            Probe::File(file) => manifests.contains(file) || file.parent() == Some(&reply_dir),
            Probe::Kind(file, _) => file.parent() == Some(&reply_dir),
            Probe::Listing(dir) => *dir == reply_dir,
            _ => false,
        };
        if changed {
            *stamp = observe(host, probe);
        }
    }
    if !write_sidecar(host, bin, &sidecar) {
        invalidate(host, bin);
    }
    for (stream, text) in &sidecar.output {
        host.write_out(*stream, text);
    }
    measure(host, bin, measured, None);
    Ok(())
}

impl Recording {
    /// Return the sidecar to write for a generation that completed, or `None` if the
    /// observations of `observer` cannot hold all inputs of the generation.
    pub(crate) fn finish(
        self,
        host: &dyn Host,
        bin: &Path,
        observer: Observer<'_>,
        rerun: Option<RerunManifestInfo>,
    ) -> Option<Box<Pending>> {
        let log = observer.into_log();
        let dropped = |record: &str| {
            measure_record(host, bin, self.measure, self.reason, Some(record));
            None
        };
        if let Some(volatile) = log.volatile {
            return dropped(&format!("volatile:{volatile}"));
        }
        // `refresh_after_skip` does not run Ninja below an output path prefix.
        let Some(rerun) = rerun else {
            return dropped("rerun-missing");
        };
        if !rerun.output_prefix.is_empty() {
            return dropped("output-prefix");
        }
        let mut probes = log.probes;
        // A new executable can write other files.
        if !probes.iter().any(|(probe, _)| *probe == Probe::Exe) {
            probes.push((Probe::Exe, None));
        }
        Some(Box::new(Pending {
            sidecar: Sidecar {
                generator: self.generator,
                digests: self.digests,
                presentation: self.presentation,
                rerun,
                stamps: Vec::new(),
                output: log.output,
            },
            probes,
            reason: self.reason,
            measure: self.measure,
        }))
    }
}

/// Write the sidecar of a completed generation. Call this after `CMakeCache.txt`
/// is saved. A failure leaves no sidecar.
///
/// A file that the generation only read and that changed after its first read
/// leaves no sidecar: the generated files can hold its old content.
pub(crate) fn publish(host: &dyn Host, bin: &Path, pending: Pending) {
    let Pending {
        mut sidecar,
        probes,
        reason,
        measure,
    } = pending;
    let mut stamps = Vec::with_capacity(probes.len());
    for (probe, before) in probes {
        let stamp = observe(host, &probe);
        if before.is_some_and(|before| before != stamp) {
            invalidate(host, bin);
            measure_record(host, bin, measure, reason, Some(&race_reason(&probe)));
            return;
        }
        stamps.push((probe, stamp));
    }
    sidecar.stamps = stamps;
    let dropped = match codec::encode(&sidecar) {
        None => Some("encode-too-large"),
        Some(data) => (!write_sidecar_bytes(host, bin, &data)).then_some("write-failed"),
    };
    if dropped.is_some() {
        invalidate(host, bin);
    }
    measure_record(host, bin, measure, reason, dropped);
}

/// Return the record reason for `probe` that changed during the generation:
/// `query-race:<program>` for a query process, and `read-race:<path>` for every
/// other probe.
fn race_reason(probe: &Probe) -> String {
    match probe {
        Probe::Query(query) => {
            format!("query-race:{}", String::from_utf8_lossy(query.program()))
        }
        _ => format!(
            "read-race:{}",
            probe
                .path()
                .map_or_else(String::new, |file| file.display().to_string())
        ),
    }
}

/// Remove the sidecar.
pub(crate) fn invalidate(host: &dyn Host, bin: &Path) {
    let _ = host.remove_file(&bin.join(SIDECAR));
}

/// Write `sidecar` with a new temporary file and a rename. Return `false` on error.
fn write_sidecar(host: &dyn Host, bin: &Path, sidecar: &Sidecar) -> bool {
    codec::encode(sidecar).is_some_and(|data| write_sidecar_bytes(host, bin, &data))
}

/// Write the encoded sidecar `data` with a new temporary file and a rename. Return
/// `false` on error.
fn write_sidecar_bytes(host: &dyn Host, bin: &Path, data: &[u8]) -> bool {
    let file = bin.join(SIDECAR);
    let Some(dir) = file.parent() else {
        return false;
    };
    if host.create_dir_all(dir).is_err() {
        return false;
    }
    let time = host.now();
    let temp = dir.join(format!(
        ".generation.v1.bin.{}-{}-{}.tmp",
        host.system().pid,
        time.secs,
        time.nanos
    ));
    if host.write(&temp, data, WriteMode::CreateNew).is_err() {
        return false;
    }
    if host.rename(&temp, &file).is_err() {
        let _ = host.remove_file(&temp);
        return false;
    }
    true
}

/// The File API reply directory, relative to the build directory.
const REPLY_DIR: &str = ".cmake/api/v1/reply";

/// Write the File API reply index of the skipped generation again, with a new name.
///
/// Each generation writes a new `index-<time>-<tick>.json` and removes the old
/// index, and clients read the index with the largest name. The index content does
/// not hold a time, so the new index is a copy of the recorded one. Return `None` on
/// a host error.
fn republish_reply_index(host: &dyn Host, reply_dir: &Path, sidecar: &mut Sidecar) -> Option<()> {
    let is_index = |file: &Path| {
        file.parent() == Some(reply_dir)
            && file.file_name().is_some_and(|name| {
                let name = name.as_encoded_bytes();
                name.starts_with(b"index-") && name.ends_with(b".json")
            })
    };
    let Some(old) = sidecar
        .stamps
        .iter()
        .find_map(|(probe, stamp)| match probe {
            Probe::File(file) if is_index(file) && matches!(stamp, Stamp::File { .. }) => {
                Some(file.clone())
            }
            _ => None,
        })
    else {
        return Some(());
    };
    let entries = host.read_dir(reply_dir).ok()?;
    let name = index_name(host.now(), &entries);
    let new = reply_dir.join(&name);
    let bytes = host
        .read(
            &old,
            ReadRange::All {
                limit: codec::MAX_FILE_BYTES,
            },
        )
        .ok()?;
    let pid = host.system().pid;
    let temp = (0..64).find_map(|attempt| {
        let temp = reply_dir.join(format!(".rcmake-{pid}-{attempt}.tmp"));
        host.write(&temp, &bytes, WriteMode::CreateNew)
            .is_ok()
            .then_some(temp)
    })?;
    if host.rename(&temp, &new).is_err() {
        let _ = host.remove_file(&temp);
        return None;
    }
    host.remove_file(&old).ok()?;
    // The old index does not exist any more: replace its probes, so that the sidecar
    // does not grow with each skip.
    sidecar
        .stamps
        .retain(|(probe, _)| probe.path() != Some(old.as_path()));
    let probe = Probe::File(new);
    if !sidecar.stamps.iter().any(|(old, _)| *old == probe) {
        sidecar.stamps.push((probe, Stamp::Missing));
    }
    Some(())
}

/// Return the name of a new File API reply index, as the File API writer of
/// `rcmake-gen-common` gives it: the UTC time, a tick of 100 microseconds, and the
/// first tick that no file of `old` has.
fn index_name(now: rcmake_host::FileTime, old: &[rcmake_host::DirEntry]) -> String {
    let old: std::collections::BTreeSet<&[u8]> =
        old.iter().map(|entry| entry.name.as_slice()).collect();
    let name = |offset: usize| {
        let ticks = usize::try_from(now.nanos / 100_000)
            .unwrap_or(0)
            .saturating_add(offset);
        let seconds = now
            .secs
            .saturating_add(i64::try_from(ticks / 10_000).unwrap_or(0));
        let time = jiff::Timestamp::from_second(seconds).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        format!(
            "index-{}-{:04}.json",
            time.strftime("%Y-%m-%dT%H-%M-%S"),
            ticks % 10_000
        )
    };
    (0..old.len())
        .map(name)
        .find(|candidate| !old.contains(candidate.as_bytes()))
        .unwrap_or_else(|| name(old.len()))
}

/// Return the file of a Ninja node path without an output path prefix.
fn node_path(bin: &Path, node: &[u8]) -> PathBuf {
    let native = path::to_native(node);
    if native.is_absolute() {
        native
    } else {
        bin.join(native)
    }
}

/// Write the measurement report: `"skip"`, or `"full"` and the reason of the full
/// generation.
fn measure(host: &dyn Host, bin: &Path, enabled: bool, full_reason: Option<&str>) {
    if !enabled {
        return;
    }
    let (decision, reason) = match full_reason {
        None => ("skip", "null".to_owned()),
        Some(reason) => ("full", json_string(reason)),
    };
    write_measure(
        host,
        bin,
        &format!("{{\"version\":1,\"f0_decision\":\"{decision}\",\"f0_reason\":{reason}}}\n"),
    );
}

/// Write the measurement report of a full generation that recorded a sidecar:
/// `"written"`, or `"dropped"` and the reason (`dropped`) that no sidecar was
/// written.
fn measure_record(
    host: &dyn Host,
    bin: &Path,
    enabled: bool,
    full_reason: &str,
    dropped: Option<&str>,
) {
    if !enabled {
        return;
    }
    let (decision, reason) = match dropped {
        None => ("written", "null".to_owned()),
        Some(reason) => ("dropped", json_string(reason)),
    };
    write_measure(
        host,
        bin,
        &format!(
            "{{\"version\":1,\"f0_decision\":\"full\",\"f0_reason\":{},\
             \"f0_record_decision\":\"{decision}\",\"f0_record_reason\":{reason}}}\n",
            json_string(full_reason)
        ),
    );
}

/// Return `text` as a JSON string.
fn json_string(text: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            control if u32::from(control) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn write_measure(host: &dyn Host, bin: &Path, json: &str) {
    let file = bin.join(MEASURE_FILE);
    // The report is only a measurement, so a write error does not fail the configure.
    if let Some(dir) = file.parent()
        && host.create_dir_all(dir).is_ok()
    {
        let _ = host.write(&file, json.as_bytes(), WriteMode::TruncateRegular);
    }
}

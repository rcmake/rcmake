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
//! Ninja rerun rule ([`wefti_gen_ninja::refresh_after_skip`]).
//!
//! When only the `rerun` domain changed (the directory listfiles), a
//! single-configuration Ninja build writes the inputs of its rerun edge again
//! ([`wefti_gen_ninja::rewrite_rerun_inputs`]) with the bytes of a full generation,
//! and skips the rest of the generation. An active File API query falls back to a
//! full generation, because the `cmakeFiles` reply lists the listfiles.
//!
//! The file is removed before each full generation. It is written only after the
//! generation completes and `CMakeCache.txt` is saved, so a failed generation leaves
//! no file.

use std::path::{Path, PathBuf};

use wefti_diag::PolicyStatus;
use wefti_eval::Interp;
use wefti_eval::journal::{GenerationDomainDigests, MAX_FILEGEN_REQUESTS};
use wefti_gen_ninja::RerunManifestInfo;
use wefti_genex::ConfigId;
use wefti_host::{Host, ReadRange, Stream, WriteMode, path};
use wefti_model::{GeneratorKind, ProjectModel};
use wefti_resolve::file_sets::file_generate_policy;

use crate::options::Options;
use crate::persona::Persona;

mod codec;
mod leaf;
pub(super) use leaf::Baseline as LeafBaseline;
mod observe;
#[cfg(test)]
pub(in crate::generate) mod tests;
mod trust;

use codec::{FilegenRequestRecord, Sidecar};
pub(crate) use observe::Observer;
use observe::{Probe, Stamp, observe};
use trust::TrustedQueries;

/// The sidecar file, relative to the build directory.
pub(crate) const SIDECAR: &str = "CMakeFiles/wefti/generation.v1.bin";

/// The measurement report of `WEFTI_MEASURE_REPLAY=1`, relative to the build directory.
const MEASURE_FILE: &str = "CMakeFiles/wefti/f0-result.v1.json";

/// The session conditions of a generation skip.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Gate {
    persona: Persona,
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
    /// `--fresh`, `--graphviz`, `WEFTI_SKIP_GENERATION=0`, `WEFTI_REPLAY=0`, and a
    /// configure without incremental evaluation prevent the skip. A full generation
    /// still records a sidecar for the next configure, because these conditions do
    /// not change the generated files. The compatible persona, the oracle mode, the
    /// verification of the Ninja fragment cache (`WEFTI_VERIFY_INCREMENTAL_GEN=1`,
    /// which must render each step), and instrumentation queries prevent both. The
    /// fragment cache itself does not: its file is a hint below `CMakeFiles/wefti`,
    /// which the observer ignores.
    pub(crate) fn new(
        host: &dyn Host,
        opts: &Options,
        incremental: bool,
        instrumented: bool,
    ) -> Self {
        let env_is = |name: &[u8], value: &[u8]| host.env_get(name).is_some_and(|v| v == value);
        let measure = env_is(b"WEFTI_MEASURE_REPLAY", b"1");
        let excluded = if opts.persona != Persona::Native {
            Some("persona")
        } else if crate::persona::oracle_mode(host) {
            Some("oracle-mode")
        } else if instrumented {
            Some("instrumentation")
        } else if env_is(b"WEFTI_VERIFY_INCREMENTAL_GEN", b"1") {
            Some("verify-incremental")
        } else {
            None
        };
        if excluded.is_some() {
            return Self {
                persona: opts.persona,
                blocked: excluded,
                record: false,
                measure,
            };
        }
        let blocked = if opts.fresh {
            Some("fresh")
        } else if opts.graphviz.is_some() {
            Some("graphviz")
        } else if env_is(b"WEFTI_SKIP_GENERATION", b"0") {
            Some("disabled")
        } else if env_is(b"WEFTI_REPLAY", b"0") {
            Some("replay-disabled")
        } else if !incremental {
            Some("not-incremental")
        } else {
            None
        };
        Self {
            persona: opts.persona,
            blocked,
            record: true,
            measure,
        }
    }
}

/// The kind of a skipped generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkipKind {
    /// No file changed.
    All,
    /// Only isolated `file(GENERATE)` outputs changed.
    FilegenOnly,
    /// Only the inputs of the rule that runs the configure again changed.
    RerunOnly,
    /// Re-resolved only the targets whose compile actions changed.
    PartialLeaf,
}

impl SkipKind {
    /// The name of the decision in the configure receipt.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::All => "skip",
            Self::FilegenOnly => "filegen-only",
            Self::RerunOnly => "rerun-only",
            Self::PartialLeaf => "partial-leaf",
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
    /// Update compile actions of the affected leaf targets.
    Partial(Box<Partial>),
}

/// The configure state of a full generation that records a sidecar.
pub(crate) struct Recording {
    generator: GeneratorKind,
    digests: GenerationDomainDigests,
    filegen_requests: Vec<FilegenRequestRecord>,
    presentation: [u8; 32],
    /// Why the generation is full, for the measurement report.
    reason: &'static str,
    /// Whether to write the measurement report.
    measure: bool,
}

/// A sidecar whose digests and stamps match the current state (or differ only in
/// isolated `file(GENERATE ... CONTENT ...)` requests, or only in the listfiles).
pub(crate) struct Candidate {
    sidecar: Sidecar,
    /// Only the `rerun` domain changed: write the rerun edge inputs again.
    rerun_only: bool,
    new_digests: GenerationDomainDigests,
    new_filegen_requests: Vec<FilegenRequestRecord>,
    changed_filegen: Vec<usize>,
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
    configs: &[ConfigId],
) -> Plan {
    let leaf_allowed = generator == GeneratorKind::Ninja
        && leaf::allowed(host, gate.persona)
        && leaf::has_leaf(interp.cx().project());
    let gate = if leaf_allowed && gate.blocked == Some("verify-incremental") {
        Gate {
            record: true,
            ..gate
        }
    } else {
        gate
    };
    let decision = decide(interp, host, bin, generator, gate);
    if leaf_allowed
        && let [config] = configs
        && let Err(("digests-build" | "verify-incremental", Some(recording))) = &decision
        && let Some(mut partial) = Partial::prepare(interp, host, bin, config, recording)
    {
        partial.recording = decision.err().and_then(|(_, recording)| recording);
        invalidate(host, bin);
        return Plan::Partial(Box::new(partial));
    }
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

/// The previous Ninja generation and the selected targets of a leaf update.
pub(crate) struct Partial {
    sidecar: Sidecar,
    baseline: LeafBaseline,
    dirty: Vec<wefti_model::TargetId>,
    recording: Option<Box<Recording>>,
    verify: bool,
}

pub(super) type LeafVerification = leaf::Verify;

impl Partial {
    fn prepare(
        interp: &mut Interp,
        host: &dyn Host,
        bin: &Path,
        config: &ConfigId,
        recording: &Recording,
    ) -> Option<Self> {
        let mut sidecar = read_sidecar(host, bin).ok()?;
        let old = &sidecar.digests;
        let new = &recording.digests;
        if sidecar.generator != GeneratorKind::Ninja
            || sidecar.presentation != recording.presentation
            || !sidecar.output.is_empty()
            || !sidecar.filegen_requests.is_empty()
            || !recording.filegen_requests.is_empty()
            || old.build == new.build
            || (GenerationDomainDigests {
                build: new.build,
                ..old.clone()
            }) != *new
        {
            return None;
        }
        let (baseline, dirty) = sidecar.leaf.take()?.prepare(interp, host, bin, config)?;
        let trusted = TrustedQueries::new(interp.cx().project(), host, bin);
        check_stamps(host, &sidecar, &trusted, true).ok()?;
        check_queries(host, &sidecar).ok()?;
        let verify = super::env_flag(host, b"WEFTI_VERIFY_INCREMENTAL")
            || super::env_flag(host, b"WEFTI_VERIFY_INCREMENTAL_GEN");
        if verify {
            wefti_gen_ninja::validate_skip_manifests(host, bin, &sidecar.rerun).ok()?;
        }
        // Publication authenticates build.ninja and replaces it by rename.
        // The timestamp refresh validates the other output paths before use.
        Some(Self {
            sidecar,
            baseline,
            dirty,
            recording: None,
            verify,
        })
    }

    pub(super) fn apply(
        self,
        interp: &mut Interp,
        host: &dyn Host,
        bin: &Path,
        configs: &[ConfigId],
        phases: crate::profile::PhaseTimer<'_>,
    ) -> (bool, Option<LeafVerification>, Option<Box<Recording>>) {
        let Self {
            mut sidecar,
            mut baseline,
            dirty,
            mut recording,
            verify,
        } = self;
        let [config] = configs else {
            return (false, None, recording);
        };
        if let Some(recording) = &mut recording {
            recording.reason = "partial-leaf-fallback";
        }
        let keep_sources = interp.diag_engine().rich_options().is_some()
            || interp.cx().services().collect_annotations;
        interp.release_evaluation_state(keep_sources);
        // Keep diagnostics from a failed attempt out of the full generation.
        let observer = Observer::read_only(host, bin);
        let Some(manifest) = baseline.splice(interp, &observer, bin, config, &dirty, phases) else {
            return (false, None, recording);
        };
        let log = observer.into_log();
        if !log.output.is_empty() || log.volatile.is_some() {
            return (false, None, recording);
        }
        if let Some(recording) = &recording
            && recording.measure
        {
            let targets = dirty
                .iter()
                .filter_map(|&id| {
                    interp
                        .cx()
                        .project()
                        .target(id)
                        .map(|target| wefti_json::Value::string(target.name.clone()))
                })
                .collect();
            let value = wefti_json::Value::object_from([
                ("targets", wefti_json::Value::Array(targets)),
                ("verify", wefti_json::Value::Bool(verify)),
            ]);
            let _ = host.write(
                &bin.join("CMakeFiles/wefti/f2-result.v1.json"),
                &wefti_json::write_compact(&value),
                WriteMode::TruncateRegular,
            );
        }
        if verify {
            let install = sidecar
                .stamps
                .iter()
                .filter_map(|(probe, _)| match probe {
                    Probe::File(path)
                        if path
                            .file_name()
                            .is_some_and(|name| name == "cmake_install.cmake") =>
                    {
                        Some(path)
                    }
                    _ => None,
                })
                .map(|file| {
                    host.read_regular(file, 16 << 20)
                        .ok()
                        .map(|bytes| (file.clone(), bytes))
                })
                .collect::<Option<Vec<_>>>();
            return (
                false,
                install.map(|install| LeafVerification { manifest, install }),
                recording,
            );
        }
        let Some(record) = &recording else {
            return (false, None, recording);
        };
        let Ok(previous) = host.metadata_fresh(&bin.join("build.ninja"), wefti_host::Follow::No)
        else {
            return (false, None, recording);
        };
        if crate::cache::save(host, bin, interp.cx().cache()).is_err()
            || phases
                .measure(host, crate::profile::ProfilePhase::NinjaRender, || {
                    manifest.publish(host, bin)
                })
                .is_err()
        {
            return (false, None, recording);
        }
        sidecar.leaf = Some(baseline);
        sidecar.digests = record.digests.clone();
        if phases
            .measure(host, crate::profile::ProfilePhase::F0Record, || {
                finish_skip(host, bin, &mut sidecar, &[], Some(previous.mtime))
            })
            .is_err()
        {
            return (false, None, recording);
        }
        if record.measure {
            let _ = host.write(
                &bin.join(MEASURE_FILE),
                b"{\"f0_decision\":\"partial-leaf\",\"f0_reason\":\"none\",\"version\":1}\n",
                WriteMode::TruncateRegular,
            );
        }
        (true, None, None)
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
    let filegen_requests = compute_filegen_requests(interp.cx().project()).unwrap_or_default();
    let recording = Box::new(Recording {
        generator,
        digests,
        filegen_requests,
        presentation: presentation_key(interp),
        reason: "",
        measure: gate.measure,
    });
    if let Some(reason) = gate.blocked {
        return Err((reason, Some(recording)));
    }
    let trusted = TrustedQueries::new(interp.cx().project(), host, bin);
    match matching_sidecar(host, bin, &recording, &trusted).and_then(|(sidecar, changed)| {
        check_queries(host, &sidecar)?;
        Ok((sidecar, changed))
    }) {
        Ok((sidecar, changed_filegen)) => Ok(Box::new(Candidate {
            rerun_only: sidecar.digests.rerun != recording.digests.rerun,
            sidecar,
            new_digests: recording.digests,
            new_filegen_requests: recording.filegen_requests,
            changed_filegen,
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
                .is_some_and(|set| set.props.get(b"_WEFTI_RULE").is_some())
        })
    })
}

/// The digest of the settings that change the text of a diagnostic.
fn presentation_key(interp: &mut Interp) -> [u8; 32] {
    let rich = interp.diag_engine().rich_options();
    let state = *interp.cx().diag_state();
    codec::sha256(format!("{rich:?}\n{state:?}").as_bytes())
}

fn push_len_prefixed(buf: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    buf.push(tag);
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn holds_target_genex(bytes: &[u8]) -> bool {
    bytes
        .windows(b"$<TARGET".len())
        .any(|window| window == b"$<TARGET")
}

fn reads_global_property(bytes: &[u8]) -> bool {
    bytes
        .windows(b"GLOBAL_PROPERTY".len())
        .any(|window| window == b"GLOBAL_PROPERTY")
}

/// Compute per-request `file(GENERATE)` structural and full digests from `model`.
fn compute_filegen_requests(model: &ProjectModel) -> Option<Vec<FilegenRequestRecord>> {
    let props = &model.global.props;
    let count = match props.get(b"_WEFTI_FILE_GENERATE_COUNT") {
        None => return Some(Vec::new()),
        Some(raw) => {
            let parsed = std::str::from_utf8(raw).ok()?.parse::<usize>().ok()?;
            if parsed > MAX_FILEGEN_REQUESTS {
                return None;
            }
            parsed
        }
    };
    let dirs: Vec<_> = model.dirs().map(|(id, _)| id).collect();
    let mut records = Vec::with_capacity(count);
    for request in 0..count {
        let section = format!("_WEFTI_FILE_GENERATE_{request}");
        let get = |suffix: &str| props.get(format!("{section}_{suffix}").as_bytes());
        let dir_raw = get("DIRECTORY")?;
        let dir_idx = std::str::from_utf8(dir_raw).ok()?.parse::<usize>().ok()?;
        let &dir_id = dirs.get(dir_idx)?;
        let argc_raw = get("ARGC")?;
        let argc = std::str::from_utf8(argc_raw).ok()?.parse::<usize>().ok()?;
        if argc < 4 {
            return None;
        }
        let mut args = Vec::with_capacity(argc);
        for arg in 0..argc {
            args.push(get(&format!("ARG{arg}"))?.as_slice());
        }
        let &[b"OUTPUT", output_arg, input_kind, input_arg, ref rest @ ..] = args.as_slice() else {
            return None;
        };
        // Any `$<GLOBAL_PROPERTY:...>` anywhere in the ledger could observe another
        // request's `_WEFTI_FILE_GENERATE_*` entries, so fall back to full generation.
        if args.iter().any(|arg| reads_global_property(arg)) {
            return None;
        }
        let policy = file_generate_policy(model, dir_id, request);
        let policy_bytes: &[u8] = match policy {
            PolicyStatus::New => b"New",
            PolicyStatus::Old => b"Old",
            PolicyStatus::Warn => b"Warn",
        };
        let cmp0189 = get("CMP0189").map_or(&[][..], |v| v.as_slice());
        let mut condition: Option<&[u8]> = None;
        let mut target: Option<&[u8]> = None;
        let mut opt_idx = 0;
        while let Some(&opt) = rest.get(opt_idx) {
            match opt {
                b"CONDITION" => {
                    condition = Some(*rest.get(opt_idx + 1)?);
                    opt_idx += 2;
                }
                b"TARGET" => {
                    target = Some(*rest.get(opt_idx + 1)?);
                    opt_idx += 2;
                }
                b"NEWLINE_STYLE" => {
                    let _ = rest.get(opt_idx + 1)?;
                    opt_idx += 2;
                }
                _ => opt_idx += 1,
            }
        }
        let has_target = target.is_some() || args.iter().any(|arg| holds_target_genex(arg));
        // Only `CONTENT` requests can be re-evaluated in isolation; `INPUT` files are
        // stamped by `Observer` and their permissions may govern output modes.
        let partial_eligible =
            input_kind == b"CONTENT" && !has_target && policy != PolicyStatus::Warn;

        let mut structural_buf = Vec::new();
        push_len_prefixed(&mut structural_buf, 1, dir_raw);
        push_len_prefixed(&mut structural_buf, 2, policy_bytes);
        push_len_prefixed(&mut structural_buf, 3, cmp0189);
        push_len_prefixed(&mut structural_buf, 4, b"OUTPUT");
        push_len_prefixed(&mut structural_buf, 5, output_arg);
        push_len_prefixed(&mut structural_buf, 8, input_kind);
        if input_kind == b"INPUT" {
            push_len_prefixed(&mut structural_buf, 9, input_arg);
        }
        if let Some(cond) = condition {
            push_len_prefixed(&mut structural_buf, 6, cond);
        }
        if let Some(tgt) = target {
            push_len_prefixed(&mut structural_buf, 7, tgt);
        }

        let mut full_buf = Vec::new();
        push_len_prefixed(&mut full_buf, 1, dir_raw);
        push_len_prefixed(&mut full_buf, 2, policy_bytes);
        push_len_prefixed(&mut full_buf, 3, cmp0189);
        push_len_prefixed(&mut full_buf, 4, argc_raw);
        for arg in &args {
            push_len_prefixed(&mut full_buf, 5, arg);
        }
        for frame in 0.. {
            let prefix = format!("FRAME_{frame}");
            let Some(file) = get(&format!("{prefix}_FILE")) else {
                break;
            };
            push_len_prefixed(&mut full_buf, 6, file);
            if let Some(line) = get(&format!("{prefix}_LINE")) {
                push_len_prefixed(&mut full_buf, 7, line);
            }
            if let Some(name) = get(&format!("{prefix}_NAME")) {
                push_len_prefixed(&mut full_buf, 8, name);
            }
            if let Some(deferred) = get(&format!("{prefix}_DEFERRED")) {
                push_len_prefixed(&mut full_buf, 9, deferred);
            }
        }
        records.push(FilegenRequestRecord {
            structural: codec::sha256(&structural_buf),
            full: codec::sha256(&full_buf),
            partial_eligible,
            outputs: Vec::new(),
        });
    }
    Some(records)
}

/// Return the indices of `file(GENERATE)` requests that changed in an isolated,
/// target-independent way, or `None` if a full generation is required.
fn diff_filegen_requests(
    old: &[FilegenRequestRecord],
    new: &[FilegenRequestRecord],
) -> Option<Vec<usize>> {
    if old.len() != new.len() {
        return None;
    }
    let mut changed = Vec::new();
    for (index, (prev, curr)) in old.iter().zip(new.iter()).enumerate() {
        if prev.full == curr.full {
            continue;
        }
        if prev.structural != curr.structural || !prev.partial_eligible || !curr.partial_eligible {
            return None;
        }
        changed.push(index);
    }
    (!changed.is_empty()).then_some(changed)
}

/// Read the sidecar and compare it with the current state.
///
/// Returns the matching sidecar and the sorted list of `file(GENERATE)` request
/// indices that changed in an isolated way (empty for a full `SkipAll`).
fn matching_sidecar(
    host: &dyn Host,
    bin: &Path,
    recording: &Recording,
    trusted: &TrustedQueries,
) -> Result<(Sidecar, Vec<usize>), &'static str> {
    let sidecar = read_sidecar(host, bin)?;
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
    ] {
        if !equal {
            return Err(domain);
        }
    }
    if old.rerun != new.rerun {
        if sidecar.leaf.is_some() {
            // A new rerun edge requires a new authenticated fragment index.
            return Err("digests-rerun");
        }
        rerun_only_allowed(host, bin, &sidecar, recording)?;
    }
    let changed_filegen = if old.filegen == new.filegen {
        let same_rerun = GenerationDomainDigests {
            rerun: new.rerun,
            ..old.clone()
        };
        if same_rerun != *new {
            return Err("digests");
        }
        Vec::new()
    } else if !old.filegen_volatile && !new.filegen_volatile && sidecar.output.is_empty() {
        diff_filegen_requests(&sidecar.filegen_requests, &recording.filegen_requests)
            .ok_or("digests-filegen")?
    } else {
        return Err("digests-filegen");
    };
    wefti_gen_ninja::validate_skip_manifests(host, bin, &sidecar.rerun).map_err(|_| "stamps")?;
    check_stamps(host, &sidecar, trusted, false)?;
    Ok((sidecar, changed_filegen))
}

fn read_sidecar(host: &dyn Host, bin: &Path) -> Result<Sidecar, &'static str> {
    let data = host
        .read(
            &bin.join(SIDECAR),
            ReadRange::All {
                limit: codec::MAX_FILE_BYTES,
            },
        )
        .map_err(|_| "no-sidecar")?;
    codec::decode(&data)
}

fn check_stamps(
    host: &dyn Host,
    sidecar: &Sidecar,
    trusted: &TrustedQueries,
    partial: bool,
) -> Result<(), &'static str> {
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
    // A cached observation could describe a file that changed on disk.
    host.release_cache();
    if sidecar.stamps.iter().any(|(probe, stamp)| match probe {
        Probe::Query(_) => false,
        Probe::Env(name)
            if partial
                && matches!(
                    name.as_slice(),
                    b"WEFTI_VERIFY_INCREMENTAL" | b"WEFTI_VERIFY_INCREMENTAL_GEN"
                ) =>
        {
            false
        }
        _ => observe(host, probe) != *stamp,
    }) {
        return Err("stamps");
    }
    Ok(())
}

fn check_queries(host: &dyn Host, sidecar: &Sidecar) -> Result<(), &'static str> {
    if sidecar
        .stamps
        .iter()
        .any(|(probe, stamp)| matches!(probe, Probe::Query(_)) && observe(host, probe) != *stamp)
    {
        return Err("stamps");
    }
    Ok(())
}

/// Return why a change of only the `rerun` domain needs a full generation, if it
/// does: another generator than single-configuration Ninja, a sidecar without the
/// rerun list data, a `file(GENERATE)` change in the same configure, or an active
/// File API query (the `cmakeFiles` reply lists the listfiles).
fn rerun_only_allowed(
    host: &dyn Host,
    bin: &Path,
    sidecar: &Sidecar,
    recording: &Recording,
) -> Result<(), &'static str> {
    if sidecar.generator != GeneratorKind::Ninja || recording.generator != GeneratorKind::Ninja {
        return Err("digests-rerun");
    }
    if sidecar.rerun_patch.is_none() {
        return Err("digests-rerun");
    }
    if sidecar.digests.filegen != recording.digests.filegen {
        return Err("digests-rerun");
    }
    if host
        .read_dir(&bin.join(QUERY_DIR))
        .is_ok_and(|entries| !entries.is_empty())
    {
        return Err("digests-rerun-fileapi");
    }
    Ok(())
}

/// The File API query directory, relative to the build directory.
const QUERY_DIR: &str = ".cmake/api/v1/query";

/// Return the listfile list of a generation (`GenerationResult::metadata.listfiles`)
/// from the directory listfiles of `model` and the configure inputs of the build
/// graph, with the steps of the resolver: the directory listfiles in order without
/// repeats, without the missing ones when one exists, and then each configure input
/// that the list does not hold.
pub(crate) fn rerun_listfiles(
    model: &ProjectModel,
    host: &dyn Host,
    configure_inputs: &[wefti_base::BString],
) -> Vec<wefti_base::BString> {
    let mut seen = std::collections::HashSet::new();
    let mut listfiles: Vec<wefti_base::BString> = model
        .dirs()
        .flat_map(|(_, dir)| dir.listfiles.iter())
        .filter(|file| seen.insert((*file).clone()))
        .cloned()
        .collect();
    let root = path::to_native(&model.dir(wefti_model::DirId::ROOT).source_dir);
    let exists = |file: &wefti_base::BString| {
        let native = path::to_native(file);
        let full = if native.is_absolute() {
            native
        } else {
            root.join(native)
        };
        host.metadata(&full, wefti_host::Follow::Yes).is_ok()
    };
    if listfiles.iter().any(exists) {
        listfiles.retain(exists);
    }
    let mut held: std::collections::HashSet<wefti_base::BString> =
        listfiles.iter().cloned().collect();
    for input in configure_inputs {
        if held.insert(input.clone()) {
            listfiles.push(input.clone());
        }
    }
    listfiles
}

/// Write the rerun edge inputs again for a skip where only the listfiles changed,
/// and stamp the entry kind of each new listfile: the edge and the time refresh
/// depend on it.
fn apply_rerun_only(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    sidecar: &mut Sidecar,
) -> Result<(), &'static str> {
    let patch = sidecar.rerun_patch.as_deref().ok_or("rerun-patch")?;
    let (listfiles, root) = {
        let mut cx = interp.cx();
        let model: &ProjectModel = cx.project();
        (
            rerun_listfiles(model, host, patch),
            path::to_native(&model.dir(wefti_model::DirId::ROOT).source_dir),
        )
    };
    sidecar.rerun = wefti_gen_ninja::rewrite_rerun_inputs(host, bin, &sidecar.rerun, &listfiles)?;
    for file in &listfiles {
        let native = path::to_native(file);
        let files = if native.is_absolute() {
            vec![native]
        } else {
            vec![root.join(&native), bin.join(&native)]
        };
        for file in files {
            let probe = Probe::Kind(file, true);
            if !sidecar.stamps.iter().any(|(old, _)| *old == probe) {
                let stamp = observe(host, &probe);
                sidecar.stamps.push((probe, stamp));
            }
        }
    }
    Ok(())
}

/// Complete a skipped generation: update any isolated changed `file(GENERATE)`
/// outputs, save the cache, refresh the manifest times for the Ninja rerun rule,
/// update the sidecar, and write the recorded output again.
///
/// # Errors
///
/// Return the state for a full generation if an isolated `file(GENERATE)` update
/// cannot proceed safely, the cache cannot be saved, or the manifest times cannot
/// be refreshed. The sidecar is then removed.
pub(crate) fn apply(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    configs: &[ConfigId],
    candidate: Candidate,
) -> Result<SkipKind, Box<Recording>> {
    let Candidate {
        mut sidecar,
        rerun_only,
        new_digests,
        new_filegen_requests,
        changed_filegen,
        measure: measured,
    } = candidate;
    let refused = |reason: &'static str,
                   generator: GeneratorKind,
                   digests: GenerationDomainDigests,
                   filegen_requests: Vec<FilegenRequestRecord>,
                   presentation: [u8; 32]| {
        invalidate(host, bin);
        measure(host, bin, measured, Some(reason));
        Box::new(Recording {
            generator,
            digests,
            filegen_requests,
            presentation,
            reason,
            measure: measured,
        })
    };
    let updated_filegen_outputs = if changed_filegen.is_empty() {
        Vec::new()
    } else {
        let mut expected_outputs: Vec<(usize, PathBuf)> = Vec::new();
        for &idx in &changed_filegen {
            if let Some(req) = sidecar.filegen_requests.get(idx) {
                for path in &req.outputs {
                    expected_outputs.push((idx, path.clone()));
                }
            }
        }
        expected_outputs.sort_unstable();
        match super::file_generate::write_subset(
            interp.cx().project(),
            configs,
            host,
            &changed_filegen,
            &expected_outputs,
        ) {
            Ok(paths) => {
                sidecar.digests = new_digests.clone();
                for &idx in &changed_filegen {
                    if let (Some(dst), Some(src)) = (
                        sidecar.filegen_requests.get_mut(idx),
                        new_filegen_requests.get(idx),
                    ) {
                        dst.full = src.full;
                    }
                }
                paths
            }
            Err(()) => {
                return Err(refused(
                    "filegen-subset",
                    sidecar.generator,
                    new_digests,
                    new_filegen_requests,
                    sidecar.presentation,
                ));
            }
        }
    };
    // The rerun rule compares the manifests with `CMakeCache.txt`. The save keeps the
    // file when its bytes do not change.
    if crate::cache::save(host, bin, interp.cx().cache()).is_err() {
        return Err(refused(
            "cache-save",
            sidecar.generator,
            new_digests,
            new_filegen_requests,
            sidecar.presentation,
        ));
    }
    if rerun_only {
        if let Err(reason) = apply_rerun_only(interp, host, bin, &mut sidecar) {
            return Err(refused(
                reason,
                sidecar.generator,
                new_digests,
                new_filegen_requests,
                sidecar.presentation,
            ));
        }
        sidecar.digests = new_digests.clone();
    }
    if let Err(reason) = finish_skip(host, bin, &mut sidecar, &updated_filegen_outputs, None) {
        return Err(refused(
            reason,
            sidecar.generator,
            new_digests,
            new_filegen_requests,
            sidecar.presentation,
        ));
    }
    for (stream, text) in &sidecar.output {
        host.write_out(*stream, text);
    }
    measure_kind(host, bin, measured, rerun_only);
    Ok(if rerun_only {
        SkipKind::RerunOnly
    } else if changed_filegen.is_empty() {
        SkipKind::All
    } else {
        SkipKind::FilegenOnly
    })
}

/// Complete a skip after the generated files are current: refresh the manifest
/// times for the Ninja rerun rule, write the File API reply index again, stamp the
/// files that changed again, and write the sidecar. `updated` names the
/// `file(GENERATE)` outputs that the skip wrote.
///
/// # Errors
///
/// Return the reason when the manifest times or the reply index cannot be updated.
fn finish_skip(
    host: &dyn Host,
    bin: &Path,
    sidecar: &mut Sidecar,
    updated: &[PathBuf],
    previous_build_time: Option<wefti_host::FileTime>,
) -> Result<(), &'static str> {
    if wefti_gen_ninja::refresh_after_manifest_replace(
        host,
        bin,
        &sidecar.rerun,
        previous_build_time,
    )
    .is_err()
    {
        return Err("refresh");
    }
    let reply_dir = bin.join(REPLY_DIR);
    if republish_reply_index(host, &reply_dir, sidecar).is_none() {
        return Err("reply-index");
    }
    // The refresh can change the manifest times, isolated `file(GENERATE)` updates
    // rewrite their output files, and a new reply index replaces the old one. Stamp
    // these files again.
    let mut restamp: std::collections::HashSet<PathBuf> = sidecar
        .rerun
        .manifests
        .iter()
        .map(|node| node_path(bin, node))
        .collect();
    restamp.extend(updated.iter().cloned());
    for (probe, stamp) in &mut sidecar.stamps {
        let changed = match probe {
            Probe::File(file) => restamp.contains(file) || file.parent() == Some(&reply_dir),
            Probe::Kind(file, _) => file.parent() == Some(&reply_dir),
            Probe::Listing(dir) => *dir == reply_dir,
            _ => false,
        };
        if changed {
            *stamp = observe(host, probe);
        }
    }
    if !write_sidecar(host, bin, sidecar) {
        invalidate(host, bin);
    }
    Ok(())
}

/// Verify the sidecar for a no-op configure (R0). The no-op record of the previous
/// configure gave `digests`, the digests of the final configure state, and this
/// configure does not evaluate the listfiles.
///
/// The sidecar must hold the same digests, the same presentation settings, and
/// non-process stamps that all hold. The programs that the skip may run come from the cache,
/// because no listfile code ran.
///
/// # Errors
///
/// Return the reason that the generation cannot be skipped.
pub(crate) fn noop_candidate(
    interp: &mut Interp,
    host: &dyn Host,
    bin: &Path,
    source: &Path,
    digests: &GenerationDomainDigests,
    gate: Gate,
) -> Result<Box<Candidate>, &'static str> {
    if let Some(reason) = gate.blocked {
        return Err(reason);
    }
    let Some(generator) = interp.cx().project().generator else {
        return Err("generator");
    };
    if !matches!(
        generator,
        GeneratorKind::Ninja | GeneratorKind::NinjaMultiConfig
    ) {
        return Err("generator");
    }
    if digests.generator_volatile || digests.filegen_volatile {
        return Err("volatile");
    }
    let recording = Recording {
        generator,
        digests: digests.clone(),
        filegen_requests: Vec::new(),
        presentation: presentation_key(interp),
        reason: "",
        measure: gate.measure,
    };
    let trusted = TrustedQueries::from_cache(interp.cx().cache(), host, bin, source);
    let (sidecar, changed_filegen) = matching_sidecar(host, bin, &recording, &trusted)?;
    if !changed_filegen.is_empty() || sidecar.digests != recording.digests {
        return Err("digests");
    }
    Ok(Box::new(Candidate {
        sidecar,
        rerun_only: false,
        new_digests: recording.digests,
        new_filegen_requests: Vec::new(),
        changed_filegen,
        measure: gate.measure,
    }))
}

/// Verify the process stamps of a validated no-op candidate.
pub(crate) fn check_noop_queries(
    host: &dyn Host,
    candidate: &Candidate,
) -> Result<(), &'static str> {
    check_queries(host, &candidate.sidecar)
}

/// Complete the skipped generation of a no-op configure (R0), as [`apply`] does
/// without the cache save: the no-op check found the saved cache current. Return
/// the text that the recorded generation wrote, for the caller to write after the
/// configure text.
///
/// # Errors
///
/// Return the reason when the skip cannot complete. The sidecar is then removed.
pub(crate) fn apply_noop(
    host: &dyn Host,
    bin: &Path,
    candidate: Box<Candidate>,
) -> Result<Vec<(Stream, Vec<u8>)>, &'static str> {
    let Candidate {
        mut sidecar,
        measure: measured,
        ..
    } = *candidate;
    if let Err(reason) = finish_skip(host, bin, &mut sidecar, &[], None) {
        invalidate(host, bin);
        measure(host, bin, measured, Some(reason));
        return Err(reason);
    }
    measure(host, bin, measured, None);
    Ok(sidecar.output)
}

impl Recording {
    /// Return the sidecar to write for a generation that completed, or `None` if the
    /// observations of `observer` cannot hold all inputs of the generation.
    pub(super) fn finish(
        mut self,
        host: &dyn Host,
        bin: &Path,
        observer: Observer<'_>,
        (rerun, rerun_patch, leaf): (
            Option<RerunManifestInfo>,
            Option<Vec<wefti_base::BString>>,
            Option<LeafBaseline>,
        ),
        filegen_outputs: Vec<(usize, PathBuf)>,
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
        for (request_index, path) in filegen_outputs {
            if let Some(record) = self.filegen_requests.get_mut(request_index) {
                record.outputs.push(path);
            }
        }
        for record in &mut self.filegen_requests {
            record.outputs.sort_unstable();
            record.outputs.dedup();
            if record
                .outputs
                .iter()
                .any(|file| log.external_reads.contains(file))
            {
                record.partial_eligible = false;
            }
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
                filegen_requests: self.filegen_requests,
                presentation: self.presentation,
                rerun,
                rerun_patch,
                leaf,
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
        let temp = reply_dir.join(format!(".wefti-{pid}-{attempt}.tmp"));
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
/// `wefti-gen-common` gives it: the UTC time, a tick of 100 microseconds, and the
/// first tick that no file of `old` has.
fn index_name(now: wefti_host::FileTime, old: &[wefti_host::DirEntry]) -> String {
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

/// Write the measurement report of a skip: `"skip"`, or `"rerun-only"` for a skip
/// that wrote the rerun edge inputs again.
fn measure_kind(host: &dyn Host, bin: &Path, enabled: bool, rerun_only: bool) {
    if !enabled || !rerun_only {
        measure(host, bin, enabled, None);
        return;
    }
    write_measure(
        host,
        bin,
        "{\"version\":1,\"f0_decision\":\"rerun-only\",\"f0_reason\":null}\n",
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

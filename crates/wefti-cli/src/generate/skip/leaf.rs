//! Sidecar data for partial Ninja generation.

use std::path::{Path, PathBuf};

use wefti_base::BString;
use wefti_eval::Interp;
use wefti_genex::ConfigId;
use wefti_host::{FileKind, Follow, Host, ReadRange, path};
use wefti_model::{DirId, TargetId};
use wefti_resolve::incremental::leaf::{Snapshot, TargetInputs, resolve_compiles, snapshot};
use wefti_resolve::{BuildStep, GenerationResult};

use super::codec::{Reader, Writer, list_for, sha256};

/// Compile step identity in the authenticated fragment index.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Compile {
    step: usize,
    object: BString,
}

/// Inputs and lowered step identities that a later leaf update can reuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::generate) struct Baseline {
    model: [u8; 32],
    root: [u8; 32],
    manifest: [u8; 32],
    targets: Snapshot,
    compiles: Vec<Vec<Compile>>,
}

fn root_digest(interp: &mut Interp, host: &dyn Host) -> Option<[u8; 32]> {
    let file =
        path::to_native(&interp.cx().project().dir(DirId::ROOT).source_dir).join("CMakeLists.txt");
    let key = path::from_native_cmake(&file);
    if let Some(digest) = interp
        .listfile_digests()
        .and_then(|digests| digests.get(&key))
    {
        return Some(*digest.as_bytes());
    }
    let bytes = host.read(&file, ReadRange::All { limit: 1 << 20 }).ok()?;
    Some(sha256(&bytes))
}

fn no_query(host: &dyn Host, bin: &Path) -> bool {
    let query = bin.join(".cmake/api/v1/query");
    match host.metadata(&query, Follow::No) {
        Err(error) => error.kind == std::io::ErrorKind::NotFound,
        Ok(metadata) if metadata.kind == FileKind::Dir => host
            .read_dir(&query)
            .is_ok_and(|entries| entries.is_empty()),
        _ => false,
    }
}

pub(super) fn allowed(host: &dyn Host, persona: crate::persona::Persona) -> bool {
    persona == crate::persona::Persona::Native
        && host.system().sysname != b"Windows"
        && !super::super::env_flag(host, b"WEFTI_NO_INCREMENTAL")
        && !crate::persona::oracle_mode(host)
        && host
            .env_get(b"WEFTI_INCREMENTAL_NINJA")
            .is_none_or(|setting| setting != b"0")
}

pub(super) fn has_leaf(model: &wefti_model::ProjectModel) -> bool {
    model
        .dirs()
        .any(|(id, dir)| id != DirId::ROOT && dir.children.is_empty() && !dir.targets.is_empty())
}

impl Baseline {
    pub(in crate::generate) fn record(
        interp: &mut Interp,
        host: &dyn Host,
        bin: &Path,
        result: &GenerationResult,
        persona: crate::persona::Persona,
    ) -> Option<Self> {
        if !allowed(host, persona) || !no_query(host, bin) || result.resolved_model.is_some() {
            return None;
        }
        let [graph] = result.graphs.as_slice() else {
            return None;
        };
        if !graph.pch_details.is_empty()
            || !graph.compile_launchers.is_empty()
            || !graph.compile_db_commands.is_empty()
            || !result.compile_inputs.is_empty()
            || graph.steps.iter().any(|step| match step {
                BuildStep::Compile { modmap, dyndep, .. } => modmap.is_some() || dyndep.is_some(),
                BuildStep::Link { .. } => false,
                _ => true,
            })
            || result
                .targets
                .iter()
                .flat_map(|target| &target.compile_groups)
                .any(|group| !matches!(group.language.as_slice(), b"C" | b"CXX"))
        {
            return None;
        }
        let model = interp.leaf_generation_layout()?;
        let root = root_digest(interp, host)?;
        let targets = {
            let mut cx = interp.cx();
            let model = cx.project();
            if !has_leaf(model) {
                return None;
            }
            snapshot(model, &graph.config)?
        };
        let manifest = wefti_gen_ninja::manifest_digest(host, bin)?;
        let mut compiles = vec![Vec::new(); targets.targets.len()];
        for (&id, target) in graph.target_ids.iter().zip(&graph.targets) {
            let steps = compiles.get_mut(id.index())?;
            for &step in &target.steps {
                if let Some(BuildStep::Compile { object, .. }) = graph.steps.get(step) {
                    steps.push(Compile {
                        step,
                        object: object.clone(),
                    });
                }
            }
        }
        Some(Self {
            model,
            root,
            manifest,
            targets,
            compiles,
        })
    }

    pub(super) fn prepare(
        mut self,
        interp: &mut Interp,
        host: &dyn Host,
        bin: &Path,
        config: &ConfigId,
    ) -> Option<(Self, Vec<TargetId>)> {
        if !no_query(host, bin)
            || self.root != root_digest(interp, host)?
            || Some(self.model) != interp.leaf_generation_layout()
        {
            return None;
        }
        let mut cx = interp.cx();
        let model = cx.project();
        let targets = snapshot(model, config)?;
        let dirty = targets.dirty(&self.targets, model)?;
        self.targets = targets;
        Some((self, dirty))
    }

    pub(super) fn splice(
        &mut self,
        interp: &mut Interp,
        host: &dyn Host,
        bin: &Path,
        config: &ConfigId,
        dirty: &[TargetId],
        phases: crate::profile::PhaseTimer<'_>,
    ) -> Option<wefti_gen_ninja::LeafManifest> {
        use crate::profile::ProfilePhase;
        let start = host.monotonic();
        let graph = resolve_compiles(
            interp.cx().project(),
            host,
            config,
            dirty,
            &|lower_start, lower_end| {
                if let Some(profile) = phases.0 {
                    profile.record_phase(ProfilePhase::Resolve, start, lower_start);
                    profile.record_phase(ProfilePhase::Lower, lower_start, lower_end);
                }
            },
        )
        .ok()?;
        let mut updates = Vec::new();
        for &id in dirty {
            let previous = self.compiles.get(id.index())?;
            let current = graph
                .target_ids
                .iter()
                .position(|&target| target == id)
                .and_then(|index| graph.targets.get(index));
            let compiles: Vec<_> = current
                .into_iter()
                .flat_map(|target| &target.steps)
                .filter_map(|&step| match graph.steps.get(step)? {
                    BuildStep::Compile {
                        object,
                        invocation,
                        modmap: None,
                        dyndep: None,
                        ..
                    } => Some((object, invocation)),
                    _ => None,
                })
                .collect();
            if previous.len() != compiles.len() {
                return None;
            }
            for (previous, (object, invocation)) in previous.iter().zip(compiles) {
                if &previous.object != object {
                    return None;
                }
                updates.push(wefti_gen_ninja::LeafCompile {
                    step: previous.step,
                    object,
                    invocation,
                });
            }
        }
        updates.sort_unstable_by_key(|update| update.step);
        let report = |phase, start, end| {
            if let Some(recorder) = phases.0 {
                let phase = match phase {
                    wefti_gen_ninja::NinjaPhase::FragmentCache => ProfilePhase::FragmentCache,
                    wefti_gen_ninja::NinjaPhase::Render => ProfilePhase::NinjaRender,
                };
                recorder.record_phase(phase, start, end);
            }
        };
        let profile = phases
            .0
            .map(|_| &report as &wefti_gen_ninja::NinjaPhaseProfiler<'_>);
        let manifest =
            wefti_gen_ninja::splice_leaf_compiles(host, bin, self.manifest, &updates, profile)?;
        self.manifest = manifest.digest();
        Some(manifest)
    }

    pub(super) fn encode(&self, out: &mut Writer) -> Option<()> {
        out.digest(&self.model);
        out.digest(&self.root);
        out.digest(&self.manifest);
        out.len(self.targets.targets.len())?;
        for (idx, target) in self.targets.targets.iter().enumerate() {
            for digest in [
                &target.layout,
                &target.private,
                &target.interface,
                &target.properties,
            ] {
                out.digest(digest);
            }
            for edges in [
                self.targets.links.get(idx)?,
                self.targets.references.get(idx)?,
            ] {
                out.len(edges.len())?;
                for &target in edges {
                    out.len(target)?;
                }
            }
            let compiles = self.compiles.get(idx)?;
            out.len(compiles.len())?;
            for compile in compiles {
                out.len(compile.step)?;
                out.path(&compile.object)?;
            }
        }
        Some(())
    }

    pub(super) fn decode(input: &mut Reader<'_>) -> Result<Self, &'static str> {
        let model = input.digest()?;
        let root = input.digest()?;
        let manifest = input.digest()?;
        let count = input.count()?;
        let mut targets = Snapshot {
            targets: list_for(count),
            links: list_for(count),
            references: list_for(count),
        };
        let mut compiles = list_for(count);
        for _ in 0..count {
            targets.targets.push(TargetInputs {
                layout: input.digest()?,
                private: input.digest()?,
                interface: input.digest()?,
                properties: input.digest()?,
            });
            for list in [&mut targets.links, &mut targets.references] {
                let len = input.count()?;
                let mut entries = list_for(len);
                for _ in 0..len {
                    let target = input.u32()? as usize;
                    if target >= count {
                        return Err("sidecar-corrupt");
                    }
                    entries.push(target);
                }
                list.push(entries);
            }
            let len = input.count()?;
            let mut entries = list_for(len);
            for _ in 0..len {
                entries.push(Compile {
                    step: input.u32()? as usize,
                    object: input.path()?,
                });
            }
            compiles.push(entries);
        }
        Ok(Self {
            model,
            root,
            manifest,
            targets,
            compiles,
        })
    }
}

/// Compare a partial manifest and preserved install scripts against full output.
pub(in crate::generate) struct Verify {
    pub(super) manifest: wefti_gen_ninja::LeafManifest,
    pub(super) install: Vec<(PathBuf, Vec<u8>)>,
}

impl Verify {
    pub(in crate::generate) fn check(&self, host: &dyn Host, bin: &Path) -> Result<(), String> {
        let compare = |file: &Path, expected: &[u8]| {
            let actual = host
                .read_regular(file, expected.len() as u64)
                .map_err(|error| error.to_string())?;
            if actual != expected {
                return Err(format!(
                    "Partial Ninja generation differs from full generation in {}.",
                    file.display()
                ));
            }
            Ok(())
        };
        compare(&bin.join("build.ninja"), self.manifest.bytes())?;
        for (file, expected) in &self.install {
            compare(file, expected)?;
        }
        Ok(())
    }
}

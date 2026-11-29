use indexmap::{IndexMap, IndexSet};
use rcmake_base::{BString, hash::HashAlgo, truth};
use rcmake_model::{DirId, ProjectModel, Target, TargetId, TargetKind};

use crate::lower::{
    artifacts::{build_relative, compile_pdb_path, model_path},
    definition, join, language_flags, msvc_debug_options,
    shell::{direct, simple_args},
};
use crate::{
    BuildGraph, BuildStep, CompileGroup, CustomStep, GraphTarget, ResolveError, ResolvedTarget,
    sources::TargetInputs, usage::UsageResolver,
};

use super::{Plans, skip_unit, write_source};

#[derive(Default)]
pub(in crate::lower) struct Copies {
    databases: IndexMap<(TargetId, usize), Database>,
    requests: IndexMap<BString, Request>,
}

pub(in crate::lower) struct Database {
    pub(in crate::lower) path: BString,
    pub(in crate::lower) stamp: Option<BString>,
}

struct Request {
    name: BString,
    script: BString,
    stamp: BString,
    lock: BString,
    provider: TargetId,
    from: BString,
    to: BString,
    idb: bool,
    copy: bool,
    consumers: IndexSet<TargetId>,
}

impl Copies {
    pub(in crate::lower) fn new(
        model: &ProjectModel,
        local: &[(&Target, &ResolvedTarget)],
        inputs: &IndexMap<TargetId, TargetInputs>,
        plans: &Plans,
        usage: &mut UsageResolver<'_>,
    ) -> Result<Self, ResolveError> {
        let mut copies = Self::default();
        if usage.source_paths().is_none() {
            return Ok(copies);
        }
        let root = &model.dir(DirId::ROOT).binary_dir;
        for &(target, resolved) in local {
            if !definition(model, target.dir, b"CMAKE_PCH_COPY_COMPILE_PDB")
                .is_some_and(|value| truth::is_on(value))
            {
                continue;
            }
            let mut seen = IndexSet::new();
            for unit in &resolved.compile_units {
                let Some(group) = resolved.compile_groups.get(unit.group) else {
                    continue;
                };
                if skip_unit(model, target, unit, inputs.get(&resolved.id))
                    || !seen.insert(unit.group)
                {
                    continue;
                }
                let Some((provider, pch)) = plans.find(model, target, resolved, &group.language)?
                else {
                    continue;
                };
                if !pch.iter().any(|plan| plan.companion_object.is_some()) {
                    continue;
                }
                let Some(owner) = model.target(provider) else {
                    continue;
                };
                let from =
                    compile_pdb_path(model, owner, Some(provider), true, &resolved.config, usage)?;
                if provider == resolved.id {
                    copies.databases.insert(
                        (resolved.id, unit.group),
                        Database {
                            path: from,
                            stamp: None,
                        },
                    );
                    continue;
                }
                let Some(idb) = debug_format(model, target, resolved, group)? else {
                    continue;
                };
                let local = compile_pdb_path(
                    model,
                    target,
                    Some(resolved.id),
                    false,
                    &resolved.config,
                    usage,
                )?;
                let dir = if local.ends_with(b"/") {
                    &local
                } else {
                    model_path(&local).parent()
                };
                let from = model_path(&join(root, &from)).normalize();
                let to =
                    model_path(&join(root, &join(dir, model_path(&from).filename()))).normalize();
                let key = path_key(model, target, &to);
                let copy = key != path_key(model, target, &from);
                let request = copies.requests.entry(key.clone()).or_insert_with(|| {
                    let identity = [key.as_slice(), b"\0", owner.name.as_slice()].concat();
                    let digest = HashAlgo::Sha256.hex_digest(&identity);
                    let lock_digest = HashAlgo::Sha256.hex_digest(&key);
                    let shared_dir = b"CMakeFiles/rcmake-pch-pdb";
                    let dir = join(shared_dir, &resolved.config.0);
                    Request {
                        name: format!("rcmake-pch-pdb-{digest}").into(),
                        script: join(&dir, format!("{digest}.cmake").as_bytes()),
                        stamp: join(&dir, format!("{digest}.stamp").as_bytes()),
                        lock: join(shared_dir, format!("{lock_digest}.lock").as_bytes()),
                        provider,
                        from,
                        to,
                        idb,
                        copy,
                        consumers: IndexSet::new(),
                    }
                });
                if request.provider != provider {
                    let first = model.target(request.provider).map(|target| &target.name);
                    return Err(ResolveError::Message(
                        format!(
                            "The PCH providers {} and {} use the same compile PDB destination {}.",
                            first.cloned().unwrap_or_default(),
                            owner.name,
                            request.to,
                        )
                        .into(),
                    ));
                }
                request.idb |= idb;
                request.consumers.insert(resolved.id);
                copies.databases.insert(
                    (resolved.id, unit.group),
                    Database {
                        path: build_relative(model, &request.to),
                        stamp: request.copy.then(|| request.stamp.clone()),
                    },
                );
            }
        }
        Ok(copies)
    }

    pub(in crate::lower) fn database(&self, target: TargetId, group: usize) -> Option<&Database> {
        self.databases.get(&(target, group))
    }

    pub(in crate::lower) fn add_steps(
        self,
        model: &ProjectModel,
        target_indices: &IndexMap<TargetId, usize>,
        graph: &mut BuildGraph,
        usage: &UsageResolver<'_>,
    ) -> Result<(), ResolveError> {
        let Some(host) = usage.source_paths().map(|paths| paths.host) else {
            return Ok(());
        };
        let root = &model.dir(DirId::ROOT).binary_dir;
        for request in self.requests.into_values() {
            if !request.copy {
                continue;
            }
            let Some((provider_index, provider)) = target_indices
                .get(&request.provider)
                .copied()
                .zip(model.target(request.provider))
            else {
                continue;
            };
            let mut depends = completion_files(graph, provider_index, provider.kind);
            if depends.is_empty() {
                return Err(ResolveError::Message(
                    format!("The PCH provider {} has no build output.", provider.name).into(),
                ));
            }
            let script_path = join(root, &request.script);
            let stamp_path = join(root, &request.stamp);
            let lock_path = join(root, &request.lock);
            write_source(host, &script_path, &request.script(&stamp_path, &lock_path))?;
            let mut byproducts = vec![build_relative(model, &request.to)];
            if request.idb {
                byproducts.push(build_relative(model, &with_extension(&request.to, b".idb")));
            }
            let program = definition(model, provider.dir, b"CMAKE_COMMAND")
                .cloned()
                .unwrap_or_else(|| "cmake".into());
            let step = graph.steps.len();
            graph.pch_pdb_provider_outputs.insert(step, depends.clone());
            depends.push(request.script);
            graph.steps.push(BuildStep::Custom(CustomStep {
                outputs: vec![request.stamp],
                byproducts,
                depends,
                invocations: vec![direct(vec![program, "-P".into(), script_path], None)],
                comment: Some("Copy the compiler program database".into()),
                ..Default::default()
            }));

            let index = graph.targets.len();
            graph.pch_pdb_targets.insert(index);
            graph.targets.push(GraphTarget {
                name: request.name,
                steps: vec![step],
                depends: vec![provider_index],
                in_all: false,
            });
            for consumer in request.consumers {
                if let Some(target) = target_indices
                    .get(&consumer)
                    .and_then(|&index| graph.targets.get_mut(index))
                {
                    target.depends.push(index);
                }
            }
        }
        Ok(())
    }
}

impl Request {
    fn script(&self, stamp: &[u8], lock: &[u8]) -> BString {
        let mut text = BString::from("cmake_minimum_required(VERSION 4.5)\nfile(MAKE_DIRECTORY ");
        quote(&mut text, model_path(&self.to).parent());
        text.extend_from_slice(b")\nfile(LOCK ");
        quote(&mut text, lock);
        text.extend_from_slice(b" GUARD PROCESS TIMEOUT 30)\n");
        copy_file(&mut text, &self.from, &self.to);
        if self.idb {
            copy_file(
                &mut text,
                &with_extension(&self.from, b".idb"),
                &with_extension(&self.to, b".idb"),
            );
        }
        text.extend_from_slice(b"set(stamp ");
        quote(&mut text, stamp);
        text.extend_from_slice(
            br#")
if(copied OR NOT EXISTS "${stamp}")
  file(TOUCH "${stamp}")
endif()
"#,
        );
        text
    }
}

fn completion_files(graph: &BuildGraph, index: usize, kind: TargetKind) -> Vec<BString> {
    let steps = graph
        .targets
        .get(index)
        .into_iter()
        .flat_map(|target| &target.steps)
        .filter_map(|&step| graph.steps.get(step));
    if kind == TargetKind::ObjectLibrary {
        return steps
            .filter_map(|step| match step {
                BuildStep::Compile { object, .. } => Some(object.clone()),
                _ => None,
            })
            .collect();
    }
    steps
        .filter_map(|step| match step {
            BuildStep::Link { step, .. } => Some(step.output.clone()),
            _ => None,
        })
        .collect()
}

fn path_key(model: &ProjectModel, target: &Target, path: &BString) -> BString {
    if definition(model, target.dir, b"CMAKE_SYSTEM_NAME")
        .is_some_and(|name| name.starts_with(b"Windows"))
    {
        match std::str::from_utf8(path) {
            Ok(path) => path
                .chars()
                .map(windows_path_uppercase)
                .collect::<String>()
                .into(),
            Err(_) => path.to_ascii_uppercase().into(),
        }
    } else {
        path.clone()
    }
}

fn windows_path_uppercase(ch: char) -> char {
    if ch > '\u{ffff}' {
        return ch;
    }
    let mut uppercase = ch.to_uppercase();
    match (uppercase.next(), uppercase.next()) {
        (Some(upper), None) if upper <= '\u{ffff}' => upper,
        _ => ch,
    }
}

#[cfg(test)]
#[test]
fn windows_path_uppercase_uses_one_code_unit_per_character() {
    let key = |path: &str| path.chars().map(windows_path_uppercase).collect::<String>();
    assert_eq!(key("ärea"), key("ÄREA"));
    assert_ne!(key("İ"), key("i\u{0307}"));
    assert_ne!(key("ß"), key("ss"));
}

fn copy_file(text: &mut BString, from: &[u8], to: &[u8]) {
    text.extend_from_slice(b"set(from ");
    quote(text, from);
    text.extend_from_slice(b")\nset(to ");
    quote(text, to);
    text.extend_from_slice(
        br#")
if(NOT EXISTS "${from}" OR NOT EXISTS "${to}" OR NOT "${to}" IS_NEWER_THAN "${from}")
  foreach(attempt RANGE 1 30)
    file(COPY_FILE "${from}" "${to}" RESULT result INPUT_MAY_BE_RECENT)
    if(result STREQUAL "0")
      break()
    endif()
    if(attempt LESS 30)
      execute_process(COMMAND "${CMAKE_COMMAND}" -E sleep 1)
    endif()
  endforeach()
  if(NOT result STREQUAL "0")
    message(FATAL_ERROR "Cannot copy ${from} to ${to}. ${result}")
  endif()
  set(copied TRUE)
endif()
"#,
    );
}

fn debug_format(
    model: &ProjectModel,
    target: &Target,
    resolved: &ResolvedTarget,
    group: &CompileGroup,
) -> Result<Option<bool>, ResolveError> {
    let flags = language_flags(model, target, &resolved.config, &group.language)
        .into_iter()
        .flat_map(|flags| simple_args(&flags).unwrap_or_default())
        .chain(msvc_debug_options(
            model,
            target,
            &resolved.config,
            &group.language,
            None,
        )?)
        .chain(group.flags.iter().flat_map(|option| {
            if let Some(shell) = option.value.strip_prefix(b"SHELL:") {
                simple_args(shell).unwrap_or_default()
            } else {
                vec![option.value.clone()]
            }
        }));
    Ok(flags
        .filter_map(|flag| match flag.as_slice() {
            b"/ZI" | b"-ZI" => Some(Some(true)),
            b"/Zi" | b"-Zi" => Some(Some(false)),
            b"/Z7" | b"-Z7" => Some(None),
            _ => None,
        })
        .next_back()
        .flatten())
}

fn with_extension(path: &[u8], extension: &[u8]) -> BString {
    [path.strip_suffix(b".pdb").unwrap_or(path), extension]
        .concat()
        .into()
}

fn quote(text: &mut BString, value: &[u8]) {
    crate::lower::install::cmake_quote(text, value);
}

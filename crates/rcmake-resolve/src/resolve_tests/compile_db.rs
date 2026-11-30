use std::collections::HashSet;

use super::*;
use crate::CompileDbSelection;

/// A Ninja project with two C executables. Each one has a launcher, so the
/// database command differs from the build command. Each one also has a
/// precompiled header, so it has a second compile step that creates the header.
fn model() -> Result<(ProjectModel, TargetId, TargetId), Box<dyn std::error::Error>> {
    let mut model = project();
    model.generator = Some(rcmake_model::GeneratorKind::Ninja);
    for (name, value) in [
        ("CMAKE_PCH_EXTENSION", ".gch"),
        (
            "CMAKE_C_COMPILE_OPTIONS_CREATE_PCH",
            "-include;<PCH_HEADER>",
        ),
        ("CMAKE_C_COMPILE_OPTIONS_USE_PCH", "-include;<PCH_HEADER>"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let mut ids = Vec::new();
    for name in ["first", "second"] {
        let mut executable = target(name, TargetKind::Executable, &["main.c"]);
        executable
            .props
            .set("C_COMPILER_LAUNCHER".into(), "ccache".into());
        executable.usage.push(
            rcmake_model::UsageField::PrecompileHeaders,
            entry("<stdio.h>"),
        );
        ids.push(model.add_target(executable)?);
    }
    let [first, second] = ids[..] else {
        return Err("expected two targets".into());
    };
    Ok((model, first, second))
}

/// Resolve [`model`] with `compile_db` and return the only graph.
fn graph(
    model: &ProjectModel,
    compile_db: &CompileDbSelection,
    workers: usize,
) -> Result<BuildGraph, Box<dyn std::error::Error>> {
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let result = crate::pipeline::resolve_project(
        model,
        &host,
        &[],
        &ResolveOptions::default(),
        true,
        Some(workers),
        compile_db,
    )?;
    result
        .graphs
        .into_iter()
        .next()
        .ok_or_else(|| "missing graph".into())
}

/// The database command of each compile step of `target`.
fn commands(
    graph: &BuildGraph,
    target: TargetId,
) -> Result<Vec<Option<&BString>>, Box<dyn std::error::Error>> {
    let index = graph
        .target_ids
        .iter()
        .position(|&id| id == target)
        .ok_or("missing target")?;
    let steps = &graph
        .targets
        .get(index)
        .ok_or("missing graph target")?
        .steps;
    Ok(steps
        .iter()
        .filter(|&&step| matches!(graph.steps.get(step), Some(BuildStep::Compile { .. })))
        .map(|step| graph.compile_db_commands.get(step))
        .collect())
}

/// All graph facts except the database commands.
fn without_commands(graph: &BuildGraph) -> String {
    let mut graph = graph.clone();
    graph.compile_db_commands.clear();
    format!("{graph:?}")
}

#[test]
fn the_default_selection_creates_commands_for_every_target() -> TestResult {
    let (model, first, second) = model()?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/main.c"), b"")?;
    let default = resolve_with_options(&model, &host, &[], &ResolveOptions::default())?;
    let default = default.graphs.first().ok_or("missing graph")?;
    let all = graph(&model, &CompileDbSelection::default(), 1)?;
    assert_eq!(CompileDbSelection::default(), CompileDbSelection::All);
    assert_eq!(default.compile_db_commands, all.compile_db_commands);
    for target in [first, second] {
        let commands = commands(default, target)?;
        assert_eq!(commands.len(), 2);
        assert!(
            commands
                .iter()
                .all(|command| { command.is_some_and(|command| command.starts_with(b"ccache ")) })
        );
    }
    Ok(())
}

#[test]
fn a_narrow_selection_changes_only_the_database_commands() -> TestResult {
    let (model, first, second) = model()?;
    // One worker takes the serial lowering path. Two workers take the parallel path.
    for workers in [1, 2] {
        let all = graph(&model, &CompileDbSelection::All, workers)?;

        let none = graph(&model, &CompileDbSelection::None, workers)?;
        assert!(none.compile_db_commands.is_empty());
        assert_eq!(without_commands(&none), without_commands(&all));

        let only = graph(
            &model,
            &CompileDbSelection::Only(HashSet::from([first])),
            workers,
        )?;
        assert_eq!(commands(&only, first)?, commands(&all, first)?);
        assert_eq!(commands(&only, second)?, [None, None]);
        assert_eq!(without_commands(&only), without_commands(&all));
    }
    Ok(())
}

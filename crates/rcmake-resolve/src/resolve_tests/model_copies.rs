use super::*;

fn library_project() -> Result<(ProjectModel, PureHost), Box<dyn std::error::Error>> {
    let mut model = project();
    model.generator = Some(rcmake_model::GeneratorKind::Ninja);
    model.global.props.set(
        "CMAKE_C_COMPILE_OBJECT".into(),
        "cc -o <OBJECT> -c <SOURCE>".into(),
    );
    let host = PureHost::default();
    host.seed_file(Path::new("/src/a.c"), b"")?;
    model.add_target(target("a", TargetKind::StaticLibrary, &["a.c"]))?;
    Ok((model, host))
}

#[test]
fn a_resolve_that_changes_nothing_keeps_the_callers_model() -> TestResult {
    let (model, host) = library_project()?;
    let result = resolve(&model, &host, &[])?;
    assert!(result.resolved_model.is_none());
    Ok(())
}

#[test]
fn chained_model_passes_change_one_copy() -> TestResult {
    let (mut model, host) = library_project()?;
    // Two passes before source indexing change the model: the current
    // directory interface and the intermediate directory strategy.
    model
        .global
        .props
        .set("CMAKE_INCLUDE_CURRENT_DIR_IN_INTERFACE".into(), "ON".into());
    host.env_set(b"CMAKE_INTERMEDIATE_DIR_STRATEGY", Some(b"FULL"));
    let result = resolve(&model, &host, &[])?;
    let resolved = result
        .resolved_model
        .as_deref()
        .ok_or("Expected the changed model.")?;
    assert_eq!(
        resolved
            .cache
            .get(b"CMAKE_INTERMEDIATE_DIR_STRATEGY")
            .map(|entry| entry.value.clone()),
        Some(BString::from("FULL"))
    );
    let id = resolved
        .find_target(DirId::ROOT, b"a")
        .ok_or("Expected the library.")?;
    let includes = resolved
        .target(id)
        .ok_or("Expected the library.")?
        .usage
        .entries(UsageField::InterfaceIncludeDirectories);
    assert_eq!(includes.len(), 1, "{includes:?}");
    // The caller's model does not change.
    assert!(
        model
            .cache
            .get(b"CMAKE_INTERMEDIATE_DIR_STRATEGY")
            .is_none()
    );
    Ok(())
}

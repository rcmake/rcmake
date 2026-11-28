use super::*;
use crate::ide::{IdeFlavor, IdeSourceKind};

const MEMBERS: [&str; 3] = ["/src/a.c", "/src/b.c", "/src/UnityBuildPCH.c"];

/// An IDE source path, its kind, and whether it has its own compile settings.
type Source = (BString, IdeSourceKind, bool);

/// Resolve a unity-build library with `flavor`. Return each IDE source of the library with
/// its kind and whether it has its own compile settings.
fn unity_sources(flavor: IdeFlavor) -> Result<Vec<Source>, Box<dyn std::error::Error>> {
    let mut model = project();
    let mut library = target(
        "lib",
        TargetKind::StaticLibrary,
        &["a.c", "b.c", "UnityBuildPCH.c"],
    );
    library.props.set("UNITY_BUILD".into(), "ON".into());
    let id = model.add_target(library)?;
    let host = PureHost::default();
    for source in MEMBERS {
        host.seed_file(Path::new(source), b"")?;
    }
    let result = resolve_with_options(
        &model,
        &host,
        &[ConfigId("Debug".into())],
        &ResolveOptions {
            provenance: false,
            generator_facts: None,
            ide: Some(flavor),
        },
    )?;
    let facts = result
        .targets
        .iter()
        .find(|target| target.id == id)
        .and_then(|target| target.ide.as_deref())
        .ok_or("missing IDE facts")?;
    Ok(facts
        .sources
        .iter()
        .map(|source| {
            (
                source.path.clone(),
                source.kind.clone(),
                source.compile.is_some(),
            )
        })
        .collect())
}

fn member_kinds(sources: &[Source]) -> Vec<(IdeSourceKind, bool)> {
    MEMBERS
        .iter()
        .filter_map(|member| {
            sources
                .iter()
                .find(|(path, _, _)| path == member)
                .map(|(_, kind, compile)| (kind.clone(), *compile))
        })
        .collect()
}

#[test]
fn visual_studio_lists_unity_members_as_compile_sources_without_settings() -> TestResult {
    let sources = unity_sources(IdeFlavor::VisualStudio)?;
    let member = (
        IdeSourceKind::Compile {
            language: "C".into(),
        },
        false,
    );
    assert_eq!(
        member_kinds(&sources),
        vec![member; MEMBERS.len()],
        "{sources:?}"
    );
    // The unity file itself stays a compile source.
    assert!(
        sources
            .iter()
            .any(|(path, kind, _)| path.ends_with(b"unity_0_c.c")
                && matches!(kind, IdeSourceKind::Compile { .. })),
        "{sources:?}"
    );
    Ok(())
}

#[test]
fn xcode_keeps_unity_members_out_of_its_compile_sources() -> TestResult {
    let sources = unity_sources(IdeFlavor::Xcode)?;
    let member = (IdeSourceKind::Other, false);
    assert_eq!(
        member_kinds(&sources),
        vec![member; MEMBERS.len()],
        "{sources:?}"
    );
    Ok(())
}

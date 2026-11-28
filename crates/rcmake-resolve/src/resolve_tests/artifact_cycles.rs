use super::*;

/// The two targets of upstream `GenEx-TARGET_FILE/PDB_NAME-recursion.cmake` on an MSVC
/// platform, where executables have PDB files.
fn recursion_model() -> Result<ProjectModel, Box<dyn std::error::Error>> {
    let mut model = project();
    model.generator = Some(rcmake_model::GeneratorKind::Ninja);
    for (name, value) in [
        ("CMAKE_SYSTEM_NAME", "Windows"),
        ("CMAKE_C_COMPILER", "cl.exe"),
        ("CMAKE_C_COMPILER_ID", "MSVC"),
        ("CMAKE_C_LINKER_SUPPORTS_PDB", "ON"),
        ("CMAKE_IMPORT_LIBRARY_SUFFIX", ".lib"),
    ] {
        model.global.props.set(name.into(), value.into());
    }
    let mut empty1 = target("empty1", TargetKind::Executable, &["empty.c"]);
    empty1
        .props
        .set("PDB_NAME".into(), "$<TARGET_PDB_FILE_NAME:empty1>".into());
    model.add_target(empty1)?;
    let mut empty2 = target("empty2", TargetKind::Executable, &["empty.c"]);
    empty2.props.set(
        "OUTPUT_NAME".into(),
        "$<TARGET_PDB_FILE_BASE_NAME:empty2>".into(),
    );
    model.add_target(empty2)?;
    Ok(model)
}

/// Resolve the model with `workers` and return the standard error text.
fn recursion_stderr(workers: usize) -> Result<String, Box<dyn std::error::Error>> {
    let model = recursion_model()?;
    let host = PureHost::default();
    host.seed_file(Path::new("/src/empty.c"), b"")?;
    let options = ResolveOptions {
        provenance: false,
        generator_facts: None,
        ide: None,
    };
    let result = crate::pipeline::resolve_with_workers(&model, &host, &[], &options, true, workers);
    assert!(
        result.is_err(),
        "artifact name cycles must fail the generation"
    );
    Ok(host.stream_bytes(rcmake_host::Stream::Stderr).to_string())
}

/// CMake 4.5.1 reports `empty1` PDB_NAME, then `empty2` OUTPUT_NAME, then `empty2` PDB_NAME:
/// an `empty2` PDB lookup after the OUTPUT_NAME cycle finds the empty name again.
const CYCLES: [&str; 3] = [
    "Target 'empty1' PDB_NAME depends on itself.",
    "Target 'empty2' OUTPUT_NAME depends on itself.",
    "Target 'empty2' PDB_NAME depends on itself.",
];

fn assert_cycles_in_order(stderr: &str) {
    let mut from = 0;
    for message in CYCLES {
        let Some(found) = stderr.get(from..).and_then(|rest| rest.find(message)) else {
            panic!("missing {message:?} after byte {from} in:\n{stderr}");
        };
        from += found + message.len();
        assert_eq!(
            stderr.matches(message).count(),
            1,
            "{message:?} in:\n{stderr}"
        );
    }
}

#[test]
fn output_name_and_pdb_name_cycles_are_both_reported_in_discovery_order() -> TestResult {
    assert_cycles_in_order(&recursion_stderr(1)?);
    Ok(())
}

#[test]
fn parallel_resolution_reports_the_same_artifact_name_cycles() -> TestResult {
    assert_eq!(recursion_stderr(4)?, recursion_stderr(1)?);
    Ok(())
}

use wefti_base::ByteSlice;

use super::*;

fn compile_invocations(
    model: &ProjectModel,
) -> Result<Vec<Invocation>, Box<dyn std::error::Error>> {
    let host = PureHost::default();
    for path in ["/src/a.cpp", "/src/b.cpp", "/src/c.cpp"] {
        host.seed_file(Path::new(path), b"")?;
    }
    let result = resolve(model, &host, &[ConfigId("Debug".into())])?;
    let graph = result.graphs.first().ok_or("Missing build graph.")?;
    Ok(graph
        .steps
        .iter()
        .filter_map(|step| match step {
            BuildStep::Compile { invocation, .. } => Some(invocation.clone()),
            _ => None,
        })
        .collect())
}

fn app_model(flags: &str) -> Result<ProjectModel, Box<dyn std::error::Error>> {
    let mut model = project();
    model
        .global
        .props
        .set("CMAKE_CXX_FLAGS".into(), "-DLANGUAGE_FLAG".into());
    let mut app = target(
        "app",
        TargetKind::SharedLibrary,
        &["a.cpp", "b.cpp", "c.cpp"],
    );
    app.usage
        .push(UsageField::CompileDefinitions, entry("TARGET_DEF"));
    app.usage
        .push(UsageField::IncludeDirectories, entry("/src/include"));
    if !flags.is_empty() {
        app.props.set("COMPILE_FLAGS".into(), flags.into());
    }
    model.add_target(app)?;
    Ok(model)
}

#[test]
fn compile_steps_of_one_target_share_one_argument_prefix() -> TestResult {
    let invocations = compile_invocations(&app_model("")?)?;
    let [first, second, third] = invocations.as_slice() else {
        return Err("Expected three compile steps.".into());
    };
    let prefix = first.argv().prefix();
    assert!(prefix.len() > 3, "{prefix:?}");
    assert!(Arc::ptr_eq(prefix, second.argv().prefix()));
    assert!(Arc::ptr_eq(prefix, third.argv().prefix()));
    for (invocation, name) in invocations.iter().zip(["a", "b", "c"]) {
        let words = invocation.argv().to_vec();
        assert_eq!(
            words.first().map(|word| word.as_bytes()),
            Some(b"/toolchain/c++".as_slice())
        );
        assert!(
            words.iter().any(|word| word == &format!("/src/{name}.cpp")),
            "{words:?}"
        );
        assert!(
            !invocation
                .argv()
                .tail()
                .iter()
                .any(|word| prefix.contains(word))
        );
    }
    Ok(())
}

#[test]
fn derived_shell_text_equals_the_stored_command_byte_for_byte() -> TestResult {
    let invocations = compile_invocations(&app_model("")?)?;
    assert_eq!(invocations.len(), 3);
    for (invocation, name) in invocations.iter().zip(["a", "b", "c"]) {
        assert!(invocation.shell_is_derived());
        let expected = format!(
            "/toolchain/c++ -DTARGET_DEF -Dapp_EXPORTS -I/src/include -DLANGUAGE_FLAG -fPIC \
             -MD -MT CMakeFiles/app.dir/{name}.cpp.o -MF CMakeFiles/app.dir/{name}.cpp.o.d \
             -o CMakeFiles/app.dir/{name}.cpp.o -c /src/{name}.cpp"
        );
        assert_eq!(invocation.shell_text(), expected.as_bytes());
    }
    Ok(())
}

#[test]
fn a_command_that_the_words_do_not_reproduce_keeps_its_stored_text() -> TestResult {
    let invocations = compile_invocations(&app_model(r#"-DTEXT="a b""#)?)?;
    assert_eq!(invocations.len(), 3);
    for invocation in &invocations {
        assert!(!invocation.shell_is_derived());
        let text = invocation.shell_text();
        assert!(text.contains_str(r#" -DTEXT="a b" "#), "{text}");
        assert!(invocation.argv().iter().any(|word| word == "-DTEXT=a b"));
    }
    Ok(())
}

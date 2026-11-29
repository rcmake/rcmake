//! Utility targets (`add_custom_target`) as CMake 4.5.1 writes them.

use rcmake_model::CustomCommand;

use super::*;

fn dirs() -> (std::path::PathBuf, std::path::PathBuf) {
    let root = if cfg!(windows) { "C:/work" } else { "/work" };
    (Path::new(root).join("src"), Path::new(root).join("build"))
}

/// The `RunCMake.CMAKE_MSVCIDE_RUN_PATH` `CheckEnvironmentVar` project:
///
/// ```cmake
/// cmake_minimum_required(VERSION 3.21)
/// project(CheckEnvironmentVar NONE)
/// set(CMAKE_MSVCIDE_RUN_PATH "${CMAKE_SOURCE_DIR}")
/// add_custom_target(main COMMAND echo_message)
/// ```
///
/// The resolver lowers the project with `IdeFlavor::VisualStudio`, and the
/// generator writes it. Return the host, the directories, and `main.vcxproj`.
fn check_environment_var() -> Result<(PureHost, String, String, String), Box<dyn std::error::Error>>
{
    let (source, bin) = dirs();
    let host = PureHost::new(bin.clone(), bin.join("cmake"));
    host.create_dir_all(&bin)?;
    let source_dir = string(&from_native_cmake(&source));
    let bin_dir = string(&from_native_cmake(&bin));
    let mut model = ProjectModel::default();
    model.generator = Some(GeneratorKind::VisualStudio(VsVersion::Vs17));
    model.set_root_dirs(from_native_cmake(&source), from_native_cmake(&bin));
    let root = model.dir_mut(DirId::ROOT);
    for (name, value) in [
        ("CMAKE_VS_PLATFORM_NAME", "x64"),
        ("CMAKE_CONFIGURATION_TYPES", "Debug;Release"),
        ("PROJECT_NAME", "CheckEnvironmentVar"),
        ("CMAKE_MSVCIDE_RUN_PATH", source_dir.as_str()),
    ] {
        root.vars.insert(name.into(), value.into());
    }
    let main = model.add_target(target("main", TargetKind::Utility, ""))?;
    let mut command = CustomCommand::new(
        DirId::ROOT,
        CustomCommandKind::Utility(main),
        Default::default(),
        Default::default(),
    );
    command.command_lines.push(vec!["echo_message".into()]);
    model.add_command(command)?;
    let result = rcmake_resolve::resolve_with_options(
        &model,
        &host,
        &[],
        &rcmake_resolve::ResolveOptions {
            ide: Some(rcmake_resolve::ide::IdeFlavor::VisualStudio),
            ..Default::default()
        },
    )?;
    generate(VsVersion::Vs17, &result, &model, &host, &bin)?;
    let project = contents(&host, &bin, "main.vcxproj");
    Ok((host, source_dir, bin_dir, project))
}

fn md5_hex(text: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn utility_rule_matches_cmake_for_check_environment_var() -> Result<(), Box<dyn std::error::Error>>
{
    let (host, source_dir, bin_dir, project) = check_environment_var()?;
    // CMake: `<top>/CMakeFiles/<md5 of "<dir>/CMakeFiles">/main.rule`.
    let rule = format!(
        "{bin_dir}/CMakeFiles/{}/main.rule",
        md5_hex(&format!("{bin_dir}/CMakeFiles"))
    );
    let item = format!("<CustomBuild Include=\"{}\">", windows(&rule));
    let body = project
        .split_once(&item)
        .and_then(|(_, rest)| rest.split_once("</CustomBuild>"))
        .map(|(body, _)| body)
        .ok_or_else(|| format!("no item {item}:\n{project}"))?;
    let script = [
        "setlocal DisableDelayedExpansion".to_owned(),
        format!("cd /D {}", windows(&bin_dir)),
        "if errorlevel 1 exit /b %25errorlevel%25".to_owned(),
        format!("set \"PATH={source_dir}%3B%25PATH%25\""),
        "echo_message".to_owned(),
        "if errorlevel 1 exit /b %25errorlevel%25".to_owned(),
        "endlocal".to_owned(),
    ]
    .join("&#xD;&#xA;");
    let output = windows(&format!("{bin_dir}/CMakeFiles/main"));
    let mut expected = Vec::new();
    for config in ["Debug", "Release"] {
        let when = format!("Condition=\"'$(Configuration)|$(Platform)'=='{config}|x64'\"");
        expected.extend([
            format!("<Message {when}></Message>"),
            format!("<Command {when}>{script}</Command>"),
            format!("<AdditionalInputs {when}>%(AdditionalInputs)</AdditionalInputs>"),
            format!("<Outputs {when}>{output}</Outputs>"),
            format!("<LinkObjects {when}>false</LinkObjects>"),
            format!("<VerifyInputsAndOutputsExist {when}>false</VerifyInputsAndOutputsExist>"),
        ]);
    }
    let lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(lines, expected, "{project}");
    // CMake writes neither element. `BuildAlways` is not MSBuild metadata,
    // and `CustomBuildBeforeTargets` moves every `CustomBuild` item before
    // `ClCompile`, which a utility project does not run.
    for text in ["BuildAlways", "CustomBuildBeforeTargets", ".rule.always"] {
        assert!(!project.contains(text), "{text}:\n{project}");
    }
    let path = to_native(rule.as_bytes());
    assert_eq!(
        host.read(&path, ReadRange::All { limit: 64 })?,
        b"# generated from CMake\n"
    );
    assert_eq!(
        host.metadata(&path, Follow::Yes)?.mtime.secs,
        978_307_200,
        "CMake gives the rule file the time 2001-01-01"
    );
    Ok(())
}

// SPDX-License-Identifier: MIT OR Apache-2.0

//! Project files for the native scaffolding commands.

use std::fmt::Write as _;
use std::path::PathBuf;

use wefti_language_tools::fmt::{FormatLimits, FormatStyle, format_bytes};

use super::{Language, Project};

const PRESETS: &str = r#"{
  "version": 13,
  "configurePresets": [
    {
      "name": "dev",
      "generator": "Ninja",
      "binaryDir": "${sourceDir}/build/dev",
      "cacheVariables": { "CMAKE_BUILD_TYPE": "Debug" }
    },
    {
      "name": "release",
      "generator": "Ninja",
      "binaryDir": "${sourceDir}/build/release",
      "cacheVariables": { "CMAKE_BUILD_TYPE": "Release" }
    }
  ],
  "buildPresets": [
    { "name": "dev", "configurePreset": "dev" },
    { "name": "release", "configurePreset": "release" }
  ]
}
"#;

const ANSWER: &str = "int wefti_answer(void) {\n    return 42;\n}\n";
const MAIN: &str = "\
#include <stdio.h>

int main(void) {
    puts(\"Hello from Wefti.\");
    return 0;
}
";
const TEST: &str = "\
int main(void) {
    return wefti_answer() == 42 ? 0 : 1;
}
";

pub(super) fn render(project: &Project) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
    let Project {
        name,
        library,
        language,
        standard,
        test,
        preset,
    } = project;
    let (lang, feature, source_ext, header_ext) = match language {
        Language::C => ("C", "c", "c", "h"),
        Language::Cxx => ("CXX", "cxx", "cpp", "hpp"),
    };
    let minimum = if *language == Language::C && *standard >= 17 {
        "3.21"
    } else {
        "3.20"
    };
    let mut cmake = format!(
        "cmake_minimum_required(VERSION {minimum}...4.5)\nproject({name} LANGUAGES {lang})\n\n"
    );
    let mut files = Vec::new();
    let mut file = |path: PathBuf, contents: &str| {
        files.push((path, contents.as_bytes().to_vec()));
    };
    let source = if *library {
        let source = format!("src/{name}.{source_ext}");
        let header = format!("{name}/{name}.{header_ext}");
        let _ = writeln!(
            cmake,
            "add_library({name} STATIC {source})\ntarget_include_directories({name} PUBLIC\n  \"$<BUILD_INTERFACE:${{CMAKE_CURRENT_SOURCE_DIR}}/include>\"\n  \"$<INSTALL_INTERFACE:include>\")"
        );
        file(
            format!("include/{header}").into(),
            "#ifndef WEFTI_PROJECT_ANSWER_H\n#define WEFTI_PROJECT_ANSWER_H\n\nint wefti_answer(void);\n\n#endif\n",
        );
        file(
            source.clone().into(),
            &format!("#include <{header}>\n\n{ANSWER}"),
        );
        source
    } else {
        let source = format!("src/main.{source_ext}");
        let _ = writeln!(cmake, "add_executable({name} {source})");
        let main = if *test {
            format!("{ANSWER}\n#ifndef WEFTI_TEST\n{MAIN}#endif\n")
        } else {
            MAIN.to_owned()
        };
        file(source.clone().into(), &main);
        source
    };
    let scope = if *library { "PUBLIC" } else { "PRIVATE" };
    let _ = writeln!(
        cmake,
        "target_compile_features({name} {scope} {feature}_std_{standard})"
    );

    if *test {
        let target = format!("{name}_test");
        let test_source = format!("tests/{target}.{source_ext}");
        let _ = write!(
            cmake,
            "\nenable_testing()\nadd_executable({target} {test_source})\n"
        );
        if *library {
            let _ = writeln!(cmake, "target_link_libraries({target} PRIVATE {name})");
            file(
                test_source.into(),
                &format!("#include <{name}/{name}.{header_ext}>\n\n{TEST}"),
            );
        } else {
            let _ = writeln!(
                cmake,
                "target_sources({target} PRIVATE {source})\ntarget_compile_definitions({target} PRIVATE WEFTI_TEST)\ntarget_compile_features({target} PRIVATE {feature}_std_{standard})"
            );
            file(
                test_source.into(),
                &format!("int wefti_answer(void);\n\n{TEST}"),
            );
        }
        let _ = writeln!(cmake, "add_test(NAME {target} COMMAND {target})");
    }

    if *preset {
        file("CMakePresets.json".into(), PRESETS);
    }
    file(
        ".gitignore".into(),
        "/build/\n/.wefti-cache/\n/CMakeUserPresets.json\n",
    );
    file(".wefti.toml".into(), "# Project settings for Wefti.\n");
    let formatted = format_bytes(
        cmake.as_bytes(),
        &FormatStyle::default(),
        &FormatLimits::default(),
    )
    .map_err(|error| error.to_string())?;
    // Create the listfile first so another init cannot claim the same directory.
    files.insert(0, ("CMakeLists.txt".into(), formatted.output));
    Ok(files)
}

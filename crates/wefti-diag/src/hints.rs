//! Next-step help for common configure errors.
//!
//! Only [`crate::rich::render_rich`] shows these hints. The CMake-compatible
//! renderer and the SARIF writer never read this module. Their output stays
//! byte-identical to CMake 4.5.1.

use wefti_base::{BString, ByteSlice as _};

use crate::annotate::Annotations;

const TARGET_HELP: &str = "Run 'wefti explain --targets' to list targets in this build.";
const VISIBILITY_HELP: &str = "Use INTERFACE for header-only targets, or keep PUBLIC, PRIVATE, and INTERFACE consistent across every target_link_libraries() call on the same target.";
const GENERATOR_HELP: &str =
    "Pass --fresh to clear the existing cache, or choose a separate -B build directory.";

/// Phrases that CMake uses when a target name does not exist.
const MISSING_TARGET_PHRASES: [&[u8]; 4] = [
    b"but the target was not found.",
    b"which is not built by this project",
    b"non-existent target",
    b"Cannot find target",
];

/// Phrases that CMake uses for a mix of link signatures or an INTERFACE misuse.
const VISIBILITY_PHRASES: [&[u8]; 5] = [
    b"INTERFACE library can only be used with the INTERFACE keyword",
    b"may only have INTERFACE properties",
    b"has already been used with the target",
    b"must be either all-keyword or all-plain",
    b"can only be used with the INTERFACE keyword",
];

const GENERATOR_PHRASE: &[u8] = b"Does not match the generator used previously";

/// Return the help line for `body`, or `None` if no known failure matches.
///
/// `rule` is the rule code that the rich renderer chose for the diagnostic.
/// `annotations` lets the function skip a hint that the diagnostic already shows.
pub(crate) fn help_for(
    body: &[u8],
    rule: &str,
    annotations: Option<&Annotations>,
) -> Option<BString> {
    let text = package_help(body)
        .or_else(|| {
            (rule == "missing-target" || contains_any(body, &MISSING_TARGET_PHRASES))
                .then(|| TARGET_HELP.to_owned())
        })
        .or_else(|| contains_any(body, &VISIBILITY_PHRASES).then(|| VISIBILITY_HELP.to_owned()))
        .or_else(|| {
            body.find(GENERATOR_PHRASE)
                .map(|_| GENERATOR_HELP.to_owned())
        })?;
    let hint = BString::from(text.into_bytes());
    let repeated = annotations.is_some_and(|annotations| {
        annotations.notes.contains(&hint) || annotations.fixes.iter().any(|fix| fix.message == hint)
    });
    (!repeated).then_some(hint)
}

fn contains_any(body: &[u8], phrases: &[&[u8]]) -> bool {
    phrases.iter().any(|phrase| body.find(phrase).is_some())
}

/// Build the `find_package()` help from the package name in `body`.
fn package_help(body: &[u8]) -> Option<String> {
    let is_package_failure = body
        .find(b"Could not find a package configuration file provided by \"")
        .is_some()
        || body.find(b"By not providing \"Find").is_some();
    if !is_package_failure {
        return None;
    }
    let package = package_name(body)?;
    Some(format!(
        "Run 'wefti explain why-not {package}' to see searched paths, or pass -D{package}_DIR=<dir> / -DCMAKE_PREFIX_PATH=<prefix>."
    ))
}

/// Read the package name from `provided by "<Pkg>"`.
///
/// A name with a character outside letters, digits, `_`, `+`, `.`, and `-`
/// gives `None`, so the hint never shows text that a shell can misread.
fn package_name(body: &[u8]) -> Option<&str> {
    const MARKER: &[u8] = b"provided by \"";
    let start = body.find(MARKER)? + MARKER.len();
    let rest = body.get(start..)?;
    let end = rest.find_byte(b'"')?;
    let name = std::str::from_utf8(rest.get(..end)?).ok()?;
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'.' | b'-'));
    valid.then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn help(body: &str, rule: &str) -> Option<String> {
        help_for(body.as_bytes(), rule, None).map(|hint| hint.to_string())
    }

    #[test]
    fn package_name_comes_from_either_cmake_message() {
        let config = "Could not find a package configuration file provided by \"Foo\" with any of the following names:\n\n  FooConfig.cmake";
        let module = "By not providing \"FindBar.cmake\" in CMAKE_MODULE_PATH this project has asked CMake to find a package configuration file provided by \"Bar\", but CMake did not find one.";
        assert_eq!(
            help(config, "CMake.Error").as_deref(),
            Some(
                "Run 'wefti explain why-not Foo' to see searched paths, or pass -DFoo_DIR=<dir> / -DCMAKE_PREFIX_PATH=<prefix>."
            )
        );
        assert_eq!(
            help(module, "CMake.Error").as_deref(),
            Some(
                "Run 'wefti explain why-not Bar' to see searched paths, or pass -DBar_DIR=<dir> / -DCMAKE_PREFIX_PATH=<prefix>."
            )
        );
    }

    #[test]
    fn unsafe_package_names_give_no_hint() {
        for name in ["", "a b", "x$(y)", "x;y", "x'y"] {
            let body =
                format!("Could not find a package configuration file provided by \"{name}\" with");
            assert_eq!(help(&body, "CMake.Error"), None, "{name:?}");
        }
    }

    #[test]
    fn each_known_failure_has_one_hint() {
        let cases = [
            (
                "but the target was not found.",
                "missing-target",
                TARGET_HELP,
            ),
            (
                "Cannot specify link libraries for target \"x\" which is not built by this project.",
                "CMake.Error",
                TARGET_HELP,
            ),
            (
                "INTERFACE library can only be used with the INTERFACE keyword of target_link_libraries",
                "CMake.Error",
                VISIBILITY_HELP,
            ),
            (
                "The plain signature for target_link_libraries has already been used with the target \"x\".  All uses of target_link_libraries with a target must be either all-keyword or all-plain.",
                "CMake.Error",
                VISIBILITY_HELP,
            ),
            (
                "Error: generator : Ninja\nDoes not match the generator used previously: Unix Makefiles",
                "CMake.Error",
                GENERATOR_HELP,
            ),
        ];
        for (body, rule, expected) in cases {
            assert_eq!(help(body, rule).as_deref(), Some(expected), "{body}");
        }
        assert_eq!(help("Unrelated failure.", "CMake.Error"), None);
    }

    #[test]
    fn a_hint_that_the_diagnostic_already_has_is_not_repeated() {
        let annotations = Annotations {
            notes: vec![BString::from(TARGET_HELP)],
            ..Annotations::default()
        };
        assert_eq!(
            help_for(
                b"x but the target was not found.",
                "missing-target",
                Some(&annotations)
            ),
            None
        );
    }
}

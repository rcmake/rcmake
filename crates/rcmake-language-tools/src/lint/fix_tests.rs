//! Tests for the four Wave 3A rules and every automatic fix.

use std::path::Path;

use super::*;

const PATH: &str = "/work/CMakeLists.txt";

fn findings(src: &str) -> Vec<Finding> {
    lint_bytes(
        Path::new(PATH),
        src.as_bytes(),
        &LintConfig::default(),
        &LintLimits::default(),
        &EmptyWorkspaceReader,
        Some(Path::new("/work")),
    )
    .expect("valid cmake")
    .findings
}

fn by_rule<'a>(all: &'a [Finding], rule: &str) -> Vec<&'a Finding> {
    all.iter().filter(|f| f.rule == rule).collect()
}

fn run_fix(src: &str, include_unsafe: bool) -> FixResult {
    apply_fixes(
        Path::new(PATH),
        src.as_bytes(),
        &LintConfig::default(),
        &LintLimits::default(),
        &EmptyWorkspaceReader,
        Some(Path::new("/work")),
        FixOptions { include_unsafe },
    )
    .expect("fix succeeds")
}

/// Apply fixes, check idempotence, and return the fixed text.
fn fixed(src: &str, include_unsafe: bool) -> String {
    let first = run_fix(src, include_unsafe);
    let text = String::from_utf8(first.output.clone()).expect("utf-8 output");
    let second = run_fix(&text, include_unsafe);
    assert_eq!(
        second.output, first.output,
        "fix is not idempotent for:\n{src}"
    );
    assert_eq!(second.applied, 0, "second run applied fixes for:\n{src}");
    assert!(!second.changed);
    text
}

// ---------------------------------------------------------------- legacy-block-end-args

#[test]
fn legacy_block_end_args_flags_every_closer_with_arguments() {
    let src = concat!(
        "if(A)\n",
        "elseif(B)\n",
        "else(A)\n",
        "endif(A)\n",
        "foreach(x IN ITEMS 1)\n",
        "endforeach(x)\n",
        "while(C)\n",
        "endwhile(C)\n",
        "function(f)\n",
        "endfunction(f)\n",
        "macro(m)\n",
        "endmacro(m)\n",
        "block()\n",
        "endblock()\n",
        "if(D)\n",
        "endif()\n",
    );
    let all = findings(src);
    let hits = by_rule(&all, "legacy-block-end-args");
    let lines: Vec<u32> = hits.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![3, 4, 6, 8, 10, 12], "got {hits:?}");
    assert!(hits.iter().all(|f| f.severity == Severity::Warning));
    assert!(
        hits.iter()
            .all(|f| f.fix.as_ref().is_some_and(|x| x.safety == FixSafety::Safe))
    );

    let out = fixed(src, false);
    assert_eq!(
        out,
        concat!(
            "if(A)\n",
            "elseif(B)\n",
            "else()\n",
            "endif()\n",
            "foreach(x IN ITEMS 1)\n",
            "endforeach()\n",
            "while(C)\n",
            "endwhile()\n",
            "function(f)\n",
            "endfunction()\n",
            "macro(m)\n",
            "endmacro()\n",
            "block()\n",
            "endblock()\n",
            "if(D)\n",
            "endif()\n",
        )
    );
}

#[test]
fn legacy_block_end_args_keeps_inner_comments_by_omitting_the_fix() {
    let src = "if(A)\nendif(A # closes A\n)\nif(B)\nendif( B\n  ) # trailing\n";
    let all = findings(src);
    let hits = by_rule(&all, "legacy-block-end-args");
    assert_eq!(hits.len(), 2);
    assert!(
        hits[0].fix.is_none(),
        "comment inside parens must block the fix"
    );
    assert!(hits[1].fix.is_some());

    let out = fixed(src, false);
    assert_eq!(
        out,
        "if(A)\nendif(A # closes A\n)\nif(B)\nendif() # trailing\n"
    );
}

// ---------------------------------------------------------------- deprecated-link-scope

#[test]
fn deprecated_link_scope_rewrites_all_keywords_of_a_local_keyword_only_target() {
    let src = concat!(
        "add_library(core core.c)\n",
        "target_link_libraries(core LINK_PUBLIC m LINK_PRIVATE dl)\n",
        "target_link_libraries(core PUBLIC z)\n",
        "target_link_libraries(core \"LINK_PUBLIC\")\n",
    );
    let all = findings(src);
    let hits = by_rule(&all, "deprecated-link-scope");
    assert_eq!(hits.len(), 2, "got {hits:?}");
    assert_eq!(hits[0].severity, Severity::Warning);
    let fix = hits[0].fix.as_ref().expect("fix");
    assert_eq!(fix.safety, FixSafety::Safe);
    assert_eq!(fix.edits.len(), 2, "one fix covers both keywords");
    assert_eq!(hits[0].fix, hits[1].fix);

    let out = fixed(src, false);
    assert!(
        out.contains("target_link_libraries(core PUBLIC m PRIVATE dl)\n"),
        "{out}"
    );
    assert!(out.contains("target_link_libraries(core \"LINK_PUBLIC\")\n"));
}

#[test]
fn deprecated_link_scope_fix_is_unsafe_when_plain_signature_or_foreign_target_remains() {
    // A plain call for the same target would make CMP0023 reject the rewritten keyword call.
    let plain = concat!(
        "add_library(core core.c)\n",
        "target_link_libraries(core LINK_PUBLIC m)\n",
        "target_link_libraries(core z)\n",
    );
    let all = findings(plain);
    let hit = by_rule(&all, "deprecated-link-scope");
    assert_eq!(hit.len(), 1);
    assert_eq!(
        hit[0].fix.as_ref().map(|f| f.safety),
        Some(FixSafety::Unsafe)
    );
    assert_eq!(fixed(plain, false), plain);
    assert!(fixed(plain, true).contains("target_link_libraries(core PUBLIC m)\n"));

    // A target created in another directory can have plain calls this file cannot see.
    let foreign = "target_link_libraries(other LINK_PRIVATE m)\n";
    let all = findings(foreign);
    let hit = by_rule(&all, "deprecated-link-scope");
    assert_eq!(
        hit[0].fix.as_ref().map(|f| f.safety),
        Some(FixSafety::Unsafe)
    );
    assert_eq!(fixed(foreign, false), foreign);
}

// ---------------------------------------------------------------- redundant-fatal-error

#[test]
fn redundant_fatal_error_removes_token_and_one_separator() {
    let cases: &[(&str, &str)] = &[
        (
            "cmake_minimum_required(VERSION 3.20 FATAL_ERROR)\n",
            "cmake_minimum_required(VERSION 3.20)\n",
        ),
        (
            "cmake_minimum_required(FATAL_ERROR VERSION 3.20)\n",
            "cmake_minimum_required(VERSION 3.20)\n",
        ),
        (
            "cmake_minimum_required(VERSION 3.20\n  FATAL_ERROR\n)\n",
            "cmake_minimum_required(VERSION 3.20\n)\n",
        ),
        (
            "cmake_minimum_required(VERSION 3.20 # why\n  FATAL_ERROR)\n",
            "cmake_minimum_required(VERSION 3.20 # why\n)\n",
        ),
    ];
    for &(src, want) in cases {
        let all = findings(src);
        let hits = by_rule(&all, "redundant-fatal-error");
        assert_eq!(hits.len(), 1, "{src}");
        assert_eq!(hits[0].severity, Severity::Note);
        assert_eq!(fixed(src, false), want, "for:\n{src}");
    }

    let negative = "cmake_minimum_required(VERSION 3.20)\nmessage(FATAL_ERROR \"x\")\n";
    assert!(by_rule(&findings(negative), "redundant-fatal-error").is_empty());
}

// ---------------------------------------------------------------- redundant-policy-pin

#[test]
fn redundant_policy_pin_flags_only_top_level_pins_covered_by_the_policy_version() {
    let src = concat!(
        "cmake_minimum_required(VERSION 3.20)\n",
        "cmake_policy(SET CMP0077 NEW)\n",
        "project(Demo)\n",
    );
    let all = findings(src);
    let hits = by_rule(&all, "redundant-policy-pin");
    assert_eq!(hits.len(), 1, "got {all:?}");
    assert_eq!(hits[0].severity, Severity::Note);
    assert!(hits[0].message.contains("CMP0077"), "{}", hits[0].message);
    assert_eq!(
        fixed(src, false),
        "cmake_minimum_required(VERSION 3.20)\nproject(Demo)\n"
    );

    // The `...max` part of a version range raises the policy version.
    let range = "cmake_minimum_required(VERSION 3.10...3.28)\ncmake_policy(SET CMP0135 NEW)\n";
    assert_eq!(by_rule(&findings(range), "redundant-policy-pin").len(), 1);

    // CRLF line endings are removed together with the line.
    let crlf =
        "cmake_minimum_required(VERSION 3.20)\r\n  cmake_policy(SET CMP0077 NEW)\r\nproject(X)\r\n";
    assert_eq!(
        fixed(crlf, false),
        "cmake_minimum_required(VERSION 3.20)\r\nproject(X)\r\n"
    );
}

#[test]
fn redundant_policy_pin_has_zero_false_positives_for_unproven_policy_state() {
    let negatives: &[&str] = &[
        // Policy introduced after the policy version.
        "cmake_minimum_required(VERSION 3.10)\ncmake_policy(SET CMP0077 NEW)\n",
        // No policy version yet.
        "cmake_policy(SET CMP0077 NEW)\ncmake_minimum_required(VERSION 3.20)\n",
        // Conditional pin.
        "cmake_minimum_required(VERSION 3.20)\nif(POLICY CMP0077)\n  cmake_policy(SET CMP0077 NEW)\nendif()\n",
        // Conditional policy version.
        "if(X)\n  cmake_minimum_required(VERSION 3.20)\nendif()\ncmake_policy(SET CMP0077 NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\nif(X)\n  cmake_policy(VERSION 3.5)\nendif()\ncmake_policy(SET CMP0077 NEW)\n",
        // Top-level lowering.
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(VERSION 3.5)\ncmake_policy(SET CMP0077 NEW)\n",
        // Version change inside PUSH/POP.
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(PUSH)\ncmake_policy(VERSION 3.5)\ncmake_policy(POP)\ncmake_policy(SET CMP0077 NEW)\n",
        // Explicit OLD before the NEW pin.
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(SET CMP0077 OLD)\ncmake_policy(SET CMP0077 NEW)\n",
        // Dynamic policy ID.
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(SET ${P} OLD)\ncmake_policy(SET CMP0077 NEW)\n",
        // Opaque policy changes.
        "cmake_minimum_required(VERSION 3.20)\ninclude(helpers.cmake NO_POLICY_SCOPE)\ncmake_policy(SET CMP0077 NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\nmacro(m)\nendmacro()\nm()\ncmake_policy(SET CMP0077 NEW)\n",
        // Inside a function body.
        "cmake_minimum_required(VERSION 3.20)\nfunction(f)\n  cmake_policy(SET CMP0077 NEW)\nendfunction()\n",
        // Policy version set inside a function body may run later.
        "cmake_minimum_required(VERSION 3.20)\nfunction(f)\n  cmake_policy(VERSION 3.5)\nendfunction()\ncmake_policy(SET CMP0077 NEW)\n",
    ];
    for src in negatives {
        let all = findings(src);
        assert!(
            by_rule(&all, "redundant-policy-pin").is_empty(),
            "false positive for:\n{src}\n{all:?}"
        );
    }

    // A new top-level version after an opaque change restores the proof.
    let restored = "cmake_minimum_required(VERSION 3.20)\ninclude(x.cmake NO_POLICY_SCOPE)\ncmake_minimum_required(VERSION 3.20)\ncmake_policy(SET CMP0077 NEW)\n";
    assert_eq!(
        by_rule(&findings(restored), "redundant-policy-pin").len(),
        1
    );
}

#[test]
fn redundant_policy_pin_omits_fix_when_removal_would_lose_comments_or_move_directives() {
    let cases: &[&str] = &[
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(SET CMP0077 NEW) # why\n",
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(SET CMP0077 #[[x]] NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\n# rcmake-lint: disable=old-policy\ncmake_policy(SET CMP0077 NEW)\nset(X 1)\n",
    ];
    for src in cases {
        let all = findings(src);
        let hits = by_rule(&all, "redundant-policy-pin");
        assert_eq!(hits.len(), 1, "{src}");
        assert!(hits[0].fix.is_none(), "unexpected fix for:\n{src}");
        assert_eq!(fixed(src, false), *src);
    }
}

// ---------------------------------------------------------------- existing rules, safe fixes

#[test]
fn glob_fix_inserts_configure_depends_after_leading_options() {
    let src = concat!(
        "file(GLOB SRCS src/*.cpp)\n",
        "add_executable(app ${SRCS})\n",
        "file(GLOB_RECURSE HDRS FOLLOW_SYMLINKS LIST_DIRECTORIES false RELATIVE ${CMAKE_CURRENT_SOURCE_DIR}\n",
        "  inc/*.h)\n",
        "target_sources(app PRIVATE ${HDRS})\n",
    );
    let out = fixed(src, false);
    assert_eq!(
        out,
        concat!(
            "file(GLOB SRCS CONFIGURE_DEPENDS src/*.cpp)\n",
            "add_executable(app ${SRCS})\n",
            "file(GLOB_RECURSE HDRS FOLLOW_SYMLINKS LIST_DIRECTORIES false RELATIVE ${CMAKE_CURRENT_SOURCE_DIR}\n",
            "  CONFIGURE_DEPENDS inc/*.h)\n",
            "target_sources(app PRIVATE ${HDRS})\n",
        )
    );
    assert!(by_rule(&findings(&out), "glob-without-configure-depends").is_empty());
}

#[test]
fn fragile_if_fix_quotes_only_comparison_operands_under_cmp0054_new() {
    let src = concat!(
        "cmake_minimum_required(VERSION 3.20)\n",
        "if(${FLAG} STREQUAL \"yes\" AND EXISTS ${DIR}/x)\n",
        "endif()\n",
        "if(${TRUTH})\n",
        "endif()\n",
        "if(${A}\\;b STREQUAL x)\n",
        "endif()\n",
    );
    let all = findings(src);
    let fragile = by_rule(&all, "fragile-if-expansion");
    assert_eq!(fragile.len(), 4, "got {fragile:?}");
    let out = fixed(src, false);
    assert!(
        out.contains("if(\"${FLAG}\" STREQUAL \"yes\" AND EXISTS \"${DIR}/x\")"),
        "{out}"
    );
    assert!(out.contains("if(${TRUTH})"), "truth tests are never fixed");
    assert!(
        out.contains("if(${A}\\;b STREQUAL x)"),
        "escapes are never fixed"
    );

    // Without a proven CMP0054 NEW state, quoting can still dereference: no fix.
    let unknown = "if(${FLAG} STREQUAL \"yes\")\nendif()\n";
    let all = findings(unknown);
    assert!(by_rule(&all, "fragile-if-expansion")[0].fix.is_none());
    assert_eq!(fixed(unknown, true), unknown);
}

#[test]
fn obsolete_command_replacements_are_unsafe_and_skip_invalid_write_file() {
    let src = concat!(
        "make_directory(${OUT}/gen)\n",
        "remove(LIST_VAR a b)\n",
        "write_file(out.txt \"hello \" world)\n",
        "write_file(log.txt \"line\\n\" APPEND)\n",
        "write_file(only_path.txt)\n",
        "write_file(dyn.txt ${MAYBE_APPEND})\n",
        "write_file(two.txt APPEND x)\n",
        "make_directory(a b)\n",
        "exec_program(ls)\n",
    );
    // All three obsolete command rewrites have subtle CMake semantic differences,
    // so --fix alone must leave them untouched.
    assert_eq!(fixed(src, false), src);

    let out = fixed(src, true);
    assert_eq!(
        out,
        concat!(
            "file(MAKE_DIRECTORY ${OUT}/gen)\n",
            "list(REMOVE_ITEM LIST_VAR a b)\n",
            "file(WRITE out.txt \"hello \" world)\n",
            "file(APPEND log.txt \"line\\n\")\n",
            "write_file(only_path.txt)\n",
            "write_file(dyn.txt ${MAYBE_APPEND})\n",
            "write_file(two.txt APPEND x)\n",
            "make_directory(a b)\n",
            "exec_program(ls)\n",
        )
    );
}

#[test]
fn review_edge_cases_prevent_corrupt_or_unsafe_safe_fixes() {
    // Adjacent quoted/unquoted glob expression must not glue to the preceding argument token.
    let glued = concat!(
        "file(GLOB \"SRCS\"\"*.cpp\")\n",
        "add_executable(app ${SRCS})\n",
    );
    assert_eq!(
        fixed(glued, false),
        "file(GLOB \"SRCS\" CONFIGURE_DEPENDS \"*.cpp\")\nadd_executable(app ${SRCS})\n"
    );

    // Intra-call LINK_INTERFACE_LIBRARIES or quoted legacy keyword must omit fix.
    let mixed = concat!(
        "add_library(core core.c)\n",
        "target_link_libraries(core LINK_PUBLIC a LINK_INTERFACE_LIBRARIES b)\n",
        "target_link_libraries(core LINK_PUBLIC a \"LINK_PRIVATE\" b)\n",
    );
    assert_eq!(fixed(mixed, true), mixed);

    // Lowering policy version below 3.1 downgrades CMP0054 so fragile-if is not auto-quoted.
    let downgraded = concat!(
        "cmake_minimum_required(VERSION 3.20)\n",
        "cmake_policy(VERSION 3.0)\n",
        "if(${FLAG} STREQUAL \"yes\")\nendif()\n",
    );
    assert_eq!(fixed(downgraded, false), downgraded);

    // Opaque policy mutations (dynamic subcommand, cmake_language, external macro, dynamic include)
    // reset the policy floor for redundant-policy-pin.
    for src in [
        "cmake_minimum_required(VERSION 3.20)\ncmake_policy(${SUB} CMP0077 OLD)\ncmake_policy(SET CMP0077 NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\ncmake_language(EVAL CODE \"cmake_policy(VERSION 3.5)\")\ncmake_policy(SET CMP0077 NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\ninclude(helper.cmake ${OPTS})\ncmake_policy(SET CMP0077 NEW)\n",
        "cmake_minimum_required(VERSION 3.20)\nexternal_project_macro()\ncmake_policy(SET CMP0077 NEW)\n",
    ] {
        assert!(
            by_rule(&findings(src), "redundant-policy-pin").is_empty(),
            "false positive for:\n{src}"
        );
    }
}

// ---------------------------------------------------------------- unsafe fixes

#[test]
fn unsafe_fixes_apply_only_when_requested() {
    let src = concat!(
        "cmake_minimum_required(VERSION 2.8)\n",
        "cmake_policy(SET CMP0048 OLD)\n",
        "project(Demo)\n",
        "set(CMAKE_BUILD_TYPE Release CACHE STRING \"type\" FORCE)\n",
        "set(MY_SOURCES main.c)\n",
        "add_executable(app ${MY_SORUCES})\n",
    );
    let safe = run_fix(src, false);
    assert!(!safe.changed);
    assert_eq!(safe.applied, 0);

    let out = fixed(src, true);
    assert_eq!(
        out,
        concat!(
            "cmake_minimum_required(VERSION 3.5)\n",
            "project(Demo)\n",
            "set(CMAKE_BUILD_TYPE Release CACHE STRING \"type\")\n",
            "set(MY_SOURCES main.c)\n",
            "add_executable(app ${MY_SOURCES})\n",
        ),
        "OLD->NEW makes the pin redundant under 3.5, so a later pass removes it"
    );
    let result = run_fix(src, true);
    assert!(result.applied_unsafe >= 4, "{result:?}");
    assert!(result.applied_safe >= 1, "{result:?}");
    assert_eq!(result.applied, result.applied_safe + result.applied_unsafe);
}

#[test]
fn unsafe_version_fix_keeps_the_policy_max() {
    let src = "cmake_minimum_required(VERSION 3.0...3.28)\n";
    assert_eq!(fixed(src, false), src);
    assert_eq!(
        fixed(src, true),
        "cmake_minimum_required(VERSION 3.5...3.28)\n"
    );
}

#[test]
fn unguarded_build_type_fix_never_touches_cache_brace_signature() {
    let src = "set(CACHE{CMAKE_BUILD_TYPE} TYPE STRING FORCE VALUE Release)\n";
    let all = findings(src);
    let hits = by_rule(&all, "unguarded-build-type");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].fix.is_none());
}

// ---------------------------------------------------------------- engine behavior

#[test]
fn overlapping_fixes_on_one_operand_converge_over_passes() {
    let src = concat!(
        "cmake_minimum_required(VERSION 3.20)\n",
        "set(MY_FLAG 1)\n",
        "if(${MY_FLAGG} STREQUAL \"x\")\n",
        "endif(${MY_FLAGG})\n",
    );
    let out = fixed(src, true);
    assert_eq!(
        out,
        concat!(
            "cmake_minimum_required(VERSION 3.20)\n",
            "set(MY_FLAG 1)\n",
            "if(\"${MY_FLAG}\" STREQUAL \"x\")\n",
            "endif()\n",
        )
    );
}

#[test]
fn directive_suppressed_findings_are_not_fixed() {
    let src = "if(A)\nendif(A) # rcmake-lint: disable=legacy-block-end-args\n";
    assert_eq!(fixed(src, true), src);
}

#[test]
fn disabled_rules_are_not_fixed_and_parse_errors_are_rejected() {
    let mut config = LintConfig::default();
    config.disable.insert(RuleId::LegacyBlockEndArgs);
    let src = b"if(A)\nendif(A)\n";
    let res = apply_fixes(
        Path::new(PATH),
        src,
        &config,
        &LintLimits::default(),
        &EmptyWorkspaceReader,
        None,
        FixOptions::default(),
    )
    .expect("valid");
    assert!(!res.changed);

    let err = apply_fixes(
        Path::new(PATH),
        b"if(A\n",
        &LintConfig::default(),
        &LintLimits::default(),
        &EmptyWorkspaceReader,
        None,
        FixOptions::default(),
    )
    .expect_err("unterminated command");
    assert!(matches!(err, FixError::Parse(_)), "{err}");
}

#[test]
fn every_fixable_rule_together_is_idempotent_and_keeps_comments() {
    let src = concat!(
        "# Header comment\n",
        "cmake_minimum_required(VERSION 3.20 FATAL_ERROR) # min\n",
        "cmake_policy(SET CMP0077 NEW)\n",
        "project(Demo) #[[ bracket ]]\n",
        "file(GLOB SRCS src/*.c) # glob\n",
        "add_library(core ${SRCS})\n",
        "target_link_libraries(core LINK_PRIVATE m)\n",
        "if(${FLAG} STREQUAL on)\n",
        "  make_directory(out) # dir\n",
        "  remove(SRCS bad.c)\n",
        "else(${FLAG} STREQUAL on)\n",
        "endif(${FLAG} STREQUAL on)\n",
        "cmake_policy(SET CMP0091 OLD)\n",
        "set(MY_VALUE 1)\n",
        "message(STATUS \"${MY_VALEU}\")\n",
        "set(CMAKE_BUILD_TYPE Debug CACHE STRING \"\" FORCE)\n",
    );
    for include_unsafe in [false, true] {
        let out = fixed(src, include_unsafe);
        for comment in [
            "# Header comment",
            "# min",
            "#[[ bracket ]]",
            "# glob",
            "# dir",
        ] {
            assert!(out.contains(comment), "lost {comment} in:\n{out}");
        }
        let remaining = findings(&out);
        for rule in [
            "legacy-block-end-args",
            "deprecated-link-scope",
            "redundant-fatal-error",
            "redundant-policy-pin",
            "glob-without-configure-depends",
        ] {
            assert!(
                by_rule(&remaining, rule).is_empty(),
                "{rule} remains (unsafe={include_unsafe}):\n{out}"
            );
        }
        let unsafe_rules = by_rule(&remaining, "old-policy").len()
            + by_rule(&remaining, "undefined-variable").len()
            + by_rule(&remaining, "unguarded-build-type").len()
            + by_rule(&remaining, "obsolete-command").len();
        if include_unsafe {
            assert_eq!(unsafe_rules, 0, "{out}");
        } else {
            assert_eq!(unsafe_rules, 5, "{out}");
        }
    }
}

#[test]
fn all_twelve_rules_are_catalogued_and_parse_round_trip() {
    assert_eq!(ALL_RULES.len(), 12);
    for rule in ALL_RULES {
        assert_eq!(RuleId::parse(rule.as_str()), Some(rule));
    }
    let doc = rcmake_json::write_compact(&to_sarif_document(&[])).to_string();
    for id in [
        "legacy-block-end-args",
        "deprecated-link-scope",
        "redundant-fatal-error",
        "redundant-policy-pin",
    ] {
        assert!(doc.contains(id), "{id} missing from SARIF rules");
    }
}

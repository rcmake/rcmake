use std::sync::Arc;

use crate::annotate::{Confidence, Edit, Fix};
use crate::{Backtrace, Effect, PolicyId, source::SourceKind};

use super::*;

fn add(map: &mut SourceMap, path: &str, text: &[u8]) -> Result<SourceId, &'static str> {
    map.add(path.into(), SourceKind::File, Arc::from(text))
        .ok_or("Cannot register source")
}

fn diagnostic(location: Location) -> Diagnostic {
    Diagnostic {
        kind: MessageKind::Error,
        effect: Effect::Fatal,
        category: None,
        policy: None,
        location,
        body: "Unknown command.".into(),
        annotations: None,
    }
}

fn span(source: SourceId, start: u32, end: u32) -> SourceSpan {
    SourceSpan { source, start, end }
}

fn ascii() -> RichOptions {
    RichOptions {
        unicode: false,
        ..RichOptions::default()
    }
}

#[test]
fn tabs_crlf_and_invalid_utf8_align_markers() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "CMakeLists.txt", b"x\tm\xffs\r\nok\r\n")?;
    let annotations = Annotations::primary(span(source, 2, 5), "first line")
        .with_secondary(span(source, 7, 9), "second line");
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    assert_eq!(
        result.as_slice(),
        concat!(
            "error[CMake.FatalError]: Unknown command.\n",
            " --> CMakeLists.txt:1:3\n",
            "  |\n",
            "1 | x   m�s\n",
            "  |     ^^^ first line\n",
            "2 | ok\n",
            "  | -- second line\n",
            "  |\n",
            "\n",
        )
        .as_bytes(),
    );
    Ok(())
}

#[test]
fn offsets_inside_a_utf8_scalar_mark_the_scalar() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", "aéz".as_bytes())?;
    let annotations = Annotations::primary(span(source, 2, 3), "scalar");
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert!(text.contains(" --> input:1:2\n"));
    assert!(text.contains("1 | aéz\n  |  ^ scalar\n"));
    Ok(())
}

#[test]
fn eof_empty_input_and_reverse_ranges_have_point_markers() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let empty = add(&mut map, "empty", b"")?;
    let final_newline = add(&mut map, "newline", b"set(a)\n")?;
    let no_newline = add(&mut map, "no-newline", b"set(b)")?;
    let annotations = Annotations::primary(span(empty, 0, 0), "empty input")
        .with_secondary(span(final_newline, u32::MAX, u32::MAX), "past EOF")
        .with_secondary(span(no_newline, 6, 3), "reversed range");
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert!(text.contains(" --> empty:1:1\n  |\n1 | \n  | ^ empty input\n"));
    assert!(text.contains(" --> newline:2:1\n  |\n2 | \n  | - past EOF\n"));
    assert!(text.contains(" --> no-newline:1:7\n  |\n1 | set(b)\n  |       - reversed range\n"));
    Ok(())
}

#[test]
fn multiline_overlapping_labels_share_source_lines() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", b"aa\nbb\ncc\n")?;
    let mut annotations = Annotations::primary(span(source, 1, 7), "multiline")
        .with_secondary(span(source, 3, 5), "whole line")
        .with_secondary(span(source, 6, 8), "overlap");
    annotations.labels.push(Label {
        span: span(source, 4, 5),
        message: "another primary".into(),
        primary: true,
    });
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert_eq!(text.matches("2 | bb\n").count(), 1);
    assert!(text.contains("1 | aa\n  |  ^\n"));
    assert!(text.contains("2 | bb\n  | ^^\n  | -- whole line\n  |  ^ another primary\n"));
    assert!(text.contains("3 | cc\n  | ^ multiline\n  | -- overlap\n"));
    Ok(())
}

#[test]
fn long_spans_skip_middle_lines_and_align_line_numbers() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", b"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n")?;
    let annotations = Annotations::primary(span(source, 0, 19), "");
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert!(text.contains(" 1 | a\n   | ^\n   | ...\n10 | j\n   | ^\n"));
    Ok(())
}

#[test]
fn narrow_terminal_keeps_distant_labels_visible() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "a", b"a012345678901234567890123456789z")?;
    let annotations =
        Annotations::primary(span(source, 0, 1), "one").with_secondary(span(source, 31, 32), "two");
    let opts = RichOptions {
        terminal_width: 20,
        ..ascii()
    };
    let result = render_rich(&diagnostic(Location::None), Some(&annotations), &map, opts);
    let text = result.to_str_lossy();
    assert!(text.contains("1 | a012345678901...\n  | ^ one\n"));
    assert!(text.contains("1 | ..."));
    assert!(text.contains("z\n"));
    assert!(text.contains("two\n"));
    assert!(
        text.lines()
            .filter(|line| line.starts_with("1 |"))
            .all(|line| line.len() <= 20)
    );
    Ok(())
}

#[test]
fn fix_preview_preserves_context_for_replacement_and_insertion() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", b"mesage(ok)\r\n")?;
    let annotations = Annotations::default()
        .with_fix(Fix {
            message: "Use message.".into(),
            edits: vec![Edit {
                span: span(source, 0, 6),
                replacement: "message".into(),
            }],
            confidence: Confidence::MachineApplicable,
        })
        .with_fix(Fix {
            message: "Insert a newline.".into(),
            edits: vec![Edit {
                span: span(source, 7, 7),
                replacement: "\n".into(),
            }],
            confidence: Confidence::MaybeIncorrect,
        })
        .with_note("Check the spelling.");
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert!(text.contains(
        "  = help: Use message.\n    --> input:1:4\n    - mesage(ok)\n    + message(ok)\n"
    ));
    assert!(text.contains("  = help (review required): Insert a newline.\n"));
    assert!(text.contains("    --> input:1:8\n    - mesage(ok)\n    + mesage(\n    + ok)\n"));
    assert!(text.contains("  = note: Check the spelling.\n"));
    Ok(())
}

#[test]
fn color_and_gutters_are_independent_and_controls_are_safe() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", b"\x1b[0m")?;
    let annotations = Annotations::primary(span(source, 0, 1), "");
    let mut diag = diagnostic(Location::None);
    diag.kind = MessageKind::Warning;
    diag.category = Some(DiagCategory::Policy);
    let plain = render_rich(&diag, Some(&annotations), &map, RichOptions::default());
    let plain = plain.to_str_lossy();
    assert!(plain.starts_with("warning[CMake.Policy]: Unknown command.\n"));
    assert!(plain.contains("  ╭─▶ input:1:1\n"));
    assert!(plain.contains("1 │ �[0m\n"));
    assert!(!plain.contains('\x1b'));
    let colored = render_rich(
        &diag,
        Some(&annotations),
        &map,
        RichOptions {
            color: true,
            ..ascii()
        },
    );
    let colored = colored.to_str_lossy();
    assert!(colored.contains("\x1b[33mwarning[CMake.Policy]:\x1b[0m"));
    assert!(colored.contains("\x1b[33m^\x1b[0m"));
    assert!(colored.contains("1 | �[0m\n"));
    Ok(())
}

struct Lookup {
    map: SourceMap,
    source: SourceId,
    show_bundled: bool,
}

impl SourceLookup for Lookup {
    fn source(&self, id: SourceId) -> Option<&SourceFile> {
        self.map.get(id)
    }

    fn source_by_path(&self, path: &[u8]) -> Option<&SourceFile> {
        self.map
            .get(self.source)
            .filter(|file| file.path.as_slice() == path)
    }

    fn is_bundled_module(&self, path: &[u8]) -> bool {
        path.starts_with(b"/bundle/Modules/")
    }

    fn show_bundled_frames(&self) -> bool {
        self.show_bundled
    }
}

#[test]
fn fallback_underlines_command_and_stack_groups_bundled_frames() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "script.cmake", b"\tMeSage()\n")?;
    let mut lookup = Lookup {
        map,
        source,
        show_bundled: true,
    };
    let frame = |file: &[u8], line, name: &[u8]| Frame {
        file: Arc::from(file),
        line,
        name: Some(Arc::from(name)),
        kind: FrameKind::Command,
    };
    let stack = Backtrace::default()
        .push(frame(b"project with spaces/root.cmake", 10, b"include"))
        .push(frame(b"/bundle/Modules/B.cmake", 1, b"include"))
        .push(frame(b"/bundle/Modules/A.cmake", 2, b"include"))
        .push(frame(b"script.cmake", 1, b"mesage"));
    let diag = diagnostic(Location::Backtrace(stack));
    let result = render_rich(&diag, None, &lookup, ascii());
    let text = result.to_str_lossy();
    assert!(text.contains(" --> script.cmake:1:2 (mesage)\n"));
    assert!(text.contains("1 |     MeSage()\n  |     ^^^^^^\n"));
    assert!(text.contains(concat!(
        "  Call stack (most recent call first):\n",
        "    ... 2 frames in CMake modules\n",
        "      /bundle/Modules/A.cmake:2 (include)\n",
        "      /bundle/Modules/B.cmake:1 (include)\n",
        "    project with spaces/root.cmake:10 (include)\n",
    )));
    lookup.show_bundled = false;
    let collapsed = render_rich(&diag, None, &lookup, ascii());
    assert!(collapsed.to_str_lossy().contains(concat!(
        "  Call stack (most recent call first):\n",
        "    ... 2 frames in CMake modules\n",
        "    project with spaces/root.cmake:10 (include)\n",
    )));
    assert!(!collapsed.to_str_lossy().contains("/bundle/Modules/"));
    let result = render_rich(
        &diagnostic(Location::Backtrace(Backtrace::default().push(frame(
            b"script.cmake",
            1,
            b"mesage",
        )))),
        None,
        &SourceMap::default(),
        ascii(),
    );
    assert!(
        result
            .to_str_lossy()
            .contains(" --> script.cmake:1 (mesage)\n")
    );
    Ok(())
}

#[test]
fn locationless_body_keeps_preformatted_lines() {
    let mut diag = diagnostic(Location::None);
    diag.body = "First line.\nUse /a/two  spaces.cmake.\n\n\tkeep   spacing\n\n  link_libraries(previous_lib)\nMore detail.".into();
    let result = render_rich(&diag, None, &SourceMap::default(), ascii());
    assert_eq!(
        result.as_slice(),
        b"error: First line.\n  Use /a/two  spaces.cmake.\n\n  \tkeep   spacing\n\n    link_libraries(previous_lib)\n  More detail.\n\n",
    );
}

#[test]
fn fallback_without_command_name_renders_parse_snippets_and_clean_unterminated_strings()
-> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(
        &mut map,
        "CMakeLists.txt",
        b"cmake_minimum_required(VERSION 4.5)\nproject(P LANGUAGES NONE)\nif(TRUE\n",
    )?;
    let lookup = Lookup {
        map,
        source,
        show_bundled: false,
    };
    let mut diag = diagnostic(Location::FileLine {
        file: Arc::from(b"CMakeLists.txt".as_slice()),
        line: 3,
    });
    diag.body = "Parse error.  Function missing ending \")\".  End of file reached.".into();
    let rendered = render_rich(&diag, None, &lookup, RichOptions::default());
    let text = rendered.to_str_lossy();
    assert!(text.starts_with("error[parse]: Parse error."));
    assert!(text.contains("  ╭─▶ CMakeLists.txt:3:1\n"));
    assert!(text.contains("3 │ if(TRUE\n"));
    assert!(text.contains("this command has no closing \")\""));

    let mut map2 = SourceMap::default();
    let source2 = add(
        &mut map2,
        "CMakeLists.txt",
        b"cmake_minimum_required(VERSION 4.5)\nmessage(STATUS \"hello)\n",
    )?;
    let lookup2 = Lookup {
        map: map2,
        source: source2,
        show_bundled: false,
    };
    let mut diag2 = diagnostic(Location::FileLine {
        file: Arc::from(b"CMakeLists.txt".as_slice()),
        line: 3,
    });
    diag2.body =
        "Parse error.  Function missing ending \")\".  Instead found unterminated string with text \"hello)\n\"."
            .into();
    let rendered2 = render_rich(&diag2, None, &lookup2, RichOptions::default());
    let text2 = rendered2.to_str_lossy();
    assert!(text2.starts_with("error[parse]: "));
    assert!(!text2.lines().any(|line| line.trim() == "\"."));
    assert!(text2.contains("2 │ message(STATUS \"hello)\n"));
    assert!(text2.contains("the string that starts here has no closing quote"));
    Ok(())
}

#[test]
fn rich_codes_classify_send_error_policy_version_unknown_command_and_missing_target()
-> Result<(), &'static str> {
    let mut send = diagnostic(Location::Backtrace(Backtrace::default().push(Frame {
        file: Arc::from(b"CMakeLists.txt".as_slice()),
        line: 3,
        name: Some(Arc::from(b"message".as_slice())),
        kind: FrameKind::Command,
    })));
    send.effect = Effect::SetError;
    send.body = "non-fatal send error".into();
    let send_rendered = render_rich(&send, None, &SourceMap::default(), ascii());
    let send_text = send_rendered.to_str_lossy();
    assert!(send_text.starts_with("error[send-error]: non-fatal send error"));
    assert!(!send_text.contains("CMake.FatalError"));

    let mut generic_set_err = diagnostic(Location::FileLine {
        file: Arc::from(b"CMakeLists.txt".as_slice()),
        line: 1,
    });
    generic_set_err.effect = Effect::SetError;
    generic_set_err.body = "other non-fatal".into();
    assert!(
        render_rich(&generic_set_err, None, &SourceMap::default(), ascii())
            .to_str_lossy()
            .starts_with("error[CMake.Error]:")
    );

    let mut unknown = diagnostic(Location::None);
    unknown.body = "Unknown CMake command \"add_executabel\".".into();
    assert!(
        render_rich(&unknown, None, &SourceMap::default(), ascii())
            .to_str_lossy()
            .starts_with("error[unknown-command]:")
    );

    let mut missing = diagnostic(Location::None);
    missing.body = "Target \"app\" links to:\n\n  fmt::fmt\n\nbut the target was not found.".into();
    assert!(
        render_rich(&missing, None, &SourceMap::default(), ascii())
            .to_str_lossy()
            .starts_with("error[missing-target]:")
    );

    let mut map = SourceMap::default();
    let source = add(
        &mut map,
        "CMakeLists.txt",
        b"cmake_minimum_required(VERSION 3.1)\n",
    )?;
    let annotations = Annotations::primary(span(source, 0, 22), "");
    let mut policy = diagnostic(Location::Backtrace(Backtrace::default().push(Frame {
        file: Arc::from(b"CMakeLists.txt".as_slice()),
        line: 1,
        name: Some(Arc::from(b"cmake_minimum_required".as_slice())),
        kind: FrameKind::Command,
    })));
    policy.body = "Compatibility with CMake < 3.5 has been removed from CMake.\n\nUpdate the VERSION argument <min> value.".into();
    let policy_rendered = render_rich(&policy, Some(&annotations), &map, ascii());
    let policy_text = policy_rendered.to_str_lossy();
    assert!(policy_text.starts_with("error[policy-version]:"));
    assert!(policy_text.contains("  = help: use a version range\n"));
    assert!(policy_text.contains("    + cmake_minimum_required(VERSION 3.5..."));
    assert!(policy_text.contains("-DCMAKE_POLICY_VERSION_MINIMUM=3.5"));
    assert!(!policy_text.contains("Update the VERSION argument"));
    Ok(())
}

#[test]
fn unavailable_source_keeps_fallback_location_and_label_message() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "unavailable", b"input")?;
    let annotations = Annotations::primary(span(source, 0, 1), "missing source");
    let diag = diagnostic(Location::FileLine {
        file: Arc::from(b"fallback".as_slice()),
        line: 23,
    });
    let result = render_rich(&diag, Some(&annotations), &SourceMap::default(), ascii());
    let text = result.to_str_lossy();
    assert!(text.contains(" --> fallback:23\n"));
    assert!(text.contains("  = note: missing source\n"));
    Ok(())
}

#[test]
fn attached_annotations_use_editor_columns_and_terminal_cells() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let prefix = "\t界x\na\u{0301}👩🏽‍💻界\tx\n";
    let mut bytes = prefix.as_bytes().to_vec();
    bytes.extend_from_slice(b"\xffx");
    let source = add(&mut map, "input", &bytes)?;
    let second = u32::try_from(prefix.rfind('x').ok_or("Missing token")?).map_err(|_| "Offset")?;
    let third = u32::try_from(bytes.len()).map_err(|_| "Offset")?;
    let annotations = Annotations::primary(span(source, 4, 5), "wide")
        .with_secondary(span(source, second, second + 1), "combined")
        .with_secondary(span(source, third - 1, third), "malformed")
        .with_secondary(span(source, third, third), "end of file");
    let mut diag = diagnostic(Location::None);
    diag.annotations = Some(Box::new(annotations));
    let result = render_rich(&diag, None, &map, ascii());
    assert!(result.to_str_lossy().contains(concat!(
        " --> input:1:3\n",
        "  |\n",
        "1 |     界x\n",
        "  |       ^ wide\n",
        "2 | á👩🏽<U+200D>💻界 x\n",
        "  |                 - combined\n",
        "3 | �x\n",
        "  |  - malformed\n",
        "  |   - end of file\n",
    )));
    Ok(())
}

#[test]
fn crop_keeps_the_primary_token_and_wraps_the_label_at_eighty_cells() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let left = "界".repeat(160);
    let right = "界".repeat(40);
    let bytes = format!("{left}👩‍💻{right}");
    let source = add(&mut map, "input", bytes.as_bytes())?;
    let start = u32::try_from(left.len()).map_err(|_| "Offset")?;
    let annotations = Annotations::primary(span(source, start + 1, start + 2), "a".repeat(100));
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        RichOptions {
            terminal_width: 80,
            ..ascii()
        },
    );
    let text = result.to_str_lossy();
    let mut lines = text.lines();
    let excerpt = lines
        .find(|line| line.starts_with("1 | "))
        .ok_or("Missing excerpt")?;
    assert!(excerpt.starts_with("1 | ..."));
    assert!(excerpt.contains("👩<U+200D>💻"));
    assert!(excerpt.ends_with("..."));
    assert!(Cells::new(excerpt.as_bytes()).width() <= 80);
    let marker = lines.next().ok_or("Missing marker")?;
    assert!(marker.contains("^^"));
    let marker_col = marker.find('^').ok_or("Missing marker column")?;
    let token_byte = excerpt.find('👩').ok_or("Missing token column")?;
    assert_eq!(
        marker_col,
        Cells::new(excerpt.as_bytes()).column(token_byte, false)
    );
    let wrap = lines.next().ok_or("Missing wrapped label")?;
    assert!(wrap.starts_with("  | a"));
    assert!(wrap.len() <= 80);
    Ok(())
}

#[test]
fn policy_heading_and_suppression_remain_visible() {
    let mut diag = diagnostic(Location::None);
    diag.category = Some(DiagCategory::Policy);
    diag.policy = Some(PolicyId::new(224));
    diag.kind = MessageKind::Warning;
    let map = SourceMap::default();
    let warning = render_rich(&diag, None, &map, ascii());
    assert!(
        warning
            .to_str_lossy()
            .starts_with("warning[CMake.Policy CMP0224]:")
    );
    assert!(
        warning
            .to_str_lossy()
            .contains("-Wno-author or -Wno-policy")
    );
    diag.kind = MessageKind::AuthorError;
    let error = render_rich(&diag, None, &map, ascii());
    assert!(
        error
            .to_str_lossy()
            .starts_with("error[CMake.Policy CMP0224]:")
    );
    assert!(
        error
            .to_str_lossy()
            .contains("-Wno-error=author or -Wno-error=policy")
    );
}

#[test]
fn fix_edits_on_the_same_and_adjacent_lines_share_a_hunk() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", b"set(a mesage)\nset(b old)\n")?;
    let edits = [(20, 23, "new"), (6, 12, "message"), (4, 5, "first")]
        .into_iter()
        .map(|(start, end, replacement)| Edit {
            span: span(source, start, end),
            replacement: replacement.into(),
        })
        .collect();
    let annotations = Annotations::default().with_fix(Fix {
        message: "Correct all names.".into(),
        edits,
        confidence: Confidence::MachineApplicable,
    });
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        ascii(),
    );
    let text = result.to_str_lossy();
    assert_eq!(text.matches("    --> input:").count(), 1);
    assert!(text.contains(concat!(
        "    - set(a mesage)\n",
        "    - set(b old)\n",
        "    + set(first message)\n",
        "    + set(b new)\n",
    )));
    Ok(())
}

#[test]
fn invalid_edits_keep_help_without_showing_a_partial_fix() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let source = add(&mut map, "input", "aéz".as_bytes())?;
    let bad_source = add(&mut map, "bad", b"\xff")?;
    let mut unavailable = SourceMap::default();
    add(&mut unavailable, "unused 1", b"")?;
    add(&mut unavailable, "unused 2", b"")?;
    let absent = add(&mut unavailable, "absent", b"a")?;
    let invalid = [
        (source, 4, 5, b"b".as_slice()),
        (source, 3, 1, b"b".as_slice()),
        (source, 2, 3, b"b".as_slice()),
        (source, 1, 3, b"\xff".as_slice()),
        (source, 0, 3, b"b".as_slice()),
        (source, 0, 0, b"b".as_slice()),
        (bad_source, 0, 1, b"b".as_slice()),
        (absent, 0, 1, b"b".as_slice()),
    ];
    for (id, start, end, replacement) in invalid {
        let annotations = Annotations::default().with_fix(Fix {
            message: "Inspect the replacement.".into(),
            edits: vec![
                Edit {
                    span: span(source, 0, 1),
                    replacement: "x".into(),
                },
                Edit {
                    span: span(id, start, end),
                    replacement: replacement.into(),
                },
            ],
            confidence: Confidence::MaybeIncorrect,
        });
        let result = render_rich(
            &diagnostic(Location::None),
            Some(&annotations),
            &map,
            ascii(),
        );
        let text = result.to_str_lossy();
        assert!(text.contains("  = help (review required): Inspect the replacement.\n"));
        assert!(text.contains("  = note: Cannot show the edit preview.\n"));
        assert!(!text.contains("    -->"));
        assert!(!text.contains("    + "));
    }
    Ok(())
}

#[test]
fn fix_preview_crops_cells_and_marks_omitted_lines() -> Result<(), &'static str> {
    let mut map = SourceMap::default();
    let left = format!("{}\t", "界".repeat(101));
    let bytes = format!("{left}old end\n");
    let end = u32::try_from(left.len()).map_err(|_| "Offset")? + 3;
    let source = add(&mut map, "input", bytes.as_bytes())?;
    let annotations = Annotations::default().with_fix(Fix {
        message: "Replace the token.".into(),
        edits: vec![Edit {
            span: span(source, 0, end),
            replacement: format!("{left}👩‍💻new\ntwo\nthree\nfour\nfive").into(),
        }],
        confidence: Confidence::MachineApplicable,
    });
    let result = render_rich(
        &diagnostic(Location::None),
        Some(&annotations),
        &map,
        RichOptions {
            terminal_width: 80,
            ..ascii()
        },
    );
    let text = result.to_str_lossy();
    assert!(text.contains("  old end\n"));
    assert!(text.contains("  👩<U+200D>💻new\n"));
    assert!(text.contains("    + ...\n    + five end\n"));
    assert!(
        text.lines()
            .filter(|line| line.starts_with("    + ") || line.starts_with("    - "))
            .all(|line| Cells::new(line.as_bytes()).width() <= 80)
    );
    Ok(())
}

const PACKAGE_BODY: &str = "Could not find a package configuration file provided by \"Foo\" with any of the following names:\n\n  FooConfig.cmake\n  foo-config.cmake";
const TARGET_BODY: &str = "Target \"app\" links to:\n\n  fmt::fmt\n\nbut the target was not found.";
const VISIBILITY_BODY: &str =
    "INTERFACE library can only be used with the INTERFACE keyword of target_link_libraries";
const GENERATOR_BODY: &str =
    "Error: generator : Ninja\nDoes not match the generator used previously: Unix Makefiles";

fn hint_cases() -> [(&'static str, &'static str); 4] {
    [
        (
            PACKAGE_BODY,
            "  = help: Run 'wefti explain why-not Foo' to see searched paths, or pass -DFoo_DIR=<dir> / -DCMAKE_PREFIX_PATH=<prefix>.\n",
        ),
        (
            TARGET_BODY,
            "  = help: Run 'wefti explain --targets' to list targets in this build.\n",
        ),
        (
            VISIBILITY_BODY,
            "  = help: Use INTERFACE for header-only targets, or keep PUBLIC, PRIVATE, and INTERFACE consistent across every target_link_libraries() call on the same target.\n",
        ),
        (
            GENERATOR_BODY,
            "  = help: Pass --fresh to clear the existing cache, or choose a separate -B build directory.\n",
        ),
    ]
}

#[test]
fn rich_output_ends_with_actionable_help_for_known_failures() {
    let options = RichOptions {
        terminal_width: 4096,
        ..ascii()
    };
    for (body, help) in hint_cases() {
        let mut diag = diagnostic(Location::None);
        diag.body = body.into();
        let text = render_rich(&diag, None, &SourceMap::default(), options).to_string();
        assert!(text.ends_with(&format!("{help}\n")), "{text}");
        assert_eq!(text.matches("= help:").count(), 1, "{text}");
    }
}

#[test]
fn rich_output_has_no_help_for_other_failures() {
    let mut diag = diagnostic(Location::None);
    diag.body = "Something else failed.".into();
    let text = render_rich(&diag, None, &SourceMap::default(), ascii()).to_string();
    assert!(!text.contains("= help"), "{text}");
}

#[test]
fn missing_target_hint_keeps_the_typo_suggestion_and_adds_no_duplicate() {
    let options = RichOptions {
        terminal_width: 4096,
        ..ascii()
    };
    let mut diag = diagnostic(Location::None);
    diag.body = TARGET_BODY.into();
    let suggestion = Annotations {
        fixes: vec![Fix {
            message: "Use fmt.".into(),
            edits: Vec::new(),
            confidence: Confidence::MaybeIncorrect,
        }],
        ..Annotations::default()
    };
    let text = render_rich(&diag, Some(&suggestion), &SourceMap::default(), options).to_string();
    assert!(
        text.contains("  = help (review required): Use fmt.\n"),
        "{text}"
    );
    assert_eq!(text.matches("wefti explain --targets").count(), 1, "{text}");

    let repeated = Annotations {
        notes: vec!["Run 'wefti explain --targets' to list targets in this build.".into()],
        ..Annotations::default()
    };
    let text = render_rich(&diag, Some(&repeated), &SourceMap::default(), options).to_string();
    assert_eq!(text.matches("wefti explain --targets").count(), 1, "{text}");
}

#[test]
fn compat_render_is_unchanged_by_hints() {
    use crate::render::{RenderOptions as CompatOptions, render};

    for (body, _) in hint_cases() {
        let mut diag = diagnostic(Location::None);
        diag.body = body.into();
        let compat = render(&diag, &CompatOptions::default()).to_string();
        for hint in [
            "wefti explain",
            "--fresh",
            "= help",
            "Use INTERFACE for header-only",
        ] {
            assert!(!compat.contains(hint), "{compat}");
        }
        assert!(compat.starts_with("CMake Error:"), "{compat}");
    }
}

#[test]
fn compat_render_keeps_the_exact_cmake_bytes() {
    use crate::render::{RenderOptions as CompatOptions, render};

    let mut diag = diagnostic(Location::None);
    diag.body = "Does not match the generator used previously: Unix Makefiles".into();
    let compat = render(&diag, &CompatOptions::default());
    assert_eq!(
        compat.as_slice(),
        b"CMake Error: Does not match the generator used previously: Unix Makefiles\n"
    );
}

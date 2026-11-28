#![allow(clippy::expect_used)]

use super::*;

fn capture(pattern: &[u8], input: &[u8]) -> Option<Captures> {
    Regex::new(pattern)
        .expect("valid pattern")
        .find_at(input, 0, MatchOptions::default(), &mut 100_000)
        .expect("sufficient budget")
}

fn spans(pattern: &[u8], input: &[u8], count: usize) -> Vec<Option<(usize, usize)>> {
    capture(pattern, input)
        .expect("matching input")
        .groups
        .into_iter()
        .take(count)
        .collect()
}

#[test]
fn searches_raw_bytes_and_includes_end_of_input() {
    assert_eq!(spans(b"^...$", &[0xc3, 0xa9, b'\n'], 1), vec![Some((0, 3))]);
    assert_eq!(spans(b".", b"\0", 1), vec![Some((0, 1))]);
    assert_eq!(spans(b"a{2}", b"aa a{2}", 1), vec![Some((3, 7))]);
    assert_eq!(spans(br"\d\1\.", b"xd1.", 1), vec![Some((1, 4))]);
    assert_eq!(spans(b"$", b"a\n", 1), vec![Some((2, 2))]);
    assert!(capture(b"a$", b"a\n").is_none());
    assert!(capture(b"^a", b"ba").is_none());
    assert_eq!(spans(b"", b"", 1), vec![Some((0, 0))]);
}

#[test]
fn parses_cmake_bracket_classes() {
    let cases: &[(&[u8], &[u8], usize)] = &[
        (b"[a-z]", b"9m", 1),
        (b"[]a]", b"]a", 0),
        (b"[^]a]", b"]ab", 2),
        (b"[-ab]", b"-", 0),
        (b"[ab-]", b"-", 0),
        (b"[--a]", b"0", 0),
        (b"[a-b-c]", b"-c", 1),
        (b"[a-a]", b"a", 0),
        (br"[\]", br"\", 0),
        (br"[\n]", br"\", 0),
        (b"[\x80-\xff]", b"a\xc3", 1),
    ];
    for &(pattern, input, start) in cases {
        assert_eq!(spans(pattern, input, 1), vec![Some((start, start + 1))]);
    }
    assert_eq!(spans(b"[[:alpha:]]", b"x]:]", 1), vec![Some((2, 4))]);
    assert!(capture(b"[[:alpha:]]", b"z]").is_none());
}

#[test]
fn rejects_invalid_cmake_syntax() {
    let cases: &[(&[u8], &str)] = &[
        (b"(a", "Unmatched parentheses."),
        (b"a)", "Unmatched parentheses."),
        (b"[a", "Unmatched []."),
        (b"[]", "Unmatched []."),
        (b"[^]", "Unmatched []."),
        (b"[z-a]", "Invalid range in []."),
        (b"[a--]", "Invalid range in []."),
        (b"\\", "Trailing backslash."),
        (b"a**", "Nested *?+."),
        (b"a+?", "Nested *?+."),
        (b"a??", "Nested *?+."),
        (b"*a", "?+* follows nothing."),
        (b"+a", "?+* follows nothing."),
        (b"?a", "?+* follows nothing."),
        (b"(?:a)", "?+* follows nothing."),
        (b"(?=a)", "?+* follows nothing."),
        (b"(?i)", "?+* follows nothing."),
    ];
    for &(pattern, message) in cases {
        let error = Regex::new(pattern).expect_err("invalid pattern");
        assert_eq!(
            error.message,
            format!("RegularExpression::compile(): {message}")
        );
    }

    for pattern in ["(a*)*", "(a|)*", "(a|)+", "(a?|bc)*", "^*", "$+"] {
        let error = Regex::new(pattern.as_bytes()).expect_err("invalid repetition");
        assert_eq!(
            error.message,
            "RegularExpression::compile() : *+ operand could be empty."
        );
    }
    assert_eq!(
        spans(b"(a?b)*", b"bab", 2),
        vec![Some((0, 3)), Some((1, 3))]
    );
    assert_eq!(spans(b"^?a", b"a", 1), vec![Some((0, 1))]);
}

#[test]
fn limits_the_cmake_bytecode_size() {
    for (atom, max) in [(b"a".as_slice(), 65_523), (b".", 21_842), (b"[a-z]", 2_184)] {
        assert!(Regex::new(&atom.repeat(max)).is_ok());
        let error = Regex::new(&atom.repeat(max + 1)).expect_err("large pattern");
        assert_eq!(
            error.message,
            "RegularExpression::compile(): Expression too big."
        );
    }
}

#[test]
fn backtracks_in_order_and_restores_captures() {
    assert_eq!(spans(b"(a|aa)", b"aa", 2), vec![Some((0, 1)), Some((0, 1))]);
    assert_eq!(
        spans(b"(a|aa)$", b"aa", 2),
        vec![Some((0, 2)), Some((0, 2))]
    );
    assert_eq!(
        spans(b"(a+)a$", b"aaa", 2),
        vec![Some((0, 3)), Some((0, 2))]
    );
    assert_eq!(
        spans(b"(a?)(a)", b"a", 3),
        vec![Some((0, 1)), Some((0, 0)), Some((0, 1))]
    );
    assert_eq!(
        spans(b"(a(b)?)+", b"aba", 3),
        vec![Some((0, 3)), Some((2, 3)), Some((1, 2))]
    );
    assert_eq!(
        spans(b"(a(b?))+", b"aba", 3),
        vec![Some((0, 3)), Some((2, 3)), Some((3, 3))]
    );
    assert_eq!(
        spans(b"(a(b)|a)c", b"ac", 3),
        vec![Some((0, 2)), Some((0, 1)), None]
    );
    assert_eq!(
        spans(b"((a)|b)*c", b"bac", 3),
        vec![Some((0, 3)), Some((1, 2)), Some((1, 2))]
    );
}

#[test]
fn captures_thirty_one_groups_and_exports_ten_match_variables() {
    let pattern = b"(a)".repeat(31);
    let input = b"a".repeat(31);
    assert_eq!(Regex::new(&pattern).expect("31 groups").group_count(), 31);
    let captures = capture(&pattern, &input).expect("31 captures");
    assert_eq!(captures.groups.last(), Some(&Some((30, 31))));
    let (vars, count) = captures.match_vars(&input);
    assert_eq!(
        vars.first().map(|var| var.as_slice()),
        Some(input.as_slice())
    );
    assert!(vars.iter().skip(1).all(|var| var.as_slice() == b"a"));
    assert_eq!(count, Some(9));

    let error = Regex::new(&b"()".repeat(32)).expect_err("32 groups");
    assert_eq!(
        error.message,
        "RegularExpression::compile(): Too many parentheses."
    );
    assert_eq!(
        capture(b"(a?)(a)", b"a").expect("match").match_vars(b"a").1,
        Some(2)
    );
    assert_eq!(
        capture(b"a()", b"a").expect("match").match_vars(b"a").1,
        Some(0)
    );
    assert_eq!(capture(b"()", b"").expect("match").match_vars(b"").1, None);
}

#[test]
fn controls_beginning_anchor_at_nonzero_offsets() {
    let regex = Regex::new(b"^.").expect("valid pattern");
    for (bol_at_start, start, expected) in [
        (true, 0, Some((0, 1))),
        (true, 1, Some((1, 2))),
        (false, 0, Some((0, 1))),
        (false, 1, None),
        (true, 3, None),
    ] {
        let options = MatchOptions {
            bol_at_start,
            ..MatchOptions::default()
        };
        let found = regex
            .find_at(b"abc", start, options, &mut 100)
            .expect("budget");
        assert_eq!(
            found.and_then(|caps| caps.groups.first().copied().flatten()),
            expected
        );
    }
}

#[test]
fn retries_after_an_empty_match() {
    let regex = Regex::new(b"a*").expect("valid pattern");
    let mut from = 0;
    let mut options = MatchOptions {
        bol_at_start: false,
        allow_empty_at_start: true,
    };
    let mut matches = Vec::new();
    let mut budget = 100;
    while let Some(caps) = regex
        .find_at(b"ba", from, options, &mut budget)
        .expect("budget")
    {
        let (start, end) = caps.groups.first().copied().flatten().expect("full match");
        matches.push((start, end));
        from = end;
        options.allow_empty_at_start = start != end;
    }
    assert_eq!(matches, vec![(0, 0), (1, 2), (2, 2)]);

    let regex = Regex::new(b"a*|b").expect("valid pattern");
    let found = regex.find_at(b"bb", 0, options, &mut 100).expect("budget");
    assert_eq!(
        found.and_then(|caps| caps.groups.first().copied().flatten()),
        Some((0, 1))
    );
    let found = Regex::new(b"")
        .expect("valid pattern")
        .find_at(b"b", 0, options, &mut 100)
        .expect("budget");
    assert_eq!(
        found.and_then(|caps| caps.groups.first().copied().flatten()),
        Some((1, 1))
    );
}

#[test]
fn limits_work_during_backtracking_and_literal_comparison() {
    let regex = Regex::new(b"^(a|aa)*b$").expect("valid pattern");
    let mut budget = 100;
    assert_eq!(
        regex.find_at(&[b'a'; 50], 0, MatchOptions::default(), &mut budget),
        Err(RegexLimit)
    );
    assert_eq!(budget, 0);
    let regex = Regex::new(b"abcdef").expect("valid pattern");
    assert_eq!(
        regex.find_at(b"abcdef", 0, MatchOptions::default(), &mut 2),
        Err(RegexLimit)
    );
    assert_eq!(
        regex.find_at(b"", 0, MatchOptions::default(), &mut 0),
        Err(RegexLimit)
    );
}

#[test]
fn expands_cmake_replacement_escapes() {
    let caps = capture(b"(a)(b)?", b"a").expect("match");
    let output = expand_replacement(br"\0-\10-\2-\\-\n", b"a", &caps, 2).expect("replacement");
    assert_eq!(output.as_slice(), b"a-a0--\\-\n");
    for (template, diagnostic) in [
        (br"\3".as_slice(), "out-of-range escape"),
        (br"\t", "Unknown escape"),
        (b"\\", "ends in a backslash"),
    ] {
        let error = expand_replacement(template, b"a", &caps, 2).expect_err("invalid replacement");
        assert!(error.message.contains(diagnostic));
    }
}

#[test]
fn cache_reuses_compiled_patterns() {
    let mut cache = RegexCache::default();
    let first = cache.get_or_compile(b"(a)").expect("valid pattern");
    let second = cache.get_or_compile(b"(a)").expect("valid pattern");
    assert!(Arc::ptr_eq(&first, &second));
    assert!(cache.get_or_compile(b"(").is_err());
}

#[test]
fn converts_cmake_glob_patterns() {
    let cases: &[(&[u8], &[u8], &[u8])] = &[
        (b"a*.?", b"a.b", b"ba.b"),
        (b"a?", b"ab", b"a"),
        (b".*", b".hidden", b"hidden"),
        (b"?", b"\n", b"\xc3\xa9"),
        (b"[a-c]", b"c", b"d"),
        (b"[!ab]", b"c", b"a"),
        (b"[^ab]", b"c", b"b"),
        (b"[]a]", b"]", b"b"),
        (b"[!]a]", b"b", b"]"),
        (b"[]", b"[]", b"]"),
        (b"[!]", b"[!]", b"]"),
        (b"[a*", b"[abc", b"abc"),
        (b"[[]", b"[", b"]"),
        (br"a\*\?", b"a*?", b"abx"),
        (br"a.()+|^$", b"a.()+|^$", b"abc"),
        (br"a\\", br"a\", b"a"),
    ];
    for &(pattern, input, other) in cases {
        let regex = glob::to_regex(pattern);
        assert!(capture(&regex, input).is_some(), "{pattern:?} on {input:?}");
        assert!(capture(&regex, other).is_none(), "{pattern:?} on {other:?}");
    }
    assert_eq!(glob::to_regex(b"a*.?").as_slice(), br"^a.*\..$");
    assert!(capture(&glob::to_regex(b""), b"").is_some());
    assert!(capture(&glob::to_regex(b"*"), b"").is_some());
    assert!(Regex::new(&glob::to_regex(b"[z-a]")).is_err());
}

#[test]
fn matcher_reuses_scratch_after_success_and_budget_exhaustion() -> Result<(), RegexError> {
    let re = Regex::new(b"(a+)(b)|c")?;
    let mut scratch = Scratch::default();
    let options = MatchOptions::default();
    let input = b"aabc";
    let first = re.find_at_with_scratch(input, 0, options, &mut 100, &mut scratch);
    assert!(
        first.is_ok_and(|caps| {
            caps.is_some_and(|caps| caps.groups.get(2) == Some(&Some((2, 3))))
        })
    );
    assert_eq!(
        re.find_at_with_scratch(input, 0, options, &mut 4, &mut scratch),
        Err(RegexLimit)
    );
    let expected = re.find_at(input, 3, options, &mut 100);
    assert!(expected.as_ref().is_ok_and(|caps| caps.is_some()));
    assert_eq!(
        re.find_at_with_scratch(input, 3, options, &mut 100, &mut scratch),
        expected
    );
    Ok(())
}

#[test]
fn greedy_dotstar_license_matches_last_viable_occurrence_within_budget() -> Result<(), RegexError> {
    let re = Regex::new(b".*# License")?;
    let mut text = Vec::new();
    text.extend_from_slice(b"/* header\n");
    for _ in 0..200 {
        text.extend_from_slice(b"Copyright (C) 2026 Example Contributors. All rights reserved.\n");
    }
    text.extend_from_slice(b"# License first\n");
    for _ in 0..200 {
        text.extend_from_slice(b"More license text spanning multiple lines and paragraphs.\n");
    }
    let last_start = text.len();
    text.extend_from_slice(b"# License");
    let last_end = text.len();
    for _ in 0..300 {
        text.extend_from_slice(b"Trailing source code lines after the final license marker.\n");
    }

    let mut budget = 20_000;
    let caps = re
        .find_at(&text, 0, MatchOptions::default(), &mut budget)
        .expect("must finish well within step budget")
        .expect("must match");
    assert_eq!(caps.groups[0], Some((0, last_end)));
    assert!(budget > 10_000, "remaining budget too low: {budget}");
    assert!(last_start > 10_000);

    // Non-matching large input must also finish quickly within budget (no O(N^2)).
    let no_match = b"No license marker anywhere in this line.\n".repeat(1000);
    let mut budget = 20_000;
    assert_eq!(
        re.find_at(&no_match, 0, MatchOptions::default(), &mut budget),
        Ok(None)
    );
    assert!(budget > 10_000, "remaining budget too low: {budget}");

    // Tiny budget on large input must hit RegexLimit (no unmetered scan bypass).
    let mut tiny = 10;
    assert_eq!(
        re.find_at(&no_match, 0, MatchOptions::default(), &mut tiny),
        Err(RegexLimit)
    );
    assert_eq!(tiny, 0);

    // Backtracking from a later literal that fails the suffix to an earlier viable one,
    // plus capture group rollback and overlapping occurrences.
    assert_eq!(
        spans(
            b"(.*)(# License) foo",
            b"x # License foo y # License bar",
            3
        ),
        vec![Some((0, 15)), Some((0, 2)), Some((2, 11))]
    );
    assert_eq!(spans(b".*aa$", b"aaa", 1), vec![Some((0, 3))]);
    assert_eq!(spans(b".*aab", b"aaab", 1), vec![Some((0, 4))]);
    assert_eq!(
        spans(b"(.*)(aa)b", b"aaab", 3),
        vec![Some((0, 4)), Some((0, 1)), Some((1, 3))]
    );
    Ok(())
}

#[test]
fn clock_cache_retains_hot_entries_across_eviction() -> Result<(), RegexError> {
    let mut cache = RegexCache::default();
    let hot = cache.get_or_compile(b"^hot_pattern$")?;
    for i in 0..1100 {
        let _ = cache.get_or_compile(format!("^pat_{i}$").as_bytes())?;
        if i % 100 == 0 {
            let again = cache.get_or_compile(b"^hot_pattern$")?;
            assert!(Arc::ptr_eq(&hot, &again));
        }
    }
    let after = cache.get_or_compile(b"^hot_pattern$")?;
    assert!(Arc::ptr_eq(&hot, &after));
    Ok(())
}

#[test]
fn non_dotstar_optional_prefix_matches_offset_zero_within_tiny_budget() -> Result<(), RegexError> {
    let re = Regex::new(b"a?z")?;
    let mut input = Vec::with_capacity(257);
    input.push(b'z');
    input.extend_from_slice(&[b'x'; 256]);
    let mut budget = 8;
    let caps = re
        .find_at(&input, 0, MatchOptions::default(), &mut budget)
        .expect("a?z must match at offset 0 without scanning backwards to the end")
        .expect("must match leading z");
    assert_eq!(caps.groups[0], Some((0, 1)));
    assert!(budget > 0, "remaining budget should stay positive");

    let mut az_input = Vec::with_capacity(258);
    az_input.extend_from_slice(b"az");
    az_input.extend_from_slice(&[b'x'; 256]);
    let mut az_budget = 8;
    let az_caps = re
        .find_at(&az_input, 0, MatchOptions::default(), &mut az_budget)
        .expect("a?z must match az at offset 0 within 8 steps")
        .expect("must match leading az");
    assert_eq!(az_caps.groups[0], Some((0, 2)));
    Ok(())
}

#[test]
fn literal_scans_never_exceed_remaining_step_budget_window() -> Result<(), RegexError> {
    let forward_re = Regex::new(b"zz")?;
    let mut forward_input = vec![b'x'; 15];
    forward_input.extend_from_slice(b"zz");
    let mut budget = 1;
    assert_eq!(
        forward_re.find_at(&forward_input, 0, MatchOptions::default(), &mut budget),
        Err(RegexLimit)
    );
    assert_eq!(budget, 0);

    let long_needle = vec![b'y'; 200];
    let long_forward = Regex::new(&long_needle)?;
    let mut long_input = vec![b'x'; 16];
    long_input.extend_from_slice(&long_needle);
    let mut budget = 1;
    assert_eq!(
        long_forward.find_at(&long_input, 0, MatchOptions::default(), &mut budget),
        Err(RegexLimit)
    );
    assert_eq!(budget, 0);

    let reverse_re = Regex::new(b".*zz")?;
    let mut reverse_input = b"zz".to_vec();
    reverse_input.extend_from_slice(&[b'x'; 15]);
    let mut budget = 1;
    assert_eq!(
        reverse_re.find_at(&reverse_input, 0, MatchOptions::default(), &mut budget),
        Err(RegexLimit)
    );
    assert_eq!(budget, 0);

    let mut long_reverse_pat = b".*".to_vec();
    long_reverse_pat.extend_from_slice(&long_needle);
    let long_reverse = Regex::new(&long_reverse_pat)?;
    let mut long_reverse_input = long_needle;
    long_reverse_input.extend_from_slice(&[b'x'; 16]);
    let mut budget = 1;
    assert_eq!(
        long_reverse.find_at(&long_reverse_input, 0, MatchOptions::default(), &mut budget),
        Err(RegexLimit)
    );
    assert_eq!(budget, 0);
    Ok(())
}

#[test]
fn prefilter_matches_brute_force_across_edge_cases() -> Result<(), RegexError> {
    let patterns: &[&[u8]] = &[
        // Multi-literal alternations (shared first bytes, subsumed prefixes, groups, escapes)
        b"foo|bar|baz",
        b"foo|foobar|foobaz",
        b"Cannot create parent directory|Cannot write file|Can't open",
        b"(err|warn)ing|fatal",
        br"foo\.bar|baz\+qux|\(ok\)",
        b"a+b|c+d",
        b"abc?|def?",
        // Anchors in some or all branches
        b"^foo|bar",
        b"foo|^bar",
        b"^foo|^bar",
        b"^|bar",
        b"^?foo|bar",
        b"$|foo",
        // Nullable and empty branches
        b"a*|b",
        b"foo|",
        b"|foo",
        b"()|foo",
        b"()foo|bar",
        b"a?b|c",
        b"a?b?",
        // Character classes & StartBytes fallback
        b"[A-Z]err|[0-9]warn",
        b"[^a-z]hit|miss",
        b"[a-c]1|[x-z]2",
        b"[^\x00-\xff]|abc",
        b"[^\x00-\xff]",
        // Case sensitivity
        b"ERROR|error",
        b"Foo|Bar",
        // Non-ASCII UTF-8 bytes
        b"\xc3\xa9|\xe2\x9c\x93|\xff\xfe",
        b"[\x80-\xbf]x|[\xc0-\xff]y",
        // Wildcard alternation
        b"foo|.*bar",
        b".*bar|foo",
        // Disjoint greedy class loops
        b"mkdir [^:]*: File exists",
        b"(mkdir [^:]*): File exists",
        b"[a-z]+:",
        b"[^x]*$",
        b"[^x]+$",
        b"[^0-9]+[0-9]",
    ];
    let inputs: &[&[u8]] = &[
        b"",
        b"a",
        b"foo",
        b"xfoo",
        b"foobar",
        b"bar",
        b"xbar",
        b"warning fatal",
        b"foo.bar baz+qux (ok)",
        b"aaab ccccd",
        b"ab de",
        b"Cannot write file here",
        b"Can't open file",
        b"Aerr 9warn !hit miss b1 y2",
        b"Error error ERROR Foo foo Bar",
        b"prefix \xc3\xa9 middle \xe2\x9c\x93 end \xff\xfe",
        b"abc\x80x\xc0y",
        b"mkdir foo: File exists",
        b"mkdir : File exists",
        b"mkdir a:b: File exists",
        b"mkdir no colon here",
        b"no match here at all",
    ];
    let option_sets = [
        MatchOptions {
            bol_at_start: true,
            allow_empty_at_start: true,
        },
        MatchOptions {
            bol_at_start: false,
            allow_empty_at_start: true,
        },
        MatchOptions {
            bol_at_start: true,
            allow_empty_at_start: false,
        },
        MatchOptions {
            bol_at_start: false,
            allow_empty_at_start: false,
        },
    ];

    let mut scratch_a = program::Scratch::default();
    let mut scratch_b = program::Scratch::default();
    for &pattern in patterns {
        let regex = Regex::new(pattern)?;
        for &input in inputs {
            let starts = if input.len() >= 2 {
                vec![0, 1, input.len() / 2, input.len()]
            } else {
                vec![0, input.len()]
            };
            for start in starts {
                for options in option_sets {
                    let mut budget_fast = 500_000;
                    let mut budget_brute = 500_000;
                    let fast = program::find(
                        &regex.program,
                        input,
                        start,
                        options,
                        &mut budget_fast,
                        &mut scratch_a,
                    );
                    let brute = program::find_unprefiltered(
                        &regex.program,
                        input,
                        start,
                        options,
                        &mut budget_brute,
                        &mut scratch_b,
                    );
                    assert_eq!(
                        fast, brute,
                        "mismatch for pattern={pattern:?} input={input:?} start={start} options={options:?}"
                    );
                }
            }
        }
    }

    // More than MAX_PREFILTER_PREFIXES branches falls back to StartBytes cleanly.
    let many_branches = (0..300)
        .map(|i| format!("word_{i:03}"))
        .collect::<Vec<_>>()
        .join("|");
    let many_re = Regex::new(many_branches.as_bytes())?;
    let hay = b"prefix text before word_299 suffix";
    let mut budget_fast = 500_000;
    let mut budget_brute = 500_000;
    let fast = program::find(
        &many_re.program,
        hay,
        0,
        MatchOptions::default(),
        &mut budget_fast,
        &mut scratch_a,
    );
    let brute = program::find_unprefiltered(
        &many_re.program,
        hay,
        0,
        MatchOptions::default(),
        &mut budget_brute,
        &mut scratch_b,
    );
    assert_eq!(fast, brute);
    assert_eq!(
        fast.expect("budget")
            .and_then(|caps| caps.groups.first().copied().flatten()),
        Some((19, 27))
    );
    Ok(())
}

#[test]
fn vcpkg_openblas_multi_alternative_prefilter_2mib_log() -> Result<(), RegexError> {
    let pattern = concat!(
        "LINK : fatal error LNK1102:|",
        " fatal error C1060: |",
        "LINK : fatal error LNK1318:|",
        "LINK : fatal error LNK1104:|",
        "LINK : fatal error LNK1201:|",
        "ld terminated with signal 9|",
        "Killed signal terminated program|",
        "Cannot create parent directory|",
        "Cannot write file|",
        "Can't open|",
        "mkdir [^:]*: File exists"
    );
    let regex = Regex::new(pattern.as_bytes())?;

    // Build a realistic ~2 MiB OpenBLAS compiler log full of spaces, C/K/L/l/m tokens,
    // including `mkdir -p` lines that trigger branch 11's prefix without matching `: File exists`.
    let compile_line = b"[142/2048] /usr/bin/cc -DOPENBLAS_USE64BITINT -DLINUX -DKERNEL -DCMAKE_BUILD -I/tmp/src/kernel/arm64 -O2 -Wall -c dgemm_kernel.c:42: note: ok -o CMakeFiles/openblas.dir/kernel/dgemm_kernel.c.o && ld -v\n";
    let mkdir_line =
        b"[143/2048] mkdir -p CMakeFiles/openblas.dir/kernel && /usr/bin/cc -O2 -c sgemm.c\n";
    let mut log = Vec::with_capacity(2 * 1024 * 1024 + 512);
    let mut i = 0usize;
    while log.len() < 2 * 1024 * 1024 {
        if i.is_multiple_of(64) {
            log.extend_from_slice(mkdir_line);
        } else {
            log.extend_from_slice(compile_line);
        }
        i += 1;
    }
    assert!(log.len() >= 2 * 1024 * 1024);

    // Non-matching 2 MiB log must complete with a tiny fraction of the 50M step budget.
    let initial_budget = 50_000_000u64;
    let mut budget = initial_budget;
    let result = regex.find_at(&log, 0, MatchOptions::default(), &mut budget);
    assert_eq!(result, Ok(None));
    let steps_used = initial_budget - budget;
    assert!(
        steps_used < 500_000,
        "expected < 500k steps on 2 MiB log, used {steps_used}"
    );

    // Worst-case 2 MiB log with `mkdir ` on every single line and zero `:` must stay O(N).
    let mkdir_stress_line =
        b"mkdir -p build/openblas/kernel/arm64/dgemm_object_dir && cc -O2 -c dgemm.c -o dgemm.o\n";
    let stress_log = mkdir_stress_line.repeat((2 * 1024 * 1024) / mkdir_stress_line.len() + 1);
    let mut stress_budget = initial_budget;
    assert_eq!(
        regex.find_at(&stress_log, 0, MatchOptions::default(), &mut stress_budget),
        Ok(None)
    );
    let stress_steps = initial_budget - stress_budget;
    assert!(
        stress_steps < 1_500_000,
        "expected < 1.5M steps on mkdir stress log, used {stress_steps}"
    );

    // Every branch placed at the end of the 2 MiB log must match accurately within tiny steps.
    let needles: &[&[u8]] = &[
        b"LINK : fatal error LNK1102:",
        b" fatal error C1060: ",
        b"LINK : fatal error LNK1318:",
        b"LINK : fatal error LNK1104:",
        b"LINK : fatal error LNK1201:",
        b"ld terminated with signal 9",
        b"Killed signal terminated program",
        b"Cannot create parent directory",
        b"Cannot write file",
        b"Can't open",
        b"mkdir /tmp/build/dir: File exists",
    ];
    let base_len = log.len();
    for &needle in needles {
        log.truncate(base_len);
        log.extend_from_slice(needle);
        log.extend_from_slice(b"\ntrailing line\n");
        let mut budget = initial_budget;
        let caps = regex
            .find_at(&log, 0, MatchOptions::default(), &mut budget)
            .expect("must finish within budget")
            .expect("must match branch");
        assert_eq!(caps.groups[0], Some((base_len, base_len + needle.len())));
        let steps_used = initial_budget - budget;
        assert!(
            steps_used < 500_000,
            "expected < 500k steps for {needle:?}, used {steps_used}"
        );
    }

    // Tiny budget on large input must still hit RegexLimit (strict budget metering).
    log.truncate(base_len);
    let mut tiny = 10u64;
    assert_eq!(
        regex.find_at(&log, 0, MatchOptions::default(), &mut tiny),
        Err(RegexLimit)
    );
    assert_eq!(tiny, 0);

    // Adversarial near-matches must charge comparison work to the budget.
    let adversarial = b"LINK : fatal error LNK110X ".repeat(10_000);
    let mut small = 50u64;
    assert_eq!(
        regex.find_at(&adversarial, 0, MatchOptions::default(), &mut small),
        Err(RegexLimit)
    );
    assert_eq!(small, 0);
    Ok(())
}

#[test]
fn multi_literal_charges_bucket_comparisons_and_respects_budget() -> Result<(), RegexError> {
    // 40 prefixes sharing first byte `'a'` plus `"az"` forces `common_len == 1`, so matching the
    // last `"ab...39"` prefix must first reject 39 earlier 42-byte prefixes in the same bucket.
    let mid = "b".repeat(40);
    let mut branches: Vec<String> = (0..40).map(|i| format!("a{mid}{i:02}")).collect();
    branches.push("az".to_owned());
    let pattern = branches.join("|");
    let regex = Regex::new(pattern.as_bytes())?;
    let target = format!("a{mid}39");

    // Tiny budget cannot afford scanning through 39 failed prefixes in the same bucket.
    let mut tiny = 20u64;
    assert_eq!(
        regex.find_at(target.as_bytes(), 0, MatchOptions::default(), &mut tiny),
        Err(RegexLimit)
    );
    assert_eq!(tiny, 0);

    // Sufficient budget succeeds (~1,690 VM steps + ~103 prefilter bucket steps) and proves the
    // prefilter charges failed bucket comparison bytes on top of VM steps.
    let initial = 3_000u64;
    let mut budget_fast = initial;
    let mut budget_brute = initial;
    let mut scratch_a = program::Scratch::default();
    let mut scratch_b = program::Scratch::default();
    let fast = program::find(
        &regex.program,
        target.as_bytes(),
        0,
        MatchOptions::default(),
        &mut budget_fast,
        &mut scratch_a,
    )
    .expect("sufficient budget")
    .expect("must match last prefix");
    let brute = program::find_unprefiltered(
        &regex.program,
        target.as_bytes(),
        0,
        MatchOptions::default(),
        &mut budget_brute,
        &mut scratch_b,
    )
    .expect("sufficient brute budget")
    .expect("brute must match last prefix");
    assert_eq!(fast.groups[0], Some((0, target.len())));
    assert_eq!(fast, brute);
    let steps_fast = initial - budget_fast;
    let steps_brute = initial - budget_brute;
    assert!(
        steps_fast >= steps_brute + 80,
        "expected bucket comparison work to be charged on top of VM ({steps_fast} vs {steps_brute})"
    );

    // Exact-cap rejection after ruling out the last possible start returns Ok(None), not RegexLimit.
    let exact_re = Regex::new(b"ac|zz")?;
    let mut exact_input = vec![b'x'; 14];
    exact_input.extend_from_slice(b"ab");
    let mut exact_budget = 1u64;
    assert_eq!(
        exact_re.find_at(&exact_input, 0, MatchOptions::default(), &mut exact_budget),
        Ok(None)
    );
    assert_eq!(exact_budget, 0);

    // Huge shared common prefix must still be capped to the remaining budget allowance.
    let shared = "a".repeat(500);
    let long_pattern = format!("x{shared}1|x{shared}2");
    let long_regex = Regex::new(long_pattern.as_bytes())?;
    let long_input = format!("x{shared}1");
    let mut one_step = 1u64;
    assert_eq!(
        long_regex.find_at(
            long_input.as_bytes(),
            0,
            MatchOptions::default(),
            &mut one_step
        ),
        Err(RegexLimit)
    );
    assert_eq!(one_step, 0);
    Ok(())
}

#[test]
fn many_disjoint_class_repeats_stay_within_budget_and_match_backtracking() -> Result<(), RegexError>
{
    // Exclude `\n` in the class so each line stays bounded and earlier `k00 ...` lines cannot
    // match across newlines to the final `: ok`.
    let pattern = (0..64)
        .map(|i| format!("k{i:02} [^:\n]*: ok"))
        .collect::<Vec<_>>()
        .join("|");
    let regex = Regex::new(pattern.as_bytes())?;
    assert_eq!(regex.program.num_disjoint_slots, 64);

    // Repeat non-matching lines for every branch with no colon (two hits per line to exercise
    // O(1) `class_stops` memoization reuse), then match the last branch.
    let mut log = Vec::new();
    for _ in 0..32 {
        for i in 0..64 {
            log.extend_from_slice(
                format!("k{i:02} k{i:02} payload without colon on this line\n").as_bytes(),
            );
        }
    }
    let match_start = log.len();
    let needle = b"k63 final: ok";
    log.extend_from_slice(needle);
    log.extend_from_slice(b"\n");

    let initial_budget = 2_000_000u64;
    let mut budget = initial_budget;
    let caps = regex
        .find_at(&log, 0, MatchOptions::default(), &mut budget)
        .expect("dense class_stops lookup must stay cleanly within budget")
        .expect("must match final branch");
    assert_eq!(
        caps.groups[0],
        Some((match_start, match_start + needle.len()))
    );
    let steps_used = initial_budget - budget;
    assert!(
        steps_used < 1_000_000,
        "expected < 1M steps across 64 disjoint slots, used {steps_used}"
    );

    // Verify backtracking to an earlier offset does not reuse a cached stop from a later offset.
    let backtrack_re = Regex::new(b".*[^:]*:foo")?;
    let mut scratch_a = program::Scratch::default();
    let mut scratch_b = program::Scratch::default();
    let mut budget_fast = 10_000u64;
    let mut budget_brute = 10_000u64;
    let input = b"aa:foo bb:bar";
    let fast = program::find(
        &backtrack_re.program,
        input,
        0,
        MatchOptions::default(),
        &mut budget_fast,
        &mut scratch_a,
    );
    let brute = program::find_unprefiltered(
        &backtrack_re.program,
        input,
        0,
        MatchOptions::default(),
        &mut budget_brute,
        &mut scratch_b,
    );
    assert_eq!(fast, brute);
    assert_eq!(
        fast.expect("budget")
            .and_then(|caps| caps.groups.first().copied().flatten()),
        Some((0, 6))
    );
    Ok(())
}

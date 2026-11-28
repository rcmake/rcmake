#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test the `unsafe` rules of the licence scanner (ADR-001 and ADR-056)."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import licence_scan

AUDITED = Path("crates/rcmake-winproc/src/ffi.rs")
OTHER = Path("crates/rcmake-host/src/lib.rs")


def errors_for(rel: Path, content: str) -> list[str]:
    errors: list[str] = []
    licence_scan.check_unsafe(rel, content, errors)
    return errors


class RustCodeTests(unittest.TestCase):
    def test_blanks_comments_and_literals_but_keeps_lines_and_lifetimes(self):
        source = (
            "fn f<'a>(x: &'a str) -> char { // unsafe {\n"
            "    /* unsafe /* nested */ fn */ let s = \"unsafe {\\\" \";\n"
            "    let r = r#\"unsafe \"quoted\" {\"#; let b = br\"unsafe\";\n"
            "    let q = '\"'; let e = '\\''; unsafe_code(); '\\u{1F600}'\n"
            "}\n"
        )
        code = licence_scan.rust_code(source)
        self.assertEqual(len(code), len(source))
        self.assertEqual(code.count("\n"), source.count("\n"))
        self.assertNotRegex(code, r"\bunsafe\b")
        self.assertIn("fn f<'a>(x: &'a str)", code)
        self.assertIn("unsafe_code()", code)


class UnsafeRuleTests(unittest.TestCase):
    def test_other_files_reject_each_unsafe_form(self):
        for source in (
            "fn f() { unsafe { g() } }",
            "fn f() { unsafe /* comment */ { g() } }",
            "unsafe\nfn f() {}",
            "unsafe impl Send for T {}",
            "unsafe extern \"C\" { fn g(); }",
            "#[unsafe(no_mangle)] fn f() {}",
        ):
            with self.subTest(source=source):
                self.assertEqual(errors_for(OTHER, source), [f"unsafe keyword in {OTHER}:1"])

    def test_other_files_reject_allow_unsafe_code_with_any_spacing(self):
        for source in (
            "#![allow(unsafe_code)]",
            "# [ allow ( unsafe_code ) ]",
            "#[allow(\n    dead_code,\n    unsafe_code,\n)]",
            "#[cfg_attr(windows, allow(unsafe_code, reason = \"x\"))]",
            "#[expect(unsafe_code)]",
        ):
            with self.subTest(source=source):
                self.assertEqual(errors_for(OTHER, source), [f"unsafe_code allow attribute in {OTHER}"])

    def test_other_files_accept_forbid_comments_and_strings(self):
        source = (
            "#![forbid(unsafe_code)]\n"
            "//! Docs that say `#![allow(unsafe_code)]` and `unsafe { }`.\n"
            "const TEXT: &str = \"unsafe { allow(unsafe_code) }\";\n"
            "#[warn(clippy::undocumented_unsafe_blocks)]\n"
            "fn f() {}\n"
        )
        self.assertEqual(errors_for(OTHER, source), [])

    def test_audited_file_needs_a_safety_comment_directly_above_each_unsafe(self):
        documented = (
            "#![allow(unsafe_code, reason = \"ADR-056\")]\n"
            "fn f() {\n"
            "    // SAFETY: The call has no pointer arguments.\n"
            "    let a = unsafe { g() };\n"
            "    // SAFETY: The first line.\n"
            "    // More text.\n"
            "    unsafe /* note */ { g() }\n"
            "}\n"
        )
        self.assertEqual(errors_for(AUDITED, documented), [])
        undocumented = (
            "fn f() {\n"
            "    // SAFETY: Only for the next line.\n"
            "    let a = unsafe { g() };\n"
            "    let b = unsafe /* SAFETY: inline */ { g() };\n"
            "    // A comment with no marker.\n"
            "    unsafe\n"
            "    {\n"
            "        g()\n"
            "    }\n"
            "}\n"
        )
        self.assertEqual(
            errors_for(AUDITED, undocumented),
            [
                f"unsafe without a SAFETY comment directly above it in {AUDITED}:4",
                f"unsafe without a SAFETY comment directly above it in {AUDITED}:6",
            ],
        )

    def test_audited_file_rejects_unsafe_items_even_with_a_safety_comment(self):
        for keyword in ("fn", "impl", "trait", "extern"):
            source = f"// SAFETY: Not enough.\nunsafe /* c */ {keyword} item() {{}}\n"
            with self.subTest(keyword=keyword):
                self.assertEqual(
                    errors_for(AUDITED, source),
                    [f"unsafe {keyword} in audited file {AUDITED}:2"],
                )

    def test_real_audited_file_passes_and_has_unsafe_blocks(self):
        path = licence_scan.ROOT / AUDITED
        content = path.read_text(encoding="utf-8")
        self.assertGreater(len(licence_scan.UNSAFE_RE.findall(licence_scan.rust_code(content))), 5)
        self.assertEqual(errors_for(AUDITED, content), [])


if __name__ == "__main__":
    unittest.main()

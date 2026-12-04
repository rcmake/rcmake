#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Verify actions/setup-wefti metadata and run its Node.js test suite."""

from __future__ import annotations

from pathlib import Path
import re
import shutil
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[2]
ACTION_DIR = ROOT / "actions/setup-wefti"
ACTION = ACTION_DIR / "action.yml"
INDEX_JS = ACTION_DIR / "index.js"
INDEX_TEST_JS = ACTION_DIR / "index.test.js"


class ActionManifestTests(unittest.TestCase):
    def test_manifest_uses_node_runtime_and_has_no_shell_expressions(self) -> None:
        text = ACTION.read_text(encoding="utf-8")
        self.assertNotIn("${{", text)
        self.assertRegex(text, r"(?m)^\s*using:\s+node2[04]\s*$")
        self.assertRegex(text, r"(?m)^\s*main:\s+index\.js\s*$")
        self.assertTrue(INDEX_JS.is_file())
        self.assertTrue(INDEX_TEST_JS.is_file())

    def test_manifest_declares_expected_inputs_and_outputs(self) -> None:
        text = ACTION.read_text(encoding="utf-8")
        for name in (
            "version",
            "sha256",
            "cache",
            "cache-trust",
            "cache-write",
            "drop-in",
            "install-prefix",
            "cache-key-suffix",
        ):
            self.assertRegex(text, rf"(?m)^  {re.escape(name)}:\s*$")
        for output in ("version", "prefix", "cache-hit"):
            self.assertRegex(text, rf"(?m)^  {re.escape(output)}:\s*$")

    def test_index_js_handles_every_declared_input(self) -> None:
        source = INDEX_JS.read_text(encoding="utf-8")
        self.assertIn("process.env['INPUT_' + name.toUpperCase()]", source)
        for name in (
            "version",
            "sha256",
            "cache",
            "cache-trust",
            "cache-write",
            "drop-in",
            "install-prefix",
            "cache-key-suffix",
        ):
            self.assertIn(f"'{name}'", source)
        self.assertIn("pull_request_target", source)
        self.assertIn("workflow_run", source)
        self.assertIn("::add-mask::", source)


@unittest.skipUnless(shutil.which("node"), "needs Node.js")
class NodeActionTests(unittest.TestCase):
    def test_node_syntax_and_unit_suite(self) -> None:
        syntax = subprocess.run(
            ["node", "--check", str(INDEX_JS)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(syntax.returncode, 0, syntax.stdout + syntax.stderr)
        suite = subprocess.run(
            ["node", "--test", str(INDEX_TEST_JS)],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        self.assertEqual(suite.returncode, 0, suite.stdout + suite.stderr)


if __name__ == "__main__":
    unittest.main()

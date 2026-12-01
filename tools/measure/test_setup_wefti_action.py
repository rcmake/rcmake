#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Run the Linux and macOS script of actions/setup-wefti with a fake installer."""

from __future__ import annotations

import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[2]
ACTION = ROOT / "actions/setup-wefti/action.yml"

# The fake installer records its arguments and installs a fake `wefti`.
FAKE_INSTALLER = """\
#!/usr/bin/env bash
set -euo pipefail
printf '%s\\n' "$@" > "$RECORD"
prefix="$2"
mkdir -p "$prefix/bin"
printf '#!/bin/sh\\necho "cmake version 4.5.1"\\necho "wefti 0.3.1"\\n' > "$prefix/bin/wefti"
chmod +x "$prefix/bin/wefti"
"""


def run_blocks(text: str) -> list[str]:
    """Return the body of each `run: |` block of a YAML file."""
    lines = text.splitlines()
    blocks = []
    for index, line in enumerate(lines):
        if line.strip() != "run: |":
            continue
        indent = len(line) - len(line.lstrip())
        body = []
        for following in lines[index + 1:]:
            if following.strip() and len(following) - len(following.lstrip()) <= indent:
                break
            body.append(following)
        blocks.append(textwrap.dedent("\n".join(body)) + "\n")
    return blocks


class ActionTextTests(unittest.TestCase):
    def test_run_blocks_have_no_expressions(self) -> None:
        text = ACTION.read_text(encoding="utf-8")
        blocks = run_blocks(text)
        self.assertEqual(len(blocks), 2)
        for block in blocks:
            self.assertNotIn("${{", block)
        self.assertIsNone(re.search(r"^\s*run:\s+(?!\|$)\S", text, re.MULTILINE))

    def test_every_input_reaches_both_scripts_or_the_cache_step(self) -> None:
        text = ACTION.read_text(encoding="utf-8")
        for name in ("version", "drop-in", "cache", "cache-key-suffix", "install-prefix"):
            variable = "INPUT_" + name.upper().replace("-", "_")
            self.assertEqual(text.count(f"{variable}: ${{{{ inputs.{name} }}}}"), 2, name)


@unittest.skipIf(os.name == "nt" or not shutil.which("bash"), "needs a POSIX bash")
class UnixScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        action_dir = self.root / "repo/actions/setup-wefti"
        action_dir.mkdir(parents=True)
        (self.root / "repo/scripts").mkdir()
        (self.root / "repo/scripts/install.sh").write_text(FAKE_INSTALLER)
        self.files = {name: self.root / name for name in ("path", "env", "output", "record")}
        for path in self.files.values():
            path.touch()
        self.env = {
            "PATH": os.environ["PATH"],
            "ACTION_DIR": str(action_dir),
            "DEFAULT_PREFIX": str(self.root / "temp/wefti"),
            "CACHE_DIR": str(self.root / "temp/wefti-cache"),
            "RUNNER_TEMP": str(self.root),
            "INSTALLER_REF": "v0.3.1",
            "GITHUB_PATH": str(self.files["path"]),
            "GITHUB_ENV": str(self.files["env"]),
            "GITHUB_OUTPUT": str(self.files["output"]),
            "RECORD": str(self.files["record"]),
            "INPUT_VERSION": "latest",
            "INPUT_DROP_IN": "true",
            "INPUT_CACHE": "true",
            "INPUT_CACHE_KEY_SUFFIX": "",
            "INPUT_INSTALL_PREFIX": "",
        }

    def run_script(self, **inputs: str) -> subprocess.CompletedProcess[str]:
        script = run_blocks(ACTION.read_text(encoding="utf-8"))[0]
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-c", script], cwd=self.root, env={**self.env, **inputs},
            capture_output=True, text=True, timeout=60, check=False,
        )

    def read(self, name: str) -> list[str]:
        return self.files[name].read_text().splitlines()

    def test_defaults(self) -> None:
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        prefix = self.root / "temp/wefti"
        self.assertEqual(self.read("record"), ["--prefix", str(prefix), "--alias-cmake"])
        self.assertEqual(self.read("path"), [str(prefix / "bin")])
        cache = self.root / "temp/wefti-cache"
        self.assertEqual(
            self.read("env"),
            [f"WEFTI_CACHE_DIR={cache}", "WEFTI_PROBE_CACHE=on"],
        )
        self.assertEqual(cache.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.read("output"),
                         ["version=0.3.1", f"prefix={prefix}", f"cache-dir={cache}"])

    def test_exact_version_without_aliases_or_cache(self) -> None:
        result = self.run_script(INPUT_VERSION="v0.3.1", INPUT_DROP_IN="false", INPUT_CACHE="false",
                                 INPUT_INSTALL_PREFIX="my prefix")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.read("record"),
                         ["--prefix", str(self.root / "my prefix"), "--version", "v0.3.1"])
        self.assertEqual(self.read("env"), [])

    def test_a_different_installed_version_fails(self) -> None:
        result = self.run_script(INPUT_VERSION="9.9.9")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.read("path"), [])

    def test_invalid_inputs_fail_before_the_installer(self) -> None:
        marker = self.root / "injected"
        cases = (
            {"INPUT_VERSION": f'0.3.1"; touch {marker}; "'},
            {"INPUT_VERSION": "0.3.1\nlatest"},
            {"INPUT_VERSION": f"$(touch {marker})"},
            {"INPUT_DROP_IN": "yes"},
            {"INPUT_CACHE": ""},
            {"INPUT_CACHE_KEY_SUFFIX": "a,b"},
            {"INPUT_CACHE_KEY_SUFFIX": "x" * 129},
            {"INPUT_INSTALL_PREFIX": "a\nWEFTI_X=1"},
        )
        for inputs in cases:
            with self.subTest(inputs=inputs):
                result = self.run_script(**inputs)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn("::error title=setup-wefti::", result.stdout)
                self.assertEqual(self.read("record"), [])
        self.assertFalse(marker.exists())


if __name__ == "__main__":
    unittest.main()

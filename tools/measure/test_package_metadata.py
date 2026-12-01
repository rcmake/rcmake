# SPDX-License-Identifier: MIT OR Apache-2.0
"""Check the discovery metadata of the OCI image, the VS Code extension, and the Zed extension."""

from __future__ import annotations

import json
from pathlib import Path
import re
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]

OCI_LABELS = (
    "title",
    "description",
    "url",
    "source",
    "documentation",
    "licenses",
    "vendor",
)

VSCODE_KEYWORDS = (
    "cmake",
    "wefti",
    "cmake-lsp",
    "cmakelists",
    "cmake-format",
    "cmake-lint",
    "cmake-presets",
    "cpp",
    "c",
    "ninja",
    "build-system",
    "neocmakelsp",
)


class PackageMetadataTests(unittest.TestCase):
    def test_dockerfile_carries_the_complete_oci_label_set(self) -> None:
        text = (ROOT / "packaging" / "Dockerfile").read_text(encoding="utf-8")
        labels = dict(re.findall(r'org\.opencontainers\.image\.(\w+)="([^"]*)"', text))
        for name in OCI_LABELS:
            self.assertTrue(labels.get(name), f"missing org.opencontainers.image.{name}")
        self.assertEqual(labels["url"], "https://wefti.github.io/wefti/")
        self.assertEqual(labels["source"], "https://github.com/wefti/wefti")
        self.assertTrue(labels["documentation"].startswith("https://github.com/wefti/wefti/"))
        self.assertEqual(labels["licenses"], "(MIT OR Apache-2.0) AND BSD-3-Clause")
        self.assertIn("CMake 4.5.1", labels["description"])
        self.assertEqual(text.count("LABEL "), 1, "keep every label in one LABEL instruction")

    def test_vscode_manifest_keywords_and_description(self) -> None:
        manifest = json.loads((ROOT / "editors/vscode/package.json").read_text(encoding="utf-8"))
        keywords = manifest["keywords"]
        self.assertLessEqual(len(keywords), 30, "the Marketplace accepts at most 30 keywords")
        self.assertEqual(len(keywords), len({k.lower() for k in keywords}))
        self.assertLessEqual(set(VSCODE_KEYWORDS), set(keywords))
        description = manifest["description"]
        self.assertLessEqual(len(description), 200)
        for word in ("CMake", "language server", "formatter", "linter", "debugger"):
            self.assertIn(word, description)
        self.assertNotRegex(description, r"[;–—]")

    def test_zed_extension_description(self) -> None:
        with (ROOT / "editors/zed/extension.toml").open("rb") as handle:
            description = tomllib.load(handle)["description"]
        for word in ("CMake", "wefti-lsp", "language server", "completion", "formatting"):
            self.assertIn(word, description)
        self.assertNotRegex(description, r"[;–—]")


if __name__ == "__main__":
    unittest.main()

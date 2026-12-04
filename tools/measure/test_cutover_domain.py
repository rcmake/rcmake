# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test the cutover command on a separate Git index and checkout."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
OLD = "wefti.github.io" + "/wefti"
PRIMARY = "wefti.dev"
BASE = f"https://{PRIMARY}/"
BING = "20CAAE3B75AD650E591BB49DD01B82DE"
GOOGLE = "tCgm-z8lAEk4_C09dMzJ45JzN6y4LK8O"
KEY = "e91bc5cce70c94f84a6ed84e58049e18"


def git(root: Path, *arguments: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["git", "-C", str(root), *arguments], capture_output=True, text=True,
        check=True, timeout=30,
    )


class CutoverTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory(prefix="wefti-cutover-")
        self.addCleanup(directory.cleanup)
        self.work = Path(directory.name)
        self.copy = self.work / "checkout"
        self.copy.mkdir()
        needed = git(
            ROOT, "ls-files", "-z", "--", "site", "assets/brand", "tools/measure",
            "scripts", "packaging", ".github/workflows/release.yml",
            "crates/wefti-cli/Cargo.toml", "editors/zed/extension.toml",
        ).stdout
        references = git(ROOT, "grep", "-zilF", OLD, "--").stdout
        self.copy_files = set(filter(None, (needed + references).split("\0")))
        self.copy_files.update({
            "Cargo.toml", "README.md", "flake.nix", "site/assets/social-preview.svg",
            "docs/DOMAIN_CUTOVER.md", "docs/launch/v0.4.0-launch-kit.md",
            "scripts/cutover-domain.py", "editors/vscode/package.json",
            "packaging/aur/PKGBUILD", "packaging/nixpkgs/package.nix",
        })
        self.already_cut_over = (ROOT / "site/CNAME").is_file()
        for name in self.copy_files:
            destination = self.copy / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / name, destination)
        git(self.copy, "init", "-q")
        fixture = self.copy / "test-links.txt"
        fixture.write_text(
            f"http://{OLD.upper()}/benchmarks.html?x=1#raw\n"
            f"https://{OLD}#faq\n"
            f"{OLD}\n"
            f"https://{OLD}-project/\n"
            f"https://{OLD}.example/\n"
            "https://github.com/wefti/wefti\n",
        )
        self.copy_files.add(fixture.name)
        git(self.copy, "add", "--all")

    def run_cutover(self, *args: str, domain: str = PRIMARY,
                    secondary: str = "wefti.org") -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(self.copy / "scripts/cutover-domain.py"),
             "--repo-root", str(self.copy), "--domain", domain, "--secondary", secondary, *args],
            capture_output=True, text=True, timeout=70,
        )

    def test_dry_run_apply_and_repeat_on_the_site(self) -> None:
        if not self.already_cut_over:
            self.assertFalse((self.copy / "site/CNAME").exists())
        original_status = git(self.copy, "status", "--short").stdout
        feed_ids = [node.text for node in ET.parse(self.copy / "site/feed.xml").iter("{http://www.w3.org/2005/Atom}id")]
        original_hashes = {name: hashlib.sha256((self.copy / name).read_bytes()).digest() for name in self.copy_files}
        options = ("--google-verify", GOOGLE, "--bing-verify", BING, "--indexnow-key", KEY)

        preview = self.run_cutover("--dry-run", *options)
        self.assertEqual(preview.returncode, 0, preview.stderr)
        self.assertRegex(preview.stdout, r"[1-9]\d* files would change\.")
        if not self.already_cut_over:
            self.assertIn(f"+  <link rel=\"canonical\" href=\"{BASE}\">", preview.stdout)
        self.assertEqual(git(self.copy, "status", "--short").stdout, original_status)
        for name, digest in original_hashes.items():
            self.assertEqual(hashlib.sha256((self.copy / name).read_bytes()).digest(), digest, name)

        applied = self.run_cutover("--apply", *options)
        self.assertEqual(applied.returncode, 0, applied.stderr)
        planned_count = re.search(r"(\d+) files would change", preview.stdout)[1]
        if not self.already_cut_over:
            self.assertGreaterEqual(int(planned_count), 56)
        self.assertIn(f"{planned_count} files changed.", applied.stdout)
        self.assertEqual((self.copy / "site/CNAME").read_text(), PRIMARY + "\n")
        self.assertEqual((self.copy / f"site/{KEY}.txt").read_bytes(), KEY.encode())
        home = (self.copy / "site/index.html").read_text()
        self.assertIn(f'<meta name="google-site-verification" content="{GOOGLE}">', home)
        self.assertIn(f'<meta name="msvalidate.01" content="{BING}">', home)
        self.assertIn('var base = "/";', (self.copy / "site/404.html").read_text())
        for name in ("Cargo.toml", "flake.nix", "packaging/nixpkgs/package.nix"):
            self.assertIn(f'homepage = "{BASE}"', (self.copy / name).read_text())

        for name in self.copy_files - {"test-links.txt"}:
            content = (self.copy / name).read_bytes()
            if b"\0" in content:
                continue
            if name == "site/feed.xml":
                feed = ET.fromstring(content)
                self.assertEqual([node.text for node in feed.iter("{http://www.w3.org/2005/Atom}id")], feed_ids)
                content = re.sub(rb"<id>[^<]+</id>", b"", content)
            self.assertNotIn(OLD.encode(), content.lower(), name)
        self.assertEqual((self.copy / "test-links.txt").read_text().splitlines(), [
            f"{BASE}benchmarks.html?x=1#raw", f"{BASE}#faq", PRIMARY,
            f"https://{OLD}-project/", f"https://{OLD}.example/", "https://github.com/wefti/wefti",
        ])
        facts = json.loads((self.copy / "site/data/facts.json").read_bytes())
        self.assertEqual(facts["project"]["website"], BASE)
        for name in ("og-card", "social-preview"):
            png = (self.copy / f"site/assets/{name}.png").read_bytes()
            self.assertEqual(png, (self.copy / f"assets/brand/{name}.png").read_bytes())
            if not self.already_cut_over:
                self.assertNotEqual(hashlib.sha256(png).digest(), original_hashes[f"site/assets/{name}.png"])

        again = self.run_cutover("--dry-run", *options)
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(again.stdout, "0 files would change.\n")

        for suite in ("test_site_seo.py", "test_generate_manifests.py", "test_package_metadata.py"):
            checked = subprocess.run(
                [sys.executable, "-m", "unittest", "discover", "-s", "tools/measure", "-p", suite],
                cwd=self.copy, capture_output=True, text=True, timeout=40,
            )
            self.assertEqual(checked.returncode, 0, checked.stdout + checked.stderr)

    def test_bad_inputs_leave_the_checkout_unchanged(self) -> None:
        for bad in ("https://wefti.dev", "wefti.dev:443", "wefti.dev/", ".wefti.dev", "a..dev",
                    "-wefti.dev", "wefti-.dev", "wef_ti.dev", "wefti.dev.", "127.0.0.1",
                    "wefti", "w" * 64 + ".dev", "Wefti.github.io"):
            with self.subTest(domain=bad):
                self.assertNotEqual(self.run_cutover("--apply", domain=bad).returncode, 0)
        self.assertNotEqual(self.run_cutover("--apply", secondary=PRIMARY.upper()).returncode, 0)
        for option, value in (("--bing-verify", ""), ("--google-verify", "your_token_placeholder"),
                              ("--indexnow-key", "invalid-key")):
            with self.subTest(option=option):
                self.assertNotEqual(self.run_cutover("--apply", option, value).returncode, 0)
        invalid = self.work / "google9876543210abcdef.html"
        invalid.write_text("google-site-verification: google0000000000000000.html")
        self.assertNotEqual(self.run_cutover("--apply", "--google-verify", str(invalid)).returncode, 0)
        if not self.already_cut_over:
            self.assertFalse((self.copy / "site/CNAME").exists())
        self.assertEqual(git(self.copy, "diff", "--name-only").stdout, "")

    def test_google_file_and_conflicting_edit(self) -> None:
        verification = self.work / "google9876543210abcdef.html"
        verification.write_text(f"google-site-verification: {verification.name}\n")
        target_name = "test-links.txt" if self.already_cut_over else "README.md"
        target = self.copy / target_name
        target.write_text(target.read_text() + "\nLocal change.\n")
        result = self.run_cutover("--apply", "--google-verify", str(verification))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"local changes to {target_name}", result.stderr)
        if not self.already_cut_over:
            self.assertFalse((self.copy / "site/CNAME").exists())
        self.assertFalse((self.copy / "site" / verification.name).exists())
        git(self.copy, "add", target_name)
        applied = self.run_cutover("--apply", "--google-verify", str(verification))
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertEqual((self.copy / "site" / verification.name).read_bytes(), verification.read_bytes())
        self.assertIn("Local change.", target.read_text())


if __name__ == "__main__":
    unittest.main()

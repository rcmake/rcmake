#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test Ninja canonicalization, alias normalization, and depfile hash verification."""

import hashlib
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ninja_canon


class NinjaCanonTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()

    def test_alias_replacements_do_not_dereference_symlinks(self):
        bin_dir = self.root / "stage" / "bin"
        bin_dir.mkdir(parents=True)
        rcmake = bin_dir / "rcmake"
        rcmake.write_text("#!/bin/sh\n")
        ccmake = bin_dir / "ccmake"
        ccmake.symlink_to("rcmake")
        build = self.root / "build"
        build.mkdir()
        normalizer = ninja_canon.Normalizer(
            build,
            replacements={rcmake: "<cmake>"},
            alias_replacements={ccmake: "<ccmake>"},
        )
        self.assertEqual(normalizer.text(f"{ccmake} -Ssrc -B{build}"), "<ccmake> -Ssrc -B<build>")
        self.assertEqual(normalizer.text(f"{rcmake} -E touch out"), "<cmake> -E touch out")

    def test_depfile_hash_verification_and_cross_lane_comparison(self):
        source = self.root / "source"
        source.mkdir()
        rows_by_lane = {}
        dry_by_lane = {}
        for lane in ("oracle", "rcmake"):
            build = self.root / lane / "build"
            build.mkdir(parents=True)
            original = f"{build.as_posix()}/src/sub/foo.d"
            digest = hashlib.sha256(original.encode("utf-8")).hexdigest()
            transformed = f"{build.as_posix()}/CMakeFiles/d/{digest}.d"
            cmd = (
                f"cd {build.as_posix()}/src/sub && /usr/bin/tool && "
                f"/opt/{lane}/bin/cmake -E cmake_transform_depfile Ninja gccdepfile "
                f"{source.as_posix()} {source.as_posix()}/src/sub "
                f"{build.as_posix()} {build.as_posix()}/src/sub "
                f"{original} {transformed}"
            )
            (build / "build.ninja").write_text(
                "rule CUSTOM_COMMAND\n"
                "  command = $COMMAND\n"
                "  depfile = $depfile\n"
                "build src/sub/out.cpp: CUSTOM_COMMAND\n"
                f"  COMMAND = {cmd}\n"
                f"  depfile = CMakeFiles/d/{digest}.d\n"
                "  deps = gcc\n",
                encoding="utf-8",
            )
            normalizer = ninja_canon.Normalizer(
                build, source, {Path(f"/opt/{lane}/bin/cmake"): "<cmake>"}
            )
            rows_by_lane[lane] = ninja_canon.canonicalize_strict(normalizer)
            dry_by_lane[lane] = ninja_canon.normalized_commands(f"[1/1] {cmd}\n", normalizer)
        self.assertEqual(rows_by_lane["oracle"], rows_by_lane["rcmake"])
        self.assertEqual(dry_by_lane["oracle"], dry_by_lane["rcmake"])
        expected_stable = hashlib.sha256(b"<build>/src/sub/foo.d").hexdigest()
        self.assertEqual(rows_by_lane["rcmake"][0]["depfile"], f"<build>/CMakeFiles/d/{expected_stable}.d")

    def test_wrong_depfile_hash_is_not_masked(self):
        source = self.root / "source"
        source.mkdir()
        build = self.root / "build"
        build.mkdir()
        original = f"{build.as_posix()}/src/foo.d"
        wrong_digest = "0" * 64
        transformed = f"{build.as_posix()}/CMakeFiles/d/{wrong_digest}.d"
        cmd = (
            f"/opt/bin/cmake -E cmake_transform_depfile Ninja gccdepfile "
            f"{source.as_posix()} {source.as_posix()} {build.as_posix()} {build.as_posix()} "
            f"{original} {transformed}"
        )
        (build / "build.ninja").write_text(
            "rule CUSTOM_COMMAND\n"
            "  command = $COMMAND\n"
            "build out.cpp: CUSTOM_COMMAND\n"
            f"  COMMAND = {cmd}\n"
            f"  depfile = CMakeFiles/d/{wrong_digest}.d\n",
            encoding="utf-8",
        )
        normalizer = ninja_canon.Normalizer(build, source, {Path("/opt/bin/cmake"): "<cmake>"})
        rows = ninja_canon.canonicalize_strict(normalizer)
        self.assertIn(wrong_digest, rows[0]["command"])
        self.assertEqual(rows[0]["depfile"], f"<build>/CMakeFiles/d/{wrong_digest}.d")

    def test_verified_depfile_hash_is_scoped_per_edge_and_handles_quoted_semicolons(self):
        source = self.root / "source"
        source.mkdir()
        build = self.root / "build"
        build.mkdir()
        # Edge 1: valid hash for a quoted path containing a semicolon.
        original1 = f"{build.as_posix()}/src/a;b.d"
        valid_digest = hashlib.sha256(original1.encode("utf-8")).hexdigest()
        transformed1 = f"{build.as_posix()}/CMakeFiles/d/{valid_digest}.d"
        cmd1 = (
            f'/opt/bin/cmake -E cmake_transform_depfile Ninja gccdepfile '
            f'{source.as_posix()} {source.as_posix()} {build.as_posix()} {build.as_posix()} '
            f'"{original1}" {transformed1}'
        )
        # Edge 2: wrongly reuses Edge 1's valid_digest for a different original depfile.
        original2 = f"{build.as_posix()}/src/other.d"
        cmd2 = (
            f"/opt/bin/cmake -E cmake_transform_depfile Ninja gccdepfile "
            f"{source.as_posix()} {source.as_posix()} {build.as_posix()} {build.as_posix()} "
            f"{original2} {transformed1}"
        )
        (build / "build.ninja").write_text(
            "rule CUSTOM_COMMAND\n"
            "  command = $COMMAND\n"
            "  depfile = $depfile\n"
            "build out1.cpp: CUSTOM_COMMAND\n"
            f"  COMMAND = {cmd1}\n"
            f"  depfile = CMakeFiles/d/{valid_digest}.d\n"
            "build out2.cpp: CUSTOM_COMMAND\n"
            f"  COMMAND = {cmd2}\n"
            f"  depfile = CMakeFiles/d/{valid_digest}.d\n",
            encoding="utf-8",
        )
        normalizer = ninja_canon.Normalizer(build, source, {Path("/opt/bin/cmake"): "<cmake>"})
        rows = {row["outputs"][0]: row for row in ninja_canon.canonicalize_strict(normalizer)}
        expected_stable = hashlib.sha256(b"<build>/src/a;b.d").hexdigest()
        self.assertEqual(rows["<build>/out1.cpp"]["depfile"], f"<build>/CMakeFiles/d/{expected_stable}.d")
        self.assertIn(expected_stable, rows["<build>/out1.cpp"]["command"])
        # Edge 2 must NOT be masked by Edge 1's verified digest!
        self.assertEqual(rows["<build>/out2.cpp"]["depfile"], f"<build>/CMakeFiles/d/{valid_digest}.d")
        self.assertIn(valid_digest, rows["<build>/out2.cpp"]["command"])

    def test_windows_drive_letter_case_variants_normalize_equally(self):
        normalizer = ninja_canon.Normalizer(
            self.root / "build",
            replacements={Path("D:/x/build"): "<build>"},
        )
        self.assertEqual(normalizer.text("d:/x/build/y"), "<build>/y")
        self.assertEqual(normalizer.text("D:/x/build/y"), "<build>/y")


if __name__ == "__main__":
    unittest.main()

# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests for the case manifest, reports, and portable driver."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import cross_toolchain_eval as cross


class ManifestTest(unittest.TestCase):
    def test_manifest_covers_required_families_and_variants(self):
        cases = cross.manifest()
        self.assertEqual(len(cases), len({case.id for case in cases}))
        self.assertEqual(set(cross.FAMILIES), {case.family for case in cases})
        self.assertEqual({"fixture", "real"}, {case.provider for case in cases})
        android = [case for case in cases if case.family == "android" and case.provider == "real"]
        self.assertEqual(len(android), 8)
        self.assertEqual({"vendor", "builtin"}, {case.details[0] for case in android})
        self.assertEqual({"arm64-v8a", "armeabi-v7a"}, {case.details[1] for case in android})
        self.assertEqual({"static", "shared"}, {case.details[2] for case in android})
        apple = [case for case in cases if case.family == "apple" and case.provider == "real"]
        for sdk in cross.APPLE:
            self.assertEqual({"Ninja", "Xcode"}, {case.generator for case in apple if sdk in case.details})

    def test_list_needs_no_engine_and_filters_exactly(self):
        output = StringIO()
        with redirect_stdout(output):
            result = cross.main(["--list", "--family", "swift", "--case", "swift/native-ninja"])
        self.assertEqual(result, 0)
        self.assertEqual(output.getvalue().splitlines(), ["swift/native-ninja\treal\tNinja"])

    def test_rejects_unknown_and_conflicting_filters(self):
        cases = cross.manifest()
        with self.assertRaisesRegex(ValueError, "Unknown case"):
            cross.select_cases(cases, [], ["swift/native"])
        with self.assertRaisesRegex(ValueError, "different cases"):
            cross.select_cases(cases, ["apple"], ["swift/native-ninja"])

    def test_rejects_exact_version_mismatch_before_any_case(self):
        with tempfile.TemporaryDirectory() as temp:
            report = Path(temp) / "report.json"
            with redirect_stderr(StringIO()), patch.object(cross.tempfile, "mkdtemp", return_value=temp):
                result = cross.main([
                    "--oracle", sys.executable, "--wefti", sys.executable, "--out-json", str(report),
                    "--case", "swift/native-ninja",
                ])
            self.assertEqual(result, 2)
            data = json.loads(report.read_text())
            self.assertIn(cross.ORACLE_VERSION, data["error"])
            self.assertEqual(data["cases"], [])
            self.assertEqual(data["preflight"][0]["phase"], "oracle-version")

    def test_unavailable_provider_remains_visible(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            case = cross.Case("apple/iphoneos-ninja", "real", ("iphoneos",))
            with patch.dict(cross.HANDLERS, {"apple": self.unavailable}):
                result = cross.run_case(case, root, 1, [])
            self.assertEqual(result["status"], "unavailable")
            self.assertEqual(result["provider"], "real")
            self.assertEqual(result["message"], "SDK missing")

    @staticmethod
    def unavailable(*args):
        raise cross.Unavailable("SDK missing")

    def test_comparison_keeps_evidence_for_a_difference(self):
        with tempfile.TemporaryDirectory() as temp:
            run = cross.Run(Path(temp), 1)
            with self.assertRaises(cross.CaseError) as error:
                cross.compare(run, {"dependencies": ["one", "two"]}, {"dependencies": ["two", "one"]})
            self.assertEqual(error.exception.status, "difference")
            self.assertTrue((run.root / "oracle.json").is_file())
            self.assertIn("--- oracle", (run.root / "comparison.diff").read_text())


class PortableDriverTest(unittest.TestCase):
    def test_driver_requires_target_and_emulator_requires_side_output(self):
        with tempfile.TemporaryDirectory(prefix="wefti Wasm ") as temp:
            root = Path(temp)
            cross.write_files(root, {"driver.py": cross.WASM_DRIVER, "main.c": "int main(void) {}\n"})
            command = [sys.executable, str(root / "driver.py")]

            def invoke(*args):
                return subprocess.run([*command, *args], cwd=root, capture_output=True,
                                      text=True, check=False, timeout=15)

            args = ("-c", "main.c", "-o", "main.o")
            missing_target = invoke("compile", *args)
            self.assertNotEqual(missing_target.returncode, 0)
            self.assertIn("Missing Wasm target", missing_target.stderr)
            self.assertFalse((root / "main.o").exists())

            target = "--target=wasm32-unknown-emscripten"
            self.assertEqual(invoke("compile", target, *args).returncode, 0)
            self.assertEqual(invoke("link", target, "-o", "probe.js", "main.o").returncode, 0)
            self.assertEqual(invoke("emulate", "probe.js").stdout.strip(), cross.MARKER)
            (root / "probe.wasm").unlink()
            self.assertNotEqual(invoke("emulate", "probe.js").returncode, 0)


if __name__ == "__main__":
    unittest.main()

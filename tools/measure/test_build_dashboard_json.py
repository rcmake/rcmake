# SPDX-License-Identifier: MIT OR Apache-2.0
"""Test dashboard generation with reports that contain synthetic results."""

from contextlib import redirect_stderr
from datetime import datetime, timezone
import io
import json
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import unittest

from tools.measure import build_dashboard_json as builder
from tools.measure.test_runcmake_eval import debugger_receipt

CHARTS_JS = Path(__file__).resolve().parents[2] / "site" / "charts.js"
PEER_DIGEST = "a" * 64


def peer_timing(median):
    return {"median_ms": median, "p95_ms": median * 1.2, "samples_ms": [median]}


def peer_result(tool_id, label, cold, warm, incremental, rss, status="ok", **extra):
    return {
        "tool": tool_id, "label": label, "available": True, "cmake_compatible": tool_id in ("wefti", "cmake"),
        "status": status, "cold_configure": peer_timing(cold), "warm_configure": peer_timing(warm),
        "incremental_reconfigure": peer_timing(incremental), "peak_rss_mib": rss, **extra,
    }


def peer_report(commit="0123456789abcdef0123456789abcdef01234567", digest=PEER_DIGEST):
    """Return a bench_alternatives.py report with Wefti, two peers, and one missing tool."""
    footprint = lambda binary, install: {"binary_mib": binary, "total_install_mib": install}
    tools = [
        {"tool": "wefti", "label": "Wefti", "available": True, "version": "0.3.1", "cmake_compatible": True,
         "warm_label": "shared probe cache (warm)", "footprint": footprint(9.5, 12.25)},
        {"tool": "cmake", "label": "CMake", "available": True, "version": "4.5.1", "cmake_compatible": True,
         "warm_label": "fresh build tree, no shared cache", "footprint": footprint(28.5, 120.0)},
        {"tool": "meson", "label": "Meson", "available": True, "version": "1.9.0", "cmake_compatible": False,
         "warm_label": "fresh build tree, no shared cache", "footprint": footprint(0.5, 30.5)},
        {"tool": "gn", "label": "GN", "available": False, "version": None, "cmake_compatible": False},
    ]
    sizes = []
    for targets, scale in ((100, 1.0), (500, 5.0)):
        sizes.append({"targets": targets, "libraries": targets - 1, "chain_length": 10, "results": [
            peer_result("wefti", "Wefti", 100 * scale, 50 * scale, 10 * scale, 40.0),
            peer_result("cmake", "CMake", 400 * scale, 400 * scale, 80 * scale, 90.0),
            peer_result("meson", "Meson", 200 * scale, 200 * scale, 40 * scale, 70.0),
            {"tool": "gn", "label": "GN", "available": False, "status": "unavailable", "error": "not installed"},
        ]})
    return {
        "schema": "wefti.bench-alternatives.v1", "generated_at": "2026-12-01T10:00:00+00:00",
        "commit": commit, "binary_sha256": digest,
        "host": {"system": "Darwin", "release": "27.0.0", "machine": "arm64", "cpu_count": 10},
        "runs": 5, "leaf_edit": "define", "tools": tools, "sizes": sizes,
    }


class DashboardTests(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.output = self.root / "latest.json"
        self.live_base = builder.clean_draft_text(builder.read_json(builder.DATA / "latest.json"))
        self.base = builder.clean_draft_text(builder.read_json(builder.DATA / "latest.json"))
        builder.reset_tracks_to_pending(self.base)
        self.base["commit"] = None
        for key in ("releaseSha", "binarySha256"):
            self.base.pop(key, None)
        self.pending_base = self.report("pending-base.json", self.base)
        self.schema = builder.read_json(builder.DATA / "dashboard.schema.json")

    def report(self, name, payload):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(payload), encoding="utf-8")
        return str(path)

    def build(self, *args):
        base_args = () if "--base" in args else ("--base", self.pending_base)
        self.assertEqual(builder.main(["--out", str(self.output), *base_args, *args]), 0)
        result = builder.read_json(self.output)
        builder.validate(result, self.schema, self.schema)
        return result

    def gate(self, snapshot, identifier):
        gates = snapshot["tracks"]["benchmarksAndGates"]["gates"]
        return next(row for row in gates if row["id"] == identifier)

    def test_reset_removes_reported_suite_count(self):
        platforms = self.live_base["tracks"]["runCmakeOs"]["platforms"]
        for platform in platforms:
            platform["reportedSuites"] = 1

        builder.reset_tracks_to_pending(self.live_base)

        for platform in platforms:
            self.assertNotIn("reportedSuites", platform)
            self.assertEqual(platform["status"], "pending")

    def test_defaults_refresh_timestamp_without_replacing_results(self):
        self.assertEqual(builder.main(["--out", str(self.output)]), 0)
        result = builder.read_json(self.output)
        builder.validate(result, self.schema, self.schema)
        generated = datetime.fromisoformat(result.pop("generatedAt").replace("Z", "+00:00"))
        self.assertLess(abs((datetime.now(timezone.utc) - generated).total_seconds()), 5)
        expected = dict(self.live_base)
        expected.pop("generatedAt")
        self.assertEqual(result, expected)

    def test_output_has_no_draft_labels(self):
        self.base["tracks"]["bossFight"]["label"] = "10 Boss-Fight Giants"
        self.base["statusNote"] = "[FINAL_METRIC] Gates are recorded."
        self.base["tracks"]["benchmarksAndGates"]["benchmarks"]["warmProbeSpeedup"]["note"] = (
            "[FINAL_METRIC] Measured across real-world corpus on idle hardware.")
        result = self.build("--base", self.report("draft.json", self.base))
        text = json.dumps(result)
        self.assertNotIn("[FINAL_METRIC]", text)
        self.assertNotIn("Boss-Fight", text)
        self.assertNotIn("real-world corpus", text)
        self.assertEqual(result["tracks"]["bossFight"]["label"], "Large projects")
        self.assertEqual(result["statusNote"], "Gates are recorded.")
        self.assertNotIn("note", result["tracks"]["benchmarksAndGates"]["benchmarks"]["warmProbeSpeedup"])

    def test_metadata_and_explicit_base_can_write_in_place(self):
        self.base["commit"] = "0000000"
        path = self.report("base.json", self.base)
        result = self.build("--base", path, "--commit", "cafe123", "--version", "1.2.3")
        self.assertEqual(result["commit"], "cafe123")
        self.assertEqual(result["weftiVersion"], "1.2.3")
        self.assertEqual(result["targetCmakeVersion"], self.base["targetCmakeVersion"])
        self.assertEqual(builder.main(["--base", path, "--out", path, "--version", "2.0.0"]), 0)
        self.assertEqual(builder.read_json(Path(path))["weftiVersion"], "2.0.0")
        self.assertEqual(builder.read_json(Path(path))["commit"], "0000000")

    def test_runcmake_os_and_cross_platform_rollups(self):
        def suite(passed, total, **extra):
            return {"passed": passed, "total": total, **extra}

        macos = self.report("macos.json", {"suites": {
            "CommandLine": suite(3, 3), "CMP0066": suite(2, 2), "CMP0001": suite(0, 1),
        }})
        linux = self.report("linux.json", {"suites": {
            "CommandLine": suite(1, 2), "CMP0066": suite(1, 1, reference_failed=1),
        }})
        win = self.report("windows.json", {"suites": {
            "CommandLine": suite(1, 1), "CMP0070": suite(
                1, 1, wefti_driver={"complete": False, "driver_errors": ["Timed out"]}
            ),
        }})
        tracks = self.build("--runcmake-macos", macos, "--runcmake-linux", linux,
                            "--runcmake-windows", win)["tracks"]
        platforms = tracks["runCmakeOs"]["platforms"]
        self.assertEqual([(row["suitesPassed"], row["passRate"], row["status"]) for row in platforms],
                         [(2, 83.33, "fail"), (0, 66.67, "fail"), (1, 100, "fail")])
        self.assertEqual(tracks["runCmakeOs"]["status"], "fail")
        core = tracks["coreConformance"]
        self.assertEqual((core["suitesAt100"], core["casesPassed"], core["casesTotal"]),
                         (0, 5, 6))
        self.assertEqual(core["highlights"][0]["status"], "fail")
        self.assertEqual(core["highlights"][1]["status"], "pending")
        policies = tracks["policies"]
        self.assertEqual((policies["suitesPassed"], policies["passRate"], policies["status"]),
                         (0, 100, "fail"))

    def test_runcmake_with_missing_platforms_and_suites(self):
        macos = self.report("macos.json", {"suites": {"CommandLine": {"passed": 2, "total": 2}}})
        tracks = self.build("--runcmake-macos", macos)["tracks"]
        platform = tracks["runCmakeOs"]
        self.assertEqual(platform["status"], "partial")
        self.assertEqual([row["status"] for row in platform["platforms"]],
                         ["partial", "pending", "pending"])
        mac = platform["platforms"][0]
        self.assertTrue(mac["partial"])
        self.assertEqual((mac["completedSuites"], mac["expectedSuites"], mac["suitesTotal"]),
                         (1, 371, 371))
        self.assertEqual(tracks["coreConformance"]["status"], "partial")
        self.assertEqual(tracks["policies"], self.base["tracks"]["policies"])

    def test_runcmake_rollup_scores_only_the_selected_debugger_branch(self):
        linux = self.report("linux.json", {"suites": {"CommandLine": debugger_receipt()}})
        tracks = self.build("--runcmake-linux", linux)["tracks"]
        row = tracks["runCmakeOs"]["platforms"][1]
        self.assertEqual((row["casesPassed"], row["casesTotal"], row["suitesPassed"]), (104, 104, 1))
        self.assertEqual(tracks["coreConformance"]["highlights"][0]["status"], "pass")

    def test_runcmake_full_rollup_rejects_strict_issues_above_pass_rate_gate(self):
        for issue in ("debugger failure", "wrong suite", "missing", "reference_failed", "no_reference"):
            with self.subTest(issue=issue):
                command_line = debugger_receipt("DebuggerNotSupportedPipe" if issue == "debugger failure" else None)
                suites = {f"Suite{i:03d}": {"passed": 10, "total": 10} for i in range(361)}
                if issue == "wrong suite":
                    suites["Suite000"] = command_line
                    command_line = {"passed": 10, "total": 10}
                elif issue != "debugger failure":
                    suites["Suite000"][issue] = 1
                suites["CommandLine"] = command_line
                linux = self.report("linux.json", {"suites": suites})
                row = self.build("--runcmake-linux", linux)["tracks"]["runCmakeOs"]["platforms"][1]
                self.assertGreater(row["passRate"], 99)
                self.assertEqual(row["status"], "fail")

    def test_policy_rollup_uses_the_active_suite_count(self):
        self.base["tracks"]["policies"]["suitesTotal"] = 56
        base = self.report("old-base.json", self.base)
        passing = {"passed": 1, "total": 1}
        policy_suites = {f"CMP{i:04d}": passing for i in range(66, 101)}
        suites = {"CMP0065": {"passed": 0, "total": 1}, **policy_suites}
        macos = self.report("macos.json", {"suites": suites})
        linux = self.report("linux.json", {"suites": {"CMP0066": passing}})
        for removed, status, passed_count in ((None, "pass", 35), ("CMP0100", "partial", 34)):
            with self.subTest(status=status):
                if removed:
                    del suites[removed]
                    self.report("macos.json", {"suites": suites})
                policies = self.build("--base", base, "--runcmake-macos", macos,
                                      "--runcmake-linux", linux)["tracks"]["policies"]
                self.assertEqual((policies["suitesPassed"], policies["suitesTotal"], policies["status"]),
                                 (passed_count, 35, status))
                self.assertEqual(policies["passRate"], 100.0)

    def test_runcmake_os_coverage_minimums_and_pass_rate_gate(self):
        def make_suites(total_suites, fail_count=0, case_total=10, driver_error=False):
            suites = {}
            for i in range(total_suites):
                name = "CommandLine" if i == 0 else f"Suite{i:03d}"
                if i < fail_count:
                    row = {"passed": 0, "total": case_total}
                else:
                    row = {"passed": case_total, "total": case_total}
                if driver_error and i == 0:
                    row["wefti_driver"] = {"complete": False, "driver_errors": ["Timed out"]}
                suites[name] = row
            return {"suites": suites}

        # Seven-suite smoke report must never pass or shrink the expected OS denominator.
        smoke_mac = self.report("smoke-mac.json", make_suites(7))
        smoke_lin = self.report("smoke-lin.json", make_suites(7))
        smoke_win = self.report("smoke-win.json", make_suites(7))
        smoke_tracks = self.build(
            "--runcmake-macos", smoke_mac,
            "--runcmake-linux", smoke_lin,
            "--runcmake-windows", smoke_win,
        )["tracks"]["runCmakeOs"]
        self.assertEqual(smoke_tracks["status"], "partial")
        for row, expected in zip(smoke_tracks["platforms"], (371, 362, 366)):
            self.assertTrue(row["partial"])
            self.assertEqual((row["completedSuites"], row["expectedSuites"], row["suitesTotal"]),
                             (7, expected, expected))
            self.assertEqual(row["suitesPassed"], 7)
            self.assertEqual(row["passRate"], 100.0)
            self.assertEqual(row["status"], "partial")

        # Full OS coverage with >= 99.0% case pass rate passes; < 99.0% or driver errors fail.
        full_mac = self.report("full-mac.json", make_suites(371, fail_count=2, case_total=10))
        full_lin = self.report("full-lin.json", make_suites(362, fail_count=0, case_total=10))
        full_win = self.report("full-win.json", make_suites(366, fail_count=4, case_total=10))
        full_tracks = self.build(
            "--runcmake-macos", full_mac,
            "--runcmake-linux", full_lin,
            "--runcmake-windows", full_win,
        )["tracks"]["runCmakeOs"]
        mac_row, lin_row, win_row = full_tracks["platforms"]
        self.assertFalse(mac_row["partial"])
        self.assertGreaterEqual(mac_row["passRate"], 99.0)
        self.assertEqual(mac_row["status"], "pass")
        self.assertEqual(lin_row["status"], "pass")
        self.assertFalse(win_row["partial"])
        self.assertLess(win_row["passRate"], 99.0)
        self.assertEqual(win_row["status"], "fail")
        self.assertEqual(full_tracks["status"], "fail")

        # Full suite count with an incomplete driver still fails even above 99.0%.
        bad_driver = self.report("bad-driver-lin.json", make_suites(362, fail_count=0, driver_error=True))
        bad_lin = self.build("--runcmake-linux", bad_driver)["tracks"]["runCmakeOs"]["platforms"][1]
        self.assertFalse(bad_lin["partial"])
        self.assertEqual(bad_lin["status"], "fail")

        # All three OSes meeting coverage and >= 99.0% pass rate mark the track pass.
        full_win_ok = self.report("full-win-ok.json", make_suites(366, fail_count=1, case_total=10))
        all_ok = self.build(
            "--runcmake-macos", full_mac,
            "--runcmake-linux", full_lin,
            "--runcmake-windows", full_win_ok,
        )["tracks"]["runCmakeOs"]
        self.assertEqual(all_ok["status"], "pass")
        self.assertEqual([row["status"] for row in all_ok["platforms"]], ["pass", "pass", "pass"])

    def test_independent_checks_and_differential_status(self):
        path = self.report("independent.json", {
            "mode": "differential", "summary": {"pass": 1, "fail": 1, "skip": 1}, "scenarios": [
                {"status": status, "runs": {"wefti": {"checks": [{"ok": True}]}}}
                for status in ("pass", "fail", "skip")
            ],
        })
        row = self.gate(self.build("--independent", path), "blackbox")
        self.assertEqual((row["passed"], row["total"], row["failures"]), (2, 2, 0))
        self.assertEqual((row["status"], row["scenariosPassed"], row["scenariosTotal"]), ("fail", 1, 3))

    def test_soundness_report_flags(self):
        probe = self.report("probe.json", {
            "mode": "gate", "passed": True, "cases": [{"status": "passed", "passed": True}],
        })
        mutation = self.report("mutation.json", {
            "passed": False, "replay_verified": False,
            "steps": [{"step": 0, "passed": True}, {"step": 1, "passed": True}, {"step": 2}],
        })
        determinism = self.report("path-swap.json", {"status": "oracle_error", "differences": []})
        wasm = self.report("wasm.json", {
            "status": "incomplete", "checks": [{"status": "pass"}, {"status": "skipped"}],
        })
        result = self.build("--probe-cache", probe, "--mutation", mutation, "--determinism",
                            determinism, "--wasm", wasm)
        for identifier, expected in {
            "probe-cache": ("pass", 1, 1), "mutation-replay": ("fail", 1, 2),
            "determinism": ("fail", 0, 1), "wasi": ("partial", 1, 2),
        }.items():
            with self.subTest(identifier=identifier):
                row = self.gate(result, identifier)
                self.assertEqual((row["status"], row["passed"], row["total"]), expected)
                self.assertEqual(row["failures"], row["total"] - row["passed"])

    def test_repeat_bench_for_both_report_formats(self):
        configure = self.report("bench-configure.json", {"results": [
            {"case": "warm probe-cache configure", "project": "a", "speedup": 4,
             "gate": {"status": "fail"}},
            {"case": "warm probe-cache configure", "project": "b", "speedup": 9,
             "gate": {"status": "pass"}},
            {"case": "warm probe-cache configure", "project": "synthetic", "speedup": 20},
            {"case": "incremental-leaf", "project": "a", "wefti": {"p95_ms": 45}},
            {"case": "incremental-leaf", "project": "b", "wefti": {"p95_ms": 63}},
        ]})
        legacy = self.report("bench.json", {"results": [
            {"name": "configure 100 targets (cold)", "speedup": 7},
            {"name": "configure 500 targets (cold)", "speedup": 1.5,
             "notes": "new build tree, empty probe cache, includes compiler checks",
             "wefti": {"ok": True, "peak_rss_mib": 88.2}},
        ]})
        section = self.build("--bench", configure, "--bench", legacy)["tracks"]["benchmarksAndGates"]
        self.assertEqual({key: (row["value"], row["status"]) for key, row in section["benchmarks"].items()},
                         {"warmProbeSpeedup": (6, "fail"), "incrementalLeafP95Ms": (63, "pass"),
                          "coldConfigureSpeedup": (1.5, "pass"), "peakRssMiB": (88.2, "pass")})
        self.assertTrue(section["benchmarks"]["warmProbeSpeedup"]["note"].startswith(
            "Geometric mean across a, b."))
        partial = self.build("--bench", configure)["tracks"]["benchmarksAndGates"]["benchmarks"]
        self.assertEqual(partial["peakRssMiB"]["status"], "pending")
        stale = self.report("stale.json", {"results": [
            {"name": "configure 500 targets (cold)", "speedup": 9.0,
             "notes": "new build tree, includes compiler checks",
             "wefti": {"ok": True, "peak_rss_mib": 88.2}},
        ]})
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            builder.main(["--out", str(self.output), "--bench", stale])

    def test_large_projects_reads_summary_and_project_reports_without_double_counting(self):
        self.report("large-projects/reports/result.json", {"projects": [
            {"project": "duckdb", "l1": {"cache.json": "equal"}, "l2": "equal"},
        ]})
        self.report("large-projects/reports/duckdb/result.json", {
            "project": "duckdb", "l1": {"cache.json": "equal"}, "l2": "equal",
        })
        self.report("large-projects/reports/opencv/result.json", {
            "project": "opencv", "l1": {"cache.json": "different"}, "l2": "equal",
        })
        snapshot = self.build("--large-projects-dir", str(self.root / "large-projects"))
        track = snapshot["tracks"]["bossFight"]
        self.assertEqual((track["status"], track["projectsTotal"], track["l1Passed"], track["l2Passed"]),
                         ("fail", 10, 1, 2))
        self.assertEqual([(row["l1"], row["l2"]) for row in track["projects"][:3]],
                         [("pass", "pass"), ("fail", "pass"), ("pending", "pending")])

    def test_holdout_uses_public_categories_and_drops_private_content(self):
        name = "private-example-repo"
        url = f"https://example.invalid/{name}"
        label = self.base["tracks"]["unseenHoldout"]["categories"][0]["category"]
        path = self.report("sealed-report.json", {
            "aggregate": {"reposTotal": 4, "reposPassed": 3, "note": url},
            "categories": [
                {"category": label, "reposTotal": 3, "reposPassed": 2, "repositories": [name, url]},
                {"category": url, "reposTotal": 1, "reposPassed": 1},
            ],
            "repos": {"repo": name, "url": url},
        })
        track = self.build("--unseen-holdout", path)["tracks"]["unseenHoldout"]
        self.assertEqual((track["sealed"], track["passRate"], track["status"]), (True, 75, "fail"))
        self.assertEqual(track["categories"][0], {"category": label, "reposTotal": 3,
                                                  "reposPassed": 2, "passRate": 66.67, "status": "fail"})
        self.assertEqual(track["categories"][1]["status"], "pending")
        serialized = self.output.read_text(encoding="utf-8")
        self.assertNotIn(name, serialized)
        self.assertNotIn(url, serialized)

    def test_fuzz_counts_inputs_and_failures(self):
        self.report("fuzz/a.json", {"iterations": 200, "failures": []})
        self.report("fuzz/shard/b.json", {"iterations": 100, "failures": 2})
        self.report("fuzz/._a.json", {})
        gate = self.gate(self.build("--fuzz-dir", str(self.root / "fuzz")), "fuzz")
        self.assertEqual((gate["status"], gate["passed"], gate["total"], gate["failures"]),
                         ("fail", 298, 300, 2))
        self.assertTrue(gate["label"].startswith("Seeded generative fuzzing"), gate["label"])
        self.assertEqual(gate["summary"], "300 inputs, 2 failures")
        self.assertIn("not coverage-guided", gate["detail"])

    def test_vcpkg_aggregates_workflow_artifacts(self):
        def shard(index, ports, outcomes):
            path = self.report(f"vcpkg/artifact-{index}/shard.json", {
                "shard_index": index, "shard_count": 64, "expected_ports": ports,
            })
            rows = [json.dumps({"status": status, "port": f"port-{i}"})
                    for i, status in enumerate(outcomes)]
            Path(path).with_name("results.jsonl").write_text("\n".join(rows), encoding="utf-8")

        shard(2, 2, ["pass", "configure-mismatch"])
        shard(3, 3, ["pass", "oracle-blocked-before-configure", "no-observed-cmake-configure"])
        shard(4, 2, ["cmake-identity-mismatch"])
        shard(5, 1, ["oracle-blocked-before-configure"])
        shard(6, 1, ["unexpected"])
        shard(7, 1, [{"invalid": "status"}])
        shard(8, 1, ["pass", "pass"])
        shard(9, 0, [])
        track = self.build("--vcpkg-dir", str(self.root / "vcpkg"))["tracks"]["vcpkgMatrix"]
        self.assertEqual((track["shardsCompleted"], track["shardsPassed"], track["passRate"]),
                         (5, 1, 50.0))
        self.assertEqual((track["portsTotal"], track["portsInspected"], track["portsExpected"]),
                         (8, 11, 11))
        shards = track["shards"]
        self.assertEqual([row["status"] for row in shards[2:10]],
                         ["fail", "pass", "partial", "fail", "fail", "fail", "partial", "partial"])
        self.assertEqual([shards[i]["portsFailed"] for i in (2, 4, 6, 7)], [1, 1, 1, 1])
        self.assertEqual((shards[3]["portsPassed"], shards[3]["portsTotal"], shards[3]["portsInspected"]),
                         (1, 1, 3))

    def test_ci_status_reports_update_the_snapshot_note(self):
        runs = [
            {"status": "completed", "conclusion": "success"},
            {"status": "completed", "conclusion": "failure"},
            {"status": "in_progress", "conclusion": ""},
        ]
        for payload in (runs, {"workflow_runs": runs}):
            with self.subTest(payload=type(payload)):
                path = self.report("ci.json", payload)
                result = self.build("--ci-status-json", path)
                self.assertEqual(result["statusNote"], "CI reports 1 of 2 completed runs as successful. "
                                 "Open runs total 1.")
                self.assertEqual(result["tracks"], self.base["tracks"])

    def test_schema_checks_constraints_and_does_not_write_invalid_result(self):
        self.output.write_text("keep this file", encoding="utf-8")
        path = self.report("bad-holdout.json", {"aggregate": {"reposTotal": 0, "reposPassed": 0}})
        with redirect_stderr(io.StringIO()) as error, self.assertRaises(SystemExit) as exit_code:
            builder.main(["--out", str(self.output), "--unseen-holdout", path])
        self.assertEqual(exit_code.exception.code, 2)
        self.assertIn("unseenHoldout.reposTotal", error.getvalue())
        self.assertEqual(self.output.read_text(encoding="utf-8"), "keep this file")

    def test_schema_rejects_wrong_types_and_category_extensions(self):
        for track, key, value in (
            ("coreConformance", "status", "unknown"), ("coreConformance", "suitesTotal", True),
            ("coreConformance", "passRate", 100.01), ("vcpkgMatrix", "shards", []),
            ("unseenHoldout", "sealed", False),
        ):
            with self.subTest(key=key):
                snapshot = json.loads(json.dumps(self.base))
                snapshot["tracks"][track][key] = value
                with self.assertRaises(ValueError):
                    builder.validate(snapshot, self.schema, self.schema)
        self.base["tracks"]["unseenHoldout"]["categories"][0]["repo"] = "private"
        with self.assertRaises(ValueError):
            builder.validate(self.base, self.schema, self.schema)
        self.base["tracks"]["unseenHoldout"]["categories"][0].pop("repo")
        self.base["tracks"]["unseenHoldout"]["failureCategories"] = {"private-org/secret": 1}
        with self.assertRaises(ValueError):
            builder.validate(self.base, self.schema, self.schema)

    def test_giants_bench_ingests_per_giant_speedups_rss_and_build_verify(self):
        reproducer = (
            "python3 tools/measure/bench_giants.py "
            "--projects duckdb,opencv,protobuf,qtbase,llvm-project --runs 3"
        )
        path = self.report("giants-bench.json", {
            "schema_version": 1,
            "generated_at": "2026-11-25T20:00:00Z",
            "reproducer": reproducer,
            "meta": {"runs": 3},
            "projects": [
                {
                    "name": "duckdb",
                    "repository": "duckdb/duckdb",
                    "version": "v1.3.2",
                    "status": "pass",
                    "cold": {
                        "cmake": {"median_ms": 4000.0, "peak_rss_mib": 210.5},
                        "wefti": {"median_ms": 1000.0, "peak_rss_mib": 92.4},
                        "speedup": 4.0,
                    },
                    "warm_probe": {
                        "cmake": {"median_ms": 4000.0, "peak_rss_mib": 208.0},
                        "wefti": {"median_ms": 500.0, "peak_rss_mib": 84.1},
                        "speedup": 8.0,
                        "probe_cache": {"hits": 44, "misses": 0},
                    },
                    "incremental_leaf": {
                        "cmake": {"median_ms": 900.0, "peak_rss_mib": 195.0},
                        "wefti": {"median_ms": 45.0, "p95_ms": 52.0, "peak_rss_mib": 62.0},
                        "speedup": 20.0,
                        "leaf_file": "src/main/CMakeLists.txt",
                    },
                    "build_verify": {
                        "status": "pass",
                        "dry_run": {"step_count_match": True},
                        "compile": {
                            "target": "src/a.cpp.o",
                            "cmake": {"wall_ms": 150.0},
                            "wefti": {"wall_ms": 148.0},
                            "build_speedup": 1.01,
                        },
                    },
                },
                {
                    "name": "qtbase",
                    "repository": "qt/qtbase",
                    "version": "v6.8.3",
                    "status": "pass",
                    "cold": {
                        "cmake": {"median_ms": 9000.0, "peak_rss_mib": 320.0},
                        "wefti": {"median_ms": 2250.0, "peak_rss_mib": 140.0},
                        "speedup": 4.0,
                    },
                    "warm_probe": {
                        "cmake": {"median_ms": 9000.0, "peak_rss_mib": 318.0},
                        "wefti": {"median_ms": 1125.0, "peak_rss_mib": 135.0},
                        "speedup": 8.0,
                        "probe_cache": {"hits": 120, "misses": 0},
                    },
                    "incremental_leaf": {
                        "cmake": {"median_ms": 1500.0, "peak_rss_mib": 300.0},
                        "wefti": {"median_ms": 75.0, "p95_ms": 88.5, "peak_rss_mib": 90.0},
                        "speedup": 20.0,
                        "leaf_file": "src/corelib/CMakeLists.txt",
                    },
                },
                {
                    "name": "vcpkg",
                    "repository": "local/conformance/ecosystem/vcpkg-manifest",
                    "version": "manifest",
                    "status": "unavailable",
                    "unavailable_reason": "vcpkg executable not found",
                },
            ],
        })
        section = self.build("--giants-bench", path)["tracks"]["benchmarksAndGates"]
        giants = section["giantsBenchmark"]
        self.assertEqual(giants["status"], "partial")
        self.assertEqual(giants["runs"], 3)
        self.assertEqual(giants["reproducer"], reproducer)
        self.assertEqual(giants["summary"], {
            "projectsTotal": 3,
            "projectsPassed": 2,
            "coldSpeedupGeomean": 4.0,
            "warmProbeSpeedupGeomean": 8.0,
            "incrementalLeafSpeedupGeomean": 20.0,
            "incrementalLeafMaxP95Ms": 88.5,
            "weftiMaxPeakRssMiB": 140.0,
            "cmakeMaxPeakRssMiB": 320.0,
        })
        self.assertEqual(giants["projects"][0]["warmProbe"]["probeCacheHits"], 44)
        self.assertEqual(giants["projects"][0]["buildVerify"]["target"], "src/a.cpp.o")
        self.assertEqual(giants["projects"][2]["status"], "pending")
        self.assertEqual(giants["projects"][2]["note"], "vcpkg executable not found")
        # Existing top-level benchmark cards remain intact.
        self.assertEqual(section["benchmarks"], self.base["tracks"]["benchmarksAndGates"]["benchmarks"])

    def test_giants_bench_rejects_invalid_reports_without_writing(self):
        self.output.write_text("keep original", encoding="utf-8")
        bad = self.report("bad-giants.json", {
            "schema_version": 1,
            "reproducer": "python3 tools/measure/bench_giants.py --projects duckdb --runs 3",
            "meta": {"runs": 3},
            "projects": [{
                "name": "duckdb",
                "status": "pass",
                "cold": {"cmake": {"median_ms": -5.0}, "wefti": {"median_ms": 10.0}, "speedup": 1.0},
                "warm_probe": {"cmake": {"median_ms": 10.0}, "wefti": {"median_ms": 2.0}, "speedup": 5.0},
                "incremental_leaf": {"cmake": {"median_ms": 5.0}, "wefti": {"median_ms": 1.0}, "speedup": 5.0},
            }],
        })
        with redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit) as exit_code:
            builder.main(["--out", str(self.output), "--giants-bench", bad])
        self.assertEqual(exit_code.exception.code, 2)
        self.assertIn("nonnegative", err.getvalue())
        self.assertEqual(self.output.read_text(encoding="utf-8"), "keep original")

    def test_differential_fuzz_ingests_oracle_prop_test_without_touching_crash_fuzz_gate(self):
        report_a = self.report("diff-fuzz/seed-42.json", {
            "seed": 42,
            "total": 4,
            "oracle_bin": "/opt/oracle/bin/cmake",
            "wefti_bin": "/opt/stage/bin/cmake",
            "ninja_bin": "/usr/bin/ninja",
            "counts": {"pass": 4, "fail": 0, "oracle_error": 0},
            "cases": [
                {"index": 1, "case_seed": 11, "family": "genex.bool_logic", "mode": "configure", "status": "pass"},
                {"index": 2, "case_seed": 12, "family": "string.json", "mode": "script", "status": "pass"},
                {"index": 3, "case_seed": 13, "family": "list.sort", "mode": "script", "status": "pass"},
                {"index": 4, "case_seed": 14, "family": "string.json", "mode": "script", "status": "pass"},
            ],
        })
        seeded = json.loads(json.dumps(self.base))
        next(g for g in seeded["tracks"]["benchmarksAndGates"]["gates"] if g["id"] == "fuzz").update(
            status="pass", passed=14000000, total=14000000,
        )
        seeded_base = self.report("seeded-fuzz-base.json", seeded)
        result = self.build("--base", seeded_base, "--differential-fuzz", report_a)
        section = result["tracks"]["benchmarksAndGates"]
        diff = section["differentialFuzz"]
        self.assertEqual(diff["status"], "pass")
        self.assertEqual((diff["casesTotal"], diff["casesPassed"], diff["mismatches"], diff["oracleErrors"]),
                         (4, 4, 0, 0))
        self.assertEqual(diff["passRate"], 100.0)
        self.assertEqual(diff["seeds"], [42])
        self.assertEqual((diff["scriptCases"], diff["configureCases"], diff["families"]), (3, 1, 3))
        # The existing 14M crash-fuzz gate stays intact and separate.
        crash_gate = self.gate(result, "fuzz")
        self.assertEqual((crash_gate["status"], crash_gate["passed"], crash_gate["total"]),
                         ("pass", 14000000, 14000000))
        serialized = self.output.read_text(encoding="utf-8")
        self.assertNotIn("/opt/oracle", serialized)
        self.assertNotIn("/opt/stage", serialized)

        # Mismatches and oracle errors both fail the differential fuzz gate across directories.
        self.report("diff-fuzz/seed-99.json", {
            "seed": 99,
            "total": 3,
            "counts": {"pass": 1, "fail": 1, "oracle_error": 1},
            "cases": [
                {"index": 1, "case_seed": 21, "family": "if.matches", "mode": "script", "status": "pass"},
                {"index": 2, "case_seed": 22, "family": "file.glob", "mode": "script", "status": "fail",
                 "repro": "/tmp/repros/file.glob-deadbeef"},
                {"index": 3, "case_seed": 23, "family": "genex.list", "mode": "configure", "status": "oracle_error"},
            ],
        })
        self.report("diff-fuzz/seed-99.repros/case/outcomes.json", {"oracle": {}, "wefti": {}})
        dir_result = self.build("--differential-fuzz", str(self.root / "diff-fuzz"))
        diff_dir = dir_result["tracks"]["benchmarksAndGates"]["differentialFuzz"]
        self.assertEqual(diff_dir["status"], "fail")
        self.assertEqual((diff_dir["casesTotal"], diff_dir["casesPassed"],
                          diff_dir["mismatches"], diff_dir["oracleErrors"]),
                         (7, 5, 1, 1))
        self.assertEqual(diff_dir["seeds"], [42, 99])
        self.assertEqual(diff_dir["reportsCount"], 2)
        self.assertNotIn("/tmp/repros", self.output.read_text(encoding="utf-8"))

        # Oracle error alone (zero mismatches) still fails differential fuzzing.
        oracle_only = self.report("diff-oracle-error.json", {
            "seed": 7,
            "total": 2,
            "counts": {"pass": 1, "fail": 0, "oracle_error": 1},
            "cases": [],
        })
        oracle_diff = self.build("--differential-fuzz", oracle_only)["tracks"]["benchmarksAndGates"]["differentialFuzz"]
        self.assertEqual(oracle_diff["status"], "fail")
        self.assertEqual((oracle_diff["mismatches"], oracle_diff["oracleErrors"]), (0, 1))

    def test_differential_fuzz_rejects_mismatched_counts_and_crash_logs(self):
        bad_counts = self.report("bad-diff-counts.json", {
            "seed": 1,
            "total": 2,
            "counts": {"pass": 2, "fail": 0, "oracle_error": 0},
            "cases": [
                {"index": 1, "family": "if.matches", "mode": "script", "status": "pass"},
                {"index": 2, "family": "if.matches", "mode": "script", "status": "fail"},
            ],
        })
        crash_log = self.report("crash-log.json", {"iterations": 500, "failures": 0})
        for path in (bad_counts, crash_log):
            with self.subTest(path=path):
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit_code:
                    builder.main(["--out", str(self.output), "--differential-fuzz", path])
                self.assertEqual(exit_code.exception.code, 2)

    def test_holdout_parses_unseen_eval_json_and_blocks_all_repo_leakage(self):
        secret_dev = "dev-org/dev-secret-repo"
        secret_holdout = "sealed-org/sealed-secret-repo"
        secret_url = f"https://github.com/{secret_holdout}.git"
        path = self.report("unseen-eval.json", {
            "dev": {
                "pass_rates": {"L1": {"passed": 10, "eligible": 10, "rate": 1.0}},
                "failure_categories": {},
                "projects": [{"name": secret_dev, "url": f"https://github.com/{secret_dev}"}],
            },
            "holdout": {
                "pass_rates": {
                    "L1": {"passed": 238, "eligible": 240, "rate": 238 / 240},
                    "L2": {"passed": 235, "eligible": 237, "rate": 235 / 237},
                },
                "failure_categories": {
                    "configure": 2,
                    "generator": 2,
                    "oracle-red": 1,
                    secret_holdout: 1,
                    secret_url: 3,
                },
                "projects": [
                    {"name": secret_holdout, "url": secret_url, "levels": {"L1": "fail"}},
                ],
            },
        })
        track = self.build("--holdout", path)["tracks"]["unseenHoldout"]
        self.assertTrue(track["sealed"])
        # 2 failed at L1 + 2 failed at L2 = 4 failed; 235 passed L2 -> 235 / 239 eligible across L1+L2.
        self.assertEqual((track["reposPassed"], track["reposTotal"], track["status"]),
                         (235, 239, "fail"))
        self.assertEqual(track["passRate"], round(100 * 235 / 239, 2))
        self.assertEqual(track["levelPassRates"], {
            "L1": {"passed": 238, "eligible": 240, "passRate": 99.17},
            "L2": {"passed": 235, "eligible": 237, "passRate": 99.16},
        })
        self.assertEqual(track["failureCategories"], {
            "configure": 2,
            "generator": 2,
            "oracle-red": 1,
            "other": 4,
        })
        serialized = self.output.read_text(encoding="utf-8")
        for forbidden in (secret_dev, secret_holdout, secret_url, "sealed-org", "dev-org"):
            self.assertNotIn(forbidden, serialized)

        # Unwrapped pass_rates + top-level aggregate schema also work cleanly.
        unwrapped = self.report("unseen-holdout-only.json", {
            "pass_rates": {"L1": {"passed": 240, "eligible": 240, "rate": 1.0}},
            "failure_categories": {},
        })
        ok_track = self.build("--holdout", unwrapped)["tracks"]["unseenHoldout"]
        self.assertEqual((ok_track["reposPassed"], ok_track["reposTotal"], ok_track["status"]),
                         (240, 240, "pass"))

        # Dev-only report without a holdout split must be rejected.
        dev_only = self.report("dev-only.json", {
            "dev": {"pass_rates": {"L1": {"passed": 5, "eligible": 5, "rate": 1.0}}, "failure_categories": {}},
        })
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit_code:
            builder.main(["--out", str(self.output), "--holdout", dev_only])
        self.assertEqual(exit_code.exception.code, 2)

    def test_large_projects_captures_l1_l2_l3_l4_from_local_and_ecosystem_reports(self):
        # Local runner format with full-mode lanes (build + test + manifest_l4).
        self.report("lp/local/duckdb/result.json", {
            "project": "duckdb",
            "mode": "full",
            "status": "pass",
            "l1": {"cache.json": "equal", "codemodel.json": "equal",
                   "edges.stdout": "equal", "diagnostics.txt": "equal"},
            "l2": "equal",
            "lanes": {
                "oracle": {"path": "pass", "configure": "pass", "identity": "pass",
                           "dry_run": "pass", "build": "pass", "test": "pass", "manifest_l4": "pass"},
                "wefti": {"path": "pass", "configure": "pass", "identity": "pass",
                           "dry_run": "pass", "build": "pass", "test": "pass", "manifest_l4": "pass"},
            },
        })
        # Local runner format in parity mode (build/test/manifest_l4 not_requested -> pending).
        self.report("lp/local/opencv/result.json", {
            "project": "opencv",
            "mode": "parity",
            "status": "pass",
            "l1": {"cache.json": "equal"},
            "l2": "equal",
            "lanes": {
                "oracle": {"build": "not_requested", "test": "not_requested", "manifest_l4": "not_requested"},
                "wefti": {"build": "not_requested", "test": "not_requested", "manifest_l4": "not_requested"},
            },
        })
        # Ecosystem CI format with explicit l1/l2/l3/l4 objects.
        self.report("lp/ci/large-projects-vtk/result.json", {
            "project": "vtk",
            "l1": {"diagnostics": "equal", "cache": "equal", "codemodel": "equal", "edges": "equal"},
            "l2": "equal",
            "l3": {"status": "pass", "targets": ["CommonCore", "FiltersCore"]},
            "l4": {"status": "fail", "checks": {"install": "pass", "ctest": "fail"}},
        })
        # Ecosystem CI format using levels dict.
        self.report("lp/ci/large-projects-qtbase/result.json", {
            "name": "qtbase",
            "levels": {"L1": "pass", "L2": "pass", "L3": "pass", "L4": "pass"},
        })
        track = self.build("--large-projects-dir", str(self.root / "lp"))["tracks"]["bossFight"]
        by_name = {row["name"]: row for row in track["projects"]}
        self.assertEqual((by_name["duckdb"]["l1"], by_name["duckdb"]["l2"],
                          by_name["duckdb"]["l3"], by_name["duckdb"]["l4"]),
                         ("pass", "pass", "pass", "pass"))
        self.assertEqual((by_name["opencv"]["l1"], by_name["opencv"]["l2"],
                          by_name["opencv"]["l3"], by_name["opencv"]["l4"]),
                         ("pass", "pass", "pending", "pending"))
        self.assertEqual((by_name["vtk"]["l1"], by_name["vtk"]["l2"],
                          by_name["vtk"]["l3"], by_name["vtk"]["l4"]),
                         ("pass", "pass", "pass", "fail"))
        self.assertEqual((by_name["qtbase"]["l1"], by_name["qtbase"]["l2"],
                          by_name["qtbase"]["l3"], by_name["qtbase"]["l4"]),
                         ("pass", "pass", "pass", "pass"))
        self.assertEqual((track["l1Passed"], track["l2Passed"], track["l3Passed"], track["l4Passed"]),
                         (4, 4, 3, 2))
        self.assertEqual(track["status"], "fail")

        # All 10 projects passing L1-L4 sets bossFight status to pass.
        all_ten = self.root / "lp-all"
        self.report("lp-all/result.json", {
            "projects": [
                {"project": row["name"], "l1": "pass", "l2": "pass", "l3": "pass", "l4": "pass"}
                for row in self.base["tracks"]["bossFight"]["projects"]
            ]
        })
        all_track = self.build("--large-projects-dir", str(all_ten))["tracks"]["bossFight"]
        self.assertEqual(all_track["status"], "pass")
        self.assertEqual((all_track["l1Passed"], all_track["l2Passed"],
                          all_track["l3Passed"], all_track["l4Passed"]),
                         (10, 10, 10, 10))

        # Parity-only run (L1+L2 pass, L3+L4 not_requested) sets bossFight status to pass, not partial.
        parity_ten = self.root / "lp-parity"
        self.report("lp-parity/result.json", {
            "projects": [
                {
                    "project": row["name"],
                    "l1": "pass",
                    "l2": "pass",
                    "lanes": {
                        "oracle": {"build": "not_requested", "test": "not_requested", "manifest_l4": "not_requested"},
                        "wefti": {"build": "not_requested", "test": "not_requested", "manifest_l4": "not_requested"},
                    },
                }
                for row in self.base["tracks"]["bossFight"]["projects"]
            ]
        })
        parity_track = self.build("--large-projects-dir", str(parity_ten))["tracks"]["bossFight"]
        self.assertEqual(parity_track["status"], "pass")
        self.assertEqual((parity_track["l1Passed"], parity_track["l2Passed"],
                          parity_track["l3Passed"], parity_track["l4Passed"]),
                         (10, 10, None, None))

        # Partially reported L3 across the 10 projects yields status partial (with l3Passed populated).
        partial_l3 = self.root / "lp-partial-l3"
        self.report("lp-partial-l3/result.json", {
            "projects": [
                {
                    "project": row["name"],
                    "l1": "pass",
                    "l2": "pass",
                    **({"l3": "pass"} if idx == 0 else {}),
                }
                for idx, row in enumerate(self.base["tracks"]["bossFight"]["projects"])
            ]
        })
        partial_l3_track = self.build("--large-projects-dir", str(partial_l3))["tracks"]["bossFight"]
        self.assertEqual(partial_l3_track["status"], "partial")
        self.assertEqual((partial_l3_track["l1Passed"], partial_l3_track["l2Passed"],
                          partial_l3_track["l3Passed"], partial_l3_track["l4Passed"]),
                         (10, 10, 1, None))

    def test_same_sha_integrity_guard_resets_stale_tracks_and_validates_digests(self):
        digest_a = "a" * 64
        digest_b = "b" * 64
        # Base has commit=null with pre-populated fuzz=pass and wasi=pass.
        # Updating with --release-sha + --binary-sha256 + --strict-same-sha resets untouched tracks.
        diff_report = self.report("same-sha-diff.json", {
            "commit": "1234567abcdef",
            "binary_sha256": digest_a,
            "seed": 42,
            "total": 10,
            "counts": {"pass": 10, "fail": 0, "oracle_error": 0},
        })
        first = self.build(
            "--release-sha", "1234567abcdef",
            "--binary-sha256", digest_a,
            "--strict-same-sha",
            "--differential-fuzz", diff_report,
        )
        self.assertEqual(first["commit"], "1234567abcdef")
        self.assertEqual(first["releaseSha"], "1234567abcdef")
        self.assertEqual(first["binarySha256"], digest_a)
        self.assertEqual(first["tracks"]["benchmarksAndGates"]["differentialFuzz"]["status"], "pass")
        # Stale fuzz and wasi passes from the commit=null base must be reset to pending without stale preFreeze metadata.
        fuzz_gate = self.gate(first, "fuzz")
        wasi_gate = self.gate(first, "wasi")
        self.assertEqual(fuzz_gate["status"], "pending")
        self.assertIsNone(fuzz_gate["passed"])
        self.assertEqual(wasi_gate["status"], "pending")
        self.assertIsNone(wasi_gate["passed"])
        for row in (fuzz_gate, wasi_gate):
            for stale_key in ("preFreeze", "commit", "measuredAt"):
                self.assertNotIn(stale_key, row)

        # Updating a pre-freeze gate directly via gate() also clears stale preFreeze/commit/measuredAt keys.
        direct_wasm = self.report("direct-wasm.json", {
            "status": "pass",
            "checks": [{"status": "pass"}],
        })
        direct = self.build("--wasm", direct_wasm)
        direct_wasi = self.gate(direct, "wasi")
        self.assertEqual(direct_wasi["status"], "pass")
        for stale_key in ("preFreeze", "commit", "measuredAt"):
            self.assertNotIn(stale_key, direct_wasi)

        # Subsequent merge on the exact same SHA + binary digest preserves verified tracks.
        first_path = self.report("first-snap.json", first)
        wasm_ok = self.report("same-sha-wasm.json", {
            "commit": "1234567abcdef",
            "binary_sha256": digest_a,
            "status": "pass",
            "checks": [{"status": "pass"}],
        })
        second = self.build(
            "--base", first_path,
            "--release-sha", "1234567abcdef",
            "--binary-sha256", digest_a,
            "--strict-same-sha",
            "--wasm", wasm_ok,
        )
        self.assertEqual(second["tracks"]["benchmarksAndGates"]["differentialFuzz"]["status"], "pass")
        self.assertEqual(self.gate(second, "wasi")["status"], "pass")

        # Updating from a different commit resets untouched tracks unless --allow-stale-base is given.
        second_path = self.report("second-snap.json", second)
        moved = self.build("--base", second_path, "--release-sha", "fedcba7654321")
        self.assertEqual(moved["commit"], "fedcba7654321")
        self.assertNotIn("binarySha256", moved)
        self.assertNotIn("differentialFuzz", moved["tracks"]["benchmarksAndGates"])
        self.assertEqual(self.gate(moved, "wasi")["status"], "pending")

        # Explicit --allow-stale-base keeps untouched tracks when changing commits without --strict-same-sha.
        carried = self.build("--base", second_path, "--release-sha", "fedcba7654321", "--allow-stale-base")
        self.assertEqual(self.gate(carried, "wasi")["status"], "pass")
        self.assertNotIn("binarySha256", carried)

        # Changing binary digest on the same commit also resets stale tracks.
        rebuilt = self.build(
            "--base", second_path,
            "--release-sha", "1234567abcdef",
            "--binary-sha256", digest_b,
            "--strict-same-sha",
        )
        self.assertEqual(rebuilt["binarySha256"], digest_b)
        self.assertEqual(self.gate(rebuilt, "wasi")["status"], "pending")

        # Embedded report SHA or binary digest mismatch must fail without writing.
        wrong_sha = self.report("wrong-sha.json", {
            "commit": "deadbeef1234",
            "status": "pass",
            "checks": [{"status": "pass"}],
        })
        wrong_digest = self.report("wrong-digest.json", {
            "binary_sha256": digest_b,
            "status": "pass",
            "checks": [{"status": "pass"}],
        })
        for bad_args in (
            ["--strict-same-sha"],
            ["--release-sha", "1234567", "--strict-same-sha", "--allow-stale-base"],
            ["--release-sha", "not-a-sha"],
            ["--binary-sha256", "short"],
            ["--commit", "1234567", "--release-sha", "7654321"],
            ["--release-sha", "1234567abcdef", "--strict-same-sha", "--wasm", wrong_sha],
            ["--release-sha", "1234567abcdef", "--binary-sha256", digest_a, "--strict-same-sha", "--wasm", wrong_digest],
        ):
            with self.subTest(bad_args=bad_args):
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit_code:
                    builder.main(["--base", self.pending_base, "--out", str(self.output), *bad_args])
                self.assertEqual(exit_code.exception.code, 2)


    def peer_snapshot(self, report=None, *args):
        path = self.report("peer/bench-alternatives.json", report or peer_report())
        return self.build("--peer-benchmarks", path, *args)["tracks"]["benchmarksAndGates"]["peerBenchmarks"]

    def test_peer_benchmarks_ingest_rows_footprint_and_metadata(self):
        peers = self.peer_snapshot()
        self.assertEqual(peers["targets"], [100, 500])
        self.assertEqual(peers["runCount"], 5)
        self.assertEqual(peers["generatedAt"], "2026-12-01T10:00:00+00:00")
        self.assertEqual(peers["releaseCommit"], "0123456789abcdef0123456789abcdef01234567")
        self.assertEqual(peers["binarySha256"], PEER_DIGEST)
        self.assertEqual(peers["host"], {"system": "Darwin", "release": "27.0.0", "machine": "arm64", "cpuCount": 10})
        self.assertEqual(peers["reproducer"], "python3 tools/measure/bench_alternatives.py --targets 100,500 --runs 5")
        # Two peers, two target counts, three scenarios. The missing tool and Wefti itself have no row.
        self.assertEqual(len(peers["runs"]), 12)
        self.assertEqual({row["peer"] for row in peers["runs"]}, {"CMake", "Meson"})
        cold = next(row for row in peers["runs"] if row["peerId"] == "cmake" and row["name"] == "500 targets, cold configure")
        self.assertEqual((cold["weftiMs"], cold["peerMs"], cold["speedup"]), (500.0, 2000.0, 4.0))
        self.assertEqual((cold["weftiPeakRssMiB"], cold["peerPeakRssMiB"]), (40.0, 90.0))
        warm = next(row for row in peers["runs"] if row["peerId"] == "cmake" and row["scenario"] == "warm configure"
                    and row["targets"] == 100)
        self.assertEqual(warm["speedup"], 8.0)
        self.assertNotIn("weftiPeakRssMiB", warm)
        incremental = next(row for row in peers["runs"] if row["peerId"] == "meson"
                           and row["scenario"] == "incremental reconfigure" and row["targets"] == 100)
        self.assertEqual(incremental["speedup"], 4.0)
        self.assertEqual(
            peers["footprint"],
            [{"name": "Wefti", "binaryMiB": 9.5, "installMiB": 12.25},
             {"name": "CMake", "binaryMiB": 28.5, "installMiB": 120.0},
             {"name": "Meson", "binaryMiB": 0.5, "installMiB": 30.5}],
        )
        statuses = {tool["id"]: tool["status"] for tool in peers["tools"]}
        self.assertEqual(statuses, {"wefti": "ok", "cmake": "ok", "meson": "ok", "gn": "unavailable"})

    def test_peer_benchmarks_skip_a_peer_that_failed_its_run(self):
        report = peer_report()
        for size in report["sizes"]:
            size["results"][2]["status"] = "error"
        peers = self.peer_snapshot(report)
        self.assertEqual({row["peerId"] for row in peers["runs"]}, {"cmake"})
        self.assertEqual({tool["id"]: tool["status"] for tool in peers["tools"]}["meson"], "error")
        self.assertEqual(len(peers["footprint"]), 3)

    def test_omitting_peer_benchmarks_leaves_the_snapshot_without_them(self):
        result = self.build()
        self.assertNotIn("peerBenchmarks", result["tracks"]["benchmarksAndGates"])
        self.assertNotIn("peerBenchmarks", self.live_base["tracks"]["benchmarksAndGates"])
        builder.validate(self.live_base, self.schema, self.schema)

    def test_omitting_peer_benchmarks_keeps_the_peers_of_the_base(self):
        held = self.peer_snapshot()
        base = json.loads(json.dumps(self.base))
        base["tracks"]["benchmarksAndGates"]["peerBenchmarks"] = held
        result = self.build("--base", self.report("peer-base.json", base))
        self.assertEqual(result["tracks"]["benchmarksAndGates"]["peerBenchmarks"], held)

    def test_peer_benchmark_schema_rejects_malformed_rows(self):
        held = self.peer_snapshot()
        valid = json.loads(json.dumps(self.base))
        valid["tracks"]["benchmarksAndGates"]["peerBenchmarks"] = held
        builder.validate(valid, self.schema, self.schema)
        mutations = (
            lambda peers: peers["runs"][0].update(speedup=-1.0),
            lambda peers: peers["runs"][0].pop("peerMs"),
            lambda peers: peers["runs"][0].update(scenario="cold"),
            lambda peers: peers["footprint"][0].update(installMiB="large"),
            lambda peers: peers.pop("footprint"),
            lambda peers: peers.update(runCount=0),
            lambda peers: peers.update(binarySha256="not-a-digest"),
        )
        for index, mutate in enumerate(mutations):
            with self.subTest(mutation=index):
                broken = json.loads(json.dumps(valid))
                mutate(broken["tracks"]["benchmarksAndGates"]["peerBenchmarks"])
                with self.assertRaises(ValueError):
                    builder.validate(broken, self.schema, self.schema)

    def test_peer_benchmarks_reject_invalid_reports_without_writing(self):
        self.output.write_text("keep original", encoding="utf-8")
        wrong_schema = {**peer_report(), "schema": "wefti.other.v1"}
        no_wefti = peer_report()
        no_wefti["tools"][0]["available"] = False
        no_runs = {**peer_report(), "runs": 0}
        nothing_measured = peer_report()
        nothing_measured["sizes"] = [{"targets": 100, "results": [
            {"tool": "wefti", "label": "Wefti", "available": False, "status": "unavailable"}]}]
        nothing_measured["tools"] = [{"tool": "wefti", "label": "Wefti", "available": True}]
        negative = peer_report()
        negative["sizes"][0]["results"][1]["cold_configure"]["median_ms"] = -4.0
        for name, report in (("schema", wrong_schema), ("wefti", no_wefti), ("runs", no_runs),
                             ("empty", nothing_measured), ("negative", negative)):
            with self.subTest(name=name):
                path = self.report(f"bad-peer-{name}.json", report)
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit_code:
                    builder.main(["--out", str(self.output), "--base", self.pending_base, "--peer-benchmarks", path])
                self.assertEqual(exit_code.exception.code, 2)
                self.assertEqual(self.output.read_text(encoding="utf-8"), "keep original")

    def test_peer_benchmarks_follow_release_identity_checks(self):
        commit = "0123456789abcdef0123456789abcdef01234567"
        good = self.report("peer-identity-good.json", peer_report(commit, PEER_DIGEST))
        stale = self.report("peer-identity-stale.json", peer_report("f" * 40, PEER_DIGEST))
        other = self.report("peer-identity-digest.json", peer_report(commit, "b" * 64))
        missing = peer_report(commit, None)
        missing.pop("binary_sha256")
        unsigned = self.report("peer-identity-unsigned.json", missing)
        identity = ["--release-sha", commit, "--binary-sha256", PEER_DIGEST, "--strict-same-sha"]
        result = self.build("--peer-benchmarks", good, *identity)
        self.assertEqual(result["tracks"]["benchmarksAndGates"]["peerBenchmarks"]["releaseCommit"], commit)
        for name, path in (("stale", stale), ("digest", other), ("unsigned", unsigned)):
            with self.subTest(name=name):
                with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit_code:
                    builder.main(["--out", str(self.output), "--base", self.pending_base,
                                  "--peer-benchmarks", path, *identity])
                self.assertEqual(exit_code.exception.code, 2)

    @unittest.skipUnless(shutil.which("node"), "Node is not installed.")
    def test_peer_benchmarks_match_the_site_chart_contract(self):
        peers = self.peer_snapshot()
        script = (
            f"import {{ peerChartRows, footprintRows }} from {json.dumps(CHARTS_JS.as_uri())};"
            "const peers = JSON.parse(process.argv[1]);"
            "console.log(JSON.stringify({ rows: peerChartRows(peers.runs), sizes: footprintRows(peers) }));"
        )
        done = subprocess.run(
            ["node", "--no-warnings", "--input-type=module", "-e", script, json.dumps(peers)],
            capture_output=True, text=True, timeout=60, check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        charts = json.loads(done.stdout)
        self.assertEqual(len(charts["rows"]), len(peers["runs"]))
        self.assertEqual({row["baseName"] for row in charts["rows"]}, {"CMake", "Meson"})
        self.assertTrue(all(row["weftiMs"] > 0 and row["baseMs"] > 0 for row in charts["rows"]))
        self.assertEqual([row["label"] for row in charts["sizes"]], ["Wefti", "Meson", "CMake"])
        self.assertEqual(charts["sizes"][0], {"label": "Wefti", "binary": 9.5, "install": 12.25})


if __name__ == "__main__":
    unittest.main()

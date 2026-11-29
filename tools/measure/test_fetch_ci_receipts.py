# SPDX-License-Identifier: MIT OR Apache-2.0
"""Unit tests for tools/measure/fetch_ci_receipts.py with a fake gh CLI (zero Cargo builds)."""

from __future__ import annotations

from contextlib import redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import re
from tempfile import TemporaryDirectory
from typing import Any
import unittest

from tools.measure import assemble_release_receipts as assembler
from tools.measure import build_dashboard_json as builder
from tools.measure import cli_ux_receipt
from tools.measure import fetch_ci_receipts as fetcher
from tools.measure import verify_release_receipts as verifier
from tools.measure.test_assemble_release_receipts import COMMIT, DIGEST, STALE, make_runcmake_payload


ROOT = Path(__file__).resolve().parents[2]
ECOSYSTEM_YML = ROOT / ".github" / "workflows" / "ecosystem.yml"
CI_RUN = 101
ECO_RUN = 202
UPSTREAM_PIN = "1111111111111111111111111111111111111111"
BOSS_PROJECTS = [
    row["name"]
    for row in json.loads((ROOT / "site" / "data" / "latest.json").read_text(encoding="utf-8"))["tracks"]["bossFight"]["projects"]
]


def dumps(payload: Any) -> str:
    return json.dumps(payload, indent=2) + "\n"


def ci_jobs(failed_job: str | None = None, omit_job: str | None = None) -> list[dict[str, Any]]:
    jobs: list[dict[str, Any]] = []
    for index, name in enumerate(verifier.REQUIRED_CI_JOBS):
        if name == omit_job:
            continue
        conclusion = "failure" if name == failed_job else "success"
        jobs.append({
            "databaseId": 900 + index,
            "name": name,
            "status": "completed",
            "conclusion": conclusion,
            "url": f"https://example.invalid/job/{900 + index}",
        })
    return jobs


def ecosystem_artifacts(commit: str = COMMIT) -> dict[str, dict[str, str]]:
    """Return raw Ecosystem artifacts in the shape that ecosystem.yml uploads."""
    windows = make_runcmake_payload(366)
    windows.pop("release_commit")
    windows.pop("binary_sha256")
    windows.update(profile="windows", rcmake_sha=commit)
    artifacts: dict[str, dict[str, str]] = {"runcmake-windows": {"runcmake-windows.json": dumps(windows)}}
    # linux-extended uploads a partial report as "runcmake-linux". Only "runcmake-linux-full" is the full lane.
    artifacts["runcmake-linux"] = {"runcmake-linux.json": dumps({"rcmake_sha": commit, "suites": {}})}
    for name in BOSS_PROJECTS:
        artifacts[f"large-projects-{name}"] = {
            "result.json": dumps({
                "project": name, "commit": UPSTREAM_PIN, "rcmake_sha": commit,
                "l1_status": "pass", "l2_status": "pass", "l3_status": "not_requested",
                "l4_status": "not_requested", "l1": {"cache.json": "equal"}, "l2": "equal",
                "status": "pass", "checks": {},
            }),
            "cache.json.summary.json": dumps({"oracle_rows": 1}),
        }
    for index in range(64):
        artifacts[f"vcpkg-shard-{index}"] = {
            "shard.json": dumps({
                "shard_index": index, "shard_count": 64, "expected_ports": 3, "worst_case_seconds": 780,
                "budget_seconds": 3000, "install_passed": {"oracle": 3, "rcmake": 3},
                "configure_results": {"pass": 3}, "duration_seconds": 12.5,
            }),
            "results.jsonl": "".join(json.dumps({"port": f"p{index}-{n}", "status": "pass"}) + "\n" for n in range(3)),
            "zlib-oracle.log": "log\n",
        }
    # The conan job uploads the ecosystem_eval.py report and its Markdown summary.
    scenarios = [{"name": name, "status": "pass"} for name in verifier.REQUIRED_CONAN_SCENARIOS]
    artifacts["conan"] = {
        "conan.json": dumps({
            "schema_version": 1, "status": "pass",
            "summary": {"total": 2, "executed": 2, "passed": 2, "failed": 0, "errors": 0, "skipped": 0},
            "scenarios": scenarios, "receipts": {},
        }),
        "conan.md": "# Ecosystem PATH comparison\n",
    }
    artifacts["conformance"] = conformance_artifact(commit)
    return artifacts


def conformance_artifact(commit: str = COMMIT) -> dict[str, str]:
    """Return the conformance artifact: oracle_prop_test.py and cli_ux_receipt.py reports plus logs."""
    oracle = {
        "binary_sha256": DIGEST, "rcmake_sha": commit, "release_commit": commit, "commit": commit,
        "oracle_version": "4.5.1", "seed": 42, "total": 1000,
        "counts": {"pass": 1000, "fail": 0, "oracle_error": 0}, "cases": [],
    }
    with TemporaryDirectory() as temp:
        report = Path(temp) / "conformance-report"
        report.mkdir()
        polish = report / "cli-ux-polish.json"
        polish.write_text(dumps({"checks": [{"id": "help", "passed": True}, {"id": "color", "passed": True}]}))
        cli_ux = cli_ux_receipt.build_receipt(report / "cli-ux.json", 0, report / "cli-ux.log", polish)
    cli_ux.update(release_commit=commit, binary_sha256=DIGEST)
    return {
        "oracle-prop-test.json": dumps(oracle),
        "cli-ux.json": dumps(cli_ux),
        "cli-ux-polish.json": dumps({"checks": []}),
        "cli-ux.log": "PASS\n",
    }


class FakeGh:
    """Stand-in for fetcher.GhCli that serves canned runs and artifacts."""

    def __init__(self, ci_head: str = COMMIT, eco_head: str = COMMIT, artifacts: dict | None = None) -> None:
        self.runs = {
            CI_RUN: {"databaseId": CI_RUN, "headSha": ci_head, "status": "completed", "conclusion": "success",
                     "event": "push", "url": "https://example.invalid/run/101", "workflowName": "CI", "jobs": ci_jobs()},
            ECO_RUN: {"databaseId": ECO_RUN, "headSha": eco_head, "status": "completed", "conclusion": "success",
                      "event": "workflow_dispatch", "url": "https://example.invalid/run/202",
                      "workflowName": "Ecosystem parity", "jobs": []},
        }
        self.listed = {
            "ci.yml": [{"databaseId": CI_RUN, "headSha": ci_head, "status": "completed",
                        "conclusion": "success", "event": "push"}],
            "ecosystem.yml": [{"databaseId": ECO_RUN, "headSha": eco_head, "status": "completed",
                               "conclusion": "success", "event": "workflow_dispatch"}],
        }
        self.artifacts = ecosystem_artifacts() if artifacts is None else artifacts
        self.list_calls: list[tuple[str, str]] = []
        self.downloads: list[list[str]] = []

    def list_runs(self, workflow: fetcher.Workflow, commit: str) -> list[dict[str, Any]]:
        self.list_calls.append((workflow.file, commit))
        return self.listed[workflow.file]

    def view_run(self, run_id: int) -> dict[str, Any]:
        return self.runs[run_id]

    def artifact_names(self, run_id: int) -> list[str]:
        assert run_id == ECO_RUN
        return list(self.artifacts)

    def download(self, run_id: int, names: list[str], dest: Path) -> None:
        assert run_id == ECO_RUN
        self.downloads.append(list(names))
        for name in names:
            for rel, content in self.artifacts[name].items():
                path = dest / name / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")


FETCHED_LANES = ("ci_jobs", "runcmake_windows", "large_projects", "vcpkg", "conan", "differential_fuzz", "cli_ux")


class FetchCiReceiptsTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        self.receipts = self.work / "receipts"

    def fetch(self, gh: FakeGh, *extra: str, status: bool = False) -> tuple[int, str, str]:
        argv = ["--receipts-dir", str(self.receipts), "--commit", COMMIT, "--repo", "owner/repo", *extra]
        if not status:
            argv.append("--no-status")
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = fetcher.main(argv, gh_factory=lambda repo: gh)
        return code, out.getvalue(), err.getvalue()

    def scan(self, binary: str | None = DIGEST) -> dict[str, assembler.LaneInspection]:
        result = assembler.scan_receipts_dir(self.receipts, COMMIT, binary)
        return {lane.spec.key: lane for lane in result.lanes}

    def files(self) -> list[str]:
        if not self.receipts.exists():
            return []
        return sorted(p.relative_to(self.receipts).as_posix() for p in self.receipts.rglob("*"))

    # Discovery and headSha enforcement.

    def test_auto_discovery_fetches_latest_completed_runs_for_commit(self) -> None:
        gh = FakeGh()
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertEqual(gh.list_calls, [("ci.yml", COMMIT), ("ecosystem.yml", COMMIT)])
        self.assertIn(f"CI: run {CI_RUN}", out)
        self.assertIn(f"Ecosystem: run {ECO_RUN}", out)
        ci = json.loads((self.receipts / "ci-jobs.json").read_text(encoding="utf-8"))
        self.assertEqual(ci["run_id"], CI_RUN)
        self.assertEqual({row["head_sha"] for row in ci["workflow_runs"]}, {COMMIT})

    def test_discovered_run_with_other_head_sha_is_refused(self) -> None:
        for kwargs in ({"ci_head": STALE}, {"eco_head": STALE}):
            gh = FakeGh(**kwargs)
            code, _, err = self.fetch(gh)
            self.assertEqual(code, 2)
            self.assertIn("Refusing", err)
            self.assertIn(STALE, err)
            self.assertEqual(gh.downloads, [])
            self.assertEqual(self.files(), [])

    def test_explicit_run_id_with_other_head_sha_is_refused(self) -> None:
        gh = FakeGh()
        gh.runs[ECO_RUN]["headSha"] = STALE
        code, _, err = self.fetch(gh, "--ci-run-id", str(CI_RUN), "--ecosystem-run-id", str(ECO_RUN))
        self.assertEqual(code, 2)
        self.assertIn(f"Refusing Ecosystem run {ECO_RUN}", err)
        self.assertEqual(gh.list_calls, [])
        self.assertEqual(self.files(), [])

    def test_run_id_from_other_workflow_is_refused(self) -> None:
        code, _, err = self.fetch(FakeGh(), "--ci-run-id", str(ECO_RUN))
        self.assertEqual(code, 2)
        self.assertIn("'Ecosystem parity' run, not 'CI'", err)

    def test_missing_ecosystem_run_still_fetches_ci_jobs(self) -> None:
        gh = FakeGh()
        gh.listed["ecosystem.yml"] = []
        code, out, err = self.fetch(gh)
        self.assertEqual(code, 0, err)
        self.assertIn("no completed ecosystem.yml run", out)
        self.assertEqual(self.files(), ["ci-jobs.json"])

    def test_artifact_receipt_with_other_commit_writes_nothing(self) -> None:
        artifacts = ecosystem_artifacts()
        payload = json.loads(artifacts["runcmake-windows"]["runcmake-windows.json"])
        payload["rcmake_sha"] = STALE
        artifacts["runcmake-windows"]["runcmake-windows.json"] = dumps(payload)
        code, _, err = self.fetch(FakeGh(artifacts=artifacts))
        self.assertEqual(code, 2)
        self.assertIn("runcmake-windows/runcmake-windows.json: records commit", err)
        self.assertEqual(self.files(), [])

    def test_artifact_receipt_with_other_binary_digest_writes_nothing(self) -> None:
        artifacts = ecosystem_artifacts()
        path = "vcpkg-shard-7"
        shard = json.loads(artifacts[path]["shard.json"])
        shard["binary_sha256"] = "c" * 64
        artifacts[path]["shard.json"] = dumps(shard)
        code, _, err = self.fetch(FakeGh(artifacts=artifacts), "--binary-sha256", DIGEST)
        self.assertEqual(code, 2)
        self.assertIn("vcpkg-shard-7/shard.json: records binary SHA-256", err)
        self.assertEqual(self.files(), [])

    # ci-jobs.json schema.

    def test_ci_jobs_receipt_is_accepted_by_builder_and_verifier(self) -> None:
        code, _, err = self.fetch(FakeGh(), "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        ci_path = self.receipts / "ci-jobs.json"

        out_json = self.work / "latest.json"
        with redirect_stderr(io.StringIO()) as builder_err:
            builder_code = builder.main([
                "--base", str(ROOT / "site" / "data" / "latest.json"), "--out", str(out_json),
                "--strict-same-sha", "--release-sha", COMMIT, "--binary-sha256", DIGEST,
                "--ci-status-json", str(ci_path),
            ])
        self.assertEqual(builder_code, 0, builder_err.getvalue())
        snapshot = json.loads(out_json.read_text(encoding="utf-8"))
        self.assertIn("CI reports 6 of 6 completed runs as successful", snapshot["statusNote"])

        record = verifier.load_receipt_entry("ci_jobs", "track6-ux-packaging", {"path": str(ci_path)}, self.receipts)
        findings: list[verifier.Finding] = []
        verifier.check_identity(record, COMMIT, DIGEST, findings)
        verifier.check_ci_jobs(record, findings)
        self.assertEqual(findings, [])
        self.assertEqual(self.scan()["ci_jobs"].state, "present")

    def test_auto_discovery_filters_ci_runs_for_green_push_or_dispatch_with_six_jobs(self) -> None:
        gh = FakeGh()
        gh.runs[102] = {
            "databaseId": 102, "headSha": COMMIT, "status": "completed", "conclusion": "failure",
            "event": "push", "url": "https://example.invalid/run/102", "workflowName": "CI",
            "jobs": ci_jobs(failed_job="Corpus smoke on macos-15"),
        }
        gh.runs[103] = {
            "databaseId": 103, "headSha": COMMIT, "status": "completed", "conclusion": "success",
            "event": "pull_request", "url": "https://example.invalid/run/103", "workflowName": "CI",
            "jobs": ci_jobs()[:3],
        }
        gh.runs[104] = {
            "databaseId": 104, "headSha": COMMIT, "status": "completed", "conclusion": "success",
            "event": "push", "url": "https://example.invalid/run/104", "workflowName": "CI",
            "jobs": ci_jobs(omit_job="Corpus smoke on windows-2025"),
        }
        gh.runs[105] = {
            "databaseId": 105, "headSha": COMMIT, "status": "completed", "conclusion": "success",
            "event": "workflow_dispatch", "url": "https://example.invalid/run/105", "workflowName": "CI",
            "jobs": ci_jobs(),
        }
        gh.listed["ci.yml"] = [
            {"databaseId": 102, "headSha": COMMIT, "status": "completed", "conclusion": "failure", "event": "push"},
            {"databaseId": 103, "headSha": COMMIT, "status": "completed", "conclusion": "success", "event": "pull_request"},
            {"databaseId": 104, "headSha": COMMIT, "status": "completed", "conclusion": "success", "event": "push"},
            {"databaseId": 105, "headSha": COMMIT, "status": "completed", "conclusion": "success", "event": "workflow_dispatch"},
        ]
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertIn("CI: run 105 (success)", out)
        ci = json.loads((self.receipts / "ci-jobs.json").read_text(encoding="utf-8"))
        self.assertEqual(ci["run_id"], 105)
        self.assertEqual(ci["event"], "workflow_dispatch")
        self.assertEqual(len(ci["workflow_runs"]), 6)

    def test_explicit_ci_run_rejects_partial_failed_or_pr_runs(self) -> None:
        cases = (
            ("failed_run", {"conclusion": "failure", "event": "push", "jobs": ci_jobs(failed_job="Corpus smoke on macos-15")},
             "conclusion is 'failure'"),
            ("pull_request_run", {"conclusion": "success", "event": "pull_request", "jobs": ci_jobs()},
             "event is 'pull_request'"),
            ("five_of_six_jobs", {"conclusion": "success", "event": "push", "jobs": ci_jobs(omit_job="Corpus smoke on windows-2025")},
             "Corpus smoke on windows-2025 (missing)"),
        )
        for label, overrides, expected in cases:
            with self.subTest(label=label):
                gh = FakeGh()
                gh.runs[CI_RUN].update(overrides)
                code, _, err = self.fetch(gh, "--ci-run-id", str(CI_RUN))
                self.assertEqual(code, 2)
                self.assertIn(expected, err)
                self.assertEqual(self.files(), [])

    # Ecosystem artifact mapping.

    def test_ecosystem_artifacts_map_to_assembler_lanes(self) -> None:
        gh = FakeGh()
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST, status=True)
        self.assertEqual(code, 0, err)

        lanes = self.scan()
        for key in FETCHED_LANES:
            self.assertEqual(lanes[key].state, "present", lanes[key].detail)
        self.assertEqual(lanes["vcpkg"].member_count, 64)
        self.assertEqual(lanes["large_projects"].member_count, len(BOSS_PROJECTS))
        self.assertEqual(lanes["runcmake_linux"].state, "missing")
        self.assertNotIn("runcmake-linux", gh.downloads[0])
        self.assertFalse(any(name.endswith((".log", ".md")) for name in self.files()))

        first = json.loads((self.receipts / "large-projects" / BOSS_PROJECTS[0] / "result.json").read_text())
        self.assertEqual(first["project_commit"], UPSTREAM_PIN)
        self.assertNotIn("commit", first)
        self.assertTrue((self.receipts / "vcpkg" / "63" / "results.jsonl").is_file())

        checks = (
            ("runcmake_windows", "runcmake-windows.json", verifier.check_runcmake),
            ("large_projects", "large-projects", verifier.check_large_projects),
            ("vcpkg", "vcpkg", verifier.check_vcpkg),
            ("conan", "conan.json", verifier.check_conan),
            ("differential_fuzz", "oracle-prop-test.json", verifier.check_differential_fuzz),
            ("cli_ux", "cli-ux.json", verifier.check_cli_ux),
        )
        for key, rel, check in checks:
            record = verifier.load_receipt_entry(key, "track", {"path": str(self.receipts / rel)}, self.receipts)
            findings: list[verifier.Finding] = []
            verifier.check_identity(record, COMMIT, DIGEST, findings)
            check(record, findings)
            self.assertEqual(findings, [], key)

        self.assertIn("Release receipt readiness", out)
        for key in FETCHED_LANES:
            self.assertRegex(out, rf"\| `{key}` \| `[^`]+` \| `present` \|")
        self.assertIn("Missing required lanes:", out)

    def test_flat_runcmake_artifact_name_is_found_in_subdirectory(self) -> None:
        artifacts = ecosystem_artifacts()
        content = artifacts["runcmake-windows"].pop("runcmake-windows.json")
        artifacts["runcmake-windows"]["nested/report.json"] = content
        code, _, err = self.fetch(FakeGh(artifacts=artifacts), "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertEqual(self.scan()["runcmake_windows"].state, "present")

    # Conformance artifact.

    def test_conformance_artifact_is_downloaded_once_for_both_lanes(self) -> None:
        gh = FakeGh()
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertEqual(gh.downloads[0].count("conformance"), 1)
        self.assertIn(f"write  oracle-prop-test.json <- Ecosystem run {ECO_RUN}: conformance/oracle-prop-test.json", out)
        self.assertIn(f"write  cli-ux.json <- Ecosystem run {ECO_RUN}: conformance/cli-ux.json", out)
        self.assertFalse(any(name.startswith("cli-ux-polish") or name.endswith(".log") for name in self.files()))

    def test_legacy_conformance_artifact_fills_differential_fuzz_and_skips_cli_ux(self) -> None:
        artifacts = ecosystem_artifacts()
        conformance = artifacts["conformance"]
        artifacts["conformance"] = {"oracle-prop.json": conformance["oracle-prop-test.json"], "cli-ux.log": "PASS\n"}
        code, out, err = self.fetch(FakeGh(artifacts=artifacts), "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertIn("skip   cli-ux.json (artifact conformance does not contain it)", out)
        lanes = self.scan()
        self.assertEqual(lanes["differential_fuzz"].state, "present", lanes["differential_fuzz"].detail)
        self.assertEqual(lanes["cli_ux"].state, "missing")
        self.assertTrue((self.receipts / "oracle-prop-test.json").is_file())
        self.assertFalse((self.receipts / "oracle-prop.json").exists())

    def test_run_without_conformance_artifact_leaves_both_lanes_missing(self) -> None:
        artifacts = ecosystem_artifacts()
        del artifacts["conformance"]
        code, out, err = self.fetch(FakeGh(artifacts=artifacts), "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertNotIn("cli-ux.json", out)
        lanes = self.scan()
        self.assertEqual(lanes["differential_fuzz"].state, "missing")
        self.assertEqual(lanes["cli_ux"].state, "missing")

    def test_conformance_report_with_other_commit_writes_nothing(self) -> None:
        artifacts = ecosystem_artifacts()
        payload = json.loads(artifacts["conformance"]["cli-ux.json"])
        payload["release_commit"] = STALE
        artifacts["conformance"]["cli-ux.json"] = dumps(payload)
        code, _, err = self.fetch(FakeGh(artifacts=artifacts), "--binary-sha256", DIGEST)
        self.assertEqual(code, 2)
        self.assertIn("conformance/cli-ux.json: records commit", err)
        self.assertEqual(self.files(), [])

    def test_local_differential_fuzz_receipt_is_kept(self) -> None:
        local = {"release_commit": COMMIT, "binary_sha256": DIGEST, "seed": 7, "total": 5,
                 "counts": {"pass": 5, "fail": 0, "oracle_error": 0}}
        self.receipts.mkdir()
        (self.receipts / "differential-fuzz.json").write_text(dumps(local), encoding="utf-8")
        before = (self.receipts / "differential-fuzz.json").read_bytes()
        gh = FakeGh()
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertIn("keep   differential-fuzz.json", out)
        self.assertEqual((self.receipts / "differential-fuzz.json").read_bytes(), before)
        self.assertFalse((self.receipts / "oracle-prop-test.json").exists())
        self.assertIn("conformance", gh.downloads[0])
        self.assertEqual(self.scan()["cli_ux"].state, "present")

    # --dry-run and --overwrite.

    def test_dry_run_prints_plan_and_writes_nothing(self) -> None:
        gh = FakeGh()
        code, out, err = self.fetch(gh, "--dry-run")
        self.assertEqual(code, 0, err)
        self.assertEqual(gh.downloads, [])
        self.assertEqual(self.files(), [])
        self.assertIn("would write  ci-jobs.json", out)
        self.assertIn("would write  vcpkg <- Ecosystem run 202: 64 vcpkg-shard-* artifacts", out)
        self.assertIn("would write  runcmake-windows.json", out)

    def test_local_receipts_are_kept_without_overwrite(self) -> None:
        local = {"release_commit": COMMIT, "binary_sha256": DIGEST, "suites": {}, "local": True}
        self.receipts.mkdir()
        (self.receipts / "runcmake-windows.json").write_text(dumps(local), encoding="utf-8")
        (self.receipts / "vcpkg.json").write_text(dumps(local), encoding="utf-8")
        before = (self.receipts / "runcmake-windows.json").read_bytes()

        gh = FakeGh()
        code, out, err = self.fetch(gh, "--binary-sha256", DIGEST)
        self.assertEqual(code, 0, err)
        self.assertEqual((self.receipts / "runcmake-windows.json").read_bytes(), before)
        self.assertTrue((self.receipts / "vcpkg.json").is_file())
        self.assertFalse((self.receipts / "vcpkg").exists())
        self.assertIn("keep   runcmake-windows.json", out)
        self.assertIn("keep   vcpkg.json", out)
        downloaded = gh.downloads[0]
        self.assertNotIn("runcmake-windows", downloaded)
        self.assertFalse(any(name.startswith("vcpkg-shard-") for name in downloaded))

    def test_overwrite_replaces_every_alias_of_the_lane(self) -> None:
        local = {"release_commit": COMMIT, "binary_sha256": DIGEST, "suites": {}, "local": True}
        self.receipts.mkdir()
        (self.receipts / "runcmake_windows.json").write_text(dumps(local), encoding="utf-8")
        (self.receipts / "vcpkg.json").write_text(dumps(local), encoding="utf-8")

        code, out, err = self.fetch(FakeGh(), "--binary-sha256", DIGEST, "--overwrite")
        self.assertEqual(code, 0, err)
        self.assertIn("(replaces vcpkg.json)", out)
        self.assertFalse((self.receipts / "vcpkg.json").exists())
        self.assertFalse((self.receipts / "runcmake_windows.json").exists())
        lanes = self.scan()
        self.assertEqual(lanes["vcpkg"].state, "present")
        self.assertEqual(lanes["runcmake_windows"].state, "present")
        self.assertNotIn("local", json.loads((self.receipts / "runcmake-windows.json").read_text()))
        self.assertFalse(any(name.startswith(".fetch-ci-receipts-") for name in self.files()))


def workflow_jobs(text: str) -> dict[str, str]:
    """Split ecosystem.yml into the text of each job under jobs:."""
    body = text.split("\njobs:\n", 1)[1]
    parts = re.split(r"^  ([A-Za-z0-9_-]+):\n", body, flags=re.M)
    return dict(zip(parts[1::2], parts[2::2]))


def workflow_uploads(job: str) -> list[tuple[str, list[str]]]:
    """Return (name, paths) for each actions/upload-artifact step in one job."""
    env = dict(re.findall(r"^      ([A-Z_]+): (.+)$", job, flags=re.M))
    uploads = []
    lines = job.splitlines()
    for index, line in enumerate(lines):
        if "actions/upload-artifact@" not in line:
            continue
        indent = len(line) - len(line.lstrip())
        step: list[str] = []
        for following in lines[index + 1:]:
            if following.strip() and len(following) - len(following.lstrip()) <= indent:
                break
            step.append(following.strip())
        name = next(row.split(":", 1)[1].strip() for row in step if row.startswith("name:"))
        start = next(i for i, row in enumerate(step) if row.startswith("path:"))
        value = step[start].split(":", 1)[1].strip()
        paths = [value] if value != "|" else [
            row for row in step[start + 1:] if row and not re.match(r"^[a-z-]+:", row)
        ]
        resolved = [
            re.sub(r"\$\{\{ env\.([A-Z_]+) \}\}", lambda match: env[match.group(1)], path) for path in paths
        ]
        uploads.append((name, resolved))
    return uploads


class EcosystemWorkflowParityTests(unittest.TestCase):
    """Check that ecosystem.yml uploads every artifact that fetch_ci_receipts.py reads."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.jobs = workflow_jobs(ECOSYSTEM_YML.read_text(encoding="utf-8"))
        cls.uploads = {
            name: (job, paths) for job, text in cls.jobs.items() for name, paths in workflow_uploads(text)
        }

    def test_upload_parser_finds_known_steps(self) -> None:
        self.assertEqual(self.uploads["conformance"], ("conformance", ["conformance-report"]))
        self.assertEqual(self.uploads["runcmake-macos-full"], ("runcmake-macos", ["runcmake-macos.json"]))

    def test_every_single_artifact_lane_is_uploaded_with_its_receipt_file(self) -> None:
        for lane in fetcher.ECOSYSTEM_LANES:
            if lane.artifact is None:
                continue
            with self.subTest(artifact=lane.artifact, target=lane.target):
                self.assertIn(lane.artifact, self.uploads)
                job, paths = self.uploads[lane.artifact]
                if lane.target in [Path(path).name for path in paths]:
                    continue
                # A directory upload must contain a file that the job writes with the receipt name.
                written = [path for path in paths if f"{path}/{lane.target}" in self.jobs[job]]
                self.assertEqual(len(written), 1, (lane.target, paths))
                self.assertIn(lane.target, lane.sources)

    def test_conformance_job_writes_both_receipts_with_their_tools(self) -> None:
        job = self.jobs[self.uploads["conformance"][0]]
        report = self.uploads["conformance"][1][0]
        oracle = re.search(r"tools/measure/oracle_prop_test\.py(?:[^\n]*\\\n)*[^\n]*", job)
        self.assertIsNotNone(oracle)
        self.assertIn(f"--out {report}/oracle-prop-test.json", oracle.group(0))
        self.assertIn('--rcmake-sha "$GITHUB_SHA"', oracle.group(0))

        receipt = re.search(r"tools/measure/cli_ux_receipt\.py(?:[^\n]*\\\n)*[^\n]*", job)
        self.assertIsNotNone(receipt)
        command = receipt.group(0)
        self.assertIn(f"--out {report}/cli-ux.json", command)
        self.assertIn(f"--verify-log {report}/cli-ux.log", command)
        self.assertIn('--commit "$GITHUB_SHA"', command)
        self.assertIn("--binary target/stage/bin/rcmake", command)
        polish = re.search(r"--polish-report (\S+)", command).group(1)
        self.assertIn(f"verify_polish.py --rcmake target/stage/bin/rcmake", job)
        self.assertIn(f"--out-json {polish}", job)
        self.assertIn(f"| tee {report}/cli-ux.log || verify_status=$?", job)
        self.assertIn("exit $(( verify_status || polish_status ))", job)

    def test_every_prefix_lane_is_uploaded_per_matrix_entry_with_its_members(self) -> None:
        for lane in fetcher.ECOSYSTEM_LANES:
            if lane.artifact_prefix is None:
                continue
            with self.subTest(prefix=lane.artifact_prefix):
                matches = [name for name in self.uploads if name.startswith(lane.artifact_prefix + "${{ matrix.")]
                self.assertEqual(len(matches), 1, matches)
                job, paths = self.uploads[matches[0]]
                self.assertEqual(len(paths), 1)
                for member in lane.member_files:
                    self.assertIn(f'/ "{member}")', self.jobs[job])

    def test_conan_job_writes_the_required_scenarios_to_the_uploaded_receipt(self) -> None:
        job = self.jobs[self.uploads["conan"][0]]
        self.assertIn("tools/corpus/ecosystem_eval.py", job)
        self.assertIn("--scenario " + ",".join(verifier.REQUIRED_CONAN_SCENARIOS), job)
        receipt = next(path for path in self.uploads["conan"][1] if path.endswith("/conan.json"))
        self.assertIn(f'--out-json "{receipt.replace("${{ runner.temp }}", "$RUNNER_TEMP")}"', job)

    def test_runcmake_jobs_shard_and_merge_with_99_percent_gate(self) -> None:
        for os_name, artifact, shard_count in (
            ("linux", "runcmake-linux-full", 3),
            ("macos", "runcmake-macos-full", 3),
            ("windows", "runcmake-windows", 6),
        ):
            with self.subTest(os=os_name):
                shard_job = self.jobs[f"runcmake-{os_name}-shards"]
                expected_matrix = f"shard: [{', '.join(str(i) for i in range(1, shard_count + 1))}]"
                self.assertIn(expected_matrix, shard_job)
                self.assertIn(f"RUNCMAKE_SHARD: ${{{{ matrix.shard }}}}/{shard_count}", shard_job)
                self.assertIn(f"name: runcmake-{os_name}-shard-${{{{ matrix.shard }}}}", shard_job)
                merge_job = self.jobs[f"runcmake-{os_name}"]
                self.assertIn(f"needs: runcmake-{os_name}-shards", merge_job)
                self.assertIn("--merge", merge_job)
                self.assertIn(f"--expected-shards {shard_count}", merge_job)
                self.assertIn("--min-pass-rate 99.0", merge_job)
                self.assertEqual(self.uploads[artifact][0], f"runcmake-{os_name}")
        self.assertIn("ccmake", ECOSYSTEM_YML.read_text(encoding="utf-8"))

    def test_ecosystem_builds_and_consumes_release_binaries(self) -> None:
        linux_build = self.jobs["build-release-linux"]
        macos_build = self.jobs["build-release-macos"]
        windows_build = self.jobs["build-release-windows"]
        self.assertIn("RCMAKE_STAGE_PROFILE=release scripts/stage.sh", linux_build)
        self.assertIn("*build_release_posix", macos_build)
        self.assertIn(
            "cargo build --locked --release -p rcmake-cli --bin rcmake -p rcmake-shim --bin rcmake-shim",
            windows_build,
        )
        self.assertIn("rcmake-lsp", windows_build)
        self.assertEqual(self.uploads["rcmake-release-ubuntu-24.04"][0], "build-release-linux")
        self.assertEqual(self.uploads["rcmake-release-macos-15"][0], "build-release-macos")
        self.assertEqual(self.uploads["rcmake-release-windows-2025"][0], "build-release-windows")
        workflow_text = ECOSYSTEM_YML.read_text(encoding="utf-8")
        self.assertNotIn("rcmake-ci-", workflow_text)
        self.assertIn("name: rcmake-release-ubuntu-24.04", workflow_text)
        self.assertIn("needs: build-release-linux", self.jobs["runcmake-linux-shards"])
        self.assertIn("needs: build-release-macos", self.jobs["runcmake-macos-shards"])
        self.assertIn("needs: build-release-windows", self.jobs["runcmake-windows-shards"])
        self.assertIn("for tool in cmake ctest cpack ccmake rcmake-lsp; do", self.jobs["runcmake-linux-shards"])
        self.assertIn("CI_BINARY: rcmake-release-ubuntu-24.04", self.jobs["runcmake-linux-shards"])
        self.assertIn("CI_BINARY: rcmake-release-macos-15", self.jobs["runcmake-macos-shards"])
        self.assertIn("CI_BINARY: rcmake-release-windows-2025", self.jobs["runcmake-windows-shards"])


if __name__ == "__main__":
    unittest.main()

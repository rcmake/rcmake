#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests for unseen_eval capture, comparison, classification, and reports."""

from __future__ import annotations

from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

CORPUS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(CORPUS_DIR))

import unseen_eval


def _write_json(path: Path, payload: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


class UnseenEvalCaptureL1Test(unittest.TestCase):
    def _seed_build(self, root: Path, *, shared_shim: bool = False) -> tuple[Path, Path, dict[str, Path]]:
        source = root / "src"
        build = root / "build"
        tools = root / "tools"
        source.mkdir(parents=True)
        build.mkdir(parents=True)
        tools.mkdir(parents=True)

        cmake_bin = tools / "cmake"
        cpack_bin = cmake_bin if shared_shim else tools / "cpack"
        ctest_bin = cmake_bin if shared_shim else tools / "ctest"
        ccmake_bin = cmake_bin if shared_shim else tools / "ccmake"
        modules_dir = root / "share" / "cmake"
        modules_dir.mkdir(parents=True)

        (build / "CMakeCache.txt").write_text(
            f"CMAKE_COMMAND:INTERNAL={cmake_bin}\n"
            f"CMAKE_CPACK_COMMAND:INTERNAL={cpack_bin}\n"
            f"CMAKE_CTEST_COMMAND:INTERNAL={ctest_bin}\n"
            f"CMAKE_EDIT_COMMAND:INTERNAL={ccmake_bin}\n"
            f"CMAKE_ROOT:INTERNAL={modules_dir}\n",
            encoding="utf-8",
        )
        (build / "build.ninja").write_text(
            "rule CUSTOM_COMMAND\n  command = $COMMAND\n"
            f"build CMakeFiles/edit_cache.util: CUSTOM_COMMAND\n"
            f"  COMMAND = {ccmake_bin} -S{source} -B{build}\n",
            encoding="utf-8",
        )

        reply = build / ".cmake" / "api" / "v1" / "reply"
        _write_json(
            reply / "index-2026.json",
            {"objects": [{"kind": "codemodel", "jsonFile": "codemodel-v2-abc.json"}]},
        )
        _write_json(
            reply / "target-check-abc.json",
            {
                "id": "check::@root",
                "name": "check",
                "dependencies": [
                    {"id": "test_z::@root"},
                    {"id": "test_a::@root"},
                ],
            },
        )
        _write_json(
            reply / "codemodel-v2-abc.json",
            {
                "configurations": [
                    {
                        "name": "",
                        "targets": [
                            {
                                "id": "check::@root",
                                "name": "check",
                                "jsonFile": "target-check-abc.json",
                            }
                        ],
                    }
                ]
            },
        )
        tool_paths = {
            "cmake": cmake_bin,
            "cpack": cpack_bin,
            "ctest": ctest_bin,
            "ccmake": ccmake_bin,
        }
        return source, build, tool_paths

    def test_maps_cmake_edit_command_to_ccmake_and_sorts_dependencies(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            source, build, tool_paths = self._seed_build(Path(tmp), shared_shim=False)
            artifacts, errors, _ = unseen_eval.capture_l1(
                build, source, tool_paths, {"returncode": 0, "stderr": ""}
            )
            self.assertEqual(errors, {})
            self.assertEqual(artifacts["cache"]["CMAKE_EDIT_COMMAND:INTERNAL"], "<ccmake>")
            self.assertEqual(artifacts["cache"]["CMAKE_COMMAND:INTERNAL"], "<cmake>")
            self.assertEqual(artifacts["cache"]["CMAKE_CTEST_COMMAND:INTERNAL"], "<ctest>")
            self.assertEqual(artifacts["cache"]["CMAKE_CPACK_COMMAND:INTERNAL"], "<cpack>")
            edit_edge = next(
                row
                for row in artifacts["ninja"]
                if row["outputs"] == ["<build>/CMakeFiles/edit_cache.util"]
            )
            self.assertEqual(edit_edge["command"], "<ccmake> -S<source> -B<build>")
            deps = artifacts["codemodel"]["configurations"][0]["targets"][0]["jsonFile"]["dependencies"]
            self.assertEqual([d["id"] for d in deps], ["test_a::@root", "test_z::@root"])

    def test_cmake_label_wins_when_all_shims_share_one_binary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            source, build, tool_paths = self._seed_build(Path(tmp), shared_shim=True)
            artifacts, errors, _ = unseen_eval.capture_l1(
                build, source, tool_paths, {"returncode": 0, "stderr": ""}
            )
            self.assertEqual(errors, {})
            self.assertEqual(artifacts["cache"]["CMAKE_COMMAND:INTERNAL"], "<cmake>")
            self.assertEqual(artifacts["cache"]["CMAKE_EDIT_COMMAND:INTERNAL"], "<ccmake>")
            edit_edge = next(
                row
                for row in artifacts["ninja"]
                if row["outputs"] == ["<build>/CMakeFiles/edit_cache.util"]
            )
            self.assertEqual(edit_edge["command"], "<cmake> -S<source> -B<build>")


# One program acts as cmake, ctest, and ninja. A JSON plan per lane sets its behavior.
FAKE_TOOL = r"""
import json, os, sys
from pathlib import Path

name, args = Path(sys.argv[0]).name, sys.argv[1:]
plan = json.loads(Path(os.environ["FAKE_PLAN"]).read_text())
calls = Path(os.environ["FAKE_PLAN"] + ".calls")
step = {"ninja": "dry_run", "ctest": "ctest"}.get(name) or {
    "-S": "configure", "--build": "build", "--install": "install"}[args[0]]
dirty = step == "configure" and Path(args[1], "generated.txt").exists()
with calls.open("a") as stream:
    stream.write(json.dumps({"step": step, "args": args, "dirty": dirty}) + "\n")
count = sum(json.loads(line)["step"] == step for line in calls.read_text().splitlines())


def write(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)


if step == "configure":
    source, build = Path(args[1]), Path(args[3])
    write(source / "generated.txt", "in-source output")
    write(source / "CMakeLists.txt", "changed by configure")
    sys.stderr.write(plan.get("stderr", ""))
    if plan.get("configure_exit"):
        sys.exit(plan["configure_exit"])
    suffix = str(count) if plan.get("random_target") else ""
    target = plan.get("target", "app") + suffix
    if not plan.get("no_cache"):
        write(build / "CMakeCache.txt", "VALUE:STRING=" + plan.get("cache", "same") + "\n")
    reply = build / ".cmake/api/v1/reply"
    write(reply / "index-1.json",
          json.dumps({"objects": [{"kind": "codemodel", "jsonFile": "model.json"}]}))
    write(reply / "model.json", json.dumps(
        {"configurations": [{"name": "", "targets": [], "directory": target}]}))
    if args[5] == "Ninja":
        write(build / "build.ninja",
              "rule r\n  command = cc $out\nbuild " + target + ": r\n")
    if not plan.get("no_install_script"):
        write(build / "cmake_install.cmake", "")
elif step == "dry_run":
    print("[1/1] cc app")
elif step == "ctest":
    report = Path(args[args.index("--output-junit") + 1])
    cases = "".join(
        '<testcase name="%s" status="%s" time="%d">%s</testcase>'
        % (test, status, os.getpid(), "<failure/>" if status == "fail" else "")
        for test, status in plan.get("tests", [["unit", "run"]]))
    write(report, "<testsuite>" + cases + "</testsuite>")
elif step == "install":
    prefix = Path(args[args.index("--prefix") + 1])
    for file in plan.get("files", ["bin/app"]):
        write(prefix / file, str(os.getpid()))
sys.exit(plan.get(step + "_exit", 0))
"""


def _options(*extra: str):
    return unseen_eval.parse_args(
        ["--stage", "stage", "--oracle", "cmake", "--out-json", "a.json", "--out-md", "a.md", *extra]
    )[1]


@unittest.skipIf(os.name == "nt", "The fake tools need POSIX executable scripts.")
class UnseenEvalEvaluateTest(unittest.TestCase):
    """Run evaluate() on a real Git checkout with controlled tool behavior."""

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        origin = self.root / "origin"
        origin.mkdir()
        (origin / "CMakeLists.txt").write_text("project(p)\n", encoding="utf-8")
        git = ["git", "-C", str(origin), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
               "-c", "commit.gpgsign=false", "-c", "core.hooksPath=" + os.devnull]
        for command in (["init", "--quiet"], ["add", "."], ["commit", "--quiet", "-m", "one"]):
            subprocess.run([*git, *command], check=True, capture_output=True)
        commit = subprocess.run([*git, "rev-parse", "HEAD"], check=True, capture_output=True,
                                text=True).stdout.strip()
        self.project = {"name": "fixture/project", "split": "dev", "url": str(origin),
                        "commit": commit}
        self.runs = 0

    def _evaluate(self, oracle: dict, wefti: dict, *options: str):
        self.runs += 1
        root = self.root / f"run-{self.runs}"
        envs, tool_paths, plans = [], [], []
        for lane, plan in (("oracle", oracle), ("wefti", wefti)):
            bin_dir = root / "tools" / lane
            bin_dir.mkdir(parents=True)
            for tool in ("cmake", "ctest", "cpack", "ninja"):
                (bin_dir / tool).write_text(f"#!{sys.executable}\n{FAKE_TOOL}", encoding="utf-8")
                (bin_dir / tool).chmod(0o755)
            plans.append(root / f"{lane}.json")
            _write_json(plans[-1], plan)
            envs.append({**os.environ, "FAKE_PLAN": str(plans[-1]),
                         "PATH": os.pathsep.join((str(bin_dir), os.environ["PATH"]))})
            tool_paths.append({name: bin_dir / name for name in ("cmake", "ctest", "cpack")})
        work = root / "work"
        work.mkdir()
        result = unseen_eval.evaluate(self.project, work, _options(*options), envs, tool_paths)
        calls = []
        for plan_path in plans:
            record = Path(f"{plan_path}.calls")
            lines = record.read_text(encoding="utf-8").splitlines() if record.exists() else []
            calls.append([json.loads(line) for line in lines])
        return result, calls[0], calls[1]

    @staticmethod
    def _steps(calls: list) -> list[str]:
        return [call["step"] for call in calls]

    def test_l3_passes_when_only_times_and_contents_differ(self) -> None:
        result, oracle, wefti = self._evaluate({}, {}, "--level", "L3")
        self.assertEqual(result["levels"], {"L1": "pass", "L2": "pass", "L3": "pass"}, result)
        self.assertTrue(result["configure_usable"])
        self.assertNotIn("failure_category", result)
        expected = ["configure", "dry_run", "build", "ctest", "install"]
        self.assertEqual(self._steps(oracle), expected)
        self.assertEqual(self._steps(wefti), expected)
        commands = {call["step"]: call["args"] for call in wefti}
        self.assertEqual(commands["build"], ["--build", "build", "--parallel", "2"])
        self.assertIn("--no-tests=ignore", commands["ctest"])
        self.assertTrue(commands["ctest"][commands["ctest"].index("--output-junit") + 1]
                        .endswith("run/l3.xml"))
        self.assertNotIn("-C", commands["ctest"])
        self.assertTrue(commands["install"][-1].endswith("run/install"))

    def test_l3_names_the_first_step_that_differs(self) -> None:
        cases = (
            ({"build_exit": 1}, "build", "build"),
            ({"tests": [["unit", "fail"]]}, "ctest", "ctest"),
            ({"tests": []}, "ctest", "ctest"),
            ({"ctest_exit": 8, "stderr": ""}, "ctest", "ctest"),
            ({"files": ["bin/app", "include/extra.h"]}, "install", "install"),
            ({"install_exit": 1}, "install", "install"),
            ({"no_install_script": True}, "install", "install"),
        )
        for plan, step, category in cases:
            with self.subTest(plan=plan):
                result, _, _ = self._evaluate({}, plan, "--level", "L3")
                self.assertEqual(result["levels"]["L3"], "fail", result)
                self.assertEqual(result["l3_differences"], [step])
                self.assertEqual(result["failure_category"], category)

    def test_l3_skips_install_when_neither_lane_has_an_install_script(self) -> None:
        plan = {"no_install_script": True}
        result, _, wefti = self._evaluate(plan, plan, "--level", "L3")
        self.assertEqual(result["levels"]["L3"], "pass", result)
        self.assertNotIn("install", self._steps(wefti))

    def test_l3_oracle_failure_is_oracle_red_and_skips_wefti(self) -> None:
        for step in ("build", "ctest", "install"):
            with self.subTest(step=step):
                result, _, wefti = self._evaluate({f"{step}_exit": 1}, {}, "--level", "L3")
                self.assertEqual(result["levels"]["L3"], "oracle-red", result)
                self.assertEqual(result["failure_category"], "oracle-red")
                self.assertNotIn("build", self._steps(wefti))

    def test_nondeterministic_oracle_is_unstable_and_repeats_on_clean_source(self) -> None:
        plan = {"random_target": True}
        # The two lanes have separate counters. Give wefti a different target name.
        result, oracle, _ = self._evaluate(plan, {**plan, "target": "other"})
        self.assertEqual(result["levels"], {"L1": "oracle-unstable"}, result)
        self.assertEqual(result["failure_category"], "oracle-unstable")
        self.assertEqual(result["l1_differences"], ["codemodel", "ninja"])
        self.assertEqual(self._steps(oracle), ["configure", "configure"])
        self.assertEqual([call["dirty"] for call in oracle], [False, False])
        self.assertEqual(oracle[0]["args"], oracle[1]["args"])

    def test_stable_difference_stays_a_failure(self) -> None:
        for oracle_plan, wefti_plan in (
            ({}, {"target": "other"}),
            # The oracle is unstable, but the cache difference is stable.
            ({"random_target": True}, {"target": "other", "cache": "wrong"}),
        ):
            with self.subTest(wefti=wefti_plan):
                result, oracle, _ = self._evaluate(oracle_plan, wefti_plan)
                self.assertEqual(result["levels"], {"L1": "fail"}, result)
                self.assertEqual(result["failure_category"], "generator")
                self.assertEqual(self._steps(oracle), ["configure", "configure"])

    def test_oracle_runs_once_unless_comparable_artifacts_differ(self) -> None:
        for wefti_plan in ({}, {"stderr": "other"}, {"configure_exit": 1}, {"no_cache": True}):
            with self.subTest(wefti=wefti_plan):
                _, oracle, _ = self._evaluate({}, wefti_plan)
                self.assertEqual(self._steps(oracle), ["configure"])

    def test_matching_stderr_is_classified_by_artifact(self) -> None:
        warning = "CMake Warning (CMP0167): Could not find generator expression\n"
        for plan, category, usable in (({"cache": "wrong"}, "configure", True),
                                       ({"target": "other"}, "generator", True),
                                       ({"target": "other", "cache": "wrong"}, "generator", True),
                                       ({"no_cache": True}, "configure", False)):
            with self.subTest(plan=plan):
                result, _, _ = self._evaluate({"stderr": warning}, {"stderr": warning, **plan})
                self.assertEqual(result["failure_category"], category, result)
                self.assertNotIn("stderr", result["l1_differences"])
                self.assertEqual(result["configure_usable"], usable)

    def test_different_stderr_or_failed_configure_uses_diagnostics(self) -> None:
        message = "CMake Warning: Could not find thing\n"
        result, _, _ = self._evaluate({}, {"stderr": message, "target": "other"})
        self.assertEqual(result["failure_category"], "find-module", result)
        result, _, _ = self._evaluate({}, {"stderr": message, "configure_exit": 1})
        self.assertEqual(result["failure_category"], "find-module", result)
        self.assertFalse(result["configure_usable"])

    def test_oracle_configure_failure_has_no_usability_field(self) -> None:
        result, _, wefti = self._evaluate({"configure_exit": 1}, {})
        self.assertEqual(result["levels"], {"L1": "oracle-red"})
        self.assertNotIn("configure_usable", result)
        self.assertEqual(wefti, [])

    def test_multi_config_generators_pass_configuration_and_skip_ninja_steps(self) -> None:
        for generator, extra, platform in (
            ("Xcode", [], []),
            ("Visual Studio 17 2022", ["--arch", "ARM64"], ["-A", "ARM64"]),
            ("Visual Studio 18 2026", [], []),
        ):
            with self.subTest(generator=generator):
                result, _, wefti = self._evaluate(
                    {}, {}, "--level", "L3", "--generator", generator, "--config", "Release", *extra
                )
                self.assertEqual(result["levels"], {"L1": "pass", "L3": "pass"}, result)
                commands = {call["step"]: call["args"] for call in wefti}
                self.assertNotIn("dry_run", commands)
                self.assertEqual(commands["configure"][4:], ["-G", generator, *platform])
                self.assertEqual(commands["build"][-2:], ["--config", "Release"])
                self.assertEqual(commands["install"][-2:], ["--config", "Release"])
                self.assertEqual(commands["ctest"][commands["ctest"].index("-C") + 1], "Release")

    def test_dev_l1_failure_samples_changed_keys_paths_lines_and_stderr(self) -> None:
        plan = {"cache": "wrong", "target": "other", "stderr": "CMake Warning: extra\n"}
        result, _, _ = self._evaluate({}, plan)
        self.assertEqual(result["l1_differences"], ["cache", "codemodel", "ninja", "stderr"])
        self.assertEqual(result["l1_diff_sample"], {
            "cache": {"only_oracle": [], "only_wefti": [],
                      "changed": [{"key": "VALUE:STRING", "oracle": "same", "wefti": "wrong"}]},
            "codemodel": [{"path": "$.configurations[0].directory",
                           "oracle": '"app"', "wefti": '"other"'}],
            "ninja": {"only_oracle": ["<build>/app command: cc app"],
                      "only_wefti": ["<build>/other command: cc other"]},
            "stderr": {"oracle": "", "wefti": "CMake Warning: extra"},
        })

    def test_dev_l3_install_failure_samples_installed_paths(self) -> None:
        result, _, _ = self._evaluate({}, {"files": ["bin/other"]}, "--level", "L3")
        self.assertEqual(result["l3_diff_sample"],
                         {"only_oracle": ["bin/app"], "only_wefti": ["bin/other"], "changed": []})
        # A failed install command has no tree to compare.
        result, _, _ = self._evaluate({}, {"install_exit": 1}, "--level", "L3")
        self.assertEqual(result["l3_differences"], ["install"])
        self.assertNotIn("l3_diff_sample", result)

    def test_holdout_records_have_samples_only_with_holdout_details(self) -> None:
        self.project["split"] = "holdout"
        for plan, level, key in (({"cache": "wrong"}, "L1", "l1_diff_sample"),
                                 ({"files": ["bin/other"]}, "L3", "l3_diff_sample")):
            with self.subTest(key=key):
                sealed, _, _ = self._evaluate({}, plan, "--level", level)
                self.assertEqual(sealed["levels"][level], "fail", sealed)
                self.assertNotIn("l1_diff_sample", sealed)
                self.assertNotIn("l3_diff_sample", sealed)
                shown, _, _ = self._evaluate({}, plan, "--level", level, "--show-holdout-details")
                self.assertIn(key, shown)

    def test_clone_failures_separate_timeouts_from_source_errors(self) -> None:
        for error, expected in (("Command timed out after 240 seconds.", "clone-timeout"),
                                (None, "source")):
            def fake_run(command, cwd, timeout, env, error=error):
                self.assertEqual(timeout, 240)
                return {"returncode": -9 if error else 128, "error": error, "stdout": "",
                        "stderr": "fatal: could not find remote ref"}

            with self.subTest(expected=expected), mock.patch.object(
                    unseen_eval, "run_command", fake_run):
                result, _, _ = self._evaluate({}, {})
                self.assertEqual(result["failure_category"], expected)
                self.assertEqual(result["levels"], {})


class UnseenEvalOptionsAndReportTest(unittest.TestCase):
    def test_option_defaults_and_rejected_combinations(self) -> None:
        defaults = _options()
        self.assertEqual((defaults.generator, defaults.config, defaults.arch), ("Ninja", "Debug", None))
        self.assertEqual(defaults.clone_timeout, 240)
        self.assertEqual(_options("--timeout", "600").clone_timeout, 600)
        self.assertEqual(_options("--clone-timeout", "30").clone_timeout, 30)
        for options in (["--arch", "x64"], ["--generator", "Xcode", "--arch", "arm64"],
                        ["--generator", "Xcode", "--level", "L2"], ["--clone-timeout", "0"],
                        ["--generator", "Unix Makefiles"]):
            with self.subTest(options=options), redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit):
                    _options(*options)

    def test_summary_reports_usability_and_excludes_unstable_projects(self) -> None:
        results = [
            {"levels": {"L1": "pass"}, "configure_usable": True},
            {"levels": {"L1": "fail"}, "configure_usable": True, "failure_category": "generator"},
            {"levels": {"L1": "fail"}, "configure_usable": False, "failure_category": "configure"},
            {"levels": {"L1": "oracle-unstable"}, "configure_usable": True,
             "failure_category": "oracle-unstable"},
            {"levels": {"L1": "oracle-red"}, "failure_category": "oracle-red"},
            {"levels": {}, "failure_category": "clone-timeout"},
        ]
        data = unseen_eval.summary(results, "L1")
        self.assertEqual(data["configure_usability"], {"passed": 3, "eligible": 4, "rate": 0.75})
        self.assertEqual(data["pass_rates"]["L1"], {"passed": 1, "eligible": 3, "rate": 1 / 3})
        self.assertEqual(data["failure_categories"]["oracle-unstable"], 1)
        text = unseen_eval.markdown({"dev": data})
        self.assertIn("Configure usability: 3 of 4 oracle-green projects (75.0%).", text)
        self.assertIn("| L1 | 1 | 3 | 33.3% |", text)
        empty = unseen_eval.markdown({"dev": unseen_eval.summary([], "L1")})
        self.assertIn("Configure usability: 0 of 0 oracle-green projects (—).", empty)

    def test_holdout_report_keeps_usability_without_project_details(self) -> None:
        secret = "sealed-org/sealed-project"
        project = {"name": secret, "split": "holdout"}
        result = {"name": secret, "split": "holdout", "levels": {"L1": "fail"},
                  "configure_usable": True, "failure_category": "generator",
                  "l1_differences": ["ninja"], "commands": {"detail": secret}}
        with tempfile.TemporaryDirectory() as tmp:
            out_json, out_md = Path(tmp) / "r.json", Path(tmp) / "r.md"
            argv = ["unseen_eval.py", "--split", "holdout", "--stage", "s", "--oracle", "o",
                    "--out-json", str(out_json), "--out-md", str(out_md)]
            output = io.StringIO()
            with mock.patch.object(sys, "argv", argv), redirect_stdout(output), \
                    mock.patch.object(unseen_eval, "select_projects", return_value=[project]), \
                    mock.patch.object(unseen_eval, "setup_paths", return_value=([], [])), \
                    mock.patch.object(unseen_eval, "evaluate", return_value=result):
                unseen_eval.main()
            written = out_json.read_text(encoding="utf-8") + out_md.read_text(encoding="utf-8")
            self.assertNotIn(secret, written + output.getvalue())
            report = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(report["holdout"]["configure_usability"]["passed"], 1)

    def test_new_failure_categories_pass_holdout_leak_check(self) -> None:
        import verify_release_receipts  # noqa: E402
        payload = {
            "holdout": {
                "pass_rates": {"L1": {"passed": 1, "eligible": 2, "rate": 0.5}},
                "failure_categories": {
                    "clone-timeout": 1,
                    "oracle-unstable": 1,
                    "ctest": 1,
                    "install": 1,
                },
            }
        }
        self.assertEqual(verify_release_receipts.find_holdout_leaks(payload), [])

    def test_capture_install_tree_records_symlink_targets_and_exec_bits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prefix = root / "install"
            (prefix / "bin").mkdir(parents=True)
            app = prefix / "bin" / "app"
            app.write_text("#!/bin/sh\n", encoding="utf-8")
            app.chmod(0o755)
            data = prefix / "bin" / "data.txt"
            data.write_text("hi\n", encoding="utf-8")
            data.chmod(0o644)
            link = prefix / "bin" / "app-link"
            link.symlink_to("app")
            norm = unseen_eval.Normalizer(root / "build", root / "src", {})
            tree = {entry["path"]: entry for entry in unseen_eval.capture_install_tree(prefix, norm)}
            self.assertEqual(tree["bin/app-link"]["target"], "app")
            if os.name != "nt":
                self.assertTrue(tree["bin/app"]["executable"])
                self.assertFalse(tree["bin/data.txt"]["executable"])

    def test_capture_l1_masks_xcode_random_project_guid_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            build, src = root / "build", root / "src"
            build.mkdir()
            src.mkdir()
            (build / "CMakeCache.txt").write_text(
                "PROJECT_demo_GUID_CMAKE:INTERNAL=0123456789ABCDEF01234567\n"
                "app_GUID_CMAKE:INTERNAL=FEDCBA9876543210FEDCBA98\n"
                "PROJECT_bad_GUID_CMAKE:INTERNAL=not-a-guid\n",
                encoding="utf-8",
            )
            artifacts, _, _ = unseen_eval.capture_l1(
                build, src, {}, {"returncode": 0, "stderr": ""}, generator="Xcode",
            )
            cache = artifacts["cache"]
            self.assertEqual(cache["PROJECT_demo_GUID_CMAKE:INTERNAL"], "<xcode-project-guid>")
            self.assertEqual(cache["app_GUID_CMAKE:INTERNAL"], "FEDCBA9876543210FEDCBA98")
            self.assertEqual(cache["PROJECT_bad_GUID_CMAKE:INTERNAL"], "not-a-guid")

    def test_capture_l1_masks_xcodebuild_result_bundle_metadata_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            build, src = root / "build", root / "src"
            build.mkdir()
            src.mkdir()
            (build / "CMakeCache.txt").write_text("", encoding="utf-8")
            run_a = (
                "2026-12-03 23:41:05.915 xcodebuild[45495:108114743] Writing error result bundle to "
                "/var/folders/cp/abc/T/ResultBundle_2026-03-12_11-41-0005\u202fPM.xcresult\n"
                'xcodebuild: error: SDK "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk" cannot be located.\n'
            )
            run_b = (
                "2026-12-04 01:02:30.107 xcodebuild[24242:109284090] Writing error result bundle to "
                "/var/folders/cp/abc/T/ResultBundle_2026-04-12_1-02-0030\u202fAM.xcresult\n"
                'xcodebuild: error: SDK "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk" cannot be located.\n'
            )
            other_sdk = run_b.replace("MacOSX.sdk", "iPhoneOS.sdk")
            art_a, _, _ = unseen_eval.capture_l1(build, src, {}, {"returncode": 0, "stderr": run_a})
            art_b, _, _ = unseen_eval.capture_l1(build, src, {}, {"returncode": 0, "stderr": run_b})
            art_c, _, _ = unseen_eval.capture_l1(build, src, {}, {"returncode": 0, "stderr": other_sdk})
            self.assertEqual(art_a["stderr"], art_b["stderr"])
            self.assertIn(
                'xcodebuild: error: SDK "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk" cannot be located.',
                art_a["stderr"],
            )
            self.assertNotEqual(art_a["stderr"], art_c["stderr"])


class UnseenEvalDiffSampleTest(unittest.TestCase):
    """Check the sample limits. These tests also run on Windows."""

    def test_cache_sample_keeps_the_first_twelve_keys_in_order(self) -> None:
        oracle = {f"K{index:02}": "a" for index in range(20)}
        wefti = {**oracle, "K00": "b", "NEW": "n"}
        del wefti["K01"]
        wefti.update({f"K{index:02}": "b" for index in range(2, 20)})
        sample = unseen_eval.l1_diff_sample(["cache"], {"cache": oracle}, {"cache": wefti})["cache"]
        self.assertEqual(sample["only_oracle"], ["K01"])
        self.assertEqual(sample["only_wefti"], [])
        self.assertEqual([entry["key"] for entry in sample["changed"]],
                         ["K00", *(f"K{index:02}" for index in range(2, 12))])

    def test_codemodel_sample_reports_absent_paths_and_stops_at_twelve(self) -> None:
        sample = unseen_eval.json_sample({"a": [1], "b": {"c": None}}, {"a": [1, 2], "b": {}})
        self.assertEqual(sample, [{"path": "$.a[1]", "oracle": None, "wefti": "2"},
                                  {"path": "$.b.c", "oracle": "null", "wefti": None}])
        self.assertEqual(len(unseen_eval.json_sample(list(range(30)), [-1] * 30)), 12)

    def test_previews_show_a_difference_that_follows_a_long_common_prefix(self) -> None:
        before, after = unseen_eval.previews("p" * 500 + "oracle", "p" * 500 + "wefti")
        self.assertIn("oracle", before)
        self.assertIn("wefti", after)
        self.assertLessEqual(max(len(before), len(after)), 160)
        self.assertEqual(unseen_eval.previews("a" * 200, "b" * 200), ("a" * 160, "b" * 160))

    def test_ninja_sample_is_bounded_and_names_the_differing_field(self) -> None:
        def rows(flag):
            return [{"outputs": [f"<build>/{index:02}.o"], "implicit_outputs": [],
                     "command": "cc " + "-I/long " * 40 + flag, "inputs": ["a.c"]}
                    for index in range(20)]

        sample = unseen_eval.ninja_sample(rows("-O1"), rows("-O2"))
        for side, flag in (("only_oracle", "-O1"), ("only_wefti", "-O2")):
            self.assertEqual(len(sample[side]), 8)
            for index, line in enumerate(sample[side]):
                self.assertTrue(line.startswith(f"<build>/{index:02}.o command: "), line)
                self.assertTrue(line.endswith(flag), line)
                self.assertLessEqual(len(line), 160)

    def test_install_sample_reports_changed_entry_attributes(self) -> None:
        sample = unseen_eval.install_sample(
            [{"path": "bin/app", "type": "file", "executable": True}],
            [{"path": "bin/app", "type": "file", "executable": False}])
        self.assertEqual(sample["changed"], [{
            "path": "bin/app", "oracle": '{"executable": true, "type": "file"}',
            "wefti": '{"executable": false, "type": "file"}'}])


L3_MANIFEST = CORPUS_DIR.parents[1] / "conformance/corpus/l3_generators.toml"
ECOSYSTEM_WORKFLOW = CORPUS_DIR.parents[1] / ".github/workflows/ecosystem.yml"
L3_JOBS = {"l3-ninja": "Ninja", "l3-xcode": "Xcode", "l3-vs": "Visual Studio 17 2022"}


def _workflow_job(text: str, job: str) -> str:
    """Return the text of one top-level workflow job."""
    match = re.search(rf"^  {re.escape(job)}:\n((?:(?:    .*)?\n)*)", text, re.MULTILINE)
    if match is None:
        raise AssertionError(f"The workflow has no {job} job.")
    return match[1]


class L3GeneratorsManifestTest(unittest.TestCase):
    """Check the L3 generator manifest with the evaluator's own loader."""

    def _projects(self) -> list[dict]:
        args = _options("--manifest", str(L3_MANIFEST), "--split", "dev", "--level", "L3")
        return unseen_eval.select_projects(args)

    def test_loader_accepts_ten_unique_pinned_dev_projects(self) -> None:
        projects = self._projects()
        self.assertEqual(len(projects), 10)
        names = [project["name"].lower() for project in projects]
        self.assertEqual(len(set(names)), len(names))
        for project in projects:
            with self.subTest(project=project["name"]):
                self.assertEqual(project["split"], "dev")
                self.assertRegex(project["commit"], r"\A[0-9a-f]{40}\Z")
                self.assertEqual(project["url"], f'https://github.com/{project["name"]}')
        args = _options("--manifest", str(L3_MANIFEST), "--split", "holdout")
        self.assertEqual(unseen_eval.select_projects(args), [])

    def test_xcode_set_excludes_fmt(self) -> None:
        # CMake 4.5.1 with Xcode fails the fmt module test, and the Xcode lane reads this manifest.
        repos = {project["name"].lower() for project in self._projects()}
        self.assertNotIn("fmtlib/fmt", repos)

    def test_projects_never_enter_the_unseen_pool(self) -> None:
        # A repository in the pool exclusions cannot be selected into the unseen holdout split.
        from unseen_pool import exclusions

        _, excluded_repos = exclusions()
        for project in self._projects():
            with self.subTest(project=project["name"]):
                self.assertIn(project["name"].lower(), excluded_repos)


class L3GeneratorsWorkflowTest(unittest.TestCase):
    """Check that the ecosystem L3 jobs give the evaluator valid options."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.text = ECOSYSTEM_WORKFLOW.read_text(encoding="utf-8")

    def test_dispatch_lanes_and_matrix_select_the_l3_jobs(self) -> None:
        options = re.search(r"^        options: \[(.*)\]$", self.text, re.MULTILINE)
        self.assertIsNotNone(options)
        lanes = {lane.strip() for lane in options[1].split(",")}
        self.assertLessEqual({"l3-generators", *L3_JOBS}, lanes)
        expected_os = {"l3-ninja": "ubuntu-24.04", "l3-xcode": "macos-15", "l3-vs": "windows-2025"}
        for job, os_name in expected_os.items():
            with self.subTest(job=job):
                self.assertIn(f'"{job}": ["{os_name}"],', self.text)
                body = _workflow_job(self.text, job)
                self.assertIn(f"runs-on: {os_name}", body)
                self.assertIn(f"inputs.lane == '{job}'", body)
                self.assertIn("inputs.lane == 'l3-generators'", body)
                self.assertIn("inputs.lane == 'all'", body)
        self.assertIn('"l3-generators": ["ubuntu-24.04", "macos-15", "windows-2025"],', self.text)

    def test_jobs_need_existing_jobs(self) -> None:
        jobs = set(re.findall(r"^  ([A-Za-z0-9_-]+):$", self.text, re.MULTILINE))
        for job in L3_JOBS:
            with self.subTest(job=job):
                needs = re.search(r"^    needs: \[(.*)\]$", _workflow_job(self.text, job), re.MULTILINE)
                self.assertIsNotNone(needs)
                self.assertLessEqual({need.strip() for need in needs[1].split(",")}, jobs)

    def test_macos_and_windows_steps_do_not_call_gnu_timeout(self) -> None:
        # macOS has no GNU timeout. On Windows, timeout can resolve to the System32 pause command.
        anchors = {
            match[1]: match[2]
            for match in re.finditer(r"^      - &(\w+)\n((?:(?:        .*)?\n)*)", self.text, re.MULTILINE)
        }
        gnu_timeout = re.compile(r"^\s*(?:[^#\n]*[\s;&|(])?timeout\s+(?:--?\S+\s+)*[\d\"$]", re.MULTILINE)
        for job in ("l3-xcode", "l3-vs"):
            body = _workflow_job(self.text, job)
            steps = [body, *(anchors[name] for name in re.findall(r"^      - \*(\w+)$", body, re.MULTILINE))]
            with self.subTest(job=job):
                self.assertIn("      - *l3_stage\n", body)
                for step in steps:
                    self.assertIsNone(gnu_timeout.search(step), step)

    @unittest.skipIf(shutil.which("bash") is None, "The workflow step needs Bash.")
    def test_run_step_options_parse_for_each_generator(self) -> None:
        self.assertIn("--manifest conformance/corpus/l3_generators.toml --split dev", self.text)
        start = self.text.index('          options=(--generator "$L3_GENERATOR")')
        end = self.text.index("          esac\n", start) + len("          esac\n")
        script = textwrap.dedent(self.text[start:end]) + 'printf "%s\\n" "${options[@]}"\n'
        for job, generator in L3_JOBS.items():
            with self.subTest(job=job):
                self.assertIn(f"L3_GENERATOR: {generator}\n", _workflow_job(self.text, job))
                result = subprocess.run(["bash", "-c", script], env={**os.environ, "L3_GENERATOR": generator},
                                        capture_output=True, text=True, check=True, timeout=30)
                args = _options("--manifest", str(L3_MANIFEST), "--level", "L3",
                                *result.stdout.splitlines())
                self.assertEqual(args.generator, generator)
                self.assertEqual(args.config, "Debug")
                self.assertEqual(args.arch, "x64" if generator.startswith("Visual Studio") else None)


if __name__ == "__main__":
    unittest.main()

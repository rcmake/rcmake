#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Unit tests for tools/measure/bench_alternatives.py."""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import bench_alternatives as bench  # noqa: E402

PROJECT = bench.build_project(24, chain_length=10)


def all_text(files: dict[str, str]) -> str:
    return "\n".join(files.values())


class ProjectModelTests(unittest.TestCase):
    def test_counts_and_dependency_order(self) -> None:
        for total in (2, 3, 12, 100, 500):
            project = bench.build_project(total)
            self.assertEqual(len(project.targets), total)
            self.assertEqual(len(project.libraries), total - 1)
            seen: set[str] = set()
            for target in project.targets:
                self.assertTrue(set(target.deps) <= seen, f"{target.name} is before a dependency")
                seen.add(target.name)

    def test_executable_reaches_every_library(self) -> None:
        for total in (2, 12, 100):
            project = bench.build_project(total)
            reached = {target.name for target in project.closure(project.executable)}
            self.assertEqual(reached, {target.name for target in project.libraries})

    def test_chain_depth_is_bounded(self) -> None:
        project = bench.build_project(500)
        self.assertLessEqual(max(len(project.closure(lib)) for lib in project.libraries), bench.CHAIN_LENGTH)

    def test_leaf_has_no_library_dependents(self) -> None:
        for lib in PROJECT.libraries:
            self.assertNotIn(PROJECT.leaf.name, lib.deps)

    def test_mixes_c_and_cxx_with_headers(self) -> None:
        sources = bench.render_sources(PROJECT)
        self.assertTrue(any(path.endswith(".c") for path in sources))
        self.assertTrue(any(path.endswith(".cpp") for path in sources))
        self.assertEqual(sum(path.endswith(".h") for path in sources), len(PROJECT.libraries))

    def test_invalid_sizes_are_rejected(self) -> None:
        for total in (0, 1, bench.MAX_TARGETS + 1):
            with self.assertRaises(ValueError):
                bench.build_project(total)
        with self.assertRaises(ValueError):
            bench.build_project(10, chain_length=0)


class RendererTests(unittest.TestCase):
    """Each format must declare the same targets, sources, and definitions."""

    def test_every_format_declares_every_target_source_and_definition(self) -> None:
        self.assertEqual(set(bench.BUILD_FORMATS), {"cmake", "meson", "xmake", "premake", "gn"})
        for format_id, build_format in bench.BUILD_FORMATS.items():
            files = build_format.render(PROJECT)
            for target in PROJECT.targets:
                with self.subTest(format=format_id, target=target.name):
                    content = files[f"{target.directory}/{build_format.file_name}"]
                    self.assertIn(target.source, content)
                    self.assertIn(f"BENCH_TARGET_ID={target.index}", content)
                    for dep in target.deps:
                        self.assertIn(dep, content)

    def test_root_files_reference_every_directory(self) -> None:
        for format_id, root_file in (("cmake", "CMakeLists.txt"), ("meson", "meson.build"),
                                     ("xmake", "xmake.lua"), ("premake", "premake5.lua")):
            root = bench.BUILD_FORMATS[format_id].render(PROJECT)[root_file]
            for target in PROJECT.targets:
                with self.subTest(format=format_id, target=target.name):
                    self.assertRegex(root, rf"['\"(]{re.escape(target.directory)}['\")]")

    def test_gn_has_the_required_files(self) -> None:
        files = bench.render_gn(PROJECT)
        for name in (".gn", "BUILD.gn", "build/BUILDCONFIG.gn", "build/toolchain/BUILD.gn"):
            self.assertIn(name, files)
        self.assertIn('toolchain("cc")', files["build/toolchain/BUILD.gn"])
        self.assertIn("//app:bench_app", files["BUILD.gn"])

    def test_premake_resolves_transitive_includes_and_links(self) -> None:
        library = PROJECT.by_name()["lib_0003"]
        content = bench.premake_target_file(PROJECT, library)
        for dep in ("lib_0000", "lib_0001", "lib_0002"):
            self.assertIn(f'"../{dep}/include"', content)
        executable = bench.premake_target_file(PROJECT, PROJECT.executable)
        links = re.search(r"links \{(.*)\}", executable).group(1)
        names = re.findall(r"lib_\d+", links)
        self.assertEqual(len(names), len(PROJECT.libraries))
        # A static library must be before its dependencies on the link line.
        for lib in PROJECT.libraries:
            for dep in lib.deps:
                self.assertLess(names.index(lib.name), names.index(dep))

    def test_sources_are_identical_for_all_formats(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            contents = []
            for format_id in bench.BUILD_FORMATS:
                directory = Path(temporary) / format_id
                bench.write_project(PROJECT, format_id, directory)
                contents.append({
                    path.relative_to(directory).as_posix(): path.read_bytes()
                    for path in directory.rglob("*") if path.suffix in {".c", ".cpp", ".h"}
                })
            self.assertTrue(contents[0])
            for other in contents[1:]:
                self.assertEqual(contents[0], other)

    def test_leaf_edits_change_only_the_leaf_build_file(self) -> None:
        for format_id, build_format in bench.BUILD_FORMATS.items():
            for mode in bench.LEAF_EDITS:
                with self.subTest(format=format_id, mode=mode), tempfile.TemporaryDirectory() as temporary:
                    source = Path(temporary)
                    bench.write_project(PROJECT, format_id, source)
                    before = {path: path.read_bytes() for path in source.rglob("*") if path.is_file()}
                    path = bench.edit_leaf(PROJECT, format_id, source, mode, 1)
                    first = path.read_text()
                    bench.edit_leaf(PROJECT, format_id, source, mode, 2)
                    second = path.read_text()
                    self.assertNotEqual(first, second)
                    changed = [item for item, data in before.items() if item.read_bytes() != data]
                    self.assertEqual(changed, [source / PROJECT.leaf.directory / build_format.file_name])
                    if mode == "define":
                        self.assertIn("BENCH_EDIT=2", second)
                        self.assertNotIn("BENCH_EDIT=1", second)
                    else:
                        self.assertNotIn("BENCH_EDIT", second)
                        self.assertTrue(second.rstrip().endswith(f"{build_format.comment} bench edit 2"))


class RegistryTests(unittest.TestCase):
    def test_only_wefti_and_cmake_read_cmakelists(self) -> None:
        self.assertEqual([spec.tool_id for spec in bench.TOOLS if spec.cmake_compatible], ["wefti", "cmake"])
        for spec in bench.TOOLS:
            self.assertEqual(spec.cmake_compatible, spec.build_format == "cmake")
            self.assertIn(spec.build_format, bench.BUILD_FORMATS)

    def test_shared_formats(self) -> None:
        formats = {spec.tool_id: spec.build_format for spec in bench.TOOLS}
        self.assertEqual(formats["wefti"], formats["cmake"])
        self.assertEqual(formats["meson"], formats["muon"])

    def test_cold_and_warm_environments_use_private_directories(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout = bench.Layout(Path(temporary) / "src", Path(temporary) / "build")
            state = Path(temporary) / "state"
            env = bench.tool_environment(
                {"PATH": "/bin", "WEFTI_VENDORED_DATA_ROOT": "/stale"}, state, layout, "wefti", None)
            for key in ("HOME", "XDG_CACHE_HOME", "WEFTI_CACHE_DIR", "WEFTI_PROBE_CACHE_DIR"):
                self.assertTrue(Path(env[key]).is_relative_to(state), key)
            self.assertNotIn("WEFTI_VENDORED_DATA_ROOT", env)
            data = bench.tool_environment({}, state, layout, "wefti", Path("/data"))
            self.assertEqual(data["WEFTI_VENDORED_DATA_ROOT"], str(Path("/data")))
            xmake = bench.tool_environment({}, state, layout, "xmake", None)
            self.assertTrue(Path(xmake["XMAKE_GLOBALDIR"]).is_relative_to(state))
            self.assertTrue(Path(xmake["XMAKE_CONFIGDIR"]).is_relative_to(layout.build))


class MeasurementTests(unittest.TestCase):
    def test_rss_parser_reads_bsd_and_gnu_time(self) -> None:
        self.assertEqual(bench.parse_rss_output("Darwin", "  1048576  maximum resident set size\n"), 1048576)
        self.assertEqual(
            bench.parse_rss_output("Linux", "\tMaximum resident set size (kbytes): 2048\n"), 2048 * 1024)
        self.assertIsNone(bench.parse_rss_output("Darwin", "no numbers"))
        self.assertIsNone(bench.parse_rss_output("Windows", "1 maximum resident set size"))

    def test_median_and_nearest_rank_p95(self) -> None:
        summary = bench.summarize([5.0, 1.0, 3.0, 2.0, 4.0])
        self.assertEqual((summary["median_ms"], summary["p95_ms"]), (3.0, 5.0))
        self.assertEqual(bench.percentile(range(1, 101), 0.95), 95)
        self.assertIsNone(bench.summarize([]))
        with self.assertRaises(ValueError):
            bench.percentile([], 0.5)

    def test_measure_reports_a_failed_command(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaisesRegex(bench.ToolFailure, "exit 3"):
                bench.measure([[sys.executable, "-c", "raise SystemExit(3)"]],
                              Path(temporary), dict(os.environ), 30)

    def test_stale_regeneration_is_detected(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            layout = bench.Layout(Path(temporary), Path(temporary))
            (layout.build / "build.ninja").write_text("DEFINES = -DBENCH_EDIT=11\n")
            bench._require_edit(layout, 11)
            with self.assertRaises(bench.ToolFailure):
                bench._require_edit(layout, 1)


class FootprintTests(unittest.TestCase):
    def test_tree_bytes_ignores_symlinks_and_appledouble_files(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "a").write_bytes(b"x" * 10)
            (root / "._a").write_bytes(b"x" * 100)
            if os.name != "nt":
                (root / "link").symlink_to("a")
            self.assertEqual(bench.tree_bytes(root), 10)

    def test_package_root(self) -> None:
        self.assertEqual(bench.package_root(Path("/opt/hb/Cellar/muon/0.7.1/bin/muon")),
                         Path("/opt/hb/Cellar/muon/0.7.1"))
        self.assertEqual(bench.package_root(Path("/o/CMake.app/Contents/bin/cmake")), Path("/o/CMake.app"))
        self.assertIsNone(bench.package_root(Path("/usr/bin/cmake")))

    def test_otool_parser_skips_system_libraries(self) -> None:
        output = ("/x/muon:\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
                  "\t/opt/hb/lib/libarchive.13.dylib (compatibility version 22.0.0)\n"
                  "\t/System/Library/Frameworks/Security (compatibility version 1.0.0)\n")
        self.assertEqual(bench.parse_otool_libraries(output), ["/opt/hb/lib/libarchive.13.dylib"])

    def test_script_interpreter(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            script = Path(temporary) / "meson"
            script.write_text(f"#!{sys.executable}\n")
            self.assertEqual(bench.script_interpreter(script), Path(sys.executable).resolve())
            script.write_bytes(b"\x7fELF")
            self.assertIsNone(bench.script_interpreter(script))

    def test_wefti_footprint_counts_prefix_data_and_extras(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary).resolve()
            binary = prefix / "bin" / "wefti"
            binary.parent.mkdir()
            binary.write_bytes(b"b" * 100)
            binary.with_name("wefti-verify").write_bytes(b"v" * 25)
            if os.name != "nt":
                binary.with_name("wefti-lsp").symlink_to(binary.name)
            data = prefix / "share/cmake-4.5/Modules"
            data.mkdir(parents=True)
            (data / "CMake.cmake").write_bytes(b"d" * 50)
            man = prefix / "share/man/man1/wefti.1"
            man.parent.mkdir(parents=True)
            man.write_bytes(b"m" * 10)
            with mock.patch.object(bench, "run_process") as probe:
                footprint = bench.measure_footprint("wefti", binary)
            probe.assert_not_called()
            self.assertEqual(footprint["binary_bytes"], 100)
            self.assertEqual(footprint["total_install_bytes"], 185)
            self.assertEqual(footprint["total_install_measurement"],
                             "wefti, non-symlink companion binaries beside it, and the prefix data/docs/completions")

    def test_a_standalone_wefti_needs_no_checkout_data_in_the_benchmark(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary).resolve() / "wefti"
            binary.write_bytes(b"b" * 100)
            args = bench.parse_arguments(["--targets", "3", "--tools", "wefti", "--wefti", str(binary)])

            def run(argv, cwd, timeout, env, **kwargs):
                self.assertNotIn("WEFTI_VENDORED_DATA_ROOT", env)
                if argv[1] == "doctor":
                    self.assertNotEqual(argv[0], binary)
                    self.assertTrue(Path(argv[0]).is_relative_to(cwd))
                    self.assertEqual(Path(argv[0]).read_bytes(), binary.read_bytes())
                    self.assertTrue(Path(env["WEFTI_CACHE_DIR"]).is_relative_to(cwd))
                    return mock.Mock(returncode=0, stdout=f"CMAKE_ROOT: {cwd / 'cache/data'}\n")
                return mock.Mock(returncode=0, stdout="wefti 1.0.0\n", stderr="")

            with mock.patch.dict(os.environ, {"WEFTI_VENDORED_DATA_ROOT": "/stale"}), \
                    mock.patch.object(bench.shutil, "which", return_value="/tools/ninja"), \
                    mock.patch.object(bench, "find_tool", return_value=binary), \
                    mock.patch.object(bench, "run_process", side_effect=run) as process, \
                    mock.patch.object(bench, "checkout_roots") as checkout, \
                    mock.patch.object(bench, "bench_size") as measure:
                result = bench.run_benchmark(args, lambda _: None)
            self.assertEqual(process.call_count, 2)
            checkout.assert_not_called()
            self.assertIsNone(measure.call_args.args[1][0].data_root)
            footprint = result["tools"][0]["footprint"]
            self.assertEqual(footprint["total_install_bytes"], 100)
            self.assertEqual(footprint["total_install_measurement"], "wefti with embedded CMake data")

    def test_wefti_footprint_falls_back_to_checkout_data(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            checkout = Path(temporary).resolve()
            binary = checkout / "target/release/wefti"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"b" * 100)
            data = checkout / "modules/cmake-4.5"
            marker = data / bench.CMAKE_DATA_MARKER
            marker.parent.mkdir(parents=True)
            marker.write_bytes(b"d" * 50)
            with mock.patch.object(bench, "checkout_roots", return_value=[checkout]), \
                    mock.patch.object(bench, "run_process",
                                      return_value=mock.Mock(returncode=0, stdout=f"CMAKE_ROOT: {data}\n")):
                selected = bench.wefti_data(binary)
                footprint = bench.measure_footprint("wefti", binary, selected)
            self.assertEqual(selected.override, data)
            self.assertEqual(footprint["total_install_bytes"], 150)


class DiscoveryTests(unittest.TestCase):
    def test_missing_tool_is_none(self) -> None:
        gn = next(spec for spec in bench.TOOLS if spec.tool_id == "gn")
        self.assertIsNone(bench.find_tool(gn, {}, {"PATH": ""}))
        self.assertIsNone(bench.find_tool(gn, {"gn": "/does/not/exist"}, {"PATH": ""}))

    def test_missing_tools_do_not_fail_the_run(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            out_json = Path(temporary) / "out.json"
            out_md = Path(temporary) / "out.md"
            argv = ["--targets", "3", "--runs", "1", "--tools", "gn",
                    "--tool-path", "gn=/does/not/exist",
                    "--out-json", str(out_json), "--out-md", str(out_md)]
            with mock.patch.object(bench.shutil, "which", return_value="/usr/bin/true"), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                code = bench.main(argv)
            self.assertEqual(code, 0)
            report = json.loads(out_json.read_text())
            self.assertEqual(report["schema"], bench.SCHEMA)
            self.assertFalse(report["tools"][0]["available"])
            self.assertEqual(report["sizes"][0]["results"][0]["status"], "unavailable")
            self.assertIn("| GN | not installed |", out_md.read_text())

    def test_file_digest_matches_the_file_and_handles_a_missing_file(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "wefti"
            path.write_bytes(b"binary")
            self.assertEqual(bench.file_sha256(path), hashlib.sha256(b"binary").hexdigest())
            self.assertIsNone(bench.file_sha256(Path(temporary) / "missing"))

    def test_a_renamed_wefti_binary_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            renamed = Path(temporary) / "wefti-old"
            renamed.write_text("#!/bin/sh\n")
            renamed.chmod(0o755)
            errors = io.StringIO()
            with mock.patch.object(bench.shutil, "which", return_value="/usr/bin/true"), \
                    contextlib.redirect_stderr(errors):
                code = bench.main(["--targets", "3", "--tools", "wefti", "--wefti", str(renamed)])
            self.assertEqual(code, 2)
            self.assertIn("compatibility mode", errors.getvalue())

    def test_parse_version(self) -> None:
        self.assertEqual(bench.parse_version("wefti", "cmake version 4.5.1\nwefti 0.3.1\n"), "0.3.1")
        self.assertEqual(bench.parse_version("xmake", "\x1b[1mxmake v3.1.2+20261016, A\x1b[0m"),
                         "3.1.2+20261016")

    def test_arguments(self) -> None:
        self.assertEqual(bench.parse_arguments([]).targets, [100, 500])
        args = bench.parse_arguments(["--targets", "50,60", "--targets", "50", "--wefti", "/w"])
        self.assertEqual(args.targets, [50, 60])
        self.assertEqual(args.overrides, {"wefti": "/w"})
        for bad in (["--runs", "0"], ["--targets", "1"], ["--tools", "bazel"], ["--tool-path", "gn"]):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                bench.parse_arguments(bad)


class ReportTests(unittest.TestCase):
    def report(self, load: float) -> dict[str, object]:
        specs = {spec.tool_id: spec for spec in bench.TOOLS}
        run = bench.ToolRun(specs["wefti"], "/w", Path("/s"), Path("/b"), None)
        run.cold = [bench.Sample(100.0, 3 * bench.MIB), bench.Sample(200.0, 5 * bench.MIB)]
        failed = bench.ToolRun(specs["xmake"], "/x", Path("/s"), Path("/b"), None)
        failed.error = "xmake f: exit 1\ndetail"
        return {
            "generated_at": "2026-12-01T00:00:00+00:00",
            "host": {"system": "Darwin", "machine": "arm64", "cpu_count": 8,
                     "load_average_start": load, "load_average_end": 1.0},
            "runs": 2,
            "leaf_edit": "define",
            "tools": [
                {"tool": "wefti", "label": "Wefti", "available": True, "version": "0.3.1",
                 "notes": "n", "warm_label": "w",
                 "footprint": {"binary_mib": 18.6, "total_install_mib": 25.6}},
                {"tool": "xmake", "label": "XMake", "available": True, "version": "3", "notes": "n",
                 "warm_label": "w"},
                {"tool": "gn", "label": "GN", "available": False},
            ],
            "sizes": [{"targets": 100, "libraries": 99, "results": [
                bench.tool_result(specs["wefti"], run),
                bench.tool_result(specs["xmake"], failed),
                bench.tool_result(specs["gn"], None, "not installed"),
            ]}],
        }

    def test_tool_result_is_json_serializable(self) -> None:
        results = self.report(1.0)["sizes"][0]["results"]
        json.dumps(results)
        self.assertEqual(results[0]["peak_rss_bytes"], 4 * bench.MIB)
        self.assertEqual(results[0]["cold_configure"]["median_ms"], 150.0)
        self.assertEqual(results[0]["incremental_commands"], ["wefti <build>"])
        self.assertEqual(results[1]["status"], "error")

    def test_markdown_table_and_failures(self) -> None:
        markdown = bench.render_markdown(self.report(1.0))
        self.assertIn("| Wefti | 0.3.1 | yes | 150 / 200 | n/a | n/a | 4.0 | 18.6 | 25.6 |", markdown)
        self.assertIn("| XMake (failed) |", markdown)
        self.assertIn("| GN | not installed | no |", markdown)
        self.assertIn("- XMake, 100 targets: xmake f: exit 1", markdown)
        self.assertNotIn("**Warning.**", markdown)

    def test_markdown_warns_on_a_loaded_host(self) -> None:
        self.assertIn("**Warning.** The load average was 70.0 on 8 CPUs.",
                      bench.render_markdown(self.report(70.0)))


if __name__ == "__main__":
    unittest.main()

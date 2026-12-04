# SPDX-License-Identifier: MIT OR Apache-2.0
"""Unit tests for `tools/measure/bench_phases.py`."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bench_phases  # noqa: E402


class BenchPhasesTest(unittest.TestCase):
    def test_parse_memory_metrics_darwin(self) -> None:
        sample = (
            "        1.20 real         0.85 user         0.25 sys\n"
            "            77594624  maximum resident set size\n"
            "            65011712  peak memory footprint\n"
        )
        metrics = bench_phases.parse_memory_metrics(sample, system="Darwin")
        self.assertEqual(metrics["peakRssMiB"], 74.0)
        self.assertEqual(metrics["peakFootprintMiB"], 62.0)

    def test_parse_memory_metrics_linux(self) -> None:
        sample = "\tMaximum resident set size (kbytes): 65536\n"
        metrics = bench_phases.parse_memory_metrics(sample, system="Linux")
        self.assertEqual(metrics["peakRssMiB"], 64.0)
        self.assertIsNone(metrics["peakFootprintMiB"])

    def test_parse_trace_phases_and_commands(self) -> None:
        events = [
            {"ph": "X", "cat": "phase", "name": "eval", "dur": 120000.0, "ts": 0.0},
            {"ph": "X", "cat": "phase", "name": "resolve", "dur": 45000.0, "ts": 120000.0},
            {"ph": "X", "cat": "phase", "name": "ninja_render", "dur": 25500.0, "ts": 165000.0},
            {"ph": "X", "cat": "phase", "name": "resolve", "dur": 5000.0, "ts": 190500.0},
            {"ph": "X", "cat": "builtin", "name": "add_library", "dur": 30000.0, "ts": 1000.0},
            {"ph": "X", "cat": "builtin", "name": "add_library", "dur": 20000.0, "ts": 31000.0},
            {
                "ph": "M",
                "name": "wefti profile samples omitted",
                "args": {"recording_limit": 2, "trace_byte_limit": 3},
            },
        ]
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / "trace.json"
            trace.write_text(json.dumps(events), encoding="utf-8")
            parsed = bench_phases.parse_trace_phases(trace)

        self.assertEqual(parsed["phases"]["eval"], {"ms": 120.0, "count": 1})
        self.assertEqual(parsed["phases"]["resolve"], {"ms": 50.0, "count": 2})
        self.assertEqual(parsed["phases"]["ninja_render"], {"ms": 25.5, "count": 1})
        self.assertEqual(parsed["topCommands"][0], {"name": "add_library", "ms": 50.0, "count": 2})
        self.assertEqual(parsed["omittedSamples"], 5)

    def test_collect_sidecars_ignores_appledouble(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            build = Path(tmp)
            (build / "build.ninja").write_bytes(b"a" * 100)
            sidecars = build / "CMakeFiles" / "wefti"
            sidecars.mkdir(parents=True)
            (sidecars / "configure.v1.bin").write_bytes(b"b" * 340)
            (sidecars / "._configure.v1.bin").write_bytes(b"x" * 999)
            (sidecars / "why.v1.json").write_text('{"mode":"incremental","f0Decision":"skip"}', encoding="utf-8")

            sizes = bench_phases.collect_sidecars(build)
            self.assertEqual(sizes["build.ninja"], 100)
            self.assertEqual(sizes["wefti/configure.v1.bin"], 340)
            self.assertNotIn("wefti/._configure.v1.bin", sizes)
            self.assertEqual(
                bench_phases.read_why_receipt(build),
                {"mode": "incremental", "f0Decision": "skip"},
            )

    def test_render_markdown_warns_on_high_load(self) -> None:
        report = {
            "wefti": "/bin/wefti",
            "platform": "Darwin arm64",
            "loadAverageBefore": 6.5,
            "loadAverageAfter": 2.1,
            "results": [
                {
                    "targets": 100,
                    "scenarios": {
                        "warm": {
                            "wallMs": 240.5,
                            "peakRssMiB": 41.2,
                            "peakFootprintMiB": 28.0,
                            "phases": {"eval": {"ms": 120.0, "count": 1}},
                            "sidecarsBytes": {"wefti/configure.v1.bin": 20480},
                        }
                    },
                }
            ],
        }
        md = bench_phases.render_markdown(report)
        self.assertIn("WARNING: load >= 4", md)
        self.assertIn("| `warm` | 240.5 | 41.20 | 28.00 | 20.0 | eval=120.0ms |", md)


if __name__ == "__main__":
    unittest.main()

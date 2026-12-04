#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Profile Wefti configure sub-phases, peak footprint, and sidecar sizes.

Generates the same CMake project as `bench_alternatives.py` (`build_project` +
`write_project`) and runs Wefti with `--profile=<dir>` across cold, warm,
incremental leaf-edit, and no-op scenarios.

Example:
    source env/env.sh
    python3 tools/measure/bench_phases.py --targets 100,500 --out-md /tmp/phases.md
"""

from __future__ import annotations

import argparse
from collections import defaultdict
from collections.abc import Mapping, Sequence
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

if __package__:
    from .bench_alternatives import (
        ROOT,
        build_project,
        edit_leaf,
        load_average,
        parse_targets,
        write_project,
    )
else:
    from bench_alternatives import (
        ROOT,
        build_project,
        edit_leaf,
        load_average,
        parse_targets,
        write_project,
    )

SCHEMA = "wefti.bench-phases.v1"
MIB = 1024 * 1024
DEFAULT_SCENARIOS = ("cold", "warm", "incremental", "noop")
MAC_RSS_RE = re.compile(r"^\s*(\d+)\s+maximum resident set size\s*$", re.MULTILINE)
MAC_FOOTPRINT_RE = re.compile(r"^\s*(\d+)\s+peak memory footprint\s*$", re.MULTILINE)
LINUX_RSS_RE = re.compile(r"Maximum resident set size \(kbytes\):\s*(\d+)")


def parse_memory_metrics(stderr_text: str, system: str | None = None) -> dict[str, float | None]:
    """Extract peak RSS and peak physical footprint (MiB) from `/usr/bin/time` stderr."""
    sys_name = (system or platform.system()).lower()
    rss_mib: float | None = None
    footprint_mib: float | None = None
    if sys_name == "darwin":
        rss_match = MAC_RSS_RE.search(stderr_text)
        if rss_match:
            rss_mib = round(int(rss_match.group(1)) / MIB, 2)
        fp_match = MAC_FOOTPRINT_RE.search(stderr_text)
        if fp_match:
            footprint_mib = round(int(fp_match.group(1)) / MIB, 2)
    else:
        rss_match = LINUX_RSS_RE.search(stderr_text)
        if rss_match:
            rss_mib = round((int(rss_match.group(1)) * 1024) / MIB, 2)
    return {"peakRssMiB": rss_mib, "peakFootprintMiB": footprint_mib}


def parse_trace_phases(trace_path: Path, top_commands: int = 10) -> dict[str, object]:
    """Summarize phase durations and top command spans from Wefti's Chrome `trace.json`."""
    raw = json.loads(trace_path.read_text(encoding="utf-8"))
    if not isinstance(raw, list):
        raise ValueError(f"Expected JSON array in {trace_path}")

    phase_us: dict[str, float] = defaultdict(float)
    phase_counts: dict[str, int] = defaultdict(int)
    command_us: dict[str, float] = defaultdict(float)
    command_counts: dict[str, int] = defaultdict(int)
    omitted_samples = 0

    for event in raw:
        if not isinstance(event, dict):
            continue
        ph = event.get("ph")
        name = str(event.get("name", ""))
        if ph == "M" and name == "wefti profile samples omitted":
            args = event.get("args")
            if isinstance(args, dict):
                omitted_samples += int(args.get("recording_limit", 0)) + int(
                    args.get("trace_byte_limit", 0)
                )
            continue
        if ph != "X":
            continue
        dur = event.get("dur")
        if not isinstance(dur, (int, float)):
            continue
        cat = str(event.get("cat", ""))
        if cat == "phase":
            phase_us[name] += float(dur)
            phase_counts[name] += 1
        elif cat in {"builtin", "function", "macro"}:
            command_us[name] += float(dur)
            command_counts[name] += 1

    phases = {
        name: {"ms": round(us / 1000.0, 2), "count": phase_counts[name]}
        for name, us in sorted(phase_us.items(), key=lambda item: (-item[1], item[0]))
    }
    top = [
        {"name": name, "ms": round(us / 1000.0, 2), "count": command_counts[name]}
        for name, us in sorted(command_us.items(), key=lambda item: (-item[1], item[0]))[
            :top_commands
        ]
    ]
    return {
        "phases": phases,
        "topCommands": top,
        "omittedSamples": omitted_samples,
    }


def collect_sidecars(build_dir: Path) -> dict[str, int]:
    """Collect byte sizes of `CMakeFiles/wefti/*` sidecars and `build.ninja`."""
    sizes: dict[str, int] = {}
    ninja = build_dir / "build.ninja"
    if ninja.is_file():
        sizes["build.ninja"] = ninja.stat().st_size
    sidecar_dir = build_dir / "CMakeFiles" / "wefti"
    if sidecar_dir.is_dir():
        for entry in sorted(sidecar_dir.iterdir()):
            if entry.is_file() and not entry.name.startswith("._"):
                sizes[f"wefti/{entry.name}"] = entry.stat().st_size
    return sizes


def read_why_receipt(build_dir: Path) -> dict[str, object]:
    """Extract configure mode and F0 decision from `CMakeFiles/wefti/why.v1.json`."""
    why_path = build_dir / "CMakeFiles" / "wefti" / "why.v1.json"
    if not why_path.is_file():
        return {}
    try:
        data = json.loads(why_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(data, dict):
        return {}
    out: dict[str, object] = {}
    for key in ("mode", "f0Decision", "generationDecision"):
        if key in data:
            out[key] = data[key]
    return out


def _time_prefix(system: str) -> list[str]:
    if system == "darwin" and Path("/usr/bin/time").is_file():
        return ["/usr/bin/time", "-l"]
    if system == "linux" and Path("/usr/bin/time").is_file():
        return ["/usr/bin/time", "-v"]
    return []


def run_profiled_configure(
    wefti_bin: Path,
    args: Sequence[str],
    profile_dir: Path,
    build_dir: Path,
    env: Mapping[str, str],
    keep_cache: bool,
    timeout: float,
) -> dict[str, object]:
    """Invoke Wefti with `--profile=<profile_dir>` and collect wall, RSS, trace, and sidecars."""
    profile_dir.mkdir(parents=True, exist_ok=True)
    run_env = dict(env)
    if keep_cache:
        run_env["WEFTI_PROFILE_KEEP_CACHE"] = "1"
    else:
        run_env.pop("WEFTI_PROFILE_KEEP_CACHE", None)

    system = platform.system().lower()
    cmd = [*_time_prefix(system), str(wefti_bin), *args, f"--profile={profile_dir}"]
    start = time.perf_counter()
    proc = subprocess.run(
        cmd,
        env=run_env,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )
    wall_ms = round((time.perf_counter() - start) * 1000.0, 2)
    if proc.returncode != 0:
        raise RuntimeError(
            f"wefti configure failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{proc.stdout[-1200:]}\nstderr:\n{proc.stderr[-1200:]}"
        )

    mem = parse_memory_metrics(proc.stderr, system=system)
    trace_path = profile_dir / "trace.json"
    trace = parse_trace_phases(trace_path) if trace_path.is_file() else {
        "phases": {},
        "topCommands": [],
        "omittedSamples": 0,
    }
    return {
        "wallMs": wall_ms,
        **mem,
        **trace,
        "why": read_why_receipt(build_dir),
        "sidecarsBytes": collect_sidecars(build_dir),
    }


def _base_env(state_dir: Path, data_root: Path | None) -> dict[str, str]:
    env = dict(os.environ)
    env["WEFTI_CACHE_DIR"] = str(state_dir)
    env["WEFTI_PROBE_CACHE_DIR"] = str(state_dir)
    env["WEFTI_PROBE_CACHE"] = "readwrite"
    env.pop("WEFTI_NO_INCREMENTAL", None)
    env.pop("WEFTI_NOOP", None)
    env.pop("WEFTI_ORACLE_MODE", None)
    if data_root is not None:
        env["WEFTI_VENDORED_DATA_ROOT"] = str(data_root)
    return env


def run_suite(
    wefti_bin: Path,
    targets_list: Sequence[int],
    scenarios: Sequence[str],
    data_root: Path | None,
    timeout: float,
    work_root: Path,
) -> dict[str, object]:
    """Run requested target counts and scenarios and return a structured JSON report."""
    load_before = load_average()
    results: list[dict[str, object]] = []

    for count in targets_list:
        project = build_project(count)
        case_dir = work_root / f"t{count}"
        src_dir = case_dir / "src"
        write_project(project, "cmake", src_dir)

        cold_state = case_dir / "state-cold"
        warm_state = case_dir / "state-warm"
        cold_state.mkdir(parents=True, exist_ok=True)
        warm_state.mkdir(parents=True, exist_ok=True)

        scenario_results: dict[str, object] = {}

        if "cold" in scenarios:
            b_cold = case_dir / "build-cold"
            scenario_results["cold"] = run_profiled_configure(
                wefti_bin=wefti_bin,
                args=["-S", str(src_dir), "-B", str(b_cold), "-G", "Ninja", "-DCMAKE_BUILD_TYPE=Release"],
                profile_dir=case_dir / "prof-cold",
                build_dir=b_cold,
                env=_base_env(cold_state, data_root),
                keep_cache=False,
                timeout=timeout,
            )

        need_warm_tree = any(s in scenarios for s in ("warm", "incremental", "noop"))
        if need_warm_tree:
            # Prime the shared probe cache once (unprofiled) so warm/incremental/noop start warm.
            b_prime = case_dir / "build-prime"
            prime_env = _base_env(warm_state, data_root)
            subprocess.run(
                [str(wefti_bin), "-S", str(src_dir), "-B", str(b_prime), "-G", "Ninja", "-DCMAKE_BUILD_TYPE=Release"],
                env=prime_env,
                capture_output=True,
                text=True,
                timeout=timeout,
                check=True,
            )

        b_warm = case_dir / "build-warm"
        if "warm" in scenarios or "incremental" in scenarios or "noop" in scenarios:
            warm_res = run_profiled_configure(
                wefti_bin=wefti_bin,
                args=["-S", str(src_dir), "-B", str(b_warm), "-G", "Ninja", "-DCMAKE_BUILD_TYPE=Release"],
                profile_dir=case_dir / "prof-warm",
                build_dir=b_warm,
                env=_base_env(warm_state, data_root),
                keep_cache=True,
                timeout=timeout,
            )
            if "warm" in scenarios:
                scenario_results["warm"] = warm_res

        if "noop" in scenarios:
            scenario_results["noop"] = run_profiled_configure(
                wefti_bin=wefti_bin,
                args=[str(b_warm)],
                profile_dir=case_dir / "prof-noop",
                build_dir=b_warm,
                env=_base_env(warm_state, data_root),
                keep_cache=True,
                timeout=timeout,
            )

        if "incremental" in scenarios:
            edit_leaf(project, "cmake", src_dir, "define", 1)
            scenario_results["incremental"] = run_profiled_configure(
                wefti_bin=wefti_bin,
                args=[str(b_warm)],
                profile_dir=case_dir / "prof-incremental",
                build_dir=b_warm,
                env=_base_env(warm_state, data_root),
                keep_cache=True,
                timeout=timeout,
            )

        results.append({"targets": count, "scenarios": scenario_results})

    return {
        "schema": SCHEMA,
        "generatedAt": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "wefti": str(wefti_bin),
        "platform": f"{platform.system()} {platform.machine()}",
        "loadAverageBefore": load_before,
        "loadAverageAfter": load_average(),
        "results": results,
    }


def render_markdown(report: Mapping[str, object]) -> str:
    """Render a concise Markdown phase breakdown and sidecar table."""
    lines = ["# Wefti Configure Phase Breakdown", ""]
    load_before = report.get("loadAverageBefore")
    load_after = report.get("loadAverageAfter")
    lines.append(
        f"- Binary: `{report.get('wefti', '')}` ({report.get('platform', '')})"
    )
    if load_before is not None or load_after is not None:
        warn = " (WARNING: load >= 4; wall timings are noisy)" if (
            (isinstance(load_before, (int, float)) and load_before >= 4.0)
            or (isinstance(load_after, (int, float)) and load_after >= 4.0)
        ) else ""
        lines.append(f"- Load average: before={load_before}, after={load_after}{warn}")
    lines.append("")

    for entry in report.get("results", []):
        if not isinstance(entry, Mapping):
            continue
        targets = entry.get("targets")
        lines.append(f"## {targets} targets")
        lines.append("")
        lines.append(
            "| Scenario | Wall (ms) | Peak RSS (MiB) | Peak Footprint (MiB) | Sidecars (KiB) | Phases |"
        )
        lines.append("|---|---:|---:|---:|---:|---|")
        scenarios = entry.get("scenarios", {})
        if not isinstance(scenarios, Mapping):
            continue
        for scen_name, data in scenarios.items():
            if not isinstance(data, Mapping):
                continue
            wall = f"{data['wallMs']:.1f}" if isinstance(data.get("wallMs"), (int, float)) else "-"
            rss = f"{data['peakRssMiB']:.2f}" if isinstance(data.get("peakRssMiB"), (int, float)) else "-"
            fp = f"{data['peakFootprintMiB']:.2f}" if isinstance(data.get("peakFootprintMiB"), (int, float)) else "-"
            sidecars = data.get("sidecarsBytes", {})
            sc_total = sum(
                v for k, v in sidecars.items() if isinstance(v, int) and k.startswith("wefti/")
            ) if isinstance(sidecars, Mapping) else 0
            phases = data.get("phases", {})
            phase_str = ", ".join(
                f"{k}={v['ms']:.1f}ms"
                for k, v in phases.items()
                if isinstance(v, Mapping) and isinstance(v.get("ms"), (int, float))
            ) if isinstance(phases, Mapping) else ""
            lines.append(
                f"| `{scen_name}` | {wall} | {rss} | {fp} | {sc_total / 1024:.1f} | {phase_str or '-'} |"
            )
        lines.append("")
    return "\n".join(lines)


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--wefti",
        type=Path,
        default=ROOT / "target/stage/bin/wefti",
        help="Path to the wefti executable (default: target/stage/bin/wefti).",
    )
    parser.add_argument(
        "--data-root",
        type=Path,
        default=ROOT / "modules/cmake-4.5",
        help="CMake data root for WEFTI_VENDORED_DATA_ROOT.",
    )
    parser.add_argument(
        "--targets",
        action="append",
        help="Comma-separated target counts (default: 100,500).",
    )
    parser.add_argument(
        "--scenarios",
        default=",".join(DEFAULT_SCENARIOS),
        help="Comma-separated scenarios from cold,warm,incremental,noop.",
    )
    parser.add_argument("--timeout", type=float, default=300.0)
    parser.add_argument("--out-json", type=Path, help="Optional JSON output path.")
    parser.add_argument("--out-md", type=Path, help="Optional Markdown output path.")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.wefti.is_file():
        sys.stderr.write(f"error: wefti binary not found: {args.wefti}\n")
        return 2
    targets_list = parse_targets(args.targets) if args.targets else [100, 500]
    scenarios = [s.strip() for s in args.scenarios.split(",") if s.strip()]
    invalid = [s for s in scenarios if s not in DEFAULT_SCENARIOS]
    if invalid:
        sys.stderr.write(f"error: unknown scenarios: {', '.join(invalid)}\n")
        return 2
    data_root = args.data_root if args.data_root and args.data_root.is_dir() else None
    tmp_parent = os.environ.get("TMPDIR") or None
    work_root = Path(tempfile.mkdtemp(prefix="wefti-bench-phases-", dir=tmp_parent))
    try:
        report = run_suite(
            wefti_bin=args.wefti.resolve(),
            targets_list=targets_list,
            scenarios=scenarios,
            data_root=data_root.resolve() if data_root else None,
            timeout=args.timeout,
            work_root=work_root,
        )
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    md = render_markdown(report)
    if args.out_json:
        args.out_json.parent.mkdir(parents=True, exist_ok=True)
        args.out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    if args.out_md:
        args.out_md.parent.mkdir(parents=True, exist_ok=True)
        args.out_md.write_text(md, encoding="utf-8")
    sys.stdout.write(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

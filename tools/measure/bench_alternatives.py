#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Compare Wefti configure cost with CMake 4.5.1 and peer build systems.

The script generates one C/C++ project model. It renders identical sources and
equivalent build definitions for each tool, and all tools emit Ninja files.
Wefti and CMake read the same CMakeLists.txt files. Meson and Muon read the
same meson.build files.

Each tool gets these measurements:

* cold configure: fresh build directory and empty user-level caches;
* warm configure: fresh build directory and the user-level caches of one
  earlier configure (Wefti: the shared probe cache);
* incremental reconfigure: edit the build file of one leaf target, then run
  the regeneration command of the tool;
* peak RSS of the largest process during the cold configure;
* executable size and installed package size.

A tool that is not installed is reported as unavailable.

Example:
    source env/env.sh
    python3 tools/measure/bench_alternatives.py --targets 100,500 --runs 5 \\
        --out-json /tmp/bench-alt.json --out-md /tmp/bench-alt.md

The JSON report feeds the peer comparison of the public dashboard. Pass it to
`build_dashboard_json.py --peer-benchmarks`, or save it as `peer-benchmarks.json`
in the receipts directory of `assemble_release_receipts.py`. The report records
the release commit and the SHA-256 digest of the Wefti executable, so the
release identity checks apply to it.
"""

from __future__ import annotations

import argparse
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

if __package__:
    from ._proc import run_process
    from .bench_giants import ORACLE_RELATIVE, RSS_CONFIG, benchmark_env, checkout_roots, parse_rss_output
else:
    from _proc import run_process
    from bench_giants import ORACLE_RELATIVE, RSS_CONFIG, benchmark_env, checkout_roots, parse_rss_output

ROOT = Path(__file__).resolve().parents[2]
SCHEMA = "wefti.bench-alternatives.v1"
MIB = 1024 * 1024
DEFAULT_TARGETS = (100, 500)
DEFAULT_RUNS = 5
DEFAULT_TIMEOUT = 600.0
CHAIN_LENGTH = 10
MAX_TARGETS = 5000
LEAF_EDITS = ("define", "comment")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
VERSION_RE = re.compile(r"\d+\.\d+(?:\.\d+)?(?:[-+][0-9A-Za-z.]+)?")
CMAKE_DATA_MARKER = Path("Modules/CMake.cmake")


# ---------------------------------------------------------------------------
# Project model and renderers
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Target:
    """One target of the generated project. `deps` holds direct dependencies."""

    name: str
    index: int
    language: str
    deps: tuple[str, ...]
    is_executable: bool = False

    @property
    def directory(self) -> str:
        return "app" if self.is_executable else f"libs/{self.name}"

    @property
    def source(self) -> str:
        return f"src/{self.name}.{'c' if self.language == 'c' else 'cpp'}"

    @property
    def header(self) -> str:
        return f"include/{self.name}.h"


@dataclass(frozen=True)
class Project:
    """Targets in dependency order: each dependency is before its dependents."""

    targets: tuple[Target, ...]

    @property
    def libraries(self) -> tuple[Target, ...]:
        return tuple(target for target in self.targets if not target.is_executable)

    @property
    def executable(self) -> Target:
        return self.targets[-1]

    @property
    def leaf(self) -> Target:
        """The last library. No other library depends on it."""
        return self.libraries[-1]

    def by_name(self) -> dict[str, Target]:
        return {target.name: target for target in self.targets}

    def closure(self, target: Target) -> tuple[Target, ...]:
        """Transitive dependencies of `target`, dependents before dependencies."""
        index = self.by_name()
        seen: set[str] = set()
        pending = list(target.deps)
        while pending:
            name = pending.pop()
            if name not in seen:
                seen.add(name)
                pending.extend(index[name].deps)
        return tuple(sorted((index[name] for name in seen), key=lambda item: -item.index))


def build_project(total_targets: int, chain_length: int = CHAIN_LENGTH) -> Project:
    """Model `total_targets - 1` static libraries and one executable.

    Library 0 is a common base. The other libraries form dependency chains of
    `chain_length` members. Each chain starts at the base. The executable links
    the last library of each chain.
    """
    if not 2 <= total_targets <= MAX_TARGETS:
        raise ValueError(f"The target count must be from 2 to {MAX_TARGETS}.")
    if chain_length < 1:
        raise ValueError("The chain length must be 1 or more.")
    count = total_targets - 1
    targets: list[Target] = []
    tips: list[str] = []
    for index in range(count):
        name = f"lib_{index:04d}"
        if index == 0:
            deps: tuple[str, ...] = ()
        elif (index - 1) % chain_length == 0:
            deps = ("lib_0000",)
        else:
            deps = (f"lib_{index - 1:04d}",)
        targets.append(Target(name, index, "c" if index % 2 == 0 else "cxx", deps))
        if index > 0 and (index % chain_length == 0 or index == count - 1):
            tips.append(name)
    targets.append(Target("bench_app", count, "cxx", tuple(tips or ["lib_0000"]), is_executable=True))
    return Project(tuple(targets))


def _function(target: Target) -> str:
    return f"{target.name}_value"


def render_sources(project: Project) -> dict[str, str]:
    """Render the C and C++ sources and headers that all tools compile."""
    index = project.by_name()
    files: dict[str, str] = {}
    for target in project.targets:
        includes = "".join(f'#include "{dep}.h"\n' for dep in target.deps)
        calls = " + ".join(f"{_function(index[dep])}()" for dep in target.deps) or "0"
        guard = "#ifndef BENCH_TARGET_ID\n#error BENCH_TARGET_ID is not defined\n#endif\n"
        if target.is_executable:
            files[f"{target.directory}/{target.source}"] = (
                f"{includes}{guard}\nint main() {{\n    return ({calls}) > 0 ? 0 : 1;\n}}\n"
            )
            continue
        files[f"{target.directory}/{target.header}"] = (
            f"#ifndef {target.name.upper()}_H\n#define {target.name.upper()}_H\n"
            f"{includes}"
            '#ifdef __cplusplus\nextern "C" {\n#endif\n'
            f"int {_function(target)}(void);\n"
            "#ifdef __cplusplus\n}\n#endif\n#endif\n"
        )
        files[f"{target.directory}/{target.source}"] = (
            f'#include "{target.name}.h"\n{guard}\n'
            f"int {_function(target)}(void) {{\n    return 1 + {calls};\n}}\n"
        )
    return files


def _defines(target: Target, extra: Sequence[str]) -> list[str]:
    return [f"BENCH_TARGET_ID={target.index}", *extra]


def _quoted(values: Sequence[str], quote: str) -> str:
    return ", ".join(f"{quote}{value}{quote}" for value in values)


def cmake_target_file(project: Project, target: Target, extra: Sequence[str] = ()) -> str:
    del project
    if target.is_executable:
        lines = [f"add_executable({target.name} {target.source})"]
        visibility = "PRIVATE"
    else:
        lines = [
            f"add_library({target.name} STATIC {target.source})",
            f"target_include_directories({target.name} PUBLIC include)",
        ]
        visibility = "PUBLIC"
    if target.deps:
        lines.append(f"target_link_libraries({target.name} {visibility} {' '.join(target.deps)})")
    lines.append(f"target_compile_definitions({target.name} PRIVATE {' '.join(_defines(target, extra))})")
    return "\n".join(lines) + "\n"


def render_cmake(project: Project) -> dict[str, str]:
    root = [
        "cmake_minimum_required(VERSION 3.20)",
        "project(bench LANGUAGES C CXX)",
        "set(CMAKE_C_STANDARD 11)",
        "set(CMAKE_CXX_STANDARD 17)",
        *(f"add_subdirectory({target.directory})" for target in project.targets),
    ]
    files = {"CMakeLists.txt": "\n".join(root) + "\n"}
    for target in project.targets:
        files[f"{target.directory}/CMakeLists.txt"] = cmake_target_file(project, target)
    return files


def meson_target_file(project: Project, target: Target, extra: Sequence[str] = ()) -> str:
    del project
    deps = ", ".join(f"{dep}_dep" for dep in target.deps)
    args = _quoted([f"-D{value}" for value in _defines(target, extra)], "'")
    arg_key = "c_args" if target.language == "c" else "cpp_args"
    if target.is_executable:
        return (
            f"executable('{target.name}', '{target.source}',\n"
            f"  dependencies: [{deps}],\n  {arg_key}: [{args}])\n"
        )
    return (
        f"{target.name}_inc = include_directories('include')\n"
        f"{target.name}_lib = static_library('{target.name}', '{target.source}',\n"
        f"  include_directories: {target.name}_inc,\n"
        f"  dependencies: [{deps}],\n  {arg_key}: [{args}])\n"
        f"{target.name}_dep = declare_dependency(link_with: {target.name}_lib,\n"
        f"  include_directories: {target.name}_inc,\n  dependencies: [{deps}])\n"
    )


def render_meson(project: Project) -> dict[str, str]:
    root = [
        "project('bench', 'c', 'cpp', default_options: ['c_std=c11', 'cpp_std=c++17'])",
        *(f"subdir('{target.directory}')" for target in project.targets),
    ]
    files = {"meson.build": "\n".join(root) + "\n"}
    for target in project.targets:
        files[f"{target.directory}/meson.build"] = meson_target_file(project, target)
    return files


def xmake_target_file(project: Project, target: Target, extra: Sequence[str] = ()) -> str:
    del project
    lines = [
        f'target("{target.name}")',
        f'    set_kind("{"binary" if target.is_executable else "static"}")',
        f'    add_files("{target.source}")',
    ]
    if not target.is_executable:
        lines.append('    add_includedirs("include", {public = true})')
    if target.deps:
        lines.append(f"    add_deps({_quoted(target.deps, chr(34))})")
    lines.append(f"    add_defines({_quoted(_defines(target, extra), chr(34))})")
    return "\n".join(lines) + "\n"


def render_xmake(project: Project) -> dict[str, str]:
    root = [
        'set_project("bench")',
        'add_rules("mode.release")',
        'set_languages("c11", "c++17")',
        *(f'includes("{target.directory}")' for target in project.targets),
    ]
    files = {"xmake.lua": "\n".join(root) + "\n"}
    for target in project.targets:
        files[f"{target.directory}/xmake.lua"] = xmake_target_file(project, target)
    return files


def premake_target_file(project: Project, target: Target, extra: Sequence[str] = ()) -> str:
    """Premake gets the resolved transitive include and link lists."""
    closure = project.closure(target)
    own = [] if target.is_executable else ["include"]
    includes = own + [f"../{'libs/' if target.is_executable else ''}{dep.name}/include" for dep in closure]
    lines = [
        f'project "{target.name}"',
        f'    kind "{"ConsoleApp" if target.is_executable else "StaticLib"}"',
        f'    language "{"C" if target.language == "c" else "C++"}"',
        f'    files {{ "{target.source}" }}',
        f"    includedirs {{ {_quoted(includes, chr(34))} }}",
        f"    defines {{ {_quoted(_defines(target, extra), chr(34))} }}",
    ]
    if target.is_executable and closure:
        lines.append(f"    links {{ {_quoted([dep.name for dep in closure], chr(34))} }}")
    return "\n".join(lines) + "\n"


def render_premake(project: Project) -> dict[str, str]:
    root = [
        'newoption { trigger = "builddir", value = "PATH", description = "Output directory" }',
        'workspace "bench"',
        '    configurations { "release" }',
        '    location(_OPTIONS["builddir"])',
        '    cdialect "C11"',
        '    cppdialect "C++17"',
        '    optimize "Speed"',
        *(f'include "{target.directory}"' for target in project.targets),
    ]
    files = {"premake5.lua": "\n".join(root) + "\n"}
    for target in project.targets:
        files[f"{target.directory}/premake5.lua"] = premake_target_file(project, target)
    return files


def gn_target_file(project: Project, target: Target, extra: Sequence[str] = ()) -> str:
    del project
    deps = _quoted([f"//libs/{dep}:{dep}" for dep in target.deps], '"')
    defines = _quoted(_defines(target, extra), '"')
    if target.is_executable:
        return (
            f'executable("{target.name}") {{\n  sources = [ "{target.source}" ]\n'
            f"  defines = [ {defines} ]\n  deps = [ {deps} ]\n}}\n"
        )
    return (
        f'config("{target.name}_public") {{\n  include_dirs = [ "include" ]\n}}\n\n'
        f'static_library("{target.name}") {{\n  sources = [ "{target.source}" ]\n'
        f"  defines = [ {defines} ]\n"
        f'  public_configs = [ ":{target.name}_public" ]\n'
        f"  public_deps = [ {deps} ]\n  complete_static_lib = false\n}}\n"
    )


GN_TOOLCHAIN = """\
toolchain("cc") {
  tool("cc") {
    depfile = "{{output}}.d"
    command = "cc -MMD -MF $depfile {{defines}} {{include_dirs}} {{cflags}} {{cflags_c}} -std=c11 -O3 -DNDEBUG -c {{source}} -o {{output}}"
    depsformat = "gcc"
    outputs = [ "{{source_out_dir}}/{{target_output_name}}.{{source_name_part}}.o" ]
  }
  tool("cxx") {
    depfile = "{{output}}.d"
    command = "c++ -MMD -MF $depfile {{defines}} {{include_dirs}} {{cflags}} {{cflags_cc}} -std=c++17 -O3 -DNDEBUG -c {{source}} -o {{output}}"
    depsformat = "gcc"
    outputs = [ "{{source_out_dir}}/{{target_output_name}}.{{source_name_part}}.o" ]
  }
  tool("alink") {
    command = "rm -f {{output}} && ar rcs {{output}} {{inputs}}"
    outputs = [ "{{target_out_dir}}/{{target_output_name}}{{output_extension}}" ]
    default_output_extension = ".a"
    output_prefix = ""
  }
  tool("link") {
    command = "c++ {{ldflags}} {{inputs}} {{libs}} -o {{root_out_dir}}/{{target_output_name}}"
    outputs = [ "{{root_out_dir}}/{{target_output_name}}" ]
  }
  tool("stamp") {
    command = "touch {{output}}"
  }
  tool("copy") {
    command = "cp -af {{source}} {{output}}"
  }
}
"""


def render_gn(project: Project) -> dict[str, str]:
    executable = project.executable
    files = {
        ".gn": 'buildconfig = "//build/BUILDCONFIG.gn"\n',
        "build/BUILDCONFIG.gn": 'set_default_toolchain("//build/toolchain:cc")\n',
        "build/toolchain/BUILD.gn": GN_TOOLCHAIN,
        "BUILD.gn": f'group("default") {{\n  deps = [ "//{executable.directory}:{executable.name}" ]\n}}\n',
    }
    for target in project.targets:
        files[f"{target.directory}/BUILD.gn"] = gn_target_file(project, target)
    return files


@dataclass(frozen=True)
class BuildFormat:
    """How one build-definition language renders a project and a leaf edit."""

    render: Callable[[Project], dict[str, str]]
    render_target: Callable[[Project, Target, Sequence[str]], str]
    file_name: str
    comment: str


BUILD_FORMATS: dict[str, BuildFormat] = {
    "cmake": BuildFormat(render_cmake, cmake_target_file, "CMakeLists.txt", "#"),
    "meson": BuildFormat(render_meson, meson_target_file, "meson.build", "#"),
    "xmake": BuildFormat(render_xmake, xmake_target_file, "xmake.lua", "--"),
    "premake": BuildFormat(render_premake, premake_target_file, "premake5.lua", "--"),
    "gn": BuildFormat(render_gn, gn_target_file, "BUILD.gn", "#"),
}


def write_project(project: Project, format_id: str, directory: Path) -> None:
    """Write the shared sources and the build files of one format."""
    files = {**render_sources(project), **BUILD_FORMATS[format_id].render(project)}
    for relative, content in files.items():
        path = directory / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")


def edit_leaf(project: Project, format_id: str, source: Path, mode: str, serial: int) -> Path:
    """Change the build file of the leaf target. Each `serial` gives new content."""
    build_format = BUILD_FORMATS[format_id]
    leaf = project.leaf
    path = source / leaf.directory / build_format.file_name
    if mode == "define":
        content = build_format.render_target(project, leaf, (f"BENCH_EDIT={serial}",))
    elif mode == "comment":
        original = build_format.render_target(project, leaf, ())
        content = f"{original}{build_format.comment} bench edit {serial}\n"
    else:
        raise ValueError(f"Unknown leaf edit mode {mode!r}.")
    path.write_text(content, encoding="utf-8", newline="\n")
    return path


# ---------------------------------------------------------------------------
# Tool registry
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Layout:
    """Directories of one configure invocation."""

    source: Path
    build: Path


Commands = Callable[[str, Layout], list[list[str]]]


def _cmake_configure(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, "-S", str(layout.source), "-B", str(layout.build), "-G", "Ninja", "-DCMAKE_BUILD_TYPE=Release"]]


def _cmake_regenerate(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, str(layout.build)]]


def _meson_configure(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, "setup", "--buildtype=release", str(layout.build), str(layout.source)]]


def _meson_regenerate(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, "setup", "--reconfigure", str(layout.build), str(layout.source)]]


def _muon_configure(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, "-C", str(layout.source), "setup", "-Dbuildtype=release", str(layout.build)]]


def _xmake_configure(exe: str, layout: Layout) -> list[list[str]]:
    source = str(layout.source)
    return [
        [exe, "f", "-y", "-m", "release", "-P", source, "-o", str(layout.build / "out")],
        [exe, "project", "-y", "-P", source, "-k", "ninja", str(layout.build)],
    ]


def _premake_configure(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, f"--file={layout.source / 'premake5.lua'}", f"--builddir={layout.build}", "ninja"]]


def _gn_configure(exe: str, layout: Layout) -> list[list[str]]:
    return [[exe, "gen", str(layout.build), f"--root={layout.source}"]]


@dataclass(frozen=True)
class ToolSpec:
    """Static description of one measured build system."""

    tool_id: str
    label: str
    executable: str
    build_format: str
    cmake_compatible: bool
    configure: Commands
    regenerate: Commands
    warm_label: str
    notes: str
    version_args: tuple[str, ...] = ("--version",)
    ninja_targets: tuple[str, ...] = ()


NO_SHARED_CACHE = "fresh configure; user-level caches kept (no cross-tree compiler probe cache)"

TOOLS: tuple[ToolSpec, ...] = (
    ToolSpec(
        "wefti", "Wefti", "wefti", "cmake", True, _cmake_configure, _cmake_regenerate,
        "shared probe cache (warm)",
        "Reads CMakeLists.txt. Probes the compiler.",
    ),
    ToolSpec(
        "cmake", "CMake", "cmake", "cmake", True, _cmake_configure, _cmake_regenerate,
        NO_SHARED_CACHE,
        "Reads CMakeLists.txt. Probes the compiler.",
    ),
    ToolSpec(
        "meson", "Meson", "meson", "meson", False, _meson_configure, _meson_regenerate,
        NO_SHARED_CACHE,
        "Python script. Probes the compiler.",
    ),
    ToolSpec(
        "muon", "Muon", "muon", "meson", False, _muon_configure, _muon_configure,
        NO_SHARED_CACHE,
        "C implementation of the Meson language. Probes the compiler.",
        version_args=("version",),
    ),
    ToolSpec(
        "xmake", "XMake", "xmake", "xmake", False, _xmake_configure, _xmake_configure,
        "fresh configure; XMake global directory kept",
        "Runs `xmake f`, then `xmake project -k ninja`.",
    ),
    ToolSpec(
        "premake", "Premake5", "premake5", "premake", False, _premake_configure, _premake_configure,
        "fresh generation (Premake5 has no configure cache)",
        "Generates files only. Does not probe the compiler. Gets resolved transitive include lists.",
    ),
    ToolSpec(
        "gn", "GN", "gn", "gn", False, _gn_configure, _gn_configure,
        "fresh generation (GN has no configure cache)",
        "Generates files only. Does not probe the compiler. Uses a minimal toolchain definition.",
        ninja_targets=("default",),
    ),
)


def tool_environment(base: Mapping[str, str], state: Path, layout: Layout, tool_id: str,
                     wefti_data_root: Path | None) -> dict[str, str]:
    """Give one invocation private user-level directories below `state`.

    An empty `state` gives a cold configure. A `state` that an earlier configure
    used gives a warm configure.
    """
    env = dict(base)
    directories = {
        "HOME": state / "home",
        "XDG_CACHE_HOME": state / "xdg-cache",
        "XDG_CONFIG_HOME": state / "xdg-config",
        "XDG_DATA_HOME": state / "xdg-data",
    }
    if tool_id == "wefti":
        directories["WEFTI_CACHE_DIR"] = state / "wefti-cache"
        directories["WEFTI_PROBE_CACHE_DIR"] = state / "wefti-cache"
        env["WEFTI_PROBE_CACHE"] = "readwrite"
        env.pop("WEFTI_VENDORED_DATA_ROOT", None)
        if wefti_data_root is not None:
            env["WEFTI_VENDORED_DATA_ROOT"] = str(wefti_data_root)
    if tool_id == "xmake":
        directories["XMAKE_GLOBALDIR"] = state / "xmake-global"
    for key, path in directories.items():
        path.mkdir(parents=True, exist_ok=True)
        env[key] = str(path)
    if tool_id == "xmake":
        env["XMAKE_CONFIGDIR"] = str(layout.build / ".xmake-config")
    return env


# ---------------------------------------------------------------------------
# Measurement
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Sample:
    """One measured configure: wall time and the largest process RSS."""

    wall_ms: float
    peak_rss_bytes: int | None


class ToolFailure(RuntimeError):
    """A tool command failed, timed out, or produced no build file."""


def measure(commands: Sequence[Sequence[str]], cwd: Path, env: Mapping[str, str], timeout: float) -> Sample:
    """Run the commands of one configure step under /usr/bin/time."""
    system = platform.system()
    config = RSS_CONFIG.get(system)
    wrapper = ["/usr/bin/time", config[0]] if config and Path("/usr/bin/time").is_file() else []
    wall = 0.0
    peaks: list[int] = []
    for command in commands:
        result = run_process([*wrapper, *command], cwd, timeout, env, use_tempfiles=True)
        if result.start_error or result.timed_out or result.returncode != 0:
            reason = result.start_error or ("timeout" if result.timed_out else f"exit {result.returncode}")
            tail = ANSI_RE.sub("", f"{result.stdout}\n{result.stderr}").strip().splitlines()
            tail = [line for line in tail if not re.match(r"^\s*\d+(\.\d+)?\s+[a-z]", line)][-15:]
            raise ToolFailure(f"{' '.join(command)}: {reason}\n" + "\n".join(tail))
        wall += result.seconds
        peak = parse_rss_output(system, result.stderr) if wrapper else None
        if peak is not None:
            peaks.append(peak)
    return Sample(wall * 1000.0, max(peaks, default=None))


def percentile(values: Sequence[float], fraction: float) -> float:
    """Nearest-rank percentile of a non-empty sequence."""
    if not values:
        raise ValueError("A percentile needs one value or more.")
    ordered = sorted(values)
    rank = max(1, math.ceil(fraction * len(ordered)))
    return ordered[rank - 1]


def summarize(values: Sequence[float]) -> dict[str, object] | None:
    if not values:
        return None
    return {
        "median_ms": round(statistics.median(values), 1),
        "p95_ms": round(percentile(values, 0.95), 1),
        "samples_ms": [round(value, 1) for value in values],
    }


def _require_build_file(layout: Layout) -> None:
    if not (layout.build / "build.ninja").is_file():
        raise ToolFailure(f"The configure step wrote no build.ninja in {layout.build}.")


def _require_edit(layout: Layout, serial: int) -> None:
    """Fail if no Ninja file has the new leaf definition. This detects a stale regeneration."""
    pattern = re.compile(rf"BENCH_EDIT={serial}(?!\d)")
    if not any(pattern.search(path.read_text(encoding="utf-8", errors="replace"))
               for path in layout.build.rglob("*.ninja")):
        raise ToolFailure(f"The reconfigure step did not apply leaf edit {serial} to the Ninja files.")


def verify_build(spec: ToolSpec, project: Project, layout: Layout, ninja: str,
                 env: Mapping[str, str], timeout: float) -> None:
    """Build the generated project with Ninja and run the executable."""
    jobs = os.environ.get("CARGO_BUILD_JOBS", "2")
    # Muon reruns itself from build.ninja, so Ninja runs in the build directory.
    result = run_process([ninja, "-C", str(layout.build), "-j", jobs, *spec.ninja_targets],
                         layout.build, timeout, env, use_tempfiles=True)
    if result.timed_out or result.returncode != 0:
        tail = "\n".join(f"{result.stdout}\n{result.stderr}".strip().splitlines()[-15:])
        raise ToolFailure(f"The build of the generated project failed.\n{tail}")
    name = project.executable.name
    roots = [layout.build, layout.source / "build"]
    candidates = [path for root in roots if root.is_dir() for path in root.rglob(name)
                  if path.is_file() and os.access(path, os.X_OK)]
    if not candidates:
        raise ToolFailure(f"The build produced no executable named {name}.")
    run = run_process([str(candidates[0])], layout.build, 30, env, use_tempfiles=True)
    if run.returncode != 0:
        raise ToolFailure(f"{name} exited with {run.returncode}.")


@dataclass
class ToolRun:
    """Mutable benchmark state of one tool for one project size."""

    spec: ToolSpec
    executable: str
    source: Path
    work: Path
    data_root: Path | None
    cold: list[Sample] = field(default_factory=list)
    warm: list[Sample] = field(default_factory=list)
    incremental: list[Sample] = field(default_factory=list)
    build_verified: bool | None = None
    error: str | None = None
    incremental_error: str | None = None

    def configure(self, base_env: Mapping[str, str], state: Path, build_name: str,
                  timeout: float) -> tuple[Sample, Layout, dict[str, str]]:
        """Configure a fresh build directory."""
        layout = Layout(self.source, self.work / build_name)
        # XMake and Premake can leave project-local state in the source tree.
        for stale in (layout.build, self.source / ".xmake", self.source / "build" / ".cache"):
            shutil.rmtree(stale, ignore_errors=True)
        layout.build.mkdir(parents=True)
        env = tool_environment(base_env, state, layout, self.spec.tool_id, self.data_root)
        sample = measure(self.spec.configure(self.executable, layout), self.source, env, timeout)
        _require_build_file(layout)
        return sample, layout, env


def bench_size(project: Project, runs: Sequence[ToolRun], base_env: Mapping[str, str], run_count: int,
               leaf_edit: str, ninja: str, check_build: bool, timeout: float,
               log: Callable[[str], None]) -> None:
    """Measure all tools for one project size. Rounds interleave the tools."""

    def guarded(run: ToolRun, step: Callable[[], None]) -> None:
        if run.error is None:
            try:
                step()
            except (ToolFailure, OSError) as exc:
                run.error = str(exc)
                log(f"  {run.spec.label}: FAILED: {exc}")

    def prime(run: ToolRun) -> None:
        _, layout, env = run.configure(base_env, run.work / "warm-state", "prime", timeout)
        if run.spec.tool_id == "wefti" and tree_bytes(Path(env["WEFTI_CACHE_DIR"])) == 0:
            raise ToolFailure("The probe cache stayed empty, so a warm run is not warm. Run `wefti doctor`.")
        if check_build:
            verify_build(run.spec, project, layout, ninja, env, timeout)
            run.build_verified = True

    log("  warm-up and prime")
    for run in runs:
        write_project(project, run.spec.build_format, run.source)
        guarded(run, lambda run=run: prime(run))

    for round_index in range(run_count):
        log(f"  round {round_index + 1}/{run_count}")
        for run in runs:

            def cold(run: ToolRun = run) -> None:
                state = run.work / "cold-state"
                shutil.rmtree(state, ignore_errors=True)
                run.cold.append(run.configure(base_env, state, "cold", timeout)[0])

            def warm(run: ToolRun = run) -> None:
                run.warm.append(run.configure(base_env, run.work / "warm-state", "warm", timeout)[0])

            guarded(run, cold)
            guarded(run, warm)

    log("  incremental leaf reconfigure")
    for run in runs:
        if run.error is not None:
            continue
        try:
            _, layout, env = run.configure(base_env, run.work / "warm-state", "incremental", timeout)
            commands = run.spec.regenerate(run.executable, layout)
            measure(commands, run.source, env, timeout)
            for serial in range(1, run_count + 1):
                edit_leaf(project, run.spec.build_format, run.source, leaf_edit, serial)
                run.incremental.append(measure(commands, run.source, env, timeout))
                _require_build_file(layout)
                if leaf_edit == "define":
                    _require_edit(layout, serial)
        except (ToolFailure, OSError) as exc:
            run.incremental = []
            run.incremental_error = str(exc)
            log(f"  {run.spec.label}: incremental reconfigure FAILED: {exc}")


# ---------------------------------------------------------------------------
# Install footprint
# ---------------------------------------------------------------------------


def tree_bytes(path: Path) -> int:
    """Sum the logical size of the regular files. Symbolic links count as zero."""
    if path.is_symlink():
        return 0
    if path.is_file():
        return path.stat().st_size
    total = 0
    for directory, _, names in os.walk(path):
        for name in names:
            entry = os.path.join(directory, name)
            if not name.startswith("._") and not os.path.islink(entry):
                total += os.path.getsize(entry)
    return total


def parse_otool_libraries(output: str) -> list[str]:
    """Return the non-system library paths of `otool -L` output."""
    libraries = []
    for line in output.splitlines()[1:]:
        name = line.strip().split(" (", 1)[0]
        if name and not name.startswith(("/usr/lib/", "/System/")):
            libraries.append(name)
    return libraries


def dynamic_libraries(binary: Path) -> set[Path]:
    """Non-system dynamic libraries that `binary` loads, found recursively (macOS)."""
    if platform.system() != "Darwin" or not shutil.which("otool"):
        return set()
    found: set[Path] = set()
    pending = [binary]
    while pending:
        current = pending.pop()
        result = run_process(["otool", "-L", str(current)], current.parent, 30, use_tempfiles=True)
        for name in parse_otool_libraries(result.stdout) if result.returncode == 0 else []:
            name = name.replace("@loader_path", str(current.parent))
            if name.startswith("@"):
                continue
            library = Path(name).resolve()
            if library != current and library.is_file() and library not in found:
                found.add(library)
                pending.append(library)
    return found


def package_root(binary: Path) -> Path | None:
    """Return the Homebrew keg or macOS application that contains `binary`."""
    parts = binary.parts
    for index, part in enumerate(parts):
        if part == "Cellar" and index + 2 < len(parts) - 1:
            return Path(*parts[: index + 3])
        if part.endswith(".app"):
            return Path(*parts[: index + 1])
    return None


def script_interpreter(script: Path) -> Path | None:
    """Return the interpreter of a `#!` script, or None for a native binary."""
    try:
        with script.open("rb") as handle:
            first = handle.readline(512)
    except OSError:
        return None
    if not first.startswith(b"#!"):
        return None
    words = first[2:].decode("utf-8", errors="replace").split()
    if not words:
        return None
    name = words[0]
    if Path(name).name == "env" and len(words) > 1:
        name = shutil.which(words[-1]) or words[-1]
    path = Path(name)
    return path.resolve() if path.is_file() else None


def _outside(paths: set[Path], roots: Sequence[Path]) -> list[Path]:
    return sorted(path for path in paths if not any(path.is_relative_to(root) for root in roots))


@dataclass(frozen=True)
class WeftiData:
    """CMake data in the install prefix, in the executable, or in the checkout."""

    directory: Path | None
    in_prefix: bool = False

    @property
    def override(self) -> Path | None:
        return None if self.in_prefix else self.directory


def wefti_runs_standalone(binary: Path) -> bool:
    """Check that Wefti can find its CMake data away from the checkout."""
    with tempfile.TemporaryDirectory(prefix="wefti-bench-doctor-") as temporary:
        isolated = Path(temporary).resolve()
        name = "wefti.exe" if binary.suffix.lower() == ".exe" else "wefti"
        probe = isolated / "sandbox" / "prefix" / "bin" / name
        probe.parent.mkdir(parents=True)
        try:
            shutil.copy2(binary, probe)
        except OSError:
            return False
        env = {
            key: os.environ[key]
            for key in ("PATH", "SYSTEMROOT", "WINDIR")
            if key in os.environ
        }
        for key in ("HOME", "USERPROFILE", "LOCALAPPDATA", "XDG_CACHE_HOME", "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME", "WEFTI_CACHE_DIR", "TMPDIR", "TEMP", "TMP"):
            directory = isolated / key.lower()
            directory.mkdir()
            env[key] = str(directory)
        result = run_process([probe, "doctor"], isolated, 60, env, use_tempfiles=True)
        if result.returncode != 0:
            return False
        for line in result.stdout.splitlines():
            if line.startswith("CMAKE_ROOT: "):
                root = Path(line.removeprefix("CMAKE_ROOT: ").strip())
                return root.is_absolute() and root.resolve().is_relative_to(isolated)
        return False


def wefti_data(binary: Path) -> WeftiData:
    """Find the data needed to run this Wefti executable."""
    beside = binary.parent.parent / "share" / "cmake-4.5"
    if beside.is_dir():
        return WeftiData(beside, in_prefix=True)
    if wefti_runs_standalone(binary):
        return WeftiData(None)
    for root in checkout_roots():
        candidate = root / "modules" / "cmake-4.5"
        if (candidate / CMAKE_DATA_MARKER).is_file():
            return WeftiData(candidate)
    raise ValueError("Cannot find the CMake data directory of Wefti.")


def _footprint(binary_bytes: int, binary_how: str, parts: Sequence[tuple[str, int]],
               total_how: str) -> dict[str, object]:
    total = sum(size for _, size in parts) if parts else None
    return {
        "binary_bytes": binary_bytes,
        "binary_mib": round(binary_bytes / MIB, 2),
        "binary_measurement": binary_how,
        "total_install_bytes": total,
        "total_install_mib": None if total is None else round(total / MIB, 2),
        "total_install_parts": [{"path": path, "bytes": size} for path, size in parts],
        "total_install_measurement": total_how,
    }


def measure_footprint(tool_id: str, executable: Path, data: WeftiData | None = None) -> dict[str, object]:
    """Measure the executable size and the installed size of one tool."""
    binary = executable.resolve()

    def part(path: Path) -> tuple[str, int]:
        return str(path), tree_bytes(path)

    if tool_id == "wefti":
        data = data if data is not None else wefti_data(binary)
        prefix = binary.parent.parent
        suffix = binary.suffix if binary.suffix.lower() == ".exe" else ""
        siblings = [binary.with_name(name + suffix) for name in ("wefti-lsp", "wefti-verify")]
        parts = [part(binary), *(part(path) for path in siblings if path.is_file() and not path.is_symlink())]
        if data.directory is not None:
            parts.append(part(data.directory))
        if data.in_prefix:
            extras = ("share/doc/wefti", "share/wefti", "share/man/man1/wefti.1", "share/man/man1/ccmake.1",
                      "share/bash-completion/completions/wefti", "share/zsh/site-functions/_wefti",
                      "share/fish/vendor_completions.d/wefti.fish")
            parts.extend(part(prefix / name) for name in extras if (prefix / name).exists())
            description = "wefti, non-symlink companion binaries beside it, and the prefix data/docs/completions"
        elif data.directory is None:
            description = "wefti with embedded CMake data"
            if len(parts) > 1:
                description += " and non-symlink companion binaries beside it"
        else:
            description = (
                "wefti, non-symlink companion binaries beside it, and the CMake data directory of the checkout"
            )
        return _footprint(binary.stat().st_size, "the wefti executable", parts, description)

    root = package_root(binary)
    interpreter = script_interpreter(binary)
    if interpreter is not None:
        runtime_root = package_root(interpreter)
        runtime = dynamic_libraries(interpreter)
        runtime_libraries = [path for path in runtime if path.name.startswith(("Python", "libpython"))]
        binary_bytes = sum(tree_bytes(path) for path in (binary, interpreter, *runtime_libraries))
        parts = []
        if root is not None and runtime_root is not None:
            parts = [part(root), part(runtime_root)]
            parts.extend(part(path) for path in _outside(runtime, (root, runtime_root)))
        total_how = ("the tool package tree, the interpreter package tree, and the other non-system libraries "
                     "of the interpreter. Libraries of Python extension modules are not included."
                     if parts else "unknown: the script or interpreter is not in a package tree")
        return _footprint(binary_bytes, "launcher script + interpreter executable + Python runtime library",
                          parts, total_how)

    libraries = dynamic_libraries(binary)
    if root is not None:
        parts = [part(root), *(part(path) for path in _outside(libraries, (root,)))]
        total_how = ("the package tree (Homebrew keg or application bundle) and the non-system dynamic "
                     "libraries outside it")
        if root.suffix == ".app":
            total_how += ". The CMake.org bundle also has the GUI, documentation, and two CPU architectures"
    else:
        prefix = binary.parent.parent
        data = [path for pattern in ("share/cmake-[0-9]*", "share/xmake") for path in prefix.glob(pattern)]
        data = [path for path in data if path.name.startswith(tool_id)]
        parts = [part(binary), *(part(path) for path in data), *(part(path) for path in sorted(libraries))]
        total_how = "the executable, its data directory under the prefix if one exists, and non-system libraries"
    return _footprint(binary.stat().st_size, "the resolved executable", parts, total_how)


# ---------------------------------------------------------------------------
# Discovery, report, and command line
# ---------------------------------------------------------------------------


def find_tool(spec: ToolSpec, overrides: Mapping[str, str], env: Mapping[str, str]) -> Path | None:
    """Return the executable of one tool, or None when it is not installed."""
    explicit = overrides.get(spec.tool_id)
    candidates: list[str] = []
    if explicit:
        candidates = [explicit]
    elif spec.tool_id == "wefti":
        candidates = [str(root / relative) for root in checkout_roots()
                      for relative in ("target/release/wefti", "target/stage/bin/wefti")]
    elif spec.tool_id == "cmake":
        # Only the CMake 4.5.1 oracle: a different `cmake` on PATH is not the reference.
        if env.get("WEFTI_ORACLE_CMAKE"):
            candidates.append(env["WEFTI_ORACLE_CMAKE"])
        candidates.extend(str(root / ORACLE_RELATIVE) for root in checkout_roots())
    else:
        located = shutil.which(spec.executable, path=env.get("PATH"))
        candidates = [located] if located else []
    for candidate in candidates:
        path = Path(candidate).expanduser()
        if path.is_file() and os.access(path, os.X_OK):
            return path.absolute()
    return None


def parse_version(tool_id: str, output: str) -> str:
    text = ANSI_RE.sub("", output)
    if tool_id == "wefti":
        match = re.search(r"^wefti (\S+)", text, re.MULTILINE)
        if match:
            return match.group(1)
    match = VERSION_RE.search(text)
    return match.group(0) if match else "unknown"


def tool_result(spec: ToolSpec, run: ToolRun | None, reason: str | None = None) -> dict[str, object]:
    """Convert one tool run into its JSON entry."""
    if run is None:
        return {"tool": spec.tool_id, "label": spec.label, "available": False,
                "cmake_compatible": spec.cmake_compatible, "status": "unavailable", "error": reason}
    peaks = [sample.peak_rss_bytes for sample in run.cold if sample.peak_rss_bytes is not None]
    peak = int(statistics.median(peaks)) if peaks else None
    status = "error" if run.error or run.incremental_error else "ok"
    return {
        "tool": spec.tool_id,
        "label": spec.label,
        "available": True,
        "cmake_compatible": spec.cmake_compatible,
        "status": status,
        "error": run.error,
        "incremental_error": run.incremental_error,
        "build_format": spec.build_format,
        "cold_configure": summarize([sample.wall_ms for sample in run.cold]),
        "warm_configure": summarize([sample.wall_ms for sample in run.warm]),
        "warm_label": spec.warm_label,
        "incremental_reconfigure": summarize([sample.wall_ms for sample in run.incremental]),
        "incremental_commands": [
            " ".join([spec.executable, *command[1:]])
            for command in spec.regenerate(spec.executable, Layout(Path("<src>"), Path("<build>")))
        ],
        "peak_rss_bytes": peak,
        "peak_rss_mib": None if peak is None else round(peak / MIB, 1),
        "build_verified": run.build_verified,
        "notes": spec.notes,
    }


def _cell(summary: object) -> str:
    if not isinstance(summary, dict):
        return "n/a"
    return f"{summary['median_ms']:.0f} / {summary['p95_ms']:.0f}"


def _number(value: object) -> str:
    return "n/a" if value is None else f"{value:.1f}"


def render_markdown(report: Mapping[str, object]) -> str:
    """Render the report as Markdown."""
    host = report["host"]
    tools = {entry["tool"]: entry for entry in report["tools"]}
    lines = [
        "# Build system configure benchmark",
        "",
        f"Date: {report['generated_at']}. Host: {host['system']} {host['machine']}. "
        f"Runs: {report['runs']}. Leaf edit: `{report['leaf_edit']}`.",
        "",
        "Times are `median / p95` in milliseconds. Lower is better. All tools write Ninja files.",
    ]
    loads = [host.get("load_average_start"), host.get("load_average_end")]
    busiest = max((load for load in loads if load is not None), default=None)
    if busiest is not None and host.get("cpu_count") and busiest > host["cpu_count"]:
        lines += ["", f"**Warning.** The load average was {busiest} on {host['cpu_count']} CPUs. "
                      "Do not publish these times. Run the benchmark again on an idle machine."]
    for size in report["sizes"]:
        lines += [
            "",
            f"## {size['targets']} targets ({size['libraries']} static libraries and 1 executable)",
            "",
            "| Tool | Version | Reads CMakeLists.txt | Cold configure | Warm configure "
            "| Leaf reconfigure | Peak RSS (MiB) | Binary (MiB) | Install (MiB) |",
            "|---|---|---|---:|---:|---:|---:|---:|---:|",
        ]
        for result in size["results"]:
            tool = tools[result["tool"]]
            compatible = "yes" if result["cmake_compatible"] else "no"
            if not result["available"]:
                lines.append(f"| {result['label']} | not installed | {compatible} "
                             "| n/a | n/a | n/a | n/a | n/a | n/a |")
                continue
            label = result["label"] + ("" if result["status"] == "ok" else " (failed)")
            footprint = tool.get("footprint") or {}
            lines.append(
                f"| {label} | {tool['version']} | {compatible} | {_cell(result['cold_configure'])} "
                f"| {_cell(result['warm_configure'])} | {_cell(result['incremental_reconfigure'])} "
                f"| {_number(result['peak_rss_mib'])} | {_number(footprint.get('binary_mib'))} "
                f"| {_number(footprint.get('total_install_mib'))} |"
            )
    lines += [
        "",
        "## How to read the table",
        "",
        "- Among the tools in this table, only Wefti and CMake read `CMakeLists.txt` files directly.",
        "- Cold configure starts with an empty build directory and empty user-level caches.",
        "- Warm configure starts with an empty build directory and the caches of an earlier configure. "
        "Wefti reuses its shared probe cache. CMake, Meson, and Muon have no cross-tree compiler probe cache.",
        "- Premake5 and GN do not probe the compiler. Their times are not equal work.",
        "- Peak RSS is the largest single process of the cold configure. This can be a compiler process.",
        "- Install size does not include Ninja or the compiler.",
        "",
        "## Tools",
        "",
    ]
    for tool in report["tools"]:
        if not tool["available"]:
            lines.append(f"- **{tool['label']}**: not installed.")
            continue
        footprint = tool.get("footprint") or {}
        lines.append(
            f"- **{tool['label']}**: {tool['notes']} Warm run: {tool['warm_label']}. "
            f"Binary: {footprint.get('binary_bytes', 'n/a')} bytes "
            f"({footprint.get('binary_measurement', 'not measured')}). "
            f"Install: {footprint.get('total_install_bytes', 'n/a')} bytes "
            f"({footprint.get('total_install_measurement', 'not measured')})."
        )
    failures = [
        (size["targets"], result) for size in report["sizes"] for result in size["results"]
        if result["available"] and result["status"] != "ok"
    ]
    if failures:
        lines += ["", "## Failures", ""]
        for targets, result in failures:
            message = (result.get("error") or result.get("incremental_error") or "").splitlines()
            lines.append(f"- {result['label']}, {targets} targets: {message[0] if message else 'unknown error'}")
    return "\n".join(lines) + "\n"


def parse_targets(values: Sequence[str] | None) -> list[int]:
    if not values:
        return list(DEFAULT_TARGETS)
    targets: list[int] = []
    for value in values:
        for item in value.split(","):
            number = int(item)
            if not 2 <= number <= MAX_TARGETS:
                raise ValueError(f"--targets must be from 2 to {MAX_TARGETS}.")
            if number not in targets:
                targets.append(number)
    return targets


def parse_arguments(argv: Sequence[str] | None) -> argparse.Namespace:
    ids = [spec.tool_id for spec in TOOLS]
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--targets", action="append", help="Target counts. Repeat or use commas (default 100,500).")
    parser.add_argument("--runs", type=int, default=DEFAULT_RUNS, help="Measured runs of each step (default 5).")
    parser.add_argument("--tools", default=",".join(ids), help=f"Comma list from: {', '.join(ids)}.")
    parser.add_argument("--wefti", help="Wefti executable (default target/release/wefti, then target/stage).")
    parser.add_argument("--cmake", help="CMake 4.5.1 executable (default $WEFTI_ORACLE_CMAKE).")
    parser.add_argument("--tool-path", action="append", default=[], metavar="ID=PATH",
                        help="Override the executable of one tool.")
    parser.add_argument("--leaf-edit", choices=LEAF_EDITS, default="define",
                        help="Add a compile definition (default) or only a comment to the leaf build file.")
    parser.add_argument("--no-verify-build", dest="verify_build", action="store_false",
                        help="Do not build and run each generated project before the measurements.")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT, help="Seconds for each command.")
    parser.add_argument("--work-dir", type=Path, help="Parent of the temporary work directory.")
    parser.add_argument("--out-json", type=Path, help="Write the JSON receipt.")
    parser.add_argument("--out-md", type=Path, help="Write the Markdown report.")
    args = parser.parse_args(argv)
    try:
        args.targets = parse_targets(args.targets)
    except ValueError as exc:
        parser.error(str(exc))
    if args.runs < 1:
        parser.error("--runs must be 1 or more.")
    args.tools = [item for item in args.tools.split(",") if item]
    unknown = sorted(set(args.tools) - set(ids))
    if unknown:
        parser.error(f"Unknown tools: {', '.join(unknown)}.")
    overrides: dict[str, str] = {}
    for item in args.tool_path:
        tool_id, separator, path = item.partition("=")
        if not separator or tool_id not in ids or not path:
            parser.error(f"--tool-path needs ID=PATH, not {item!r}.")
        overrides[tool_id] = path
    for tool_id in ("wefti", "cmake"):
        if getattr(args, tool_id):
            overrides[tool_id] = getattr(args, tool_id)
    args.overrides = overrides
    return args


def git_commit() -> str | None:
    try:
        result = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True,
                                text=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return result.stdout.strip() or None


def file_sha256(path: Path) -> str | None:
    """Return the SHA-256 digest of a file, or None when the file is unreadable."""
    digest = hashlib.sha256()
    try:
        with path.open("rb") as stream:
            for block in iter(lambda: stream.read(1 << 20), b""):
                digest.update(block)
    except OSError:
        return None
    return digest.hexdigest()


def load_average() -> float | None:
    try:
        return round(os.getloadavg()[0], 2)
    except (AttributeError, OSError):
        return None


def run_benchmark(args: argparse.Namespace, log: Callable[[str], None]) -> dict[str, object]:
    base_env = benchmark_env(dict(os.environ))
    # One explicit compiler for all tools. This also stops automatic compiler cache wrappers.
    for key, name in (("CC", "cc"), ("CXX", "c++")):
        compiler = base_env.get(key) or shutil.which(name, path=base_env.get("PATH"))
        if compiler:
            base_env[key] = compiler
    ninja = shutil.which("ninja", path=base_env.get("PATH"))
    if ninja is None:
        raise ValueError("Ninja is not on PATH. All tools need it.")

    selected = [spec for spec in TOOLS if spec.tool_id in args.tools]
    executables: dict[str, Path] = {}
    data_roots: dict[str, Path | None] = {}
    tools: list[dict[str, object]] = []
    for spec in selected:
        path = find_tool(spec, args.overrides, os.environ)
        entry: dict[str, object] = {
            "tool": spec.tool_id, "label": spec.label, "available": path is not None,
            "cmake_compatible": spec.cmake_compatible, "notes": spec.notes, "warm_label": spec.warm_label,
        }
        tools.append(entry)
        if path is None:
            log(f"{spec.label}: not installed")
            continue
        if spec.tool_id == "wefti" and path.stem != "wefti":
            raise ValueError(f"Name the Wefti executable `wefti`, not `{path.name}`. "
                             "Another name selects compatibility mode, which has no probe cache.")
        executables[spec.tool_id] = path
        data_roots[spec.tool_id] = None
        data = None
        version_env = dict(base_env)
        if spec.tool_id == "wefti":
            data = wefti_data(path.resolve())
            data_roots["wefti"] = data.override
            version_env.pop("WEFTI_VENDORED_DATA_ROOT", None)
            if data.override is not None:
                version_env["WEFTI_VENDORED_DATA_ROOT"] = str(data.override)
        version = run_process([str(path), *spec.version_args], ROOT, 60, version_env, use_tempfiles=True)
        entry["path"] = str(path)
        entry["version"] = parse_version(spec.tool_id, f"{version.stdout}\n{version.stderr}")
        entry["footprint"] = measure_footprint(spec.tool_id, path, data)
        log(f"{spec.label}: {entry['version']} at {path}")

    load_at_start = load_average()
    sizes: list[dict[str, object]] = []
    with tempfile.TemporaryDirectory(prefix="wefti-bench-alt-", dir=args.work_dir) as temporary:
        base = Path(temporary).resolve()
        for target_count in args.targets:
            log(f"{target_count} targets")
            project = build_project(target_count)
            runs = {
                spec.tool_id: ToolRun(
                    spec, str(executables[spec.tool_id]),
                    base / str(target_count) / spec.tool_id / "src",
                    base / str(target_count) / spec.tool_id, data_roots[spec.tool_id],
                )
                for spec in selected if spec.tool_id in executables
            }
            bench_size(project, list(runs.values()), base_env, args.runs, args.leaf_edit, ninja,
                       args.verify_build, args.timeout, log)
            sizes.append({
                "targets": target_count,
                "libraries": len(project.libraries),
                "chain_length": CHAIN_LENGTH,
                "results": [tool_result(spec, runs.get(spec.tool_id), "not installed") for spec in selected],
            })
            shutil.rmtree(base / str(target_count), ignore_errors=True)

    return {
        "schema": SCHEMA,
        "generated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "commit": git_commit(),
        "binary_sha256": file_sha256(executables["wefti"].resolve()) if "wefti" in executables else None,
        "host": {"system": platform.system(), "release": platform.release(), "machine": platform.machine(),
                 "cpu_count": os.cpu_count(), "load_average_start": load_at_start,
                 "load_average_end": load_average()},
        "compilers": {"CC": base_env.get("CC"), "CXX": base_env.get("CXX")},
        "ninja": ninja,
        "runs": args.runs,
        "leaf_edit": args.leaf_edit,
        "verify_build": args.verify_build,
        "percentile_method": "nearest rank",
        "tools": tools,
        "sizes": sizes,
    }


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_arguments(argv)
    try:
        report = run_benchmark(args, lambda message: print(message, file=sys.stderr, flush=True))
    except (OSError, ValueError) as exc:
        print(f"bench_alternatives: {exc}", file=sys.stderr)
        return 2
    markdown = render_markdown(report)
    for path, content in ((args.out_json, json.dumps(report, indent=2) + "\n"), (args.out_md, markdown)):
        if path is not None:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
    print(markdown, end="")
    failed = any(result["available"] and result["status"] != "ok"
                 for size in report["sizes"] for result in size["results"])
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())

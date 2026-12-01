#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests for codemodel normalization and Ninja phony canonicalization."""

from __future__ import annotations

import copy
from itertools import permutations
from pathlib import Path
import sys
import tempfile
import unittest

CORPUS_DIR = Path(__file__).resolve().parent
MEASURE_DIR = CORPUS_DIR.parent / "measure"
sys.path.insert(0, str(CORPUS_DIR))
sys.path.insert(0, str(MEASURE_DIR))

import ninja_canon
import normalize


class NormalizeCodemodelDependenciesTest(unittest.TestCase):
    def test_sorts_inlined_target_dependencies_without_abstract_ties(self) -> None:
        codemodel_a = {
            "configurations": [
                {
                    "name": "",
                    "targets": [
                        {
                            "id": "check::@6890427a",
                            "name": "check",
                            "jsonFile": {
                                "id": "check::@6890427a",
                                "name": "check",
                                "dependencies": [
                                    {"id": "test_object::@6890427a", "backtrace": 2},
                                    {"id": "test_array::@6890427a", "backtrace": 1},
                                    {"id": "test_dump::@6890427a", "backtrace": 3},
                                ],
                            },
                        }
                    ],
                }
            ]
        }
        codemodel_b = {
            "configurations": [
                {
                    "name": "",
                    "targets": [
                        {
                            "id": "check::@6890427a",
                            "name": "check",
                            "jsonFile": {
                                "id": "check::@6890427a",
                                "name": "check",
                                "dependencies": [
                                    {"id": "test_dump::@6890427a", "backtrace": 3},
                                    {"id": "test_array::@6890427a", "backtrace": 1},
                                    {"id": "test_object::@6890427a", "backtrace": 2},
                                ],
                            },
                        }
                    ],
                }
            ]
        }

        norm_a = normalize.normalize_codemodel_abstract_target_ties(
            codemodel_a, dir_data_key="jsonFile"
        )
        norm_b = normalize.normalize_codemodel_abstract_target_ties(
            codemodel_b, dir_data_key="jsonFile"
        )
        self.assertEqual(norm_a, norm_b)
        deps = norm_a["configurations"][0]["targets"][0]["jsonFile"]["dependencies"]
        self.assertEqual(
            [dep["id"] for dep in deps],
            ["test_array::@6890427a", "test_dump::@6890427a", "test_object::@6890427a"],
        )

    def test_sorts_dependencies_alongside_abstract_target_tie_breaking(self) -> None:
        codemodel = {
            "configurations": [
                {
                    "name": "",
                    "abstractTargets": [
                        {
                            "id": "pkg::@b",
                            "name": "pkg",
                            "dependencies": [{"id": "z::@1"}, {"id": "a::@1"}],
                        },
                        {
                            "id": "pkg::@a",
                            "name": "pkg",
                            "dependencies": [{"id": "m::@1"}, {"id": "b::@1"}],
                        },
                    ],
                    "projects": [{"name": "demo", "abstractTargetIndexes": [0, 1]}],
                    "directories": [{"abstractTargetIndexes": [0, 1]}],
                    "targets": [
                        {
                            "id": "app::@1",
                            "name": "app",
                            "dependencies": [{"id": "pkg::@b"}, {"id": "pkg::@a"}],
                        }
                    ],
                }
            ]
        }
        result = normalize.normalize_codemodel_abstract_target_ties(codemodel)
        cfg = result["configurations"][0]
        self.assertEqual([t["id"] for t in cfg["abstractTargets"]], ["pkg::@a", "pkg::@b"])
        self.assertEqual(
            [d["id"] for d in cfg["abstractTargets"][0]["dependencies"]],
            ["b::@1", "m::@1"],
        )
        self.assertEqual(
            [d["id"] for d in cfg["targets"][0]["dependencies"]],
            ["pkg::@a", "pkg::@b"],
        )

    def test_sorts_order_dependencies_symmetrically(self) -> None:
        codemodel = {
            "configurations": [
                {
                    "name": "Debug",
                    "targets": [
                        {
                            "id": "app::@1",
                            "name": "app",
                            "jsonFile": {
                                "id": "app::@1",
                                "name": "app",
                                "orderDependencies": [
                                    {"id": "z_gen::@1"},
                                    {"id": "a_gen::@1"},
                                ],
                            },
                        }
                    ],
                }
            ]
        }
        result = normalize.normalize_codemodel_abstract_target_ties(codemodel)
        order_deps = result["configurations"][0]["targets"][0]["jsonFile"]["orderDependencies"]
        self.assertEqual([d["id"] for d in order_deps], ["a_gen::@1", "z_gen::@1"])


def frame(file: str, line: int, command: str, parent: tuple | None = None) -> tuple:
    return (file, line, command, parent)


ROOT = frame("CMakeLists.txt", 3, "add_executable")
INSTALL = frame("CMakeLists.txt", 4, "install")
INCLUDE = frame("CMakeLists.txt", 5, "include")
CALL = frame("mods/call.cmake", 2, "wrap", INCLUDE)
DEPENDENCY_FRAMES = {
    "a::@1": frame("mods/a.cmake", 1, "target_link_libraries", CALL),
    "b::@1": frame("mods/b.cmake", 7, "add_dependencies", frame("mods/b.cmake", 9, "link_b")),
    "c::@1": frame("CMakeLists.txt", 8, "target_link_libraries"),
    "d::@1": CALL,
}
# These nodes come after dependencies[]. They share files and parents with it.
SOURCE = frame("mods/a.cmake", 12, "target_sources", CALL)
DEFINE = frame("mods/late.cmake", 1, "target_compile_definitions")


def cmake_target(order: list[str], frames: dict[str, tuple] = DEPENDENCY_FRAMES) -> dict:
    """Make a target reply as CMake BacktraceData::Add makes it."""
    files: list[str] = []
    commands: list[str] = []
    nodes: list[dict] = []
    seen: dict[int, int] = {}

    def intern(table: list[str], value: str) -> int:
        if value not in table:
            table.append(value)
        return table.index(value)

    def add(context: tuple) -> int:
        if id(context) in seen:
            return seen[id(context)]
        file, line, command, parent = context
        node = {"file": intern(files, file), "line": line, "command": intern(commands, command)}
        if parent is not None:
            node["parent"] = add(parent)
        seen[id(context)] = len(nodes)
        nodes.append(node)
        return seen[id(context)]

    target = {"id": "app::@1", "name": "app", "backtrace": add(ROOT)}
    target["install"] = {"destinations": [{"path": "bin", "backtrace": add(INSTALL)}]}
    target["dependencies"] = [{"id": i, "backtrace": add(frames[i])} for i in order]
    target["linkLibraries"] = [{"id": i, "backtrace": add(frames[i])} for i in sorted(order)]
    target["sources"] = [{"path": "main.c", "backtrace": add(SOURCE)}]
    target["compileGroups"] = [{
        "defines": [{"define": "X", "backtrace": add(DEFINE)}],
        "languageStandard": {"standard": "11", "backtraces": [add(DEPENDENCY_FRAMES["a::@1"])]},
    }]
    target["backtraceGraph"] = {"commands": commands, "files": files, "nodes": nodes}
    return target


def normalized_target(target: dict) -> dict:
    codemodel = {"configurations": [{"targets": [{"id": target["id"], "jsonFile": target}]}]}
    result = normalize.normalize_codemodel_abstract_target_ties(codemodel, dir_data_key="jsonFile")
    return result["configurations"][0]["targets"][0]["jsonFile"]


class NormalizeDependencyBacktraceTest(unittest.TestCase):
    ORDER = ["c::@1", "b::@1", "d::@1", "a::@1"]

    def test_every_dependency_order_gives_the_sorted_order_reply(self) -> None:
        expected = cmake_target(sorted(DEPENDENCY_FRAMES))
        for order in permutations(DEPENDENCY_FRAMES):
            with self.subTest(order=order):
                target = cmake_target(list(order))
                original = copy.deepcopy(target)
                self.assertEqual(normalized_target(target), expected)
                self.assertEqual(target, original)

    def test_a_different_dependency_backtrace_stays_different(self) -> None:
        a = DEPENDENCY_FRAMES["a::@1"]
        wrong = {
            "line": frame(a[0], a[1] + 1, a[2], CALL),
            "command": frame(a[0], a[1], "add_dependencies", CALL),
            "file": frame("mods/other.cmake", a[1], a[2], CALL),
            "missing node": frame(a[0], a[1], a[2], INCLUDE),
            "extra node": frame(a[0], a[1], a[2], frame("mods/x.cmake", 1, "x", CALL)),
        }
        expected = normalized_target(cmake_target(self.ORDER))
        for name, context in wrong.items():
            with self.subTest(name):
                frames = {**DEPENDENCY_FRAMES, "a::@1": context}
                self.assertNotEqual(normalized_target(cmake_target(self.ORDER, frames)), expected)

    def test_node_order_alone_can_show_a_mismatch(self) -> None:
        # One file and one command, so files[] and commands[] match every order.
        frames = {
            f"{name}::@1": frame("CMakeLists.txt", line, "add_executable")
            for line, name in enumerate("abc", start=20)
        }
        target = cmake_target(["c::@1", "a::@1", "b::@1"], frames)
        # The graph has the order c, a, b. Emit another order in dependencies[].
        target["dependencies"].reverse()
        self.assertEqual(normalized_target(target)["backtraceGraph"], target["backtraceGraph"])

    def test_a_graph_that_does_not_match_the_emitted_order_does_not_change(self) -> None:
        def dependencies_in_another_order() -> dict:
            target = cmake_target(self.ORDER)
            target["dependencies"].reverse()
            return target

        def table_out_of_order(key: str) -> dict:
            target = cmake_target(self.ORDER)
            table = target["backtraceGraph"][f"{key}s"]
            # Swap two entries that dependencies[] added, and keep each value.
            first, second = (1, 2) if key == "file" else (2, 3)
            table[first], table[second] = table[second], table[first]
            swap = {first: second, second: first}
            for node in target["backtraceGraph"]["nodes"]:
                node[key] = swap.get(node[key], node[key])
            return target

        def parent_out_of_range() -> dict:
            target = cmake_target(self.ORDER)
            target["backtraceGraph"]["nodes"][-1]["parent"] = 99
            return target

        for name, target in (
            ("dependency order", dependencies_in_another_order()),
            ("files", table_out_of_order("file")),
            ("commands", table_out_of_order("command")),
            ("invalid parent", parent_out_of_range()),
        ):
            with self.subTest(name):
                result = normalized_target(target)
                self.assertEqual(result["backtraceGraph"], target["backtraceGraph"])
                self.assertEqual(
                    result["dependencies"],
                    sorted(target["dependencies"], key=lambda dep: dep["id"]),
                )
                self.assertNotEqual(result, cmake_target(sorted(DEPENDENCY_FRAMES)))


class NinjaCanonPhonyOrderingTest(unittest.TestCase):
    def test_phony_inputs_are_sorted_while_rule_inputs_preserve_order(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            b1 = root / "b1"
            b2 = root / "b2"
            b1.mkdir()
            b2.mkdir()
            (b1 / "build.ninja").write_text(
                "rule LINK\n  command = cc $in -o $out\n"
                "build app: LINK b.o a.o\n"
                "build check: phony CMakeFiles/check test_object test_array\n",
                encoding="utf-8",
            )
            (b2 / "build.ninja").write_text(
                "rule LINK\n  command = cc $in -o $out\n"
                "build app: LINK b.o a.o\n"
                "build check: phony test_array CMakeFiles/check test_object\n",
                encoding="utf-8",
            )
            rows1 = ninja_canon.canonicalize(ninja_canon.Normalizer(b1))
            rows2 = ninja_canon.canonicalize(ninja_canon.Normalizer(b2))
            self.assertEqual(rows1, rows2)

            app_row = next(r for r in rows1 if r["outputs"] == ["<build>/app"])
            self.assertEqual(app_row["inputs"], ["<build>/b.o", "<build>/a.o"])
            check_row = next(r for r in rows1 if r["outputs"] == ["<build>/check"])
            self.assertEqual(
                check_row["inputs"],
                ["<build>/CMakeFiles/check", "<build>/test_array", "<build>/test_object"],
            )


if __name__ == "__main__":
    unittest.main()

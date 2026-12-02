#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Check the staged Wefti and language server entry points."""

import argparse
import json
import os
from pathlib import Path
import queue
import re
import shutil
import subprocess
import tempfile
import threading
import time


PROJECT = """cmake_minimum_required(VERSION 4.5)
project(DailyUx LANGUAGES NONE)
include(settings.cmake)
message(STATUS "configure output belongs outside the protocol")
add_library(component INTERFACE)
add_library(Demo::component ALIAS component)
set(component visible)
get_property(result CACHE EDITABLE PROPERTY STRINGS)
file(WRITE "${CMAKE_BINARY_DIR}/marker.txt" "configure")
"""
SETTINGS = """string(CONCAT EVALUATED "from-" "disk")
set(EDITABLE saved CACHE STRING "Choice for the fixture")
mark_as_advanced(EDITABLE)
set_property(CACHE EDITABLE PROPERTY STRINGS first second)
"""


def check_cli(native, oracle, source, root, env):
    done = root / "configure"
    log = root / "exec.jsonl"
    options = ["-S", source, "-B", done, "-G", "Ninja"]
    def run(binary, *args, check=True, **changes):
        return subprocess.run([binary, *args], cwd=root, env=env | changes,
                              capture_output=True, check=check, timeout=30)

    run(native, *options, WEFTI_EXEC_LOG=str(log))
    aliases = {}
    for name in ("cmake", "ctest", "cpack"):
        alias = root / f"{name}{native.suffix}"
        try:
            alias.symlink_to(native.resolve())
        except OSError:
            if os.name != "nt":
                raise
            shutil.copy2(native, alias)
        run(alias, "--version", WEFTI_EXEC_LOG=str(log))
        aliases[name] = alias
    records = [json.loads(line) for line in log.read_text().splitlines()]
    assert [(entry["tool"], entry["persona"]) for entry in records] == [
        ("cmake", "native"), *((name, "compat") for name in aliases)
    ], records
    assert b"wefti explain" in run(native, "--help").stdout
    assert b"wefti extensions" in run(native, "--help").stdout
    assert b"wefti extensions" not in run(aliases["cmake"], "--help").stdout

    preload = root / "external-cache.cmake"
    preload.write_text("message(FATAL_ERROR [[Do not evaluate this file]])\n", encoding="utf-8")
    denied = run(native, "-S", source, "-B", root / "strict", "-G", "Ninja",
                 "-C", preload, "--hermetic=strict", check=False)
    assert denied.returncode == 1 and b"WEFTI_HERMETIC_READ" in denied.stderr, denied
    assert b"Do not evaluate this file" not in denied.stderr, denied

    script = root / "args.cmake"
    script.write_text('message("${CMAKE_ARGV3}|${CMAKE_ARGV4}|${CMAKE_ARGV5}")\n', encoding="utf-8")
    arguments = ["-P", script, "--", "--profile", "with spaces"]
    assert run(native, *arguments).stderr == run(oracle, *arguments).stderr
    assert run(aliases["cmake"], *arguments).stderr == run(oracle, *arguments).stderr

    explained_target = run(native, "explain", "Demo::component", "-B", done,
                           "--target", "--json", "--filter", "missing")
    target = json.loads(explained_target.stdout)
    assert target["schema"] == "wefti-explain-v1", target
    assert target["name"] == "Demo::component" and target["details"]["target"] == "component", target
    assert target["details"]["alias_definition"]["path"] == (source / "CMakeLists.txt").as_posix(), target
    variable = json.loads(run(native, "explain", "EDITABLE", "-B", done, "--var", "--json").stdout)
    cache = variable["details"]["cache"]
    assert cache["advanced"] is True and cache["help"] == "Choice for the fixture", cache
    assert cache["strings"] == ["first", "second"], cache
    ambiguous = run(native, "explain", "component", "-B", done, "--json", check=False)
    assert ambiguous.returncode == 1 and b"ambiguous" in ambiguous.stdout, ambiguous
    source.joinpath("CMakeLists.txt").write_text(
        PROJECT + "execute_process(COMMAND never-run-me RESULT_VARIABLE result)\n",
        encoding="utf-8",
    )
    partial = run(native, "explain", "Demo::component", "-B", done, "--target", "--json")
    def denials(result):
        count = re.search(rb"denied ([0-9]+) subprocess", result.stderr)
        return int(count.group(1)) if count else 0

    assert denials(partial) == denials(explained_target) + 1, partial
    assert json.loads(partial.stdout)["details"]["provisional"] is True, partial
    assert source.joinpath("settings.cmake").read_text(encoding="utf-8") == SETTINGS
    assert done.joinpath("marker.txt").read_text(encoding="utf-8") == "configure"

    profiles = root / "native-profile"
    run(native, *options, WEFTI_PROFILE=str(profiles))
    current = (profiles / "current").read_text(encoding="utf-8")
    assert re.fullmatch(r"run-[0-9-]+\n", current), current
    profiles /= current.rstrip("\n")
    profile = json.loads(profiles.joinpath("trace.json").read_bytes())
    assert profiles.joinpath("flamegraph.html").is_file() and profile
    assert b"invocation wall time" in run(native, *options, "--profile").stderr
    source.joinpath("CMakeLists.txt").write_text(PROJECT + "messgae(WARNING typo)\n", encoding="utf-8")
    rich = run(native, *options, "--diagnostics=rich", check=False, CLICOLOR_FORCE="1")
    assert rich.returncode and b"\x1b[" in rich.stderr and b"Use `message`" in rich.stderr, rich
    compat = run(native, *options, "--diagnostics=rich", check=False, WEFTI_ORACLE_MODE="1")
    assert compat.returncode == 1 and b"Unknown argument --diagnostics=rich" in compat.stderr, compat
    source.joinpath("CMakeLists.txt").write_text(PROJECT, encoding="utf-8")


def check_replay(native, root, env):
    source = root / "replay"
    leaf = source / "leaf" / "CMakeLists.txt"
    leaf.parent.mkdir(parents=True)
    leaf.write_text("set(LEAF value)\n", encoding="utf-8")
    source.joinpath("CMakeLists.txt").write_text(
        "cmake_minimum_required(VERSION 4.5)\n"
        "project(Replay LANGUAGES NONE)\n"
        "add_subdirectory(leaf)\n"
        "add_library(example INTERFACE)\n"
        "set_property(TARGET example PROPERTY C_STANDARD 17)\n"
        "get_target_property(query example CXX_STANDARD)\n"
        "get_target_property(query example C_STANDRD)\n"
        "message(WARNING [[Live warning]])\n",
        encoding="utf-8",
    )

    for style in ("cmake", "rich"):
        build = root / f"replay-{style}"
        command = [native, "-S", source, "-B", build, "-G", "Ninja", f"--diagnostics={style}"]
        measure_env = env | {"WEFTI_MEASURE_REPLAY": "1"}
        # Cold configure populates the configure journal and R0 no-op record.
        subprocess.run(command, cwd=root, env=measure_env,
                       capture_output=True, check=True, timeout=30)
        # With R0 disabled, directory-level region replay must replay leaf/ and preserve warnings.
        region_env = measure_env | {"WEFTI_NOOP": "0"}
        for _ in range(2):
            result = subprocess.run(command, cwd=root, env=region_env,
                                    capture_output=True, check=True, timeout=30)
        report = json.loads(build.joinpath("CMakeFiles/wefti/replay-result.v1.json").read_bytes())
        assert leaf.as_posix() in report["replayed"], report
        assert b"Live warning" in result.stderr, result
        if style == "rich":
            assert b"message(WARNING [[Live warning]])" in result.stderr, result
            assert b'Unknown target property "C_STANDRD"' in result.stderr, result
            assert b'Unknown target property "CXX_STANDARD"' not in result.stderr, result
        # Refresh the R0 record, then verify an unchanged configure hits R0 and preserves warnings.
        subprocess.run(command, cwd=root, env=measure_env,
                       capture_output=True, check=True, timeout=30)
        noop_report = build / "CMakeFiles/wefti/noop-result.v1.json"
        noop_report.unlink(missing_ok=True)
        noop_result = subprocess.run(command, cwd=root, env=measure_env,
                                     capture_output=True, check=True, timeout=30)
        why = json.loads(build.joinpath("CMakeFiles/wefti/why.v1.json").read_bytes())
        noop = json.loads(noop_report.read_bytes()) if noop_report.is_file() else {}
        assert why.get("mode") == "noop" and noop.get("check") == "hit", (why, noop)
        assert b"Live warning" in noop_result.stderr, noop_result
        if style == "rich":
            assert b"message(WARNING [[Live warning]])" in noop_result.stderr, noop_result
            assert b'Unknown target property "C_STANDRD"' in noop_result.stderr, noop_result
            assert b'Unknown target property "CXX_STANDARD"' not in noop_result.stderr, noop_result



def check_install_replay(native, root, env):
    source = root / "install-source"
    early = source / "early"
    leaf = source / "leaf"
    build = root / "install-build"
    early.mkdir(parents=True)
    leaf.mkdir()
    top = source / "CMakeLists.txt"
    project = ("cmake_minimum_required(VERSION 4.5)\nproject(InstallReplay C)\n"
               "set(unrelated before)\nset(destination lib)\n"
               "set(CMAKE_INSTALL_DEFAULT_COMPONENT_NAME Unspecified)\n"
               "set(sources first.c second.c)\nadd_subdirectory(early)\nadd_subdirectory(leaf)\n"
               "install(EXPORT exported DESTINATION cmake)\n")
    top.write_text(project, encoding="utf-8")
    (early / "CMakeLists.txt").write_text("", encoding="utf-8")
    for file in ("first.c", "second.c", "extra.c", "core.h"):
        (leaf / file).write_text("/* replay fixture */\n", encoding="utf-8")
    entry = leaf / "CMakeLists.txt"
    entry.write_text(
        "add_library(core STATIC)\n"
        "target_sources(core PRIVATE ${sources})\n"
        "set_target_properties(core PROPERTIES PUBLIC_HEADER core.h)\n"
        'install(TARGETS core EXPORT exported ARCHIVE DESTINATION "${destination}" '
        "PUBLIC_HEADER DESTINATION include)\n"
        "add_library(extra STATIC extra.c)\n"
        'install(TARGETS extra ARCHIVE DESTINATION "${destination}")\n',
        encoding="utf-8",
    )
    run_env = env | {"WEFTI_MEASURE_REPLAY": "1"}
    report_path = build / "CMakeFiles/wefti/replay-result.v1.json"
    def run(*args, **flags):
        return subprocess.run(
            [native, *args], cwd=root, env=run_env | flags, capture_output=True,
            check=True, timeout=45,
        )

    def configure(**flags):
        run("-S", source, "-B", build, "-G", "Ninja", **flags)
        return json.loads(report_path.read_bytes())["replayed"]

    configure()
    project = project.replace("set(unrelated before)", "set(unrelated after)")
    top.write_text(project, encoding="utf-8")
    assert entry.as_posix() in configure(), "The install leaf did not replay."
    (early / "earlier.c").write_text("/* earlier target */\n", encoding="utf-8")
    (early / "CMakeLists.txt").write_text(
        "add_library(earlier STATIC earlier.c)\n"
        "install(TARGETS earlier EXPORT exported ARCHIVE DESTINATION early-lib)\n",
        encoding="utf-8",
    )
    assert entry.as_posix() in configure(), "The install leaf did not rebase."
    script = leaf.name + "/cmake_install.cmake"
    replayed = (build / script).read_bytes()
    ninja = (build / "build.ninja").read_bytes()
    export_dir = build / "CMakeFiles/Export"

    def exports():
        return {file.relative_to(export_dir): file.read_bytes() for file in export_dir.rglob("*.cmake")}

    replay_exports = exports()
    configure(WEFTI_NO_INCREMENTAL="1")
    assert replayed == (build / script).read_bytes()
    assert ninja == (build / "build.ninja").read_bytes()
    assert replay_exports and replay_exports == exports()
    project = project.replace("set(destination lib)", "set(destination changed-lib)")
    top.write_text(project, encoding="utf-8")
    assert entry.as_posix() not in configure()
    assert b"changed-lib" in (build / script).read_bytes()
    project = project.replace("CMAKE_INSTALL_DEFAULT_COMPONENT_NAME Unspecified",
                              "CMAKE_INSTALL_DEFAULT_COMPONENT_NAME part")
    top.write_text(project, encoding="utf-8")
    assert entry.as_posix() not in configure()
    assert b'COMPONENT STREQUAL "part"' in (build / script).read_bytes()
    run("--build", build, "--parallel", "2")
    installed = root / "install-prefix"
    run("--install", build, "--prefix", installed)
    assert (installed / "include/core.h").is_file()
    assert list(installed.joinpath("early-lib").iterdir())
    assert len(list(installed.joinpath("changed-lib").iterdir())) == 2

def check_rich_source_reuse(native, root, env):
    source = root / "rich-source"
    source.mkdir()
    warning = "message(WARNING [[Repeat warning]])"
    warnings = 20
    source.joinpath("CMakeLists.txt").write_text(
        "cmake_minimum_required(VERSION 4.5)\nproject(Repeated LANGUAGES NONE)\n#"
        + ("x" * 900_000) + "\n" + ((warning + "\n") * warnings),
        encoding="utf-8",
    )
    command = [native, "-S", source, "-B", root / "rich-source-build",
               "-G", "Ninja", "--diagnostics=rich"]
    result = subprocess.run(command, cwd=root, env=env,
                            capture_output=True, check=True, timeout=30)
    assert result.stderr.count(warning.encode()) == warnings, result



class Protocol:
    def __init__(self, process):
        self.process = process
        self.registrations = []
        self.incoming = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        try:
            while True:
                header = self.process.stdout.readline()
                if not header:
                    break
                prefix = b"Content-Length: "
                assert header.startswith(prefix), header
                assert self.process.stdout.readline() == b"\r\n"
                payload = self.process.stdout.read(int(header[len(prefix):]))
                self.incoming.put(json.loads(payload))
            self.incoming.put(EOFError("The server closed stdout."))
        except Exception as error:
            self.incoming.put(error)

    def send(self, method, params=None, request=False):
        data = {"jsonrpc": "2.0", "method": method, "params": params}
        if request:
            self.next_id += 1
            data["id"] = self.next_id
        self.write(data)

    def write(self, data):
        payload = json.dumps(data).encode()
        self.process.stdin.write(f"Content-Length: {len(payload)}\r\n\r\n".encode() + payload)
        self.process.stdin.flush()

    def receive(self, matches, description):
        deadline = time.monotonic() + 10
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                message = self.incoming.get(timeout=remaining)
            except queue.Empty:
                break
            if isinstance(message, Exception):
                raise message
            if "method" in message and "id" in message:
                if message["method"] == "client/registerCapability":
                    self.registrations.extend(message["params"]["registrations"])
                self.write({"jsonrpc": "2.0", "id": message["id"], "result": None})
            if matches(message):
                return message
        raise TimeoutError(description)

    def request(self, method, params=None):
        self.send(method, params, request=True)
        return self.receive(lambda message: message.get("id") == self.next_id, method)["result"]


def check_lsp(binary, source, env):
    settings = source / "settings.cmake"
    top = source / "CMakeLists.txt"
    genex = 'target_compile_definitions(component INTERFACE "$<$<CONFIG:Debug>:DEBUG_MODE>")'
    lists = PROJECT + f"set(CMAKE_BUILD_TYPE Debug)\n{genex}\n" + 'message(STATUS "${EVALUATED}")\n'
    top.write_text(lists, encoding="utf-8")
    with subprocess.Popen([binary], cwd=source, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        try:
            client = Protocol(process)
            client.request("initialize", {"rootUri": source.as_uri(), "capabilities": {
                "textDocument": {"hover": {"contentFormat": ["markdown"]}}}})
            client.send("initialized", {})
            def open_doc(path, text):
                client.send("textDocument/didOpen", {"textDocument": {
                    "uri": path.as_uri(), "version": 1, "languageId": "cmake", "text": text}})
            def change(version, text):
                client.send("textDocument/didChange", {"textDocument": {
                    "uri": settings.as_uri(), "version": version}, "contentChanges": [{"text": text}]})
            def query(method, line, character):
                return client.request(f"textDocument/{method}", {"textDocument": {
                    "uri": top.as_uri()}, "position": {"line": line, "character": character}})
            def hover():
                return json.dumps(query("hover", len(lists.splitlines()) - 1, 20) or {})
            def wait_for(value):
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    current = hover()
                    assert "from-obsolete" not in current, current
                    if value in current:
                        return
                    time.sleep(0.02)
                raise TimeoutError(value)

            open_doc(top, lists)
            assert "message" in json.dumps(query("hover", 3, 2))
            wait_for("from-disk")
            assert "Value at end of directory" in hover()
            result = query("hover", len(lists.splitlines()) - 2, genex.index("DEBUG_MODE"))
            assert result["contents"]["kind"] == "markdown", result
            value = result["contents"]["value"]
            assert "$<$<CONFIG:Debug>:DEBUG_MODE>" in value, result
            assert "Debug: DEBUG_MODE" in value and "Target: component" in value, result
            assert f"CMakeLists.txt:{len(lists.splitlines()) - 1}" in value, result
            open_doc(settings, SETTINGS)
            # Request hover while a newer edit is pending.
            change(2, "foreach(item RANGE 250000)\nendforeach()\n" + SETTINGS.replace('"disk"', '"obsolete"'))
            stale = hover().lower()
            assert "provisional" in stale and "from-disk" in stale, stale
            client.send("$/cancelRequest", {"id": client.next_id})
            updated = "# shifted definition\n" + SETTINGS.replace('"disk"', '"unsaved"')
            change(3, updated)
            wait_for("from-unsaved")
            definition = query("definition", len(lists.splitlines()) - 1, 20)
            if isinstance(definition, list):
                definition = next(iter(definition), None)
            assert definition and definition["uri"] == settings.as_uri(), definition
            assert definition["range"]["start"]["line"] == 1, definition
            assert settings.read_text(encoding="utf-8") == SETTINGS
            assert not source.joinpath(".wefti-lsp").exists()

            diagnostic_line = len(updated.splitlines())
            change(4, updated + "messgae(STATUS typo)\n")
            client.receive(lambda message: message.get("method") == "textDocument/publishDiagnostics"
                           and message["params"].get("uri") == settings.as_uri()
                           and message["params"].get("version") == 4
                           and "Unknown CMake command" in json.dumps(message["params"].get("diagnostics")),
                           "evaluated command diagnostic")
            actions = client.request("textDocument/codeAction", {
                "textDocument": {"uri": settings.as_uri()},
                "range": {"start": {"line": diagnostic_line, "character": 0},
                          "end": {"line": diagnostic_line, "character": 7}},
                "context": {"diagnostics": []},
            })
            assert any(action.get("isPreferred") and '"newText": "message"' in json.dumps(action)
                       for action in actions), actions
            client.request("shutdown")
            client.send("exit")
            assert process.wait(timeout=10) == 0
        finally:
            if process.poll() is None:
                process.kill()



def check_lsp_disk(binary, source, env, watch):
    top = source / "CMakeLists.txt"
    settings = source / "settings.txt"
    lists = ('cmake_minimum_required(VERSION 4.5)\n'
             'project(DiskInput NONE)\n'
             'file(READ "${CMAKE_CURRENT_SOURCE_DIR}/settings.txt" VALUE OFFSET 2 LIMIT 6)\n'
             'message(STATUS "${VALUE}")\n')
    top.write_text(lists, encoding="utf-8")
    settings.write_text("xxbefore", encoding="utf-8")
    capabilities = {"workspace": {"didChangeWatchedFiles": {
        "dynamicRegistration": True, "relativePatternSupport": True,
    }}} if watch else {}
    with subprocess.Popen([binary], cwd=source, env=env, stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as process:
        try:
            client = Protocol(process)
            client.request("initialize", {"rootUri": source.as_uri(), "capabilities": capabilities})
            client.send("initialized", {})
            client.send("textDocument/didOpen", {"textDocument": {
                "uri": top.as_uri(), "version": 1, "languageId": "cmake", "text": lists,
            }})

            def wait_for(text):
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    result = client.request("textDocument/hover", {
                        "textDocument": {"uri": top.as_uri()},
                        "position": {"line": 3, "character": 20},
                    })
                    contents = json.dumps(result)
                    if text in contents:
                        return
                    time.sleep(0.05)
                raise TimeoutError(text)

            wait_for("before")
            if watch:
                patterns = [item["globPattern"]
                            for registration in client.registrations
                            for item in registration["registerOptions"]["watchers"]]
                assert {"baseUri": source.as_uri(), "pattern": "settings.txt"} in patterns, patterns
            settings.write_text("xxnewest", encoding="utf-8")
            if watch:
                client.send("workspace/didChangeWatchedFiles", {
                    "changes": [{"uri": settings.as_uri(), "type": 2}],
                })
            wait_for("newest")
            assert not source.joinpath(".wefti-lsp").exists()
            client.request("shutdown")
            client.send("exit")
            assert process.wait(timeout=10) == 0
        finally:
            if process.poll() is None:
                process.kill()

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wefti", type=Path, required=True)
    parser.add_argument("--lsp", type=Path, required=True)
    parser.add_argument("--oracle", type=Path, required=True)
    args = parser.parse_args()
    args.wefti = args.wefti.absolute()
    args.lsp = args.lsp.absolute()
    args.oracle = args.oracle.absolute()
    if args.wefti.name != ("wefti.exe" if os.name == "nt" else "wefti"):
        parser.error("--wefti must name the Native executable.")
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("WEFTI_") or key == "WEFTI_VENDORED_DATA_ROOT"}
    if "WEFTI_VENDORED_DATA_ROOT" in env:
        env["WEFTI_VENDORED_DATA_ROOT"] = str(Path(env["WEFTI_VENDORED_DATA_ROOT"]).resolve())
    elif os.name == "nt":
        env["WEFTI_VENDORED_DATA_ROOT"] = str(
            args.wefti.parent.parent / "share" / "cmake-4.5"
        )
    with tempfile.TemporaryDirectory(prefix="wefti-cli-ux-") as temporary:
        root = Path(temporary).resolve()
        source = root / "src"
        source.mkdir()
        env["WEFTI_CACHE_DIR"] = str(root / "cache")
        source.joinpath("CMakeLists.txt").write_text(PROJECT, encoding="utf-8")
        source.joinpath("settings.cmake").write_text(SETTINGS, encoding="utf-8")
        check_cli(args.wefti, args.oracle, source, root, env)
        print("PASS Native CLI, Explain, profiles, diagnostic modes, and execution logging.")
        check_replay(args.wefti, root, env)
        check_install_replay(args.wefti, root, env)
        check_rich_source_reuse(args.wefti, root, env)
        print("PASS Replay in both diagnostic formats, rich warnings, and source reuse.")
        check_lsp(args.lsp, source, env)
        check_lsp_disk(args.lsp, source, env, watch=True)
        check_lsp_disk(args.lsp, source, env, watch=False)
        print("PASS LSP framing, evaluated hover and definition, stale results, successive edits, diagnostics, quick fixes, and overlay isolation.")


if __name__ == "__main__":
    main()

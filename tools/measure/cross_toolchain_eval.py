#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Compare Wefti and CMake 4.5.1 with cross-toolchain projects."""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
import difflib
import hashlib
import itertools
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

import language_toolchain_eval as language

ORACLE_VERSION = "cmake version 4.5.1"
FAMILIES = ("android", "apple", "emscripten", "gpu", "swift")
APPLE = {
    "iphoneos": ("iOS", "18.0", "IOS", "iOS"),
    "iphonesimulator": ("iOS", "18.0", "IOSSIMULATOR", "iOS Simulator"),
    "xros": ("visionOS", "2.0", "VISIONOS", "visionOS"),
    "xrsimulator": ("visionOS", "2.0", "VISIONOSSIMULATOR", "visionOS Simulator"),
}
PREAMBLE = "cmake_minimum_required(VERSION 4.5)\n"
WASM_HEADER = b"\x00asm\x01\x00\x00\x00"
MARKER = "wefti-cross-toolchain"


@dataclass(frozen=True)
class Case:
    id: str
    provider: str
    details: tuple[str, ...] = ()
    generator: str = "Ninja"

    @property
    def family(self) -> str:
        return self.id.split("/", 1)[0]


def manifest() -> list[Case]:
    cases = [Case("android/missing-ndk", "fixture")]
    for abi in ("arm64-v8a", "armeabi-v7a"):
        cases.append(Case(f"android/discovery-{abi}", "fixture", (abi,)))
        for route, stl in itertools.product(("vendor", "builtin"), ("shared", "static")):
            cases.append(Case(f"android/{route}-{abi}-{stl}", "real", (route, abi, stl)))
    for sdk, generator in itertools.product(APPLE, ("Ninja", "Xcode")):
        cases.append(Case(f"apple/{sdk}-{generator.lower()}", "real", (sdk,), generator))
    cases.extend([
        Case("apple/empty-deployment-flag", "real", ("iphonesimulator",)),
        Case("apple/xcode-host-rejection", "fixture", generator="Xcode"),
        Case("emscripten/portable-driver", "fixture"),
        Case("emscripten/sdk", "real"),
    ])
    for kind in ("cuda-nvcc", "cuda-clang-18", "cuda-clang-20", "hip-amd",
                 "hip-nvidia", "hip-spirv"):
        cases.append(Case(f"gpu/mock-{kind}", "fixture", (kind,)))
    cases.extend([
        Case("gpu/hip-wrapper-rejection", "fixture"),
        Case("gpu/cuda-sdk", "real", ("CUDA",)),
        Case("gpu/hip-sdk", "real", ("HIP",)),
        Case("swift/mock-split-rebuild", "fixture", ("swift-split",)),
        Case("swift/mock-split-response", "fixture", ("swift-response",)),
        Case("swift/mock-legacy", "fixture", ("swift-legacy",)),
        Case("swift/native-ninja", "real"),
        Case("swift/native-multi-config", "real", generator="Ninja Multi-Config"),
        Case("swift/native-xcode", "real", generator="Xcode"),
        *[Case(f"swift/{sdk}-{mode}", "real", (sdk, mode))
          for sdk, mode in itertools.product(("iphonesimulator", "xrsimulator"),
                                             ("explicit-target", "default-target"))],
    ])
    return cases


def select_cases(cases: list[Case], families: list[str], ids: list[str]) -> list[Case]:
    unknown = set(ids).difference(case.id for case in cases)
    if unknown:
        raise ValueError(f"Unknown case: {', '.join(sorted(unknown))}")
    selected = [case for case in cases if (not families or case.family in families)
                and (not ids or case.id in ids)]
    missing = set(families).difference(case.family for case in selected)
    if missing or len(selected) < len(set(ids)):
        raise ValueError("The family and case filters select different cases.")
    return selected


class Unavailable(RuntimeError):
    """A provider cannot run on this host."""


class CaseError(RuntimeError):
    """A case could not establish its expected result."""

    def __init__(self, status: str, message: str):
        super().__init__(message)
        self.status = status


def check(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def command_path(name: str) -> str | None:
    return shutil.which(name)


def need_tool(name: str) -> str:
    value = command_path(name)
    if value is None:
        raise Unavailable(f"{name} was not found on PATH.")
    return value


def clean_environment() -> dict[str, str]:
    overrides = {
        "CC", "CXX", "CUDACXX", "CUDAHOSTCXX", "HIPCXX", "SWIFTC", "CFLAGS",
        "CXXFLAGS", "CPPFLAGS", "CUDAFLAGS", "HIPFLAGS", "SWIFTFLAGS", "LDFLAGS",
        "SDKROOT", "MACOSX_DEPLOYMENT_TARGET", "IPHONEOS_DEPLOYMENT_TARGET",
        "XROS_DEPLOYMENT_TARGET", "CMAKE_GENERATOR", "CMAKE_TOOLCHAIN_FILE",
        "CMAKE_PREFIX_PATH", "CMAKE_CROSSCOMPILING_EMULATOR", "CMAKE_BUILD_PARALLEL_LEVEL",
    }
    return {**{key: value for key, value in os.environ.items()
               if key not in overrides and not key.startswith("MOCK_")},
            "LC_ALL": "C", "LANG": "C"}


@dataclass
class Run:
    root: Path
    timeout: int
    env: dict[str, str] = field(default_factory=clean_environment)
    phases: list[dict] = field(default_factory=list)

    def command(self, label: str, args, *, env: dict | None = None,
                cwd: Path | None = None,
                expected_exit: int | None = 0) -> subprocess.CompletedProcess[str]:
        command = list(map(str, args))
        log = self.root / f"{len(self.phases):03d}-{label}.log"
        phase = {"phase": label, "argv": command, "log": str(log), "cwd": str(cwd or self.root)}
        self.phases.append(phase)
        start = time.monotonic()
        timed_out = False
        with log.open("wb") as stream:
            try:
                with subprocess.Popen(
                    command, env=self.env if env is None else env, cwd=cwd or self.root,
                    stdout=stream, stderr=subprocess.STDOUT, start_new_session=os.name == "posix",
                ) as proc:
                    try:
                        proc.wait(timeout=self.timeout)
                    except subprocess.TimeoutExpired:
                        timed_out = True
                        if os.name == "posix":
                            try:
                                os.killpg(proc.pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        else:
                            try:
                                subprocess.run(
                                    ["taskkill", "/pid", str(proc.pid), "/t", "/f"],
                                    stdout=stream, stderr=subprocess.STDOUT, timeout=10,
                                    check=False,
                                )
                            except (OSError, subprocess.TimeoutExpired):
                                pass
                            proc.kill()
                        proc.wait()
                phase["exit_code"] = proc.returncode
            finally:
                phase["seconds"] = round(time.monotonic() - start, 3)
                phase["status"] = "timeout" if timed_out else (
                    "observed" if expected_exit is None and "exit_code" in phase
                    else "pass" if phase.get("exit_code") == expected_exit
                    else "failed"
                )
        if timed_out:
            raise CaseError("timeout", f"{label} exceeded {self.timeout} seconds. See {log}.")
        return subprocess.CompletedProcess(command, proc.returncode, log.read_text(errors="replace"))

    def success(self, engine: str, stage: str, args, **kwargs) -> str:
        result = self.command(f"{engine}-{stage}", args, **kwargs)
        if result.returncode:
            status = "difference" if engine == "wefti" else "setup_failure"
            raise CaseError(status, f"{engine} {stage} failed. See {self.phases[-1]['log']}.")
        return result.stdout


@dataclass
class Project:
    files: dict[str, str]
    options: list[str] = field(default_factory=list)
    build: bool = True
    rejection: tuple[str, ...] = ()
    build_options: list[str] = field(default_factory=list)


def write_files(root: Path, files: dict[str, str]) -> None:
    for name, content in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def compare(run: Run, oracle: dict, wefti: dict) -> None:
    (run.root / "oracle.json").write_text(json.dumps(oracle, indent=2, sort_keys=True) + "\n")
    (run.root / "wefti.json").write_text(json.dumps(wefti, indent=2, sort_keys=True) + "\n")
    if oracle != wefti:
        lines = [json.dumps(item, indent=2, sort_keys=True).splitlines(keepends=True)
                 for item in (oracle, wefti)]
        diff = run.root / "comparison.diff"
        diff.write_text("".join(difflib.unified_diff(*lines, "oracle", "wefti")))
        raise CaseError("difference", f"The observed results differ. See {diff}.")


def configure(run: Run, case: Case, project: Project, name: str, engine: Path) -> tuple[Path, Path]:
    src, bld = (run.root / name / part for part in ("source", "build"))
    write_files(src, project.files)
    language.seed_fileapi_queries(bld)
    args = [engine, "-G", case.generator, "-S", src, "-B", bld, *project.options]
    if case.generator.startswith("Ninja"):
        args.extend(["-DCMAKE_BUILD_TYPE=Debug", "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
                     f"-DCMAKE_MAKE_PROGRAM={need_tool('ninja')}"])
    if project.rejection:
        result = run.command(f"{name}-configure", args, expected_exit=None)
        output = " ".join(result.stdout.split())
        if result.returncode <= 0 or not all(part in output for part in project.rejection):
            status = "difference" if name == "wefti" else "setup_failure"
            raise CaseError(status, f"{name} did not report the expected rejection. "
                                   f"See {run.phases[-1]['log']}.")
        run.phases[-1]["status"] = "oracle_verified_rejection" if name == "oracle" else "pass"
    else:
        run.success(name, "configure", args)
    return src, bld


def build_project(run: Run, project: Project, name: str, engine: Path, bld: Path) -> str:
    args = [engine, "--build", bld, "--config", "Debug", "--verbose", "--parallel", "2"]
    if project.build_options:
        args.extend(["--", *project.build_options])
    return run.success(name, "build", args)


def fileapi_artifacts(src: Path, bld: Path) -> dict:
    summary = language.read_fileapi_summary(src, bld)
    reply = bld / ".cmake/api/v1/reply"
    index = json.loads(sorted(reply.glob("index-*.json"))[-1].read_text())
    item = next(obj for obj in index["objects"] if obj["kind"] == "codemodel")
    codemodel = json.loads((reply / item["jsonFile"]).read_text())
    configs = {}
    for config in codemodel["configurations"]:
        targets = {}
        for ref in config["targets"]:
            data = json.loads((reply / ref["jsonFile"]).read_text())
            target = summary["targets"][config["name"]][ref["name"]]
            targets[ref["name"]] = {
                "artifacts": [item["path"] for item in data.get("artifacts", [])],
                "type": target["type"],
                "dependencies": target["dependencies"],
            }
        configs[config["name"]] = targets
    (bld.parent / "fileapi-summary.json").write_text(json.dumps(summary, indent=2) + "\n",
                                                     encoding="utf-8")
    return {"targets": configs, "toolchains": summary["toolchains"]}



def differential(run: Run, case: Case, engines: list[tuple[str, Path]],
                 project: Project, inspect, *,
                 engine_env: dict[str, dict[str, str]] | None = None) -> str:
    observations = {}
    failures = []
    base_env = run.env
    for name, engine in engines:
        try:
            run.env = {**base_env, **(engine_env or {}).get(name, {})}
            src, bld = configure(run, case, project, name, engine)
            output = build_project(run, project, name, engine, bld) if project.build else ""
            observations[name] = inspect(name, engine, src, bld, output) if inspect else {}
        except CaseError as error:
            failures.append(error)
        except (ValueError, OSError, KeyError, IndexError, StopIteration, RuntimeError) as error:
            failures.append(CaseError("difference" if name == "wefti" else "setup_failure",
                                      f"{name}. {error}"))
        finally:
            run.env = base_env
    if failures:
        status = next((error.status for error in failures if error.status == "timeout"),
                      failures[0].status)
        raise CaseError(status, " ".join(str(error) for error in failures))
    compare(run, observations["oracle"], observations["wefti"])
    return "oracle_verified_rejection" if project.rejection else "pass"


def ndk_path() -> Path | None:
    for key in ("ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "ANDROID_NDK"):
        if value := os.environ.get(key):
            path = Path(value).expanduser().resolve()
            if (path / "build/cmake/android.toolchain.cmake").is_file():
                return path
            raise Unavailable(f"{key} does not identify a usable Android NDK directory.")
    roots = [Path.home() / "Library/Android/sdk", Path.home() / "Android/Sdk"]
    if value := os.environ.get("LOCALAPPDATA"):
        roots.append(Path(value) / "Android/Sdk")
    roots[:0] = [Path(os.environ[key]) for key in ("ANDROID_HOME", "ANDROID_SDK_ROOT")
                 if os.environ.get(key)]
    for root in roots:
        choices = [path for path in (root / "ndk").glob("*")
                   if (path / "build/cmake/android.toolchain.cmake").is_file()]
        if choices:
            return max(choices, key=lambda path: tuple(map(int, re.findall(r"\d+", path.name)))).resolve()
    return None


def android_options(ndk: Path, abi: str) -> list[str]:
    return [f"-DCMAKE_ANDROID_NDK={ndk}", f"-DCMAKE_ANDROID_ARCH_ABI={abi}",
            "-DCMAKE_SYSTEM_NAME=Android", "-DCMAKE_SYSTEM_VERSION=24"]


def android(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    ndk = run.root / "NDK fixture"
    if case.id.endswith("/missing-ndk"):
        project = Project({"CMakeLists.txt": PREAMBLE + "project(Probe LANGUAGES NONE)\n"},
                          android_options(ndk, "arm64-v8a"), build=False,
                          rejection=("The NDK root directory specified by CMAKE_ANDROID_NDK",
                                     "does not exist."))
        return differential(run, case, engines, project, None)
    if case.provider == "fixture":
        abi, = case.details
        tags = ("darwin-x86_64", "linux-x86_64", "linux-arm64", "windows-x86_64",
                "darwin-x86", "linux-x86", "windows")
        for tag in tags:
            (ndk / f"toolchains/llvm/prebuilt/{tag}/sysroot").mkdir(parents=True)
        write_files(ndk, {
            "source.properties": "Pkg.Desc = Android NDK\nPkg.Revision = 29.0.1\n",
            "build/cmake/platforms.cmake": "set(NDK_MIN_PLATFORM_LEVEL 21)\nset(NDK_MAX_PLATFORM_LEVEL 35)\n",
        })
        project = Project({"CMakeLists.txt": PREAMBLE + """project(Probe LANGUAGES NONE)
file(WRITE "${CMAKE_BINARY_DIR}/context.txt"
  "${CMAKE_HOST_SYSTEM_NAME}|${CMAKE_SYSTEM_NAME}|${CMAKE_SYSTEM_VERSION}|${CMAKE_ANDROID_ARCH_ABI}|${CMAKE_ANDROID_NDK_VERSION}|${CMAKE_ANDROID_NDK_TOOLCHAIN_HOST_TAG}|${CMAKE_CROSSCOMPILING}")
"""}, android_options(ndk, abi), build=False)

        def inspect_fixture(name, engine, src, bld, output):
            values = (bld / "context.txt").read_text().split("|")
            check(values[1:5] == ["Android", "24", abi, "29.0"], f"Wrong Android context: {values}")
            check(values[5] in tags and values[6] == "TRUE", f"Wrong NDK host tag: {values}")
            return {"context": values}

        return differential(run, case, engines, project, inspect_fixture)

    ndk = ndk_path()
    if ndk is None:
        raise Unavailable("No Android NDK installation was found. Use the Android discovery fixtures.")
    route, abi, stl = case.details
    toolchain = ndk / "build/cmake/android.toolchain.cmake"
    readelf = next(ndk.glob("toolchains/llvm/prebuilt/*/bin/llvm-readelf.exe" if os.name == "nt"
                            else "toolchains/llvm/prebuilt/*/bin/llvm-readelf"), None)
    if readelf is None:
        raise Unavailable(f"llvm-readelf is missing from {ndk}.")
    run.success("provider", "readelf-version", [readelf, "--version"])
    write_files(run.root, {"provider.json": json.dumps({
        "ndk": str(ndk), "toolchain_sha256": sha256(toolchain),
        "revision": (ndk / "source.properties").read_text(),
    }, indent=2)})
    options = android_options(ndk, abi) + [f"-DCMAKE_ANDROID_STL_TYPE=c++_{stl}"]
    if route == "vendor":
        options = [f"-DCMAKE_TOOLCHAIN_FILE={toolchain}", f"-DANDROID_ABI={abi}",
                   "-DANDROID_PLATFORM=android-24", f"-DANDROID_STL=c++_{stl}", "-DANDROID_PIE=ON"]
    project = Project({
        "CMakeLists.txt": PREAMBLE + """project(AndroidProbe LANGUAGES C CXX)
include(CheckPIESupported)
check_pie_supported()
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
try_compile(ANDROID_OK SOURCE_FROM_CONTENT abi.c [=[
#if !defined(__ANDROID__) || __ANDROID_API__ != 24
#error Expected Android API level 24
#endif
int probe(void) { return __ANDROID_API__; }
]=])
if(NOT ANDROID_OK)
  message(FATAL_ERROR "The Android compiler test failed.")
endif()
add_library(shared SHARED shared.cpp)
add_executable(app main.c)
target_link_libraries(app PRIVATE shared)
file(WRITE "${CMAKE_BINARY_DIR}/context.txt"
  "${CMAKE_HOST_SYSTEM_NAME}|${CMAKE_SYSTEM_NAME}|${CMAKE_ANDROID_ARCH_ABI}|${CMAKE_C_COMPILER_TARGET}|${CMAKE_SYSROOT}|${CMAKE_AR}|${CMAKE_CROSSCOMPILING}")
""",
        "main.c": "extern int value(void); int main(void) { return value() != 42; }\n",
        "shared.cpp": '#include <string>\nextern "C" int value() { return std::string(42, \'A\').size(); }\n',
    }, options)

    def inspect(name, engine, src, bld, output):
        context = (bld / "context.txt").read_text().split("|")
        check(context[1:3] == ["Android", abi] and context[-1] == "TRUE",
              f"Wrong Android toolchain context: {context}")
        target = "aarch64" if abi == "arm64-v8a" else "armv7"
        compile_db = (bld / "compile_commands.json").read_text()
        triples = sorted(set(re.findall(r"--target[= ]([^\s\"']+)", compile_db)))
        check(any(triple.startswith(target) and triple.endswith("24") and "android" in triple
                  for triple in triples), f"Expected an Android API 24 compiler target: {triples}")
        records = {}
        for binary in ("app", "libshared.so"):
            elf = run.success(name, f"readelf-{binary}",
                              [readelf, "-h", "-l", "-d", bld / binary])
            machine = re.search(r"Machine:\s*(.+)", elf)
            file_type = re.search(r"Type:\s*(\w+)", elf)
            deps = sorted(re.findall(r"Shared library: \[([^]]+)\]", elf))
            interpreter = re.search(r"Requesting program interpreter: ([^]]+)", elf)
            check(machine and machine[1] == ("AArch64" if abi == "arm64-v8a" else "ARM"),
                  f"{binary} has the wrong ELF machine.")
            check(file_type and file_type[1] == "DYN", f"{binary} has the wrong ELF type.")
            if binary == "app":
                check(interpreter and interpreter[1] == ("/system/bin/linker64"
                      if abi == "arm64-v8a" else "/system/bin/linker"), "Wrong Android PIE interpreter.")
            else:
                check(("libc++_shared.so" in deps) == (stl == "shared"),
                      f"Wrong C++ runtime dependencies: {deps}")
            records[binary] = {"machine": machine[1], "type": file_type[1],
                               "interpreter": interpreter[1] if interpreter else None, "needed": deps}
        return {"elf": records, "context": context, "targets": triples,
                "fileapi": fileapi_artifacts(src, bld)}

    return differential(run, case, engines, project, inspect)


def apple_sdk(run: Run, sdk: str) -> tuple[str, str]:
    if sys.platform != "darwin":
        raise Unavailable("Apple SDKs require macOS.")
    xcrun = need_tool("xcrun")
    result = run.command("sdk-path", [xcrun, "--sdk", sdk, "--show-sdk-path"])
    path = result.stdout.strip()
    if result.returncode or not Path(path).is_dir():
        raise Unavailable(f"The selected Xcode does not provide {sdk}.")
    version = run.success("provider", "sdk-version", [xcrun, "--sdk", sdk, "--show-sdk-version"])
    return path, version.strip()


def apple_options(sdk: str, arch: str) -> list[str]:
    system, deployment, _, _ = APPLE[sdk]
    return [f"-DCMAKE_SYSTEM_NAME={system}", f"-DCMAKE_OSX_SYSROOT={sdk}",
            f"-DCMAKE_OSX_ARCHITECTURES={arch}", f"-DCMAKE_OSX_DEPLOYMENT_TARGET={deployment}"]


def version_parts(value: str) -> tuple[int, ...]:
    parts = tuple(map(int, value.split(".")))
    return (*parts, *([0] * (3 - len(parts))))


def macho(run: Run, name: str, binary: Path, sdk: str, sdk_version: str,
          deployment: str | None) -> dict:
    output = run.success(name, "macho", [need_tool("xcrun"), "vtool", "-show-build", binary])
    fields = dict(re.findall(r"^\s*(platform|minos|sdk)\s+(\S+)", output, re.MULTILINE))
    check(fields.get("platform") == APPLE[sdk][2], f"Wrong Mach-O platform: {fields}")
    check(version_parts(fields["sdk"]) == version_parts(sdk_version), f"Wrong Mach-O SDK: {fields}")
    if deployment:
        check(version_parts(fields["minos"]) == version_parts(deployment),
              f"Wrong Mach-O deployment version: {fields}")
    return fields


def xcode_options(sdk: str | None = None) -> list[str]:
    flags = ["CODE_SIGNING_ALLOWED=NO", "CODE_SIGNING_REQUIRED=NO"]
    if sdk:
        flags.extend(["-destination", f"generic/platform={APPLE[sdk][3]}"])
    return flags


def apple(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    if case.provider == "fixture":
        if sys.platform == "darwin":
            raise Unavailable("The host rejection case applies outside macOS.")
        project = Project({"CMakeLists.txt": PREAMBLE + "project(Probe LANGUAGES NONE)\n"},
                          apple_options("iphonesimulator", "arm64"), build=False,
                          rejection=("Could not create named generator Xcode",))
        return differential(run, case, engines, project, None)

    sdk, = case.details
    sdk_path, sdk_version = apple_sdk(run, sdk)
    _, deployment, _, _ = APPLE[sdk]
    empty_flag = case.id == "apple/empty-deployment-flag"
    xcode = case.generator == "Xcode"
    if xcode:
        run.success("provider", "xcode-version", [need_tool("xcodebuild"), "-version"])
    project = Project({
        "CMakeLists.txt": PREAMBLE + """project(AppleProbe LANGUAGES C)
set(CMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_ALLOWED NO)
set(CMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_REQUIRED NO)
if(PROBE_EMPTY_FLAG)
  set(CMAKE_C_OSX_DEPLOYMENT_TARGET_FLAG "")
endif()
set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
try_compile(PROBE_OK SOURCE_FROM_CONTENT probe.c [=[int probe(void) { return 4; }]=])
if(NOT PROBE_OK)
  message(FATAL_ERROR "The Apple compiler test failed.")
endif()
add_library(core STATIC lib.c)
add_executable(app MACOSX_BUNDLE main.c)
target_link_libraries(app PRIVATE core)
set_target_properties(app PROPERTIES MACOSX_BUNDLE_GUI_IDENTIFIER "org.wefti.probe")
""",
        "main.c": "extern int value(void); int main(void) { return value() != 42; }\n",
        "lib.c": "int value(void) { return 42; }\n",
    }, apple_options(sdk, "arm64") + (["-DPROBE_EMPTY_FLAG=ON"] if empty_flag else []),
        build_options=xcode_options(sdk) if xcode else [])

    def inspect(name, engine, src, bld, output):
        binaries = list(bld.glob("**/app.app/app"))
        check(len(binaries) == 1, f"Expected one embedded app bundle, found {binaries}.")
        binary, = binaries
        plist = plistlib.loads((binary.parent / "Info.plist").read_bytes())
        check(plist.get("CFBundleExecutable") == "app" and
              plist.get("CFBundleIdentifier") == "org.wefti.probe", "Wrong app bundle metadata.")
        record = {
            "artifact": binary.relative_to(bld).as_posix(),
            "bundle": {key: plist[key] for key in ("CFBundleExecutable", "CFBundleIdentifier")},
            "macho": macho(run, name, binary, sdk, sdk_version, None if empty_flag else deployment),
            "fileapi": fileapi_artifacts(src, bld),
        }
        if xcode:
            settings = run.success(name, "settings", [
                need_tool("xcodebuild"), "-project", bld / "AppleProbe.xcodeproj",
                "-target", "app", "-configuration", "Debug", "-sdk", sdk,
                "-showBuildSettings", "-json", *xcode_options(),
            ], cwd=bld)
            parsed = json.loads(settings[settings.index("[\n"):])
            target = next(item["buildSettings"] for item in parsed if item.get("target") == "app")
            deploy_key = target["DEPLOYMENT_TARGET_SETTING_NAME"]
            check(target["PLATFORM_NAME"] == sdk and target[deploy_key] == deployment,
                  "Xcode selected the wrong platform or deployment target.")
            record["settings"] = {key: target[key] for key in (
                "PLATFORM_NAME", "EFFECTIVE_PLATFORM_NAME", "SUPPORTED_PLATFORMS", "SDKROOT", "SDK_VERSION",
                deploy_key,
            )}
            record["settings"]["TARGET_BUILD_DIR"] = (
                Path(target["TARGET_BUILD_DIR"]).resolve().relative_to(bld.resolve()).as_posix()
            )
        else:
            rows = json.loads((bld / "compile_commands.json").read_text())
            flags = sorted({value for row in rows for value in re.findall(
                r"(?:-m(?:iphoneos|ios-simulator)-version-min=[\d.]+|--target=[^\s\"]+)",
                row["command"],
            )})
            check(all(sdk_path in row["command"] for row in rows), "Missing Apple SDK flag.")
            check(bool(flags) != empty_flag, f"Unexpected Apple deployment flags: {flags}")
            record["deployment_flags"] = flags
        return record

    return differential(run, case, engines, project, inspect)


# The fixture uses Python as the compiler executable. The rule templates select
# its driver and stage. This works through Ninja on Windows and POSIX hosts.
WASM_DRIVER = r'''
from pathlib import Path
import sys

WASM = b"\x00asm\x01\x00\x00\x00"
MARKER = "wefti-cross-toolchain"
flags = sys.argv[2:]

def require(condition, message):
    if not condition:
        raise SystemExit(message + ": " + repr(flags))

stage = sys.argv[1]
if stage == "emulate":
    require(len(flags) == 1, "Expected one JavaScript output")
    script = Path(flags[0])
    require(script.read_text() == "console.log('" + MARKER + "')\n", "Invalid JavaScript output")
    require(script.with_suffix(".wasm").read_bytes() == WASM, "Invalid Wasm companion")
    print(MARKER)
    raise SystemExit(0)

if stage == "archive":
    require(len(flags) >= 2, "Missing archive inputs")
    require(all(Path(arg).read_text() == "wasm32-fixture-object" for arg in flags[1:]),
            "Invalid archive input")
    Path(flags[0]).write_text("wasm32-fixture-archive")
    raise SystemExit(0)

require(flags.count("--target=wasm32-unknown-emscripten") == 1, "Missing Wasm target")
flags.remove("--target=wasm32-unknown-emscripten")
if "-g" in flags:
    flags.remove("-g")
if stage == "compile":
    depfile = None
    if flags[:1] == ["-MD"]:
        require(len(flags) >= 5 and flags[1] == "-MT" and flags[3] == "-MF",
                "Invalid dependency arguments")
        target, depfile = flags[2], Path(flags[4])
        del flags[:5]
    require(len(flags) == 4 and flags[0] == "-c" and flags[2] == "-o",
            "Unexpected compile arguments")
    require(Path(flags[1]).suffix == ".c" and Path(flags[1]).is_file(), "Missing C input")
    Path(flags[3]).write_text("wasm32-fixture-object")
    if depfile:
        source = flags[1].replace(" ", r"\ ")
        depfile.write_text(f"{target}: {source}\n")
elif stage == "link":
    require(len(flags) >= 3 and flags[0] == "-o", "Unexpected link arguments")
    output = Path(flags[1])
    require(output.suffix in {".js", ".wasm", ".html"}, "Unexpected link suffix")
    contents = [Path(arg).read_text() for arg in flags[2:]]
    require(contents[0] == "wasm32-fixture-object", "Missing link object")
    if output.stem in {"script", "page", "module"}:
        require(contents == ["wasm32-fixture-object", "wasm32-fixture-archive"],
                "Missing link archive or wrong input order")
    output.with_suffix(".wasm").write_bytes(WASM)
    if output.suffix == ".html":
        output.write_text('<script src="' + output.with_suffix(".js").name + '"></script>')
    if output.suffix in {".js", ".html"}:
        output.with_suffix(".js").write_text("console.log('" + MARKER + "')\n")
else:
    raise SystemExit("Unknown compiler stage: " + stage)
'''

WASM_PROJECT = '''
try_run(EMULATOR_EXIT COMPILE_OK SOURCE_FROM_CONTENT emrun.c [=[int main(void) { return 0; }]=]
  RUN_OUTPUT_VARIABLE EMULATOR_OUTPUT COMPILE_OUTPUT_VARIABLE COMPILE_OUTPUT)
if(NOT COMPILE_OK OR NOT EMULATOR_EXIT EQUAL 0)
  message(FATAL_ERROR "The WebAssembly emulator test failed: ${COMPILE_OUTPUT} ${EMULATOR_OUTPUT}")
endif()
add_library(core STATIC lib.SOURCE_EXTENSION)
foreach(target IN ITEMS script module page)
  add_executable(${target} main.c)
  target_link_libraries(${target} PRIVATE core)
endforeach()
set_target_properties(module PROPERTIES SUFFIX ".wasm")
set_target_properties(page PROPERTIES SUFFIX ".html")
add_custom_target(check_emulator ALL
  COMMAND script
  DEPENDS script
  VERBATIM)
'''


def emscripten_sdk() -> tuple[Path, Path] | None:
    candidates = []
    if driver := command_path("emcc") or command_path("emcc.bat"):
        candidates.append(Path(driver).resolve().parent)
    if sdk := os.environ.get("EMSDK"):
        candidates.append(Path(sdk) / "upstream/emscripten")
    if root := os.environ.get("EMSCRIPTEN"):
        candidates.append(Path(root))
    for root in candidates:
        toolchain = root / "cmake/Modules/Platform/Emscripten.cmake"
        driver = root / ("emcc.bat" if os.name == "nt" else "emcc")
        if toolchain.is_file() and driver.is_file():
            return driver.resolve(), toolchain.resolve()
    return None


def emscripten(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    fixture = case.provider == "fixture"
    if fixture:
        directory = run.root / "Wasm fixture"
        driver = directory / "driver.py"
        toolchain = directory / "toolchain.cmake"
        python = Path(sys.executable).as_posix()
        script = driver.as_posix()
        emu = f"{python};{script};emulate"
        write_files(directory, {
            "driver.py": WASM_DRIVER,
            "toolchain.cmake": f"""
set(CMAKE_SYSTEM_NAME Emscripten)
set(CMAKE_SYSTEM_PROCESSOR wasm32)
set(CMAKE_C_COMPILER "{python}")
set(CMAKE_C_COMPILER_ID Clang)
set(CMAKE_C_COMPILER_ID_RUN TRUE)
set(CMAKE_C_COMPILER_FORCED TRUE)
set(CMAKE_AR "{python}")
set(CMAKE_FIND_ROOT_PATH "${{CMAKE_CURRENT_LIST_DIR}}/sysroot")
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_USER_MAKE_RULES_OVERRIDE "${{CMAKE_CURRENT_LIST_DIR}}/rules.cmake")
""",
            "rules.cmake": f"""
set(CMAKE_EXECUTABLE_SUFFIX .js)
set(CMAKE_C_FLAGS_INIT "--target=wasm32-unknown-emscripten")
set(CMAKE_C_COMPILE_OBJECT [=[<CMAKE_C_COMPILER> "{script}" compile <FLAGS> <DEFINES> -c <SOURCE> -o <OBJECT>]=])
set(CMAKE_C_LINK_EXECUTABLE [=[<CMAKE_C_COMPILER> "{script}" link <FLAGS> -o <TARGET> <OBJECTS> <LINK_LIBRARIES>]=])
set(CMAKE_C_ARCHIVE_CREATE [=[<CMAKE_AR> "{script}" archive <TARGET> <OBJECTS>]=])
set(CMAKE_C_ARCHIVE_FINISH "")
""",
            "sysroot/include/wefti_wasm_fixture.h": "#define PROBE_WASM 1\n",
        })
        languages = "C"
        emu_command = [python, driver, "emulate"]
        src_ext = "c"
        prelude = """
find_path(PROBE_INCLUDE wefti_wasm_fixture.h PATHS /include)
if(NOT PROBE_INCLUDE)
  message(FATAL_ERROR "The fixture sysroot include was not found.")
endif()
"""
    else:
        found = emscripten_sdk()
        if found is None:
            raise Unavailable("emcc and Emscripten.cmake were not found.")
        driver, toolchain = found
        run.env["PATH"] = os.pathsep.join([str(driver.parent), run.env.get("PATH", "")])
        run.success("provider", "compiler-version", [driver, "--version"])
        emu = need_tool("node")
        run.success("provider", "node-version", [emu, "--version"])
        emu_command = [emu]
        languages = "C CXX"
        src_ext = "cpp"
        prelude = """
include(CheckTypeSize)
check_type_size(int SIZEOF_INT)
if(NOT SIZEOF_INT EQUAL 4)
  message(FATAL_ERROR "Expected a four-byte int.")
endif()
"""
    write_files(run.root, {"provider.json": json.dumps({
        "driver": str(driver), "toolchain": str(toolchain), "toolchain_sha256": sha256(toolchain),
    }, indent=2)})
    project = Project({
        "CMakeLists.txt": PREAMBLE + f"project(WasmProbe LANGUAGES {languages})\n"
        + prelude + WASM_PROJECT.replace("SOURCE_EXTENSION", src_ext),
        "main.c": f'#include <stdio.h>\nint main(void) {{ puts("{MARKER}"); return 0; }}\n',
        f"lib.{src_ext}": "int value(void) { return 42; }\n",
    }, [f"-DCMAKE_TOOLCHAIN_FILE={toolchain}", f"-DCMAKE_CROSSCOMPILING_EMULATOR={emu}"])

    def inspect(name, engine, src, bld, output):
        observed = sorted(path.name for path in bld.iterdir()
                          if path.suffix in {".js", ".wasm", ".html"})
        check(observed == ["module.wasm", "page.html", "page.js", "page.wasm",
                           "script.js", "script.wasm"], f"Unexpected WebAssembly outputs: {observed}")
        for path in sorted(bld.glob("*.wasm")):
            with path.open("rb") as stream:
                check(stream.read(len(WASM_HEADER)) == WASM_HEADER, f"Invalid Wasm header in {path}.")
            if not fixture:
                check(path.stat().st_size > len(WASM_HEADER), f"Empty Wasm module: {path}.")
                run.success(name, f"validate-{path.stem}", [
                    emu, "-e", "if (!WebAssembly.validate(require('node:fs').readFileSync(process.argv[1]))) process.exit(1)",
                    path,
                ])
        check("page.js" in (bld / "page.html").read_text(errors="replace"), "Missing HTML loader.")
        check(MARKER in output.splitlines(), "The build did not run the cross emulator.")
        result = run.success(name, "run", [*emu_command, bld / "script.js"], cwd=bld)
        check(result.strip() == MARKER, f"Wrong emulator output: {result}")
        return {"artifacts": observed, "emulator_output": result.strip(),
                "fileapi": fileapi_artifacts(src, bld)}

    environments = None if fixture else {
        name: {"EM_CACHE": str(run.root / name / "build" / "emscripten-cache")}
        for name, _ in engines
    }
    return differential(run, case, engines, project, inspect, engine_env=environments)


WINDOWS_LAUNCHER = r'''
using System;
using System.Diagnostics;
using System.Text;

public static class Launcher
{
    private static string Quote(string value)
    {
        var text = new StringBuilder("\"");
        int slashes = 0;
        foreach (char c in value)
        {
            if (c == '\\')
            {
                slashes++;
                continue;
            }
            text.Append('\\', c == '"' ? 2 * slashes + 1 : slashes);
            text.Append(c);
            slashes = 0;
        }
        text.Append('\\', 2 * slashes);
        return text.Append('"').ToString();
    }

    public static int Main(string[] args)
    {
        var arguments = new StringBuilder(Quote(SCRIPT));
        foreach (string arg in args)
            arguments.Append(' ').Append(Quote(arg));
        var info = new ProcessStartInfo(PYTHON, arguments.ToString());
        info.UseShellExecute = false;
        using (var child = Process.Start(info))
        {
            child.WaitForExit();
            return child.ExitCode;
        }
    }
}
'''


def windows_swift_fixture(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    clang = need_tool("clang")
    ar = need_tool("llvm-ar")
    shell = need_tool("powershell")
    compiler = run.root / "swiftc.exe"
    launcher = WINDOWS_LAUNCHER.replace("Quote(SCRIPT)", f"Quote({json.dumps(str(language.MOCK_SWIFTC))})")
    launcher = launcher.replace("ProcessStartInfo(PYTHON,", f"ProcessStartInfo({json.dumps(sys.executable)},")
    write_files(run.root, {"launcher.cs": launcher})
    run.success("provider", "launcher", [
        shell, "-NoProfile", "-NonInteractive", "-Command",
        '$ErrorActionPreference = "Stop"; '
        'Add-Type -Path launcher.cs -OutputAssembly swiftc.exe -OutputType ConsoleApplication',
    ])
    run.env["MOCK_SWIFTC_CC"] = clang
    legacy = case.details == ("swift-legacy",)
    force_rsp = case.details == ("swift-response",)
    policies = "cmake_policy(SET CMP0215 OLD)\ncmake_policy(SET CMP0157 OLD)\n" if legacy else ""
    project = Project({
        "CMakeLists.txt": PREAMBLE + policies + """project(SwiftProbe LANGUAGES Swift)
add_library(core STATIC lib.swift)
add_executable(app main.swift)
set_property(TARGET app PROPERTY Swift_PACKAGE_NAME AppPackage)
target_link_libraries(app PRIVATE core)
""",
        "lib.swift": "// MOCK_EXPORT value = 42\npublic func value() -> Int { 42 }\n",
        "main.swift": "import core\n// MOCK_MAIN\n// MOCK_CALL value\n// MOCK_EXIT_TOTAL\n",
    }, [f"-DCMAKE_Swift_COMPILER={compiler}", f"-DCMAKE_AR={ar}",
        "-DCMAKE_Swift_NUM_THREADS=2", *(["-DCMAKE_NINJA_FORCE_RESPONSE_FILE=ON"] if force_rsp else [])])

    def inspect(name, engine, src, bld, output):
        trace = Path(run.env["MOCK_SWIFTC_LOG"])
        rows = language.read_jsonl(trace)
        phase = "legacy-compile-link" if legacy else "link"
        check(any(row.get("phase") == phase and row.get("package_name") == "AppPackage"
                  for row in rows), "Missing the Swift executable link phase or its package flag.")
        if not legacy:
            check(any(row.get("phase") == "emit-module" for row in rows),
                  "Missing the separate Swift module phase.")
        if force_rsp:
            check(any(row.get("used_rsp") for row in rows), "Missing the Swift response file.")
        binary = bld / "app.exe"
        # Check the native link output and the call through the imported module.
        with binary.open("rb") as stream:
            check(stream.read(2) == b"MZ", "The Swift fixture did not produce a Windows executable.")
        check(run.command(f"{name}-run", [binary], expected_exit=42).returncode == 42,
              "The Windows Swift executable returned the wrong result.")
        trace.unlink()
        build_project(run, project, name, engine, bld)
        check(not trace.exists(), "The Swift no-op build invoked the compiler.")
        write_files(src, {"lib.swift": "// MOCK_EXPORT value = 43\npublic func value() -> Int { 43 }\n"})
        build_project(run, project, name, engine, bld)
        check(run.command(f"{name}-rerun", [binary], expected_exit=43).returncode == 43,
              "The Windows Swift executable did not rebuild after the library edit.")
        return fileapi_artifacts(src, bld)

    environments = {
        name: {"MOCK_SWIFTC_LOG": str(run.root / f"{name}-compiler.jsonl")}
        for name, _ in engines
    }
    return differential(run, case, engines, project, inspect, engine_env=environments)


def language_fixture(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    if os.name != "posix":
        raise Unavailable("The existing language fixtures require POSIX host tools.")
    kind, = case.details
    cuda = run.root / "cuda"
    rocm = run.root / "rocm"
    swift = run.root / "swift"
    posix_cc = command_path("clang") or need_tool("cc")
    posix_cxx = command_path("clang++") or need_tool("c++")
    fixture_env = {**run.env, "MOCK_NVCC_CXX": posix_cxx, "MOCK_HIP_CXX": posix_cxx,
                   "MOCK_SWIFTC_CC": posix_cc}
    if kind.startswith("cuda") or kind == "hip-nvidia":
        run.success("provider", "install-cuda",
                    [sys.executable, language.MOCK_NVCC, "--install-mock-toolkit", cuda], env=fixture_env)
    if kind.startswith("hip"):
        run.success("provider", "install-hip", [
            sys.executable, language.MOCK_HIPCC, "--install-mock-rocm", rocm,
            "--platform", "spirv" if kind == "hip-spirv" else "amd",
        ], env=fixture_env)
    if kind.startswith("swift"):
        run.success("provider", "install-swift",
                    [sys.executable, language.MOCK_SWIFTC, "--install-mock-swift", swift], env=fixture_env)

    def record_command(args, *, env=None, cwd=None, timeout=120, check=True):
        # Reuse the fixture assertions with this harness's logs and deadlines.
        args = list(args)
        if "--parallel" in args:
            args[args.index("--parallel") + 1] = "2"
        if "--build" in args and "--verbose" not in args:
            args.append("--verbose")
        name = next((name for name, path in engines if str(path) == args[0]), "fixture")
        stage = "build" if "--build" in args else "configure" if "-S" in args else "run"
        mock_env = {key: value for key, value in (env or {}).items() if key.startswith("MOCK_")}
        roots = [str(rocm / "bin")] if kind.startswith("hip") else []
        active_env = {**fixture_env, **mock_env,
                      "PATH": os.pathsep.join([*roots, fixture_env.get("PATH", "")])}
        if kind == "hip-spirv":
            active_env["HIP_PATH"] = str(rocm)
        try:
            if check:
                stdout = run.success(name, stage, args, env=active_env, cwd=cwd)
                return subprocess.CompletedProcess(args, 0, stdout)
            return run.command(f"{name}-{stage}", args, env=active_env, cwd=cwd, expected_exit=None)
        finally:
            phase = run.phases[-1]
            for key in ("MOCK_NVCC_LOG", "MOCK_HIP_LOG", "MOCK_SWIFTC_LOG"):
                if key in mock_env and Path(mock_env[key]).is_file():
                    trace = Path(phase["log"]).with_suffix(".jsonl")
                    shutil.copyfile(mock_env[key], trace)
                    phase["compiler_trace"] = str(trace)

    original = language.run_cmd
    language.run_cmd = record_command
    try:
        if kind == "cuda-nvcc":
            language.run_cuda_nvcc_case(run.root, engines, cuda, case.generator)
        elif kind.startswith("cuda-clang"):
            major = kind.rsplit("-", 1)[1]
            language.run_cuda_clang_case(
                run.root, engines, cuda, clang_version="18.1.8" if major == "18" else "20.1.0",
                expected_arch_flag="--cuda-gpu-arch=sm_75" if major == "18" else "--offload-arch=sm_75",
            )
        elif kind == "hip-amd":
            language.run_hip_amd_case(run.root, engines, rocm, case.generator)
        elif kind == "hip-nvidia":
            language.run_hip_nvidia_case(run.root, engines, cuda, rocm)
        elif kind == "hip-spirv":
            language.run_hip_spirv_case(run.root, engines, rocm)
        elif kind == "swift-legacy":
            language.run_swift_legacy_case(run.root, engines, swift)
        else:
            response = kind == "swift-response"
            language.run_swift_split_case(
                run.root, engines, swift, variant="force-rsp" if response else "default",
                extra_args=["-DCMAKE_NINJA_FORCE_RESPONSE_FILE=1"] if response else None,
            )
            for trace in run.root.glob("swift-split-*/swiftc.jsonl"):
                rows = language.read_jsonl(trace)
                check(any(row.get("phase") == "link" and row.get("package_name")
                          for row in rows), f"Missing Swift package name at executable link in {trace}.")
    finally:
        language.run_cmd = original
    return "pass"


def gpu(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    if case.id == "gpu/hip-wrapper-rejection":
        # The HIP module checks the compiler name before it runs the wrapper.
        wrapper = run.root / ("hipcc.exe" if os.name == "nt" else "hipcc")
        wrapper.touch()
        project = Project({"CMakeLists.txt": PREAMBLE + "project(Probe LANGUAGES HIP)\n"},
                          [f"-DCMAKE_HIP_COMPILER={wrapper}", "-DCMAKE_HIP_PLATFORM=amd"],
                          build=False, rejection=("CMAKE_HIP_COMPILER is set to the hipcc wrapper",))
        return differential(run, case, engines, project, None)
    if case.provider == "fixture":
        return language_fixture(run, case, engines)

    lang, = case.details
    if lang == "CUDA":
        driver = need_tool("nvcc")
        inspector = str(Path(driver).with_name("cuobjdump.exe" if os.name == "nt" else "cuobjdump"))
        if not Path(inspector).is_file():
            raise Unavailable("cuobjdump is missing from the CUDA toolkit.")
        arch = os.environ.get("WEFTI_CUDA_ARCH", "75")
        options = [f"-DCMAKE_CUDA_COMPILER={driver}", f"-DCMAKE_CUDA_ARCHITECTURES={arch}",
                   "-DCMAKE_CUDA_SEPARABLE_COMPILATION=ON"]
    else:
        driver = need_tool("hipcc")
        rocm = Path(run.success("provider", "rocm-path",
                                [need_tool("hipconfig"), "--rocmpath"]).strip())
        compiler = next((p for p in (rocm / "llvm/bin/clang++", rocm / "bin/clang++")
                         if p.is_file()), None)
        if compiler is None:
            raise Unavailable(f"ROCm Clang was not found in {rocm}.")
        inspector = str(compiler.with_name("llvm-objdump"))
        if not Path(inspector).is_file():
            raise Unavailable("llvm-objdump is missing from the ROCm toolkit.")
        arch = os.environ.get("WEFTI_HIP_ARCH", "gfx906")
        options = [f"-DCMAKE_HIP_COMPILER={compiler}", f"-DCMAKE_HIP_ARCHITECTURES={arch}",
                   f"-DCMAKE_HIP_COMPILER_ROCM_ROOT={rocm}", "-DCMAKE_HIP_PLATFORM=amd"]
    run.success("provider", "compiler-version", [driver, "--version"])
    suffix = "cu" if lang == "CUDA" else "hip"
    source = ('#include <hip/hip_runtime.h>\n' if lang == "HIP" else
              '#include <cuda_runtime.h>\n')
    source += "__global__ void kernel(int* output) { *output = value(); }\n"
    if lang == "CUDA":
        source = "__device__ int value();\n" + source
        source += "int main() { kernel<<<1, 1>>>(nullptr); return 0; }\n"
    else:
        source = "__device__ int value() { return 42; }\n" + source
        source += "int main() { hipLaunchKernelGGL(kernel, dim3(1), dim3(1), 0, 0, nullptr); return 0; }\n"
    files = {
        "CMakeLists.txt": PREAMBLE + f"project(GpuProbe LANGUAGES {lang})\n"
                      + f"add_executable(app main.{suffix}"
                      + (" device.cu)\n" if lang == "CUDA" else ")\n"),
        f"main.{suffix}": source,
    }
    if lang == "CUDA":
        files["device.cu"] = "__device__ int value() { return 42; }\n"
    project = Project(files, options)

    def inspect(name, engine, src, bld, output):
        binary = bld / ("app.exe" if os.name == "nt" else "app")
        if lang == "CUDA":
            device = run.success(name, "device-image", [inspector, "--list-elf", binary])
            images = sorted(set(re.findall(r"sm_(\d+)", device)))
            check(arch in images and "cmake_device_link" in output,
                  f"Missing CUDA device architecture or link: {images}")
        else:
            device = run.success(name, "device-image", [inspector, "--offloading", binary])
            images = sorted(set(re.findall(r"gfx[0-9a-z]+", device)))
            check(arch in images and f"--offload-arch={arch}" in output,
                  f"Missing HIP device architecture: {images}")
        return {"device_architectures": images, "fileapi": fileapi_artifacts(src, bld)}

    return differential(run, case, engines, project, inspect)


def swift(run: Run, case: Case, engines: list[tuple[str, Path]]) -> str:
    if case.provider == "fixture":
        if os.name == "nt":
            return windows_swift_fixture(run, case, engines)
        return language_fixture(run, case, engines)
    if sys.platform not in {"darwin", "linux"}:
        raise Unavailable("The real Swift cases require macOS or Linux.")
    xcode = case.generator == "Xcode"
    if xcode and sys.platform != "darwin":
        raise Unavailable("The Xcode Swift case requires macOS.")
    if case.details and sys.platform != "darwin":
        raise Unavailable("The Swift simulator cases require macOS and an Apple SDK.")
    swiftc = need_tool("swiftc")
    run.success("provider", "swift-version", [swiftc, "--version"])
    options = [f"-DCMAKE_Swift_COMPILER={swiftc}", "-DCMAKE_Swift_NUM_THREADS=2"]
    rejection = ()
    sdk = None
    target = []
    if case.details:
        sdk, mode = case.details
        sdk_path, sdk_version = apple_sdk(run, sdk)
        system, deployment, _, _ = APPLE[sdk]
        arch = "arm64" if sdk == "xrsimulator" or platform.machine() == "arm64" else "x86_64"
        options.extend(apple_options(sdk, arch))
        if mode == "explicit-target":
            os_name = "ios" if system == "iOS" else "xros"
            triple = f"{arch}-apple-{os_name}{deployment}-simulator"
            target = ["-target", triple]
            options.append(f"-DCMAKE_Swift_COMPILER_TARGET={triple}")
        else:
            rejection = ("is not able to compile a simple test program", "unable to load standard library for target")
    info = json.loads(run.success("provider", "target-info", [swiftc, "-print-target-info", *target]))
    module_triple = info["target"]["moduleTriple"]
    project = Project({
        "CMakeLists.txt": PREAMBLE + """project(SwiftProbe LANGUAGES Swift)
set(CMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_ALLOWED NO)
set(CMAKE_XCODE_ATTRIBUTE_CODE_SIGNING_REQUIRED NO)
add_library(core STATIC lib.swift)
add_executable(app main.swift)
set_property(TARGET app PROPERTY Swift_PACKAGE_NAME AppPackage)
target_link_libraries(app PRIVATE core)
""",
        "lib.swift": "public func value() -> Int { 42 }\n",
        "main.swift": "import core\nprint(value())\n",
    }, options, build=not rejection, rejection=rejection,
        build_options=xcode_options() if xcode else [])

    def inspect(name, engine, src, bld, output):
        artifact = [path for path in bld.glob("**/app") if path.is_file()
                    and not any(part.endswith(".dSYM") for part in path.relative_to(bld).parts)]
        check(len(artifact) == 1, f"Expected one Swift executable, found {artifact}.")
        binary, = artifact
        record = {"fileapi": fileapi_artifacts(src, bld)}
        if not xcode:
            modules = sorted({p.name for p in bld.glob("**/core.swiftmodule/*.swiftmodule")})
            check(modules == [f"{module_triple}.swiftmodule"], f"Wrong Swift module triple: {modules}")
            record["modules"] = modules
            link_lines = [line for line in output.splitlines() if "-emit-executable" in line]
            check(len(link_lines) == 1, f"Expected one split Swift link command: {link_lines}")
            check(re.search(r"(?:^|\s)-package-name\s+AppPackage(?:\s|$)", link_lines[0]),
                  "The split Swift executable link omitted its package name.")
            if sdk:
                check(all(arg in link_lines[0] for arg in [*target, "-sdk", sdk_path]),
                      "The Swift linker did not receive the compiler target and SDK.")
        if sdk:
            record["macho"] = macho(run, name, binary, sdk, sdk_version, deployment)
        else:
            check(run.success(name, "run", [binary], cwd=binary.parent).strip() == "42",
                  "The Swift executable did not print 42.")
        if not xcode:
            no_op = run.success(name, "no-op-build", [engine, "--build", bld, "--config", "Debug"])
            check("no work to do" in no_op, f"The Swift no-op build ran extra work: {no_op}")
            write_files(src, {"lib.swift": "public func value() -> Int { 43 }\n"})
            rebuilt = run.success(name, "rebuild", [engine, "--build", bld, "--config", "Debug",
                                                    "--parallel", "2", "--verbose"])
            check("lib.swift" in rebuilt and "-emit-executable" in rebuilt,
                  "The Swift edit did not rebuild the library and relink the executable.")
            if not sdk:
                check(run.success(name, "rerun", [binary], cwd=binary.parent).strip() == "43",
                      "The rebuilt Swift executable did not print 43.")
        return record

    return differential(run, case, engines, project, None if rejection else inspect)


HANDLERS = {"android": android, "apple": apple, "emscripten": emscripten, "gpu": gpu, "swift": swift}


def run_case(case: Case, root: Path, timeout: int, engines: list[tuple[str, Path]]) -> dict:
    directory = root / case.id
    directory.mkdir(parents=True)
    run = Run(directory, timeout)
    result = {**asdict(case), "family": case.family, "phases": run.phases, "work": str(directory)}
    try:
        result["status"] = HANDLERS[case.family](run, case, engines)
    except Unavailable as error:
        result.update(status="unavailable", message=str(error))
    except CaseError as error:
        result.update(status=error.status, message=str(error))
    except (OSError, ValueError, RuntimeError, KeyError, IndexError, StopIteration) as error:
        status = "difference" if any(p["phase"].startswith("wefti-") for p in run.phases) else "setup_failure"
        result.update(status=status, message=str(error) or type(error).__name__)
    return result


def emit_report(path: Path | None, report: dict) -> None:
    if path:
        path = path.resolve()
        path.parent.mkdir(parents=True, exist_ok=True)
        temporary = path.with_suffix(path.suffix + ".tmp")
        temporary.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        temporary.replace(path)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wefti", type=Path, default=os.environ.get("WEFTI_BINARY"),
                        help="Path to Wefti. The default comes from WEFTI_BINARY.")
    parser.add_argument("--oracle", type=Path, default=os.environ.get("WEFTI_ORACLE_CMAKE"),
                        help="Path to CMake 4.5.1.")
    parser.add_argument("--oracle-sha256", default=os.environ.get("WEFTI_ORACLE_SHA256"),
                        help="Require this SHA-256 checksum for the oracle binary.")
    parser.add_argument("--list", action="store_true", help="List cases without running tools.")
    parser.add_argument("--family", choices=FAMILIES, action="append", default=[])
    parser.add_argument("--case", action="append", default=[], help="Select an exact case ID.")
    parser.add_argument("--out-json", type=Path, help="Write the JSON report to this path.")
    parser.add_argument("--timeout", type=int, default=180, help="Deadline for one command in seconds.")
    args = parser.parse_args(argv)
    try:
        selected = select_cases(manifest(), args.family, args.case)
    except ValueError as error:
        parser.error(str(error))
    if args.list:
        for case in selected:
            print(f"{case.id}\t{case.provider}\t{case.generator}")
        return 0
    if args.timeout < 1:
        parser.error("--timeout must be at least 1 second.")
    if not args.oracle or not args.wefti:
        parser.error("Supply --wefti and --oracle, or set WEFTI_BINARY and WEFTI_ORACLE_CMAKE.")
    root = Path(tempfile.mkdtemp(prefix="wefti-cross-")).resolve()
    preflight = Run(root, args.timeout)
    engines = [("oracle", args.oracle.absolute()), ("wefti", args.wefti.absolute())]
    report = {"schema": 1, "normalization": 1, "work": str(root),
              "host": {"system": platform.system(), "architecture": platform.machine(),
                       "version": platform.release(), "runner_image": os.environ.get("ImageVersion")},
              "engines": {}, "preflight": preflight.phases, "cases": []}
    try:
        for name, binary in engines:
            if not binary.is_file():
                raise ValueError(f"The {name} binary does not exist: {binary}")
            digest = sha256(binary)
            if name == "oracle" and args.oracle_sha256 and digest != args.oracle_sha256.lower():
                raise ValueError("The oracle SHA-256 checksum does not match.")
            version = preflight.success(name, "version", [binary, "--version"]).splitlines()
            if not version or not version[0].strip():
                raise ValueError(f"The {name} version is empty.")
            if name == "oracle" and version[0] != ORACLE_VERSION:
                raise ValueError(f"Expected {ORACLE_VERSION!r}. Found {version[0]!r}.")
            report["engines"][name] = {"path": str(binary), "version": version[0], "sha256": digest}
        if git := command_path("git"):
            revision = preflight.command(
                "workspace-revision", [git, "-C", language.REPO_ROOT, "rev-parse", "HEAD"],
            )
            if revision.returncode == 0:
                report["workspace_revision"] = revision.stdout.strip()
    except (CaseError, ValueError, OSError) as error:
        report["error"] = str(error)
        emit_report(args.out_json, report)
        print(f"Preflight failed. {error}", file=sys.stderr)
        return 2

    print(f"Evidence is in {root}.", flush=True)
    counts: dict[str, int] = {}
    for case in selected:
        result = run_case(case, root, args.timeout, engines)
        report["cases"].append(result)
        status = result["status"]
        counts[status] = counts.get(status, 0) + 1
        print(f"{status.upper()} {case.id} [{case.provider}] {result.get('message', '')}".rstrip(),
              flush=True)
        report["summary"] = counts
        emit_report(args.out_json, report)
    successful = {"pass", "oracle_verified_rejection"}
    coverage = {result["family"] for result in report["cases"] if result["status"] in successful}
    missing = sorted({case.family for case in selected} - coverage)
    report["families_without_evidence"] = missing
    emit_report(args.out_json, report)
    if missing:
        print(f"Missing evidence for {', '.join(missing)}.", file=sys.stderr)
    tolerated = successful if args.case else successful | {"unavailable"}
    return int(bool(missing) or bool(set(counts) - tolerated))


if __name__ == "__main__":
    raise SystemExit(main())

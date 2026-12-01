#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Repack Wefti release archives into Python wheels.

The script reads the `.tar.gz` and `.zip` archives of one release and checks each
one against SHA256SUMS.txt. It then writes two wheels for each platform.

`wefti` holds the binaries and the bundled CMake data. It installs the `wefti`
and `wefti-lsp` commands. `wefti-cmake` depends on the same version of `wefti`
and installs the `cmake`, `ctest`, `cpack`, and `ccmake` commands. Its import
package is `wefti_cmake`, so it never takes the name of the `cmake` package on
PyPI.

The same input archives always give the same wheel contents and order.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
from pathlib import Path, PurePosixPath
import re
import struct
import sys
import tarfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]

# Zip timestamps cannot be older than 1980.
EPOCH = (1980, 1, 1, 0, 0, 0)
ARCHIVE_NAME = re.compile(
    r"wefti-(?P<version>\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)-"
    r"(?P<target>(?:x86_64|aarch64)-(?:apple-darwin|unknown-linux-gnu|pc-windows-msvc))"
    r"(?P<suffix>\.tar\.gz|\.zip)"
)
COMPAT_TOOLS = ("cmake", "ctest", "cpack", "ccmake")
LAUNCHERS = (*COMPAT_TOOLS, "wefti-lsp")
LICENCE_FILES = ("LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES.md")

# A wheel cannot hold a symbolic link, and a second copy of the engine would
# double the download. Each POSIX launcher passes the tool name to the engine
# with the same private arguments as the Windows launcher, `wefti-shim`.
# The engine then keeps CMAKE_COMMAND on the `cmake` file next to it.
POSIX_LAUNCHER = """#!/bin/sh
exec "${{0%/*}}/wefti" --wefti-internal-shim-tool={tool} --wefti-internal-shim-argv0 "$0" -- "$@"
"""

WEFTI_INIT = '''"""The Wefti binaries and the bundled CMake data."""

import os
import subprocess
import sys

__version__ = "{version}"

_PACKAGE_DIR = os.path.dirname(os.path.abspath(__file__))
WEFTI_BIN_DIR = os.path.join(_PACKAGE_DIR, "bin")
WEFTI_DATA_DIR = os.path.join(_PACKAGE_DIR, "share", "cmake-4.5")


def _run(program, argv0):
    """Replace this process with a program from WEFTI_BIN_DIR."""
    if os.name == "nt":
        path = os.path.join(WEFTI_BIN_DIR, program + ".exe")
        try:
            sys.exit(subprocess.call([path, *sys.argv[1:]]))
        except KeyboardInterrupt:
            sys.exit(130)
    os.execv(os.path.join(WEFTI_BIN_DIR, program), [argv0, *sys.argv[1:]])


def main():
    """Run `wefti`."""
    _run("wefti", os.path.join(WEFTI_BIN_DIR, "wefti"))


def lsp():
    """Run `wefti-lsp`."""
    _run("wefti-lsp", os.path.join(WEFTI_BIN_DIR, "wefti-lsp"))
'''

CMAKE_INIT = '''"""CMake command names that run Wefti in compatibility mode."""

import os

import wefti

__version__ = "{version}"


def _tool(name):
    wefti._run(name, os.path.join(wefti.WEFTI_BIN_DIR, name))


def cmake():
    """Run `cmake`."""
    _tool("cmake")


def ctest():
    """Run `ctest`."""
    _tool("ctest")


def cpack():
    """Run `cpack`."""
    _tool("cpack")


def ccmake():
    """Run `ccmake`."""
    _tool("ccmake")
'''

KEYWORDS = (
    "cmake,cmake-alternative,cmake-replacement,build-system,cpp,c,rust,ninja,ctest,cpack,"
    "lsp,scikit-build,scikit-build-core,faster-cmake"
)

PROJECT_URLS = (
    ("Homepage", "https://wefti.github.io/wefti/"),
    ("Repository", "https://github.com/wefti/wefti"),
    ("Documentation", "https://github.com/wefti/wefti/blob/main/docs/README.md"),
    ("Changelog", "https://github.com/wefti/wefti/releases"),
    ("Issues", "https://github.com/wefti/wefti/issues"),
)

# The wheels hold prebuilt native programs, so they name each operating system.
# Licence classifiers stay out because License-Expression replaces them (PEP 639).
CLASSIFIERS = (
    "Development Status :: 4 - Beta",
    "Environment :: Console",
    "Intended Audience :: Developers",
    "Operating System :: MacOS",
    "Operating System :: Microsoft :: Windows",
    "Operating System :: POSIX :: Linux",
    "Programming Language :: C",
    "Programming Language :: C++",
    "Programming Language :: Python :: 3",
    "Programming Language :: Rust",
    "Topic :: Software Development :: Build Tools",
)

WEFTI_SUMMARY = (
    "Faster drop-in CMake 4.5.1 replacement in safe Rust, "
    "with a formatter, a linter, and a language server"
)
CMAKE_SUMMARY = (
    "cmake, ctest, cpack, and ccmake commands that run Wefti, "
    "a faster drop-in CMake 4.5.1 replacement in Rust"
)

WEFTI_DESCRIPTION = """# Wefti

[Wefti](https://github.com/wefti/wefti) is a drop-in replacement for CMake 4.5.1
written in safe Rust. It reads your existing `CMakeLists.txt` files and writes
compatible build trees.

```sh
pip install wefti
wefti -S . -B build
wefti --build build
```

You can also run `uv tool install wefti`.

The package installs the `wefti` and `wefti-lsp` commands. It leaves your current
`cmake` command as it is. To run Wefti as `cmake`, `ctest`, `cpack`, and
`ccmake`, install `wefti-cmake`.

The `wefti` command adds a shared compiler probe cache, replay of unchanged
directories, `wefti fmt`, `wefti lint --fix`, `wefti explain`, and the
`wefti-lsp` language server. A build that calls `cmake`, such as a
scikit-build-core, pybind11, nanobind, or Cython extension build, runs Wefti
once `wefti-cmake` is installed in its environment. In that compatibility mode,
set `WEFTI_PROBE_CACHE=on` to turn on the probe cache.

Python code can find the binaries in `wefti.WEFTI_BIN_DIR` and the bundled CMake
data in `wefti.WEFTI_DATA_DIR`.

The Wefti code uses the `MIT OR Apache-2.0` licence. The bundled CMake modules
use the `BSD-3-Clause` licence, and the wheel includes each licence text. Wefti
is not affiliated with Kitware. CMake is a trademark of Kitware, Inc.
"""

CMAKE_DESCRIPTION = """# wefti-cmake

This package installs the `cmake`, `ctest`, `cpack`, and `ccmake` commands. Each
command runs [Wefti](https://github.com/wefti/wefti) in CMake 4.5.1 compatibility
mode.

Install it only in an environment where these commands should run Wefti. To keep
your current CMake, install the `wefti` package instead and run `wefti`.

Wefti is not affiliated with Kitware. CMake is a trademark of Kitware, Inc.
"""


class WheelError(Exception):
    """An input archive or option that the script cannot use."""


def pep440(version: str) -> str:
    """Convert a Cargo version to the form that Python tools require."""
    match = re.fullmatch(r"(\d+\.\d+\.\d+)(?:-(alpha|beta|rc)\.?(\d+))?", version)
    if not match:
        raise WheelError(f"Cannot convert version {version} to a Python version.")
    release, stage, number = match.groups()
    if stage is None:
        return release
    return f"{release}{ {'alpha': 'a', 'beta': 'b', 'rc': 'rc'}[stage]}{number}"


def macos_minimum(binary: bytes) -> tuple[int, int]:
    """Read the minimum macOS version from a 64-bit Mach-O executable."""
    if binary[:4] != b"\xcf\xfa\xed\xfe":
        raise WheelError("bin/wefti is not a 64-bit Mach-O file.")
    count = struct.unpack_from("<I", binary, 16)[0]
    offset = 32
    for _ in range(count):
        command, size = struct.unpack_from("<II", binary, offset)
        if size < 8:
            break
        if command in (0x32, 0x24):  # LC_BUILD_VERSION, LC_VERSION_MIN_MACOSX
            field = offset + (12 if command == 0x32 else 8)
            packed = struct.unpack_from("<I", binary, field)[0]
            return packed >> 16, (packed >> 8) & 0xFF
        offset += size
    raise WheelError("bin/wefti does not state a minimum macOS version.")


def glibc_requirements(binary: bytes) -> list[tuple[int, int]]:
    """Read the glibc versions that the loader requires from a 64-bit ELF file.

    The result omits weak requirements. The loader starts a program on a glibc
    that does not have a weak version.
    """
    if binary[:6] != b"\x7fELF\x02\x01":
        raise WheelError("A Linux executable is not a 64-bit little-endian ELF file.")
    section_offset = struct.unpack_from("<Q", binary, 0x28)[0]
    entry_size, count = struct.unpack_from("<HH", binary, 0x3A)
    sections = [
        struct.unpack_from("<IIQQQQIIQQ", binary, section_offset + index * entry_size)
        for index in range(count)
    ]
    versions = []
    for section in sections:
        if section[1] != 0x6FFFFFFE:  # SHT_GNU_verneed
            continue
        entry, strings, entries = section[4], sections[section[6]][4], section[7]
        for _ in range(entries):
            _, names, _, first, following = struct.unpack_from("<HHIII", binary, entry)
            auxiliary = entry + first
            for _ in range(names):
                _, flags, _, name, step = struct.unpack_from("<IHHII", binary, auxiliary)
                text = binary[strings + name:binary.index(b"\0", strings + name)]
                version = re.fullmatch(rb"GLIBC_(\d+)\.(\d+)(?:\.\d+)?", text)
                if version and not flags & 2:  # VER_FLG_WEAK
                    versions.append((int(version[1]), int(version[2])))
                auxiliary += step
            entry += following
    return versions


def platform_tag(target: str, executables: list[bytes]) -> str:
    """Return the wheel platform tag for a Rust target and its executables."""
    arch = target.split("-", 1)[0]
    if target.endswith("-pc-windows-msvc"):
        return "win_amd64" if arch == "x86_64" else "win_arm64"
    try:
        if target.endswith("-apple-darwin"):
            major, minor = macos_minimum(executables[0])
            # pip accepts only a zero minor version from macOS 11.
            if major >= 11:
                minor = 0
            return f"macosx_{major}_{minor}_{'arm64' if arch == 'aarch64' else arch}"
        versions = [version for binary in executables for version in glibc_requirements(binary)]
        if not versions:
            raise WheelError("The Linux executables require no glibc version.")
        # manylinux2014 is the oldest policy that covers both architectures.
        major, minor = max(*versions, (2, 17))
    except (struct.error, IndexError, ValueError) as error:
        raise WheelError(f"An executable has a damaged header ({error}).") from error
    return f"manylinux_{major}_{minor}_{arch}"


def read_archive(path: Path) -> dict[str, bytes]:
    """Return the regular files of a release archive, without its top directory."""
    members: list[tuple[str, bytes]] = []
    if path.name.endswith(".zip"):
        with zipfile.ZipFile(path) as archive:
            members = [(info.filename, archive.read(info)) for info in archive.infolist() if not info.is_dir()]
    else:
        with tarfile.open(path, "r:gz") as archive:
            for member in archive:
                if member.isfile():
                    members.append((member.name, archive.extractfile(member).read()))
                elif not (member.isdir() or member.issym()):
                    raise WheelError(f"{path.name} has an unsupported entry {member.name!r}.")

    files: dict[str, bytes] = {}
    tops = set()
    for name, data in members:
        parts = PurePosixPath(name).parts
        if len(parts) < 2 or name.startswith("/") or "\\" in name or ".." in parts or ":" in name:
            raise WheelError(f"{path.name} has an invalid path {name!r}.")
        tops.add(parts[0])
        relative = "/".join(parts[1:])
        if relative in files:
            raise WheelError(f"{path.name} has the entry {name!r} twice.")
        files[relative] = data
    if len(tops) != 1:
        raise WheelError(f"{path.name} must have one top-level directory.")
    return files


def verify_checksum(archive: Path, checksums: Path) -> None:
    """Require exactly one matching SHA-256 line for the archive."""
    expected = [
        fields[0].lower()
        for line in checksums.read_text(encoding="ascii").splitlines()
        if len(fields := line.split()) == 2 and fields[1].lstrip("*") == archive.name
    ]
    if expected != [hashlib.sha256(archive.read_bytes()).hexdigest()]:
        raise WheelError(f"SHA-256 mismatch or missing checksum for {archive.name}.")


def metadata(name: str, version: str, summary: str, description: str,
             requires: list[str], licence_files: list[str]) -> bytes:
    """Write core metadata 2.4, which defines License-Expression."""
    license_expr = (
        "(MIT OR Apache-2.0) AND BSD-3-Clause"
        if name == "wefti"
        else "MIT OR Apache-2.0"
    )
    lines = [
        "Metadata-Version: 2.4",
        f"Name: {name}",
        f"Version: {version}",
        f"Summary: {summary}",
        f"License-Expression: {license_expr}",
        *(f"License-File: {licence}" for licence in licence_files),
        *(f"Project-URL: {label}, {url}" for label, url in PROJECT_URLS),
        f"Keywords: {KEYWORDS}",
        *(f"Classifier: {classifier}" for classifier in CLASSIFIERS),
        "Requires-Python: >=3.8",
        *(f"Requires-Dist: {requirement}" for requirement in requires),
        "Description-Content-Type: text/markdown",
    ]
    return ("\n".join(lines) + "\n\n" + description).encode("utf-8")


def write_wheel(out_dir: Path, distribution: str, version: str, tag: str,
                files: dict[str, tuple[bytes, bool]], entry_points: dict[str, str],
                metadata_bytes: bytes) -> Path:
    """Write one wheel. `files` maps a path to its contents and executable bit."""
    stem = f"{distribution.replace('-', '_')}-{version}"
    dist_info = f"{stem}.dist-info"
    wheel_lines = [
        "Wheel-Version: 1.0",
        "Generator: wefti-build-wheels",
        "Root-Is-Purelib: false",
        f"Tag: py3-none-{tag}",
    ]
    scripts = "".join(f"{name} = {target}\n" for name, target in entry_points.items())
    files = dict(files)
    files[f"{dist_info}/METADATA"] = (metadata_bytes, False)
    files[f"{dist_info}/WHEEL"] = (("\n".join(wheel_lines) + "\n").encode("ascii"), False)
    files[f"{dist_info}/entry_points.txt"] = (f"[console_scripts]\n{scripts}".encode("ascii"), False)

    record_name = f"{dist_info}/RECORD"
    record = []
    for name in sorted(files):
        data = files[name][0]
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode("ascii")
        quoted = '"' + name.replace('"', '""') + '"' if "," in name or '"' in name else name
        record.append(f"{quoted},sha256={digest},{len(data)}")
    record.append(f"{record_name},,")
    files[record_name] = (("\n".join(record) + "\n").encode("utf-8"), False)

    path = out_dir / f"{stem}-py3-none-{tag}.whl"
    partial = path.with_name(path.name + ".partial")
    # The .dist-info entries go last, as the wheel format recommends.
    order = sorted(files, key=lambda name: (name.startswith(dist_info + "/"), name == record_name, name))
    with zipfile.ZipFile(partial, "w") as wheel:
        for name in order:
            data, executable = files[name]
            info = zipfile.ZipInfo(name, date_time=EPOCH)
            info.create_system = 3
            info.external_attr = (0o100755 if executable else 0o100644) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            wheel.writestr(info, data, compresslevel=9)
    partial.replace(path)
    return path


def build_wheels(archive: Path, checksums: Path, out_dir: Path) -> list[Path]:
    """Build the `wefti` and `wefti-cmake` wheels for one release archive."""
    match = ARCHIVE_NAME.fullmatch(archive.name)
    if not match:
        raise WheelError(f"{archive.name} is not a Wefti release archive name.")
    verify_checksum(archive, checksums)
    version = pep440(match["version"])
    target = match["target"]
    windows = target.endswith("-pc-windows-msvc")
    if windows != (match["suffix"] == ".zip"):
        raise WheelError(f"{archive.name} has the wrong archive format for {target}.")
    suffix = ".exe" if windows else ""
    contents = read_archive(archive)

    engines = [f"bin/wefti{suffix}"]
    if f"bin/wefti-verify{suffix}" in contents:
        engines.append(f"bin/wefti-verify{suffix}")
    required = [engines[0], "share/cmake-4.5/Modules/CMake.cmake",
                "share/cmake-4.5/Templates/CPackConfig.cmake.in", *LICENCE_FILES]
    if windows:
        # The Windows archive holds a real launcher program for each tool name.
        required += [f"bin/{tool}.exe" for tool in LAUNCHERS]
    for name in required:
        if name not in contents:
            raise WheelError(f"{archive.name} does not contain {name}.")
    tag = platform_tag(target, [contents[name] for name in engines])

    files: dict[str, tuple[bytes, bool]] = {
        "wefti/__init__.py": (WEFTI_INIT.format(version=version).encode("utf-8"), False),
        "wefti/__main__.py": (b"from wefti import main\n\nmain()\n", False),
    }
    for name in engines:
        files[f"wefti/{name}"] = (contents[name], True)
    for tool in LAUNCHERS:
        launcher = contents[f"bin/{tool}.exe"] if windows else POSIX_LAUNCHER.format(tool=tool).encode("ascii")
        files[f"wefti/bin/{tool}{suffix}"] = (launcher, True)
    for name, data in contents.items():
        if name.startswith("share/cmake-4.5/"):
            # Some CMake modules are scripts that CMake runs directly.
            files[f"wefti/{name}"] = (data, data.startswith(b"#!"))

    licences = sorted(
        name for name in contents
        if name in LICENCE_FILES or name.startswith("third_party/licences/")
    )
    for name in licences:
        files[f"wefti-{version}.dist-info/licenses/{name}"] = (contents[name], False)

    out_dir.mkdir(parents=True, exist_ok=True)
    engine = write_wheel(
        out_dir, "wefti", version, tag, files,
        {"wefti": "wefti:main", "wefti-lsp": "wefti:lsp"},
        metadata("wefti", version, WEFTI_SUMMARY, WEFTI_DESCRIPTION, [], licences),
    )

    shim_licences = ["LICENSE-APACHE", "LICENSE-MIT"]
    shim_files = {"wefti_cmake/__init__.py": (CMAKE_INIT.format(version=version).encode("utf-8"), False)}
    for name in shim_licences:
        shim_files[f"wefti_cmake-{version}.dist-info/licenses/{name}"] = (contents[name], False)
    shim = write_wheel(
        out_dir, "wefti-cmake", version, tag, shim_files,
        {tool: f"wefti_cmake:{tool}" for tool in COMPAT_TOOLS},
        metadata("wefti-cmake", version, CMAKE_SUMMARY, CMAKE_DESCRIPTION,
                 [f"wefti=={version}"], shim_licences),
    )
    return [engine, shim]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Repack Wefti release archives into Python wheels.")
    parser.add_argument("archives", nargs="*", type=Path,
                        help="release archives (default: every wefti-* archive in --dist)")
    parser.add_argument("--dist", type=Path, default=ROOT / "dist", help="directory of release archives")
    parser.add_argument("--checksums", type=Path, help="checksum file (default: SHA256SUMS.txt in --dist)")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist" / "wheels", help="wheel output directory")
    args = parser.parse_args(argv)

    checksums = args.checksums or args.dist / "SHA256SUMS.txt"
    archives = args.archives or sorted(
        path for path in args.dist.glob("wefti-*") if ARCHIVE_NAME.fullmatch(path.name)
    )
    try:
        if not archives:
            raise WheelError(f"Found no release archive in {args.dist}.")
        if not checksums.is_file():
            raise WheelError(f"{checksums} does not exist. Wheels need verified archives.")
        for archive in archives:
            for wheel in build_wheels(archive, checksums, args.out_dir):
                print(wheel)
    except (OSError, UnicodeError, WheelError, tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"build-wheels.py: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

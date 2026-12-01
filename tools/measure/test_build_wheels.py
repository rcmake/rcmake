# SPDX-License-Identifier: MIT OR Apache-2.0
"""Unit tests for scripts/build-wheels.py."""

from __future__ import annotations

import base64
import csv
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import struct
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import textwrap
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "build-wheels.py"

spec = importlib.util.spec_from_file_location("build_wheels", SCRIPT)
build_wheels = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build_wheels)

LINUX = "x86_64-unknown-linux-gnu"
LINUX_TAG = "manylinux_2_34_x86_64"
LICENCES = (
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "THIRD_PARTY_NOTICES.md",
    "third_party/licences/CMake-BSD-3-Clause.txt",
)


def fake_elf(versions: list[tuple[str, int]]) -> bytes:
    """Return a 64-bit ELF that has only a version-need section.

    Each entry of `versions` is a version name and its `vna_flags` value.
    """
    names = b"\0libc.so.6\0"
    entries = b""
    for index, (version, flags) in enumerate(versions):
        step = 16 if index + 1 < len(versions) else 0
        entries += struct.pack("<IHHII", 0, flags, 0, len(names), step)
        names += version.encode("ascii") + b"\0"
    verneed = struct.pack("<HHIII", 1, len(versions), 1, 16, 0) + entries
    verneed_offset = 64
    names_offset = verneed_offset + len(verneed)
    section_offset = names_offset + len(names)
    sections = struct.pack("<IIQQQQIIQQ", *[0] * 10)
    sections += struct.pack("<IIQQQQIIQQ", 0, 0x6FFFFFFE, 0, 0, verneed_offset, len(verneed), 2, 1, 4, 0)
    sections += struct.pack("<IIQQQQIIQQ", 0, 3, 0, 0, names_offset, len(names), 0, 0, 1, 0)
    header = bytearray(64)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<Q", header, 0x28, section_offset)
    struct.pack_into("<HH", header, 0x3A, 64, 3)
    return bytes(header) + verneed + names + sections


def fake_macho(minos: tuple[int, int]) -> bytes:
    header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, 1, 24, 0, 0)
    version = (minos[0] << 16) | (minos[1] << 8)
    return header + struct.pack("<IIIIII", 0x32, 24, 1, version, version, 0)


def fake_engine() -> bytes:
    """A shell script that prints its arguments.

    It has no ELF header, so the tests replace the glibc reader.
    """
    return b'#!/bin/sh\nprintf "%s\\n" "$@"\nexit 0\n'


def release_files(version: str, engine: bytes, *, windows: bool = False) -> dict[str, bytes]:
    suffix = ".exe" if windows else ""
    files = {
        f"bin/wefti{suffix}": engine,
        f"bin/wefti-verify{suffix}": engine,
        "share/cmake-4.5/Modules/CMake.cmake": b"# fake module\n",
        "share/cmake-4.5/Modules/SquishRunTestCase.sh": b"#!/bin/sh\n",
        "share/cmake-4.5/Templates/CPackConfig.cmake.in": b"# fake template\n",
        "share/man/man1/wefti.1": b"fake manual\n",
        **{name: f"{name} {version}\n".encode("ascii") for name in LICENCES},
    }
    if windows:
        for tool in build_wheels.LAUNCHERS:
            files[f"bin/{tool}.exe"] = b"MZ launcher " + tool.encode("ascii")
    return files


def write_archive(directory: Path, version: str, target: str, files: dict[str, bytes]) -> Path:
    top = f"wefti-{version}-{target}"
    if target.endswith("-windows-msvc"):
        path = directory / f"{top}.zip"
        with zipfile.ZipFile(path, "w") as archive:
            for name, data in files.items():
                archive.writestr(f"{top}/{name}", data)
    else:
        path = directory / f"{top}.tar.gz"
        with tarfile.open(path, "w:gz") as archive:
            for name, data in files.items():
                info = tarfile.TarInfo(f"{top}/{name}")
                info.size = len(data)
                info.mode = 0o755 if name.startswith("bin/") else 0o644
                archive.addfile(info, io.BytesIO(data))
            for tool in build_wheels.LAUNCHERS:
                link = tarfile.TarInfo(f"{top}/bin/{tool}")
                link.type = tarfile.SYMTYPE
                link.linkname = "wefti"
                archive.addfile(link)
    return path


def write_checksums(directory: Path, *archives: Path) -> Path:
    path = directory / "SHA256SUMS.txt"
    path.write_text(
        "".join(f"{hashlib.sha256(a.read_bytes()).hexdigest()}  {a.name}\n" for a in archives),
        encoding="ascii",
    )
    return path


def install(wheel: Path, site: Path) -> None:
    """Unpack a wheel and restore the executable bits, as pip does."""
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            path = Path(archive.extract(info, site))
            if (info.external_attr >> 16) & 0o111:
                path.chmod(0o755)


class BuildWheelsTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.dist = self.root / "dist"
        self.dist.mkdir()
        self.out = self.root / "wheels"
        original = build_wheels.glibc_requirements
        self.addCleanup(setattr, build_wheels, "glibc_requirements", original)
        self.parse_elf = original
        build_wheels.glibc_requirements = lambda binary: [(2, 34)]

    def build(self, target: str = LINUX, version: str = "0.3.0",
              out: Path | None = None) -> tuple[Path, Path]:
        windows = target.endswith("-windows-msvc")
        engine = fake_macho((11, 0)) if target.endswith("-apple-darwin") else fake_engine()
        archive = write_archive(self.dist, version, target, release_files(version, engine, windows=windows))
        checksums = write_checksums(self.dist, archive)
        wefti, shim = build_wheels.build_wheels(archive, checksums, out or self.out)
        return wefti, shim

    def read(self, wheel: Path, name: str) -> str:
        with zipfile.ZipFile(wheel) as archive:
            return archive.read(name).decode("utf-8")

    def test_wheel_names_and_contents(self) -> None:
        wefti, shim = self.build()
        self.assertEqual(wefti.name, f"wefti-0.3.0-py3-none-{LINUX_TAG}.whl")
        self.assertEqual(shim.name, f"wefti_cmake-0.3.0-py3-none-{LINUX_TAG}.whl")
        with zipfile.ZipFile(wefti) as archive:
            modes = {info.filename: (info.external_attr >> 16) & 0o777 for info in archive.infolist()}
        for name in ("wefti", "wefti-verify", "wefti-lsp", "cmake", "ctest", "cpack", "ccmake"):
            self.assertEqual(modes[f"wefti/bin/{name}"], 0o755, name)
        self.assertEqual(modes["wefti/share/cmake-4.5/Modules/CMake.cmake"], 0o644)
        self.assertEqual(modes["wefti/share/cmake-4.5/Modules/SquishRunTestCase.sh"], 0o755)
        self.assertIn("wefti/share/cmake-4.5/Templates/CPackConfig.cmake.in", modes)
        for licence in LICENCES:
            self.assertIn(f"wefti-0.3.0.dist-info/licenses/{licence}", modes)
        self.assertNotIn("wefti/share/man/man1/wefti.1", modes)
        self.assertLess(len(self.read(wefti, "wefti/bin/cmake")), 200, "The launcher must not copy the engine")

    def test_the_compat_wheel_does_not_take_the_cmake_namespace(self) -> None:
        wefti, shim = self.build()
        for wheel in (wefti, shim):
            with zipfile.ZipFile(wheel) as archive:
                tops = {name.split("/")[0] for name in archive.namelist()}
            self.assertNotIn("cmake", tops)
        self.assertIn("wefti_cmake", tops)

    def test_record_lists_every_file_with_its_hash_and_size(self) -> None:
        for wheel in self.build():
            with zipfile.ZipFile(wheel) as archive:
                record_name = next(n for n in archive.namelist() if n.endswith(".dist-info/RECORD"))
                rows = list(csv.reader(io.StringIO(archive.read(record_name).decode("utf-8"))))
                self.assertEqual(sorted(row[0] for row in rows), sorted(archive.namelist()))
                for name, digest, size in rows:
                    if name == record_name:
                        self.assertEqual((digest, size), ("", ""))
                        continue
                    data = archive.read(name)
                    expected = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
                    self.assertEqual(digest, f"sha256={expected.decode('ascii')}", name)
                    self.assertEqual(int(size), len(data), name)

    def test_metadata_wheel_file_and_entry_points(self) -> None:
        wefti, shim = self.build()
        metadata = self.read(wefti, "wefti-0.3.0.dist-info/METADATA")
        headers, _, description = metadata.partition("\n\n")
        for line in (
            "Metadata-Version: 2.4",
            "Name: wefti",
            "Version: 0.3.0",
            "License-Expression: (MIT OR Apache-2.0) AND BSD-3-Clause",
            "License-File: LICENSE-MIT",
            "License-File: third_party/licences/CMake-BSD-3-Clause.txt",
            "Project-URL: Repository, https://github.com/wefti/wefti",
            "Description-Content-Type: text/markdown",
        ):
            self.assertIn(line, headers.splitlines())
        self.assertNotIn("Requires-Dist", headers)
        self.assertTrue(description.startswith("# Wefti\n"))
        self.assertIn(
            "Keywords: cmake,cmake-alternative,cmake-replacement,build-system,cpp,c,rust,ninja,ctest,cpack,"
            "lsp,scikit-build,scikit-build-core,faster-cmake",
            headers.splitlines(),
        )
        self.assertIn(
            "Summary: Faster drop-in CMake 4.5.1 replacement in safe Rust, with a formatter, a linter, and a language server",
            headers.splitlines(),
        )
        urls = [line.partition(": ")[2].partition(", ")[0] for line in headers.splitlines() if line.startswith("Project-URL: ")]
        self.assertEqual(urls, ["Homepage", "Repository", "Documentation", "Changelog", "Issues"])
        classifiers = [line for line in headers.splitlines() if line.startswith("Classifier: ")]
        for classifier in (
            "Classifier: Programming Language :: Rust",
            "Classifier: Programming Language :: C++",
            "Classifier: Operating System :: Microsoft :: Windows",
            "Classifier: Topic :: Software Development :: Build Tools",
        ):
            self.assertIn(classifier, classifiers)
        self.assertFalse([c for c in classifiers if c.startswith("Classifier: License ::")], "License-Expression replaces licence classifiers")
        self.assertIn("scikit-build-core", description)
        self.assertIn("WEFTI_PROBE_CACHE=on", description)
        shim_metadata = self.read(shim, "wefti_cmake-0.3.0.dist-info/METADATA")
        self.assertIn("Name: wefti-cmake", shim_metadata.splitlines())
        self.assertIn("Requires-Dist: wefti==0.3.0", shim_metadata.splitlines())
        shim_headers = shim_metadata.partition("\n\n")[0].splitlines()
        self.assertIn("Keywords: " + headers.split("Keywords: ", 1)[1].splitlines()[0], shim_headers)
        self.assertTrue(any(line.startswith("Summary: cmake, ctest, cpack, and ccmake commands that run Wefti") for line in shim_headers))
        self.assertIn("Project-URL: Changelog, https://github.com/wefti/wefti/releases", shim_headers)
        self.assertEqual(
            self.read(wefti, "wefti-0.3.0.dist-info/WHEEL"),
            f"Wheel-Version: 1.0\nGenerator: wefti-build-wheels\nRoot-Is-Purelib: false\nTag: py3-none-{LINUX_TAG}\n",
        )
        self.assertEqual(
            self.read(wefti, "wefti-0.3.0.dist-info/entry_points.txt"),
            "[console_scripts]\nwefti = wefti:main\nwefti-lsp = wefti:lsp\n",
        )
        self.assertEqual(
            self.read(shim, "wefti_cmake-0.3.0.dist-info/entry_points.txt"),
            "[console_scripts]\ncmake = wefti_cmake:cmake\nctest = wefti_cmake:ctest\n"
            "cpack = wefti_cmake:cpack\nccmake = wefti_cmake:ccmake\n",
        )

    def test_the_same_input_gives_the_same_bytes_and_order(self) -> None:
        first = self.build()
        archive = self.dist / f"wefti-0.3.0-{LINUX}.tar.gz"
        second = build_wheels.build_wheels(archive, self.dist / "SHA256SUMS.txt", self.root / "again")
        for left, right in zip(first, second):
            self.assertEqual(left.read_bytes(), right.read_bytes(), left.name)
        with zipfile.ZipFile(first[0]) as wheel:
            self.assertEqual({info.date_time for info in wheel.infolist()}, {(1980, 1, 1, 0, 0, 0)})
            names = wheel.namelist()
        self.assertTrue(names[-1].endswith(".dist-info/RECORD"))

    def test_platform_tags(self) -> None:
        self.assertEqual(build_wheels.platform_tag("aarch64-apple-darwin", [fake_macho((11, 0))]),
                         "macosx_11_0_arm64")
        self.assertEqual(build_wheels.platform_tag("x86_64-apple-darwin", [fake_macho((10, 12))]),
                         "macosx_10_12_x86_64")
        self.assertEqual(build_wheels.platform_tag("aarch64-apple-darwin", [fake_macho((14, 4))]),
                         "macosx_14_0_arm64")
        self.assertEqual(build_wheels.platform_tag("x86_64-pc-windows-msvc", [b"MZ"]), "win_amd64")
        self.assertEqual(build_wheels.platform_tag("aarch64-pc-windows-msvc", [b"MZ"]), "win_arm64")

    def test_linux_tag_uses_the_newest_required_glibc_and_skips_weak_ones(self) -> None:
        build_wheels.glibc_requirements = self.parse_elf
        engine = fake_elf([("GLIBC_2.2.5", 0), ("GLIBC_2.34", 0), ("GLIBC_2.39", 2)])
        companion = fake_elf([("GLIBC_2.28", 0)])
        self.assertEqual(build_wheels.platform_tag(LINUX, [engine, companion]), "manylinux_2_34_x86_64")
        self.assertEqual(
            build_wheels.platform_tag("aarch64-unknown-linux-gnu", [fake_elf([("GLIBC_2.39", 0)])]),
            "manylinux_2_39_aarch64",
        )
        for damaged in (b"not an ELF file", engine[:80]):
            with self.assertRaises(build_wheels.WheelError):
                build_wheels.platform_tag(LINUX, [damaged])

    def test_macos_and_windows_wheels(self) -> None:
        mac, _ = self.build("aarch64-apple-darwin")
        self.assertEqual(mac.name, "wefti-0.3.0-py3-none-macosx_11_0_arm64.whl")
        windows, shim = self.build("x86_64-pc-windows-msvc")
        self.assertEqual(windows.name, "wefti-0.3.0-py3-none-win_amd64.whl")
        self.assertTrue(shim.name.endswith("-win_amd64.whl"))
        with zipfile.ZipFile(windows) as archive:
            for tool in build_wheels.LAUNCHERS:
                self.assertEqual(archive.read(f"wefti/bin/{tool}.exe"), b"MZ launcher " + tool.encode("ascii"))
            self.assertIn("wefti/bin/wefti.exe", archive.namelist())

    def test_prerelease_versions_use_the_python_form(self) -> None:
        wefti, shim = self.build(version="0.4.0-rc.1")
        self.assertTrue(wefti.name.startswith("wefti-0.4.0rc1-"))
        self.assertIn("Requires-Dist: wefti==0.4.0rc1",
                      self.read(shim, "wefti_cmake-0.4.0rc1.dist-info/METADATA"))
        self.assertEqual(build_wheels.pep440("1.0.0-beta2"), "1.0.0b2")
        with self.assertRaises(build_wheels.WheelError):
            build_wheels.pep440("1.0.0-nightly")

    def test_bad_checksum_unsafe_path_and_missing_data_are_rejected(self) -> None:
        archive = write_archive(self.dist, "0.3.0", LINUX, release_files("0.3.0", fake_engine()))
        checksums = self.dist / "SHA256SUMS.txt"
        for text in ("", f"{'0' * 64}  {archive.name}\n"):
            checksums.write_text(text, encoding="ascii")
            with self.assertRaisesRegex(build_wheels.WheelError, "SHA-256"):
                build_wheels.build_wheels(archive, checksums, self.out)
        for files, message in (
            ({**release_files("0.3.0", fake_engine()), "../escape": b"x"}, "invalid path"),
            ({"bin/wefti": fake_engine()}, "does not contain"),
        ):
            archive = write_archive(self.dist, "0.3.0", LINUX, files)
            with self.assertRaisesRegex(build_wheels.WheelError, message):
                build_wheels.build_wheels(archive, write_checksums(self.dist, archive), self.out)
        self.assertEqual(list(self.out.glob("*.whl")), [])

    def test_command_line_builds_every_archive_and_requires_checksums(self) -> None:
        archive = write_archive(self.dist, "0.3.0", "aarch64-apple-darwin",
                                release_files("0.3.0", fake_macho((11, 0))))
        command = [sys.executable, str(SCRIPT), "--dist", str(self.dist), "--out-dir", str(self.out)]
        missing = subprocess.run(command, capture_output=True, text=True, timeout=60)
        self.assertEqual(missing.returncode, 1)
        self.assertIn("Wheels need verified archives.", missing.stderr)
        write_checksums(self.dist, archive)
        built = subprocess.run(command, capture_output=True, text=True, timeout=60)
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertEqual(len(built.stdout.splitlines()), 2)

    def run_python(self, site: Path, code: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, "-S", "-c", textwrap.dedent(code)],
            env={**os.environ, "PYTHONPATH": str(site)},
            cwd=self.root,
            capture_output=True,
            text=True,
            timeout=30,
        )

    @unittest.skipIf(os.name == "nt", "The fake engine is a POSIX shell script")
    def test_unpacked_entry_points_run_the_engine_with_the_correct_arguments(self) -> None:
        # A space in the path checks the quotes in the launchers.
        site = self.root / "site packages"
        for wheel in self.build():
            install(wheel, site)
        data = self.run_python(site, """
            import os, wefti
            print(wefti.WEFTI_BIN_DIR)
            print(os.path.isfile(os.path.join(wefti.WEFTI_DATA_DIR, "Modules", "CMake.cmake")))
        """)
        self.assertEqual(data.returncode, 0, data.stderr)
        bin_dir, has_data = data.stdout.splitlines()
        self.assertEqual(Path(bin_dir).resolve(), (site / "wefti" / "bin").resolve())
        self.assertEqual(has_data, "True")

        native = self.run_python(site, """
            import sys, wefti
            sys.argv = ["wefti", "-S", "a b"]
            wefti.main()
        """)
        self.assertEqual(native.stdout.splitlines(), ["-S", "a b"], native.stderr)

        for module, function, tool in (
            ("wefti", "lsp", "wefti-lsp"),
            *(("wefti_cmake", tool, tool) for tool in build_wheels.COMPAT_TOOLS),
        ):
            with self.subTest(tool=tool):
                result = self.run_python(site, f"""
                    import sys, {module}
                    sys.argv = ["{tool}", "--version", "a b"]
                    {module}.{function}()
                """)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.splitlines(),
                    [
                        f"--wefti-internal-shim-tool={tool}",
                        "--wefti-internal-shim-argv0",
                        os.path.join(bin_dir, tool),
                        "--",
                        "--version",
                        "a b",
                    ],
                )

    def test_windows_entry_points_return_the_launcher_exit_code(self) -> None:
        site = self.root / "site"
        for wheel in self.build("x86_64-pc-windows-msvc"):
            install(wheel, site)
        result = self.run_python(site, """
            import os, sys, types, wefti, wefti_cmake

            def call(command):
                print(os.path.basename(command[0]), *command[1:])
                return 7

            wefti.os = types.SimpleNamespace(name="nt", path=os.path)
            wefti.subprocess = types.SimpleNamespace(call=call)
            sys.argv = ["cmake", "--build", "out"]
            wefti_cmake.cmake()
        """)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(result.stdout.strip(), "cmake.exe --build out")


if __name__ == "__main__":
    unittest.main()

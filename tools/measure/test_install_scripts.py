# SPDX-License-Identifier: MIT OR Apache-2.0
"""Unit tests for scripts/install.sh and scripts/install.ps1."""

from __future__ import annotations

import hashlib
import io
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[2]
DIST_SH = ROOT / "scripts" / "dist.sh"
INSTALL_SH = ROOT / "scripts" / "install.sh"
INSTALL_PS1 = ROOT / "scripts" / "install.ps1"
EXTRA_SHARE_FILES = (
    "share/man/man1/wefti.1",
    "share/man/man1/ccmake.1",
    "share/bash-completion/completions/wefti",
    "share/zsh/site-functions/_wefti",
    "share/fish/vendor_completions.d/wefti.fish",
    "share/wefti/completions/wefti.ps1",
)
DOC_FILES = (
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "THIRD_PARTY_NOTICES.md",
    "third_party/licences/CMake-BSD-3-Clause.txt",
    "third_party/licences/calcifer-macos-acl-MIT.txt",
    "third_party/licences/encoding_rs-WHATWG-BSD-3-Clause.txt",
    "third_party/licences/zstd-BSD-3-Clause.txt",
)
MODULE_EXEC_HELPERS = (
    "share/cmake-4.5/Modules/Compiler/XL-Fortran/cpp",
    "share/cmake-4.5/Modules/SquishRunTestCase.sh",
    "share/cmake-4.5/Modules/Squish4RunTestCase.sh",
    "share/cmake-4.5/Modules/Platform/AIX/ExportImportList",
)


def _make_fake_archive(
    dest_dir: Path,
    *,
    version: str = "0.1.0",
    archive_name: str | None = None,
    lsp_mode: str = "standalone",
    lsp_link_target: str = "wefti",
    verify_mode: str = "absent",
    verify_version: str | None = None,
    wefti_is_symlink: bool = False,
    sidecar: str = "valid",
    extra_marker: str = "v1",
    include_completions_and_man: bool = False,
    include_licences: bool = False,
    extra_doc_files: dict[str, str] | None = None,
    include_module_helpers: bool = False,
    fail_installed_version: bool = False,
    omit_wefti_version_token: bool = False,
    symlink_extra_path: str | None = None,
) -> Path:
    """Create a synthetic release .tar.gz archive and optional .sha256 sidecar."""
    top = f"wefti-{version}-test"
    archive_path = dest_dir / (archive_name or f"{top}.tar.gz")

    fail_check = (
        '  case "$0" in *.wefti-install-*) ;; *) echo "post-install boom" >&2; exit 1 ;; esac\n'
        if fail_installed_version
        else ""
    )
    version_banner = (
        '  printf "cmake version 4.5.1\\n"\n'
        if omit_wefti_version_token
        else f'  printf "cmake version 4.5.1\\nwefti {version}\\n"\n'
    )
    wefti_script = (
        "#!/bin/sh\n"
        'if [ "$1" = "--version" ]; then\n'
        f"{fail_check}"
        f"{version_banner}"
        "  exit 0\n"
        "fi\n"
        f'printf "wefti-fake {version} {extra_marker}\\n"\n'
    )
    lsp_script = f'#!/bin/sh\nprintf "standalone-lsp {version} {extra_marker}\\n"\n'
    v_ver = verify_version if verify_version is not None else version
    if verify_mode == "broken-staged":
        verify_script = "#!/bin/sh\necho 'broken staged verify' >&2\nexit 1\n"
    elif verify_mode == "broken-installed":
        verify_script = (
            "#!/bin/sh\n"
            'case "$0" in *.wefti-install-*) printf "wefti-verify %s\\n" '
            f'"{v_ver}"; exit 0 ;; *) echo "broken installed verify" >&2; exit 1 ;; esac\n'
        )
    else:
        verify_script = (
            "#!/bin/sh\n"
            'if [ "$1" = "--version" ]; then\n'
            f'  printf "wefti-verify {v_ver}\\n"\n'
            "  exit 0\n"
            "fi\n"
            f'printf "verify-fake {v_ver} {extra_marker}\\n"\n'
        )

    def add_bytes(tar: tarfile.TarFile, relpath: str, data: bytes, mode: int) -> None:
        info = tarfile.TarInfo(name=f"{top}/{relpath}")
        info.size = len(data)
        info.mode = mode
        tar.addfile(info, io.BytesIO(data))

    def add_symlink(tar: tarfile.TarFile, relpath: str, target: str) -> None:
        info = tarfile.TarInfo(name=f"{top}/{relpath}")
        info.type = tarfile.SYMTYPE
        info.linkname = target
        info.mode = 0o777
        tar.addfile(info)

    with tarfile.open(archive_path, "w:gz") as tar:
        if wefti_is_symlink:
            add_symlink(tar, "bin/wefti", "other")
        else:
            add_bytes(tar, "bin/wefti", wefti_script.encode("utf-8"), 0o755)

        if lsp_mode == "standalone":
            add_bytes(tar, "bin/wefti-lsp", lsp_script.encode("utf-8"), 0o755)
        elif lsp_mode == "symlink":
            add_symlink(tar, "bin/wefti-lsp", lsp_link_target)
        elif lsp_mode != "absent":
            raise ValueError(f"Unsupported lsp_mode: {lsp_mode}")

        if verify_mode in ("matching", "broken-staged", "broken-installed"):
            add_bytes(tar, "bin/wefti-verify", verify_script.encode("utf-8"), 0o755)
        elif verify_mode != "absent":
            raise ValueError(f"Unsupported verify_mode: {verify_mode}")

        # Release archives also include cmake/ctest/cpack symlinks; install.sh must
        # only install them when --alias-cmake is passed.
        for tool in ("cmake", "ctest", "cpack"):
            add_symlink(tar, f"bin/{tool}", "wefti")

        add_bytes(
            tar,
            "share/cmake-4.5/Modules/CMake.cmake",
            f"# fake CMake.cmake {version} {extra_marker}\n".encode("utf-8"),
            0o644,
        )
        add_bytes(
            tar,
            "share/cmake-4.5/Templates/CPackConfig.cmake.in",
            f"# fake CPackConfig {version} {extra_marker}\n".encode("utf-8"),
            0o644,
        )
        if include_completions_and_man:
            for relpath in EXTRA_SHARE_FILES:
                add_bytes(
                    tar,
                    relpath,
                    f"# fake {relpath} {version} {extra_marker}\n".encode("utf-8"),
                    0o644,
                )
        if include_licences:
            for relpath in DOC_FILES:
                add_bytes(
                    tar,
                    relpath,
                    f"licence {relpath} {version} {extra_marker}\n".encode("utf-8"),
                    0o644,
                )
        if extra_doc_files:
            for relpath, text in extra_doc_files.items():
                add_bytes(tar, relpath, text.encode("utf-8"), 0o644)
        if include_module_helpers:
            for relpath in MODULE_EXEC_HELPERS:
                add_bytes(
                    tar,
                    relpath,
                    f"#!/bin/sh\necho {relpath} {version}\n".encode("utf-8"),
                    0o755,
                )
        if symlink_extra_path is not None:
            add_symlink(tar, symlink_extra_path, "/etc/passwd")

    sidecar_path = Path(f"{archive_path}.sha256")
    if sidecar == "valid":
        digest = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        sidecar_path.write_text(f"{digest}  {archive_path.name}\n", encoding="ascii")
    elif sidecar == "bad":
        sidecar_path.write_text(f"{'0' * 64}  {archive_path.name}\n", encoding="ascii")
    elif sidecar != "missing":
        raise ValueError(f"Unsupported sidecar mode: {sidecar}")

    return archive_path


def _check_powershell_delimiters(source: str) -> None:
    """Verify balanced (), [], {} outside PowerShell comments, strings, and here-strings."""
    lines = source.splitlines()
    stack: list[tuple[str, int]] = []
    closing = {")": "(", "]": "[", "}": "{"}
    in_block_comment = False
    in_here_string: str | None = None  # "'" or '"'

    for lineno, line in enumerate(lines, 1):
        if in_here_string is not None:
            if line.startswith(f"{in_here_string}@"):
                in_here_string = None
                i = 2
            else:
                continue
        else:
            i = 0
        length = len(line)
        in_single = False
        in_double = False
        while i < length:
            ch = line[i]
            nxt = line[i + 1] if i + 1 < length else ""

            if in_block_comment:
                if ch == "#" and nxt == ">":
                    in_block_comment = False
                    i += 2
                    continue
                i += 1
                continue

            if in_single:
                if ch == "'" and nxt == "'":
                    i += 2
                    continue
                if ch == "'":
                    in_single = False
                i += 1
                continue

            if in_double:
                if ch == "`" and i + 1 < length:
                    i += 2
                    continue
                if ch == '"':
                    in_double = False
                i += 1
                continue

            if ch == "<" and nxt == "#":
                in_block_comment = True
                i += 2
                continue
            if ch == "#":
                break
            if ch == "@" and nxt in ("'", '"') and i + 2 == length:
                in_here_string = nxt
                break
            if ch == "'":
                in_single = True
                i += 1
                continue
            if ch == '"':
                in_double = True
                i += 1
                continue
            if ch in "([{":
                stack.append((ch, lineno))
            elif ch in ")]}":
                if not stack or stack[-1][0] != closing[ch]:
                    raise AssertionError(f"Unmatched {ch!r} at line {lineno}")
                stack.pop()
            i += 1

        if in_single or in_double:
            raise AssertionError(f"Unclosed string literal at line {lineno}")

    if in_block_comment:
        raise AssertionError("Unclosed block comment")
    if in_here_string is not None:
        raise AssertionError("Unclosed here-string")
    if stack:
        opener, line = stack[-1]
        raise AssertionError(f"Unclosed {opener!r} opened at line {line}")


class InstallShTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.archives = self.root / "archives"
        self.archives.mkdir()
        self.prefix = self.root / "prefix"
        self.fake_home = self.root / "fake-home"
        self.fake_home.mkdir()
        self.tmp_dir = self.root / "tmp"
        self.tmp_dir.mkdir()

    def run_install(
        self,
        *args: str,
        path_entries: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        python_dir = str(Path(sys.executable).resolve().parent)
        base_path = [python_dir, "/usr/bin", "/bin"]
        if path_entries:
            base_path = [*path_entries, *base_path]
        env = {
            "HOME": str(self.fake_home),
            "PREFIX": str(self.prefix),
            "WEFTI_CACHE_DIR": str(self.root / "cache-unused"),
            "TMPDIR": str(self.tmp_dir),
            "PATH": os.pathsep.join(base_path),
            "LC_ALL": "C",
            **(extra_env or {}),
        }
        return subprocess.run(
            ["/bin/bash", str(INSTALL_SH), *args],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=30,
        )

    def wire(self, archive: Path, *args: str, shell: str = "/bin/zsh",
             **env: str) -> subprocess.CompletedProcess[str]:
        result = self.run_install(
            "--archive", str(archive), "--wire-shell", *args, extra_env={"SHELL": shell, **env}
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def uninstall(self, *args: str) -> str:
        result = self.run_install("--uninstall", *args, extra_env={"SHELL": "/bin/zsh"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def test_wire_shell_adds_one_zsh_block_and_uninstall_restores_the_file(self) -> None:
        archive = _make_fake_archive(self.archives, include_completions_and_man=True)
        zshrc = self.fake_home / ".zshrc"
        original = b"alias ll='ls -l'\n\n# user comment\n\n"
        zshrc.write_bytes(original)

        plain = self.run_install("--archive", str(archive), extra_env={"SHELL": "/bin/zsh"})
        self.assertEqual(plain.returncode, 0, plain.stderr)
        self.assertEqual(zshrc.read_bytes(), original, "The default install must not edit .zshrc")

        self.assertIn(f"Added the wefti block to {zshrc}.", self.wire(archive).stdout)
        wired = zshrc.read_bytes()
        self.assertTrue(wired.startswith(original))
        text = wired.decode("utf-8")
        self.assertEqual(text.count("# >>> wefti >>>"), 1)
        self.assertIn(f"export PATH='{self.prefix}/bin':\"$PATH\"", text)
        self.assertIn(f"fpath=('{self.prefix}/share/zsh/site-functions' $fpath)", text)

        self.wire(archive)
        self.assertEqual(zshrc.read_bytes(), wired, "A second install must not add a second block")

        self.assertIn(f"Removed the wefti block from {zshrc}.", self.uninstall())
        self.assertEqual(zshrc.read_bytes(), original)

    @unittest.skipIf(shutil.which("zsh") is None, "zsh is not installed")
    def test_wired_zshrc_sets_path_and_completion_in_zsh(self) -> None:
        archive = _make_fake_archive(self.archives, include_completions_and_man=True)
        completion = self.root / "_wefti"
        completion.write_text("#compdef wefti\n", encoding="ascii")
        self.prefix = self.root / "it's a prefix"
        self.wire(archive)
        shutil.copyfile(completion, self.prefix / "share/zsh/site-functions/_wefti")
        zshrc = self.fake_home / ".zshrc"
        script = 'source "$1"; source "$1"; print -r -- "$PATH"; print -r -- "$_comps[wefti]"'
        for before in ("", "autoload -Uz compinit && compinit -u -D; "):
            with self.subTest(compinit_first=bool(before)):
                result = subprocess.run(
                    [shutil.which("zsh"), "-f", "-c",
                     # compinit -u skips the prompt about directory permissions.
                     "autoload -Uz compinit; compinit() { unfunction compinit; autoload -Uz compinit; "
                     "compinit -u -D }; " + before + script, "zsh", str(zshrc)],
                    env={"HOME": str(self.fake_home), "PATH": "/usr/bin:/bin"},
                    capture_output=True,
                    text=True,
                    timeout=60,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                path, completer = result.stdout.splitlines()
                self.assertEqual(path, f"{self.prefix}/bin:/usr/bin:/bin")
                self.assertEqual(completer, "_wefti")

    def test_wire_shell_follows_zdotdir_and_keeps_a_symlinked_zshrc(self) -> None:
        archive = _make_fake_archive(self.archives)
        dotfiles = self.root / "dotfiles"
        zdotdir = self.root / "zdotdir"
        dotfiles.mkdir()
        zdotdir.mkdir()
        target = dotfiles / "zshrc"
        target.write_text("# managed elsewhere\n", encoding="ascii")
        (zdotdir / ".zshrc").symlink_to(target)

        self.wire(archive, ZDOTDIR=str(zdotdir))
        self.assertTrue((zdotdir / ".zshrc").is_symlink())
        self.assertIn("# >>> wefti >>>", target.read_text(encoding="utf-8"))
        self.assertNotIn("fpath=", target.read_text(encoding="utf-8"), "This archive has no completion")
        self.assertFalse((self.fake_home / ".zshrc").exists())

        result = self.run_install("--uninstall", extra_env={"ZDOTDIR": str(zdotdir)})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((zdotdir / ".zshrc").is_symlink())
        self.assertEqual(target.read_text(encoding="utf-8"), "# managed elsewhere\n")

    def test_uninstall_of_another_prefix_keeps_the_block(self) -> None:
        archive = _make_fake_archive(self.archives)
        self.wire(archive)
        wired = (self.fake_home / ".zshrc").read_bytes()
        other = self.root / "other"
        self.assertEqual(
            self.run_install("--archive", str(archive), "--prefix", str(other)).returncode, 0
        )
        self.assertIn("it belongs to another prefix", self.uninstall("--prefix", str(other)))
        self.assertEqual((self.fake_home / ".zshrc").read_bytes(), wired)

    def test_wire_shell_prints_hints_for_bash_and_fish_without_editing_files(self) -> None:
        archive = _make_fake_archive(self.archives, include_completions_and_man=True)
        for shell, needles in (
            ("/bin/bash", ("~/.bashrc", "share/bash-completion/completions/wefti'")),
            ("/usr/local/bin/fish", ("config.fish", "fish_add_path ", "wefti.fish'")),
            ("/bin/tcsh", ("It changed no shell file.",)),
        ):
            with self.subTest(shell=shell):
                output = self.wire(archive, shell=shell).stdout
                for needle in needles:
                    self.assertIn(needle, output)
                for rc in (".zshrc", ".bashrc", ".config/fish/config.fish", ".tcshrc"):
                    self.assertFalse((self.fake_home / rc).exists(), rc)

    def test_wire_shell_rejects_uninstall_and_a_block_without_an_end(self) -> None:
        both = self.run_install("--uninstall", "--wire-shell")
        self.assertEqual(both.returncode, 2)

        archive = _make_fake_archive(self.archives)
        zshrc = self.fake_home / ".zshrc"
        broken = b"# >>> wefti >>>\nalias keep=me\n"
        zshrc.write_bytes(broken)
        result = self.run_install("--archive", str(archive), "--wire-shell", extra_env={"SHELL": "/bin/zsh"})
        self.assertEqual(result.returncode, 1)
        self.assertIn("without an end marker", result.stderr)
        self.assertEqual(zshrc.read_bytes(), broken)
        self.uninstall()
        self.assertEqual(zshrc.read_bytes(), broken)

    def test_bash_syntax_check(self) -> None:
        result = subprocess.run(
            ["/bin/bash", "-n", str(INSTALL_SH)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def fake_release(self, versions: list[str]) -> tuple[Path, Path]:
        """Serve release files through a fake curl that logs each URL."""
        host = {
            ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
            ("Linux", "aarch64"): "aarch64-unknown-linux-gnu",
            ("Linux", "arm64"): "aarch64-unknown-linux-gnu",
            ("Darwin", "arm64"): "aarch64-apple-darwin",
            ("Darwin", "x86_64"): "x86_64-apple-darwin",
        }.get((os.uname().sysname, os.uname().machine))
        if host is None:
            self.skipTest("No release archive for this host.")
        served = self.root / "served"
        served.mkdir()
        sums = []
        for version in versions:
            name = f"wefti-{version}-{host}.tar.gz"
            archive = _make_fake_archive(served, version=version, archive_name=name, sidecar="missing")
            sums.append(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {name}")
        (served / "SHA256SUMS.txt").write_text("\n".join(sums) + "\n", encoding="ascii")
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        log = self.root / "curl.log"
        curl = fake_bin / "curl"
        curl.write_text(
            "#!/bin/sh\n"
            'url=""; out=""\n'
            'while [ $# -gt 0 ]; do\n'
            '  case "$1" in\n'
            '    -o) out="$2"; shift ;;\n'
            '    https://*) url="$1" ;;\n'
            "  esac\n"
            "  shift\n"
            "done\n"
            f'printf "%s\\n" "$url" >> "{log}"\n'
            f'cp "{served}/$(basename "$url")" "$out" 2>/dev/null || exit 22\n',
            encoding="utf-8",
        )
        curl.chmod(0o755)
        return fake_bin, log

    def test_version_downloads_the_tagged_release(self) -> None:
        fake_bin, log = self.fake_release(["0.1.0", "0.2.0"])
        releases = "https://github.com/wefti/wefti/releases"
        for requested in ("v0.1.0", "0.1.0"):
            with self.subTest(version=requested):
                log.unlink(missing_ok=True)
                res = self.run_install("--version", requested, path_entries=[str(fake_bin)])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("Download the checksums of release v0.1.0.", res.stdout)
                self.assertIn("Installed wefti 0.1.0", res.stdout)
                urls = log.read_text(encoding="utf-8").splitlines()
                self.assertEqual(urls[0], f"{releases}/download/v0.1.0/SHA256SUMS.txt")
                self.assertRegex(urls[1], rf"^{re.escape(releases)}/download/v0\.1\.0/wefti-0\.1\.0-[^/]+\.tar\.gz$")

        log.unlink()
        res = self.run_install("--version", "0.3.0", path_entries=[str(fake_bin)])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Release v0.3.0 has no archive for ", res.stderr)

    def test_latest_release_uses_the_latest_download_url(self) -> None:
        fake_bin, log = self.fake_release(["0.2.0"])
        res = self.run_install(path_entries=[str(fake_bin)])
        self.assertEqual(res.returncode, 0, res.stderr)
        urls = log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(urls[0], "https://github.com/wefti/wefti/releases/latest/download/SHA256SUMS.txt")
        self.assertIn("/latest/download/wefti-0.2.0-", urls[1])

    def test_release_download_selects_the_archive_for_each_host(self) -> None:
        fake_bin = self.root / "fake-bin"
        fake_bin.mkdir()
        log = self.root / "curl.log"
        curl = fake_bin / "curl"
        uname = fake_bin / "uname"
        for sysname, machine, target in (
            ("Darwin", "arm64", "aarch64-apple-darwin"),
            ("Darwin", "x86_64", "x86_64-apple-darwin"),
            ("Linux", "x86_64", "x86_64-unknown-linux-gnu"),
            ("Linux", "aarch64", "aarch64-unknown-linux-gnu"),
        ):
            with self.subTest(host=(sysname, machine)):
                # The fake curl serves only the checksums, so the archive download fails.
                sums = "".join(
                    f"{'0' * 64}  wefti-0.3.0-{triple}.tar.gz\n"
                    for triple in (
                        "aarch64-apple-darwin",
                        "x86_64-apple-darwin",
                        "x86_64-unknown-linux-gnu",
                        "aarch64-unknown-linux-gnu",
                    )
                )
                curl.write_text(
                    "#!/bin/sh\n"
                    'while [ $# -gt 0 ]; do case "$1" in -o) out="$2"; shift ;; https://*) url="$1" ;; esac; shift; done\n'
                    f'printf "%s\\n" "$url" >> "{log}"\n'
                    'case "$url" in */SHA256SUMS.txt) ;; *) exit 22 ;; esac\n'
                    f'printf "%s" "{sums}" > "$out"\n',
                    encoding="utf-8",
                )
                curl.chmod(0o755)
                uname.write_text(
                    f'#!/bin/sh\ncase "$1" in -s) echo {sysname} ;; -m) echo {machine} ;; esac\n',
                    encoding="utf-8",
                )
                uname.chmod(0o755)
                log.unlink(missing_ok=True)
                res = self.run_install(path_entries=[str(fake_bin)])
                self.assertNotEqual(res.returncode, 0)
                self.assertEqual(
                    log.read_text(encoding="utf-8").splitlines()[-1],
                    "https://github.com/wefti/wefti/releases/latest/download/"
                    f"wefti-0.3.0-{target}.tar.gz",
                    res.stderr,
                )

    def test_version_argument_errors(self) -> None:
        archive = _make_fake_archive(self.archives)
        for args, message in (
            (["--version"], "--version requires a version."),
            (["--version", "--force"], "--version requires a version."),
            (["--version", "latest"], "Invalid version latest."),
            (["--version", "1.2"], "Invalid version 1.2."),
            (["--version", "0.1.0", "--archive", str(archive)], "Use --version only to download a release."),
            (["--archive", str(archive), "--version", "0.1.0"], "Use --version only to download a release."),
            (["--from-source", "--version", "0.1.0"], "Use --version only to download a release."),
            (["--uninstall", "--version", "0.1.0"], "Use --version only to download a release."),
        ):
            with self.subTest(args=args):
                res = self.run_install(*args)
                self.assertEqual(res.returncode, 2, res.stdout)
                self.assertIn(message, res.stderr)
        self.assertFalse(self.prefix.exists())
        help_text = self.run_install("--help").stdout
        self.assertIn("--version <v>", help_text)

    def test_standalone_lsp_install_reinstall_and_uninstall(self) -> None:
        v1 = _make_fake_archive(self.archives, version="0.1.0", lsp_mode="standalone", extra_marker="v1")
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("Verified the SHA-256 checksum", res.stdout)
        self.assertIn("Installed wefti 0.1.0 into", res.stdout)

        wefti_bin = self.prefix / "bin" / "wefti"
        lsp_bin = self.prefix / "bin" / "wefti-lsp"
        data_file = self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake"

        self.assertTrue(wefti_bin.is_file() and not wefti_bin.is_symlink())
        self.assertTrue(lsp_bin.is_file() and not lsp_bin.is_symlink())
        self.assertTrue(stat.S_IMODE(wefti_bin.stat().st_mode) & 0o111)
        self.assertTrue(stat.S_IMODE(lsp_bin.stat().st_mode) & 0o111)
        self.assertIn("standalone-lsp 0.1.0 v1", lsp_bin.read_text(encoding="utf-8"))
        self.assertIn("0.1.0 v1", data_file.read_text(encoding="utf-8"))
        for tool in ("cmake", "ctest", "cpack"):
            self.assertFalse(os.path.lexists(self.prefix / "bin" / tool))

        # Reinstall with a newer standalone build replaces binary, LSP, and share data.
        v2 = _make_fake_archive(self.archives, version="0.2.0", lsp_mode="standalone", extra_marker="v2")
        res = self.run_install("--archive", str(v2))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("Installed wefti 0.2.0 into", res.stdout)
        self.assertTrue(lsp_bin.is_file() and not lsp_bin.is_symlink())
        self.assertIn("standalone-lsp 0.2.0 v2", lsp_bin.read_text(encoding="utf-8"))
        self.assertIn("0.2.0 v2", data_file.read_text(encoding="utf-8"))

        # Reinstall switching from standalone binary to multi-call symlink and back.
        v3_sym = _make_fake_archive(
            self.archives,
            version="0.3.0",
            lsp_mode="symlink",
            lsp_link_target="wefti",
            extra_marker="v3",
        )
        res = self.run_install("--archive", str(v3_sym))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(lsp_bin.is_symlink())
        self.assertEqual(os.readlink(lsp_bin), "wefti")
        self.assertIn(f"{lsp_bin} -> wefti", res.stdout)

        res = self.run_install("--archive", str(v2))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(lsp_bin.is_file() and not lsp_bin.is_symlink())
        self.assertIn("standalone-lsp 0.2.0 v2", lsp_bin.read_text(encoding="utf-8"))

        # Uninstall removes wefti, standalone wefti-lsp, and share/cmake-4.5.
        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(os.path.lexists(wefti_bin))
        self.assertFalse(os.path.lexists(lsp_bin))
        self.assertFalse(os.path.lexists(self.prefix / "share" / "cmake-4.5"))

    def test_symlink_lsp_install_and_uninstall(self) -> None:
        for link_target in ("wefti", "./wefti"):
            with self.subTest(link_target=link_target):
                archive = _make_fake_archive(
                    self.archives,
                    version="0.1.0",
                    archive_name=f"wefti-sym-{link_target.replace('/', '_')}.tar.gz",
                    lsp_mode="symlink",
                    lsp_link_target=link_target,
                )
                res = self.run_install("--archive", str(archive))
                self.assertEqual(res.returncode, 0, res.stderr)

                wefti_bin = self.prefix / "bin" / "wefti"
                lsp_bin = self.prefix / "bin" / "wefti-lsp"
                self.assertTrue(wefti_bin.is_file() and not wefti_bin.is_symlink())
                self.assertTrue(lsp_bin.is_symlink())
                self.assertEqual(os.readlink(lsp_bin), "wefti")
                self.assertIn(f"{lsp_bin} -> wefti", res.stdout)

                # Invoking the symlink resolves to wefti.
                probe = subprocess.run(
                    [str(lsp_bin), "--version"],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    timeout=15,
                )
                self.assertEqual(probe.returncode, 0, probe.stderr)
                self.assertIn("wefti 0.1.0", probe.stdout)

                # Uninstall removes both wefti and the symlink wefti-lsp cleanly.
                res = self.run_install("--uninstall")
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn(str(wefti_bin), res.stdout)
                self.assertIn(str(lsp_bin), res.stdout)
                self.assertFalse(os.path.lexists(wefti_bin))
                self.assertFalse(os.path.lexists(lsp_bin))
                self.assertFalse(os.path.lexists(self.prefix / "share" / "cmake-4.5"))

    def test_symlink_lsp_rejects_unsafe_targets_and_symlink_wefti(self) -> None:
        bad_targets = ("../bin/wefti", "/bin/sh", "../../etc/passwd", "sub/wefti", "wefti/", "other", "")
        for idx, target in enumerate(bad_targets):
            with self.subTest(target=target):
                archive = _make_fake_archive(
                    self.archives,
                    archive_name=f"bad-link-{idx}.tar.gz",
                    lsp_mode="symlink",
                    lsp_link_target=target,
                )
                res = self.run_install("--archive", str(archive))
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("Invalid symlink target", res.stderr)
                self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti-lsp"))

        sym_wefti = _make_fake_archive(
            self.archives,
            archive_name="sym-wefti.tar.gz",
            wefti_is_symlink=True,
        )
        res = self.run_install("--archive", str(sym_wefti))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Invalid archive entry", res.stderr)
        self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti"))

    def test_bad_sha256_rejected_and_missing_sidecar_warns(self) -> None:
        bad_archive = _make_fake_archive(self.archives, archive_name="bad.tar.gz", sidecar="bad")
        res = self.run_install("--archive", str(bad_archive))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("SHA-256 mismatch", res.stderr)
        self.assertFalse(self.prefix.exists())

        no_sidecar = _make_fake_archive(self.archives, archive_name="no-sidecar.tar.gz", sidecar="missing")
        res = self.run_install("--archive", str(no_sidecar))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("Warning:", res.stderr)
        self.assertIn("cannot verify the SHA-256 checksum", res.stderr)
        self.assertTrue((self.prefix / "bin" / "wefti").is_file())

    def test_alias_cmake_collision_precheck_and_force_overwrite(self) -> None:
        bin_dir = self.prefix / "bin"
        bin_dir.mkdir(parents=True)
        foreign_cmake = bin_dir / "cmake"
        foreign_cpack = bin_dir / "cpack"
        foreign_cmake.write_text("#!/bin/sh\necho foreign-cmake\n", encoding="utf-8")
        foreign_cpack.write_text("#!/bin/sh\necho foreign-cpack\n", encoding="utf-8")

        archive = _make_fake_archive(self.archives, archive_name="alias.tar.gz", lsp_mode="symlink")

        # Without --force, pre-check fails before writing anything.
        res = self.run_install("--archive", str(archive), "--alias-cmake")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("--force", res.stderr)
        self.assertIn(str(foreign_cmake), res.stderr)
        self.assertIn(str(foreign_cpack), res.stderr)
        self.assertIn("The installer changed nothing.", res.stderr)
        self.assertEqual(foreign_cmake.read_text(encoding="utf-8"), "#!/bin/sh\necho foreign-cmake\n")
        self.assertEqual(foreign_cpack.read_text(encoding="utf-8"), "#!/bin/sh\necho foreign-cpack\n")
        self.assertFalse(os.path.lexists(bin_dir / "wefti"))
        self.assertFalse(os.path.lexists(bin_dir / "ctest"))
        self.assertFalse(os.path.lexists(self.prefix / "share" / "cmake-4.5"))

        # With --force, all three aliases become symlinks to wefti.
        res = self.run_install("--archive", str(archive), "--alias-cmake", "--force")
        self.assertEqual(res.returncode, 0, res.stderr)
        for tool in ("cmake", "ctest", "cpack"):
            alias = bin_dir / tool
            self.assertTrue(alias.is_symlink())
            self.assertEqual(os.readlink(alias), "wefti")

        # Re-running --alias-cmake without --force succeeds once wefti owns the links.
        res = self.run_install("--archive", str(archive), "--alias-cmake")
        self.assertEqual(res.returncode, 0, res.stderr)

        # Uninstall cleans up all wefti aliases as well.
        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        for name in ("wefti", "wefti-lsp", "cmake", "ctest", "cpack"):
            self.assertFalse(os.path.lexists(bin_dir / name))
        self.assertFalse(os.path.lexists(self.prefix / "share" / "cmake-4.5"))

    def test_install_and_uninstall_protect_unmarked_data(self) -> None:
        archive = _make_fake_archive(self.archives)
        data = self.prefix / "share" / "cmake-4.5"
        data.mkdir(parents=True)
        sentinel = data / "foreign-sentinel"
        sentinel.touch()

        refused = self.run_install("--archive", str(archive))
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn(str(data), refused.stderr)
        self.assertIn("--prefix <separate-dir> or --force", refused.stderr)
        self.assertFalse((self.prefix / "bin" / "wefti").exists())

        uninstall = self.run_install("--uninstall")
        self.assertEqual(uninstall.returncode, 0, uninstall.stderr)
        self.assertTrue(sentinel.is_file())

        forced = self.run_install("--archive", str(archive), "--force")
        self.assertEqual(forced.returncode, 0, forced.stderr)
        self.assertTrue((data / ".wefti-managed").is_file())
        self.assertFalse(sentinel.exists())

        uninstall = self.run_install("--uninstall")
        self.assertEqual(uninstall.returncode, 0, uninstall.stderr)
        self.assertFalse(data.exists())

    def test_uninstall_preserves_share_data_when_foreign_cmake_exists(self) -> None:
        archive = _make_fake_archive(self.archives, archive_name="foreign-keep.tar.gz", lsp_mode="standalone")
        res = self.run_install("--archive", str(archive))
        self.assertEqual(res.returncode, 0, res.stderr)

        foreign_cmake = self.prefix / "bin" / "cmake"
        foreign_cmake.write_text("#!/bin/sh\necho kitware-cmake\n", encoding="utf-8")

        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti"))
        self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti-lsp"))
        self.assertTrue(foreign_cmake.is_file())
        self.assertEqual(foreign_cmake.read_text(encoding="utf-8"), "#!/bin/sh\necho kitware-cmake\n")
        self.assertTrue((self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake").is_file())
        self.assertIn("Kept", res.stdout)
        self.assertIn("another CMake installation", res.stdout)

    def test_install_and_uninstall_with_completions_and_man_page(self) -> None:
        neighbors = {
            "share/man/man1/other.1": "other man page\n",
            "share/bash-completion/completions/other": "other bash completion\n",
            "share/zsh/site-functions/_other": "other zsh completion\n",
            "share/fish/vendor_completions.d/other.fish": "other fish completion\n",
        }
        for relpath, text in neighbors.items():
            target = self.prefix / relpath
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")

        v1 = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-with-extras-v1.tar.gz",
            lsp_mode="symlink",
            extra_marker="v1",
            include_completions_and_man=True,
        )
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)
        for relpath in EXTRA_SHARE_FILES:
            installed = self.prefix / relpath
            self.assertTrue(installed.is_file() and not installed.is_symlink(), relpath)
            self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o644, relpath)
            self.assertIn(f"{relpath} 0.1.0 v1", installed.read_text(encoding="utf-8"))
            self.assertIn(str(installed), res.stdout)

        # Reinstall with a newer archive updates all five completion and man files.
        v2 = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-with-extras-v2.tar.gz",
            lsp_mode="symlink",
            extra_marker="v2",
            include_completions_and_man=True,
        )
        res = self.run_install("--archive", str(v2))
        self.assertEqual(res.returncode, 0, res.stderr)
        for relpath in EXTRA_SHARE_FILES:
            installed = self.prefix / relpath
            self.assertIn(f"{relpath} 0.2.0 v2", installed.read_text(encoding="utf-8"))

        # Uninstall removes only wefti-owned files and preserves unrelated neighbors.
        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        for relpath in EXTRA_SHARE_FILES:
            installed = self.prefix / relpath
            self.assertFalse(os.path.lexists(installed), relpath)
            self.assertIn(str(installed), res.stdout)
        self.assertFalse(os.path.lexists(self.prefix / "share" / "wefti"))
        for relpath, text in neighbors.items():
            neighbor = self.prefix / relpath
            self.assertTrue(neighbor.is_file(), relpath)
            self.assertEqual(neighbor.read_text(encoding="utf-8"), text)

    def test_install_and_uninstall_without_completions_and_man_page(self) -> None:
        legacy = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-legacy-no-extras.tar.gz",
            lsp_mode="symlink",
            include_completions_and_man=False,
        )
        res = self.run_install("--archive", str(legacy))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue((self.prefix / "bin" / "wefti").is_file())
        for relpath in EXTRA_SHARE_FILES:
            self.assertFalse(os.path.lexists(self.prefix / relpath), relpath)

        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti"))
        self.assertFalse(os.path.lexists(self.prefix / "bin" / "wefti-lsp"))
        self.assertFalse(os.path.lexists(self.prefix / "share" / "cmake-4.5"))

    def test_completions_and_man_reject_symlinks_and_uninstall_with_foreign_cmake(self) -> None:
        bad = _make_fake_archive(
            self.archives,
            archive_name="bad-extra-symlink.tar.gz",
            lsp_mode="symlink",
            symlink_extra_path="share/man/man1/wefti.1",
        )
        res = self.run_install("--archive", str(bad))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Invalid archive entry", res.stderr)
        self.assertFalse(os.path.lexists(self.prefix / "share" / "man" / "man1" / "wefti.1"))

        archive = _make_fake_archive(
            self.archives,
            archive_name="with-extras-foreign-cmake.tar.gz",
            lsp_mode="symlink",
            include_completions_and_man=True,
        )
        res = self.run_install("--archive", str(archive))
        self.assertEqual(res.returncode, 0, res.stderr)

        foreign_cmake = self.prefix / "bin" / "cmake"
        foreign_cmake.write_text("#!/bin/sh\necho kitware-cmake\n", encoding="utf-8")
        custom_wefti_note = self.prefix / "share" / "wefti" / "custom.txt"
        custom_wefti_note.write_text("keep me\n", encoding="utf-8")

        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue((self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake").is_file())
        for relpath in EXTRA_SHARE_FILES:
            self.assertFalse(os.path.lexists(self.prefix / relpath), relpath)
        self.assertTrue(custom_wefti_note.is_file())
        self.assertEqual(custom_wefti_note.read_text(encoding="utf-8"), "keep me\n")

    def test_install_preserves_module_exec_bits_and_installs_uninstalls_licences(self) -> None:
        v1 = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-licences-v1.tar.gz",
            lsp_mode="symlink",
            extra_marker="v1",
            include_licences=True,
            include_module_helpers=True,
        )
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)

        # Executable helper scripts under share/cmake-4.5/Modules keep 0o755; regular modules stay 0o644.
        regular_module = self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake"
        self.assertEqual(stat.S_IMODE(regular_module.stat().st_mode), 0o644)
        for relpath in MODULE_EXEC_HELPERS:
            helper = self.prefix / relpath
            self.assertTrue(helper.is_file(), relpath)
            self.assertEqual(stat.S_IMODE(helper.stat().st_mode), 0o755, relpath)

        # Licences and third_party/licences are installed under share/doc/wefti/.
        doc_root = self.prefix / "share" / "doc" / "wefti"
        self.assertIn(str(doc_root), res.stdout)
        for relpath in DOC_FILES:
            installed = doc_root / relpath
            self.assertTrue(installed.is_file() and not installed.is_symlink(), relpath)
            self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o644, relpath)
            self.assertIn(f"{relpath} 0.1.0 v1", installed.read_text(encoding="utf-8"))

        # Reinstall refreshes licences cleanly.
        v2 = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-licences-v2.tar.gz",
            lsp_mode="symlink",
            extra_marker="v2",
            include_licences=True,
            include_module_helpers=True,
        )
        res = self.run_install("--archive", str(v2))
        self.assertEqual(res.returncode, 0, res.stderr)
        for relpath in DOC_FILES:
            self.assertIn(f"{relpath} 0.2.0 v2", (doc_root / relpath).read_text(encoding="utf-8"))

        # Symlink in a licence entry is rejected.
        bad = _make_fake_archive(
            self.archives,
            archive_name="bad-licence-symlink.tar.gz",
            lsp_mode="symlink",
            symlink_extra_path="LICENSE-MIT",
        )
        res = self.run_install("--archive", str(bad))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Invalid archive entry", res.stderr)

        # Uninstall removes share/doc/wefti and prunes empty share/doc.
        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn(str(doc_root), res.stdout)
        self.assertFalse(os.path.lexists(doc_root))
        self.assertFalse(os.path.lexists(self.prefix / "share" / "doc"))

    def test_doc_install_upgrade_and_uninstall_preserve_user_keep_files(self) -> None:
        doc_root = self.prefix / "share" / "doc" / "wefti"
        user_keep = doc_root / "KEEP.txt"
        nested_keep = doc_root / "third_party" / "licences" / "USER-NOTE.txt"
        nested_keep.parent.mkdir(parents=True, exist_ok=True)
        user_keep.write_text("user file at doc root\n", encoding="utf-8")
        nested_keep.write_text("user file inside licences\n", encoding="utf-8")

        v1 = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-keep-v1.tar.gz",
            lsp_mode="symlink",
            extra_marker="v1",
            include_licences=True,
            extra_doc_files={"third_party/licences/old-crate-MIT.txt": "old crate v1\n"},
        )
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(user_keep.read_text(encoding="utf-8"), "user file at doc root\n")
        self.assertEqual(nested_keep.read_text(encoding="utf-8"), "user file inside licences\n")
        self.assertTrue((doc_root / "third_party" / "licences" / "old-crate-MIT.txt").is_file())

        # Upgrade to v2 removes stale owned licence file while keeping both user files intact.
        v2 = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-keep-v2.tar.gz",
            lsp_mode="symlink",
            extra_marker="v2",
            include_licences=True,
        )
        res = self.run_install("--archive", str(v2))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(user_keep.read_text(encoding="utf-8"), "user file at doc root\n")
        self.assertEqual(nested_keep.read_text(encoding="utf-8"), "user file inside licences\n")
        self.assertFalse((doc_root / "third_party" / "licences" / "old-crate-MIT.txt").exists())
        for relpath in DOC_FILES:
            self.assertIn("0.2.0 v2", (doc_root / relpath).read_text(encoding="utf-8"))

        # Uninstall removes only wefti-owned doc files and manifest; user files survive.
        res = self.run_install("--uninstall")
        self.assertEqual(res.returncode, 0, res.stderr)
        for relpath in DOC_FILES:
            self.assertFalse(os.path.lexists(doc_root / relpath), relpath)
        self.assertFalse(os.path.lexists(doc_root / ".wefti-manifest"))
        self.assertEqual(user_keep.read_text(encoding="utf-8"), "user file at doc root\n")
        self.assertEqual(nested_keep.read_text(encoding="utf-8"), "user file inside licences\n")

    def test_doc_parent_file_conflict_and_post_install_failure_preserve_previous_version(self) -> None:
        v1 = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-rollback-v1.tar.gz",
            lsp_mode="standalone",
            extra_marker="v1",
            include_licences=False,
        )
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)

        # Place a regular file at share/doc and attempt an upgrade to v2 with licences.
        doc_parent_file = self.prefix / "share" / "doc"
        doc_parent_file.write_text("blocking file\n", encoding="utf-8")
        v2 = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-rollback-v2.tar.gz",
            lsp_mode="standalone",
            extra_marker="v2",
            include_licences=True,
        )
        res = self.run_install("--archive", str(v2))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("not a directory", res.stderr)
        self.assertEqual(doc_parent_file.read_text(encoding="utf-8"), "blocking file\n")

        # Binary, LSP, and CMake data must still be v0.1.0.
        probe = subprocess.run(
            [str(self.prefix / "bin" / "wefti"), "--version"],
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertIn("wefti 0.1.0", probe.stdout)
        self.assertIn("0.1.0 v1", (self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake").read_text())
        self.assertIn("standalone-lsp 0.1.0 v1", (self.prefix / "bin" / "wefti-lsp").read_text())

        # Remove blocker, install clean v1 with licences + KEEP.txt, then fail post-install --version on v2.
        doc_parent_file.unlink()
        v1_docs = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-rollback-v1-docs.tar.gz",
            lsp_mode="standalone",
            extra_marker="v1",
            include_licences=True,
        )
        res = self.run_install("--archive", str(v1_docs))
        self.assertEqual(res.returncode, 0, res.stderr)
        keep_file = self.prefix / "share" / "doc" / "wefti" / "KEEP.txt"
        keep_file.write_text("keep during rollback\n", encoding="utf-8")

        v2_broken = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-rollback-v2-broken.tar.gz",
            lsp_mode="standalone",
            extra_marker="v2",
            include_licences=True,
            fail_installed_version=True,
        )
        res = self.run_install("--archive", str(v2_broken))
        self.assertNotEqual(res.returncode, 0)

        # Full rollback restores v0.1.0 binary, LSP, data, and licences without losing KEEP.txt.
        probe = subprocess.run(
            [str(self.prefix / "bin" / "wefti"), "--version"],
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertIn("wefti 0.1.0", probe.stdout)
        self.assertIn("0.1.0 v1", (self.prefix / "share" / "cmake-4.5" / "Modules" / "CMake.cmake").read_text())
        self.assertIn("0.1.0 v1", (self.prefix / "share" / "doc" / "wefti" / "LICENSE-MIT").read_text())
        self.assertEqual(keep_file.read_text(encoding="utf-8"), "keep during rollback\n")

    def test_verify_companion_version_check_rollback_and_older_archive_cleanup(self) -> None:
        v1 = _make_fake_archive(
            self.archives,
            version="0.1.0",
            archive_name="wefti-verify-v1.tar.gz",
            lsp_mode="symlink",
            verify_mode="matching",
            extra_marker="v1",
        )
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)
        verify_bin = self.prefix / "bin" / "wefti-verify"
        self.assertTrue(verify_bin.is_file() and not verify_bin.is_symlink())
        self.assertIn("wefti-verify 0.1.0", verify_bin.read_text(encoding="utf-8"))

        # Mismatched companion version in staged archive fails before touching v1.
        v2_mismatch = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-verify-v2-mismatch.tar.gz",
            lsp_mode="symlink",
            verify_mode="matching",
            verify_version="0.1.9",
            extra_marker="v2",
        )
        res = self.run_install("--archive", str(v2_mismatch))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("does not match wefti version", res.stderr)
        self.assertIn("wefti-verify 0.1.0", verify_bin.read_text(encoding="utf-8"))

        # Broken companion after install triggers full rollback to v1.
        v2_broken = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-verify-v2-broken.tar.gz",
            lsp_mode="symlink",
            verify_mode="broken-installed",
            extra_marker="v2",
        )
        res = self.run_install("--archive", str(v2_broken))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("wefti-verify 0.1.0", verify_bin.read_text(encoding="utf-8"))
        probe = subprocess.run(
            [str(self.prefix / "bin" / "wefti"), "--version"],
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(probe.returncode, 0, probe.stderr)
        self.assertIn("wefti 0.1.0", probe.stdout)

        # Installing an older archive that omits wefti-verify removes the stale owned companion
        # when its SHA-256 digest matches the marker recorded during install.
        marker = self.prefix / "share" / "cmake-4.5" / ".wefti-managed"
        expected_sha = hashlib.sha256(verify_bin.read_bytes()).hexdigest()
        self.assertIn(f"verify_sha256={expected_sha}", marker.read_text(encoding="utf-8"))

        v0_old = _make_fake_archive(
            self.archives,
            version="0.0.9",
            archive_name="wefti-verify-v0-old.tar.gz",
            lsp_mode="symlink",
            verify_mode="absent",
            extra_marker="v0",
        )
        res = self.run_install("--archive", str(v0_old))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(os.path.lexists(verify_bin))
        self.assertIn("omits wefti-verify", res.stdout)

        # Reinstall v1, then replace bin/wefti-verify with a user-owned custom binary:
        # downgrading to v0 must NOT delete an unowned/modified wefti-verify.
        res = self.run_install("--archive", str(v1))
        self.assertEqual(res.returncode, 0, res.stderr)
        custom_verify = "#!/bin/sh\necho user-custom-verify\n"
        verify_bin.write_text(custom_verify, encoding="utf-8")
        verify_bin.chmod(0o755)
        res = self.run_install("--archive", str(v0_old))
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertTrue(verify_bin.is_file())
        self.assertEqual(verify_bin.read_text(encoding="utf-8"), custom_verify)
        self.assertNotIn("omits wefti-verify", res.stdout)

        # Missing main wefti version token must fail companion version validation.
        v2_empty_main_ver = _make_fake_archive(
            self.archives,
            version="0.2.0",
            archive_name="wefti-verify-v2-no-main-ver.tar.gz",
            lsp_mode="symlink",
            verify_mode="matching",
            omit_wefti_version_token=True,
            extra_marker="v2",
        )
        res = self.run_install("--archive", str(v2_empty_main_ver))
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Staged wefti --version did not report a version", res.stderr)


class DistShTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def _build_extracted_package(self, *, helper_mode: int = 0o755, include_licences: bool = True) -> Path:
        pkg = self.root / "pkg"
        bin_dir = pkg / "bin"
        bin_dir.mkdir(parents=True)
        wefti = bin_dir / "wefti"
        wefti.write_bytes(b"#!/bin/sh\necho wefti\n")
        wefti.chmod(0o755)
        verify = bin_dir / "wefti-verify"
        verify.write_bytes(b"#!/bin/sh\necho wefti-verify 0.1.0\n")
        verify.chmod(0o755)
        for alias in ("cmake", "ctest", "cpack", "ccmake", "wefti-lsp"):
            (bin_dir / alias).symlink_to("wefti")
        for relpath in EXTRA_SHARE_FILES:
            dest = pkg / relpath
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text("stub\n", encoding="utf-8")
        if include_licences:
            for relpath in DOC_FILES:
                dest = pkg / relpath
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text("licence\n", encoding="utf-8")
        for relpath in MODULE_EXEC_HELPERS:
            dest = pkg / relpath
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            dest.chmod(helper_mode)
        return pkg

    def test_dist_sh_syntax_help_and_verify_extracted_exec_bits_and_licences(self) -> None:
        syntax = subprocess.run(["/bin/bash", "-n", str(DIST_SH)], capture_output=True, text=True, timeout=15)
        self.assertEqual(syntax.returncode, 0, syntax.stderr)

        help_res = subprocess.run(["/bin/bash", str(DIST_SH), "--help"], capture_output=True, text=True, timeout=15)
        self.assertEqual(help_res.returncode, 0, help_res.stderr)
        self.assertIn("--write-receipt", help_res.stdout)

        # Pick a non-native Unix target so verify_extracted checks layout, exec bits, licences, and paths without running binaries.
        cross_target = "x86_64-unknown-linux-gnu" if os.uname().sysname == "Darwin" else "aarch64-apple-darwin"

        good_pkg = self._build_extracted_package(helper_mode=0o755, include_licences=True)
        ok_res = subprocess.run(
            ["/bin/bash", str(DIST_SH), "--verify-extracted", str(good_pkg), cross_target],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(ok_res.returncode, 0, ok_res.stderr)

        # Non-executable Modules/ helper script must fail verify_extracted.
        cpp = good_pkg / "share/cmake-4.5/Modules/Compiler/XL-Fortran/cpp"
        cpp.chmod(0o644)
        bad_mode_res = subprocess.run(
            ["/bin/bash", str(DIST_SH), "--verify-extracted", str(good_pkg), cross_target],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(bad_mode_res.returncode, 0)
        self.assertIn("Expected executable permissions", bad_mode_res.stderr)
        cpp.chmod(0o755)

        # Missing licence file must fail verify_extracted.
        (good_pkg / "THIRD_PARTY_NOTICES.md").unlink()
        missing_notice_res = subprocess.run(
            ["/bin/bash", str(DIST_SH), "--verify-extracted", str(good_pkg), cross_target],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(missing_notice_res.returncode, 0)
        self.assertIn("Missing THIRD_PARTY_NOTICES.md", missing_notice_res.stderr)

    def test_dist_sh_verifies_windows_ccmake_and_licences(self) -> None:
        package = self._build_extracted_package()
        bin_dir = package / "bin"
        for executable in bin_dir.iterdir():
            executable.unlink()
        for tool in ("wefti", "cmake", "ctest", "cpack", "ccmake", "wefti-lsp", "wefti-verify", "wefti-shim"):
            (bin_dir / f"{tool}.exe").write_bytes(b"MZ")
        command = [
            "/bin/bash", str(DIST_SH), "--verify-extracted", str(package),
            "x86_64-pc-windows-msvc",
        ]
        result = subprocess.run(command, capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)

        for missing, message in (
            ("bin/ccmake.exe", "Expected all five CLI entry points"),
            ("bin/wefti-shim.exe", "Expected all five CLI entry points"),
            ("third_party/licences/calcifer-macos-acl-MIT.txt", "Missing third_party/licences/calcifer-macos-acl-MIT.txt"),
            ("third_party/licences/encoding_rs-WHATWG-BSD-3-Clause.txt", "Missing third_party/licences/encoding_rs-WHATWG-BSD-3-Clause.txt"),
        ):
            with self.subTest(missing=missing):
                path = package / missing
                original = path.read_bytes()
                path.unlink()
                try:
                    result = subprocess.run(command, capture_output=True, text=True, timeout=15)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(message, result.stderr)
                finally:
                    path.write_bytes(original)

    def test_dist_sh_tar_normalization_and_receipt_writer_blocks(self) -> None:
        from tools.measure import verify_release_receipts as verifier

        script = DIST_SH.read_text(encoding="utf-8")
        tar_match = re.search(r"<<'PY'\n(.*?)\nPY\n", script, re.DOTALL)
        receipt_match = re.search(r"<<'PYRECEIPT'\n(.*?)\nPYRECEIPT\n", script, re.DOTALL)
        self.assertIsNotNone(tar_match)
        self.assertIsNotNone(receipt_match)
        assert tar_match is not None and receipt_match is not None

        # Run dist.sh's actual tar-packing block against a tiny fake repo tree (zero Cargo).
        fake_root = self.root / "repo"
        fake_bin = self.root / "target-release"
        work = self.root / "work"
        out_dir = self.root / "dist-out"
        for d in (fake_root, fake_bin, work, out_dir):
            d.mkdir(parents=True)

        fake_exe = fake_bin / "wefti"
        fake_exe.write_bytes(b"#!/bin/sh\necho fake-wefti-binary\n")
        fake_exe.chmod(0o755)
        fake_verify = fake_bin / "wefti-verify"
        fake_verify.write_bytes(b"#!/bin/sh\necho wefti-verify 0.1.0\n")
        fake_verify.chmod(0o755)
        (fake_root / "modules/cmake-4.5/Modules").mkdir(parents=True)
        (fake_root / "modules/cmake-4.5/Modules/CMake.cmake").write_text("# regular\n", encoding="utf-8")
        (fake_root / "modules/cmake-4.5/Modules/CMake.cmake").chmod(0o644)
        for relpath in MODULE_EXEC_HELPERS:
            src = fake_root / "modules/cmake-4.5" / Path(relpath).relative_to("share/cmake-4.5")
            src.parent.mkdir(parents=True, exist_ok=True)
            src.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            src.chmod(0o755)
        for source_rel in (
            "docs/man/wefti.1",
            "docs/man/ccmake.1",
            "completions/wefti.bash",
            "completions/_wefti",
            "completions/wefti.fish",
            "completions/wefti.ps1",
            "LICENSE-MIT",
            "LICENSE-APACHE",
            "THIRD_PARTY_NOTICES.md",
            "third_party/licences/CMake-BSD-3-Clause.txt",
        ):
            dest = fake_root / source_rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_text(f"stub {source_rel}\n", encoding="utf-8")

        pkg_name = "wefti-0.1.0-x86_64-unknown-linux-gnu"
        tar_res = subprocess.run(
            [sys.executable, "-", str(fake_root), str(work), pkg_name, str(fake_bin)],
            input=tar_match.group(1),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(tar_res.returncode, 0, tar_res.stderr)

        archive = work / f"{pkg_name}.tar.gz"
        sidecar = work / f"{pkg_name}.tar.gz.sha256"
        self.assertTrue(archive.is_file() and sidecar.is_file())
        with tarfile.open(archive, "r:gz") as tar:
            modes = {member.name: member.mode for member in tar.getmembers()}
        self.assertEqual(modes[f"{pkg_name}/bin/wefti"], 0o755)
        self.assertEqual(modes[f"{pkg_name}/share/cmake-4.5/Modules/CMake.cmake"], 0o644)
        for relpath in MODULE_EXEC_HELPERS:
            self.assertEqual(modes[f"{pkg_name}/{relpath}"], 0o755, relpath)

        # Extract and run dist.sh's actual PYRECEIPT block; verify receipt passes verify_release_receipts.
        extracted = work / "extracted"
        extracted.mkdir()
        with tarfile.open(archive, "r:gz") as tar:
            tar.extractall(extracted)
        final_archive = out_dir / archive.name
        final_sidecar = out_dir / sidecar.name
        shutil.move(str(archive), str(final_archive))
        shutil.move(str(sidecar), str(final_sidecar))
        receipt_path = out_dir / "dist.json"
        commit = "0123456789abcdef0123456789abcdef01234567"
        receipt_res = subprocess.run(
            [
                sys.executable, "-",
                str(receipt_path), str(final_archive), str(final_sidecar),
                str(extracted / pkg_name / "bin/wefti"), commit, "0.1.0", "x86_64-unknown-linux-gnu",
            ],
            input=receipt_match.group(1),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(receipt_res.returncode, 0, receipt_res.stderr)

        import json
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        expected_bin_sha = hashlib.sha256(fake_exe.read_bytes()).hexdigest()
        self.assertEqual(receipt["release_commit"], commit)
        self.assertEqual(receipt["tarball"], final_archive.name)
        self.assertEqual(receipt["tarball_path"], final_archive.name)
        self.assertEqual(receipt["sha256_path"], final_sidecar.name)
        self.assertEqual(receipt["binary_size_bytes"], fake_exe.stat().st_size)
        self.assertEqual(receipt["binary_sha256"], expected_bin_sha)

        record = verifier.load_receipt_entry("dist", "track6-ux-packaging", receipt_path, out_dir)
        findings: list[verifier.Finding] = []
        verifier.check_identity(record, commit, expected_bin_sha, findings)
        verifier.check_dist(record, findings)
        self.assertEqual(findings, [])


class InstallPs1Tests(unittest.TestCase):
    def test_spdx_flags_structure_and_safety(self) -> None:
        self.assertTrue(INSTALL_PS1.is_file(), f"Missing {INSTALL_PS1}")
        content = INSTALL_PS1.read_text(encoding="utf-8")
        lines = content.splitlines()
        self.assertGreater(len(lines), 50)
        self.assertEqual(lines[0], "# SPDX-License-Identifier: MIT OR Apache-2.0")
        self.assertFalse(content.startswith("#!"), "PowerShell script must not start with a hashbang")
        self.assertNotIn("\u2014", content, "Avoid em dashes in scripts/install.ps1")
        self.assertNotRegex(content, r"/(?:Users|home)/", "No developer home paths allowed")

        # Validate balanced PowerShell syntax delimiters.
        _check_powershell_delimiters(content)

        # Required parameters in param(...) block.
        param_match = re.search(r"param\s*\((.*?)\n\)", content, re.DOTALL)
        self.assertIsNotNone(param_match, "Expected top-level param(...) block")
        param_block = param_match.group(1)
        for required_param in (
            "$Version",
            "$Prefix",
            "$Archive",
            "$AliasCmake",
            "$Force",
            "$AddToPath",
            "$WireShell",
            "$Uninstall",
            "$Help",
        ):
            self.assertIn(required_param, param_block)
        self.assertIn("'latest'", param_block)
        self.assertIn("$env:LOCALAPPDATA\\wefti", param_block)

        # Required download, verification, extraction, PATH, and uninstall behaviors.
        for needle in (
            "https://github.com/wefti/wefti/releases",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "RuntimeInformation]::OSArchitecture",
            "$env:PROCESSOR_ARCHITEW6432",
            "$env:PROCESSOR_ARCHITECTURE",
            "Get-FileHash -Algorithm SHA256",
            "System.IO.Compression.FileSystem",
            "[IO.Compression.ZipFile]::OpenRead",
            "$part -eq '..'",
            "bin/wefti.exe",
            "bin/wefti-lsp.exe",
            "bin/wefti-verify.exe",
            "bin/wefti-shim.exe",
            "Get-VersionToken",
            "verify_sha256=",
            "Staged wefti.exe --version did not report a version.",
            "Installed wefti.exe --version did not report a version.",
            "does not match wefti.exe version",
            "omits wefti-verify.exe",
            "share/cmake-4.5",
            "share/wefti/completions/wefti.ps1",
            "LICENSE-APACHE",
            "LICENSE-MIT",
            "THIRD_PARTY_NOTICES.md",
            "third_party/licences",
            "'share', 'doc', 'wefti'",
            ".wefti-manifest",
            "Read-DocManifestEntries",
            "Assert-DirectoryAncestors",
            "scripts/stage.sh",
            "--from-source",
            "Run again with -Force",
            "The installer changed nothing.",
            "[Environment]::SetEnvironmentVariable",
            "another CMake installation",
            "-UseBasicParsing",
            "Tls12",
        ):
            self.assertIn(needle, content, f"Expected {needle!r} in scripts/install.ps1")

        # `wefti shim enable` copies wefti-shim.exe on Windows, so the installer keeps and removes it.
        for needle in (
            "$shimLauncherPath = Join-Path $binDir 'wefti-shim.exe'",
            "$hasShimLauncher = Test-Path -LiteralPath $stagedShimLauncher -PathType Leaf",
            "@{ Path = $shimLauncherPath; Present = $hasShimLauncher }",
            "Move-Item -LiteralPath $stagedShimLauncher -Destination $shimLauncherPath -Force",
            "foreach ($binaryPath in @($weftiPath, $lspPath, $verifyPath, $shimLauncherPath))",
        ):
            self.assertIn(needle, content, f"Expected {needle!r} in scripts/install.ps1")
        self.assertIn("wefti-shim.exe", content[content.index("function Show-Usage"):content.index("Write-Host $usage")])

        # Pre-check for alias collisions must occur before downloading or extracting.
        precheck_pos = content.index("Pre-check all alias collisions")
        download_pos = content.index("Invoke-Download -Uri")
        expand_pos = content.index("Expand-WeftiArchive -ArchivePath")
        self.assertLess(precheck_pos, download_pos)
        self.assertLess(precheck_pos, expand_pos)

        # Stay compatible with Windows PowerShell 5.1 (.NET Framework).
        self.assertNotIn("GetRelativePath(", content)
        self.assertNotRegex(content, r"\[IO\.Path\]::GetFullPath\([^,)]+,")
        # Never recursively wipe share\doc\wefti during uninstall (preserve user files).
        self.assertNotIn("Remove-Item -LiteralPath $docDir -Recurse", content)

    def test_pwsh_download_selects_the_archive_for_the_host_if_available(self) -> None:
        pwsh = shutil.which("pwsh")
        if pwsh is None:
            self.skipTest("pwsh is not installed")
        host = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64", "amd64": "x86_64"}.get(
            platform.machine().lower()
        )
        if host is None:
            self.skipTest("No release archive for this host.")

        web_request = "Invoke-WebRequest -Uri $Uri -OutFile $Destination -UseBasicParsing -TimeoutSec 600"
        source = INSTALL_PS1.read_text(encoding="utf-8")
        self.assertIn(web_request, source)
        with TemporaryDirectory() as temporary:
            root = Path(temporary)
            served = root / "served"
            served.mkdir()
            # The download serves only the checksums, so the archive download fails.
            script = root / "install.ps1"
            script.write_text(
                source.replace(
                    web_request,
                    "Copy-Item -LiteralPath (Join-Path $env:FAKE_SERVED (Split-Path -Leaf $Uri)) "
                    "-Destination $Destination",
                ),
                encoding="utf-8",
            )
            for version, published, expected in (
                ("0.3.0", ("x86_64", "aarch64"), host),
                ("0.2.2", ("x86_64",), "x86_64"),
            ):
                (served / "SHA256SUMS.txt").write_text(
                    "".join(f"{'0' * 64}  wefti-{version}-{arch}-pc-windows-msvc.zip\n" for arch in published),
                    encoding="ascii",
                )
                for arguments in ((), ("-Version", version)):
                    with self.subTest(version=version, arguments=arguments):
                        result = subprocess.run(
                            [pwsh, "-NoProfile", "-NonInteractive", "-File", str(script),
                             "-Prefix", str(root / "prefix"), *arguments],
                            env={**os.environ, "FAKE_SERVED": str(served), "NO_COLOR": "1"},
                            stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE,
                            text=True,
                            timeout=60,
                        )
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(f"Download wefti-{version}-{expected}-pc-windows-msvc.zip.", result.stdout,
                                      result.stderr)

    def test_pwsh_syntax_if_available(self) -> None:
        pwsh = shutil.which("pwsh")
        if pwsh is None:
            self.skipTest("pwsh is not installed")

        check_cmd = (
            "$tokens = $null; $errors = $null; "
            f"$ast = [System.Management.Automation.Language.Parser]::ParseFile('{INSTALL_PS1}', [ref]$tokens, [ref]$errors); "
            "if ($errors.Count -gt 0) { $errors | ForEach-Object { [Console]::Error.WriteLine($_.ToString()) }; exit 1 }; "
            "$names = @($ast.ParamBlock.Parameters | ForEach-Object { $_.Name.VariablePath.UserPath }); "
            "Write-Output ($names -join ',')"
        )
        result = subprocess.run(
            [pwsh, "-NoProfile", "-NonInteractive", "-Command", check_cmd],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        params = set(result.stdout.strip().split(","))
        self.assertTrue(
            {"Version", "Prefix", "Archive", "AliasCmake", "Force", "AddToPath", "WireShell",
             "Uninstall", "Help"}.issubset(params),
            f"Unexpected parsed parameters: {params}",
        )


@unittest.skipIf(shutil.which("pwsh") is None, "pwsh is not installed")
@unittest.skipIf(os.name == "nt", "The fake wefti.exe is a POSIX shell script")
class InstallPs1ShellWiringTests(unittest.TestCase):
    """Run install.ps1 with the user PATH registry value kept in a file."""

    def setUp(self) -> None:
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.prefix = self.root / "it's a prefix"
        self.home = self.root / "home"
        self.home.mkdir()
        self.user_path = self.root / "user-path"
        self.user_path.write_text("%USERPROFILE%\\tools;/opt/other", encoding="utf-8")
        self.profile = self.home / ".config/powershell/Microsoft.PowerShell_profile.ps1"

        source = INSTALL_PS1.read_text(encoding="utf-8")
        for name, body in (
            ("Get-UserPathValue", "return [IO.File]::ReadAllText($env:FAKE_USER_PATH)"),
            ("Set-UserPathValue", "param([string]$Value) [IO.File]::WriteAllText($env:FAKE_USER_PATH, $Value)"),
        ):
            source, count = re.subn(
                rf"(?ms)^function {name} \{{\n.*?^\}}\n",
                lambda _, name=name, body=body: f"function {name} {{\n    {body}\n}}\n",
                source,
            )
            self.assertEqual(count, 1, name)
        # Zip extraction sets no executable bit, so the shell runs the fake program.
        for variable in ("$stagedBin", "$weftiPath"):
            call = f"& {variable} --version"
            self.assertIn(call, source)
            source = source.replace(call, f"& /bin/sh {variable} --version")
        self.script = self.root / "install.ps1"
        self.script.write_text(source, encoding="utf-8")

        self.archive = self.root / "wefti-0.3.0-test.zip"
        with zipfile.ZipFile(self.archive, "w") as archive:
            for name, data in (
                ("bin/wefti.exe", '#!/bin/sh\nprintf "cmake version 4.5.1\\nwefti 0.3.0\\n"\n'),
                ("share/cmake-4.5/Modules/CMake.cmake", "# fake\n"),
                ("share/cmake-4.5/Templates/CPackConfig.cmake.in", "# fake\n"),
                ("share/wefti/completions/wefti.ps1", "$global:WeftiCompletionLoaded = $true\n"),
            ):
                archive.writestr(f"wefti-0.3.0-test/{name}", data)

    def pwsh(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [shutil.which("pwsh"), "-NoProfile", "-NonInteractive", *args],
            env={
                **os.environ,
                "HOME": str(self.home),
                "XDG_CONFIG_HOME": str(self.home / ".config"),
                "FAKE_USER_PATH": str(self.user_path),
                "WEFTI_CACHE_DIR": str(self.root / "cache-unused"),
                "NO_COLOR": "1",
            },
            capture_output=True,
            text=True,
            timeout=90,
        )

    def run_script(self, *args: str) -> subprocess.CompletedProcess[str]:
        return self.pwsh("-File", str(self.script), "-Prefix", str(self.prefix), *args)

    def install(self, *args: str) -> str:
        result = self.run_script("-Archive", str(self.archive), *args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def uninstall(self) -> str:
        result = self.run_script("-Uninstall")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def test_default_install_changes_neither_path_nor_profile(self) -> None:
        before = self.user_path.read_bytes()
        self.install()
        self.assertEqual(self.user_path.read_bytes(), before)
        self.assertFalse(self.profile.exists())

    def test_add_to_path_is_idempotent_and_uninstall_removes_only_its_entry(self) -> None:
        before = self.user_path.read_text(encoding="utf-8")
        bin_dir = str(self.prefix / "bin")
        self.assertIn("to your user PATH", self.install("-AddToPath"))
        self.assertEqual(self.user_path.read_text(encoding="utf-8"), f"{bin_dir};{before}")
        self.assertIn("already in your user PATH", self.install("-AddToPath"))
        self.assertEqual(self.user_path.read_text(encoding="utf-8"), f"{bin_dir};{before}")
        self.assertIn("(user PATH entry)", self.uninstall())
        self.assertEqual(self.user_path.read_text(encoding="utf-8"), before)
        self.assertFalse((self.prefix / "share/wefti").exists())

    def test_uninstall_keeps_a_path_entry_that_the_user_added(self) -> None:
        value = f"{self.prefix / 'bin'};/opt/other"
        self.user_path.write_text(value, encoding="utf-8")
        self.install("-AddToPath")
        self.uninstall()
        self.assertEqual(self.user_path.read_text(encoding="utf-8"), value)

    def test_wire_shell_loads_completions_and_uninstall_restores_the_profile(self) -> None:
        self.profile.parent.mkdir(parents=True)
        original = b"# caf\xc3\xa9 prompt\r\nSet-Alias ll Get-ChildItem\r\n"
        self.profile.write_bytes(original)
        self.install("-WireShell")
        self.install("-WireShell")
        wired = self.profile.read_bytes()
        self.assertTrue(wired.startswith(original), wired)
        self.assertEqual(wired.count(b"# >>> wefti >>>"), 1)
        self.assertNotIn(b"\n", wired.replace(b"\r\n", b""), "Keep the CRLF line ends")

        quoted = str(self.profile).replace("'", "''")
        loaded = self.pwsh("-Command", f". '{quoted}'; $global:WeftiCompletionLoaded")
        self.assertEqual(loaded.stdout.strip(), "True", loaded.stderr)

        self.assertIn("(wefti block)", self.uninstall())
        self.assertEqual(self.profile.read_bytes(), original)

    def test_wire_shell_keeps_ansi_bytes_and_other_prefix_blocks(self) -> None:
        self.profile.parent.mkdir(parents=True)
        original = b"# caf\xe9 in an ANSI code page\n"
        self.profile.write_bytes(original)
        self.install("-WireShell")
        self.assertTrue(self.profile.read_bytes().startswith(original))

        wired = self.profile.read_bytes()
        result = self.pwsh("-File", str(self.script), "-Uninstall", "-Prefix", str(self.root / "other"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("belongs to another prefix", result.stdout)
        self.assertEqual(self.profile.read_bytes(), wired)

        self.uninstall()
        self.assertEqual(self.profile.read_bytes(), original)

    def test_uninstall_rejects_the_install_options(self) -> None:
        for option in ("-AddToPath", "-WireShell"):
            with self.subTest(option=option):
                result = self.run_script("-Uninstall", option)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Use -Uninstall alone", result.stderr + result.stdout)


if __name__ == "__main__":
    unittest.main()

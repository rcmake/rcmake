#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Generate and verify Homebrew, Scoop, and WinGet manifests from SHA256SUMS.txt."""

from __future__ import annotations

import argparse
import difflib
import json
import os
from pathlib import Path
import re
import sys
import tempfile

DEFAULT_REPO = "wefti/wefti"
DEFAULT_HOMEPAGE = "https://wefti.github.io/wefti/"
DEFAULT_OUT_DIR = Path(__file__).resolve().parents[1] / "packaging"

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
HOMEPAGE_RE = re.compile(r"^https://[^\s\"'<>\\]+$")
CHECKSUM_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})[ \t]+\*?(\S+)$")

WINGET_SCHEMA_VERSION = "1.9.0"
WINGET_ID = "Wefti.Wefti"
CMAKE_COMPAT_VERSION = "4.5.1"
# WinGet allows up to 16 tags. Each tag is lower case with no spaces.
WINGET_TAGS = (
    "build-system",
    "c",
    "cmake",
    "cmake-alternative",
    "cpack",
    "cpp",
    "ctest",
    "formatter",
    "linter",
    "lsp",
    "ninja",
    "rust",
)
CMAKE_DATA_SUBDIR = "share/cmake-4.5"

TARGETS = {
    "macos_arm64": ("aarch64-apple-darwin", "tar.gz"),
    "macos_x64": ("x86_64-apple-darwin", "tar.gz"),
    "linux_x64": ("x86_64-unknown-linux-gnu", "tar.gz"),
    "linux_arm64": ("aarch64-unknown-linux-gnu", "tar.gz"),
    "windows_x64": ("x86_64-pc-windows-msvc", "zip"),
    "windows_arm64": ("aarch64-pc-windows-msvc", "zip"),
}
# A release before SIX_TARGET_VERSION can omit the targets in ADDED_TARGETS.
SIX_TARGET_VERSION = (0, 3, 0)
ADDED_TARGETS = frozenset({"macos_x64", "windows_arm64"})


class ManifestError(ValueError):
    """Raised when generator inputs are missing, malformed, or inconsistent."""


def normalize_version(raw: str) -> str:
    """Validate and normalize a release version string (stripping an optional leading 'v')."""
    value = raw.strip()
    if value.startswith("v"):
        value = value[1:]
    if not SEMVER_RE.fullmatch(value):
        raise ManifestError(
            f"Invalid version {raw!r}. Expected semantic version such as '0.2.2' or 'v0.2.2'."
        )
    return value


def validate_repo(repo: str) -> str:
    """Validate a GitHub 'owner/repo' slug."""
    value = repo.strip()
    if not REPO_RE.fullmatch(value):
        raise ManifestError(f"Invalid GitHub repository {repo!r}. Expected '<owner>/<repo>'.")
    return value


def validate_homepage(homepage: str) -> str:
    """Validate an HTTPS homepage URL."""
    value = homepage.strip()
    if not HOMEPAGE_RE.fullmatch(value):
        raise ManifestError(f"Invalid homepage URL {homepage!r}. Expected an https:// URL.")
    return value


def archive_name(version: str, target_key: str) -> str:
    """Return the canonical release archive filename for a target key."""
    triple, ext = TARGETS[target_key]
    return f"wefti-{version}-{triple}.{ext}"


def parse_checksums(text: str) -> dict[str, str]:
    """Parse SHA256SUMS.txt into a mapping of archive filename -> lowercase sha256."""
    entries: dict[str, str] = {}
    for lineno, raw_line in enumerate(text.splitlines(), 1):
        stripped = raw_line.strip()
        if not stripped:
            continue
        match = CHECKSUM_LINE_RE.fullmatch(stripped)
        if not match:
            raise ManifestError(
                f"Malformed checksum entry at line {lineno}: {raw_line!r}. "
                "Expected '<64-hex-sha256>  <filename>'."
            )
        digest = match.group(1).lower()
        filename = match.group(2)
        if "/" in filename or "\\" in filename or filename in {".", ".."}:
            raise ManifestError(
                f"Invalid archive filename {filename!r} at line {lineno}: "
                "expected a bare filename with no directory separators."
            )
        if filename in entries:
            raise ManifestError(f"Duplicate checksum entry for {filename!r} at line {lineno}.")
        entries[filename] = digest
    if not entries:
        raise ManifestError("Checksums file is empty.")
    return entries


def resolve_target_hashes(version: str, checksums: dict[str, str]) -> dict[str, str]:
    """Map each target of the release to the SHA-256 digest of its archive.

    The keys of the result are the targets that the manifests describe. Version
    0.3.0 and later must have all six archives. An earlier version must have the
    four original archives, and can have the two later archives.
    """
    release = tuple(int(part) for part in re.split(r"[-+]", version, maxsplit=1)[0].split("."))
    missing: list[str] = []
    resolved: dict[str, str] = {}
    for key in TARGETS:
        filename = archive_name(version, key)
        digest = checksums.get(filename)
        if digest is not None:
            resolved[key] = digest
        elif release >= SIX_TARGET_VERSION or key not in ADDED_TARGETS:
            missing.append(filename)
    if missing:
        joined = ", ".join(missing)
        raise ManifestError(
            f"Missing required SHA-256 checksum(s) for version {version}: {joined}."
        )
    return resolved


def download_url(repo: str, version: str, filename: str) -> str:
    """Build the GitHub Release asset download URL."""
    return f"https://github.com/{repo}/releases/download/v{version}/{filename}"


def brew_description() -> str:
    """Homebrew rejects a description over 80 characters or one that starts with an article."""
    text = f"Faster drop-in CMake {CMAKE_COMPAT_VERSION} replacement in Rust with ctest, cpack, and LSP"
    if len(text) > 80:
        raise ValueError("The Homebrew description must not exceed 80 characters.")
    return text


def short_description() -> str:
    """One sentence for Scoop and the WinGet ShortDescription."""
    return (
        f"Faster drop-in CMake {CMAKE_COMPAT_VERSION} replacement in Rust with ctest, cpack, "
        "a formatter, a linter, and a language server"
    )


def render_homebrew(
    version: str,
    hashes: dict[str, str],
    *,
    repo: str = DEFAULT_REPO,
    homepage: str = DEFAULT_HOMEPAGE,
) -> str:
    """Render the Homebrew Ruby formula (ADR-052 libexec layout)."""
    macos_arm_url = download_url(repo, version, archive_name(version, "macos_arm64"))
    macos_arm = (
        "    on_arm do\n"
        f'      url "{macos_arm_url}"\n'
        f'      sha256 "{hashes["macos_arm64"]}"\n'
        "    end\n"
    )
    if "macos_x64" in hashes:
        macos_x64_url = download_url(repo, version, archive_name(version, "macos_x64"))
        macos_blocks = (
            f"{macos_arm}"
            "\n"
            "    on_intel do\n"
            f'      url "{macos_x64_url}"\n'
            f'      sha256 "{hashes["macos_x64"]}"\n'
            "    end\n"
        )
    else:
        macos_blocks = f"    depends_on arch: :arm64\n\n{macos_arm}"
    linux_x64_url = download_url(repo, version, archive_name(version, "linux_x64"))
    linux_arm_url = download_url(repo, version, archive_name(version, "linux_arm64"))
    return (
        "# SPDX-License-Identifier: MIT OR Apache-2.0\n"
        "# Generated by scripts/generate-manifests.py — do not edit by hand.\n"
        "\n"
        "class Wefti < Formula\n"
        f'  desc "{brew_description()}"\n'
        f'  homepage "{homepage}"\n'
        f'  version "{version}"\n'
        '  license any_of: ["MIT", "Apache-2.0"]\n'
        "\n"
        "  livecheck do\n"
        "    url :stable\n"
        "    strategy :github_latest\n"
        "  end\n"
        "\n"
        "  on_macos do\n"
        f"{macos_blocks}"
        "  end\n"
        "\n"
        "  on_linux do\n"
        "    on_intel do\n"
        f'      url "{linux_x64_url}"\n'
        f'      sha256 "{hashes["linux_x64"]}"\n'
        "    end\n"
        "\n"
        "    on_arm do\n"
        f'      url "{linux_arm_url}"\n'
        f'      sha256 "{hashes["linux_arm64"]}"\n'
        "    end\n"
        "  end\n"
        "\n"
        "  def install\n"
        '    libexec.install Dir["*"]\n'
        "\n"
        '    bin.install_symlink libexec/"bin/wefti"\n'
        '    bin.install_symlink libexec/"bin/wefti-lsp"\n'
        '    bin.install_symlink libexec/"bin/wefti-verify"\n'
        "\n"
        '    man1.install_symlink libexec/"share/man/man1/wefti.1"\n'
        '    bash_completion.install_symlink libexec/"share/bash-completion/completions/wefti"\n'
        '    zsh_completion.install_symlink libexec/"share/zsh/site-functions/_wefti"\n'
        '    fish_completion.install_symlink libexec/"share/fish/vendor_completions.d/wefti.fish"\n'
        "  end\n"
        "\n"
        "  def caveats\n"
        "    <<~EOS\n"
        "      wefti, wefti-lsp, and wefti-verify are linked into #{HOMEBREW_PREFIX}/bin\n"
        "      so this formula does not conflict with Homebrew's cmake formula.\n"
        "\n"
        "      To use drop-in cmake, ctest, cpack, and ccmake replacements, prepend the\n"
        "      bundled compatibility bin directory to PATH:\n"
        '        export PATH="#{opt_libexec}/bin:$PATH"\n'
        "    EOS\n"
        "  end\n"
        "\n"
        "  test do\n"
        '    version_output = shell_output("#{bin}/wefti --version")\n'
        f'    assert_match "cmake version {CMAKE_COMPAT_VERSION}", version_output\n'
        '    assert_match "wefti #{version}", version_output\n'
        '    assert_match "wefti-verify #{version}", shell_output("#{bin}/wefti-verify --version")\n'
        "\n"
        '    (testpath/"CMakeLists.txt").write <<~\'CMAKE\'\n'
        "      cmake_minimum_required(VERSION 4.5)\n"
        "      project(HomebrewSmoke LANGUAGES NONE)\n"
        '      file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/cmake-root.txt" "${CMAKE_ROOT}")\n'
        "    CMAKE\n"
        "\n"
        '    system bin/"wefti", "-S", testpath, "-B", testpath/"build", "-G", "Unix Makefiles"\n'
        f'    assert_equal (libexec/"{CMAKE_DATA_SUBDIR}").realpath.to_s,\n'
        '                 Pathname.new((testpath/"build/cmake-root.txt").read.strip).realpath.to_s\n'
        "  end\n"
        "end\n"
    )


def render_scoop(
    version: str,
    hashes: dict[str, str],
    *,
    repo: str = DEFAULT_REPO,
    homepage: str = DEFAULT_HOMEPAGE,
) -> str:
    """Render the Scoop bucket JSON manifest."""
    architecture: dict[str, dict[str, str]] = {}
    autoupdate: dict[str, dict[str, str]] = {}
    for scoop_arch, key in (("64bit", "windows_x64"), ("arm64", "windows_arm64")):
        if key not in hashes:
            continue
        triple, ext = TARGETS[key]
        architecture[scoop_arch] = {
            "url": download_url(repo, version, archive_name(version, key)),
            "hash": hashes[key],
            "extract_dir": f"wefti-{version}-{triple}",
        }
        autoupdate[scoop_arch] = {
            "url": download_url(repo, "$version", f"wefti-$version-{triple}.{ext}"),
            "extract_dir": f"wefti-$version-{triple}",
        }
    manifest = {
        "version": version,
        "description": short_description(),
        "homepage": homepage,
        "license": "MIT OR Apache-2.0",
        "architecture": architecture,
        "bin": [
            "bin/wefti.exe",
            "bin/wefti-lsp.exe",
            "bin/wefti-verify.exe",
        ],
        "notes": [
            "wefti, wefti-lsp, and wefti-verify are shimmed on PATH so Scoop's cmake package stays intact.",
            'To use drop-in cmake, ctest, cpack, and ccmake replacements, prepend "$dir\\bin" to PATH.',
        ],
        "checkver": {
            "github": f"https://github.com/{repo}",
        },
        "autoupdate": {
            "architecture": autoupdate,
            "hash": {
                "url": "$baseurl/SHA256SUMS.txt",
            },
        },
    }
    return json.dumps(manifest, indent=2) + "\n"


def render_winget_version(version: str) -> str:
    """Render the WinGet version manifest."""
    return (
        "# SPDX-License-Identifier: MIT OR Apache-2.0\n"
        "# Generated by scripts/generate-manifests.py — do not edit by hand.\n"
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        f"PackageIdentifier: {WINGET_ID}\n"
        f"PackageVersion: {version}\n"
        "DefaultLocale: en-US\n"
        "ManifestType: version\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )


def _winget_nested_files(version: str, key: str, indent: str) -> str:
    """Render the NestedInstallerFiles block for one Windows archive."""
    root = f"wefti-{version}-{TARGETS[key][0]}"
    lines = [f"{indent}NestedInstallerFiles:"]
    for tool in ("wefti", "wefti-lsp", "wefti-verify"):
        lines.append(f"{indent}  - RelativeFilePath: {root}\\bin\\{tool}.exe")
        lines.append(f"{indent}    PortableCommandAlias: {tool}")
    return "".join(f"{line}\n" for line in lines)


def render_winget_installer(
    version: str,
    hashes: dict[str, str],
    *,
    repo: str = DEFAULT_REPO,
) -> str:
    """Render the WinGet installer manifest.

    With one Windows archive, NestedInstallerFiles is at the top level. With two
    archives, each installer entry names the files in its own archive directory.
    """
    windows = [
        (winget_arch, key)
        for winget_arch, key in (("x64", "windows_x64"), ("arm64", "windows_arm64"))
        if key in hashes
    ]
    per_installer = len(windows) > 1
    shared_files = "" if per_installer else _winget_nested_files(version, "windows_x64", "")
    installers = ""
    for winget_arch, key in windows:
        installers += (
            f"  - Architecture: {winget_arch}\n"
            f"    InstallerUrl: {download_url(repo, version, archive_name(version, key))}\n"
            f"    InstallerSha256: {hashes[key].upper()}\n"
        )
        if per_installer:
            installers += _winget_nested_files(version, key, "    ")
    return (
        "# SPDX-License-Identifier: MIT OR Apache-2.0\n"
        "# Generated by scripts/generate-manifests.py — do not edit by hand.\n"
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        f"PackageIdentifier: {WINGET_ID}\n"
        f"PackageVersion: {version}\n"
        "InstallerType: zip\n"
        "NestedInstallerType: portable\n"
        f"{shared_files}"
        "Installers:\n"
        f"{installers}"
        "ManifestType: installer\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )


def render_winget_locale(
    version: str,
    *,
    repo: str = DEFAULT_REPO,
    homepage: str = DEFAULT_HOMEPAGE,
) -> str:
    """Render the WinGet en-US defaultLocale manifest."""
    owner = repo.split("/", 1)[0]
    return (
        "# SPDX-License-Identifier: MIT OR Apache-2.0\n"
        "# Generated by scripts/generate-manifests.py — do not edit by hand.\n"
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.{WINGET_SCHEMA_VERSION}.schema.json\n"
        "\n"
        f"PackageIdentifier: {WINGET_ID}\n"
        f"PackageVersion: {version}\n"
        "PackageLocale: en-US\n"
        "Publisher: Wefti Contributors\n"
        f"PublisherUrl: https://github.com/{owner}\n"
        f"PublisherSupportUrl: https://github.com/{repo}/issues\n"
        "PackageName: wefti\n"
        f"PackageUrl: {homepage}\n"
        "License: MIT OR Apache-2.0\n"
        f"LicenseUrl: https://github.com/{repo}/blob/v{version}/LICENSE-MIT\n"
        "Copyright: Copyright (c) Wefti Contributors\n"
        f"ShortDescription: {short_description()}\n"
        "Description: >-\n"
        f"  wefti is an independent reimplementation of CMake {CMAKE_COMPAT_VERSION} in Rust.\n"
        "  It reads your existing CMakeLists.txt files, presets, vcpkg, and Conan setup.\n"
        "  A shared probe cache and replay of unchanged directories speed up repeated configures.\n"
        "  It ships cmake, ctest, cpack, ccmake, and the wefti-lsp language server alongside\n"
        "  wefti fmt and wefti lint --fix for formatting and linting CMake files, the isolated\n"
        f"  wefti-verify parity checker, and bundled CMake {CMAKE_COMPAT_VERSION} modules.\n"
        "  Default portable aliases expose wefti, wefti-lsp, and wefti-verify\n"
        "  without conflicting with an existing CMake installation.\n"
        "Moniker: wefti\n"
        "Tags:\n"
        + "".join(f"  - {tag}\n" for tag in WINGET_TAGS)
        + f"ReleaseNotesUrl: https://github.com/{repo}/releases/tag/v{version}\n"
        "Documentations:\n"
        "  - DocumentLabel: Documentation\n"
        f"    DocumentUrl: {homepage}\n"
        "ManifestType: defaultLocale\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )


def render_all(
    version: str,
    checksums: dict[str, str],
    *,
    repo: str = DEFAULT_REPO,
    homepage: str = DEFAULT_HOMEPAGE,
) -> dict[Path, str]:
    """Render all package manager manifests keyed by path relative to out_dir."""
    norm_version = normalize_version(version)
    norm_repo = validate_repo(repo)
    norm_homepage = validate_homepage(homepage)
    hashes = resolve_target_hashes(norm_version, checksums)
    return {
        Path("homebrew/wefti.rb"): render_homebrew(
            norm_version, hashes, repo=norm_repo, homepage=norm_homepage
        ),
        Path("scoop/wefti.json"): render_scoop(
            norm_version, hashes, repo=norm_repo, homepage=norm_homepage
        ),
        Path(f"winget/{WINGET_ID}.yaml"): render_winget_version(norm_version),
        Path(f"winget/{WINGET_ID}.installer.yaml"): render_winget_installer(
            norm_version, hashes, repo=norm_repo
        ),
        Path(f"winget/{WINGET_ID}.locale.en-US.yaml"): render_winget_locale(
            norm_version, repo=norm_repo, homepage=norm_homepage
        ),
    }


def write_atomic(path: Path, content: str) -> None:
    """Write UTF-8 LF text to path atomically with 0644 permissions."""
    path.parent.mkdir(parents=True, exist_ok=True)
    temp_name: str | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            newline="\n",
            dir=path.parent,
            prefix=f".{path.name}.",
            delete=False,
        ) as handle:
            temp_name = handle.name
            handle.write(content)
        os.chmod(temp_name, 0o644)
        os.replace(temp_name, path)
        temp_name = None
    finally:
        if temp_name is not None:
            Path(temp_name).unlink(missing_ok=True)


def check_manifests(out_dir: Path, rendered: dict[Path, str]) -> list[str]:
    """Compare rendered manifests against files on disk; return drift descriptions."""
    drifts: list[str] = []
    for rel, expected in sorted(rendered.items()):
        dest = out_dir / rel
        if not dest.is_file():
            drifts.append(f"Missing manifest: {dest}")
            continue
        with dest.open("r", encoding="utf-8", newline="") as handle:
            actual = handle.read()
        if actual != expected:
            diff = "".join(
                difflib.unified_diff(
                    actual.splitlines(keepends=True),
                    expected.splitlines(keepends=True),
                    fromfile=f"a/{rel.as_posix()}",
                    tofile=f"b/{rel.as_posix()}",
                )
            )
            drifts.append(f"Manifest drift in {dest}:\n{diff}")
    return drifts


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--version",
        required=True,
        help="Release semantic version (e.g. 0.2.2 or v0.2.2).",
    )
    parser.add_argument(
        "--checksums",
        required=True,
        type=Path,
        help="Path to SHA256SUMS.txt containing SHA-256 sums for all release archives.",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help=f"Output packaging directory (default: {DEFAULT_OUT_DIR}).",
    )
    parser.add_argument(
        "--repo",
        default=DEFAULT_REPO,
        help=f"GitHub owner/repo slug (default: {DEFAULT_REPO}).",
    )
    parser.add_argument(
        "--homepage",
        default=DEFAULT_HOMEPAGE,
        help=f"Project homepage URL (default: {DEFAULT_HOMEPAGE}).",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify that manifests in --out-dir match generated output without writing.",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    try:
        if not args.checksums.is_file():
            raise ManifestError(f"Checksums file does not exist: {args.checksums}")
        checksum_text = args.checksums.read_text(encoding="utf-8")
        checksums = parse_checksums(checksum_text)
        rendered = render_all(
            args.version,
            checksums,
            repo=args.repo,
            homepage=args.homepage,
        )
    except (ManifestError, OSError, UnicodeDecodeError) as exc:
        print(f"generate-manifests.py: {exc}", file=sys.stderr)
        return 1

    if args.check:
        drifts = check_manifests(args.out_dir, rendered)
        if drifts:
            for item in drifts:
                print(item, file=sys.stderr)
            return 1
        print(f"Verified {len(rendered)} package manifests in {args.out_dir}.")
        return 0

    for rel, content in sorted(rendered.items()):
        write_atomic(args.out_dir / rel, content)
    print(f"Generated {len(rendered)} package manifests in {args.out_dir}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

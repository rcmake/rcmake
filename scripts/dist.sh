#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

verify_extracted() {
  local python=python3
  case "$(uname -s)" in MINGW*|MSYS*) python=python ;; esac
  MSYS2_ARG_CONV_EXCL='*' "$python" - "$@" <<'PYVERIFY'
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
from zipfile import ZipFile

package, target, *roots = sys.argv[1:]
package = Path(package).resolve(strict=True)
windows = target.endswith("-windows-msvc")
suffix = ".exe" if windows else ""
bin_dir = package / "bin"
tool_names = ("wefti", "cmake", "ctest", "cpack", "ccmake")
tools = [bin_dir / (tool + suffix) for tool in tool_names]
lsp = bin_dir / ("wefti-lsp" + suffix)
verify_bin = bin_dir / ("wefti-verify" + suffix)
executables = [*tools, lsp, verify_bin]
if windows:
    # The launcher that each Windows tool name copies also ships under its own name.
    executables.append(bin_dir / "wefti-shim.exe")
if set(bin_dir.iterdir()) != set(executables) or not all(tool.is_file() for tool in executables):
    sys.exit("Expected all five CLI entry points, wefti-lsp, wefti-verify, and on Windows wefti-shim in the extracted package.")

for notice in (
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "THIRD_PARTY_NOTICES.md",
    "third_party/licences/CMake-BSD-3-Clause.txt",
    "third_party/licences/calcifer-macos-acl-MIT.txt",
    "third_party/licences/encoding_rs-WHATWG-BSD-3-Clause.txt",
):
    notice_path = package / notice
    if notice_path.is_symlink() or not notice_path.is_file():
        sys.exit(f"Missing {notice} in the extracted package.")

if not windows:
    for extra in (
        "share/man/man1/wefti.1",
        "share/man/man1/ccmake.1",
        "share/bash-completion/completions/wefti",
        "share/zsh/site-functions/_wefti",
        "share/fish/vendor_completions.d/wefti.fish",
        "share/wefti/completions/wefti.ps1",
    ):
        extra_path = package / extra
        if extra_path.is_symlink() or not extra_path.is_file():
            sys.exit(f"Missing {extra} in the extracted package.")
    for helper in (
        "share/cmake-4.5/Modules/Compiler/XL-Fortran/cpp",
        "share/cmake-4.5/Modules/SquishRunTestCase.sh",
        "share/cmake-4.5/Modules/Squish4RunTestCase.sh",
        "share/cmake-4.5/Modules/Platform/AIX/ExportImportList",
    ):
        helper_path = package / helper
        if helper_path.is_symlink() or not helper_path.is_file():
            sys.exit(f"Missing {helper} in the extracted package.")
        if not (helper_path.stat().st_mode & 0o111):
            sys.exit(f"Expected executable permissions on {helper} in the extracted package.")

paths = set()
for entry in roots:
    category, _, raw = entry.partition("=")
    directory = Path(raw)
    for path in (raw, str(directory.absolute()), str(directory.resolve())):
        if Path(path) == Path(Path(path).anchor):
            continue
        path = path.rstrip("/\\" if windows else "/")
        paths.add((category, path))
        if windows and path.startswith(("\\\\", "//")) and len(path) > 2 and path[2] not in "?.":
            paths.add((category, "\\\\?\\UNC\\" + path[2:]))

for tool in executables:
    contents = tool.read_bytes()
    if windows:
        decoded = [("UTF-8", contents.decode("utf-8", errors="replace"))]
        decoded.extend(("UTF-16LE", contents[offset:].decode("utf-16le", errors="replace"))
                       for offset in (0, 1))
    for category, path in sorted(paths):
        if windows:
            pattern = r"[\\/]".join(re.escape(part) for part in re.split(r"[\\/]", path))
            matches = (encoding for encoding, data in decoded if re.search(pattern, data, re.IGNORECASE))
        else:
            matches = (encoding for encoding, data in (
                ("filesystem bytes", os.fsencode(path)), ("UTF-16LE", path.encode("utf-16le", "surrogatepass")),
            ) if data in contents)
        if encoding := next(matches, None):
            sys.exit(f"{tool.name} contains a {category} path in {encoding}.")

system = platform.system()
machine = platform.machine().lower()
machine = {"arm64": "aarch64", "amd64": "x86_64"}.get(machine, machine)
native_suffix = {"Linux": "unknown-linux-gnu", "Darwin": "apple-darwin", "Windows": "pc-windows-msvc"}[system]
if target != f"{machine}-{native_suffix}":
    print(f"Verified release paths for {target}. Smoke tests require a native build.")
    sys.exit(0)

env = os.environ.copy()
for variable in ("WEFTI_VENDORED_DATA_ROOT", "DESTDIR", "CMAKE_INSTALL_MODE"):
    env.pop(variable, None)
cmake = bin_dir / ("cmake" + suffix)
cpack = bin_dir / ("cpack" + suffix)
expected_versions = ("cmake", "cmake", "ctest", "cpack", "ccmake")
wefti_pkg_version = None
for tool, expected in zip(tools, expected_versions):
    version = subprocess.check_output([tool, "--version"], env=env, text=True, timeout=15)
    if not version.startswith(f"{expected} version ") or "wefti" not in version.lower():
        sys.exit(f"Unexpected version output from {tool.name}. Found {version}")
    if tool.name == "wefti" + suffix:
        for line in version.splitlines():
            stripped = line.strip()
            if stripped.lower().startswith("wefti "):
                wefti_pkg_version = stripped.split(None, 1)[1].strip()
                break
    print(version, end="", flush=True)
subprocess.run([cmake, "--help-command", "install"], env=env, check=True, timeout=15,
               stdout=subprocess.DEVNULL)

# The language server uses standard input and output for protocol messages.
def frame(message):
    body = json.dumps({"jsonrpc": "2.0", **message}).encode("utf-8")
    return f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body


requests = b"".join(frame(message) for message in (
    {"id": 1, "method": "initialize", "params": {"capabilities": {}}},
    {"method": "initialized", "params": {}},
    {"id": 2, "method": "shutdown"},
    {"method": "exit"},
))
output = subprocess.run([lsp], input=requests, stdout=subprocess.PIPE, env=env,
                        check=True, timeout=15).stdout
replies = {}
while output:
    header, _, body = output.partition(b"\r\n\r\n")
    size = int(header.removeprefix(b"Content-Length: "))
    message = json.loads(body[:size])
    if "id" in message:
        replies[message["id"]] = message
    output = body[size:]
if not replies.get(1, {}).get("result", {}).get("capabilities") or (
        "result" not in replies.get(2, {}) or replies[2]["result"] is not None):
    sys.exit("The packaged wefti-lsp failed the initialize or shutdown request.")
print("Verified wefti-lsp initialize and shutdown.")

if not wefti_pkg_version:
    sys.exit("wefti --version did not report a package version token.")
for companion in (lsp, verify_bin):
    version = subprocess.check_output([companion, "--version"], env=env, text=True, timeout=15)
    header = version.partition("\n")[0].split()
    if len(header) < 2 or header[0] != companion.stem:
        sys.exit(f"Unexpected version output from {companion.name}. Found {version}")
    if header[1] != wefti_pkg_version:
        sys.exit(
            f"Mismatched companion version. Expected {wefti_pkg_version} for "
            f"{companion.stem}. Found {header[1]}."
        )
    print(version, end="", flush=True)
wefti_bin = bin_dir / ("wefti" + suffix)
subprocess.run([wefti_bin, "verify", "--help"], env=env, check=True, timeout=15,
               stdout=subprocess.DEVNULL)

with TemporaryDirectory(prefix="wefti-release-smoke-") as temporary:
    source = Path(temporary)
    build = source / "build"
    (source / "payload.txt").write_bytes(b"Wefti release smoke\n")
    (source / "CMakeLists.txt").write_text('''cmake_minimum_required(VERSION 4.5)
project(ReleaseSmoke VERSION 1.0 LANGUAGES NONE)
file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/cmake-root.txt" "${CMAKE_ROOT}")
install(FILES payload.txt DESTINATION share)
set(CPACK_PACKAGE_FILE_NAME release-smoke)
set(CPACK_GENERATOR ZIP)
include(CPack)
''', encoding="utf-8")
    # Exercise public `wefti verify` companion discovery and typed stdin/stdout JSON protocol,
    # ensuring both wefti and cmake (symlink or launcher shim) reject recursive --oracle.
    for recursive_oracle in (wefti_bin, cmake):
        verify_smoke = subprocess.run(
            [wefti_bin, "verify", "--json", "--oracle", recursive_oracle, "--", "-S", source],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=30,
        )
        if verify_smoke.returncode != 2:
            sys.exit(
                f"Expected wefti verify recursive-oracle smoke ({recursive_oracle.name}) to exit 2, got {verify_smoke.returncode}.\n"
                f"stdout={verify_smoke.stdout}\nstderr={verify_smoke.stderr}"
            )
        try:
            verify_report = json.loads(verify_smoke.stdout)
        except json.JSONDecodeError as exc:
            sys.exit(
                f"wefti verify smoke ({recursive_oracle.name}) did not return JSON from companion discovery ({exc}).\n"
                f"stdout={verify_smoke.stdout}\nstderr={verify_smoke.stderr}"
            )
        if (
            verify_report.get("schema_version") != 1
            or verify_report.get("verdict") != "invalid_input"
            or verify_report.get("exit_code") != 2
            or not verify_report.get("error")
        ):
            sys.exit(f"Unexpected wefti verify smoke report ({recursive_oracle.name}): {verify_report}")
    print("Verified wefti verify companion discovery and typed protocol.", flush=True)

    probe_script = source / "probe_command.cmake"
    probe_script.write_text('''file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/cmake-command.txt" "${CMAKE_COMMAND}")
execute_process(
  COMMAND "${CMAKE_COMMAND}" --version
  RESULT_VARIABLE _rc
  OUTPUT_VARIABLE _out
  ERROR_VARIABLE _err
)
if(NOT _rc EQUAL 0)
  message(FATAL_ERROR "Recursive CMAKE_COMMAND failed (${_rc}): ${_err}")
endif()
file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/recursive-version.txt" "${_out}")
''', encoding="utf-8")
    subprocess.run([cmake, "-P", probe_script], cwd=source, env=env, check=True, timeout=30)
    cmake_command = Path((source / "cmake-command.txt").read_text(encoding="utf-8"))
    if not cmake_command.is_absolute() or cmake_command.name.lower() != ("cmake" + suffix):
        sys.exit(f"Expected CMAKE_COMMAND to point to cmake{suffix}. Found {cmake_command}.")
    if cmake_command.parent.resolve() != bin_dir.resolve():
        sys.exit(f"Expected CMAKE_COMMAND inside {bin_dir}. Found {cmake_command}.")
    recursive_version = (source / "recursive-version.txt").read_text(encoding="utf-8")
    if not recursive_version.startswith("cmake version ") or "wefti" not in recursive_version.lower():
        sys.exit(f"Unexpected recursive CMAKE_COMMAND --version output: {recursive_version!r}")
    print("Verified cmake -P CMAKE_COMMAND and recursive invocation.", flush=True)
    subprocess.run([cmake, "-S", source, "-B", build, "-G", "Ninja"],
                   env=env, check=True, timeout=30)
    cmake_root = Path((build / "cmake-root.txt").read_text(encoding="utf-8"))
    if not cmake_root.is_absolute() or cmake_root.resolve() != (package / "share/cmake-4.5").resolve():
        sys.exit(f"Expected the bundled CMAKE_ROOT. Found {cmake_root}.")
    subprocess.run([cpack, "--config", build / "CPackConfig.cmake", "-B", build],
                   env=env, check=True, timeout=30)
    with ZipFile(build / "release-smoke.zip") as archive:
        members = [name for name in archive.namelist()
                   if name == "share/payload.txt" or name.endswith("/share/payload.txt")]
        if len(members) != 1 or archive.read(members[0]) != b"Wefti release smoke\n":
            sys.exit("The CPack archive does not contain the expected payload.")
PYVERIFY
}

if [[ "${1:-}" == --verify-extracted ]]; then
  shift
  verify_extracted "$@"
  exit
fi

root_logical="$(cd "$(dirname "$0")/.." && pwd -L)"
root="$(cd "$root_logical" && pwd -P)"
out_dir="$root/dist"
target=""
receipt_path=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --target|--out-dir|--write-receipt)
      if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
        printf '%s requires a value.\n' "$1" >&2
        exit 2
      fi
      case "$1" in
        --target) target="$2" ;;
        --out-dir) out_dir="$2" ;;
        --write-receipt) receipt_path="$2" ;;
      esac
      shift 2
      ;;
    -h|--help)
      printf 'Usage: %s [--target <triple>] [--out-dir <dir>] [--write-receipt <path>]\n' "$0"
      exit 0
      ;;
    *) printf 'Unknown option %s.\n' "$1" >&2; exit 2 ;;
  esac
done

if [[ -n "$receipt_path" ]]; then
  case "$receipt_path" in
    /*) ;;
    *) receipt_path="$(pwd)/$receipt_path" ;;
  esac
fi

mkdir -p "$out_dir"
out_dir="$(cd "$out_dir" && pwd -P)"
cd "$root"
commit=""
if [[ -n "$receipt_path" ]]; then
  commit="$(git -C "$root" rev-parse --verify HEAD 2>/dev/null | tr 'A-F' 'a-f')"
  if [[ ! "$commit" =~ ^[0-9a-f]{40}$ ]]; then
    printf 'Could not resolve git HEAD commit for --write-receipt.\n' >&2
    exit 1
  fi
fi
# shellcheck disable=SC1091
source "$root/env/env.sh"
if [[ -z "$target" ]]; then
  target="$(rustc -vV | awk '$1 == "host:" { print $2 }')"
fi
case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu|x86_64-apple-darwin|aarch64-apple-darwin) ;;
  *) printf 'Unsupported tarball target %s.\n' "$target" >&2; exit 2 ;;
esac

version="$(awk '
  /^\[workspace\.package\]$/ { workspace = 1; next }
  /^\[/ { workspace = 0 }
  workspace && /^version[[:space:]]*=/ { split($0, fields, "\""); print fields[2]; exit }
' Cargo.toml)"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][A-Za-z0-9.+-]+)?$ ]]; then
  printf 'Invalid version in Cargo.toml.\n' >&2
  exit 1
fi

cargo_dir="${CARGO_HOME:-$HOME/.cargo}"
rustup_dir="${RUSTUP_HOME:-$HOME/.rustup}"
target_dir="${CARGO_TARGET_DIR:-$root/target}"
case "$cargo_dir" in /*) ;; *) cargo_dir="$root/$cargo_dir" ;; esac
case "$rustup_dir" in /*) ;; *) rustup_dir="$root/$rustup_dir" ;; esac
case "$target_dir" in /*) ;; *) target_dir="$root/$target_dir" ;; esac
mkdir -p "$target_dir"
target_dir_logical="$target_dir"
target_dir="$(cd "$target_dir" && pwd -P)"
remap=(
  "--remap-path-prefix=$HOME=/rust-home"
  "--remap-path-prefix=$root=/wefti"
  "--remap-path-prefix=$root_logical=/wefti"
  "--remap-path-prefix=$target_dir=/target"
  "--remap-path-prefix=$target_dir_logical=/target"
  "--remap-path-prefix=$cargo_dir=/cargo"
  "--remap-path-prefix=$rustup_dir=/rustup"
)
# Cargo uses the encoded value when the variable exists, even if it is empty.
separator=$'\x1f'
if [[ ${CARGO_ENCODED_RUSTFLAGS+x} ]]; then
  flags="$CARGO_ENCODED_RUSTFLAGS"
else
  flags="$(python3 - <<'PYFLAGS'
import os
import re
import sys

words = re.findall(r"[^ \t\n\r\v\f]+", os.environ.get("RUSTFLAGS", ""))
sys.stdout.write("\x1f".join(words))
PYFLAGS
)"
fi
for flag in "${remap[@]}"; do
  flags="${flags:+$flags$separator}$flag"
done
export CARGO_ENCODED_RUSTFLAGS="$flags"
unset RUSTFLAGS

cargo build --locked --release -p wefti-cli --bin wefti -p wefti-harness --bin wefti-verify --features wefti-cli/embedded-data --target "$target" --target-dir "$target_dir"

name="wefti-$version-$target"
work="$(mktemp -d "$out_dir/.wefti-dist.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
python3 - "$root" "$work" "$name" "$target_dir/$target/release" <<'PY'
import gzip
import hashlib
from pathlib import Path
import shutil
import sys
import tarfile

root, work, name, binaries = sys.argv[1:]
root, work, binaries = map(Path, (root, work, binaries))
package = work / name
bin_dir = package / "bin"
bin_dir.mkdir(parents=True)
shutil.copyfile(binaries / "wefti", bin_dir / "wefti")
shutil.copyfile(binaries / "wefti-verify", bin_dir / "wefti-verify")
for tool in ("cmake", "ctest", "cpack", "ccmake", "wefti-lsp"):
    (bin_dir / tool).symlink_to("wefti")
ignore = shutil.ignore_patterns("._*", ".DS_Store")
shutil.copytree(root / "modules/cmake-4.5", package / "share/cmake-4.5", ignore=ignore)
for source_rel, target_rel in (
    ("docs/man/wefti.1", "share/man/man1/wefti.1"),
    ("docs/man/ccmake.1", "share/man/man1/ccmake.1"),
    ("completions/wefti.bash", "share/bash-completion/completions/wefti"),
    ("completions/_wefti", "share/zsh/site-functions/_wefti"),
    ("completions/wefti.fish", "share/fish/vendor_completions.d/wefti.fish"),
    ("completions/wefti.ps1", "share/wefti/completions/wefti.ps1"),
):
    destination = package / target_rel
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(root / source_rel, destination)
shutil.copytree(root / "third_party/licences", package / "third_party/licences", ignore=ignore)
for filename in ("LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES.md"):
    shutil.copyfile(root / filename, package / filename)

def normalize(member):
    member.uid = member.gid = member.mtime = 0
    member.uname = member.gname = ""
    if member.issym():
        member.mode = 0o777
    elif member.isdir() or member.name in (f"{name}/bin/wefti", f"{name}/bin/wefti-verify") or (member.mode & 0o111):
        member.mode = 0o755
    else:
        member.mode = 0o644
    return member

archive = work / f"{name}.tar.gz"
with archive.open("wb") as stream, gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0) as compressed:
    with tarfile.open(fileobj=compressed, mode="w", format=tarfile.PAX_FORMAT) as tar:
        tar.add(package, arcname=name, filter=normalize)

digest = hashlib.sha256(archive.read_bytes()).hexdigest()
archive.with_suffix(".gz.sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
PY

mkdir "$work/extracted"
tar -xzf "$work/$name.tar.gz" -C "$work/extracted"
verify_extracted "$work/extracted/$name" "$target" "home=$HOME" \
  "repository=$root_logical" "repository=$root" "repository=${GITHUB_WORKSPACE:-$root}" \
  "target directory=$target_dir_logical" "Cargo home=$cargo_dir" "Rustup home=$rustup_dir"
mv -f "$work/$name.tar.gz" "$work/$name.tar.gz.sha256" "$out_dir/"
if [[ -n "$receipt_path" ]]; then
  python3 - "$receipt_path" "$out_dir/$name.tar.gz" "$out_dir/$name.tar.gz.sha256" \
    "$work/extracted/$name/bin/wefti" "$commit" "$version" "$target" <<'PYRECEIPT'
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile

receipt_path, archive_path, checksum_path, extracted_bin, commit, version, target = sys.argv[1:]
receipt = Path(receipt_path)
archive = Path(archive_path).resolve(strict=True)
checksum = Path(checksum_path).resolve(strict=True)
binary = Path(extracted_bin).resolve(strict=True)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


receipt.parent.mkdir(parents=True, exist_ok=True)
receipt_dir = receipt.parent.resolve()
rel_archive = archive.name if archive.parent == receipt_dir else str(archive)
rel_checksum = checksum.name if checksum.parent == receipt_dir else str(checksum)
payload = {
    "release_commit": commit,
    "version": version,
    "target": target,
    "tarball": archive.name,
    "tarball_path": rel_archive,
    "tarball_sha256": sha256_file(archive),
    "sha256_path": rel_checksum,
    "binary_size_bytes": binary.stat().st_size,
    "binary_sha256": sha256_file(binary),
}
temp_name = None
try:
    with tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=receipt.parent, delete=False) as stream:
        temp_name = stream.name
        stream.write(json.dumps(payload, indent=2) + "\n")
    os.chmod(temp_name, 0o644)
    os.replace(temp_name, receipt)
    temp_name = None
finally:
    if temp_name is not None:
        Path(temp_name).unlink(missing_ok=True)
PYRECEIPT
fi
printf '%s\n' "$out_dir/$name.tar.gz"

#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: install.sh [--version <v> | --from-source | --archive <path>] [--prefix <dir>] [--alias-cmake] [--force] [--wire-shell]
       install.sh --uninstall [--prefix <dir>]

Install wefti, wefti-lsp, and wefti-verify into $PREFIX/bin, the bundled CMake 4.5.1
data into $PREFIX/share/cmake-4.5, licences and third-party notices into
$PREFIX/share/doc/wefti, and any bundled shell completions and man page
under $PREFIX/share. The default PREFIX is $HOME/.local.

Sources (select one, the default is the latest GitHub Release):
  --version <v>      Download GitHub Release <v>, for example v0.2.2 or 0.2.2.
  --from-source      Build a release archive from this checkout (needs Cargo).
  --archive <path>   Install a local .tar.gz archive. The script checks
                     <path>.sha256 if that file exists.

Options:
  --prefix <dir>     Set the installation root (default: $PREFIX or $HOME/.local).
  --alias-cmake      Also create cmake, ctest, cpack, and ccmake links to wefti.
  --force            Allow replacement of unmarked share/cmake-4.5 data.
                     With --alias-cmake, also replace existing aliases.
  --wire-shell       Set up your shell. For zsh, add a marked block to .zshrc
                     that sets PATH and loads completions. For bash and fish,
                     print the lines to add. Without this option, the installer
                     does not edit shell files.
  --uninstall        Remove wefti, wefti-lsp, wefti-verify, the links to wefti,
                     managed share/cmake-4.5 data, share/doc/wefti, and the wefti
                     completions and man page from $PREFIX. Also remove the
                     .zshrc block that --wire-shell added for $PREFIX.
  -h, --help         Show this help.

Requirements: bash, python3, and curl (for release downloads).
EOF
}

die() {
  printf 'install.sh: %s\n' "$*" >&2
  exit 1
}

mode=release
archive=""
version=""
prefix="${PREFIX:-$HOME/.local}"
alias_cmake=false
force=false
uninstall=false
wire_shell=false
while [[ $# -gt 0 ]]; do
  case "$1" in
    --from-source|--archive)
      if [[ "$mode" != release ]]; then
        printf 'Select one install source.\n' >&2
        exit 2
      fi
      if [[ "$1" == --archive ]]; then
        if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
          printf '%s requires a path.\n' "$1" >&2
          exit 2
        fi
        mode=archive
        archive="$2"
        shift
      else
        mode=source
      fi
      ;;
    --version)
      if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
        printf '%s requires a version.\n' "$1" >&2
        exit 2
      fi
      version="$2"
      shift
      ;;
    --prefix)
      if [[ $# -lt 2 || -z "$2" || "$2" == --* ]]; then
        printf '%s requires a path.\n' "$1" >&2
        exit 2
      fi
      prefix="$2"
      shift
      ;;
    --alias-cmake) alias_cmake=true ;;
    --force) force=true ;;
    --wire-shell) wire_shell=true ;;
    --uninstall) uninstall=true ;;
    -h|--help) usage; exit 0 ;;
    *) printf 'Unknown option %s. Run install.sh --help.\n' "$1" >&2; exit 2 ;;
  esac
  shift
done

if [[ -n "$version" ]]; then
  if [[ "$mode" != release || "$uninstall" == true ]]; then
    printf 'Use --version only to download a release.\n' >&2
    exit 2
  fi
  if [[ ! "${version#v}" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][A-Za-z0-9.+-]+)?$ ]]; then
    printf 'Invalid version %s. Use a release version such as v0.2.2.\n' "$version" >&2
    exit 2
  fi
  version="${version#v}"
fi

bin_dir="$prefix/bin"
data_dir="$prefix/share/cmake-4.5"
data_marker="$data_dir/.wefti-managed"
doc_dir="$prefix/share/doc/wefti"
tools=(cmake ctest cpack ccmake)
extra_share_files=(
  "$prefix/share/man/man1/wefti.1"
  "$prefix/share/man/man1/ccmake.1"
  "$prefix/share/bash-completion/completions/wefti"
  "$prefix/share/zsh/site-functions/_wefti"
  "$prefix/share/fish/vendor_completions.d/wefti.fish"
  "$prefix/share/wefti/completions/wefti.ps1"
)

is_wefti_link() {
  [[ -L "$1" && "$(readlink "$1")" == wefti ]]
}

wire_begin='# >>> wefti >>>'
wire_end='# <<< wefti <<<'

# Quote a value so that a POSIX shell, zsh, or fish reads it as one literal word.
shell_quote() {
  printf "'"
  printf '%s' "$1" | sed "s/'/'\\\\''/g"
  printf "'"
}

# The absolute form of the prefix, which the .zshrc block records.
absolute_prefix() {
  (CDPATH='' cd "$1" 2>/dev/null && pwd) || printf '%s' "$1"
}

zshrc_path() {
  printf '%s/.zshrc' "${ZDOTDIR:-$HOME}"
}

has_wefti_block() {
  [[ -f "$1" ]] && grep -qxF "$wire_begin" "$1" && grep -qxF "$wire_end" "$1"
}

# Print a file without its marked block. A block with no end marker stays.
without_wefti_block() {
  awk -v begin="$wire_begin" -v end="$wire_end" '
    !inside && $0 == begin { inside = 1; held = $0 ORS; next }
    inside { held = held $0 ORS; if ($0 == end) { inside = 0; held = "" } next }
    { print }
    END { printf "%s", held }
  ' "$1"
}

# Write through the existing file, so a symbolic link and its mode stay.
remove_wefti_block() {
  local rc="$1" kept
  kept="$(without_wefti_block "$rc" && printf x)" || return 1
  printf '%s' "${kept%x}" > "$rc"
}

wire_zsh() {
  local root="$1" rc
  rc="$(zshrc_path)"
  mkdir -p "$(dirname "$rc")"
  if has_wefti_block "$rc"; then
    remove_wefti_block "$rc" || return 1
  elif [[ -f "$rc" ]] && grep -qxF "$wire_begin" "$rc"; then
    die "$rc has a wefti block without an end marker. Remove that block, then run the installer again."
  fi
  {
    # Start on a new line if the file does not end with one.
    if [[ -s "$rc" && -n "$(tail -c 1 "$rc")" ]]; then
      printf '\n'
    fi
    printf '%s\n' "$wire_begin"
    printf '# prefix: %s\n' "$root"
    printf 'case ":$PATH:" in\n'
    printf '  *:%s:*) ;;\n' "$(shell_quote "$root/bin")"
    printf '  *) export PATH=%s:"$PATH" ;;\n' "$(shell_quote "$root/bin")"
    printf 'esac\n'
    if [[ -f "$root/share/zsh/site-functions/_wefti" ]]; then
      printf 'fpath=(%s $fpath)\n' "$(shell_quote "$root/share/zsh/site-functions")"
      printf 'if (( $+functions[compdef] )); then\n'
      printf '  autoload -Uz _wefti && compdef _wefti wefti\n'
      printf 'else\n'
      printf '  autoload -Uz compinit && compinit\n'
      printf 'fi\n'
    fi
    printf '%s\n' "$wire_end"
  } >> "$rc" || return 1
  printf '\nAdded the wefti block to %s. Open a new terminal to use it.\n' "$rc"
}

wire_current_shell() {
  local root="$1" file
  case "${SHELL:-}" in
    */zsh|zsh)
      wire_zsh "$root" || die "Installed wefti, but could not update $(zshrc_path)."
      ;;
    */bash|bash)
      printf '\nAdd these lines to ~/.bashrc:\n'
      printf '  export PATH=%s:"$PATH"\n' "$(shell_quote "$root/bin")"
      file="$root/share/bash-completion/completions/wefti"
      if [[ -f "$file" ]]; then
        printf '  source %s\n' "$(shell_quote "$file")"
      fi
      ;;
    */fish|fish)
      printf '\nAdd these lines to ~/.config/fish/config.fish:\n'
      printf '  fish_add_path %s\n' "$(shell_quote "$root/bin")"
      file="$root/share/fish/vendor_completions.d/wefti.fish"
      if [[ -f "$file" ]]; then
        printf '  source %s\n' "$(shell_quote "$file")"
      fi
      ;;
    *)
      printf '\n--wire-shell supports zsh, bash, and fish. It changed no shell file.\n'
      ;;
  esac
}

unwire_zsh() {
  local root="$1" rc
  rc="$(zshrc_path)"
  has_wefti_block "$rc" || return 0
  if ! grep -qxF "# prefix: $root" "$rc"; then
    printf 'Kept the wefti block in %s because it belongs to another prefix.\n' "$rc"
    return 0
  fi
  remove_wefti_block "$rc" || die "Could not remove the wefti block from $rc."
  printf 'Removed the wefti block from %s.\n' "$rc"
}

check_no_symlink_ancestors() {
  local root="${1%/}"
  local rel="$2"
  local cur="$root"
  local part
  local IFS='/'
  for part in $rel; do
    [[ -z "$part" ]] && continue
    cur="$cur/$part"
    if [[ -L "$cur" ]]; then
      die "Refusing to modify through symbolic link directory $cur."
    fi
  done
}

check_under_real_prefix() {
  local real_prefix="$1"
  local target="$2"
  local parent
  parent="$(dirname "$target")"
  [[ -d "$parent" ]] || return 0
  local real_parent
  real_parent="$(cd "$parent" 2>/dev/null && pwd -P)" || die "Could not resolve parent directory $parent."
  if [[ "$real_parent" != "$real_prefix" && "$real_parent" != "$real_prefix/"* ]]; then
    die "Refusing to modify path outside installation prefix ($target -> $real_parent)."
  fi
}

if "$uninstall"; then
  if [[ "$mode" != release || "$alias_cmake" == true || "$force" == true || "$wire_shell" == true ]]; then
    printf 'Use --uninstall with only an optional --prefix.\n' >&2
    exit 2
  fi
  while [[ "$prefix" != "/" ]]; do
    if [[ "$prefix" == */ ]]; then
      prefix="${prefix%/}"
      [[ -z "$prefix" ]] && prefix="/"
    elif [[ "$prefix" == */. ]]; then
      prefix="${prefix%/.}"
      [[ -z "$prefix" ]] && prefix="/"
    else
      break
    fi
  done
  if [[ -L "$prefix" ]]; then
    die "Refusing to uninstall through symbolic link prefix $prefix."
  fi
  real_prefix=""
  if [[ -d "$prefix" ]]; then
    real_prefix="$(cd "$prefix" 2>/dev/null && pwd -P)" || die "Could not resolve prefix $prefix."
  fi
  # Recompute paths using normalized prefix (no trailing slash).
  bin_dir="$prefix/bin"
  data_dir="$prefix/share/cmake-4.5"
  data_marker="$data_dir/.wefti-managed"
  doc_dir="$prefix/share/doc/wefti"
  doc_manifest="$doc_dir/.wefti-manifest"
  extra_share_files=(
    "$prefix/share/man/man1/wefti.1"
    "$prefix/share/man/man1/ccmake.1"
    "$prefix/share/bash-completion/completions/wefti"
    "$prefix/share/zsh/site-functions/_wefti"
    "$prefix/share/fish/vendor_completions.d/wefti.fish"
    "$prefix/share/wefti/completions/wefti.ps1"
  )
  # Pre-flight validate EVERY directory ancestor and manifest target before deleting any file.
  check_no_symlink_ancestors "$prefix" "bin"
  check_no_symlink_ancestors "$prefix" "share"
  check_no_symlink_ancestors "$prefix" "share/cmake-4.5"
  check_no_symlink_ancestors "$prefix" "share/doc"
  check_no_symlink_ancestors "$prefix" "share/doc/wefti"
  check_no_symlink_ancestors "$prefix" "share/doc/wefti/third_party"
  check_no_symlink_ancestors "$prefix" "share/doc/wefti/third_party/licences"
  check_no_symlink_ancestors "$prefix" "share/man/man1"
  check_no_symlink_ancestors "$prefix" "share/bash-completion/completions"
  check_no_symlink_ancestors "$prefix" "share/zsh/site-functions"
  check_no_symlink_ancestors "$prefix" "share/fish/vendor_completions.d"
  check_no_symlink_ancestors "$prefix" "share/wefti/completions"
  if [[ -n "$real_prefix" ]]; then
    check_under_real_prefix "$real_prefix" "$bin_dir/wefti"
    check_under_real_prefix "$real_prefix" "$data_dir"
    check_under_real_prefix "$real_prefix" "$doc_dir"
    for extra in "${extra_share_files[@]}"; do
      check_under_real_prefix "$real_prefix" "$extra"
    done
  fi
  manifest_targets=()
  if [[ -f "$doc_manifest" && ! -L "$doc_manifest" ]]; then
    while IFS= read -r rel || [[ -n "$rel" ]]; do
      [[ -z "$rel" ]] && continue
      case "$rel" in
        /*|..|../*|*/..|*/../*|.) continue ;;
      esac
      rel_dir="$(dirname "$rel")"
      if [[ "$rel_dir" != "." ]]; then
        check_no_symlink_ancestors "$doc_dir" "$rel_dir"
      fi
      target="$doc_dir/$rel"
      if [[ -n "$real_prefix" ]]; then
        check_under_real_prefix "$real_prefix" "$target"
      fi
      manifest_targets+=("$target")
    done < "$doc_manifest"
  fi
  removed=()
  for tool in "${tools[@]}"; do
    if is_wefti_link "$bin_dir/$tool"; then
      rm -f "$bin_dir/$tool"
      removed+=("$bin_dir/$tool")
    fi
  done
  if [[ -f "$bin_dir/wefti" || -L "$bin_dir/wefti" ]]; then
    rm -f "$bin_dir/wefti"
    removed+=("$bin_dir/wefti")
  fi
  if [[ -f "$bin_dir/wefti-lsp" && ! -L "$bin_dir/wefti-lsp" ]] || is_wefti_link "$bin_dir/wefti-lsp"; then
    rm -f "$bin_dir/wefti-lsp"
    removed+=("$bin_dir/wefti-lsp")
  fi
  if [[ -f "$bin_dir/wefti-verify" && ! -L "$bin_dir/wefti-verify" ]]; then
    rm -f "$bin_dir/wefti-verify"
    removed+=("$bin_dir/wefti-verify")
  fi
  if [[ -d "$data_dir" ]]; then
    if [[ -L "$data_dir" || ! -f "$data_marker" || -L "$data_marker" ]]; then
      printf 'Kept %s because it has no wefti ownership marker.\n' "$data_dir"
    elif [[ -e "$bin_dir/cmake" ]] && ! is_wefti_link "$bin_dir/cmake"; then
      printf 'Kept %s because %s is another CMake installation.\n' "$data_dir" "$bin_dir/cmake"
    else
      rm -rf "$data_dir"
      removed+=("$data_dir")
    fi
  fi
  doc_manifest="$doc_dir/.wefti-manifest"
  if [[ -f "$doc_manifest" && ! -L "$doc_manifest" ]]; then
    while IFS= read -r rel || [[ -n "$rel" ]]; do
      [[ -z "$rel" ]] && continue
      case "$rel" in
        /*|..|../*|*/..|*/../*|.) continue ;;
      esac
      target="$doc_dir/$rel"
      if [[ -f "$target" && ! -L "$target" ]]; then
        rm -f "$target"
        removed+=("$target")
        parent="$(dirname "$target")"
        while [[ "$parent" != "$doc_dir" && "$parent" == "$doc_dir/"* ]]; do
          rmdir "$parent" 2>/dev/null || break
          parent="$(dirname "$parent")"
        done
      fi
    done < "$doc_manifest"
    rm -f "$doc_manifest"
  elif [[ -d "$doc_dir" && ! -L "$doc_dir" ]]; then
    for notice in LICENSE-APACHE LICENSE-MIT THIRD_PARTY_NOTICES.md; do
      target="$doc_dir/$notice"
      if [[ -f "$target" && ! -L "$target" ]]; then
        rm -f "$target"
        removed+=("$target")
      fi
    done
  fi
  if [[ -d "$doc_dir" && ! -L "$doc_dir" ]]; then
    rmdir "$doc_dir/third_party/licences" 2>/dev/null || true
    rmdir "$doc_dir/third_party" 2>/dev/null || true
    rmdir "$doc_dir" 2>/dev/null || true
    rmdir "$prefix/share/doc" 2>/dev/null || true
  fi
  for extra in "${extra_share_files[@]}"; do
    if [[ -f "$extra" && ! -L "$extra" ]]; then
      rm -f "$extra"
      removed+=("$extra")
      if [[ "$extra" == "$prefix/share/wefti/completions/wefti.ps1" ]]; then
        rmdir "$prefix/share/wefti/completions" 2>/dev/null || true
        rmdir "$prefix/share/wefti" 2>/dev/null || true
      fi
    fi
  done
  if [[ ${#removed[@]} -eq 0 ]]; then
    printf 'Found no wefti installation in %s.\n' "$prefix"
  else
    printf 'Removed:\n'
    printf '  %s\n' "${removed[@]}"
  fi
  unwire_zsh "$(absolute_prefix "$prefix")"
  case "$(uname -s)" in
    Darwin) cache="$HOME/Library/Caches/wefti" ;;
    *) cache="${XDG_CACHE_HOME:-$HOME/.cache}/wefti" ;;
  esac
  if [[ -d "${WEFTI_CACHE_DIR:-$cache}" ]]; then
    printf 'The probe and fetch cache stays in %s. Delete it to free disk space.\n' "${WEFTI_CACHE_DIR:-$cache}"
  fi
  exit 0
fi

command -v python3 >/dev/null 2>&1 || die 'python3 is required.'

# Find alias collisions before the script downloads or writes anything.
# A partial alias set would run a mix of wefti and another CMake.
if "$alias_cmake"; then
  blocked=()
  for tool in "${tools[@]}"; do
    alias="$bin_dir/$tool"
    if is_wefti_link "$alias" || [[ ! -e "$alias" && ! -L "$alias" ]]; then
      continue
    fi
    if [[ -d "$alias" && ! -L "$alias" ]]; then
      die "$alias is a directory. Remove it, then run the installer again."
    fi
    blocked+=("$alias")
  done
  if [[ ${#blocked[@]} -gt 0 ]] && ! "$force"; then
    printf 'install.sh: These files exist and are not links to wefti:\n' >&2
    printf '  %s\n' "${blocked[@]}" >&2
    printf 'Run again with --force to replace them, or omit --alias-cmake.\n' >&2
    printf 'The installer changed nothing.\n' >&2
    exit 1
  fi
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/wefti-install.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
checksum=""
case "$mode" in
  source)
    root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
    printf 'Build a release archive from %s.\n' "$root"
    "$root/scripts/dist.sh" --out-dir "$work"
    archives=("$work"/*.tar.gz)
    archive="${archives[0]}"
    checksum="$archive.sha256"
    ;;
  archive)
    [[ -f "$archive" ]] || die "$archive does not exist."
    if [[ -f "$archive.sha256" ]]; then
      checksum="$archive.sha256"
    else
      printf 'Warning: %s.sha256 does not exist. The installer cannot verify the SHA-256 checksum of this archive.\n' "$archive" >&2
    fi
    ;;
  release)
    command -v curl >/dev/null 2>&1 || die 'curl is required to download a release.'
    case "$(uname -s):$(uname -m)" in
      Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
      Linux:aarch64|Linux:arm64) target=aarch64-unknown-linux-gnu ;;
      Darwin:arm64) target=aarch64-apple-darwin ;;
      Darwin:x86_64) target=x86_64-apple-darwin ;;
      *) die 'No release archive for this host. Use --from-source in a checkout on Linux or macOS.' ;;
    esac
    releases=https://github.com/wefti/wefti/releases
    suffix="-$target.tar.gz"
    if [[ -n "$version" ]]; then
      downloads="$releases/download/v$version"
      expected="wefti-$version$suffix"
      printf 'Download the checksums of release v%s.\n' "$version"
    else
      downloads="$releases/latest/download"
      expected=""
      printf 'Download the latest release checksums.\n'
    fi
    checksum="$work/SHA256SUMS.txt"
    if ! curl -fsSL --retry 3 --connect-timeout 20 --max-time 600 \
      "$downloads/SHA256SUMS.txt" -o "$checksum"; then
      die "Could not download $downloads/SHA256SUMS.txt. Check the version, or clone the repository and run scripts/install.sh --from-source."
    fi
    name="$(awk -v suffix="$suffix" -v expected="$expected" '
      substr($2, length($2) - length(suffix) + 1) == suffix && (expected == "" || $2 == expected) { print $2 }
    ' "$checksum")"
    if [[ ! "$name" =~ ^wefti-[0-9]+\.[0-9]+\.[0-9]+([-+][A-Za-z0-9.+-]+)?-${target}\.tar\.gz$ ]]; then
      if [[ -n "$version" ]]; then
        die "Release v$version has no archive for $target."
      fi
      die "No unique release archive for $target."
    fi
    archive="$work/$name"
    printf 'Download %s.\n' "$name"
    curl -fSL --retry 3 --connect-timeout 20 --max-time 600 --progress-bar \
      "$downloads/$name" -o "$archive"
    ;;
esac

python3 - "$archive" "$checksum" "$prefix" "$alias_cmake" "$force" <<'PY'
from __future__ import annotations

import hashlib
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

archive, checksum, prefix, aliases, force = sys.argv[1:]
archive, prefix = Path(archive), Path(prefix)
tools = ("cmake", "ctest", "cpack", "ccmake")
data_dir = Path("share/cmake-4.5")
data_marker = Path(".wefti-managed")
doc_dir = Path("share/doc/wefti")
doc_files = (
    Path("LICENSE-APACHE"),
    Path("LICENSE-MIT"),
    Path("THIRD_PARTY_NOTICES.md"),
)
licences_dir = Path("third_party/licences")
wefti_rel = Path("bin/wefti")
lsp_rel = Path("bin/wefti-lsp")
verify_rel = Path("bin/wefti-verify")
binaries = (wefti_rel, lsp_rel, verify_rel)
extra_share_files = (
    Path("share/man/man1/wefti.1"),
    Path("share/man/man1/ccmake.1"),
    Path("share/bash-completion/completions/wefti"),
    Path("share/zsh/site-functions/_wefti"),
    Path("share/fish/vendor_completions.d/wefti.fish"),
    Path("share/wefti/completions/wefti.ps1"),
)

try:
    if checksum:
        lines = Path(checksum).read_text(encoding="ascii").splitlines()
        expected = [fields[0] for line in lines if len(fields := line.split(maxsplit=1)) == 2
                    and fields[1].lstrip("*") == archive.name]
        if expected != [hashlib.sha256(archive.read_bytes()).hexdigest()]:
            release = re.fullmatch(
                r"wefti-(\d+\.\d+\.\d+(?:[-+][A-Za-z0-9.+-]+)?)-"
                r"(?:x86_64|aarch64)-(?:apple-darwin|unknown-linux-gnu)\.tar\.gz",
                archive.name,
            )
            label = f"release v{release[1]}, archive {archive.name}" if release else f"archive {archive.name}"
            raise ValueError(f"SHA-256 mismatch for {label}.")
        print(f"Verified the SHA-256 checksum of {archive.name}.")

    prefix.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=prefix, prefix=".wefti-install-") as temporary:
        work = Path(temporary)
        top = None
        with tarfile.open(archive, "r:gz") as tar:
            for member in tar:
                path = PurePosixPath(member.name)
                if path.is_absolute() or ".." in path.parts or not path.parts:
                    raise ValueError(f"Invalid archive path {member.name!r}.")
                if top is None:
                    top = path.parts[0]
                if path.parts[0] != top:
                    raise ValueError("The archive must have one top-level directory.")
                relative = Path(*path.parts[1:])
                if relative in binaries:
                    output = work / relative
                    if member.isfile():
                        output.parent.mkdir(parents=True, exist_ok=True)
                        with tar.extractfile(member) as source, output.open("xb") as destination:
                            shutil.copyfileobj(source, destination)
                        output.chmod(0o755 if member.mode & 0o111 else 0o644)
                    elif relative == lsp_rel and member.issym():
                        link = PurePosixPath(member.linkname)
                        if (
                            not member.linkname
                            or member.linkname.endswith("/")
                            or link.is_absolute()
                            or ".." in link.parts
                            or link.parts != ("wefti",)
                        ):
                            raise ValueError(f"Invalid symlink target {member.linkname!r} for {member.name!r}.")
                        output.parent.mkdir(parents=True, exist_ok=True)
                        output.symlink_to("wefti")
                    else:
                        raise ValueError(f"Invalid archive entry {member.name!r}.")
                elif relative.is_relative_to(data_dir):
                    output = work / relative
                    if member.isdir():
                        output.mkdir(parents=True, exist_ok=True)
                    elif member.isfile():
                        output.parent.mkdir(parents=True, exist_ok=True)
                        with tar.extractfile(member) as source, output.open("xb") as destination:
                            shutil.copyfileobj(source, destination)
                        output.chmod(0o755 if member.mode & 0o111 else 0o644)
                    else:
                        raise ValueError(f"Invalid archive entry {member.name!r}.")
                elif relative in extra_share_files:
                    if not member.isfile():
                        raise ValueError(f"Invalid archive entry {member.name!r}.")
                    output = work / relative
                    output.parent.mkdir(parents=True, exist_ok=True)
                    with tar.extractfile(member) as source, output.open("xb") as destination:
                        shutil.copyfileobj(source, destination)
                    output.chmod(0o644)
                elif relative in doc_files:
                    if not member.isfile():
                        raise ValueError(f"Invalid archive entry {member.name!r}.")
                    output = work / doc_dir / relative
                    output.parent.mkdir(parents=True, exist_ok=True)
                    with tar.extractfile(member) as source, output.open("xb") as destination:
                        shutil.copyfileobj(source, destination)
                    output.chmod(0o644)
                elif relative.is_relative_to(licences_dir):
                    output = work / doc_dir / relative
                    if member.isdir():
                        output.mkdir(parents=True, exist_ok=True)
                    elif member.isfile():
                        output.parent.mkdir(parents=True, exist_ok=True)
                        with tar.extractfile(member) as source, output.open("xb") as destination:
                            shutil.copyfileobj(source, destination)
                        output.chmod(0o644)
                    else:
                        raise ValueError(f"Invalid archive entry {member.name!r}.")

        staged_bin = work / wefti_rel
        if staged_bin.is_symlink() or not staged_bin.is_file():
            raise ValueError("Missing bin/wefti in the archive.")
        staged_bin.chmod(0o755)
        staged_lsp = work / lsp_rel
        staged_lsp_is_link = staged_lsp.is_symlink()
        staged_lsp_is_file = staged_lsp.is_file() and not staged_lsp_is_link
        if staged_lsp_is_file:
            staged_lsp.chmod(0o755)
        staged_verify = work / verify_rel
        staged_verify_is_file = staged_verify.is_file() and not staged_verify.is_symlink()
        if staged_verify_is_file:
            staged_verify.chmod(0o755)
        for required in ("Modules/CMake.cmake", "Templates/CPackConfig.cmake.in"):
            if not (work / data_dir / required).is_file():
                raise ValueError(f"Missing {required} in the archive.")
        marker_lines = ["Managed by wefti."]
        if staged_verify_is_file:
            staged_verify_sha256 = hashlib.sha256(staged_verify.read_bytes()).hexdigest()
            marker_lines.append(f"verify_sha256={staged_verify_sha256}")
        (work / data_dir / data_marker).write_text(
            "\n".join(marker_lines) + "\n", encoding="ascii"
        )

        def read_recorded_verify_sha256(marker_path: Path) -> str | None:
            if not (marker_path.is_file() and not marker_path.is_symlink()):
                return None
            for raw_line in marker_path.read_text(encoding="utf-8", errors="replace").splitlines():
                stripped = raw_line.strip()
                if stripped.startswith("verify_sha256="):
                    digest = stripped.split("=", 1)[1].strip().lower()
                    if re.fullmatch(r"[0-9a-f]{64}", digest):
                        return digest
            return None

        def version_token(lines: list[str], prefix_name: str) -> str | None:
            want = f"{prefix_name.lower()} "
            for raw_line in lines:
                stripped = raw_line.strip()
                if stripped.lower().startswith(want):
                    token = stripped.split(None, 1)[1].strip()
                    if token:
                        return token
            return None

        staged_bin_out = subprocess.run(
            [staged_bin, "--version"],
            check=True,
            stdout=subprocess.PIPE,
            text=True,
            timeout=30,
        ).stdout.splitlines()
        staged_wefti_ver = version_token(staged_bin_out, "wefti")
        if staged_verify_is_file:
            if not staged_wefti_ver:
                raise ValueError("Staged wefti --version did not report a version.")
            staged_verify_out = subprocess.run(
                [staged_verify, "--version"],
                check=True,
                stdout=subprocess.PIPE,
                text=True,
                timeout=30,
            ).stdout.splitlines()
            staged_verify_ver = version_token(staged_verify_out, "wefti-verify")
            if not staged_verify_ver:
                raise ValueError("Staged wefti-verify --version did not report a version.")
            if staged_verify_ver != staged_wefti_ver:
                raise ValueError(
                    f"Staged wefti-verify version ({staged_verify_ver}) does not match wefti version ({staged_wefti_ver})."
                )

        staged_extras = [rel for rel in extra_share_files if (work / rel).is_file()]
        staged_doc = work / doc_dir
        staged_doc_files = (
            sorted(path.relative_to(staged_doc) for path in staged_doc.rglob("*") if path.is_file())
            if staged_doc.is_dir()
            else []
        )
        has_docs = bool(staged_doc_files)
        installed_doc = prefix / doc_dir
        doc_manifest_rel = Path(".wefti-manifest")
        doc_manifest_path = installed_doc / doc_manifest_rel
        bin_dir = prefix / "bin"
        installed_data = prefix / data_dir

        def check_ancestor_dirs(target_path: Path, *, reject_symlinks_under: Path | None = None) -> None:
            ancestors: list[Path] = []
            cur = target_path.parent
            while cur != prefix and cur != cur.parent:
                ancestors.append(cur)
                cur = cur.parent
            for directory in reversed(ancestors):
                if not os.path.lexists(directory):
                    continue
                if (
                    reject_symlinks_under is not None
                    and directory.is_relative_to(reject_symlinks_under)
                    and directory.is_symlink()
                ):
                    raise ValueError(
                        f"{directory} is a symlink. Remove it, then run the installer again."
                    )
                if not directory.is_dir():
                    raise ValueError(
                        f"{directory} exists and is not a directory. Remove it, then run the installer again."
                    )

        check_ancestor_dirs(bin_dir / "wefti")
        check_ancestor_dirs(installed_data)
        marker = installed_data / data_marker
        if os.path.lexists(installed_data) and force != "true":
            if installed_data.is_symlink() or not marker.is_file() or marker.is_symlink():
                raise ValueError(
                    f"{installed_data} has no wefti ownership marker. Another CMake installation may own it. "
                    "Use --prefix <separate-dir> or --force to replace the data."
                )
        for target_name, present in (
            ("wefti", True),
            ("wefti-lsp", staged_lsp_is_link or staged_lsp_is_file),
            ("wefti-verify", staged_verify_is_file),
        ):
            if present:
                target_path = bin_dir / target_name
                if target_path.is_dir() and not target_path.is_symlink():
                    raise ValueError(f"{target_path} is a directory. Remove it, then run the installer again.")
        if aliases == "true":
            for tool in tools:
                alias = bin_dir / tool
                if not (alias.is_symlink() and os.readlink(alias) == "wefti"):
                    if os.path.lexists(alias) and (force != "true" or (alias.is_dir() and not alias.is_symlink())):
                        raise ValueError(f"{alias} exists. Run again with --force to replace it.")
        for rel in staged_extras:
            target_path = prefix / rel
            check_ancestor_dirs(target_path)
            if target_path.is_dir() and not target_path.is_symlink():
                raise ValueError(f"{target_path} is a directory. Remove it, then run the installer again.")
        if has_docs:
            check_ancestor_dirs(doc_manifest_path, reject_symlinks_under=installed_doc)
            if os.path.lexists(doc_manifest_path) and (
                doc_manifest_path.is_dir() or doc_manifest_path.is_symlink()
            ):
                raise ValueError(
                    f"{doc_manifest_path} is a directory or symlink. Remove it, then run the installer again."
                )
            for rel in staged_doc_files:
                target_path = installed_doc / rel
                check_ancestor_dirs(target_path, reject_symlinks_under=installed_doc)
                if os.path.lexists(target_path) and (target_path.is_dir() or target_path.is_symlink()):
                    raise ValueError(
                        f"{target_path} is a directory or symlink. Remove it, then run the installer again."
                    )

        rollback_dir = work / "rollback"
        rollback_dir.mkdir()
        backups: list[tuple[Path, Path | None]] = []
        created_dirs: list[Path] = []

        def ensure_dir(directory: Path) -> None:
            missing: list[Path] = []
            cur = directory
            while cur != prefix and cur != cur.parent and not cur.exists():
                missing.append(cur)
                cur = cur.parent
            for path in reversed(missing):
                path.mkdir()
                created_dirs.append(path)

        def record_and_backup(destination: Path) -> None:
            if os.path.lexists(destination):
                saved = rollback_dir / str(len(backups))
                destination.replace(saved)
                backups.append((destination, saved))
            else:
                backups.append((destination, None))

        def read_doc_manifest(path: Path) -> list[Path]:
            if not (path.is_file() and not path.is_symlink()):
                return []
            owned: list[Path] = []
            for raw_line in path.read_text(encoding="utf-8", errors="replace").splitlines():
                line = raw_line.strip()
                if not line:
                    continue
                posix = PurePosixPath(line)
                if posix.is_absolute() or ".." in posix.parts or "." in posix.parts or not posix.parts:
                    continue
                owned.append(Path(*posix.parts))
            return owned

        had_prior_wefti = (
            os.path.lexists(bin_dir / "wefti")
            or (installed_data / data_marker).is_file()
        )
        prior_verify_sha256 = read_recorded_verify_sha256(installed_data / data_marker)
        installed: list[object] = []
        removed_stale_verify = False
        try:
            ensure_dir(bin_dir)
            ensure_dir(installed_data.parent)
            record_and_backup(installed_data)
            (work / data_dir).replace(installed_data)

            record_and_backup(bin_dir / "wefti")
            staged_bin.replace(bin_dir / "wefti")
            installed.append(bin_dir / "wefti")

            if staged_lsp_is_link:
                record_and_backup(bin_dir / "wefti-lsp")
                staged_lsp.replace(bin_dir / "wefti-lsp")
                installed.append(f"{bin_dir / 'wefti-lsp'} -> wefti")
            elif staged_lsp_is_file:
                record_and_backup(bin_dir / "wefti-lsp")
                staged_lsp.replace(bin_dir / "wefti-lsp")
                installed.append(bin_dir / "wefti-lsp")

            if staged_verify_is_file:
                record_and_backup(bin_dir / "wefti-verify")
                staged_verify.replace(bin_dir / "wefti-verify")
                installed.append(bin_dir / "wefti-verify")
            elif had_prior_wefti and prior_verify_sha256 is not None:
                old_verify = bin_dir / "wefti-verify"
                if (
                    old_verify.is_file()
                    and not old_verify.is_symlink()
                    and hashlib.sha256(old_verify.read_bytes()).hexdigest() == prior_verify_sha256
                ):
                    record_and_backup(old_verify)
                    removed_stale_verify = True

            if aliases == "true":
                for tool in tools:
                    alias = bin_dir / tool
                    if not (alias.is_symlink() and os.readlink(alias) == "wefti"):
                        record_and_backup(alias)
                        new_alias = work / tool
                        new_alias.symlink_to("wefti")
                        new_alias.replace(alias)
                    installed.append(f"{alias} -> wefti")
            installed.append(installed_data)

            if has_docs:
                previously_owned = read_doc_manifest(doc_manifest_path)
                new_doc_set = {rel.as_posix() for rel in staged_doc_files}
                ensure_dir(installed_doc)
                for rel in staged_doc_files:
                    destination = installed_doc / rel
                    ensure_dir(destination.parent)
                    record_and_backup(destination)
                    (staged_doc / rel).replace(destination)
                    installed.append(destination)
                for old_rel in previously_owned:
                    if old_rel.as_posix() in new_doc_set:
                        continue
                    old_path = installed_doc / old_rel
                    if old_path.is_file() and not old_path.is_symlink():
                        record_and_backup(old_path)
                        parent = old_path.parent
                        while parent != installed_doc and parent.is_relative_to(installed_doc):
                            try:
                                parent.rmdir()
                            except OSError:
                                break
                            parent = parent.parent
                staged_manifest = work / "new-doc-manifest"
                staged_manifest.write_text(
                    "\n".join(sorted(new_doc_set)) + "\n",
                    encoding="utf-8",
                )
                staged_manifest.chmod(0o644)
                record_and_backup(doc_manifest_path)
                staged_manifest.replace(doc_manifest_path)

            for rel in staged_extras:
                destination = prefix / rel
                ensure_dir(destination.parent)
                record_and_backup(destination)
                (work / rel).replace(destination)
                installed.append(destination)

            version = subprocess.run([bin_dir.resolve() / "wefti", "--version"], check=True, timeout=30,
                                     stdout=subprocess.PIPE, text=True).stdout.splitlines()
            installed_wefti_ver = version_token(version, "wefti")
            if staged_verify_is_file:
                if not installed_wefti_ver:
                    raise ValueError("Installed wefti --version did not report a version.")
                verify_out = subprocess.run(
                    [bin_dir.resolve() / "wefti-verify", "--version"],
                    check=True,
                    timeout=30,
                    stdout=subprocess.PIPE,
                    text=True,
                ).stdout.splitlines()
                installed_verify_ver = version_token(verify_out, "wefti-verify")
                if not installed_verify_ver:
                    raise ValueError("Installed wefti-verify --version did not report a version.")
                if installed_verify_ver != installed_wefti_ver:
                    raise ValueError(
                        f"Installed wefti-verify version ({installed_verify_ver}) does not match wefti version ({installed_wefti_ver})."
                    )
        except Exception:
            for destination, saved in reversed(backups):
                if os.path.lexists(destination):
                    if destination.is_dir() and not destination.is_symlink():
                        shutil.rmtree(destination)
                    else:
                        destination.unlink()
                if saved is not None and os.path.lexists(saved):
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    saved.replace(destination)
            for directory in reversed(created_dirs):
                try:
                    directory.rmdir()
                except OSError:
                    pass
            raise

        name = next((line for line in version if line.lower().startswith("wefti ")), "wefti")
        print(f"Installed {name.lower()} into {prefix}:")
        for item in installed:
            print(f"  {item}")
        if removed_stale_verify:
            print(f"Removed previous {bin_dir / 'wefti-verify'} because this archive omits wefti-verify.")
except (OSError, ValueError, tarfile.TarError, subprocess.SubprocessError) as error:
    sys.exit(f"Install failed. {error}")
PY

bin_real="$(cd "$bin_dir" && pwd -P)"
on_path=false
IFS=: read -r -a path_entries <<< "${PATH:-}"
for entry in ${path_entries[@]+"${path_entries[@]}"}; do
  if [[ -n "$entry" && -d "$entry" && "$(cd "$entry" && pwd -P)" == "$bin_real" ]]; then
    on_path=true
    break
  fi
done
if "$wire_shell"; then
  wire_current_shell "$(absolute_prefix "$prefix")"
fi
if ! "$on_path"; then
  if ! "$wire_shell"; then
    printf '\n%s is not on PATH. Add this line to your shell profile (for example ~/.bashrc or ~/.zshrc):\n' "$bin_dir"
    printf '  export PATH="%s:$PATH"\n' "$bin_dir"
  fi
elif "$alias_cmake"; then
  first="$(command -v cmake || true)"
  if [[ -n "$first" && "$(cd "$(dirname "$first")" && pwd -P)" != "$bin_real" ]]; then
    printf '\n%s comes before %s on PATH. Put %s first to use wefti as cmake.\n' "$first" "$bin_dir/cmake" "$bin_dir"
  fi
fi

printf 'Run wefti --version to check the installation.\n'

#!/usr/bin/env bash
# wefti local environment: build limits and CMake 4.5.1 oracle paths.
# Source this file before you run cargo, tests, or the differential oracle scripts:
#   source env/env.sh

_WEFTI_ENV_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" && pwd)"
export WEFTI_ROOT="$(cd "$_WEFTI_ENV_DIR/.." && pwd)"

# Find the oracle directory. A git worktree has an empty local env/oracle.
# In that case, use env/oracle of the main checkout. The main checkout is the
# parent directory of the shared git directory (git rev-parse --git-common-dir).
_WEFTI_ORACLE_DIR="$WEFTI_ROOT/env/oracle"
if [[ ! -d "$_WEFTI_ORACLE_DIR/bin" ]] && command -v git >/dev/null 2>&1; then
  _WEFTI_COMMON_DIR="$(git -C "$WEFTI_ROOT" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)"
  if [[ -n "$_WEFTI_COMMON_DIR" && -d "$(dirname "$_WEFTI_COMMON_DIR")/env/oracle/bin" ]]; then
    _WEFTI_ORACLE_DIR="$(cd "$(dirname "$_WEFTI_COMMON_DIR")/env/oracle" && pwd)"
  fi
  unset _WEFTI_COMMON_DIR
fi
export WEFTI_ORACLE_DIR="$_WEFTI_ORACLE_DIR"
unset _WEFTI_ORACLE_DIR

# Put the pinned local tools (ninja), Rust, and Homebrew (if present) on PATH.
if [[ -d /opt/homebrew/bin ]]; then
  export PATH="/opt/homebrew/bin:$PATH"
fi
export PATH="$WEFTI_ORACLE_DIR/bin:$HOME/.cargo/bin:$PATH"

# Default concurrency limits. They keep memory use low on small machines.
# Set larger values before you source this file to build faster.
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-3}"
export COPYFILE_DISABLE=1

# Pinned CMake 4.5.1 oracle paths. scripts/fetch-oracle.sh uses the same layout.
_WEFTI_ORACLE_EXE=""
case "$(uname -s):$(uname -m)" in
  Linux:x86_64) _WEFTI_ORACLE_PLATFORM=linux-x86_64 ;;
  Linux:aarch64|Linux:arm64) _WEFTI_ORACLE_PLATFORM=linux-aarch64 ;;
  MINGW*:aarch64|MSYS*:aarch64) _WEFTI_ORACLE_PLATFORM=windows-arm64; _WEFTI_ORACLE_EXE=.exe ;;
  MINGW*|MSYS*) _WEFTI_ORACLE_PLATFORM=windows-x86_64; _WEFTI_ORACLE_EXE=.exe ;;
  *) _WEFTI_ORACLE_PLATFORM=macos-universal ;;
esac
export WEFTI_ORACLE_ROOT="$WEFTI_ORACLE_DIR/cmake-4.5.1-$_WEFTI_ORACLE_PLATFORM"
if [[ "$_WEFTI_ORACLE_PLATFORM" == macos-universal ]]; then
  WEFTI_ORACLE_ROOT="$WEFTI_ORACLE_ROOT/CMake.app/Contents"
fi
export WEFTI_ORACLE_BIN_DIR="$WEFTI_ORACLE_ROOT/bin"
export WEFTI_ORACLE_CMAKE="$WEFTI_ORACLE_BIN_DIR/cmake$_WEFTI_ORACLE_EXE"
export WEFTI_ORACLE_CTEST="$WEFTI_ORACLE_BIN_DIR/ctest$_WEFTI_ORACLE_EXE"
export WEFTI_ORACLE_CPACK="$WEFTI_ORACLE_BIN_DIR/cpack$_WEFTI_ORACLE_EXE"
export WEFTI_ORACLE_SRC="$WEFTI_ORACLE_DIR/cmake-4.5.1"
export WEFTI_ORACLE_RUNCMAKE_DIR="$WEFTI_ORACLE_SRC/Tests/RunCMake"
unset _WEFTI_ORACLE_PLATFORM _WEFTI_ORACLE_EXE

# Vendored CMake 4.5.1 Modules/ and Templates/ root
export WEFTI_VENDORED_DATA_ROOT="$WEFTI_ROOT/modules/cmake-4.5"

unset _WEFTI_ENV_DIR

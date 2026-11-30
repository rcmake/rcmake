#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [[ -f "$ROOT/env/env.sh" ]]; then
  # shellcheck disable=SC1091
  source "$ROOT/env/env.sh"
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in /*) ;; *) TARGET_DIR="$ROOT/$TARGET_DIR" ;; esac
PROFILE="${WEFTI_STAGE_PROFILE:-debug}"
if [[ "$PROFILE" == "release" ]]; then
  cargo build --locked --release --bin wefti --target-dir "$TARGET_DIR"
  BIN_SRC="$TARGET_DIR/release/wefti"
else
  cargo build --locked --bin wefti --target-dir "$TARGET_DIR"
  BIN_SRC="$TARGET_DIR/debug/wefti"
fi

STAGE="$ROOT/target/stage"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/share/cmake-4.5"

cp "$BIN_SRC" "$STAGE/bin/wefti"
ln -sf wefti "$STAGE/bin/cmake"
ln -sf wefti "$STAGE/bin/ctest"
ln -sf wefti "$STAGE/bin/cpack"
ln -sf wefti "$STAGE/bin/ccmake"
ln -sf wefti "$STAGE/bin/wefti-lsp"

# Make the bundled CMake data available under CMAKE_ROOT.
ln -s "$ROOT/modules/cmake-4.5/Modules" "$STAGE/share/cmake-4.5/Modules"
ln -s "$ROOT/modules/cmake-4.5/Templates" "$STAGE/share/cmake-4.5/Templates"
ln -s "$ROOT/modules/cmake-4.5/Help" "$STAGE/share/cmake-4.5/Help"

echo "Staged wefti at $STAGE/bin/{wefti,cmake,ctest,cpack,ccmake,wefti-lsp} with share/cmake-4.5"

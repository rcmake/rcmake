#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0

set -eo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
source env/env.sh
set -u
export CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS=2
export RUST_TEST_THREADS=3
export SOURCE_DATE_EPOCH=0

root="$(pwd -P)"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
rustup_home="${RUSTUP_HOME:-$HOME/.rustup}"
remap_flags=(
    "--remap-path-prefix=$root=/wefti"
    "--remap-path-prefix=$cargo_home=/cargo"
    "--remap-path-prefix=$rustup_home=/rustup"
)
if [[ -n "${HOME:-}" ]]; then
    remap_flags+=("--remap-path-prefix=$HOME=/home")
fi
export RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }${remap_flags[*]}"

wasm_size_overrides=()
for pkg in bstr hashbrown indexmap memchr sha2 wefti-base wefti-commands wefti-eval wefti-expr wefti-gen-common wefti-gen-ninja wefti-genex wefti-host wefti-json wefti-model wefti-regex wefti-resolve wefti-store wefti-syntax; do
    wasm_size_overrides+=(--config "profile.wasm-release.package.${pkg}.opt-level=\"z\"")
done

cargo build --locked "${wasm_size_overrides[@]}" -p wefti-wasm --target wasm32-wasip1 --profile wasm-release --no-default-features
target_dir="${CARGO_TARGET_DIR:-target}"
binary="$target_dir/wasm32-wasip1/wasm-release/wefti-wasm.wasm"
artifact=site/wasm/wefti_wasm.wasm
if command -v wasm-opt >/dev/null 2>&1; then
    optimized="$target_dir/wasm32-wasip1/wasm-release/wefti-wasm.opt.wasm"
    wasm-opt -Oz --strip-debug \
        --enable-bulk-memory --enable-bulk-memory-opt \
        --enable-nontrapping-float-to-int --enable-sign-ext \
        --enable-multivalue --enable-mutable-globals --enable-reference-types \
        "$binary" -o "$optimized"
    binary="$optimized"
fi
raw_bytes=$(wc -c < "$binary")
gzip_bytes=$(gzip -n -9 -c "$binary" | wc -c)
printf 'WebAssembly size\n%u bytes raw\n%u bytes gzipped\n' "$raw_bytes" "$gzip_bytes"
if (( raw_bytes > 7 * 1024 * 1024 / 2 )); then
    printf '%s\n' 'The WebAssembly file exceeds 3.5 MiB. Use --browser to check instantiation in Chromium.'
fi

install -m 0644 "$binary" "$artifact"
node --experimental-default-type=module crates/wefti-wasm/tests/wasm.mjs "$@"

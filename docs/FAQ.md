# wefti FAQ

Direct answers on CMake 4.5.1 parity, native developer tooling, caching, installation, and limits in `wefti` 0.3.0.

## Contents

- [Is wefti a drop-in replacement for CMake 4.5.1 in Rust?](#is-wefti-a-drop-in-replacement-for-cmake-451-in-rust)
- [What is the difference between compatibility mode and native mode?](#what-is-the-difference-between-compatibility-mode-and-native-mode)
- [Which generators, languages, and CMake 4.5.1 interfaces are supported?](#which-generators-languages-and-cmake-451-interfaces-are-supported)
- [Does wefti work with vcpkg, Conan, find_package, and FetchContent?](#does-wefti-work-with-vcpkg-conan-find_package-and-fetchcontent)
- [How do the probe cache, portable archives, and drift checks work?](#how-do-the-probe-cache-portable-archives-and-drift-checks-work)
- [How does incremental configure replay work?](#how-does-incremental-configure-replay-work)
- [What native developer tools does wefti include?](#what-native-developer-tools-does-wefti-include)
- [Does wefti include a language server, editor extensions, WebAssembly build, and Rust API?](#does-wefti-include-a-language-server-editor-extensions-webassembly-build-and-rust-api)
- [Does wefti use unsafe Rust or copied CMake C++ code, and what is the licence?](#does-wefti-use-unsafe-rust-or-copied-cmake-c-code-and-what-is-the-licence)
- [How do I install wefti and alias cmake, ctest, cpack, and ccmake?](#how-do-i-install-wefti-and-alias-cmake-ctest-cpack-and-ccmake)
- [How do I upgrade from 0.2.x?](#how-do-i-upgrade-from-02x)
- [What is intentionally different or not implemented in wefti?](#what-is-intentionally-different-or-not-implemented-in-wefti)
- [How do I check parity on my project or report a bug?](#how-do-i-check-parity-on-my-project-or-report-a-bug)

## Is wefti a drop-in replacement for CMake 4.5.1 in Rust?

Yes. `wefti` (pronounced **WEF-tee**, `/ˈwɛfti/`) is an independent reimplementation of CMake 4.5.1 in safe Rust with no copied or translated CMake C++ code, and the core engine never calls an upstream `cmake` binary at runtime. On Unix, one multi-call binary provides `cmake`, `ccmake`, `ctest`, `cpack`, and `wefti-lsp` through symbolic links that select the tool from `argv[0]`, while Windows packages ship one `wefti.exe` engine beside tiny safe-Rust launcher shims for `cmake.exe`, `ctest.exe`, `cpack.exe`, `ccmake.exe`, and `wefti-lsp.exe`. The isolated sibling binary `wefti-verify` runs explicit side-by-side comparisons when you invoke `wefti verify`.

`wefti` reads existing `CMakeLists.txt` files, Presets v13 (`CMakePresets.json` and `CMakeUserPresets.json`), and `CMakeCache.txt`, then writes compatible build trees. `wefti` is not affiliated with Kitware, and CMake is a trademark of Kitware, Inc.

## What is the difference between compatibility mode and native mode?

`wefti` chooses its mode from `argv[0]`.

- **Compatibility mode (`cmake`, `ccmake`, `ctest`, `cpack`, or `WEFTI_ORACLE_MODE=1`).** Flags, output, diagnostics, and exit codes match CMake 4.5.1, subject to the [documented limits](#what-is-intentionally-different-or-not-implemented-in-wefti). Native subcommands and flags are rejected, and no native metadata files are written.
- **Native mode (`wefti`).** Enables the persistent probe cache, parallel probes, sound incremental replay, the Ninja generation skip, drift checks, multi-config `compile_commands.json` export, `explain`, `diff-config`, `unused`, `graph`, `fmt`, `lint`, `verify`, `doctor`, `cache`, `--profile`, `--diagnostics=rich`, `--hermetic`, and `--fetch-lock`. Build-time regenerations of a native build directory preserve native mode automatically.

## Which generators, languages, and CMake 4.5.1 interfaces are supported?

- **Generators.** `Ninja` and `Ninja Multi-Config` on macOS, Linux, and Windows, `Unix Makefiles` on macOS and Linux, `NMake Makefiles` on Windows, `Xcode` on macOS, and `Visual Studio 17 2022` and `Visual Studio 18 2026` on Windows.
- **Languages.** C (C90 to C23), C++ (including C++20 and C++23 named modules with `CXX_MODULES` and Ninja `dyndep`), Objective-C, Objective-C++, Fortran with `.mod` scanning, CUDA (NVCC and Clang, separable compilation, device linking), HIP (AMD ROCm, SPIR-V, and NVIDIA), Swift (`CMP0157` split compilation, `CMP0195`, `CMP0215`, `CMP0216`), `ASM`, `ASM_MASM`, `ASM_NASM`, Windows `RC`, and Qt `AUTOMOC`, `AUTOUIC`, and `AUTORCC`.
- **Command-line tools.** `cmake` (configure, generate, `-P`, `-E`, `--build`, `--install`, `--workflow`, `--find-package`, `--preset`, `--sarif-output`, and `--debugger` Debug Adapter Protocol server over Unix sockets or Windows named pipes), `ccmake` (terminal cache editor on macOS, Linux, and Windows), `ctest` (parallel runs, GNU make jobserver, fixtures, resources, labels, repeat modes, JUnit and dashboard XML, `-S` scripts), and `cpack` (archive formats `TGZ`, `TXZ`, `TZST`, `TBZ2`, `TZ`, `TAR`, `STGZ`, `ZIP`, `7Z`, Linux `DEB` and `RPM`, `External`, macOS `Bundle`, `DragNDrop`, and `productbuild`, Windows `WIX` v3 and v4, and cross-platform `NSIS`, `NSIS64`, and `IFW`).
- **Interfaces.** Policies `CMP0000` to `CMP0226` (`CMP0000` to `CMP0065` always NEW, 161 active policies from `CMP0066` to `CMP0226`), Presets v13, File API (`codemodel` v2.12, `cache` v2, `toolchains` v1, `cmakeFiles` v1, `configureLog` v1), CPS 0.15.0, SPDX 3.0.1 SBOM, Instrumentation API v1, `cmake_diagnostic()` with SARIF 2.1.0, and `compile_commands.json`.

## Does wefti work with vcpkg, Conan, find_package, and FetchContent?

Yes. `wefti` bundles CMake 4.5.1 `Modules/`, `Templates/`, and rendered `Help/` under `share/cmake-4.5` and runs `vcpkg` toolchain files, Conan (`CMakeToolchain` and `CMakeDeps`), `find_package()`, and `FetchContent` directly. Sound incremental replay also stays active with `vcpkg` toolchains and Conan configure presets by running setup hooks live and validating setup checkpoints.

## How do the probe cache, portable archives, and drift checks work?

In native mode, `wefti` stores verified compiler checks (`try_compile`, `check_include_file`, `check_symbol_exists`) in a shared content-addressed cache under `JournalHost`. Before reusing an entry, it checks the SHA-256 digest of every recorded input file, including the compiler executable, clang `.cfg` files, and GCC `specs`. By default it runs up to `min(16, logical CPUs)` literal compile probes concurrently (`WEFTI_PROBE_JOBS`, capped by available memory and up to 32; never `try_run` or `execute_process`). Set `WEFTI_PROBE_CACHE=verify` in CI to check hits against fresh probes, or configure an optional HTTPS or S3 remote cache via `WEFTI_CACHE_REMOTE`.

To share probes across CI runners without a remote server, run `wefti cache export probes.tar.gz` and import on downstream jobs with `wefti cache import probes.tar.gz --sha256 <digest>` (trusted archives publish live, while imports without `--sha256` stage as untrusted candidates that never trigger hits). To detect stale `CMakeCache.txt` drift when compilers, toolchain files, launchers, or `CMAKE_PREFIX_PATH` change, native configures automatically warn on drift and `wefti doctor -B <build>` reports drift offline without running compilers. See [CACHING.md](CACHING.md) for full details.

## How does incremental configure replay work?

On a warm native reconfigure, `wefti` re-executes edited directory regions and replays unchanged subtrees from `CMakeFiles/wefti/configure.v1.bin` whenever entry context and recorded inputs match. Starting in `0.2.0`, toolchain files (`vcpkg`), configure presets, `-C` initial cache scripts, and `PreLoad.cmake` no longer disable replay globally. Instead, setup spans run live on every configure and hash observable interpreter state into setup checkpoints so any setup change disables replay hits safely.

Replay turns off for the invocation when `--fresh`, `--debugger`, `--trace*`, `--profile`, `--hermetic`, `WEFTI_PROBE_CACHE=verify`, `WEFTI_NO_INCREMENTAL=1`, or debug flags are active, or when `WEFTI_REPLAY_SETUP=0` is set with setup hooks. See [ENV_VARS.md](ENV_VARS.md#incremental-replay).

With the `Ninja` and `Ninja Multi-Config` generators, a warm configure can also skip the generation step when no generation input changed. The skip first occurs on the third configure of a new build tree. Set `WEFTI_SKIP_GENERATION=0` to always run the full generation. See [CACHING.md](CACHING.md#ninja-generation-skip).

## What native developer tools does wefti include?

See [TOOLING.md](TOOLING.md) for examples and every flag.

- **`wefti explain`.** Traces target flags (`--flag`), definitions (`--define`), includes (`--include`), dependency paths (`--dep`), variable writes (`--var`), `find_package()` rejections (`--find`, `why-not`), and generator expressions (`--eval`, `--eval-property`) in memory with optional `--json`.
- **`wefti diff-config <A> <B>`.** Compares any two `wefti` or official `cmake` build directories (or presets) across targets, compile, link, toolchain, packages, and cache without running `cmake`.
- **`wefti unused`.** Configures the project again in memory and reports found packages that the project does not use, duplicate links, links to empty in-tree `INTERFACE` libraries, and, with `--only vars`, project-local variables that no code reads. Output is terminal text, `--json`, or `--sarif`, and `--deny` fails CI on findings.
- **`wefti graph`.** Prints the target dependency graph as a tree, Graphviz DOT, Mermaid, or JSON (`--format tree|dot|mermaid|json`), finds dependency cycles and marks the ones that CMake rejects, and with `--highlight-public-bloat` marks `PUBLIC` links that could be `PRIVATE`.
- **`wefti fmt` and `wefti lint`.** Lossless concrete-syntax formatter (`--check`, `--diff`, `--stdin`) and 12-rule static linter (`--sarif`, `--list-rules`, `--deny-warnings`, `# wefti-lint: disable=<rule>`), configured by `.wefti.toml` and shared with `wefti-lsp`. `wefti lint --fix` applies safe automatic fixes, `--unsafe-fixes` also applies fixes that can change configure behavior, and `--dry-run` or `--diff` shows the fixes without writing files.
- **`wefti verify`.** Runs `wefti` and a user-supplied CMake 4.5.1 binary side by side inside the isolated `wefti-verify` companion on staged copies of the project.
- **Multi-config `compile_commands.json`.** `--export-compile-commands` or `CMAKE_EXPORT_COMPILE_COMMANDS=ON` in native mode writes `compile_commands.json` plus per-config `compile_commands_<Config>.json` on `Ninja Multi-Config`, `Xcode`, and `Visual Studio`.
- **`--profile`, `--hermetic`, `--fetch-lock`, and `--diagnostics=rich`.** Configure flame graphs, input audits, FetchContent lockfiles, and source-span terminal errors.

## Does wefti include a language server, editor extensions, WebAssembly build, and Rust API?

Yes.

- **Language server (`wefti-lsp` or `wefti lsp`).** Runs over stdio with completion, go to definition, document symbols, semantic tokens, formatting, and all 12 `wefti lint` rules with quick fixes. Release binaries include the evaluated mode, which configures the project in memory over unsaved buffers. This mode adds hover with evaluated values and target usage provenance, dimming of `if()` branches that did not run, and a `compile_commands.json` write after each save for `clangd`. References and rename work across workspace files. Configure it with client settings or the `[lsp]` table of `.wefti.toml`. See [TOOLING.md](TOOLING.md#language-server) and [crates/wefti-lsp/README.md](../crates/wefti-lsp/README.md) for Neovim, Helix, Emacs, and CLion setup.
- **Editor extensions.** First-party extensions for VS Code (also Cursor and Windsurf) in `editors/vscode/` and for Zed in `editors/zed/` find `wefti-lsp` without configuration. The VS Code extension also adds a preset picker and configure debugging. See [TOOLING.md](TOOLING.md#vs-code-and-zed-extensions).
- **Browser playground.** [https://wefti.github.io/wefti/playground.html](https://wefti.github.io/wefti/playground.html) runs `wefti` as WebAssembly on `PureHost` with no backend server.
- **Embedded Rust API.** `wefti-api` embeds configure and `explain` in Rust applications and compiles to `wasm32-unknown-unknown` and `wasm32-wasip1` with `default-features = false` (no C dependencies). See [crates/wefti-api/README.md](../crates/wefti-api/README.md).

## Does wefti use unsafe Rust or copied CMake C++ code, and what is the licence?

`wefti` contains no copied or translated CMake C++ code, and all 41 workspace crates forbid `unsafe` code, with one audited exception: `crates/wefti-winproc/src/ffi.rs` holds the Windows process calls of [ADR-056](ADR.md#adr-056-windows-process-ffi-for-direct-build-instrumentation-wefti-winproc). External Rust dependencies such as `rustix` and `memchr` use `unsafe` internally, and the native binary statically links zstd 1.5.7 and liblzma 5.8. Rust and Python code in `crates/` and `tools/` is dual-licensed `MIT OR Apache-2.0`. Bundled CMake 4.5.1 `Modules/`, `Templates/`, `Help/`, and five derived tables stay under `BSD-3-Clause` with original copyright notices intact. See [PRIOR_ART.md](PRIOR_ART.md) and [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md).

## How do I install wefti and alias cmake, ctest, cpack, and ccmake?

From version 0.3.0, prebuilt releases cover six targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-pc-windows-msvc`. Releases up to 0.2.2 have no Intel macOS or Windows ARM64 archive.

- **Linux and macOS.** Run `curl -fsSL https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.sh | bash` to install `wefti`, `wefti-lsp`, `wefti-verify`, `share/cmake-4.5`, shell completions, and `wefti(1)` plus `ccmake(1)` into `~/.local`. Add `-s -- --alias-cmake` after `bash` to symlink `cmake`, `ctest`, `cpack`, and `ccmake` to `wefti`, and place `~/.local/bin` first on `PATH`. Verify archive provenance with `gh attestation verify wefti-<version>-<target>.tar.gz --repo wefti/wefti`.
- **Windows.** Run `irm https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.ps1 | iex` on PowerShell 5.1 or newer, or download `install.ps1` and run `.\install.ps1 -AliasCmake` (for `cmake`, `ctest`, `cpack`, and `ccmake`).
- **Homebrew, Scoop, and WinGet.** Run `brew install wefti/tap/wefti`, `scoop install wefti/wefti` after `scoop bucket add wefti https://github.com/wefti/scoop-bucket`, or `winget install Wefti.Wefti`. These packages keep `cmake`, `ctest`, `cpack`, and `ccmake` off `PATH` so they do not conflict with an installed CMake.
- **Nix.** Run `nix profile install github:wefti/wefti`, or use `#wefti-dropin` to also install `cmake`, `ctest`, `cpack`, and `ccmake`.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/wefti/wefti wefti-cli`. This installs only the `wefti` executable. Set `WEFTI_VENDORED_DATA_ROOT` to the `share/cmake-4.5` directory of a release archive before you configure a project.
- **From source.** Run `git clone https://github.com/wefti/wefti.git && cd wefti && scripts/install.sh --from-source` with Rust 1.99.1 and Python 3.
- **Uninstall.** Run `scripts/install.sh --uninstall` (or `install.ps1 -Uninstall`). Delete the local cache directory separately if you want to reclaim cache space.

## How do I upgrade from 0.2.x?

Version 0.3.0 renames the project from `rcmake` to `wefti` and keeps no compatibility names for the old one ([ADR-062](ADR.md#adr-062-permanent-project-brand-rename-to-wefti-wefti)). Do these steps once.

1. Uninstall the 0.2.x installation, or install 0.3.0 into a new prefix.
2. Rename the project configuration file `.rcmake.toml` to `.wefti.toml`.
3. Change each `RCMAKE_*` environment variable to the same name with the `WEFTI_*` prefix, for example `WEFTI_PROBE_CACHE`.
4. Install the `wefti` editor extensions, and use the package names `wefti` (Homebrew, Scoop, and Nix) and `Wefti.Wefti` (WinGet).

The native build tree metadata is now in `CMakeFiles/wefti/` and the shared cache is in a `wefti` directory. Thus the first configure after the upgrade cannot reuse the 0.2.x replay records or probe cache entries, and it takes as long as a cold configure. Delete the old cache directory to reclaim disk space.

## What is intentionally different or not implemented in wefti?

- **No `cmake-gui`.** Graphical desktop setup is not included.
- **External tools for CPack installers and `wefti verify`.** CPack installer generators invoke the host packaging binary (`pkgbuild` and `productbuild`, `makensis`, `wix` or `candle` and `light`, `binarycreator`), and `wefti verify` requires a user-supplied CMake 4.5.1 binary.
- **Omitted legacy and niche generators.** Legacy extra generators (CodeBlocks, CodeLite, Eclipse CDT4, Kate, Sublime Text 2), older Makefile variants (`MSYS`, `MinGW`, `Borland`, `Watcom`), `Green Hills MULTI`, `FASTBuild`, and Visual Studio 14 to 16 are omitted.
- **GPU and Swift CI coverage.** CUDA, HIP, and Swift target lowering and build-graph generation are implemented, while standard CI runners lack GPU hardware and full Swift or HIP toolchains.
- **Reproducible archives.** `cmake -E tar` and CPack archive writers record uid 0 and gid 0 for deterministic output.
- **In-process `try_compile`.** Probes run through `wefti-build` instead of Ninja, Make, MSBuild, or xcodebuild, so MSBuild-only and Xcode-only attributes (`CMAKE_GENERATOR_TOOLSET`, `CMAKE_XCODE_ATTRIBUTE_*`) do not affect probes.
- **`--version` line 2.** Line 1 prints `<tool> version 4.5.1` and line 2 prints `wefti 0.3.0` instead of Kitware's maintainer line.
- **`CMAKE_STRIP` install guard.** `cmake --install --strip` emits a strip step only when `CMAKE_STRIP` is not a CMake false value.

## How do I check parity on my project or report a bug?

Run `wefti verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja` for an automated staged comparison of configure status, File API codemodel, `CMakeCache.txt`, `compile_commands.json`, and Ninja dry-run output. You can also compare two existing trees with `wefti diff-config`, isolate native extensions with `WEFTI_ORACLE_MODE=1`, or verify probe cache hits with `WEFTI_PROBE_CACHE=verify`.

Check the [compatibility report](https://wefti.github.io/wefti/dashboard.html) for tracked suites, and report any difference with the [parity bug form](https://github.com/wefti/wefti/issues/new?template=bug_report.yml).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/rcmake-wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/brand/rcmake-wordmark-light.svg">
    <img alt="rcmake" src="assets/brand/rcmake-wordmark-light.svg" width="360">
  </picture>
</p>

<p align="center">
  <a href="https://rcmake.github.io/rcmake/">Website</a> ·
  <a href="https://rcmake.github.io/rcmake/playground.html">Playground</a> ·
  <a href="https://rcmake.github.io/rcmake/dashboard.html">Compatibility</a> ·
  <a href="docs/README.md">Docs</a> ·
  <a href="docs/TOOLING.md">Tooling</a> ·
  <a href="docs/FAQ.md">FAQ</a> ·
  <a href="https://rcmake.github.io/rcmake/llms.txt">LLMs.txt</a>
</p>

# rcmake

`rcmake` is an independent reimplementation of CMake 4.5.1 in safe Rust. It contains no copied or translated CMake C++ source code, and the core engine never calls an upstream `cmake` binary at runtime. One multi-call binary provides `cmake`, `ccmake` on macOS, Linux, and Windows, `ctest`, `cpack`, and the `rcmake-lsp` language server, while an isolated sibling binary (`rcmake-verify`) runs explicit side-by-side parity checks when you ask for `rcmake verify`. It reads existing `CMakeLists.txt` files, presets, and caches, writes compatible `Ninja`, `Unix Makefiles`, `NMake Makefiles`, `Xcode`, and `Visual Studio` build trees, and works with `vcpkg` and Conan.

All 41 `rcmake` crates forbid `unsafe` code, with one audited exception: `crates/rcmake-winproc/src/ffi.rs` holds the Windows process calls of [ADR-056](docs/ADR.md#adr-056-windows-process-ffi-for-direct-build-instrumentation-rcmake-winproc), and each `unsafe` block there has a `SAFETY:` comment. External Rust dependencies such as `rustix` and `memchr` use `unsafe` internally, and the native binary statically links zstd 1.5.7 and liblzma 5.8. Coding models wrote most of the Rust implementation, and differential testing against CMake 4.5.1 plus cross-model review checked its behavior as described in [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#timeline-and-multi-agent-division-of-work). `rcmake` is not affiliated with Kitware, and CMake is a trademark of Kitware, Inc.

I also documented my perspective throughout building `rcmake` in [my reflections](docs/REFLECTIONS.md).

## Contents

- [Quick start](#quick-start)
- [Status](#status)
- [Compatibility and native tools](#compatibility-and-native-tools)
- [Install](#install)
- [Modes and troubleshooting](#modes-and-troubleshooting)
- [Intentional differences and limits](#intentional-differences-and-limits)
- [Reproduce verification locally](#reproduce-verification-locally)
- [Documentation and licence](#documentation-and-licence)

## Quick start

Install the latest release into `~/.local` on Linux or macOS.

```sh
curl -fsSL https://raw.githubusercontent.com/rcmake/rcmake/main/scripts/install.sh | bash
```

On Windows PowerShell 5.1 or newer, install into `%LOCALAPPDATA%\rcmake`.

```powershell
irm https://raw.githubusercontent.com/rcmake/rcmake/main/scripts/install.ps1 | iex
```

Check the binary version and environment. This example shows the 0.2.2 output.

```sh
rcmake --version
# cmake version 4.5.1
# rcmake 0.2.2
rcmake doctor
```

Test `rcmake` on an existing project in its own build directory without modifying `PATH`.

```sh
rcmake -S . -B build-rcmake -G Ninja          # cold configure (populates probe cache)
rcmake -S . -B build-rcmake-warm -G Ninja     # fresh build tree reusing verified probes
rcmake --build build-rcmake                   # build
rcmake explain app -B build-rcmake --flag -O2 # trace where target "app" gets -O2
rcmake diff-config build-main build-pr        # compare two build directories
rcmake fmt --check && rcmake lint             # format check and static lint
rcmake lint --fix                             # apply safe lint fixes
rcmake unused -B build-rcmake                 # unused packages and redundant links
rcmake graph -B build-rcmake --format mermaid # target dependency graph
```

You can also try `rcmake` in the [browser playground](https://rcmake.github.io/rcmake/playground.html), which compiles configure, Ninja generation, and `rcmake explain` to WebAssembly.

## Status

`rcmake` is at version `0.2.2`. The table shows the `0.2.2` verification results from release commit <!-- METRIC:release_commit -->`0e9111c5887f`<!-- /METRIC --> on <!-- METRIC:release_date -->`2026-11-29`<!-- /METRIC -->. The script `tools/measure/stamp_metrics.py` updates the table from the verification receipts for each release (recording each CI binary's `tested_binary_sha256` alongside the local macOS arm64 release binary). No value is estimated. The [compatibility report](https://rcmake.github.io/rcmake/dashboard.html) publishes the same dataset along with per-project giant benchmark timings and memory figures.

| Check | Result |
| --- | --- |
| 3-OS CI (`ubuntu-24.04`, `macos-15`, `windows-2025`) and corpus smoke (6 jobs) | <!-- METRIC:ci_jobs -->6 of 6 jobs green<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, macOS arm64 (371 of 428 suites) | <!-- METRIC:runcmake_macos -->100.00% (371 / 371 suites, 9,706 / 9,706 cases)<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, Linux (362 of 428 suites) | <!-- METRIC:runcmake_linux -->100.00% (362 / 362 suites, 9,373 / 9,373 cases)<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, Windows (366 of 366 suites across 6 shards, `FindPkgConfig` on POSIX only) | <!-- METRIC:runcmake_windows -->100.00% (366 / 366 suites, 8,874 / 8,874 cases)<!-- /METRIC --> |
| Independent black-box differential suite (20 scenarios, 679 checks) | <!-- METRIC:independent_scenarios -->20 / 20 scenarios (679 / 679 checks passed)<!-- /METRIC --> |
| Large C++ projects, L1 configure, cache, File API, and graph-edge parity (10 projects) | <!-- METRIC:large_projects_l1 -->10 / 10 passed<!-- /METRIC --> |
| Large C++ projects, L2 Ninja dry-run command parity (10 projects) | <!-- METRIC:large_projects_l2 -->10 / 10 passed<!-- /METRIC --> |
| `vcpkg` ecosystem matrix (64 shards) | <!-- METRIC:vcpkg_matrix -->100.00% (1,520 / 1,520 scored CMake ports across 64 / 64 shards). 2,621 ports inspected<!-- /METRIC --> |
| Conan and ecosystem fixtures | <!-- METRIC:conan_ecosystem -->2 / 2 scenarios passed<!-- /METRIC --> |
| Silent `PATH` swap verification | <!-- METRIC:path_swap_eval -->pass (0 differences)<!-- /METRIC --> |
| Sealed unseen holdout (240 repositories, strict L1 parity on repositories that configured with CMake) | <!-- METRIC:unseen_holdout -->55.00% (44 / 80 repositories)<!-- /METRIC --> |
| Cold configure speedup over CMake 4.5.1 (synthetic 500-library C project, empty probe cache, median of 5 runs) | <!-- METRIC:bench_cold_configure -->2.24x<!-- /METRIC --> |
| New build tree speedup over CMake 4.5.1 (synthetic 24-probe project with shared probe cache) | <!-- METRIC:bench_warm_probe -->7.16x<!-- /METRIC --> |
| Leaf edit reconfigure (synthetic 64-directory project, p95 wall time of 5 runs) | <!-- METRIC:bench_incremental_leaf_p95 -->66.9 ms<!-- /METRIC --> |
| Seeded generative fuzzing, not coverage-guided (14 targets, 1,000,000 inputs each) | <!-- METRIC:fuzz_failures -->14,000,000 inputs, 0 failures<!-- /METRIC --> |
| WebAssembly and WASI checks (`wasm32-unknown-unknown` and `wasm32-wasip1`) | <!-- METRIC:wasm_smoke -->6 of 6 checks passed<!-- /METRIC --> |

The upstream CMake 4.5.1 `Tests/RunCMake` directory has 428 suites (subdirectories with a `RunCMakeTest.cmake` driver). L1 parity checks configure diagnostics, `CMakeCache.txt`, File API `codemodel` v2, and Ninja graph edges against CMake 4.5.1. L2 parity compares Ninja dry-run commands (`ninja -n -v`) for the listed targets. Full methodology, RunCMake exclusions, and benchmark rules live in [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#the-differential-oracle-method).

The `0.2.2` verification receipts record these results and parity gaps. <!-- METRIC:known_parity_gaps -->RunCMake matched CMake 4.5.1 in 362 of 362 Linux suites (9,373 of 9,373 cases), 371 of 371 macOS suites (9,706 of 9,706 cases), and 366 of 366 Windows suites (8,874 of 8,874 cases across six shards). Linux also passed all 496 extended conformance cases. The `FindPkgConfig` suite runs only on POSIX systems. All 10 large C++ projects passed strict L1 configure parity and L2 Ninja dry-run parity. The 64 vcpkg shards covered 2,621 ports. Rcmake matched all 1,520 port results with an observed CMake configure (100.00 percent, zero mismatches). Of the other ports, 433 installed with CMake without an observed CMake configure, and 668 failed with CMake before configure. Rcmake completed 1,827 installs. CMake completed 1,812. On the sealed unseen holdout, 44 of the 80 repositories that configured with CMake passed strict L1 parity (55.00 percent, up from 39.24 percent in v0.2.1). The other 36 eligible repositories still had parity differences. Rcmake was faster in all 40 benchmark cases. Across five large projects, the geometric mean speedups were 1.25x for cold configure, 1.72x for warm configure with a shared probe cache, and 1.50x after a leaf edit. Peak resident memory was 377.3 MiB for Rcmake and 376.9 MiB for CMake.<!-- /METRIC --> Report any other difference from CMake 4.5.1 with the [parity bug form](https://github.com/rcmake/rcmake/issues/new?template=bug_report.yml).

## Compatibility and native tools

### CMake 4.5.1 compatibility

- **Command-line tools.** `cmake` (configure, generate, `-P`, `-E`, `--build`, `--install`, `--workflow`, `--find-package`, `--sarif-output`, and `--debugger` Debug Adapter Protocol server over Unix sockets or Windows named pipes), `ccmake` (terminal cache editor on macOS, Linux, and Windows), `ctest` (parallel runs, fixtures, resources, JUnit and dashboard XML, `-S` scripts), and `cpack` (archive formats, Linux `DEB` and `RPM`, `External`, macOS `Bundle`, `DragNDrop`, and `productbuild`, Windows `WIX` v3 and v4, and cross-platform `NSIS`, `NSIS64`, and `IFW`).
- **Generators.** `Ninja`, `Ninja Multi-Config`, `Unix Makefiles`, `NMake Makefiles` on Windows, `Xcode` on macOS, `Visual Studio 17 2022`, and `Visual Studio 18 2026`.
- **Languages.** C, C++ (including C++20 and C++23 named modules with Ninja `dyndep`), Objective-C, Objective-C++, Fortran with `.mod` scanning, CUDA (NVCC and Clang, separable compilation, device linking), HIP (AMD ROCm, SPIR-V, and NVIDIA), Swift (`CMP0157` split compilation, `CMP0195`, `CMP0215`, `CMP0216`), `ASM`, `ASM_MASM`, `ASM_NASM`, Windows `RC`, and Qt `AUTOMOC`, `AUTOUIC`, and `AUTORCC`.
- **Interfaces.** Policies `CMP0000` to `CMP0226` (`CMP0000` to `CMP0065` always NEW, 161 active policies from `CMP0066` to `CMP0226`), Presets v13, File API (`codemodel` v2.12, `cache` v2, `toolchains` v1, `cmakeFiles` v1, `configureLog` v1), CPS 0.15.0, SPDX 3.0.1 SBOM, Instrumentation API v1, `cmake_diagnostic()`, SARIF 2.1.0, and `compile_commands.json`.

The Windows port converts console code pages through `encoding_rs` for process output and Ninja's Microsoft Visual C++ (MSVC) include prefix (ADR-055). Windows build instrumentation uses the audited process interface in `rcmake-winproc` (ADR-056). On macOS, the file cache checks SDK directories for access control lists with `calcifer-macos-acl` before it reuses a protected directory listing (ADR-057). See [ADR-049 through ADR-057](docs/ADR.md#adr-049-native-windows-ccmake-console-backend).

The `0.2.2` Windows RunCMake profile has 366 suites. `FindPkgConfig` runs only on POSIX because `FindPkgConfig_IMPORTED_TARGET.cmake:80` expects a `lib*.a` archive. This assertion also fails in CMake 4.5.1 with MSVC.

### Native `rcmake` workflow tools

Native tools stay strictly opt-in under the `rcmake` name and never alter compatibility mode (`cmake`, `ctest`, `cpack`, `ccmake`). See [docs/TOOLING.md](docs/TOOLING.md) and [docs/CACHING.md](docs/CACHING.md) for full flag references and workflows.

| Tool or flag | What it does | Guide |
| --- | --- | --- |
| `rcmake explain` | Trace target flags, definitions, includes, dependency paths, `find_package()` rejections (`--find`, `why-not`), and generator expressions (`--eval`) in memory. Use `--targets` to list project targets | [TOOLING.md](docs/TOOLING.md#provenance-and-inspection-with-rcmake-explain) |
| `rcmake preset show <name>` | Show the resolved preset without configuring the project | [TOOLING.md](docs/TOOLING.md#inspect-presets-and-unused-definitions) |
| `rcmake diff-config` | Compare build trees or portable snapshots across targets, compile, link, toolchain, packages, and cache. Use `--save` to write a snapshot | [TOOLING.md](docs/TOOLING.md#build-tree-comparison-with-rcmake-diff-config) |
| `rcmake unused` | Report unused packages, duplicate or empty `INTERFACE` links, and unused variables as text, JSON, or SARIF | [TOOLING.md](docs/TOOLING.md#unused-packages-links-and-variables-with-rcmake-unused) |
| `rcmake graph` | Print the target graph as a tree, DOT, Mermaid, or JSON, with cycle detection and `PUBLIC` link bloat checks | [TOOLING.md](docs/TOOLING.md#target-dependency-graphs-with-rcmake-graph) |
| `rcmake fmt` and `rcmake lint` | Lossless concrete-syntax formatter and 12-rule static linter with automatic fixes (`--fix`, `--unsafe-fixes`, `--dry-run`, `--diff`), `.rcmake.toml`, SARIF output, and `rcmake-lsp` integration | [TOOLING.md](docs/TOOLING.md#lossless-formatting-and-static-linting) |
| `rcmake verify` | Run `rcmake` and a user-supplied CMake 4.5.1 binary side by side inside the isolated `rcmake-verify` companion | [TOOLING.md](docs/TOOLING.md#side-by-side-parity-checks-with-rcmake-verify) |
| `--export-compile-commands` | Write root `compile_commands.json` plus per-config `compile_commands_<Config>.json` on multi-config generators | [TOOLING.md](docs/TOOLING.md#multi-configuration-compile-databases) |
| Probe cache and replay | Cross-project verified probe cache, parallel probes, sound replay with toolchains, presets, `-C`, and `PreLoad.cmake`, plus `cache export` and `cache import` | [CACHING.md](docs/CACHING.md#probe-cache-archives) |
| `rcmake doctor -B <dir>` | Detect stale `CMakeCache.txt` drift across compilers, toolchain files, launchers, and `CMAKE_PREFIX_PATH` | [CACHING.md](docs/CACHING.md#drift-checks) |
| `--profile`, `--hermetic`, `--fetch-lock`, `--diagnostics=rich` | Configure flame graphs, input audits, FetchContent lockfiles, and source-span terminal errors | [TOOLING.md](docs/TOOLING.md#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics) |
| `rcmake-lsp` | Language server over stdio: formatting, 12 lint rules with quick fixes, evaluated hover with target provenance, dimmed inactive branches, workspace references and rename, and `compile_commands.json` sync on save | [TOOLING.md](docs/TOOLING.md#language-server) |
| VS Code and Zed extensions | First-party extensions in `editors/vscode/` (also Cursor and Windsurf) and `editors/zed/` that find `rcmake-lsp` without configuration | [TOOLING.md](docs/TOOLING.md#vs-code-and-zed-extensions) |
| `rcmake-api` | Embeddable Rust and WebAssembly engine | [rcmake-api](crates/rcmake-api/README.md) |

Native configure can suggest a correction for an unused `-D` variable when it finds one close match.

## Install

From version 0.3.0, prebuilt [GitHub Releases](https://github.com/rcmake/rcmake/releases) archives target `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-pc-windows-msvc`. Releases up to 0.2.2 have no Intel macOS or Windows ARM64 archive.

- **Linux and macOS.** `scripts/install.sh` checks SHA-256 sums and installs `bin/rcmake`, `bin/rcmake-lsp`, `bin/rcmake-verify`, `share/cmake-4.5`, completions for Bash, Zsh, Fish, and PowerShell, and the `rcmake(1)` and `ccmake(1)` man pages into `$HOME/.local` (or `$PREFIX`). Pass `--alias-cmake` to also symlink `cmake`, `ctest`, `cpack`, and `ccmake` to `rcmake`, `--version <v>` to pin a release, `--from-source` to build locally, `--archive <path>` for a local tarball, `--force` to replace existing aliases, or `--uninstall` to remove installed files.
- **Windows.** `scripts/install.ps1` installs `bin\rcmake.exe`, `bin\rcmake-lsp.exe`, `bin\rcmake-verify.exe`, and `share\cmake-4.5` into `%LOCALAPPDATA%\rcmake` (or `-Prefix <dir>`). Download the script to pass `-AliasCmake`, `-Version`, `-Archive`, `-Force`, or `-Uninstall`. If you extract the `.zip` archive manually, keep `bin` next to `share\cmake-4.5`.
- **Package managers.** Run `brew install rcmake/tap/rcmake`, `scoop install rcmake/rcmake` (after `scoop bucket add rcmake https://github.com/rcmake/scoop-bucket`), or `winget install Rcmake.Rcmake`. The release workflow builds these manifests from the release checksums. See the [package manager guide](packaging/README.md).
- **Nix.** Run `nix profile install github:rcmake/rcmake` to build from the root `flake.nix`. Use `github:rcmake/rcmake#rcmake-dropin` to also install `cmake`, `ctest`, `cpack`, and `ccmake`.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/rcmake/rcmake rcmake-cli`. This installs only the `rcmake` executable, so set `RCMAKE_VENDORED_DATA_ROOT` to the `share/cmake-4.5` directory of a release archive before you configure a project.
- **Provenance check.** Verify release archive provenance with `gh attestation verify rcmake-<version>-<target>.tar.gz --repo rcmake/rcmake`.
- **Build from source.** Requires the Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml) (Rust 1.99.1) and Python 3. Run `scripts/install.sh --from-source` to install into `~/.local`, or `source env/env.sh && RCMAKE_STAGE_PROFILE=release scripts/stage.sh` to populate `target/stage/`.
- **Upgrade and uninstall.** Re-run the installer with your existing options to upgrade. Uninstalling leaves the local probe and FetchContent cache intact (`~/Library/Caches/rcmake`, `$XDG_CACHE_HOME/rcmake` or `~/.cache/rcmake`, or `%LOCALAPPDATA%\rcmake\cache`).

Editor setup for `rcmake-lsp` lives in [editors/vscode/README.md](editors/vscode/README.md), [editors/zed/README.md](editors/zed/README.md), and [crates/rcmake-lsp/README.md](crates/rcmake-lsp/README.md), shell completion setup lives in [completions/README.md](completions/README.md), and full CLI manuals live in [docs/man/rcmake.1](docs/man/rcmake.1) and [docs/man/ccmake.1](docs/man/ccmake.1).

## Modes and troubleshooting

The binary selects its persona from `argv[0]`.

| Executable name | Mode |
| --- | --- |
| `cmake`, `ccmake`, `ctest`, `cpack` | Compatibility mode. Flags, diagnostics, and exit codes match CMake 4.5.1, and native flags are rejected. |
| `rcmake` | Native mode. Enables the probe cache, incremental replay, drift checks, multi-config compile databases, and native subcommands. Build-time regenerations keep the native persona. |

Set `RCMAKE_ORACLE_MODE=1` to force compatibility mode when invoking `rcmake`.

| Problem | Cause and fix |
| --- | --- |
| `cmake --version` prints Kitware's maintainer line | Another `cmake` is earlier on `PATH`. Run `type -a cmake` and place the `rcmake` `bin` directory first. |
| `Could not find CMAKE_ROOT` | Keep `bin/rcmake` next to `share/cmake-4.5`, or set `RCMAKE_VENDORED_DATA_ROOT` to `share/cmake-4.5`. |
| `Unknown argument --profile` (or another native flag) | You invoked the binary as `cmake`. Use `rcmake` for native subcommands and flags. |
| Output differs from CMake 4.5.1 | Run `rcmake verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja` or retry with `RCMAKE_ORACLE_MODE=1`, then file a [parity bug](https://github.com/rcmake/rcmake/issues/new?template=bug_report.yml). |
| Suspected stale probe or cache drift | Run `rcmake doctor -B <build>` for toolchain drift, or set `RCMAKE_PROBE_CACHE=verify` to verify probe hits against fresh runs. |
| Probe cache stays at 0 entries | Run `rcmake doctor`. On macOS, ensure `/usr/sbin` is on `PATH` for host fingerprinting. Unmodeled `CC` or `CXX` wrappers bypass storage safely. |
| `-G Ninja --hermetic=strict` rejects `ninja` | Set `RCMAKE_HERMETIC_ALLOW_PROGRAMS="$(command -v ninja)"`. |

## Intentional differences and limits

- **No `cmake-gui`.** Graphical desktop setup is not included. Use `ccmake` on macOS, Linux, and Windows or editor tooling through `rcmake-lsp`.
- **External tools for installers and verify.** CPack installer generators require the native packaging tool on the host (`pkgbuild` and `productbuild` on macOS, `makensis` for NSIS, `wix` or `candle` and `light` for WiX, and `binarycreator` for Qt IFW). `rcmake verify` requires a user-supplied CMake 4.5.1 binary passed via `--oracle` or `RCMAKE_ORACLE_CMAKE`.
- **Omitted legacy generators.** Supported generators are `Ninja`, `Ninja Multi-Config`, `Unix Makefiles`, `NMake Makefiles`, `Xcode`, `Visual Studio 17 2022`, and `Visual Studio 18 2026`. Legacy extra generators (CodeBlocks, CodeLite, Eclipse CDT4, Kate, Sublime Text 2) and older Makefile or Visual Studio 14 to 16 generators are omitted.
- **GPU and Swift CI coverage.** CUDA, HIP, and Swift target lowering and build-graph generation are implemented, while standard GitHub Actions runners lack GPU hardware and full Swift or HIP toolchains.
- **Reproducible archives.** `cmake -E tar` and CPack archive generators record uid 0 and gid 0 so archive bytes stay deterministic across machines.
- **`--version` line 2.** Line 1 prints `<tool> version 4.5.1` and line 2 prints `rcmake 0.2.2` so the binary never misattributes itself to Kitware.
- **In-process `try_compile`.** Probes execute through `rcmake-build` instead of Ninja, Make, MSBuild, or xcodebuild so probes stay fast and traceable under `JournalHost`. MSBuild-only and Xcode-only attributes (`CMAKE_GENERATOR_TOOLSET`, `CMAKE_XCODE_ATTRIBUTE_*`) do not apply to probes.
- **`CMAKE_STRIP` install guard.** `cmake --install --strip` writes a strip rule only when `CMAKE_STRIP` is not a CMake false value (`OFF`, `NOTFOUND`, `strip-NOTFOUND`).
- **Windows ZIP aliases.** Extracting the Windows ZIP archive places `cmake.exe`, `ctest.exe`, `cpack.exe`, and `ccmake.exe` in `bin`, whereas `install.sh` and `install.ps1` create aliases only with `--alias-cmake` or `-AliasCmake`.

## Reproduce verification locally

Fetch the pinned CMake 4.5.1 oracle and stage a release build once.

```sh
source env/env.sh
scripts/fetch-oracle.sh
eval "$(scripts/fetch-oracle.sh --print-env)"
RCMAKE_STAGE_PROFILE=release scripts/stage.sh
```

Run the core local gate or reproduce all local scorecard lanes.

```sh
scripts/gate.sh
scripts/reproduce-scorecard.sh --dry-run
```

[docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#one-command-for-each-claim) lists the exact command for every verification suite, including `Tests/RunCMake`, the 20 independent black-box scenarios, large C++ projects, `vcpkg`, Conan, fuzzing, benchmarks, and WebAssembly checks.

## Documentation and licence

Browse the full documentation index in [docs/README.md](docs/README.md), or jump straight to [docs/TOOLING.md](docs/TOOLING.md), [docs/CACHING.md](docs/CACHING.md), [docs/FAQ.md](docs/FAQ.md), [docs/ENV_VARS.md](docs/ENV_VARS.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/ADR.md](docs/ADR.md) (61 architecture decision records), [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md), [docs/REFLECTIONS.md](docs/REFLECTIONS.md), [docs/PRIOR_ART.md](docs/PRIOR_ART.md), [CONTRIBUTING.md](CONTRIBUTING.md), or [SECURITY.md](SECURITY.md).

The five CMake-derived tables and help files listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) section 1 use `BSD-3-Clause`, and the bundled CMake 4.5.1 `Modules/`, `Templates/`, and rendered `Help/` files under `modules/` stay under `BSD-3-Clause` ([third_party/licences/CMake-BSD-3-Clause.txt](third_party/licences/CMake-BSD-3-Clause.txt)) with all original copyright notices intact. All other Rust and Python code in `crates/` and `tools/` is dual-licensed under either the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or the MIT License ([LICENSE-MIT](LICENSE-MIT)), at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in `rcmake` is dual-licensed as above, without any additional terms or conditions.

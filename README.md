<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/wefti-wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/brand/wefti-wordmark-light.svg">
    <img alt="Wefti" src="assets/brand/wefti-wordmark-light.svg" width="380">
  </picture>
</p>

<p align="center">
  <a href="https://wefti.dev/">Website</a> ·
  <a href="https://wefti.dev/better-cmake.html">Better CMake</a> ·
  <a href="https://wefti.dev/faster-cmake.html">Faster CMake</a> ·
  <a href="https://wefti.dev/cmake-replacement.html">CMake Replacement</a> ·
  <a href="https://wefti.dev/best-cmake-alternative.html">CMake Alternatives</a> ·
  <a href="https://wefti.dev/cmake-lsp.html">CMake LSP</a> ·
  <a href="https://wefti.dev/playground.html">Playground</a> ·
  <a href="https://wefti.dev/dashboard.html">Compatibility</a> ·
  <a href="docs/README.md">Docs</a> ·
  <a href="https://wefti.dev/llms.txt">LLMs.txt</a>
</p>

<p align="center">
  <a href="https://wefti.dev/cmake-linter-formatter.html">CMake Linter and Formatter</a> ·
  <a href="https://wefti.dev/debug-cmake.html">Debug CMake</a> ·
  <a href="https://wefti.dev/cmake-ci-cache.html">CI Cache</a> ·
  <a href="https://wefti.dev/migrate-from-cmake.html">Migrate from CMake</a> ·
  <a href="https://wefti.dev/data/facts.json">Facts JSON</a>
</p>

# Wefti

**Wefti** (`wefti`, pronounced **WEF-tee**, `/ˈwɛfti/`) is a faster drop-in replacement for CMake 4.5.1 written from scratch in safe Rust. It contains no copied or translated CMake C++ code, and the core engine never calls an upstream `cmake` binary at runtime. One multi-call binary runs as `cmake`, `ccmake` on macOS, Linux, and Windows, `ctest`, `cpack`, and the `wefti-lsp` language server. An isolated companion binary (`wefti-verify`) runs side-by-side parity checks against CMake 4.5.1 when you invoke `wefti verify`.

Wefti reads your existing `CMakeLists.txt` files, Presets v13, and `CMakeCache.txt` files without requiring a rewrite. It generates compatible `Ninja`, `Ninja Multi-Config`, `Unix Makefiles`, `NMake Makefiles`, `Xcode`, and `Visual Studio` build trees. It works with `vcpkg` and Conan.

In v0.4.0, the opt-in `wefti build` and `wefti test` commands provide a built-in Ninja executor and a test runner with live progress. Use `wefti` to start a project, set up its toolchain environment, modernize CMake files, and manage dependencies. Wefti can also write and audit a dependency inventory and share configure results through a remote cache. The `wefti-lsp` language server adds inline values, navigation to dependency definitions, and editor actions for targets and packages. See the [native workflow tools](#native-wefti-workflow-tools).

The workspace has 43 `wefti` crates. Of these, 42 forbid `unsafe` code. The audited exception is the Windows process interface in `crates/wefti-winproc/src/ffi.rs`. Each `unsafe` block has a `SAFETY` comment. [ADR-056](docs/ADR.md#adr-056-windows-process-ffi-for-direct-build-instrumentation-wefti-winproc)

External Rust crates such as `rustix` and `memchr` use `unsafe` internally, and the native binary statically links zstd 1.5.7 and liblzma 5.8. Coding models wrote most of the Rust implementation, and differential testing against CMake 4.5.1 plus cross-model review checked its behavior as described in [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#timeline-and-multi-agent-division-of-work). Wefti is an independent project and is not affiliated with Kitware. CMake is a trademark of Kitware, Inc.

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
curl -fsSL https://wefti.dev/install.sh | bash
```

On Windows PowerShell 5.1 or newer, install into `%LOCALAPPDATA%\wefti`.

```powershell
irm https://wefti.dev/install.ps1 | iex
```

Later, run `wefti self-update` to move to the newest release.

Check the binary version and environment.

```sh
wefti --version
# cmake version 4.5.1
# wefti 0.4.0
wefti doctor
```

To start a project with a sample test, run `wefti new hello --test`. To start one in the current directory, run `wefti init --test`.

Configure, build, and test a project in a separate build directory. Use `wefti env --` to apply the detected toolchain environment to a command.

```sh
wefti env -- wefti -S . -B build-wefti -G Ninja
wefti env -- wefti build build-wefti
wefti env -- wefti test build-wefti --slow
```

Use `wefti test build-wefti --failed` to rerun failures. Use `--watch` to rebuild and test when source files change. Use `--repeat-until-fail 10` to run each selected test up to 10 times or until it fails.

Try these commands from a project with a target named `app`. The first command configures a second build directory and can reuse saved probes.

```sh
wefti env -- wefti -S . -B build-wefti-warm -G Ninja
wefti explain app -B build-wefti --flag -O2  # trace where target "app" gets -O2
wefti explain --why-rebuilt -B build-wefti   # what changed since the last configure
wefti watch -B build-wefti --build           # configure and build again on each save
wefti diff-config build-main build-pr        # compare two build directories
wefti fmt --check && wefti lint              # format check and static lint
wefti lint --fix                             # apply safe lint fixes
wefti unused -B build-wefti                  # unused packages and redundant links
wefti graph -B build-wefti --format mermaid  # target dependency graph
wefti modernize --diff                      # preview CMake rewrites
wefti add fmt --target app --dry-run         # preview a dependency declaration
wefti sbom build-wefti --format cyclonedx --output sbom.json
wefti audit build-wefti --json
```

To preview removal of a dependency that `wefti add` already added, run `wefti remove <name> --dry-run`.

If you have configured a remote cache, run `wefti cache remote` to check the connection. Use `wefti cache pull` to restore a cache pack and `wefti cache push` to upload eligible entries. [Cache setup](docs/CACHING.md#cache-between-ci-jobs)

You can also try `wefti` in the [browser playground](https://wefti.dev/playground.html), which compiles configure, Ninja generation, and `wefti explain` to WebAssembly.

## Status

`wefti` is at version `0.4.0`. The table shows verification results from release commit <!-- METRIC:release_commit -->`a9c2289f20dd`<!-- /METRIC --> on <!-- METRIC:release_date -->`2026-12-04`<!-- /METRIC -->. The script `tools/measure/stamp_metrics.py` updates the table from the verification receipts for each release (recording each CI binary's `tested_binary_sha256` alongside the local macOS arm64 release binary). No value is estimated. The [compatibility report](https://wefti.dev/dashboard.html) publishes the same dataset along with per-project giant benchmark timings and memory figures.

| Check | Result |
| --- | --- |
| 3-OS CI (`ubuntu-24.04`, `macos-15`, `windows-2025`) and corpus smoke (6 jobs) | <!-- METRIC:ci_jobs -->6 of 6 jobs green<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, macOS arm64 (371 of 428 suites) | <!-- METRIC:runcmake_macos -->100.00% (371 / 371 suites, 9,706 / 9,706 cases)<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, Linux (362 of 428 suites) | <!-- METRIC:runcmake_linux -->100.00% (362 / 362 suites, 9,373 / 9,373 cases)<!-- /METRIC --> |
| Upstream `Tests/RunCMake`, Windows (366 of 366 suites across 6 shards, `FindPkgConfig` on POSIX only) | <!-- METRIC:runcmake_windows -->100.00% (366 / 366 suites, 8,874 / 8,874 cases)<!-- /METRIC --> |
| Independent black-box differential suite (20 scenarios, 679 checks) | <!-- METRIC:independent_scenarios -->20 / 20 scenarios (679 / 679 checks passed)<!-- /METRIC --> |
| Large C++ projects, L1 configure, cache, File API, and graph-edge parity (10 projects) | <!-- METRIC:large_projects_l1 -->10 / 10 passed<!-- /METRIC --> |
| Large C++ projects, L2 Ninja dry-run command parity (10 projects) | <!-- METRIC:large_projects_l2 -->10 / 10 passed<!-- /METRIC --> |
| `vcpkg` ecosystem matrix (64 shards) | <!-- METRIC:vcpkg_matrix -->100.00% (1,518 / 1,518 scored CMake ports across 64 / 64 shards). 2,621 ports inspected<!-- /METRIC --> |
| Conan and ecosystem fixtures | <!-- METRIC:conan_ecosystem -->2 / 2 scenarios passed<!-- /METRIC --> |
| Silent `PATH` swap verification | <!-- METRIC:path_swap_eval -->pass (0 differences)<!-- /METRIC --> |
| Sealed unseen holdout (240 repositories, strict L1 parity on repositories that configured with CMake) | <!-- METRIC:unseen_holdout -->93.51% (72 / 77 repositories)<!-- /METRIC --> |
| Cold configure speedup over CMake 4.5.1 (synthetic 500-library C project, empty probe cache, median of 5 runs) | <!-- METRIC:bench_cold_configure -->1.43x<!-- /METRIC --> |
| New build tree speedup over CMake 4.5.1 (synthetic 24-probe project with shared probe cache) | <!-- METRIC:bench_warm_probe -->7.30x<!-- /METRIC --> |
| Leaf edit reconfigure (synthetic 64-directory project, p95 wall time of 5 runs) | <!-- METRIC:bench_incremental_leaf_p95 -->58.6 ms<!-- /METRIC --> |
| Seeded generative fuzzing, not coverage-guided (14 targets, 1,000,000 inputs each) | <!-- METRIC:fuzz_failures -->14,000,000 inputs, 0 failures<!-- /METRIC --> |
| WebAssembly and WASI checks (`wasm32-unknown-unknown` and `wasm32-wasip1`) | <!-- METRIC:wasm_smoke -->6 of 6 checks passed<!-- /METRIC --> |

The upstream CMake 4.5.1 `Tests/RunCMake` directory has 428 suites (subdirectories with a `RunCMakeTest.cmake` driver). L1 parity checks configure diagnostics, `CMakeCache.txt`, File API `codemodel` v2, and Ninja graph edges against CMake 4.5.1. L2 parity compares Ninja dry-run commands (`ninja -n -v`) for the listed targets. Full methodology, RunCMake exclusions, and benchmark rules live in [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#the-differential-oracle-method).

Additional parity gaps in the scorecard (<!-- METRIC:known_parity_gaps -->none<!-- /METRIC -->). Report any other difference from CMake 4.5.1 with the [parity bug form](https://github.com/wefti/wefti/issues/new?template=bug_report.yml).

## Compatibility and native tools

### CMake 4.5.1 compatibility

- **Command-line tools.** `cmake` (configure, generate, `-P`, `-E`, `--build`, `--install`, `--workflow`, `--find-package`, `--sarif-output`, and `--debugger` Debug Adapter Protocol server over Unix sockets or Windows named pipes), `ccmake` (terminal cache editor on macOS, Linux, and Windows), `ctest` (parallel runs, fixtures, resources, JUnit and dashboard XML, `-S` scripts), and `cpack` (archive formats, Linux `DEB` and `RPM`, `External`, macOS `Bundle`, `DragNDrop`, and `productbuild`, Windows `WIX` v3 and v4, and cross-platform `NSIS`, `NSIS64`, and `IFW`).
- **Generators.** `Ninja`, `Ninja Multi-Config`, `Unix Makefiles`, `NMake Makefiles` on Windows, `Xcode` on macOS, `Visual Studio 17 2022`, and `Visual Studio 18 2026`.
- **Languages.** C, C++ (including C++20 and C++23 named modules with Ninja `dyndep`), Objective-C, Objective-C++, Fortran with `.mod` scanning, CUDA (NVCC and Clang, separable compilation, device linking), HIP (AMD ROCm, SPIR-V, and NVIDIA), Swift (`CMP0157` split compilation, `CMP0195`, `CMP0215`, `CMP0216`), `ASM`, `ASM_MASM`, `ASM_NASM`, Windows `RC`, and Qt `AUTOMOC`, `AUTOUIC`, and `AUTORCC`.
- **Interfaces.** Policies `CMP0000` to `CMP0226` (`CMP0000` to `CMP0065` always NEW, 161 active policies from `CMP0066` to `CMP0226`), Presets v13, File API (`codemodel` v2.12, `cache` v2, `toolchains` v1, `cmakeFiles` v1, `configureLog` v1), CPS 0.15.0, SPDX 3.0.1 SBOM, Instrumentation API v1, `cmake_diagnostic()`, SARIF 2.1.0, and `compile_commands.json`.

The Windows port converts console code pages through `encoding_rs` for process output and Ninja's Microsoft Visual C++ (MSVC) include prefix (ADR-055). Windows build instrumentation uses the audited process interface in `wefti-winproc` (ADR-056). On macOS, the file cache checks SDK directories for access control lists with `calcifer-macos-acl` before it reuses a protected directory listing (ADR-057). See [ADR-049 through ADR-057](docs/ADR.md#adr-049-native-windows-ccmake-console-backend).

The Windows RunCMake profile covers 366 suites. `FindPkgConfig` runs only on POSIX because `FindPkgConfig_IMPORTED_TARGET.cmake:80` expects a `lib*.a` archive. This assertion also fails in CMake 4.5.1 with MSVC.

### Native `wefti` workflow tools

Use the `wefti` name to opt in to native commands. `cmake --build` and `ctest` use their CMake 4.5.1 compatibility paths for byte-for-byte build and test output. See the full command and cache guides. [Native tooling](docs/TOOLING.md) · [Caching](docs/CACHING.md)

| Tool or flag | What it does | Guide |
| --- | --- | --- |
| `wefti build` | Build with the built-in Ninja 1.13.2 executor, written in safe Rust. Native `wefti --build` falls back to it for Ninja generators if the configured `ninja` is unavailable. Use `wefti shim install ninja` to add the optional `ninja` shim. | [Build](docs/TOOLING.md#build-with-the-built-in-ninja-executor) · [Shims](docs/TOOLING.md#run-cmake-through-shims-with-wefti-shim) |
| `wefti test` | Run tests with live progress. Use `--failed` to rerun failures, `--watch` to rebuild and test on changes, and `--repeat-until-fail N` to repeat tests. Use `--slow` to show the slowest tests and a duration histogram. | [Tests](docs/TOOLING.md#run-tests-with-wefti-test) |
| `wefti new` and `wefti init` | Create a C or C++ project in a named directory or the current directory. Use `--test` to add a sample test. | [New projects](docs/TOOLING.md#create-a-project-with-wefti-new-or-wefti-init) |
| `wefti env` | Detect toolchain variables. Print shell commands to set them, or apply them to one command with `--`. | [Toolchain environment](docs/TOOLING.md#toolchain-environment-with-wefti-env) |
| `wefti modernize` | Preview CMake rewrites. The concrete syntax tree preserves comments and whitespace outside the edits. By default, `--apply` writes edits only after both staged configurations pass `wefti diff-config`. | [Modernization](docs/TOOLING.md#modernize-cmake-files-with-wefti-modernize) |
| `wefti add` and `wefti remove` | Manage curated dependencies and `FetchContent` or `find_package()` declarations. The unified `wefti.lock` file uses the `wefti.lock.v1` schema. `--fetch-lock=frozen` checks FetchContent pins for Git commits and archive hashes. | [Dependencies](docs/TOOLING.md#manage-dependencies-with-wefti-add-and-wefti-remove) · [FetchContent locks](docs/TOOLING.md#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics) |
| `wefti sbom` and `wefti audit` | Write a deterministic software bill of materials (SBOM) in CycloneDX 1.6 or SPDX 3.0.1. Check pins, archive hashes, and Git mirrors offline. Opt in to a vulnerability check with `wefti audit --osv`. | [Inventory and audit](docs/TOOLING.md#dependency-inventory-and-audit) |
| `wefti cache remote`, `wefti cache pull`, and `wefti cache push` | Check the remote cache connection, restore a cache pack, and upload eligible cache entries. The `actions/setup-wefti` action runs on Node.js 24 and enables GitHub Actions Cache v2. | [Remote cache](docs/CACHING.md#cache-between-ci-jobs) · [CI setup](docs/TOOLING.md#ci-and-pre-commit) |
| `wefti explain` | Trace target flags, definitions, includes, dependency paths, `find_package()` rejections (`--find`, `why-not`), and generator expressions (`--eval`) in memory. Use `--targets` to list project targets and `--why-rebuilt` to see what changed between the last two configures | [TOOLING.md](docs/TOOLING.md#provenance-and-inspection-with-wefti-explain) |
| `wefti watch` | Configure again each time a CMake input file changes, with `--build` and `--test` to follow with a build and `ctest` | [TOOLING.md](docs/TOOLING.md#configure-again-on-every-save-with-wefti-watch) |
| `wefti self-update` and `wefti shim` | Update an install after a SHA-256 check, and make `cmake`, `ctest`, `cpack`, and `ccmake` run Wefti through a directory of links on `PATH` | [TOOLING.md](docs/TOOLING.md#update-with-wefti-self-update) |
| `wefti preset show <name>` | Show the resolved preset without configuring the project | [TOOLING.md](docs/TOOLING.md#inspect-presets-and-unused-definitions) |
| `wefti diff-config` | Compare build trees or portable snapshots across targets, compile, link, toolchain, packages, and cache. Use `--save` to write a snapshot | [TOOLING.md](docs/TOOLING.md#build-tree-comparison-with-wefti-diff-config) |
| `wefti unused` | Report unused packages, duplicate or empty `INTERFACE` links, and unused variables as text, JSON, or SARIF | [TOOLING.md](docs/TOOLING.md#unused-packages-links-and-variables-with-wefti-unused) |
| `wefti graph` | Print the target graph as a tree, DOT, Mermaid, or JSON, with cycle detection and `PUBLIC` link bloat checks | [TOOLING.md](docs/TOOLING.md#target-dependency-graphs-with-wefti-graph) |
| `wefti fmt` and `wefti lint` | Lossless concrete-syntax formatter and 12-rule static linter with automatic fixes (`--fix`, `--unsafe-fixes`, `--dry-run`, `--diff`), `.wefti.toml`, SARIF output, and `wefti-lsp` integration | [TOOLING.md](docs/TOOLING.md#lossless-formatting-and-static-linting) |
| `wefti verify` | Run `wefti` and a user-supplied CMake 4.5.1 binary side by side inside the isolated `wefti-verify` companion | [TOOLING.md](docs/TOOLING.md#side-by-side-parity-checks-with-wefti-verify) |
| `--export-compile-commands` | Write root `compile_commands.json` plus per-config `compile_commands_<Config>.json` on multi-config generators | [TOOLING.md](docs/TOOLING.md#multi-configuration-compile-databases) |
| Probe cache and replay | Cross-project verified probe cache, parallel probes, sound replay with toolchains, presets, `-C`, and `PreLoad.cmake`, a no-op configure, a Ninja generation skip, a Ninja fragment cache, plus `cache export` and `cache import` | [CACHING.md](docs/CACHING.md#probe-cache-archives) |
| `wefti doctor -B <dir>` | Detect stale `CMakeCache.txt` drift across compilers, toolchain files, launchers, and `CMAKE_PREFIX_PATH` | [CACHING.md](docs/CACHING.md#drift-checks) |
| `--profile`, `--hermetic`, `--fetch-lock`, `--diagnostics=rich` | Configure flame graphs, input audits, FetchContent lockfiles, and source-span terminal errors | [TOOLING.md](docs/TOOLING.md#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics) |
| `wefti-lsp` | Adds evaluated inlay hints and Go to Definition for imported targets, FetchContent sources, and bundled CMake modules. Code lenses show actions above target and `find_package()` declarations. The server also provides completion, formatting, lint fixes, evaluated hover, inactive-branch dimming, workspace references and rename, and `compile_commands.json` sync on save. | [Language server](docs/TOOLING.md#language-server) |
| VS Code, Zed, and Neovim | The VS Code extension opens a read-only target explanation in a Markdown tab. The extensions for VS Code, Cursor, Windsurf, and Zed find `wefti-lsp` automatically. The supplied Neovim hook enables inlay hints when the server supports them. | [VS Code and Zed](docs/TOOLING.md#vs-code-and-zed-extensions) · [Neovim](docs/TOOLING.md#neovim) |
| `wefti-api` | Embeddable Rust and WebAssembly engine | [wefti-api](crates/wefti-api/README.md) |

Native configure can suggest a correction for an unused `-D` variable when it finds one close match.

## Install

From version 0.3.0, prebuilt [GitHub Releases](https://github.com/wefti/wefti/releases) archives target `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-pc-windows-msvc`. Releases up to 0.2.2 have no Intel macOS or Windows ARM64 archive.

- **Linux and macOS.** `scripts/install.sh` checks SHA-256 sums and installs `bin/wefti`, `bin/wefti-lsp`, `bin/wefti-verify`, `share/cmake-4.5`, completions for Bash, Zsh, Fish, and PowerShell, and the `wefti(1)` and `ccmake(1)` man pages into `$HOME/.local` (or `$PREFIX`). Pass `--alias-cmake` to also symlink `cmake`, `ctest`, `cpack`, and `ccmake` to `wefti`, `--version <v>` to pin a release, `--from-source` to build locally, `--archive <path>` for a local tarball, `--force` to replace existing aliases, or `--uninstall` to remove installed files.
- **Windows.** `scripts/install.ps1` installs `bin\wefti.exe`, `bin\wefti-lsp.exe`, `bin\wefti-verify.exe`, `bin\wefti-shim.exe`, and `share\cmake-4.5` into `%LOCALAPPDATA%\wefti` (or `-Prefix <dir>`). Download the script to pass `-AliasCmake`, `-Version`, `-Archive`, `-Force`, or `-Uninstall`. If you extract the `.zip` archive manually, keep `bin` next to `share\cmake-4.5`.
- **Short URLs.** `https://wefti.dev/install.sh` and `https://wefti.dev/install.ps1` serve the two scripts. The older `raw.githubusercontent.com` URLs still work.
- **Package managers.** Run `brew install wefti/tap/wefti`, `scoop install wefti/wefti` (after `scoop bucket add wefti https://github.com/wefti/scoop-bucket`), or `winget install Wefti.Wefti`. The release workflow builds these manifests from the release checksums. See the [package manager guide](packaging/README.md).
- **Python.** `pip install wefti` installs `wefti` and `wefti-lsp` with the CMake data. `pip install wefti-cmake` adds `cmake`, `ctest`, `cpack`, and `ccmake`, so a `scikit-build-core` build runs Wefti.
- **GitHub Actions and pre-commit.** `uses: wefti/wefti/actions/setup-wefti@v0.4.0` installs Wefti and enables GitHub Actions Cache v2. The `wefti-fmt`, `wefti-fmt-fix`, and `wefti-lint` hooks check CMake files in each commit. [Editor guide](editors/README.md#pre-commit)
- **Container.** `docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:0.4.0 -S /work -B /work/build` configures a project in a container for `linux/amd64` or `linux/arm64`.
- **Nix.** Run `nix profile install github:wefti/wefti` to build from the root `flake.nix`. Use `github:wefti/wefti#wefti-dropin` to also install `cmake`, `ctest`, `cpack`, and `ccmake`.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/wefti/wefti wefti-cli`. Wefti 0.4.0 release binaries embed `share/cmake-4.5`. On first run, Wefti unpacks the data into its cache directory. If you build from source without `--features wefti-cli/embedded-data`, set `WEFTI_VENDORED_DATA_ROOT` to the data directory if Wefti cannot find it.
- **Provenance check.** Verify release archive provenance with `gh attestation verify wefti-<version>-<target>.tar.gz --repo wefti/wefti`.
- **Build from source.** Requires the Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml) (Rust 1.99.1) and Python 3. Run `scripts/install.sh --from-source` to install into `~/.local`, or `source env/env.sh && WEFTI_STAGE_PROFILE=release scripts/stage.sh` to populate `target/stage/`.
- **Upgrade and uninstall.** Run `wefti self-update` to upgrade. It checks the SHA-256 digest, tests the new binary, keeps the old files if a step fails, and prints the right command when a package manager owns the copy. You can also re-run the installer with your existing options. To use `cmake` without replacing a CMake install, run `wefti shim enable` and put the directory it prints first on `PATH`. Uninstalling leaves the local probe and FetchContent cache intact (`~/Library/Caches/wefti`, `$XDG_CACHE_HOME/wefti` or `~/.cache/wefti`, or `%LOCALAPPDATA%\wefti\cache`).

To install the VS Code extension from the release package, run `code --install-extension wefti-0.4.0.vsix`. For editor setup, see the [editor guide](editors/README.md) and the [language server guide](crates/wefti-lsp/README.md). For command-line setup and reference, see [shell completions](completions/README.md), [wefti(1)](docs/man/wefti.1), and [ccmake(1)](docs/man/ccmake.1).

## Modes and troubleshooting

The binary selects its persona from `argv[0]`.

| Executable name | Mode |
| --- | --- |
| `cmake`, `ccmake`, `ctest`, `cpack` | Compatibility mode. Flags, diagnostics, and exit codes match CMake 4.5.1, and native flags are rejected. |
| `wefti` | Native mode. Enables the probe cache, incremental replay, the no-op configure, the Ninja generation skip and fragment cache, drift checks, multi-config compile databases, and native subcommands. Build-time regenerations keep the native persona. |

Set `WEFTI_ORACLE_MODE=1` to force compatibility mode when invoking `wefti`. A `cmake` call can still reuse saved compiler checks when you set `WEFTI_PROBE_CACHE=on`. It gains nothing else, and `WEFTI_ORACLE_MODE=1` keeps even that off.

| Problem | Cause and fix |
| --- | --- |
| `cmake --version` prints Kitware's maintainer line | Another `cmake` is earlier on `PATH`. Run `type -a cmake` and place the `wefti` `bin` directory first. |
| `Could not find CMAKE_ROOT` | Keep `bin/wefti` next to `share/cmake-4.5`, or set `WEFTI_VENDORED_DATA_ROOT` to `share/cmake-4.5`. |
| `Unknown argument --profile` (or another native flag) | You invoked the binary as `cmake`. Use `wefti` for native subcommands and flags. |
| Output differs from CMake 4.5.1 | Run `wefti verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja` or retry with `WEFTI_ORACLE_MODE=1`, then file a [parity bug](https://github.com/wefti/wefti/issues/new?template=bug_report.yml). |
| Suspected stale probe or cache drift | Run `wefti doctor -B <build>` for toolchain drift, or set `WEFTI_PROBE_CACHE=verify` to verify probe hits against fresh runs. |
| A configure skipped work that it should have done | Set `WEFTI_NOOP=0` to turn off the no-op configure, `WEFTI_SKIP_GENERATION=0` to turn off the Ninja generation skip, or `WEFTI_INCREMENTAL_NINJA=0` to turn off the fragment cache. Run `wefti explain --why-rebuilt -B <build>` to compare the last two configures, then file a [parity bug](https://github.com/wefti/wefti/issues/new?template=bug_report.yml). |
| Probe cache stays at 0 entries | Run `wefti doctor`. On macOS, ensure `/usr/sbin` is on `PATH` for host fingerprinting. Unmodeled `CC` or `CXX` wrappers bypass storage safely. |
| `-G Ninja --hermetic=strict` rejects `ninja` | Set `WEFTI_HERMETIC_ALLOW_PROGRAMS="$(command -v ninja)"`. |

## Intentional differences and limits

- **No `cmake-gui`.** Graphical desktop setup is not included. Use `ccmake` on macOS, Linux, and Windows or editor tooling through `wefti-lsp`.
- **External tools for installers and verify.** CPack installer generators require the native packaging tool on the host (`pkgbuild` and `productbuild` on macOS, `makensis` for NSIS, `wix` or `candle` and `light` for WiX, and `binarycreator` for Qt IFW). `wefti verify` requires a user-supplied CMake 4.5.1 binary passed via `--oracle` or `WEFTI_ORACLE_CMAKE`.
- **Omitted legacy generators.** Supported generators are `Ninja`, `Ninja Multi-Config`, `Unix Makefiles`, `NMake Makefiles`, `Xcode`, `Visual Studio 17 2022`, and `Visual Studio 18 2026`. Legacy extra generators (CodeBlocks, CodeLite, Eclipse CDT4, Kate, Sublime Text 2) and older Makefile or Visual Studio 14 to 16 generators are omitted.
- **GPU and Swift CI coverage.** CUDA, HIP, and Swift target lowering and build-graph generation are implemented, while standard GitHub Actions runners lack GPU hardware and full Swift or HIP toolchains.
- **Reproducible archives.** `cmake -E tar` and CPack archive generators record uid 0 and gid 0 so archive bytes stay deterministic across machines.
- **`--version` line 2.** Line 1 prints `<tool> version 4.5.1`. Line 2 identifies the Wefti release as `wefti 0.4.0`.
- **In-process `try_compile`.** Probes execute through `wefti-build` instead of Ninja, Make, MSBuild, or xcodebuild so probes stay fast and traceable under `JournalHost`. MSBuild-only and Xcode-only attributes (`CMAKE_GENERATOR_TOOLSET`, `CMAKE_XCODE_ATTRIBUTE_*`) do not apply to probes.
- **`CMAKE_STRIP` install guard.** `cmake --install --strip` writes a strip rule only when `CMAKE_STRIP` is not a CMake false value (`OFF`, `NOTFOUND`, `strip-NOTFOUND`).
- **Windows ZIP aliases.** Extracting the Windows ZIP archive places `cmake.exe`, `ctest.exe`, `cpack.exe`, and `ccmake.exe` in `bin`, whereas `install.sh` and `install.ps1` create aliases only with `--alias-cmake` or `-AliasCmake`.

## Reproduce verification locally

Fetch the pinned CMake 4.5.1 oracle and stage a release build once.

```sh
source env/env.sh
scripts/fetch-oracle.sh
eval "$(scripts/fetch-oracle.sh --print-env)"
WEFTI_STAGE_PROFILE=release scripts/stage.sh
```

Run the core local gate or reproduce all local scorecard lanes.

```sh
scripts/gate.sh
scripts/reproduce-scorecard.sh --dry-run
```

[docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md#one-command-for-each-claim) lists the exact command for every verification suite, including `Tests/RunCMake`, the 20 independent black-box scenarios, large C++ projects, `vcpkg`, Conan, fuzzing, benchmarks, and WebAssembly checks.

## Documentation and licence

Browse the full documentation index in [docs/README.md](docs/README.md), or jump straight to [docs/TOOLING.md](docs/TOOLING.md), [docs/CACHING.md](docs/CACHING.md), [docs/FAQ.md](docs/FAQ.md), [docs/ENV_VARS.md](docs/ENV_VARS.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/ADR.md](docs/ADR.md) (71 architecture decision records), [docs/BUILD_WRITEUP.md](docs/BUILD_WRITEUP.md), [docs/PRIOR_ART.md](docs/PRIOR_ART.md), [CONTRIBUTING.md](CONTRIBUTING.md), or [SECURITY.md](SECURITY.md).

The five CMake-derived tables and help files listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) section 1 use `BSD-3-Clause`, and the bundled CMake 4.5.1 `Modules/`, `Templates/`, and rendered `Help/` files under `modules/` stay under `BSD-3-Clause` ([third_party/licences/CMake-BSD-3-Clause.txt](third_party/licences/CMake-BSD-3-Clause.txt)) with all original copyright notices intact. All other Rust and Python code in `crates/` and `tools/` is dual-licensed under either the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or the MIT License ([LICENSE-MIT](LICENSE-MIT)), at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in `wefti` is dual-licensed as above, without any additional terms or conditions.

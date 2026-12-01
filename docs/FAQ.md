# Wefti FAQ

Short answers about Wefti, the drop-in replacement for CMake 4.5.1.

## Contents

- [Is wefti a drop-in replacement for CMake 4.5.1 in Rust?](#is-wefti-a-drop-in-replacement-for-cmake-451-in-rust)
- [What is the difference between compatibility mode and native mode?](#what-is-the-difference-between-compatibility-mode-and-native-mode)
- [Which generators, languages, and CMake 4.5.1 interfaces are supported?](#which-generators-languages-and-cmake-451-interfaces-are-supported)
- [Does wefti work with vcpkg, Conan, find_package, and FetchContent?](#does-wefti-work-with-vcpkg-conan-find_package-and-fetchcontent)
- [How do the probe cache, portable archives, and drift checks work?](#how-do-the-probe-cache-portable-archives-and-drift-checks-work)
- [How does incremental configure replay work?](#how-does-incremental-configure-replay-work)
- [What native developer tools does wefti include?](#what-native-developer-tools-does-wefti-include)
- [How do I see why a configure ran, or configure again on every save?](#how-do-i-see-why-a-configure-ran-or-configure-again-on-every-save)
- [Does wefti include a language server, editor extensions, WebAssembly build, and Rust API?](#does-wefti-include-a-language-server-editor-extensions-webassembly-build-and-rust-api)
- [How do I use wefti in CI, pre-commit, Python builds, and containers?](#how-do-i-use-wefti-in-ci-pre-commit-python-builds-and-containers)
- [Does wefti use unsafe Rust or copied CMake C++ code, and what is the licence?](#does-wefti-use-unsafe-rust-or-copied-cmake-c-code-and-what-is-the-licence)
- [How do I install and update wefti, and alias cmake, ctest, cpack, and ccmake?](#how-do-i-install-and-update-wefti-and-alias-cmake-ctest-cpack-and-ccmake)
- [How do I upgrade from 0.2.x?](#how-do-i-upgrade-from-02x)
- [What is intentionally different or not implemented in wefti?](#what-is-intentionally-different-or-not-implemented-in-wefti)
- [How do I check parity on my project or report a bug?](#how-do-i-check-parity-on-my-project-or-report-a-bug)

## Is wefti a drop-in replacement for CMake 4.5.1 in Rust?

Yes. Wefti (said **WEF-tee**, `/ˈwɛfti/`) reads your existing `CMakeLists.txt` files, Presets v13 (`CMakePresets.json` and `CMakeUserPresets.json`), and `CMakeCache.txt`, then writes compatible build trees. It is written from scratch in safe Rust with no copied or translated CMake C++ code, and it never calls an upstream `cmake` binary at runtime.

On Unix, one program provides `cmake`, `ccmake`, `ctest`, `cpack`, and `wefti-lsp` through symbolic links. It picks the tool from the name you call it by (`argv[0]`). On Windows, the packages ship one `wefti.exe` engine with small Rust launchers for `cmake.exe`, `ctest.exe`, `cpack.exe`, `ccmake.exe`, and `wefti-lsp.exe`. A separate program, `wefti-verify`, runs side-by-side comparisons when you call `wefti verify`.

Wefti is not affiliated with Kitware. CMake is a trademark of Kitware, Inc.

## What is the difference between compatibility mode and native mode?

The name you call decides the mode.

- **Compatibility mode** applies to `cmake`, `ccmake`, `ctest`, `cpack`, or any call with `WEFTI_ORACLE_MODE=1`. Flags, output, diagnostics, and exit codes match CMake 4.5.1, within the [documented limits](#what-is-intentionally-different-or-not-implemented-in-wefti). Wefti rejects its own extra commands and flags here and writes none of its own files.
- **Native mode** applies to `wefti`. It turns on the persistent probe cache, parallel probes, incremental replay, the no-op configure, the Ninja generation skip, the Ninja fragment cache, drift checks, and `compile_commands.json` for each configuration. It also adds `explain`, `diff-config`, `unused`, `graph`, `fmt`, `lint`, `verify`, `doctor`, `cache`, `preset`, `watch`, `shim`, `self-update`, `--profile`, `--diagnostics=rich`, `--hermetic`, and `--fetch-lock`.

When a build of a native build directory runs configure again, it stays in native mode.

One setting crosses the line. If you call `cmake` with `WEFTI_PROBE_CACHE=on` (or `readwrite`, `readonly`, or `verify`), it reuses saved compiler checks and changes nothing else. `WEFTI_ORACLE_MODE=1` always turns that off.

## Which generators, languages, and CMake 4.5.1 interfaces are supported?

**Generators**

| Generator | Systems |
| --- | --- |
| `Ninja` and `Ninja Multi-Config` | macOS, Linux, and Windows |
| `Unix Makefiles` | macOS and Linux |
| `NMake Makefiles` | Windows |
| `Xcode` | macOS |
| `Visual Studio 17 2022` and `Visual Studio 18 2026` | Windows |

**Languages**

- C (C90 to C23) and C++, including C++20 and C++23 named modules with `CXX_MODULES` and Ninja `dyndep`
- Objective-C and Objective-C++
- Fortran with `.mod` scanning
- CUDA (NVCC and Clang, separable compilation, device linking)
- HIP (AMD ROCm, SPIR-V, and NVIDIA)
- Swift (`CMP0157` split compilation, `CMP0195`, `CMP0215`, `CMP0216`)
- `ASM`, `ASM_MASM`, `ASM_NASM`, and Windows `RC`
- Qt `AUTOMOC`, `AUTOUIC`, and `AUTORCC`

**Command-line tools**

- `cmake` covers configure, generate, `-P`, `-E`, `--build`, `--install`, `--workflow`, `--find-package`, `--preset`, `--sarif-output`, and `--debugger` (a Debug Adapter Protocol server over Unix sockets or Windows named pipes).
- `ccmake` is a terminal cache editor on macOS, Linux, and Windows.
- `ctest` covers parallel runs, the GNU make jobserver, fixtures, resources, labels, repeat modes, JUnit and dashboard XML, and `-S` scripts.
- `cpack` writes `TGZ`, `TXZ`, `TZST`, `TBZ2`, `TZ`, `TAR`, `STGZ`, `ZIP`, and `7Z` archives. It also supports `DEB` and `RPM` on Linux, `Bundle`, `DragNDrop`, and `productbuild` on macOS, `WIX` v3 and v4 on Windows, and `NSIS`, `NSIS64`, `IFW`, and `External`.

**Interfaces**

- Policies `CMP0000` to `CMP0226`. `CMP0000` to `CMP0065` are always `NEW`, and the 161 policies from `CMP0066` to `CMP0226` are active.
- Presets v13
- File API (`codemodel` v2.12, `cache` v2, `toolchains` v1, `cmakeFiles` v1, `configureLog` v1)
- CPS 0.15.0, SPDX 3.0.1 SBOM, and Instrumentation API v1
- `cmake_diagnostic()` with SARIF 2.1.0
- `compile_commands.json`

## Does wefti work with vcpkg, Conan, find_package, and FetchContent?

Yes. Wefti runs `vcpkg` toolchain files, Conan (`CMakeToolchain` and `CMakeDeps`), `find_package()`, and `FetchContent` directly. It ships the CMake 4.5.1 `Modules/`, `Templates/`, and rendered `Help/` under `share/cmake-4.5`. Incremental replay also stays on with `vcpkg` toolchains and Conan configure presets, because Wefti runs those setup files again each time and checks their effect.

## How do the probe cache, portable archives, and drift checks work?

A compiler check (a probe) is a small test such as `check_include_file` or `try_compile`. In native mode, Wefti keeps the results in a shared cache. Before it reuses one, it checks the SHA-256 digest of every input file, including the compiler, clang `.cfg` files, and GCC `specs`.

Wefti also runs simple compile probes in parallel, by default up to the smaller of 16 and your logical CPU count. `WEFTI_PROBE_JOBS` changes the number, up to 32, within the limits of your memory. It never runs `try_run` or `execute_process` ahead of time. In CI, `WEFTI_PROBE_CACHE=verify` checks each cached result against a fresh probe. You can also point `WEFTI_CACHE_REMOTE` at an HTTPS or S3 cache.

To share results between CI runners without a server, export them on one job and import them on the next.

```sh
wefti cache export probes.tar.gz
wefti cache import probes.tar.gz --sha256 <digest>
```

Always pass `--sha256` with a digest from a source you trust. Without it, Wefti stores the entries as untrusted and never uses them as cache hits.

Drift means that your compiler, toolchain file, launcher, or `CMAKE_PREFIX_PATH` changed after the first configure. A native configure warns you when it sees this, and `wefti doctor -B <build>` checks it without running any compiler. See [Caching](CACHING.md).

## How does incremental configure replay work?

When you configure a native build tree again, Wefti runs the directories that changed and replays the rest from `CMakeFiles/wefti/configure.v1.bin`. Toolchain files, configure presets, `-C` scripts, and `PreLoad.cmake` run again every time. If any of them behaves differently, Wefti stops replaying and runs the rest for real.

Replay is off for options such as `--fresh`, `--debugger`, `--trace*`, `--profile`, and `--hermetic`. See [the full list](ENV_VARS.md#incremental-replay).

With `Ninja` and `Ninja Multi-Config`, Wefti can also skip generation when no input of it changed. The first skip happens on the third configure of a new build tree. Set `WEFTI_SKIP_GENERATION=0` to turn this off. See [Ninja generation skip](CACHING.md#ninja-generation-skip).

When nothing changed at all, the no-op configure skips the evaluation of every listfile, and an edit that keeps every line number, such as a changed comment, still counts as unchanged. Set `WEFTI_NOOP=0` to turn it off. For a single-configuration `Ninja` build, the fragment cache also reuses the `build.ninja` text of each target that did not change. Set `WEFTI_INCREMENTAL_NINJA=0` to turn it off. See [No-op configure](CACHING.md#no-op-configure) and [Ninja fragment cache](CACHING.md#ninja-fragment-cache).

## What native developer tools does wefti include?

| Tool | What it does |
| --- | --- |
| `wefti explain` | Shows where flags, definitions, includes, dependencies, variables, and generator expressions come from, why `find_package()` rejected a package, and with `--why-rebuilt`, what changed between the last two configures |
| `wefti watch` | Configures again each time a CMake input file changes, and can build and test too |
| `wefti preset show` | Prints a resolved preset without configuring |
| `wefti diff-config <A> <B>` | Compares two build directories or presets, from Wefti or from CMake, without running `cmake` |
| `wefti unused` | Finds unused packages, duplicate links, and unused variables |
| `wefti graph` | Prints the target graph as a tree, Graphviz DOT, Mermaid, or JSON, and finds dependency cycles |
| `wefti fmt` | Formats CMake files without changing their meaning |
| `wefti lint` | Checks CMake files with 12 rules and can fix many findings |
| `wefti verify` | Compares Wefti with your own CMake 4.5.1 on copies of your project |
| `wefti doctor` | Finds a stale `CMakeCache.txt` |
| `wefti cache` | Inspects, clears, exports, and imports the probe cache |
| `wefti self-update` | Updates an install from the script or an archive to the newest release, after it checks the SHA-256 digest |
| `wefti shim` | Makes `cmake`, `ctest`, `cpack`, and `ccmake` run Wefti through links in one directory that you put on `PATH` |

Native mode also adds `--profile` flame graphs, `--hermetic` input checks, `--fetch-lock` lockfiles, rich errors that point at the source line, and a `compile_commands.json` for each configuration. [Tooling](TOOLING.md) has examples and every flag.

## How do I see why a configure ran, or configure again on every save?

After each native configure, Wefti writes a receipt to `CMakeFiles/wefti/why.v1.json` and keeps the one before it as `why.prev.v1.json`. The receipt records how the configure got its result, the listfiles it read, digests of the cache, and the environment variables that matter. It never copies a cache value. Compare the last two receipts with this command.

```sh
wefti explain --why-rebuilt -B build
```

To configure again each time you save a CMake file, run `wefti watch` in a terminal.

```sh
wefti watch -B build --build --test
```

It checks `CMakeLists.txt`, `*.cmake`, and the presets files every 300 ms, runs the configure, build, and `ctest` steps in order, and keeps watching after a failed configure. See [Why a configure ran](CACHING.md#why-a-configure-ran) and [`wefti watch`](TOOLING.md#configure-again-on-every-save-with-wefti-watch).

## Does wefti include a language server, editor extensions, WebAssembly build, and Rust API?

Yes.

- **Language server.** Run `wefti-lsp` or `wefti lsp`. It gives completion (installed packages in `find_package()`, targets in `target_link_libraries()`, and keys, preset names, and macros in `CMakePresets.json`), go to definition, references, rename, formatting, and all 12 lint rules with quick fixes. Release builds can also configure your project in memory. That adds hover with real values, dims `if()` branches that did not run, and writes `compile_commands.json` for `clangd` after each save. See [Language server](TOOLING.md#language-server).
- **Editors.** There are extensions for VS Code (also Cursor and Windsurf) and Zed that find `wefti-lsp` on their own, and setup files for Neovim and Helix. The VS Code extension also has a preset picker and configure debugging. The [editor guide](../editors/README.md) also covers Emacs, Sublime Text, and CLion.
- **Browser playground.** The [playground](https://wefti.github.io/wefti/playground.html) runs Wefti as WebAssembly with no backend server.
- **Rust API.** `wefti-api` runs configure and `explain` inside your own program. It also builds for `wasm32-unknown-unknown` and `wasm32-wasip1` with `default-features = false`, with no C dependencies. See [wefti-api](../crates/wefti-api/README.md).

## How do I use wefti in CI, pre-commit, Python builds, and containers?

On GitHub Actions, use [`setup-wefti`](../actions/setup-wefti/README.md). It installs a release, adds `cmake`, `ctest`, `cpack`, and `ccmake` aliases, and keeps the Wefti cache between jobs. The action sets `WEFTI_PROBE_CACHE=on`, so even a plain `cmake` call reuses saved compiler checks.

```yaml
- uses: wefti/wefti/actions/setup-wefti@v0.3.1
- run: wefti -S . -B build
- run: cmake --build build
```

For [pre-commit](https://pre-commit.com), the `.pre-commit-hooks.yaml` file of the repository gives the `wefti-fmt`, `wefti-fmt-fix`, and `wefti-lint` hooks. The [editor guide](../editors/README.md#pre-commit) shows the configuration.

For a Python project that builds with `scikit-build-core`, install the `wefti-cmake` wheel. It adds `cmake`, `ctest`, `cpack`, and `ccmake` commands that run Wefti, and it depends on the `wefti` wheel, so one `pip install` gets both. For a container, use the image `ghcr.io/wefti/wefti`, which has `wefti` as its entry point.

```sh
pip install wefti-cmake
docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest -S . -B build -G Ninja
```

All of these arrive with version 0.3.1, so the `v0.3.1` tag works after that release. See [Packaging](../packaging/README.md).

## Does wefti use unsafe Rust or copied CMake C++ code, and what is the licence?

Wefti has no copied or translated CMake C++ code. All 41 workspace crates forbid `unsafe` code, with one audited file for Windows process calls, `crates/wefti-winproc/src/ffi.rs` ([ADR-056](ADR.md#adr-056-windows-process-ffi-for-direct-build-instrumentation-wefti-winproc)). Some outside Rust crates such as `rustix` and `memchr` use `unsafe` internally, and the native binary links zstd 1.5.7 and liblzma 5.8 statically.

The Rust and Python code in `crates/` and `tools/` is licensed `MIT OR Apache-2.0`. The bundled CMake 4.5.1 `Modules/`, `Templates/`, `Help/`, and five derived tables stay under `BSD-3-Clause` with their copyright notices. See [Prior art](PRIOR_ART.md) and [Third-party notices](../THIRD_PARTY_NOTICES.md).

## How do I install and update wefti, and alias cmake, ctest, cpack, and ccmake?

On Linux or macOS, this installs Wefti into `~/.local`.

```sh
curl -fsSL https://wefti.github.io/wefti/install.sh | bash
```

On Windows, run this in PowerShell 5.1 or newer.

```powershell
irm https://wefti.github.io/wefti/install.ps1 | iex
```

The installer adds `wefti`, `wefti-lsp`, `wefti-verify`, the CMake data in `share/cmake-4.5`, and shell completions. On Windows it also adds `wefti-shim.exe`. On Linux and macOS it also adds the `wefti(1)` and `ccmake(1)` manual pages.

- **Update.** Run `wefti self-update`. It checks the SHA-256 digest of the new archive, tests the new binary, and keeps the old files if anything fails. If Homebrew, Scoop, WinGet, Nix, or pip owns the copy, it prints the command of that tool and stops.
- **Replace CMake.** Add `-s -- --alias-cmake` after `bash`, or download `install.ps1` and run `.\install.ps1 -AliasCmake`. On Linux and macOS, put `~/.local/bin` first on `PATH`. To keep the install directory unchanged, run `wefti shim enable` and put the shim directory first on `PATH` instead.
- **Set up your shell.** `--wire-shell` adds `PATH` and completions to zsh and prints the lines for bash and fish. On Windows, the options are `-AddToPath` and `-WireShell`.
- **Verify a download.** Run `gh attestation verify wefti-<version>-<target>.tar.gz --repo wefti/wefti`.
- **Uninstall.** Run `scripts/install.sh --uninstall` or `install.ps1 -Uninstall`. Delete the cache directory yourself if you want the space back.

Package managers work too.

| Manager | Command |
| --- | --- |
| Homebrew | `brew install wefti/tap/wefti` |
| Scoop | `scoop bucket add wefti https://github.com/wefti/scoop-bucket`, then `scoop install wefti/wefti` |
| WinGet | `winget install Wefti.Wefti` |
| Nix | `nix profile install github:wefti/wefti` |
| `cargo-binstall` | `cargo binstall --git https://github.com/wefti/wefti wefti-cli` |
| PyPI (from 0.3.1) | `pip install wefti` |
| Container (from 0.3.1) | `docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest --version` |
| From source | `git clone https://github.com/wefti/wefti.git && cd wefti && scripts/install.sh --from-source` |

Homebrew, Scoop, WinGet, and Nix keep `cmake`, `ctest`, `cpack`, and `ccmake` off `PATH`, so they do not clash with an installed CMake. Use `github:wefti/wefti#wefti-dropin` with Nix to get those four too. `cargo-binstall` installs only the program, so point `WEFTI_VENDORED_DATA_ROOT` at the `share/cmake-4.5` directory of a release archive, unless the build has the `embedded-data` feature, which unpacks a built-in copy into the cache directory. A source build needs Rust 1.99.1 and Python 3.

From version 0.3.0, releases cover `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `aarch64-pc-windows-msvc`. Releases up to 0.2.2 have no Intel macOS or Windows ARM64 archive. See [Packaging](../packaging/README.md).

## How do I upgrade from 0.2.x?

Version 0.3.0 renamed the project from `rcmake` to `wefti`, and the old names no longer work ([ADR-062](ADR.md#adr-062-permanent-project-brand-rename-to-wefti-wefti)). Do these steps once.

1. Uninstall 0.2.x, or install the new version into a new prefix.
2. Rename `.rcmake.toml` to `.wefti.toml`.
3. Rename each `RCMAKE_*` environment variable to `WEFTI_*`, for example `WEFTI_PROBE_CACHE`.
4. Install the `wefti` editor extensions. The package names are `wefti` (Homebrew, Scoop, and Nix) and `Wefti.Wefti` (WinGet).

Build tree data now lives in `CMakeFiles/wefti/` and the shared cache in a `wefti` directory. As a result, your first configure after the upgrade takes as long as a cold one. You can delete the old cache directory.

## What is intentionally different or not implemented in wefti?

- **No `cmake-gui`.**
- **Installer tools.** CPack installer generators call the tool on your system (`pkgbuild` and `productbuild`, `makensis`, `wix` or `candle` and `light`, `binarycreator`). `wefti verify` needs your own CMake 4.5.1.
- **Old and niche generators.** CodeBlocks, CodeLite, Eclipse CDT4, Kate, Sublime Text 2, the `MSYS`, `MinGW`, `Borland`, and `Watcom` Makefiles, `Green Hills MULTI`, `FASTBuild`, and Visual Studio 14 to 16 are not included.
- **GPU and Swift testing.** Wefti generates CUDA, HIP, and Swift builds, but standard CI runners have no GPU and no full Swift or HIP toolchain.
- **Reproducible archives.** `cmake -E tar` and CPack record user and group 0, so the output is the same every time.
- **`try_compile`.** Wefti builds probes itself instead of calling Ninja, Make, MSBuild, or xcodebuild. Settings that only those IDE tools read (`CMAKE_GENERATOR_TOOLSET`, `CMAKE_XCODE_ATTRIBUTE_*`) do not affect probes.
- **`--version`.** Line 1 reads `<tool> version 4.5.1` and line 2 names the Wefti version, such as `wefti 0.3.0`.
- **`cmake --install --strip`.** The strip step appears only when `CMAKE_STRIP` is not a false value.

## How do I check parity on my project or report a bug?

Let Wefti and CMake 4.5.1 configure copies of your project and compare the results.

```sh
wefti verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja
```

It compares the configure status, File API codemodel, `CMakeCache.txt`, `compile_commands.json`, and the Ninja dry run. You can also compare two existing build trees with `wefti diff-config`, turn off Wefti extras with `WEFTI_ORACLE_MODE=1`, or check cached probes with `WEFTI_PROBE_CACHE=verify`.

If you find a difference, send it with the [parity bug form](https://github.com/wefti/wefti/issues/new?template=bug_report.yml). The [compatibility report](https://wefti.github.io/wefti/dashboard.html) shows what is already tracked.

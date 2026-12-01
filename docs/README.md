# wefti documentation

Use this index to find guides, flag references, architecture notes, and verification details for `wefti` 0.3.0.

## Contents

- [Getting started](#getting-started)
- [Native tooling and workflows](#native-tooling-and-workflows)
- [Compatibility and caching](#compatibility-and-caching)
- [Architecture and design](#architecture-and-design)
- [Verification and contributing](#verification-and-contributing)
- [Website and references](#website-and-references)

## Getting started

- [README](../README.md). Overview, quick start, release scorecard, and install options.
  - [Quick start](../README.md#quick-start)
  - [Install](../README.md#install)
  - [Modes and troubleshooting](../README.md#modes-and-troubleshooting)
  - [Intentional differences and limits](../README.md#intentional-differences-and-limits)
- [FAQ](FAQ.md). Direct answers on CMake 4.5.1 parity, generators, package managers, caching, native tools, and limits.
  - [Compatibility mode versus native mode](FAQ.md#what-is-the-difference-between-compatibility-mode-and-native-mode)
  - [Generators, languages, and interfaces](FAQ.md#which-generators-languages-and-cmake-451-interfaces-are-supported)
  - [Intentional differences and limits](FAQ.md#what-is-intentionally-different-or-not-implemented-in-wefti)
- [Shell completions](../completions/README.md). Setup for Bash, Zsh, Fish, and PowerShell.
- Manual pages for [wefti(1)](man/wefti.1) and [ccmake(1)](man/ccmake.1).

## Native tooling and workflows

- [Native developer tooling](TOOLING.md). Complete guide to opt-in `wefti` workflow commands.
  - [`wefti explain`](TOOLING.md#provenance-and-inspection-with-wefti-explain) for flags, definitions, includes, dependency paths, `find_package`, and generator expressions
  - [`wefti preset show`](TOOLING.md#inspect-presets-and-unused-definitions) for resolved preset values
  - [`wefti diff-config`](TOOLING.md#build-tree-comparison-with-wefti-diff-config) for build directory, preset, and portable snapshot comparison
  - [`wefti unused`](TOOLING.md#unused-packages-links-and-variables-with-wefti-unused) for unused packages, duplicate links, and unused variables
  - [`wefti graph`](TOOLING.md#target-dependency-graphs-with-wefti-graph) for target dependency trees, DOT, Mermaid, cycles, and `PUBLIC` link bloat
  - [`wefti fmt` and `wefti lint`](TOOLING.md#lossless-formatting-and-static-linting) for lossless formatting, 12 lint rules with `--fix`, and `.wefti.toml`
  - [`wefti verify`](TOOLING.md#side-by-side-parity-checks-with-wefti-verify) for isolated parity checks with `wefti-verify`
  - [Multi-configuration compile databases](TOOLING.md#multi-configuration-compile-databases)
  - [`ccmake` and `--debugger` DAP server](TOOLING.md#interactive-cache-editor-and-dap-debugger)
  - [Profiling, hermetic audits, and FetchContent lockfiles](TOOLING.md#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics)
  - [Install channels and release targets](TOOLING.md#install-channels-and-release-targets) for the six release archives and package managers
- [Language server setup](../crates/wefti-lsp/README.md). Editor guides for VS Code, Neovim, Helix, Zed, Emacs, and CLion, and the `[lsp]` settings.
- [VS Code extension](../editors/vscode/README.md) and [Zed extension](../editors/zed/README.md). First-party editor extensions for `wefti-lsp` and the `wefti` debugger.
- [Package managers](../packaging/README.md). Homebrew, Scoop, WinGet, Nix, and `cargo-binstall`.
- [Embedded Rust and WebAssembly API](../crates/wefti-api/README.md). Embed configure and `explain` inside your own Rust program.

## Compatibility and caching

- [Caching, replay, and drift detection](CACHING.md). Portable probe caches, sound incremental replay, and stale cache tracking.
  - [Probe cache archives](CACHING.md#probe-cache-archives) for `wefti cache export` and `wefti cache import`
  - [CI recipe with `actions/cache`](CACHING.md#ci-recipe-with-actionscache)
  - [Incremental configure replay](CACHING.md#incremental-configure-replay) under toolchains, presets, `-C`, and `PreLoad.cmake`
  - [Drift checks](CACHING.md#drift-checks) for `wefti doctor -B <dir>` and warm-configure warnings
- [Environment variables](ENV_VARS.md). Complete `WEFTI_*` reference and precedence rules.
  - [Configure, probe cache, and incremental replay](ENV_VARS.md#configure-probe-cache-and-incremental-replay)
  - [Remote probe cache](ENV_VARS.md#remote-probe-cache)
  - [FetchContent, hermetic checks, and archive extraction](ENV_VARS.md#fetchcontent-hermetic-checks-and-archive-extraction)
  - [Command-line output, CPack, and data discovery](ENV_VARS.md#command-line-output-cpack-and-data-discovery)
  - [Parity verification and conformance harness](ENV_VARS.md#parity-verification-and-conformance-harness)

## Architecture and design

- [Architecture](ARCHITECTURE.md). Execution pipeline, resolution layers, all 41 crates, `Host` trait, and native stack guard.
  - [Execution pipeline](ARCHITECTURE.md#execution-pipeline)
  - [Workspace crate map](ARCHITECTURE.md#workspace-crate-map)
  - [The `Host` abstraction](ARCHITECTURE.md#the-host-abstraction)
  - [CMake 4.5.1 invariants](ARCHITECTURE.md#cmake-451-invariants)
  - [Native stack use](ARCHITECTURE.md#native-stack-use)
- [Architecture decision records](ADR.md). 62 ADRs documenting storage, generators, host isolation, replay checkpoints, `ccmake`, DAP, Windows launcher shims, native tooling, and the `wefti` rename.
- [Prior art and dependency licence log](PRIOR_ART.md). Vendored CMake 4.5.1 assets, direct Rust dependencies, archive codecs, and Windows libraries.
  - [Vendored third-party assets](PRIOR_ART.md#vendored-third-party-assets)
  - [Direct third-party dependencies](PRIOR_ART.md#direct-third-party-dependencies)
  - [Internal workspace crates](PRIOR_ART.md#internal-workspace-crates)

## Verification and contributing

- [Build write-up](BUILD_WRITEUP.md). Differential oracle methodology, hard bugs uncovered, frozen scorecard, and reproduction commands.
  - [The differential oracle method](BUILD_WRITEUP.md#the-differential-oracle-method)
  - [Hard bugs differential testing exposed](BUILD_WRITEUP.md#hard-bugs-differential-testing-exposed)
  - [Scorecard and limitations](BUILD_WRITEUP.md#scorecard-and-limitations)
  - [One command for each claim](BUILD_WRITEUP.md#one-command-for-each-claim)
- [My early reflections](REFLECTIONS.md). Early seven-day build log (through v0.2.2), token burn ledger, model roles, delegation loops, and takeaways.
- [Contributing](../CONTRIBUTING.md). Coding standards, clean-room boundary, and local gate commands.
- [Contributors](../CONTRIBUTORS.md). Maintainers and attributions.
- [Security policy](../SECURITY.md). Vulnerability reporting process.
- [Third-party notices](../THIRD_PARTY_NOTICES.md). Full attribution and licence texts.

## Website and references

- [Website overview](https://wefti.github.io/wefti/). Product summary, CMake 4.5.1 comparison, and common questions.
- [Browser playground](https://wefti.github.io/wefti/playground.html). Run configure, Ninja generation, diagnostics, and `wefti explain` in WebAssembly.
- [Compatibility report](https://wefti.github.io/wefti/dashboard.html). Interactive results across `Tests/RunCMake`, large C++ projects, `vcpkg`, holdout, and benchmarks.
- Machine-readable references at [site/llms.txt](../site/llms.txt), [llms.txt](https://wefti.github.io/wefti/llms.txt), and [llms-full.txt](https://wefti.github.io/wefti/llms-full.txt).

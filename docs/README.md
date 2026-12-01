# Wefti documentation

Wefti is a drop-in replacement for CMake 4.5.1. Start with the README, then pick the guide for your task.

## Start here

- [README](../README.md). What Wefti is, a [quick start](../README.md#quick-start), and [how to install it](../README.md#install).
- [FAQ](FAQ.md). Short answers about [the two modes](FAQ.md#what-is-the-difference-between-compatibility-mode-and-native-mode), [generators and languages](FAQ.md#which-generators-languages-and-cmake-451-interfaces-are-supported), and [limits](FAQ.md#what-is-intentionally-different-or-not-implemented-in-wefti).
- [Troubleshooting](../README.md#modes-and-troubleshooting) and [differences from CMake](../README.md#intentional-differences-and-limits).

## Set up your tools

- [Install packages](../packaging/README.md). Homebrew, Scoop, WinGet, Nix, `cargo-binstall`, and Python wheels.
- [GitHub Action](../actions/setup-wefti/README.md). Install Wefti in CI with `setup-wefti`.
- [Editors and pre-commit](../editors/README.md). VS Code, Zed, Neovim, Helix, Emacs, Sublime Text, and CLion.
- [Language server settings](../crates/wefti-lsp/README.md).
- [Shell completions](../completions/README.md). Bash, Zsh, Fish, and PowerShell.
- Manual pages for [wefti(1)](man/wefti.1) and [ccmake(1)](man/ccmake.1).

## Use Wefti

- [Tooling](TOOLING.md). Every command that Wefti adds to CMake.
  - [`wefti explain`](TOOLING.md#provenance-and-inspection-with-wefti-explain) shows where a flag, definition, or dependency comes from.
  - [`wefti preset show`](TOOLING.md#inspect-presets-and-unused-definitions) prints a resolved preset.
  - [`wefti diff-config`](TOOLING.md#build-tree-comparison-with-wefti-diff-config) compares two build trees.
  - [`wefti unused`](TOOLING.md#unused-packages-links-and-variables-with-wefti-unused) finds unused packages, links, and variables.
  - [`wefti graph`](TOOLING.md#target-dependency-graphs-with-wefti-graph) draws the target graph.
  - [`wefti fmt` and `wefti lint`](TOOLING.md#lossless-formatting-and-static-linting) format and check your CMake files.
  - [`wefti verify`](TOOLING.md#side-by-side-parity-checks-with-wefti-verify) compares Wefti with CMake 4.5.1 on your project.
- [Caching](CACHING.md). [Share compiler checks](CACHING.md#probe-cache-archives), [replay unchanged work](CACHING.md#incremental-configure-replay), and [catch stale build trees](CACHING.md#drift-checks).
- [Environment variables](ENV_VARS.md). Every `WEFTI_*` variable.
- [Rust and WebAssembly API](../crates/wefti-api/README.md). Run configure and `explain` inside your own program.

## How it works

- [Architecture](ARCHITECTURE.md). The pipeline, the crates, and how Wefti is tested.
- [Architecture decision records](ADR.md). Why each major design choice was made.
- [Prior art and licences](PRIOR_ART.md). Vendored CMake files and third-party dependencies.
- [Build write-up](BUILD_WRITEUP.md). The testing method, the hard bugs it found, and how to reproduce the results.
- [My early reflections](REFLECTIONS.md). A log of the first seven days of the build.

## Contribute

- [Contributing](../CONTRIBUTING.md)
- [Contributors](../CONTRIBUTORS.md)
- [Security policy](../SECURITY.md)
- [Third-party notices](../THIRD_PARTY_NOTICES.md)

## On the web

- [Website](https://wefti.github.io/wefti/)
- [Browser playground](https://wefti.github.io/wefti/playground.html)
- [Compatibility report](https://wefti.github.io/wefti/dashboard.html)
- Text for AI tools in [llms.txt](https://wefti.github.io/wefti/llms.txt) and [llms-full.txt](https://wefti.github.io/wefti/llms-full.txt). The source is [site/llms.txt](../site/llms.txt).

# Native developer tooling

Invoking the binary as `rcmake` unlocks opt-in diagnostic, formatting, linting, comparison, and verification commands. Compatibility mode (`cmake`, `ccmake`, `ctest`, `cpack`, or `RCMAKE_ORACLE_MODE=1`) rejects these subcommands and flags and writes no native metadata files. Build-time regenerations of a native build directory preserve the native persona automatically.

## Contents

- [Provenance and inspection with rcmake explain](#provenance-and-inspection-with-rcmake-explain)
- [Inspect presets and unused definitions](#inspect-presets-and-unused-definitions)
- [Build tree comparison with rcmake diff-config](#build-tree-comparison-with-rcmake-diff-config)
- [Unused packages, links, and variables with rcmake unused](#unused-packages-links-and-variables-with-rcmake-unused)
- [Target dependency graphs with rcmake graph](#target-dependency-graphs-with-rcmake-graph)
- [Lossless formatting and static linting](#lossless-formatting-and-static-linting)
- [Side-by-side parity checks with rcmake verify](#side-by-side-parity-checks-with-rcmake-verify)
- [Multi-configuration compile databases](#multi-configuration-compile-databases)
- [Interactive cache editor and DAP debugger](#interactive-cache-editor-and-dap-debugger)
- [Profiling, hermetic audits, FetchContent lockfiles, and diagnostics](#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics)
- [Language server](#language-server)
- [VS Code and Zed extensions](#vs-code-and-zed-extensions)
- [Install channels and release targets](#install-channels-and-release-targets)
- [Rust and WebAssembly API](#rust-and-webassembly-api)

## Provenance and inspection with `rcmake explain`

`rcmake explain` evaluates a configured build directory in memory without spawning external processes or modifying files on disk. Pass `-B <build>` if the build directory is not the current directory, `--json` for structured `rcmake-explain-v1` output, or `--color=auto`, `--color=always`, or `--color=never`.

Use `rcmake explain --targets -B build` to list project targets with their type and source directory. The command reads a current File API reply or evaluates the project in memory. Use `--config` to select a configuration, `--all` to include imported, utility, and synthetic targets, and `--json` for structured output.

### Target and variable provenance

Query a target to trace where its compile options, preprocessor definitions, include directories, and link libraries originate across `PRIVATE`, `PUBLIC`, and `INTERFACE` usage chains. Query a variable to trace every write across listfiles, functions, macros, cache entries, and `-D` options. Narrow a target query with one typed filter (`--flag`, `--define`, `--include`, `--dep`, or `--filter`) and optional `--config <cfg>`.

```sh
rcmake explain app -B build
rcmake explain app -B build --flag -O2 --config Release
rcmake explain app -B build --define USE_TLS
rcmake explain app -B build --include /opt/local/include
rcmake explain app -B build --dep zlib --config Release
rcmake explain CMAKE_CXX_FLAGS -B build --var
```

Use `--flag=--sysroot=...` when a flag starts with `--`. Dependency path searches (`--dep`) cover link and order-only edges and stop at 16 paths, depth 32, or 20,000 edges, reporting when the search is capped.

### Package lookup diagnosis

Inspect how `find_package()` resolved a dependency or why it rejected candidate config files.

```sh
rcmake explain --find OpenSSL -B build
rcmake explain why-not Boost -B build --all-candidates
```

When a fresh native trace exists at `CMakeFiles/rcmake/find-trace.v1.json`, `rcmake explain` reads it directly. Otherwise it re-evaluates the project in memory. Pass `--call <n>` (1-based) when a project calls `find_package()` for the same package more than once, or `--fresh` to ignore a saved trace.

### Generator expression evaluation

Evaluate an arbitrary generator expression or a target property against a configured build directory and inspect each intermediate step.

```sh
rcmake explain --eval '$<$<CONFIG:Debug>:-DTRACE>' -B build --config Debug
rcmake explain app --eval-property COMPILE_OPTIONS -B build --lang CXX --no-steps
```

Wrap expressions in single quotes so the shell does not expand `$<`, or pass `@<file>` to read up to 64 KiB from disk. Context overrides accept `--target <name>`, `--config <cfg>`, `--lang <lang>`, `--link-lang <lang>`, `--directory <dir>`, `--link`, `--command-config <cfg>`, and `--output-config <cfg>`.

## Inspect presets and unused definitions

Run `rcmake preset show <name> -S .` to inspect a preset without configuring the project. It resolves includes, inheritance, macros, and conditions. The output hides sensitive environment and cache values by default. Use `--json` for structured output.

During native configure, an unused `-D` definition can get a spelling hint when the name has one close match. Compatibility mode uses the CMake 4.5.1 diagnostic.

## Build tree comparison with `rcmake diff-config`

`rcmake diff-config` compares two configured build directories produced by either `rcmake` or official `cmake` without invoking `cmake`. It reads CMake File API replies, `CMakeCache.txt`, `compile_commands.json`, and saved native find traces.

```sh
rcmake diff-config build-main build-pr
rcmake diff-config --preset debug --preset release -S . --only compile,link
rcmake diff-config build-a build-b --config Debug:Release --target app --json
```

Use `rcmake diff-config --save snapshot.json build-main` to save a portable snapshot. Compare it with a live build directory or a second snapshot on another machine.

Use `--only` with any comma-separated subset of `targets`, `compile`, `link`, `toolchain`, `packages`, and `cache`. Control cache noise with `--cache key` (default), `--cache all`, or `--cache none`, and keep absolute paths with `--no-normalize`.

Complete target, compile, and link diffs need CMake File API replies. Run `--prepare` before configuring to plant the four stateless File API query files (`codemodel-v2`, `cache-v2`, `toolchains-v1`, `cmakeFiles-v1`) into one or more build directories.

```sh
rcmake diff-config --prepare build-main build-pr
```

`rcmake diff-config` exits with code 0 when no differences are found and all requested sections have complete evidence, code 1 when differences exist, and code 2 on invalid arguments or incomplete File API evidence.

## Unused packages, links, and variables with `rcmake unused`

`rcmake unused` configures the project again in memory and reports what the project declares but does not use. It writes no files to the build tree and starts no subprocesses. It reads `CMakeCache.txt` from `-B <build>` (default: the current directory), or evaluates `-S <source>` when the build directory has no cache.

```sh
rcmake unused -B build
rcmake unused -B build --only packages,links,vars --deny
rcmake unused -B build --sarif > rcmake-unused.sarif
```

| Group | Category ID | What it reports |
| --- | --- | --- |
| `packages` | `unused_package` | A package that `find_package()` found but the project does not use |
| `packages` | `optional_not_found` | An optional package that was not found (only with `--include-optional`) |
| `links` | `duplicate_link` | A target that links the same target more than once |
| `links` | `empty_interface_link` | A link to an in-tree `INTERFACE` library that has no usage requirements |
| `vars` | `unused_variable` | A project-local variable that no code reads |

The default groups are `packages,links`. Select groups with `--only`, for example `--only vars`. The command reports a finding only when the recorded evaluation proves it. A reference in any project listfile, including a branch that did not run, keeps the item out of the report.

Output is terminal text by default. Use `--json` for one `rcmake-unused-v1` report or `--sarif` for a SARIF 2.1.0 log (one rule per category, level `warning`). `--json` and `--sarif` cannot be combined. The command exits with code 0 when the analysis completes, code 1 when the configure fails or `--deny` is set and there are findings, and code 2 on invalid arguments or a missing build or source directory.

## Target dependency graphs with `rcmake graph`

`rcmake graph` configures the project again in memory and prints the target dependency graph. Like `rcmake unused`, it does not change the build tree and accepts `-B` and `-S`.

```sh
rcmake graph -B build                                 # tree view of all targets
rcmake graph -B build --target app --format dot -o app.dot
rcmake graph -B build --target zlib --reverse          # targets that depend on zlib
rcmake graph -B build --cycles-only
rcmake graph -B build --highlight-public-bloat --check-headers
```

- **Formats.** `--format tree` (default), `dot` (Graphviz), `mermaid`, or `json` (schema `rcmake-graph-v1`). Use `-o <file>` to write to a file.
- **Selection.** `--target <name>` shows one target and its dependencies, and `--reverse` shows its dependents instead. `--depth <N>` limits the levels, `--config <cfg>` selects a configuration, and `--no-external` omits `IMPORTED` targets and external libraries.
- **Cycle detection.** The command finds cycles with Tarjan's algorithm and marks each cycle as legal or illegal. CMake accepts only link cycles of static libraries, and a cycle that contains an `add_dependencies()` edge is always illegal. `--cycles-only` shows only the targets in cycles.
- **`PUBLIC` bloat analysis.** `--highlight-public-bloat` marks `PUBLIC` links that could be `PRIVATE`: a `PUBLIC` link on an executable without `ENABLE_EXPORTS`, a library with no consumers that no export set contains, and an edge with a high transitive fanout. `--check-headers` also reads public headers and marks a `PUBLIC` link when no public header includes a header of the dependency.

The command reads at most 50,000 nodes and 500,000 edges. It exits with code 0 when it writes the graph, code 1 when the configure fails or the target or configuration is unknown, and code 2 on invalid arguments or a missing build or source directory.

## Lossless formatting and static linting

`rcmake fmt` and `rcmake lint` share one concrete-syntax parser, discovery engine, and `.rcmake.toml` configuration with `rcmake-lsp`. Recursive discovery skips `.git`, `.hg`, `.svn`, `.bzr`, `CMakeFiles`, `Testing`, nested build trees, AppleDouble `._*` files, symbolic links, and project `exclude` patterns.

### Formatting with `rcmake fmt`

`rcmake fmt` edits only whitespace and optional ASCII command identifier case. Before writing any file, an independent verifier confirms AST equivalence, unchanged protected tokens, and preserved comment attachment. In-place formatting refuses to overwrite direct symbolic link operands.

```sh
rcmake fmt                         # format project in place
rcmake fmt --check                 # exit 1 if any file needs formatting
rcmake fmt --diff                  # print unified diffs without writing
rcmake fmt --stdin --stdin-filepath cmake/deps.cmake < cmake/deps.cmake
```

### Static analysis with `rcmake lint`

`rcmake lint` checks `CMakeLists.txt` and `*.cmake` files against 12 built-in static rules. The "Automatic fix" column shows the fix class. `safe` fixes keep the configure behavior (or remove a no-op). `unsafe` fixes can change the configure behavior.

| Rule ID | Default severity | What it catches | Automatic fix |
| --- | --- | --- | --- |
| `undefined-variable` | `warning` | Variable reference is unset or likely misspelled | `unsafe` (rename to the close match) |
| `glob-without-configure-depends` | `warning` | `file(GLOB)` or `file(GLOB_RECURSE)` feeding target sources omits `CONFIGURE_DEPENDS` | `safe` (insert `CONFIGURE_DEPENDS`) |
| `single-config-condition` | `warning` | Condition inspects `CMAKE_BUILD_TYPE` without a single-config generator guard | None |
| `unguarded-build-type` | `warning` | Unconditional assignment or `FORCE` cache overwrite masks `CMAKE_BUILD_TYPE` | `unsafe` (remove `FORCE`) |
| `directory-options` | `note` | Directory-wide legacy commands (`include_directories`, `link_libraries`, `add_definitions`) affect all targets in scope | None |
| `obsolete-command` | `warning` | Obsolete or removed commands and unsupported `cmake_minimum_required` versions | `unsafe` (replacement command or higher version) |
| `old-policy` | `warning` | Policy set to `OLD` via `cmake_policy(SET CMPnnnn OLD)` | `unsafe` (set to `NEW`) |
| `fragile-if-expansion` | `warning` | Unquoted variable expansion in `if()` or `elseif()` where empty or list values break arity | `safe` (quote the operand) |
| `legacy-block-end-args` | `warning` | Arguments repeated inside `else()`, `endif()`, `endforeach()`, `endwhile()`, `endfunction()`, or `endmacro()` | `safe` (remove the arguments) |
| `deprecated-link-scope` | `warning` | `LINK_PUBLIC` or `LINK_PRIVATE` in `target_link_libraries()` (`CMP0023`) | `safe` or `unsafe` (replace with `PUBLIC` or `PRIVATE`) |
| `redundant-fatal-error` | `note` | `FATAL_ERROR` in `cmake_minimum_required()`, which CMake ignores | `safe` (remove `FATAL_ERROR`) |
| `redundant-policy-pin` | `note` | `cmake_policy(SET CMPnnnn NEW)` for a policy that the active policy version already sets to `NEW` | `safe` (remove the command) |

The `deprecated-link-scope` fix is `safe` only when the linted files create the target, no call uses the plain signature for it, no argument contains `$`, and no external include or macro is in scope. In all other cases the fix is `unsafe`.

Run `rcmake lint --list-rules` to print all rules, `--deny-warnings` to exit with code 1 on warnings, and `--sarif` to emit SARIF 2.1.0 JSON for CI code scanning.

```sh
rcmake lint --deny-warnings --sarif > rcmake-lint.sarif
```

### Automatic fixes with `rcmake lint --fix`

`rcmake lint` applies fixes as byte edits on the concrete syntax tree, so comments and formatting outside each edit stay the same. `rcmake-lsp` offers the same edits as quick fixes.

```sh
rcmake lint --fix                   # apply safe fixes in place, then report what remains
rcmake lint --fix --unsafe-fixes    # also apply unsafe fixes
rcmake lint --dry-run               # count the fixes without writing files
rcmake lint --diff --unsafe-fixes   # print all fixes as a unified diff without writing files
```

`--fix`, `--dry-run`, and `--diff` cannot be combined. `--unsafe-fixes` needs one of them, and `--diff` cannot be combined with `--sarif`. After the fixes, the command prints a summary such as `Fixed 3 findings (3 safe, 0 unsafe) in 2 files; 1 remain.` With `--dry-run` or `--diff`, the command exits with code 1 when there is at least one fix to apply.

Suppress one rule on a single command with `# rcmake-lint: disable=<rule>` on the line before the command, inside its parentheses, or trailing on its closing line. Unknown or malformed directives emit `invalid-lint-directive`.

### Project configuration in `.rcmake.toml`

Both `rcmake fmt` and `rcmake lint` walk upward inside the project root for the nearest `.rcmake.toml`.

```toml
exclude = ["third_party/**", "generated/*.cmake"]

[fmt]
indent_width = 2        # 1 to 16, default 2
line_width = 100        # 20 to 1000, default 100
command_case = "lower"  # "preserve" (default), "lower", or "upper"
end_of_line = "lf"      # "preserve" (default), "lf", or "crlf"

[lint]
disable = ["directory-options"]

[lint.severity]
glob-without-configure-depends = "error"
old-policy = "note"

[lsp]
build_dir = "build/debug"       # build directory that rcmake-lsp reads
preset = "dev"                  # configure preset that rcmake-lsp uses
dim_inactive_branches = true    # default true
sync_compile_commands = false   # see "Language server"
```

`rcmake fmt` and `rcmake lint` ignore the `[lsp]` table. An unknown key in any table is a configuration error.

## Side-by-side parity checks with `rcmake verify`

`rcmake verify` tests whether `rcmake` matches an upstream CMake 4.5.1 installation on your project without modifying your working directory.

```sh
rcmake verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja
rcmake verify --timeout 300 --json -- -S . -G Ninja -DCMAKE_BUILD_TYPE=Release
```

To preserve the clean-room runtime boundary, `rcmake` itself never discovers or executes upstream `cmake`. Instead, `rcmake verify` validates configure arguments and passes a typed request to the isolated sibling binary `rcmake-verify`. That companion binary resolves `--oracle` (falling back to `RCMAKE_ORACLE_CMAKE` strictly inside `rcmake-verify`), stages clean copies of the source tree into a private scratch directory, configures with both engines under a shared deadline (`--timeout` or `RCMAKE_VERIFY_TIMEOUT`, default 600 seconds), and compares configure status, File API codemodel, `CMakeCache.txt`, `compile_commands.json`, and Ninja dry-run output.

`rcmake verify` exits with code 0 on full parity, code 1 when differences appear, and code 2 on invalid arguments, missing `rcmake-verify`, unsupported oracle versions, matched configure failures, or incomplete evidence.

## Multi-configuration compile databases

Upstream CMake exports a single `compile_commands.json` only for Makefile and Ninja generators (`Ninja` and `Ninja Multi-Config`), omitting `Xcode`, `Visual Studio`, and per-configuration split databases. In native mode, passing `--export-compile-commands` or setting `CMAKE_EXPORT_COMPILE_COMMANDS=ON` generates per-configuration compile databases across `Ninja Multi-Config`, `Xcode`, and `Visual Studio`.

```sh
rcmake -S . -B build -G "Ninja Multi-Config" --export-compile-commands
```

`rcmake` writes one `compile_commands_<Config>.json` file per configuration alongside a root `compile_commands.json` matching the default configuration. It records owned file digests in `CMakeFiles/rcmake/compile-commands-v1.json` under a lock so externally edited files are never overwritten or deleted. Compatibility mode stays identical to CMake 4.5.1 and omits these native files.

## Interactive cache editor and DAP debugger

### Terminal cache editor (`ccmake`)

On macOS, Linux, and Windows, `ccmake` (or `rcmake ccmake`) launches a clean-room safe-Rust terminal cache editor with no `ncurses` dependency. It runs configure (`c`) and generate (`g`) in separate phases over a retained in-process configure session, captures child output in a bounded scrollback buffer, and restores terminal raw mode on exit. See [docs/man/ccmake.1](man/ccmake.1) for all options and key bindings.

### Debug Adapter Protocol server (`--debugger`)

Use `--debugger --debugger-pipe=<path>` to start a CMake 4.5.1 Debug Adapter Protocol server for configure runs and `-P` scripts. Use a Unix domain socket path on macOS and Linux or `\\.\pipe\<name>` on Windows. Pass `--debugger-dap-log=<file>` to record protocol messages. `-E capabilities` reports `"debugger": true` on these platforms. The debugger disables incremental replay so breakpoints pause live execution.

## Profiling, hermetic audits, FetchContent lockfiles, and diagnostics

- **Configure profiling (`--profile[=<dir>]`).** Writes `trace.json`, `stacks.folded`, and an interactive `flamegraph.html` into `<dir>` (default `<build>/rcmake-profile`) while archiving each run under `run-<id>/`.
- **Rich terminal diagnostics (`--diagnostics=rich` or `--diagnostics=cmake`).** Defaults to `rich` on a terminal in native mode, rendering source spans and suggested fixes, and falls back to `cmake` format when stderr is redirected.
- **Hermetic input auditing (`--hermetic=warn` or `--hermetic=strict`).** Reports or rejects undeclared environment reads, file reads outside project and tool roots, child processes, and network access. Configure allowlists with `RCMAKE_HERMETIC_ALLOW_ENV`, `RCMAKE_HERMETIC_ALLOW_PATHS`, and `RCMAKE_HERMETIC_ALLOW_PROGRAMS`.
- **FetchContent lockfiles (`--fetch-lock=off`, `auto`, `update`, or `frozen`).** Pins archive hashes and Git commits in `rcmake-fetch.lock`. In native online mode, prefetch can download already-declared pinned sources ahead of `FetchContent_MakeAvailable()`.
- **Cache sharing and drift checks.** Use `rcmake cache export` and `rcmake cache import` to share compiler probes across CI runners, and `rcmake doctor -B <dir>` to detect stale `CMakeCache.txt` drift without running compilers. See [docs/CACHING.md](CACHING.md) for both workflows.

## Language server

Run the language server as `rcmake-lsp` or `rcmake lsp` over stdio. Release binaries include the evaluated mode, which configures the project in memory over unsaved editor buffers. A standalone build needs `cargo build --release -p rcmake-lsp --features eval,stdio`. See [crates/rcmake-lsp/README.md](../crates/rcmake-lsp/README.md) for VS Code, Neovim, Helix, Zed, Emacs, and CLion setup.

- **Syntax features.** Completion, go to definition, document symbols, semantic tokens, lossless formatting through `rcmake fmt`, and `.rcmake.toml` formatting.
- **Lint diagnostics and quick fixes.** All 12 `rcmake lint` rules. Each automatic fix is a `quickfix` code action, and `safe` fixes are marked as the preferred action.
- **Evaluated hover.** Hover shows the evaluated value of a variable or cache variable. On a target, hover lists the resolved usage requirements, with a note for each entry that tells where it comes from (direct or through a transitive link).
- **Dead-branch dimming.** Diagnostics with `DiagnosticTag.Unnecessary` dim `if()` branches that did not run in the current configuration.
- **Workspace references and rename.** `textDocument/references`, `textDocument/prepareRename`, and `textDocument/rename` work across workspace files for targets and aliases, functions and macros (ASCII case-insensitive), and normal, cache, and option variables. A rename of a variable that a function, macro, or block declares changes only that scope.
- **`compile_commands.json` sync on save.** After you save a listfile, the server writes `<build>/compile_commands.json` from the in-memory configure result, so `clangd` and other C and C++ servers see new sources and flags. The server waits 500 ms after the last save and writes only when the evaluation is valid and the content changed.
- **`.cmake.in` templates.** In `*.cmake.in` files, the server replaces `@NAME@` placeholders at command position (for example `@PACKAGE_INIT@`) with spaces of the same length before it parses. Thus diagnostics and positions stay correct.

The server selects a build directory in this order:

1. The client settings `buildDirectory` and `configurePreset`.
2. The `[lsp]` table of `.rcmake.toml` (`build_dir` and `preset`).
3. A configure preset whose `binaryDir` contains `CMakeCache.txt`, or the only visible configure preset.
4. A configured `build`, `out/build/*`, or `cmake-build-*` directory whose cache names the workspace as `CMAKE_HOME_DIRECTORY` (the newest cache wins).
5. `<workspace>/.rcmake-lsp` with an empty cache.

Client settings come as a flat object or under an `rcmake` member: `buildDirectory`, `configurePreset`, `dimInactiveBranches`, and `syncCompileCommandsOnSave`. A client setting has priority over the matching `[lsp]` key. Dimming is on by default. The `compile_commands.json` sync runs when the build directory is configured for the workspace and the setting is not `false`, and one of these is true: the setting is `true`, the cache sets `CMAKE_EXPORT_COMPILE_COMMANDS` to a true value, or the file already exists.

## VS Code and Zed extensions

The repository contains two first-party editor extensions. Both find `rcmake-lsp` without configuration (ADR-058).

- **VS Code, Cursor, and Windsurf (`editors/vscode/`).** Highlighting for `CMakeLists.txt`, `*.cmake`, and `*.cmake.in`, all `rcmake-lsp` features, the default CMake formatter, and breakpoints for configure runs and `-P` scripts through the `rcmake` debugger. The commands `rcmake.restartLsp`, `rcmake.selectPreset`, and `rcmake.syncCompileCommands` restart the server, select a configure preset, and refresh `compile_commands.json`. Settings are `rcmake.lspPath`, `rcmake.executablePath`, `rcmake.buildDirectory`, `rcmake.configurePreset`, `rcmake.dimInactiveBranches`, and `rcmake.syncCompileCommandsOnSave`. Build the package with `npm install && npm run package` in `editors/vscode`. See [editors/vscode/README.md](../editors/vscode/README.md).
- **Zed (`editors/zed/`).** Tree-sitter highlighting, bracket matching, indentation, outline, and `rcmake-lsp`. The extension uses `lsp.rcmake-lsp.binary.path`, then `rcmake-lsp` on `PATH`, then `rcmake lsp --stdio`, and then downloads the latest GitHub release. Install it with `zed: install dev extension` on the `editors/zed` directory. See [editors/zed/README.md](../editors/zed/README.md).

Disable other CMake language extensions in the same workspace to prevent duplicate results.

## Install channels and release targets

From version 0.3.0, each release has six archives (ADR-059). Releases up to 0.2.2 have no `x86_64-apple-darwin` or `aarch64-pc-windows-msvc` archive.

| System | Target |
| --- | --- |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |
| Windows x64 | `x86_64-pc-windows-msvc` |
| Windows ARM64 | `aarch64-pc-windows-msvc` |

- **Install scripts.** `scripts/install.sh` (Linux and macOS) and `scripts/install.ps1` (Windows) select the archive for the host and check SHA-256 sums.
- **Homebrew, Scoop, and WinGet.** `brew install rcmake/tap/rcmake`, `scoop bucket add rcmake https://github.com/rcmake/scoop-bucket` then `scoop install rcmake/rcmake`, or `winget install Rcmake.Rcmake`. These packages put only `rcmake`, `rcmake-lsp`, and `rcmake-verify` on `PATH`, so they do not conflict with an installed CMake.
- **Nix.** The root `flake.nix` builds from source for `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`. Run `nix profile install github:rcmake/rcmake` for the `rcmake` commands, `nix profile install github:rcmake/rcmake#rcmake-dropin` to also get `cmake`, `ctest`, `cpack`, and `ccmake`, or `nix develop github:rcmake/rcmake` for a development shell.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/rcmake/rcmake rcmake-cli`. This installs only the `rcmake` executable without the bundled CMake data, so `rcmake` cannot configure a project until you set `RCMAKE_VENDORED_DATA_ROOT` to the `share/cmake-4.5` directory of a release archive.

See the [package manager guide](../packaging/README.md) for details.

## Rust and WebAssembly API

`rcmake-api` runs configure and `explain` in process over `rcmake_host::Host` and compiles to `wasm32-unknown-unknown` and `wasm32-wasip1` with `default-features = false`. See [crates/rcmake-api/README.md](../crates/rcmake-api/README.md).

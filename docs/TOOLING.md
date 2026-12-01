# Native developer tooling

Call the program as `wefti` to get the commands that Wefti adds to CMake. These commands explain, compare, format, lint, and check your project. This is native mode.

When you call it as `cmake`, `ccmake`, `ctest`, or `cpack`, or set `WEFTI_ORACLE_MODE=1`, it behaves like CMake 4.5.1. It then rejects the extra commands and flags and writes none of its own files. When a build of a native build directory runs configure again, it stays in native mode.

## Contents

- [Provenance and inspection with wefti explain](#provenance-and-inspection-with-wefti-explain)
- [Inspect presets and unused definitions](#inspect-presets-and-unused-definitions)
- [Build tree comparison with wefti diff-config](#build-tree-comparison-with-wefti-diff-config)
- [Unused packages, links, and variables with wefti unused](#unused-packages-links-and-variables-with-wefti-unused)
- [Target dependency graphs with wefti graph](#target-dependency-graphs-with-wefti-graph)
- [Lossless formatting and static linting](#lossless-formatting-and-static-linting)
- [Side-by-side parity checks with wefti verify](#side-by-side-parity-checks-with-wefti-verify)
- [Multi-configuration compile databases](#multi-configuration-compile-databases)
- [Interactive cache editor and DAP debugger](#interactive-cache-editor-and-dap-debugger)
- [Profiling, hermetic audits, FetchContent lockfiles, and diagnostics](#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics)
- [Language server](#language-server)
- [VS Code and Zed extensions](#vs-code-and-zed-extensions)
- [CI and pre-commit](#ci-and-pre-commit)
- [Install channels and release targets](#install-channels-and-release-targets)
- [Rust and WebAssembly API](#rust-and-webassembly-api)

## Provenance and inspection with `wefti explain`

`wefti explain` answers questions about a configured build directory. It works in memory, starts no other program, and changes no file. Pass `-B <build>` when the build directory is not the current directory. Pass `--json` for `wefti-explain-v1` output, or `--color=auto`, `--color=always`, or `--color=never`.

Use `wefti explain --targets -B build` to list project targets with their type and source directory. The command reads a current File API reply or evaluates the project in memory. Use `--config` to select a configuration, `--all` to include imported, utility, and synthetic targets, and `--json` for structured output.

### Target and variable provenance

Ask about a target to see where its compile options, definitions, include directories, and libraries come from through `PRIVATE`, `PUBLIC`, and `INTERFACE` links. Ask about a variable to see every place that wrote it, including listfiles, functions, macros, cache entries, and `-D` options. Narrow a target query with one typed filter (`--flag`, `--define`, `--include`, `--dep`, or `--filter`) and optional `--config <cfg>`.

```sh
wefti explain app -B build
wefti explain app -B build --flag -O2 --config Release
wefti explain app -B build --define USE_TLS
wefti explain app -B build --include /opt/local/include
wefti explain app -B build --dep zlib --config Release
wefti explain CMAKE_CXX_FLAGS -B build --var
```

Use `--flag=--sysroot=...` when a flag starts with `--`. Dependency path searches (`--dep`) cover link and order-only edges and stop at 16 paths, depth 32, or 20,000 edges, reporting when the search is capped.

### Package lookup diagnosis

See how `find_package()` found a dependency, or why it rejected a config file.

```sh
wefti explain --find OpenSSL -B build
wefti explain why-not Boost -B build --all-candidates
```

When a fresh native trace exists at `CMakeFiles/wefti/find-trace.v1.json`, `wefti explain` reads it directly. Otherwise it re-evaluates the project in memory. Pass `--call <n>` (1-based) when a project calls `find_package()` for the same package more than once, or `--fresh` to ignore a saved trace.

### Generator expression evaluation

Evaluate a generator expression or a target property and see each step.

```sh
wefti explain --eval '$<$<CONFIG:Debug>:-DTRACE>' -B build --config Debug
wefti explain app --eval-property COMPILE_OPTIONS -B build --lang CXX --no-steps
```

Wrap expressions in single quotes so the shell does not expand `$<`, or pass `@<file>` to read up to 64 KiB from disk. Context overrides accept `--target <name>`, `--config <cfg>`, `--lang <lang>`, `--link-lang <lang>`, `--directory <dir>`, `--link`, `--command-config <cfg>`, and `--output-config <cfg>`.

## Inspect presets and unused definitions

Run `wefti preset show <name> -S .` to see a preset without configuring the project. It resolves includes, inheritance, macros, and conditions, and it hides sensitive environment and cache values by default. Use `--json` for JSON output.

In a native configure, an unused `-D` definition can get a spelling hint when its name has one close match. Compatibility mode prints the CMake 4.5.1 message.

## Build tree comparison with `wefti diff-config`

`wefti diff-config` compares two configured build directories. Each one can come from Wefti or from official CMake, and the command never runs `cmake`. It reads CMake File API replies, `CMakeCache.txt`, `compile_commands.json`, and saved native find traces.

```sh
wefti diff-config build-main build-pr
wefti diff-config --preset debug --preset release -S . --only compile,link
wefti diff-config build-a build-b --config Debug:Release --target app --json
```

Use `wefti diff-config --save snapshot.json build-main` to save a portable snapshot. Compare it with a live build directory or a second snapshot on another machine.

Use `--only` with any comma-separated subset of `targets`, `compile`, `link`, `toolchain`, `packages`, and `cache`. Control cache noise with `--cache key` (default), `--cache all`, or `--cache none`, and keep absolute paths with `--no-normalize`.

Complete target, compile, and link diffs need CMake File API replies. Run `--prepare` before configuring to plant the four stateless File API query files (`codemodel-v2`, `cache-v2`, `toolchains-v1`, `cmakeFiles-v1`) into one or more build directories.

```sh
wefti diff-config --prepare build-main build-pr
```

`wefti diff-config` exits with code 0 when no differences are found and all requested sections have complete evidence, code 1 when differences exist, and code 2 on invalid arguments or incomplete File API evidence.

## Unused packages, links, and variables with `wefti unused`

`wefti unused` configures the project again in memory and reports what the project declares but does not use. It writes no files to the build tree and starts no other programs. It reads `CMakeCache.txt` from `-B <build>`, which defaults to the current directory. When the build directory has no cache, it evaluates `-S <source>`.

```sh
wefti unused -B build
wefti unused -B build --only packages,links,vars --deny
wefti unused -B build --sarif > wefti-unused.sarif
```

| Group | Category ID | What it reports |
| --- | --- | --- |
| `packages` | `unused_package` | A package that `find_package()` found but the project does not use |
| `packages` | `optional_not_found` | An optional package that was not found (only with `--include-optional`) |
| `links` | `duplicate_link` | A target that links the same target more than once |
| `links` | `empty_interface_link` | A link to an in-tree `INTERFACE` library that has no usage requirements |
| `vars` | `unused_variable` | A project-local variable that no code reads |

The default groups are `packages,links`. Select groups with `--only`, for example `--only vars`. The command reports a finding only when the recorded evaluation proves it. A reference in any project listfile, including a branch that did not run, keeps the item out of the report.

Output is terminal text by default. Use `--json` for one `wefti-unused-v1` report or `--sarif` for a SARIF 2.1.0 log (one rule per category, level `warning`). `--json` and `--sarif` cannot be combined. The command exits with code 0 when the analysis completes, code 1 when the configure fails or `--deny` is set and there are findings, and code 2 on invalid arguments or a missing build or source directory.

## Target dependency graphs with `wefti graph`

`wefti graph` configures the project again in memory and prints the target dependency graph. Like `wefti unused`, it does not change the build tree and accepts `-B` and `-S`.

```sh
wefti graph -B build                                  # tree view of all targets
wefti graph -B build --target app --format dot -o app.dot
wefti graph -B build --target zlib --reverse          # targets that depend on zlib
wefti graph -B build --cycles-only
wefti graph -B build --highlight-public-bloat --check-headers
```

- **Formats.** `--format tree` (default), `dot` (Graphviz), `mermaid`, or `json` (schema `wefti-graph-v1`). Use `-o <file>` to write to a file.
- **Selection.** `--target <name>` shows one target and its dependencies, and `--reverse` shows its dependents instead. `--depth <N>` limits the levels, `--config <cfg>` selects a configuration, and `--no-external` omits `IMPORTED` targets and external libraries.
- **Cycle detection.** The command finds cycles with Tarjan's algorithm and marks each cycle as legal or illegal. CMake accepts only link cycles of static libraries, and a cycle that contains an `add_dependencies()` edge is always illegal. `--cycles-only` shows only the targets in cycles.
- **Links that could be `PRIVATE`.** `--highlight-public-bloat` marks three cases. They are a `PUBLIC` link on an executable without `ENABLE_EXPORTS`, a library that has no consumers and is in no export set, and a link that spreads to many other targets. `--check-headers` also reads public headers and marks a `PUBLIC` link when no public header includes a header of the dependency.

The command reads at most 50,000 nodes and 500,000 edges. It exits with code 0 when it writes the graph, code 1 when the configure fails or the target or configuration is unknown, and code 2 on invalid arguments or a missing build or source directory.

## Lossless formatting and static linting

`wefti fmt`, `wefti lint`, and `wefti-lsp` share one parser, one file search, and one `.wefti.toml` file. The file search skips `.git`, `.hg`, `.svn`, `.bzr`, `CMakeFiles`, `Testing`, nested build trees, AppleDouble `._*` files, symbolic links, and project `exclude` patterns.

### Formatting with `wefti fmt`

`wefti fmt` changes only whitespace and, if you ask, the letter case of command names. Before it writes a file, a second check confirms that the syntax tree, the protected text, and the comment positions did not change. It refuses to overwrite a symbolic link that you name directly.

```sh
wefti fmt                         # format project in place
wefti fmt --check                 # exit 1 if any file needs formatting
wefti fmt --diff                  # print unified diffs without writing
wefti fmt --stdin --stdin-filepath cmake/deps.cmake < cmake/deps.cmake
```

### Static analysis with `wefti lint`

`wefti lint` checks `CMakeLists.txt` and `*.cmake` files against 12 built-in static rules. The "Automatic fix" column shows the fix class. `safe` fixes keep the configure behavior (or remove a no-op). `unsafe` fixes can change the configure behavior.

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

Run `wefti lint --list-rules` to print all rules, `--deny-warnings` to exit with code 1 on warnings, and `--sarif` to emit SARIF 2.1.0 JSON for CI code scanning.

```sh
wefti lint --deny-warnings --sarif > wefti-lint.sarif
```

### Automatic fixes with `wefti lint --fix`

`wefti lint` changes only the bytes of each fix, so your comments and formatting stay the same. `wefti-lsp` offers the same edits as quick fixes.

```sh
wefti lint --fix                   # apply safe fixes in place, then report what remains
wefti lint --fix --unsafe-fixes    # also apply unsafe fixes
wefti lint --dry-run               # count the fixes without writing files
wefti lint --diff --unsafe-fixes   # print all fixes as a unified diff without writing files
```

`--fix`, `--dry-run`, and `--diff` cannot be combined. `--unsafe-fixes` needs one of them, and `--diff` cannot be combined with `--sarif`. After the fixes, the command prints a summary such as `Fixed 3 findings (3 safe, 0 unsafe) in 2 files; 1 remain.` With `--dry-run` or `--diff`, the command exits with code 1 when there is at least one fix to apply.

Suppress one rule on a single command with `# wefti-lint: disable=<rule>` on the line before the command, inside its parentheses, or trailing on its closing line. Unknown or malformed directives emit `invalid-lint-directive`.

### Project configuration in `.wefti.toml`

Both `wefti fmt` and `wefti lint` walk upward inside the project root for the nearest `.wefti.toml`.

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
build_dir = "build/debug"       # build directory that wefti-lsp reads
preset = "dev"                  # configure preset that wefti-lsp uses
dim_inactive_branches = true    # default true
sync_compile_commands = false   # see "Language server"
```

`wefti fmt` and `wefti lint` ignore the `[lsp]` table. An unknown key in any table is a configuration error.

## Side-by-side parity checks with `wefti verify`

`wefti verify` checks that Wefti and your CMake 4.5.1 give the same result on your project. It does not change your working directory.

```sh
wefti verify --oracle /path/to/cmake-4.5.1 -- -S . -G Ninja
wefti verify --timeout 300 --json -- -S . -G Ninja -DCMAKE_BUILD_TYPE=Release
```

Wefti itself never looks for or runs upstream `cmake`. Instead, `wefti verify` checks your arguments and hands the work to a separate program, `wefti-verify`.

1. It finds the CMake binary from `--oracle`, or from `WEFTI_ORACLE_CMAKE`, which only `wefti-verify` reads.
2. It copies your source tree into a private temporary directory.
3. It configures with both tools under one time limit, set by `--timeout` or `WEFTI_VERIFY_TIMEOUT` (default 600 seconds).
4. It compares the configure status, File API codemodel, `CMakeCache.txt`, `compile_commands.json`, and the Ninja dry run.

`wefti verify` exits with code 0 on full parity, code 1 when differences appear, and code 2 on invalid arguments, missing `wefti-verify`, unsupported oracle versions, matched configure failures, or incomplete evidence.

## Multi-configuration compile databases

CMake writes one `compile_commands.json`, and only for Makefile and Ninja generators. In native mode, Wefti writes one for each configuration, for `Ninja Multi-Config`, `Xcode`, and `Visual Studio`. Pass `--export-compile-commands` or set `CMAKE_EXPORT_COMPILE_COMMANDS=ON`.

```sh
wefti -S . -B build -G "Ninja Multi-Config" --export-compile-commands
```

You get one `compile_commands_<Config>.json` for each configuration, plus a `compile_commands.json` for the default one. Wefti records what it wrote in `CMakeFiles/wefti/compile-commands-v1.json`, so it never overwrites or deletes a file that you edited. Compatibility mode writes none of these extra files.

## Interactive cache editor and DAP debugger

### Terminal cache editor (`ccmake`)

Run `ccmake` or `wefti ccmake` to edit the cache in your terminal. It works on macOS, Linux, and Windows and needs no `ncurses`. Press `c` to configure and `g` to generate. Output from child programs stays in a scrollback buffer, and your terminal settings come back when you quit. The [ccmake manual](man/ccmake.1) lists every option and key.

### Debug Adapter Protocol server (`--debugger`)

Pass `--debugger --debugger-pipe=<path>` to debug a configure run or a `-P` script from your IDE. The server speaks the Debug Adapter Protocol, as CMake 4.5.1 does. The path is a Unix socket on macOS and Linux, or `\\.\pipe\<name>` on Windows. Pass `--debugger-dap-log=<file>` to record the messages. `-E capabilities` reports `"debugger": true` on these systems. The debugger turns off incremental replay, so breakpoints stop real execution.

## Profiling, hermetic audits, FetchContent lockfiles, and diagnostics

- **Configure profiling (`--profile[=<dir>]`).** Writes `trace.json`, `stacks.folded`, and an interactive `flamegraph.html` into `<dir>`, which defaults to `<build>/wefti-profile`. Each run is also kept under `run-<id>/`.
- **Rich errors (`--diagnostics=rich` or `--diagnostics=cmake`).** In native mode on a terminal, the default is `rich`, which points at the source line and suggests fixes. When you redirect error output, you get the `cmake` format.
- **Hermetic checks (`--hermetic=warn` or `--hermetic=strict`).** Reports or rejects environment reads you did not declare, file reads outside the project and tool directories, child processes, and network access. Allow specific ones with `WEFTI_HERMETIC_ALLOW_ENV`, `WEFTI_HERMETIC_ALLOW_PATHS`, and `WEFTI_HERMETIC_ALLOW_PROGRAMS`.
- **FetchContent lockfiles (`--fetch-lock=off`, `auto`, `update`, or `frozen`).** Pins archive hashes and Git commits in `wefti-fetch.lock`. When online, Wefti can download pinned sources before `FetchContent_MakeAvailable()` asks for them.
- **Cache sharing and drift checks.** `wefti cache export` and `wefti cache import` share compiler check results between CI runners. `wefti doctor -B <dir>` finds a stale `CMakeCache.txt` without running a compiler. See [Caching](CACHING.md).

## Language server

Run `wefti-lsp` or `wefti lsp`. It talks to your editor over standard input and output. Release builds can configure your project in memory, including changes you have not saved. If you build the server alone, use `cargo build --release -p wefti-lsp --features eval,stdio`. The [editor guide](../editors/README.md) shows how to set up your editor, and the [server guide](../crates/wefti-lsp/README.md) lists every setting.

- **Editing.** Completion, go to definition, document symbols, semantic tokens, and formatting that follows `wefti fmt` and the `[fmt]` settings.
- **Completion.** Installed packages inside `find_package()`, targets inside `target_link_libraries()`, and keys, preset names, and macros in `CMakePresets.json` and `CMakeUserPresets.json`.
- **Lint diagnostics and quick fixes.** All 12 `wefti lint` rules. Each automatic fix is a `quickfix` code action, and `safe` fixes are marked as the preferred action.
- **Evaluated hover.** Hover shows the evaluated value of a variable or cache variable. On a target, hover lists the resolved usage requirements, with a note for each entry that tells where it comes from (direct or through a transitive link).
- **Dead-branch dimming.** Hint diagnostics with the code `inactive-branch` and `DiagnosticTag.Unnecessary`, and the `inactive` semantic token modifier, dim `if()` branches that did not run in the current configuration.
- **Workspace references and rename.** `textDocument/references`, `textDocument/prepareRename`, and `textDocument/rename` work across workspace files for targets and aliases, functions and macros (ASCII case-insensitive), and normal, cache, and option variables. A rename of a variable that a function, macro, or block declares changes only that scope.
- **`compile_commands.json` sync on save.** After you save a listfile, the server writes `<build>/compile_commands.json` from the in-memory configure result, so `clangd` and other C and C++ servers see new sources and flags. The server waits 500 ms after the last save and writes only when the evaluation is valid and the content changed.
- **`.cmake.in` templates.** In `*.cmake.in` files, the server replaces `@NAME@` placeholders at command position (for example `@PACKAGE_INIT@`) with spaces of the same length before it parses. Thus diagnostics and positions stay correct.

The server picks a build directory in this order.

1. The client settings `buildDirectory` and `configurePreset`.
2. The `[lsp]` table of `.wefti.toml` (`build_dir` and `preset`).
3. A configure preset whose `binaryDir` contains `CMakeCache.txt`, or the only visible configure preset.
4. A configured `build`, `out/build/*`, or `cmake-build-*` directory whose cache names the workspace as `CMAKE_HOME_DIRECTORY` (the newest cache wins).
5. `<workspace>/.wefti-lsp` with an empty cache.

The client settings are `buildDirectory`, `configurePreset`, `dimInactiveBranches`, and `syncCompileCommandsOnSave`. Send them as a flat object or under a `wefti` member. A client setting wins over the matching `[lsp]` key. Dimming is on by default.

The `compile_commands.json` sync needs a build directory that is configured for the workspace, and the setting must not be `false`. One of these must also be true.

- The setting is `true`.
- The cache sets `CMAKE_EXPORT_COMPILE_COMMANDS` to a true value.
- The file already exists.

## VS Code and Zed extensions

The repository has two editor extensions. Both find `wefti-lsp` without any settings (ADR-058).

- **VS Code, Cursor, and Windsurf (`editors/vscode/`).** Syntax highlighting for `CMakeLists.txt`, `*.cmake`, and `*.cmake.in`, all `wefti-lsp` features, the default CMake formatter, and breakpoints for configure runs and `-P` scripts through the `wefti` debugger. Use `wefti.restartLsp` to restart the server, `wefti.selectPreset` to pick a configure preset, and `wefti.syncCompileCommands` to refresh `compile_commands.json`. Settings are `wefti.lspPath`, `wefti.executablePath`, `wefti.buildDirectory`, `wefti.configurePreset`, `wefti.dimInactiveBranches`, and `wefti.syncCompileCommandsOnSave`. Build the package with `npm install && npm run package` in `editors/vscode`. See [editors/vscode/README.md](../editors/vscode/README.md).
- **Zed (`editors/zed/`).** Tree-sitter highlighting, bracket matching, indentation, outline, and `wefti-lsp`. To find the server, it tries `lsp.wefti-lsp.binary.path`, then `wefti-lsp` on `PATH`, then `wefti lsp --stdio`, and last it downloads the latest GitHub release. Install it with `zed: install dev extension` on the `editors/zed` directory. See [editors/zed/README.md](../editors/zed/README.md).

Turn off other CMake language extensions in the same workspace, so you do not see each result twice. For other editors, see the [editor guide](../editors/README.md).

## CI and pre-commit

The [`setup-wefti`](../actions/setup-wefti/README.md) GitHub Action installs Wefti and keeps its cache between jobs. [pre-commit](https://pre-commit.com) users get the `wefti-fmt`, `wefti-fmt-fix`, and `wefti-lint` hooks, shown in the [editor guide](../editors/README.md#pre-commit). Both arrive with version 0.3.1.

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

- **Install scripts.** `scripts/install.sh` (Linux and macOS) and `scripts/install.ps1` (Windows) pick the archive for your computer and check its SHA-256 digest. `--wire-shell` and `-WireShell` also set up your shell.
- **Homebrew, Scoop, and WinGet.** `brew install wefti/tap/wefti`, `scoop bucket add wefti https://github.com/wefti/scoop-bucket` then `scoop install wefti/wefti`, or `winget install Wefti.Wefti`. These packages put only `wefti`, `wefti-lsp`, and `wefti-verify` on `PATH`, so they do not conflict with an installed CMake.
- **Nix.** The root `flake.nix` builds from source for `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`. Run `nix profile install github:wefti/wefti` for the `wefti` commands, `nix profile install github:wefti/wefti#wefti-dropin` to also get `cmake`, `ctest`, `cpack`, and `ccmake`, or `nix develop github:wefti/wefti` for a development shell.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/wefti/wefti wefti-cli`. This installs only the `wefti` program. Before you configure a project, set `WEFTI_VENDORED_DATA_ROOT` to the `share/cmake-4.5` directory of a release archive.

See [Packaging](../packaging/README.md) for details, including Python wheels.

## Rust and WebAssembly API

`wefti-api` runs configure and `explain` inside your own Rust program through the `wefti_host::Host` trait. It builds for `wasm32-unknown-unknown` and `wasm32-wasip1` with `default-features = false`. See [wefti-api](../crates/wefti-api/README.md).

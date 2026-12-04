# Native developer tooling

Call the program as `wefti` to get the commands that Wefti adds to CMake. These commands explain, compare, format, lint, and check your project. This is native mode.

When you call it as `cmake`, `ccmake`, `ctest`, or `cpack`, or set `WEFTI_ORACLE_MODE=1`, it behaves like CMake 4.5.1. It then rejects the extra commands and flags and writes none of its own files. When a build of a native build directory runs configure again, it stays in native mode.

## Contents

- [Build with the built-in Ninja executor](#build-with-the-built-in-ninja-executor)
- [Create a project with wefti new or wefti init](#create-a-project-with-wefti-new-or-wefti-init)
- [Toolchain environment with wefti env](#toolchain-environment-with-wefti-env)
- [Modernize CMake files with wefti modernize](#modernize-cmake-files-with-wefti-modernize)
- [Manage dependencies with wefti add and wefti remove](#manage-dependencies-with-wefti-add-and-wefti-remove)
- [Run tests with wefti test](#run-tests-with-wefti-test)
- [Dependency inventory and audit](#dependency-inventory-and-audit)
- [Provenance and inspection with wefti explain](#provenance-and-inspection-with-wefti-explain)
- [Configure again on every save with wefti watch](#configure-again-on-every-save-with-wefti-watch)
- [Inspect presets and unused definitions](#inspect-presets-and-unused-definitions)
- [Build tree comparison with wefti diff-config](#build-tree-comparison-with-wefti-diff-config)
- [Unused packages, links, and variables with wefti unused](#unused-packages-links-and-variables-with-wefti-unused)
- [Target dependency graphs with wefti graph](#target-dependency-graphs-with-wefti-graph)
- [Lossless formatting and static linting](#lossless-formatting-and-static-linting)
- [Side-by-side parity checks with wefti verify](#side-by-side-parity-checks-with-wefti-verify)
- [Multi-configuration compile databases](#multi-configuration-compile-databases)
- [Update with wefti self-update](#update-with-wefti-self-update)
- [Run cmake through shims with wefti shim](#run-cmake-through-shims-with-wefti-shim)
- [Interactive cache editor and DAP debugger](#interactive-cache-editor-and-dap-debugger)
- [Profiling, hermetic audits, FetchContent lockfiles, and diagnostics](#profiling-hermetic-audits-fetchcontent-lockfiles-and-diagnostics)
- [Language server](#language-server)
- [VS Code and Zed extensions](#vs-code-and-zed-extensions)
- [Neovim](#neovim)
- [CI and pre-commit](#ci-and-pre-commit)
- [Install channels and release targets](#install-channels-and-release-targets)
- [Rust and WebAssembly API](#rust-and-webassembly-api)

## Build with the built-in Ninja executor

`wefti build [<dir>] [<targets>...]` uses the built-in Ninja 1.13.2 executor. By default, it uses the `build` subdirectory if it contains `CMakeCache.txt` or `build.ninja`. Otherwise, it uses the current directory. Omit the targets to build the default targets from the Ninja manifest.

```sh
wefti build build -j 4
wefti build build app -n
wefti build build --config Release
```

Use `-j N` to limit parallel jobs and `-k N` to stop after N failures. Use `0` with `-j` for the maximum job count or with `-k` to continue all jobs that can run. Use `-n` to preview the build and `-v` to print full command lines. For Ninja Multi-Config, use `--config <config>` to select a configuration. Use `--profile[=<dir>]` to save a build trace and summary, or `-t <tool> [args...]` to run a Ninja tool.

For Ninja and Ninja Multi-Config, native `wefti --build` uses the built-in executor if the configured Ninja executable is unset or unavailable. `cmake --build` keeps the CMake 4.5.1 behavior. To call the built-in executor through `ninja`, install the optional [Ninja shim](#run-cmake-through-shims-with-wefti-shim).

## Create a project with `wefti new` or `wefti init`

`wefti new <name>` creates a project in a new or empty directory with that name. `wefti init` creates one in the current directory. It uses the directory name unless you pass `--name <name>`. If `CMakeLists.txt` already exists, `init` stops.

```sh
wefti new hello --test
wefti init --name math --lib --lang c --std 17 --no-preset
```

| Option | Effect |
| --- | --- |
| `--exe`, `--lib` | Create an executable (default) or a static library. |
| `--lang c`, `--lang cxx` | Use C or C++ (default). |
| `--std <standard>` | Use C11, C17 (default), or C23. For C++, use C++11, C++14, C++17, C++20 (default), or C++23. Pass the number alone. |
| `--test` | Add a sample test and enable CTest. |
| `--preset`, `--no-preset` | Include (default) or omit the `dev` and `release` Ninja configure and build presets. |

Both commands write starter source files, `CMakeLists.txt`, `.wefti.toml`, and `.gitignore`.

## Toolchain environment with `wefti env`

Run `wefti env` to print the detected variables as `NAME=value` lines. Use `--json` for JSON, with `null` for variables to remove. Use `--shell pwsh|cmd|bash|zsh|sh` to print commands for your shell. For `cmd`, use a command prompt with delayed expansion disabled (`cmd /V:OFF`). To apply the environment to one command, put that command after `--`.

```sh
wefti env --json
wefti env --shell zsh
wefti env -- wefti -S . -B build -G Ninja
```

- **Windows.** Wefti finds Visual Studio with `vswhere` and caches the environment changes from `vcvarsall.bat`. Use `--arch x64|arm64|x86` to select the target architecture and `--vs <version>` to select Visual Studio.
- **macOS.** Wefti uses `DEVELOPER_DIR` and `SDKROOT` if set. Otherwise it uses `xcode-select` and `xcrun` to find the Xcode developer directory and software development kit (SDK). It uses `xcrun` to locate Clang if `CC` or `CXX` is unset.
- **Linux.** Wefti uses `CC` and `CXX` if set. It checks `PATH` for compilers, Ninja, and Make.

## Modernize CMake files with `wefti modernize`

`wefti modernize [<path>...]` reports proposed rewrites. It uses a concrete syntax tree, which keeps comments and whitespace outside the edited spans. Use `--diff` to print the patch or `--json` to get a structured report. Repeat `--rule <id>` to select specific rules. The report lists rule IDs.

```sh
wefti modernize --diff
wefti modernize --apply
```

With `--apply`, Wefti configures the original and edited versions in a staged copy. It checks that both configurations read each edited file. By default, edits must pass the [`wefti diff-config`](#build-tree-comparison-with-wefti-diff-config) comparison before Wefti writes them. Use `-G <gen>` to select the generator and `-B <dir>` to select the parent for temporary directories.

Use `--allow-behavior-change` to include rules that can change the configuration. Use `--no-verify` to skip the configure comparison. Syntax checks still run.

## Manage dependencies with `wefti add` and `wefti remove`

Run these commands from the project root. `wefti add <spec>` accepts a curated registry alias such as `fmt`, a GitHub spec (`gh:owner/repo[@ref]`), or a public HTTPS archive URL. It adds a `FetchContent` declaration and links the dependency to your target. Use `wefti add --find <Package>` to add a `find_package()` call. Use `--components <c1,c2,...>` with `--find` to request package components.

```sh
wefti add fmt --target app --dry-run
wefti add --find ZLIB --target app --link ZLIB::ZLIB
wefti remove ZLIB --dry-run
```

Use `--target <tgt>` to select a project target and `--link <library>` to set the name to link. Use `--private`, `--public`, or `--interface` to set link visibility. For a fetch, `--name <dep>` sets the dependency name. Use `--tag <ref>` or `--commit <sha>` for Git and `--sha256 <hex>` for HTTPS archives.

The unified `wefti.lock` file uses the `wefti.lock.v1` schema. It records dependency declarations and FetchContent pins. Wefti pins Git sources to commits and archives to SHA-256 digests. For `find_package()`, it records the declaration. CMake resolves the installed package at configure time.

`wefti remove <name>` removes the declaration and link that Wefti added. Use `--target <tgt>` to select the target when needed. Both commands accept `--dry-run` to print the proposed `CMakeLists.txt` without writing it and `--no-lock` to skip the lockfile update. A dry run of `add` can access the network to resolve a Git commit or compute an archive digest.

## Run tests with `wefti test`

`wefti test [<dir>]` runs tests from a configured build and shows live progress on a terminal. It shows output from failed tests by default (`--output-on-failure`). Use `-V` or `--verbose` for output from all tests. The `ctest` alias continues to use CTest compatibility mode.

By default, it uses the `build` subdirectory if it contains `CTestTestfile.cmake` or `CMakeCache.txt`. Otherwise, it uses the current directory.

```sh
wefti test build -j 4
wefti test build --failed
wefti test build -R smoke --repeat-until-fail 10 --slow
```

| Option | Effect |
| --- | --- |
| `-j N`, `--parallel N` | Run up to N jobs. Use `0` for the maximum. |
| `-C <config>`, `--config <config>` | Select a build configuration. |
| `--failed` | Rerun tests from the previous failure log. |
| `--watch` | Rebuild and test when source files change. |
| `--repeat-until-fail N` | Run each test up to N times or until it fails. |
| `-R <regex>`, `-E <regex>` | Include or exclude tests by name. |
| `-L <label>`, `-LE <label>` | Include or exclude tests by label. |
| `--slow` | Show the slowest tests and a histogram of test durations. |
| `--stop-on-failure` | Stop starting tests after a failure. |
| `--timeout <seconds>` | Set the default time limit for a test. |

## Dependency inventory and audit

`wefti sbom [<dir>]` writes a deterministic software bill of materials (SBOM) from a configured build. It uses the cache, dependency lockfile, and saved package lookup trace. The default is SPDX 3.0.1 (`--format spdx`). Use `--format cyclonedx` for CycloneDX 1.6 and `--output <file>` to write the JSON to a file. The default output is standard output.

`wefti audit [<dir>]` checks dependency declarations, pins, cached archive hashes, and Git mirrors offline. Use `--json` for structured findings. Use `--osv` to send dependency information to the Open Source Vulnerabilities (OSV) service for a vulnerability check.

Both commands use `build` under the current directory if it contains `CMakeCache.txt`, or the current directory otherwise. Use `--source <src_dir>` to override the source directory.

```sh
wefti sbom build --format cyclonedx --output sbom.json
wefti audit build --json
```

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

### Why a configure ran

Every native configure that finishes generation writes a receipt at `CMakeFiles/wefti/why.v1.json` and keeps the receipt of the configure before it as `why.prev.v1.json`. Use `--why-rebuilt` to compare the two.

```sh
wefti explain --why-rebuilt -B build
```

The receipt records how the configure got its result (`noop`, `incremental`, or `full`), what the Ninja generation did, the listfiles that it read, a digest of the cache, and the environment variables that matter, such as `CC` and `CMAKE_PREFIX_PATH`. It stores digests of cache values, not the values. [Caching](CACHING.md#why-a-configure-ran) lists every field.

## Configure again on every save with `wefti watch`

`wefti watch` configures the project, then runs the same steps again each time a CMake input file changes.

```sh
wefti watch -B build --build
wefti watch --preset dev --build --test
wefti watch --once -B build          # run the steps one time and exit
```

| Option | Use |
| --- | --- |
| `-S <source-dir>` | Project source directory. The default is the current directory. |
| `-B <build-dir>` | Build directory. The default is the `binaryDir` of the preset, or `build` in the source directory. |
| `--preset <name>` | Configure with this configure preset. |
| `--build` | Build after each successful configure. |
| `--test` | Run `ctest --output-on-failure` after each successful build or configure. |
| `--interval <ms>` | Time between checks, from 1 to 3,600,000. The default is 300. |
| `--once` | Run the steps one time and exit. |

The command watches the listfiles that the last configure read (see [Why a configure ran](#why-a-configure-ran)), plus `CMakePresets.json` and `CMakeUserPresets.json`. With no receipt, it searches the source directory for `CMakeLists.txt`, `*.cmake`, and the two presets files. It skips `.git`, `node_modules`, the build directory, and the CMake data directory, and it never watches `CMakeCache.txt`, so a generated file cannot start a loop. After a change, it waits 200 ms for your editor to finish, then runs the steps in order and stops at the first step that fails. A failed configure does not end the watch, so you can save a fix and see the result. Press Ctrl-C to stop.

`wefti watch` exits with code 0 when the steps pass or when you stop a running watch, code 1 when a step fails in `--once` mode or the project cannot be read, and code 2 on invalid arguments.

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

## Update with `wefti self-update`

`wefti self-update` moves an install from the install script or an archive to the newest release.

```sh
wefti self-update --check        # show the current and the latest version, change nothing
wefti self-update                # install the newest release
wefti self-update --version 0.4.0
```

The command downloads `SHA256SUMS.txt` and the archive for your platform from [GitHub Releases](https://github.com/wefti/wefti/releases) with `curl`, and it checks the SHA-256 digest before it unpacks anything. It then runs the new binary, replaces `bin`, `share/cmake-4.5`, the man pages, and the completions, and runs the installed binary once more. If any step fails, the old files stay or return to their place, and the command exits with code 1. `--force` installs the same version again, installs an older latest release, or replaces `share/cmake-4.5` data that Wefti did not create. Run `gh attestation verify` on the archive for a provenance check.

The command refuses to update a copy that a package manager owns. It prints the right command instead, such as `brew upgrade wefti`, `scoop update wefti`, `winget upgrade Wefti.Wefti`, `nix profile upgrade wefti`, or `pip install -U wefti`. It exits with code 0 when the install is current or the update finishes, and with code 2 on invalid arguments.

## Run `cmake` through shims with `wefti shim`

`wefti shim` makes `cmake`, `ctest`, `cpack`, and `ccmake` run Wefti without touching your install or a package manager. It puts four small links in one shim directory. You put that directory at the start of `PATH`.

```sh
wefti shim enable                 # create the shims and print the PATH command
wefti shim status                 # show the shims and the first cmake on PATH
wefti shim disable                # remove the shims that Wefti created
wefti shim enable --write-rc      # also add the PATH block to your shell startup file
```

The shim directory is `~/.local/share/wefti/shims` on Linux and macOS and `%LOCALAPPDATA%\wefti\shims` on Windows. Use `--dir <path>` to choose another one. On Linux and macOS, each shim is a symbolic link to `wefti`. On Windows, each shim is a copy of `wefti-shim.exe`, which the installer places next to `wefti.exe`, and the file `wefti.target` in the shim directory names the engine. The launcher uses that file first, then a `wefti` next to itself, then `wefti` on `PATH`.

Wefti records what it created in `.wefti-shims.json`. `wefti shim enable` stops with exit code 1 when a file with a shim name belongs to someone else, and it changes nothing. `wefti shim disable` removes only a file that still matches the record, and it always removes the startup block that `--write-rc` added. `status` lists each file as `ok`, `missing`, or `changed by someone else`, and it warns when another `cmake` comes first on `PATH`.

Use `wefti shim install ninja` to add the optional Ninja shim, or `wefti shim uninstall ninja` to remove it. Both accept `--dir <path>`. The order of directories in `PATH` selects which `ninja` runs.

## Interactive cache editor and DAP debugger

### Terminal cache editor (`ccmake`)

Run `ccmake` or `wefti ccmake` to edit the cache in your terminal. It works on macOS, Linux, and Windows and needs no `ncurses`. Press `c` to configure and `g` to generate. Output from child programs stays in a scrollback buffer, and your terminal settings come back when you quit. The [ccmake manual](man/ccmake.1) lists every option and key.

### Debug Adapter Protocol server (`--debugger`)

Pass `--debugger --debugger-pipe=<path>` to debug a configure run or a `-P` script from your IDE. The server speaks the Debug Adapter Protocol, as CMake 4.5.1 does. The path is a Unix socket on macOS and Linux, or `\\.\pipe\<name>` on Windows. Pass `--debugger-dap-log=<file>` to record the messages. `-E capabilities` reports `"debugger": true` on these systems. The debugger turns off incremental replay, so breakpoints stop real execution.

## Profiling, hermetic audits, FetchContent lockfiles, and diagnostics

- **Configure profiling (`--profile[=<dir>]`).** Writes `trace.json`, `stacks.folded`, and an interactive `flamegraph.html` into `<dir>`, which defaults to `<build>/wefti-profile`. Each run is also kept under `run-<id>/`.
- **Rich errors (`--diagnostics=rich` or `--diagnostics=cmake`).** In native mode on a terminal, the default is `rich`, which points at the source line, suggests fixes, and ends with a `help:` line for four common failures. These are a package that `find_package()` cannot find (the line names `wefti explain why-not <Package>`), a missing target (`wefti explain --targets`), a link visibility that is not consistent, and a generator that differs from the one in the cache (`--fresh`). When you redirect error output, you get the `cmake` format, which has no `help:` line.
- **Hermetic checks (`--hermetic=warn` or `--hermetic=strict`).** Reports or rejects environment reads you did not declare, file reads outside the project and tool directories, child processes, and network access. Allow specific ones with `WEFTI_HERMETIC_ALLOW_ENV`, `WEFTI_HERMETIC_ALLOW_PATHS`, and `WEFTI_HERMETIC_ALLOW_PROGRAMS`.
- **FetchContent lockfiles (`--fetch-lock=off`, `auto`, `update`, or `frozen`).** Wefti pins archive hashes and Git commits. It uses `wefti.lock` if present, or `wefti-fetch.lock` for a fetch-only project. When online, Wefti can download pinned sources before `FetchContent_MakeAvailable()` asks for them.
- **Cache sharing and drift checks.** `wefti cache remote` shows remote settings and checks the connection. `wefti cache pull` restores a pack and verifies its entries. `wefti cache push` saves verified probe and configure entries to a remote pack. `wefti cache export` and `wefti cache import` share compiler check results through an archive. `wefti doctor -B <dir>` finds a stale `CMakeCache.txt` without running a compiler. See [Caching](CACHING.md).

## Language server

Run `wefti-lsp` or `wefti lsp`. It talks to your editor over standard input and output. Release builds can configure your project in memory, including changes you have not saved. If you build the server alone, use `cargo build --release -p wefti-lsp --features eval,stdio`. The [editor guide](../editors/README.md) shows how to set up your editor, and the [server guide](../crates/wefti-lsp/README.md) lists every setting.

- **Editing.** Completion, go to definition, document symbols, semantic tokens, and formatting that follows `wefti fmt` and the `[fmt]` settings.
- **Completion.** Inside `find_package()`, the server lists the config packages that it finds in `CMAKE_PREFIX_PATH`, in the `*_DIR` and prefix entries of `CMakeCache.txt`, in `PATH`, and in the usual install directories, together with the `Find` modules that ship with CMake. Inside `target_link_libraries()`, it lists the targets of the evaluated project and the targets that `add_library()` and `add_executable()` declare in your workspace, with their type, and it leaves out the target that you are editing. In `CMakePresets.json` and `CMakeUserPresets.json`, it completes the keys of each preset kind for the `version` of the file, the preset names for `inherits`, `configurePreset`, and workflow steps, and macros such as `${sourceDir}` and `$env{`.
- **Evaluated inlay hints.** Inline labels show the value of `${VAR}` references, the effective link visibility for plain `target_link_libraries()` calls, and the policy version range from `cmake_minimum_required()`.
- **Dependency definitions.** Go to Definition can open imported target declarations, sources under the selected build's `_deps` directory for `FetchContent`, and bundled CMake modules.
- **Code lenses.** An **Explain target** action appears above target declarations. A `find_package()` lens shows the version and file from the saved configure trace and opens the selected file.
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

To install the VS Code package for this release, run `code --install-extension wefti-0.4.0.vsix`. Select the **Explain target** code lens or run **Wefti: Explain Target** (`wefti.explain`) at a target declaration. The extension calls `wefti/explainTarget` and opens a read-only Markdown tab with the saved configure data and available details from the current evaluation.

Enable inlay hints in Zed to see the evaluated labels. Go to Definition can open the dependency files that the server finds.

Turn off other CMake language extensions in the same workspace, so you do not see each result twice. For other editors, see the [editor guide](../editors/README.md).

## Neovim

The supplied `wefti.lua` configuration uses an `on_attach` hook to enable inlay hints in CMake buffers when the server supports them. Use the Neovim client to refresh code lenses. The **Explain target** action needs a client command handler. See the [Neovim setup](../editors/neovim/README.md).

## CI and pre-commit

The `actions/setup-wefti` GitHub Action runs on Node.js 24. It installs Wefti, adds the `cmake`, `ctest`, `cpack`, and `ccmake` aliases by default, and enables GitHub Actions Cache v2 for later steps. See [Setup Wefti](../actions/setup-wefti/README.md) and [Caching](CACHING.md#cache-between-ci-jobs).

The `.pre-commit-hooks.yaml` file in the repository root supplies the `wefti-fmt`, `wefti-fmt-fix`, and `wefti-lint` hooks. See the [editor guide](../editors/README.md#pre-commit).

Outside GitHub Actions, the container image `ghcr.io/wefti/wefti` runs `wefti` as its entry point, and the PyPI packages `wefti` and `wefti-cmake` serve Python builds. Set `WEFTI_PROBE_CACHE=on` and `WEFTI_CACHE_DIR` to a saved directory to reuse compiler checks when a job calls `cmake`.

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

- **Install scripts.** `scripts/install.sh` (Linux and macOS) and `scripts/install.ps1` (Windows) pick the archive for your computer and check its SHA-256 digest. `--wire-shell` and `-WireShell` also set up your shell. The short URLs `https://wefti.dev/install.sh` and `https://wefti.dev/install.ps1` serve the same scripts. `install.ps1` also installs `wefti-shim.exe`, which `wefti shim enable` needs on Windows. Update an install with [`wefti self-update`](#update-with-wefti-self-update).
- **Homebrew, Scoop, and WinGet.** `brew install wefti/tap/wefti`, `scoop bucket add wefti https://github.com/wefti/scoop-bucket` then `scoop install wefti/wefti`, or `winget install Wefti.Wefti`. These packages put only `wefti`, `wefti-lsp`, and `wefti-verify` on `PATH`, so they do not conflict with an installed CMake.
- **Nix.** The root `flake.nix` builds from source for `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`. Run `nix profile install github:wefti/wefti` for the `wefti` commands, `nix profile install github:wefti/wefti#wefti-dropin` to also get `cmake`, `ctest`, `cpack`, and `ccmake`, or `nix develop github:wefti/wefti` for a development shell.
- **`cargo-binstall`.** Run `cargo binstall --git https://github.com/wefti/wefti wefti-cli`. This installs only the `wefti` program. Before you configure a project, set `WEFTI_VENDORED_DATA_ROOT` to the `share/cmake-4.5` directory of a release archive, unless the build includes the `embedded-data` feature (ADR-063).
- **PyPI.** `pip install wefti` installs `wefti` and `wefti-lsp` with the CMake data, and `pip install wefti-cmake` adds `cmake`, `ctest`, `cpack`, and `ccmake` for builds with `scikit-build-core`.
- **Container.** `docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest -S . -B build` configures a project in a `linux/amd64` or `linux/arm64` container.

See [Packaging](../packaging/README.md) for details, including the wheels and the container image.

## Rust and WebAssembly API

`wefti-api` runs configure and `explain` inside your own Rust program through the `wefti_host::Host` trait. It builds for `wasm32-unknown-unknown` and `wasm32-wasip1` with `default-features = false`. See [wefti-api](../crates/wefti-api/README.md).

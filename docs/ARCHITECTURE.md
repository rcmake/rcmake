# Architecture

Wefti has 41 Rust crates with no dependency cycles. They follow the same four stages as CMake 4.5.1, and add the editor, debugger, terminal, and language tools around them. Every crate forbids `unsafe` code (`unsafe_code = "forbid"`). The one exception is the audited Windows system call file `crates/wefti-winproc/src/ffi.rs` (ADR-056).

## Contents

- [Execution pipeline](#execution-pipeline)
- [Resolution layers](#resolution-layers)
- [Workspace crate map](#workspace-crate-map)
- [The `Host` abstraction](#the-host-abstraction)
- [CMake 4.5.1 invariants](#cmake-451-invariants)
- [Native stack use](#native-stack-use)
- [Verification](#verification)

## Execution pipeline

```text
1. Command line  wefti-cli, wefti-presets, wefti-ccmake, wefti-dap
                      |
                      v
2. Configure     wefti-syntax -> wefti-expr -> wefti-eval + wefti-commands
                      |
                      v
                 wefti-model (ProjectModel)
                      |
                      v
3. Generate      wefti-resolve + wefti-genex (ResolvedTarget, BuildGraph)
                      |
                      +-> wefti-gen-ninja, wefti-gen-make, wefti-gen-xcode, wefti-gen-vs
                      +-> wefti-gen-common (File API, install scripts, CTest, CPS, SBOM, compile_commands)
                      |
                      v
4. Use           cmake --build, cmake --install, wefti-ctest, wefti-cpack
```

1. **Command line (`wefti-cli`, `wefti-presets`, `wefti-ccmake`, `wefti-dap`).** The program picks `cmake`, `ccmake`, `ctest`, `cpack`, `wefti-lsp`, or native `wefti` from the name you call (`argv[0]`). It reads the options and Presets v13. It can also start the debugger server (`--debugger`) or the `ccmake` terminal editor.
2. **Configure (`wefti-syntax`, `wefti-regex`, `wefti-expr`, `wefti-eval`, `wefti-commands`).** The parser reads `CMakeLists.txt` and `.cmake` files. The evaluator runs the commands, tracks scopes, policies, and messages, replays unchanged work, and updates `CMakeCache.txt`. The result is a `ProjectModel`.
3. **Generate (`wefti-resolve`, `wefti-genex`, `wefti-gen-*`).** The resolver works out each target for each configuration, including generator expressions, usage requirements passed between targets, link lines, C++20 and Fortran modules, CUDA, HIP, Swift, and Qt AUTOGEN. It turns the result into a `BuildGraph`, which lists the build steps. Each generator only writes the `BuildGraph` in its own file format. `wefti-gen-common` writes the shared files, such as File API replies, `compile_commands.json`, install scripts, CTest files, exports, CPS, and SBOM.
4. **Build, test, package, and inspect (`wefti-cli`, `wefti-ctest`, `wefti-cpack`, `wefti-buildinfo`, `wefti-language-tools`).** `--build` and `--install` run builds and installs. `ctest` runs tests, and `cpack` makes archives and installers. `wefti-buildinfo` powers `diff-config` and `verify`. `wefti-language-tools` powers `fmt`, `lint`, and `wefti-lsp`.

`wefti-api` runs stages 2 and 3 inside other Rust programs. `wefti-lsp` uses it to answer editor questions with real values, and `wefti-wasm` uses it for the browser playground.

## Resolution layers

| Layer | Owner | Contents |
| --- | --- | --- |
| `ProjectModel` | `wefti-model` | Raw configure state including cache entries, properties, directories, targets, tests, and install rules with backtraces |
| `ResolvedTarget` | `wefti-resolve` | Typed per-configuration target facts with generator expressions evaluated, read by File API and `install(EXPORT)` |
| `BuildGraph` | `wefti-resolve` | Compile, link, device-link, and custom-command steps with escaped arguments plus the install manifest, read by generators and `wefti-build` |

Some generator expressions, such as `$<TARGET_PROPERTY:...>`, need facts that only the resolver has. So `wefti-genex` defines the `GenexHost` trait and `wefti-resolve` implements it. This keeps the crates free of cycles.

## Workspace crate map

The "Depends on" column lists workspace crates only. See [ADR-001 through ADR-062](ADR.md) for the design decisions.

### Foundation and language

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `wefti-base` | Byte strings, CMake lists, truthiness (`is_on`, `is_off`), versions, lexical paths, hashes, and resource limits | none |
| `wefti-json` | JsonCpp-compatible JSON parser and writers for `string(JSON)`, presets, File API, and SARIF | `base` |
| `wefti-diag` | Source spans, backtraces, CMake 4.5.1 diagnostic text, policy registry `CMP0000` to `CMP0226`, and SARIF 2.1.0 | `base`, `json` |
| `wefti-host` | `Host` trait for filesystem, environment, process, and clock access, plus `NativeHost`, `PureHost`, and conformance suite | `base` |
| `wefti-winproc` | Audited Windows system calls for parent build tool lookup, process identity, and a detached launch that inherits only listed handles (ADR-056). Only `src/ffi.rs` contains `unsafe` code | `base` |
| `wefti-syntax` | Raw-byte lexer, strict `ListFile` parser, and lossless concrete token stream (`0..src.len()`) for `fmt`, `lint`, and `lsp` | `base`, `diag` |
| `wefti-regex` | Independent CMake (KWSys) byte regex engine with `CMAKE_MATCH_<n>` and glob conversion | `base` |
| `wefti-expr` | Variable expansion (`${}`, `$ENV{}`, `$CACHE{}`), escapes, `if()` and `while()` evaluation, and `configure_file` expansion | `base`, `diag`, `host`, `regex`, `syntax` |
| `wefti-genex` | Generator expression parser, evaluator, `GenexHost` trait, and `GENEX_STRIP` helpers | `base`, `diag`, `regex` |

### Configure, resolution, and build

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `wefti-model` | Cache store, property maps, global state, and arena-based `ProjectModel` (`vs-cross` and `xcode-cross` test features) | `base`, `diag` |
| `wefti-eval` | Script interpreter, variable, policy, and diagnostic scopes, `function`, `macro`, `block`, `DebugHook`, setup-checkpoint replay journal, and hermetic policy | `base`, `diag`, `expr`, `host`, `json`, `model`, `regex`, `syntax` |
| `wefti-commands` | Built-in CMake commands, `project()`, `enable_language()`, `try_compile()`, probe cache, replay activation, and FetchContent | `archive` (opt), `base`, `build`, `cps`, `diag`, `eval`, `expr`, `fetch` (opt), `genex`, `host`, `instrument`, `json`, `model`, `regex`, `resolve`, `store` (opt), `syntax` |
| `wefti-presets` | Presets schema v13 loader, `include` resolution, inheritance, conditions, and macro expansion | `base`, `diag`, `host`, `json`, `regex` |
| `wefti-resolve` | Per-config target resolution, transitive usage requirements, link lines, RPATH, CUDA, HIP, Swift, Fortran, Qt AUTOGEN, PCH, unity builds, and `BuildGraph` lowering | `base`, `cxxmodules`, `diag`, `fortran`, `genex`, `host`, `json`, `model` |
| `wefti-build` | In-process `BuildGraph` executor for `try_compile()` and generator-less build fallback | `base`, `cxxmodules`, `diag`, `gen-common`, `host`, `resolve` |
| `wefti-cxxmodules` | C++20 named modules, P1689r5 depfiles, `CXXDependInfo.json`, `CXXModules.json`, Ninja `dyndep`, and module maps | `base`, `json` |
| `wefti-fortran` | Pure-Rust Fortran source scanning and `.mod` dependency collation with no disk access | `base` |

### Generators, test, package, and storage

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `wefti-gen-common` | Shared generator outputs including File API, `compile_commands.json` (plus native multi-config databases), `cmake_install.cmake`, `CTestTestfile.cmake`, exports, CPS, and SBOM | `base`, `cps`, `diag`, `genex`, `host`, `json`, `model`, `regex`, `resolve` |
| `wefti-gen-ninja` | `Ninja` and `Ninja Multi-Config` generators with response files, depfiles, Swift multi-edge rules, and C++20 `dyndep` | `base`, `cxxmodules`, `diag`, `gen-common`, `genex`, `host`, `model`, `resolve` |
| `wefti-gen-make` | `Unix Makefiles` and Windows `NMake Makefiles` generators (ADR-053) | `base`, `diag`, `gen-common`, `genex`, `host`, `model`, `resolve` |
| `wefti-gen-xcode` | `Xcode` generator for `project.pbxproj`, schemes, workspace settings, Swift settings, and `xcodebuild` plans (ADR-014) | `base`, `diag`, `gen-common`, `host`, `model`, `resolve` |
| `wefti-gen-vs` | `Visual Studio 17 2022` (`.sln`) and `18 2026` (`.slnx`) generators for `.vcxproj`, filters, stable GUIDs, and MSBuild plans (ADR-015) | `base`, `diag`, `gen-common`, `genex`, `host`, `model`, `resolve` |
| `wefti-ctest` | `ctest` driver for `CTestTestfile.cmake`, parallel scheduling, GNU make jobserver, fixtures, resources, JUnit and dashboard XML, and `-S` scripts | `base`, `commands`, `diag`, `eval`, `expr`, `host`, `instrument`, `json`, `model`, `presets`, `regex` |
| `wefti-cpack` | `cpack` driver for archives (`TGZ`, `TXZ`, `TZST`, `TBZ2`, `TZ`, `TAR`, `STGZ`, `ZIP`, `7Z`), Linux `DEB` and `RPM`, `External`, macOS `Bundle`, `DragNDrop`, `productbuild`, Windows `WIX` (v3 and v4), and cross-platform `NSIS`, `NSIS64`, and `IFW` (ADR-010, ADR-042) | `archive`, `base`, `commands`, `diag`, `eval`, `host`, `json`, `presets` |
| `wefti-cps` | Common Package Specification 0.15.0 data model, writer, and validating reader (ADR-013) | `base`, `diag`, `json` |
| `wefti-instrument` | Instrumentation API v1 (data v1.2) queries, snippets, index files, hooks, and traces (ADR-013) | `base`, `host`, `json`, `winproc` (Windows) |
| `wefti-tool-e` | Built-in `cmake -E` utilities including `tar`, hashes, `cmake_ninja_dyndep`, and Fortran and Qt tool drivers | `archive`, `base`, `cxxmodules`, `diag`, `fortran`, `host`, `json` |
| `wefti-archive` | `tar`, gzip, xz, zstd, bzip2, zip, and 7-Zip codecs, path checks, and deterministic portable cache archives | `base`, `host` |
| `wefti-store` | Content-addressed probe blob store, input stamps, garbage collection, portable import and export, and remote cache recovery | `base`, `host`, `json` |
| `wefti-fetch` | FetchContent archive cache, Git mirrors, and project lockfiles (ADR-021) | `base`, `host`, `json` (opt), `store` (opt) |

### Developer tools, front ends, and verification

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `wefti-buildinfo` | Bounded readers and 6-section comparator for File API replies, `CMakeCache.txt`, `compile_commands.json`, and find traces, never invoking `cmake` (ADR-043) | `base`, `host`, `json` |
| `wefti-language-tools` | `.wefti.toml` configuration loader, bounded file discovery, lossless formatter (`wefti fmt`), and 12-rule static linter with autofix (`wefti lint --fix`) (ADR-044 and ADR-060) | `base`, `diag`, `expr`, `host`, `json`, `syntax` |
| `wefti-ccmake` | Terminal cache editor (`ccmake`) for macOS, Linux, and Windows (ADR-040 and ADR-049) | `base`, `model` |
| `wefti-dap` | CMake 4.5.1 `--debugger` Debug Adapter Protocol server over Unix domain sockets and Windows named pipes with bounded frames (ADR-041 and ADR-050) | `base`, `diag`, `eval`, `host`, `json`, `model` |
| `wefti-cli` | Multi-call `wefti` binary dispatching `cmake`, `ccmake`, `ctest`, `cpack`, `wefti-lsp`, and native subcommands (`explain`, `diff-config`, `fmt`, `lint`, `unused`, `graph`, `verify`, `doctor`, `cache`, `preset`) | `api`, `archive`, `base`, `buildinfo`, `ccmake`, `commands`, `cpack`, `ctest`, `dap`, `diag`, `eval`, `gen-common`, `gen-make`, `gen-ninja`, `gen-vs` (Windows or `vs-cross`), `gen-xcode` (macOS or `xcode-cross`), `genex`, `host`, `instrument`, `json`, `language-tools`, `lsp`, `model`, `presets`, `resolve`, `store`, `syntax`, `tool-e` |
| `wefti-shim` | Tiny dependency-free safe-Rust Windows launcher shim forwarding `cmake.exe`, `ctest.exe`, `cpack.exe`, `ccmake.exe`, and `wefti-lsp.exe` to sibling `wefti.exe` (ADR-048) | none |
| `wefti-api` | In-process `run_configure`, workspace index, provenance, `explain` queries, and `unused` and `graph` analysis, compiling to WebAssembly with `--no-default-features` (ADR-023, ADR-024, and ADR-061) | `base`, `commands`, `diag`, `eval`, `genex`, `host`, `json`, `model`, `resolve`, `syntax` |
| `wefti-lsp` | CMake LSP server sharing `wefti-language-tools` formatting, 12 lint rules, and autofix quick fixes, with workspace references and rename, an optional `eval` snapshot for hover provenance, inactive branch dimming, and `compile_commands.json` sync on save, and a `stdio` binary (ADR-060) | `api` (opt), `base`, `diag`, `gen-common` (opt), `genex` (opt), `host`, `json`, `language-tools`, `model` (opt), `presets` (opt), `resolve` (opt), `syntax` |
| `wefti-wasm` | Browser playground WASI runtime on `PureHost`, built into `site/wasm/` with no `unsafe` and no `wasm-bindgen` | `api`, `base`, `diag`, `gen-common`, `gen-ninja`, `host`, `json`, `model`, `presets`, `resolve` |
| `wefti-harness` | Isolated differential harness (`wefti-harness`) and sibling `wefti-verify` companion binary, linking no configure or generator engine crate (ADR-045) | `base`, `buildinfo`, `host`, `json`, `presets` |
| `wefti-fuzz` | Safe-Rust seeded generative fuzzer covering 14 parsers, never linked into `wefti` (ADR-016) | `archive`, `base`, `cps`, `diag`, `expr`, `fortran`, `genex`, `host`, `json`, `presets`, `regex`, `store`, `syntax` |

## The `Host` abstraction

The engine reaches files, environment variables, processes, and the clock only through the `Host` trait. Tests can then swap in a fake computer. `clippy.toml` bans direct calls to `std::fs`, `std::env`, `std::process`, and the system clock everywhere except `wefti-host`, the `wefti-cli` entry point, and `wefti-harness`.

- **`NativeHost`.** The real operating system. It uses `rustix` on Unix and job objects on Windows to group processes and stop them on timeout. It reads the environment once and gives child processes their changes, so the engine never calls `std::env::set_var`.
- **`PureHost`.** A computer in memory, with files, symbolic links, fake timestamps, scripted child processes, and ordered output. Unit tests and WebAssembly builds use it.

Every `Host` is `Send + Sync`, accepts only absolute paths, keeps the raw operating system error text so messages match CMake, and passes `wefti_host::conformance::run_all`. Small wrappers around a `Host` add features without changing the evaluator. They are `JournalHost` for the probe cache and replay, `CaptureHost` for `ccmake` output, the hermetic input checks, and the unsaved editor files in `wefti-lsp`.

## CMake 4.5.1 invariants

1. **Policy baseline.** `cmake_minimum_required(VERSION <x>)` below 3.5 errors unless `CMAKE_POLICY_VERSION_MINIMUM` is 3.5 or higher, and `CMP0000` through `CMP0065` always use NEW behavior.
2. **`if()` auto-dereference.** Unquoted operands in specific operator positions dereference as variable names while quoted strings never dereference (`CMP0054` NEW). Truthy and falsy constants match CMake 4.5.1 exactly.
3. **Scopes.** `macro()` expands textually in the caller's scope (`return()` exits the enclosing function or file), `function()` creates a variable scope (`PARENT_SCOPE` and `return(PROPAGATE ...)`), and `block()` scopes variables and policies.
4. **Regular expressions.** `wefti-regex` implements the KWSys dialect (no non-greedy quantifiers, distinct anchor rules, `CMAKE_MATCH_<n>` side effects) from scratch.
5. **Generator expressions.** Configure preserves unevaluated `$<...>` strings and multi-config generators evaluate them once per configuration.
6. **macOS defaults.** The default compiler stays `/usr/bin/cc`, and `-isysroot` is emitted only when `CMAKE_OSX_SYSROOT` is set.
7. **Lists.** Lists split on `;` with `\;` escapes and bracket awareness via `wefti-base::list`.
8. **Bundled modules.** `CMAKE_ROOT` points to `share/cmake-4.5` next to the binary so `project()` and `enable_language()` execute upstream CMake 4.5.1 modules directly.
9. **Recursion limit.** `CMAKE_MAXIMUM_RECURSION_DEPTH` (default 1000) stops deep script recursion and structured block nesting cleanly instead of crashing.

## Native stack use

Counting command depth does not tell how much stack memory is in use. So `wefti_eval::stack_guard` estimates it from the addresses of local variables on each command call (ADR-037).

| Thread | Stack | Budget |
| --- | --- | --- |
| Main `wefti` worker | 64 MiB | 56 MiB |
| Parallel probe worker | 16 MiB | 12 MiB |
| Language server evaluation | 32 MiB | 24 MiB |
| API caller that sets no budget | At least 2 MiB free | 1 MiB |

On `wasm32` there is no stack guard, and command and block depth stop at 200.

Measured stack bytes per recursion level from `stack_bytes_per_level` on macOS arm64 are 8,055 debug and 2,726 release for `function()`, 7,719 debug and 2,726 release for `macro()`, and 13,786 debug and 5,416 release for `cmake_language(EVAL CODE)`. At 1,000 levels, the deepest release path uses about 5.4 MB inside the 56 MiB worker budget.

## Verification

A fixed CMake 4.5.1 binary is the reference that Wefti is tested against, called the oracle. Only `wefti-harness` (including `wefti-verify`), `tools/`, and differential tests read `WEFTI_ORACLE_CMAKE`. The `wefti` binary never executes upstream `cmake`, enforced by `tools/measure/licence_scan.py`.

| Layer | Suite and tool | Pass criterion |
| --- | --- | --- |
| 1 | Unit and integration tests (`cargo test --workspace`) | Pass on Linux, macOS, and Windows across `PureHost` and `NativeHost` |
| 2 | Recorded CLI and script cases (`wefti-harness`) | Byte-exact stdout, stderr, generated files, and exit code after path normalization |
| 3 | Upstream `Tests/RunCMake` (`runcmake_eval.py`) | Same pass or fail outcome and diagnostic matches across 3 OSes |
| 4 | Independent black-box suite (`independent_verify.py`) | All 679 checks across 20 scenarios pass and match on both binaries |
| 5 | 10 large C++ projects (`large_projects_local.py`) | L1 configure diagnostics, cache, File API, and graph edges, plus L2 Ninja dry-run commands |
| 6 | Fuzzing and ecosystem (`wefti-fuzz`, `ecosystem_eval.py`, `vcpkg`) | Zero panics across 14 parsers and package-manager build parity |
| 7 | Sealed 240-repository unseen holdout (`unseen_eval.py`) | Aggregate parity measured once on the frozen release binary |

Xcode and Visual Studio diffs compare canonical forms produced by `tools/measure/pbxproj_canon.py` and `tools/measure/vs_canon.py`. Benchmark and soundness checks run via `bench_eval.py`, `bench_configure.py`, `bench_giants.py`, `determinism.py`, `probe_cache_eval.py`, and `mutation_eval.py`.

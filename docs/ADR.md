# Architectural decision records

We verified each decision below against the pinned CMake 4.5.1 oracle.

## Contents

- [ADR-001 Toolchain, workspace layout, strict lints, and dependency policy](#adr-001-toolchain-workspace-layout-strict-lints-and-dependency-policy)
- [ADR-002 Byte-oriented value model, lists, truthiness, and versions](#adr-002-byte-oriented-value-model-lists-truthiness-and-versions)
- [ADR-003 Diagnostics, policy registry CMP0000 to CMP0226, and SARIF 2.1.0](#adr-003-diagnostics-policy-registry-cmp0000-to-cmp0226-and-sarif-210)
- [ADR-004 Deterministic Host abstraction with NativeHost and PureHost](#adr-004-deterministic-host-abstraction-with-nativehost-and-purehost)
- [ADR-005 Lexer, parser, clean-room regex VM, evaluator, and oracle harness](#adr-005-lexer-parser-clean-room-regex-vm-evaluator-and-oracle-harness)
- [ADR-006 Generator expression engine in wefti-genex](#adr-006-generator-expression-engine-in-wefti-genex)
- [ADR-007 Arena-based ProjectModel, directory scopes, and transitive usage resolution](#adr-007-arena-based-projectmodel-directory-scopes-and-transitive-usage-resolution)
- [ADR-008 Compiler bootstrap, vendored Modules, and in-process try_compile](#adr-008-compiler-bootstrap-vendored-modules-and-in-process-try_compile)
- [ADR-009 Three-layer resolution IR, generators, File API v2.12, and minimal ctest](#adr-009-three-layer-resolution-ir-generators-file-api-v212-and-minimal-ctest)
- [ADR-010 Native cpack engine and archive and macOS packaging in wefti-cpack](#adr-010-native-cpack-engine-and-archive-and-macos-packaging-in-wefti-cpack)
- [ADR-011 Full wefti-ctest, discover_tests, and cmake --workflow](#adr-011-full-wefti-ctest-discover_tests-and-cmake---workflow)
- [ADR-012 C++20 named modules and Ninja dyndep](#adr-012-c20-named-modules-and-ninja-dyndep)
- [ADR-013 Common Package Specification, SPDX 3.0.1 SBOM, and Instrumentation API v1](#adr-013-common-package-specification-spdx-301-sbom-and-instrumentation-api-v1)
- [ADR-014 Native Xcode generator in wefti-gen-xcode](#adr-014-native-xcode-generator-in-wefti-gen-xcode)
- [ADR-015 Native Visual Studio generator in wefti-gen-vs](#adr-015-native-visual-studio-generator-in-wefti-gen-vs)
- [ADR-016 Benchmarks, safe-Rust fuzzing, and release hardening](#adr-016-benchmarks-safe-rust-fuzzing-and-release-hardening)
- [ADR-017 Windows host services and 7-Zip archives](#adr-017-windows-host-services-and-7-zip-archives)
- [ADR-018 Native compiler probe cache](#adr-018-native-compiler-probe-cache)
- [ADR-019 Verified probe lookahead](#adr-019-verified-probe-lookahead)
- [ADR-020 Incremental configure replay in creation order](#adr-020-incremental-configure-replay-in-creation-order)
- [ADR-021 FetchContent lockfiles and frozen reuse](#adr-021-fetchcontent-lockfiles-and-frozen-reuse)
- [ADR-022 Native and compatibility command lines](#adr-022-native-and-compatibility-command-lines)
- [ADR-023 In-process configure API and evaluated editor queries](#adr-023-in-process-configure-api-and-evaluated-editor-queries)
- [ADR-024 WebAssembly configure engine](#adr-024-webassembly-configure-engine)
- [ADR-025 CUDA, Fortran, and Qt AUTOGEN build rules](#adr-025-cuda-fortran-and-qt-autogen-build-rules)
- [ADR-026 ELF runtime dependency scans and install runtime paths](#adr-026-elf-runtime-dependency-scans-and-install-runtime-paths)
- [ADR-027 File API reply reuse by content hash](#adr-027-file-api-reply-reuse-by-content-hash)
- [ADR-028 CMake runtime policy warning summaries](#adr-028-cmake-runtime-policy-warning-summaries)
- [ADR-029 Stable legacy regex install order](#adr-029-stable-legacy-regex-install-order)
- [ADR-030 Xcode per-language source flags](#adr-030-xcode-per-language-source-flags)
- [ADR-031 Install strip guard for CMAKE_STRIP](#adr-031-install-strip-guard-for-cmake_strip)
- [ADR-032 Probe compiler write scope](#adr-032-probe-compiler-write-scope)
- [ADR-033 Direct dependencies without an earlier record](#adr-033-direct-dependencies-without-an-earlier-record)
- [ADR-034 Release builds abort on panic](#adr-034-release-builds-abort-on-panic)
- [ADR-035 Private local cache root](#adr-035-private-local-cache-root)
- [ADR-036 Command argument caps and live variable budget](#adr-036-command-argument-caps-and-live-variable-budget)
- [ADR-037 Native stack guard](#adr-037-native-stack-guard)
- [ADR-038 GNU make jobserver access](#adr-038-gnu-make-jobserver-access)
- [ADR-039 Sound incremental replay under toolchains, presets, preload scripts, and PreLoad.cmake](#adr-039-sound-incremental-replay-under-toolchains-presets-preload-scripts-and-preloadcmake)
- [ADR-040 Clean-room Rust ccmake terminal interface](#adr-040-clean-room-rust-ccmake-terminal-interface)
- [ADR-041 CMake 4.5.1 debugger DAP server](#adr-041-cmake-451-debugger-dap-server)
- [ADR-042 CPack native installer generators and CUDA, HIP, and Swift lowering](#adr-042-cpack-native-installer-generators-and-cuda-hip-and-swift-lowering)
- [ADR-043 Expanded explain queries and diff-config in wefti-buildinfo](#adr-043-expanded-explain-queries-and-diff-config-in-wefti-buildinfo)
- [ADR-044 Lossless concrete syntax, language tools, and LSP integration](#adr-044-lossless-concrete-syntax-language-tools-and-lsp-integration)
- [ADR-045 Isolated verify companion and native multi-configuration compile databases](#adr-045-isolated-verify-companion-and-native-multi-configuration-compile-databases)
- [ADR-046 Stale CMakeCache.txt drift tracking and portable probe-cache exchange](#adr-046-stale-cmakecachetxt-drift-tracking-and-portable-probe-cache-exchange)
- [ADR-047 Unified version banner and native build-time regeneration persona](#adr-047-unified-version-banner-and-native-build-time-regeneration-persona)
- [ADR-048 Windows launcher shim and compressed LSP catalog](#adr-048-windows-launcher-shim-and-compressed-lsp-catalog)
- [ADR-049 Native Windows ccmake console backend](#adr-049-native-windows-ccmake-console-backend)
- [ADR-050 Windows named-pipe DAP transport](#adr-050-windows-named-pipe-dap-transport)
- [ADR-051 Portable single-file cross-machine diff-config snapshots](#adr-051-portable-single-file-cross-machine-diff-config-snapshots)
- [ADR-052 Native package manager distribution and manifest CI gate](#adr-052-native-package-manager-distribution-and-manifest-ci-gate)
- [ADR-053 Native NMake Makefiles generator on Windows](#adr-053-native-nmake-makefiles-generator-on-windows)
- [ADR-054 Persona-gated developer experience commands and typo hints](#adr-054-persona-gated-developer-experience-commands-and-typo-hints)
- [ADR-055 Windows code page conversion through encoding_rs](#adr-055-windows-code-page-conversion-through-encoding_rs)
- [ADR-056 Windows process FFI for direct-build instrumentation (`wefti-winproc`)](#adr-056-windows-process-ffi-for-direct-build-instrumentation-wefti-winproc)
- [ADR-057 Access control lists for protected SDK directories](#adr-057-access-control-lists-for-protected-sdk-directories)
- [ADR-058 First-party VS Code and Zed editor extensions](#adr-058-first-party-vs-code-and-zed-editor-extensions)
- [ADR-059 Six-target release matrix, Nix flake, cargo-binstall metadata, and automated manifest publishing](#adr-059-six-target-release-matrix-nix-flake-cargo-binstall-metadata-and-automated-manifest-publishing)
- [ADR-060 Lint autofix, 12 lint rules, and evaluated language server features](#adr-060-lint-autofix-12-lint-rules-and-evaluated-language-server-features)
- [ADR-061 In-memory unused and graph analysis commands](#adr-061-in-memory-unused-and-graph-analysis-commands)
- [ADR-062 Permanent project brand rename to `wefti` (`Wefti`)](#adr-062-permanent-project-brand-rename-to-wefti-wefti)
- [ADR-063 Embedded compressed CMake data archive and cold-crate size profile](#adr-063-embedded-compressed-cmake-data-archive-and-cold-crate-size-profile)
- [ADR-064 Day-2 distribution with self-update, shims, PyPI wheels, a GitHub Action, and a container image](#adr-064-day-2-distribution-with-self-update-shims-pypi-wheels-a-github-action-and-a-container-image)
- [ADR-065 Live no-op fast path, split rerun domain, and default Ninja fragment cache](#adr-065-live-no-op-fast-path-split-rerun-domain-and-default-ninja-fragment-cache)
- [ADR-066 Configure receipts, watch mode, editor completions, and diagnostic hints](#adr-066-configure-receipts-watch-mode-editor-completions-and-diagnostic-hints)
- [ADR-067 Explicit probe cache opt-in in compatibility mode](#adr-067-explicit-probe-cache-opt-in-in-compatibility-mode)
- [ADR-068 Built-in Ninja-compatible build executor (`wefti-ninja` and `wefti build`)](#adr-068-built-in-ninja-compatible-build-executor-wefti-ninja-and-wefti-build)
- [ADR-069 Remote cache trust levels, pack transport, and GitHub Actions Cache v2](#adr-069-remote-cache-trust-levels-pack-transport-and-github-actions-cache-v2)
- [ADR-070 Unified `wefti.lock` and native workflow commands](#adr-070-unified-weftilock-and-native-workflow-commands)
- [ADR-071 Compact binary configure replay snapshots and partial leaf generation (F2)](#adr-071-compact-binary-configure-replay-snapshots-and-partial-leaf-generation-f2)

---

## ADR-001 Toolchain, workspace layout, strict lints, and dependency policy

Accepted on 2026-11-23.

### Decision

1. **Toolchain and edition.** Pin `rust-toolchain.toml` to Rust `1.99.1` with `rustfmt` and `clippy`, set workspace `edition = "2024"`, `rust-version = "1.99"`, and `resolver = "3"`, and commit `Cargo.lock`.
2. **Workspace crates.** Adopt the crate map from `docs/ARCHITECTURE.md` along with three focused foundation and utility crates.
   - `wefti-base` holds byte strings, lists, truthiness, versions, paths, hashes, time, random values, and resource limits.
   - `wefti-json` provides a jsoncpp-compatible JSON parser and writers for `string(JSON)`, Presets, File API, `-E capabilities`, and SARIF.
   - `wefti-archive` provides the shared `tar`, `zip`, `gzip`, `xz`, and `zstd` archive engine for `file(ARCHIVE_*)`, `cmake -E tar`, and `cpack`.
   - `wefti-model` stays a separate crate so `wefti-eval` contracts remain stable as the project model grows.
3. **Mechanical enforcement through lints and `clippy.toml`.**
   - Set `unsafe_code = "forbid"` in workspace lints and place `#![forbid(unsafe_code)]` in every crate root.
   - ADR-056 grants the only exception: the audited Windows FFI file `crates/wefti-winproc/src/ffi.rs`.
   - Set `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, `print_stderr`, `exit`, `indexing_slicing`, `string_slice`, `iter_over_hash_type`, `disallowed_methods`, `missing_docs`, `unreachable_pub`, and `broken_intra_doc_links` to `warn` in `Cargo.toml`, and enforce them with `-D warnings` in `scripts/gate.sh`.
   - Configure `clippy.toml` to ban direct `std::fs::*`, `std::env::*`, `std::process::Command::new`, `std::process::exit`, and `std::time::{SystemTime,Instant}::now` across every crate except the explicitly `#[allow]`-annotated modules in `wefti-host::native`, `wefti-cli/src/main.rs`, and `wefti-harness`.
4. **Permissive dependency allowlist.** Permit only `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, and `0BSD`.
   - **Adopted crates.** `bstr` with `default-features = false` and `features = ["std", "alloc"]`, `indexmap`, `memchr`, `thiserror`, `jiff`, `rustix`, `md-5`, `sha1`, `sha2`, `sha3`, `flate2`, `tar`, `zip` (deflate only), `zstd` (under its BSD-3 option), and `liblzma` pinned to `>= 5.6.2`. `serde` and `serde_json` support the test harness and tools.
   - **Probe and journal records.** Reuse the locked `serde` and `serde_json` versions for internal journal and probe records with `preserve_order` disabled, while keeping `wefti-json` for CMake-compatible JSON.
   - **Rejected crates.** Reject `regex` and `fancy-regex` for having the wrong dialect, `glob` and `globset` for having the wrong semantics, `clap` for failing to match CMake's irregular argument and error grammar, `camino` because it cannot hold non-UTF-8 Unix paths, `dirs` and `directories` because they depend on MPL-2.0 `option-ext`, `xz2` because it is unmaintained, `webpki-roots` because it uses CDLA-Permissive-2.0, and `aws-lc-rs` because it brings OpenSSL and a circular CMake build dependency. ADR-010 later accepted `bzip2` with its pure-Rust backend.
5. **Build concurrency.** `env/env.sh` sets default limits for `CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` so local builds and tests fit comfortably in memory on a small machine.

---

## ADR-002 Byte-oriented value model, lists, truthiness, and versions

Accepted on 2026-11-23.

### Decision

1. **Byte strings (`bstr::BString` and `BStr`).** CMake variables, source files, paths, and regex inputs can contain arbitrary non-UTF-8 bytes. For example, `string(ASCII 200 x)` has `string(LENGTH)` equal to 1 in CMake 4.5.1. Engine values therefore use byte strings (`BString`) and never slice Rust `String` values by UTF-8 byte index.
2. **CMake list splitting (`wefti-base::list`).**
   - Split unquoted arguments after variable expansion, once per unquoted source argument.
   - Track a signed square-bracket depth counter where `[` increments and `]` decrements, splitting on an unescaped `;` only when the depth equals 0 while keeping brackets in the output bytes.
   - Turn a backslash immediately followed by `;` (`\;`) into a literal `;` by inspecting the immediately following byte rather than counting backslash parity. Keep all other backslashes intact.
   - Expose two independent options for empty elements (`Empty::Keep` versus `Empty::Drop`) and empty whole inputs. In CMake 4.5.1, `list(LENGTH)` and `foreach(IN LISTS)` yield 0 on `""`, whereas `if("" IN_LIST empty_defined)` evaluates to `TRUE`.
   - `list::join` joins elements with `;` and never escapes them.
3. **Truthiness (`wefti-base::truth`).** Keep `is_on`, `is_off`, and `if_constant` as distinct functions matching CMake 4.5.1. `NOTFOUND` and `*-NOTFOUND` are case-sensitive, while `ON`, `OFF`, `TRUE`, `FALSE`, `YES`, `NO`, `Y`, `N`, and `IGNORE` are ASCII case-insensitive. Numeric `strtod` parsing applies only to `if_constant` literals, not to variable values after dereference.
4. **Arbitrary-precision version comparison (`wefti-base::version`).** CMake 4.5.1 compares arbitrarily many components and arbitrary-length decimal integers in `VERSION_GREATER`, such as `1.2.3.4.5.999999999999999999999999 > 1.2.3.4.5.999999999999999999999998`. `version::compare` compares parsed decimal digit runs without a 4-component or `u64` cap, ignoring leading zeros and treating missing trailing components as 0.

---

## ADR-003 Diagnostics, policy registry CMP0000 to CMP0226, and SARIF 2.1.0

Accepted on 2026-11-23.

### Decision

1. **Persistent call stacks (`Backtrace`).** Store `Backtrace` as a persistent `Option<Arc<BtNode>>` linked stack of `Frame { file, line, name, kind }` keeping the original command spelling. Targets and deferred commands can then retain cheap immutable snapshots for generate-time diagnostics.
2. **Render kind versus execution effect.** Keep `MessageKind`, which controls how a message renders, separate from `Effect` (`None`, `SetError`, `Fatal`), because `SEND_ERROR` and `FATAL_ERROR` both render `CMake Error` while differing in whether execution continues.
3. **Exact terminal formatting.**
   - `format_paragraphs` wraps at 77 bytes including the 2-space indent, preserves preformatted lines that begin with a space, preserves paragraph breaks, and ends framed diagnostics with `\n\n\n` (two trailing blank lines).
   - The no-location form (`Location::None`) prints `CMake Error: <msg>\n` with no indentation and no trailing blank lines.
   - `Call Stack (most recent call first):` prints only when printable caller frames remain.
   - Paths under `RenderOptions::relative_base` print relative to that base, matching `cmake -P`.
   - Command status errors render `<lowercase-command> <text>` as fatal.
4. **Generated policy and diagnostic tables.** `tools/gen/gen_policies.py` generates `CMP0000` through `CMP0226` metadata (`id`, `introduced`, and `removed_old` for policies through `CMP0065`) along with the 9 `DiagCategory` entries (`CMD_AUTHOR`, `CMD_DEPRECATED`, `CMD_EXPERIMENTAL`, `CMD_INSTALL_ABSOLUTE_DESTINATION`, `CMD_NON_TARGET_DIRECTIVE`, `CMD_POLICY`, `CMD_STRICT`, `CMD_UNINITIALIZED`, and `CMD_UNUSED_CLI` with their parent hierarchy and defaults) from the pinned CMake 4.5.1 oracle.
5. **SARIF 2.1.0.** Build SARIF 2.1.0 emission directly into `wefti-diag::DiagEngine` using `wefti-json` so `--sarif-output` and `CMAKE_EXPORT_SARIF` read one canonical diagnostic stream.

---

## ADR-004 Deterministic Host abstraction with NativeHost and PureHost

Accepted on 2026-11-23.

### Decision

1. **Trait shape.** Define `Host: Send + Sync` with `&self` methods and interior mutability where needed so parallel `ctest` and concurrent tools can share one `Arc<dyn Host>`.
2. **Absolute paths only.** Every file system path passed to `Host` must be absolute, returning `HostError::NotAbsolute` otherwise. Engine code never relies on or mutates the process working directory.
3. **Environment overlay safe for Rust 2024.** Because `std::env::set_var` is `unsafe` in Rust 2024 and forbidden here, `NativeHost` snapshots the process environment once and tracks updates in an interior-mutable overlay passed explicitly with `env_clear` to every child process.
4. **Structured error and process fidelity.**
   - `HostError::os_message` stores raw `strerror` text without Rust's `" (os error N)"` suffix so CMake error wording matches byte for byte on both `NativeHost` and `PureHost`.
   - `Host::run` supports command pipelines, shared standard output and standard error pipe interleaving, explicit working directories and environments, and process-group timeouts through `rustix`.
   - `PureHost` provides an in-memory `BTreeMap` file system with real symlink resolution, strictly advancing virtual nanosecond timestamps on writes, scripted subprocess hooks, and an ordered standard I/O event log.
5. **Shared host conformance suite.** `wefti_host::conformance::run_all` runs the exact same behavioral suite against both `NativeHost` and `PureHost` in CI.

---

## ADR-005 Lexer, parser, clean-room regex VM, evaluator, and oracle harness

Accepted on 2026-11-23.

### Decision

1. **Lexer, parser, and pre-execution nesting validation (`wefti-syntax`).**
   - Preserve raw source bytes while stripping a leading UTF-8 BOM before column counting, rejecting UTF-16 and UTF-32 BOMs, converting CRLF to LF for files, and keeping lone CR bytes inside quoted and bracket arguments.
   - Strip odd-backslash `\<LF>` quoted-argument continuations and the first `\n` after a bracket opener inside the lexer, because `${CMAKE_CURRENT_LIST_LINE}` reports the opening line after a quoted continuation in CMake 4.5.1. Leave all other escapes such as `\n` and `\;` raw for `wefti-expr`.
   - Emit a flat command sequence (`ListFile`) preserving original command spelling, `ArgKind::{Unquoted, Quoted, Bracket}`, opening and closing lines, and byte spans.
   - Validate control-flow nesting (`if`, `elseif`, `else`, `endif`, `foreach`, `endforeach`, `while`, `endwhile`, `function`, `endfunction`, `macro`, `endmacro`, `block`, and `endblock`) before execution begins. In CMake 4.5.1, commands before an unmatched `endif()` or unclosed `if()` do not execute.
2. **Clean-room byte regex VM (`wefti-regex`).**
   - Implement a clean-room Henry Spencer and KWSys-compatible byte regex compiler and bounded backtracking VM without using the Rust `regex` crate.
   - Support up to 31 capturing groups (`0..=31`), failing on the 32nd group with `RegularExpression::compile(): Too many parentheses.` to match CMake 4.5.1. Expose slots `0..=9` through `CMAKE_MATCH_0` through `CMAKE_MATCH_9` alongside `CMAKE_MATCH_COUNT`.
   - Support `bol_at_start` for `CMP0186` OLD versus NEW behavior and zero-length match retries during repeated searches.
3. **Evaluator stacks and contracts (`wefti-eval`).**
   - Keep separate stacks for variable scopes (with raise-then-set `PARENT_SCOPE`), policy scopes, diagnostic scopes, and execution frames.
   - Model control transfers distinctly with `Flow::{Normal, Break, Continue, Return { propagate }}`.
   - Macros perform ordered textual substitution on non-bracket raw body arguments with `CMP0219` call-site backslash preservation, while functions bind `ARGC`, `ARGNC` (added in CMake 4.5), `ARGV0` through `ARGVN`, `ARGV`, and `ARGN`.
4. **Staged on-disk `CMAKE_ROOT` and version banner.**
   - Keep CMake modules on disk in `share/cmake-4.5/Modules` and `share/cmake-4.5/Templates` beside `bin/wefti`, `bin/cmake`, `bin/ctest`, and `bin/cpack`, staged by `scripts/stage.sh` into `target/stage/`.
   - Print `cmake version 4.5.1\n\nWefti native Rust drop-in replacement for CMake 4.5.1.\n` for `--version` (later simplified by ADR-047 to print `wefti <version>` on the second line). This matches the version line byte for byte without falsely claiming Kitware maintenance, and `wefti-harness` normalizes the attribution line.
5. **Black-box oracle harness (`wefti-harness`).**
   - Link no core engine crates. Run staged `wefti` and pinned `$WEFTI_ORACLE_CMAKE` side by side in fresh `/tmp` sandboxes with a controlled environment, normalizing `<TMP>`, `<CMAKE_EXE>`, `<CMAKE_ROOT>`, and the version attribution line.
   - Store test suites in compact txtar-style `.case` files alongside recorded JSON baselines in `conformance/baselines/`.

---

## ADR-006 Generator expression engine in wefti-genex

Accepted on 2026-11-23.

### Decision

1. **Decoupled crate and `GenexHost` trait.** `wefti-genex` depends only on `wefti-base`, `wefti-diag`, and `wefti-regex`. To handle the mutual recursion between generator expression evaluation (such as `$<TARGET_PROPERTY:...>`) and transitive usage resolution without cyclic crate dependencies, `wefti-genex` defines a `GenexHost` trait (`find_target`, `raw_property`, `transitive_property`, `artifact`, and `link_closure`) that `wefti-resolve` implements.
2. **Shared pure algorithms in `wefti-base`.** Place the `cmake_path` lexical engine and `list` sort, transform, and filter algorithms in `wefti-base` so `$<PATH:...>`, `$<LIST:...>`, `cmake_path()`, and `list()` share one verified implementation.
3. **Parser and evaluation invariants verified against CMake 4.5.1.**
   - `$<` opens an expression, `>` closes the innermost open expression, the first `:` at that nesting level separates the operator from its arguments, and commas split arguments at that nesting level according to each operator's arity rules. For example, `$<UPPER_CASE:a,b:c>` evaluates to `A,B:C`, whereas `$<BOOL:a,b>` produces an error.
   - Unmatched delimiters recover as literal text, while a complete `$<>` produces a generation error.
   - `IF`, `AND`, `OR`, and conditional payloads evaluate lazily. `$<BOOL:00>` and `$<BOOL:0.0>` evaluate to `1`. `$<JOIN:a;;b,|>` drops empty items to produce `a|b`, while `$<LIST:JOIN,a;;b,|>` preserves them to produce `a||b`.
   - `$<GENEX_EVAL:...>` reparses and evaluates its payload in the same context. `$<TARGET_GENEX_EVAL:t,...>` evaluates pass 1 in consumer `head`, then evaluates pass 2 with the target context switched to `t`.
4. **Separate cycle detection and memoization.**
   - Cycle detection tracks an active parent-linked chain (`DAGChecker`) keyed on `(target, property)` with CMake's exact exemptions and the `"Self reference on target"` diagnostic.
   - Memoization lives in `wefti-resolve`, keyed on `(target, property, config, language, head?, traversal)`. `EvalFlags { head_sensitive, context_sensitive, link_language_sensitive }` controls whether `head` enters the key so diamond graphs remain polynomial.
5. **Preprocess and configure-time helpers.** Provide `find_genex(bytes)`, syntax-only `genex_strip(bytes)`, AST-preserving `strip(ast, Mode::{Build, Install})`, and `rewrite_install_prefix` for `string(GENEX_STRIP)`, `install(EXPORT)`, and `export()`. Reserve `command_config` and `output_config` on `EvalContext` for `Ninja Multi-Config`.

---

## ADR-007 Arena-based ProjectModel, directory scopes, and transitive usage resolution

Accepted on 2026-11-23.

### Decision

1. **Arena architecture.** Build `wefti-model::ProjectModel` around typed arenas (`DirId` and `Directory`, `TargetId` and `Target`, `CommandId` and `CustomCommand`, `InstallRule`, `ExportSet`, and `TestEntry`) instead of placeholder maps (`target_names`, `test_names`, and `rule_names`).
2. **Backtrace-tagged usage properties (`BT<BString>`).** Store target usage requirements (`INCLUDE_DIRECTORIES`, `COMPILE_DEFINITIONS`, `COMPILE_OPTIONS`, `COMPILE_FEATURES`, `LINK_OPTIONS`, `LINK_DIRECTORIES`, `LINK_LIBRARIES`, and their `INTERFACE_*` counterparts) and `sources` as `Vec<BT<BString>>` carrying cheap `Backtrace` snapshots instead of joined strings. That preserves origin provenance for File API v2.12 and diagnostics. Store `LinkItem { text: BT<BString>, lookup_dir: DirId }` for `CMP0079` cross-directory link calls.
3. **Target lookup and policy snapshots.**
   - Store normal targets and `IMPORTED GLOBAL` targets in a global map, while scoping non-global `IMPORTED` targets and their aliases to their creation `Directory` and its descendants through `ProjectModel::find_target(dir, name)`.
   - Snapshot target-creation policy values in `TargetPolicySnapshot` when creating a target, and snapshot `Directory::final_policies` when a directory's `CMakeLists.txt` finishes.
   - Generate the `CMAKE_<PROP>` target-property initializer table with `tools/gen/gen_target_init.py` from BSD-3-Clause CMake 4.5.1 Help `.rst` documentation.
4. **Scoped properties and the `INHERITED` chain.** Use typed scopes in `PropScope::{Global, Directory(DirId), Target(TargetId), Source { dir, path }, Test { dir, name }, Cache(BString)}`. An `INHERITED` lookup walks from the object to its directory, then parent directories, and then global scope, stopping at the first set value including the empty string.
5. **Directory execution in `wefti-eval`.** Replace the single `dir_props`, `source_dir`, `binary_dir`, and `defer` fields on `Interp` with the `ProjectModel` directory arena and `dir_stack: Vec<DirId>`. Implement `Interp::run_subdirectory(...)` directly in `wefti-eval` so entry copies parent variables (letting `PARENT_SCOPE` update the caller frame without leaking back into child reads), pushes policy, diagnostic, and loop barriers, runs the directory's deferred queue on exit, and records `final_policies`.
6. **Transitive link and usage semantics.** Adding `PRIVATE d` on `STATIC` or `OBJECT` targets appends `$<LINK_ONLY:d>` to `INTERFACE_LINK_LIBRARIES`, whereas `SHARED` and `MODULE` targets do not. Compile traversal skips `$<LINK_ONLY:...>`, and link traversal includes it. Keep compile-usage deduplication (encounter order plus `SYSTEM` classification) separate from link-line ordering (`REORDER_MINIMALLY`, `CMP0156`, `CMP0179`, and static archive multiplicity).

---

## ADR-008 Compiler bootstrap, vendored Modules, and in-process try_compile

Accepted on 2026-11-23.

### Decision

1. **Execute vendored CMake 4.5.1 `Modules/` directly.** Rather than hardcoding compiler flags or platform tables in Rust, `project()` and `enable_language()` run the vendored `modules/cmake-4.5/Modules/` sequence (`CMakeDetermineSystem`, `CMakeUnixFindMake` or `CMakeNinjaFindMake`, `CMakeSystemSpecificInitialize`, `CMakeDetermine<LANG>Compiler`, `CMakeSystemSpecificInformation`, `CMake<LANG>Information`, `CMakeTest<LANG>Compiler`, `CMakeDetermineCompilerABI`, `Check*`, and `GNUInstallDirs`) directly through `wefti-eval`. This preserves exact variable and cache types as well as warm-reconfigure caching through `CMakeFiles/4.5.1/CMake<LANG>Compiler.cmake`.
2. **Native Rust engine state and `GeneratorKind`.** Provide `GeneratorKind` at configure time (name, `multi_config`, find-make module, and `GENERATOR_IS_MULTI_CONFIG`), native global properties (`ENABLED_LANGUAGES`, `IN_TRY_COMPILE`, `CMAKE_C_KNOWN_FEATURES`, `CMAKE_CXX_KNOWN_FEATURES`, `PACKAGES_FOUND`, and `PACKAGES_NOT_FOUND`), `file(READ_MACHO ...)` for Darwin ABI detection, and `CMakeConfigureLog.yaml`.
3. **CMake 4.0 and newer macOS defaults.** Keep `CMAKE_C_COMPILER=/usr/bin/cc`, `APPLE=1`, `UNIX=1`, `DARWIN` unset, `CMAKE_SYSTEM_NAME=Darwin`, and an empty `CMAKE_OSX_SYSROOT` by default while compiler state records the resolved SDK path.
4. **Isolated `try_compile` with the in-process `wefti-build` executor.**
   - `try_compile` and `try_run` create a fresh child `Interp` seeded with `TryCompileSeed` (reusing detected compiler state to prevent recursion, capped at depth 2) and wrapped in a capturing `Host` decorator so child output routes cleanly into `OUTPUT_VARIABLE` and `CMakeConfigureLog.yaml`.
   - Run the resolved `BuildGraph` of `try_compile` with the in-process Rust executor crate `wefti-build` instead of invoking Ninja or Make. This keeps `try_compile` fast, deterministic, and independent of generator bugs, so compiler bootstrap (`project(x C CXX)`) never depends on any generator.

---

## ADR-009 Three-layer resolution IR, generators, File API v2.12, and minimal ctest

Accepted on 2026-11-23.

### Decision

1. **Three-layer pipeline with zero cyclic crates.**
   - Configure produces `ProjectModel` for raw configure-time state. Resolution lowers `ProjectModel` to `ResolvedTarget`, which holds per-configuration typed, genex-evaluated target facts with backtraces and acts as the single source of truth for the File API codemodel and `install(EXPORT)`. Lowering then turns `ResolvedTarget` into `BuildGraph`, which holds POSIX-`sh`-escaped command invocations, placeholder-expanded rule templates (`<FLAGS>`, `<DEFINES>`, `<INCLUDES>`, `<OBJECT>`, `<SOURCE>`, `<DEP_FILE>`, `<LINK_FLAGS>`, `<LINK_LIBRARIES>`, `<OBJECTS>`, `<TARGET>`, `<SONAME_FLAG>`, and `<TARGET_INSTALLNAME_DIR>`), link fragments with semantic roles, and `InstallManifest`.
   - Store non-target metadata such as cache entries, ordered listfile inputs for `RERUN_CMAKE` and `cmakeFiles-v1`, toolchains, and configureLog in `ConfigureMetadata`.
   - Maintain an acyclic crate graph. `wefti-genex` depends on `wefti-regex` and `wefti-base`. `wefti-model` depends on `wefti-diag` and `wefti-base`. `wefti-eval` depends on `wefti-model`. `wefti-resolve` depends on `wefti-model`, `wefti-genex`, `wefti-diag`, and `wefti-host`. `wefti-build` depends on `wefti-resolve` and `wefti-host`. `wefti-commands` depends on `wefti-eval`, `wefti-model`, `wefti-genex`, `wefti-resolve`, and `wefti-build`. `wefti-gen-common` depends on `wefti-resolve`. `wefti-gen-ninja` and `wefti-gen-make` depend on `wefti-resolve` and `wefti-gen-common`. `wefti-ctest` depends on `wefti-eval` and `wefti-host`. `wefti-cli` brings them together.
2. **Generator scope.**
   - The single-configuration layer provides `wefti-gen-ninja` (`Ninja`), `wefti-gen-common` (`compile_commands.json`, `cmake_install.cmake`, `CTestTestfile.cmake`, `install(EXPORT)`, `export()`, and `file(GENERATE)`), `cmake --build`, `cmake --install` (including native `file(INSTALL)`, macOS `install_name_tool`, and Linux ELF `file(RPATH_*)`), and minimal `wefti-ctest` (`CTestTestfile.cmake` execution with `-C`, `-R`, `-E`, `-j`, and `--output-on-failure`) so Tier-1 corpus projects (`zlib`, `fmt`, `nlohmann/json`, `cJSON`, and `doctest`) build, install, and pass tests end to end.
   - The multi-configuration and File API layer adds `wefti-gen-make` (`Unix Makefiles` with output sync), `Ninja Multi-Config` (with `COMMAND_CONFIG` and `OUTPUT_CONFIG`), and File API v2.12 (`codemodel` 2.12, `cache` 2.0, `toolchains` 1.1, `cmakeFiles` 1.1, and `configureLog` 1.0), followed by Tier-2 corpus projects (`Catch2`, `libpng`, `sqlite`, and `spdlog`).
3. **Behavioral equivalence over byte-identical build files.** Validate generated build systems against CMake 4.5.1 by comparing normalized `compile_commands.json`, File API JSON replies, installed file trees with `install_manifest.txt`, consumer projects linking against installed exports, and `ctest` results.

---

## ADR-010 Native cpack engine and archive and macOS packaging in wefti-cpack

Accepted on 2026-11-23.

### Decision

1. **Acyclic crate boundary.** Add `crates/wefti-cpack` depending on `base`, `diag`, `host`, `json`, `eval`, `commands`, `archive`, and `presets`, with no dependency on `wefti-cli`. `preinstall` executes `${CMAKE_COMMAND} --build <dir> --target preinstall` through `Host::run_process`, and `wefti-cli` dispatches the `cpack` persona directly to `wefti_cpack::main`.
2. **Configuration and CLI precedence verified against CMake 4.5.1.**
   - Load `CPackConfig.cmake`, `--config <file>`, or a package preset from `--preset` in a script-mode `Interp` with the full `wefti_commands::register_all` registry.
   - Apply `-C` (`CPACK_BUILD_CONFIG`) before executing the config script, apply `-G`, `-P`, `-R`, `-B`, and `--vendor` after the config script, and apply `-D` overrides last.
   - For each generator in `CPACK_GENERATOR`, set the active generator, evaluate `CPACK_PROJECT_CONFIG_FILE` if set, stage `CPACK_INSTALLED_DIRECTORIES` and `CPACK_INSTALL_CMAKE_PROJECTS` quadruples (`build;project;component;subdir`, running `preinstall` unless `CPACK_SKIP_PREINSTALL` is set and running `cmake_install.cmake` in process with `CMAKE_INSTALL_PREFIX` pointing at the staging root), and run `CPACK_INSTALL_SCRIPTS`, `CPACK_PRE_BUILD_SCRIPTS`, `CPACK_POST_BUILD_SCRIPTS`, and `CPACK_PACKAGE_CHECKSUM`.
   - Derive the `COMPONENTS` global property dynamically from `ProjectModel::install_components()` with a default of `Unspecified`, matching CMake 4.5.1 `CPackConfig.cmake` output.
3. **Generator set and codecs.**
   - Implement the `PackageGenerator` trait with archive generators (`TGZ`, `TXZ`, `TZST`, `TBZ2`, `TZ`, `TAR`, and `ZIP` including `ZIP_DEFLATE` and `ZIP_STORE`), source packaging (`CPACK_SOURCE_IGNORE_FILES`), component modes (`ONE_PER_GROUP`, `ALL_COMPONENTS_IN_ONE`, and `IGNORE`), and macOS `DragNDrop` (`.dmg`) and `Bundle` through `Host::run_process` (`hdiutil`, `SetFile`, and `Rez`, tested on scripted `PureHost` and live macOS runs).
   - Extend `wefti-archive` with the ADR-001 codecs `zstd` (`MIT`), `liblzma` (`MIT OR Apache-2.0`), `bzip2` (pure-Rust `libbz2-rs-sys`, `bzip2-1.0.6`), and pure-Rust LZW for `TZ`, which also enables `-E tar` flags `J`, `j`, and `--zstd`. `wefti` does not implement the other CPack generators (`DEB`, `RPM`, `NSIS`, `WIX`, `IFW`, `NuGet`, `STGZ`, `productbuild`, and others) under this record. Adding them requires a new ADR.

---

## ADR-011 Full wefti-ctest, discover_tests, and cmake --workflow

Accepted on 2026-11-23.

### Decision

1. **Full-registry CTest interpreter and `TEST_INCLUDE_FILES`.**
   - Move `ctest` CLI parsing from `wefti-cli` into `crates/wefti-ctest/src/cli.rs` and expand `wefti-ctest` to depend on `commands`, `presets`, `json`, and `instrument`.
   - Run `CTestTestfile.cmake` and `TEST_INCLUDE_FILES` scripts with the full `wefti_commands::register_all` registry plus ctest overrides (`add_test`, `set_tests_properties`, `subdirs`, `discover_tests`, and `-S` script commands `ctest_start`, `ctest_configure`, `ctest_build`, and `ctest_test`). This enables `gtest_discover_tests` and `catch_discover_tests` in both `POST_BUILD` and `PRE_TEST` modes.
2. **Complete CLI, discovery, reporting, and state files.**
   - Support `-I`, `-U`, `-L`, `-LE`, `-FA`, `-FS`, `-FC`, `--rerun-failed`, `--tests-from-file`, `--exclude-from-file`, `--repeat` (`until-fail`, `until-pass`, `after-timeout`, plus CMP0224 fixture repeat mode), `--schedule-random[-seed]`, `--test-load`, `--stop-time`, `-O`, `--output-junit`, `-T Test` (`Testing/TAG` and `Testing/<tag>/Test.xml`), `--show-only=human|json-v1|json-v1-raw`, `-N`, `--out-of-date`, `--print-labels`, `--preset`, and `--instrument` (the instrumentation launcher).
   - Support CMake 4.4 and 4.5 `discover_tests(BUILD_DEPENDS ...)` in `ProjectModel` (`TestKind::Discover`) and `CTestTestfile.cmake` (`_CMAKE_TEST_BUILD_DEPENDS`, `install_prep/*`, and `test_prep/*`).
   - Implement `cmake --workflow --preset <name> [--fresh] [--list-presets[=defined]]` in `wefti-cli/src/workflow.rs`, executing configure, build, test, and package presets in order and returning the first failing exit code.
   - `ctest_submit` and `ctest --build-and-test` live in [`script/submit.rs`](../crates/wefti-ctest/src/script/submit.rs) and [`build_and_test.rs`](../crates/wefti-ctest/src/build_and_test.rs).

---

## ADR-012 C++20 named modules and Ninja dyndep

Accepted on 2026-11-23.

### Decision

1. **Leaf module collation crate (`wefti-cxxmodules`).**
   - Add `crates/wefti-cxxmodules` depending only on `base` and `json`. It owns P1689r5 `.ddi` JSON parsing, `CXXDependInfo.json` (TDI) reading and writing, `CXXModules.json` reading and writing, module import collation and cycle diagnostics, Ninja `ninja_dyndep_version = 1.0` `.dd` emission, and compiler module-map writers for LLVM Clang (`@modmap`), GCC (`-fmodule-mapper=`), and MSVC.
   - Expose `cmake -E cmake_ninja_dyndep --tdi=... --lang=CXX --dd=... [--modmapfmt=...] [<file.ddi> ...]` in `wefti-tool-e` backed by `wefti-cxxmodules`, verified byte for byte against official CMake 4.5.1 `cmake -E cmake_ninja_dyndep` on `.ddi` fixtures.
2. **Model, resolver, and Ninja pipeline.**
   - Extend `FileSetKind` to `{ Headers, Sources, CxxModules }`. CMake 4.5.1 has no `CxxModuleHeaders`, and `SYCL` and `SYCL_HEADERS` remain under the experimental gate. Add `FileSet.props`, `PropScope::FileSet(FileSetId)`, and `CMP0211`, and enforce CMake 4.5.1 `CXX_MODULES` visibility and scope rules.
   - Extend `BuildStep` with `BuildStep::Scan` and `BuildStep::Collate`, plus `modmap` and `dyndep` fields on `BuildStep::Compile`. Honor `CXX_SCAN_FOR_MODULES` precedence from file set, to source, to target, to `CMP0155`, along with `CMAKE_CXX_STDLIB_MODULES_JSON` and the generator-provided `@cmake_cxx_std` target for `import std`.
   - Emit the Ninja-only pipeline (`CXX_SCAN__<t>_`, `CXX_DYNDEP__<t>_`, and `CXX_COMPILER__<t>_scanned_`), while `wefti-build` executes scan, collate, and compile in process for `try_compile`. C++20 targets without `CXX_MODULES` file sets continue to build cleanly on AppleClang without requiring `clang-scan-deps`.

---

## ADR-013 Common Package Specification, SPDX 3.0.1 SBOM, and Instrumentation API v1

Accepted on 2026-11-23.

### Decision

1. **Common Package Specification (`wefti-cps`).**
   - Add the leaf crate `crates/wefti-cps` (`base`, `json`, `diag`) implementing CPS 0.15.0 emission and a validating reader accepting versions from 0.13 up to 0.16, `@prefix@` path resolution, root `<Pkg>.cps`, appendix `<Pkg>-<appendix>.cps`, and install configuration supplements `<Pkg>[-<appendix>]@<lowercase-config>.cps` (`@noconfig` when empty).
   - Wire `install(PACKAGE_INFO ...)` and `export(PACKAGE_INFO ...)` in `wefti-commands` and `wefti-gen-common`, and add CPS discovery plus imported `<Pkg>::<comp>` or default `<Pkg>` target creation inside `find_package()` Config mode.
2. **Software Bill of Materials (SPDX 3.0.1 JSON-LD).**
   - Implement `install(SBOM <name> EXPORTS <set>... [DESTINATION <dir>] ...)` and `export(SBOM ...)` along with automatic per-export SBOM generation through `CMAKE_INSTALL_SBOM_FORMATS` (`spdx`, `spdx-3.0+json`, and `spdx-3.0.1+json`). As in CMake 4.5.1, the only output format is SPDX 3.0.1 JSON-LD.
   - Emit `<name>-<config-or-noconfig>.spdx.json` with `@context: "https://spdx.org/rdf/3.0.1/spdx-context.jsonld"`, `CreationInfo`, `SpdxDocument`, `software_Package`, and `hasDeclaredLicense` relationships honoring target `SPDX_LICENSE` over `DEFAULT_LICENSE`.
3. **Instrumentation API v1 (`wefti-instrument`).**
   - Add the leaf crate `crates/wefti-instrument` (`base`, `json`, `host`) implementing API v1 with data v1.2 query parsing (`<build>/.cmake/instrumentation/v1/query[/generated]/`), snippet, index, and content JSON writers, hook triggers (`postGenerate`, `preBuild`, `postBuild`, `preCMakeBuild`, `postCMakeBuild`, `postCMakeInstall`, `postCMakeWorkflow`, and `postCTest`), callback dispatch through `Host`, Google trace output, and the `ctest --instrument` command launcher.
   - Register `cmake_instrumentation(...)` in `wefti-commands`, wire compile and link launcher wrapping in `wefti-resolve`, invoke lifecycle hooks from `wefti-cli`, and expose `"instrumentation":{"apiVersion":1,"dataVersion":{"major":1,"minor":2}}` in `cmake -E capabilities`.

---

## ADR-014 Native Xcode generator in wefti-gen-xcode

Accepted on 2026-11-24.

### Context

Xcode is the only integrated development environment (IDE) generator that a macOS host can verify end to end with the real build tool (`xcodebuild`). CMake 4.5.1 Xcode output is not deterministic, because running `cmake .` a second time changed 737 lines of `project.pbxproj`. ADR-009 already chose behavioral equivalence over byte-identical build files.

### Decision

1. **Two IDE crates, not one.** `wefti` uses separate crates `crates/wefti-gen-xcode` and `crates/wefti-gen-vs` rather than one shared IDE crate. Each crate keeps its own external dependency (`sha2` or `md-5`), its own host gate, and its own tests. `wefti-gen-xcode` depends on `base`, `diag`, `model`, `resolve`, `gen-common`, `host`, and `sha2`.
2. **Module layout.** Organize the crate into `plist.rs` (OpenStep writer), `ids.rs` (object IDs), `object.rs` (object graph), `scheme.rs`, `workspace.rs`, `rerun.rs` (`ReRunCMake.make`), `project.rs`, `settings.rs`, `phases.rs`, `build.rs` (`build_commands()`), and `lib.rs` (`generate()`).
3. **Shared contracts.**
   - Define `GeneratorKind::{Ninja, NinjaMultiConfig, UnixMakefiles, Xcode, VisualStudio(VsVersion)}` in `wefti-model`. `Xcode` is multi-config, defaults `CMAKE_CONFIGURATION_TYPES` to `Debug;Release;MinSizeRel;RelWithDebInfo`, sets `CMAKE_CFG_INTDIR` to `$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME)`, and accepts `-G Xcode` only on macOS.
   - Define `GeneratorSpec` and the pure parsers `parse_xcode_toolset`, `parse_vs_toolset`, and `parse_vs_platform` in `wefti-model`. `GeneratorSpecError` formats directly to the CMake 4.5.1 message text, and the configure commands report it at the first `project()` call.
   - Add `ResolveOptions`, `resolve_with_options`, and `ResolvedTarget::ide` (`IdeFacts` in `wefti-resolve/src/ide.rs`). `IdeFacts` stores raw, unescaped values and computes them only when `ResolveOptions::ide` names an IDE flavor, so Ninja and Makefile outputs never depend on `IdeFacts`.
   - Provide `utility_targets`, `project_roots`, `targets_for_root`, `rerun_inputs`, and the pure `cmake --build` types `BuildRequest` and `BuildCommand` in `wefti-gen-common/src/ide.rs`. Every generator crate exports `build_commands(&BuildRequest) -> Result<Vec<BuildCommand>, GenError>`, and the CLI runs those commands in order, stopping at the first failure.
4. **Deterministic object IDs.** Compute each object ID as the first 24 uppercase hexadecimal digits of the SHA-256 digest of the 4-byte little-endian `PBXType` ordinal concatenated with the semantic key, excluding the build directory from the key. Cached `<target>_GUID_CMAKE` and `PROJECT_<Name>_GUID_CMAKE` entries take priority so a build tree created by the oracle keeps its IDs. Any ID collision returns a `GenError`.
5. **`try_compile` under Xcode.** Run `try_compile` through the in-process `wefti-build` executor (ADR-008) rather than generating an Xcode project for each probe.
6. **Verification.** Verify across five tiers, starting with Tier X0 unit golden strings, Tier X1 structural diffs of canonical forms produced by `tools/measure/pbxproj_canon.py`, Tier X2 live `xcodebuild` build, `ctest`, and install runs, Tier X3 upstream `Tests/RunCMake/XcodeProject*` at 85% or higher, and Tier X4 passing all 9 Tier-1 and Tier-2 corpus projects.

### Consequences

- `wefti` Xcode projects are reproducible, so a repeated configure leaves `project.pbxproj` unchanged and Xcode does not reload unnecessarily.
- Oracle comparison uses the canonical-form tool instead of raw byte diffs.
- One `IdeFacts` contract serves both IDE generators.
- `cmake -E capabilities` lists `Xcode` only on hosts where the generator is available.

---

## ADR-015 Native Visual Studio generator in wefti-gen-vs

Accepted on 2026-11-24.

### Context

The CMake 4.5.1 oracle cannot create a Visual Studio generator on macOS or Linux, and neither host has MSBuild, so verification on those hosts must be structural.

### Decision

1. **Scope.** Implement `Visual Studio 17 2022` (`.sln`, toolset `v143`, `ToolsVersion` `17.0`) and `Visual Studio 18 2026` (`.slnx`, toolset `v145`, `ToolsVersion` `18.0`). Use a `VsVersion::{Vs17, Vs18}` enum so older versions can be added later. `Visual Studio 15 2017` and `16 2019` remain unimplemented.
2. **Crate.** `crates/wefti-gen-vs` depends on `base`, `diag`, `model`, `resolve`, `gen-common`, `host`, and `md-5`. Its modules are `guid.rs`, `xml.rs`, `sln.rs`, `slnx.rs`, `filters.rs`, `vcxproj.rs`, `rules.rs`, `flags_table.rs`, `build.rs`, and `lib.rs`.
3. **Host gate.** Both generators are available on Windows. On other hosts, `-G "Visual Studio 17 2022"` prints the oracle error `Could not create named generator <name>` and exits with code 1. The `vs-cross` Cargo feature of `wefti-model` (forwarded by `wefti-cli/vs-cross`) enables the generators on every host strictly for structural tests. The default build and the staged release binary never enable `vs-cross`, and no environment variable overrides this gate.
4. **Deterministic GUIDs.** A cached `<name>_GUID_CMAKE` entry takes priority. Otherwise compute the uppercase RFC 4122 version-3 (MD5) UUID using namespace `ee30c4be-5192-4fb0-b335-722a2dffe760` over `"<CMAKE_BINARY_DIR>|<name>"`. This matches CMake 4.5.1 so `wefti` reproduces oracle GUIDs exactly.
5. **Clean-room MSVC flag table (locked).** Author `flags_table.rs` by hand from documented MSVC command-line options. Never read, copy, or generate from Microsoft MSBuild rule files (`CL.xml`, `Link.xml`, `LIB.xml`), and never copy CMake's `cmVS*FlagTable` tables. Any unrecognized flag goes into `<AdditionalOptions>` alongside `%(AdditionalOptions)`, which is valid MSBuild with identical build behavior.
6. **Verification.** Run the structural tiers on every host, while Windows CI also builds native C and C++ projects with MSVC through Ninja.
   - Tier V0 checks unit golden strings for `guid.rs` UUID-v3 vectors, `sln.rs`, `slnx.rs`, `xml.rs`, `filters.rs`, and `build_commands()`.
   - Tier V1 checks XML well-formedness, element order, and `ProjectReference` GUIDs with `tools/measure/vs_canon.py`.
   - Tier V2 runs upstream `Tests/RunCMake` Visual Studio solution and `VS10Project` check scripts with oracle `cmake -P` against `vs-cross` output, passing at least 80% of cases that do not require MSBuild.
   - Tier V3 runs seeded configures using hand-written compiler files in `conformance/vs/seed/msvc-x64/`.

### Consequences

- Visual Studio project parity is structural. A live tier covering byte-level `.sln` and `.vcxproj` parity and MSBuild builds requires a new ADR.
- On non-Windows hosts, the release binary matches the oracle by refusing to create a Visual Studio generator.
- Because the flag table uses no Microsoft-licensed inputs, the crate stays under `MIT OR Apache-2.0`.

---

## ADR-016 Benchmarks, safe-Rust fuzzing, and release hardening

Accepted on 2026-11-24.

### Decision

1. **Benchmarks.** `tools/measure/bench_eval.py` uses only the Python standard library and runs each benchmark with both the oracle and the staged `wefti` binary. By default it executes 1 untimed warm-up run and 5 timed runs, reporting median and 95th-percentile (p95) wall time along with peak resident set size (RSS) for each tool. Speedup is the oracle median divided by the `wefti` median.
2. **Safe-Rust fuzzing only (locked).** `crates/wefti-fuzz` is the only fuzzer. It runs on the stable toolchain in safe Rust (`#![forbid(unsafe_code)]`) with no new dependencies. `wefti` avoids `libfuzzer-sys`, `cargo-fuzz`, and any out-of-workspace `fuzz/` directory so the repository adds no `NCSA`-licensed dependency.
   - Each fuzz input executes on its own thread with an 8 MiB stack inside `catch_unwind` and a wall-clock budget defaulting to 2 seconds. Any caught panic or timeout fails the run. The SplitMix64 generator `wefti_fuzz::Rng` lets you replay every failure from its seed.
   - The binary accepts `wefti-fuzz <surface> [--seed <s>] [--iterations <n>] [--budget-ms <ms>]` across 14 fuzz targets, namely `syntax`, `expr`, `regex`, `genex`, `json`, `presets`, `cps`, `archive`, `path`, `tolerant`, `binfmt`, `diagnostics`, `fortran`, and `store-frame`.
   - `wefti_base::Limits::fuzz()` applies tighter caps only in the fuzzer (16 MiB values and file reads, 1,000,000 regex steps, and 2 seconds per input). Production code always uses `Limits::default()`, which rejects only input that would exhaust memory or time (ADR-036 and ADR-037).
   - The release gate runs 1,000,000 iterations per fuzz target with zero failures, while `scripts/gate.sh` runs a 10,000-iteration smoke pass. Every crash becomes a regression test in its owning crate before the fix lands.
   - The `adversarial_fuzz.rs` integration suite remains as the in-tree regression net.
3. **Host operations for file locks, safe publication, and streaming checksums.**
   - `Host::lock_file(path, timeout) -> Box<dyn FileLockGuard>` uses the safe, stable `std::fs::File::lock` and `try_lock` APIs from Rust 1.89 in `NativeHost` with no extra dependency, while `PureHost` uses an in-memory lock table. A lock that stays busy past the timeout returns `ErrorKind::TimedOut`.
   - `Host::rename_noreplace(from, to)` uses `rustix::fs::renameat_with` with `RenameFlags::NOREPLACE` (macOS `renameatx_np(RENAME_EXCL)` and Linux `renameat2`) in `NativeHost`, returning `ErrorKind::Unsupported` if the file system lacks support. `PureHost` checks and renames atomically under its state lock.
   - Both methods provide default implementations returning `ErrorKind::Unsupported` so wrapper hosts keep compiling, and the shared conformance suite tests both hosts.
   - `wefti_base::hash::IncrementalHasher` (`HashAlgo::hasher()`, `update`, and `finish_hex`) provides streaming digests for CPack checksums and `cmake -E sha256sum` matching `HashAlgo::hex_digest` over the same bytes.
4. **Oracle path in Git worktrees.** `env/env.sh` exports `WEFTI_ORACLE_DIR`. When the local `env/oracle/bin` directory is missing in a Git worktree, it falls back to `env/oracle` in the main checkout, located in the parent directory of `git rev-parse --git-common-dir`.
5. **Release hardening.** A panic hook in `wefti-cli/src/main.rs` prints one `wefti: internal error: ...` line and exits with code 1. The release profile initially kept `panic = "unwind"` (later updated by ADR-034). Two clean `scripts/stage.sh` runs must produce byte-identical binaries. `tools/measure/determinism.py` verifies that each generator writes identical files into two build directories after `<B>` replacement, and `tools/measure/licence_scan.py` must pass.

### Consequences

- Fuzzing catches panics, stack overflows, and hangs on the stable toolchain without coverage guidance. Adding coverage-guided fuzzing requires a new ADR.
- This decision introduces no external crates.

---

## ADR-017 Windows host services and 7-Zip archives

Accepted on 2026-11-24.

Use Windows job objects for process pipelines, assigning each child to a job while suspended and holding the job handle until output capture finishes. Deliver pipe output through a bounded channel to the deadline-checking thread. Compare file identities through safe handle APIs before a copy truncates its destination, and read the Windows version through a safe registry API.

Use `sevenz-rust2` for 7-Zip headers and standard compression methods. Use `ppmd-turbo` for PPMd because the optional PPMd dependency in `sevenz-rust2` lacks an allowlisted licence. Apply the existing archive path checks across all formats, keep the Windows dependencies under the Windows target configuration, and keep unsafe code forbidden in both the host and archive crates.

---

## ADR-018 Native compiler probe cache

Accepted.

Cache eligible compiler probe results by recipe, verifying observed inputs and required artifacts before reuse and rebinding supported paths when a result moves to another build directory.

During publication, inspect the existing and candidate entries under the store lock. Keep an existing valid entry, and replace a stale entry only if the new inputs and artifacts still pass verification. Scope replacement to the individual recipe key instead of using generation markers that invalidate an entire shard of keys.

Record bounded compiler search directory listings to detect added or removed files. Inside SDK listings, follow directory links, visit each canonical directory once, and record dangling links. Verify the contents of every file the probe reads. Within one configure run, reuse a file digest only when file identity, metadata, and change time (`ctime`) match, and re-hash the file whenever `ctime` is unavailable, recent, or lacks sub-second precision.

Remote recovery uses HTTPS and requires a local pin, verifying both the remote entry and its inputs before reuse. Uploads require explicit permission both to write and to export captured output, and either offline setting disables remote probe access.

Related source files are [probe lookup and publication](../crates/wefti-commands/src/configure/try_compile/cache.rs), [store publication](../crates/wefti-store/src/entry_publish.rs), [input verification](../crates/wefti-store/src/stamp.rs), and [search listings](../crates/wefti-store/src/stamp/tree.rs).

---

## ADR-019 Verified probe lookahead

Accepted.

Scan ahead for eligible compiler probes and run them inside separate scratch directories using a bounded worker pool. Each worker verifies the compiler command and its inputs. When configure reaches the original probe command, it uses the speculative result only if the recipe matches and all recorded evidence validates. Otherwise configure runs the probe in the foreground.

Related source files are [lookahead](../crates/wefti-commands/src/configure/lookahead.rs), [worker pool](../crates/wefti-commands/src/configure/probe_pool.rs), and [speculative probe execution](../crates/wefti-commands/src/configure/try_compile/active/speculate.rs).

---

## ADR-020 Incremental configure replay in creation order

Accepted.

Record reusable configure state and observed inputs in a versioned snapshot. Verify the entry context and input trace before replaying an eligible root or subdirectory region, falling back to full evaluation if that check fails. Restore targets and tests in their original creation order, validating names and identifiers before inserting anything into the model.

Publish `CMakeFiles/wefti/configure.v1.bin` after configure completes, and disable replay whenever configure requires live observation. See the complete replay conditions in the [environment variable reference](ENV_VARS.md#incremental-replay).

Related source files are [replay engine](../crates/wefti-eval/src/journal/replay.rs), [model restoration](../crates/wefti-model/src/project/replay.rs), and [configure session](../crates/wefti-commands/src/configure/session/native.rs).

---

## ADR-021 FetchContent lockfiles and frozen reuse

Accepted.

Store FetchContent archives in a content-addressed cache alongside Git mirrors, and prefetch eligible pinned sources with a bounded worker pool. Support `off`, `auto`, `update`, and `frozen` lock modes, publishing lockfile updates only after configure succeeds.

In frozen mode, verify retained archive contents against the lock pin before reuse. Each download receipt binds the pin, declaration identity, generated wrapper, and download stamp. For a reused Git checkout, verify both the top-level directory and the pinned HEAD commit. Preserve explicit source overrides and dependency provider results. Offline mode uses only local sources and verified cached sources, treating Windows drive-letter file URLs as local sources.

Related source files are [fetch storage](../crates/wefti-fetch/src/lib.rs), [configure integration](../crates/wefti-commands/src/fetch_observe.rs), and [frozen checks](../crates/wefti-commands/src/fetch_observe/frozen.rs).

---

## ADR-022 Native and compatibility command lines

Accepted.

Select the active tool from the invocation name. Invoking the binary as `wefti` selects native mode, while CMake tool names and `WEFTI_ORACLE_MODE=1` select compatibility mode with CMake diagnostic formatting. Native mode supports `--diagnostics`, `--profile`, `--no-probe-cache`, `--fetch-lock`, `--hermetic`, and the `explain` subcommand, and explicit CLI flags take precedence over their environment equivalents.

Hermetic mode audits environment reads, file reads, subprocesses, and network access through the host. Warn mode reports violations, and strict mode rejects them. Native profiles emit a trace, folded stacks, and an HTML flamegraph. The invocation log records the tool name and effective persona in separate fields.

Related source files are [persona](../crates/wefti-cli/src/persona.rs), [native options](../crates/wefti-cli/src/options/extensions.rs), [profile](../crates/wefti-cli/src/profile.rs), [invocation log](../crates/wefti-cli/src/exec_log.rs), and [hermetic policy](../crates/wefti-eval/src/hermetic.rs).

---

## ADR-023 In-process configure API and evaluated editor queries

Accepted.

Run the shared configure engine through `wefti_api::run_configure`. The caller controls the host, write mode, process policy, and optional cancellation token. The result always includes the model and can also carry a workspace index, overlay changes, and provenance, allowing a denied subprocess to still produce a partial result.

For Language Server Protocol queries, evaluate unsaved editor buffers through a read overlay, isolate configure writes in a separate overlay, and deny subprocesses. Answer queries with evaluated facts from the current snapshot, cancel or discard stale evaluations, and fall back to syntax-only results when current evaluated facts are unavailable.

Related source files are [configure API](../crates/wefti-api/src/config.rs), [configure runner](../crates/wefti-api/src/runner.rs), and [evaluated language server](../crates/wefti-lsp/src/eval_provider.rs).

---

## ADR-024 WebAssembly configure engine

Accepted.

Build `wefti-api` with `--no-default-features` for `wasm32-unknown-unknown` and `wasm32-wasip1`, using `PureHost` to supply files and scripted processes. The WebAssembly target configurations omit native store, archive, and system time zone dependencies. The smoke check compiles the bare target and runs the WebAssembly System Interface (WASI) example in Wasmtime, exercising target discovery, provenance, cancellation, and process policy.

Related source files are [API features](../crates/wefti-api/Cargo.toml), [host features](../crates/wefti-host/Cargo.toml), and [WebAssembly smoke check](../tools/measure/wasm_smoke.py).

---

## ADR-025 CUDA, Fortran, and Qt AUTOGEN build rules

Accepted.

Build rules for CUDA, Fortran, and Qt `AUTOGEN` come from evaluated target properties inside the shared build graph. For CUDA, resolve architecture policy and runtime selection, plan device links ahead of host links, and evaluate each link in its own context. For Fortran, order compilation from module producers and consumers, using dynamic dependencies for Ninja, module stamps for Make, and the same module dependency graph for in-process compiler checks.

Plan Qt `AUTOMOC`, `AUTOUIC`, and `AUTORCC` before final source resolution and emit the metadata required by their tool drivers. Resolve staging destinations from cross-toolchain settings, retain explicit file dependencies on the link rule, and generate the Microsoft Visual C++ module definition file before linking when `WINDOWS_EXPORT_ALL_SYMBOLS` requests it.

Related source files are [resolution pipeline](../crates/wefti-resolve/src/pipeline.rs), [Fortran scanner](../crates/wefti-fortran/src/lib.rs), and [language fixtures](../conformance/cases/languages/verify.py).

---

## ADR-026 ELF runtime dependency scans and install runtime paths

Accepted.

On Linux and FreeBSD, read Executable and Linkable Format (ELF) dynamic metadata in `file(GET_RUNTIME_DEPENDENCIES)`. Call the configured `objdump` command when provided, and use bounded `ldconfig` queries alongside platform fallback paths to locate system libraries. Traverse dependencies by file identity while enforcing RPATH and RUNPATH search rules, filters, and conflict checks.

Compute build and install runtime paths from the evaluated target and configuration, using the staged install destination where applicable. Whenever an installed ELF binary requires a runtime path rewrite, emit guarded `file(RPATH_CHECK)` and `file(RPATH_CHANGE)` calls in the install script while honoring runtime path skip and build-with-install settings.

Related source files are [ELF dependency scanner](../crates/wefti-commands/src/file_path/runtime_dependencies/elf.rs), [install rule generation](../crates/wefti-resolve/src/lower/install_rpath.rs), and [ELF runtime path operations](../crates/wefti-commands/src/file_path/elf_rpath.rs).

---

## ADR-027 File API reply reuse by content hash

Accepted.

Name each File API reply file with its prefix followed by the first 20 hexadecimal digits of the SHA-256 digest of its serialized bytes. When a regular file with that name already exists, reuse it and mark it for retention so its timestamp stays intact. Write new replies through temporary files, publish the current index, and then remove obsolete files according to the reply retention rules.

The source file is [File API reply writer](../crates/wefti-gen-common/src/fileapi.rs).

---

## ADR-028 CMake runtime policy warning summaries

Accepted.

Store warning summaries recorded from `cmake_policy(GET_WARNING)` in CMake 4.5.1 for policies `CMP0000` through `CMP0226`, while the policy registry supplies help titles. Both tables carry CMake attribution in the [third-party notices](../THIRD_PARTY_NOTICES.md).

Related source files are [warning summaries](../crates/wefti-diag/src/policy_warnings.rs) and [policy registry](../crates/wefti-diag/src/generated_policies.rs).

---

## ADR-029 Stable legacy regex install order

Accepted.

For the regular expression forms of `install_files()` and `install_programs()`, sort entries in the current source directory by byte order before running matches, and apply the shared regular expression step limit. Sorting makes the generated install rules reproducible across file systems.

The source file is [legacy install commands](../crates/wefti-commands/src/compat/install.rs).

---

## ADR-030 Xcode per-language source flags

Accepted.

A target can mix languages that share one Xcode flag family, namely C and Objective-C under `OTHER_CFLAGS` or C++ and Objective-C++ under `OTHER_CPLUSPLUSFLAGS`. Because Xcode applies one family setting to every language in that family, sharing a setting sends the wrong flags to some sources whenever those languages need different flags.

Emit target-level settings when all language groups of the target share the same include directories, the same preprocessor definitions, and the same baseline flags within each family. Otherwise emit one `WEFTI_<LANG>_COMPILE_FLAGS` build setting per language, reference `$(WEFTI_<LANG>_COMPILE_FLAGS)` in the compiler flags of each source file for that language, and leave the family settings containing only `$(inherited)`. In that per-language mode, omit target-level include directories and definitions from the preferred language so each language carries its own values. If any configuration of a target requires per-language mode, use it across every configuration of that target.

Related source files are [compile settings](../crates/wefti-gen-xcode/src/settings/compile.rs), [source file flags](../crates/wefti-gen-xcode/src/project/sources.rs), and [target selection](../crates/wefti-gen-xcode/src/project/targets.rs).

---

## ADR-031 Install strip guard for CMAKE_STRIP

Accepted.

Emit an install strip action only for executables, shared libraries, and module libraries, and only when `CMAKE_STRIP` is not false according to `wefti_base::truth::is_off`. Values such as `""`, `OFF`, `NOTFOUND`, or `strip-NOTFOUND` produce no strip action, so `wefti` never writes an `execute_process()` call with an empty or missing program.

The install script invokes the strip command only when `CMAKE_INSTALL_DO_STRIP` is true and the installed file exists and is not a symbolic link. On Darwin, pass `-x` for libraries, and pass `-u -r` for executables only after a bounded probe identifies the configured program as Apple `strip`.

Related source files are [strip action](../crates/wefti-resolve/src/lower/install/strip.rs) and [install script rendering](../crates/wefti-gen-common/src/install_script/strip.rs).

---

## ADR-032 Probe compiler write scope

Accepted.

A classified compiler or linker may write only its certified outputs and temporary files. The probe host passes those write paths to the memo host, which invalidates any tracked root that overlaps a write path.

Whenever the probe host cannot certify the write scope, including for compiler wrappers that write telemetry outside the probe directory, the memo host invalidates all tracked roots.

---

## ADR-033 Direct dependencies without an earlier record

Accepted.

`docs/PRIOR_ART.md` lists six direct dependencies that no earlier ADR named. Each licence is on the ADR-001 allowlist or offers an allowlisted option, and ADR-017 already covers the Windows host and 7-Zip design that uses four of them.

| Crate | Version | Licence | Used by | Decision |
| --- | --- | --- | --- | --- |
| `crc32fast` | `1.5.5` | `MIT OR Apache-2.0` | `wefti-archive` | Calculate CRC-32 checksums for ZIP entries and 7-Zip PPMd data. `flate2`, `zip`, and `sevenz-rust2` already pull in this crate, so it adds no new code to the graph. |
| `process-wrap` | `10.0.2` | `Apache-2.0 OR MIT` | `wefti-host`, Windows only | Assign each child process to a job object while suspended and terminate the job at the pipeline deadline. Enable only the `std` and `job-object` features. |
| `similar` | `2.7.0` | `Apache-2.0` | `wefti-harness` only | Display line differences when harness output differs from oracle output. Release binaries exclude this crate. |
| `tempfile` | `3.27.0` | `MIT OR Apache-2.0` | `wefti-host` (Unix and Windows), `wefti-harness` | Create anonymous scratch files and unique temporary directories with safe permissions, including isolated sandboxes in the harness. |
| `winapi-util` | `0.1.11` | `Unlicense OR MIT` | `wefti-host`, Windows only | Read file identities and the computer name through safe wrappers under the MIT option. |
| `winreg` | `0.56.0` | `MIT` | `wefti-host`, Windows only | Read the Windows release and build number from the registry with default features disabled. |

The Windows crates stay inside `[target.'cfg(windows)'.dependencies]` and provide safe Win32 wrappers so `unsafe_code = "forbid"` holds across every `wefti` crate. `THIRD_PARTY_NOTICES.md` attributes all six crates.

Related source files are [host manifest](../crates/wefti-host/Cargo.toml), [archive manifest](../crates/wefti-archive/Cargo.toml), [harness manifest](../crates/wefti-harness/Cargo.toml), and [prior art](PRIOR_ART.md).

---

## ADR-034 Release builds abort on panic

Accepted. This record applies from the change that sets `panic = "abort"` in `[profile.release]` and adds the abort hooks below.

Building release binaries with `panic = "abort"` removes unwind tables and landing pads, shrinking the release `wefti` binary by 3.29 MiB (18.8%). No production path depends on unwinding for correct output, because `AGENTS.md` forbids panics on reachable input paths and every `catch_unwind` or `join` error handler guards only against internal bugs.

Set `panic = "abort"` in `[profile.release]`. `[profile.release-dev]` and `[profile.size-probe]` inherit that setting, and `[profile.wasm-release]` already uses it. Keep `panic = "unwind"` in `[profile.dev]` and `[profile.fuzz]`. Cargo always compiles test targets with unwinding, so panic-recovery tests continue to run.

Keep the panic hook in `wefti` so it writes `wefti: internal error: <message> (<file>:<line>)` and preserves `RUST_BACKTRACE` behavior. Under `cfg(panic = "abort")`, the hook then writes `CMake Internal Error (please report a bug)` and exits with code 1, matching the unwind path. Install the same hook in `wefti-lsp` so a panic never terminates with a bare `SIGABRT` (exit code 134) and no diagnostic. Retain the existing `catch_unwind` wrappers so tests and embedders that unwind remain protected.

### Consequences

- An internal bug in a worker thread now terminates the whole process with an internal error instead of recovering quietly in the configure probe pool, platform query prefetch, fetch prefetch pool, install workers, or ctest scheduler. After a worker bug, `ctest` stops without printing a summary or XML report, and an editor restarts `wefti-lsp` if its evaluation thread panics.
- File locks use OS locks (`std::fs::File::lock` and `try_lock`), which the OS releases on process exit, so an abort never leaves a stale lock blocking the next run.
- The next run cleans up probe scratch directories. Store staging files, cpack scratch directories, and running child processes can remain after an abort, just as they do after `SIGKILL`.
- Stack overflows and out-of-memory errors abort under both panic strategies.

Related source files are [workspace profiles](../Cargo.toml), [CLI entry point](../crates/wefti-cli/src/main.rs), [LSP entry point](../crates/wefti-lsp/src/main.rs), [probe pool](../crates/wefti-commands/src/configure/probe_pool.rs), [platform query prefetch](../crates/wefti-commands/src/configure/platform_queries/prefetch.rs), [fetch pool](../crates/wefti-fetch/src/pool.rs), [ctest scheduler](../crates/wefti-ctest/src/schedule.rs), [install workers](../crates/wefti-cli/src/install/parallel.rs), and [native file locks](../crates/wefti-host/src/native.rs).

---

## ADR-035 Private local cache root

Accepted.

The local store and Git mirror reuse cached data read from the cache root. If another user can write inside that root or swap out the root or an ancestor directory, that user could plant cache entries that alter configure results. Both components therefore accept a cache root only when no other user can modify or replace it.

**Path resolution.** `Store::new` and `GitMirror::new` resolve the configured root once through `canonical_path`, canonicalizing the deepest existing ancestor from fresh data using `Host::canonicalize_fresh` (bypassing `MemoHost`) and appending any missing components. On POSIX hosts the resolved path contains no symbolic links. On Windows it contains no junctions or reparse points and strips the `\\?\` prefix. Every subsequent check and file operation uses that resolved path, and `Store::root` returns it.

**POSIX checks.** Every check reads fresh metadata with `Host::metadata_fresh` so a cache such as `MemoHost` cannot mask a directory change. The validator walks the resolved path from `/` downward.

- Every ancestor above the root must be a real directory rather than a symbolic link, owned by root or by the effective user. Any ancestor writable by group or other users must carry the sticky bit. As a result, a root under root-owned `/tmp` (mode `1777`) passes, whereas a root under a sticky directory owned by another user fails.
- The root itself must be a real directory owned by the effective user with no group or world write bits (`mode & 0o022` equals zero). Mode `0755` passes.
- Any lookup error on a component refuses the root, and a POSIX host that cannot report the effective user or owner also refuses the root.

**Creation.** Creating a missing root walks from `/` in the same way, creating each missing component with `Host::create_private_dir` so it starts at mode `0700` or narrower after the umask. Each component, including one created concurrently by another process (`AlreadyExists`), must pass validation before creating anything underneath it. An existing root keeps its mode.

**Later checks.** The initial check records the root's device and inode numbers. Before every later read or write, the store fetches one fresh metadata sample of the root and verifies that the directory, owner, and non-writable permissions remain unchanged. Because every ancestor passed the initial walk, only root or the effective user can rename or replace them. If the root disappears, the store recreates it with the full walk.

**Refusal.** Reading or writing inside a refused root returns a permission error that names both the problem and the fix, such as `chmod 700 <root>`, without reading any data from the directory. The probe cache treats the refusal as a miss, and fetch reports it as a cache warning. The store never alters the permissions of an existing directory, so a refused cache makes configure slower without making it wrong.

**Git mirror.** A mutable mirror creates or validates its shared root with the same walk. An offline mirror validates an existing root and treats a missing root as an offline miss. An immutable snapshot from `GitMirror::read_only_cache` skips the walk, leaving the caller responsible for making sure no process can modify it.

**Windows.** Because the host reports no owner or access control list (ACL) and new directories inherit their parent ACL, the store accepts a root only when it resolves inside the user profile.

- The root path must not contain `.` or `..`.
- Both the resolved root and each resolved profile directory (`%LOCALAPPDATA%` and `%USERPROFILE%`) come from fresh canonicalization that follows junctions and other reparse points, and the resolved root must lie inside a resolved profile directory.
- The root must match its own resolved path so operations use the exact path that passed validation.
- During creation, every component must still resolve to itself before creating the next component below it, blocking newly inserted junctions.

This policy assumes the default profile ACL, which permits access only to the user, administrators, and the system. Because the host cannot inspect ACLs, it cannot detect a profile subtree whose ACL grants write access to other users, so do not point `WEFTI_CACHE_DIR` at such a subtree. Roots outside the profile, such as a CI workspace on another drive, are refused, so native cache tests on Windows must use a directory inside the profile. The Windows tests run against a simulated host, so native Windows behavior is not directly exercised by the test suite.

**WebAssembly.** The WebAssembly build omits the native store and Git mirror, and its virtual host has no other users.

**Remote credentials.** The remote cache client passes its URL, authorization headers, and credentials to `curl` through `curl --config -` on standard input (`wefti_base::curl::CurlConfig`). Because they never appear on the command line or on disk, the client needs no private directory. Any header value containing a carriage return or line feed is rejected.

**Hosts.** `Host::effective_uid`, `Host::create_private_dir`, `Host::metadata_fresh`, and `Host::canonicalize_fresh` provide default implementations so wrapper hosts outside `wefti-host` keep compiling, while every wrapper host in the workspace forwards them. `MemoHost` reads fresh metadata and canonical paths from its base, and `OverlayHost` captures one consistent snapshot of its base per evaluation. When `effective_uid` returns the default `None`, a POSIX host refuses every private root.

Frame footers remain unkeyed SHA-256 digests, because once no other user can write inside or replace the cache root, a key adds no further protection.

Related source files are [private directory checks](../crates/wefti-store/src/private_dir.rs), [store](../crates/wefti-store/src/lib.rs), [Git mirror](../crates/wefti-fetch/src/git.rs), [host trait](../crates/wefti-host/src/lib.rs), and [memo host](../crates/wefti-host/src/memo.rs).

---

## ADR-036 Command argument caps and live variable budget

Accepted.

Limiting each individual value to 256 MiB still leaves several ways a script could exhaust memory.

- An unquoted 256 MiB list such as `a;a;...` holds 134 million elements and expands into one argument per element, consuming roughly 8 to 12 GB.
- One command call can accumulate many large arguments that each stay under the single-value limit.
- A script can copy a large value repeatedly into many variables, enclosing scopes, macro bodies, or cache entries.

`Limits` enforces four memory and count caps.

| Cap | Default | Fuzz | Largest known real use |
| --- | --- | --- | --- |
| `max_command_arguments` | 16,777,216 elements | 1,048,576 | About 200,000 files from `file(GLOB_RECURSE)` on LLVM or Qt sources |
| `max_command_argument_bytes` | 512 MiB | 32 MiB | About 20 MB for such a glob |
| `max_live_variable_bytes` | 4 GiB (1 GiB on 32-bit targets) | 256 MiB | About 20 MB for a large configure (LLVM, Qt 6, VTK) |
| `max_cache_bytes` | 1 GiB | 64 MiB | A few MB for a large `CMakeCache.txt` |

Every cap sits more than 10 times above the largest known real workload, so valid projects are unaffected.

**Arguments.** Before copying an argument for a command call, the evaluator reserves it against a shared per-call budget covering both short literals and every element of a split list. Exceeding argument count, argument bytes, expansion value size, or expansion nesting depth returns a typed `ExpandErrorKind::ResourceLimit`. That stops the command with a fatal error such as `Command arguments expanded to more than 16777216 elements.` without expanding any later arguments. Syntax errors still continue to later arguments, matching CMake.

**Lists.** Each `foreach` plan tracks one budget with the same caps, charging `ITEMS` copies, elements of named `LISTS` and `ZIP_LISTS`, and generated `ZIP_LISTS` variable names (`<prefix>_<n>`, including undefined lists) before allocating them. A `ZIP_LISTS` loop with zero iterations saves nothing. Otherwise it saves the prior value of each distinct loop variable once and reserves those bytes in the temporary call budget before copying, releasing each reservation as the saved value moves back into its variable. Every `list()` subcommand that splits a whole list enforces the same caps, and `list(APPEND)` and `list(PREPEND)` verify the exact joined size against the value limit before growing the value.

**Variables.** The variable stack tracks an estimated byte total across all active bindings in every scope, charging name length plus value length plus 64 bytes for a set binding, and name length plus 64 bytes for an unset binding. Because this estimate omits allocator overhead, it bounds live bindings rather than total process memory. Every write checks the projected total at the storage boundary before mutating state, covering `set`, `unset`, `PARENT_SCOPE`, `block(PROPAGATE)`, `return(PROPAGATE)`, language scope propagation, and direct evaluator writes. Arithmetic uses checked operations, subtracting the replaced binding's cost before adding the new cost and rejecting overflow. Bulk writes verify their projected totals before copying values, including captured scope propagation and `PARENT_SCOPE`. Multi-name propagation in `return(PROPAGATE)` and `block(PROPAGATE)` checks the running total after each write in caller order because a later unset or overwrite can free bytes needed by an earlier name. If that preflight fails, nothing changes. Because variable watches execute between individual writes during multi-name propagation and can mutate variables after preflight, each write checks the storage boundary again and stops propagation on refusal while leaving earlier committed names intact. Any refused write reports `Total variable storage would exceed the 4294967296-byte limit.` and stops.

**Calls.** Active calls share a temporary byte reservation on the evaluator drawn from the same variable budget, so variable writes see only the remaining room. Before copying, a macro call reserves memory for five items.

- The argument values, `ARGN`, and `ARGV`, including headroom for `CMP0219` to double every backslash.
- The replacement patterns (`${<param>}` and `${ARGV<n>}`).
- The slots of the copied command array before allocation.
- Both spellings of each command name, the argument slots, and the bracket arguments for every command in the copied body.
- Each substituted argument, sized before building the substitution.

Nested macros add to the same reservation, and each call releases its share upon return after its copied body finishes running. Function calls check the projected cost of `ARGV<n>`, named parameters, `ARGV`, and `ARGN` before copying arguments, stopping at the first refused binding and requiring the joined `ARGV` and `ARGN` values to fit within the single-value limit.

**Cache.** The cache tracks an estimated byte total across all entries, counting name, value, help text, extra properties such as `STRINGS`, and 128 bytes per entry. Every script-driven cache write verifies the projected total against `max_cache_bytes` before mutating the entry, and a refusal cancels the paired variable update. `find_package()` and `project()` stop at a refused entry before updating any related normal variable. Before writing its aliases, `project()` determines whether it will store each `CMAKE_PROJECT_*` entry. In a subdirectory where an alias with the same name (for a project named `CMAKE_PROJECT`) already defines the name, no cache entry is stored and no cache space is reserved. Every stored entry reserves its full cost as a floor on its key until insertion completes so a `variable_watch()` callback triggered by an alias write cannot consume that room even if it shrinks or deletes the entry. Each reservation carries a unique ID that only its owning `project()` call can release, preventing a nested `project()` inside a watch from releasing an outer reservation, and multiple reservations on one key count only the largest floor. In a subdirectory, `project()` rechecks the name after the alias writes just as CMake does, skipping storage if a watch defined it. If a name existed before the alias writes and a watch deleted it, the unreserved entry still passes through the standard cache check afterward, which may refuse the entry while preserving `max_cache_bytes`. The guarded write paths cover three entry points.

- `Cx::insert_cache_entry`, which records history for `set(CACHE)`, `option()`, `mark_as_advanced` placeholders, `get_filename_component(... CACHE)`, and legacy `build_command(<cachevar> <makecommand>)`.
- `Cx::insert_cache_entry_unrecorded`, which applies the same check without history for `site_name()`, `project()` values, `enable_language()` results, `try_compile()` and `try_run()` results, `find_package()` `<Pkg>_DIR`, generated target GUIDs, and each entry and `STRINGS` property imported by `load_cache()`, stopping at the first refused entry.
- `set_property(CACHE ...)` for every property, including `APPEND` and `APPEND_STRING`.

Two limits remain outside these caps. They do not count directory variable snapshots or target and directory properties, and initial cache entries loaded from the command line, startup `CMakeCache.txt`, or evaluator setup use the raw cache API bounded by file-read limits.

Related source files are [limits](../crates/wefti-base/src/limits.rs), [list budget](../crates/wefti-base/src/list.rs), [argument expansion](../crates/wefti-expr/src/expand.rs), [command dispatch](../crates/wefti-eval/src/interp/dispatch.rs), [foreach](../crates/wefti-eval/src/flow/foreach.rs), [variable stack](../crates/wefti-eval/src/scope.rs), [function and macro calls](../crates/wefti-eval/src/interp/calls.rs), [cache](../crates/wefti-model/src/lib.rs), and [cache properties](../crates/wefti-commands/src/policy_misc/properties/set.rs).

---

## ADR-037 Native stack guard

Accepted.

`CMAKE_MAXIMUM_RECURSION_DEPTH` allows up to 20,000 levels, which leaves only 3.3 KB per level on a 64 MiB worker stack. One level of `cmake_language(EVAL CODE)` recursion consumes about 13.8 KB in debug builds and 5.4 KB in release builds. A nested `try_compile` interpreter inherits its caller's depth while pushing its own frames onto the same native stack. Without an explicit stack check, a script raising the depth limit could overflow the native stack and abort the process with a signal.

`wefti_eval::stack_guard` estimates stack consumption in safe Rust by comparing the integer address of a local variable against the address captured at the start of the active budget. Because Rust does not guarantee exact frame layouts, this measurement is an estimate. `stack_guard::with_budget` installs a lexically scoped budget for a closure, clamping any nested budget to what remains of the outer budget and restoring the outer budget when the closure returns or unwinds. Every interpreter running on the same thread shares that thread's budget.

Two counters cap recursion, and both consult the stack guard.

- **Command depth.** Each command call checks the configured depth limit first so `Maximum recursion depth of <n> exceeded` stays unchanged, and then checks the guard, which reports `Maximum recursion depth exceeded: the native stack is full at depth <n>.`
- **Structured block nesting.** A block body (`if`, `foreach`, `while`, `block`, and related structured commands) executes after its opener's command frame returns, so command depth does not count it. Block nesting tracks its own counter under the same limit and guard, reporting `Maximum nesting depth of <n> exceeded by structured blocks.`

| Thread | Stack | Budget |
| --- | --- | --- |
| `wefti` worker | 64 MiB | 56 MiB |
| Speculative probe worker | 16 MiB | 12 MiB |
| LSP evaluation | 32 MiB | 24 MiB |
| API caller thread without a budget | caller's (2 MiB Rust default) | 1 MiB |

In the API case, the caller's thread must have at least 2 MiB of free stack, though a caller with a larger stack can pass a higher budget to `with_budget`. If the `wefti` worker thread cannot start, `wefti` prints an internal error and exits with code 1. The main thread never runs the evaluator because its stack size is unknown.

The headroom above each budget reserves space for native recursion between guard checks, covering variable and condition expressions (depth 256), `math` (depth 256), generator expression parsing (depth 256) and evaluation (depth 128), and JSON and syntax parsing. Those reserves are estimates, because only the recursion paths listed in `docs/ARCHITECTURE.md` are directly measured.

On `wasm32` targets a stack address does not measure the call stack, so the build omits the guard. `with_budget` simply invokes its closure and never reports a full stack. Instead, the WebAssembly entry point caps both the recursion limit and its ceiling (`Limits::max_recursion_ceiling`) at 200 levels so `CMAKE_MAXIMUM_RECURSION_DEPTH` cannot raise it, and applies the same ceiling to structured block nesting.

`HARD_RECURSION_CEILING` stays at 20,000 because it also bounds per-level heap allocations such as backtrace frames.

Related source files are [stack guard](../crates/wefti-eval/src/stack_guard.rs), [command dispatch](../crates/wefti-eval/src/interp/dispatch.rs), [block bodies](../crates/wefti-eval/src/flow/mod.rs), [CLI entry point](../crates/wefti-cli/src/main.rs), [probe pool](../crates/wefti-commands/src/configure/probe_pool.rs), [API runner](../crates/wefti-api/src/runner.rs), [WebAssembly entry point](../crates/wefti-wasm/src/project.rs), and [LSP evaluation thread](../crates/wefti-lsp/src/stdio_eval.rs).

---

## ADR-038 GNU make jobserver access

Accepted.

CTest reads GNU make tokens through `Host::open_jobserver`. Unix hosts open a FIFO or reopen inherited pipe descriptors using safe file APIs. One test uses the implicit token, and each additional test returns its pipe token upon completion. Hosts without a jobserver fall back to the local parallel limit.

---

## ADR-039 Sound incremental replay under toolchains, presets, preload scripts, and PreLoad.cmake

Accepted on 2026-11-27.

ADR-020 originally disabled configure replay whenever a build used a toolchain file, a configure preset, a `-C` initial cache script, or a `PreLoad.cmake` file. Many real projects, including every `vcpkg` build, use at least one of those inputs and therefore missed replay completely.

Replace those broad disables with setup spans and setup checkpoints inside the replay manifest. Setup covers toolchain files, system and compiler determination modules, project include hooks, dependency providers, configure presets, `-C` scripts, and `PreLoad.cmake`. Setup always executes live on every configure. Replay never consumes a recorded listfile while a setup span is open, before the first outer `project()` call succeeds, or after any difference in setup inputs or setup checkpoints.

Each time an outermost setup span closes, `wefti` computes a setup checkpoint digest over the observable interpreter state, including effective cache entries, variables, environment reads, and scripted command overrides, and compares it against the checkpoint at the same position in the previous successful configure. A difference disables replay hits for the rest of the run while keeping earlier valid hits intact. Leaf replay also restores `record_source_order` deltas and invalidates recorded regions when `if(COMMAND ...)` observes a scripted wrapper such as a `vcpkg` toolchain override. Setting `WEFTI_REPLAY_SETUP=0` restores the earlier setup gates as an explicit escape hatch.

Related source files are [setup replay](../crates/wefti-eval/src/journal/setup.rs), [setup inputs](../crates/wefti-eval/src/journal/inputs.rs), [replay activation](../crates/wefti-eval/src/journal/activate.rs), [speed settings](../crates/wefti-cli/src/configure/speed.rs), and [preload execution](../crates/wefti-cli/src/configure/preloads.rs).

---

## ADR-040 Clean-room Rust ccmake terminal interface

Accepted on 2026-11-27.

Add `crates/wefti-ccmake` to provide an interactive terminal cache editor matching CMake 4.5.1 `ccmake` in pure safe Rust (`#![forbid(unsafe_code)]`) with no `ncurses` dependency. On macOS and Linux, the binary ships as a `ccmake` symlink to `wefti` and as `wefti ccmake`, which also populates `CMAKE_EDIT_COMMAND` and enables `edit_cache` build targets.

The terminal crate isolates all OS terminal input and output behind a `Terminal` trait (`rustix::termios` raw mode with pre-armed restoration on exit or panic) and all CMake state behind a `CacheDriver` trait so the state machine, VT100 and xterm key decoder, and double-buffered cell renderer test deterministically without a live TTY.

In `wefti-cli`, `ccmake` splits configure and generate into two distinct phases using `configure::configure_only` and `RetainedConfigure::generate`. Pressing `c` saves queued edits to `CMakeCache.txt` and runs configure without writing build files, and pressing `g` generates from the retained configure session once no new cache entries remain. `CaptureHost` routes diagnostics and inherited child process streams into a bounded scrollback buffer (4 MiB and 16,384 lines) and binds inherited child standard input to the null device so child processes cannot corrupt the screen. ADR-049 adds the Windows console backend.

Related source files are [ccmake library](../crates/wefti-ccmake/src/lib.rs), [TUI state machine](../crates/wefti-ccmake/src/app.rs), [native Unix terminal](../crates/wefti-ccmake/src/terminal/native.rs), and [CLI ccmake driver](../crates/wefti-cli/src/ccmake.rs).

---

## ADR-041 CMake 4.5.1 debugger DAP server

Accepted on 2026-11-27.

Add `crates/wefti-dap` (`#![forbid(unsafe_code)]`) and `wefti_eval::debug::DebugHook` to implement CMake 4.5.1 `--debugger`, `--debugger-pipe`, and `--debugger-dap-log` for configure and `-P` script runs.

Each top-level invocation owns at most one `DebugServer` session started after `-C` and `PreLoad.cmake` finish in configure mode, or before script execution in `-P` mode. Every top-level interpreter attaches a hook from that session while nested `try_compile` interpreters stay unattached. The evaluator checks an inline optional hook so unattached runs incur negligible overhead, and incremental replay turns off whenever the debugger is active so breakpoints always hit live execution.

Because the connected client is untrusted, `wefti-dap` uses a dedicated nonblocking outbound writer thread, bounded wire frames (1 KiB header, 16 MiB body), compact-JSON response budgets (8 MiB), bounded breakpoints, and canonical source-key breakpoint calibration. On macOS and Linux, `UnixEndpoint` listens on a Unix domain socket and removes the socket path after accepting the client. ADR-050 supersedes the original Windows deferral and adds named-pipe transport.

Amended on 2026-11-28 by ADR-050. Windows builds now have a named-pipe transport, report `"debugger": true` in `-E capabilities`, and accept the `--debugger*` options.

Related source files are [DAP server](../crates/wefti-dap/src/lib.rs), [DAP session](../crates/wefti-dap/src/session.rs), [response budgets](../crates/wefti-dap/src/budget.rs), [breakpoints](../crates/wefti-dap/src/breakpoints.rs), [Unix socket transport](../crates/wefti-dap/src/transport/unix.rs), and [CLI debugger lifecycle](../crates/wefti-cli/src/debugger.rs).

---

## ADR-042 CPack native installer generators and CUDA, HIP, and Swift lowering

Accepted on 2026-11-27.

Extend `crates/wefti-cpack` (updating ADR-010) with native installer generators for macOS `productbuild`, Windows `WIX` (supporting both WiX v3 `candle` with `light` and WiX v4 `wix build`), and cross-platform `NSIS`, `NSIS64`, and Qt Installer Framework (`IFW`). All five share `gen/installer.rs`, which validates component dependency graphs and group hierarchies iteratively (depth cap 256), parses XML under strict node, depth, and byte limits while forbidding DTDs and external entities, verifies post-hook staged payload containment against pre-hook canonical roots, redacts secrets before writing tool logs, and publishes final installers and checksums atomically under per-package locks with rollback on rename failure. External installer tools honor an optional `WEFTI_CPACK_TOOL_TIMEOUT` override.

Complete GPU and Apple language lowering in `crates/wefti-resolve`. CUDA supports NVCC and Clang toolkits, architecture policy validation, separable compilation, and explicit device-link steps. HIP supports AMD ROCm `--offload-arch`, SPIR-V, and NVIDIA platform targeting alongside language runtime libraries. Swift implements `CMP0157` split compilation (`wholemodule`, `singlefile`, and `incremental`), `CMP0195`, `CMP0215`, `CMP0216`, output file maps, target-level module command flags, multi-edge Ninja lowering, and Xcode settings.

Related source files are [CPack installer core](../crates/wefti-cpack/src/gen/installer.rs), [productbuild](../crates/wefti-cpack/src/gen/productbuild.rs), [NSIS](../crates/wefti-cpack/src/gen/nsis.rs), [WiX](../crates/wefti-cpack/src/gen/wix/mod.rs), [IFW](../crates/wefti-cpack/src/gen/ifw.rs), [CUDA lowering](../crates/wefti-resolve/src/lower/cuda.rs), [HIP lowering](../crates/wefti-resolve/src/lower/hip.rs), and [Swift lowering](../crates/wefti-resolve/src/lower/swift.rs).

---

## ADR-043 Expanded explain queries and diff-config in wefti-buildinfo

Accepted on 2026-11-27.

Expand native `wefti explain` with three additional diagnostic modes that evaluate the project in an in-memory overlay without spawning external processes or writing to the build directory.

1. **Typed provenance filters.** `--flag`, `--define`, `--include`, and `--dep` isolate specific compile flags, preprocessor definitions, include directories, or link and order-only dependency paths (bounded at 16 paths, depth 32, and 20,000 edges) for a target and optional configuration.
2. **Package search diagnosis.** `wefti explain --find <pkg>` and `wefti explain why-not <pkg>` report why `find_package()` succeeded or rejected candidates, reading `CMakeFiles/wefti/find-trace.v1.json` saved by native configures when fresh or re-evaluating in memory otherwise, plus bounded near-miss directory probes.
3. **Generator expression evaluation.** `wefti explain --eval <expr>` and `wefti explain <target> --eval-property <prop>` evaluate expressions across configurations with explicit language, link, directory, and cross-config context overrides and optional step traces.

Add `crates/wefti-buildinfo` (`#![forbid(unsafe_code)]`) to read File API replies, `CMakeCache.txt`, `compile_commands.json`, and saved native find traces through `Host` with strict byte, depth, and containment limits, never invoking `cmake`. `wefti diff-config` uses `wefti-buildinfo` to compare any two build trees created by `cmake` or `wefti` across six sections (`targets`, `compile`, `link`, `toolchain`, `packages`, and `cache`). Each section tracks evidence completeness so missing File API data returns exit code 2 instead of claiming parity, and `wefti diff-config --prepare` writes the four stateless File API query files into target build trees.

Related source files are [buildinfo crate](../crates/wefti-buildinfo/src/lib.rs), [diff engine](../crates/wefti-buildinfo/src/diff.rs), [explain command](../crates/wefti-cli/src/explain_cmd.rs), [explain find](../crates/wefti-cli/src/explain_cmd/find.rs), [explain eval](../crates/wefti-cli/src/explain_cmd/eval.rs), [diff-config command](../crates/wefti-cli/src/diff_config_cmd.rs), and [saved find traces](../crates/wefti-cli/src/configure/find_hints.rs).

---

## ADR-044 Lossless concrete syntax, language tools, and LSP integration

Accepted on 2026-11-27.

Add `wefti_syntax::concrete` to produce a flat, contiguous byte-covering token stream (`0..src.len()`) paired with strict `ListFile` command associations. It preserves leading UTF-8 BOMs, horizontal space, physical newlines, and line or bracket comments while keeping the runtime evaluator parser unchanged.

Add `crates/wefti-language-tools` (`#![forbid(unsafe_code)]`) to own `.wefti.toml` configuration (a bounded TOML subset covering `[fmt]`, `[lint]`, `[lint.severity]`, and `exclude` patterns), bounded file discovery, atomic checked writes that refuse in-place symbolic link overwrites, lossless formatting (`wefti fmt`), and 8 static lint rules (`wefti lint`). ADR-060 later extends the set to 12 rules with automatic fixes. Every formatting edit modifies only whitespace and optional command identifier case and must pass independent pre-write verification of AST equivalence, protected token bytes, and comment attachment. `wefti lint` supports `--sarif`, `--list-rules`, `--deny-warnings`, `.wefti.toml` overrides, and `# wefti-lint: disable=<rule>` one-command directives.

Wire both the lossless formatter and static linter directly into `crates/wefti-lsp` so editors and CLI tools produce identical formatting bytes and lint diagnostics. The language server resolves the nearest `.wefti.toml` inside the workspace root, falls back to editor `tabSize` and `insertSpaces` only when `indent_width` is unset, watches `.wefti.toml` and statically included project files, warns on malformed configuration, and accepts `-h`, `--help`, `-V`, `--version`, `--stdio`, and `--clientProcessId=<pid>`.

Related source files are [concrete syntax](../crates/wefti-syntax/src/concrete.rs), [config parser](../crates/wefti-language-tools/src/config.rs), [formatter](../crates/wefti-language-tools/src/fmt/mod.rs), [linter](../crates/wefti-language-tools/src/lint/mod.rs), [fmt CLI](../crates/wefti-cli/src/fmt_cmd.rs), [lint CLI](../crates/wefti-cli/src/lint_cmd.rs), [LSP server](../crates/wefti-lsp/src/server.rs), and [LSP CLI](../crates/wefti-lsp/src/cli.rs).

---

## ADR-045 Isolated verify companion and native multi-configuration compile databases

Accepted on 2026-11-27.

Keep the clean-room runtime firewall intact by placing all upstream oracle execution for `wefti verify` inside an isolated companion binary, `wefti-verify`, built from `crates/wefti-harness`. `wefti verify` parses and validates configure-only arguments, resolves `--oracle` (falling back to `WEFTI_ORACLE_CMAKE`), rewrites source-relative paths, rejects non-configure actions and external output redirects, and pipes a typed JSON request to the sibling `wefti-verify` binary over standard input. `wefti-cli` never discovers or executes upstream `cmake`.

`wefti-verify` rejects recursive `wefti` oracles, requires CMake 4.5.1 for a parity verdict, stages pristine source copies (skipping VCS metadata and nested build trees) into a private scratch directory with isolated environments, runs both engines under a shared configurable deadline (`--timeout` or `WEFTI_VERIFY_TIMEOUT`), and compares configure exit status, File API codemodel, `CMakeCache.txt`, `compile_commands.json`, and Ninja dry-run output.

In native mode only, add multi-configuration `compile_commands.json` export (`--export-compile-commands` or `CMAKE_EXPORT_COMPILE_COMMANDS`) for `Ninja Multi-Config`, `Xcode`, and `Visual Studio`. `crates/wefti-gen-common/src/compile_commands_native.rs` publishes per-configuration `compile_commands_<Config>.json` files alongside the default root `compile_commands.json` atomically under a lock and tracks owned file digests in `CMakeFiles/wefti/compile-commands-v1.json` so externally modified files are never overwritten or retired. Compatibility mode remains untouched.

Related source files are [verify launcher](../crates/wefti-cli/src/verify_cmd.rs), [verify companion](../crates/wefti-harness/src/verify/mod.rs), [native multi-config compile database](../crates/wefti-gen-common/src/compile_commands_native.rs), and [generator dispatch](../crates/wefti-cli/src/generate.rs).

---

## ADR-046 Stale CMakeCache.txt drift tracking and portable probe-cache exchange

Accepted on 2026-11-27.

Every native configure that completes generation publishes a drift receipt at `CMakeFiles/wefti/toolchain-inputs-v1.json` recording `CMAKE_TOOLCHAIN_FILE` (path, resolved file, and SHA-256), cache and environment `CMAKE_PREFIX_PATH` lists, and each enabled language's compiler binary, SHA-256 digest, launcher, ID, and version. Subsequent native configures compare current inputs against the receipt and warn on changed fields. The baseline advances only on fresh configures or when `enable_language()` writes a fresh native identification record during that run, so stale compiler results stay visible until re-identified. `wefti doctor -B <dir>` evaluates the receipt without running compilers or project code.

Add `wefti cache export <file>` and `wefti cache import <file> [--sha256 <hex>]` for sharing compiler probe caches across machines and CI jobs. Both commands use a strict deterministic gzip tar profile (`manifest.json`, `entries/<hex>`, and `blobs/<hex>`) with pre-allocation archive, tar, member, decoded-entry, and blob budgets. Export validates the finished archive before atomically replacing the destination outside the cache root.

Import separates trusted and untrusted archives by `--sha256`. A matching 64-hex-digit digest from a trusted producer publishes verified entries and blobs into the live probe cache without replacing valid local entries. Without `--sha256`, entries are staged outside the live cache as untrusted candidates that never cause cache hits and can only repair missing blobs of matching local entries.

Related source files are [drift tracker](../crates/wefti-cli/src/drift.rs), [cache and doctor CLI](../crates/wefti-cli/src/probe_cache.rs), [portable archive format](../crates/wefti-archive/src/portable.rs), [portable store exchange](../crates/wefti-store/src/portable.rs), and [caching guide](CACHING.md).

---

## ADR-047 Unified version banner and native build-time regeneration persona

Accepted on 2026-11-27.

Supersede the second `--version` line recorded in ADR-005 so every CLI tool, test, and document agrees on one format. Each CMake-persona entry point (`cmake`, `ccmake`, `ctest`, `cpack`, and `wefti`) prints `<tool> version 4.5.1\nwefti <package-version>\n` derived from `wefti_base::CMAKE_VERSION_STR` and `CARGO_PKG_VERSION` (`wefti 0.2.0` for `v0.2.0`), while `--version=json-v1` conforms to CMake 4.5.1 schema 1.0. Companion entry points report `wefti-lsp <package-version> (CMake 4.5.1 language)` and `wefti-verify <package-version>`.

Preserve the active persona during build-time regeneration (`--regenerate-during-build`). Previously, `new_interp_with_paths` always substituted a sibling `cmake` symlink into `CMAKE_COMMAND`, causing `ninja` or `make` to re-invoke a native `wefti` build tree under the compatibility persona. That silently disabled incremental replay, native multi-configuration compile database updates, drift receipt advancement, and find trace updates. Keeping `CMAKE_COMMAND` on `wefti` for `Persona::Native` while keeping compatibility mode and `WEFTI_ORACLE_MODE=1` on `cmake` preserves native behavior across build-time regenerations without weakening the compatibility firewall.

Related source files are [CLI driver](../crates/wefti-cli/src/lib.rs), [persona resolution](../crates/wefti-cli/src/persona.rs), [help and version output](../crates/wefti-cli/src/help.rs), [LSP CLI](../crates/wefti-lsp/src/cli.rs), and [verify companion](../crates/wefti-harness/src/verify/mod.rs).

---

## ADR-048 Windows launcher shim and compressed LSP catalog

Accepted on 2026-11-27.

Windows ZIP archives cannot represent symbolic links portably, so copying the full `wefti.exe` engine five times inflated the v0.2.0 Windows archive past 55 MB. Add `crates/wefti-shim`, a dependency-free safe Rust (`#![forbid(unsafe_code)]`) launcher binary that validates its own basename against a fixed allowlist (`cmake`, `ctest`, `cpack`, `wefti-lsp`), verifies that a sibling regular file `wefti.exe` exists in the same directory, and invokes that engine with the private four-argument prefix `--wefti-internal-shim-tool=<tool> --wefti-internal-shim-argv0 <orig_argv0> -- <user_args...>`.

The engine strips that prefix only when launched through `wefti` with all five header tokens matching, preserves the caller `argv[0]` for `CMAKE_ARGV0`, selects the sibling `cmake.exe` for `CMAKE_COMMAND` and parallel install workers, and keeps the launcher out of `PATH` searches. Keeping `wefti-shim` free of `unsafe` code and external dependencies intentionally omits a Win32 job object, so an external caller that kills `cmake.exe` directly via `TerminateProcess` may leave the child `wefti.exe` process running, while Ctrl+C and `wefti` process timeouts terminate both processes together.

Compress the static LSP reference catalog at build time in `crates/wefti-lsp/build.rs` with a small clean-room LZSS encoder and decode it lazily at runtime in `crates/wefti-lsp/src/catalog.rs` under strict decompressed-size and entry-count bounds, keeping `--no-default-features` and `wasm32-unknown-unknown` builds intact. Keep hot configure and hashing crates (`sha2`, `zstd`, `wefti-cps`, `wefti-instrument`, `wefti-presets`) at `opt-level = 3` while applying `opt-level = "z"` selectively to cold packaging and language-tool crates.

Related source files are [launcher shim](../crates/wefti-shim/src/main.rs), [engine entrypoint](../crates/wefti-cli/src/main.rs), [CLI driver](../crates/wefti-cli/src/lib.rs), [LSP catalog encoder](../crates/wefti-lsp/build.rs), [LSP catalog decoder](../crates/wefti-lsp/src/catalog.rs), and [Windows installer](../scripts/install.ps1).

The multicall binary enables `catalog-zstd`. On Unix and Windows, this feature compresses the catalog at level 19 with the existing zstd dependency. Builds without the feature and WebAssembly builds use LZSS. Both codecs use the same catalog format and decompressed size limit. The language server decodes the catalog on first access.

Amended on 2026-11-28 by ADR-049. The launcher allowlist is now `cmake`, `ctest`, `cpack`, `ccmake`, and `wefti-lsp`. The engine accepts `--wefti-internal-shim-tool=ccmake` and runs the `ccmake` persona. Windows release archives, the ecosystem staging jobs, and `scripts/install.ps1 -AliasCmake` install `ccmake.exe` as the fifth copy of the shim, after `cmake.exe`, `ctest.exe`, `cpack.exe`, and `wefti-lsp.exe`. With `wefti.exe`, a Windows archive now has six executables that start the engine. If an archive has no `ccmake.exe` shim, `scripts/install.ps1 -AliasCmake` makes `ccmake.exe` from `wefti.exe` (hardlink, with a copy as the fallback), as it does for the other aliases.

---

## ADR-049 Native Windows ccmake console backend

Accepted on 2026-11-28.

ADR-040 deferred Windows terminal support for `ccmake`. Add `crates/wefti-ccmake/src/terminal/windows.rs`, a Windows console backend for the existing `Terminal` trait. The backend uses VT (virtual terminal) sequences, so the renderer, the key decoder, and the state machine are the same on Windows and on Unix. `wefti_ccmake::terminal::NativeTerminal` names the POSIX backend on Unix and the console backend on Windows, and `wefti-cli` uses that name on both platforms.

Use the safe `winapi_util::console` wrappers (`mode`, `set_mode`, and `screen_buffer_info`) for all console calls. `wefti-host` already locks `winapi-util` 0.1.11, so the change adds no new crate and no new `Cargo.lock` package. The crate keeps `#![forbid(unsafe_code)]`.

The backend changes the console modes as follows:

- The output mode adds `ENABLE_PROCESSED_OUTPUT` (`0x0001`), `ENABLE_VIRTUAL_TERMINAL_PROCESSING` (`0x0004`), and `DISABLE_NEWLINE_AUTO_RETURN` (`0x0008`). `SetConsoleMode` requires processed output when VT processing is on. `DISABLE_NEWLINE_AUTO_RETURN` gives VT-style delayed wrap, so a write to the last cell of the screen does not scroll the screen.
- The input mode removes `ENABLE_LINE_INPUT`, `ENABLE_ECHO_INPUT`, and `ENABLE_PROCESSED_INPUT`, and adds `ENABLE_VIRTUAL_TERMINAL_INPUT` (`0x0200`). Arrow keys then arrive as `ESC [` sequences, Enter arrives as `\r`, and Ctrl+C arrives as byte `0x03`. These bytes are the same as in the POSIX raw mode.

The backend saves both original modes before it changes a mode. A failure during `enter_raw` restores every mode that it already changed. `leave_raw` and `Drop` leave the alternate screen first, while VT processing is still on, and then restore both modes. Release builds use `panic = "abort"` (ADR-034), so a chained panic hook also restores the console, as in the POSIX backend. The panic hook, `leave_raw`, and `Drop` take one shared state slot, so only the first of them restores. After an unwinding panic (for example in `cargo test`), `Drop` therefore does not write the alternate screen exit sequence to a console that has no VT processing.

The Windows console has no equivalent of the POSIX `VMIN=0` and `VTIME=2` timed read. A background thread reads standard input and sends each chunk through a bounded `std::sync::mpsc::sync_channel`. `Terminal::read` calls `recv_timeout` with a 200 ms tick and returns `Ok(0)` when no input arrives. The event loop polls `screen_buffer_info().window_rect()` on each tick to find a window resize. One process-wide reader serves all terminal values. A blocked console read cannot be cancelled without `CancelIoEx`, which needs `unsafe` FFI, so a session gate controls the reader instead. The reader starts a new read only while a raw session is active, because a console read that starts in line mode keeps line editing until Enter. The reader stamps each chunk with the session that was active when the read completed. `Terminal::read` discards a chunk from an earlier session or from a time without a session, and `enter_raw` discards all buffered input, so keys from one session never reach the next session.

The Rust standard library removes a trailing Ctrl+Z from console input, so a console read can return zero bytes while the console is still open. After an empty read, the reader asks for the console mode of standard input. If the call succeeds, the console is open, and the reader waits 10 ms and reads again. If the call fails, the reader reports end of input. Thus Ctrl+Z never stops the reader, and `q` and Ctrl+C always arrive.

`NativeTerminal::open` rejects a handle that has no console mode, for example an MSYS2 pty pipe that `IsTerminal` reports as a terminal. `ccmake` then prints the CMake initialization error and exits with code 1.

`CMAKE_EDIT_COMMAND` needs no change. Configure already looks for `ccmake.exe` and `cmake-gui.exe` next to `cmake.exe` when the executable has the `.exe` extension, and the Windows packages now ship `ccmake.exe`.

Related source files are [Windows console backend](../crates/wefti-ccmake/src/terminal/windows.rs), [terminal trait](../crates/wefti-ccmake/src/terminal.rs), [native Unix terminal](../crates/wefti-ccmake/src/terminal/native.rs), [CLI ccmake driver](../crates/wefti-cli/src/ccmake.rs), [configure phases](../crates/wefti-cli/src/configure.rs), [engine entrypoint](../crates/wefti-cli/src/main.rs), [launcher shim](../crates/wefti-shim/src/main.rs), and [Windows installer](../scripts/install.ps1).

---

## ADR-050 Windows named-pipe DAP transport

Accepted on 2026-11-28.

ADR-041 deferred the Windows transport of `--debugger`. Add `crates/wefti-dap/src/transport/windows.rs`. On Windows, `--debugger --debugger-pipe \\.\pipe\<name>` now starts the same DAP session as on Unix. `wefti_dap::TRANSPORT_SUPPORTED` is `cfg!(any(unix, windows))`, so `-E capabilities` reports `"debugger": true` on Windows. VS Code CMake Tools and other DAP clients connect with their usual pipe names.

Use the safe `tokio::net::windows::named_pipe` wrapper (`tokio`, `MIT`) for the Win32 calls. `wefti-dap` keeps `#![forbid(unsafe_code)]`. `tokio` is a Windows-only dependency with the `net`, `rt`, `sync`, and `time` features and no default features. Unix builds do not compile it.

`WindowsEndpoint::bind` makes the pipe with the settings of CMake 4.5.1 `cmDebuggerPipeConnection_WIN32`:

- `first_pipe_instance(true)` (`FILE_FLAG_FIRST_PIPE_INSTANCE`). If a pipe with the name exists, the call fails. Thus `wefti` never becomes a second instance of a pipe that another process made first (pipe squatting), and the run stops with an error. This setting does not control which pipe the IDE opens.
- `max_instances(1)`. A second client cannot connect.
- `reject_remote_clients(true)` (`PIPE_REJECT_REMOTE_CLIENTS`). Only local clients can connect.
- `pipe_mode(PipeMode::Byte)` (`PIPE_TYPE_BYTE | PIPE_READMODE_BYTE`), and 16 KiB input and output buffers.
- The default security descriptor, as in CMake 4.5.1's call to `CreateNamedPipeA` with `NULL` security attributes. The discretionary access control list (DACL) gives the creator owner, administrators, and LocalSystem full control. It gives the Everyone group and the anonymous account read access. In Wefti, `reject_remote_clients(true)` blocks network clients. A custom DACL needs `create_with_security_attributes_raw`, which is `unsafe`. `SECURITY.md` records this limit. [Named Pipe Security and Access Rights](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

Before the Win32 call, `validate_pipe_name` checks the name. The name must start with `\\.\pipe\` (ASCII case is ignored, and `/` is equal to `\`), must have a name after the prefix, must have no more than 256 UTF-16 code units, and must have no NUL unit. CMake passes the name to `CreateNamedPipeA` without a check, so a NUL byte cuts the name there. A rejected name gives the `ERROR_INVALID_NAME` text. A failed bind gives the CMake text `Internal Error with <name>: <system message>`. The compat persona adds the `\r\n` that `FormatMessage` puts at the end of the system message. The Rust standard library gets the message from `FormatMessageW` and removes the line break. CMake uses `FormatMessageA`. On English Windows systems, such as the CI runners, the bytes are the same as in CMake. On other locales, the message text or its encoding can be different.

The session uses blocking `Read` and `Write` halves on its own threads. One transport thread runs a current-thread Tokio runtime (`enable_io`, `enable_time`) that owns the pipe. Two independent tasks connect the pipe to the session through bounded channels:

- The inbound task reads chunks of up to 16 KiB and sends them through a channel of four chunks. The client end of stream closes the channel, and the session reader then reads the end of the stream.
- The outbound task writes each request of the session writer and then acknowledges the request. A write finishes only after the pipe accepts its last byte. The pipe has one overlapped write at a time, so the task waits until the pipe accepts an empty write. The whole write has the 30-second limit of the Unix transport (`tokio::time::timeout`), so a client that does not read ends the session.

A silent client thus never blocks a write, and a blocked write never blocks a read. `Connection::shutdown` sends a stop signal. The transport thread stops both tasks and closes the pipe. A closed pipe cancels its pending read but not a pending write. Thus, if a write can be incomplete (a timed-out write, or a write that the stop interrupts), the transport first calls `disconnect()`, so that the write fails. The transport does not disconnect in other cases, because `DisconnectNamedPipe` also discards the bytes that the client did not read, for example the `disconnect` response. Then the I/O driver runs for 50 ms, so that the cancelled operations complete and the pipe handle closes before the runtime ends. A blocked session read returns the end of the stream, and a later write returns `BrokenPipe`. Shutdown waits up to 5 seconds for the transport thread.

CMake 4.5.1 has no write limit on Windows. The limit is an `wefti` hardening, as on Unix.

Tests in `transport/windows.rs` check the name rules on all platforms. On Windows, the tests also check that a second pipe with the same name fails, that a write completes while a read waits, that shutdown ends a waiting read and closes the client, that a write larger than the pipe buffer waits for the client, and a full DAP `initialize`, `configurationDone`, and `disconnect` session through a `tokio` `ClientOptions` client.

Related source files are [Windows pipe transport](../crates/wefti-dap/src/transport/windows.rs), [transport traits](../crates/wefti-dap/src/transport.rs), [Unix socket transport](../crates/wefti-dap/src/transport/unix.rs), [DAP server](../crates/wefti-dap/src/lib.rs), [CLI debugger lifecycle](../crates/wefti-cli/src/debugger.rs), and [debugger options](../crates/wefti-cli/src/options/debug.rs).

---

## ADR-051 Portable single-file cross-machine diff-config snapshots

Accepted on 2026-11-28.

Extend `crates/wefti-buildinfo` (building on ADR-043) with a portable single-file JSON snapshot codec (`wefti-config-snapshot`, major version `1`, minor version `0`) so developers and CI jobs can capture a build tree's configuration with `wefti diff-config --save` and diff it against another snapshot or live build tree on a different machine without copying the build directory.

Before serialization, `prepare_for_save` normalizes paths into `${home}`, `${build}`, and `${source}` placeholders with forward-slash separators, preserves non-UTF-8 `BString` values losslessly, keeps per-section `Evidence` intact subject to the selected `--cache` mode (marking comparable cache evidence unavailable under `--cache none`), and interns deduplicated `CompileSettings` records through `CompileSettingsTable` so large projects stay compact. Output is deterministic UTF-8 JSON with sorted object keys, LF line endings, and no wall-clock timestamps.

By default, `--cache key` excludes cache entries with sensitive names or values. It keeps `BOOL` entries with known Boolean or empty values, even when the name looks sensitive. `--cache all` can include sensitive cache entries. Both snapshots and live comparisons replace sensitive compile definitions, compile and link fragments, and compiler launcher arguments with `<redacted>` in all cache modes.

The decoder limits the file size to 64 MiB (`MAX_SNAPSHOT_BYTES`), the JSON nesting depth to 32 (`MAX_SNAPSHOT_JSON_DEPTH`), and the size of expanded compile settings to 256 MiB (`MAX_EXPANDED_COMPILE_BYTES`). It limits the number of entries in each section and rejects comments and duplicate JSON keys.

Related source files are [portable snapshot codec](../crates/wefti-buildinfo/src/portable.rs), [diff engine](../crates/wefti-buildinfo/src/diff.rs), [snapshot model](../crates/wefti-buildinfo/src/snapshot.rs), [diff renderer](../crates/wefti-buildinfo/src/render.rs), and [diff-config CLI](../crates/wefti-cli/src/diff_config_cmd.rs).

---

## ADR-052 Native package manager distribution and manifest CI gate

Accepted on 2026-11-28.

Ship deterministic package manager manifests for Homebrew (`packaging/homebrew/wefti.rb`), Scoop (`packaging/scoop/wefti.json`), and WinGet schema `1.9.0` multi-file manifests (`packaging/winget/Wefti.Wefti.yaml`, `Wefti.Wefti.installer.yaml`, and `Wefti.Wefti.locale.en-US.yaml`), generated from a release version and `SHA256SUMS.txt` by `scripts/generate-manifests.py`.

Every package installs the full release archive layout (including `bin/` and `share/cmake-4.5/`) so `discover_cmake_root` resolves bundled CMake 4.5.1 modules relative to the installed binary. By default, each package exposes only the non-conflicting `wefti`, `wefti-lsp`, and `wefti-verify` commands on `PATH` (Homebrew via `libexec` + `bin.install_symlink`, Scoop via `bin`, WinGet via `NestedInstallerFiles` portable command aliases), keeping `cmake`, `ctest`, `cpack`, and `ccmake` inside the package's private `bin/` directory so existing upstream CMake installations stay intact.

`scripts/generate-manifests.py` validates semantic versions, archive filenames, and SHA-256 checksum completeness, writes atomically with UTF-8 LF formatting, and provides `--check` for drift detection. `.github/workflows/release.yml` runs `scripts/generate-manifests.py` directly from the verified `SHA256SUMS.txt`, validates Ruby, JSON, and YAML syntax, uploads `dist/manifests` as an artifact, runs a Windows `validate-winget` job (`winget validate --manifest dist/manifests/winget`), and gates the tag-only GitHub Release publication job on `validate-winget`.

Related source files are [manifest generator](../scripts/generate-manifests.py), [packaging guide](../packaging/README.md), [Homebrew formula](../packaging/homebrew/wefti.rb), [Scoop manifest](../packaging/scoop/wefti.json), [WinGet version manifest](../packaging/winget/Wefti.Wefti.yaml), [WinGet installer manifest](../packaging/winget/Wefti.Wefti.installer.yaml), [WinGet locale manifest](../packaging/winget/Wefti.Wefti.locale.en-US.yaml), and [release workflow](../.github/workflows/release.yml).

---

## ADR-053 Native NMake Makefiles generator on Windows

Accepted on 2026-11-28.

Extend `crates/wefti-gen-make` (`#![forbid(unsafe_code)]`) with `MakeDialect::NMake` alongside `MakeDialect::Unix` so `wefti` supports the `NMake Makefiles` single-configuration generator on Windows without duplicating the build-graph lowering or makefile planner.

The NMake dialect encodes Microsoft `nmake` and Windows `cmd.exe` rules directly in the shared generator:

- **Target and word quoting:** Single-letter ASCII alphabetic targets emit a space before `:` (`a : ...`) so `nmake` never parses them as a drive letter, target/prerequisite paths containing `nmake` metacharacters are double-quoted, and `$` is escaped as `$$`.
- **Windows shell and `%` escaping:** Recipe arguments use `cmd.exe` double-quoting (`quote_cmd`), `nmake` recipes double `%` to `%%` in recursive invocations, directory creation and cleanup use `$(CMAKE_COMMAND) -E make_directory` / `-E rm -f` / `-E rm -rf` instead of POSIX `mkdir`/`rm`, and step commands execute as separate recipe lines rather than POSIX `&&` chains, while subdirectory wrapper targets use `cd /d <root> && $(MAKE) ...` to invoke root makefiles.
- **Recursive `$(MAKE)` and build invocation:** Makefiles use `!IFNDEF` / `MAKE_SILENT = /nologo`, omit GNU `.PHONY` / `.NOTPARALLEL` directives, and invoke recursive builds via `$(MAKE) $(MAKE_SILENT) -f <file> -$(MAKEFLAGS) VERBOSE=$(VERBOSE) <target>`. `cmake --build` (`build_commands_nmake`) runs `nmake /nologo -f Makefile [VERBOSE=1]` and ignores `-j` parallel job flags because `nmake` is single-threaded.

Related source files are [Makefile generator](../crates/wefti-gen-make/src/lib.rs), [Makefile build planner](../crates/wefti-gen-make/src/build.rs), [Makefile recipes](../crates/wefti-gen-make/src/recipe.rs), [Makefile progress](../crates/wefti-gen-make/src/progress.rs), [Makefile subdirectories](../crates/wefti-gen-make/src/subdirectories.rs), [generator options](../crates/wefti-cli/src/options/generator.rs), [generator dispatch](../crates/wefti-cli/src/generate.rs), and [CLI build driver](../crates/wefti-cli/src/build.rs).

---

## ADR-054 Persona-gated developer experience commands and typo hints

Accepted on 2026-11-28.

Add three native-only developer experience features strictly gated behind `Persona::Native` (`wefti`) so compatibility personas (`cmake`, `ctest`, `cpack`, `ccmake`, and `WEFTI_ORACLE_MODE=1`) preserve exact CMake 4.5.1 CLI, stdout, stderr, and exit-code parity:

1. **`wefti preset show <name>` (`wefti-preset-show-v1`).** Resolves `CMakePresets.json` / `CMakeUserPresets.json` include chains, `inherits` merges, macro and `$env{}` expansions, and condition evaluations across `configure`, `build`, `test`, `package`, and `workflow` presets without configuring or writing files. Disabled presets are reported explicitly, sensitive env and cache values are redacted by default (opt-in via `--show-secrets`), and `--json` emits machine-readable output.
2. **`wefti explain --targets` (`wefti-explain-targets-v1`).** Lists project targets with their type and relative source directory, reading a fresh File API codemodel reply when up to date or falling back to an in-memory overlay evaluation without spawning subprocesses or mutating the build tree. Supports `--config`, `--all` (including imported, utility, and synthetic targets), and `--json`, with bounded reply and target caps.
3. **Native-only unused `-D` typo hints.** When configure emits the `unused-cli` warning or error under `Persona::Native`, `configure/unused_cli.rs` checks unused variable names (capped at 128 bytes) against non-internal cache variables and a curated list of documented CMake variables using bounded Levenshtein distance (1 for length 3, 2 for length 4+), printing `hint: <name> is unused. Did you mean <best>?` only when a single unique closest match exists. Compatibility personas disable hints (`allow_hints = false`) so stderr matches upstream CMake byte-for-byte.

Related source files are [preset show CLI](../crates/wefti-cli/src/preset_cmd.rs), [explain targets CLI](../crates/wefti-cli/src/explain_cmd/targets.rs), [explain argument parser](../crates/wefti-cli/src/explain_cmd/args.rs), [unused CLI hints](../crates/wefti-cli/src/configure/unused_cli.rs), [persona resolution](../crates/wefti-cli/src/persona.rs), and [CLI driver](../crates/wefti-cli/src/lib.rs).

---

## ADR-055 Windows code page conversion through encoding_rs

Accepted on 2026-11-28.

Windows console programs print in the console output code page. `cl /showIncludes` is one example. CMake 4.5.1 decodes `execute_process(... ENCODING AUTO)` output from that code page. It also writes `msvc_deps_prefix` in `rules.ninja` with `WriteAltEncoding(Encoding::ConsoleOutput)`, because Ninja compares the prefix with the raw bytes of the compiler output. Before this decision, Wefti had tables only for code pages 437, 850, 863, and 1252, and it wrote the prefix in UTF-8. The `RunCMake.Ninja` cases `ShowIncludes-437-French`, `ShowIncludes-932-Japanese`, and `ShowIncludes-54936-Chinese` failed on Windows.

Add `encoding_rs` 0.8 with default features off and only `alloc` on. `wefti_base::codepage` gives `decode` and `encode` for one Windows code page identifier:

- 65001 is UTF-8. `decode` replaces invalid bytes with U+FFFD.
- 437, 850, and 863 use the IBM OEM tables in `wefti-base`, because `encoding_rs` has no IBM OEM code pages other than 866. 28591 maps each byte to the code point with the same value.
- The other supported code pages use WHATWG codecs. For example, 932 uses Shift_JIS (Windows-31J), 936 uses GBK, and 54936 uses GB18030. 1252 uses windows-1252, which gives the same 128 high-byte mappings as the old table.
- `encode` returns `None` for a character that has no mapping and for an unsupported code page.

`wefti_host::codepage::console_output_code_page` runs `cmd /d /c chcp` on each call. It does not cache, because `ShowIncludes-cmake.cmake` runs `chcp` before it starts CMake. On a host whose system name is `Windows`, `wefti-gen-ninja` writes the prefix in that code page when the code page is not 65001 and `encode` succeeds. In other cases it writes UTF-8. The PowerShell decoder in `execute_process` stays only as the last fallback for code pages that `wefti_base::codepage` does not support, such as 852.

Rejected: a larger set of hand-written tables, because each table is unreviewed data. Rejected: PowerShell for each conversion, because it starts a process for each call and returned no output on CI.

Related source files are [code page conversion](../crates/wefti-base/src/codepage.rs), [code page queries](../crates/wefti-host/src/codepage.rs), [execute_process](../crates/wefti-commands/src/process_find/execute.rs), and [Ninja rules](../crates/wefti-gen-ninja/src/lib.rs).

---

## ADR-056 Windows process FFI for direct-build instrumentation (`wefti-winproc`)

Accepted on 2026-11-28. This record is the only exception to the `unsafe_code = "forbid"` rule of ADR-001.

### Context

A user can run the native build tool directly, for example `ninja`, instead of `cmake --build`. Then the `START_INSTRUMENT` edge runs `ctest --start-instrumentation <build-dir>`. CMake 4.5.1 (`SpawnBuildDaemon`, `cmInstrumentation.cxx:929-1013`) does these steps:

1. It calls `uv_disable_stdio_inheritance()`, so that the collector does not hold the output pipe of the build tool.
2. It runs the `preBuild` hook.
3. It finds the build tool with `uv_os_getppid()` and starts a detached collector.
4. The collector polls `uv_kill(ppid, 0)`. When the build tool exits, the collector writes the `build` snippet and runs `postBuild`.

Before this decision, the Windows path of `wefti-instrument` had three defects:

- **Parent lookup.** `parent_build_pid` started Windows PowerShell 5.1 with `Get-CimInstance` and a 10 s time limit. The RunCMake harness gives each suite a filtered environment and a new `LOCALAPPDATA`. There the lookup gave no PID, and `start_with` returned with no hooks and no log. Two `RunCMake.InstrumentationMakeProgram` cases failed on Windows: `cmake-command-make-program-verify` and `cmake-command-build-snippet-verify`.
- **Handle inheritance.** On Windows, `std::process::Command` calls `CreateProcessW` with `bInheritHandles = TRUE`, and std has no handle-list API. The detached collector inherits every inheritable handle of the engine. Ninja → `ctest.exe` (the `wefti-shim` copy) → `wefti.exe` gives the engine two copies of the Ninja output pipe. Ninja waits for EOF on the edge, and the collector waits for Ninja to exit. A fix of the parent lookup alone changes the failure into a hang.
- **Process identity.** `parent_identity` was empty on Windows, so a reused PID could match an old monitor claim. `is_alive` and `wait_for_exit` started `tasklist` and PowerShell.

The safe alternatives fail as follows:

- Rust std cannot set `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, and it cannot read a parent PID or a process creation time.
- `SetHandleInformation` on the std handles (the libuv method) also needs FFI, and it is not sufficient. The engine does not know the value of the pipe handle that the shim leaked.
- PowerShell (`[wmisearcher]` for the lookup and `ShellExecuteEx` for the launch) adds 1-3 s of start time to each direct build. `ShellExecuteEx` does Mark-of-the-Web zone checks, which can block `wefti.exe` or show a prompt. It also cannot redirect stderr, so the collector log is lost.
- The locked crates (`process-wrap`, `winapi-util`, `tokio`) have no API for these operations.

### Decision

1. **Crate.** Add `crates/wefti-winproc`. Its `Cargo.toml` copies the workspace lints, with two changes: `unsafe_code = "deny"` (a crate cannot override `forbid`) and `clippy::undocumented_unsafe_blocks = "deny"`. Only `src/ffi.rs` has `#![allow(unsafe_code)]`, and only Windows compiles that file.
2. **Rules for `src/ffi.rs`.**
   - Each `unsafe` block has a `SAFETY:` comment directly above it. The file has no `unsafe fn`, `unsafe impl`, `unsafe trait`, or `unsafe extern`.
   - Each handle that a Win32 call returns goes into an `OwnedHandle` immediately. A `Drop` guard deletes the `PROC_THREAD_ATTRIBUTE_LIST`. So no error path leaks a handle.
   - The attribute list borrows the handle array (`HandleListAttribute<'a>`), and the array stays on the stack frame of the launch. So the borrow checker makes sure that the array does not move or drop before `CreateProcessW` returns and the list is deleted.
   - Each Win32 failure becomes an `io::Error` with the Win32 error code. There is no `unwrap`, `expect`, or `panic!`.
3. **Safe API.**
   - `process_snapshot` and `build_tool_ancestor` use one `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` for the full walk. The walk skips `ctest.exe`, `cmake.exe`, `wefti.exe`, and `cmd.exe`, and has a depth limit and a cycle guard for reused PIDs. A parent cannot start after its child, so when both creation times are known and the parent is newer, the walk stops with no result: a new process reuses the identifier of a parent that exited.
   - `ProcessHandle` (`open`, `creation_time`, `is_running`, `wait`) uses `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` access. The `GetProcessTimes` creation time is the PID-reuse identity, as `/proc/<pid>/stat` `starttime` is on Linux.
   - `spawn_detached_isolated` returns a `SpawnedProcess` (`pid`, `handle`, `terminate`). It keeps the `CreateProcessW` process handle, so Windows cannot give the identifier to a new process while the value exists, and `terminate` (`TerminateProcess`, exit code 1) stops this exact process.
   - `spawn_detached_isolated` passes `EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_UNICODE_ENVIRONMENT` and `STARTF_USESTDHANDLES`. Its handle list has only an inheritable `NUL` handle (stdin and stdout) and an inheritable copy of the stderr log. It does not pass `CREATE_BREAKAWAY_FROM_JOB`, because `process-wrap` jobs do not set `JOB_OBJECT_LIMIT_BREAKAWAY_OK`. libuv omits the flag for the same reason.
4. **Platform-neutral helpers.** The ancestor walk, the command line (`wefti_base::shell::windows_argument`, with the program path first and always quoted), and the sorted environment block are in `src/lib.rs`. Their unit tests run on all hosts. `tests/windows_process.rs` runs on Windows CI. It proves that a std child holds a parent pipe open and that an isolated child does not.
5. **Instrumentation.** `wefti-instrument` uses `wefti-winproc` for `parent_build_pid`, `parent_identity`, `is_alive`, `wait_for_exit`, `spawn_detached`, and `terminate_child`. The PowerShell, `tasklist`, and `taskkill` helpers are removed. The start step keeps the `SpawnedProcess` of the collector until it returns, so a startup failure stops the collector through its handle, not through a PID that a new process can reuse. `parent_identity` and `wait_for_exit` treat a process that started after the start step or the collector as a reused identifier. `wait_for_exit` stops after 100 failed `OpenProcess` or wait calls in a row (about 10 s), so a persistent failure does not keep the collector alive for all time. `ProcessOps::parent_build_pid` returns the failure reason. On a real OS host, a failed lookup writes `Build instrumentation: cannot find the parent build tool process: <reason>` to `.build-daemon.log`, skips the hooks, and keeps exit code 0, as CMake does.
6. **Scanner.** `tools/measure/licence_scan.py` allows `allow(unsafe_code)` and `unsafe` blocks only in the files of `AUDITED_UNSAFE_FILES` (now only `crates/wefti-winproc/src/ffi.rs`). The scanner first blanks the comments and literals of each Rust file. Then it rejects each `unsafe` token and each `allow`, `expect`, or `warn` of `unsafe_code`, with any spacing, in all other files. In the audited file, each `unsafe` token needs a `// SAFETY:` comment directly above its line, and `unsafe fn`, `unsafe impl`, `unsafe trait`, and `unsafe extern` are rejected. `tools/measure/test_licence_scan.py` tests these rules.
7. **Dependencies.** `windows` 0.62.2 (`MIT OR Apache-2.0`) was already locked through `wefti-host`. The new features (`Win32_Foundation`, `Win32_Security`, `Win32_System_Threading`, `Win32_System_Diagnostics_ToolHelp`, `Win32_Storage_FileSystem`, and `Win32_System_SystemInformation`) add no package to `Cargo.lock`.
8. **Amendment (2026-11-30) — Windows physical core count (`physical_core_count`).** `cmake_host_system_information(QUERY NUMBER_OF_PHYSICAL_CORES)` (used by `FindMPI.cmake` / `ProcessorCount.cmake`) matches upstream `kwsys::SystemInformation::CPUCountWindows` by calling `GetLogicalProcessorInformation` and counting `RelationProcessorCore` entries. Because Rust `std` only exposes logical core count (`available_parallelism`), `crates/wefti-winproc/src/ffi.rs` also exposes a safe `pub fn physical_core_count() -> Option<u32>` under the same `// SAFETY:` and zero-`unsafe fn` rules (no additional `unsafe` files and no new packages in `Cargo.lock`). `wefti-host` uses it on `cfg(windows)` to populate `SystemInfo::physical_cpu_count`.

### Consequences

- The workspace has one audited `unsafe` file. A new exception needs a new ADR and a new entry in `AUDITED_UNSAFE_FILES`.
- Check the Windows code on any host with `cargo clippy --target x86_64-pc-windows-msvc -p wefti-winproc --all-targets -- -D warnings`.
- Open parity gap: when the collector does not start, `start_with` returns an error, so the build tool fails. CMake always returns 0. The unit tests lock the current behavior. A later change can align it.

Related source files are [safe API](../crates/wefti-winproc/src/lib.rs), [audited FFI](../crates/wefti-winproc/src/ffi.rs), [Windows tests](../crates/wefti-winproc/tests/windows_process.rs), [build daemon](../crates/wefti-instrument/src/build_daemon.rs), and [licence scanner](../tools/measure/licence_scan.py).

## ADR-057 Access control lists for protected SDK directories

On macOS, `faccessat` with `WRITE_OK` can report that access is denied when an access control list (ACL) lets the user add files. We verified this on a directory with mode `0555` and an ACL that grants `add_file`.

Use `calcifer-macos-acl` 0.1.0 (`MIT`) on macOS to read the ACL through an open directory descriptor. This crate has no dependencies. Keep the protected SDK listing only when the permissions check confirms that the directory has no ACL or the file system is read-only. If the check fails, validate the listing with fresh directory stamps. On Linux, use `faccessat` with the effective user ID.

Wefti calls the safe API and adds no foreign-function declarations. The [licence text](../third_party/licences/calcifer-macos-acl-MIT.txt) comes from the upstream source revision for the Cargo package.

## ADR-058 First-party VS Code and Zed editor extensions

Accepted on 2026-11-29.

Users of VS Code, Cursor, Windsurf, and Zed previously needed third-party extensions and manual LSP client wiring to use `wefti-lsp` and `wefti --debugger`.

Add standalone first-party extensions under `editors/vscode/` (bundled via `esbuild` with `vscode-languageclient`, TextMate highlighting, zero-config `wefti-lsp` discovery, preset selection, `compile_commands.json` sync, and native DAP pipe support gated by Workspace Trust) and `editors/zed/` (standalone `wasm32` crate using `zed_extension_api` 0.7.0 and `tree-sitter-cmake` v0.7.6, excluded from the root Cargo workspace via `exclude = ["editors/zed"]`). All direct and transitive extension dependencies use `MIT`, `ISC`, or `Apache-2.0` and are recorded in `docs/PRIOR_ART.md` and `THIRD_PARTY_NOTICES.md`.

## ADR-059 Six-target release matrix, Nix flake, cargo-binstall metadata, and automated manifest publishing

Accepted on 2026-11-29.

Extend ADR-052 to six release targets from `0.3.0` onward by adding Intel macOS (`x86_64-apple-darwin`, cross-compiled on `macos-15` with `MACOSX_DEPLOYMENT_TARGET=11.0`) and Windows ARM64 (`aarch64-pc-windows-msvc`, built natively on `windows-11-arm` with `ilammy/msvc-dev-cmd` `arch: arm64`), while keeping `< 0.3.0` four-target manifest generation and `install.ps1` ARM64-to-x64 fallback intact.

Add a root Nix flake (`flake.nix`, `flake.lock`) using pinned `NixOS/nixpkgs` (`nixos-unstable` plus `nixpkgs-26.05-darwin` solely for `x86_64-darwin`) and `oxalica/rust-overlay` (`MIT` inputs, following root `nixpkgs`) to build with `rust-toolchain.toml`. The default `wefti` package keeps compatibility symlinks, `ccmake.1`, and `share/cmake-4.5` inside `libexec/wefti/` so it coexists cleanly with `nixpkgs#cmake`; `wefti-dropin` layers `cmake`, `ctest`, `cpack`, `ccmake`, and `ccmake.1` via `symlinkJoin`.

Add `[package.metadata.binstall]` to `crates/wefti-cli/Cargo.toml` (documenting its single-binary `WEFTI_VENDORED_DATA_ROOT` limitation in `packaging/README.md`) and add a tag-only, non-prerelease `publish-manifests` job to `.github/workflows/release.yml` gated on optional `TAP_DEPLOY_TOKEN` and `WINGET_TOKEN` secrets.

## ADR-060 Lint autofix, 12 lint rules, and evaluated language server features

Accepted on 2026-11-30.

Users had to correct each `wefti lint` finding by hand, and editors could not see evaluated state such as inactive branches or target usage requirements.

Attach an optional `LintFix` to each `Finding`. A fix is a sorted list of non-overlapping byte edits on the linted buffer with a `FixSafety` class. `Safe` fixes keep the listfile behavior or remove a no-op. `Unsafe` fixes can change configure behavior. `wefti lint --fix` applies `Safe` fixes in place, `--unsafe-fixes` also applies `Unsafe` fixes, and `--dry-run` and `--diff` report the fixes without writing files. The fixer runs at most `MAX_FIX_PASSES` (4) passes and writes files atomically. `wefti-lsp` sends the same edits as `quickfix` code actions and marks `Safe` fixes as preferred.

Add four rules, for a total of 12:

- `legacy-block-end-args` (`warning`, `Safe` fix): arguments inside `else()`, `endif()`, `endforeach()`, `endwhile()`, `endfunction()`, or `endmacro()`.
- `deprecated-link-scope` (`warning`): `LINK_PUBLIC` or `LINK_PRIVATE` in `target_link_libraries()`. The fix is `Safe` only when the linted files create the target, no call uses the plain signature for it, no argument contains `$`, and no external include or macro is in scope. Otherwise it is `Unsafe`.
- `redundant-fatal-error` (`note`, `Safe` fix): `FATAL_ERROR` in `cmake_minimum_required()`, which CMake ignores.
- `redundant-policy-pin` (`note`, `Safe` fix): `cmake_policy(SET CMPnnnn NEW)` for a policy that the active policy version already sets to `NEW`.

Add an `[lsp]` table to `.wefti.toml` with the keys `build_dir`, `preset`, `dim_inactive_branches`, and `sync_compile_commands`. The client settings `buildDirectory`, `configurePreset`, `dimInactiveBranches`, and `syncCompileCommandsOnSave` have priority over these keys. In evaluated mode, the language server adds target usage provenance to hover, dims inactive `if()` branches with `DiagnosticTag.Unnecessary`, writes `<build>/compile_commands.json` 500 ms after a save when the evaluation is valid and the content changed, and masks `@NAME@` placeholders at command position in `*.cmake.in` templates before it parses them. References, `prepareRename`, and `rename` read listfile syntax across workspace files, so they also work without an evaluated snapshot.

Related source files are [lint fixer](../crates/wefti-language-tools/src/lint/fix.rs), [fix edits](../crates/wefti-language-tools/src/lint/edits.rs), [rule metadata](../crates/wefti-language-tools/src/rules_meta.rs), [config parser](../crates/wefti-language-tools/src/config.rs), [lint CLI](../crates/wefti-cli/src/lint_cmd.rs), [LSP settings](../crates/wefti-lsp/src/settings.rs), [build context](../crates/wefti-lsp/src/build_context.rs), [compile database sync](../crates/wefti-lsp/src/compdb_sync.rs), [references](../crates/wefti-lsp/src/references.rs), and [templates](../crates/wefti-lsp/src/template.rs).

## ADR-061 In-memory unused and graph analysis commands

Accepted on 2026-11-30.

Users could not find unused dependencies or inspect the target graph without external scripts that parse File API replies or Graphviz output.

Add two native-only subcommands that configure the project again in memory with overlay writes and denied subprocesses, so they never change the build tree.

- **`wefti unused`.** Reports the categories `unused_package`, `optional_not_found` (only with `--include-optional`), `duplicate_link`, `empty_interface_link`, and `unused_variable` in the groups `packages`, `links`, and `vars`. The default groups are `packages,links`. A finding needs proof from the recorded evaluation, and any reference in the text of a project listfile, including a branch that did not run, suppresses it. Output is terminal text, JSON (`wefti-unused-v1`), or SARIF 2.1.0. `--deny` makes findings exit with code 1.
- **`wefti graph`.** Renders the target dependency graph as a tree, Graphviz DOT, Mermaid, or JSON (`wefti-graph-v1`). It finds cycles with Tarjan's algorithm and marks a cycle as illegal unless it is a link cycle of static libraries. `--highlight-public-bloat` marks `PUBLIC` link edges that could be `PRIVATE` (an executable without `ENABLE_EXPORTS`, a library with no consumers and no export set, or a high transitive fanout), and `--check-headers` adds a public-header include heuristic. Reads stop at 50,000 nodes and 500,000 edges.

Related source files are [unused analysis](../crates/wefti-api/src/unused.rs), [graph analysis](../crates/wefti-api/src/graph.rs), [unused CLI](../crates/wefti-cli/src/unused_cmd.rs), and [graph CLI](../crates/wefti-cli/src/graph_cmd.rs).

---

## ADR-062 Permanent project brand rename to `wefti` (`Wefti`)

Accepted on 2026-11-30.

The original working name `rcmake` carried an obvious trademark and search-ambiguity risk with CMake itself, and clashed with short CLI ergonomics across package managers and editor ecosystems.

Rename the project permanently to **`wefti`** (display name **`Wefti`**, environment variable prefix **`WEFTI_`**, GitHub organization and repository `wefti/wefti`, Pages site `https://wefti.github.io/wefti/`) ahead of `v0.3.0`:

- **Binaries & drop-in aliases:** Ship `wefti`, `wefti-lsp`, and `wefti-verify` as the native tools while keeping 100% intact `cmake`, `ctest`, `cpack`, and `ccmake` drop-in `argv[0]` and Windows shim (`wefti-shim`) dispatch.
- **Workspace crates & config:** Rename all 41 crates (`crates/wefti-*`), `.wefti.toml`, `WEFTI_*` environment variables, man pages (`wefti.1`), shell completions, WebAssembly bundle (`site/wasm/wefti_wasm.{js,wasm}`), editor extensions (`editors/vscode`, `editors/zed`), Nix flake (`flake.nix`), and Homebrew / Scoop / WinGet manifests (`packaging/`).
- **Clean-room & ADR-056 continuity:** Keep `tools/measure/licence_scan.py` enforcing the sole audited `unsafe` exception at `crates/wefti-winproc/src/ffi.rs` and disallowing oracle env access outside `wefti-harness`.
- **Clean cutover from `0.2.x`:** Starting with `v0.3.0`, Wefti intentionally does not keep compatibility shims for the pre-rename names. Existing `0.2.x` users should uninstall the previous prefix (or install into a fresh prefix), rename any config file to `.wefti.toml`, update environment variables to the `WEFTI_*` prefix, and switch editor extensions and package manager manifests (`wefti`, `Wefti.Wefti`) to the new identifiers.


## ADR-063 Embedded compressed CMake data archive and cold-crate size profile

Accepted on 2026-12-01.

A `wefti` binary that someone copied, or that `cargo binstall` installed, could not configure a project without a separate `share/cmake-4.5` directory. Only a few crates also sit on the hot path of a configure, but the release profile optimized every crate for speed.

Add the `wefti-data` crate. It embeds the CMake 4.5.1 `Modules/`, `Templates/`, and `Help/` directories and three notice files (`THIRD_PARTY_NOTICES.md`, `CMake-BSD-3-Clause.txt`, and `CMake-CONTRIBUTORS.rst`) as one tar archive that `zstd` compresses at level 19 in release builds, which gives 1.74 MiB. Other profiles use level 3. The build is deterministic. It sorts entries by path, sets the modification time, user ID, and group ID to 0, uses mode `0755` or `0644`, and skips `._*` and `.DS_Store` files. The SHA-256 digest of the archive is a compile-time constant.

- **Extraction.** The first use unpacks the archive to `<cache root>/cmake-4.5-<first 16 hex digits of the digest>`. The cache root is the store root, so `WEFTI_CACHE_DIR` moves it. Wefti requires a private directory, takes a lock file with a 120-second timeout, unpacks into `.<name>.tmp-<pid>`, and renames the result into place without replacing an existing directory. If another process wins the race, Wefti uses that directory. A `.complete` marker that holds the digest, and the file `Modules/CMakeDetermineSystem.cmake`, show that a directory is complete. Link targets stay inside the extraction root. The result is remembered for the rest of the process, and a store in `Off` mode never extracts.
- **Discovery order.** `WEFTI_VENDORED_DATA_ROOT` comes first, then `../share/cmake-4.5` next to the executable, then `modules/cmake-4.5` of a checkout, and last the embedded copy. An installed `share/cmake-4.5` therefore always wins. The `wefti-cli` crate registers the embedded copy only when its `embedded-data` feature is on, and that feature is part of the build identity of ADR-065.
- **Release profile.** `[profile.release]` sets `opt-level = "z"` with fat link-time optimization, one code generation unit, `panic = "abort"`, and stripped symbols. A configure runs some crates in loops, so they stay at `opt-level = 3`. They are `bstr`, `hashbrown`, `indexmap`, `memchr`, `wefti-base`, `wefti-eval`, `wefti-expr`, `wefti-gen-ninja`, `wefti-genex`, `wefti-json`, `wefti-model`, `wefti-regex`, and `wefti-syntax`. `wefti-resolve` uses `opt-level = "s"`.

Related source files are [archive builder](../crates/wefti-data/build.rs), [extraction](../crates/wefti-data/src/lib.rs), [data root discovery](../crates/wefti-host/src/cmake_root.rs), and [workspace profile](../Cargo.toml).

## ADR-064 Day-2 distribution with self-update, shims, PyPI wheels, a GitHub Action, and a container image

Accepted on 2026-12-01.

After the first install, a user had to run the install script again to update, could not add `cmake` to `PATH` without risking a clash with another install, and had no direct route from Python projects, GitHub Actions, pre-commit, or containers.

Add these pieces. Each one writes only the files that it owns.

- **`wefti self-update`.** The command reads the newest release from `SHA256SUMS.txt`, so it needs no GitHub API. It downloads the archive for the platform with the system `curl` over HTTPS only, checks the SHA-256 digest, and unpacks the archive into `<prefix>/.wefti-update`. It then runs the new binary with `--version`, swaps `bin`, `share/cmake-4.5`, the man pages, and the completions, runs the installed binary once more, and restores the old files if a step fails. It replaces `share/cmake-4.5` only when a `.wefti-managed` marker exists, or when `--force` is set. `--check` changes nothing, and `--version <v>` pins a release. If the path of the running program shows Homebrew, Scoop, WinGet, Nix, or pip, the command prints the upgrade command of that package manager and exits with code 1.
- **`wefti shim enable|disable|status`.** One shim directory holds `cmake`, `ctest`, `cpack`, and `ccmake`. On Linux and macOS they are symbolic links to the engine. On Windows they are copies of `wefti-shim.exe`, and a `wefti.target` sidecar file holds the absolute path of the engine. The launcher looks for the engine in the sidecar file, then next to itself, then in `PATH`. The manifest `.wefti-shims.json` (schema `wefti-shims-v1`) records every file with its link target, digest, or content, so `disable` removes only unchanged files that Wefti created, and `enable` refuses to replace a file that belongs to someone else. `--write-rc` adds a marked `PATH` block to `.zshrc`, `.bashrc`, or the fish configuration. The Windows archive ships `bin\wefti-shim.exe`, and `install.ps1` installs and removes it.
- **PyPI wheels.** `scripts/build-wheels.py` repacks the release archives into two wheels for each platform and checks each archive against `SHA256SUMS.txt`. It needs no build backend. The `wefti` wheel holds `wefti`, `wefti-lsp`, and the CMake data. The `wefti-cmake` wheel depends on `wefti==<version>` and installs `cmake`, `ctest`, `cpack`, and `ccmake` as console commands, so a build with `scikit-build-core` runs Wefti. The wheel never takes the PyPI name `cmake`. The release workflow publishes both wheels through trusted publishing for stable tags.
- **`actions/setup-wefti`.** This composite action runs `install.sh` or `install.ps1`, adds `cmake`, `ctest`, `cpack`, and `ccmake` aliases when `drop-in` is true, and keeps `WEFTI_CACHE_DIR` with `actions/cache` while it sets `WEFTI_PROBE_CACHE=on`.
- **`.pre-commit-hooks.yaml`.** The hooks `wefti-fmt` (`wefti fmt --check`), `wefti-fmt-fix` (`wefti fmt`), and `wefti-lint` (`wefti lint`) use `language: system` and run on `CMakeLists.txt` and `*.cmake` files.
- **Container image.** The release workflow pushes `ghcr.io/wefti/wefti` for `linux/amd64` and `linux/arm64` with the tags `latest` and the release version. The base is `gcr.io/distroless/cc-debian13`, because the Linux binaries need glibc 2.39 or later. The entry point is `wefti`. Each platform passes a `--version` check and a `cmake -P` check before the push.
- **Short install URLs.** The Pages workflow copies `scripts/install.sh` and `scripts/install.ps1` to the site. The URLs are `https://wefti.github.io/wefti/install.sh` and `https://wefti.github.io/wefti/install.ps1`.

`self-update`, `shim`, and `watch` run only in native mode.

Related source files are [self-update](../crates/wefti-cli/src/self_update_cmd.rs), [shim command](../crates/wefti-cli/src/shim_cmd.rs), [Windows launcher](../crates/wefti-shim/src/main.rs), [wheel builder](../scripts/build-wheels.py), [GitHub Action](../actions/setup-wefti/action.yml), [pre-commit hooks](../.pre-commit-hooks.yaml), [`Dockerfile`](../packaging/Dockerfile), and [Pages workflow](../.github/workflows/pages.yml).

## ADR-065 Live no-op fast path, split rerun domain, and default Ninja fragment cache

Accepted on 2026-12-01.

A native configure of an unchanged tree still evaluated every listfile, and a touched listfile changed the `build` digest of the Ninja generation skip even when the generated files stayed the same. The per-target Ninja fragment cache was off by default and turned the generation skip off.

Make three changes in native mode.

- **No-op fast path (R0).** A configure that succeeds records `CMakeFiles/wefti/noop.v1.bin` (format tag `wefti-noop.v2`, at most 64 MiB). The next configure checks that record before it evaluates anything. The key covers the build identity, the session options, the working directory, the system, the replay setup inputs, and the initial cache and variables. Each listfile has a stamp. A stamp hits at once when the file metadata matches and the file did not change within 2 seconds of the record time. Otherwise Wefti reads the file again and compares its content digest, then a digest of its tokens (command names, line numbers, and arguments), so an edit of a comment or of white space that keeps every line number still hits. Wefti writes a record only at a fixed point, where the final cache equals the initial cache, and it verifies each recorded file write. On a hit, Wefti writes the recorded files again, checks the Ninja generation record, prints the recorded text, and runs neither the listfiles nor the generation. A miss runs the normal configure. The path applies only to `Ninja` and `Ninja Multi-Config`, and `WEFTI_NOOP=0` turns it off.
- **Build identity and drift digests.** The constant `WEFTI_BUILD_IDENTITY` is a SHA-256 digest that `build.rs` computes from the version, target, profile, optimization level, feature flags, manifests, lock file, toolchain file, and sources of the workspace. It replaces a hash of the executable at the start of each run. The file `CMakeFiles/wefti/drift-digests-v1.json` keeps the digests of compilers and other tool files. Wefti reuses a digest only when the length, modification time, change time, device, and inode all match, and it saves one only when the file has been stable for 2 seconds.
- **Structural variable digest.** `VarSnapshot::structural_digest()` hashes the number of layers and the cached digest of each layer, without building a merged map. Two snapshots with the same digest hold the same visible variables. Two equal snapshots can have different digests, which costs at most one full generation.
- **Rerun domain.** The generation record now holds five digests, `build`, `rerun`, `generator`, `cache`, and `filegen`. The list of listfiles moved from `build` to the new `rerun` digest, which feeds only the `RERUN_CMAKE` rule and the File API `cmakeFiles` reply. When only `rerun` differs, a single-configuration `Ninja` configure that has no File API query and an unchanged `filegen` digest takes a `rerun-only` skip. That skip rewrites the inputs of the rerun edge and leaves every other generated file as it was. The record format moved to version 3 and the unit archive to version 2.
- **Fragment cache.** The per-target Ninja fragment cache in `CMakeFiles/wefti/target-cache.v1.bin` is now on by default for an incremental native configure, and it works together with the generation skip. `WEFTI_INCREMENTAL_NINJA=0` turns it off, and `WEFTI_INCREMENTAL_NINJA=1` turns it on even without incremental evaluation. `WEFTI_VERIFY_INCREMENTAL_GEN=1` renders every target twice, fails when the results differ, and blocks the skip.

`WEFTI_ORACLE_MODE=1` and the compatibility names turn all three off, and they leave the build tree as CMake 4.5.1 leaves it.

Related source files are [no-op record](../crates/wefti-eval/src/journal/noop.rs), [generation digests](../crates/wefti-eval/src/journal/generation.rs), [skip decision](../crates/wefti-cli/src/generate/skip.rs), [fragment cache](../crates/wefti-gen-ninja/src/fragment_cache.rs), [variable digest](../crates/wefti-model/src/vars.rs), [drift memo](../crates/wefti-cli/src/drift/memo.rs), [build identity](../crates/wefti-base/src/build_id.rs), and [build script](../crates/wefti-cli/build.rs).

## ADR-066 Configure receipts, watch mode, editor completions, and diagnostic hints

Accepted on 2026-12-01.

Users could not see why a native configure did the work it did, had to configure again by hand after each edit, and got no help from the editor when they wrote `find_package()`, `target_link_libraries()`, or a presets file.

Add four features that read state and change no build input.

- **Configure receipts and `wefti explain --why-rebuilt`.** After each native configure that completes generation, Wefti writes `CMakeFiles/wefti/why.v1.json` and moves the earlier receipt to `why.prev.v1.json`. The receipt records the schema version, the time, the generator, the source and build directories, the mode (`noop`, `incremental`, or `full`), the generation decision (`noop`, `skip`, `rerun-only`, `filegen-only`, or `full`), the listfiles with a stamp for each, the digest of the cache and one short digest for each cache entry, the values of 11 environment variables such as `CC` and `CMAKE_PREFIX_PATH`, and the command line. It stores digests of cache values, not the values, so it copies no secret from the cache. A write error leaves no receipt and never fails the configure. `wefti explain --why-rebuilt` compares the two receipts and reports what changed.
- **`wefti watch`.** The command configures the project, then checks the files every `--interval` milliseconds (default 300). It waits 200 ms for the files to settle, runs the steps again, and keeps going after a failed configure. `--build` and `--test` add a build and a `ctest` run, `--preset` selects a configure preset, and `--once` runs one cycle. It watches the listfiles of the last receipt, plus the presets files, or it walks the source directory when no receipt exists. It never watches `CMakeCache.txt`, the build directory, or the CMake data directory, so a generated file cannot start a loop.
- **Editor completions in `wefti-lsp`.** Inside `find_package()`, the server lists installed config packages and the bundled `Find` modules. Inside `target_link_libraries()`, it lists the targets of the evaluated project and the targets that the workspace declares, without the target being configured. In `CMakePresets.json` and `CMakeUserPresets.json`, it completes keys for each preset kind and each presets version, preset names for `inherits`, `configurePreset`, and workflow steps, and macros such as `${sourceDir}`.
- **Diagnostic hints.** The module `wefti-diag::hints` adds a `help:` line to a rich error for a missing package, a missing target, an inconsistent link visibility, and a generator mismatch. Each line names the command or option that fixes the case. Only the rich renderer reads the module, so the CMake format and SARIF output stay the same as CMake 4.5.1.

Related source files are [receipt writer](../crates/wefti-cli/src/configure/receipt.rs), [watch command](../crates/wefti-cli/src/watch_cmd.rs), [package completion](../crates/wefti-lsp/src/completion/packages.rs), [target completion](../crates/wefti-lsp/src/completion/targets.rs), [presets completion](../crates/wefti-lsp/src/completion/presets.rs), and [diagnostic hints](../crates/wefti-diag/src/hints.rs).

## ADR-067 Explicit probe cache opt-in in compatibility mode

Accepted on 2026-12-01.

The names `cmake`, `ctest`, `cpack`, and `ccmake` keep no state between runs, so a CI job that calls `cmake` through the `setup-wefti` aliases or the `wefti-cmake` wheel never used the shared probe cache. Replay, the generation skip, and the other native features cannot be allowed there, because they change the files that CMake 4.5.1 writes.

Let the environment turn on the probe cache alone. When Wefti runs as `cmake`, `WEFTI_PROBE_CACHE=on`, `1`, or `readwrite` selects read and write, `readonly` selects read only, and `verify` checks each hit against a fresh probe. An unset, `off`, `0`, or unknown value keeps the stateless default, and compatibility mode prints no warning for an unknown value. `WEFTI_NO_PROBE_CACHE=1` and `--no-probe-cache` still turn the cache off, and `WEFTI_PROBE_JOBS` still sets the number of probes that run at once.

`WEFTI_ORACLE_MODE=1` always wins. It gives the stateless default whatever `WEFTI_PROBE_CACHE` says. Incremental replay, the no-op fast path, the generation skip, the fragment cache, FetchContent lock files, and hermetic checks all stay off in compatibility mode. The cache already checks the SHA-256 digest of every input before it reuses a result, so a hit gives the same output that a fresh probe gives.

The opt-in turns on more than the probe results. With `on`, `1`, `readwrite`, or `readonly`, the shared probe cache also brings its cross-tree facts. These facts are the compiler ID process replay, the platform queries, the toolchain evidence, and the digests of unchanged toolchain files in `file-digests-v1.bin`. Wefti checks each fact before it uses it, and no fact changes a file that CMake 4.5.1 writes. The `verify` mode uses no cross-tree facts. The no-op record (R0), the generation skip keys (F0 and F3), `CMakeFiles/wefti/why.v1.json`, and the native diagnostic hints stay off in compatibility mode, also with the opt-in.

Related source files are [speed options](../crates/wefti-cli/src/configure/speed.rs) and [`setup-wefti`](../actions/setup-wefti/action.yml).

## ADR-068 Built-in Ninja-compatible build executor (`wefti-ninja` and `wefti build`)

Accepted on 2026-12-03.

Configuring a project with `-G Ninja` still required an external `ninja` executable to run the build. `wefti-build` executes Wefti's lowered `BuildGraph` for in-process `try_compile()`, but does not parse `build.ninja`, track `.ninja_log` or `.ninja_deps`, honor pools, or handle `dyndep` and `restat`.

Add a separate `wefti-ninja` crate (`unsafe_code = "forbid"`, zero new external dependencies, all filesystem and process access through `Host`) that parses and executes Ninja manifests, including manifests generated by upstream CMake.

- **Ninja subset and logs.** Support `include`, `subninja`, `rule`, `build` (explicit, implicit, order-only, and validation edges), `default`, `pool` (including `console`), `depfile`, `deps = gcc|msvc` (`msvc_deps_prefix` / `/showIncludes`), `rspfile`/`rspfile_content`, `dyndep`, `restat`, and `generator` manifest regeneration (bounded to 100 reloads). Read and write standard `.ninja_log` (v5 write, v5–v7 read) and `.ninja_deps` (v4) with atomic write-and-rename and directory locking so users can switch cleanly between `ninja` and `wefti build` in the same build tree.
- **Progress and profiling.** Render a single-line TTY status bar respecting `NINJA_STATUS` (plain line-per-edge output on pipes) and support `--profile[=<dir>]` emitting Chrome Trace JSON (`build-trace.json`, merging adjacent clang `-ftime-trace` `<obj>.json` files when present) and a slowest-edge / critical-path summary.
- **Persona boundary.** Expose the executor as the native subcommand `wefti build` and as an automatic fallback in native `wefti --build` (and native `-G Ninja` configure via a `CMakeFiles/wefti/bin/ninja` shim) when `ninja` is absent from `PATH`. Compatibility mode (`cmake --build` or `WEFTI_ORACLE_MODE=1`) never invokes the fallback and keeps CMake 4.5.1's missing-program error byte-identical.

Related source files are [`wefti-ninja`](../crates/wefti-ninja/src/lib.rs), [native build subcommand](../crates/wefti-cli/src/build_cmd.rs), and [build driver](../crates/wefti-cli/src/build.rs).

## ADR-069 Remote cache trust levels, pack transport, and GitHub Actions Cache v2

Accepted on 2026-12-03.

The existing HTTP and S3 remote probe cache required a local pinned entry with an identical trace before accepting a remote read, which prevented cold CI runners from getting hits. It also cached only `try_compile()` probes and lacked native GitHub Actions Cache integration.

Extend `wefti-store::remote` with two transports and explicit trust levels while preserving local `verify_trace` validation on every hit.

- **Trust levels (`WEFTI_CACHE_REMOTE_TRUST`).** `pinned` (default for generic HTTP/S3) keeps the existing local-pin rule; `scoped` (default for GitHub Actions Cache) trusts entries scoped to the repository's own CI cache; `signed` verifies an HMAC-SHA256 tag over `(key, entry_digest, trace_digest)` using `WEFTI_CACHE_REMOTE_KEY` (implemented over `sha2`, zero new crates).
- **Transports and scope.** Keep object transport (`probe/v1/`, `blobs/sha256/`) for HTTP/S3 and add a pack transport using the existing deterministic portable archive format (bounded at 256 MiB) for GitHub Actions Cache v2 Twirp JSON endpoints (`ACTIONS_RESULTS_URL` + `ACTIONS_RUNTIME_TOKEN`, auto-detected when `WEFTI_CACHE_GHA` is not `off`; the retired v1 API is not used). Include compiler-ID (`ConfigureV1`), platform queries, and toolchain evidence alongside `try_compile` probes while keeping build-tree-specific caches (`noop`, F0, F3, replay journal) strictly local.
- **CLI.** Extend `wefti cache` with `pull`, `push`, `remote` (connectivity probe without printing secrets), and remote diagnostics in `status`.

Related source files are [remote cache](../crates/wefti-store/src/remote.rs), [cache CLI](../crates/wefti-cli/src/probe_cache.rs), and [caching guide](CACHING.md).

## ADR-070 Unified `wefti.lock` and native workflow commands

Accepted on 2026-12-03.

Developers adopting Wefti under its native name wanted high-level project scaffolding, lossless dependency edits, automated modernization, richer test execution, supply-chain SBOM/audit checks, and Windows Visual Studio environment discovery without altering CMake compatibility mode.

Add strictly opt-in native subcommands dispatched only under the `wefti` persona: `wefti new`, `wefti init`, `wefti add`, `wefti remove`, `wefti modernize`, `wefti test`, `wefti sbom`, `wefti audit`, and `wefti env`.

- **Unified `wefti.lock`.** Promote the `wefti-fetch` lockfile to `wefti.lock` (`wefti.lock.v1`, extending `LockFile` with a `declared` list for `wefti add`/`wefti remove`), while continuing to read legacy `wefti-fetch.lock` as a fallback.
- **Lossless CST edits and equivalence gate.** `wefti add`/`remove` and `wefti modernize` operate on `wefti-syntax` concrete token streams, verify re-parse integrity, and format touched ranges. `wefti modernize --apply` separates behavior-preserving rewrites (verified with `wefti diff-config`) from behavior-changing rewrites (gated behind `--allow-behavior-change`).
- **SBOM, audit, test, and environment.** Extend `wefti-gen-common::sbom` with deterministic CycloneDX 1.6 JSON alongside SPDX 3.0.1 JSON-LD; add a `TestEvents` hook in `wefti-ctest` so `wefti test` renders live parallel progress, `--failed`, `--watch`, `--repeat-until-fail`, and slow-test histograms without changing `ctest` output; and expose `vswhere` discovery through `wefti env` to capture and cache `vcvarsall.bat` environments on Windows.

Related source files are [CLI dispatch](../crates/wefti-cli/src/lib.rs), [lockfile](../crates/wefti-fetch/src/lock.rs), [modernize rules](../crates/wefti-language-tools/src/modernize/mod.rs), [SBOM writer](../crates/wefti-gen-common/src/sbom.rs), and [CTest events](../crates/wefti-ctest/src/events.rs).

## ADR-071 Compact binary configure replay snapshots and partial leaf generation (F2)

Accepted on 2026-12-03.

Profiling on 500-target projects showed that JSON-in-frame `configure.v1.bin` snapshots reached 6.0 MB (repeating absolute paths, hex SHA-256 strings, backtrace frames, default target properties, and initializer variable lists), accounting for roughly 36% of warm configure time and 19–33 MB of peak memory footprint, while single-leaf edits still triggered full Ninja generation.

- **Compact binary snapshot (`wefti-eval`).** Replace the JSON payload with an interned binary frame (path table, origin/backtrace table, deduplicated default-property and `used_cli` sets, raw 32-byte digests, varint encoding, bounded untrusted-input limits, and a SHA-256 footer) while cleanly falling back to a full configure if an older incompatible frame is present.
- **Partial leaf Ninja generation (F2).** When a reconfigure only modifies leaf target properties, resolve the dirty targets and their transitive `INTERFACE_*` / genex dependency closure, splice updated build steps into the existing `build.ninja` using compact byte-range references, and guard equivalence with `WEFTI_VERIFY_INCREMENTAL=1`.

Related source files are [binary journal codec](../crates/wefti-eval/src/journal/binary.rs), [fragment cache](../crates/wefti-gen-ninja/src/fragment_cache.rs), and [generation skip](../crates/wefti-cli/src/generate/skip.rs).

# Wefti environment variables

You do not need any of these to use Wefti. When a command-line option and a variable control the same setting, the option wins.

The name you call decides the mode. `wefti` runs in native mode unless `WEFTI_ORACLE_MODE=1` is set. `cmake`, `ccmake`, `ctest`, and `cpack` always run in CMake 4.5.1 compatibility mode and ignore the native speed settings. The one exception is `WEFTI_PROBE_CACHE`, which can turn on the probe cache in compatibility mode.

## Contents

- [Configure, probe cache, and incremental replay](#configure-probe-cache-and-incremental-replay)
  - [Incremental replay](#incremental-replay)
- [Remote probe cache](#remote-probe-cache)
- [FetchContent, hermetic checks, and archive extraction](#fetchcontent-hermetic-checks-and-archive-extraction)
- [Command-line output, CPack, and data discovery](#command-line-output-cpack-and-data-discovery)
- [Update, shim, and watch commands](#update-shim-and-watch-commands)
- [Parity verification and conformance harness](#parity-verification-and-conformance-harness)
- [CTest script state, measurements, and test settings](#ctest-script-state-measurements-and-test-settings)

## Configure, probe cache, and incremental replay

| Variable | Effect |
| --- | --- |
| `WEFTI_PROBE_CACHE` | Select `readwrite` (default in native mode), `readonly`, `verify`, or `off`. `1` and `on` mean `readwrite`, and `0` means `off`. In `verify` mode, Wefti compares each hit with a fresh probe and uses the fresh result. In compatibility mode (`cmake`), the probe cache stays off unless you set `on`, `1`, `readwrite`, `readonly`, or `verify`, and an unknown value is ignored without a warning. `WEFTI_ORACLE_MODE=1` always keeps it off. The [`setup-wefti`](../actions/setup-wefti/README.md) action sets `on` when its `cache` input is `true`. |
| `WEFTI_NO_PROBE_CACHE` | Set to `1` to disable the probe cache in both modes, or `0` to keep `WEFTI_PROBE_CACHE`. |
| `WEFTI_CACHE_DIR` | Move the shared storage for the probe cache and FetchContent. A relative path starts at the directory you run from, and an empty value uses the operating system cache directory. |
| `WEFTI_PROBE_CACHE_DIR` | Move only the probe cache. A relative path starts at the directory you run from. |
| `WEFTI_CACHE_MAX_SIZE` | Set the shared store size limit in bytes (default 2 GiB). The Git mirror cache has its own cap. |
| `WEFTI_PROBE_JOBS` | Set how many probes run at once, counting the main one. `1` runs them one at a time. The default is the smaller of 16 and your logical CPU count. The limit is the smallest of your CPU count, 32, and what memory allows. Wefti keeps 2 GiB for configure plus 1 GiB for each job, and runs 1 job when it cannot read the RAM size. |
| `WEFTI_NO_INCREMENTAL` | Set to `1` to disable incremental configure replay. |
| `WEFTI_REPLAY_SETUP` | Set to `0` to disable incremental replay when toolchain files, configure presets, `-C` scripts, or `PreLoad.cmake` are active. By default (`0.2.0` and later), replay stays on with those inputs. |
| `WEFTI_NOOP` | Set to `0` to turn off the no-op fast path. By default, a native configure of an unchanged `Ninja` or `Ninja Multi-Config` build tree checks a record in `CMakeFiles/wefti/noop.v1.bin` before it evaluates any listfile, and it skips the evaluation and the generation when nothing changed. Any other value leaves the fast path on. The fast path is also off when incremental replay is off (`WEFTI_NO_INCREMENTAL=1` or `WEFTI_REPLAY=0`) and for `--fresh`, `-N`, `--graphviz`, `--debugger`, `--trace*`, and `--profile`. See [No-op configure](CACHING.md#no-op-configure). |
| `WEFTI_SKIP_GENERATION` | Set to `0` to always run the full Ninja generation. By default, a native warm configure skips the generation when its inputs did not change. See [Ninja generation skip](CACHING.md#ninja-generation-skip). |
| `WEFTI_REPLAY` | Set to `0` to prevent the Ninja generation skip. |
| `WEFTI_REPLAY_EXPLAIN` | Set to `1` to print a summary on stderr at the end of an incremental configure. The summary counts the replay units that had to run live (opaque units), with the unit count and live time for each reason. |
| `WEFTI_REPLAY_SHADOW` | Set to `1` to run each replay unit live and compare its effects with the record. A difference fails the configure with an error that names the unit. Use this mode to check replay soundness. It is slower than a normal configure. |
| `WEFTI_NO_PLATFORM_QUERIES` | Set to `1` to turn off the reuse of recorded platform tool queries during a native configure. |
| `WEFTI_NO_PRELUDE_CACHE`, `WEFTI_NO_PRELUDE_REUSE` | Set either variable to `1` to turn off the in-session snapshot of the `project()` setup that `try_compile` checks share when the probe cache is off. |
| `WEFTI_INCREMENTAL_NINJA` | Set to `0` to turn off the per-target Ninja fragment cache. The cache is on by default for an incremental native configure of a single-configuration `Ninja` build, and it works together with the Ninja generation skip. Set to `1` to turn it on even when incremental evaluation is off. Any other value uses the default. |
| `WEFTI_VERIFY_INCREMENTAL_GEN` | Set to `1` to turn on the Ninja fragment cache, render every target a second time, and fail when the two `build.ninja` results differ. It also prevents the Ninja generation skip. |

An invalid probe cache mode turns the probe cache off. An invalid job count uses the default. In native mode, Wefti prints a warning for either one.

### Incremental replay

Any of these turns incremental replay off for that run.

- `--fresh`, `--debugger`, `--trace*`, `--profile`, `WEFTI_PROFILE`, or CMake-format profiling is active.
- `--check-system-vars`, `--log-context`, `--debug-output`, or `--debug-find*` is active.
- Hermetic mode is active, `WEFTI_PROBE_CACHE=verify`, `WEFTI_NO_INCREMENTAL=1`, or a command observer, annotation collector, provenance query, or step budget is active.
- `WEFTI_REPLAY_SETUP=0` is set and a toolchain file, configure preset, `-C` script, or `PreLoad.cmake` is active.

Both `--diagnostics=cmake` and `--diagnostics=rich` allow replay.

## Remote probe cache

| Variable | Effect |
| --- | --- |
| `WEFTI_CACHE_REMOTE` | Set the HTTPS endpoint URL. Empty or unset disables remote access. |
| `WEFTI_CACHE_REMOTE_AUTH` | Select `anonymous` (default), `bearer`, `header`, or `s3`. The `s3` mode reads `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optional `AWS_SESSION_TOKEN`. |
| `WEFTI_CACHE_REMOTE_TOKEN` | Supply the bearer token or custom HTTP header value. |
| `WEFTI_CACHE_REMOTE_HEADER` | Supply the custom HTTP header name for `header` authentication. |
| `WEFTI_CACHE_REMOTE_WRITE` | Set to `1` to allow uploads. Uploads also require `WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT=1`. |
| `WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT` | Set to `1` alongside `WEFTI_CACHE_REMOTE_WRITE=1` to authorize uploading captured compiler output. |
| `WEFTI_CACHE_REMOTE_EXPORT_TIMEOUT` | Set the upload timeout in positive seconds (client default 300 seconds, further bounded by configure's 3-second remote budget). |
| `WEFTI_CACHE_REMOTE_CURL` | Set the absolute path to `curl` (defaults `/usr/bin/curl` and `C:/Windows/System32/curl.exe`). |
| `WEFTI_OFFLINE` | Set to `1` to disable remote probe cache access. |

## FetchContent, hermetic checks, and archive extraction

| Variable | Effect |
| --- | --- |
| `WEFTI_FETCH_LOCK` | Select `auto` (default), `off`, `update`, or `frozen`. Invalid values warn and select `off` in native mode. |
| `WEFTI_FETCH_LOCK_FILE` | Override the lockfile path (default `wefti-fetch.lock` in the source directory). |
| `WEFTI_FETCH_OFFLINE` | Set to `1` to disable remote probe access and FetchContent or ExternalProject network transfers while keeping local and cached sources. |
| `WEFTI_FETCH_PREFETCH` | Set to `0` to disable native prefetch. Prefetch runs only when lock mode is not `off`, hermetic mode is `off`, and online fetches are permitted. |
| `WEFTI_FETCH_JOBS` | Request positive fetch worker count (default 4, clamped to 1 through 32). |
| `WEFTI_FETCH_GIT_READ_ONLY` | Set to `1` with `WEFTI_FETCH_OFFLINE=1` to treat the Git mirror cache as immutable. |
| `WEFTI_FETCH_GIT_MAX_SIZE` | Set the Git mirror cache size limit in bytes (default 2 GiB). |
| `WEFTI_HERMETIC` | Select `off` (default, or `0`), `warn` (or `1`), or `strict`. |
| `WEFTI_HERMETIC_ALLOW_ENV` | Semicolon-separated list of permitted environment variable names in hermetic mode. |
| `WEFTI_HERMETIC_ALLOW_PATHS` | Semicolon-separated list of resolvable permitted absolute file or directory paths. |
| `WEFTI_HERMETIC_ALLOW_PROGRAMS` | Semicolon-separated list of resolvable permitted absolute executable paths. |
| `WEFTI_EXTRACT_MAX_BYTES` | Set the size limit in bytes for extracted archives. The default is 200 times the compressed size, at least 1 GiB and at most 64 GiB. The limit can never go above 64 GiB. |

Wefti ignores an invalid hermetic allow entry and prints a warning.

## Command-line output, CPack, and data discovery

| Variable | Effect |
| --- | --- |
| `WEFTI_ORACLE_MODE` | Set to `1` to force compatibility mode even when invoked as `wefti`. |
| `WEFTI_DIAGNOSTICS` | In native mode, select `cmake` or `rich`. Defaults to `rich` on a terminal stderr and `cmake` otherwise. |
| `NO_COLOR`, `CLICOLOR_FORCE` | Non-empty `NO_COLOR` disables ANSI color. `CLICOLOR_FORCE=1` forces color in rich mode and overrides `NO_COLOR`. |
| `WEFTI_NO_HINTS` | Set to `1` to suppress trailing native `find_package()` hint lines on stderr after failed lookups, and the spelling hint for an unused `-D` variable. The `help:` line of a rich error does not depend on this variable. |
| `WEFTI_PROFILE` | Set the native configure profile output directory (writes `flamegraph.html`, `trace.json`, `stacks.folded`, `run-*`, and `current`). |
| `WEFTI_EXEC_LOG` | Write JSON Lines invocation records (`tool` and effective `persona`) to this path. |
| `WEFTI_VENDORED_DATA_ROOT` | Override the bundled CMake 4.5.1 data root (`Modules/`, `Templates/`, `Help/`). Verified by checking `Modules/CMakeDetermineSystem.cmake`. Without this variable, Wefti looks for `share/cmake-4.5` next to the program, then for `modules/cmake-4.5` in a checkout. A build with the `embedded-data` feature then unpacks its built-in copy into `cmake-4.5-<digest>` in the cache directory (see [ADR-063](ADR.md#adr-063-embedded-compressed-cmake-data-archive-and-cold-crate-size-profile)). |
| `WEFTI_CPACK_TOOL_TIMEOUT` | Optional timeout in seconds for external CPack installer tools (`pkgbuild`, `productbuild`, `makensis`, `wix`, `candle`, `light`, `binarycreator`). Unset matches CMake with no timeout. |

## Update, shim, and watch commands

These three commands run only in native mode. They have no `WEFTI_*` settings of their own.

| Command | Variables it reads |
| --- | --- |
| `wefti self-update` | It passes `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` (and the lower-case forms), `SSL_CERT_FILE`, and `SystemRoot` to `curl`. It reads no other variable. |
| `wefti shim` | `HOME` (or `USERPROFILE` and `LOCALAPPDATA` on Windows) to find the default shim directory, `SHELL` to pick the startup file for `--write-rc`, and `PATH` to report the first `cmake`. Only absolute values count. |
| `wefti watch` | None. |

## Parity verification and conformance harness

The `wefti` program never reads `WEFTI_ORACLE_CMAKE` and never runs upstream `cmake`. `WEFTI_VERIFY_TIMEOUT` sets the time limit that `wefti verify` passes on. The other variables below apply only to the separate `wefti-verify` program and to `wefti-harness`.

| Variable | Effect |
| --- | --- |
| `WEFTI_ORACLE_CMAKE` | Companion-only default path to a reference CMake 4.5.1 executable read by `wefti-verify` when `--oracle` is omitted, and by `wefti-harness` and measurement scripts. |
| `WEFTI_VERIFY_TIMEOUT` | Default overall wall-clock timeout in seconds for `wefti verify` (default 600, overridden by `--timeout`). |
| `WEFTI_VERIFY_NINJA` | Absolute path to an independent trusted `ninja` executable outside the source and scratch trees for `wefti-verify` dry-run checks. |
| `WEFTI_ROOT` | Repository root used by `wefti-harness` to locate test cases, baselines, and staged tools (default current directory). |
| `WEFTI_ORACLE_BIN_DIR` | Directory containing reference CMake 4.5.1 binaries for `wefti-harness` oracle runs. |

## CTest script state, measurements, and test settings

| Variable | Effect |
| --- | --- |
| `WEFTI_CTEST_SCRIPT_DEPTH` | Internal nesting counter passed to child CTest script processes (cap 32). Leave unset for normal runs. |
| `WEFTI_MEASURE_REPLAY` | Set to `1` to record executed and replayed listfiles in `CMakeFiles/wefti/replay-result.v1.json` after a native configure. It also writes `CMakeFiles/wefti/noop-result.v1.json` for the no-op fast path, `CMakeFiles/wefti/f0-result.v1.json` with the Ninja generation skip decision and its reason, and `CMakeFiles/wefti/f3-result.v1.json` for the Ninja fragment cache. |
| `WEFTI_MEASURE_PROBE_INTERVALS` | Set to `1` to log verified speculative probe timing intervals to `CMakeFiles/wefti-probe-intervals.txt`. |
| `WEFTI_MEASURE_PRELUDE`, `WEFTI_MEASURE_MEMO`, `WEFTI_PROBE_STATS` | Set to `1` to print counters for the `try_compile` setup snapshot, the host file digest memo, or probe admission decisions. |
| `WEFTI_PROBE_PURITY_LOG` | Write a log of probe purity checks to this path. A relative path resolves from the invocation directory. |
| `WEFTI_MEASURE_ENTRY`, `WEFTI_MEASURE_ARM`, `WEFTI_MEASURE_CHECKPOINT` | Interruption-test hooks that pause a numbered cache entry publication for up to 60 seconds behind an arm file and checkpoint symlink. |
| `WEFTI_FUZZ_SCALE` | Multiply random CLI integration test case count (default 1, clamped 1 to 100). |
| `WEFTI_ARCHIVE_INTEROP_CMAKE`, `WEFTI_CTEST_COMPARISON`, `WEFTI_NINJA_TEST_CMAKE`, `WEFTI_TEST_EXECUTABLE`, `WEFTI_TEST_REFERENCE_CMAKE`, `WEFTI_TEST_REFERENCE_CPACK` | Optional reference executables used only by ignored or optional Rust integration tests. |
| `WEFTI_TEST_INDEX_LOCK_BUILD`, `WEFTI_VS_TEST_OUTPUT` | Internal test paths for instrumentation index locking and Visual Studio fixture output. |

Internal unit tests also read their own variables (`WEFTI_HOST_CONFORMANCE`, `WEFTI_HIDDEN`, `WEFTI_VALUE`, `WEFTI_TEST_UNDECLARED`, `WEFTI_VAR_TEST`, `WEFTI_TEST_EPOCH`, `WEFTI_TEST_UNSET`, `WEFTI_FETCH_LOCK_MODE`, `WEFTI_PROBE_LOG`, `WEFTI_RECEIPT_TEST`, `WEFTI_SHADOW`, `WEFTI_WINPROC_TEST_HELPER`, and `WEFTI_M6_*` wrapper logs). `WEFTI_OPEN_PATH` is an internal variable that passes a file path to a child PowerShell process. Names such as `WEFTI_HERMETIC_ENV` and `WEFTI_HERMETIC_READ` are hermetic diagnostic codes, not environment variables.

# wefti environment variables

`wefti` selects its mode from `argv[0]`. Running as `wefti` enables native mode unless `WEFTI_ORACLE_MODE=1` forces compatibility mode. Running as `cmake`, `ccmake`, `ctest`, or `cpack` always selects CMake 4.5.1 compatibility mode and ignores native speed settings. When both a command-line option and an environment variable control the same setting, the command-line option wins.

## Contents

- [Configure, probe cache, and incremental replay](#configure-probe-cache-and-incremental-replay)
  - [Incremental replay](#incremental-replay)
- [Remote probe cache](#remote-probe-cache)
- [FetchContent, hermetic checks, and archive extraction](#fetchcontent-hermetic-checks-and-archive-extraction)
- [Command-line output, CPack, and data discovery](#command-line-output-cpack-and-data-discovery)
- [Parity verification and conformance harness](#parity-verification-and-conformance-harness)
- [CTest script state, measurements, and test settings](#ctest-script-state-measurements-and-test-settings)

## Configure, probe cache, and incremental replay

| Variable | Effect |
| --- | --- |
| `WEFTI_PROBE_CACHE` | Select `readwrite` (default), `readonly`, `verify`, or `off`. The values `1` and `on` map to `readwrite`, and `0` maps to `off`. In `verify` mode, each hit is compared against a fresh probe and configure uses the fresh result. |
| `WEFTI_NO_PROBE_CACHE` | Set to `1` to disable the probe cache, or `0` to keep `WEFTI_PROBE_CACHE`. |
| `WEFTI_CACHE_DIR` | Override the shared storage root for the probe cache and FetchContent. Relative paths resolve from the invocation directory, and an empty value uses the OS cache directory. |
| `WEFTI_PROBE_CACHE_DIR` | Override the probe storage root separately from `WEFTI_CACHE_DIR`. Relative paths resolve from the invocation directory. |
| `WEFTI_CACHE_MAX_SIZE` | Set the shared store size limit in bytes (default 2 GiB). The Git mirror cache has its own cap. |
| `WEFTI_PROBE_JOBS` | Request a positive integer number of concurrent probe jobs including the foreground job (`1` runs serially). Defaults to the smaller of 16 and logical CPUs, capped at logical CPUs, 32, and available memory (reserving 2 GiB for configure plus 1 GiB per job, or 1 job if RAM size is unknown). |
| `WEFTI_NO_INCREMENTAL` | Set to `1` to disable incremental configure replay. |
| `WEFTI_REPLAY_SETUP` | Set to `0` to disable incremental replay when toolchain files, configure presets, `-C` scripts, or `PreLoad.cmake` are active. By default (`0.2.0` and later), setup checkpoints allow sound replay with those inputs. |
| `WEFTI_SKIP_GENERATION` | Set to `0` to always run the full Ninja generation. By default, a native warm configure skips the generation when its inputs did not change. See [Ninja generation skip](CACHING.md#ninja-generation-skip). |
| `WEFTI_REPLAY` | Set to `0` to prevent the Ninja generation skip. |
| `WEFTI_REPLAY_EXPLAIN` | Set to `1` to print a summary on stderr at the end of an incremental configure. The summary counts the replay units that had to run live (opaque units), with the unit count and live time for each reason. |
| `WEFTI_REPLAY_SHADOW` | Set to `1` to run each replay unit live and compare its effects with the record. A difference fails the configure with an error that names the unit. Use this mode to check replay soundness. It is slower than a normal configure. |
| `WEFTI_NO_PLATFORM_QUERIES` | Set to `1` to turn off the reuse of recorded platform tool queries during a native configure. |
| `WEFTI_NO_PRELUDE_CACHE`, `WEFTI_NO_PRELUDE_REUSE` | Set either variable to `1` to turn off the in-session snapshot of the `project()` setup that `try_compile` checks share when the probe cache is off. |
| `WEFTI_INCREMENTAL_NINJA` | Set to `1` to turn on the experimental per-target Ninja fragment cache for single-configuration `Ninja` builds. It also turns off the Ninja generation skip. |
| `WEFTI_VERIFY_INCREMENTAL_GEN` | Set to `1` to turn on the Ninja fragment cache, render every target a second time, and fail when the two `build.ninja` results differ. |

An invalid probe cache mode turns the probe cache off, and an invalid job count falls back to the default, printing a warning in native mode.

### Incremental replay

Native-mode incremental replay turns off for the invocation when any of these conditions hold.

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
| `WEFTI_EXTRACT_MAX_BYTES` | Override the archive extraction output size cap in bytes (default 200x compressed size clamped between 1 GiB and 64 GiB, hard ceiling 64 GiB). |

Invalid hermetic allowlist entries print a warning and are ignored.

## Command-line output, CPack, and data discovery

| Variable | Effect |
| --- | --- |
| `WEFTI_ORACLE_MODE` | Set to `1` to force compatibility mode even when invoked as `wefti`. |
| `WEFTI_DIAGNOSTICS` | In native mode, select `cmake` or `rich`. Defaults to `rich` on a terminal stderr and `cmake` otherwise. |
| `NO_COLOR`, `CLICOLOR_FORCE` | Non-empty `NO_COLOR` disables ANSI color. `CLICOLOR_FORCE=1` forces color in rich mode and overrides `NO_COLOR`. |
| `WEFTI_NO_HINTS` | Set to `1` to suppress trailing native `find_package()` hint lines on stderr after failed lookups. |
| `WEFTI_PROFILE` | Set the native configure profile output directory (writes `flamegraph.html`, `trace.json`, `stacks.folded`, `run-*`, and `current`). |
| `WEFTI_EXEC_LOG` | Write JSON Lines invocation records (`tool` and effective `persona`) to this path. |
| `WEFTI_VENDORED_DATA_ROOT` | Override the bundled CMake 4.5.1 data root (`Modules/`, `Templates/`, `Help/`). Verified by checking `Modules/CMakeDetermineSystem.cmake`. |
| `WEFTI_CPACK_TOOL_TIMEOUT` | Optional timeout in seconds for external CPack installer tools (`pkgbuild`, `productbuild`, `makensis`, `wix`, `candle`, `light`, `binarycreator`). Unset matches CMake with no timeout. |

## Parity verification and conformance harness

The core `wefti` binary never reads `WEFTI_ORACLE_CMAKE` or executes upstream `cmake`. `WEFTI_VERIFY_TIMEOUT` sets the deadline forwarded by `wefti verify`, while the remaining variables below apply strictly to the isolated `wefti-verify` companion binary and `wefti-harness`.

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
| `WEFTI_MEASURE_REPLAY` | Set to `1` to record executed and replayed listfiles in `CMakeFiles/wefti/replay-result.v1.json` after a native configure. It also writes `CMakeFiles/wefti/f0-result.v1.json` with the Ninja generation skip decision and its reason, and `CMakeFiles/wefti/f3-result.v1.json` for the Ninja fragment cache. |
| `WEFTI_MEASURE_PROBE_INTERVALS` | Set to `1` to log verified speculative probe timing intervals to `CMakeFiles/wefti-probe-intervals.txt`. |
| `WEFTI_MEASURE_PRELUDE`, `WEFTI_MEASURE_MEMO`, `WEFTI_PROBE_STATS` | Set to `1` to print counters for the `try_compile` setup snapshot, the host file digest memo, or probe admission decisions. |
| `WEFTI_PROBE_PURITY_LOG` | Write a log of probe purity checks to this path. A relative path resolves from the invocation directory. |
| `WEFTI_MEASURE_ENTRY`, `WEFTI_MEASURE_ARM`, `WEFTI_MEASURE_CHECKPOINT` | Interruption-test hooks that pause a numbered cache entry publication for up to 60 seconds behind an arm file and checkpoint symlink. |
| `WEFTI_FUZZ_SCALE` | Multiply random CLI integration test case count (default 1, clamped 1 to 100). |
| `WEFTI_ARCHIVE_INTEROP_CMAKE`, `WEFTI_CTEST_COMPARISON`, `WEFTI_NINJA_TEST_CMAKE`, `WEFTI_TEST_EXECUTABLE`, `WEFTI_TEST_REFERENCE_CMAKE`, `WEFTI_TEST_REFERENCE_CPACK` | Optional reference executables used only by ignored or optional Rust integration tests. |
| `WEFTI_TEST_INDEX_LOCK_BUILD`, `WEFTI_VS_TEST_OUTPUT` | Internal test paths for instrumentation index locking and Visual Studio fixture output. |

Internal unit tests also read fixture-scoped variables (`WEFTI_HOST_CONFORMANCE`, `WEFTI_HIDDEN`, `WEFTI_VALUE`, `WEFTI_TEST_UNDECLARED`, `WEFTI_VAR_TEST`, `WEFTI_TEST_EPOCH`, `WEFTI_TEST_UNSET`, `WEFTI_FETCH_LOCK_MODE`, `WEFTI_PROBE_LOG`, `WEFTI_RECEIPT_TEST`, `WEFTI_SHADOW`, `WEFTI_WINPROC_TEST_HELPER`, and `WEFTI_M6_*` wrapper logs). `WEFTI_OPEN_PATH` is an internal variable that passes a file path to a child PowerShell process. Names such as `WEFTI_HERMETIC_ENV` and `WEFTI_HERMETIC_READ` are hermetic diagnostic codes, not environment variables.

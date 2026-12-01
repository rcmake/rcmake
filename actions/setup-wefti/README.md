# setup-wefti

This GitHub Action installs a [Wefti](https://github.com/wefti/wefti) release on Linux, macOS, and Windows runners. The installer checks the SHA-256 digest of the release archive.

```yaml
steps:
  - uses: actions/checkout@v6
  - uses: wefti/wefti/actions/setup-wefti@v0.3.1
  - run: cmake -S . -B build
  - run: cmake --build build --config Release
  - run: ctest --test-dir build -C Release --output-on-failure
```

## Inputs

| Input | Default | Description |
| --- | --- | --- |
| `version` | `latest` | `latest`, or an exact release such as `0.3.1` or `v0.3.1`. Use 0.3.0 or later. |
| `drop-in` | `true` | `true` also installs `cmake`, `ctest`, `cpack`, and `ccmake` as aliases for Wefti. |
| `cache` | `true` | `true` sets `WEFTI_CACHE_DIR` and `WEFTI_PROBE_CACHE=on`, and keeps the cache with `actions/cache`. |
| `cache-key-suffix` | empty | Extra text for the cache key. Use only letters, digits, `.`, `_`, and `-`, up to 128 characters. |
| `install-prefix` | empty | Installation directory. The default is `<runner.temp>/wefti`. |

## Outputs

| Output | Description |
| --- | --- |
| `version` | The installed version, for example `0.3.1`. |
| `prefix` | The installation directory. Its `bin` directory is on `PATH`. |
| `cache-hit` | `true` if the restored cache entry has the exact key. |

## Get faster configures

The probe cache keeps the results of compiler checks, so a new build tree can configure faster. With `cache: true`, the action turns it on for you by setting `WEFTI_PROBE_CACHE=on`. The name you call decides the mode, and the mode decides what else Wefti does.

| Command | Mode | Probe cache | Other speed features |
| --- | --- | --- | --- |
| `wefti` | Native | Used | Incremental replay, no-op configure, Ninja generation skip, and Ninja fragment cache |
| `cmake`, `ctest`, `cpack`, `ccmake` | CMake compatibility | Used when `WEFTI_PROBE_CACHE` is `on` | None |

A `cmake` call keeps the output and files of CMake 4.5.1 and gains only the saved probes. Configure with `wefti` to get the other speed features as well.

```yaml
  - uses: wefti/wefti/actions/setup-wefti@v0.3.1
  - run: wefti -S . -B build
  - run: cmake --build build
```

If you do not want any saved state, set `cache: "false"`.

## Cache

On Linux and macOS, the cache directory is `<runner.temp>/wefti-cache`. On Windows it is `%LOCALAPPDATA%\wefti-actions-cache`, because Wefti accepts a Windows cache directory only inside the user profile.

The cache key has the operating system, the CPU architecture, the Wefti version, and your suffix.

```text
wefti-cache-<os>-<arch>-<version>-<suffix>
```

If no entry has that key, the action restores one with the same operating system, architecture, and version.

GitHub never updates a saved cache entry. To save new results, change the suffix. For example, include a hash of your CMake files.

```yaml
  - uses: wefti/wefti/actions/setup-wefti@v0.3.1
    with:
      cache-key-suffix: ${{ hashFiles('**/CMakeLists.txt', 'cmake/**') }}
```

## Requirements

- Linux and macOS runners need `bash`, `curl`, and `python3`.
- Windows runners need PowerShell 7 (`pwsh`).
- Your workflow provides the compiler and the build tool, such as Ninja.

## Use from a mirror

You can copy `action.yml` to its own repository such as `wefti/setup-wefti`. In this repository, the action runs `scripts/install.sh` or `scripts/install.ps1` from the same checkout. A mirror does not have those files, so it downloads them from the `v0.3.1` tag of `wefti/wefti`. Update `INSTALLER_REF` in `action.yml` for each new action release.

## Licence

MIT OR Apache-2.0.

# Caching, replay, and drift detection

When you call `wefti`, repeated configures get faster and stale build trees get caught. Four features do this.

| Feature | What it saves or catches |
| --- | --- |
| Probe cache | Compiler checks that already ran |
| Incremental replay | Directories that did not change |
| Ninja generation skip | Writing build files that would not change |
| Drift checks | A compiler or toolchain that changed under your build tree |

`cmake`, `ccmake`, `ctest`, `cpack`, and `WEFTI_ORACLE_MODE=1` turn all four off and behave like CMake 4.5.1.

## Contents

- [Cache between CI jobs](#cache-between-ci-jobs)
- [Probe cache archives](#probe-cache-archives)
  - [Export](#export)
  - [Import](#import)
  - [CI recipe with `actions/cache`](#ci-recipe-with-actionscache)
- [Incremental configure replay](#incremental-configure-replay)
- [Ninja generation skip](#ninja-generation-skip)
- [Drift checks](#drift-checks)

## Cache between CI jobs

On GitHub Actions, the quickest way is [`setup-wefti`](../actions/setup-wefti/README.md). With `cache: true`, which is the default, it sets `WEFTI_CACHE_DIR` and `WEFTI_PROBE_CACHE=on` and keeps the directory with `actions/cache`. Configure with `wefti` to use it. The action arrives with version 0.3.1.

```yaml
- uses: wefti/wefti/actions/setup-wefti@v0.3.1
- run: wefti -S . -B build
```

On other CI systems, or when you want to control which job may write to the cache, use [probe cache archives](#probe-cache-archives).

## Probe cache archives

A probe is a small compiler check, such as `try_compile`, `check_include_file`, or `check_symbol_exists`. A native configure saves each result. It also records the inputs, which are the full path and SHA-256 digest of the compiler, headers, and configuration files. A later configure reuses a result only when every input still matches on that computer.

Use `wefti cache status`, `wefti cache dir`, and `wefti cache clear` to inspect or clear the cache. Use `wefti cache export` and `wefti cache import` to move results between computers or CI runners. `WEFTI_PROBE_CACHE_DIR` moves only the probe cache. `WEFTI_CACHE_DIR` moves it together with FetchContent data.

### Export

```sh
wefti cache export probes.tar.gz
```

Put `--` before a file name that starts with `-`, as in `wefti cache export -- -probes.tar.gz`. The command does seven things.

1. Reads only probe entries and the data they point to. It skips locks, temporary files, FetchContent data, and credentials.
2. Exports an entry only when its record, inputs, and data are valid now. It counts stale, invalid, incomplete, or oversized entries as skipped.
3. Applies the same size limits as import, so every exported archive can be imported.
4. Writes a gzip tar archive with fixed names, modes, owners, and timestamps. The same cache content always gives the same bytes.
5. Runs the full import check on the finished archive before it touches the destination.
6. Writes a temporary file next to the destination and renames it in one step. It refuses a destination inside the cache directory.
7. Prints the SHA-256 digest of the archive.

The archive holds compiler paths, flags, and output, so treat it like a build log from that computer. Uploading compiler output to a remote cache needs its own opt-in, `WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT=1`.

### Import

```sh
wefti cache import probes.tar.gz --sha256 <64-hex-digest>
```

Import reads a private copy of the archive, computes its SHA-256 digest, and checks the whole file before it writes anything.

- The file must be one gzip stream containing one tar stream with no trailing bytes.
- Every member must be a regular file named `manifest.json`, `entries/<64-hex-digits>`, or `blobs/<64-hex-digits>`. Links, directories, devices, extension headers, and duplicate names fail the check.
- The manifest must list only probe entries, and the archive must contain exactly those entries and their blobs.
- Every entry and blob must match its digest, record format, key, and size limit. Only a compiled check may carry a built file, and that file must be the only blob on the entry.

Import checks these size limits before it allocates memory. If any check fails, it reports the reason and changes nothing. Each entry states its decoded size in its header, so the limit applies before decompression.

| Item | Limit |
| --- | --- |
| Archive | 256 MiB |
| Decompressed tar stream | 272 MiB |
| One member | 64 MiB |
| Manifest | 16 MiB |
| All members together | 256 MiB |
| Number of members | 65,536 |
| Decoded blobs | 1 GiB |
| Decoded entries | 512 MiB |

The `--sha256` flag decides whether Wefti trusts the archive.

- **With `--sha256`.** The digest must match the archive and should come from a source you trust, such as a protected CI job. Import locks the cache, writes the data before the entries that point to it, and adds the entries to the live cache. It never overwrites a valid local entry.
- **Without `--sha256`.** A digest of the file itself would show that it is complete, not who made it. Import keeps the entries apart as untrusted candidates. They never count as cache hits, and they can only repair missing or damaged data of a matching local entry. A new runner still runs every probe.

An entry counts as unchanged when the local entry matches and all of its data checks out, and as recovered when the archive replaced missing or damaged data. Importing the same archive twice is safe. If a write fails halfway, the finished entries stay, and a second import completes the rest. Wefti removes unused candidates after 7 days, removes candidates first when the cache grows past `WEFTI_CACHE_MAX_SIZE`, and removes them at once on `wefti cache clear`.

An imported entry hits only when the computer has the same compiler bytes at the same path. After a compiler upgrade or a path change, Wefti runs the check again.

### CI recipe with `actions/cache`

In this workflow, a job on a protected `main` push exports the probes. It passes the digest to later jobs of the same run as a workflow artifact.

```yaml
on:
  push:
    branches: [main]

env:
  WEFTI_PROBE_CACHE_DIR: ${{ github.workspace }}/.wefti-probes

jobs:
  produce:
    runs-on: ubuntu-24.04
    outputs:
      key: ${{ steps.key.outputs.key }}
    steps:
      - uses: actions/checkout@v4
      - name: Cache key
        id: key
        run: |
          compiler=$(cc --version | head -n 1 | sha256sum | cut -c1-16)
          echo "key=wefti-probes-v1-${{ runner.os }}-${{ runner.arch }}-$compiler-${{ hashFiles('CMakeLists.txt', 'cmake/**') }}" >> "$GITHUB_OUTPUT"
      - run: wefti -S . -B build -G Ninja
      - name: Export probes
        run: |
          wefti cache export probes.tar.gz
          sha256sum probes.tar.gz | cut -d ' ' -f 1 > probes.sha256
      - uses: actions/upload-artifact@v4
        with:
          name: probes-digest
          path: probes.sha256
      - uses: actions/cache/save@v4
        with:
          path: probes.tar.gz
          key: ${{ steps.key.outputs.key }}-${{ github.run_id }}

  consume:
    needs: produce
    runs-on: ubuntu-24.04
    strategy:
      matrix:
        shard: [1, 2, 3]
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          name: probes-digest
      - uses: actions/cache/restore@v4
        with:
          path: probes.tar.gz
          key: ${{ needs.produce.outputs.key }}-${{ github.run_id }}
      - name: Import probes
        if: hashFiles('probes.tar.gz') != ''
        run: wefti cache import probes.tar.gz --sha256 "$(cat probes.sha256)"
      - run: wefti -S . -B build -G Ninja
```

Always read the digest from the artifact of the producer job, never from the cache. Then a cache writer cannot change both the archive and the digest. A pull request job that restores a `main` archive should leave out `--sha256` or skip the import. On a cold run, configure runs the probes and fills the export. On a matching runner, imported probes hit directly. After a compiler update, the cache key and the compiler digest both change, so Wefti runs the probes again.

## Incremental configure replay

When you edit a file and configure a native build tree again, Wefti runs the directories that changed and replays the rest from `CMakeFiles/wefti/configure.v1.bin`. It replays a part only when everything that part started with is the same. That means the same Wefti binary, policy and diagnostic state, options, generator, toolchain, and recorded inputs. Replay then applies the recorded variable, cache, and property changes in their original order.

Replay also works with toolchain files (including `vcpkg`), configure presets, `-C` scripts, and `PreLoad.cmake`. These setup files run for real on every configure. After each one finishes, Wefti takes a fingerprint of what it left behind (cache entries, variables, environment reads, and commands that a script replaced) and compares it with the last configure. If a fingerprint differs, Wefti replays nothing more in that configure. Earlier replays stay valid. A replayed part is also thrown out if `if(COMMAND ...)` sees a command that a script replaced.

Set `WEFTI_REPLAY_SETUP=0` to turn replay off when setup files are present, or `WEFTI_NO_INCREMENTAL=1` to turn it off everywhere. See [ENV_VARS.md](ENV_VARS.md#incremental-replay) for every condition that turns replay off.

Two variables help you look inside. `WEFTI_REPLAY_EXPLAIN=1` prints how many parts ran for real, with the time for each reason. `WEFTI_REPLAY_SHADOW=1` runs every part for real, compares it with the record, and fails the configure if they differ.

## Ninja generation skip

After a warm configure, Wefti can skip the `Ninja` or `Ninja Multi-Config` generation step when nothing that the generation reads has changed. A full generation that completes writes `CMakeFiles/wefti/generation.v1.bin`. This file records digests of the configure state, the Ninja rerun inputs, and a stamp for each file, directory listing, and environment variable that the generation read. It also records the text that the generation printed.

A later configure skips the generation only when all digests and all stamps match. It then prints the recorded text again and refreshes the manifest times, so the Ninja rerun rule stays correct. Any difference runs the full generation. A failed generation leaves no record.

The skip first occurs on the third configure of a new build tree. The first configure lists the compiler detection modules as rerun inputs, so the second configure always runs the full generation.

Any of these prevents the skip for one configure. They are `--fresh`, `--graphviz`, `WEFTI_SKIP_GENERATION=0`, `WEFTI_REPLAY=0`, a configure without incremental replay, and a failed replay shadow check. Compatibility mode, `WEFTI_ORACLE_MODE=1`, instrumentation queries, `WEFTI_INCREMENTAL_NINJA=1`, and `WEFTI_VERIFY_INCREMENTAL_GEN=1` turn the skip off completely. Set `WEFTI_MEASURE_REPLAY=1` to write the decision and its reason to `CMakeFiles/wefti/f0-result.v1.json`.

## Drift checks

`CMakeCache.txt` and `CMakeFiles/<version>/CMake<LANG>Compiler.cmake` remember what the first configure learned about your compiler. If the compiler, toolchain file, launcher, or prefix path changes later, the next configure can reuse the old facts without saying anything. This is drift, and Wefti warns you about it.

Every native configure that finishes generation writes a receipt at `CMakeFiles/wefti/toolchain-inputs-v1.json`. The receipt records three things.

- `CMAKE_TOOLCHAIN_FILE`, with its cache value, resolved file, and SHA-256 digest.
- The `CMAKE_PREFIX_PATH` entries from the cache and the environment, in order. Unset and empty are recorded differently.
- For each language, the compiler cache value, resolved program, SHA-256 digest, launcher, ID, and version.

Later native configures compare the current values with the receipt and print one warning for each change, with the command that fixes it. The receipt updates only on a fresh configure or when `enable_language()` identifies a compiler again. So if you replace a compiler in place, the warning stays until you configure fresh. A failed configure, `-N`, or an unfinished generation leaves the receipt as it was. If a cache cleanup removed it before a failed run, Wefti puts it back.

Large compilers are not hashed again on every configure. Wefti saves their digests in `CMakeFiles/wefti/drift-digests-v1.json` and reuses one only while the file is unchanged.

You can check for drift at any time. This runs no compiler and no project script.

```sh
wefti doctor -B build
```

`wefti doctor -B <dir>` reads `CMakeCache.txt`, the receipt, and the tool files they name. It never changes the cache.

| Exit code | Meaning |
| --- | --- |
| 0 | No drift and no missing tool file. A tree with no receipt yet also passes if its tool files exist. |
| 1 | A missing build directory, an invalid receipt, a missing tool file, or drift |
| 2 | Invalid arguments |

To fix drift, run `wefti --fresh -S "<source>" -B "<build>"` with your `-D` flags again, or configure a new build directory.

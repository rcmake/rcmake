# Caching, replay, and drift detection

When you call `wefti`, repeated configures get faster and stale build trees get caught. Six features do this.

| Feature | What it saves or catches |
| --- | --- |
| Probe cache | Compiler checks that already ran |
| Incremental replay | Directories that did not change |
| No-op configure | Evaluating a project that did not change at all |
| Ninja generation skip | Writing build files that would not change |
| Ninja fragment cache | Rendering targets that did not change |
| Drift checks | A compiler or toolchain that changed under your build tree |

`cmake`, `ccmake`, `ctest`, `cpack`, and `WEFTI_ORACLE_MODE=1` turn all of them off and behave like CMake 4.5.1. The one exception is the probe cache. When you call `cmake` and set `WEFTI_PROBE_CACHE=on`, `readwrite`, `readonly`, or `verify`, it uses the probe cache and nothing else. `WEFTI_ORACLE_MODE=1` always wins over that setting.

## Contents

- [Cache between CI jobs](#cache-between-ci-jobs)
- [Probe cache archives](#probe-cache-archives)
  - [Export](#export)
  - [Import](#import)
  - [CI recipe with `actions/cache`](#ci-recipe-with-actionscache)
- [Incremental configure replay](#incremental-configure-replay)
- [No-op configure](#no-op-configure)
- [Ninja generation skip](#ninja-generation-skip)
- [Ninja fragment cache](#ninja-fragment-cache)
- [Why a configure ran](#why-a-configure-ran)
- [Drift checks](#drift-checks)

## Cache between CI jobs

On GitHub Actions, use the setup action to install Wefti and enable GitHub Actions Cache v2 for later steps. [Setup Wefti](../actions/setup-wefti/README.md)

```yaml
- uses: wefti/setup-wefti@v1
- run: wefti -S . -B build
```

Wefti can send `try_compile` probes and `ConfigureV1` facts to a remote cache. These facts include compiler identification results, stamped platform queries, and toolchain evidence. Wefti keeps environment snapshots and process receipts in the local store. It keeps `noop.v1.bin`, `generation.v1.bin`, `target-cache.v1.bin`, and the replay journal in the local build tree.

| Backend | Configuration | Default transport |
| --- | --- | --- |
| HTTP | Set `WEFTI_CACHE_REMOTE` to an HTTPS endpoint. Set `WEFTI_CACHE_REMOTE_AUTH=bearer` to send `WEFTI_CACHE_REMOTE_TOKEN`. | `objects` |
| S3 | Set the HTTPS endpoint, `WEFTI_CACHE_REMOTE_AUTH=s3`, and `AWS_REGION`. Provide AWS credentials to the runner. | `objects` |
| GitHub Actions Cache v2 | The setup action supplies the runner credentials. Set `WEFTI_CACHE_GHA=off` to disable detection. | `pack` |

Object transport reads and writes individual entries and blobs. Pack transport transfers one bounded archive. Set `WEFTI_CACHE_REMOTE_MODE=pack` to use packs automatically with HTTP or S3. A configure in pack mode with a writable local store restores one pack before it evaluates the project. It saves a pack only after a successful configure writes new entries. The `pull` and `push` commands always use packs.

Set `WEFTI_CACHE_REMOTE_TRUST` to select the evidence needed for a remote hit.

| Level | Requirement |
| --- | --- |
| `pinned` | Require an identical trusted local entry. This is the default for HTTP and S3. |
| `scoped` | Use the repository and ref scope of GitHub Actions Cache v2. This is the default for GitHub Actions. |
| `signed` | Require a valid HMAC-SHA256 tag for the entry and its trace. Readers and writers share `WEFTI_CACHE_REMOTE_KEY`. If the key is absent, use `pinned`. |

Every level runs `verify_trace` against the local inputs before Wefti uses a remote entry. The compiler, files, and other stamped inputs must still match. Each consumer also checks the inputs that its trace does not cover, such as live platform state.

HTTP and S3 uploads require `WEFTI_CACHE_REMOTE_WRITE=1` and `WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT=1`. GitHub Actions writes are enabled by default on branch builds. A `pull_request` workflow can opt in with `WEFTI_CACHE_REMOTE_WRITE=1`. Its writes stay on its merge ref. Wefti disables writes on `pull_request_target`, on `workflow_run`, and when `WEFTI_CACHE_REMOTE_WRITE=0`. The setup action also disables the GitHub Actions backend on these two events. Set `WEFTI_CACHE_REMOTE_EXPORT_CAPTURED_OUTPUT=0` to prevent uploads on any backend. Set either `WEFTI_OFFLINE=1` or `WEFTI_FETCH_OFFLINE=1` to disable all remote access. CMake compatibility mode requires an explicit `WEFTI_PROBE_CACHE` opt-in. Oracle mode disables remote use during configure.

| Command | Result |
| --- | --- |
| `wefti cache status` | Show the backend, trust policy, transport, write access, and the last recorded transfers or object lookups. |
| `wefti cache remote` | Show the remote configuration and test the connection with one authenticated request. |
| `wefti cache pull` | Restore a pack. Report the verified and skipped entries. |
| `wefti cache push` | Save eligible entries from the local cache. Report the uploaded bytes and key. |

Use [probe cache archives](#probe-cache-archives) if you need to transfer results through a separate artifact store.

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

## No-op configure

When you configure an unchanged native build tree again, Wefti can skip the evaluation of every listfile. A configure that succeeds writes `CMakeFiles/wefti/noop.v1.bin`. This record holds a key and a stamp for each file that the configure read. The key covers the Wefti build, the options, the working directory, the system, and the cache and variables that the configure started with. The next configure checks the record before it reads any listfile.

A listfile stamp holds the file metadata and a digest of the content. If the metadata matches, the file is a hit, unless it changed within 2 seconds of the record time. Otherwise Wefti reads the file again. If the content differs, Wefti compares a digest of the tokens, which are the command names, their line numbers, and their arguments. So an edit of a comment or of white space that keeps every line number still counts as a hit. Wefti also checks each file that the configure wrote.

On a hit, Wefti writes the recorded files again, checks the record of the Ninja generation, prints the recorded text, and finishes. Any miss runs the normal configure.

Wefti writes the record only when the cache after the configure equals the cache before it. A configure of a new build tree changes the cache, so it writes no record, and the hit comes on a later configure. The fast path works for `Ninja` and `Ninja Multi-Config`. It is off for `--fresh`, `-N`, `--graphviz`, `--debugger`, `--trace*`, and `--profile`, whenever incremental replay is off, and in compatibility mode. Set `WEFTI_NOOP=0` to turn it off. `WEFTI_MEASURE_REPLAY=1` writes the result to `CMakeFiles/wefti/noop-result.v1.json`.

## Ninja generation skip

After a warm configure, Wefti can skip the `Ninja` or `Ninja Multi-Config` generation step when nothing that the generation reads has changed. A full generation that completes writes `CMakeFiles/wefti/generation.v1.bin`. This file records five digests (`build`, `rerun`, `generator`, `cache`, and `filegen`) and a stamp for each file, directory listing, and environment variable that the generation read. It also records the text that the generation printed. The `rerun` digest covers the list of listfiles, which only the Ninja rerun rule and the File API `cmakeFiles` reply use.

A later configure skips the generation only when all digests and all stamps match. It then prints the recorded text again and refreshes the manifest times, so the Ninja rerun rule stays correct. Any difference runs the full generation. A failed generation leaves no record.

If only the `rerun` digest differs, a single-configuration `Ninja` build tree with an unchanged `filegen` digest and no File API query can take a smaller step. Wefti then rewrites only the inputs of the rerun edge in `build.ninja` and leaves every other generated file as it was. `WEFTI_MEASURE_REPLAY=1` reports this case as `rerun-only`.

The skip first occurs on the third configure of a new build tree. The first configure lists the compiler detection modules as rerun inputs, so the second configure always runs the full generation.

Any of these prevents the skip for one configure. They are `--fresh`, `--graphviz`, `WEFTI_SKIP_GENERATION=0`, `WEFTI_REPLAY=0`, a configure without incremental replay, and a failed replay shadow check. Compatibility mode, `WEFTI_ORACLE_MODE=1`, instrumentation queries, and `WEFTI_VERIFY_INCREMENTAL_GEN=1` turn the skip off completely. Set `WEFTI_MEASURE_REPLAY=1` to write the decision and its reason to `CMakeFiles/wefti/f0-result.v1.json`.

## Ninja fragment cache

When the generation skip does not apply, Wefti can still reuse the `build.ninja` text of each target that did not change. The file `CMakeFiles/wefti/target-cache.v1.bin` holds the rendered text of each target with a key. A configure renders only the targets whose key changed. A missing or damaged cache file only means a full render.

The cache is off by default. Set `WEFTI_INCREMENTAL_NINJA=1` to enable it for a native configure of a single-configuration `Ninja` build. The cache works with the generation skip. Set `WEFTI_VERIFY_INCREMENTAL_GEN=1` to enable the cache and compare its output with a full render. Generation fails if the outputs differ. `WEFTI_INCREMENTAL_NINJA=0` overrides verification. `WEFTI_MEASURE_REPLAY=1` writes the number of reused and rebuilt targets to `CMakeFiles/wefti/f3-result.v1.json`. Compatibility mode, `WEFTI_ORACLE_MODE=1`, `WEFTI_NO_INCREMENTAL=1`, and `Ninja Multi-Config` disable the cache.

## Why a configure ran

Each native configure that finishes generation writes a receipt at `CMakeFiles/wefti/why.v1.json` and moves the receipt of the configure before it to `why.prev.v1.json`. A receipt records how the configure got its result and what it started from.

| Field | Content |
| --- | --- |
| `mode` | `noop`, `incremental`, or `full` |
| `f0Decision` | `noop`, `skip`, `rerun-only`, `filegen-only`, or `full` |
| `listfiles`, `listfileDigests` | The listfiles that the configure read, each with its length and modification time, or `missing` |
| `cacheDigest`, `cacheEntries` | One digest of the cache and a short digest for each cache entry. The receipt never holds a cache value. |
| `envVars`, `envDigest` | The values of `CC`, `CXX`, `CFLAGS`, `CXXFLAGS`, `CPPFLAGS`, `LDFLAGS`, `CMAKE_TOOLCHAIN_FILE`, `CMAKE_PREFIX_PATH`, `CMAKE_GENERATOR`, `CMAKE_BUILD_TYPE`, and `CMAKE_MAKE_PROGRAM`, and one digest of them |
| `argv` | The command line |

Run `wefti explain --why-rebuilt -B build` to compare the two receipts and see what changed between the last two configures. A write error leaves no receipt and never fails the configure, and compatibility mode writes none.

Run `wefti watch` to configure again each time a CMake input file changes. It reads the `listfiles` of the receipt to know which files to watch.

```sh
wefti watch -B build --build
```

The command checks the files every 300 ms, waits 200 ms for a save to settle, and runs the configure, and with `--build` or `--test` the build and `ctest`. It keeps watching after a failed configure. It never watches `CMakeCache.txt` or the build directory. Press Ctrl-C to stop. The [tooling guide](TOOLING.md#configure-again-on-every-save-with-wefti-watch) lists every option.

## Drift checks

`CMakeCache.txt` and `CMakeFiles/<version>/CMake<LANG>Compiler.cmake` remember what the first configure learned about your compiler. If the compiler, toolchain file, launcher, or prefix path changes later, the next configure can reuse the old facts without saying anything. This is drift, and Wefti warns you about it.

Every native configure that finishes generation writes a receipt at `CMakeFiles/wefti/toolchain-inputs-v1.json`. The receipt records three things.

- `CMAKE_TOOLCHAIN_FILE`, with its cache value, resolved file, and SHA-256 digest.
- The `CMAKE_PREFIX_PATH` entries from the cache and the environment, in order. Unset and empty are recorded differently.
- For each language, the compiler cache value, resolved program, SHA-256 digest, launcher, ID, and version.

Later native configures compare the current values with the receipt and print one warning for each change, with the command that fixes it. The receipt updates only on a fresh configure or when `enable_language()` identifies a compiler again. So if you replace a compiler in place, the warning stays until you configure fresh. A failed configure, `-N`, or an unfinished generation leaves the receipt as it was. If a cache cleanup removed it before a failed run, Wefti puts it back.

Large compilers are not hashed again on every configure. Wefti saves their digests in `CMakeFiles/wefti/drift-digests-v1.json`. It reuses a digest only while the length, modification time, change time, device, and inode of the file all stay the same, and it saves one only after the file has been stable for 2 seconds.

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

# Setup Wefti

This action installs Wefti on Linux, macOS, and Windows. It verifies the release archive against a SHA-256 checksum.

```yaml
- uses: wefti/setup-wefti@v1
```

The same action is available at `wefti/wefti/actions/setup-wefti` in the Wefti repository. Run `wefti -S . -B build` after setup. Your workflow supplies the compiler and build tool.

| Input | Default | Effect |
| --- | --- | --- |
| `version` | `latest` | Install the latest release or an exact version, such as `v0.4.0`. |
| `sha256` | empty | Use this checksum for the runner's archive. If empty, use the published checksum. |
| `cache` | `true` | Enable the local probe cache and GitHub Actions Cache v2 for later steps. |
| `cache-trust` | `scoped` | Use `scoped`, `pinned`, or `signed`. Signed mode uses `WEFTI_CACHE_REMOTE_KEY` from the configure step. |
| `cache-write` | `auto` | Allow writes on branch builds by default. Set `false` for read-only access or `true` to allow a `pull_request` run to save to its merge ref. |
| `drop-in` | `true` | Install the `cmake`, `ctest`, `cpack`, and `ccmake` aliases. |
| `install-prefix` | empty | Use a custom installation directory. The default is under the runner tool cache. |
| `cache-key-suffix` | empty | Select a separate cache scope. Use at most 128 letters, digits, periods, underscores, or hyphens. |

The action reports `version` and `prefix`. Wefti restores packs during configure. Use `wefti cache status` after configure to see the result. The legacy `cache-hit` output is always `false`.

Fork pull requests can restore packs that GitHub permits their merge ref to read. The action disables GitHub Actions Cache and withholds its credentials from later steps on `pull_request_target` and `workflow_run`. Keep secrets out of compiler output. Set `cache: "false"` to withhold the cache token on other events.

MIT OR Apache-2.0.

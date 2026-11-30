<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Packaging

This directory holds the generated package manager manifests for **wefti**. [`scripts/generate-manifests.py`](../scripts/generate-manifests.py) makes them from a release version and `SHA256SUMS.txt` (ADR-052). The Nix flake is [`flake.nix`](../flake.nix).

## Release targets

From version 0.3.0, each release has six archives.

| System | Target | Archive |
| --- | --- | --- |
| macOS Apple Silicon | `aarch64-apple-darwin` | `.tar.gz` |
| macOS Intel | `x86_64-apple-darwin` | `.tar.gz` |
| Linux x86_64 | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| Windows x64 | `x86_64-pc-windows-msvc` | `.zip` |
| Windows ARM64 | `aarch64-pc-windows-msvc` | `.zip` |

Releases up to 0.2.2 have no `x86_64-apple-darwin` archive and no `aarch64-pc-windows-msvc` archive. Thus the manifests for those releases do not include these two targets.

The release workflow builds the Intel macOS archive on an Apple Silicon runner. It checks the archive layout, but it does not run the Intel executables.

## Commands on `PATH`

Homebrew, Scoop, WinGet, and Nix add only these commands to `PATH` by default:

- `wefti`
- `wefti-lsp`
- `wefti-verify`

The compatibility commands `cmake`, `ctest`, `cpack`, and `ccmake` stay in a private directory of the package. Thus the package does not conflict with an installed CMake. To replace CMake, add that private directory to the start of `PATH`.

Each package keeps the executables and the bundled CMake 4.5.1 data together. wefti finds the data relative to its executable.

| Manager | Generated files | Targets |
| --- | --- | --- |
| Homebrew | `homebrew/wefti.rb` | macOS and Linux |
| Scoop | `scoop/wefti.json` | Windows x64 and ARM64 |
| WinGet | `winget/Wefti.Wefti.yaml`, `winget/Wefti.Wefti.installer.yaml`, `winget/Wefti.Wefti.locale.en-US.yaml` | Windows x64 and ARM64 |

## Install

### Homebrew

```sh
brew install wefti/tap/wefti
```

### Scoop

```powershell
scoop bucket add wefti https://github.com/wefti/scoop-bucket
scoop install wefti/wefti
```

### WinGet

Use this command after `microsoft/winget-pkgs` accepts the package:

```powershell
winget install Wefti.Wefti
```

### Nix

The flake supports `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`. It builds wefti from source.

```sh
nix profile install github:wefti/wefti                  # wefti commands only
nix profile install github:wefti/wefti#wefti-dropin     # also cmake, ctest, cpack, ccmake
nix develop github:wefti/wefti                          # development shell
```

The default package keeps the compatibility commands in `libexec/wefti/bin`.

Nixpkgs 26.11 removed `x86_64-darwin`. For that system only, the flake reads the `nixpkgs-26.05-darwin` branch.

### cargo-binstall

wefti is not on crates.io, so give the repository URL:

```sh
cargo binstall --git https://github.com/wefti/wefti wefti-cli
```

**Limit:** `cargo-binstall` installs only the `wefti` executable. It does not install the bundled CMake data, so `wefti` cannot configure a project. Use one of the other methods for a complete installation. As an alternative, extract a release archive and set `WEFTI_VENDORED_DATA_ROOT` to its `share/cmake-4.5` directory.

The settings are in `[package.metadata.binstall]` in [`crates/wefti-cli/Cargo.toml`](../crates/wefti-cli/Cargo.toml).

## Generate and check the manifests

Do not edit the generated files manually. After a release makes `SHA256SUMS.txt`, generate the manifests:

```sh
python3 scripts/generate-manifests.py \
  --version <version> \
  --checksums dist/SHA256SUMS.txt \
  --out-dir packaging
```

Add `--check` to compare the committed files with the generator output. This option writes no files.

The generator applies these rules:

- Version 0.3.0 and later must have the checksums of all six archives.
- An earlier version must have the checksums of the four original archives. The generator also includes a new target if its checksum exists.

Check the syntax of the generated files:

```sh
ruby -c packaging/homebrew/wefti.rb
python3 -m json.tool packaging/scoop/wefti.json >/dev/null
ruby -ryaml -e 'ARGV.each { |f| YAML.safe_load_file(f) }' packaging/winget/*.yaml
```

## Publish a release

For a version tag, the `publish-manifests` job of [`release.yml`](../.github/workflows/release.yml) runs after the GitHub Release. It does not run for a prerelease tag such as `v0.3.0-rc.1`. If a secret does not exist, the job writes a notice and succeeds.

| Secret | Result | Token permissions |
| --- | --- | --- |
| `TAP_DEPLOY_TOKEN` | Pushes `Formula/wefti.rb` to `wefti/homebrew-tap` and `bucket/wefti.json` to `wefti/scoop-bucket`. | Contents read and write on both repositories |
| `WINGET_TOKEN` | Opens or updates a pull request on `microsoft/winget-pkgs` from a fork of the token owner. | Classic token with the `public_repo` scope |

Create the two repositories before the first release:

```sh
gh repo create wefti/homebrew-tap --public --add-readme --description "Homebrew tap for wefti"
gh repo create wefti/scoop-bucket --public --add-readme --description "Scoop bucket for wefti"
```

The owner of `WINGET_TOKEN` must accept the Microsoft Contributor License Agreement on the first pull request.

### Publish manually

1. Download the `manifests` artifact of the release workflow.
2. Copy `homebrew/wefti.rb` to `Formula/wefti.rb` in `wefti/homebrew-tap`.
3. Copy `scoop/wefti.json` to `bucket/wefti.json` in `wefti/scoop-bucket`.
4. Copy the three WinGet files to `manifests/w/Wefti/Wefti/<version>/` in a fork of `microsoft/winget-pkgs`.
5. On Windows, run `winget validate --manifest <directory>`.
6. Open a pull request on `microsoft/winget-pkgs`.

Check the Homebrew formula on macOS or Linux:

```sh
brew audit --strict --formula Formula/wefti.rb
brew install --build-from-source ./Formula/wefti.rb
brew test wefti
```

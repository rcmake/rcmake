<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Packaging

Here you can find how to install Wefti with a package manager and how to publish a release.

## Install

The install script picks the right archive for your computer and checks its digest. On Linux or macOS, run this.

```sh
curl -fsSL https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.sh | bash
```

On Windows, run this in PowerShell.

```powershell
irm https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.ps1 | iex
```

Or use a package manager.

| Method | Command |
| --- | --- |
| Homebrew | `brew install wefti/tap/wefti` |
| Scoop | `scoop bucket add wefti https://github.com/wefti/scoop-bucket`, then `scoop install wefti/wefti` |
| WinGet | `winget install Wefti.Wefti` |
| Nix | `nix profile install github:wefti/wefti` |
| `cargo-binstall` | `cargo binstall --git https://github.com/wefti/wefti wefti-cli` |

The `winget` command works after `microsoft/winget-pkgs` accepts the package. In CI on GitHub, use the [`setup-wefti`](../actions/setup-wefti/README.md) action.

### Nix

The flake ([`flake.nix`](../flake.nix)) builds Wefti from source for `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`.

```sh
nix profile install github:wefti/wefti                  # wefti commands only
nix profile install github:wefti/wefti#wefti-dropin     # also cmake, ctest, cpack, ccmake
nix develop github:wefti/wefti                          # development shell
```

The default package keeps the CMake commands in `libexec/wefti/bin`. Nixpkgs 26.11 removed `x86_64-darwin`, so for that system only, the flake reads the `nixpkgs-26.05-darwin` branch.

### cargo-binstall

Wefti is not on crates.io, so the command takes the repository URL.

```sh
cargo binstall --git https://github.com/wefti/wefti wefti-cli
```

This installs only the `wefti` program, without the bundled CMake data. To configure projects, extract a release archive and set `WEFTI_VENDORED_DATA_ROOT` to its `share/cmake-4.5` directory. The other install methods include the data. The settings are in `[package.metadata.binstall]` in [`crates/wefti-cli/Cargo.toml`](../crates/wefti-cli/Cargo.toml).

### Python wheels

Wefti is not on PyPI yet. [`scripts/build-wheels.py`](../scripts/build-wheels.py) turns release archives into two wheels for each platform.

| Wheel | Commands it installs |
| --- | --- |
| `wefti` | `wefti` and `wefti-lsp`, with the bundled CMake data |
| `wefti-cmake` | `cmake`, `ctest`, `cpack`, and `ccmake`, which run the same version of `wefti` |

Put the release archives and `SHA256SUMS.txt` in `dist/`, then build and install the wheel.

```sh
python3 scripts/build-wheels.py --dist dist --out-dir dist/wheels
pip install --find-links dist/wheels wefti
```

Install `wefti-cmake` only where `cmake` should run Wefti.

## Commands on `PATH`

Homebrew, Scoop, WinGet, and Nix add only `wefti`, `wefti-lsp`, and `wefti-verify` to `PATH`. The `cmake`, `ctest`, `cpack`, and `ccmake` commands stay in a private directory of the package, so the package does not clash with your CMake. To replace CMake, put that directory at the start of `PATH`.

Each package keeps the programs and the CMake 4.5.1 data together, and Wefti finds the data next to its program.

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

Releases up to 0.2.2 have no `x86_64-apple-darwin` or `aarch64-pc-windows-msvc` archive, so their manifests leave out these two targets.

The release workflow builds the Intel macOS archive on an Apple Silicon runner. It checks the archive layout, but it does not run the Intel executables.

## Generate and check the manifests

[`scripts/generate-manifests.py`](../scripts/generate-manifests.py) writes the package manager files from a release version and its `SHA256SUMS.txt` (ADR-052).

| Manager | Generated files | Targets |
| --- | --- | --- |
| Homebrew | `homebrew/wefti.rb` | macOS and Linux |
| Scoop | `scoop/wefti.json` | Windows x64 and ARM64 |
| WinGet | `winget/Wefti.Wefti.yaml`, `winget/Wefti.Wefti.installer.yaml`, `winget/Wefti.Wefti.locale.en-US.yaml` | Windows x64 and ARM64 |

Do not edit these files by hand. After a release has its `SHA256SUMS.txt`, run the script.

```sh
python3 scripts/generate-manifests.py \
  --version <version> \
  --checksums dist/SHA256SUMS.txt \
  --out-dir packaging
```

Add `--check` to compare the committed files with what the script would write. It changes no file.

Version 0.3.0 and later need the checksums of all six archives. An earlier version needs the four original ones, and the script also includes a new target if its checksum exists.

Check the syntax of the generated files.

```sh
ruby -c packaging/homebrew/wefti.rb
python3 -m json.tool packaging/scoop/wefti.json >/dev/null
ruby -ryaml -e 'ARGV.each { |f| YAML.safe_load_file(f) }' packaging/winget/*.yaml
```

## Publish a release

When you push a version tag, the `publish-manifests` job of [`release.yml`](../.github/workflows/release.yml) runs after the GitHub Release. It skips prerelease tags such as `v0.3.0-rc.1`. If a secret is missing, the job writes a notice and still succeeds.

| Secret | Result | Token permissions |
| --- | --- | --- |
| `TAP_DEPLOY_TOKEN` | Pushes `Formula/wefti.rb` to `wefti/homebrew-tap` and `bucket/wefti.json` to `wefti/scoop-bucket`. | Contents read and write on both repositories |
| `WINGET_TOKEN` | Opens or updates a pull request on `microsoft/winget-pkgs` from a fork of the token owner. | Classic token with the `public_repo` scope |

Create the two repositories before the first release.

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

Check the Homebrew formula on macOS or Linux.

```sh
brew audit --strict --formula Formula/wefti.rb
brew install --build-from-source ./Formula/wefti.rb
brew test wefti
```

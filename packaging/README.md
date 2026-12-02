<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Packaging

Here you can find how to install Wefti with a package manager and how to publish a release.

## Install

The install script picks the right archive for your computer and checks its digest. On Linux or macOS, run this.

```sh
curl -fsSL https://wefti.github.io/wefti/install.sh | bash
```

On Windows, run this in PowerShell.

```powershell
irm https://wefti.github.io/wefti/install.ps1 | iex
```

The Pages workflow copies `scripts/install.sh` and `scripts/install.ps1` from the `main` branch to the site, so the short URLs serve the current scripts. The long `raw.githubusercontent.com` URLs of earlier releases still work.

Or use a package manager, a Python package, or a container image.

| Method | Command |
| --- | --- |
| Homebrew | `brew install wefti/tap/wefti` |
| Scoop | `scoop bucket add wefti https://github.com/wefti/scoop-bucket`, then `scoop install wefti/wefti` |
| WinGet | `winget install Wefti.Wefti` |
| Nix | `nix profile install github:wefti/wefti` |
| `cargo-binstall` | `cargo binstall --git https://github.com/wefti/wefti wefti-cli` |
| PyPI (from 0.3.1) | `pip install wefti`, and `pip install wefti-cmake` where `cmake` should run Wefti |
| Container (from 0.3.1) | `docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest -S . -B build` |

The `winget` command works after `microsoft/winget-pkgs` accepts the package. In CI on GitHub, use the [`setup-wefti`](../actions/setup-wefti/README.md) action. In a pre-commit setup, use the hooks of `.pre-commit-hooks.yaml`, which the [editor guide](../editors/README.md#pre-commit) explains.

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

From version 0.3.1, the release workflow publishes two wheels for each platform to PyPI. The `publish-pypi` job uploads `wefti`, and the `publish-pypi-cmake` job uploads `wefti-cmake` after it. Both jobs use trusted publishing and run only for stable version tags. [`scripts/build-wheels.py`](../scripts/build-wheels.py) builds the same wheels from release archives, so you can make them yourself. It repacks the archives and checks each one against `SHA256SUMS.txt`, and it needs no build backend.

| Wheel | Commands it installs |
| --- | --- |
| `wefti` | `wefti` and `wefti-lsp`, with the bundled CMake data |
| `wefti-cmake` | `cmake`, `ctest`, `cpack`, and `ccmake`, which run the same version of `wefti` |

Put the release archives and `SHA256SUMS.txt` in `dist/`, then build and install the wheel.

```sh
python3 scripts/build-wheels.py --dist dist --out-dir dist/wheels
pip install --find-links dist/wheels wefti
```

Install `wefti-cmake` only where `cmake` should run Wefti. A Python project that builds with `scikit-build-core` then runs Wefti in compatibility mode, because that build backend calls the `cmake` command. The `wefti-cmake` wheel never uses the PyPI name `cmake`, so it cannot replace the CMake wheel by accident.

### Container image

From version 0.3.1, the `publish-ghcr` job of the release workflow pushes a multi-platform image for `linux/amd64` and `linux/arm64`. The image can configure and build a C or C++ project with Ninja.

```sh
docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest -S /work -B /work/build -G Ninja
docker run --rm -v "$PWD":/work ghcr.io/wefti/wefti:latest --build /work/build
```

The image has the tags `latest` and the release version, for example `0.3.1`. It uses `debian:trixie-slim` as its base, because the release binaries need a newer C library than Debian 12 provides. It adds Ninja, GCC, G++, and CA certificates. Its entry point is `wefti`, its working directory is `/work`, and the CMake data lives in `/usr/local/share/cmake-4.5`. The `cmake`, `ctest`, `cpack`, and `ccmake` names are in `/usr/local/bin`, so call them with `--entrypoint`.

The container runs as root by default, so root owns the files that it writes in `/work`. On Linux, add `--user "$(id -u):$(id -g)"` after `--rm` to keep your own user as the owner.

Before it pushes, the job runs `--version`, a `cmake -P` script, and a Ninja configure and build of a small C and C++ project on each platform. It skips prerelease tags. The [`Dockerfile`](Dockerfile) is in this directory.

### Update an installed copy

Run `wefti self-update` to update an install that came from the install script or from an archive. The command finds the release in `SHA256SUMS.txt`, downloads the archive for your platform with `curl`, checks its SHA-256 digest, and runs the new binary before it replaces any file. If a step fails, the old files stay in place. Use `--check` to compare versions without a change, `--version <v>` to install a given release, and `--force` to install again.

The command refuses to update a copy that a package manager owns. It detects Homebrew, Scoop, WinGet, Nix, and pip from the path of the program, and it prints the matching command, such as `brew upgrade wefti` or `pip install -U wefti`.

### Run `cmake` through shims

`wefti shim enable` makes `cmake`, `ctest`, `cpack`, and `ccmake` run Wefti, without any change to the install directory. It creates the four links in one shim directory, which is `~/.local/share/wefti/shims` on Linux and macOS and `%LOCALAPPDATA%\wefti\shims` on Windows. Put that directory at the start of `PATH`. `wefti shim disable` removes only the files that Wefti created, and `wefti shim status` shows the shims and the first `cmake` on `PATH`.

On Windows, each shim is a copy of `wefti-shim.exe`, and a `wefti.target` file in the shim directory names the engine. The install script `install.ps1` puts `wefti-shim.exe` in `bin` next to `wefti.exe`, and `wefti shim enable` needs it there.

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

The two PyPI jobs, `publish-pypi` and `publish-pypi-cmake`, need no secret. They use trusted publishing, so register `wefti` and `wefti-cmake` as trusted publishers on PyPI and add the `pypi` and `pypi-cmake` environments to the repository before the first release. The `publish-ghcr` job pushes the container image.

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

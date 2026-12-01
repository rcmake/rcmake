<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

# Shell completions for wefti

These completion scripts cover `wefti` configure options, `--build`, `--install`, `--workflow`, and `-E` subcommands. They also cover the native `wefti` subcommands `explain`, `diff-config`, `unused`, `graph`, `fmt`, `lint`, `verify`, `doctor`, `cache`, `preset`, `lsp`, `watch`, `shim`, and `self-update` (with `explain --why-rebuilt`), and native options such as `--diagnostics`, `--profile`, `--hermetic`, `--fetch-lock`, and `--no-probe-cache`.

## Bash

Install the completion script for your user account, or source `completions/wefti.bash` directly from `~/.bashrc`.

```sh
mkdir -p ~/.local/share/bash-completion/completions && cp completions/wefti.bash ~/.local/share/bash-completion/completions/wefti
```

## Zsh

Copy `_wefti` into a directory on `$fpath`, then reload completions with `compinit`.

```sh
mkdir -p ~/.zsh/completions && cp completions/_wefti ~/.zsh/completions/_wefti && echo 'fpath=(~/.zsh/completions $fpath); autoload -Uz compinit && compinit' >> ~/.zshrc
```

## Fish

Copy `wefti.fish` into your Fish completions directory.

```fish
mkdir -p ~/.config/fish/completions && cp completions/wefti.fish ~/.config/fish/completions/wefti.fish
```

## PowerShell

Dot-source `wefti.ps1` from your PowerShell `$PROFILE`.

```powershell
New-Item -ItemType Directory -Force -Path (Split-Path $PROFILE) | Out-Null; Add-Content -Path $PROFILE -Value ". `"$((Resolve-Path completions/wefti.ps1).Path)`""
```

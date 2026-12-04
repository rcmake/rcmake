<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Wefti in your editor

Wefti brings two tools to your editor. The `wefti-lsp` language server gives you hover, completion, go to definition, rename, and diagnostics for `CMakeLists.txt` and `*.cmake` files. The `wefti fmt` command formats the same files. Both read the `.wefti.toml` file of your project, so your editor and your CI agree.

Completion covers three places. Inside `find_package()`, the server lists installed packages and the `Find` modules that ship with CMake. Inside `target_link_libraries()`, it lists the targets of your project. In `CMakePresets.json` and `CMakeUserPresets.json`, it lists keys, preset names, and macros. The first two lists arrive with Wefti 0.3.1. The presets completion needs a client that attaches the server to the JSON files, and the VS Code extension does that.

- [Install Wefti](#install-wefti)
- [VS Code](#vs-code)
- [Cursor, VSCodium, and Windsurf](#cursor-vscodium-and-windsurf)
- [Zed](#zed)
- [Neovim](#neovim)
- [Helix](#helix)
- [Emacs](#emacs)
- [Sublime Text](#sublime-text)
- [CLion](#clion)
- [Terminal commands that fit your editor](#terminal-commands-that-fit-your-editor)
- [pre-commit](#pre-commit)

## Install Wefti

On Linux or macOS, run this command. The `--wire-shell` option sets up `PATH` and completions for zsh, and prints the lines to add for bash and fish.

```sh
curl -fsSL https://wefti.github.io/wefti/install.sh | bash -s -- --wire-shell
```

On Windows, run this command in PowerShell.

```powershell
& ([scriptblock]::Create((irm https://wefti.github.io/wefti/install.ps1))) -AddToPath -WireShell
```

Then open a new terminal and run `wefti-lsp --version`. If your editor does not find `wefti-lsp`, use its full path in the settings below. The default path is `~/.local/bin/wefti-lsp`, or `%LOCALAPPDATA%\wefti\bin\wefti-lsp.exe` on Windows.

Turn off other CMake extensions and language servers in the same project, so that you do not see each result twice.

## VS Code

The extension adds syntax highlighting, the language server, formatting, and a debugger for configure runs. It finds Wefti without any settings. Build and install it from a copy of the Wefti repository.

```sh
cd editors/vscode
npm install
npm run package
code --install-extension wefti-*.vsix
```

The [extension guide](vscode/README.md) covers format on save and debugging.

## Cursor, VSCodium, and Windsurf

These editors run the same extension. Cursor and VSCodium get extensions from the Open VSX registry. Until the Wefti extension is listed there, build the `.vsix` file as shown for VS Code and install it with the command of your editor.

```sh
cursor --install-extension wefti-*.vsix
codium --install-extension wefti-*.vsix
windsurf --install-extension wefti-*.vsix
```

## Zed

Run `zed: install dev extension` from the command palette and select the `editors/zed` directory. The [Zed guide](zed/README.md) shows the settings.

## Neovim

Copy one file into your lazy.nvim plugin directory. It needs Neovim 0.11 or later.

```sh
cp editors/neovim/wefti.lua ~/.config/nvim/lua/plugins/wefti.lua
```

The [Neovim guide](neovim/README.md) shows how to format on save.

## Helix

Add the tables from [`helix/languages.toml`](helix/languages.toml) to `~/.config/helix/languages.toml`, or to `.helix/languages.toml` in your project. Helix then formats CMake files each time you save. Run `hx --health cmake` to check that Helix finds `wefti-lsp` and `wefti`.

## Emacs

Eglot is the LSP client that is part of Emacs 29 and later. Add `wefti-lsp` to its list of servers. You also need `cmake-mode` or `cmake-ts-mode`.

```elisp
(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               '((cmake-mode cmake-ts-mode) . ("wefti-lsp"))))
```

Open a CMake file and run `M-x eglot`. To format the file, run `M-x eglot-format-buffer`.

## Sublime Text

Install the [LSP](https://packagecontrol.io/packages/LSP) package and a CMake syntax package, which gives your files the `source.cmake` scope. Then open `Preferences: LSP Settings` from the command palette and add this client.

```json
{
  "clients": {
    "wefti-lsp": {
      "enabled": true,
      "command": ["wefti-lsp"],
      "selector": "source.cmake"
    }
  },
  "lsp_format_on_save": true
}
```

The last setting formats on save for every language that has an LSP server.

## CLion

1. Install the [LSP4IJ](https://plugins.jetbrains.com/plugin/23257-lsp4ij) plugin.
2. Open Settings, then Languages & Frameworks, then Language Servers, and add a server.
3. Set the command to the full path of `wefti-lsp`.
4. On the Mappings tab, add the file name patterns `CMakeLists.txt` and `*.cmake`.

CLion keeps its own CMake support, and shows the results from `wefti-lsp` next to it. To run the formatter, add an external tool in Settings, then Tools, then External Tools. Set the program to `wefti` and the arguments to `fmt $FilePath$`.

## Terminal commands that fit your editor

Two commands of the `wefti` program help while you edit. Run them in the terminal of your editor.

```sh
wefti watch -B build --build          # configure and build again each time you save
wefti explain --why-rebuilt -B build  # what changed since the last configure
```

`wefti watch` checks `CMakeLists.txt`, `*.cmake`, and the presets files every 300 ms, and it keeps watching after a failed configure. Add `--test` to run `ctest` and `--preset <name>` to use a configure preset. `wefti explain --why-rebuilt` compares the receipts of the last two native configures. To update Wefti, run `wefti self-update`, then restart the language server in your editor.

## pre-commit

[pre-commit](https://pre-commit.com) runs Wefti on the CMake files in each commit. The hooks come from the `.pre-commit-hooks.yaml` file in the root of the Wefti repository. They use the `wefti` that is on your `PATH`, so install Wefti first. Add this to `.pre-commit-config.yaml` in your project.

```yaml
repos:
  - repo: https://github.com/wefti/wefti
    rev: v0.4.0
    hooks:
      - id: wefti-fmt
      - id: wefti-lint
```

| Hook | What it does |
| --- | --- |
| `wefti-fmt` | Fails when a file needs formatting. It changes no file. |
| `wefti-fmt-fix` | Formats the files. The commit stops so that you can review the changes. |
| `wefti-lint` | Fails when a lint rule reports an error. |

Use `wefti-fmt` or `wefti-fmt-fix`, not both. By default, `wefti-lint` passes when it finds only warnings. To fail on warnings too, add `args: [--deny-warnings]` to the hook.

## Other editors

Any LSP client can run `wefti-lsp` over standard input and output. The [language server guide](../crates/wefti-lsp/README.md) lists the settings.

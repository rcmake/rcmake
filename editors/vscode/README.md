<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Wefti (CMake) for Visual Studio Code

This extension adds CMake support from [wefti](https://github.com/wefti/wefti) to Visual Studio Code, Cursor, and Windsurf.

- Syntax highlighting for `CMakeLists.txt`, `*.cmake`, and `*.cmake.in` files.
- Hover with evaluated values and target usage provenance, completion, go to definition, references, rename, symbols, diagnostics, lint autofix quick fixes, inactive `if()` branch dimming, and formatting from the `wefti-lsp` language server.
- Completion of installed packages in `find_package()` and of targets in `target_link_libraries()`.
- Completion of keys, preset names, and macros in `CMakePresets.json` and `CMakeUserPresets.json`.
- Breakpoints and stepping for configure runs and `-P` scripts with the `wefti` debugger.
- A configure preset picker, a `compile_commands.json` refresh on save, and a command that refreshes `compile_commands.json`.

## Install

1. Install wefti. On Linux or macOS, run this command.

   ```sh
   curl -fsSL https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.sh | bash
   ```

   On Windows PowerShell, run this command.

   ```powershell
   irm https://raw.githubusercontent.com/wefti/wefti/main/scripts/install.ps1 | iex
   ```

2. Build the extension package from the `editors/vscode` directory of the repository.

   ```sh
   npm install
   npm run package
   ```

3. Install the package. In Cursor or Windsurf, replace `code` with the command of your editor.

   ```sh
   code --install-extension wefti-0.3.0.vsix
   ```

The extension needs no configuration. It looks for `wefti-lsp` and `wefti` in this order:

1. The `wefti.lspPath` and `wefti.executablePath` settings.
2. The directory of the program that the other setting names.
3. The directories on `PATH`.
4. `~/.local/bin`, `/opt/homebrew/bin`, and `/usr/local/bin`. On Windows, `%LOCALAPPDATA%\wefti\bin`.

Disable other CMake language extensions for the same workspace to prevent duplicate results.

## Format on save

The extension is the default CMake formatter. To format on save, add this to your settings.

```json
"[cmake]": { "editor.formatOnSave": true }
```

The [`.wefti.toml`](https://github.com/wefti/wefti/blob/main/docs/TOOLING.md) file of the project controls the format.

## Debug

Set a breakpoint in a CMake file and press `F5`. To save a configuration, add an entry to `.vscode/launch.json`.

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "wefti",
      "request": "launch",
      "name": "Debug configure",
      "mode": "configure",
      "buildDirectory": "${workspaceFolder}/build",
      "configureArgs": ["-DCMAKE_BUILD_TYPE=Debug"]
    },
    {
      "type": "wefti",
      "request": "launch",
      "name": "Debug this script",
      "mode": "script",
      "script": "${file}"
    }
  ]
}
```

| Field | Use |
| --- | --- |
| `mode` | `configure` (default) or `script`. |
| `sourceDirectory` | Source tree and working directory. The default is the workspace folder. |
| `buildDirectory` | Build tree. The default is `build` in the source tree, or the directory of the preset. |
| `preset` | Configure preset. |
| `script` | Script for `script` mode. |
| `configureArgs` | More command-line arguments. |
| `env` | Environment variables to add. |
| `dapLog` | File that receives the debugger protocol log. |

When an entry has no `preset` and no `buildDirectory`, the extension uses the `wefti.configurePreset` and `wefti.buildDirectory` settings. The program output appears in the `Wefti Debug` output channel.

## Settings

| Setting | Default | Use |
| --- | --- | --- |
| `wefti.lspPath` | empty | Path to `wefti-lsp`. |
| `wefti.executablePath` | empty | Path to `wefti`. |
| `wefti.buildDirectory` | empty | Build directory. |
| `wefti.configurePreset` | empty | Active configure preset. |
| `wefti.dimInactiveBranches` | `true` | Dim `if()` branches that do not run. |
| `wefti.syncCompileCommandsOnSave` | `true` | Refresh `compile_commands.json` on save. |

The extension sends the last four settings to the language server. They have priority over the [`[lsp]` table](https://github.com/wefti/wefti/blob/main/crates/wefti-lsp/README.md#settings) of `.wefti.toml`.

## Commands

| Command | Action |
| --- | --- |
| `Wefti: Restart Language Server` | Stops the language server and starts it again. |
| `Wefti: Select Configure Preset` | Lists the presets of `CMakePresets.json` and `CMakeUserPresets.json`. |
| `Wefti: Sync compile_commands.json` | Runs `wefti` configure with `CMAKE_EXPORT_COMPILE_COMMANDS=ON`. |

The sync command and the debugger run the code of your project. They are not available in an untrusted workspace.

The extension shows no diagnostics for `.cmake.in` templates, because a template is not valid CMake before `configure_file` fills it.

## Develop

```sh
npm install
npm run typecheck
npm test          # needs Node 22.18 or later
npm run compile
```

To try a change, open this directory in VS Code and run `code --extensionDevelopmentPath="$PWD"`.

## Licence

`MIT OR Apache-2.0`. See `LICENSE-MIT` and `LICENSE-APACHE`. The package contains `dist/THIRD_PARTY_NOTICES.txt` for the bundled libraries.

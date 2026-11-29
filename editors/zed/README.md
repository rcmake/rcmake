<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Rcmake (CMake) for Zed

This extension adds CMake support from [rcmake](https://github.com/rcmake/rcmake) to the [Zed](https://zed.dev/) editor.

- Syntax highlighting, bracket matching, indentation, and outline for `CMakeLists.txt`, `*.cmake`, and `*.cmake.in` files.
- Hover, completion, go to definition, diagnostics, quick fixes, and formatting from the `rcmake-lsp` language server.

## Install

Install it as a development extension. Zed needs a Rust toolchain from [rustup](https://rustup.rs/) to build it.

1. Clone the rcmake repository.
2. In Zed, run `zed: install dev extension` from the command palette.
3. Select the `editors/zed` directory.

Disable other CMake extensions, such as `neocmake`, to prevent duplicate results.

## The language server

The extension needs no configuration. It looks for the server in this order:

1. `lsp.rcmake-lsp.binary.path` in your Zed settings.
2. `rcmake-lsp` on `PATH`.
3. `rcmake` on `PATH`, started as `rcmake lsp --stdio`.
4. A download of the latest [GitHub release](https://github.com/rcmake/rcmake/releases) into the extension work directory.

The download supports macOS, Linux, and Windows on x86-64 and ARM64, when the release has an archive for your platform. The extension keeps the bundled CMake modules next to the server.

## Settings

All keys are optional.

```json
{
  "lsp": {
    "rcmake-lsp": {
      "binary": { "path": "/absolute/path/to/rcmake-lsp" },
      "initialization_options": { "configurePreset": "dev" },
      "settings": { "configurePreset": "dev" }
    }
  },
  "languages": {
    "CMake": { "format_on_save": "on" }
  }
}
```

`initialization_options` goes to the server when it starts. `settings` goes to the server as `workspace/didChangeConfiguration`. Both use the same keys.

| Key | Type | Use |
| --- | --- | --- |
| `buildDirectory` | string | Build directory. |
| `configurePreset` | string | Active configure preset. |
| `dimInactiveBranches` | boolean | Dim `if()` branches that do not run. |
| `syncCompileCommandsOnSave` | boolean | Refresh `compile_commands.json` on save. |

A server that does not support a key ignores it.

## Licence

`MIT OR Apache-2.0`. See `LICENSE-MIT` and `LICENSE-APACHE`. The Tree-sitter grammar is [tree-sitter-cmake](https://github.com/uyha/tree-sitter-cmake) (MIT), which Zed fetches at the pinned revision.

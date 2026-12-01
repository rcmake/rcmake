<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Wefti (CMake) for Zed

This extension adds CMake support from [wefti](https://github.com/wefti/wefti) to the [Zed](https://zed.dev/) editor.

- Syntax highlighting, bracket matching, indentation, and outline for `CMakeLists.txt`, `*.cmake`, and `*.cmake.in` files.
- Hover with evaluated values and target usage provenance, go to definition, references, rename, diagnostics, lint autofix quick fixes, inactive `if()` branch dimming, `compile_commands.json` refresh on save, and formatting from the `wefti-lsp` language server.
- Completion of installed packages and bundled `Find` modules inside `find_package()`, and of project targets inside `target_link_libraries()`. These lists arrive with Wefti 0.3.1.

Preset completion for `CMakePresets.json` is not available in this extension. Zed opens that file as JSON, and the extension attaches the server to CMake files only.

## Install

Install it as a development extension. Zed needs a Rust toolchain from [rustup](https://rustup.rs/) to build it.

1. Clone the wefti repository.
2. In Zed, run `zed: install dev extension` from the command palette.
3. Select the `editors/zed` directory.

Disable other CMake extensions, such as `neocmake`, to prevent duplicate results.

## The language server

The extension needs no configuration. It looks for the server in this order:

1. `lsp.wefti-lsp.binary.path` in your Zed settings.
2. `wefti-lsp` on `PATH`.
3. `wefti` on `PATH`, started as `wefti lsp --stdio`.
4. A download of the latest [GitHub release](https://github.com/wefti/wefti/releases) into the extension work directory.

The download supports macOS, Linux, and Windows on x86-64 and ARM64, when the release has an archive for your platform. The extension keeps the bundled CMake modules next to the server.

## Configure on every save

Zed has no command for configure, so run `wefti watch` in the Zed terminal. It configures the project again each time you save a CMake input file, and `--build` adds a build.

```sh
wefti watch -B build --build
```

When a configure does more work than you expect, run `wefti explain --why-rebuilt -B build` to see what changed since the configure before it. Update Wefti with `wefti self-update`.

## Settings

All keys are optional.

```json
{
  "lsp": {
    "wefti-lsp": {
      "binary": { "path": "/absolute/path/to/wefti-lsp" },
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

These keys have priority over the [`[lsp]` table](https://github.com/wefti/wefti/blob/main/crates/wefti-lsp/README.md#settings) of `.wefti.toml`.

## Licence

`MIT OR Apache-2.0`. See `LICENSE-MIT` and `LICENSE-APACHE`. The Tree-sitter grammar is [tree-sitter-cmake](https://github.com/uyha/tree-sitter-cmake) (MIT), which Zed fetches at the pinned revision.

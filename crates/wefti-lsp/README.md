# wefti language server

`wefti-lsp` is a Language Server Protocol server for `CMakeLists.txt` and `*.cmake` files. It provides hover with target usage provenance, completion, go to definition, workspace references and rename, inactive branch dimming, document symbols, semantic tokens, quick fixes, lossless formatting, `compile_commands.json` sync on save, and diagnostics covering syntax errors, all 12 static `wefti lint` rules, and bounded in-memory project evaluation.

## Contents

- [Get the server](#get-the-server)
- [Configure your editor](#configure-your-editor)
  - [VS Code, Cursor, and Windsurf](#vs-code-cursor-and-windsurf)
  - [Zed](#zed)
  - [Neovim 0.11 and later](#neovim-011-and-later)
  - [Neovim with nvim-lspconfig](#neovim-with-nvim-lspconfig)
  - [Helix](#helix)
  - [Emacs with Eglot](#emacs-with-eglot)
  - [CLion and other JetBrains IDEs](#clion-and-other-jetbrains-ides)
  - [Other editors](#other-editors)
- [Editor behavior](#editor-behavior)
- [Settings](#settings)

## Get the server

The release archives and `scripts/install.sh` install `wefti-lsp` next to `wefti`, in `~/.local/bin` by default. You can also start the same server as `wefti lsp`, or build the standalone binary from the repository root with these commands.

```sh
source env/env.sh
cargo build --locked --release -p wefti-lsp --features eval,stdio
```

The build writes `target/release/wefti-lsp`, or `wefti-lsp.exe` on Windows. If you set `CARGO_TARGET_DIR`, look inside its `release` directory instead. Building with `--features stdio` alone produces a lexical and static-analysis server without project evaluation.

The server accepts `-h`, `--help`, `-V`, `--version`, `--stdio`, and `--clientProcessId=<pid>`. Starting it with no flags, or with `--stdio`, waits for JSON-RPC `Content-Length` messages on standard input and writes responses to standard output.

By default, the server looks for bundled CMake 4.5.1 modules in `share/cmake-4.5/Modules` next to its installation. If you run it from a source checkout, set `WEFTI_VENDORED_DATA_ROOT` in the server environment to the absolute path of `modules/cmake-4.5`.

## Configure your editor

VS Code, Cursor, Windsurf, and Zed have first-party extensions in this repository that find the server without configuration. Until Marketplace, Open VSX, and Zed extension registry publication, install them from a source checkout as shown below. For other editors, each example below runs the `wefti-lsp` command. If your editor does not have that `bin` directory on its `PATH`, replace `wefti-lsp` with the absolute path to the executable. Set the workspace root to the directory that holds the top-level `CMakeLists.txt`.

### VS Code, Cursor, and Windsurf

The extension in [`editors/vscode`](../../editors/vscode/README.md) starts the server, highlights CMake files, formats them, and debugs configure runs. Build and install it from that directory. In Cursor or Windsurf, replace `code` with the command of your editor.

```sh
npm install
npm run package
code --install-extension wefti-0.4.0.vsix
```

### Zed

The extension in [`editors/zed`](../../editors/zed/README.md) highlights CMake files and starts the server. If the server is not on `PATH`, the extension downloads the latest release. In Zed, run `zed: install dev extension` and select the `editors/zed` directory. Zed needs a Rust toolchain from [rustup](https://rustup.rs/) to build it.

### Neovim 0.11 and later

```lua
vim.lsp.config("wefti", {
	cmd = { "wefti-lsp" },
	filetypes = { "cmake" },
	root_markers = { "CMakePresets.json", ".git" },
})
vim.lsp.enable("wefti")
```

### Neovim with nvim-lspconfig

```lua
local lspconfig = require("lspconfig")
local configs = require("lspconfig.configs")

if not configs.wefti then
	configs.wefti = {
		default_config = {
			cmd = { "wefti-lsp" },
			filetypes = { "cmake" },
			root_dir = lspconfig.util.root_pattern("CMakePresets.json", ".git"),
		},
	}
end
lspconfig.wefti.setup({})
```

Disable other CMake language servers, such as `neocmake` or `cmake`, on the same buffers so you do not get duplicate results.

### Helix

Add this configuration to `~/.config/helix/languages.toml`, or to `.helix/languages.toml` inside the project.

```toml
[language-server.wefti-lsp]
command = "wefti-lsp"

[[language]]
name = "cmake"
language-servers = ["wefti-lsp"]
```

Run `hx --health cmake` to check that Helix finds the server.

### Emacs with Eglot

```elisp
(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               '((cmake-mode cmake-ts-mode) . ("wefti-lsp"))))
```

Then run `M-x eglot` in a CMake buffer.

### CLion and other JetBrains IDEs

1. Install the [LSP4IJ](https://plugins.jetbrains.com/plugin/23257-lsp4ij) plugin.
2. Open Settings, go to `Languages & Frameworks`, then `Language Servers`, and add a server.
3. Set the command to the absolute path of `wefti-lsp`.
4. On the Mappings tab, add the file name patterns `CMakeLists.txt` and `*.cmake`.

CLion includes its own CMake support, so LSP4IJ shows results from `wefti-lsp` alongside it.

### Other editors

Any LSP client can connect to `wefti-lsp` using these settings.

- **Command.** The absolute path to `wefti-lsp` with no arguments, or with `--stdio`.
- **Transport.** Standard input and standard output.
- **Files.** `CMakeLists.txt` and `*.cmake`.
- **Workspace root.** The directory that contains the top-level `CMakeLists.txt`.

## Editor behavior

With `eval,stdio`, the server evaluates the project in memory whenever it finds the workspace listfile and the CMake 4.5.1 modules. It reads unsaved edits instead of files on disk, isolates writes in an in-memory overlay, blocks configure from starting external processes, and cancels stale evaluations when new edits arrive. In this mode, the server publishes bounded evaluated diagnostics, and hover can show evaluated variables, targets, and generator expressions across each build configuration in the snapshot. When a result comes from an incomplete configure or an earlier edit, the server marks it as provisional.

The evaluated mode also adds these features:

- **Target usage provenance.** Hover on a target lists its compile options, compile definitions, include directories, and link libraries for each configuration. Each entry shows where it came from, for example `direct, CMakeLists.txt:18` or `via PUBLIC on Foo::Core`.
- **Inactive branch dimming.** The server marks each `if()` body that did not run in the current configuration. It sends a hint diagnostic with the code `inactive-branch` and the `Unnecessary` tag, and it adds the `inactive` semantic token modifier. Most editors show these ranges as faded text.
- **`compile_commands.json` sync on save.** About 500 ms after you save a `CMakeLists.txt` or `*.cmake` file, the server writes `<build_dir>/compile_commands.json` for C and C++ language servers such as `clangd`. It writes the file only when the evaluation is valid and the content changed. This file is the only file that the server writes to disk.

The server finds the build directory in this order: the client settings, the `[lsp]` table of `.wefti.toml`, a configure preset, a configured `build`, `out/build/*`, or `cmake-build-*` directory whose cache names the workspace root, and then a private `.wefti-lsp` directory with an empty cache. Save sync runs only when the build directory is configured for this workspace. It also needs one of these conditions: the sync setting is `true`, the cache sets `CMAKE_EXPORT_COMPILE_COMMANDS` to a true value, or `compile_commands.json` already exists. A sync setting of `false` turns it off.

With `stdio` alone, the server uses lexical analysis and static linting. The `eval,stdio` build also falls back to lexical analysis whenever it has no evaluated result for a query. The lexical analyzer follows literal `include()` and `add_subdirectory()` calls from the project root and reads open document text, including unsaved edits, instead of reading from disk. It recognizes literal module search paths along with the `${CMAKE_CURRENT_LIST_DIR}` and `${CMAKE_CURRENT_SOURCE_DIR}` path prefixes. When a file has conditional declarations or multiple path choices, go to definition can return more than one possible definition.

References, `prepareRename`, and `rename` read listfile syntax across workspace files, so they work with or without an evaluated snapshot. They support targets and aliases, functions and macros (case-insensitive), and normal, cache, and option variables. A rename of a function parameter or of a variable that a function, macro, or block sets locally changes only that scope.

The server reads `*.cmake.in` templates for `configure_file()`. Before it parses a template, it replaces each `@NAME@` placeholder at command position, such as `@PACKAGE_INIT@`, with spaces of the same length. Line and column positions do not change.

The server runs all 12 static `wefti lint` rules on every synced open document, namely `undefined-variable`, `glob-without-configure-depends`, `single-config-condition`, `unguarded-build-type`, `directory-options`, `obsolete-command`, `old-policy`, `fragile-if-expansion`, `legacy-block-end-args`, `deprecated-link-scope`, `redundant-fatal-error`, and `redundant-policy-pin`. When a finding has an autofix, the server offers it as a `quickfix` code action and marks safe fixes as preferred. These are the same edits that `wefti lint --fix` applies. It honors `# wefti-lint: disable=<rule>` one-command directives and resolves the nearest `.wefti.toml` inside the workspace root. When the client supports file watching, the server watches `CMakeLists.txt`, `*.cmake`, `.wefti.toml`, and statically included project files so diagnostics refresh when a shared include or configuration changes. If `.wefti.toml` has a syntax or schema error, the server warns the client and falls back to default settings until you fix the file.

Formatting uses the same lossless formatter in `wefti-language-tools` as `wefti fmt`. It edits only whitespace and optional command identifier case on files that parse cleanly, verifies AST equivalence, protected tokens, and comment attachment before returning edits, and rejects formatted responses above 16 MiB. Project `[fmt]` settings in `.wefti.toml` (`indent_width`, `line_width`, `command_case`, and `end_of_line`) control formatting. When `.wefti.toml` omits `indent_width`, the server uses the editor's `tabSize` and `insertSpaces` formatting options.

Document symbols, completion, navigation, and semantic tokens still work on available source text while a call or block is incomplete.

If the server loses synchronization with a document, save the file with full text, send a full-text change, or reopen the document. A save notification without document text cannot restore synchronization. The server accepts up to 16 MiB per document and 64 MiB across all open documents.

As a Rust library, `wefti-lsp` has no required features. An application can create `Server` with its own `Host` and attach a `SemanticProvider` to supply results from an evaluated project snapshot. Pass the snapshot version alongside hover text so the server knows when to mark results from an earlier document version as provisional.

## Settings

Put shared project settings in the `[lsp]` table of `.wefti.toml`. Every key is optional.

```toml
[lsp]
build_dir = "build/debug"
preset = "dev"
dim_inactive_branches = true
sync_compile_commands = true
```

| `.wefti.toml` key | Client setting | Type | Server default |
| --- | --- | --- | --- |
| `build_dir` | `buildDirectory` | string, absolute or relative to the workspace root | found automatically |
| `preset` | `configurePreset` | configure preset name | found automatically |
| `dim_inactive_branches` | `dimInactiveBranches` | boolean | `true` |
| `sync_compile_commands` | `syncCompileCommandsOnSave` | boolean | on when the cache or the build directory already asks for a compile database |

An editor sends client settings as one flat object in `initializationOptions` or in `workspace/didChangeConfiguration`. The server also accepts the same object under a `wefti` key. A client setting has priority over the matching `.wefti.toml` key. The server ignores a client value with the wrong type, empty text, or text longer than 4096 bytes. An unknown key or a value with the wrong type in the `[lsp]` table is a `.wefti.toml` schema error.

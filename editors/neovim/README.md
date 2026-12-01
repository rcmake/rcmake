<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Wefti for Neovim

[`wefti.lua`](wefti.lua) sets up the `wefti-lsp` language server and formats CMake files with `wefti fmt` through [conform.nvim](https://github.com/stevearc/conform.nvim). It needs Neovim 0.11 or later and [lazy.nvim](https://github.com/folke/lazy.nvim).

## Install

First put `wefti` and `wefti-lsp` on your `PATH`. The [editor overview](../README.md#install-wefti) shows how.

Then copy the file into your plugin directory. Run this command from a copy of the Wefti repository.

```sh
cp editors/neovim/wefti.lua ~/.config/nvim/lua/plugins/wefti.lua
```

Restart Neovim and open a `CMakeLists.txt` file. `:checkhealth vim.lsp` lists `wefti` as an active client, and `:ConformInfo` lists `wefti_fmt` as available.

## Completion

Neovim completes through the language server, so you get these lists without any other plugin. Inside `find_package()`, the list holds installed config packages and the `Find` modules that ship with CMake. Inside `target_link_libraries()`, it holds the targets of the project. These lists arrive with Wefti 0.3.1. The file `wefti.lua` attaches the server to `cmake` files only, so preset completion for `CMakePresets.json` is not available in this setup.

## Configure on every save

Run `wefti watch` in a terminal split, for example with `:terminal wefti watch -B build --build`. It configures the project again each time you save a CMake input file. To see what a configure changed, run `wefti explain --why-rebuilt -B build`. Update Wefti with `wefti self-update`.

## Format on save

The file adds the formatter and leaves your save behavior as it is. To format every CMake file on save, add this option to your conform.nvim settings.

```lua
{
	"stevearc/conform.nvim",
	opts = { format_on_save = { timeout_ms = 2000 } },
}
```

If your own conform.nvim setup uses a `config` function, pass `opts` to `require("conform").setup` inside it. Otherwise the formatter from `wefti.lua` does not load.

## nvim-lspconfig

You do not need nvim-lspconfig. If you already use it, it works next to this file. Turn off its other CMake servers, such as `neocmake` or `cmake`, so that you do not see each result twice.

For a setup that uses the older `require("lspconfig")` interface, see the [language server guide](../../crates/wefti-lsp/README.md#neovim-with-nvim-lspconfig).

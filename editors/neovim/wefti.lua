-- SPDX-License-Identifier: MIT OR Apache-2.0
-- Wefti for Neovim 0.11 and later with lazy.nvim.
-- Copy this file to ~/.config/nvim/lua/plugins/wefti.lua.

-- The language server uses the LSP client that is part of Neovim.
-- lazy.nvim runs these lines when it reads the file.
vim.lsp.config("wefti", {
	cmd = { "wefti-lsp" },
	filetypes = { "cmake" },
	root_markers = { "CMakePresets.json", ".git" },
	on_attach = function(client, bufnr)
		if vim.lsp.inlay_hint and client:supports_method("textDocument/inlayHint", bufnr) then
			vim.lsp.inlay_hint.enable(true, { bufnr = bufnr })
		end
	end,
})
vim.lsp.enable("wefti")

return {
	-- conform.nvim runs `wefti fmt`. The `opts` function adds to your
	-- conform.nvim settings and keeps the formatters you already have.
	{
		"stevearc/conform.nvim",
		opts = function(_, opts)
			opts.formatters_by_ft = opts.formatters_by_ft or {}
			opts.formatters_by_ft.cmake = { "wefti_fmt" }
			opts.formatters = opts.formatters or {}
			opts.formatters.wefti_fmt = {
				command = "wefti",
				-- The file path lets wefti find the nearest .wefti.toml.
				args = { "fmt", "--stdin", "--stdin-filepath", "$FILENAME" },
				stdin = true,
			}
		end,
	},
}

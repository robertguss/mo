# Editor Support for Mo (Zed & Cursor / VS Code)

First install the `mo` binary onto `$PATH` so editor formatting can invoke
`mo format --stdin`:

```sh
cargo install --path crates/mo-cli
```

---

## Cursor & VS Code (`editors/vscode/`)

Provides TextMate syntax highlighting for `.mo` files and ```` ```mo ```` Markdown blocks, comment
toggling (`Cmd+/` / `Ctrl+/`), block auto-indentation, snippets, and document formatting via
`mo format --stdin`.

### Install

```sh
sh editors/vscode/install.sh
```

By default, `install.sh` installs into `~/.cursor/extensions/` and/or `~/.vscode/extensions/`
(pass `--cursor`, `--vscode`, or `--target DIR` to pick explicitly), then reload the window
(`Developer: Reload Window`).

To format on save in Cursor / VS Code, add to your user `settings.json`:

```json
{
  "[mo]": {
    "editor.formatOnSave": true,
    "editor.defaultFormatter": "mo-lang.mo-language"
  }
}
```

---

## Zed (`editors/zed/` & `editors/tree-sitter-mo/`)

Provides a full Tree-sitter grammar derived from [`grammar/mo.y`](../grammar/mo.y) with syntax
highlighting (`highlights.scm`), symbol outline (`outline.scm`), bracket matching (`brackets.scm`),
and structural indentation (`indents.scm`).

### Install

1. Open Zed and run **`zed: extensions`** from the Command Palette (`Cmd+Shift+P` / `Ctrl+Shift+P`).
2. Click **Install Dev Extension** and select the **`editors/zed`** directory in this repository.
3. Add `mo format --stdin` to your Zed `settings.json` (`zed: open settings`):

```json
{
  "languages": {
    "Mo": {
      "tab_size": 2,
      "format_on_save": "on",
      "formatter": {
        "external": {
          "command": "mo",
          "arguments": ["format", "--stdin"]
        }
      }
    }
  }
}
```

---

## Language server (`mo lsp`)

`mo lsp` speaks the Language Server Protocol on stdin and stdout. It checks each open file as
`mo check FILE` would, from the unsaved text, marks each of the file's `examples` that does not
hold as it is edited, and answers hover, go to definition, find references, formatting and the
compiler's fixes as quick fixes. Any editor with a generic LSP client can start it.

### Neovim

```lua
vim.filetype.add({ extension = { mo = 'mo' } })
vim.api.nvim_create_autocmd('FileType', {
  pattern = 'mo',
  callback = function(args)
    vim.lsp.start({ name = 'mo', cmd = { 'mo', 'lsp' }, root_dir = vim.fs.dirname(args.file) })
  end,
})
```

### Cursor, VS Code and Zed

The extensions in this folder do not start `mo lsp` yet. In both editors a language server is
started by extension code (a bundled language client in VS Code, a compiled extension in Zed),
which these two extensions do not have.

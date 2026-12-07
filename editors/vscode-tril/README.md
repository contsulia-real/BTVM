# Tril & TASM for VSCodium / VS Code

IDE extension for the **Tril** balanced-ternary programming language and **BTVM TASM** assembly, powered by `tril-lsp` (`crates/tril-lsp`) and `trit`.

## Features

- **Live Diagnostics**: Real-time parse, module-graph, type-checking, and ownership/borrow diagnostics across unsaved editor buffers and `trit.toml` workspaces.
- **Navigation & Hover**: Hover signatures + doc comments (with inferred local types), Go to Definition (including `std.*` modules), Find All References, Document Symbols (`Outline`), and Workspace Symbols.
- **Completions & Signature Help**: Context-aware completion for `use std.*`, module namespaces (`mod.`), struct fields/methods, enums, built-in `list`/`vec`/`slice`/`str` methods, and parameter signature help while typing.
- **Syntax Highlighting & Snippets**: TextMate grammars for `.tril` (including `0t+-0` literals and `${...}` string interpolation) and `.tasm`, plus semantic token classification and starter snippets.
- **Project Commands**: Quick actions in the editor title bar and command palette for `trit check`, `trit run`, `trit test`, and restarting `tril-lsp`.

## Build & Install in VSCodium

1. Build the language server (and optionally `trit`):

   ```powershell
   cargo build --release --bin tril-lsp
   cargo build --release --bin trit
   ```

   (`tril-lsp` is auto-detected from `<workspace>/target/release`, `<workspace>/target/debug`, `~/.cargo/bin`, or `PATH`.)

2. Install dependencies & bundle the extension:

   ```powershell
   cd editors/vscode-tril
   npm install
   npm run typecheck
   npm run compile
   ```

3. Install into VSCodium (choose either option):
   - **Package `.vsix` & install**:
     ```powershell
     npx --yes @vscode/vsce package --no-dependencies
     codium --install-extension tril-0.1.0.vsix
     ```
   - **Or symlink / copy `editors/vscode-tril` into `~/.vscode-oss/extensions/btvm.tril-0.1.0`** (after running `npm run compile`).

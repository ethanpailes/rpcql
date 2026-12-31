# `rpcql-lsp`

Language Server Protocol (LSP) server for `.rpcql` files (exposed as both the `rpcql-lsp` binary and a library for in-memory integration tests).

## Responsibilities

- **Server & workspace state (`src/main.rs`, `src/server.rs`, `src/state.rs`, `src/util.rs`)**: Runs an LSP stdio loop using `lsp-server` and `lsp-types`, discovers project settings from `rpcql.toml`, loads the dialect catalog from configured DDL files, and maintains open-document overlays alongside closed project files for multi-file analysis.
- **Language features (`src/features.rs`)**:
  - Live diagnostics (lex, parse, module-load, typecheck, and analysis errors).
  - Full semantic tokens (including contextual `suite` keywords `db`, `from`, `test`, `using`, `params`, and `seed` only in valid suite positions).
  - Hover, signature help, and completions (triggered on `.` and `:`, including builtins, relational/modification ops, and schema symbols).
  - Go-to-definition (including jumping to table/column definitions in `.sql` DDL files via `rpcql_core::find_ddl_symbol_span`), document highlights, document symbols (including `suite` / `db` / `test` trees), folding ranges, and inlay hints.
  - Cross-file find-references and rename (with `prepareRename`), scanning both open overlays and closed project files while respecting `as` aliases.

## Interactions with other crates

- **Depends on**:
  - [`rpcql`](../rpcql) (`default-features = false`) — reuses `rpcql.toml` discovery and config parsing.
  - [`rpcql-core`](../rpcql-core) — spans, `LineIndex`, `Catalog`, and `find_ddl_symbol_span`.
  - [`rpcql-compiler`](../rpcql-compiler) — calls `analyze_with_loader` (batch, lossy analysis) with an overlay `ModuleLoader` and reads `SemanticIndex`, tokens, comments, and `ast::Program`.
  - [`rpcql-sqlite`](../rpcql-sqlite), [`rpcql-pg`](../rpcql-pg), and [`rpcql-mysql`](../rpcql-mysql) — built-in `Dialect`s for offline schema loading and dialect metadata (when `rpcql.toml` sets `backend = "<path>"`, `rpcql-lsp` instead spawns and caches a `rpcql_core::SubprocessBackend` per workspace).
- **Used by**: Editors (e.g. Neovim) communicating with the `rpcql-lsp` binary over stdio.

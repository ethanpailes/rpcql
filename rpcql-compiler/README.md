# `rpcql-compiler`

Offline front-end and compiler for `.rpcql` source files: lexing, parsing, multi-file module loading, typechecking, exhaustiveness checking, lowering to `rpcql-core` IR, and lossy editor analysis.

## Responsibilities

- **Lexing & parsing (`src/lexer.rs`, `src/token.rs`, `src/ast.rs`, `src/parser.rs`)**: Tokenizes `.rpcql` source (preserving comments separately) and parses structs, enums, functions, `query`, `modify`, `import` (both `schema::` and module imports), inline `schema::<table>` references, `.window(...)` clauses with `@`-relative `..=` frames, and `suite` / `db` / `test` / `params` / `seed` blocks.
- **Module graph loading (`src/loader.rs`)**: Resolves root-relative `::` module paths via `ModuleLoader` (`FsModuleLoader`, `MemoryModuleLoader`, `NoopModuleLoader`), enforcing acyclic imports and non-recursive top-level exports.
- **Typechecking & lowering (`src/checker.rs`, `src/infer.rs`, `src/exhaust.rs`, `src/analysis.rs`, `src/diag.rs`)**: Bidirectional/unification type inference, record and `Maybe<T>` coercion, top-level explicit-column projection checks, window frame/order validation, pattern exhaustiveness, referenced-schema footprint tracking, and lowering to `CompiledModule` or `CompiledTestPlan`.
- **Interface generation (`src/interface.rs`)**: Builds `InterfaceSchema` (`interface.json`) from a `CompiledModule`.
- **Editor analysis (`src/semantics.rs`, `analyze`, `analyze_with_loader`)**: Lossy single- and multi-file entrypoints that retain tokens, comments, partial AST, diagnostics, and an opt-in `SemanticIndex` even when errors are present.
- **Formatting & fuzzing helpers (`src/pretty.rs`, `src/arbitrary_ast.rs`)**: AST pretty-printer (used in round-trip property tests) and optional `arbitrary` feature for `fuzz/`.

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core) (generic over any `Dialect`; contains no SQLite/Postgres/MySQL-specific code).
- **Used by**:
  - [`rpcqlc`](../rpcqlc) — invokes `compile_with_loader` and `compile_for_tests` with a concrete dialect (`SqliteDialect`, `PgDialect`, or `MysqlDialect`).
  - [`rpcql-lsp`](../rpcql-lsp) — invokes `analyze_with_loader` with an in-memory overlay `ModuleLoader` and reads `SemanticIndex`, tokens, comments, and `ast::Program`.
  - [`rpcql-pg-ext`](../rpcql-pg-ext) — optional dependency enabled only under the `pg_test` feature for in-database integration tests.
  - `rpcql-interp`, `rpcql-sqlite`, `rpcql-pg`, and `rpcql-mysql` — `dev-dependency` only for integration tests.

See [SYNTAX.md](../SYNTAX.md) and [SEMANTICS.md](../SEMANTICS.md) for the language specification.

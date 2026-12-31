# `rpcql-core`

Shared data model, intermediate representation (IR), type system, and dialect traits for the `rpcql` workspace. It has no dependency on the parser, interpreter, or any specific database engine.

## Responsibilities

- **Types (`src/types.rs`)**: `Type`, `ScalarType`, `RecordType`, `RowCardinality` (`Many`, `Optional`, `One`), and typed IDs/definitions for structs, enums, functions, queries, modifications, and locals.
- **IR & serialization (`src/ir.rs`, `src/ops.rs`)**: `CompiledModule`, `ScriptFn`, `ScriptQuery`, `ScriptMod`, `ExprIr`, `StmtIr`, `RelGraph` / `RelNode` (including joins, grouping, window functions/frames, sorting, and set ops), `ModPlan` (insert, bulk insert, update, delete, `ON CONFLICT`, `RETURNING`), `ParamValue`, and the separate `CompiledTestPlan` / `CompiledTestSuite` / `CompiledTestDb` / `CompiledTest` IR (kept out of `CompiledModule` so test suites never affect `content_hash`).
- **Dialect boundary (`src/dialect.rs`)**: `Dialect` (scalar types, `Capabilities` flags, operator typing, built-in signatures, offline DDL loading, SQL lowering), `HostRuntime` (scalar representation and execution hooks), `SqlQuery`, `ParamBinding`, and `MockDialect` for dialect-independent tests.
- **Backend registry & JSONL RPC (`src/backend.rs`)**: `Backend` trait, string-keyed `BackendRegistry`, `TestCaseOutcome` / `TestSummary`, `EmittedArtifact`, `ExplainRequest`, `DialectInfo`, and `SubprocessBackend` (implements `Backend` and `Dialect` over a long-lived child process speaking JSONL on stdin/stdout; see [BACKEND_PROTOCOL.md](../BACKEND_PROTOCOL.md)).
- **Catalog & schema verification (`src/catalog.rs`, `src/hash.rs`)**: `Catalog`, `TableSchema`, `FORMAT_VERSION`, DDL-file / JSON catalog loaders, `find_ddl_symbol_span` (for go-to-definition into `.sql` files), `SchemaMismatch` types, and SHA-256 `content_hash` helpers (`sha256_hex`).
- **Public interface schema (`src/interface.rs`)**: `InterfaceSchema`, `InterfaceQuery`, `InterfaceMod`, `InterfaceStruct`, `InterfaceEnum`, and `InterfaceType` — the stable JSON contract emitted by `rpcqlc` and consumed by code generators.
- **Utilities (`src/prune.rs`, `src/span.rs`)**: Column-pruning / referenced-footprint computation (`compute_needed_cols`, `expand_record`) and source `Span` / `Spanned` / `LineIndex` helpers.

## Interactions with other crates

`rpcql-core` sits at the bottom of the Rust dependency graph (only external deps: `serde`, `serde_json`, `sha2`):

- **Depends on**: no `rpcql-*` crates.
- **Used by**: [`rpcql-compiler`](../rpcql-compiler), [`rpcql-interp`](../rpcql-interp), [`rpcql-sqlite`](../rpcql-sqlite), [`rpcql-pg`](../rpcql-pg), [`rpcql-pg-ext`](../rpcql-pg-ext), [`rpcql-mysql`](../rpcql-mysql), [`rpcqlc`](../rpcqlc), and [`rpcql-lsp`](../rpcql-lsp).
- **Not depended on by**: [`rpcql`](../rpcql) and [`rpcql-gen`](../rpcql-gen) (which deserialize `interface.json` independently so first-party and third-party generators use the same public contract).

See [ARCHITECTURE.md](../ARCHITECTURE.md) for the overall compilation and runtime model.

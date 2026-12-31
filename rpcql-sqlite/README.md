# `rpcql-sqlite`

SQLite dialect plugin, in-process execution runtime, SQLite test-plan runner, and C-ABI shared library (`rlib`, `staticlib`, and `cdylib`).

## Responsibilities

- **Dialect & DDL loader (`src/dialect.rs`)**: Implements `rpcql_core::Dialect` (`SqliteDialect`) for SQLite scalar types, built-in SQL functions, and offline schema loading (using an in-memory `rusqlite` database to parse DDL into a `Catalog`).
- **SQL lowering (`src/sql.rs`)**: Lowers `RelGraph` and `ModPlan` into parameterized SQLite SQL (CTEs, joins, aggregates, window functions/frames, `INSERT`/`UPDATE`/`DELETE`, `ON CONFLICT`, `RETURNING`).
- **In-process runtime (`src/runtime.rs`)**:
  - `SqliteRuntime` / `SqliteScalar` implementing `rpcql_core::HostRuntime`.
  - `SqliteRunner` wrapping a `rusqlite::Connection` to verify referenced schema compatibility (once per module `content_hash`, allowing additive `ADD COLUMN` migrations on unreferenced columns), run `rpcql-interp`, execute lowered SQL, and return rows, composite/single-row values (`execute_value`), or modification counts/rows.
  - `run_test_plan` — executes a `CompiledTestPlan` against an in-memory SQLite database with `PRAGMA foreign_keys = ON` and `SAVEPOINT` rollback per test case.
  - `explain_query_plans` — runs `EXPLAIN QUERY PLAN` for lowered statements against a read-only SQLite file or an in-memory database initialized from DDL, formatting the result as an indented tree.
- **C ABI (`src/ffi.rs`, `include/rpcql_sqlite.h`)**: Exposes `rpcql_sqlite_open`, `rpcql_sqlite_close`, `rpcql_sqlite_exec_batch`, `rpcql_sqlite_module_load`, `rpcql_sqlite_module_free`, `rpcql_sqlite_query_json`, `rpcql_sqlite_query_value_json`, `rpcql_sqlite_mod_count_json`, `rpcql_sqlite_mod_rows_json`, and `rpcql_sqlite_string_free`.

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core), [`rpcql-interp`](../rpcql-interp), `rusqlite` (with `bundled` SQLite), and `serde_json`.
- **Used by**:
  - [`rpcqlc`](../rpcqlc) — offline compilation (`--dialect sqlite`), `rpcqlc test` (via `run_test_plan`), and `rpcqlc explain` (via `decode_args_json` and `explain_query_plans`).
  - [`rpcql-lsp`](../rpcql-lsp) — schema loading and `SqliteDialect` metadata.
  - Generated **Rust** SQLite clients directly (via `SqliteRunner`).
  - Non-Rust runtime wrappers via the `librpcql_sqlite` `cdylib` and `include/rpcql_sqlite.h`: `go/rpcqlsqlite`, `python/rpcqlsqlite`, `java/rpcqlsqlite` (shared by Java and Kotlin), and `node/rpcqlsqlite`.

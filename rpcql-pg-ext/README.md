# `rpcql-pg-ext`

Thin PostgreSQL server extension built with `pgrx` that executes `rpcql` modules inside PostgreSQL. Unlike SQLite and MySQL (which run script evaluation on the client), PostgreSQL runs the script phase and SQL lowering server-side inside this extension.

This crate is **excluded from the root Cargo workspace** so `cargo test` on the workspace works without `cargo-pgrx` or PostgreSQL development headers.

## Responsibilities

- **Server-side execution entrypoints (`src/lib.rs`)**:
  - `_exec` (`STABLE`) — executes plain `rel R` queries via SPI.
  - `_exec_value` (`STABLE`) — executes composite and single-row queries (`First<R>`, `One<R>`, structs, enums, scalars, etc.), running each staged `QuerySlot` via SPI and returning materialized `JSONB`.
  - `_exec_mod` (`VOLATILE`) and `_exec_mod_count` (`VOLATILE`) — execute `modify` entrypoints returning rows or affected-row counts.
  - `check_schema` (`STABLE`) — verifies a module's referenced schema footprint against `information_schema` and caches verification per `(module_name, content_hash)` so repeated calls do not re-verify.
- **Module loading & caching**: Loads `CompiledModule` JSON from `rpcql.modules` and runs `rpcql-interp` with interpreter limits exposed as `rpcql.*` PostgreSQL GUCs (`rpcql.max_steps`, `rpcql.max_call_depth`, `rpcql.max_ast_nodes`, `rpcql.max_arena_cells`).
- **PostgreSQL version features**: Supports `pg15`–`pg19` (default `pg19`) and `pg_test` for `cargo pgrx test`.

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core), [`rpcql-interp`](../rpcql-interp), [`rpcql-pg`](../rpcql-pg), `pgrx`, and `serde_json` (plus optional [`rpcql-compiler`](../rpcql-compiler) under `pg_test`).
- **Called by**: The `CREATE FUNCTION` wrapper SQL emitted by [`rpcql-pg`](../rpcql-pg) (via [`rpcqlc`](../rpcqlc) `--pg-sql-out`), which in turn is called directly by generated Rust, Go, Python, Java, Kotlin, and TypeScript clients using standard PostgreSQL drivers (`tokio-postgres`, `postgres`, `sqlx`, `pgx`, `psycopg`, JDBC, `pg`).

See [TESTING.md](../TESTING.md) for `cargo-pgrx` setup and test commands.

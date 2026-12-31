# `rpcql-pg`

Pure-Rust PostgreSQL dialect plugin, offline DDL interpreter, SQL lowering, wrapper-SQL code generator, and runtime helpers. It intentionally contains **no TCP client dependencies** (no `postgres`, `tokio-postgres`, or `sqlx`) so it can be embedded cleanly inside the `pgrx` server extension (`rpcql-pg-ext`) and compiled offline.

## Responsibilities

- **Dialect (`src/dialect.rs`)**: Implements `rpcql_core::Dialect` (`PgDialect`) for PostgreSQL scalar types (`int`, `float8`, `numeric`, `text`, `bytea`, `uuid`, `timestamp`, `timestamptz`, `date`, `time`, `interval`, `json`, `jsonb`, `inet`, enums/opaque types) and built-in functions.
- **Offline DDL interpreter (`src/ddl.rs`)**: Uses `sqlparser` to interpret PostgreSQL `CREATE TABLE`, `CREATE TYPE ... AS ENUM`, `ALTER TABLE`, constraints, defaults, and generated columns into a `Catalog` without connecting to a PostgreSQL server.
- **SQL lowering (`src/sql.rs`)**: Lowers `RelGraph` and `ModPlan` into parameterized PostgreSQL SQL (`$1`, `$2`, ... placeholders, `IS DISTINCT FROM` / `NULLS LAST`, window functions/frames, `ON CONFLICT`, `RETURNING`).
- **Wrapper SQL emission (`src/codegen.rs`)**: `emit_sql_wrappers`, `emit_sql_wrappers_with_schema`, and `emit_sql_wrappers_versioned` generate the `rpcql.modules` insert plus typed `CREATE FUNCTION` wrapper definitions (`rpcql.<fn>` or content-hash-versioned `rpcql_<hash12>.<fn>`) that delegate to `rpcql-pg-ext`.
- **Runtime helpers (`src/runtime.rs`, `src/schema.rs`)**: `PgRuntime`, `PgScalar`, JSON argument/value decoders (`decode_query_args_json`, `decode_mod_args_json`, `decode_value`), `PG_INTROSPECT_SQL`, and compatible schema verification (`verify_module_pg_schema`, tolerant of additive unreferenced columns).

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core), [`rpcql-interp`](../rpcql-interp), `sqlparser`, `serde`, and `serde_json`.
- **Used by**:
  - [`rpcql-pg-ext`](../rpcql-pg-ext) — embeds `PgDialect`, `PgRuntime`, SQL lowering, argument decoders, and schema verification inside PostgreSQL.
  - [`rpcqlc`](../rpcqlc) — offline compilation (`--dialect postgres`), `--pg-sql-out` wrapper generation, and `rpcqlc test` (via `rpcqlc/src/pg_test.rs`).
  - [`rpcql-lsp`](../rpcql-lsp) — offline DDL loading and `PgDialect` metadata.

# `rpcql-mysql`

Pure-Rust MySQL / MariaDB dialect plugin, offline DDL interpreter, **plan-only** client-side script runtime, schema verification helpers, and C-ABI shared library (`rlib`, `staticlib`, and `cdylib`).

It intentionally contains **no TCP/network client dependencies**: applications execute the returned SQL strings and parameter lists using their own MySQL driver.

## Responsibilities

- **Dialect & offline DDL interpreter (`src/dialect.rs`, `src/ddl.rs`)**: Implements `rpcql_core::Dialect` (`MysqlDialect`) and uses `sqlparser` to interpret MySQL/MariaDB DDL (`CREATE TABLE`, `AUTO_INCREMENT`, `ENUM`, generated columns, `ALTER TABLE`, backtick-quoted identifiers) into a `Catalog` without connecting to a server.
- **SQL lowering (`src/sql.rs`)**: Lowers `RelGraph` and `ModPlan` into parameterized MySQL SQL (`?` placeholders, backtick quoting, window functions/frames, `ON DUPLICATE KEY UPDATE` / `INSERT IGNORE`; rejects unsupported `RETURNING` and `FULL OUTER JOIN`).
- **Plan-only runtime (`src/runtime.rs`)**:
  - `MysqlRuntime` / `MysqlScalar` implementing `rpcql_core::HostRuntime`.
  - `MysqlPlanner` evaluates a `CompiledModule` via `rpcql-interp` and returns `PlannedSql` (`sql` + typed `params`) for queries and modifications (`None` for dynamic zero-column no-op updates), or `PlannedQueryValue` (`queries` slots + `template` JSON) for composite and single-row queries (with `materialize` to splice executed slot rows back in and enforce `First`/`One` cardinality).
- **Schema verification (`src/schema.rs`)**: `MYSQL_INTROSPECT_SQL` (queries `information_schema.columns`) and `verify_module_mysql_schema` (tolerant of additive unreferenced columns).
- **C ABI (`src/ffi.rs`, `include/rpcql_mysql.h`)**: Exposes `rpcql_mysql_module_load`, `rpcql_mysql_module_free`, `rpcql_mysql_plan_query_json`, `rpcql_mysql_plan_query_value_json`, `rpcql_mysql_plan_mod_json`, `rpcql_mysql_verify_schema_json`, `rpcql_mysql_introspect_sql`, and `rpcql_mysql_string_free`.

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core), [`rpcql-interp`](../rpcql-interp), `sqlparser`, `serde`, and `serde_json`.
- **Used by**:
  - [`rpcqlc`](../rpcqlc) — offline compilation (`--dialect mysql`) and `rpcqlc test` (via `rpcqlc/src/mysql_test.rs`).
  - [`rpcql-lsp`](../rpcql-lsp) — offline DDL loading and `MysqlDialect` metadata.
  - Generated **Rust** MySQL clients directly (via `MysqlPlanner`).
  - Non-Rust runtime wrappers via the `librpcql_mysql` `cdylib` and `include/rpcql_mysql.h`: `go/rpcqlmysql`, `python/rpcqlmysql`, `java/rpcqlmysql` (shared by Java and Kotlin), and `node/rpcqlmysql`.

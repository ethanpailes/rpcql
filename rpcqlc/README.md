# `rpcqlc`

Standalone offline compiler and query test-runner CLI for `rpcql`.

## Responsibilities

- **`rpcqlc compile` (`src/main.rs`)**:
  - Loads a schema from `--ddl` SQL file(s) or `--schema-json` using the chosen `--dialect` (built-in `sqlite`, `postgres`, `mysql`, or any custom dialect name paired with `--backend <path>` via `src/registry.rs` / `BackendRegistry`).
  - Compiles the entry `.rpcql` file and its transitive module graph offline via `rpcql-compiler::compile_with_loader`.
  - Emits `interface.json` (`--interface-out`, defaulting to stdout), the serialized `CompiledModule` artifact (`--module-out`), and — for PostgreSQL — `CREATE FUNCTION` wrapper SQL (`--pg-sql-out`, optionally content-hash versioned via `--pg-versioned` or placed in a custom `--pg-schema`).
- **`rpcqlc test` (`src/main.rs`, `src/pg_test.rs`, `src/mysql_test.rs`)**:
  - Discovers and compiles `suite` tests (including standalone `*_test.rpcql` files) into a `CompiledTestPlan` via `rpcql-compiler::compile_for_tests`.
  - Executes each test case in an isolated database snapshot:
    - **SQLite**: delegates to `rpcql_sqlite::run_test_plan` (in-memory, `SAVEPOINT` rollback).
    - **PostgreSQL** (`src/pg_test.rs`): connects via `postgres` (`--db-url`), runs inside a rolled-back transaction with a temporary schema and nested `SAVEPOINT`s (does not require `rpcql-pg-ext`).
    - **MySQL / MariaDB** (`src/mysql_test.rs`): connects via `mysql` (`--db-url`), creates and drops a temporary database with `FOREIGN_KEY_CHECKS = 1` and `SAVEPOINT` rollback per case.
- **`rpcqlc explain` (`src/explain.rs`)**:
  - Compiles the entry module graph, decodes `--args` / `--args-file` (positional JSON array or named JSON object), evaluates the script phase, and prints the lowered SQL and bound parameters (including all slots of composite queries and no-op `modify` updates).
  - Unless `--sql-only` is set, runs `EXPLAIN` against the target engine (`EXPLAIN QUERY PLAN` via `rpcql_sqlite::explain_query_plans` for SQLite; `EXPLAIN` inside a rolled-back transaction via `postgres` for PostgreSQL; tabular `EXPLAIN` via `mysql` for MySQL/MariaDB).

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core), [`rpcql-compiler`](../rpcql-compiler), [`rpcql-interp`](../rpcql-interp), [`rpcql-sqlite`](../rpcql-sqlite), [`rpcql-pg`](../rpcql-pg), and [`rpcql-mysql`](../rpcql-mysql) (plus `clap`, `serde_json`, `postgres`, and `mysql` — keeping TCP test-runner clients out of `rpcql-pg` and `rpcql-mysql`).
- **Invoked by (as a subprocess)**:
  - [`rpcql`](../rpcql) for `check`, `gen`, `test`, and `explain`.
  - [`rpcql-gen`](../rpcql-gen) when given a `.rpcql` source file instead of `--interface-json`.
  - External / third-party code generators consuming `interface.json` and `--module-out`.

See [TESTING.md](../TESTING.md) for `rpcql test` details.

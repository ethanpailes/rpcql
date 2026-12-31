# `rpcql`

Top-level project orchestrator CLI (and small configuration library) for working with `rpcql` projects. This is the only binary most users need to invoke directly.

## Responsibilities

- **Project configuration (`src/config.rs`, library target)**: Discovers and parses `rpcql.toml` (`dialect` string, optional `backend` executable path for external JSONL drivers, `schema`, `entry`, `[codegen]`, PostgreSQL wrapper options) from a directory or nested file path.
- **Project CLI (`src/main.rs`, gated behind the default `cli` feature)**:
  - `rpcql init` — scaffolds `rpcql.toml` and `rpcql/queries.rpcql`.
  - `rpcql gen` (and `--check`) — compiles the entry module graph and generates typed client code into a staged output tree (plus PostgreSQL `CREATE FUNCTION` wrapper SQL when configured), removing stale generated files while refusing to overwrite handwritten files.
  - `rpcql check` — type-checks and compiles all queries without writing generated output.
  - `rpcql test [filter] [--db-url <url>]` — runs `suite` query tests (also reads `RPCQL_TEST_DB_URL`).
  - `rpcql explain <entry> [--args <json> | --args-file <path>] [--sql-only] [--db-url <url>]` — lowers a `query` or `modify` entry point to SQL (with bound parameters) and, unless `--sql-only` is passed, runs `EXPLAIN` against the database (in-memory from `schema` by default for SQLite; via `--db-url`, `RPCQL_DB_URL`, or `DATABASE_URL` for PostgreSQL/MySQL).

## Interactions with other crates

`rpcql` intentionally has **zero `rpcql-*` Cargo dependencies**. It coordinates the toolchain strictly by invoking sibling binaries (resolved next to `rpcql`, then `PATH`, or via `--rpcqlc` / `--rpcql-gen`):

- **Shells out to**:
  - [`rpcqlc`](../rpcqlc) for `check`, `gen`, `test`, and `explain`.
  - [`rpcql-gen`](../rpcql-gen) for client code generation during `gen`.
- **Used by**:
  - [`rpcql-lsp`](../rpcql-lsp) depends on `rpcql` with `default-features = false` (library only, no `clap`) to reuse `rpcql.toml` discovery and parsing.

## Key files

- `src/config.rs` — `rpcql.toml` schema, discovery, and path resolution.
- `src/lib.rs` — library entrypoint re-exporting `config`.
- `src/main.rs` — `init`, `gen`, `check`, and `test` CLI commands.

# `rpcql-gen`

Standalone, multi-language code generator CLI that emits minimal, typed client shims for `rpcql` modules.

## Responsibilities

- **Generic front-end (`src/main.rs`, `src/interface.rs`, `src/backend.rs`, `src/config.rs`)**:
  - Reads `interface.json` either from `--interface-json` (plus `--module-in` for embedded SQLite/MySQL modules) or by invoking `rpcqlc` on a `.rpcql` source file.
  - Supports single-module output (`-o` / stdout), multi-module directory output (`--out-dir`), and `rpcql-gen.toml` overrides (e.g. custom type mappings).
  - Normalizes composite and single-row `query` return types (`normalize_interface`), synthesizing named `output_only` row structs for inline records/relations and mapping relation cardinality (`Many` / `Optional` / `One`) before handing off to language backends. Plain top-level `rel R` queries stay on their direct fast path. Returning `modify` entry points likewise read `InterfaceModReturn::Rows.cardinality` (`Many` / `Optional` / `One`, omitted in JSON when `"many"`) to emit list, optional, or single-row returns across all six languages for `sqlite` and `postgres`.
- **Language backends** (each supporting `sqlite`, `postgres`, and `mysql`):
  - `src/rust/` — Rust (`rusqlite`, `tokio-postgres`, `postgres`, `sqlx`, driver-agnostic MySQL).
  - `src/go/` — Go (`rpcql-sqlite`, `pgx`, `database-sql`).
  - `src/python/` — Python (`rpcql-sqlite`, `psycopg`, `psycopg-async`, `dbapi`).
  - `src/java/` — Java (`rpcql-sqlite`, `jdbc`).
  - `src/kotlin/` — Kotlin (`rpcql-sqlite`, `jdbc`).
  - `src/typescript/` — TypeScript (`rpcql-sqlite`, `pg`, `mysql2`).

## Interactions with other crates

`rpcql-gen` intentionally has **zero `rpcql-*` Cargo dependencies**. It works strictly from `rpcqlc`'s public `interface.json` (and `.rpcqlc` JSON blob when embedding modules) so it has no privileged access beyond what any third-party code generator can use:

- **Shells out to**: [`rpcqlc`](../rpcqlc) when invoked with a `.rpcql` source path.
- **Invoked by**: [`rpcql`](../rpcql) during `rpcql gen` (or directly by users/build scripts).
- **Generated code targets**: [`rpcql-sqlite`](../rpcql-sqlite) / [`rpcql-mysql`](../rpcql-mysql) (directly in Rust, or via `go/`, `python/`, `java/`, and `node/` C-FFI wrappers) and the SQL wrapper functions emitted by [`rpcql-pg`](../rpcql-pg) / executed by [`rpcql-pg-ext`](../rpcql-pg-ext).

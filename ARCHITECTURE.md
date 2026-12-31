# rpcql Architecture

This document outlines the Rust workspace layout, crate boundaries, engine-plugin traits, intermediate representations, serialized artifact formats, and implementation roadmap for **rpcql**. For the language specification, see [SYNTAX.md](./SYNTAX.md) and [SEMANTICS.md](./SEMANTICS.md). For the high-level vision, see [README.md](./README.md).

---

## 1. End-to-End Pipeline

rpcql separates **offline compilation** (no database connection required) from **two-stage query execution** (script phase followed by query phase):

```text
  COMPILE TIME (offline, `rpcqlc`)
  --------------------------------
  DDL (.sql) or schema.json ──► Dialect::load_schema ──► Catalog
                                                            │
  entry .rpcql (+ imported modules via ModuleLoader)
        ──► Lexer/Parser ──► Module Graph / Cycle Check ──► Typechecker ◄── Catalog
                                         │
                                         ▼
                                    Lowering
                        ┌────────────────┴────────────────┐
                        ▼                                 ▼
                 interface.json                    CompiledModule
              (for code generators)       (ScriptIr + schema + footprint)
                                                          │
                                       (optional, PG) ────┴──► generated .sql
                                                               (rpcql.modules + wrappers)

  RUNTIME (in host app / SQLite wrapper / Postgres pgrx extension)
  ----------------------------------------------------------------
  CompiledModule + RPC args ──► Verify schema (once per content hash)
                                     │
                                     ▼
                          Interpreter<R: HostRuntime>
                                     │
                                     ▼
                          (RelIr, Vec<R::Scalar>)
                                     │
                                     ▼
                  Column pruning + Dialect::lower_to_sql
                                     │
                                     ▼
                   Parameterized SQL + bound params ──► DB Engine
```

**Key properties**:
- The compiler never requires a live database connection.
- Runtime crates (`rpcql-sqlite`, `rpcql-pg-ext`) do **not** need to re-parse `.rpcql`, re-run typechecking, or re-parse DDL at query time.
- Cross-stage captured values (`S`, `Maybe<S>`, `List<S>`, `List<Maybe<S>>`) remain structured `R::Scalar` parameters all the way to the database driver/SPI — never interpolated into SQL text.
- Captured `\T -> U` callbacks are eliminated via capture-avoiding AST substitution during the script phase, so `RelIr` contains **no** callbacks when handed to a SQL/relational-algebra backend.

---

## 2. Cargo Workspace Layout

```text
rpcql/
├── Cargo.toml                  # workspace root (excludes `fuzz` and `rpcql-pg-ext`)
├── README.md
├── SYNTAX.md
├── SEMANTICS.md
├── ARCHITECTURE.md
├── TESTING.md
├── rpcql-core/                 # Shared types, Catalog & schema diff, Dialect & HostRuntime traits,
│                               #   RelIr, column pruning, SHA-256 hashing (`sha2`),
│                               #   ScriptIr / CompiledModule, InterfaceSchema (serde)
├── rpcql-compiler/             # Lexer, parser, AST, pretty-printer, HM typechecker,
│                               #   projection/footprint analysis, lowering, interface.json emitter
├── rpcql-interp/               # Generic script-phase interpreter: Interpreter<R: HostRuntime>
├── rpcql-sqlite/               # SQLite Dialect + SQL emitter + rusqlite runtime wrapper
├── rpcql-pg/                   # Pure-Rust Postgres Dialect + DDL loader + SQL emitter + codegen
├── rpcql-pg-ext/               # pgrx Postgres extension (thin shell over rpcql-pg + rpcql-interp)
├── rpcqlc/                     # `rpcqlc` offline compiler binary
└── fuzz/                       # Standalone `cargo-fuzz` package (AST round-trip fuzzing)
```

### Crate Dependency Graph

```text
                  ┌──────────────┐
                  │  rpcql-core  │
                  └──────▲───────┘
        ┌────────────────┼────────────────┐
        │                │                │
┌───────┴───────┐ ┌──────┴───────┐        │
│rpcql-compiler │ │ rpcql-interp │        │
└───────▲───────┘ └──▲────────▲──┘        │
        │            │        │           │
        │   ┌────────┴───┐    │     ┌─────┴──────┐
        │   │rpcql-sqlite│    │     │  rpcql-pg  │
        │   └──────▲─────┘    │     └──▲──────▲──┘
        │          │          │        │      │
        └──────────┼──────────┼────────┘      │
                   │          │               │
            ┌──────┴──────┐ ┌─┴───────────────┴─┐
            │   rpcqlc    │ │   rpcql-pg-ext    │
            │  (rpcqlc)   │ │  (pgrx, SPI)      │
            └─────────────┘ └───────────────────┘
```

- **`rpcql-interp` depends only on `rpcql-core`**, keeping runtime embeddings small (no parser/typechecker dependency unless a host explicitly adds `rpcql-compiler` for runtime compilation).
- **`rpcql-pg` is pure Rust** with no `pgrx` dependency, so `rpcqlc` never requires PostgreSQL headers or `cargo-pgrx` to build. (If a client-side Postgres runtime using `tokio-postgres`/`sqlx` is added later — e.g. for managed Postgres services that restrict custom extensions — it can reuse `rpcql-pg` and `rpcql-interp` directly.)
- **`rpcql-pg-ext` is in `workspace.exclude`** (with its own `Cargo.lock`) so plain `cargo build` and `cargo test` succeed without `cargo-pgrx` or a local PostgreSQL toolchain. See [TESTING.md](./TESTING.md) for extension setup.

---

## 3. Engine Extension Model

Engine "plugins" are **compile-time Rust crates** wired in via traits and Cargo feature flags (rather than runtime `.so` dynamic loading), avoiding Rust's unstable ABI.

To cleanly separate offline compilation from script-phase execution, the host contract is split into two traits in `rpcql-core`:

### 3.1 `Dialect` (Compile-Time, Pure)

Implemented by each backend (`rpcql-sqlite`, `rpcql-pg`, and a tiny mock dialect for compiler unit tests). Requires no database connection.

- **Scalar types**: Catalog of supported scalar type names (lowercase, including required `bool` and `int`), literal compatibility rules, `==`/orderability support, numeric/arithmetic operator signatures, and the result type of `avg`.
- **Schema loading**: Converts backend DDL scripts into a canonical `Catalog` (mapping table names to structural `RecordType`s with nullable columns represented as `Maybe<T>`).
- **Host functions**: Type signatures of engine-provided scalar functions (e.g. `lower`, `like`, `coalesce`, `now`) and any engine-specific aggregate functions.
- **SQL lowering**: Lowers `(RelIr, param_metadata)` into parameterized SQL matching the target dialect (placeholder syntax, `NULLS FIRST`/`NULLS LAST`, `IN (...)` vs. `= ANY(...)`, `FALSE` for empty `in []`, `WITH` CTEs, identifier quoting, etc.).

### 3.2 `HostRuntime` (Script-Phase Execution)

Parameterizes the generic interpreter `Interpreter<R: HostRuntime>` in `rpcql-interp`.

- **`type Scalar: Clone + PartialEq`**: Represents non-`unknown` scalar values for the host engine (core `bool`, `int`, `float`, `string`, plus engine-specific or opaque types such as `uuid`, `timestamp`, `numeric`, `jsonb`).
- **Literal conversion**: Converts typed literal IR values into `Self::Scalar`.
- **Scalar operations**: Evaluates unary/binary operators (`+`, `-`, `*`, `/`, `%`, unary `-`, `cmp`) on non-`unknown` `Self::Scalar` values. Opaque types (e.g. `uuid`, `jsonb`) that scripts only pass through as parameters simply don't register script-side arithmetic/ordering in `Dialect` and travel untouched to bound query parameters.
- **Centralized language semantics**: `Maybe<T>` flattening, Kleene 3-valued logic (`&&`, `||`, `!`, `??`, `is_unknown`, `in`), `struct`/`enum`/`List`/`tuple`, non-null arena pointers (`*T`, `&e`, `*e`), `match` + guards, `if let`, `let ... else`, control flow, callback beta-reduction, and execution budgets are all implemented **once** in `rpcql-interp`. Backends never reimplement 3VL or staging.

---

## 4. Core Intermediate Representations

### 4.1 `ScriptIr` and `CompiledModule`

- `rpcql-compiler` lowers the typechecked AST into a **typed, name-resolved `ScriptIr`** (local bindings resolved to numeric IDs, patterns checked for exhaustiveness, `Maybe<T>` flattening applied, `typeof(e)` resolved, doc comments extracted).
- `rpcql-interp` initially executes `ScriptIr` via a **tree-walking evaluator**. Scripts are short-lived and tiny relative to database queries, so tree-walking minimizes complexity; `ScriptIr` can later be swapped for a bytecode VM behind `CompiledModule` without changing any other crate.
- `CompiledModule` bundles the lowered `ScriptIr` for all `fn` and `query` items, referenced `struct`/`enum` metadata, the resolved dialect identifier, the **full** compile-time `schema` (`Catalog`), and the **`referenced_schema`** footprint (only tables and columns reachable from the module's queries). `CompiledModule::content_hash()` computes a deterministic SHA-256 hex digest over its canonical JSON serialization using the `sha2` crate.
- **Explicit top-level projections**: `rpcql-compiler` enforces that every top-level `query` returns an explicitly projected column list (constructed via a record literal in `map`, `group_by`, `aggregate`, or a projecting `join`, optionally followed by projection-preserving ops). Unprojected table scans (`SELECT *`) are allowed in intermediate expressions and helper `fn`s, but rejected at top-level query entry points.

### 4.2 `RelIr` (Query IR)

`RelIr` is the canonical, callback-free relational algebra DAG produced by `Interpreter<R>`:
- **Nodes**: `Scan(table)`, `Filter`, `Map`, `Join` (`Inner`, `Left`, `Right`, `Outer`, `Cross`), `GroupBy`, `Aggregate`, `Sort`, `Limit`, `Offset`, `Distinct`, `SetOp` (`Union`, `UnionAll`, `Intersect`, `Except`).
- **Expressions (`ScalarIr`)**: Column references (tagged with fresh internal row/binding IDs to avoid capture/name collisions), `Param(usize)` (indexing into the companion `Vec<ParamValue<R::Scalar>>`, covering single scalars, `unknown`, and scalar lists for `in`), literals, `If` (`CASE WHEN`), `Coalesce` (`??`), `In`, `IsUnknown`, operators, scalar function calls, and aggregate calls.
- **Hygiene & beta-reduction**: Each `\p -> qexpr` assigns fresh internal IDs to its parameters. Calling `cb(arg)` substitutes `arg`'s `ScalarIr` for `cb`'s parameter IDs during the script phase (inlining / call-by-name).
- **Variable reuse / CTEs**: `RelIr` is stored as a DAG (or arena of nodes indexed by `RelId`), so repeated references to the same `rel` variable share a node ID. The SQL emitter may inline the node or emit a `WITH` CTE.
- **Column pruning**: Before lowering to SQL, `rpcql_core::compute_needed_cols` walks `RelIr` backwards from the root to drop unreferenced columns from `Scan` and intermediate subqueries (preserving all columns across `Distinct` and deduplicating set ops). Both `rpcql-sqlite` and `rpcql-pg` use this pass so dropping an unused column on a live database does not break SQL execution.
- **Budgets**: `Interpreter<R>` enforces configurable **step**, **recursion-depth**, **`RelIr`/`ScalarIr` node-count**, and **pointer-arena-cell** budgets, returning a script-phase runtime error before touching the database if any limit is exceeded.

---

## 5. Offline Schema Loading & Runtime Verification

`rpcqlc` accepts schema definitions via:

1. **SQLite DDL**: Using `rusqlite` (bundled), executes the DDL script against `Connection::open_in_memory()` and calls `introspect_connection` (`sqlite_master` + `PRAGMA table_info(...)`). This stays completely offline, matches SQLite's exact DDL semantics, and is reused at runtime for live schema verification.
2. **Postgres DDL**: Pure-Rust offline DDL interpreter using `sqlparser-rs` (`PostgreSqlDialect`) that replays `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, and `CREATE TYPE ... AS ENUM` (mapped to `text`) into a `Catalog` without a database connection. It shares its type-name mapping with live `pg_catalog` introspection (`PG_INTROSPECT_SQL`). Schema qualifiers are currently normalized to unqualified table names (e.g. `public.users` → `users`), and same-name collisions across schemas within the same DDL are rejected.
3. **Canonical `schema.json`**: A dialect-independent JSON representation of `Catalog`, validated against `FORMAT_VERSION` on load.

### Runtime Schema Verification

To catch schema drift without breaking rolling deployments, runtimes verify `module.referenced_schema` against the live database using a single compatibility check (`Catalog::verify_against`):

- **Allowed**: Extra tables in the database, extra columns on existing tables (`ALTER TABLE ... ADD COLUMN`), changes to unreferenced tables/columns, and safe nullability narrowing (`Maybe<T>` → `T`, e.g. `SET NOT NULL`).
- **Rejected (fail-fast)**: Missing tables, missing referenced columns, incompatible base types, and unsafe nullability widening (`T` → `Maybe<T>`).
- **Full-schema diagnostic hint**: On PostgreSQL mismatch, the error path also diffs the full `module.schema` against `pg_catalog` and notes any additional differences to help spot offline DDL-interpreter misalignment (with zero extra work on the happy path).

---

## 6. Serialized Artifacts & Versioning

Every serialized artifact includes a top-level integer `format_version` field from day one.

> **Versioning policy**: All formats start at **`format_version: 0`**. While in version 0 (pre-release), schemas and encodings may break freely without backwards compatibility or migration paths. Strict backwards-compatibility guarantees begin at version 1.

| Artifact | Producer → Consumer | Purpose |
| --- | --- | --- |
| `schema.json` | User/tooling → `rpcqlc` | Optional canonical table catalog input |
| `interface.json` | `rpcqlc` → code generators | Resolved public interface: every `query` (name, `///` docs, params, concrete return `rel R`) plus all referenced `struct`s and `enum`s (including field/variant types and `///` docs) |
| `CompiledModule` | `rpcqlc` → `rpcql-sqlite` / `rpcql-pg-ext` | Serialized, pre-typechecked `ScriptIr`, dialect tag, full `schema`, and `referenced_schema` (identified by SHA-256 `content_hash()`) |
| `*.sql` (optional, PG) | `rpcqlc` → Postgres database | Inserts the module into `rpcql.modules (name, content_hash, format_version, payload)` and emits typed `CREATE OR REPLACE FUNCTION ... RETURNS TABLE(...)` wrappers referencing `rpcql._exec` (in `rpcql` or, with `--pg-versioned`, `rpcql_<hash12>`) |

*(For `CompiledModule`, `serde` with JSON is convenient during early debugging, and a compact binary encoding like `postcard` can be added once stabilized.)*

---

## 7. Engine Integrations

### 7.1 `rpcql-sqlite` (Embedded Rust Library)

- Exposes `SqliteRunner` wrapping `rusqlite::Connection` that executes named `query` entry points from a `CompiledModule`.
- Checks `format_version`, `dialect == "sqlite"`, and `referenced_schema` against the open connection once per module `content_hash` (with an explicit `verify_schema` method).
- Prunes unread columns via `compute_needed_cols` and emits `?1, ?2, ...` positional parameters, `IN (?1, ?2, ...)` (`0` for empty `in []`), `LIMIT -1 OFFSET` for bare `offset`, `NULLS FIRST`/`NULLS LAST`, and `WITH` CTEs.
- Since SQLite does not have stored procedures, applications invoke queries directly through the Rust crate (or generated typed wrappers backed by it).

### 7.2 `rpcql-pg` + `rpcql-pg-ext` (PostgreSQL Extension)

- Built on **[`pgrx`](https://github.com/pgcentralfoundation/pgrx)** (pinned to `0.20.1`, `pg15`–`pg19` features, default `pg19`).
- Stores compiled modules in `rpcql.modules (name, content_hash, format_version, payload)` with `PRIMARY KEY (name, content_hash)` (`ON CONFLICT DO NOTHING`) so older module versions remain intact during rollouts.
- Exposes `rpcql._exec(module_name, content_hash, query_name, args)` and `rpcql.check_schema(module_name, content_hash)` (which forces a live re-check and updates/evicts the cache).
- **Transaction-safe per-backend cache**: `rpcql-pg-ext` caches verified, deserialized `Rc<CompiledModule>` entries in a `thread_local!` keyed by `(name, content_hash)` lazily on first use (not in `_PG_init()`, which has no database connection under `shared_preload_libraries`). Entries stay in `pending` until `PgXactCallbackEvent::Commit` and are discarded on `Abort` so rolled-back transactions cannot poison the cache.
- **Typed parameter binding & budgets**: `rpcql-pg` prunes unread columns, emits `$1, $2, ...` placeholders with `CAST($k AS <PG_TYPE>)` for non-primitive scalars and `Maybe<T>` parameters, `CAST($k AS <PG_TYPE>[])` for `= ANY(...)` (`FALSE` for empty `in []`), casts `text`-mapped columns (including PostgreSQL `ENUM`s and `varchar`) to `TEXT` at scan time so `TEXTOID` SPI bindings work uniformly with no `unsafe`, and decodes PostgreSQL `\x...` `bytea` hex strings. `_PG_init()` registers `Userset` GUCs (`rpcql.max_steps`, `rpcql.max_call_depth`, `rpcql.max_ast_nodes`, `rpcql.max_arena_cells`).
- **Generated wrappers & rollout versioning**: Because `rpcql` scripts can produce dynamic query shapes (loops/branches), `rpcqlc --pg-sql-out` generates `.sql` `CREATE OR REPLACE FUNCTION` wrappers delegating to `rpcql._exec` and returning typed rows matching `RETURNS TABLE(...)`. Passing `--pg-versioned` places wrappers in a content-hash schema `rpcql_<hash12>` so old and new return shapes can coexist side-by-side without `DROP FUNCTION` downtime.

---

## 8. Implementation Status

All four initial roadmap stages are implemented:

1. **Stage 1 — `rpcql-core` + `rpcql-compiler` (done)**: Types, `Catalog` + compatibility diffing, `Dialect`, `HostRuntime`, `RelIr`, column pruning, SHA-256 hashing (`sha2`), `ScriptIr`, `InterfaceSchema` (`format_version: 0`), lexer/parser/AST/pretty-printer (with `proptest` and `cargo-fuzz` round-trip targets), HM typechecker, explicit top-level projection enforcement, `referenced_schema` collection, lowering, and `interface.json` emission.
2. **Stage 2 — `rpcql-interp` (done)**: Generic `Interpreter<R: HostRuntime>` with Kleene 3VL, `in`, non-null arena pointers, `match` + guards, `if let`, `let ... else`, capture-avoiding callback beta-reduction, and step/recursion/AST-node/arena-cell budgets.
3. **Stage 3 — `rpcql-sqlite` + `rpcqlc` (done)**: SQLite `Dialect`, shared column pruning, `SqliteRunner` with live schema verification, and `rpcqlc` CLI (`--dialect sqlite|postgres`, `--ddl`, `--schema-json`, `--interface-out`, `--module-out`, `--pg-sql-out`, `--pg-versioned`).
4. **Stage 4 — `rpcql-pg` + `rpcql-pg-ext` (done)**: Pure-Rust Postgres `Dialect` (`sqlparser-rs` DDL interpreter, typed SQL lowering, `bytea` hex decoding, `pg_catalog` verification, versioned wrapper codegen) and `pgrx 0.20.1` extension verified against PostgreSQL 19.

---

## 9. Deferred Implementation Decisions

- Final binary wire format for `CompiledModule` (currently `serde_json` for inspectability; evaluate `postcard` later).
- Exact CTE materialization heuristic for shared `RelIr` nodes (currently every shared non-`Scan` node with refcount ≥ 2 becomes a `WITH` CTE).
- Straight-line `LANGUAGE SQL` fast-path emission for non-dynamic Postgres queries.
- Optional client-side Postgres runtime crate (`tokio-postgres`/`sqlx`) for managed Postgres deployments without custom extensions.
- Schema-qualified `import schema::<ns>::<table>;` syntax for disambiguating identically named tables across Postgres schemas.
- Code generators consuming `interface.json` (e.g. Rust/TypeScript/Go client stubs).

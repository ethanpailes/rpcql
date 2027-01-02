# rpcql Architecture

This document outlines the Rust workspace layout, crate boundaries, engine-plugin model, intermediate representations, serialized artifact formats, runtime integrations, and tooling for **rpcql**. For the language specification, see [SYNTAX.md](./SYNTAX.md) and [SEMANTICS.md](./SEMANTICS.md). For the external backend protocol, see [BACKEND_PROTOCOL.md](./BACKEND_PROTOCOL.md). For the high-level vision, see [README.md](./README.md).

---

## 1. End-to-End Pipeline

rpcql separates **offline compilation** (no database connection required) from **two-stage execution** (script phase followed by database phase):

```text
  PROJECT CLI (`rpcql` orchestrates `rpcqlc` + `rpcql-gen` via `rpcql.toml`)
  --------------------------------------------------------------------------
  rpcql init | gen | check | test | explain

  COMPILE TIME (offline, `rpcqlc compile`)
  ----------------------------------------
  DDL (.sql) or schema.json ──► Backend / Dialect::load_schema_ddl ──► Catalog
                                                                          │
  entry .rpcql (+ imported modules via ModuleLoader)
        ──► Lexer/Parser ──► Module Graph / Cycle Check ──► Typechecker ◄── Catalog
                                         │                      (+ Capabilities)
                                         ▼
                              Analysis & Lowering
                        ┌────────────────┴────────────────┐
                        ▼                                 ▼
                 interface.json                    CompiledModule (.rpcqlc)
         (for `rpcql-gen` / 3rd-party)       (ScriptIr + schema + footprint)
                                                          │
                                 (optional, PG) ──────────┴──► generated .sql
                                                               (rpcql.modules + wrappers)

  RUNTIME (host app via `rpcql-sqlite` / `rpcql-mysql` / `rpcql-pg-ext` or C ABI)
  -------------------------------------------------------------------------------
  CompiledModule + RPC args ──► Verify referenced_schema (once per content hash)
                                     │
                                     ▼
                          Interpreter<R: HostRuntime>
                                     │
                  ┌──────────────────┼──────────────────┐
                  ▼                  ▼                  ▼
           RelGraph (rel)    EvalValueOutput        ModPlan
          (single query)    (ResultTemplate +    (insert/update/
                             0..N RelGraphs)    update_from_join/delete/noop)
                  └──────────────────┼──────────────────┘
                                     ▼
                  Column pruning + Dialect::lower_*_to_sql
                                     │
                                     ▼
                   Parameterized SQL + bound params ──► DB Engine
```

**Key properties**:
- Compilation never requires a live database connection.
- Runtime crates (`rpcql-sqlite`, `rpcql-mysql`, `rpcql-pg-ext`) do **not** re-parse `.rpcql`, re-run typechecking, or re-parse DDL at query time.
- Cross-stage captured values (`S`, `Maybe<S>`, `List<S>`, `List<Maybe<S>>`) remain structured `R::Scalar` parameters all the way to the database driver/SPI — never interpolated into SQL text.
- Captured `\T -> U` callbacks are eliminated via capture-avoiding AST substitution during the script phase, so `RelGraph` and `ModPlan` contain **no** callbacks when handed to a SQL backend.
- `suite` test blocks are excluded from production `CompiledModule` output and do not affect `content_hash`.

---

## 2. Repository & Workspace Layout

```text
rpcql/
├── Cargo.toml                  # workspace root (edition 2024)
├── README.md                   # high-level overview (human-authored)
├── SYNTAX.md                   # lexical & EBNF grammar
├── SEMANTICS.md                # staging, type system, operations, and test suites
├── ARCHITECTURE.md             # this file
├── BACKEND_PROTOCOL.md         # JSONL subprocess protocol for external backends
├── TESTING.md                  # local PG/MariaDB/SQLite test setup
├── rpcql-core/                 # Shared types, Catalog & schema diff, Dialect, Capabilities,
│                               #   HostRuntime, Backend & BackendRegistry, SubprocessBackend,
│                               #   ScriptIr, RelGraph, ModPlan, CompiledModule, CompiledTestPlan,
│                               #   InterfaceSchema, column pruning, SHA-256 hashing (`sha2`)
├── rpcql-compiler/             # Lexer, parser, AST, pretty-printer, ModuleLoader, HM typechecker,
│                               #   exhaustiveness, projection/footprint analysis, SemanticIndex,
│                               #   lowering, interface.json emitter, suite compilation
├── rpcql-interp/               # Generic script-phase interpreter: Interpreter<R: HostRuntime>
├── rpcql-sqlite/               # SQLite Dialect + SQL emitter + rusqlite runner + C ABI + test runner
├── rpcql-pg/                   # Pure-Rust Postgres Dialect + DDL loader + SQL emitter + wrapper codegen
├── rpcql-pg-ext/               # pgrx Postgres extension (excluded from workspace; own Cargo.lock)
├── rpcql-mysql/                # Pure-Rust MySQL & MariaDB Dialects + DDL loader + SQL emitter +
│                               #   MysqlPlanner + C ABI (no TCP client dependency)
├── rpcqlc/                     # Offline compiler, `suite` test runner (PG/MySQL/SQLite), & `explain` CLI
├── rpcql-gen/                  # Standalone code generator (zero `rpcql-*` deps; 6 languages)
├── rpcql/                      # Top-level project CLI (`rpcql.toml` orchestrator; zero `rpcql-*` deps)
├── rpcql-lsp/                  # Language server (`lsp-server` / `lsp-types`)
├── {go,java,node,python}/      # Thin FFI wrappers (`rpcqlsqlite` and `rpcqlmysql`) over the C ABIs
├── examples/                   # 18 car-dealership RPC microservice examples (6 langs × 3 dialects)
└── fuzz/                       # Standalone `cargo-fuzz` package (excluded from workspace)
```

Each crate also has its own `README.md` describing its responsibilities and interactions with sibling crates.

### Key Dependency Boundaries

- **`rpcql-interp` depends only on `rpcql-core`**, keeping runtime embeddings small (no parser or typechecker).
- **`rpcql-pg` is pure Rust** with no `pgrx` or TCP client dependency, so `rpcqlc` and `rpcql-lsp` never require PostgreSQL headers or `cargo-pgrx` to build.
- **`rpcql-mysql` is pure Rust** with no TCP client dependency — it compiles DDL offline, lowers SQL for both `mysql` and `mariadb`, and acts as a client-side SQL planner (`MysqlPlanner`) paired with whatever MySQL/MariaDB driver the host application uses.
- **`rpcql-gen` has zero `rpcql-*` dependencies**: it shells out to `rpcqlc` to produce `interface.json` (and `.rpcqlc` for client-side dialects) so third-party code generators have the exact same capabilities as the built-in one.
- **`rpcql` has zero `rpcql-*` dependencies**: it reads `rpcql.toml` and orchestrates `rpcqlc` and `rpcql-gen` as subprocesses.
- **`rpcql-pg-ext`, `fuzz`, and `examples/rust/*/car-dealership` are excluded from the workspace** so plain `cargo build` and `cargo test` work without `cargo-pgrx` or example dependencies.

---

## 3. Engine Extension Model

Backends are registered in a **string-keyed `BackendRegistry`** in `rpcql-core` behind the `Backend` trait:

- **In-process built-ins**: `sqlite` (`SqliteDialect`), `postgres` (`PgDialect`), `mysql` (`MysqlDialect`), and `mariadb` (`MariadbDialect`) implement `Backend` directly in Rust.
- **External backends**: `SubprocessBackend` implements the same `Backend` trait by spawning a configured executable (`backend = "<path>"` in `rpcql.toml` or `--backend <path>`) and speaking **JSONL RPC (protocol version `1`)** over `stdin`/`stdout`. This avoids Rust's unstable ABI and `.so`/DLL loading headaches; see [BACKEND_PROTOCOL.md](./BACKEND_PROTOCOL.md).

The compile-time and script-execution contract is split into two traits in `rpcql-core`:

### 3.1 `Dialect` & `Capabilities` (Compile-Time, Pure)

Requires no database connection. Supplies:
- **Scalar types**: Lowercase type names (including required `bool` and `int`), literal compatibility, `==`/orderability, numeric/arithmetic operator signatures, `avg` return type, and `can_cast(from, to)`.
- **`Capabilities`**: Compile-time feature flags checked by both `rpcql-compiler` and `rpcql-lsp` (all default to `true`): `returning`, `full_outer_join`, `targeted_on_conflict`, `framed_ranking_windows`, `row_locking`, `row_lock_share_modifiers`, and `row_lock_outer_join`.
- **Schema loading**: Converts backend DDL into a canonical `Catalog` (mapping tables to `RecordType`s with nullable columns as `Maybe<T>`, `DEFAULT` and `GENERATED ALWAYS` flags, and custom type names such as PostgreSQL `ENUM`s).
- **Host functions**: Type signatures for engine-provided scalar functions and custom aggregates.
- **SQL lowering**: Lowers `RelGraph` and `ModPlan` into parameterized `SqlQuery` strings matching the target dialect (placeholder syntax, `NULLS FIRST`/`NULLS LAST`, `IN (...)` vs. `= ANY(...)`, `WITH` CTEs, identifier quoting, row locking clauses, etc.).

### 3.2 `HostRuntime` (Script-Phase Execution)

Parameterizes `Interpreter<R: HostRuntime>` in `rpcql-interp`:
- **`type Scalar: Clone + PartialEq`**: Non-`unknown` scalar values (core primitives plus engine-specific/opaque types such as `uuid`, `timestamptz`, `numeric`, `jsonb`).
- **Literal conversion, scalar ops, and `eval_cast`**: Evaluates literals, unary/binary operators, comparisons, and `cast(expr, T)` on non-`unknown` scalars.
- **Centralized language semantics**: `Maybe<T>` flattening, Kleene 3VL (`&&`, `||`, `!`, `??`, `is_unknown`, `in`), `struct`/`enum`/`List`/tuple, non-null arena pointers (`*T`, `&e`, `*e`), `match` + guards, `if let`, `let ... else`, control flow, callback beta-reduction, and execution budgets are implemented **once** in `rpcql-interp`.

---

## 4. Core Intermediate Representations

### 4.1 `ScriptIr`, `CompiledModule`, and `CompiledTestPlan`

- `rpcql-compiler` loads root-relative multi-file modules via `ModuleLoader` (`FsModuleLoader` or `MemoryModuleLoader`), rejects cycles, and lowers the typechecked AST into a **typed, name-resolved `ScriptIr`**.
- `CompiledModule` bundles all `ScriptFn`, `ScriptQuery` (including `uses_row_locking: bool`), and `ScriptMod` items, referenced `struct`/`enum` metadata, the resolved dialect name, the **full** compile-time `schema`, and the **`referenced_schema`** footprint. `CompiledModule::content_hash()` computes a deterministic SHA-256 hex digest over canonical JSON serialization (`sha2`).
- `CompiledTestPlan` (produced by `compile_for_tests`) wraps the `CompiledModule` alongside compiled `suite` declarations (`db` seed fixtures and `test` cases). Production modules never include `suite` code.
- `SemanticIndex` (populated by `analyze_with_loader`) records resolved symbols, expression types, references, and recovered dot-completion targets for `rpcql-lsp`.
- `InfType::Materialized` is a compiler-only wrapper used when calling entry points inside `suite` `test` blocks so nominal `struct`/`enum` fields containing `rel`/`First`/`One`/`mod` expose their materialized types (`List`/`Maybe`/record) without altering production `Type` encodings or allowing materialized values to be passed back to helpers expecting raw `rel` fields.

### 4.2 `RelGraph` (Query IR) & `EvalValueOutput`

`RelGraph` is the callback-free relational algebra DAG produced by `Interpreter<R>` (carrying `nodes: Vec<RelNode>`, `root: RelId`, and optional `row_lock: Option<RowLock>`):
- **Nodes**: `Scan(table)`, `Filter`, `Map`, `Join` (`Inner`, `Left`, `Right`, `Outer`, `Cross`, `Filter`, `Exclude`), `GroupBy`, `Aggregate`, `Window` (with optional `partition_by`, `order_by`, and `WindowFrame`), `Sort`, `Limit`, `Offset`, `Distinct`, `SetOp` (`Union`, `UnionAll`, `Intersect`, `Except`).
- **Expressions (`ScalarIr`)**: Column references tagged with fresh `RowId`s, `Param(usize)`, literals, `Cast`, `If` (`CASE WHEN`), `Coalesce` (`??`), `In`, `IsUnknown`, operators, scalar function calls, aggregate calls, and window calls.
- **Composite & single-row returns (`EvalValueOutput`)**: Non-`rel` query returns (including `First<R>`, `One<R>`, and arbitrary structs/enums/tuples/lists/Maybes containing staged queries) evaluate into a `ResultTemplate` paired with an ordered `Vec<PlannedQuerySlot>` (each carrying a `RelGraph`, `RowCardinality`, and row type) and shared `params`. Runtimes execute each slot sequentially in declaration order and splice the materialized results back into the template.
- **Order preservation across `filter_join` / `exclude_join`**: SQL emitters (`rpcql-pg`, `rpcql-sqlite`, `rpcql-mysql`) preserve upstream `Sort` order across `filter_join` and `exclude_join` (`EXISTS` / `NOT EXISTS`). When no order barrier (`Limit`, `Offset`, `Distinct`, `Window`, or shared CTE) separates `Sort` from the semi/anti-join, the inner `Sort` (and any intermediate semi/anti-join's `ORDER BY`) is suppressed so the outer join emits a single flat `ORDER BY`. When a barrier is present, `Sort` stays intact inside the subquery/CTE and the outer join re-emits `ORDER BY`, threading sort keys through `SELECT` lists and injecting collision-free hidden aliases (`__rpcql_sort_N`) when an intervening `Map` or `Window` drops or overwrites a sort key.
- **Variable reuse / CTEs**: Repeated references to a `rel` variable share a `RelId`; SQL emitters turn shared non-`Scan` nodes (refcount ≥ 2) into `WITH` CTEs.
- **Column pruning**: `rpcql_core::compute_needed_cols` walks `RelGraph` backwards from the root to drop unreferenced columns from scans and intermediate subqueries (preserving all columns across `Distinct` and deduplicating set ops).
- **Budgets**: `Interpreter<R>` enforces configurable **step**, **recursion-depth**, **AST-node**, **arena-cell**, and **`max_queries`** (default `128`) budgets.

### 4.3 `ModPlan` (Modification IR)

`ModPlan` represents a single pending modification against `table` (or an explicit no-op):
- `InsertValues` (single row literal, or single script `struct` via `InsertSourceIr::Struct` snapshotted into bound parameters), `InsertMany` (bulk `List<Struct>`; empty list lowers to `None` / no SQL), `InsertRel` (`INSERT ... SELECT` from a `RelGraph`) — each with an optional `OnConflictClause` (`DoNothing` or `DoUpdate`).
- `Update` — `predicates`, `exists_filters: Vec<ModExistsFilter>` (from `.filter_join` / `.exclude_join`), optional `from: Option<Box<ModUpdateFrom>>` (from `.update_from_join`), `assignments` (empty dynamic updater lowers to `None` / no SQL), and target `row: RowId`.
- `Delete` — `predicates` and `exists_filters: Vec<ModExistsFilter>`.
- `Noop` (`ModPlanKind::Noop`) — explicit `mod::noop`; lowers to `None` / `null` without executing SQL (also short-circuited in `SubprocessDialect::lower_mod_to_sql` before sending a subprocess RPC) and records no tables or columns in `referenced_schema`.
- Optional `ReturningClause` (`row`, `proj`, `row_type`, `cardinality: RowCardinality` — `Many`, `Optional`, or `One`, omitted from JSON when `many`). Backends do **not** inject `LIMIT` into `RETURNING`; runtimes enforce `cardinality` on the returned rows.
- `Value::Mod` stores `Box<ModPlan>` to keep `Value<S>` compact on the interpreter stack.

---

## 5. Offline Schema Loading & Runtime Verification

`rpcqlc` and `rpcql-lsp` load schema definitions without a live server via:

1. **SQLite DDL**: Executes DDL against an in-memory `rusqlite::Connection` and introspects `sqlite_master` + `PRAGMA table_info(...)` / `table_xinfo(...)`.
2. **PostgreSQL DDL**: Pure-Rust `sqlparser-rs` (`PostgreSqlDialect`) interpreter handling `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE`, `DEFAULT`, `GENERATED ALWAYS`, and `CREATE TYPE ... AS ENUM` (mapped to `text` with `custom_types` recorded). Shares type mappings with live `pg_catalog` introspection.
3. **MySQL / MariaDB DDL**: Pure-Rust `sqlparser-rs` (`MySqlDialect`) interpreter handling `CREATE TABLE`, `AUTO_INCREMENT`, `ENUM`, generated columns, `ALTER TABLE`, and backtick-quoted identifiers. Shared between `MysqlDialect` and `MariadbDialect`.
4. **Canonical `schema.json`**: Dialect-independent JSON representation of `Catalog`, validated against `FORMAT_VERSION`.
5. **External backend `load_ddl`**: Delegated over the JSONL protocol when `backend` is configured.

### Runtime Schema Verification

Runtimes verify `module.referenced_schema` against the live database once per `content_hash` via `Catalog::verify_against`:
- **Allowed**: Extra tables, extra columns, changes to unreferenced tables/columns, and safe nullability narrowing (`Maybe<T>` → `T`).
- **Rejected**: Missing tables, missing referenced columns, incompatible base types, and unsafe nullability widening (`T` → `Maybe<T>`).
- On PostgreSQL mismatch, the error path also diffs the full `module.schema` against `pg_catalog` for additional diagnostic context.

---

## 6. Serialized Artifacts & Versioning

Every serialized artifact includes a top-level integer `format_version` (currently **`0`**, pre-release — formats may break freely until `1`).

| Artifact | Producer → Consumer | Purpose |
| --- | --- | --- |
| `schema.json` | User/tooling → `rpcqlc` | Optional canonical `Catalog` input |
| `interface.json` | `rpcqlc` → `rpcql-gen` / 3rd-party generators | Resolved public interface: all exported `query` and `modify` entry points (with module path, `///` docs, params, return type — including `InterfaceModReturn::Rows { fields, cardinality }` with `cardinality` omitted when `"many"`) plus transitively referenced `struct`s and `enum`s |
| `*.rpcqlc` (`CompiledModule`) | `rpcqlc` → `rpcql-sqlite` / `rpcql-mysql` | Pre-typechecked `ScriptIr`, dialect tag, full `schema`, and `referenced_schema` (identified by `content_hash()`) |
| `*.sql` (PG) | `rpcqlc` → Postgres database | Inserts the module into `rpcql.modules` and emits typed `CREATE OR REPLACE FUNCTION` wrappers (in `rpcql` or, with `--pg-versioned`, `rpcql_<hash12>`) |

---

## 7. Engine Integrations

### 7.1 `rpcql-sqlite`

- Exposes `SqliteRunner` wrapping `rusqlite::Connection` for executing queries (flat or composite `EvalValueOutput`), modifications, `explain`, and `suite` tests, plus a C ABI (`librpcql_sqlite`) wrapped by `go/rpcqlsqlite`, `java/rpcqlsqlite`, `node/rpcqlsqlite`, and `python/rpcqlsqlite`.
- Emits `?1, ?2, ...` positional parameters, `IN (...)` (`0` for empty `in []`), `LIMIT -1 OFFSET`, `NULLS FIRST`/`NULLS LAST`, `UPDATE ... SET ... FROM (...)`, `RETURNING`, and `WITH` CTEs. Rejects row locking at compile time. `execute_mod_with_sql` drains all `RETURNING` rows before enforcing `RowCardinality` (truncating to 0..=1 for `Optional`; erroring unless `len == 1` for `One`, including when lowering yields `None` / no SQL).

### 7.2 `rpcql-pg` + `rpcql-pg-ext`

- Built on **`pgrx`** (`pg15`–`pg19` features). Stores compiled modules in `rpcql.modules (name, content_hash, format_version, payload)` (`ON CONFLICT DO NOTHING`).
- Exposes `rpcql._exec` / `rpcql._exec_value` (`STABLE`, read-only `Spi::connect`) and `rpcql._exec_volatile` / `rpcql._exec_value_volatile` (`VOLATILE`, mutable `Spi::connect_mut`, used for queries containing `.lock_for_update` / `.lock_for_share`), plus `rpcql._exec_mod` / `rpcql._exec_mod_count` / `rpcql.check_schema`. Returning `modify` wrappers (`mod rel R`, `mod First<R>`, and `mod One<R>`) all emit `RETURNS TABLE (...)` calling `rpcql._exec_mod`, and `rpcql-pg-ext` enforces `RowCardinality` on the collected `RETURNING` rows (without injecting `LIMIT`, erroring on `One` when 0 or >1 rows are returned).
- **Transaction-safe per-backend cache**: Lazily caches verified `Rc<CompiledModule>` entries per `(name, content_hash)` in a `thread_local!`; entries remain `pending` until `PgXactCallbackEvent::Commit` and are discarded on `Abort`.
- **Typed parameters & `ENUM`s**: Emits `$1, $2, ...` with `CAST($k AS <PG_TYPE>)` for non-primitives/`Maybe<T>`, `= ANY(CAST($k AS <PG_TYPE>[]))` (`FALSE` for empty `in []`), `CAST(... AS TEXT)` on text/enum scan reads, and `CAST(... AS "<enum>")` on write assignments via `lower_mod_with_catalog` (used by `rpcql-pg-ext`, `rpcqlc test`, and `rpcqlc explain`). Decodes `\x...` `bytea` hex strings and registers `Userset` GUCs for interpreter budgets.
- **Versioned wrappers**: `--pg-versioned` places `CREATE OR REPLACE FUNCTION` wrappers in `rpcql_<hash12>` so old and new return shapes coexist during rolling deploys.

### 7.3 `rpcql-mysql` (MySQL 8+ & MariaDB 10.6+)

- Pure-Rust client-side SQL planner (`MysqlPlanner`) exposing `plan_query_json`, `plan_query_value_json`, and `plan_mod_json`, plus a C ABI (`librpcql_mysql`) wrapped by `go/rpcqlmysql`, `java/rpcqlmysql`, `node/rpcqlmysql`, and `python/rpcqlmysql`. Applications execute the emitted SQL directly on their chosen driver (and handle transactions directly on their connection/pool).
- Houses both **`MysqlDialect`** (`"mysql"`, MySQL 8+) and **`MariadbDialect`** (`"mariadb"`, MariaDB 10.6+). `MysqlPlanner` selects the flavor automatically from `module.dialect`, so both share the DDL parser, C ABI, FFI wrappers, and `rpcql-gen` client templates.
- Both set `returning = false`, `full_outer_join = false`, `targeted_on_conflict = false`, `framed_ranking_windows = false`, `row_locking = true`, and `row_lock_outer_join = true`. They differ on `row_lock_share_modifiers`: `mysql` (`true`) emits `FOR SHARE [NOWAIT | SKIP LOCKED]`, while `mariadb` (`false`) emits `LOCK IN SHARE MODE` for bare `lock_for_share()` and rejects `nowait`/`skip_locked` on `lock_for_share` at compile time. Both emit `UPDATE t INNER JOIN (...) ON (...) SET t.col = ...` for `update_from_join` with parameters ordered to match `?` placeholders.

---

## 8. Tooling & Code Generation

- **`rpcqlc`**: Low-level CLI with `compile`, `test` (runs `suite` tests against SQLite, PostgreSQL, MySQL/MariaDB, or external backends), and `explain` (prints lowered SQL, bound params, and optional live `EXPLAIN` output; supports `--sql-only`, `--args`, `--args-file`, `--db-url`).
- **`rpcql-gen`**: Standalone code generator with zero `rpcql-*` dependencies. Generates minimal, idiomatic typed RPC client stubs (no dynamic parameter binding) for **Rust**, **Go**, **Python**, **Java**, **Kotlin**, and **TypeScript** across `sqlite`, `postgres`, `mysql`, and `mariadb` (with `"mariadb"` sharing the MySQL emitters). Supports modular output matching `interface.json` module paths, composite/single-row query returns, optional and single-row `modify ... .returning(...)` returns (`InterfaceModReturn::Rows.cardinality` across all six languages for `sqlite` and `postgres`), and custom scalar type mappings.
- **`rpcql`**: Top-level project CLI driven by `rpcql.toml` (single `entry = "rpcql/queries.rpcql"`, `dialect`, optional `backend`, `schema`, `[codegen]`, `[postgres]`). Provides `init`, `gen` (with `--check` and safe staging/stale-file cleanup), `check`, `test`, and `explain`.
- **`rpcql-lsp`**: Batch language server built on `lsp-server` and `lsp-types`, supporting diagnostics, semantic tokens (including contextual `suite` keywords), hover, completions (including `rel`/record/struct fields and materialized test structs), goto definition, cross-file find references and rename, inlay hints, document symbols, and signature help. Automatically discovers `rpcql.toml` and resolves built-in dialects or external `SubprocessBackend`s.

---

## 9. Deferred Implementation Decisions

- Compact binary wire format for `CompiledModule` (currently `serde_json` for inspectability; evaluate `postcard` later).
- Straight-line `LANGUAGE SQL` fast-path emission for non-dynamic PostgreSQL queries.
- Optional client-side PostgreSQL runtime crate (for managed Postgres environments that disallow custom extensions).
- `rpcql fmt` CLI wrapping the existing pretty-printer, and a TextMate grammar for non-LSP editors.
- Schema-qualified `import schema::<ns>::<table>;` syntax for disambiguating identically named tables across schemas.

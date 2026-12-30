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
  .rpcql source ──► Lexer/Parser ──► Typechecker ◄──────────┘
                                         │
                                         ▼
                                    Lowering
                        ┌────────────────┴────────────────┐
                        ▼                                 ▼
                 interface.json                    CompiledModule
              (for code generators)             (typed ScriptIr + types)
                                                          │
                                       (optional, PG) ────┴──► generated .sql
                                                               (CREATE FUNCTION wrappers)

  RUNTIME (in host app / SQLite wrapper / Postgres pgrx extension)
  ----------------------------------------------------------------
  CompiledModule + RPC args ──► Interpreter<R: HostRuntime>
                                     │
                                     ▼
                          (RelIr, Vec<R::Scalar>)
                                     │
                                     ▼
                         Dialect::lower_to_sql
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
├── Cargo.toml                  # workspace root (excludes `fuzz`)
├── README.md
├── SYNTAX.md
├── SEMANTICS.md
├── ARCHITECTURE.md
├── rpcql-core/                 # Shared types, Catalog, Dialect & HostRuntime traits,
│                               #   RelIr, ScriptIr / CompiledModule, InterfaceSchema (serde)
├── rpcql-compiler/             # Lexer, parser, AST, pretty-printer, HM typechecker,
│                               #   diagnostics, lowering to CompiledModule, interface.json emitter
├── rpcql-interp/               # Generic script-phase interpreter: Interpreter<R: HostRuntime>
├── rpcql-sqlite/               # SQLite Dialect + SQL emitter + rusqlite runtime wrapper
├── rpcql-pg/                   # Pure-Rust Postgres Dialect + DDL loader + SQL emitter
├── rpcql-pg-ext/               # pgrx Postgres extension (thin shell over rpcql-pg + rpcql-interp)
├── rpcql-cli/                  # `rpcqlc` offline compiler binary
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
            │  rpcql-cli  │ │   rpcql-pg-ext    │
            │  (rpcqlc)   │ │  (pgrx, SPI)      │
            └─────────────┘ └───────────────────┘
```

- **`rpcql-interp` depends only on `rpcql-core`**, keeping runtime embeddings small (no parser/typechecker dependency unless a host explicitly adds `rpcql-compiler` for runtime compilation).
- **`rpcql-pg` is pure Rust** with no `pgrx` dependency, so `rpcql-cli` never requires PostgreSQL headers or `cargo-pgrx` to build. (If a client-side Postgres runtime using `tokio-postgres`/`sqlx` is added later — e.g. for managed Postgres services that restrict custom extensions — it can reuse `rpcql-pg` and `rpcql-interp` directly.)
- **`rpcql-pg-ext` is excluded from `workspace.default-members`** so plain `cargo build` and `cargo test` succeed without a local PostgreSQL toolchain.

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
- **Centralized language semantics**: `Maybe<T>` flattening, Kleene 3-valued logic (`&&`, `||`, `!`, `??`, `is_unknown`, `in`), `struct`/`enum`/`List`/`tuple`, `match` + guards, `if let`, `let ... else`, control flow, callback beta-reduction, and execution budgets are all implemented **once** in `rpcql-interp`. Backends never reimplement 3VL or staging.

---

## 4. Core Intermediate Representations

### 4.1 `ScriptIr` and `CompiledModule`

- `rpcql-compiler` lowers the typechecked AST into a **typed, name-resolved `ScriptIr`** (local bindings resolved to numeric IDs, patterns checked for exhaustiveness, `Maybe<T>` flattening applied, `typeof(e)` resolved, doc comments extracted).
- `rpcql-interp` initially executes `ScriptIr` via a **tree-walking evaluator**. Scripts are short-lived and tiny relative to database queries, so tree-walking minimizes complexity; `ScriptIr` can later be swapped for a bytecode VM behind `CompiledModule` without changing any other crate.
- `CompiledModule` bundles the lowered `ScriptIr` for all `fn` and `query` items, referenced `struct`/`enum` metadata, and the resolved dialect identifier.

### 4.2 `RelIr` (Query IR)

`RelIr` is the canonical, callback-free relational algebra DAG produced by `Interpreter<R>`:
- **Nodes**: `Scan(table)`, `Filter`, `Map`, `Join` (`Inner`, `Left`, `Right`, `Outer`, `Cross`), `GroupBy`, `Aggregate`, `Sort`, `Limit`, `Offset`, `Distinct`, `SetOp` (`Union`, `UnionAll`, `Intersect`, `Except`).
- **Expressions (`ScalarIr`)**: Column references (tagged with fresh internal row/binding IDs to avoid capture/name collisions), `Param(usize)` (indexing into the companion `Vec<ParamValue<R::Scalar>>`, covering single scalars, `unknown`, and scalar lists for `in`), literals, `If` (`CASE WHEN`), `Coalesce` (`??`), `In`, `IsUnknown`, operators, scalar function calls, and aggregate calls.
- **Hygiene & beta-reduction**: Each `\p -> qexpr` assigns fresh internal IDs to its parameters. Calling `cb(arg)` substitutes `arg`'s `ScalarIr` for `cb`'s parameter IDs during the script phase (inlining / call-by-name).
- **Variable reuse / CTEs**: `RelIr` is stored as a DAG (or arena of nodes indexed by `RelId`), so repeated references to the same `rel` variable share a node ID. The SQL emitter may inline the node or emit a `WITH` CTE.
- **Budgets**: `Interpreter<R>` enforces configurable **step**, **recursion-depth**, and **`RelIr`/`ScalarIr` node-count** budgets, returning a script-phase runtime error before touching the database if any limit is exceeded.

---

## 5. Offline Schema Loading

`rpcqlc` accepts schema definitions via:

1. **SQLite DDL**: Using `rusqlite` (bundled), execute the DDL script against `Connection::open_in_memory()` and inspect `sqlite_master` / `PRAGMA table_info(...)` / `PRAGMA table_xinfo(...)`. This stays completely offline and matches SQLite's exact DDL semantics.
2. **Postgres DDL**: Parse `CREATE TABLE` (and `ALTER TABLE` migrations) offline via `pg_query.rs` (PostgreSQL's real C parser `libpg_query`, maximal fidelity) or `sqlparser-rs` (pure Rust, lighter build). *(Final crate choice deferred to Stage 4.)*
3. **Canonical `schema.json`**: A dialect-independent JSON representation of `Catalog`, useful for unit tests, custom tooling, or new backends before a DDL parser is written.

---

## 6. Serialized Artifacts & Versioning

Every serialized artifact includes a top-level integer `format_version` field from day one.

> **Versioning policy**: All formats start at **`format_version: 0`**. While in version 0 (pre-release), schemas and encodings may break freely without backwards compatibility or migration paths. Strict backwards-compatibility guarantees begin at version 1.

| Artifact | Producer → Consumer | Purpose |
| --- | --- | --- |
| `schema.json` | User/tooling → `rpcqlc` | Optional canonical table catalog input |
| `interface.json` | `rpcqlc` → code generators | Resolved public interface: every `query` (name, `///` docs, params, concrete return `rel R`) plus all referenced `struct`s and `enum`s (including field/variant types and `///` docs) |
| `CompiledModule` | `rpcqlc` → `rpcql-sqlite` / `rpcql-pg-ext` | Serialized, pre-typechecked `ScriptIr` and dialect tag for runtime execution |
| `*.sql` (optional, PG) | `rpcqlc` → Postgres database | Generated `CREATE OR REPLACE FUNCTION ... RETURNS TABLE(...)` wrappers referencing `rpcql-pg-ext` |

*(For `CompiledModule`, `serde` with JSON is convenient during early debugging, and a compact binary encoding like `postcard` can be added once stabilized.)*

---

## 7. Engine Integrations

### 7.1 `rpcql-sqlite` (Embedded Rust Library)

- Exposes a public Rust API wrapping `rusqlite` that loads a `CompiledModule` (or compiles `.rpcql` directly for convenience) and executes named `query` entry points against a `rusqlite::Connection`.
- Uses `?1, ?2, ...` positional parameters, `IN (?1, ?2, ...)` (emitting `FALSE` for empty `in []`), `NULLS FIRST`/`NULLS LAST`, and `WITH` CTEs.
- Since SQLite does not have stored procedures, applications invoke queries directly through the Rust crate (or generated typed wrappers backed by it).

### 7.2 `rpcql-pg` + `rpcql-pg-ext` (PostgreSQL Extension)

- Built on **[`pgrx`](https://github.com/pgcentralfoundation/pgrx)** (the maintained successor/rename of `pgx`).
- `rpcql-pg-ext` runs `Interpreter<PgRuntime>` inside PostgreSQL, lowers the resulting `RelIr` via `rpcql-pg` (using `$1, $2, ...` placeholders and `= ANY($1)` / `IN (...)`), and executes it via PostgreSQL's SPI.
- Because `rpcql` scripts can produce dynamic query shapes (loops/branches), `rpcqlc` generates `.sql` `CREATE OR REPLACE FUNCTION` wrappers that delegate to `rpcql-pg-ext` with the pre-compiled `CompiledModule` (stored in a metadata table or embedded in the function body) and return typed rows matching `RETURNS TABLE(...)`. Any client language can then invoke queries as normal SQL functions without bundling an `rpcql` interpreter.
- **Future fast path**: Queries whose bodies contain no dynamic script control flow (straight-line relation expressions) can be emitted directly as plain `LANGUAGE SQL` functions, bypassing the interpreter at runtime.

---

## 8. Implementation Roadmap

1. **Stage 1 — `rpcql-core` + `rpcql-compiler`**
   - Core types, `Catalog`, `Dialect`, `HostRuntime`, `RelIr`, `ScriptIr`, `InterfaceSchema` (with `format_version: 0`).
   - Lexer (including `///` doc comments), parser, AST + spans, diagnostics, name resolver, HM typechecker (with `Maybe<T>` flattening, aggregate contexts, exhaustiveness, `typeof`, same-name join merging), lowering to `CompiledModule`, and `interface.json` emission.
   - Tested against a minimal in-memory mock dialect.
2. **Stage 2 — `rpcql-interp`**
   - Generic `Interpreter<R: HostRuntime>` evaluating `CompiledModule` + args to `(RelIr, Vec<ParamValue<R::Scalar>>)`.
   - Kleene 3VL, `in`, `match` + guards, `if let`, `let ... else`, capture-avoiding callback beta-reduction, and step/recursion/AST-node budgets.
3. **Stage 3 — `rpcql-sqlite` + `rpcql-cli`**
   - SQLite `Dialect` (in-memory DDL loader + SQL emitter) and `rusqlite` runtime wrapper.
   - `rpcqlc` CLI binary supporting `--dialect sqlite`, DDL/`schema.json` input, and emitting `interface.json` + `CompiledModule`.
   - End-to-end integration tests running real queries against SQLite.
4. **Stage 4 — `rpcql-pg` + `rpcql-pg-ext`**
   - Pure-Rust Postgres `Dialect` (DDL loader + SQL emitter + `CREATE FUNCTION` wrapper generator).
   - `pgrx` extension crate hooking `rpcql-interp` into SPI, excluded from `default-members`.

---

## 9. Deferred Implementation Decisions

- Postgres DDL parser crate: `pg_query.rs` vs. `sqlparser-rs`.
- Final binary wire format for `CompiledModule` (start with `serde_json` for inspectability; evaluate `postcard` later).
- Exact CTE materialization heuristic for shared `RelIr` nodes (inline vs. `WITH`).
- Where `rpcql-pg-ext` stores `CompiledModule` payloads (embedded literal per generated function vs. central `rpcql_modules` metadata table).
- Straight-line `LANGUAGE SQL` fast-path emission for non-dynamic Postgres queries.
- Optional client-side Postgres runtime crate (`tokio-postgres`/`sqlx`) for managed Postgres deployments without custom extensions.

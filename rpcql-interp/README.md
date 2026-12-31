# `rpcql-interp`

Deterministic, resource-bounded interpreter for `rpcql`'s script phase and `suite` test phase. It is parameterized over `rpcql_core::HostRuntime` so the same evaluator runs inside SQLite applications, the PostgreSQL server extension, the MySQL client-side planner, and `rpcqlc test`.

## Responsibilities

- **Script evaluation (`src/eval.rs`, `src/value.rs`, `src/subst.rs`)**:
  - Evaluates `ScriptQuery` entrypoints into either a single `RelGraph` (`EvalOutput`) or a composite `ResultTemplate` containing ordered `QuerySlot`s with `RowCardinality` (`EvalValueOutput`) for `First<R>`, `One<R>`, scalar, `Maybe`, `List`, tuple, struct, and enum returns.
  - Evaluates `ScriptMod` entrypoints into a `ModPlan` (`EvalModOutput`), including dynamic zero-column no-op updates.
  - Supports control flow, pattern matching, closures, and pointers (`Ptr` / `CellId` arena cells) plus query-callback beta-reduction (`subst.rs`).
- **Resource budgets (`Budgets`)**: Enforces step count, call depth, expanded callback AST node count, and arena cell limits to prevent runaway script execution.
- **Test-phase execution (`TestDbHost`, `format_value`)**: Runs `CompiledTest` bodies against a host implementing `TestDbHost` (executing `seed` rows, eager `query`/`modify` calls, and `assert` / `assert_eq` / `assert_ne` / `assert_bag_eq` / `assert_err`).
- **Errors & mocks (`src/error.rs`, `src/mock.rs`)**: `RuntimeError` and `MockRuntime` / `MockScalar` for unit testing the interpreter without a database engine.

## Interactions with other crates

- **Depends on**: [`rpcql-core`](../rpcql-core) (only; `rpcql-compiler` is a `dev-dependency` for tests).
- **Used by**:
  - [`rpcql-sqlite`](../rpcql-sqlite) — runs `Interpreter` in-process before executing lowered SQL via `rusqlite`, and implements `TestDbHost` for `run_test_plan`.
  - [`rpcql-pg`](../rpcql-pg) — provides `PgRuntime` / `PgScalar` and argument decoders for `Interpreter`.
  - [`rpcql-pg-ext`](../rpcql-pg-ext) — runs `Interpreter` directly inside PostgreSQL with `Budgets` configured via `rpcql.*` GUCs.
  - [`rpcql-mysql`](../rpcql-mysql) — runs `Interpreter` client-side to produce `PlannedSql` / `PlannedQueryValue` plans without opening a DB connection.
  - [`rpcqlc`](../rpcqlc) — implements `TestDbHost` in `pg_test.rs` and `mysql_test.rs` for `rpcqlc test`.

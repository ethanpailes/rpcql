# Backend Plugin Protocol (JSONL)

`rpcql` resolves database backends through a string-keyed [`BackendRegistry`](rpcql-core/src/backend.rs).
Built-in dialects (`sqlite`, `postgres`, `mysql`, `mariadb`) implement the `Backend` trait directly in-process.
External backends implement the exact same trait contract via `SubprocessBackend`, which spawns an
executable and speaks line-delimited JSON (JSONL) RPC over `stdin` and `stdout` (`stderr` is inherited
for diagnostics/logging).

## Configuring an external backend

In `rpcql.toml`:

```toml
dialect = "duckdb"
backend = "./tools/rpcql-backend-duckdb"
schema = "schema.sql"
entry = "rpcql/queries.rpcql"
```

Relative `backend` paths are resolved against the directory containing `rpcql.toml`. You can also pass
`--backend <path>` directly to `rpcql`, `rpcqlc`, or `rpcql-gen` (overriding `rpcql.toml`).

## Framing

Each request is a single newline-terminated JSON object written to the backend's `stdin`:

```json
{"id":1,"method":"info","params":{}}
```

Each response is a single newline-terminated JSON object written to `stdout` and flushed immediately:

- Success: `{"id":1,"ok":true,"result":{...}}`
- Error: `{"id":1,"ok":false,"error":"human-readable message"}`

Response `id` values must match the request `id`. A backend process stays alive for multiple sequential
requests (e.g. for the lifetime of an `rpcqlc` invocation or an `rpcql-lsp` workspace session).

## Methods (protocol version `1`)

| Method | Params | Result | Notes |
| --- | --- | --- | --- |
| `info` | `{}` | `DialectInfo` | Called once immediately after spawn; cached in memory for typechecking and LSP. |
| `can_cast` | `{"from":"<scalar>","to":"<scalar>"}` | `bool` | Called only when both `from` and `to` are declared scalar types. Responses are cached for the lifetime of the backend session, so `can_cast` must be pure and deterministic. |
| `load_ddl` | `{"ddl":"..."}` | `Catalog` | Parses DDL text into an `rpcql-core` `Catalog` offline. |
| `lower_query` | `{"graph":RelGraph,"param_shapes":[ParamShape]}` | `SqlQuery` | Lowers a callback-free `RelGraph` into parameterized SQL. |
| `lower_mod` | `{"plan":ModPlan,"param_shapes":[ParamShape]}` | `SqlQuery \| null` | Lowers a `ModPlan` (`null` for a dynamic zero-column `update`, an empty `InsertMany`, or `ModPlanKind::Noop`; `SubprocessDialect::lower_mod_to_sql` short-circuits `ModPlanKind::Noop` to `None` before sending an RPC). When `plan.returning` is present, its `cardinality` field (`"many"`, `"optional"`, or `"one"`, omitted when `"many"`) is enforced on returned rows by the runtime — do not inject `LIMIT` into `RETURNING`. |
| `emit_artifacts` | `{"module_name":"...","module":CompiledModule,"options":{...}}` | `[{"filename":"...","content":"..."}]` | Optional extra compile-time files (e.g. PostgreSQL wrapper SQL). |
| `run_tests` | `{"plan":CompiledTestPlan,"ddl_sql":"...","db_url":"..." \| null,"filter":"..." \| null}` | `TestSummary` | Executes `suite` tests and returns `passed`, `failed`, and `outcomes`. |
| `explain` | `{"module":CompiledModule,"entry":"...","args":...,"sql_only":bool,"db_url":"..." \| null,"ddl_sql":"..." \| null}` | `{"output":"..."}` | Returns rendered SQL/params (and DB `EXPLAIN` output unless `sql_only` is `true`). |
| `shutdown` | `{}` | `{}` | Sent on drop before terminating the process. |

### `DialectInfo` and `Capabilities`

```json
{
  "protocol_version": 1,
  "name": "duckdb",
  "scalar_types": [
    {"name": "bool", "numeric": false, "orderable": true, "equatable": true},
    {"name": "int", "numeric": true, "orderable": true, "equatable": true},
    {"name": "text", "numeric": false, "orderable": true, "equatable": true}
  ],
  "int_literal_type": "int",
  "float_literal_type": "float64",
  "string_literal_type": "text",
  "avg_return_types": {"int": "float64"},
  "scalar_fns": [
    {"name": "lower", "sig": {"params": [{"Scalar": "text"}], "ret": {"Scalar": "text"}}}
  ],
  "agg_fns": [],
  "capabilities": {
    "returning": true,
    "full_outer_join": true,
    "targeted_on_conflict": true,
    "framed_ranking_windows": true,
    "row_locking": true,
    "row_lock_share_modifiers": true,
    "row_lock_outer_join": true
  }
}
```

- `protocol_version` must equal `1` (`rpcql_core::BACKEND_PROTOCOL_VERSION`).
- `name` must match the requested `dialect`.
- `capabilities` fields default to `true` when omitted and are checked during typechecking (and in `rpcql-lsp`):
  - `returning` — `.returning(...)` (and `.returning(...).first()` / `.one()`) on `insert` / `update` / `delete` (`false` on `mysql`/`mariadb`).
  - `full_outer_join` — `.outer_join(...)` (`FULL OUTER JOIN`).
  - `targeted_on_conflict` — explicit conflict columns in `.on_conflict(:col, ...)`.
  - `framed_ranking_windows` — explicit `rows(...)` / `range(...)` frames with ranking or navigation window functions (`row_number`, `rank`, `dense_rank`, `ntile`, `percent_rank`, `cume_dist`, `lag`, `lead`).
  - `row_locking` — `.lock_for_update(...)` and `.lock_for_share(...)` (`false` on SQLite).
  - `row_lock_share_modifiers` — `nowait` and `skip_locked` modifiers on `.lock_for_share(...)` (`false` on MariaDB, where bare `.lock_for_share()` lowers to `LOCK IN SHARE MODE`).
  - `row_lock_outer_join` — `.lock_for_update(...)` / `.lock_for_share(...)` on outer joins (`left_join`, `right_join`, `outer_join`; `false` on PostgreSQL and SQLite, `true` on MySQL/MariaDB).

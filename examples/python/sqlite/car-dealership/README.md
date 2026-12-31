# Car Dealership Example (Python + SQLite)

Minimal Python backend RPC microservice backed by embedded SQLite via the generic `rpcql-sqlite` C API (`python/rpcqlsqlite`).

Handlers in [main.py](./main.py) are registered directly on `RpcServer` and call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` inline (no wrapper service class or separate `db.py` layer), using generated types directly for single-value RPC payloads. The minimal stdlib-only `RpcServer` dispatcher along with status, error, and context helpers live in [src/rpc.py](./src/rpc.py).

## Showcased Features

- **Inline `schema::` module references**: `rpcql/sales.rpcql` references tables inline via `schema::<table>` rather than `import schema::...`.
- **Window functions**: `price_ranked_inventory` chains `.window(...)` with `row_number`, `lag`, and `sum` to rank available vehicles by price within each make.
- **Cardinality & composite returns**:
  - `First<R>` (`get_vehicle` returning `GetVehicleRow | None`, mapped to `NOT_FOUND` when missing)
  - `One<R>` (`require_location` returning `RequireLocationRow`, mapping missing-row runtime errors to `NOT_FOUND`)
  - Composite struct return (`catalog_overview` returning `CatalogOverview` with `makes`, `body_styles`, and `featured_pick`)
- **Partial updates (`Patch`) & bulk inserts**: `update_vehicle` uses `PatchKeep`/`PatchSet`; `import_makes` bulk-inserts with `on_conflict`.
- **Transactions**: `BookTestDrive` and `RecordSale` wrap multi-step writes in `conn.begin_immediate()`.
- **Query tests**: `rpcql/dealership_test.rpcql` defines executable `suite` tests runnable with `rpcql test`.

## RPCs

- `SearchInventory` — dynamic filtering, sorting, and pagination via `InventoryFilter`
- `GetCatalogOverview` — composite `makes`, `body_styles`, and `featured_pick`
- `GetPriceRankedInventory` — window-ranked inventory per make
- `GetVehicle` — optional single-row lookup (`NOT_FOUND` when missing)
- `GetLocation` — required single-row lookup (`NOT_FOUND` when missing)
- `ListLocations` — locations with available vehicle counts
- `UpdateVehicle` — partial update with `Patch` (`NOT_FOUND` when missing)
- `ImportMakes` — bulk insert ignoring duplicates
- `BookTestDrive` — transactional customer upsert and test-drive insert
- `CancelTestDrive` — deletes a test drive (`NOT_FOUND` when missing)
- `RecordSale` — transactional mark-sold (`FAILED_PRECONDITION` when unavailable), cancel scheduled test drives, customer upsert, and sale insert
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites & Running

Build `rpcql-sqlite` (and the CLI tools if regenerating or running tests) from the repository root:

```bash
cargo build -p rpcql-sqlite
```

Run the demo RPC sequence (defaults to an in-memory database with `schema.sql` and `seed.sql` applied automatically):

```bash
PYTHONPATH=src:../../../../python/rpcqlsqlite \
  RPCQL_SQLITE_LIB=../../../../target/debug/librpcql_sqlite.so \
  python3 -B main.py
```

(Or install the runtime in editable mode with `pip install -e ../../../../python/rpcqlsqlite` and run with `PYTHONPATH=src`.)

Optional env var: `DATABASE_PATH` (pass `--setup` on first run against a file database to apply `schema.sql` and `seed.sql`).

## Tests & Codegen

Run the `rpcql` test suite (`rpcql/dealership_test.rpcql`):

```bash
../../../../target/debug/rpcql test
```

Regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

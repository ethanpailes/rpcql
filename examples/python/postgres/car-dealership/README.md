# Car Dealership Example (Python + PostgreSQL)

Minimal Python backend RPC microservice backed by PostgreSQL, `rpcql-pg-ext`, and `psycopg` 3.

Handlers in [main.py](./main.py) are registered directly on `RpcServer` and call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` inline (no wrapper service class or separate `db.py` layer), using generated types directly for single-value RPC payloads. The minimal stdlib-only `RpcServer` dispatcher along with status, error, and context helpers live in [src/rpc.py](./src/rpc.py). Multi-statement handlers wrap calls in `with conn.transaction():`.

## Showcased Features

- **Inline `schema::` module references**: `rpcql/sales.rpcql` references tables inline via `schema::<table>` rather than `import schema::...`.
- **Window functions**: `price_ranked_inventory` chains `.window(...)` with `row_number`, `lag`, and `sum` to rank available vehicles by price within each make.
- **Cardinality & composite returns**:
  - `First<R>` (`get_vehicle` returning `GetVehicleRow | None`, mapped to `NOT_FOUND` when missing)
  - `One<R>` (`require_location` returning `RequireLocationRow`, mapping missing-row errors to `NOT_FOUND`)
  - Composite struct return (`catalog_overview` returning `CatalogOverview` with `makes`, `body_styles`, and `featured_pick`)
- **Partial updates (`Patch`) & bulk inserts**: `update_vehicle` uses `PatchKeep`/`PatchSet`; `import_makes` bulk-inserts with `on_conflict`.
- **Transactions**: `BookTestDrive` (with `lock_vehicle_status` / `.lock_for_update()`) and `RecordSale` wrap multi-step writes in `conn.transaction()`.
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

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`) and `psycopg` 3 (`pip install 'psycopg[binary]'`).

Pass `--setup` on a fresh database to create the `rpcql_pg_ext` extension and apply `schema.sql`, `seed.sql`, and `rpcql/sql/queries.sql`:

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" \
  PYTHONPATH=src python3 -B main.py --setup
```

`DATABASE_URL` defaults to `postgres://postgres@127.0.0.1:5432/car_dealership`.

## Tests & Codegen

Run the `rpcql` test suite (`rpcql/dealership_test.rpcql`):

```bash
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

Regenerate `src/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

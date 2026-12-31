# Car Dealership Example (Python + MySQL)

Minimal Python backend RPC microservice backed by MySQL/MariaDB (`pymysql` DB-API 2.0 + `python/rpcqlmysql` `ctypes` planner).

Handlers in [main.py](./main.py) are registered directly on `RpcServer` and call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` inline (no wrapper service class or separate `db.py` layer), using generated types directly for single-value RPC payloads. The minimal stdlib-only `RpcServer` dispatcher along with status, error, and context helpers live in [src/rpc.py](./src/rpc.py). On startup, `main.py` calls `verify_schema()` on all three generated clients before running the demo RPC sequence.

## Showcased Features

- **Inline `schema::` module references**: `rpcql/sales.rpcql` references tables inline via `schema::<table>` rather than `import schema::...`.
- **Window functions**: `price_ranked_inventory` chains `.window(...)` with `row_number`, `lag`, and `sum` to rank available vehicles by price within each make.
- **Cardinality & composite returns**:
  - `First<R>` (`get_vehicle` and `get_customer_by_email` returning optional rows; `get_vehicle` maps `None` to `NOT_FOUND`)
  - `One<R>` (`require_location` returning `RequireLocationRow`, mapping missing-row errors to `NOT_FOUND`)
  - Composite struct return (`catalog_overview` returning `CatalogOverview` with `makes`, `body_styles`, and `featured_pick`)
- **Partial updates (`Patch`) & bulk inserts**: `update_vehicle` uses `PatchKeep`/`PatchSet`; `import_makes` bulk-inserts with `on_conflict`.
- **Transactions**: `BookTestDrive` (with `lock_vehicle_status` / `.lock_for_update()`) and `RecordSale` use explicit `conn.begin()` / `conn.commit()` / `conn.rollback()`, reading back customer IDs with `get_customer_by_email` after `upsert_customer`.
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
- `BookTestDrive` — transactional customer upsert, `get_customer_by_email`, and test-drive insert
- `CancelTestDrive` — deletes a test drive (`NOT_FOUND` when missing)
- `RecordSale` — transactional mark-sold (`FAILED_PRECONDITION` when unavailable), cancel scheduled test drives, customer upsert + `get_customer_by_email`, and sale insert
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites & Running

Build `rpcql-mysql` and the CLI tools from the repository root:

```bash
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

Install `pymysql` (e.g. `pip install pymysql`).

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then run with `--setup` to apply `schema.sql` and `seed.sql`:

```bash
DATABASE_URL='mysql://root@127.0.0.1:3306/car_dealership' \
  PYTHONPATH=src:../../../../python/rpcqlmysql \
  python3 -B main.py --setup
```

`DATABASE_URL` defaults to `mysql://root@127.0.0.1:3306/car_dealership`.

## Tests & Codegen

Run the `rpcql` test suite (`rpcql/dealership_test.rpcql`):

```bash
../../../../target/debug/rpcql test --db-url 'mysql://root@127.0.0.1:3306/car_dealership'
```

Regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

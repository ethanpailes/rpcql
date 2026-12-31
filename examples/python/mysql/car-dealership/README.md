# Car Dealership Example (Python + MySQL)

Minimal Python backend RPC microservice (`DealershipService`) backed by MySQL/MariaDB (`pymysql` DB-API 2.0 + `python/rpcqlmysql` `ctypes` planner).

RPC handlers in [main.py](./main.py) call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` directly inline (no separate `db.py` wrapper). Small stdlib-only RPC status, error, context, and logging helpers live in [src/rpc.py](./src/rpc.py). On startup, `main.py` calls `verify_schema()` on all three generated clients before running the demo RPC sequence.

## Showcased Features

- **Inline `schema::` module references**: `rpcql/sales.rpcql` references tables inline via `schema::<table>` rather than `import schema::...`.
- **Window functions**: `price_ranked_inventory` chains `.window(...)` with `row_number`, `lag`, and `sum` to rank available vehicles by price within each make.
- **Cardinality & composite returns**:
  - `First<R>` (`get_vehicle` and `get_customer_by_email` returning optional rows; `get_vehicle` maps `None` to `NOT_FOUND`)
  - `One<R>` (`require_location` returning `RequireLocationRow`, mapping missing-row errors to `NOT_FOUND`)
  - Composite struct return (`catalog_overview` returning `CatalogOverview` with `makes`, `body_styles`, and `featured_pick`)
- **Partial updates (`Patch`) & bulk inserts**: `update_vehicle` uses `PatchKeep`/`PatchSet`; `import_makes` bulk-inserts with `on_conflict`.
- **Transactions**: `book_test_drive` (with `SELECT ... FOR UPDATE`) and `record_sale` use explicit `conn.begin()` / `conn.commit()` / `conn.rollback()`, reading back customer IDs with `get_customer_by_email` after `upsert_customer`.
- **Query tests**: `rpcql/dealership_test.rpcql` defines executable `suite` tests runnable with `rpcql test`.

## `DealershipService` RPCs

- `search_inventory` — dynamic filtering, sorting, and pagination via `InventoryFilter`
- `get_catalog_overview` — composite `makes`, `body_styles`, and `featured_pick`
- `get_price_ranked_inventory` — window-ranked inventory per make
- `get_vehicle` — optional single-row lookup (`NOT_FOUND` when missing)
- `get_location` — required single-row lookup (`NOT_FOUND` when missing)
- `list_locations` — locations with available vehicle counts
- `update_vehicle` — partial update with `Patch` (`NOT_FOUND` when missing)
- `import_makes` — bulk insert ignoring duplicates
- `book_test_drive` — transactional customer upsert, `get_customer_by_email`, and test-drive insert
- `cancel_test_drive` — deletes a test drive (`NOT_FOUND` when missing)
- `record_sale` — transactional mark-sold (`FAILED_PRECONDITION` when unavailable), cancel scheduled test drives, customer upsert + `get_customer_by_email`, and sale insert
- `get_sales_dashboard` — salesperson leaderboard and recent sales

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

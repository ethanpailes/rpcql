# Car Dealership Example (Python + PostgreSQL)

Minimal Python backend RPC microservice (`DealershipService`) backed by PostgreSQL, `rpcql-pg-ext`, and `psycopg` 3.

RPC handlers in [main.py](./main.py) call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` directly inline (no separate `db.py` wrapper). Small stdlib-only RPC status, error, context, and logging helpers live in [src/rpc.py](./src/rpc.py). Multi-statement handlers wrap calls in `with conn.transaction():`.

## Showcased Features

- **Inline `schema::` module references**: `rpcql/sales.rpcql` references tables inline via `schema::<table>` rather than `import schema::...`.
- **Window functions**: `price_ranked_inventory` chains `.window(...)` with `row_number`, `lag`, and `sum` to rank available vehicles by price within each make.
- **Cardinality & composite returns**:
  - `First<R>` (`get_vehicle` returning `GetVehicleRow | None`, mapped to `NOT_FOUND` when missing)
  - `One<R>` (`require_location` returning `RequireLocationRow`, mapping missing-row errors to `NOT_FOUND`)
  - Composite struct return (`catalog_overview` returning `CatalogOverview` with `makes`, `body_styles`, and `featured_pick`)
- **Partial updates (`Patch`) & bulk inserts**: `update_vehicle` uses `PatchKeep`/`PatchSet`; `import_makes` bulk-inserts with `on_conflict`.
- **Transactions**: `book_test_drive` (with `SELECT ... FOR UPDATE`) and `record_sale` wrap multi-step writes in `conn.transaction()`.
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
- `book_test_drive` — transactional customer upsert and test-drive insert
- `cancel_test_drive` — deletes a test drive (`NOT_FOUND` when missing)
- `record_sale` — transactional mark-sold (`FAILED_PRECONDITION` when unavailable), cancel scheduled test drives, customer upsert, and sale insert
- `get_sales_dashboard` — salesperson leaderboard and recent sales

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

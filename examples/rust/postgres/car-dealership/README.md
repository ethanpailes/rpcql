# Car Dealership Example (Rust + PostgreSQL)

Backend `DealershipService` RPC microservice example backed by PostgreSQL (`tokio-postgres`) and `rpcql-pg-ext`, using a tiny in-process RPC layer in [src/rpc.rs](./src/rpc.rs) (no network or gRPC framework dependencies).

Every handler in [src/main.rs](./src/main.rs) calls the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` directly inline without a wrapper layer. Transactional handlers pass a `tokio_postgres::Transaction` straight into the same generated clients.

## RPCs
- `search_inventory` — filtered, sorted, paginated search (`inventory::search_inventory`)
- `get_catalog_overview` — composite `CatalogOverview` struct with `makes`, `body_styles`, and `featured_pick` (`inventory::catalog_overview`)
- `get_price_ranked_inventory` — chained `.window(...)` analytics with `row_number`, `lag`, and `sum` (`inventory::price_ranked_inventory`)
- `get_vehicle` — single optional lookup via `First<R>` (`Option<GetVehicleRow>`), mapped to `NotFound` when `None` (`inventory::get_vehicle`)
- `get_location` — required single-row lookup via `One<R>`, mapping missing-row errors to `NotFound` (`showroom::require_location`)
- `list_locations` — dealership locations with available vehicle counts (`showroom::list_locations`)
- `update_vehicle` — partial updates using `Patch<T>`, mapped to `NotFound` when missing (`inventory::update_vehicle`)
- `import_makes` — bulk insert with `on_conflict` ignoring duplicates (`inventory::import_makes`)
- `book_test_drive` — transaction with `SELECT ... FOR UPDATE` row lock, customer upsert, and test-drive insert
- `cancel_test_drive` — deletes a test drive, mapped to `NotFound` when 0 rows match (`showroom::delete_test_drive`)
- `record_sale` — transaction marking the vehicle sold (`FailedPrecondition` if 0 rows), cancelling scheduled test drives, upserting the customer, and recording the sale
- `get_sales_dashboard` — salesperson leaderboard and recent sales from `rpcql/sales.rpcql` using inline `schema::` table references

## Showcased `rpcql` Features
- Inline `schema::<table>` references without `import schema::...` (`rpcql/sales.rpcql`)
- Chained `.window(...)` functions (`row_number`, `lag`, `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`), `One<R>` (`require_location`), and composite `struct` (`catalog_overview`) query returns
- `Patch<T>` partial updates and bulk `insert` with `on_conflict`
- Declarative query tests in [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`). Pass `--setup` on the first run to enable the extension and load `schema.sql`, `seed.sql`, and `rpcql/sql/queries.sql`, then run the full RPC demo sequence:

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" cargo run -- --setup
```

`DATABASE_URL` defaults to `postgres://postgres@127.0.0.1:5432/car_dealership`.

## Query Tests & Codegen

Run the declarative `rpcql` test suite against a PostgreSQL database:

```bash
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

Regenerate `src/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

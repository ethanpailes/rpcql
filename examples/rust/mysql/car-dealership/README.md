# Car Dealership Example (Rust + MySQL)

Backend car-dealership RPC microservice example showcasing `rpcql` with the `mysql` dialect in Rust, using a tiny generic in-process `RpcServer` in [src/rpc.rs](./src/rpc.rs) (no network or gRPC framework dependencies).

Unlike PostgreSQL, MySQL has no server-side stored-procedure wrappers: each generated client embeds its compiled `.rpcqlc` module JSON, runs the `rpcql` script phase client-side via `rpcql-mysql`, and executes the resulting parameterized SQL (`?`) through the generated `MysqlExecutor` trait.

Every registered handler in `build_server()` in [src/main.rs](./src/main.rs) calls `InventoryClient`, `SalesClient`, and `ShowroomClient` directly inline without a wrapper service struct. Because MySQL does not support `RETURNING`, transactional handlers follow `upsert_customer` with `get_customer_by_email` (`First<R>` -> `Option<GetCustomerByEmailRow>`).

## RPCs
- `SearchInventory` — filtered, sorted, paginated search (`inventory::search_inventory`)
- `GetCatalogOverview` — composite `CatalogOverview` struct with `makes`, `body_styles`, and `featured_pick` (`inventory::catalog_overview`)
- `GetPriceRankedInventory` — chained `.window(...)` analytics with `row_number`, `lag`, and `sum` (`inventory::price_ranked_inventory`)
- `GetVehicle` — single optional lookup via `First<R>` (`Option<GetVehicleRow>`), mapped to `NotFound` when `None` (`inventory::get_vehicle`)
- `GetLocation` — required single-row lookup via `One<R>`, mapping missing-row errors to `NotFound` (`showroom::require_location`)
- `ListLocations` — dealership locations with available vehicle counts (`showroom::list_locations`)
- `UpdateVehicle` — partial updates using `Patch<T>`, mapped to `NotFound` when 0 rows match (`inventory::update_vehicle`)
- `ImportMakes` — bulk insert with `on_conflict` ignoring duplicate key conflicts (`inventory::import_makes`)
- `BookTestDrive` — transaction with `lock_vehicle_status` (`.lock_for_update()`), `upsert_customer` + `get_customer_by_email`, and `insert_test_drive`
- `CancelTestDrive` — deletes a test drive, mapped to `NotFound` when 0 rows match (`showroom::delete_test_drive`)
- `RecordSale` — transaction calling `mark_vehicle_sold` (`FailedPrecondition` if 0 rows), `cancel_scheduled_test_drives`, `upsert_customer` + `get_customer_by_email`, and `record_sale`
- `GetSalesDashboard` — salesperson leaderboard and recent sales from `rpcql/sales.rpcql` using inline `schema::` table references

## Showcased `rpcql` Features
- Inline `schema::<table>` references without `import schema::...` (`rpcql/sales.rpcql`)
- Chained `.window(...)` functions (`row_number`, `lag`, `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`, `get_customer_by_email`), `One<R>` (`require_location`), and composite `struct` (`catalog_overview`) query returns
- `Patch<T>` partial updates and bulk `insert` with `on_conflict`
- Runtime schema verification via `InventoryClient::introspect_sql()` and `verify_schema(&mut session, ...)`
- Declarative query tests in [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql)

## Build

```sh
cargo check --offline
```

## Wire a MySQL Driver

This example does not pin an external MySQL driver crate so it builds cleanly offline. To run the RPC demo against a live MySQL or MariaDB server:

1. Create a database and load `schema.sql` and `seed.sql` (set `DATABASE_URL`, default `mysql://root@127.0.0.1:3306/car_dealership`).
2. Add your preferred driver (for example `mysql = "25"`) to `Cargo.toml`.
3. Implement `DbSession` in `src/main.rs` by forwarding `query`/`execute` and translating between `rpcql_mysql::MysqlScalar` and the driver's `Value` type, verify the schema using `InventoryClient::introspect_sql()` and `verify_schema(&mut session, ...)`, and call `run_demo(&mut session)` (or `build_server()` to dispatch individual RPCs).

## Query Tests & Codegen

Run the declarative `rpcql` test suite against a MySQL database:

```sh
../../../../target/debug/rpcql test --db-url "mysql://root@127.0.0.1:3306/car_dealership"
```

Regenerate clients:

```sh
cargo build -p rpcql -p rpcqlc -p rpcql-gen
../../../../target/debug/rpcql gen
```

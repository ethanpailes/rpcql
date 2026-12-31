# Car Dealership Example (Rust + SQLite)

Backend car-dealership RPC microservice example backed by embedded SQLite (`rusqlite` + `rpcql-sqlite`), using a tiny generic in-process `RpcServer` in [src/rpc.rs](./src/rpc.rs) (no network or gRPC framework dependencies).

Every registered handler in [src/main.rs](./src/main.rs) calls the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` in `src/rpcql/` directly inline without a wrapper service struct.

## RPCs
- `SearchInventory` — filtered, sorted, paginated search (`inventory::search_inventory`)
- `GetCatalogOverview` — composite `CatalogOverview` struct with `makes`, `body_styles`, and `featured_pick` (`inventory::catalog_overview`)
- `GetPriceRankedInventory` — chained `.window(...)` analytics with `row_number`, `lag`, and `sum` (`inventory::price_ranked_inventory`)
- `GetVehicle` — single optional lookup via `First<R>` (`Option<GetVehicleRow>`), mapped to `NotFound` when `None` (`inventory::get_vehicle`)
- `GetLocation` — required single-row lookup via `One<R>`, mapping missing-row errors to `NotFound` (`showroom::require_location`)
- `ListLocations` — dealership locations with available vehicle counts (`showroom::list_locations`)
- `UpdateVehicle` — partial updates using `Patch<T>`, mapped to `NotFound` when missing (`inventory::update_vehicle`)
- `ImportMakes` — bulk insert with `on_conflict` ignoring duplicates (`inventory::import_makes`)
- `BookTestDrive` — immediate transaction checking availability, upserting the customer, and inserting the appointment
- `CancelTestDrive` — deletes a test drive, mapped to `NotFound` when 0 rows match (`showroom::delete_test_drive`)
- `RecordSale` — immediate transaction marking the vehicle sold (`FailedPrecondition` if 0 rows), cancelling scheduled test drives, upserting the customer, and recording the sale
- `GetSalesDashboard` — salesperson leaderboard and recent sales from `rpcql/sales.rpcql` using inline `schema::` table references

## Showcased `rpcql` Features
- Inline `schema::<table>` references without `import schema::...` (`rpcql/sales.rpcql`)
- Chained `.window(...)` functions (`row_number`, `lag`, `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`), `One<R>` (`require_location`), and composite `struct` (`catalog_overview`) query returns
- `Patch<T>` partial updates and bulk `insert` with `on_conflict`
- Declarative query tests in [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql)

## Running

Runs a demo sequence of all RPCs (including hits, `NotFound` misses, and `FailedPrecondition` on a sold vehicle) against an in-memory database by default, applying `schema.sql` and `seed.sql` automatically:

```bash
cargo run
```

To use a file-backed SQLite database, set `DATABASE_PATH` (pass `--setup` on the first run to apply `schema.sql` and `seed.sql`):

```bash
DATABASE_PATH="dealership.db" cargo run -- --setup
```

## Query Tests & Codegen

Run the declarative `rpcql` test suite:

```bash
../../../../target/debug/rpcql test
```

Regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

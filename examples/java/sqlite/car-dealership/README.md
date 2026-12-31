# Car Dealership Example (Java + SQLite)

Backend Java 22+ `DealershipService` RPC microservice example backed by embedded SQLite via the generic `rpcql-sqlite` C API and the zero-dependency Foreign Function & Memory wrapper in `java/rpcqlsqlite`.

Handlers in [DealershipService.java](./src/main/java/DealershipService.java) call the generated `src/main/java/rpcql/*Client.java` classes directly inline (no separate DB wrapper), using the minimal JDK-only primitives in [Rpc.java](./src/main/java/Rpc.java). [Main.java](./src/main/java/Main.java) runs a demo sequence exercising every RPC (including hit and `NOT_FOUND` / `FAILED_PRECONDITION` paths) and exits `0`.

## RPCs

- `listLocations` — all dealership locations with available vehicle counts
- `getLocation` — single location via `requireLocation` (`One<R>`), mapping missing rows to `NOT_FOUND`
- `getCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, and `featuredPick`)
- `searchInventory` — filtered, sorted, paginated catalog search
- `getPriceRankedInventory` — chained `.window(...)` queries using `row_number`, `lag`, and framed `sum`
- `getVehicle` — single vehicle via `getVehicle` (`First<R>`), throwing `NOT_FOUND` when empty
- `updateVehicle` — partial update using `Patch<T>`, throwing `NOT_FOUND` when missing
- `importMakes` — bulk insert with `on_conflict` duplicate handling
- `bookTestDrive` — transactional customer upsert (`upsertCustomer`) and test-drive booking (`insertTestDrive`)
- `cancelTestDrive` — delete test drive, throwing `NOT_FOUND` when 0 rows are affected
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `getSalesDashboard` — salesperson leaderboard and recent sales from the inline `schema::` `sales` module

## Showcased `rpcql` Features

- Inline `schema::` table references in `rpcql/sales.rpcql`
- Chained `.window(...)` clauses (`row_number`, `lag`, `rows(..=@)` running `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`), `One<R>` (`require_location`), and composite record returns (`catalog_overview`)
- Partial updates (`Patch<T>`) and bulk inserts with `on_conflict`
- Query tests in `rpcql/dealership_test.rpcql` runnable via `rpcql test`

## Prerequisites & Running

Build `rpcql-sqlite` (and the CLI tools for `gen` / `test`) from the repository root:

```bash
cargo build -p rpcql-sqlite -p rpcql -p rpcqlc -p rpcql-gen
```

Compile and run the demo (in-memory DB with `schema.sql` and `seed.sql` applied automatically):

```bash
javac --release 22 -d build \
  ../../../../java/rpcqlsqlite/src/main/java/rpcqlsqlite/*.java \
  src/main/java/rpcql/*.java \
  src/main/java/*.java
java --enable-native-access=ALL-UNNAMED -cp build Main
```

Optional env vars: `DATABASE_PATH` (defaults to `:memory:`; pass `--setup` on first run with a file DB to apply schema and seed), `RPCQL_SQLITE_LIB` (explicit path to `librpcql_sqlite`).

To run the `rpcql` query test suite (`rpcql/dealership_test.rpcql`):

```bash
../../../../target/debug/rpcql test
```

To regenerate `src/main/java/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

# Car Dealership Example (Java + SQLite)

Backend Java 22+ RPC microservice example backed by embedded SQLite via the generic `rpcql-sqlite` C API and the zero-dependency Foreign Function & Memory wrapper in `java/rpcqlsqlite`.

In [Main.java](./src/main/java/Main.java), RPC handlers are named `static` methods bound by method reference on the minimal JDK-only `Rpc.Server<Database>` from [Rpc.java](./src/main/java/Rpc.java), calling the generated `src/main/java/rpcql/*Client.java` classes directly (no manual service or DB wrapper). `runDemo` calls every RPC directly on the server (including hit and `NOT_FOUND` / `FAILED_PRECONDITION` paths) and exits `0`.

## RPCs

- `ListLocations` — all dealership locations with available vehicle counts
- `GetLocation` — single location via `requireLocation` (`One<R>`), mapping missing rows to `NOT_FOUND`
- `GetCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, and `featuredPick`)
- `SearchInventory` — filtered, sorted, paginated catalog search
- `GetPriceRankedInventory` — chained `.window(...)` queries using `row_number`, `lag`, and framed `sum`
- `GetVehicle` — single vehicle via `getVehicle` (`First<R>`), throwing `NOT_FOUND` when empty
- `UpdateVehicle` — partial update using `Patch<T>`, throwing `NOT_FOUND` when missing
- `ImportMakes` — bulk insert with `on_conflict` duplicate handling
- `BookTestDrive` — transactional customer upsert (`upsertCustomer`) and test-drive booking (`insertTestDrive`)
- `CancelTestDrive` — delete test drive, throwing `NOT_FOUND` when 0 rows are affected
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `GetSalesDashboard` — salesperson leaderboard and recent sales from the inline `schema::` `sales` module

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

# Car Dealership Example (Kotlin + SQLite)

Minimal backend RPC microservice in Kotlin (1.9+, JVM 22+, stdlib only) backed by embedded SQLite via the generic `rpcql-sqlite` C API and the shared Java FFM runtime in `java/rpcqlsqlite`.

[Rpc.kt](./src/main/kotlin/Rpc.kt) defines a minimal `StatusCode`, `RpcException`, `RpcContext`, `RpcResult` (`Ok` / `Err`), and `RpcServer<State>` (`handle` / `call`). [Main.kt](./src/main/kotlin/Main.kt) defines 12 top-level `handle*` functions that call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` directly, binds them by reference on `RpcServer(database)` in `buildServer` (e.g. `server.handle("GetVehicle", ::handleGetVehicle)`), runs a demo sequence exercising all RPCs (including `NOT_FOUND` and `FAILED_PRECONDITION` responses), and exits `0`.

## Showcased `rpcql` Features
- **Inline `schema::` references**: `rpcql/sales.rpcql` queries `schema::<table>` directly without `import schema::...`.
- **Chained `.window(...)`**: `price_ranked_inventory` computes `row_number()`, `lag()`, and a running `sum()` over `rows(..=@)`.
- **Cardinality & composite returns**:
  - `First<R>`: `get_vehicle` returns a nullable `GetVehicleRow?` (mapped to `NOT_FOUND` when `null`).
  - `One<R>`: `require_location` returns `RequireLocationRow` and fails when missing (mapped to `NOT_FOUND`).
  - Composite struct: `catalog_overview` returns `CatalogOverview` (`makes`, `bodyStyles`, and nullable `featuredPick`).
- **Partial updates & bulk upsert**: `Patch<T>` (`Keep` / `Set`) in `update_vehicle`, `on_conflict` in `import_makes` and `upsert_customer`.
- **Transactions**: `BookTestDrive` and `RecordSale` pass a `database.beginImmediate()` `Transaction` straight into the generated clients.
- **Query test suite**: `rpcql/dealership_test.rpcql` defines isolated fixture and parameterized tests runnable via `rpcql test`.

## RPC Methods
- `ListLocations` — all locations with available vehicle counts
- `GetLocation` — single location via `requireLocation` (`NOT_FOUND` when missing)
- `SearchInventory` — filtered, sorted, paginated inventory search
- `GetCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, `featuredPick`)
- `GetPriceRankedInventory` — available vehicles ranked by price within each make
- `GetVehicle` — single vehicle via `getVehicle` (`NOT_FOUND` when `null`)
- `UpdateVehicle` — partial update via `Patch<T>` (`NOT_FOUND` when missing)
- `ImportMakes` — bulk insert with `on_conflict`
- `BookTestDrive` — transactional customer upsert + test-drive insert
- `CancelTestDrive` — delete test drive (`NOT_FOUND` when 0 rows deleted)
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` when 0 rows), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `GetSalesDashboard` — `salespersonLeaderboard` + `recentSales`

## Prerequisites & Running

Build `rpcql-sqlite` from the repository root:

```bash
cargo build -p rpcql-sqlite
```

Compile the Java FFM runtime and Kotlin service, then run (uses `:memory:` and applies `schema.sql` and `seed.sql` automatically when `DATABASE_PATH` is unset):

```bash
javac -d build ../../../../java/rpcqlsqlite/src/main/java/rpcqlsqlite/*.java
kotlinc -jvm-target 21 -cp build src/main/kotlin/rpcql/*.kt src/main/kotlin/*.kt -include-runtime -d build/app.jar
java --enable-native-access=ALL-UNNAMED -cp build/app.jar:build MainKt
```

Optional env vars: `DATABASE_PATH` (defaults to `:memory:`; pass `--setup` on first run against a file DB to apply `schema.sql` and `seed.sql`), `RPCQL_SQLITE_LIB` (explicit path to `librpcql_sqlite`).

## Query Tests & Codegen

Run the `rpcql/dealership_test.rpcql` suite (in-memory SQLite, no external server required):

```bash
../../../../target/debug/rpcql test
```

Regenerate `src/main/kotlin/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

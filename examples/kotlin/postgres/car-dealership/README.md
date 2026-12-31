# Car Dealership Example (Kotlin + PostgreSQL)

Minimal backend RPC microservice in Kotlin (1.9+, stdlib + standard JDBC) backed by PostgreSQL and `rpcql-pg-ext`.

[Rpc.kt](./src/main/kotlin/Rpc.kt) defines a minimal `StatusCode`, `RpcException`, `RpcContext`, `RpcResult` (`Ok` / `Err`), and `RpcServer<State>` (`handle` / `call`). [Main.kt](./src/main/kotlin/Main.kt) defines 12 top-level `handle*` functions that call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` directly (toggling `connection.autoCommit = false` inside multi-statement handlers), binds them by reference on `RpcServer(connection)` in `buildServer` (e.g. `server.handle("GetVehicle", ::handleGetVehicle)`), runs a demo sequence exercising all RPCs (including `NOT_FOUND` and `FAILED_PRECONDITION` responses), and exits `0`.

## Showcased `rpcql` Features
- **Inline `schema::` references**: `rpcql/sales.rpcql` queries `schema::<table>` directly without `import schema::...`.
- **Chained `.window(...)`**: `price_ranked_inventory` computes `row_number()`, `lag()`, and a running `sum()` over `rows(..=@)`.
- **Cardinality & composite returns**:
  - `First<R>`: `get_vehicle` returns a nullable `GetVehicleRow?` (mapped to `NOT_FOUND` when `null`).
  - `One<R>`: `require_location` returns `RequireLocationRow` and fails when missing (mapped to `NOT_FOUND`).
  - Composite struct: `catalog_overview` returns `CatalogOverview` (`makes`, `bodyStyles`, and nullable `featuredPick`).
- **Partial updates & bulk upsert**: `Patch<T>` (`Keep` / `Set`) in `update_vehicle`, `on_conflict` in `import_makes` and `upsert_customer`.
- **Transactions**: `BookTestDrive` (with `lockVehicleStatus` / `.lock_for_update()`) and `RecordSale` run atomically on the JDBC connection.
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
- `BookTestDrive` — transactional `lockVehicleStatus` check, customer upsert, and test-drive insert
- `CancelTestDrive` — delete test drive (`NOT_FOUND` when 0 rows deleted)
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` when 0 rows), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `GetSalesDashboard` — `salespersonLeaderboard` + `recentSales`

## Prerequisites & Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`) and the PostgreSQL JDBC driver JAR (e.g. `postgresql-42.7.x.jar`) on the runtime classpath. Passing `--setup` enables `rpcql_pg_ext` and applies `schema.sql` and `seed.sql`; `rpcql/sql/queries.sql` is loaded on startup.

```bash
createdb car_dealership
kotlinc -jvm-target 21 src/main/kotlin/rpcql/*.kt src/main/kotlin/*.kt -include-runtime -d build/app.jar
DATABASE_URL="jdbc:postgresql://127.0.0.1:5432/car_dealership?user=postgres" \
  java -cp "build/app.jar:/path/to/postgresql.jar" MainKt --setup
```

## Query Tests & Codegen

Run the `rpcql/dealership_test.rpcql` suite (runs inside a rolled-back transaction in a temporary schema; does not require `rpcql-pg-ext`):

```bash
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

Regenerate `src/main/kotlin/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

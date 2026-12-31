# Car Dealership Example (Kotlin + PostgreSQL)

Minimal backend RPC microservice (`DealershipService`) in Kotlin (1.9+, stdlib + standard JDBC) backed by PostgreSQL and `rpcql-pg-ext`.

Every handler in [DealershipService.kt](./src/main/kotlin/DealershipService.kt) calls the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` directly inline with no thin database wrapper. Multi-statement handlers toggle `connection.autoCommit = false` and pass the connection straight into the generated clients. [Rpc.kt](./src/main/kotlin/Rpc.kt) defines a minimal `StatusCode`, `RpcException`, `RpcContext`, `RpcResult`, and `invoke` helper, and [Main.kt](./src/main/kotlin/Main.kt) runs a demo sequence exercising all RPCs (including `NOT_FOUND` and `FAILED_PRECONDITION` responses) and exits `0`.

## Showcased `rpcql` Features
- **Inline `schema::` references**: `rpcql/sales.rpcql` queries `schema::<table>` directly without `import schema::...`.
- **Chained `.window(...)`**: `price_ranked_inventory` computes `row_number()`, `lag()`, and a running `sum()` over `rows(..=@)`.
- **Cardinality & composite returns**:
  - `First<R>`: `get_vehicle` returns a nullable `GetVehicleRow?` (mapped to `NOT_FOUND` when `null`).
  - `One<R>`: `require_location` returns `RequireLocationRow` and fails when missing (mapped to `NOT_FOUND`).
  - Composite struct: `catalog_overview` returns `CatalogOverview` (`makes`, `bodyStyles`, and nullable `featuredPick`).
- **Partial updates & bulk upsert**: `Patch<T>` (`Keep` / `Set`) in `update_vehicle`, `on_conflict` in `import_makes` and `upsert_customer`.
- **Transactions**: `bookTestDrive` (with `SELECT ... FOR UPDATE` row lock) and `recordSale` run atomically on the JDBC connection.
- **Query test suite**: `rpcql/dealership_test.rpcql` defines isolated fixture and parameterized tests runnable via `rpcql test`.

## RPC Methods
- `listLocations` — all locations with available vehicle counts
- `getLocation` — single location via `requireLocation` (`NOT_FOUND` when missing)
- `searchInventory` — filtered, sorted, paginated inventory search
- `getCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, `featuredPick`)
- `getPriceRankedInventory` — available vehicles ranked by price within each make
- `getVehicle` — single vehicle via `getVehicle` (`NOT_FOUND` when `null`)
- `updateVehicle` — partial update via `Patch<T>` (`NOT_FOUND` when missing)
- `importMakes` — bulk insert with `on_conflict`
- `bookTestDrive` — transactional `FOR UPDATE` check, customer upsert, and test-drive insert
- `cancelTestDrive` — delete test drive (`NOT_FOUND` when 0 rows deleted)
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` when 0 rows), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `getSalesDashboard` — `salespersonLeaderboard` + `recentSales`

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

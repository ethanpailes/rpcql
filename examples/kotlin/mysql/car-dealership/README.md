# Car Dealership Example (Kotlin + MySQL)

Minimal backend RPC microservice in Kotlin (1.9+ / 2.x, JVM 22+, JDBC + shared FFM `java/rpcqlmysql` planner) backed by MySQL or MariaDB.

[Rpc.kt](./src/main/kotlin/Rpc.kt) defines a minimal `StatusCode`, `RpcException`, `RpcContext`, `RpcResult` (`Ok` / `Err`), and `RpcServer<State>` (`handle` / `call`). [Main.kt](./src/main/kotlin/Main.kt) verifies the schema with `verifySchema()` on all three generated clients, defines 12 top-level `handle*` functions that call `InventoryClient`, `SalesClient`, and `ShowroomClient` directly, binds them by reference on `RpcServer(connection)` in `buildServer` (e.g. `server.handle("GetVehicle", ::handleGetVehicle)`), runs a demo sequence exercising all RPCs (including `NOT_FOUND` and `FAILED_PRECONDITION` responses), and exits `0`.

## Showcased `rpcql` Features
- **Inline `schema::` references**: `rpcql/sales.rpcql` queries `schema::<table>` directly without `import schema::...`.
- **Chained `.window(...)`**: `price_ranked_inventory` computes `row_number()`, `lag()`, and a running `sum()` over `rows(..=@)`.
- **Cardinality & composite returns**:
  - `First<R>`: `get_vehicle` and `get_customer_by_email` return nullable row types (`GetVehicleRow?`, `GetCustomerByEmailRow?`).
  - `One<R>`: `require_location` returns `RequireLocationRow` and fails when missing (mapped to `NOT_FOUND`).
  - Composite struct: `catalog_overview` returns `CatalogOverview` (`makes`, `bodyStyles`, and nullable `featuredPick`).
- **Partial updates & bulk upsert**: `Patch<T>` (`Keep` / `Set`) in `update_vehicle`, `on_conflict` in `import_makes` and `upsert_customer` (followed by `getCustomerByEmail` since MySQL lacks `RETURNING`).
- **Transactions**: `BookTestDrive` (with `lockVehicleStatus` / `.lock_for_update()`) and `RecordSale` run atomically on the JDBC connection.
- **Query test suite**: `rpcql/dealership_test.rpcql` defines isolated fixture and parameterized tests runnable via `rpcql test`.

## RPC Methods
- `ListLocations` — all locations with available vehicle counts
- `GetLocation` — single location via `requireLocation` (`NOT_FOUND` when missing)
- `SearchInventory` — filtered, sorted, paginated inventory search
- `GetCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, `featuredPick`)
- `GetPriceRankedInventory` — available vehicles ranked by price within each make
- `GetVehicle` — single vehicle via `getVehicle` (`NOT_FOUND` when `null`)
- `UpdateVehicle` — partial update via `Patch<T>` (`NOT_FOUND` when 0 rows updated)
- `ImportMakes` — bulk insert with `on_conflict`
- `BookTestDrive` — transactional `lockVehicleStatus` check, `upsertCustomer`, `getCustomerByEmail`, and `insertTestDrive`
- `CancelTestDrive` — delete test drive (`NOT_FOUND` when 0 rows deleted)
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` when 0 rows), `cancelScheduledTestDrives`, `upsertCustomer`, `getCustomerByEmail`, and `recordSale`
- `GetSalesDashboard` — `salespersonLeaderboard` + `recentSales`

## Prerequisites

- JDK 22+ and Kotlin 1.9+ / 2.x (`kotlinc`)
- Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

- A MySQL JDBC driver JAR (e.g. `mysql-connector-j.jar` or `mariadb-java-client.jar`).

## Compile and Run

```sh
javac -d out/java ../../../../java/rpcqlmysql/src/main/java/rpcqlmysql/*.java
kotlinc -jvm-target 21 -cp out/java -d out/app.jar -include-runtime \
  src/main/kotlin/rpcql/*.kt \
  src/main/kotlin/*.kt

DATABASE_URL='jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true' \
  java --enable-native-access=ALL-UNNAMED -cp out/java:out/app.jar:/path/to/mysql-connector-j.jar MainKt --setup
```

Optional env vars: `DATABASE_URL` (defaults to `jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true`), `RPCQL_MYSQL_LIB` (explicit path to `librpcql_mysql`).

## Query Tests & Codegen

Run the `rpcql/dealership_test.rpcql` suite (creates and drops a temporary database and rolls back each test case):

```sh
../../../../target/debug/rpcql test --db-url 'mysql://root@127.0.0.1:3306'
```

Regenerate `src/main/kotlin/rpcql/`:

```sh
../../../../target/debug/rpcql gen
```

# Car Dealership Example (Kotlin + MySQL)

Minimal backend RPC microservice (`DealershipService`) in Kotlin (1.9+ / 2.x, JVM 22+, JDBC + shared FFM `java/rpcqlmysql` planner) backed by MySQL or MariaDB.

Every handler in [DealershipService.kt](./src/main/kotlin/DealershipService.kt) calls the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` directly inline with no thin database wrapper. Startup calls `verifySchema()` on all three clients before invoking the service. [Rpc.kt](./src/main/kotlin/Rpc.kt) defines a minimal `StatusCode`, `RpcException`, `RpcContext`, `RpcResult`, and `invoke` helper, and [Main.kt](./src/main/kotlin/Main.kt) runs a demo sequence exercising all RPCs (including `NOT_FOUND` and `FAILED_PRECONDITION` responses) and exits `0`.

## Showcased `rpcql` Features
- **Inline `schema::` references**: `rpcql/sales.rpcql` queries `schema::<table>` directly without `import schema::...`.
- **Chained `.window(...)`**: `price_ranked_inventory` computes `row_number()`, `lag()`, and a running `sum()` over `rows(..=@)`.
- **Cardinality & composite returns**:
  - `First<R>`: `get_vehicle` and `get_customer_by_email` return nullable row types (`GetVehicleRow?`, `GetCustomerByEmailRow?`).
  - `One<R>`: `require_location` returns `RequireLocationRow` and fails when missing (mapped to `NOT_FOUND`).
  - Composite struct: `catalog_overview` returns `CatalogOverview` (`makes`, `bodyStyles`, and nullable `featuredPick`).
- **Partial updates & bulk upsert**: `Patch<T>` (`Keep` / `Set`) in `update_vehicle`, `on_conflict` in `import_makes` and `upsert_customer` (followed by `getCustomerByEmail` since MySQL lacks `RETURNING`).
- **Transactions**: `bookTestDrive` (with `SELECT ... FOR UPDATE` row lock) and `recordSale` run atomically on the JDBC connection.
- **Query test suite**: `rpcql/dealership_test.rpcql` defines isolated fixture and parameterized tests runnable via `rpcql test`.

## RPC Methods
- `listLocations` — all locations with available vehicle counts
- `getLocation` — single location via `requireLocation` (`NOT_FOUND` when missing)
- `searchInventory` — filtered, sorted, paginated inventory search
- `getCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, `featuredPick`)
- `getPriceRankedInventory` — available vehicles ranked by price within each make
- `getVehicle` — single vehicle via `getVehicle` (`NOT_FOUND` when `null`)
- `updateVehicle` — partial update via `Patch<T>` (`NOT_FOUND` when 0 rows updated)
- `importMakes` — bulk insert with `on_conflict`
- `bookTestDrive` — transactional `FOR UPDATE` check, `upsertCustomer`, `getCustomerByEmail`, and `insertTestDrive`
- `cancelTestDrive` — delete test drive (`NOT_FOUND` when 0 rows deleted)
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` when 0 rows), `cancelScheduledTestDrives`, `upsertCustomer`, `getCustomerByEmail`, and `recordSale`
- `getSalesDashboard` — `salespersonLeaderboard` + `recentSales`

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

# Car Dealership Example (Java + MySQL)

Backend Java 22+ RPC microservice example showcasing `rpcql` with the `mysql` dialect (standard JDBC + JDK 22+ FFM `java/rpcqlmysql` planner).

In [Main.java](./src/main/java/Main.java), RPC handlers are named `static` methods bound by method reference on the minimal JDK-only `Rpc.Server<Connection>` from [Rpc.java](./src/main/java/Rpc.java), calling the generated `src/main/java/rpcql/*Client.java` classes directly (no manual service or DB wrapper). `Main` verifies the live schema with `verifySchema()`, calls every RPC directly on the server (including hit and `NOT_FOUND` / `FAILED_PRECONDITION` paths), and exits `0`.

## RPCs

- `ListLocations` — all dealership locations with available vehicle counts
- `GetLocation` — single location via `requireLocation` (`One<R>`), mapping missing rows to `NOT_FOUND`
- `GetCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, and `featuredPick`)
- `SearchInventory` — filtered, sorted, paginated catalog search
- `GetPriceRankedInventory` — chained `.window(...)` queries using `row_number`, `lag`, and framed `sum`
- `GetVehicle` — single vehicle via `getVehicle` (`First<R>`), throwing `NOT_FOUND` when empty
- `UpdateVehicle` — partial update using `Patch<T>`, throwing `NOT_FOUND` when missing
- `ImportMakes` — bulk insert with `on_conflict` duplicate handling
- `BookTestDrive` — transactional `lockVehicleStatus` (`.lock_for_update()`), `upsertCustomer`, `getCustomerByEmail`, and `insertTestDrive`
- `CancelTestDrive` — delete test drive, throwing `NOT_FOUND` when 0 rows are affected
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, `getCustomerByEmail`, and `recordSale`
- `GetSalesDashboard` — salesperson leaderboard and recent sales from the inline `schema::` `sales` module

## Showcased `rpcql` Features

- Inline `schema::` table references in `rpcql/sales.rpcql`
- Chained `.window(...)` clauses (`row_number`, `lag`, `rows(..=@)` running `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`, `get_customer_by_email`), `One<R>` (`require_location`), and composite record returns (`catalog_overview`)
- Partial updates (`Patch<T>`) and bulk inserts with `on_conflict`
- Runtime schema verification via `verifySchema()`
- Query tests in `rpcql/dealership_test.rpcql` runnable via `rpcql test`

## Prerequisites

- JDK 22+ (with `--enable-native-access=ALL-UNNAMED`)
- Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

- A MySQL JDBC driver JAR (e.g. `mysql-connector-j.jar` or `mariadb-java-client.jar`).

## Compile and run

```sh
javac --release 22 -d out \
  ../../../../java/rpcqlmysql/src/main/java/rpcqlmysql/*.java \
  src/main/java/rpcql/*.java \
  src/main/java/*.java

DATABASE_URL='jdbc:mysql://127.0.0.1:3306/car_dealership?user=root&allowMultiQueries=true' \
  java --enable-native-access=ALL-UNNAMED -cp out:/path/to/mysql-connector-j.jar Main --setup
```

Optional env var: `RPCQL_MYSQL_LIB` (explicit path to `librpcql_mysql`).

## Test and regenerate

```sh
../../../../target/debug/rpcql test --db-url 'mysql://root@127.0.0.1:3306/car_dealership'
../../../../target/debug/rpcql gen
```

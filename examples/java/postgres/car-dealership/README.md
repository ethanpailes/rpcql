# Car Dealership Example (Java + PostgreSQL)

Backend Java 22+ `DealershipService` RPC microservice example backed by PostgreSQL (`rpcql-pg-ext`) and standard JDBC.

Handlers in [DealershipService.java](./src/main/java/DealershipService.java) call the generated `src/main/java/rpcql/*Client.java` classes directly inline (no separate DB wrapper), using the minimal JDK-only primitives in [Rpc.java](./src/main/java/Rpc.java). Multi-statement handlers toggle `connection.setAutoCommit(false)` and pass the connection straight into the same generated clients. [Main.java](./src/main/java/Main.java) runs a demo sequence exercising every RPC (including hit and `NOT_FOUND` / `FAILED_PRECONDITION` paths) and exits `0`.

## RPCs

- `listLocations` — all dealership locations with available vehicle counts
- `getLocation` — single location via `requireLocation` (`One<R>`), mapping missing rows to `NOT_FOUND`
- `getCatalogOverview` — composite `CatalogOverview` (`makes`, `bodyStyles`, and `featuredPick`)
- `searchInventory` — filtered, sorted, paginated catalog search
- `getPriceRankedInventory` — chained `.window(...)` queries using `row_number`, `lag`, and framed `sum`
- `getVehicle` — single vehicle via `getVehicle` (`First<R>`), throwing `NOT_FOUND` when empty
- `updateVehicle` — partial update using `Patch<T>`, throwing `NOT_FOUND` when missing
- `importMakes` — bulk insert with `on_conflict` duplicate handling
- `bookTestDrive` — transactional `SELECT ... FOR UPDATE` lock, `upsertCustomer`, and `insertTestDrive`
- `cancelTestDrive` — delete test drive, throwing `NOT_FOUND` when 0 rows are affected
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `getSalesDashboard` — salesperson leaderboard and recent sales from the inline `schema::` `sales` module

## Showcased `rpcql` Features

- Inline `schema::` table references in `rpcql/sales.rpcql`
- Chained `.window(...)` clauses (`row_number`, `lag`, `rows(..=@)` running `sum`) in `price_ranked_inventory`
- `First<R>` (`get_vehicle`), `One<R>` (`require_location`), and composite record returns (`catalog_overview`)
- Partial updates (`Patch<T>`) and bulk inserts with `on_conflict`
- Query tests in `rpcql/dealership_test.rpcql` runnable via `rpcql test`

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`) and the PostgreSQL JDBC driver jar (e.g. `postgresql-42.7.x.jar`) on the runtime classpath. Passing `--setup` installs `rpcql_pg_ext`, applies `schema.sql` and `seed.sql`, and loads `rpcql/sql/queries.sql`:

```bash
createdb car_dealership
javac --release 22 -d build src/main/java/rpcql/*.java src/main/java/*.java
DATABASE_URL="jdbc:postgresql://127.0.0.1:5432/car_dealership?user=postgres" \
  java -cp "build:/path/to/postgresql.jar" Main --setup
```

To run the `rpcql` query test suite (`rpcql/dealership_test.rpcql`):

```bash
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

To regenerate `src/main/java/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

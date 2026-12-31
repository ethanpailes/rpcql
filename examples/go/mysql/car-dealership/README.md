# Car Dealership Example (Go + MySQL)

Backend car-dealership RPC microservice example backed by MySQL (`database/sql` + `go/rpcqlmysql` cgo planner).

## Layout

- [rpc.go](./rpc.go) — tiny stdlib-only in-process RPC server (`StatusCode`, `StatusError`, `NewStatusError`, `Context`, `NewRPCContext`, `Server`, `NewServer`, `Handle`, `Call`)
- [main.go](./main.go) — connects to MySQL via `database/sql`, applies embedded `schema.sql` / `seed.sql` on `--setup`, calls `VerifySchema` on all generated clients, registers all 12 top-level RPC handler functions by name on `Server` (calling generated `internal/rpcql/{inventory,sales,showroom}` clients directly with no wrapper struct), runs a demo sequence exercising every RPC (including `NOT_FOUND` cases), and exits `0`
- [driver_mysql.go](./driver_mysql.go) — blank-imports `github.com/go-sql-driver/mysql` unless built with `-tags no_mysql_driver`
- [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql) — `rpcql` query test suite

## Showcased RPCQL Features

- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`GetSalesDashboard`, `RecordSale`)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, framed `sum`) in `GetPriceRankedInventory`
- **Cardinality & composite returns**: `First<R>` (`GetVehicle`, `GetCustomerByEmail`), `One<R>` (`GetLocation` via `RequireLocation`), and composite `CatalogOverview` (`GetCatalogOverview`)
- **Partial updates with `Patch<T>`** (`UpdateVehicle`)
- **Bulk insert with `on_conflict`** (`ImportMakes`)
- **Transactions** passing `*sql.Tx` directly to generated clients, using `UpsertCustomer` + `GetCustomerByEmail` (`BookTestDrive`, `RecordSale`)
- **Startup schema verification** via `VerifySchema`
- **Declarative query tests** via `rpcql test`

## RPCs

- `SearchInventory` — filtered, sorted, paginated inventory search
- `GetCatalogOverview` — composite make/body-style counts plus lowest-priced featured pick
- `GetPriceRankedInventory` — vehicles ranked within each make with prior price and running total
- `GetVehicle` — single-vehicle lookup (`NOT_FOUND` when missing)
- `GetLocation` — required location lookup (`NOT_FOUND` when missing)
- `ListLocations` — all locations with available vehicle counts
- `UpdateVehicle` — partial update using `VehiclePatch` (`NOT_FOUND` when 0 rows updated)
- `ImportMakes` — bulk insert ignoring duplicate keys
- `BookTestDrive` — transactional `LockVehicleStatus` (`.lock_for_update()`), customer upsert + email lookup, and test-drive insert
- `CancelTestDrive` — deletes a test drive (`NOT_FOUND` when 0 rows affected)
- `RecordSale` — transactional mark-sold, test-drive cancellation, customer upsert + email lookup, and sale insert
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites

Build `rpcql-mysql` and the CLI tools from the repository root:

```sh
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
```

Fetch the MySQL driver (for running against a live server):

```sh
go get github.com/go-sql-driver/mysql
```

## Run, Test & Regenerate

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then:

```sh
DATABASE_URL='root@tcp(127.0.0.1:3306)/car_dealership?multiStatements=true' go run . --setup
```

Compile without `github.com/go-sql-driver/mysql` (e.g. offline):

```sh
go build -tags no_mysql_driver .
```

Run the query test suite:

```sh
../../../../target/debug/rpcql test --db-url 'mysql://root@127.0.0.1:3306/car_dealership'
```

Regenerate `internal/rpcql/`:

```sh
../../../../target/debug/rpcql gen
```

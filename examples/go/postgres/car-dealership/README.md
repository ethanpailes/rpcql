# Car Dealership Example (Go + PostgreSQL)

Backend car-dealership RPC microservice example backed by PostgreSQL (`github.com/jackc/pgx/v5/pgxpool`) and `rpcql-pg-ext`.

## Layout

- [rpc.go](./rpc.go) — tiny stdlib-only in-process RPC server (`StatusCode`, `StatusError`, `NewStatusError`, `Context`, `NewRPCContext`, `Server`, `NewServer`, `Handle`, `Call`)
- [main.go](./main.go) — connects to PostgreSQL, applies `rpcql_pg_ext` / `schema.sql` / `seed.sql` on `--setup` and installs `rpcql/sql/queries.sql`, registers all 12 top-level RPC handler functions by name on `Server` (calling generated `internal/rpcql/{inventory,sales,showroom}` clients directly with no wrapper struct), runs a demo sequence exercising every RPC (including `NOT_FOUND` cases), and exits `0`
- [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql) — `rpcql` query test suite

## Showcased RPCQL Features

- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`GetSalesDashboard`, `RecordSale`)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, framed `sum`) in `GetPriceRankedInventory`
- **Cardinality & composite returns**: `First<R>` (`GetVehicle`), `One<R>` (`GetLocation` via `RequireLocation`), and composite `CatalogOverview` (`GetCatalogOverview`)
- **Partial updates with `Patch<T>`** (`UpdateVehicle`)
- **Bulk insert with `on_conflict`** (`ImportMakes`)
- **Transactions** passing `pgx.Tx` directly to generated clients (`BookTestDrive`, `RecordSale`)
- **Declarative query tests** via `rpcql test`

## RPCs

- `SearchInventory` — filtered, sorted, paginated inventory search
- `GetCatalogOverview` — composite make/body-style counts plus lowest-priced featured pick
- `GetPriceRankedInventory` — vehicles ranked within each make with prior price and running total
- `GetVehicle` — single-vehicle lookup (`NOT_FOUND` when missing)
- `GetLocation` — required location lookup (`NOT_FOUND` when missing)
- `ListLocations` — all locations with available vehicle counts
- `UpdateVehicle` — partial update using `VehiclePatch` (`NOT_FOUND` when missing)
- `ImportMakes` — bulk insert ignoring duplicate make names
- `BookTestDrive` — transactional `LockVehicleStatus` (`.lock_for_update()`), customer upsert, and test-drive insert
- `CancelTestDrive` — deletes a test drive (`NOT_FOUND` when 0 rows affected)
- `RecordSale` — transactional mark-sold, test-drive cancellation, customer upsert, and sale insert
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" go run . --setup
```

Run the query test suite:

```bash
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

Regenerate `internal/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

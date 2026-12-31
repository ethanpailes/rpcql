# Car Dealership Example (Go + SQLite)

Backend car-dealership RPC microservice example backed by embedded SQLite via the `rpcql-sqlite` C API (`go/rpcqlsqlite`).

## Layout

- [rpc.go](./rpc.go) — tiny stdlib-only in-process RPC server (`StatusCode`, `StatusError`, `NewStatusError`, `Context`, `NewRPCContext`, `Server`, `NewServer`, `Handle`, `Call`)
- [main.go](./main.go) — opens SQLite, applies embedded `schema.sql` / `seed.sql` when appropriate, registers all 12 top-level RPC handler functions by name on `Server` (calling generated `internal/rpcql/{inventory,sales,showroom}` clients directly with no wrapper struct), runs a demo sequence exercising every RPC (including `NOT_FOUND` cases), and exits `0`
- [rpcql/dealership_test.rpcql](./rpcql/dealership_test.rpcql) — `rpcql` query test suite

## Showcased RPCQL Features

- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`GetSalesDashboard`, `RecordSale`)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, framed `sum`) in `GetPriceRankedInventory`
- **Cardinality & composite returns**: `First<R>` (`GetVehicle`), `One<R>` (`GetLocation` via `RequireLocation`), and composite `CatalogOverview` (`GetCatalogOverview`)
- **Partial updates with `Patch<T>`** (`UpdateVehicle`)
- **Bulk insert with `on_conflict`** (`ImportMakes`)
- **Transactions** passing `*rpcqlsqlite.Tx` directly to generated clients (`BookTestDrive`, `RecordSale`)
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
- `BookTestDrive` — transactional availability check, customer upsert, and test-drive insert
- `CancelTestDrive` — deletes a test drive (`NOT_FOUND` when 0 rows affected)
- `RecordSale` — transactional mark-sold, test-drive cancellation, customer upsert, and sale insert
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites & Running

Build `rpcql-sqlite` (and the CLI tools for codegen/tests) from the repository root:

```bash
cargo build -p rpcql-sqlite -p rpcql -p rpcqlc -p rpcql-gen
```

Run the demo (uses `:memory:` with `schema.sql` and `seed.sql` applied automatically):

```bash
go run .
```

Optional env var: `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed to a file-backed DB).

Run the query test suite:

```bash
../../../../target/debug/rpcql test
```

Regenerate `internal/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

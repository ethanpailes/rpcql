# Car Dealership Example (Node.js / TypeScript + PostgreSQL)

Backend `DealershipService` RPC microservice in TypeScript backed by PostgreSQL (`pg`) and `rpcql-pg-ext`.

Service handlers in [main.ts](./src/main.ts) call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` from `src/rpcql/*.ts` directly (no separate DB wrapper class). Multi-statement handlers check out a `PoolClient`, run `BEGIN`/`COMMIT`/`ROLLBACK`, and pass it straight into the same generated clients. [rpc.ts](./src/rpc.ts) provides a minimal zero-dependency RPC envelope (`StatusCode`, `RpcError`, `RpcContext`, and `invokeRpc`).

## Showcased `rpcql` Features
- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`schema::salespeople`, `schema::sales`, etc.)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, running `sum`) in `priceRankedInventory`
- **Cardinality & composite return types**: `First<R>` (`getVehicle` returning `GetVehicleRow | null`), `One<R>` (`requireLocation` throwing on missing row, mapped to `NOT_FOUND`), and composite `CatalogOverview` (`makes`, `body_styles`, `featured_pick`)
- **Typed partial updates & bulk conflict handling**: `Patch<T>` in `updateVehicle` and `on_conflict` in `importMakes`
- **Query test suite** via `rpcql test` in `rpcql/dealership_test.rpcql`

## RPC Methods (`DealershipService`)
- `searchInventory` — filtered, sorted, paginated inventory search
- `getCatalogOverview` — composite make counts, body-style counts, and featured pick
- `getPriceRankedInventory` — per-make price ranking with previous price and running total
- `getVehicle` — load vehicle by ID (`NOT_FOUND` when missing)
- `getLocation` — load location via `requireLocation` (`NOT_FOUND` when missing)
- `listLocations` — list locations with available vehicle counts
- `updateVehicle` — partial update using `Patch<T>` (`NOT_FOUND` when missing)
- `importMakes` — bulk insert ignoring duplicate names
- `bookTestDrive` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `cancelTestDrive` — delete test drive by ID (`NOT_FOUND` when missing)
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `getSalesDashboard` — salesperson leaderboard and recent sales

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
createdb car_dealership
npm install
npm run build
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" node dist/main.js --setup
```

`DATABASE_URL` defaults to `postgres://postgres@127.0.0.1:5432/car_dealership`. Passing `--setup` enables `rpcql_pg_ext` and loads `schema.sql` and `seed.sql`; `rpcql/sql/queries.sql` is installed before running the demo sequence.

## Regenerating Clients & Running Query Tests

```bash
../../../../target/debug/rpcql gen
../../../../target/debug/rpcql test --db-url "postgres://postgres@127.0.0.1:5432/car_dealership"
```

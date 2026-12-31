# Car Dealership Example (Node.js / TypeScript + SQLite)

Backend `DealershipService` RPC microservice in TypeScript backed by embedded SQLite via the generic `rpcql-sqlite` C API and the zero-dependency Node-API addon in `node/rpcqlsqlite`.

Service handlers in [main.ts](./src/main.ts) call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` from `src/rpcql/*.ts` directly (no separate DB wrapper class). [rpc.ts](./src/rpc.ts) provides a minimal zero-dependency RPC envelope (`StatusCode`, `RpcError`, `RpcContext`, and `invokeRpc`).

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
- `bookTestDrive` — transactional customer upsert + test-drive booking
- `cancelTestDrive` — delete test drive by ID (`NOT_FOUND` when missing)
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, and `recordSale`
- `getSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites & Running

Build `rpcql-sqlite` and the Node-API addon from the repository root:

```bash
cargo build -p rpcql-sqlite
(cd node/rpcqlsqlite && npm run build)
```

Install dependencies, compile with `tsc`, and run the demo sequence (in-memory DB with `schema.sql` and `seed.sql` applied automatically):

```bash
npm install
npm run build
npm start
```

(On upstream Node 22.6+/24 builds compiled with TypeScript stripping, you can also run `node src/main.ts` directly.)

Optional env vars: `DATABASE_PATH` (defaults to `:memory:`; pass `--setup` on first run for a file-backed DB), `RPCQL_SQLITE_NODE` (explicit path to `rpcqlsqlite.node`).

## Regenerating Clients & Running Query Tests

```bash
../../../../target/debug/rpcql gen
../../../../target/debug/rpcql test
```

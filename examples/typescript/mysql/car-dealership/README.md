# Car Dealership Example (Node.js / TypeScript + MySQL)

Backend car-dealership RPC microservice in TypeScript backed by MySQL/MariaDB (`mysql2/promise` + the `node/rpcqlmysql` Node-API planner).

Top-level `handle*` RPC functions in [main.ts](./src/main.ts) receive the MySQL pool via `RpcServer` and call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` from `src/rpcql/*.ts` directly (no separate service or DB wrapper class), verifying the live schema with `verifySchema()` on startup, and are registered by name in `createServer`. [rpc.ts](./src/rpc.ts) provides a minimal zero-dependency RPC server and result envelope (`StatusCode`, `RpcError`, `RpcContext`, `RpcResult`, and `RpcServer`).

## Showcased `rpcql` Features
- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`schema::salespeople`, `schema::sales`, etc.)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, running `sum`) in `priceRankedInventory`
- **Cardinality & composite return types**: `First<R>` (`getVehicle` and `getCustomerByEmail` returning `Row | null`), `One<R>` (`requireLocation` throwing on missing row, mapped to `NOT_FOUND`), and composite `CatalogOverview` (`makes`, `body_styles`, `featured_pick`)
- **Typed partial updates & bulk conflict handling**: `Patch<T>` in `updateVehicle` and duplicate-key handling in `importMakes`
- **Query test suite** via `rpcql test` in `rpcql/dealership_test.rpcql`

## RPC Methods
- `SearchInventory` — filtered, sorted, paginated inventory search
- `GetCatalogOverview` — composite make counts, body-style counts, and featured pick
- `GetPriceRankedInventory` — per-make price ranking with previous price and running total
- `GetVehicle` — load vehicle by ID (`NOT_FOUND` when missing)
- `GetLocation` — load location via `requireLocation` (`NOT_FOUND` when missing)
- `ListLocations` — list locations with available vehicle counts
- `UpdateVehicle` — partial update using `Patch<T>` (`NOT_FOUND` when missing)
- `ImportMakes` — bulk insert ignoring duplicate keys
- `BookTestDrive` — transactional test-drive booking (`lockVehicleStatus` / `.lock_for_update()`, `upsertCustomer`, `getCustomerByEmail`, `insertTestDrive`)
- `CancelTestDrive` — delete test drive by ID (`NOT_FOUND` when missing)
- `RecordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, `getCustomerByEmail`, and `recordSale`
- `GetSalesDashboard` — salesperson leaderboard and recent sales

## Prerequisites & Running

Build `rpcql-mysql`, the CLI tools, and the `node/rpcqlmysql` native addon from the repository root:

```bash
cargo build -p rpcql-mysql -p rpcql -p rpcqlc -p rpcql-gen
(cd node/rpcqlmysql && npm run build)
```

Create an empty MySQL/MariaDB database (e.g. `car_dealership`), then install dependencies, compile, and run the demo sequence:

```bash
npm install
npm run build
DATABASE_URL="mysql://root@127.0.0.1:3306/car_dealership" node dist/main.js --setup
```

`DATABASE_URL` defaults to `mysql://root@127.0.0.1:3306/car_dealership`.

## Regenerating Clients & Running Query Tests

```bash
../../../../target/debug/rpcql gen
../../../../target/debug/rpcql test --db-url "mysql://root@127.0.0.1:3306/car_dealership"
```

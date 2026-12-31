# Car Dealership Example (Node.js / TypeScript + MySQL)

Backend `DealershipService` RPC microservice in TypeScript backed by MySQL/MariaDB (`mysql2/promise` + the `node/rpcqlmysql` Node-API planner).

Service handlers in [main.ts](./src/main.ts) call the generated `InventoryClient`, `SalesClient`, and `ShowroomClient` from `src/rpcql/*.ts` directly (no separate DB wrapper class), verifying the live schema with `verifySchema()` on startup. [rpc.ts](./src/rpc.ts) provides a minimal zero-dependency RPC envelope (`StatusCode`, `RpcError`, `RpcContext`, and `invokeRpc`).

## Showcased `rpcql` Features
- **Inline `schema::` module references** in `rpcql/sales.rpcql` (`schema::salespeople`, `schema::sales`, etc.)
- **Chained `.window(...)` clauses** (`row_number`, `lag`, running `sum`) in `priceRankedInventory`
- **Cardinality & composite return types**: `First<R>` (`getVehicle` and `getCustomerByEmail` returning `Row | null`), `One<R>` (`requireLocation` throwing on missing row, mapped to `NOT_FOUND`), and composite `CatalogOverview` (`makes`, `body_styles`, `featured_pick`)
- **Typed partial updates & bulk conflict handling**: `Patch<T>` in `updateVehicle` and duplicate-key handling in `importMakes`
- **Query test suite** via `rpcql test` in `rpcql/dealership_test.rpcql`

## RPC Methods (`DealershipService`)
- `searchInventory` — filtered, sorted, paginated inventory search
- `getCatalogOverview` — composite make counts, body-style counts, and featured pick
- `getPriceRankedInventory` — per-make price ranking with previous price and running total
- `getVehicle` — load vehicle by ID (`NOT_FOUND` when missing)
- `getLocation` — load location via `requireLocation` (`NOT_FOUND` when missing)
- `listLocations` — list locations with available vehicle counts
- `updateVehicle` — partial update using `Patch<T>` (`NOT_FOUND` when missing)
- `importMakes` — bulk insert ignoring duplicate keys
- `bookTestDrive` — transactional test-drive booking (`SELECT ... FOR UPDATE`, `upsertCustomer`, `getCustomerByEmail`, `insertTestDrive`)
- `cancelTestDrive` — delete test drive by ID (`NOT_FOUND` when missing)
- `recordSale` — transactional `markVehicleSold` (`FAILED_PRECONDITION` if unavailable), `cancelScheduledTestDrives`, `upsertCustomer`, `getCustomerByEmail`, and `recordSale`
- `getSalesDashboard` — salesperson leaderboard and recent sales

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

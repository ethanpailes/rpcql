# Car Dealership Example (Node.js / TypeScript + PostgreSQL)

Minimal Node.js (`node:http` + `pg`) TypeScript web app backed by PostgreSQL and `rpcql-pg-ext`.

HTTP handlers in [main.ts](./src/main.ts) call the generated `src/rpcql/*.ts` clients directly (no separate `db.ts` wrapper). Multi-statement handlers check out a `PoolClient`, run `BEGIN`/`COMMIT`/`ROLLBACK`, and pass it straight into the same generated clients.

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `updateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
createdb car_dealership
npm install
npm run build
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" node dist/main.js --setup
```

Optional env var: `ADDR` (default `127.0.0.1:8080`).

To regenerate `src/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

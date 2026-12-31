# Car Dealership Example (Node.js / TypeScript + SQLite)

Minimal Node.js (`node:http`) TypeScript web app backed by embedded SQLite via the generic `rpcql-sqlite` C API and the zero-dependency Node-API addon in `node/rpcqlsqlite`.

HTTP handlers in [main.ts](./src/main.ts) call the generated `src/rpcql/*.ts` clients directly (no separate `db.ts` wrapper).

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `updateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Prerequisites & Running

Build `rpcql-sqlite` and the Node-API addon from the repository root:

```bash
cargo build -p rpcql-sqlite
(cd node/rpcqlsqlite && npm run build)
```

Compile with `tsc` and run (in-memory DB with `schema.sql` and `seed.sql` applied automatically):

```bash
npm install
npm run build
npm start
```

(On upstream Node 22.6+/24 builds compiled with TypeScript stripping, you can also run `node src/main.ts` directly.)

Optional env vars: `ADDR` (default `127.0.0.1:8080`), `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed), `RPCQL_SQLITE_NODE` (explicit path to `rpcqlsqlite.node`).

To regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

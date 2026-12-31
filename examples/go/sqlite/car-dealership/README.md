# Car Dealership Example (Go + SQLite)

Minimal Go (`net/http` + `html/template`) web app backed by embedded SQLite via the generic `rpcql-sqlite` C API (`go/rpcqlsqlite`).

HTTP handlers in [main.go](./main.go) call the generated `internal/rpcql/<module>` clients directly (no separate `db` wrapper package).

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `UpdateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Prerequisites & Running

Build `rpcql-sqlite` from the repository root:

```bash
cargo build -p rpcql-sqlite
```

Run the server (in-memory DB with `schema.sql` and `seed.sql` applied automatically):

```bash
go run .
```

Optional env vars: `ADDR` (default `127.0.0.1:8080`), `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed).

To regenerate `internal/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

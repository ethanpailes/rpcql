# Car Dealership Example (Go + PostgreSQL)

Minimal Go (`net/http` + `html/template`) web app backed by PostgreSQL (`github.com/jackc/pgx/v5/pgxpool`) and `rpcql-pg-ext`.

HTTP handlers in [main.go](./main.go) call the generated `internal/rpcql/<module>` clients directly (no separate `db` wrapper package). Multi-statement handlers pass a `pgx.Tx` straight into the same generated clients.

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `UpdateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" go run . --setup
```

Optional env var: `ADDR` (default `127.0.0.1:8080`).

To regenerate `internal/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

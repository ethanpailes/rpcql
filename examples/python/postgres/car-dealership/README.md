# Car Dealership Example (Python + PostgreSQL)

Minimal Python (`http.server` + `psycopg`) web app backed by PostgreSQL and `rpcql-pg-ext`.

HTTP handlers in [main.py](./main.py) call the generated `src/rpcql/<module>.py` clients directly (no separate `db.py` wrapper). Multi-statement handlers wrap calls in `with conn.transaction():` and pass the connection straight into the same generated clients.

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `update_vehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`) and `psycopg` 3 (`pip install 'psycopg[binary]'`):

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" PYTHONPATH=src python3 main.py --setup
```

Optional env var: `ADDR` (default `127.0.0.1:8080`).

To regenerate `src/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

# Car Dealership Example (Python + SQLite)

Minimal Python (`http.server` + stdlib) web app backed by embedded SQLite via the generic `rpcql-sqlite` C API (`python/rpcqlsqlite`).

HTTP handlers in [main.py](./main.py) call the generated `src/rpcql/<module>.py` clients directly (no separate `db.py` wrapper).

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `update_vehicle`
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
PYTHONPATH=src:../../../../python/rpcqlsqlite python3 main.py
```

(Or install the runtime in editable mode with `pip install -e ../../../../python/rpcqlsqlite` and run with `PYTHONPATH=src`.)

Optional env vars: `ADDR` (default `127.0.0.1:8080`), `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed).

To regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

# Car Dealership Example (Rust + SQLite)

Minimal Rust web app (`std::net::TcpListener`, no external web framework) backed by embedded SQLite (`rusqlite` + `rpcql-sqlite`).

Route handlers in [src/main.rs](./src/main.rs) call the generated `src/rpcql/` clients directly (no separate `db.rs` wrapper layer).

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `update_vehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Runs in-memory by default (applying `schema.sql` and `seed.sql` automatically):

```bash
cargo run
```

Optional env vars: `ADDR` (default `127.0.0.1:8080`), `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed).

To regenerate `src/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

# Car Dealership Example (Rust + PostgreSQL)

Minimal Rust web app (`tokio::net::TcpListener`, no external web framework) backed by PostgreSQL (`tokio-postgres`) and `rpcql-pg-ext`.

Route handlers in [src/main.rs](./src/main.rs) call the generated `src/rpcql/` clients directly (no separate `db.rs` wrapper layer). Multi-statement handlers pass a `tokio_postgres::Transaction` straight into the same generated clients.

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `update_vehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" cargo run -- --setup
```

Optional env var: `ADDR` (default `127.0.0.1:8080`).

To regenerate `src/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

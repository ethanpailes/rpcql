# Car Dealership Example (Rust + PostgreSQL)

An end-to-end example showing how to use `rpcql` as the database layer of a Rust web application backed by PostgreSQL (`tokio-postgres`).

## Layout

```text
car-dealership/
├── Cargo.toml             # Standalone crate (no workspace dependency on rpcql)
├── rpcql.toml             # Project config for the `rpcql` CLI
├── schema.sql             # Full PostgreSQL DDL (tables, enums, constraints)
├── seed.sql               # Sample inventory, locations, staff, customers, and sales
├── rpcql/
│   ├── queries/
│   │   ├── inventory.rpcql  # Dynamic catalog search, vehicle detail, sidebar facet counts
│   │   ├── showroom.rpcql   # Locations with lot counts, test-drive schedule
│   │   └── sales.rpcql      # Salesperson leaderboard, recent sales feed
│   └── sql/               # Generated versioned PostgreSQL wrapper SQL (`rpcql gen`)
└── src/
    ├── lib.rs
    ├── db.rs              # `DealershipDb` facade: generated reads + transactional writes
    ├── main.rs            # Runnable demo simulating web-app endpoint calls
    └── rpcql/             # Generated Rust client shims (`rpcql gen`)
```

`rpcql` is a read-only query language, so `src/db.rs` pairs the generated `rpcql` clients (for dynamic, strongly-typed queries) with plain parameterized SQL transactions (for creating customers, scheduling test drives, and completing sales).

## Regenerating Code

From this directory (assuming `rpcql`, `rpcqlc`, and `rpcql-gen` are built in the repo root or on `PATH`):

```bash
../../../../target/debug/rpcql gen
```

To verify generated files match `rpcql/queries/*.rpcql` without writing anything (e.g. in CI):

```bash
../../../../target/debug/rpcql gen --check
```

## Running Against PostgreSQL

You need a PostgreSQL instance with `rpcql-pg-ext` installed (see the repository's `TESTING.md`). Create a fresh database, then run with `--setup` to create the extension, apply `schema.sql` and `seed.sql`, install the generated `rpcql/sql/*.sql` wrappers, and execute the demo queries:

```bash
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" cargo run -- --setup
```

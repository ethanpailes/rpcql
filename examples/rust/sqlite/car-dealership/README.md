# Car Dealership Example (Rust + SQLite)

An end-to-end example showing how to use `rpcql` as the database layer of a Rust application backed by embedded SQLite (`rusqlite`).

Unlike the PostgreSQL example, there is no database extension or generated SQL wrapper script to install: `rpcql gen` embeds each compiled `.rpcqlc` module directly inside `src/rpcql/*.rs`, and `rpcql-sqlite` interprets the script phase and executes parameterized SQLite queries in-process.

## Layout

```text
car-dealership/
├── Cargo.toml             # Standalone crate using rusqlite (bundled) + rpcql-sqlite
├── rpcql.toml             # Project config for the `rpcql` CLI (`dialect = "sqlite"`)
├── schema.sql             # Full SQLite DDL (tables, CHECK constraints, defaults)
├── seed.sql               # Sample inventory, locations, staff, customers, and sales
├── rpcql/
│   └── queries/
│       ├── inventory.rpcql  # Dynamic catalog search, detail, facet counts, patch/sold modify
│       ├── showroom.rpcql   # Locations with lot counts, test-drive schedule, customer/drive modify
│       └── sales.rpcql      # Salesperson leaderboard, recent sales feed, record_sale modify
└── src/
    ├── lib.rs
    ├── db.rs              # `DealershipDb` facade (zero raw SQL; transactions wrap multi-step flows)
    ├── main.rs            # Runnable demo simulating web-app endpoint calls
    └── rpcql/             # Generated Rust client shims (`rpcql gen`)
```

## Regenerating Code

From this directory (assuming `rpcql`, `rpcqlc`, and `rpcql-gen` are built in the repo root or on `PATH`):

```bash
../../../../target/debug/rpcql gen
```

To verify generated files match `rpcql/queries/*.rpcql` without writing anything:

```bash
../../../../target/debug/rpcql gen --check
```

## Running

No external database server is required. By default the demo opens an in-memory SQLite database, applies `schema.sql` and `seed.sql`, and runs all read/write flows:

```bash
cargo run
```

To persist to a file instead:

```bash
DATABASE_PATH=./dealership.db cargo run -- --setup
```

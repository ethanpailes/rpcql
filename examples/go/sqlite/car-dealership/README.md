# Car Dealership Example (Go + SQLite)

End-to-end Go example backed by embedded SQLite via the generic `rpcql-sqlite` C API (`go/rpcqlsqlite`).

## Prerequisites

Build `rpcql-sqlite` (which produces `target/debug/librpcql_sqlite.so` / `.a`) from the repository root:

```bash
cargo build -p rpcql-sqlite
```

## Regenerating Code

From this directory (with `rpcql`, `rpcqlc`, and `rpcql-gen` built in `target/debug` or on `PATH`):

```bash
../../../../target/debug/rpcql gen
```

Each `rpcql/queries/<module>.rpcql` file is generated into its own Go subpackage under `internal/rpcql/<module>/<module>.go`.

## Running

Runs in-memory by default (applying `schema.sql` and `seed.sql` automatically):

```bash
go run .
```

Or persist to a file:

```bash
DATABASE_PATH=./dealership.db go run . --setup
```

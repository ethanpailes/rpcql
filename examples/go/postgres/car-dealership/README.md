# Car Dealership Example (Go + PostgreSQL)

End-to-end Go example backed by PostgreSQL (`github.com/jackc/pgx/v5`) and `rpcql-pg-ext`.

## Regenerating Code

From this directory (with `rpcql`, `rpcqlc`, and `rpcql-gen` built in `target/debug` or on `PATH`):

```bash
../../../../target/debug/rpcql gen
```

Each `rpcql/queries/<module>.rpcql` file is generated into:
- `internal/rpcql/<module>/<module>.go` (its own Go subpackage)
- `rpcql/sql/<module>.sql` (versioned `rpcql_<hash12>` PostgreSQL wrapper functions)

Set `driver = "database-sql"` under `[codegen]` in `rpcql.toml` to emit stdlib `database/sql` shims instead of `pgx/v5`.

## Running Against PostgreSQL

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`):

```bash
go mod tidy
createdb car_dealership
DATABASE_URL="postgres://postgres@127.0.0.1:5432/car_dealership" go run . --setup
```

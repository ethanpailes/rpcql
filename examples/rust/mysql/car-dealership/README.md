# Car Dealership (Rust + MySQL)

Minimal HTTP web app showcasing `rpcql` with the `mysql` dialect in Rust.

Unlike PostgreSQL, MySQL has no server-side stored-procedure wrappers: each generated client embeds its compiled `.rpcqlc` module JSON, runs the `rpcql` script phase client-side via `rpcql-mysql`, and executes the resulting parameterized SQL (`?`) through the generated `MysqlExecutor` trait.

## Regenerate clients

```sh
cargo build -p rpcql -p rpcqlc -p rpcql-gen
../../../../target/debug/rpcql gen
```

## Build

```sh
cargo build
```

## Wire a MySQL driver

This example does not pin an external MySQL driver crate so it builds cleanly offline. To run against a live MySQL or MariaDB server:

1. Create a database and load `schema.sql` and `seed.sql`.
2. Add your preferred driver (for example `mysql = "25"`) to `Cargo.toml`.
3. Implement `DbSession` in `src/main.rs` by forwarding `query`/`execute` and translating between `rpcql_mysql::MysqlScalar` and the driver's `Value` type, verify schemas with `InventoryClient::introspect_sql()` / `verify_schema(...)`, and call `serve(&addr, &mut session)`.

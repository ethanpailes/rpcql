# Car Dealership Example (Kotlin + SQLite)

Minimal Kotlin (1.9+, JVM 22+, `com.sun.net.httpserver.HttpServer`) web app backed by embedded SQLite via the generic `rpcql-sqlite` C API and the shared Java FFM runtime in `java/rpcqlsqlite`.

HTTP handlers in [Main.kt](./src/main/kotlin/Main.kt) call the generated `src/main/kotlin/rpcql/*Client.kt` classes directly (no separate `Db` wrapper).

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `updateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Prerequisites & Running

Build `rpcql-sqlite` from the repository root:

```bash
cargo build -p rpcql-sqlite
```

Compile the Java FFM runtime and Kotlin app, then run (in-memory DB with `schema.sql` and `seed.sql` applied automatically):

```bash
javac -d build ../../../../java/rpcqlsqlite/src/main/java/rpcqlsqlite/*.java
kotlinc -jvm-target 21 -cp build src/main/kotlin/rpcql/*.kt src/main/kotlin/Main.kt -include-runtime -d build/app.jar
java --enable-native-access=ALL-UNNAMED -cp build/app.jar:build MainKt
```

Optional env vars: `ADDR` (default `127.0.0.1:8080`), `DATABASE_PATH` (pass `--setup` on first run to apply schema and seed), `RPCQL_SQLITE_LIB` (explicit path to `librpcql_sqlite`).

To regenerate `src/main/kotlin/rpcql/`:

```bash
../../../../target/debug/rpcql gen
```

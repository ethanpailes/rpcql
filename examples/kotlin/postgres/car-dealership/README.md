# Car Dealership Example (Kotlin + PostgreSQL)

Minimal Kotlin (1.9+, `com.sun.net.httpserver.HttpServer` + standard JDBC) web app backed by PostgreSQL and `rpcql-pg-ext`.

HTTP handlers in [Main.kt](./src/main/kotlin/Main.kt) call the generated `src/main/kotlin/rpcql/*Client.kt` classes directly (no separate `Db` wrapper). Multi-statement handlers toggle `conn.autoCommit = false` and pass the connection straight into the same generated clients.

## Routes
- `GET /` — searchable, sortable inventory listing with make/body-style facet counts and locations
- `GET /vehicles/{id}` — vehicle detail page with forms to update price/notes, book a test drive, or record a sale
- `POST /vehicles/{id}/patch` — partial update via `updateVehicle`
- `POST /vehicles/{id}/test-drives` — transactional test-drive booking (with `SELECT ... FOR UPDATE` row lock)
- `POST /vehicles/{id}/sell` — transactional sale completion
- `GET /staff` — staff dashboard (scheduled test drives, salesperson leaderboard, recent sales)

## Running

Requires PostgreSQL with `rpcql-pg-ext` installed (see the repository's `TESTING.md`) and the PostgreSQL JDBC driver jar (e.g. `postgresql-42.7.x.jar`) on the runtime classpath:

```bash
createdb car_dealership
kotlinc -jvm-target 21 src/main/kotlin/rpcql/*.kt src/main/kotlin/Main.kt -include-runtime -d build/app.jar
DATABASE_URL="jdbc:postgresql://127.0.0.1:5432/car_dealership?user=postgres" \
  java -cp "build/app.jar:/path/to/postgresql.jar" MainKt --setup
```

Optional env var: `ADDR` (default `127.0.0.1:8080`).

To regenerate `src/main/kotlin/rpcql/` and `rpcql/sql/`:

```bash
../../../../target/debug/rpcql gen
```

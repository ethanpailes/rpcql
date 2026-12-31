#ifndef RPCQL_SQLITE_H
#define RPCQL_SQLITE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RpcqlSqliteDb RpcqlSqliteDb;
typedef struct RpcqlSqliteModule RpcqlSqliteModule;

/* Opens a SQLite database at `path` (use ":memory:" for an in-memory database).
 * Returns 0 on success and writes `*out_db`. On error returns non-zero and writes
 * a NUL-terminated UTF-8 message to `*out_err` (free with `rpcql_sqlite_string_free`).
 */
int rpcql_sqlite_open(const char *path, RpcqlSqliteDb **out_db, char **out_err);

/* Closes a database handle opened with `rpcql_sqlite_open`. Safe to pass NULL. */
void rpcql_sqlite_close(RpcqlSqliteDb *db);

/* Executes a SQL batch (DDL, PRAGMAs, seed scripts, BEGIN/COMMIT/ROLLBACK). */
int rpcql_sqlite_exec_batch(RpcqlSqliteDb *db, const char *sql, char **out_err);

/* Parses a compiled `.rpcqlc` module JSON string into an opaque module handle. */
int rpcql_sqlite_module_load(const char *module_json, RpcqlSqliteModule **out_mod, char **out_err);

/* Frees a module handle loaded with `rpcql_sqlite_module_load`. Safe to pass NULL. */
void rpcql_sqlite_module_free(RpcqlSqliteModule *mod);

/* Executes a `query` entry point with positional arguments encoded as a JSON array.
 * Writes a JSON array of row objects to `*out_rows_json` (free with `rpcql_sqlite_string_free`).
 */
int rpcql_sqlite_query_json(
    RpcqlSqliteDb *db,
    const RpcqlSqliteModule *mod,
    const char *query,
    const char *args_json,
    char **out_rows_json,
    char **out_err
);

/* Executes any `query` entry point (including `First<R>`, `One<R>`, and composite returns)
 * and writes the serialized JSON value to `*out_value_json` (free with `rpcql_sqlite_string_free`).
 */
int rpcql_sqlite_query_value_json(
    RpcqlSqliteDb *db,
    const RpcqlSqliteModule *mod,
    const char *query,
    const char *args_json,
    char **out_value_json,
    char **out_err
);

/* Executes a `modify` entry point returning an affected-row count (`mod int`). */
int rpcql_sqlite_mod_count_json(
    RpcqlSqliteDb *db,
    const RpcqlSqliteModule *mod,
    const char *modify,
    const char *args_json,
    int64_t *out_count,
    char **out_err
);

/* Executes a `modify` entry point returning `RETURNING` rows (`mod rel R`).
 * Writes a JSON array of row objects to `*out_rows_json` (free with `rpcql_sqlite_string_free`).
 */
int rpcql_sqlite_mod_rows_json(
    RpcqlSqliteDb *db,
    const RpcqlSqliteModule *mod,
    const char *modify,
    const char *args_json,
    char **out_rows_json,
    char **out_err
);

/* Frees a string returned via `out_rows_json` or `out_err`. Safe to pass NULL. */
void rpcql_sqlite_string_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* RPCQL_SQLITE_H */

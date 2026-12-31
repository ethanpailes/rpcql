#ifndef RPCQL_MYSQL_H
#define RPCQL_MYSQL_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RpcqlMysqlModule RpcqlMysqlModule;

/* Parses a compiled `.rpcqlc` module JSON string (dialect `"mysql"`) into an opaque handle.
 * Returns 0 on success. On error returns non-zero and sets `*out_err` (free with
 * `rpcql_mysql_string_free`).
 */
int rpcql_mysql_module_load(const char *module_json, RpcqlMysqlModule **out_mod, char **out_err);

/* Frees a module handle loaded with `rpcql_mysql_module_load`. Safe to pass NULL. */
void rpcql_mysql_module_free(RpcqlMysqlModule *mod);

/* Evaluates the script phase of a `query` entry point with positional arguments encoded as a
 * JSON array. Writes `{"sql":"...","params":[{"kind":"...","value":...}, ...]}` to
 * `*out_plan_json` (free with `rpcql_mysql_string_free`).
 *
 * Parameter `kind` values: `null` (no `value`), `bool`, `int`, `float8`, `numeric`, `text`,
 * `blob` (standard base64), `datetime`, `timestamp`, `date`, `time`, `json`.
 */
int rpcql_mysql_plan_query_json(
    const RpcqlMysqlModule *mod,
    const char *query,
    const char *args_json,
    char **out_plan_json,
    char **out_err
);

/* Evaluates the script phase of a composite or single-row `query` entry point and writes
 * `{"queries":[{"sql":...,"cardinality":"many"|"optional"|"one"}],"template":...}` to
 * `*out_plan_json` (free with `rpcql_mysql_string_free`).
 */
int rpcql_mysql_plan_query_value_json(
    const RpcqlMysqlModule *mod,
    const char *query,
    const char *args_json,
    char **out_plan_json,
    char **out_err
);

/* Evaluates the script phase of a `modify` entry point. Writes `null` when a dynamically
 * composed `update` assigns zero columns (no-op), or `{"sql":"...","params":[...]}` otherwise.
 */
int rpcql_mysql_plan_mod_json(
    const RpcqlMysqlModule *mod,
    const char *modify,
    const char *args_json,
    char **out_plan_json,
    char **out_err
);

/* Verifies `mod`'s referenced schema against a JSON array of column metadata rows from
 * `rpcql_mysql_introspect_sql()`:
 *   `[{"table":"...","column":"...","data_type":"...","column_type":"...","not_null":true}]`
 */
int rpcql_mysql_verify_schema_json(
    const RpcqlMysqlModule *mod,
    const char *columns_json,
    char **out_err
);

/* Returns a static, NUL-terminated SQL query against `information_schema.columns` for the
 * active database (`DATABASE()`). Do NOT free the returned pointer.
 */
const char *rpcql_mysql_introspect_sql(void);

/* Frees a string returned via `out_plan_json` or `out_err`. Safe to pass NULL. */
void rpcql_mysql_string_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* RPCQL_MYSQL_H */

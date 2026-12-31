#include <node_api.h>
#include <stdint.h>
#include <stdlib.h>
#include "rpcql_sqlite.h"

typedef struct {
    RpcqlSqliteDb *ptr;
} DbBox;

typedef struct {
    RpcqlSqliteModule *ptr;
} ModBox;

static void db_finalizer(napi_env env, void *data, void *hint) {
    (void)env;
    (void)hint;
    DbBox *box = (DbBox *)data;
    if (box != NULL) {
        if (box->ptr != NULL) {
            rpcql_sqlite_close(box->ptr);
            box->ptr = NULL;
        }
        free(box);
    }
}

static void mod_finalizer(napi_env env, void *data, void *hint) {
    (void)env;
    (void)hint;
    ModBox *box = (ModBox *)data;
    if (box != NULL) {
        if (box->ptr != NULL) {
            rpcql_sqlite_module_free(box->ptr);
            box->ptr = NULL;
        }
        free(box);
    }
}

static napi_value throw_c_err(napi_env env, char *err) {
    const char *msg = (err != NULL && err[0] != '\0') ? err : "rpcqlsqlite: unknown error";
    napi_throw_error(env, "RPCQL_SQLITE", msg);
    if (err != NULL) {
        rpcql_sqlite_string_free(err);
    }
    return NULL;
}

static char *read_utf8_arg(napi_env env, napi_value val) {
    size_t len = 0;
    if (napi_get_value_string_utf8(env, val, NULL, 0, &len) != napi_ok) {
        napi_throw_type_error(env, NULL, "expected UTF-8 string argument");
        return NULL;
    }
    char *buf = (char *)malloc(len + 1);
    if (buf == NULL) {
        napi_throw_error(env, "ERR_MEMORY", "out of memory");
        return NULL;
    }
    size_t copied = 0;
    if (napi_get_value_string_utf8(env, val, buf, len + 1, &copied) != napi_ok) {
        free(buf);
        napi_throw_type_error(env, NULL, "failed to read UTF-8 string argument");
        return NULL;
    }
    buf[copied] = '\0';
    return buf;
}

static DbBox *read_db_box(napi_env env, napi_value val) {
    void *data = NULL;
    if (napi_get_value_external(env, val, &data) != napi_ok || data == NULL) {
        napi_throw_type_error(env, NULL, "expected database handle");
        return NULL;
    }
    return (DbBox *)data;
}

static ModBox *read_mod_box(napi_env env, napi_value val) {
    void *data = NULL;
    if (napi_get_value_external(env, val, &data) != napi_ok || data == NULL) {
        napi_throw_type_error(env, NULL, "expected module handle");
        return NULL;
    }
    return (ModBox *)data;
}

static napi_value fn_open(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) {
        napi_throw_type_error(env, NULL, "open(path) requires 1 argument");
        return NULL;
    }
    char *path = read_utf8_arg(env, argv[0]);
    if (path == NULL) return NULL;

    RpcqlSqliteDb *db = NULL;
    char *err = NULL;
    int rc = rpcql_sqlite_open(path, &db, &err);
    free(path);
    if (rc != 0) {
        return throw_c_err(env, err);
    }

    DbBox *box = (DbBox *)malloc(sizeof(DbBox));
    if (box == NULL) {
        rpcql_sqlite_close(db);
        napi_throw_error(env, "ERR_MEMORY", "out of memory");
        return NULL;
    }
    box->ptr = db;

    napi_value ext = NULL;
    if (napi_create_external(env, box, db_finalizer, NULL, &ext) != napi_ok) {
        db_finalizer(env, box, NULL);
        return NULL;
    }
    return ext;
}

static napi_value fn_close(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) return NULL;
    DbBox *box = read_db_box(env, argv[0]);
    if (box != NULL && box->ptr != NULL) {
        rpcql_sqlite_close(box->ptr);
        box->ptr = NULL;
    }
    return NULL;
}

static napi_value fn_exec_batch(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 2) {
        napi_throw_type_error(env, NULL, "execBatch(db, sql) requires 2 arguments");
        return NULL;
    }
    DbBox *box = read_db_box(env, argv[0]);
    if (box == NULL) return NULL;
    if (box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_SQLITE", "rpcqlsqlite: database is closed");
        return NULL;
    }
    char *sql = read_utf8_arg(env, argv[1]);
    if (sql == NULL) return NULL;

    char *err = NULL;
    int rc = rpcql_sqlite_exec_batch(box->ptr, sql, &err);
    free(sql);
    if (rc != 0) {
        return throw_c_err(env, err);
    }
    return NULL;
}

static napi_value fn_module_load(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) {
        napi_throw_type_error(env, NULL, "moduleLoad(json) requires 1 argument");
        return NULL;
    }
    char *json = read_utf8_arg(env, argv[0]);
    if (json == NULL) return NULL;

    RpcqlSqliteModule *mod = NULL;
    char *err = NULL;
    int rc = rpcql_sqlite_module_load(json, &mod, &err);
    free(json);
    if (rc != 0) {
        return throw_c_err(env, err);
    }

    ModBox *box = (ModBox *)malloc(sizeof(ModBox));
    if (box == NULL) {
        rpcql_sqlite_module_free(mod);
        napi_throw_error(env, "ERR_MEMORY", "out of memory");
        return NULL;
    }
    box->ptr = mod;

    napi_value ext = NULL;
    if (napi_create_external(env, box, mod_finalizer, NULL, &ext) != napi_ok) {
        mod_finalizer(env, box, NULL);
        return NULL;
    }
    return ext;
}

static napi_value fn_module_free(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) return NULL;
    ModBox *box = read_mod_box(env, argv[0]);
    if (box != NULL && box->ptr != NULL) {
        rpcql_sqlite_module_free(box->ptr);
        box->ptr = NULL;
    }
    return NULL;
}

typedef int (*rows_fn_t)(
    RpcqlSqliteDb *, const RpcqlSqliteModule *, const char *, const char *, char **, char **
);

static napi_value invoke_rows(
    napi_env env, napi_callback_info info, rows_fn_t fn, const char *fallback
) {
    size_t argc = 4;
    napi_value argv[4];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 4) {
        napi_throw_type_error(env, NULL, "expected (db, mod, name, argsJson)");
        return NULL;
    }
    DbBox *db_box = read_db_box(env, argv[0]);
    if (db_box == NULL) return NULL;
    if (db_box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_SQLITE", "rpcqlsqlite: database is closed");
        return NULL;
    }
    ModBox *mod_box = read_mod_box(env, argv[1]);
    if (mod_box == NULL) return NULL;
    if (mod_box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_SQLITE", "rpcqlsqlite: module is freed");
        return NULL;
    }
    char *name = read_utf8_arg(env, argv[2]);
    if (name == NULL) return NULL;
    char *args = read_utf8_arg(env, argv[3]);
    if (args == NULL) {
        free(name);
        return NULL;
    }

    char *rows_json = NULL;
    char *err = NULL;
    int rc = fn(db_box->ptr, mod_box->ptr, name, args, &rows_json, &err);
    free(name);
    free(args);
    if (rc != 0) {
        if (rows_json != NULL) rpcql_sqlite_string_free(rows_json);
        return throw_c_err(env, err);
    }

    napi_value out = NULL;
    napi_create_string_utf8(env, rows_json != NULL ? rows_json : fallback, NAPI_AUTO_LENGTH, &out);
    if (rows_json != NULL) rpcql_sqlite_string_free(rows_json);
    return out;
}

static napi_value fn_query_json(napi_env env, napi_callback_info info) {
    return invoke_rows(env, info, rpcql_sqlite_query_json, "[]");
}

static napi_value fn_query_value_json(napi_env env, napi_callback_info info) {
    return invoke_rows(env, info, rpcql_sqlite_query_value_json, "null");
}

static napi_value fn_mod_rows_json(napi_env env, napi_callback_info info) {
    return invoke_rows(env, info, rpcql_sqlite_mod_rows_json, "[]");
}

static napi_value fn_mod_count_json(napi_env env, napi_callback_info info) {
    size_t argc = 4;
    napi_value argv[4];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 4) {
        napi_throw_type_error(env, NULL, "modCountJson expects (db, mod, name, argsJson)");
        return NULL;
    }
    DbBox *db_box = read_db_box(env, argv[0]);
    if (db_box == NULL) return NULL;
    if (db_box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_SQLITE", "rpcqlsqlite: database is closed");
        return NULL;
    }
    ModBox *mod_box = read_mod_box(env, argv[1]);
    if (mod_box == NULL) return NULL;
    if (mod_box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_SQLITE", "rpcqlsqlite: module is freed");
        return NULL;
    }
    char *name = read_utf8_arg(env, argv[2]);
    if (name == NULL) return NULL;
    char *args = read_utf8_arg(env, argv[3]);
    if (args == NULL) {
        free(name);
        return NULL;
    }

    int64_t count = 0;
    char *err = NULL;
    int rc = rpcql_sqlite_mod_count_json(db_box->ptr, mod_box->ptr, name, args, &count, &err);
    free(name);
    free(args);
    if (rc != 0) {
        return throw_c_err(env, err);
    }

    napi_value out = NULL;
    napi_create_int64(env, count, &out);
    return out;
}

static napi_value init(napi_env env, napi_value exports) {
    napi_property_descriptor props[] = {
        {"open", NULL, fn_open, NULL, NULL, NULL, napi_default, NULL},
        {"close", NULL, fn_close, NULL, NULL, NULL, napi_default, NULL},
        {"execBatch", NULL, fn_exec_batch, NULL, NULL, NULL, napi_default, NULL},
        {"moduleLoad", NULL, fn_module_load, NULL, NULL, NULL, napi_default, NULL},
        {"moduleFree", NULL, fn_module_free, NULL, NULL, NULL, napi_default, NULL},
        {"queryJson", NULL, fn_query_json, NULL, NULL, NULL, napi_default, NULL},
        {"queryValueJson", NULL, fn_query_value_json, NULL, NULL, NULL, napi_default, NULL},
        {"modCountJson", NULL, fn_mod_count_json, NULL, NULL, NULL, napi_default, NULL},
        {"modRowsJson", NULL, fn_mod_rows_json, NULL, NULL, NULL, napi_default, NULL},
    };
    napi_define_properties(env, exports, sizeof(props) / sizeof(props[0]), props);
    return exports;
}

NAPI_MODULE(NODE_GYP_MODULE_NAME, init)

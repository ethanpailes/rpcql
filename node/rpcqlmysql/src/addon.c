#include <node_api.h>
#include <stdlib.h>
#include "rpcql_mysql.h"

typedef struct {
    RpcqlMysqlModule *ptr;
} ModBox;

static void mod_finalizer(napi_env env, void *data, void *hint) {
    (void)env;
    (void)hint;
    ModBox *box = (ModBox *)data;
    if (box != NULL) {
        if (box->ptr != NULL) {
            rpcql_mysql_module_free(box->ptr);
            box->ptr = NULL;
        }
        free(box);
    }
}

static napi_value throw_c_err(napi_env env, char *err) {
    const char *msg = (err != NULL && err[0] != '\0') ? err : "rpcqlmysql: unknown error";
    napi_throw_error(env, "RPCQL_MYSQL", msg);
    if (err != NULL) {
        rpcql_mysql_string_free(err);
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

static ModBox *read_mod_box(napi_env env, napi_value val) {
    void *data = NULL;
    if (napi_get_value_external(env, val, &data) != napi_ok || data == NULL) {
        napi_throw_type_error(env, NULL, "expected module handle");
        return NULL;
    }
    return (ModBox *)data;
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
    RpcqlMysqlModule *mod = NULL;
    char *err = NULL;
    int rc = rpcql_mysql_module_load(json, &mod, &err);
    free(json);
    if (rc != 0) return throw_c_err(env, err);

    ModBox *box = (ModBox *)malloc(sizeof(ModBox));
    if (box == NULL) {
        rpcql_mysql_module_free(mod);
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

typedef int (*plan_fn_t)(const RpcqlMysqlModule *, const char *, const char *, char **, char **);

static napi_value invoke_plan(napi_env env, napi_callback_info info, plan_fn_t fn) {
    size_t argc = 3;
    napi_value argv[3];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 3) {
        napi_throw_type_error(env, NULL, "expected (mod, name, argsJson)");
        return NULL;
    }
    ModBox *box = read_mod_box(env, argv[0]);
    if (box == NULL) return NULL;
    if (box->ptr == NULL) {
        napi_throw_error(env, "RPCQL_MYSQL", "rpcqlmysql: module is freed");
        return NULL;
    }
    char *name = read_utf8_arg(env, argv[1]);
    if (name == NULL) return NULL;
    char *args = read_utf8_arg(env, argv[2]);
    if (args == NULL) {
        free(name);
        return NULL;
    }
    char *plan_json = NULL;
    char *err = NULL;
    int rc = fn(box->ptr, name, args, &plan_json, &err);
    free(name);
    free(args);
    if (rc != 0) {
        if (plan_json != NULL) rpcql_mysql_string_free(plan_json);
        return throw_c_err(env, err);
    }
    napi_value out = NULL;
    napi_create_string_utf8(env, plan_json != NULL ? plan_json : "null", NAPI_AUTO_LENGTH, &out);
    if (plan_json != NULL) rpcql_mysql_string_free(plan_json);
    return out;
}

static napi_value fn_plan_query_json(napi_env env, napi_callback_info info) {
    return invoke_plan(env, info, rpcql_mysql_plan_query_json);
}

static napi_value fn_plan_query_value_json(napi_env env, napi_callback_info info) {
    return invoke_plan(env, info, rpcql_mysql_plan_query_value_json);
}

static napi_value fn_plan_mod_json(napi_env env, napi_callback_info info) {
    return invoke_plan(env, info, rpcql_mysql_plan_mod_json);
}

static napi_value fn_verify_schema_json(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2];
    napi_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 2) {
        napi_throw_type_error(env, NULL, "verifySchemaJson expects (mod, columnsJson)");
        return NULL;
    }
    ModBox *box = read_mod_box(env, argv[0]);
    if (box == NULL) return NULL;
    char *cols = read_utf8_arg(env, argv[1]);
    if (cols == NULL) return NULL;
    char *err = NULL;
    int rc = rpcql_mysql_verify_schema_json(box->ptr, cols, &err);
    free(cols);
    if (rc != 0) return throw_c_err(env, err);
    return NULL;
}

static napi_value fn_introspect_sql(napi_env env, napi_callback_info info) {
    (void)info;
    const char *sql = rpcql_mysql_introspect_sql();
    napi_value out = NULL;
    napi_create_string_utf8(env, sql != NULL ? sql : "", NAPI_AUTO_LENGTH, &out);
    return out;
}

static napi_value init(napi_env env, napi_value exports) {
    napi_property_descriptor props[] = {
        {"moduleLoad", NULL, fn_module_load, NULL, NULL, NULL, napi_default, NULL},
        {"planQueryJson", NULL, fn_plan_query_json, NULL, NULL, NULL, napi_default, NULL},
        {"planQueryValueJson", NULL, fn_plan_query_value_json, NULL, NULL, NULL, napi_default, NULL},
        {"planModJson", NULL, fn_plan_mod_json, NULL, NULL, NULL, napi_default, NULL},
        {"verifySchemaJson", NULL, fn_verify_schema_json, NULL, NULL, NULL, napi_default, NULL},
        {"introspectSql", NULL, fn_introspect_sql, NULL, NULL, NULL, napi_default, NULL},
    };
    napi_define_properties(env, exports, sizeof(props) / sizeof(props[0]), props);
    return exports;
}

NAPI_MODULE(NODE_GYP_MODULE_NAME, init)

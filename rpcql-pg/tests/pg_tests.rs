use rpcql_compiler::compile;
use rpcql_core::{
    Catalog, CompiledModule, Dialect, ParamBinding, ParamShape, SchemaMismatch, SqlQuery, Type,
    FORMAT_VERSION,
};
use rpcql_interp::{EnumPayload, Interpreter, Value};
use rpcql_pg::{
    attach_full_schema_hint, decode_query_args_json, emit_sql_wrappers, verify_module_pg_schema,
    verify_pg_schema, PgColumnInfo, PgDialect, PgRuntime, PgScalar, PG_INTROSPECT_SQL,
};
use serde_json::json;
use std::collections::BTreeMap;

fn assert_valid_pg_sql(sql: &str) {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    sqlparser::parser::Parser::parse_sql(&dialect, sql)
        .unwrap_or_else(|e| panic!("invalid PostgreSQL SQL:\n{sql}\n\nerror: {e}"));
}

fn lower_query(
    cat: &Catalog,
    src: &str,
    query: &str,
    args: Vec<Value<PgScalar>>,
) -> SqlQuery {
    let compiled = compile(src, cat, &PgDialect).unwrap_or_else(|errs| {
        panic!(
            "compile failed:\n{}",
            errs.iter()
                .map(|e| e.format(src))
                .collect::<Vec<_>>()
                .join("\n")
        )
    });
    let interp = Interpreter::new(&compiled.module, &PgRuntime);
    let eval_out = interp
        .eval_query(query, args)
        .unwrap_or_else(|e| panic!("eval `{query}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let sql_query = PgDialect
        .lower_to_sql(&eval_out.graph, &shapes)
        .unwrap_or_else(|e| panic!("lower `{query}` failed: {e}"));
    assert_valid_pg_sql(&sql_query.sql);
    sql_query
}

#[test]
fn ddl_interpreter_create_alter_drop_and_types() {
    let ddl = r#"
BEGIN;
CREATE EXTENSION IF NOT EXISTS pgcrypto;
CREATE SCHEMA IF NOT EXISTS app;
CREATE SEQUENCE custom_seq;
SET statement_timeout = '5s';

CREATE TYPE user_role AS ENUM ('admin', 'member', 'guest');

CREATE TABLE public.accounts (
    id BIGSERIAL PRIMARY KEY,
    ext_id UUID NOT NULL,
    email VARCHAR(255) NOT NULL,
    role user_role NOT NULL,
    balance NUMERIC(12, 2) NOT NULL,
    score DOUBLE PRECISION,
    is_active BOOLEAN NOT NULL DEFAULT true,
    meta JSONB,
    raw_log JSON,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMP
);

CREATE TABLE IF NOT EXISTS accounts (
    id INT PRIMARY KEY
);

CREATE INDEX idx_accounts_email ON accounts (email);
COMMENT ON TABLE accounts IS 'User accounts';

CREATE TABLE memberships (
    org_id BIGINT NOT NULL,
    user_id BIGINT NOT NULL,
    note TEXT,
    PRIMARY KEY (org_id, user_id)
);

CREATE TABLE legacy_tmp (x INT);
DROP TABLE legacy_tmp;
DROP TABLE IF EXISTS does_not_exist;

ALTER TABLE accounts
    ADD COLUMN nickname TEXT,
    DROP COLUMN raw_log,
    DROP COLUMN IF EXISTS nonexistent,
    RENAME COLUMN email TO primary_email;

ALTER TABLE accounts ALTER COLUMN score SET NOT NULL;
ALTER TABLE accounts ALTER COLUMN is_active DROP NOT NULL;
ALTER TABLE accounts ALTER COLUMN nickname SET DATA TYPE VARCHAR(64);
ALTER TABLE accounts RENAME TO users;

CREATE TABLE tags (
    id SMALLINT,
    label TEXT NOT NULL
);
ALTER TABLE tags ADD CONSTRAINT tags_pk PRIMARY KEY (id);

COMMIT;
"#;

    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    assert_eq!(cat.format_version, FORMAT_VERSION);
    assert!(cat.get("accounts").is_none());
    assert!(cat.get("legacy_tmp").is_none());

    let users = cat.get("users").unwrap();
    assert_eq!(users.columns.get("id"), Some(&Type::int()));
    assert_eq!(users.columns.get("ext_id"), Some(&Type::scalar("uuid")));
    assert_eq!(
        users.columns.get("primary_email"),
        Some(&Type::scalar("text"))
    );
    assert!(users.columns.get("email").is_none());
    assert!(users.columns.get("raw_log").is_none());
    assert_eq!(users.columns.get("role"), Some(&Type::scalar("text")));
    assert_eq!(users.columns.get("balance"), Some(&Type::scalar("numeric")));
    assert_eq!(users.columns.get("score"), Some(&Type::scalar("float8")));
    assert_eq!(
        users.columns.get("is_active"),
        Some(&Type::maybe(Type::bool()))
    );
    assert_eq!(
        users.columns.get("meta"),
        Some(&Type::maybe(Type::scalar("jsonb")))
    );
    assert_eq!(
        users.columns.get("nickname"),
        Some(&Type::maybe(Type::scalar("text")))
    );
    assert_eq!(
        users.columns.get("created_at"),
        Some(&Type::scalar("timestamptz"))
    );
    assert_eq!(
        users.columns.get("deleted_at"),
        Some(&Type::maybe(Type::scalar("timestamp")))
    );

    let memberships = cat.get("memberships").unwrap();
    assert_eq!(memberships.columns.get("org_id"), Some(&Type::int()));
    assert_eq!(memberships.columns.get("user_id"), Some(&Type::int()));
    assert_eq!(
        memberships.columns.get("note"),
        Some(&Type::maybe(Type::scalar("text")))
    );

    let tags = cat.get("tags").unwrap();
    assert_eq!(tags.columns.get("id"), Some(&Type::int()));
    assert_eq!(tags.columns.get("label"), Some(&Type::scalar("text")));
}

#[test]
fn ddl_interpreter_reports_errors() {
    assert!(PgDialect.load_schema_ddl("DROP TABLE missing;").is_err());
    assert!(PgDialect
        .load_schema_ddl("ALTER TABLE missing ADD COLUMN x INT;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t DROP COLUMN nope;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); CREATE TABLE t (id INT);")
        .is_err());
}

#[test]
fn json_is_not_equatable_or_orderable() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE docs (id INT PRIMARY KEY, raw JSON NOT NULL, bin JSONB NOT NULL);")
        .unwrap();
    let bad_eq = r#"
import schema::docs;
query eq_json() { docs.filter(\x -> x.raw == x.raw) }
"#;
    assert!(compile(bad_eq, &cat, &PgDialect).is_err());

    let bad_ord = r#"
import schema::docs;
query ord_json() { docs.sort(:raw asc) }
"#;
    assert!(compile(bad_ord, &cat, &PgDialect).is_err());

    let ok_jsonb = r#"
import schema::docs;
query eq_jsonb() { docs.filter(\x -> x.bin == x.bin).map(\x -> { id: x.id }) }
"#;
    assert!(compile(ok_jsonb, &cat, &PgDialect).is_ok());
}

#[test]
fn sql_lowering_produces_valid_postgres_sql() {
    let cat = PgDialect
        .load_schema_ddl(
            r#"
CREATE TABLE users (
    user_id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    active BOOLEAN NOT NULL,
    age INT
);
CREATE TABLE orders (
    order_id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL,
    amount INT NOT NULL
);
"#,
        )
        .unwrap();

    let src = r#"
import schema::users;
import schema::orders;

query by_ids(ids: List<int>) {
    users.filter(\u -> u.user_id in ids).map(\u -> { user_id: u.user_id })
}

query search(pat: text, min_age: int) {
    users
        .filter(\u -> u.active && ilike(u.name, pat) && !is_unknown(u.age) && u.age >= min_age)
        .sort(:age desc unknowns_last, :name asc unknowns_first)
        .offset(5)
        .map(\u -> { user_id: u.user_id, name: u.name })
}

query joined_outer() {
    users
        .outer_join(orders, \(u, o) -> u.user_id == o.user_id)
        .map(\r -> { uid: r.user_id, name: r.name, amount: r.amount })
}

query cte_and_setop() {
    let active = users.filter(\u -> u.active).map(\u -> { user_id: u.user_id, name: u.name, age: u.age });
    active.union(active).map(\u -> u { name => full_name, -age, flag: true })
}
"#;

    let nonempty = lower_query(
        &cat,
        src,
        "by_ids",
        vec![Value::List(vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Int(2)),
        ])],
    );
    assert!(
        nonempty.sql.contains("= ANY(CAST($1 AS BIGINT[]))"),
        "got: {}",
        nonempty.sql
    );
    assert_eq!(nonempty.param_bindings, vec![ParamBinding::Whole(0)]);

    let empty = lower_query(&cat, src, "by_ids", vec![Value::List(vec![])]);
    assert!(empty.sql.contains("FALSE"), "got: {}", empty.sql);
    assert!(empty.param_bindings.is_empty());

    let search = lower_query(
        &cat,
        src,
        "search",
        vec![
            Value::Scalar(PgScalar::Text("a%".into())),
            Value::Scalar(PgScalar::Int(21)),
        ],
    );
    assert!(search.sql.contains("ILIKE"), "got: {}", search.sql);
    assert!(search.sql.contains("$1") && search.sql.contains("$2"));
    assert!(search.sql.contains("NULLS LAST"));
    assert!(search.sql.contains("NULLS FIRST"));
    assert!(search.sql.contains("OFFSET 5"));
    assert!(!search.sql.contains("LIMIT -1"));

    let outer = lower_query(&cat, src, "joined_outer", vec![]);
    assert!(outer.sql.contains("FULL OUTER JOIN"));
    assert!(outer.sql.contains("COALESCE("));

    let cte = lower_query(&cat, src, "cte_and_setop", vec![]);
    assert!(cte.sql.starts_with("WITH "));
    assert!(cte.sql.contains("UNION"));
    assert!(cte.sql.contains("TRUE"));
}

#[test]
fn decode_query_args_json_supports_structs_enums_tuples_lists_and_maybe() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT PRIMARY KEY);")
        .unwrap();
    let src = r#"
import schema::t;

enum FilterKind {
    All,
    Exact(int),
    Pair(int, text),
    Range { lo: int, hi: Maybe<int> },
}

struct Req {
    kind: FilterKind,
    ids: List<int>,
    tag: Maybe<text>,
    bounds: (int, bool),
}

query q(r: Req) { t.map(\x -> { id: x.id }) }
"#;
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let q = &compiled.module.queries[0];
    let sid = compiled.module.structs[0].id;
    let eid = compiled.module.enums[0].id;

    let decoded = decode_query_args_json(
        &compiled.module,
        q,
        &json!([{
            "kind": { "Range": { "lo": 10 } },
            "ids": [1, 2],
            "tag": null,
            "bounds": [5, true]
        }]),
    )
    .unwrap();
    assert_eq!(
        decoded,
        vec![Value::Struct {
            struct_id: sid,
            fields: BTreeMap::from([
                ("bounds".into(), Value::Tuple(vec![Value::Scalar(PgScalar::Int(5)), Value::Scalar(PgScalar::Bool(true))])),
                ("ids".into(), Value::List(vec![Value::Scalar(PgScalar::Int(1)), Value::Scalar(PgScalar::Int(2))])),
                ("kind".into(), Value::Enum {
                    enum_id: eid,
                    variant: "Range".into(),
                    payload: EnumPayload::Struct(BTreeMap::from([
                        ("lo".into(), Value::Scalar(PgScalar::Int(10))),
                        ("hi".into(), Value::Unknown),
                    ])),
                }),
                ("tag".into(), Value::Unknown),
            ]),
        }]
    );

    let unit_ok = decode_query_args_json(
        &compiled.module,
        q,
        &json!([{ "kind": "All", "ids": [], "bounds": [0, false] }]),
    );
    assert!(unit_ok.is_ok());

    let exact_ok = decode_query_args_json(
        &compiled.module,
        q,
        &json!([{ "kind": { "Exact": 7 }, "ids": [], "bounds": [0, false] }]),
    );
    assert!(exact_ok.is_ok());

    let pair_ok = decode_query_args_json(
        &compiled.module,
        q,
        &json!([{ "kind": { "Pair": [1, "x"] }, "ids": [], "bounds": [0, false] }]),
    );
    assert!(pair_ok.is_ok());

    let bad_null = decode_query_args_json(
        &compiled.module,
        q,
        &json!([{ "kind": "All", "ids": null, "bounds": [0, false] }]),
    );
    assert!(bad_null.is_err());
}

#[test]
fn emit_sql_wrappers_avoids_dollar_quote_collisions() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE items (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL);")
        .unwrap();
    let src = r#"
import schema::items;

/// Look up items containing a marker.
query find_marker() {
    items.filter(\i -> i.label == "$rpcql$ marker").map(\i -> { id: i.id, label: i.label })
}
"#;
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let sql = emit_sql_wrappers("my_app", &compiled.module).unwrap();
    assert!(sql.contains("CREATE SCHEMA IF NOT EXISTS rpcql;"));
    assert!(sql.contains("CREATE TABLE IF NOT EXISTS rpcql.modules"));
    assert!(sql.contains("$rpcql_1$"), "expected fallback dollar tag, got:\n{sql}");
    assert!(sql.contains("CREATE OR REPLACE FUNCTION rpcql.\"find_marker\"()"));
    assert!(sql.contains("RETURNS TABLE (\"id\" BIGINT, \"label\" TEXT)"));
    let hash = compiled.module.content_hash().unwrap();
    assert!(sql.contains(&format!(
        "FROM rpcql._exec('my_app', '{hash}', 'find_marker', jsonb_build_array()) AS _row;"
    )));
    assert_valid_pg_sql(&sql);
}

#[test]
fn compiled_module_embeds_schema_and_verifies_against_pg_catalog() {
    assert_valid_pg_sql(PG_INTROSPECT_SQL);

    let ddl = r#"
CREATE TYPE status AS ENUM ('open', 'closed');
CREATE TABLE tickets (
    id BIGSERIAL PRIMARY KEY,
    title TEXT NOT NULL,
    state status NOT NULL,
    assignee TEXT,
    created_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE comments (
    id INT PRIMARY KEY
);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let compiled = compile(
        r#"import schema::tickets; query all() { tickets.map(\t -> { id: t.id, title: t.title, state: t.state, assignee: t.assignee, created_at: t.created_at }) }"#,
        &cat,
        &PgDialect,
    )
    .unwrap();

    // Schema and referenced_schema survive CompiledModule JSON round-trip.
    let roundtrip: CompiledModule =
        serde_json::from_str(&serde_json::to_string(&compiled.module).unwrap()).unwrap();
    assert_eq!(roundtrip.schema, cat);
    assert!(roundtrip.referenced_schema.get("tickets").is_some());
    assert!(roundtrip.referenced_schema.get("comments").is_none());
    assert_eq!(
        compiled.module.content_hash().unwrap(),
        roundtrip.content_hash().unwrap()
    );
    let other = compile(
        r#"import schema::tickets; query all() { tickets.map(\t -> { id: t.id }) }"#,
        &cat,
        &PgDialect,
    )
    .unwrap();
    assert_ne!(
        compiled.module.content_hash().unwrap(),
        other.module.content_hash().unwrap()
    );

    let col = |table: &str, column: &str, type_name: &str, is_enum: bool, not_null: bool| {
        PgColumnInfo {
            table: table.into(),
            column: column.into(),
            type_name: type_name.into(),
            is_enum,
            not_null,
        }
    };

    let matching = vec![
        col("tickets", "id", "int8", false, true),
        col("tickets", "title", "text", false, true),
        col("tickets", "state", "status", true, true),
        col("tickets", "assignee", "varchar", false, false),
        col("tickets", "created_at", "timestamptz", false, true),
        col("comments", "id", "int4", false, true),
        // Unrelated tables in the database are ignored.
        col("unrelated_ext_table", "x", "int4", false, true),
    ];
    verify_pg_schema(&roundtrip.schema, &matching).unwrap();

    let drifted = vec![
        col("tickets", "id", "text", false, true),       // type changed int -> text
        col("tickets", "title", "text", false, false),   // nullability widened text -> Maybe<text>
        col("tickets", "state", "status", true, true),
        col("tickets", "assignee", "text", false, true), // nullability narrowed Maybe<text> -> text (allowed)
        // `created_at` missing
        col("tickets", "priority", "int4", false, true), // extra column (ignored)
        // `comments` table missing
    ];
    let err = verify_pg_schema(&roundtrip.schema, &drifted).unwrap_err();
    assert!(err.mismatches.contains(&SchemaMismatch::MissingTable {
        table: "comments".into(),
    }));
    assert!(err.mismatches.contains(&SchemaMismatch::MissingColumn {
        table: "tickets".into(),
        column: "created_at".into(),
        expected: Type::scalar("timestamptz"),
    }));
    assert!(err.mismatches.contains(&SchemaMismatch::ColumnTypeMismatch {
        table: "tickets".into(),
        column: "id".into(),
        expected: Type::int(),
        actual: Type::scalar("text"),
    }));
    assert!(err.mismatches.contains(&SchemaMismatch::ColumnTypeMismatch {
        table: "tickets".into(),
        column: "title".into(),
        expected: Type::scalar("text"),
        actual: Type::maybe(Type::scalar("text")),
    }));
    assert_eq!(err.mismatches.len(), 4);
    assert!(err.to_string().contains("4 mismatches"));

    // Module verification checks referenced_schema (ignores extra columns, unused tables,
    // and safe nullability narrowing Maybe<T> -> T).
    let compat_rows = vec![
        col("tickets", "id", "int8", false, true),
        col("tickets", "title", "text", false, true),
        col("tickets", "state", "status", true, true),
        col("tickets", "assignee", "text", false, true), // narrowed Maybe<text> -> text
        col("tickets", "created_at", "timestamptz", false, true),
        col("tickets", "extra_col", "int4", false, false), // new column
        // `comments` table dropped (unreferenced by `roundtrip`)
    ];
    verify_module_pg_schema(&roundtrip, &compat_rows).unwrap();

    // Unsafe widening (T -> Maybe<T>) fails, and attaching a full-schema hint surfaces
    // additional incompatibility on the full inferred schema (missing `comments`).
    let widened_rows = vec![
        col("tickets", "id", "int8", false, false), // widened int -> Maybe<int>
        col("tickets", "title", "text", false, true),
        col("tickets", "state", "status", true, true),
        col("tickets", "assignee", "text", false, false),
        col("tickets", "created_at", "timestamptz", false, true),
        col("tickets", "extra_col", "int4", false, false),
    ];
    let mut compat_err = verify_module_pg_schema(&roundtrip, &widened_rows).unwrap_err();
    assert_eq!(compat_err.mismatches.len(), 1);
    attach_full_schema_hint(&mut compat_err, &roundtrip.schema, &widened_rows);
    let msg = compat_err.to_string();
    assert!(msg.contains("1 additional difference"), "got: {msg}");
}

#[test]
fn bytea_decodes_postgres_hex_format() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE b (id INT PRIMARY KEY, data BYTEA NOT NULL);")
        .unwrap();
    let compiled = compile(
        r#"import schema::b; query q(d: bytea) { b.filter(\x -> x.data == d).map(\x -> { id: x.id }) }"#,
        &cat,
        &PgDialect,
    )
    .unwrap();
    let q = &compiled.module.queries[0];
    let decoded = decode_query_args_json(&compiled.module, q, &json!(["\\xdeadBEEF"])).unwrap();
    assert_eq!(decoded, vec![Value::Scalar(PgScalar::Bytea(vec![0xde, 0xad, 0xbe, 0xef]))]);
    assert!(decode_query_args_json(&compiled.module, q, &json!(["\\x123"])).is_err());
    assert!(decode_query_args_json(&compiled.module, q, &json!(["\\xzz"])).is_err());
}

#[test]
fn lowers_delete_and_on_conflict_to_valid_postgres_sql() {
    let ddl = "CREATE TABLE items (id INT PRIMARY KEY, sku TEXT NOT NULL UNIQUE, name TEXT NOT NULL, qty INT NOT NULL);";
    let src = r#"
        import schema::items;
        modify del(id: int) {
            items.filter(\r -> r.id == id).delete().returning(\r -> { id: r.id, sku: r.sku })
        }
        modify ins_ignore(id: int, sku: text, name: text, qty: int) {
            items.insert({ id: id, sku: sku, name: name, qty: qty }).on_conflict(:sku)
        }
        modify upsert(id: int, sku: text, name: text, qty: int) {
            items
                .insert({ id: id, sku: sku, name: name, qty: qty })
                .on_conflict(:sku, \(e, x) -> e { name: x.name, qty: e.qty + x.qty })
                .returning(\r -> { id: r.id, qty: r.qty })
        }
        modify bad_untargeted(id: int, sku: text, name: text, qty: int) {
            items
                .insert({ id: id, sku: sku, name: name, qty: qty })
                .on_conflict(\(e, x) -> e { name: x.name })
        }
    "#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let compiled = compile(src, &cat, &PgDialect).unwrap();

    let eval_and_lower = |name: &str, args: Vec<Value<PgScalar>>| {
        let interp = Interpreter::new(&compiled.module, &PgRuntime);
        let res = interp.eval_modify(name, args).unwrap();
        let shapes: Vec<ParamShape> = res
            .params
            .iter()
            .map(|p| match p {
                rpcql_core::ParamValue::List(xs) => ParamShape::List(xs.len()),
                _ => ParamShape::Scalar,
            })
            .collect();
        rpcql_pg::sql::lower_mod(&res.plan, &shapes)
    };

    let del = eval_and_lower("del", vec![Value::Scalar(PgScalar::Int(7))])
        .unwrap()
        .unwrap();
    assert!(del.sql.contains("DELETE FROM \"items\" WHERE"), "{}", del.sql);
    assert!(del.sql.contains("RETURNING"), "{}", del.sql);
    assert_valid_pg_sql(&del.sql);

    let ign = eval_and_lower(
        "ins_ignore",
        vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Text("A".into())),
            Value::Scalar(PgScalar::Text("Item".into())),
            Value::Scalar(PgScalar::Int(2)),
        ],
    )
    .unwrap()
    .unwrap();
    assert!(ign.sql.contains("ON CONFLICT (\"sku\") DO NOTHING"), "{}", ign.sql);
    assert_valid_pg_sql(&ign.sql);

    let up = eval_and_lower(
        "upsert",
        vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Text("A".into())),
            Value::Scalar(PgScalar::Text("Item".into())),
            Value::Scalar(PgScalar::Int(2)),
        ],
    )
    .unwrap()
    .unwrap();
    assert!(up.sql.contains("ON CONFLICT (\"sku\") DO UPDATE SET"), "{}", up.sql);
    assert!(up.sql.contains("\"excluded\"."), "{}", up.sql);
    assert!(up.sql.contains("RETURNING"), "{}", up.sql);
    assert_valid_pg_sql(&up.sql);

    let err = eval_and_lower(
        "bad_untargeted",
        vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Text("A".into())),
            Value::Scalar(PgScalar::Text("Item".into())),
            Value::Scalar(PgScalar::Int(2)),
        ],
    )
    .unwrap_err();
    assert!(err.0.contains("conflict target"), "{}", err.0);
}

#[test]
fn lowers_bulk_insert_to_valid_postgres_sql() {
    let ddl = "CREATE TABLE items (id INT PRIMARY KEY, sku TEXT NOT NULL UNIQUE, name TEXT NOT NULL);";
    let src = r#"
        import schema::items;
        struct NewItem { id: int, sku: text, name: text }
        modify bulk(rows: List<NewItem>) {
            items
                .insert(rows)
                .on_conflict(:sku, \(e, x) -> e { name: x.name })
                .returning(\r -> { id: r.id, sku: r.sku })
        }
    "#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let m = &compiled.module.modifications[0];
    let args = rpcql_pg::decode_mod_args_json(
        &compiled.module,
        m,
        &json!([[
            { "id": 1, "sku": "A", "name": "One" },
            { "id": 2, "sku": "B", "name": "Two" },
        ]]),
    )
    .unwrap();
    let interp = Interpreter::new(&compiled.module, &PgRuntime);
    let res = interp.eval_modify("bulk", args).unwrap();
    let shapes = vec![ParamShape::Scalar; res.params.len()];
    let lowered = rpcql_pg::sql::lower_mod(&res.plan, &shapes).unwrap().unwrap();
    assert_eq!(res.params.len(), 6);
    assert!(
        lowered
            .sql
            .contains("VALUES (CAST($1 AS BIGINT), $2, $3), (CAST($4 AS BIGINT), $5, $6)"),
        "{}",
        lowered.sql
    );
    assert!(lowered.sql.contains("ON CONFLICT (\"sku\") DO UPDATE SET"), "{}", lowered.sql);
    assert!(lowered.sql.contains("RETURNING"), "{}", lowered.sql);
    assert_valid_pg_sql(&lowered.sql);

    // Empty list lowers to None.
    let empty_args = rpcql_pg::decode_mod_args_json(&compiled.module, m, &json!([[]])).unwrap();
    let empty_res = interp.eval_modify("bulk", empty_args).unwrap();
    assert!(rpcql_pg::sql::lower_mod(&empty_res.plan, &[]).unwrap().is_none());
}

#[test]
fn emit_sql_wrappers_uses_jsonb_for_composite_and_single_row_queries() {
    let ddl = "CREATE TABLE users (id BIGINT PRIMARY KEY, name TEXT NOT NULL);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::users;

struct Summary {
    user: First<{ id: int }>,
    label: text,
}

query list_users() {
    users.map(\u -> { id: u.id, name: u.name })
}

query get_user(id: int) -> First<{ id: int }> {
    users.filter(\u -> u.id == id).map(\u -> { id: u.id }).first()
}

query user_summary(id: int) -> Summary {
    Summary {
        user: users.filter(\u -> u.id == id).map(\u -> { id: u.id }).first(),
        label: "ok",
    }
}
"#;
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let sql = emit_sql_wrappers("my_app", &compiled.module).unwrap();

    // Plain `rel R` stays on `RETURNS TABLE` + `rpcql._exec`.
    assert!(sql.contains("CREATE OR REPLACE FUNCTION rpcql.\"list_users\"()"), "{sql}");
    assert!(sql.contains("RETURNS TABLE ("), "{sql}");
    assert!(sql.contains("rpcql._exec("), "{sql}");

    // `First<R>` and composite struct emit `RETURNS JSONB` + `rpcql._exec_value` + `STABLE`.
    assert!(sql.contains("RETURNS JSONB"), "{sql}");
    assert!(sql.contains("rpcql._exec_value('my_app'"), "{sql}");
    let exec_value_count = sql.matches("rpcql._exec_value(").count();
    assert_eq!(exec_value_count, 2, "{sql}");
}

#[test]
fn lowers_window_functions_to_valid_postgres_sql() {
    let ddl = "CREATE TABLE sales (id BIGINT PRIMARY KEY, grp TEXT NOT NULL, day BIGINT NOT NULL, amount BIGINT NOT NULL);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query q() {
    schema::sales
        .window(partition(:grp), sort(:day desc unknowns_last), rows(..=@-1), \s -> s {
            rn: row_number(),
            prior: sum(s.amount),
            prev: lag(s.amount, 1, 0),
        })
        .window(sort(:day asc), range(@-7..=@), \s -> s { rolling: sum(s.amount) })
        .window(\s -> { id: s.id, rn: s.rn, prior: s.prior, prev: s.prev, rolling: s.rolling, total: sum(s.amount) })
}
"#;
    let lowered = lower_query(&cat, src, "q", vec![]);
    assert!(lowered.sql.contains("ROW_NUMBER() OVER (PARTITION BY"), "{}", lowered.sql);
    assert!(lowered.sql.contains("DESC NULLS LAST ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING"), "{}", lowered.sql);
    assert!(lowered.sql.contains("RANGE BETWEEN 7 PRECEDING AND CURRENT ROW"), "{}", lowered.sql);
    assert!(lowered.sql.contains("OVER ()"), "{}", lowered.sql);
}

#[test]
fn cast_builtin_handles_pg_uuid_and_lowers_to_sql_cast() {
    let ddl = "CREATE TABLE items (id UUID PRIMARY KEY, price BIGINT NOT NULL);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query find_item() {
    let target = cast("00000000-0000-4000-8000-000000000101", uuid);
    schema::items
        .filter(\row -> row.id == target)
        .map(\row -> { id: row.id, price_num: cast(row.price, numeric) })
}
"#;
    let lowered = lower_query(&cat, src, "find_item", vec![]);
    assert!(lowered.sql.contains("CAST(") && lowered.sql.contains("AS NUMERIC)"), "{}", lowered.sql);
}

#[test]
fn row_locking_lowers_clauses_emits_volatile_wrappers_and_enforces_placement() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY, status TEXT NOT NULL);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::jobs;

query read_only() {
    jobs.map(\j -> { id: j.id })
}

query claim_batch() {
    jobs.filter(\j -> j.status == "queued").map(\j -> { id: j.id }).sort(:id asc).limit(5).lock_for_update(skip_locked)
}

query lock_one(id: int) -> First<{ status: text }> {
    jobs.filter(\j -> j.id == id).map(\j -> { status: j.status }).first().lock_for_update(nowait)
}

query share_read() {
    jobs.map(\j -> { id: j.id }).lock_for_share()
}
"#;
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let wrappers = emit_sql_wrappers("app", &compiled.module).unwrap();

    // Non-locking query stays STABLE + _exec.
    let ro_start = wrappers.find("rpcql.\"read_only\"").unwrap();
    let ro_end = wrappers.find("rpcql.\"claim_batch\"").unwrap();
    assert!(wrappers[ro_start..ro_end].contains("STABLE"), "{}", &wrappers[ro_start..ro_end]);
    assert!(wrappers[ro_start..ro_end].contains("rpcql._exec("), "{}", &wrappers[ro_start..ro_end]);

    // Locking queries emit VOLATILE + _exec_volatile / _exec_value_volatile.
    let cb_end = wrappers.find("rpcql.\"lock_one\"").unwrap();
    assert!(wrappers[ro_end..cb_end].contains("VOLATILE"), "{}", &wrappers[ro_end..cb_end]);
    assert!(wrappers[ro_end..cb_end].contains("rpcql._exec_volatile("), "{}", &wrappers[ro_end..cb_end]);

    let lo_end = wrappers.find("rpcql.\"share_read\"").unwrap();
    assert!(wrappers[cb_end..lo_end].contains("VOLATILE"), "{}", &wrappers[cb_end..lo_end]);
    assert!(
        wrappers[cb_end..lo_end].contains("rpcql._exec_value_volatile("),
        "{}",
        &wrappers[cb_end..lo_end]
    );

    // SQL clauses match.
    let cb_sql = lower_query(&cat, src, "claim_batch", vec![]).sql;
    assert!(cb_sql.ends_with("FOR UPDATE SKIP LOCKED"), "{cb_sql}");
    let sr_sql = lower_query(&cat, src, "share_read", vec![]).sql;
    assert!(sr_sql.ends_with("FOR SHARE"), "{sr_sql}");

    // Reject inside helper fn, chaining after lock, double-locking, and aggregate/distinct.
    for (bad, needle) in [
        (
            "fn h() -> rel { id: int, status: text } { schema::jobs.lock_for_update() }",
            "directly inside a `query`",
        ),
        (
            "query q() { schema::jobs.lock_for_update().filter(\\j -> j.id == 1) }",
            "final operation",
        ),
        (
            "query q() { let x = schema::jobs.lock_for_update(); x.first() }",
            "final operation",
        ),
        (
            "query q() { schema::jobs.lock_for_update().lock_for_share() }",
            "more than once",
        ),
        (
            "query q() { schema::jobs.distinct().limit(1).lock_for_update() }",
            "distinct",
        ),
        (
            "query q() { schema::jobs.group_by(:status, \\g -> { s: g.status, c: count() }).lock_for_update() }",
            "group_by",
        ),
    ] {
        let errs = compile(bad, &cat, &PgDialect).unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.contains(needle)),
            "expected `{needle}` for `{bad}`, got: {errs:?}"
        );
    }
}

#[test]
fn filter_join_and_exclude_join_lower_in_queries_and_modifications() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, tier TEXT NOT NULL);
CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT, amount BIGINT NOT NULL);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::users;
import schema::orders;

query active_lock(min_amt: int) {
    users
        .filter_join(orders.filter(\o -> o.amount >= min_amt), \(u, o) -> u.id == o.user_id)
        .map(\u -> { id: u.id })
        .lock_for_update()
}

modify upgrade(new_tier: text, cur_tier: text, min_amt: int, min_id: int) {
    users
        .filter(\u -> u.tier == cur_tier)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amt),
            \(u, o) -> u.id == o.user_id && o.id >= min_id,
        )
        .update(\u -> u { tier: new_tier })
}

modify remove_idle() {
    users.exclude_join(orders, \(u, o) -> u.id == o.user_id).delete()
}
"#;
    let q_sql = lower_query(&cat, src, "active_lock", vec![Value::Scalar(PgScalar::Int(50))]).sql;
    assert!(q_sql.contains("EXISTS (SELECT 1 FROM"), "{q_sql}");
    assert!(q_sql.ends_with("FOR UPDATE"), "{q_sql}");

    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let interp = Interpreter::new(&compiled.module, &PgRuntime);
    let m = compiled.module.modifications.iter().find(|m| m.name == "upgrade").unwrap();
    let args = rpcql_pg::decode_mod_args_json(&compiled.module, m, &json!(["pro", "free", 50, 10])).unwrap();
    let ev = interp.eval_modify("upgrade", args).unwrap();
    let shapes: Vec<ParamShape> = ev.params.iter().map(ParamShape::from_value).collect();
    let lowered = rpcql_pg::sql::lower_mod(&ev.plan, &shapes).unwrap().unwrap();
    assert!(lowered.sql.contains("$1") && lowered.sql.contains("$2") && lowered.sql.contains("$3") && lowered.sql.contains("$4"), "{}", lowered.sql);
    assert_eq!(lowered.param_bindings.len(), 4);
    assert!(lowered.sql.contains("EXISTS (SELECT 1 FROM"), "{}", lowered.sql);

    let dm = compiled.module.modifications.iter().find(|m| m.name == "remove_idle").unwrap();
    let dargs = rpcql_pg::decode_mod_args_json(&compiled.module, dm, &json!([])).unwrap();
    let dev = interp.eval_modify("remove_idle", dargs).unwrap();
    let dsql = rpcql_pg::sql::lower_mod(&dev.plan, &[]).unwrap().unwrap().sql;
    assert!(dsql.contains("DELETE FROM \"users\" WHERE NOT EXISTS (SELECT 1 FROM"), "{dsql}");
}

#[test]
fn update_from_join_lowers_with_sequential_pg_placeholders() {
    let ddl = r#"
CREATE TABLE products (sku TEXT PRIMARY KEY, price BIGINT NOT NULL, active BOOLEAN NOT NULL);
CREATE TABLE staging (sku TEXT PRIMARY KEY, price BIGINT NOT NULL, batch BIGINT NOT NULL);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
modify sync(only_active: bool, batch_id: int, min_p: int, bonus: int) {
    schema::products
        .filter(\p -> p.active == only_active)
        .update_from_join(
            schema::staging.filter(\s -> s.batch == batch_id),
            \(p, s) -> p.sku == s.sku && s.price >= min_p,
            \(p, s) -> p { price: s.price + bonus },
        )
        .returning(\p -> { sku: p.sku, price: p.price })
}
"#;
    let compiled = compile(src, &cat, &PgDialect).unwrap();
    let interp = Interpreter::new(&compiled.module, &PgRuntime);
    let m = compiled.module.modifications.iter().find(|m| m.name == "sync").unwrap();
    let args = rpcql_pg::decode_mod_args_json(&compiled.module, m, &json!([true, 2, 120, 5])).unwrap();
    let ev = interp.eval_modify("sync", args).unwrap();
    let shapes: Vec<ParamShape> = ev.params.iter().map(ParamShape::from_value).collect();
    let lowered = rpcql_pg::sql::lower_mod(&ev.plan, &shapes).unwrap().unwrap();
    assert!(lowered.sql.contains("UPDATE \"products\" SET \"price\" ="), "{}", lowered.sql);
    assert!(lowered.sql.contains("FROM ("), "{}", lowered.sql);
    assert!(lowered.sql.contains("RETURNING"), "{}", lowered.sql);
    assert_eq!(lowered.param_bindings.len(), 4);
}

#[test]
fn pg_can_cast_enforces_valid_pairs_and_supports_scalar_type_aliases() {
    let ddl = "CREATE TABLE items (id UUID PRIMARY KEY, price BIGINT NOT NULL, raw BYTEA NOT NULL);";
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();

    // Scalar type aliases work in both script phase and qexpr.
    let ok_src = r#"
type ItemId = uuid;
type Money = numeric;
query q() {
    let target = cast("00000000-0000-4000-8000-000000000101", ItemId);
    schema::items
        .filter(\r -> r.id == target)
        .map(\r -> { id: r.id, amt: cast(r.price, Money) })
}
"#;
    assert!(compile(ok_src, &cat, &PgDialect).is_ok());

    // Invalid cast pairs and non-scalar aliases are rejected at compile time.
    for bad in [
        "query q() { let _ = cast(123, uuid); schema::items.map(\\r -> { id: r.id }) }",
        "query q() { let _ = cast(true, int); schema::items.map(\\r -> { id: r.id }) }",
        "query q() { schema::items.map(\\r -> { x: cast(r.raw, bool) }) }",
        "type Row = { id: int }; query q() { let _ = cast(1, Row); schema::items.map(\\r -> { id: r.id }) }",
    ] {
        assert!(compile(bad, &cat, &PgDialect).is_err(), "expected error for: {bad}");
    }
}

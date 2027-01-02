use rpcql_compiler::compile;
use rpcql_core::{
    BinOp, BlockIr, Catalog, CompiledModule, Dialect, EnumId, ExprIr, ExprIrKind, HostRuntime,
    JoinKind, Literal, ModId, ModPlan, ModPlanKind, ModUpdateFrom, OnConflictAction,
    OnConflictClause, ParamBinding, ParamShape, PatternIr, QueryId, RecordType, RelGraph, RelId,
    RelNode, RelNodeKind, RowId, ScalarIr, ScalarIrKind, ScalarType, SchemaMismatch, ScriptMod,
    ScriptQuery, SqlQuery, StructId, TableSchema, Type, UnOp, WindowFnKind,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_pg::{
    attach_full_schema_hint, catalog_from_pg_columns, decode_mod_args_json, decode_query_args_json,
    decode_value, emit_sql_wrappers, emit_sql_wrappers_versioned, emit_sql_wrappers_with_schema,
    pg_sql_type, sql, verify_module_pg_schema, verify_pg_schema, PgColumnInfo, PgDialect,
    PgRuntime, PgScalar, PG_INTROSPECT_SQL,
};
use serde_json::json;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn assert_valid_pg_sql(sql_str: &str) {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    sqlparser::parser::Parser::parse_sql(&dialect, sql_str)
        .unwrap_or_else(|e| panic!("invalid PostgreSQL SQL:\n{sql_str}\n\nerror: {e}"));
}

fn compile_ok(ddl: &str, src: &str) -> (Catalog, CompiledModule) {
    let cat = PgDialect
        .load_schema_ddl(ddl)
        .unwrap_or_else(|e| panic!("DDL failed:\n{ddl}\n\nerror: {e}"));
    let compiled = compile(src, &cat, &PgDialect).unwrap_or_else(|errs| {
        panic!(
            "compile failed:\n{}",
            errs.iter()
                .map(|e| e.format(src))
                .collect::<Vec<_>>()
                .join("\n")
        )
    });
    (cat, compiled.module)
}

fn lower_query_ok(
    module: &CompiledModule,
    query: &str,
    args: Vec<Value<PgScalar>>,
) -> SqlQuery {
    let interp = Interpreter::new(module, &PgRuntime);
    let eval_out = interp
        .eval_query(query, args)
        .unwrap_or_else(|e| panic!("eval query `{query}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = PgDialect
        .lower_to_sql(&eval_out.graph, &shapes)
        .unwrap_or_else(|e| panic!("lower query `{query}` failed: {e}"));
    assert_valid_pg_sql(&lowered.sql);
    lowered
}

fn lower_query_value_slots(
    module: &CompiledModule,
    query: &str,
    args: Vec<Value<PgScalar>>,
) -> Vec<SqlQuery> {
    let interp = Interpreter::new(module, &PgRuntime);
    let eval_out = interp
        .eval_query_value(query, args)
        .unwrap_or_else(|e| panic!("eval query value `{query}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    eval_out
        .queries
        .iter()
        .map(|slot| {
            let lowered = PgDialect
                .lower_to_sql(&slot.graph, &shapes)
                .unwrap_or_else(|e| panic!("lower slot for `{query}` failed: {e}"));
            assert_valid_pg_sql(&lowered.sql);
            lowered
        })
        .collect()
}

fn lower_mod_ok(
    module: &CompiledModule,
    modify: &str,
    args: Vec<Value<PgScalar>>,
    catalog: Option<&Catalog>,
) -> Option<SqlQuery> {
    let interp = Interpreter::new(module, &PgRuntime);
    let eval_out = interp
        .eval_modify(modify, args)
        .unwrap_or_else(|e| panic!("eval modify `{modify}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = sql::lower_mod_with_catalog(&eval_out.plan, &shapes, catalog)
        .unwrap_or_else(|e| panic!("lower modify `{modify}` failed: {e}"));
    if let Some(ref q) = lowered {
        assert_valid_pg_sql(&q.sql);
    }
    lowered
}

fn empty_module() -> CompiledModule {
    CompiledModule {
        format_version: rpcql_core::FORMAT_VERSION,
        dialect: "postgres".to_string(),
        structs: Vec::new(),
        enums: Vec::new(),
        functions: Vec::new(),
        queries: Vec::new(),
        modifications: Vec::new(),
        schema: Catalog::new(),
        referenced_schema: Catalog::new(),
    }
}

fn dummy_block() -> BlockIr {
    BlockIr {
        stmts: Vec::new(),
        tail: Some(Box::new(ExprIr {
            kind: ExprIrKind::Literal(Literal::Unit),
            ty: Type::Unit,
        })),
        ty: Type::Unit,
    }
}

fn fn_section<'a>(wrappers: &'a str, fn_name: &str) -> &'a str {
    let needle = format!("FUNCTION {fn_name}(");
    let start = wrappers
        .find(&needle)
        .unwrap_or_else(|| panic!("missing `{needle}` in:\n{wrappers}"));
    let rest = &wrappers[start..];
    let end = rest
        .find("$$;")
        .map(|i| i + 3)
        .unwrap_or(rest.len());
    &rest[..end]
}

fn pg_col(table: &str, column: &str, type_name: &str, is_enum: bool, not_null: bool) -> PgColumnInfo {
    PgColumnInfo {
        table: table.to_string(),
        column: column.to_string(),
        type_name: type_name.to_string(),
        is_enum,
        not_null,
    }
}

fn s_ty(name: &str) -> ScalarType {
    ScalarType::new(name)
}

// ============================================================================
// PG DDL parsing edge cases
// ============================================================================

#[test]
fn ddl_empty_and_comments_produce_empty_catalog() {
    let cat = PgDialect
        .load_schema_ddl("-- leading comment\n/* block comment */\n   \n")
        .unwrap();
    assert!(cat.tables.is_empty());
}

#[test]
fn ddl_data_types_comprehensive_mapping() {
    let ddl = r#"
CREATE TYPE public.priority AS ENUM ('low', 'high');
CREATE TYPE address AS (street TEXT, city TEXT);

CREATE TABLE all_types (
    id SMALLSERIAL,
    s2 SERIAL2,
    s4 SERIAL4,
    s8 SERIAL8,
    ser SERIAL,
    bser BIGSERIAL,
    b1 BOOL NOT NULL,
    b2 BOOLEAN,
    i2 INT2 NOT NULL,
    i4 INT4 NOT NULL,
    i8 INT8 NOT NULL,
    si SMALLINT NOT NULL,
    ig INTEGER NOT NULL,
    bi BIGINT NOT NULL,
    f4 FLOAT4 NOT NULL,
    f8 FLOAT8 NOT NULL,
    rl REAL NOT NULL,
    fl FLOAT(24) NOT NULL,
    dp DOUBLE PRECISION NOT NULL,
    num NUMERIC(10, 2) NOT NULL,
    dec DECIMAL(8, 4) NOT NULL,
    mon MONEY NOT NULL,
    tx TEXT NOT NULL,
    vc VARCHAR(16) NOT NULL,
    cv CHAR VARYING(16) NOT NULL,
    chv CHARACTER VARYING(16) NOT NULL,
    ch CHAR(4) NOT NULL,
    chr CHARACTER(4) NOT NULL,
    ci CITEXT NOT NULL,
    nm NAME NOT NULL,
    ba BYTEA NOT NULL,
    uu UUID NOT NULL,
    dt DATE NOT NULL,
    tm TIME NOT NULL,
    tm6 TIME(6) WITHOUT TIME ZONE NOT NULL,
    tmtz TIMETZ NOT NULL,
    tmwtz TIME WITH TIME ZONE NOT NULL,
    ts TIMESTAMP NOT NULL,
    ts6 TIMESTAMP(6) WITHOUT TIME ZONE NOT NULL,
    tstz TIMESTAMPTZ NOT NULL,
    tstz3 TIMESTAMPTZ(3) NOT NULL,
    tswtz TIMESTAMP(6) WITH TIME ZONE NOT NULL,
    iv INTERVAL NOT NULL,
    js JSON NOT NULL,
    jsb JSONB NOT NULL,
    ip INET NOT NULL,
    cd CIDR NOT NULL,
    mac MACADDR NOT NULL,
    tsv TSVECTOR NOT NULL,
    prio public.priority NOT NULL,
    addr address,
    tx_arr TEXT[] NOT NULL,
    i_arr INT[] NOT NULL
);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("all_types").unwrap();

    for serial_col in ["id", "s2", "s4", "s8", "ser", "bser"] {
        assert_eq!(t.columns.get(serial_col), Some(&Type::int()), "{serial_col}");
        assert!(t.has_default(serial_col), "{serial_col} should have default");
        assert!(!t.is_generated(serial_col), "{serial_col} is not generated");
        assert!(!t.is_required_on_insert(serial_col), "{serial_col}");
    }

    assert_eq!(t.columns.get("b1"), Some(&Type::bool()));
    assert_eq!(t.columns.get("b2"), Some(&Type::maybe(Type::bool())));
    for c in ["i2", "i4", "i8", "si", "ig", "bi"] {
        assert_eq!(t.columns.get(c), Some(&Type::int()), "{c}");
    }
    for c in ["f4", "f8", "rl", "fl", "dp"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("float8")), "{c}");
    }
    for c in ["num", "dec", "mon"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("numeric")), "{c}");
    }
    for c in ["tx", "vc", "cv", "chv", "ch", "chr", "ci", "nm", "prio"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("text")), "{c}");
    }
    assert_eq!(t.columns.get("ba"), Some(&Type::scalar("bytea")));
    assert_eq!(t.columns.get("uu"), Some(&Type::scalar("uuid")));
    assert_eq!(t.columns.get("dt"), Some(&Type::scalar("date")));
    for c in ["tm", "tm6", "tmtz", "tmwtz"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("time")), "{c}");
    }
    for c in ["ts", "ts6"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("timestamp")), "{c}");
    }
    for c in ["tstz", "tstz3", "tswtz"] {
        assert_eq!(t.columns.get(c), Some(&Type::scalar("timestamptz")), "{c}");
    }
    assert_eq!(t.columns.get("iv"), Some(&Type::scalar("interval")));
    assert_eq!(t.columns.get("js"), Some(&Type::scalar("json")));
    assert_eq!(t.columns.get("jsb"), Some(&Type::scalar("jsonb")));
    assert_eq!(t.columns.get("ip"), Some(&Type::scalar("inet")));
    assert_eq!(t.columns.get("cd"), Some(&Type::scalar("cidr")));
    assert_eq!(t.columns.get("mac"), Some(&Type::scalar("macaddr")));
    assert_eq!(t.columns.get("tsv"), Some(&Type::scalar("tsvector")));
    assert_eq!(t.columns.get("addr"), Some(&Type::maybe(Type::scalar("address"))));
    assert_eq!(t.custom_types.get("prio").map(String::as_str), Some("priority"));
    assert!(!t.custom_types.contains_key("addr"));
    assert_eq!(t.columns.get("tx_arr"), Some(&Type::scalar("text[]")));
    assert_eq!(t.columns.get("i_arr"), Some(&Type::scalar("int[]")));
}

#[test]
fn ddl_generated_columns_and_identity_flags() {
    let ddl = r#"
CREATE TABLE gen_test (
    always_id INT GENERATED ALWAYS AS IDENTITY,
    by_default_id BIGINT GENERATED BY DEFAULT AS IDENTITY,
    base_val INT NOT NULL,
    doubled INT GENERATED ALWAYS AS (base_val * 2) STORED,
    tripled INT GENERATED ALWAYS AS (base_val * 3) STORED NOT NULL,
    with_def TEXT NOT NULL DEFAULT 'x',
    opt_def TEXT DEFAULT 'y',
    plain_opt TEXT
);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("gen_test").unwrap();

    assert_eq!(t.columns.get("always_id"), Some(&Type::int()));
    assert!(t.has_default("always_id"));
    assert!(t.is_generated("always_id"));
    assert!(!t.is_required_on_insert("always_id"));

    assert_eq!(t.columns.get("by_default_id"), Some(&Type::int()));
    assert!(t.has_default("by_default_id"));
    assert!(!t.is_generated("by_default_id"));
    assert!(!t.is_required_on_insert("by_default_id"));

    assert_eq!(t.columns.get("base_val"), Some(&Type::int()));
    assert!(t.is_required_on_insert("base_val"));

    assert_eq!(t.columns.get("doubled"), Some(&Type::maybe(Type::int())));
    assert!(t.has_default("doubled"));
    assert!(t.is_generated("doubled"));
    assert!(!t.is_required_on_insert("doubled"));

    assert_eq!(t.columns.get("tripled"), Some(&Type::int()));
    assert!(t.has_default("tripled"));
    assert!(t.is_generated("tripled"));
    assert!(!t.is_required_on_insert("tripled"));

    assert_eq!(t.columns.get("with_def"), Some(&Type::scalar("text")));
    assert!(t.has_default("with_def"));
    assert!(!t.is_generated("with_def"));
    assert!(!t.is_required_on_insert("with_def"));

    assert_eq!(t.columns.get("opt_def"), Some(&Type::maybe(Type::scalar("text"))));
    assert!(t.has_default("opt_def"));
    assert!(!t.is_required_on_insert("opt_def"));

    assert_eq!(t.columns.get("plain_opt"), Some(&Type::maybe(Type::scalar("text"))));
    assert!(!t.has_default("plain_opt"));
    assert!(!t.is_required_on_insert("plain_opt"));
}

#[test]
fn ddl_alter_table_metadata_lifecycle_and_ignored_ops() {
    let ddl = r#"
CREATE TYPE role_t AS ENUM ('a', 'b');
CREATE TABLE t (
    id INT,
    sub_id INT,
    x INT NOT NULL,
    r role_t NOT NULL DEFAULT 'a',
    g INT GENERATED ALWAYS AS (x + 1) STORED
);
ALTER TABLE IF EXISTS ghost ADD COLUMN z INT;
ALTER TABLE t ADD COLUMN IF NOT EXISTS x TEXT DEFAULT 'ignored';
ALTER TABLE t ADD COLUMN added role_t DEFAULT 'b';
ALTER TABLE t ALTER COLUMN x SET DEFAULT 42;
ALTER TABLE t ALTER COLUMN r DROP DEFAULT;
ALTER TABLE t ALTER COLUMN r SET NOT NULL;
ALTER TABLE t ALTER COLUMN sub_id DROP NOT NULL;
ALTER TABLE t RENAME COLUMN r TO role_col;
ALTER TABLE t RENAME COLUMN g TO gen_col;
ALTER TABLE t RENAME COLUMN x TO x_col;
ALTER TABLE t DROP COLUMN added;
ALTER TABLE t ADD CONSTRAINT t_pk PRIMARY KEY (id, sub_id);
ALTER TABLE t RENAME TO t2;
ALTER TABLE t2 RENAME TO t2;
ALTER TABLE t2 RENAME COLUMN id TO id;
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    assert!(cat.get("t").is_none());
    let t = cat.get("t2").unwrap();

    // ADD COLUMN IF NOT EXISTS preserved original `x: INT NOT NULL`, later renamed to `x_col`.
    assert_eq!(t.columns.get("x_col"), Some(&Type::int()));
    assert!(t.has_default("x_col"));

    // RENAME COLUMN preserved custom_types and dropped default stayed dropped.
    assert_eq!(t.columns.get("role_col"), Some(&Type::scalar("text")));
    assert_eq!(t.custom_types.get("role_col").map(String::as_str), Some("role_t"));
    assert!(!t.custom_types.contains_key("r"));
    assert!(!t.has_default("role_col"));

    // RENAME COLUMN preserved generated and default flags.
    assert!(t.is_generated("gen_col"));
    assert!(t.has_default("gen_col"));
    assert!(!t.is_generated("g"));

    // DROP COLUMN removed metadata.
    assert!(!t.columns.contains_key("added"));
    assert!(!t.defaults.contains("added"));
    assert!(!t.custom_types.contains_key("added"));

    // Multi-column PRIMARY KEY marks both non-null.
    assert_eq!(t.columns.get("id"), Some(&Type::int()));
    assert_eq!(t.columns.get("sub_id"), Some(&Type::int()));
}

#[test]
fn ddl_alter_table_errors_on_missing_columns() {
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t RENAME COLUMN nope TO y;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t ALTER COLUMN nope SET NOT NULL;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t ALTER COLUMN nope SET DEFAULT 1;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t ALTER COLUMN nope DROP DEFAULT;")
        .is_err());
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t ALTER COLUMN nope SET DATA TYPE TEXT;")
        .is_err());
}

#[test]
fn ddl_drop_table_multiple_cascade_and_other_drops() {
    let ddl = r#"
CREATE TABLE a (id INT);
CREATE TABLE b (id INT);
CREATE TABLE c (id INT);
CREATE INDEX idx_c ON c (id);
DROP TABLE a, b CASCADE;
DROP TABLE IF EXISTS b, missing;
DROP INDEX idx_c;
DROP SEQUENCE IF EXISTS some_seq;
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    assert!(cat.get("a").is_none());
    assert!(cat.get("b").is_none());
    assert!(cat.get("c").is_some());

    // Multi-table DROP without IF EXISTS fails on missing second table.
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE a (id INT); DROP TABLE a, missing;")
        .is_err());
}

#[test]
fn ddl_schema_qualifiers_and_quoting() {
    let ddl = r#"
CREATE TYPE "MixedEnum" AS ENUM ('One', 'Two');
CREATE TABLE mydb.app."Users" (
    "Id" INT,
    "Name" TEXT NOT NULL,
    name TEXT,
    "a""b" INT NOT NULL,
    "Status" "MixedEnum" NOT NULL,
    PRIMARY KEY ("Id")
);
ALTER TABLE app."Users" RENAME COLUMN "Name" TO "FullName";
CREATE TABLE IF NOT EXISTS other_schema."Users" (x INT);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let u = cat.get("Users").unwrap();
    assert!(cat.get("users").is_none());
    assert_eq!(u.columns.get("Id"), Some(&Type::int()));
    assert_eq!(u.columns.get("FullName"), Some(&Type::scalar("text")));
    assert_eq!(u.columns.get("name"), Some(&Type::maybe(Type::scalar("text"))));
    assert_eq!(u.columns.get("a\"b"), Some(&Type::int()));
    assert_eq!(u.columns.get("Status"), Some(&Type::scalar("text")));
    assert_eq!(u.custom_types.get("Status").map(String::as_str), Some("MixedEnum"));

    // Cross-schema same unqualified name collides in flat catalog without IF NOT EXISTS.
    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE s1.items (id INT); CREATE TABLE s2.items (id INT);")
        .is_err());
}

#[test]
fn ddl_temp_like_and_unsupported_statements() {
    let ddl = r#"
CREATE TYPE st AS ENUM ('ok');
CREATE TABLE base (
    id SERIAL PRIMARY KEY,
    s st NOT NULL DEFAULT 'ok',
    g INT GENERATED ALWAYS AS (id + 1) STORED
);
CREATE TEMP TABLE copy_tbl LIKE base;
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let copy = cat.get("copy_tbl").unwrap();
    assert_eq!(copy.columns.get("id"), Some(&Type::int()));
    assert_eq!(copy.columns.get("s"), Some(&Type::scalar("text")));
    assert_eq!(copy.custom_types.get("s").map(String::as_str), Some("st"));
    assert!(copy.has_default("s"));
    assert!(copy.is_generated("g"));

    assert!(PgDialect
        .load_schema_ddl("CREATE TABLE t (id INT); CREATE VIEW v AS SELECT id FROM t;")
        .is_err());
    assert!(PgDialect.load_schema_ddl("NOT VALID SQL AT ALL;").is_err());
}

#[test]
fn bug_ddl_alter_column_set_data_type_updates_custom_types() {
    let ddl = r#"
CREATE TYPE ea AS ENUM ('x');
CREATE TYPE eb AS ENUM ('y');
CREATE TABLE t (
    a TEXT NOT NULL,
    b ea NOT NULL,
    c ea NOT NULL
);
ALTER TABLE t ALTER COLUMN a SET DATA TYPE ea;
ALTER TABLE t ALTER COLUMN b SET DATA TYPE TEXT;
ALTER TABLE t ALTER COLUMN c SET DATA TYPE eb;
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("t").unwrap();
    assert_eq!(t.custom_types.get("a").map(String::as_str), Some("ea"));
    assert_eq!(t.custom_types.get("b"), None);
    assert_eq!(t.custom_types.get("c").map(String::as_str), Some("eb"));
}

#[test]
fn bug_ddl_add_column_without_if_not_exists_rejects_duplicate() {
    let res = PgDialect.load_schema_ddl("CREATE TABLE t (id INT); ALTER TABLE t ADD COLUMN ID TEXT;");
    assert!(res.is_err(), "expected duplicate column error, got: {res:?}");
}

#[test]
fn bug_ddl_rename_table_to_existing_rejects_collision() {
    let res = PgDialect.load_schema_ddl(
        "CREATE TABLE a (x INT); CREATE TABLE b (y TEXT); ALTER TABLE a RENAME TO b;",
    );
    assert!(res.is_err(), "expected table collision error, got: {res:?}");
}

#[test]
fn bug_ddl_rename_column_to_existing_rejects_collision() {
    let res = PgDialect.load_schema_ddl(
        "CREATE TABLE t (a INT, b TEXT); ALTER TABLE t RENAME COLUMN a TO b;",
    );
    assert!(res.is_err(), "expected column collision error, got: {res:?}");
}

#[test]
fn bug_ddl_create_table_duplicate_column_rejected() {
    let res = PgDialect.load_schema_ddl("CREATE TABLE t (id INT, ID TEXT);");
    assert!(res.is_err(), "expected duplicate column error, got: {res:?}");
}

#[test]
fn bug_ddl_drop_type_removes_custom_enum() {
    let ddl = r#"
CREATE TYPE status AS ENUM ('open');
DROP TYPE status;
CREATE TYPE status AS (code INT);
CREATE TABLE t (s status);
"#;
    let cat = PgDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("t").unwrap();
    assert!(!t.custom_types.contains_key("s"));
    assert_eq!(t.columns.get("s"), Some(&Type::maybe(Type::scalar("status"))));
}

#[test]
fn bug_ddl_create_table_like_unknown_table_rejected() {
    let res = PgDialect.load_schema_ddl("CREATE TABLE copy_tbl LIKE does_not_exist;");
    assert!(res.is_err(), "expected error for LIKE missing table, got: {res:?}");
}

#[test]
fn bug_ddl_create_table_pg_parenthesized_like() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE base (id INT NOT NULL); CREATE TABLE copy_tbl (LIKE base);")
        .unwrap();
    let copy = cat.get("copy_tbl").unwrap();
    assert_eq!(copy.columns.get("id"), Some(&Type::int()));
    assert!(!copy.columns.contains_key("like"));
}

#[test]
fn bug_ddl_and_schema_introspection_align_on_array_columns() {
    let ddl = "CREATE TABLE t (tags TEXT[] NOT NULL, nums INT[] NOT NULL, ids UUID[]);";
    let expected = PgDialect.load_schema_ddl(ddl).unwrap();
    let actual = vec![
        pg_col("t", "tags", "_text", false, true),
        pg_col("t", "nums", "_int4", false, true),
        pg_col("t", "ids", "_uuid", false, false),
    ];
    verify_pg_schema(&expected, &actual).unwrap();
}

// ============================================================================
// PgDialect metadata, can_cast, eval_cast, and PgRuntime
// ============================================================================

#[test]
fn dialect_metadata_is_self_consistent() {
    assert_eq!(PgDialect.name(), "postgres");
    assert_eq!(PgDialect.float_literal_type(), s_ty("float8"));
    assert_eq!(PgDialect.string_literal_type(), s_ty("text"));

    let caps = PgDialect.capabilities();
    assert!(caps.returning);
    assert!(caps.full_outer_join);
    assert!(caps.targeted_on_conflict);
    assert!(caps.framed_ranking_windows);
    assert!(caps.row_locking);
    assert!(caps.row_lock_share_modifiers);
    assert!(!caps.row_lock_outer_join);

    let scalars = PgDialect.scalar_types();
    assert_eq!(scalars.len(), 15);
    let uniq_scalars: HashSet<&str> = scalars.iter().copied().collect();
    assert_eq!(uniq_scalars.len(), scalars.len());
    for s in &scalars {
        assert!(PgDialect.is_scalar(s), "{s}");
        assert_eq!(
            PgDialect.is_equatable(&s_ty(s)),
            *s != "json",
            "equatable {s}"
        );
        assert_eq!(
            PgDialect.is_orderable(&s_ty(s)),
            *s != "json",
            "orderable {s}"
        );
        assert_eq!(
            PgDialect.is_numeric(&s_ty(s)),
            matches!(*s, "int" | "float8" | "numeric"),
            "numeric {s}"
        );
    }
    assert!(!PgDialect.is_scalar("unknown_scalar"));
    assert!(!PgDialect.is_equatable(&s_ty("unknown_scalar")));
    assert!(!PgDialect.is_orderable(&s_ty("unknown_scalar")));

    assert_eq!(PgDialect.avg_return_type(&s_ty("int")), Some(s_ty("float8")));
    assert_eq!(PgDialect.avg_return_type(&s_ty("float8")), Some(s_ty("float8")));
    assert_eq!(PgDialect.avg_return_type(&s_ty("numeric")), Some(s_ty("numeric")));
    assert_eq!(PgDialect.avg_return_type(&s_ty("text")), None);
    assert_eq!(PgDialect.avg_return_type(&s_ty("bool")), None);

    let fns = PgDialect.scalar_fn_names();
    let uniq_fns: HashSet<&str> = fns.iter().copied().collect();
    assert_eq!(uniq_fns.len(), fns.len());
    for f in &fns {
        assert!(PgDialect.scalar_fn_sig(f).is_some(), "missing sig for `{f}`");
    }
    assert!(PgDialect.scalar_fn_sig("does_not_exist").is_none());
}

#[test]
fn can_cast_matrix_matches_declared_rules() {
    for s in PgDialect.scalar_types() {
        assert!(PgDialect.can_cast(&s_ty(s), &s_ty(s)), "{s} -> {s}");
        assert!(PgDialect.can_cast(&s_ty(s), &s_ty("text")), "{s} -> text");
        assert!(PgDialect.can_cast(&s_ty("text"), &s_ty(s)), "text -> {s}");
        assert!(!PgDialect.can_cast(&s_ty(s), &s_ty("bogus")));
        assert!(!PgDialect.can_cast(&s_ty("bogus"), &s_ty(s)));
    }
    assert!(!PgDialect.can_cast(&s_ty("bogus"), &s_ty("bogus")));

    for a in ["int", "float8", "numeric"] {
        for b in ["int", "float8", "numeric"] {
            assert!(PgDialect.can_cast(&s_ty(a), &s_ty(b)), "{a} -> {b}");
        }
    }

    for (a, b) in [
        ("date", "timestamp"),
        ("date", "timestamptz"),
        ("timestamp", "date"),
        ("timestamp", "timestamptz"),
        ("timestamp", "time"),
        ("timestamptz", "date"),
        ("timestamptz", "timestamp"),
        ("timestamptz", "time"),
        ("time", "interval"),
        ("interval", "time"),
        ("json", "jsonb"),
        ("jsonb", "json"),
    ] {
        assert!(PgDialect.can_cast(&s_ty(a), &s_ty(b)), "{a} -> {b}");
    }

    for (a, b) in [
        ("bool", "int"),
        ("int", "bool"),
        ("bool", "float8"),
        ("bool", "numeric"),
        ("date", "time"),
        ("time", "date"),
        ("date", "interval"),
        ("interval", "date"),
        ("uuid", "bytea"),
        ("bytea", "uuid"),
        ("inet", "bytea"),
        ("int", "uuid"),
        ("int", "date"),
        ("jsonb", "int"),
    ] {
        assert!(!PgDialect.can_cast(&s_ty(a), &s_ty(b)), "{a} -> {b}");
    }
}

#[test]
fn eval_cast_identity_text_numeric_json_and_errors() {
    let samples = vec![
        ("bool", PgScalar::Bool(true)),
        ("int", PgScalar::Int(-42)),
        ("float8", PgScalar::Float8(1.5)),
        ("numeric", PgScalar::Numeric("12.34".into())),
        ("text", PgScalar::Text("hi".into())),
        ("bytea", PgScalar::Bytea(b"ok".to_vec())),
        ("uuid", PgScalar::Uuid("550e8400-e29b-41d4-a716-446655440000".into())),
        ("timestamp", PgScalar::Timestamp("2026-01-01 00:00:00".into())),
        ("timestamptz", PgScalar::Timestamptz("2026-01-01 00:00:00+00".into())),
        ("date", PgScalar::Date("2026-01-01".into())),
        ("time", PgScalar::Time("12:34:56".into())),
        ("interval", PgScalar::Interval("1 day".into())),
        ("json", PgScalar::Json("{\"a\":1}".into())),
        ("jsonb", PgScalar::Jsonb("{\"b\":2}".into())),
        ("inet", PgScalar::Inet("10.0.0.1".into())),
    ];
    for (name, val) in &samples {
        assert_eq!(PgRuntime.eval_cast(val, &s_ty(name)).unwrap(), *val);
        assert!(matches!(
            PgRuntime.eval_cast(val, &s_ty("text")).unwrap(),
            PgScalar::Text(_)
        ));
    }

    let opaque = PgScalar::Opaque {
        ty: "cidr".into(),
        value: "10.0.0.0/8".into(),
    };
    assert_eq!(PgRuntime.eval_cast(&opaque, &s_ty("cidr")).unwrap(), opaque);
    assert_eq!(
        PgRuntime.eval_cast(&opaque, &s_ty("text")).unwrap(),
        PgScalar::Text("10.0.0.0/8".into())
    );
    assert!(PgRuntime.eval_cast(&opaque, &s_ty("inet")).is_err());

    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Text("  123  ".into()), &s_ty("int"))
            .unwrap(),
        PgScalar::Int(123)
    );
    assert!(PgRuntime
        .eval_cast(&PgScalar::Text("nope".into()), &s_ty("int"))
        .is_err());

    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Text(" 3.25 ".into()), &s_ty("float8"))
            .unwrap(),
        PgScalar::Float8(3.25)
    );
    assert!(PgRuntime
        .eval_cast(&PgScalar::Text("nope".into()), &s_ty("float8"))
        .is_err());

    for (raw, expected) in [
        ("true", true),
        ("t", true),
        ("1", true),
        (" false ", false),
        ("f", false),
        ("0", false),
    ] {
        assert_eq!(
            PgRuntime
                .eval_cast(&PgScalar::Text(raw.into()), &s_ty("bool"))
                .unwrap(),
            PgScalar::Bool(expected)
        );
    }
    assert!(PgRuntime
        .eval_cast(&PgScalar::Text("maybe".into()), &s_ty("bool"))
        .is_err());

    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Json("[1]".into()), &s_ty("jsonb"))
            .unwrap(),
        PgScalar::Jsonb("[1]".into())
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Jsonb("[1]".into()), &s_ty("json"))
            .unwrap(),
        PgScalar::Json("[1]".into())
    );
    assert_eq!(
        PgRuntime.eval_cast(&PgScalar::Int(7), &s_ty("numeric")).unwrap(),
        PgScalar::Numeric("7".into())
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Float8(2.5), &s_ty("numeric"))
            .unwrap(),
        PgScalar::Numeric("2.5".into())
    );
    assert_eq!(
        PgRuntime.eval_cast(&PgScalar::Int(7), &s_ty("float8")).unwrap(),
        PgScalar::Float8(7.0)
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Numeric("4.5".into()), &s_ty("float8"))
            .unwrap(),
        PgScalar::Float8(4.5)
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Numeric("99".into()), &s_ty("int"))
            .unwrap(),
        PgScalar::Int(99)
    );
    assert_eq!(
        PgRuntime.eval_cast(&PgScalar::Float8(5.0), &s_ty("int")).unwrap(),
        PgScalar::Int(5)
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Text("abc".into()), &s_ty("bytea"))
            .unwrap(),
        PgScalar::Bytea(b"abc".to_vec())
    );
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Bytea(vec![0xff, 0xfe]), &s_ty("text"))
            .unwrap(),
        PgScalar::Text("\\xfffe".into())
    );
    assert!(PgRuntime
        .eval_cast(&PgScalar::Bool(true), &s_ty("uuid"))
        .is_err());
}

#[test]
fn runtime_literals_arithmetic_and_comparisons() {
    assert_eq!(PgRuntime.from_literal(&Literal::Bool(false)).unwrap(), PgScalar::Bool(false));
    assert_eq!(PgRuntime.from_literal(&Literal::Int(9)).unwrap(), PgScalar::Int(9));
    assert_eq!(PgRuntime.from_literal(&Literal::Float(1.5)).unwrap(), PgScalar::Float8(1.5));
    assert_eq!(
        PgRuntime.from_literal(&Literal::String("s".into())).unwrap(),
        PgScalar::Text("s".into())
    );
    assert!(PgRuntime.from_literal(&Literal::Unknown).is_err());
    assert!(PgRuntime.from_literal(&Literal::Unit).is_err());

    assert_eq!(PgRuntime.as_bool(&PgScalar::Bool(true)), Some(true));
    assert_eq!(PgRuntime.as_bool(&PgScalar::Int(1)), None);
    assert_eq!(PgRuntime.as_int(&PgScalar::Int(4)), Some(4));
    assert_eq!(PgRuntime.as_int(&PgScalar::Bool(true)), None);

    assert_eq!(PgRuntime.eval_unop(UnOp::Neg, &PgScalar::Int(5)).unwrap(), PgScalar::Int(-5));
    assert!(PgRuntime.eval_unop(UnOp::Neg, &PgScalar::Int(i64::MIN)).is_err());
    assert_eq!(
        PgRuntime.eval_unop(UnOp::Neg, &PgScalar::Float8(2.5)).unwrap(),
        PgScalar::Float8(-2.5)
    );
    assert!(PgRuntime.eval_unop(UnOp::Not, &PgScalar::Bool(true)).is_err());

    assert_eq!(
        PgRuntime.eval_binop(BinOp::Add, &PgScalar::Int(3), &PgScalar::Int(4)).unwrap(),
        PgScalar::Int(7)
    );
    assert_eq!(
        PgRuntime.eval_binop(BinOp::Sub, &PgScalar::Int(3), &PgScalar::Int(4)).unwrap(),
        PgScalar::Int(-1)
    );
    assert_eq!(
        PgRuntime.eval_binop(BinOp::Mul, &PgScalar::Int(3), &PgScalar::Int(4)).unwrap(),
        PgScalar::Int(12)
    );
    assert_eq!(
        PgRuntime.eval_binop(BinOp::Div, &PgScalar::Int(7), &PgScalar::Int(2)).unwrap(),
        PgScalar::Int(3)
    );
    assert_eq!(
        PgRuntime.eval_binop(BinOp::Mod, &PgScalar::Int(7), &PgScalar::Int(2)).unwrap(),
        PgScalar::Int(1)
    );
    for (op, a, b) in [
        (BinOp::Add, i64::MAX, 1),
        (BinOp::Sub, i64::MIN, 1),
        (BinOp::Mul, i64::MAX, 2),
        (BinOp::Div, i64::MIN, -1),
        (BinOp::Mod, i64::MIN, -1),
        (BinOp::Div, 1, 0),
        (BinOp::Mod, 1, 0),
    ] {
        assert!(
            PgRuntime.eval_binop(op, &PgScalar::Int(a), &PgScalar::Int(b)).is_err(),
            "{a} {op} {b}"
        );
    }
    assert!(PgRuntime
        .eval_binop(BinOp::Div, &PgScalar::Float8(1.0), &PgScalar::Float8(0.0))
        .is_err());
    assert!(PgRuntime
        .eval_binop(BinOp::Mod, &PgScalar::Float8(1.0), &PgScalar::Float8(0.0))
        .is_err());
    assert!(PgRuntime
        .eval_binop(BinOp::Eq, &PgScalar::Int(1), &PgScalar::Int(1))
        .is_err());

    assert_eq!(
        PgRuntime.cmp_scalar(&PgScalar::Bool(false), &PgScalar::Bool(true)).unwrap(),
        Ordering::Less
    );
    assert_eq!(
        PgRuntime.cmp_scalar(&PgScalar::Bytea(vec![1]), &PgScalar::Bytea(vec![2])).unwrap(),
        Ordering::Less
    );
    assert_eq!(
        PgRuntime
            .cmp_scalar(&PgScalar::Date("2025-01-01".into()), &PgScalar::Date("2026-01-01".into()))
            .unwrap(),
        Ordering::Less
    );
    assert!(PgRuntime
        .cmp_scalar(&PgScalar::Float8(f64::NAN), &PgScalar::Float8(1.0))
        .is_err());
    assert!(PgRuntime
        .cmp_scalar(&PgScalar::Int(1), &PgScalar::Text("1".into()))
        .is_err());
}

#[test]
fn bug_can_cast_and_eval_cast_agree_on_temporal_pairs() {
    let cases = [
        (PgScalar::Date("2026-01-02".into()), "date", "timestamp"),
        (PgScalar::Date("2026-01-02".into()), "date", "timestamptz"),
        (PgScalar::Timestamp("2026-01-02 03:04:05".into()), "timestamp", "date"),
        (PgScalar::Timestamp("2026-01-02 03:04:05".into()), "timestamp", "timestamptz"),
        (PgScalar::Timestamp("2026-01-02 03:04:05".into()), "timestamp", "time"),
        (PgScalar::Timestamptz("2026-01-02 03:04:05+00".into()), "timestamptz", "date"),
        (PgScalar::Timestamptz("2026-01-02 03:04:05+00".into()), "timestamptz", "timestamp"),
        (PgScalar::Timestamptz("2026-01-02 03:04:05+00".into()), "timestamptz", "time"),
        (PgScalar::Time("03:04:05".into()), "time", "interval"),
        (PgScalar::Interval("03:04:05".into()), "interval", "time"),
    ];
    for (val, from, to) in cases {
        assert!(PgDialect.can_cast(&s_ty(from), &s_ty(to)));
        assert!(
            PgRuntime.eval_cast(&val, &s_ty(to)).is_ok(),
            "can_cast({from}, {to}) is true but eval_cast failed"
        );
    }
}

#[test]
fn bug_can_cast_and_eval_cast_agree_on_bool_int() {
    assert!(!PgDialect.can_cast(&s_ty("bool"), &s_ty("int")));
    assert!(!PgDialect.can_cast(&s_ty("int"), &s_ty("bool")));
    assert!(PgRuntime.eval_cast(&PgScalar::Bool(true), &s_ty("int")).is_err());
    assert!(PgRuntime.eval_cast(&PgScalar::Int(1), &s_ty("bool")).is_err());
}

#[test]
fn bug_eval_cast_decimal_numeric_to_int() {
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Numeric("1.00".into()), &s_ty("int"))
            .unwrap(),
        PgScalar::Int(1)
    );
}

#[test]
fn bug_eval_cast_float8_non_finite_to_int_rejected() {
    assert!(PgRuntime
        .eval_cast(&PgScalar::Float8(f64::NAN), &s_ty("int"))
        .is_err());
    assert!(PgRuntime
        .eval_cast(&PgScalar::Float8(f64::INFINITY), &s_ty("int"))
        .is_err());
    assert!(PgRuntime
        .eval_cast(&PgScalar::Float8(f64::NEG_INFINITY), &s_ty("int"))
        .is_err());
}

#[test]
fn bug_eval_cast_text_hex_to_bytea_matches_postgres() {
    assert_eq!(
        PgRuntime
            .eval_cast(&PgScalar::Text("\\xdeadbeef".into()), &s_ty("bytea"))
            .unwrap(),
        PgScalar::Bytea(vec![0xde, 0xad, 0xbe, 0xef])
    );
}

#[test]
fn bug_dialect_and_runtime_agree_on_orderable_scalars() {
    for (name, a, b) in [
        ("numeric", PgScalar::Numeric("2".into()), PgScalar::Numeric("10".into())),
        ("interval", PgScalar::Interval("1 day".into()), PgScalar::Interval("2 days".into())),
        ("jsonb", PgScalar::Jsonb("1".into()), PgScalar::Jsonb("2".into())),
        ("inet", PgScalar::Inet("10.0.0.1".into()), PgScalar::Inet("10.0.0.2".into())),
    ] {
        assert!(PgDialect.is_orderable(&s_ty(name)));
        assert!(
            PgRuntime.cmp_scalar(&a, &b).is_ok(),
            "cmp_scalar failed for orderable type `{name}`"
        );
    }
}

#[test]
fn bug_dialect_and_runtime_agree_on_numeric_arithmetic() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY);",
        "query q(a: numeric, b: numeric) { let c = a + b; let d = -c; schema::t.map(\\r -> { id: r.id, s: d }) }",
    );
    let interp = Interpreter::new(&module, &PgRuntime);
    let res = interp.eval_query(
        "q",
        vec![
            Value::Scalar(PgScalar::Numeric("1.25".into())),
            Value::Scalar(PgScalar::Numeric("2.50".into())),
        ],
    );
    assert!(res.is_ok(), "compiled numeric script arithmetic failed: {res:?}");
}

// ============================================================================
// bytea hex decoding & decode_query_args_json / decode_mod_args_json
// ============================================================================

#[test]
fn bytea_decoding_edge_cases() {
    let m = empty_module();
    let ty = Type::scalar("bytea");

    assert_eq!(decode_value(&m, &ty, &json!("\\x")).unwrap(), Value::Scalar(PgScalar::Bytea(vec![])));
    assert_eq!(decode_value(&m, &ty, &json!("\\X")).unwrap(), Value::Scalar(PgScalar::Bytea(vec![])));
    assert_eq!(
        decode_value(&m, &ty, &json!("\\X0a0Bff00")).unwrap(),
        Value::Scalar(PgScalar::Bytea(vec![0x0a, 0x0b, 0xff, 0x00]))
    );

    let all_bytes: Vec<u8> = (0u8..=255).collect();
    let mut lower_hex = String::from("\\x");
    let mut upper_hex = String::from("\\X");
    for b in &all_bytes {
        lower_hex.push_str(&format!("{b:02x}"));
        upper_hex.push_str(&format!("{b:02X}"));
    }
    assert_eq!(
        decode_value(&m, &ty, &json!(lower_hex)).unwrap(),
        Value::Scalar(PgScalar::Bytea(all_bytes.clone()))
    );
    assert_eq!(
        decode_value(&m, &ty, &json!(upper_hex)).unwrap(),
        Value::Scalar(PgScalar::Bytea(all_bytes))
    );

    // Non-\x strings decode as raw UTF-8 bytes.
    assert_eq!(decode_value(&m, &ty, &json!("")).unwrap(), Value::Scalar(PgScalar::Bytea(vec![])));
    assert_eq!(decode_value(&m, &ty, &json!("\\")).unwrap(), Value::Scalar(PgScalar::Bytea(b"\\".to_vec())));
    assert_eq!(
        decode_value(&m, &ty, &json!("0xdead")).unwrap(),
        Value::Scalar(PgScalar::Bytea(b"0xdead".to_vec()))
    );

    // JSON byte arrays.
    assert_eq!(decode_value(&m, &ty, &json!([])).unwrap(), Value::Scalar(PgScalar::Bytea(vec![])));
    assert_eq!(
        decode_value(&m, &ty, &json!([0, 127, 128, 255])).unwrap(),
        Value::Scalar(PgScalar::Bytea(vec![0, 127, 128, 255]))
    );

    for bad in [
        json!("\\x0"),
        json!("\\xabc"),
        json!("\\xz0"),
        json!("\\x0z"),
        json!("\\x0g"),
        json!("\\x 0"),
        json!("\\x+1"),
        json!("\\x-1"),
        json!("\\xé"),
        json!([-1]),
        json!([256]),
        json!([1.5]),
        json!(["a"]),
        json!([null]),
        json!(123),
        json!(true),
        json!({}),
    ] {
        assert!(decode_value(&m, &ty, &bad).is_err(), "expected error for {bad}");
    }
}

#[test]
fn decode_args_json_errors_generics_and_scalars() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY, n TEXT NOT NULL);",
        r#"
struct Boxed<T> { val: T, opt: Maybe<T> }
enum Choice<A, B> { Empty, One(A), Two(A, B), Named { first: A, second: Maybe<B> } }

query q_all(
    b: bool,
    i: int,
    f: float8,
    num: numeric,
    s: text,
    u: uuid,
    ts: timestamp,
    tstz: timestamptz,
    d: date,
    tm: time,
    iv: interval,
    ip: inet,
    js: json,
    jsb: jsonb,
    bx: Boxed<int>,
    ch: Choice<text, bool>,
) {
    schema::t.map(\r -> { id: r.id })
}

modify m_two(a: int, b: Maybe<text>) {
    schema::t.filter(\r -> r.id == a).update(\r -> r { n: b ?? "d" })
}
"#,
    );
    let q = &module.queries[0];
    let m = &module.modifications[0];

    // Non-array JSON and wrong arity for query and modify.
    for bad in [json!({}), json!(1), json!("x"), json!(null)] {
        assert!(decode_query_args_json(&module, q, &bad).is_err());
        assert!(decode_mod_args_json(&module, m, &bad).is_err());
    }
    let q_arity = decode_query_args_json(&module, q, &json!([true])).unwrap_err();
    assert!(q_arity.contains("query `q_all` expects 16"), "{q_arity}");
    let m_arity = decode_mod_args_json(&module, m, &json!([1, "a", 3])).unwrap_err();
    assert!(m_arity.contains("modify `m_two` expects 2"), "{m_arity}");

    // Valid full decode including numeric as number, float8 from int, and extra struct field.
    let vals = decode_query_args_json(
        &module,
        q,
        &json!([
            true,
            i64::MIN,
            42,
            19.95,
            "hi",
            "550e8400-e29b-41d4-a716-446655440000",
            "2026-01-01 00:00:00",
            "2026-01-01 00:00:00Z",
            "2026-01-01",
            "01:02:03",
            "2 hours",
            "127.0.0.1",
            {"k": 1},
            [1, 2],
            {"val": 7, "ignored_extra": true},
            {"Named": {"first": "ok"}}
        ]),
    )
    .unwrap();
    assert_eq!(vals[1], Value::Scalar(PgScalar::Int(i64::MIN)));
    assert_eq!(vals[2], Value::Scalar(PgScalar::Float8(42.0)));
    assert_eq!(vals[3], Value::Scalar(PgScalar::Numeric("19.95".into())));

    // Scalar mismatch errors.
    for (ty_name, bad) in [
        ("bool", json!("true")),
        ("int", json!(1.5)),
        ("int", json!(1.0)),
        ("int", json!("1")),
        ("int", json!(u64::MAX)),
        ("float8", json!("1.5")),
        ("text", json!(1)),
        ("uuid", json!(1)),
        ("timestamp", json!(1)),
        ("timestamptz", json!(1)),
        ("date", json!(1)),
        ("time", json!(1)),
        ("interval", json!(1)),
        ("inet", json!(1)),
    ] {
        assert!(
            decode_value(&module, &Type::scalar(ty_name), &bad).is_err(),
            "{ty_name} rejected {bad}"
        );
    }

    // Opaque scalar decoding.
    assert_eq!(
        decode_value(&module, &Type::scalar("xml"), &json!("<a/>")).unwrap(),
        Value::Scalar(PgScalar::Opaque {
            ty: "xml".into(),
            value: "<a/>".into(),
        })
    );
    assert_eq!(
        decode_value(&module, &Type::scalar("oid"), &json!(42)).unwrap(),
        Value::Scalar(PgScalar::Opaque {
            ty: "oid".into(),
            value: "42".into(),
        })
    );

    // Tuple, list, struct, enum error branches.
    let tup = Type::Tuple(vec![Type::int(), Type::bool()]);
    assert!(decode_value(&module, &tup, &json!("not-arr")).is_err());
    assert!(decode_value(&module, &tup, &json!([1])).is_err());
    assert!(decode_value(&module, &tup, &json!([1, true, 3])).is_err());

    let list_int = Type::List(Box::new(Type::int()));
    assert!(decode_value(&module, &list_int, &json!({})).is_err());
    assert!(decode_value(&module, &list_int, &json!([1, null])).is_err());
    let list_maybe = Type::List(Box::new(Type::maybe(Type::int())));
    assert_eq!(
        decode_value(&module, &list_maybe, &json!([1, null])).unwrap(),
        Value::List(vec![Value::Scalar(PgScalar::Int(1)), Value::Unknown])
    );

    let bx_ty = &q.named_params[14].1;
    assert!(decode_value(&module, bx_ty, &json!([])).is_err());
    assert!(decode_value(&module, bx_ty, &json!({})).is_err());

    let ch_ty = &q.named_params[15].1;
    for bad in [
        json!("Nope"),
        json!("One"),
        json!("Named"),
        json!({}),
        json!({"Empty": null, "One": "a"}),
        json!({"Nope": 1}),
        json!({"One": ["a"]}),
        json!({"Two": "not-arr"}),
        json!({"Two": ["only-one"]}),
        json!({"Named": []}),
        json!({"Named": {}}),
    ] {
        assert!(decode_value(&module, ch_ty, &bad).is_err(), "enum rejected {bad}");
    }

    // Missing struct/enum defs and non-RPC types.
    assert!(decode_value(
        &module,
        &Type::Struct {
            id: StructId(999),
            name: "Missing".into(),
            args: vec![],
        },
        &json!({})
    )
    .is_err());
    assert!(decode_value(
        &module,
        &Type::Enum {
            id: EnumId(999),
            name: "Missing".into(),
            args: vec![],
        },
        &json!("A")
    )
    .is_err());
    assert!(decode_value(&module, &Type::Record(RecordType::new(BTreeMap::new())), &json!({})).is_err());
}

#[test]
fn bug_decode_value_unit_accepts_json_null() {
    let m = empty_module();
    assert_eq!(decode_value(&m, &Type::Unit, &json!(null)).unwrap(), Value::Unit);
    assert!(decode_value(&m, &Type::Unit, &json!(123)).is_err());
}

#[test]
fn bug_decode_value_numeric_rejects_bool_object_array() {
    let m = empty_module();
    let ty = Type::scalar("numeric");
    assert!(decode_value(&m, &ty, &json!(true)).is_err());
    assert!(decode_value(&m, &ty, &json!({})).is_err());
    assert!(decode_value(&m, &ty, &json!([])).is_err());
}

#[test]
fn bug_decode_value_enum_unit_variant_rejects_payload() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY);",
        "enum E { All, One(int) } query q(e: E) { schema::t.map(\\r -> { id: r.id }) }",
    );
    let q = &module.queries[0];
    assert!(decode_query_args_json(&module, q, &json!([{"All": 123}])).is_err());
}

// ============================================================================
// SQL lowering
// ============================================================================

#[test]
fn sql_quote_ident_and_string_escaping() {
    assert_eq!(sql::quote_ident("users"), "\"users\"");
    assert_eq!(sql::quote_ident("a\"b"), "\"a\"\"b\"");
    assert_eq!(sql::quote_ident("select"), "\"select\"");
    assert_eq!(sql::quote_ident("User Id"), "\"User Id\"");

    let ddl = r#"
CREATE TABLE "order" (
    "id" INT PRIMARY KEY,
    "select" TEXT NOT NULL
);
"#;
    let src = r#"
query q() {
    schema::order
        .filter(\r -> r.select == "it's a ''test'' \\ line")
        .map(\r -> { id: r.id, val: r.select })
}
"#;
    let (_cat, module) = compile_ok(ddl, src);
    let lowered = lower_query_ok(&module, "q", vec![]);
    assert!(lowered.sql.contains("\"order\""), "{}", lowered.sql);
    assert!(lowered.sql.contains("\"select\""), "{}", lowered.sql);
    assert!(
        lowered.sql.contains("'it''s a ''''test'''' \\ line'"),
        "{}",
        lowered.sql
    );
}

#[test]
fn sql_in_param_types_casts_and_errors() {
    let ddl = r#"
CREATE TABLE t (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    uid UUID NOT NULL,
    raw BYTEA NOT NULL,
    ip INET NOT NULL,
    opt_i INT
);
"#;
    let src = r#"
query q(
    names: List<text>,
    uids: List<uuid>,
    raws: List<bytea>,
    ips: List<inet>,
    opts: List<Maybe<int>>,
) {
    schema::t
        .filter(\r -> r.name in names && r.uid in uids && r.raw in raws && r.ip in ips && r.opt_i in opts)
        .map(\r -> { id: r.id })
}

query q_params(
    b: bool,
    i: int,
    f: float8,
    s: text,
    raw: bytea,
    mi: Maybe<int>,
    u: uuid,
    num: numeric,
) {
    schema::t.map(\r -> {
        id: r.id,
        b: b,
        i: i,
        f: f,
        s: s,
        raw: raw,
        mi: mi,
        u: u,
        num: num,
    })
}
"#;
    let (_cat, module) = compile_ok(ddl, src);
    let non_empty = lower_query_ok(
        &module,
        "q",
        vec![
            Value::List(vec![Value::Scalar(PgScalar::Text("a".into()))]),
            Value::List(vec![Value::Scalar(PgScalar::Uuid(
                "550e8400-e29b-41d4-a716-446655440000".into(),
            ))]),
            Value::List(vec![Value::Scalar(PgScalar::Bytea(vec![1]))]),
            Value::List(vec![Value::Scalar(PgScalar::Inet("10.0.0.1".into()))]),
            Value::List(vec![Value::Unknown]),
        ],
    );
    assert!(
        non_empty.sql.contains("CAST((\"_r"),
        "expected CAST(... AS TEXT) for text IN: {}",
        non_empty.sql
    );
    assert!(non_empty.sql.contains("ANY(CAST($1 AS TEXT[]))"), "{}", non_empty.sql);
    assert!(non_empty.sql.contains("ANY(CAST($2 AS UUID[]))"), "{}", non_empty.sql);
    assert!(non_empty.sql.contains("ANY(CAST($3 AS BYTEA[]))"), "{}", non_empty.sql);
    assert!(non_empty.sql.contains("ANY(CAST($4 AS INET[]))"), "{}", non_empty.sql);
    assert!(non_empty.sql.contains("ANY(CAST($5 AS BIGINT[]))"), "{}", non_empty.sql);
    assert_eq!(
        non_empty.param_bindings,
        (0..5).map(ParamBinding::Whole).collect::<Vec<_>>()
    );

    let all_empty = lower_query_ok(
        &module,
        "q",
        vec![
            Value::List(vec![]),
            Value::List(vec![]),
            Value::List(vec![]),
            Value::List(vec![]),
            Value::List(vec![]),
        ],
    );
    assert!(all_empty.param_bindings.is_empty());
    assert_eq!(all_empty.sql.matches("FALSE").count(), 5, "{}", all_empty.sql);

    // Explicit casts emitted for Maybe<T> and all non-text scalars; non-null text stays bare.
    let p_sql = lower_query_ok(
        &module,
        "q_params",
        vec![
            Value::Scalar(PgScalar::Bool(true)),
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Float8(1.0)),
            Value::Scalar(PgScalar::Text("x".into())),
            Value::Scalar(PgScalar::Bytea(vec![])),
            Value::Unknown,
            Value::Scalar(PgScalar::Uuid("550e8400-e29b-41d4-a716-446655440000".into())),
            Value::Scalar(PgScalar::Numeric("1.0".into())),
        ],
    )
    .sql;
    assert!(p_sql.contains("CAST($1 AS BOOLEAN) AS \"b\""), "{p_sql}");
    assert!(p_sql.contains("CAST($2 AS DOUBLE PRECISION) AS \"f\""), "{p_sql}");
    assert!(p_sql.contains("CAST($3 AS BIGINT) AS \"i\""), "{p_sql}");
    assert!(p_sql.contains("CAST($4 AS BIGINT) AS \"mi\""), "{p_sql}");
    assert!(p_sql.contains("CAST($5 AS NUMERIC) AS \"num\""), "{p_sql}");
    assert!(p_sql.contains("CAST($6 AS BYTEA) AS \"raw\""), "{p_sql}");
    assert!(p_sql.contains(", $7 AS \"s\""), "{p_sql}");
    assert!(!p_sql.contains("CAST($7 AS"), "{p_sql}");
    assert!(p_sql.contains("CAST($8 AS UUID) AS \"u\""), "{p_sql}");

    // Manual RelGraph error cases for InParam / InList / BinOp::In / unbound row / WindowCall.
    let rec = Type::Record(RecordType::new(BTreeMap::from([("id".into(), Type::int())])));
    let scan = RelNode {
        id: RelId(0),
        kind: RelNodeKind::Scan { table: "t".into() },
        row_type: rec.clone(),
    };
    let make_filter = |pred: ScalarIr| RelGraph {
        nodes: vec![
            scan.clone(),
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(1),
                    pred,
                },
                row_type: rec.clone(),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let col_id = ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(1),
            field: "id".into(),
        },
        ty: Type::int(),
    };
    let in_param_g = make_filter(ScalarIr {
        kind: ScalarIrKind::InParam {
            expr: Box::new(col_id.clone()),
            param: 0,
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&in_param_g, &[]).is_err());
    assert!(sql::lower(&in_param_g, &[ParamShape::Scalar]).is_err());

    let in_list_empty = make_filter(ScalarIr {
        kind: ScalarIrKind::InList {
            expr: Box::new(col_id.clone()),
            items: vec![],
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&in_list_empty, &[]).unwrap().sql.contains("WHERE FALSE"));

    let in_list_nonempty = make_filter(ScalarIr {
        kind: ScalarIrKind::InList {
            expr: Box::new(col_id.clone()),
            items: vec![
                ScalarIr { kind: ScalarIrKind::Literal(Literal::Int(1)), ty: Type::int() },
                ScalarIr { kind: ScalarIrKind::Literal(Literal::Int(2)), ty: Type::int() },
            ],
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&in_list_nonempty, &[])
        .unwrap()
        .sql
        .contains("IN (1, 2)"));

    let bad_bin_in = make_filter(ScalarIr {
        kind: ScalarIrKind::Binary {
            op: BinOp::In,
            left: Box::new(col_id.clone()),
            right: Box::new(col_id),
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&bad_bin_in, &[]).is_err());

    let unbound = make_filter(ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(99),
            field: "id".into(),
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&unbound, &[]).is_err());

    let bad_win = make_filter(ScalarIr {
        kind: ScalarIrKind::WindowCall {
            kind: WindowFnKind::RowNumber,
            args: vec![],
        },
        ty: Type::bool(),
    });
    assert!(sql::lower(&bad_win, &[]).is_err());

    let bad_filter_join = RelGraph {
        nodes: vec![
            scan.clone(),
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Filter,
                    left: RelId(0),
                    right: RelId(0),
                    left_row: RowId(1),
                    right_row: RowId(2),
                    pred: None,
                    proj: None,
                    merged_keys: vec![],
                },
                row_type: rec,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    assert!(sql::lower(&bad_filter_join, &[]).is_err());
}

#[test]
fn sql_nulls_ordering_all_four_combinations() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (a INT, b INT, c INT, d INT);",
        r#"
query q() {
    schema::t
        .sort(:a asc unknowns_first, :b asc unknowns_last, :c desc unknowns_first, :d desc unknowns_last)
        .map(\r -> { a: r.a })
}
"#,
    );
    let s = lower_query_ok(&module, "q", vec![]).sql;
    assert!(s.contains("\"a\" ASC NULLS FIRST"), "{s}");
    assert!(s.contains("\"b\" ASC NULLS LAST"), "{s}");
    assert!(s.contains("\"c\" DESC NULLS FIRST"), "{s}");
    assert!(s.contains("\"d\" DESC NULLS LAST"), "{s}");
}

#[test]
fn sql_ctes_plain_scan_nested_and_single_param_binding() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT NOT NULL);",
        r#"
query plain_scan_twice() {
    schema::t.union(schema::t).map(\r -> { id: r.id })
}

query nested_cte(min_v: int) {
    let a = schema::t.filter(\r -> r.v > min_v).map(\r -> { id: r.id });
    let b = a.union(a);
    b.union(b)
}
"#,
    );
    let plain = lower_query_ok(&module, "plain_scan_twice", vec![]);
    assert!(!plain.sql.starts_with("WITH "), "{}", plain.sql);

    let nested = lower_query_ok(&module, "nested_cte", vec![Value::Scalar(PgScalar::Int(5))]);
    assert!(nested.sql.starts_with("WITH "), "{}", nested.sql);
    assert_eq!(nested.sql.matches(" AS (").count(), 2, "{}", nested.sql);
    assert_eq!(nested.param_bindings, vec![ParamBinding::Whole(0)]);
}

#[test]
fn sql_window_functions_and_frames_extended() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE s (id INT PRIMARY KEY, g1 TEXT NOT NULL, g2 INT NOT NULL, x INT NOT NULL);",
        r#"
query w() {
    schema::s
        .window(partition(:g1, :g2), sort(:x asc unknowns_first), rows(@-1..=@+2), \r -> r {
            rk: rank(),
            dr: dense_rank(),
            nt: ntile(4),
            pr: percent_rank(),
            cd: cume_dist(),
            ld: lead(r.x, 1, 0),
            fv: first_value(r.x),
            lv: last_value(r.x),
            nv: nth_value(r.x, 2),
            cnt: count(r.x),
            av: avg(r.x),
            mn: min(r.x),
            mx: max(r.x),
        })
        .window(sort(:x desc), range(@..=), \r -> {
            id: r.id,
            rk: r.rk,
            dr: r.dr,
            nt: r.nt,
            pr: r.pr,
            cd: r.cd,
            ld: r.ld,
            fv: r.fv,
            lv: r.lv,
            nv: r.nv,
            cnt: r.cnt,
            av: r.av,
            mn: r.mn,
            mx: r.mx,
            tail_sum: sum(r.x),
        })
}
"#,
    );
    let s = lower_query_ok(&module, "w", vec![]).sql;
    for needle in [
        "PARTITION BY",
        "ASC NULLS FIRST ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING",
        "RANK() OVER",
        "DENSE_RANK() OVER",
        "NTILE(4) OVER",
        "PERCENT_RANK() OVER",
        "CUME_DIST() OVER",
        "LEAD(",
        "FIRST_VALUE(",
        "LAST_VALUE(",
        "NTH_VALUE(",
        "RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
    ] {
        assert!(s.contains(needle), "missing `{needle}` in:\n{s}");
    }
}

#[test]
fn sql_row_locking_all_six_combinations_and_single_row() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE jobs (id INT PRIMARY KEY);",
        r#"
query u_w() { schema::jobs.map(\j -> { id: j.id }).lock_for_update() }
query u_n() { schema::jobs.map(\j -> { id: j.id }).lock_for_update(nowait) }
query u_s() { schema::jobs.map(\j -> { id: j.id }).lock_for_update(skip_locked) }
query s_w() { schema::jobs.map(\j -> { id: j.id }).lock_for_share() }
query s_n() { schema::jobs.map(\j -> { id: j.id }).lock_for_share(nowait) }
query s_s() { schema::jobs.map(\j -> { id: j.id }).lock_for_share(skip_locked) }
query one_u(id: int) -> One<{ id: int }> {
    schema::jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).one().lock_for_update(nowait)
}
"#,
    );
    for (name, suffix) in [
        ("u_w", " FOR UPDATE"),
        ("u_n", " FOR UPDATE NOWAIT"),
        ("u_s", " FOR UPDATE SKIP LOCKED"),
        ("s_w", " FOR SHARE"),
        ("s_n", " FOR SHARE NOWAIT"),
        ("s_s", " FOR SHARE SKIP LOCKED"),
    ] {
        let s = lower_query_ok(&module, name, vec![]).sql;
        assert!(s.ends_with(suffix), "{name}: expected suffix `{suffix}`, got: {s}");
    }

    let slots = lower_query_value_slots(&module, "one_u", vec![Value::Scalar(PgScalar::Int(1))]);
    assert_eq!(slots.len(), 1);
    assert!(slots[0].sql.ends_with(" FOR UPDATE NOWAIT"), "{}", slots[0].sql);
}

#[test]
fn sql_set_ops_joins_aggregates_and_host_calls() {
    let (_cat, module) = compile_ok(
        r#"
CREATE TABLE a (id INT PRIMARY KEY, k INT NOT NULL, label TEXT NOT NULL, opt INT);
CREATE TABLE b (id INT PRIMARY KEY, k INT NOT NULL, extra TEXT NOT NULL);
"#,
        r#"
query setops() {
    let x = schema::a.map(\r -> { id: r.id, k: r.k });
    let y = schema::b.map(\r -> { id: r.id, k: r.k });
    x.union_all(y).map(\r -> { id: r.id })
}

query setop_intersect() {
    let x = schema::a.map(\r -> { id: r.id, k: r.k });
    let y = schema::b.map(\r -> { id: r.id, k: r.k });
    x.intersect(y).map(\r -> { id: r.id })
}

query setop_except() {
    let x = schema::a.map(\r -> { id: r.id, k: r.k });
    let y = schema::b.map(\r -> { id: r.id, k: r.k });
    x.except(y).map(\r -> { id: r.id })
}

query joins() {
    schema::a
        .cross_join(schema::b, \(l, r) -> { lid: l.id, rid: r.id })
}

query count_semi() {
    schema::a
        .filter_join(schema::b, \(l, r) -> l.k == r.k)
        .exclude_join(schema::b, \(l, r) -> l.id == r.id)
        .aggregate(\r -> { n: count(), cd: count_distinct(r.k) })
}

query exprs(s: text, f: float8) {
    schema::a.map(\r -> {
        id: r.id,
        cd: current_date(),
        nw: now(),
        uu: gen_random_uuid(),
        lk: like(r.label, s),
        ilk: ilike(r.label, s),
        lo: lower(r.label),
        sub: substring(r.label, 1, 2),
        rep: replace(r.label, "a", "b"),
        ab: abs(-r.k),
        rd: round(f),
        cl: ceil(f),
        fl: floor(f),
        dt: date_trunc("day", now()),
        co: r.opt ?? 0,
        cond: if r.k > 0 { 1 } else { 0 },
    })
}
"#,
    );
    let ua = lower_query_ok(&module, "setops", vec![]).sql;
    assert!(ua.contains("UNION ALL"), "{ua}");
    assert!(!ua.contains("\"k\""), "UNION ALL should prune unreferenced `k`: {ua}");

    let inter = lower_query_ok(&module, "setop_intersect", vec![]).sql;
    assert!(inter.contains("INTERSECT"), "{inter}");
    assert!(inter.contains("\"k\""), "INTERSECT must keep all cols for dedup: {inter}");

    let exc = lower_query_ok(&module, "setop_except", vec![]).sql;
    assert!(exc.contains("EXCEPT"), "{exc}");
    assert!(exc.contains("\"k\""), "EXCEPT must keep all cols for dedup: {exc}");

    let cj = lower_query_ok(&module, "joins", vec![]).sql;
    assert!(cj.contains("CROSS JOIN"), "{cj}");
    assert!(!cj.contains(" ON "), "{cj}");

    let semi = lower_query_ok(&module, "count_semi", vec![]).sql;
    assert!(semi.contains("EXISTS (SELECT 1 FROM"), "{semi}");
    assert!(semi.contains("NOT EXISTS (SELECT 1 FROM"), "{semi}");
    assert!(semi.contains("COUNT(*)"), "{semi}");
    assert!(semi.contains("COUNT(DISTINCT "), "{semi}");

    let ex = lower_query_ok(
        &module,
        "exprs",
        vec![
            Value::Scalar(PgScalar::Text("%x%".into())),
            Value::Scalar(PgScalar::Float8(1.5)),
        ],
    )
    .sql;
    assert!(ex.contains("CURRENT_DATE AS"), "{ex}");
    assert!(!ex.contains("current_date("), "{ex}");
    assert!(ex.contains("now()"), "{ex}");
    assert!(ex.contains("gen_random_uuid()"), "{ex}");
    assert!(ex.contains(" LIKE "), "{ex}");
    assert!(ex.contains(" ILIKE "), "{ex}");
    assert!(ex.contains("COALESCE("), "{ex}");
    assert!(ex.contains("CASE WHEN "), "{ex}");
}

#[test]
fn sql_lower_mod_with_catalog_enum_casts_and_without_catalog() {
    let ddl = r#"
CREATE TYPE "TicketState" AS ENUM ('open', 'closed');
CREATE TABLE tickets (
    id BIGSERIAL PRIMARY KEY,
    code TEXT NOT NULL UNIQUE,
    state "TicketState" NOT NULL DEFAULT 'open',
    alt "TicketState"
);
CREATE TABLE staging (
    code TEXT NOT NULL,
    state TEXT NOT NULL
);
"#;
    let src = r#"
import schema::tickets;
import schema::staging;
struct NewTicket { code: text, state: text }

modify ins_one(code: text, st: text, alt: Maybe<text>) {
    tickets.insert({ code: code, state: st, alt: alt }).returning(\r -> { id: r.id, state: r.state })
}
modify ins_many(rows: List<NewTicket>) {
    tickets.insert(rows)
}
modify ins_rel() {
    tickets.insert(staging.map(\s -> { code: s.code, state: s.state })).on_conflict(:code)
}
modify upsert(code: text, st: text) {
    tickets
        .insert({ code: code, state: st })
        .on_conflict(:code, \(e, x) -> e { state: x.state, alt: unknown })
}
modify upd(st: text) {
    tickets
        .filter(\r -> r.state == "open")
        .update(\r -> r { state: st, alt: unknown })
        .returning(\r -> { state: r.state })
}
modify upd_from() {
    tickets.update_from_join(
        staging,
        \(t, s) -> t.code == s.code,
        \(t, s) -> t { state: s.state },
    )
}
"#;
    let (cat, module) = compile_ok(ddl, src);

    let ins = lower_mod_ok(
        &module,
        "ins_one",
        vec![
            Value::Scalar(PgScalar::Text("T1".into())),
            Value::Scalar(PgScalar::Text("open".into())),
            Value::Unknown,
        ],
        Some(&cat),
    )
    .unwrap();
    assert!(ins.sql.contains("CAST($2 AS \"TicketState\")"), "{}", ins.sql);
    assert!(
        ins.sql.contains("CAST(CAST($3 AS TEXT) AS \"TicketState\")"),
        "{}",
        ins.sql
    );
    assert!(
        ins.sql.contains("RETURNING \"tickets\".\"id\" AS \"id\", CAST(\"tickets\".\"state\" AS TEXT) AS \"state\""),
        "{}",
        ins.sql
    );

    // Without catalog (or via PgDialect::lower_mod_to_sql), no ENUM cast is emitted.
    let ins_nocat = lower_mod_ok(
        &module,
        "ins_one",
        vec![
            Value::Scalar(PgScalar::Text("T1".into())),
            Value::Scalar(PgScalar::Text("open".into())),
            Value::Unknown,
        ],
        None,
    )
    .unwrap();
    assert!(!ins_nocat.sql.contains("TicketState"), "{}", ins_nocat.sql);

    let sid = module.structs[0].id;
    let many = lower_mod_ok(
        &module,
        "ins_many",
        vec![Value::List(vec![Value::Struct {
            struct_id: sid,
            fields: BTreeMap::from([
                ("code".into(), Value::Scalar(PgScalar::Text("T2".into()))),
                ("state".into(), Value::Scalar(PgScalar::Text("closed".into()))),
            ]),
        }])],
        Some(&cat),
    )
    .unwrap();
    assert!(many.sql.contains("CAST($2 AS \"TicketState\")"), "{}", many.sql);

    let rel = lower_mod_ok(&module, "ins_rel", vec![], Some(&cat)).unwrap();
    assert!(
        rel.sql.contains("CAST(_src.\"state\" AS \"TicketState\")"),
        "{}",
        rel.sql
    );
    assert!(rel.sql.contains("ON CONFLICT (\"code\") DO NOTHING"), "{}", rel.sql);

    let up = lower_mod_ok(
        &module,
        "upsert",
        vec![
            Value::Scalar(PgScalar::Text("T1".into())),
            Value::Scalar(PgScalar::Text("closed".into())),
        ],
        Some(&cat),
    )
    .unwrap();
    assert!(
        up.sql.contains("\"state\" = CAST(CAST(\"excluded\".\"state\" AS TEXT) AS \"TicketState\")"),
        "{}",
        up.sql
    );
    assert!(up.sql.contains("\"alt\" = CAST(NULL AS \"TicketState\")"), "{}", up.sql);

    let upd = lower_mod_ok(
        &module,
        "upd",
        vec![Value::Scalar(PgScalar::Text("closed".into()))],
        Some(&cat),
    )
    .unwrap();
    assert!(upd.sql.contains("\"state\" = CAST($1 AS \"TicketState\")"), "{}", upd.sql);
    assert!(upd.sql.contains("\"alt\" = CAST(NULL AS \"TicketState\")"), "{}", upd.sql);
    assert!(
        upd.sql.contains("CAST(\"tickets\".\"state\" AS TEXT) = 'open'"),
        "{}",
        upd.sql
    );

    let uf = lower_mod_ok(&module, "upd_from", vec![], Some(&cat)).unwrap();
    assert!(uf.sql.contains("AS \"TicketState\""), "{}", uf.sql);
}

#[test]
fn sql_mod_edge_cases_default_values_noop_on_conflict_and_where_true() {
    let ddl = r#"
CREATE TABLE defs (id BIGSERIAL PRIMARY KEY, note TEXT DEFAULT 'hi');
CREATE TABLE kv (k1 INT NOT NULL, k2 INT NOT NULL, v INT NOT NULL, PRIMARY KEY (k1, k2));
CREATE TABLE src (k1 INT NOT NULL, k2 INT NOT NULL, v INT NOT NULL);
"#;
    let src = r#"
import schema::defs;
import schema::kv;
import schema::src;
type KvRow = { k1: int, k2: int, v: int };

modify ins_default() {
    defs.insert({}).on_conflict().returning(\r -> { id: r.id })
}
modify noop_update() {
    var f: \KvRow -> KvRow = \r -> r;
    kv.filter(\_ -> true).update(f)
}
modify noop_update_ret() {
    var f: \KvRow -> KvRow = \r -> r;
    kv.filter(\_ -> true).update(f).returning(\r -> { k1: r.k1 })
}
modify composite_conflict_nothing(k1: int, k2: int, v: int) {
    kv.insert({ k1: k1, k2: k2, v: v }).on_conflict(:k1, :k2)
}
modify composite_conflict_upd(k1: int, k2: int, v: int) {
    kv.insert({ k1: k1, k2: k2, v: v }).on_conflict(:k1, :k2, \(e, x) -> e { v: x.v })
}
modify update_from_cte(tag: int) {
    let agg = src.group_by(:k1, :k2, \g -> { k1: g.k1, k2: g.k2, total: sum(g.v) });
    let both = agg.union(agg);
    kv.filter_join(src, \(a, b) -> a.k1 == b.k1)
      .exclude_join(src, \(a, b) -> a.k2 == tag && a.k1 == b.k1)
      .update_from_join(
          both,
          \(a, b) -> a.k1 == b.k1 && a.k2 == b.k2,
          \(a, b) -> a { v: b.total ?? 0 },
      )
      .returning(\r -> { k1: r.k1, v: r.v })
}
"#;
    let (_cat, module) = compile_ok(ddl, src);

    let def = lower_mod_ok(&module, "ins_default", vec![], None).unwrap();
    assert!(
        def.sql.starts_with("INSERT INTO \"defs\" DEFAULT VALUES ON CONFLICT DO NOTHING RETURNING"),
        "{}",
        def.sql
    );
    assert!(lower_mod_ok(&module, "noop_update", vec![], None).is_none());
    assert!(lower_mod_ok(&module, "noop_update_ret", vec![], None).is_none());

    let args = vec![
        Value::Scalar(PgScalar::Int(1)),
        Value::Scalar(PgScalar::Int(2)),
        Value::Scalar(PgScalar::Int(3)),
    ];
    let ccn = lower_mod_ok(&module, "composite_conflict_nothing", args.clone(), None).unwrap();
    assert!(ccn.sql.contains("ON CONFLICT (\"k1\", \"k2\") DO NOTHING"), "{}", ccn.sql);

    let ccu = lower_mod_ok(&module, "composite_conflict_upd", args, None).unwrap();
    assert!(
        ccu.sql.contains("ON CONFLICT (\"k1\", \"k2\") DO UPDATE SET \"v\" = \"excluded\".\"v\""),
        "{}",
        ccu.sql
    );

    // Direct ModPlan branches guarded by compiler lints: empty predicates -> WHERE TRUE,
    // empty DoUpdate assignments -> DO NOTHING, and empty update_from_join assignments -> None.
    let kv_rec = RecordType::new(BTreeMap::from([
        ("k1".into(), Type::int()),
        ("k2".into(), Type::int()),
        ("v".into(), Type::int()),
    ]));
    let del_all = ModPlan {
        table: "kv".into(),
        row_type: kv_rec.clone(),
        generated: Default::default(),
        kind: ModPlanKind::Delete {
            predicates: vec![],
            exists_filters: vec![],
        },
        returning: None,
    };
    assert_eq!(sql::lower_mod(&del_all, &[]).unwrap().unwrap().sql, "DELETE FROM \"kv\" WHERE TRUE");

    let upd_all = ModPlan {
        table: "kv".into(),
        row_type: kv_rec.clone(),
        generated: Default::default(),
        kind: ModPlanKind::Update {
            predicates: vec![],
            exists_filters: vec![],
            from: None,
            assignments: vec![(
                "v".into(),
                ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Int(9)),
                    ty: Type::int(),
                },
            )],
            row: RowId(0),
        },
        returning: None,
    };
    assert_eq!(
        sql::lower_mod(&upd_all, &[]).unwrap().unwrap().sql,
        "UPDATE \"kv\" SET \"v\" = 9 WHERE TRUE"
    );

    let empty_from = ModPlan {
        table: "kv".into(),
        row_type: kv_rec.clone(),
        generated: Default::default(),
        kind: ModPlanKind::Update {
            predicates: vec![],
            exists_filters: vec![],
            from: Some(Box::new(ModUpdateFrom {
                source: RelGraph {
                    nodes: vec![RelNode {
                        id: RelId(0),
                        kind: RelNodeKind::Scan { table: "src".into() },
                        row_type: Type::Record(kv_rec.clone()),
                    }],
                    root: RelId(0),
                    row_lock: None,
                },
                source_row: RowId(1),
                pred: ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Bool(true)),
                    ty: Type::bool(),
                },
            })),
            assignments: vec![],
            row: RowId(0),
        },
        returning: None,
    };
    assert!(sql::lower_mod(&empty_from, &[]).unwrap().is_none());

    let empty_do_update = ModPlan {
        table: "kv".into(),
        row_type: kv_rec,
        generated: Default::default(),
        kind: ModPlanKind::InsertValues {
            columns: vec!["k1".into(), "k2".into(), "v".into()],
            values: vec![
                ScalarIr { kind: ScalarIrKind::Literal(Literal::Int(1)), ty: Type::int() },
                ScalarIr { kind: ScalarIrKind::Literal(Literal::Int(2)), ty: Type::int() },
                ScalarIr { kind: ScalarIrKind::Literal(Literal::Int(3)), ty: Type::int() },
            ],
            on_conflict: Some(OnConflictClause {
                target: vec!["k1".into(), "k2".into()],
                action: OnConflictAction::DoUpdate {
                    existing_row: RowId(0),
                    excluded_row: RowId(1),
                    assignments: vec![],
                },
            }),
        },
        returning: None,
    };
    let edu_sql = sql::lower_mod(&empty_do_update, &[]).unwrap().unwrap().sql;
    assert_valid_pg_sql(&edu_sql);
    assert!(edu_sql.contains("ON CONFLICT (\"k1\", \"k2\") DO NOTHING"), "{edu_sql}");

    let ufc = lower_mod_ok(
        &module,
        "update_from_cte",
        vec![Value::Scalar(PgScalar::Int(7))],
        None,
    )
    .unwrap();
    assert!(ufc.sql.contains("FROM (WITH "), "{}", ufc.sql);
    assert!(ufc.sql.contains("EXISTS (SELECT 1 FROM"), "{}", ufc.sql);
    assert!(ufc.sql.contains("NOT EXISTS (SELECT 1 FROM"), "{}", ufc.sql);
    assert!(ufc.sql.contains("RETURNING"), "{}", ufc.sql);
}

#[test]
fn bug_sql_distinct_preserves_full_row_before_projection_pruning() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT NOT NULL, tag TEXT NOT NULL);",
        "query q() { schema::t.distinct().map(\\r -> { id: r.id }) }",
    );
    let s = lower_query_ok(&module, "q", vec![]).sql;
    let distinct_idx = s.find("SELECT DISTINCT ").unwrap();
    let after_distinct = &s[distinct_idx..];
    let from_idx = after_distinct.find(" FROM ").unwrap();
    let distinct_select = &after_distinct[..from_idx];
    assert!(
        distinct_select.contains("\"tag\""),
        "DISTINCT must include full row column `tag` before downstream projection, got: {s}"
    );
}

#[test]
fn bug_sql_insert_many_empty_columns_nonempty_rows_valid_sql() {
    let plan = ModPlan {
        table: "defs".into(),
        row_type: RecordType::new(BTreeMap::from([("id".into(), Type::int())])),
        generated: Default::default(),
        kind: ModPlanKind::InsertMany {
            columns: vec![],
            rows: vec![vec![], vec![]],
            on_conflict: None,
        },
        returning: None,
    };
    if let Some(q) = sql::lower_mod(&plan, &[]).unwrap() {
        assert!(!q.sql.contains("()"), "invalid empty column/value list in: {}", q.sql);
    }
}

#[test]
fn bug_sql_insert_rel_empty_columns_valid_sql() {
    let plan = ModPlan {
        table: "defs".into(),
        row_type: RecordType::new(BTreeMap::from([("id".into(), Type::int())])),
        generated: Default::default(),
        kind: ModPlanKind::InsertRel {
            columns: vec![],
            source: RelGraph {
                nodes: vec![RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan { table: "defs".into() },
                    row_type: Type::Record(RecordType::new(BTreeMap::new())),
                }],
                root: RelId(0),
                row_lock: None,
            },
            on_conflict: None,
        },
        returning: None,
    };
    let res = sql::lower_mod(&plan, &[]);
    if let Ok(Some(q)) = res {
        assert!(!q.sql.contains("()"), "invalid empty column list in: {}", q.sql);
    }
}

#[test]
fn bug_sql_non_finite_float_literal_valid_pg_sql() {
    let rec = Type::Record(RecordType::new(BTreeMap::from([("x".into(), Type::scalar("float8"))])));
    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: rec.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(1),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(vec![(
                            "x".into(),
                            ScalarIr {
                                kind: ScalarIrKind::Literal(Literal::Float(f64::INFINITY)),
                                ty: Type::scalar("float8"),
                            },
                        )]),
                        ty: rec.clone(),
                    },
                },
                row_type: rec,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let q = sql::lower(&graph, &[]).unwrap();
    assert!(
        q.sql.contains("'Infinity'") || q.sql.contains("'inf'"),
        "expected quoted PG float literal, got: {}",
        q.sql
    );
}

#[test]
fn sql_outer_join_lock_rejected_for_pg() {
    let cat = PgDialect
        .load_schema_ddl("CREATE TABLE a (id INT PRIMARY KEY); CREATE TABLE b (id INT PRIMARY KEY, aid INT);")
        .unwrap();
    for join in ["left_join", "right_join", "outer_join"] {
        for lock in ["lock_for_update()", "lock_for_share()"] {
            let direct = format!(
                "query q() {{ schema::a.{join}(schema::b, \\(a, b) -> a.id == b.aid, \\(a, _b) -> {{ id: a.id }}).{lock} }}"
            );
            assert!(
                compile(&direct, &cat, &PgDialect).is_err(),
                "expected compile error for PG {join} + {lock}"
            );
            let via_let = format!(
                "query q() {{ let j = schema::a.{join}(schema::b, \\(a, b) -> a.id == b.aid, \\(a, _b) -> {{ id: a.id }}); j.{lock} }}"
            );
            assert!(
                compile(&via_let, &cat, &PgDialect).is_err(),
                "expected compile error for PG let-bound {join} + {lock}"
            );
        }
    }
    let allowed = r#"
query q_inner() { schema::a.inner_join(schema::b, \(a, b) -> a.id == b.aid, \(a, _b) -> { id: a.id }).lock_for_update() }
query q_cross() { schema::a.cross_join(schema::b, \(a, _b) -> { id: a.id }).lock_for_update() }
query q_filter() { schema::a.filter_join(schema::b, \(a, b) -> a.id == b.aid).map(\a -> { id: a.id }).lock_for_update() }
query q_exclude() { schema::a.exclude_join(schema::b, \(a, b) -> a.id == b.aid).map(\a -> { id: a.id }).lock_for_update() }
"#;
    assert!(
        compile(allowed, &cat, &PgDialect).is_ok(),
        "expected non-outer joins to remain lockable on PG: {:?}",
        compile(allowed, &cat, &PgDialect).err()
    );
}

// ============================================================================
// Wrapper codegen & rpcql-pg-ext contract
// ============================================================================

#[test]
fn codegen_all_six_entrypoints_volatility_and_jsonb_extraction() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, meta JSONB, opt_meta JSONB, name TEXT NOT NULL);";
    let src = r#"
struct Wrap { one: One<{ id: int }>, locked_first: First<{ id: int }> }
struct WrapPlain { n: int }

/// Multi-line
/// doc comment.
query q_rel() {
    schema::t.map(\r -> { id: r.id, meta: r.meta, opt_meta: r.opt_meta })
}
query q_rel_lock() {
    schema::t.map(\r -> { id: r.id }).lock_for_share(skip_locked)
}
query q_scalar() -> WrapPlain {
    WrapPlain { n: 1 }
}
query q_one_lock(id: int) -> One<{ id: int }> {
    schema::t.filter(\r -> r.id == id).map(\r -> { id: r.id }).one().lock_for_update(nowait)
}
query q_comp_lock(id: int) -> Wrap {
    Wrap {
        one: schema::t.filter(\r -> r.id == id).map(\r -> { id: r.id }).one(),
        locked_first: schema::t.filter(\r -> r.id == id).map(\r -> { id: r.id }).first().lock_for_share(nowait),
    }
}
/// Mod doc.
modify m_count(id: int) {
    schema::t.filter(\r -> r.id == id).delete()
}
modify m_ret(id: int, name: text) {
    schema::t.insert({ id: id, name: name }).returning(\r -> { id: r.id, meta: r.meta })
}
"#;
    let (_cat, module) = compile_ok(ddl, src);
    let wrappers = emit_sql_wrappers("app", &module).unwrap();
    assert_valid_pg_sql(&wrappers);

    assert!(wrappers.contains("-- Multi-line\n-- doc comment.\n"), "{wrappers}");
    assert!(wrappers.contains("-- Mod doc.\n"), "{wrappers}");

    let s = fn_section(&wrappers, "rpcql.\"q_rel\"");
    assert!(s.contains("STABLE") && s.contains("rpcql._exec(") && s.contains("RETURNS TABLE"), "{s}");
    assert!(s.contains("NULLIF(_row->'meta', 'null'::jsonb) AS \"meta\""), "{s}");
    assert!(s.contains("NULLIF(_row->'opt_meta', 'null'::jsonb) AS \"opt_meta\""), "{s}");
    assert!(s.contains("(_row->>'id')::BIGINT AS \"id\""), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"q_rel_lock\"");
    assert!(s.contains("VOLATILE") && s.contains("rpcql._exec_volatile("), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"q_scalar\"");
    assert!(s.contains("STABLE") && s.contains("RETURNS JSONB") && s.contains("rpcql._exec_value("), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"q_one_lock\"");
    assert!(s.contains("VOLATILE") && s.contains("RETURNS JSONB") && s.contains("rpcql._exec_value_volatile("), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"q_comp_lock\"");
    assert!(s.contains("VOLATILE") && s.contains("RETURNS JSONB") && s.contains("rpcql._exec_value_volatile("), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"m_count\"");
    assert!(s.contains("VOLATILE") && s.contains("RETURNS BIGINT") && s.contains("rpcql._exec_mod_count("), "{s}");

    let s = fn_section(&wrappers, "rpcql.\"m_ret\"");
    assert!(s.contains("VOLATILE") && s.contains("RETURNS TABLE") && s.contains("rpcql._exec_mod("), "{s}");
    assert!(s.contains("NULLIF(_row->'meta', 'null'::jsonb) AS \"meta\""), "{s}");
}

#[test]
fn codegen_versioned_custom_schema_escaping_and_multi_dollar_collision() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT NOT NULL);",
        r#"
query q() {
    schema::t
        .filter(\r -> r.s == "$rpcql$ $rpcql_1$ $rpcql_2$")
        .map(\r -> { id: r.id })
}
"#,
    );
    let hash = module.content_hash().unwrap();
    let expected_schema = format!("rpcql_{}", &hash[..12]);

    let ver = emit_sql_wrappers_versioned("o'reilly", &module).unwrap();
    assert_valid_pg_sql(&ver);
    assert!(ver.contains("CREATE SCHEMA IF NOT EXISTS rpcql;\n"));
    assert!(ver.contains(&format!("CREATE SCHEMA IF NOT EXISTS \"{expected_schema}\";")));
    assert!(ver.contains(&format!("CREATE OR REPLACE FUNCTION \"{expected_schema}\".\"q\"()")));
    assert!(ver.contains("INSERT INTO rpcql.modules"));
    assert!(ver.contains("'o''reilly'"));
    assert!(ver.contains("FROM rpcql._exec('o''reilly'"));
    assert!(ver.contains("$rpcql_3$"), "{ver}");

    let default_schema = emit_sql_wrappers_with_schema("app", "rpcql", &module).unwrap();
    assert_eq!(default_schema.matches("CREATE SCHEMA IF NOT EXISTS").count(), 1);
    assert!(default_schema.contains("CREATE OR REPLACE FUNCTION rpcql.\"q\"()"));

    let quoted_schema = emit_sql_wrappers_with_schema("app", "my\"v1", &module).unwrap();
    assert_valid_pg_sql(&quoted_schema);
    assert!(quoted_schema.contains("CREATE SCHEMA IF NOT EXISTS \"my\"\"v1\";"));
    assert!(quoted_schema.contains("CREATE OR REPLACE FUNCTION \"my\"\"v1\".\"q\"()"));
}

#[test]
fn codegen_qualified_names_collisions_and_invalid_mod_return_types() {
    let rec = Type::Record(RecordType::new(BTreeMap::from([("id".into(), Type::int())])));
    let mk_q = |name: &str, id: u32| ScriptQuery {
        id: QueryId(id),
        module: vec![],
        name: name.into(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::Rel(Box::new(rec.clone())),
        body: dummy_block(),
        locals: vec![],
        uses_row_locking: false,
    };
    let mk_m = |name: &str, id: u32, ret: Type| ScriptMod {
        id: ModId(id),
        module: vec![],
        name: name.into(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: ret,
        body: dummy_block(),
        locals: vec![],
    };

    // `::` maps to `__` in SQL identifier while preserving `::` in _exec string literal.
    let mut m = empty_module();
    m.queries.push(mk_q("auth::get_user", 0));
    let out = emit_sql_wrappers("app", &m).unwrap();
    assert!(out.contains("FUNCTION rpcql.\"auth__get_user\"()"), "{out}");
    assert!(out.contains("'auth::get_user'"), "{out}");

    // Query/query collision after `::` -> `__`.
    m.queries.push(mk_q("auth__get_user", 1));
    let err = emit_sql_wrappers("app", &m).unwrap_err();
    assert!(err.0.contains("collision on `auth__get_user`"), "{}", err.0);

    // Query/modify collision.
    let mut m = empty_module();
    m.queries.push(mk_q("dup", 0));
    m.modifications.push(mk_m("dup", 0, Type::Mod(Box::new(Type::int()))));
    let err = emit_sql_wrappers("app", &m).unwrap_err();
    assert!(err.0.contains("collision on `dup`"), "{}", err.0);

    // Malformed modify return types.
    for (bad_ret, needle) in [
        (Type::Mod(Box::new(Type::Rel(Box::new(Type::int())))), "not a record"),
        (
            Type::Mod(Box::new(Type::scalar("text"))),
            "must be `mod int`, `mod rel {...}`, `mod First<{...}>`, or `mod One<{...}>`",
        ),
        (Type::int(), "not a modification"),
    ] {
        let mut m = empty_module();
        m.modifications.push(mk_m("bad", 0, bad_ret));
        let err = emit_sql_wrappers("app", &m).unwrap_err();
        assert!(err.0.contains(needle), "expected `{needle}`, got: {}", err.0);
    }
}

#[test]
fn pg_sql_type_exhaustive() {
    for (ty, expected) in [
        (Type::bool(), "BOOLEAN"),
        (Type::int(), "BIGINT"),
        (Type::scalar("float8"), "DOUBLE PRECISION"),
        (Type::scalar("numeric"), "NUMERIC"),
        (Type::scalar("text"), "TEXT"),
        (Type::scalar("bytea"), "BYTEA"),
        (Type::scalar("uuid"), "UUID"),
        (Type::scalar("timestamp"), "TIMESTAMP"),
        (Type::scalar("timestamptz"), "TIMESTAMPTZ"),
        (Type::scalar("date"), "DATE"),
        (Type::scalar("time"), "TIME"),
        (Type::scalar("interval"), "INTERVAL"),
        (Type::scalar("json"), "JSON"),
        (Type::scalar("jsonb"), "JSONB"),
        (Type::scalar("inet"), "INET"),
        (Type::scalar("cidr"), "CIDR"),
        (Type::maybe(Type::int()), "BIGINT"),
        (Type::List(Box::new(Type::int())), "BIGINT[]"),
        (Type::List(Box::new(Type::maybe(Type::scalar("uuid")))), "UUID[]"),
        (Type::List(Box::new(Type::List(Box::new(Type::int())))), "JSONB"),
        (Type::Tuple(vec![Type::int(), Type::bool()]), "JSONB"),
        (Type::Unit, "JSONB"),
        (
            Type::Struct {
                id: StructId(0),
                name: "S".into(),
                args: vec![],
            },
            "JSONB",
        ),
        (
            Type::Enum {
                id: EnumId(0),
                name: "E".into(),
                args: vec![],
            },
            "JSONB",
        ),
    ] {
        assert_eq!(pg_sql_type(&ty), expected, "{ty:?}");
    }
}

#[test]
fn bug_codegen_escapes_dollar_quotes_in_function_body() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE t (id INT PRIMARY KEY);",
        "query q() { schema::t.map(\\r -> { id: r.id }) }",
    );
    let out = emit_sql_wrappers("app$$evil", &module).unwrap();
    assert_valid_pg_sql(&out);
}

#[test]
fn bug_codegen_empty_record_returns_table_valid_sql() {
    let empty_rec = Type::Record(RecordType::new(BTreeMap::new()));
    let mut m = empty_module();
    m.queries.push(ScriptQuery {
        id: QueryId(0),
        module: vec![],
        name: "empty_q".into(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::Rel(Box::new(empty_rec.clone())),
        body: dummy_block(),
        locals: vec![],
        uses_row_locking: false,
    });
    m.modifications.push(ScriptMod {
        id: ModId(0),
        module: vec![],
        name: "empty_m".into(),
        doc: None,
        type_params: vec![],
        named_params: vec![],
        param: PatternIr::Wildcard,
        param_type: Type::Unit,
        return_type: Type::Mod(Box::new(Type::Rel(Box::new(empty_rec)))),
        body: dummy_block(),
        locals: vec![],
    });
    let out = emit_sql_wrappers("app", &m).unwrap();
    assert!(!out.contains("RETURNS TABLE ()"), "invalid PG SQL:\n{out}");
    assert_valid_pg_sql(&out);
}

#[test]
fn bug_codegen_json_column_extracts_without_unquoting_strings() {
    let (_cat, module) = compile_ok(
        "CREATE TABLE docs (id INT PRIMARY KEY, raw JSON NOT NULL);",
        "query q() { schema::docs.map(\\r -> { id: r.id, raw: r.raw }) }",
    );
    let out = emit_sql_wrappers("app", &module).unwrap();
    assert!(
        !out.contains("(_row->>'raw')::JSON"),
        "expected `->` extraction so JSON strings aren't stripped of quotes, got:\n{out}"
    );
}

// ============================================================================
// pg_catalog schema verification
// ============================================================================

#[test]
fn schema_introspection_sql_and_type_mapping_and_hints() {
    assert_valid_pg_sql(PG_INTROSPECT_SQL);
    for needle in [
        "pg_catalog.pg_class",
        "pg_catalog.pg_attribute",
        "pg_catalog.pg_type",
        "c.relkind IN ('r', 'p', 'v', 'm', 'f')",
        "pg_catalog.pg_table_is_visible(c.oid)",
        "a.attnum > 0",
        "NOT a.attisdropped",
        "t.typtype = 'e'",
    ] {
        assert!(PG_INTROSPECT_SQL.contains(needle), "missing `{needle}`");
    }

    // Empty rows / empty expected catalog.
    assert!(catalog_from_pg_columns(&[]).tables.is_empty());
    verify_pg_schema(&Catalog::new(), &[]).unwrap();
    verify_pg_schema(&Catalog::new(), &[pg_col("t", "id", "int4", false, true)]).unwrap();

    // Synonyms and case-insensitivity align with DDL for all non-array PG types.
    let ddl = r#"
CREATE TYPE mood AS ENUM ('ok', 'bad');
CREATE TABLE t (
    b BOOLEAN NOT NULL,
    i2 SMALLINT NOT NULL,
    i4 INT NOT NULL,
    i8 BIGINT NOT NULL,
    f4 REAL NOT NULL,
    f8 DOUBLE PRECISION NOT NULL,
    num NUMERIC(10, 2) NOT NULL,
    mon MONEY NOT NULL,
    tx TEXT NOT NULL,
    vc VARCHAR(10) NOT NULL,
    ch CHAR(5) NOT NULL,
    ci CITEXT NOT NULL,
    nm NAME NOT NULL,
    ba BYTEA NOT NULL,
    uu UUID NOT NULL,
    dt DATE NOT NULL,
    tm TIME NOT NULL,
    tmtz TIMETZ NOT NULL,
    ts TIMESTAMP NOT NULL,
    tstz TIMESTAMPTZ NOT NULL,
    iv INTERVAL NOT NULL,
    js JSON NOT NULL,
    jsb JSONB NOT NULL,
    ip INET NOT NULL,
    cd CIDR NOT NULL,
    m mood NOT NULL
);
"#;
    let expected = PgDialect.load_schema_ddl(ddl).unwrap();
    let actual = vec![
        pg_col("t", "b", "BOOL", false, true),
        pg_col("t", "i2", "int2", false, true),
        pg_col("t", "i4", "INT4", false, true),
        pg_col("t", "i8", "int8", false, true),
        pg_col("t", "f4", "float4", false, true),
        pg_col("t", "f8", "float8", false, true),
        pg_col("t", "num", "numeric", false, true),
        pg_col("t", "mon", "money", false, true),
        pg_col("t", "tx", "text", false, true),
        pg_col("t", "vc", "Varchar", false, true),
        pg_col("t", "ch", "bpchar", false, true),
        pg_col("t", "ci", "citext", false, true),
        pg_col("t", "nm", "name", false, true),
        pg_col("t", "ba", "bytea", false, true),
        pg_col("t", "uu", "uuid", false, true),
        pg_col("t", "dt", "date", false, true),
        pg_col("t", "tm", "time", false, true),
        pg_col("t", "tmtz", "timetz", false, true),
        pg_col("t", "ts", "timestamp", false, true),
        pg_col("t", "tstz", "TIMESTAMPTZ", false, true),
        pg_col("t", "iv", "interval", false, true),
        pg_col("t", "js", "json", false, true),
        pg_col("t", "jsb", "jsonb", false, true),
        pg_col("t", "ip", "inet", false, true),
        pg_col("t", "cd", "cidr", false, true),
        pg_col("t", "m", "mood", true, true),
    ];
    verify_pg_schema(&expected, &actual).unwrap();

    // Case-sensitive table/column names and json vs jsonb mismatch.
    let mut quoted_cat = Catalog::new();
    quoted_cat.add_table(TableSchema {
        name: "Users".into(),
        columns: BTreeMap::from([("Id".into(), Type::int())]),
        defaults: BTreeSet::new(),
        generated: BTreeSet::new(),
        custom_types: BTreeMap::new(),
        doc: None,
    });
    let err = verify_pg_schema(&quoted_cat, &[pg_col("users", "id", "int4", false, true)]).unwrap_err();
    assert_eq!(err.mismatches, vec![SchemaMismatch::MissingTable { table: "Users".into() }]);

    let mut json_cat = Catalog::new();
    json_cat.add_table(TableSchema::new(
        "d",
        BTreeMap::from([("raw".into(), Type::scalar("json"))]),
    ));
    let jerr = verify_pg_schema(&json_cat, &[pg_col("d", "raw", "jsonb", false, true)]).unwrap_err();
    assert_eq!(
        jerr.mismatches,
        vec![SchemaMismatch::ColumnTypeMismatch {
            table: "d".into(),
            column: "raw".into(),
            expected: Type::scalar("json"),
            actual: Type::scalar("jsonb"),
        }]
    );

    // attach_full_schema_hint: 0 extra diffs keeps note None; 1 uses singular; 2 uses plural.
    let (_cat, module) = compile_ok(
        "CREATE TABLE a (id INT NOT NULL); CREATE TABLE b (id INT NOT NULL); CREATE TABLE c (id INT NOT NULL);",
        "query q() { schema::a.map(\\r -> { id: r.id }) }",
    );
    let mut err0 = verify_module_pg_schema(&module, &[]).unwrap_err();
    attach_full_schema_hint(
        &mut err0,
        &module.schema,
        &[pg_col("b", "id", "int4", false, true), pg_col("c", "id", "int4", false, true)],
    );
    assert_eq!(err0.note, None);

    let mut err1 = verify_module_pg_schema(&module, &[]).unwrap_err();
    attach_full_schema_hint(&mut err1, &module.schema, &[pg_col("b", "id", "int4", false, true)]);
    assert!(err1.note.as_deref().unwrap().contains("1 additional difference "));

    let mut err2 = verify_module_pg_schema(&module, &[]).unwrap_err();
    attach_full_schema_hint(&mut err2, &module.schema, &[]);
    assert!(err2.note.as_deref().unwrap().contains("2 additional differences"));
}

#[test]
fn bug_schema_enum_named_like_builtin_maps_to_text() {
    let cat = catalog_from_pg_columns(&[pg_col("t", "e", "int", true, true)]);
    assert_eq!(cat.get("t").unwrap().columns.get("e"), Some(&Type::scalar("text")));
}

#[test]
fn explicit_param_casts_for_non_text_scalars_across_clauses() {
    let ddl = r#"
CREATE TABLE items (
    id INT PRIMARY KEY,
    small SMALLINT NOT NULL,
    ratio REAL NOT NULL,
    active BOOLEAN NOT NULL,
    raw BYTEA NOT NULL,
    name TEXT NOT NULL,
    note TEXT
);
"#;
    let src = r#"
import schema::items;

query select_bare_scalars(
    n: int,
    flag: bool,
    f: float8,
    raw: bytea,
    s: text,
) {
    items.map(\u -> {
        id: u.id,
        n: n,
        flag: flag,
        f: f,
        raw: raw,
        s: s,
    })
}

query filter_and_page(
    min_id: int,
    small_v: int,
    min_ratio: float8,
    flag: bool,
    raw: bytea,
    pat: text,
    ids: List<int>,
    lim: int,
    off: int,
) {
    items
        .filter(\u ->
            u.id >= min_id
            && u.small == small_v
            && u.ratio >= min_ratio
            && u.active == flag
            && u.raw == raw
            && ilike(u.name, pat)
            && u.id in ids
        )
        .map(\u -> { id: u.id })
        .offset(off)
        .limit(lim)
}

query select_maybe_and_cast(
    mn: Maybe<int>,
    mb: Maybe<bool>,
    mf: Maybe<float8>,
    mraw: Maybe<bytea>,
    ms: Maybe<text>,
    n: int,
    raw: bytea,
    s: text,
) {
    items.map(\u -> {
        id: u.id,
        mn: mn,
        mb: mb,
        mf: mf,
        mraw: mraw,
        ms: ms,
        n_txt: cast(n, text),
        raw_txt: cast(raw, text),
        s_txt: cast(s, text),
    })
}

modify upsert_and_return(
    id: int,
    small: int,
    ratio: float8,
    active: bool,
    raw: bytea,
    name: text,
    note: Maybe<text>,
    tag: int,
) {
    items
        .insert({
            id: id,
            small: small,
            ratio: ratio,
            active: active,
            raw: raw,
            name: name,
            note: note,
        })
        .on_conflict(:id, \(e, x) -> e { small: x.small + tag, active: active })
        .returning(\r -> { id: r.id, tag: tag, label: name })
}
"#;
    let (cat, module) = compile_ok(ddl, src);

    // Bare scalars in SELECT (fields emitted in BTreeMap/alphabetical order).
    let sel = lower_query_ok(
        &module,
        "select_bare_scalars",
        vec![
            Value::Scalar(PgScalar::Int(42)),
            Value::Scalar(PgScalar::Bool(true)),
            Value::Scalar(PgScalar::Float8(3.5)),
            Value::Scalar(PgScalar::Bytea(vec![0xde, 0xad])),
            Value::Scalar(PgScalar::Text("hi".into())),
        ],
    );
    assert!(sel.sql.contains("CAST($1 AS DOUBLE PRECISION) AS \"f\""), "{}", sel.sql);
    assert!(sel.sql.contains("CAST($2 AS BOOLEAN) AS \"flag\""), "{}", sel.sql);
    assert!(sel.sql.contains("CAST($3 AS BIGINT) AS \"n\""), "{}", sel.sql);
    assert!(sel.sql.contains("CAST($4 AS BYTEA) AS \"raw\""), "{}", sel.sql);
    assert!(sel.sql.contains(", $5 AS \"s\""), "{}", sel.sql);
    assert!(!sel.sql.contains("CAST($5 AS"), "{}", sel.sql);

    // WHERE against narrower INT/SMALLINT/REAL columns plus ILIKE, IN, LIMIT, OFFSET.
    let flt = lower_query_ok(
        &module,
        "filter_and_page",
        vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Int(2)),
            Value::Scalar(PgScalar::Float8(0.5)),
            Value::Scalar(PgScalar::Bool(false)),
            Value::Scalar(PgScalar::Bytea(vec![1])),
            Value::Scalar(PgScalar::Text("a%".into())),
            Value::List(vec![Value::Scalar(PgScalar::Int(10))]),
            Value::Scalar(PgScalar::Int(25)),
            Value::Scalar(PgScalar::Int(5)),
        ],
    );
    assert!(flt.sql.contains(">= CAST($1 AS BIGINT)"), "{}", flt.sql);
    assert!(flt.sql.contains("= CAST($2 AS BIGINT)"), "{}", flt.sql);
    assert!(flt.sql.contains(">= CAST($3 AS DOUBLE PRECISION)"), "{}", flt.sql);
    assert!(flt.sql.contains("= CAST($4 AS BOOLEAN)"), "{}", flt.sql);
    assert!(flt.sql.contains("= CAST($5 AS BYTEA)"), "{}", flt.sql);
    assert!(flt.sql.contains("ILIKE ($6))"), "{}", flt.sql);
    assert!(!flt.sql.contains("CAST($6 AS"), "{}", flt.sql);
    assert!(flt.sql.contains("= ANY(CAST($7 AS BIGINT[]))"), "{}", flt.sql);
    assert!(flt.sql.contains("OFFSET 5"), "{}", flt.sql);
    assert!(flt.sql.contains("LIMIT 25"), "{}", flt.sql);
    assert_eq!(flt.param_bindings.len(), 7);

    // Maybe<T> (both NULL and non-NULL values) and explicit cast(param, target).
    let mc_args_sets = [
        vec![
            Value::Unknown,
            Value::Unknown,
            Value::Unknown,
            Value::Unknown,
            Value::Unknown,
            Value::Scalar(PgScalar::Int(7)),
            Value::Scalar(PgScalar::Bytea(vec![0x01])),
            Value::Scalar(PgScalar::Text("ok".into())),
        ],
        vec![
            Value::Scalar(PgScalar::Int(9)),
            Value::Scalar(PgScalar::Bool(true)),
            Value::Scalar(PgScalar::Float8(1.25)),
            Value::Scalar(PgScalar::Bytea(vec![0x02])),
            Value::Scalar(PgScalar::Text("present".into())),
            Value::Scalar(PgScalar::Int(7)),
            Value::Scalar(PgScalar::Bytea(vec![0x01])),
            Value::Scalar(PgScalar::Text("ok".into())),
        ],
    ];
    for args in mc_args_sets {
        let mc = lower_query_ok(&module, "select_maybe_and_cast", args);
        assert!(mc.sql.contains("CAST($1 AS BOOLEAN) AS \"mb\""), "{}", mc.sql);
        assert!(mc.sql.contains("CAST($2 AS DOUBLE PRECISION) AS \"mf\""), "{}", mc.sql);
        assert!(mc.sql.contains("CAST($3 AS BIGINT) AS \"mn\""), "{}", mc.sql);
        assert!(mc.sql.contains("CAST($4 AS BYTEA) AS \"mraw\""), "{}", mc.sql);
        assert!(mc.sql.contains("CAST($5 AS TEXT) AS \"ms\""), "{}", mc.sql);
        assert!(
            mc.sql.contains("CAST((CAST($6 AS BIGINT)) AS TEXT) AS \"n_txt\""),
            "{}",
            mc.sql
        );
        assert!(
            mc.sql.contains("CAST((CAST($7 AS BYTEA)) AS TEXT) AS \"raw_txt\""),
            "{}",
            mc.sql
        );
        assert!(mc.sql.contains("CAST(($8) AS TEXT) AS \"s_txt\""), "{}", mc.sql);
    }

    // INSERT, ON CONFLICT DO UPDATE, and RETURNING with non-text and text params.
    let ups = lower_mod_ok(
        &module,
        "upsert_and_return",
        vec![
            Value::Scalar(PgScalar::Int(1)),
            Value::Scalar(PgScalar::Int(2)),
            Value::Scalar(PgScalar::Float8(1.5)),
            Value::Scalar(PgScalar::Bool(true)),
            Value::Scalar(PgScalar::Bytea(vec![0xaa])),
            Value::Scalar(PgScalar::Text("widget".into())),
            Value::Unknown,
            Value::Scalar(PgScalar::Int(99)),
        ],
        Some(&cat),
    )
    .unwrap();
    assert!(
        ups.sql.contains(
            "VALUES (CAST($1 AS BIGINT), CAST($2 AS BIGINT), CAST($3 AS DOUBLE PRECISION), CAST($4 AS BOOLEAN), CAST($5 AS BYTEA), $6, CAST($7 AS TEXT))"
        ),
        "{}",
        ups.sql
    );
    assert!(ups.sql.contains("\"active\" = CAST($8 AS BOOLEAN)"), "{}", ups.sql);
    assert!(ups.sql.contains("\"small\" = (\"excluded\".\"small\" + CAST($9 AS BIGINT))"), "{}", ups.sql);
    assert!(ups.sql.contains("$10 AS \"label\""), "{}", ups.sql);
    assert!(!ups.sql.contains("CAST($10 AS"), "{}", ups.sql);
    assert!(ups.sql.contains("CAST($11 AS BIGINT) AS \"tag\""), "{}", ups.sql);
}

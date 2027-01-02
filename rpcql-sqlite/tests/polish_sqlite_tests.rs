use rpcql_compiler::{compile, compile_for_tests, MemoryModuleLoader};
use rpcql_core::{
    BinOp, Catalog, CompiledModule, Dialect, HostRuntime, JoinKind, Literal, ModPlan, ModPlanKind,
    ParamBinding, ParamShape, ParamValue, RecordType, RelGraph, RelId, RelNode, RelNodeKind,
    RowId, RowLock, RowLockMode, RowLockWait, ScalarIr, ScalarIrKind, ScalarType, SqlQuery, Type,
    UnOp, WindowFnKind,
};
use rpcql_interp::{Budgets, EnumPayload, Value};
use rpcql_sqlite::sql::quote_ident;
use rpcql_sqlite::{
    decode_args_json, explain_query_plans, run_test_plan, ModExecution, SqliteDialect,
    SqliteError, SqliteRunner, SqliteRuntime, SqliteScalar,
};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

fn open_with_ddl(ddl: &str) -> (rusqlite::Connection, Catalog) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    (conn, cat)
}

fn must_compile(src: &str, cat: &Catalog) -> CompiledModule {
    compile(src, cat, &SqliteDialect)
        .unwrap_or_else(|errs| {
            panic!(
                "compile failed:\n{}",
                errs.iter()
                    .map(|e| e.format(src))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .module
}

fn must_compile_tests(
    entry: &str,
    extras: Vec<(Vec<String>, String)>,
    cat: &Catalog,
) -> rpcql_core::CompiledTestPlan {
    let mut loader = MemoryModuleLoader::new();
    for (path, src) in &extras {
        loader.insert(path.clone(), src.clone());
    }
    compile_for_tests(entry, extras, &loader, cat, &SqliteDialect).unwrap_or_else(|errs| {
        panic!(
            "compile_for_tests failed:\n{}",
            errs.iter()
                .map(|e| e.format(entry))
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

fn s_bool(b: bool) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Bool(b))
}
fn s_int(i: i64) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Int(i))
}
fn s_real(f: f64) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Real(f))
}
fn s_text(s: &str) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Text(s.to_string()))
}
fn s_blob(b: &[u8]) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Blob(b.to_vec()))
}

fn scalar_lit(lit: Literal, ty: Type) -> ScalarIr {
    ScalarIr {
        kind: ScalarIrKind::Literal(lit),
        ty,
    }
}

fn unique_temp_db_path(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "rpcql_sqlite_polish_{tag}_{}_{nanos}.db",
        std::process::id()
    ))
}

// ============================================================================
// DDL loading, affinities, dialect metadata, and scalar roundtrips
// ============================================================================

#[test]
fn dialect_metadata_and_capabilities() {
    let d = SqliteDialect;
    assert_eq!(d.name(), "sqlite");
    assert_eq!(d.scalar_types(), vec!["bool", "int", "real", "text", "blob"]);
    for ty in ["bool", "int", "real", "text", "blob"] {
        assert!(d.is_scalar(ty), "{ty}");
        let st = ScalarType::new(ty);
        assert!(d.is_orderable(&st), "{ty}");
        assert!(d.is_equatable(&st), "{ty}");
    }
    assert!(!d.is_scalar("uuid"));
    assert!(!d.is_orderable(&ScalarType::new("uuid")));
    assert!(!d.is_equatable(&ScalarType::new("uuid")));

    assert!(d.is_numeric(&ScalarType::new("int")));
    assert!(d.is_numeric(&ScalarType::new("real")));
    assert!(!d.is_numeric(&ScalarType::new("bool")));
    assert!(!d.is_numeric(&ScalarType::new("text")));
    assert!(!d.is_numeric(&ScalarType::new("blob")));

    assert_eq!(d.float_literal_type(), ScalarType::new("real"));
    assert_eq!(d.string_literal_type(), ScalarType::new("text"));
    assert_eq!(
        d.avg_return_type(&ScalarType::new("int")),
        Some(ScalarType::new("real"))
    );
    assert_eq!(
        d.avg_return_type(&ScalarType::new("real")),
        Some(ScalarType::new("real"))
    );
    assert_eq!(d.avg_return_type(&ScalarType::new("text")), None);

    let caps = d.capabilities();
    assert!(!caps.row_locking);
    assert!(!caps.row_lock_share_modifiers);
    assert!(!caps.row_lock_outer_join);
    assert!(caps.returning);
    assert!(caps.full_outer_join);
    assert!(caps.targeted_on_conflict);

    for name in d.scalar_fn_names() {
        assert!(d.scalar_fn_sig(name).is_some(), "missing sig for {name}");
    }
    assert!(d.scalar_fn_sig("nonexistent_fn").is_none());
}

#[test]
fn ddl_loader_affinities_case_whitespace_and_fallbacks() {
    let ddl = r#"
CREATE TABLE aff (
    c_bool BOOL NOT NULL,
    c_boolean BOOLEAN NOT NULL,
    c_int INT NOT NULL,
    c_integer INTEGER NOT NULL,
    c_tiny TINYINT NOT NULL,
    c_small SMALLINT NOT NULL,
    c_med MEDIUMINT NOT NULL,
    c_big BIGINT NOT NULL,
    c_ubig UNSIGNED BIG INT NOT NULL,
    c_int2 INT2 NOT NULL,
    c_int8 INT8 NOT NULL,
    c_char CHARACTER(20) NOT NULL,
    c_varchar VARCHAR(255) NOT NULL,
    c_vchar VARYING CHARACTER(255) NOT NULL,
    c_nchar NCHAR(55) NOT NULL,
    c_nvchar NVARCHAR(100) NOT NULL,
    c_text TEXT NOT NULL,
    c_clob CLOB NOT NULL,
    c_blob BLOB NOT NULL,
    c_real REAL NOT NULL,
    c_double DOUBLE NOT NULL,
    c_dp DOUBLE PRECISION NOT NULL,
    c_float FLOAT NOT NULL,
    c_empty NOT NULL,
    c_numeric NUMERIC NOT NULL,
    c_decimal DECIMAL(10, 5) NOT NULL,
    c_date DATE NOT NULL,
    c_mixed   vArChAr(12)  NOT NULL,
    c_nullable_blob BLOB
);
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("aff").unwrap();

    for col in ["c_bool", "c_boolean"] {
        assert_eq!(t.columns.get(col), Some(&Type::bool()), "{col}");
    }
    for col in [
        "c_int",
        "c_integer",
        "c_tiny",
        "c_small",
        "c_med",
        "c_big",
        "c_ubig",
        "c_int2",
        "c_int8",
    ] {
        assert_eq!(t.columns.get(col), Some(&Type::int()), "{col}");
    }
    for col in [
        "c_char",
        "c_varchar",
        "c_vchar",
        "c_nchar",
        "c_nvchar",
        "c_text",
        "c_clob",
        "c_empty",
        "c_mixed",
    ] {
        assert_eq!(t.columns.get(col), Some(&Type::scalar("text")), "{col}");
    }
    assert_eq!(t.columns.get("c_blob"), Some(&Type::scalar("blob")));
    assert_eq!(
        t.columns.get("c_nullable_blob"),
        Some(&Type::maybe(Type::scalar("blob")))
    );
    for col in [
        "c_real",
        "c_double",
        "c_dp",
        "c_float",
        "c_numeric",
        "c_decimal",
        "c_date",
    ] {
        assert_eq!(t.columns.get(col), Some(&Type::scalar("real")), "{col}");
    }
}

#[test]
fn ddl_loader_strict_table_and_generated_columns() {
    let ddl = r#"
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    price REAL NOT NULL DEFAULT 0.0,
    payload BLOB,
    qty INT NOT NULL DEFAULT 1,
    total_stored REAL GENERATED ALWAYS AS (price * qty) STORED,
    label_virtual TEXT GENERATED ALWAYS AS (name || ':' || qty) VIRTUAL
) STRICT;
"#;
    let (conn, cat) = open_with_ddl(ddl);
    let t = cat.get("products").unwrap();
    assert_eq!(t.columns.get("id"), Some(&Type::int()));
    assert_eq!(t.columns.get("name"), Some(&Type::scalar("text")));
    assert_eq!(t.columns.get("price"), Some(&Type::scalar("real")));
    assert_eq!(
        t.columns.get("payload"),
        Some(&Type::maybe(Type::scalar("blob")))
    );
    assert_eq!(
        t.columns.get("total_stored"),
        Some(&Type::maybe(Type::scalar("real")))
    );
    assert_eq!(
        t.columns.get("label_virtual"),
        Some(&Type::maybe(Type::scalar("text")))
    );

    assert!(t.generated.contains("total_stored"));
    assert!(t.generated.contains("label_virtual"));
    assert!(!t.generated.contains("price"));

    assert!(t.defaults.contains("price"));
    assert!(t.defaults.contains("qty"));
    assert!(t.defaults.contains("total_stored"));
    assert!(t.defaults.contains("label_virtual"));
    // `INT PRIMARY KEY` is not a rowid alias (only `INTEGER PRIMARY KEY` is).
    assert!(!t.defaults.contains("id"));
    assert!(!t.defaults.contains("name"));

    // Inserting or updating a generated column is rejected at compile time.
    let bad_ins = r#"
import schema::products;
modify m() { products.insert({ id: 1, name: "x", total_stored: 5.0 }) }
"#;
    assert!(compile(bad_ins, &cat, &SqliteDialect).is_err());

    let bad_upd = r#"
import schema::products;
modify m() { products.filter(\p -> p.id == 1).update(\p -> p { label_virtual: "x" }) }
"#;
    assert!(compile(bad_upd, &cat, &SqliteDialect).is_err());

    // Inserting without generated columns and reading them back via `returning`.
    let src = r#"
import schema::products;
modify add() {
    products
        .insert({ id: 1, name: "bolt", price: 2.5, qty: 4 })
        .returning(\p -> { id: p.id, total_stored: p.total_stored, label_virtual: p.label_virtual })
}
"#;
    let m = must_compile(src, &cat);
    let rows = SqliteRunner::new(&conn)
        .execute_mod_rows(&m, "add", vec![])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["total_stored"], s_real(10.0));
    assert_eq!(rows[0]["label_virtual"], s_text("bolt:4"));
}

#[test]
fn ddl_loader_defaults_pk_variants_and_alter_table() {
    let ddl = r#"
CREATE TABLE single_rowid (
    id INTEGER PRIMARY KEY,
    v TEXT NOT NULL
);
CREATE TABLE single_int_pk (
    id INT PRIMARY KEY,
    v TEXT NOT NULL
);
CREATE TABLE composite_pk (
    a INTEGER NOT NULL,
    b INTEGER NOT NULL,
    v TEXT DEFAULT 'hi',
    d_expr INTEGER DEFAULT (1 + 2),
    d_null TEXT DEFAULT NULL,
    PRIMARY KEY (a, b)
);
CREATE TABLE evolved (
    id INTEGER PRIMARY KEY,
    old_col TEXT NOT NULL,
    drop_me INTEGER
);
ALTER TABLE evolved RENAME COLUMN old_col TO new_col;
ALTER TABLE evolved DROP COLUMN drop_me;
ALTER TABLE evolved ADD COLUMN added REAL NOT NULL DEFAULT 3.5;
ALTER TABLE evolved RENAME TO evolved_v2;
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();

    let sr = cat.get("single_rowid").unwrap();
    assert!(sr.defaults.contains("id"));
    assert!(!sr.defaults.contains("v"));

    let si = cat.get("single_int_pk").unwrap();
    assert!(!si.defaults.contains("id"));

    let cp = cat.get("composite_pk").unwrap();
    assert!(!cp.defaults.contains("a"));
    assert!(!cp.defaults.contains("b"));
    assert!(cp.defaults.contains("v"));
    assert!(cp.defaults.contains("d_expr"));
    assert!(cp.defaults.contains("d_null"));

    assert!(cat.get("evolved").is_none());
    let ev = cat.get("evolved_v2").unwrap();
    assert!(!ev.columns.contains_key("old_col"));
    assert!(!ev.columns.contains_key("drop_me"));
    assert_eq!(ev.columns.get("new_col"), Some(&Type::scalar("text")));
    assert_eq!(ev.columns.get("added"), Some(&Type::scalar("real")));
    assert!(ev.defaults.contains("added"));
}

#[test]
fn ddl_loader_without_rowid_integer_pk_is_not_auto_default() {
    let ddl = "CREATE TABLE wr (id INTEGER PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;";
    let (conn, cat) = open_with_ddl(ddl);
    // Confirm SQLite itself rejects omitting `id` on a WITHOUT ROWID table.
    assert!(conn.execute("INSERT INTO wr (v) VALUES ('x')", []).is_err());

    let wr = cat.get("wr").unwrap();
    assert!(
        !wr.defaults.contains("id"),
        "WITHOUT ROWID INTEGER PRIMARY KEY is not a rowid alias and has no default"
    );
}

#[test]
fn ddl_loader_quoting_views_excludes_sqlite_internals_and_rejects_invalid() {
    let ddl = r#"
CREATE TABLE "select" (
    "id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "group" TEXT NOT NULL,
    "my col" INTEGER,
    "a""b" REAL NOT NULL,
    [bracket col] BLOB,
    `backtick col` BOOLEAN NOT NULL
);
CREATE VIEW v_select AS SELECT "id", "group" FROM "select";
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    // `AUTOINCREMENT` creates `sqlite_sequence`; it must not leak into the catalog.
    assert!(cat.get("sqlite_sequence").is_none());
    assert!(cat.get("sqlite_master").is_none());

    let t = cat.get("select").unwrap();
    assert_eq!(t.columns.get("group"), Some(&Type::scalar("text")));
    assert_eq!(t.columns.get("my col"), Some(&Type::maybe(Type::int())));
    assert_eq!(t.columns.get("a\"b"), Some(&Type::scalar("real")));
    assert_eq!(
        t.columns.get("bracket col"),
        Some(&Type::maybe(Type::scalar("blob")))
    );
    assert_eq!(t.columns.get("backtick col"), Some(&Type::bool()));

    let v = cat.get("v_select").unwrap();
    assert!(v.columns.contains_key("id"));
    assert!(v.columns.contains_key("group"));

    let err = SqliteDialect.load_schema_ddl("NOT VALID SQL;;;").unwrap_err();
    assert!(err.0.contains("DDL"), "got: {}", err.0);
}

#[test]
fn scalar_types_roundtrip_decode_errors_and_host_fns() {
    let ddl = r#"
CREATE TABLE scalars (
    id INTEGER PRIMARY KEY,
    b BOOLEAN NOT NULL,
    i INTEGER NOT NULL,
    r REAL NOT NULL,
    t TEXT NOT NULL,
    bl BLOB NOT NULL
);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    let raw_bytes: Vec<u8> = vec![0x00, 0x01, 0xfe, 0xff, 0x42];
    conn.execute(
        "INSERT INTO scalars VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![1, 2, i64::MIN, 42, "O'Brien\nline2", raw_bytes],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO scalars VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![2, 0, i64::MAX, 3.25, "hello café", Vec::<u8>::new()],
    )
    .unwrap();

    let src = r#"
import schema::scalars;
query all() {
    scalars.sort(:id asc).map(\s -> { id: s.id, b: s.b, i: s.i, r: s.r, t: s.t, bl: s.bl })
}
query by_blob(target: blob) {
    scalars.filter(\s -> s.bl == target).map(\s -> { id: s.id })
}
query fns() {
    scalars.filter(\s -> s.id == 2).map(\s -> {
        lo: lower("ABC"),
        up: upper("abc"),
        tr: trim("  hi  "),
        lt: ltrim("  hi"),
        rt: rtrim("hi  "),
        hx: hex("AB"),
        ln: length("hello"),
        un: unicode("A"),
        ins: instr("banana", "na"),
        lk: like("hello", "he%"),
        gl: glob("hello", "h*o"),
        rp: replace("foo bar", "bar", "baz"),
        sb: substr("abcdef", 2, 3),
        ab: abs(-42),
        rd: round(3.6),
    })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    let rows = runner.execute(&m, "all", vec![]).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["b"], s_bool(true));
    assert_eq!(rows[0]["i"], s_int(i64::MIN));
    // Integer stored in REAL column decodes as Real.
    assert_eq!(rows[0]["r"], s_real(42.0));
    assert_eq!(rows[0]["t"], s_text("O'Brien\nline2"));
    assert_eq!(rows[0]["bl"], s_blob(&[0x00, 0x01, 0xfe, 0xff, 0x42]));

    assert_eq!(rows[1]["b"], s_bool(false));
    assert_eq!(rows[1]["i"], s_int(i64::MAX));
    assert_eq!(rows[1]["r"], s_real(3.25));
    assert_eq!(rows[1]["t"], s_text("hello café"));
    assert_eq!(rows[1]["bl"], s_blob(&[]));

    let found = runner
        .execute(&m, "by_blob", vec![s_blob(&[0x00, 0x01, 0xfe, 0xff, 0x42])])
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["id"], s_int(1));

    let fn_rows = runner.execute(&m, "fns", vec![]).unwrap();
    assert_eq!(fn_rows[0]["lo"], s_text("abc"));
    assert_eq!(fn_rows[0]["up"], s_text("ABC"));
    assert_eq!(fn_rows[0]["tr"], s_text("hi"));
    assert_eq!(fn_rows[0]["lt"], s_text("hi"));
    assert_eq!(fn_rows[0]["rt"], s_text("hi"));
    assert_eq!(fn_rows[0]["hx"], s_text("4142"));
    assert_eq!(fn_rows[0]["ln"], s_int(5));
    assert_eq!(fn_rows[0]["un"], s_int(65));
    assert_eq!(fn_rows[0]["ins"], s_int(3));
    assert_eq!(fn_rows[0]["lk"], s_bool(true));
    assert_eq!(fn_rows[0]["gl"], s_bool(true));
    assert_eq!(fn_rows[0]["rp"], s_text("foo baz"));
    assert_eq!(fn_rows[0]["sb"], s_text("bcd"));
    assert_eq!(fn_rows[0]["ab"], s_int(42));
    assert_eq!(fn_rows[0]["rd"], s_real(4.0));

    // Dynamic typing mismatch in non-STRICT SQLite triggers decode error.
    conn.execute("INSERT INTO scalars VALUES (3, 1, 'not_an_int', 1.0, 't', X'01')", [])
        .unwrap();
    let err = runner.execute(&m, "all", vec![]).unwrap_err();
    assert!(matches!(err, SqliteError::Decode(_)), "got: {err:?}");
}

// ============================================================================
// SqliteRunner schema verification caching & drift detection
// ============================================================================

#[test]
fn runner_schema_cache_hit_explicit_reverify_eviction_and_recovery() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, extra INTEGER);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute("INSERT INTO t VALUES (1, 100, 10)", []).unwrap();

    let m = must_compile(
        "import schema::t;\nquery q() { t.map(\\r -> { id: r.id, score: r.score }) }",
        &cat,
    );
    let m_extra = must_compile(
        "import schema::t;\nquery q() { t.map(\\r -> { id: r.id, extra: r.extra }) }",
        &cat,
    );

    let runner = SqliteRunner::new(&conn);
    assert_eq!(runner.execute(&m, "q", vec![]).unwrap().len(), 1);

    // Drop referenced column `score` on the live connection.
    conn.execute_batch("ALTER TABLE t DROP COLUMN score;").unwrap();

    // Cached runner does not re-verify `m`, so it does NOT return `SqliteError::Schema`
    // (SQLite either fails with `no such column` or, with DQS_DML, returns text `'score'` -> Decode error).
    let cached_err = runner.execute(&m, "q", vec![]).unwrap_err();
    assert!(
        !matches!(cached_err, SqliteError::Schema(_)),
        "expected cached execution to skip schema verification, got: {cached_err:?}"
    );

    // Explicit `verify_schema` bypasses cache, reports Schema mismatch, and evicts hash.
    let drift_err = runner.verify_schema(&m).unwrap_err();
    assert!(
        matches!(drift_err, SqliteError::Schema(_)),
        "expected Schema error, got: {drift_err:?}"
    );

    // Subsequent `execute` on the same runner must now fail with Schema error (hash evicted).
    let post_evict_err = runner.execute(&m, "q", vec![]).unwrap_err();
    assert!(
        matches!(post_evict_err, SqliteError::Schema(_)),
        "expected Schema error after eviction, got: {post_evict_err:?}"
    );

    // Independent module `m_extra` (referencing only `id` and `extra`) still succeeds.
    assert_eq!(runner.execute(&m_extra, "q", vec![]).unwrap().len(), 1);

    // Restoring `score` with matching type/nullability makes `verify_schema` and `execute` pass.
    conn.execute_batch("ALTER TABLE t ADD COLUMN score INTEGER NOT NULL DEFAULT 0;")
        .unwrap();
    runner.verify_schema(&m).unwrap();
    assert_eq!(runner.execute(&m, "q", vec![]).unwrap().len(), 1);
}

#[test]
fn runner_schema_drift_table_drop_type_change_and_nullability() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL);";
    let (conn, cat) = open_with_ddl(ddl);
    let m = must_compile(
        "import schema::t;\nquery q() { t.map(\\r -> { id: r.id, name: r.name }) }",
        &cat,
    );
    let m_count = must_compile(
        "import schema::t;\nquery c() { t.aggregate(\\_ -> { n: count() }) }",
        &cat,
    );

    // Type drift: TEXT -> INTEGER.
    conn.execute_batch(
        "DROP TABLE t; CREATE TABLE t (id INTEGER PRIMARY KEY, name INTEGER NOT NULL);",
    )
    .unwrap();
    let err = SqliteRunner::new(&conn).verify_schema(&m).unwrap_err();
    assert!(matches!(err, SqliteError::Schema(_)), "got: {err:?}");
    // Count-only module only references the table, not `name`, so it remains valid.
    SqliteRunner::new(&conn).verify_schema(&m_count).unwrap();

    // Nullability drift: NOT NULL -> nullable.
    conn.execute_batch("DROP TABLE t; CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);")
        .unwrap();
    let err = SqliteRunner::new(&conn).verify_schema(&m).unwrap_err();
    assert!(matches!(err, SqliteError::Schema(_)), "got: {err:?}");

    // Dropping the entire table fails both modules.
    conn.execute_batch("DROP TABLE t;").unwrap();
    assert!(matches!(
        SqliteRunner::new(&conn).verify_schema(&m),
        Err(SqliteError::Schema(_))
    ));
    assert!(matches!(
        SqliteRunner::new(&conn).verify_schema(&m_count),
        Err(SqliteError::Schema(_))
    ));
}

#[test]
fn runner_header_checks_and_budgets() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY);";
    let (conn, cat) = open_with_ddl(ddl);
    let m = must_compile(
        r#"
import schema::t;
query q() { t.map(\r -> { id: r.id }) }
query loop_q() -> int {
    var i = 0;
    while i < 1000 {
        i = i + 1;
    }
    i
}
modify add() { t.insert({}) }
"#,
        &cat,
    );

    let mut bad_dialect = m.clone();
    bad_dialect.dialect = "mysql".into();
    let runner = SqliteRunner::new(&conn);
    assert!(matches!(
        runner.execute(&bad_dialect, "q", vec![]),
        Err(SqliteError::Module(_))
    ));
    assert!(matches!(
        runner.execute_value(&bad_dialect, "q", vec![]),
        Err(SqliteError::Module(_))
    ));
    assert!(matches!(
        runner.execute_mod_count(&bad_dialect, "add", vec![]),
        Err(SqliteError::Module(_))
    ));

    let mut bad_ver = m.clone();
    bad_ver.format_version = rpcql_core::FORMAT_VERSION + 1;
    assert!(matches!(
        runner.execute_value(&bad_ver, "q", vec![]),
        Err(SqliteError::Module(_))
    ));

    // Tight step budget rejects long script loop.
    let tight = SqliteRunner::new(&conn).with_budgets(Budgets {
        max_steps: 20,
        ..Budgets::default()
    });
    let err = tight.execute_value(&m, "loop_q", vec![]).unwrap_err();
    assert!(matches!(err, SqliteError::Runtime(_)), "got: {err:?}");
}

// ============================================================================
// SqliteRuntime: eval_cast, arithmetic, comparison, and SQL cast parity
// ============================================================================

#[test]
fn eval_cast_all_supported_and_unsupported_conversions() {
    let rt = SqliteRuntime;
    let cast = |v: SqliteScalar, to: &str| rt.eval_cast(&v, &ScalarType::new(to));

    // Identity casts.
    assert_eq!(cast(SqliteScalar::Bool(true), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Int(-7), "int"), Ok(SqliteScalar::Int(-7)));
    assert_eq!(cast(SqliteScalar::Real(1.5), "real"), Ok(SqliteScalar::Real(1.5)));
    assert_eq!(cast(SqliteScalar::Text("ab".into()), "text"), Ok(SqliteScalar::Text("ab".into())));
    assert_eq!(cast(SqliteScalar::Blob(vec![1, 2]), "blob"), Ok(SqliteScalar::Blob(vec![1, 2])));

    // From bool.
    assert_eq!(cast(SqliteScalar::Bool(true), "int"), Ok(SqliteScalar::Int(1)));
    assert_eq!(cast(SqliteScalar::Bool(false), "int"), Ok(SqliteScalar::Int(0)));
    assert_eq!(cast(SqliteScalar::Bool(true), "real"), Ok(SqliteScalar::Real(1.0)));
    assert_eq!(cast(SqliteScalar::Bool(false), "real"), Ok(SqliteScalar::Real(0.0)));
    assert_eq!(cast(SqliteScalar::Bool(true), "text"), Ok(SqliteScalar::Text("1".into())));
    assert_eq!(cast(SqliteScalar::Bool(false), "text"), Ok(SqliteScalar::Text("0".into())));
    assert_eq!(cast(SqliteScalar::Bool(true), "blob"), Ok(SqliteScalar::Blob(b"1".to_vec())));
    assert_eq!(cast(SqliteScalar::Bool(false), "blob"), Ok(SqliteScalar::Blob(b"0".to_vec())));

    // From int.
    assert_eq!(cast(SqliteScalar::Int(0), "bool"), Ok(SqliteScalar::Bool(false)));
    assert_eq!(cast(SqliteScalar::Int(1), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Int(-42), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Int(5), "real"), Ok(SqliteScalar::Real(5.0)));
    assert_eq!(cast(SqliteScalar::Int(-99), "text"), Ok(SqliteScalar::Text("-99".into())));
    assert_eq!(cast(SqliteScalar::Int(1), "blob"), Ok(SqliteScalar::Blob(b"1".to_vec())));

    // From real.
    assert_eq!(cast(SqliteScalar::Real(3.9), "int"), Ok(SqliteScalar::Int(3)));
    assert_eq!(cast(SqliteScalar::Real(-3.9), "int"), Ok(SqliteScalar::Int(-3)));
    assert_eq!(cast(SqliteScalar::Real(i64::MIN as f64), "int"), Ok(SqliteScalar::Int(i64::MIN)));
    assert!(cast(SqliteScalar::Real(f64::NAN), "int").is_err());
    assert!(cast(SqliteScalar::Real(f64::INFINITY), "int").is_err());
    assert!(cast(SqliteScalar::Real(f64::NEG_INFINITY), "int").is_err());
    assert!(cast(SqliteScalar::Real(-(i64::MIN as f64)), "int").is_err());
    assert!(cast(SqliteScalar::Real(-1e20), "int").is_err());
    assert_eq!(cast(SqliteScalar::Real(2.5), "text"), Ok(SqliteScalar::Text("2.5".into())));
    assert_eq!(cast(SqliteScalar::Real(1.0), "text"), Ok(SqliteScalar::Text("1.0".into())));
    assert_eq!(cast(SqliteScalar::Real(0.0), "text"), Ok(SqliteScalar::Text("0.0".into())));
    assert_eq!(cast(SqliteScalar::Real(-0.0), "text"), Ok(SqliteScalar::Text("0.0".into())));
    assert_eq!(cast(SqliteScalar::Real(1.0), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Real(0.0), "bool"), Ok(SqliteScalar::Bool(false)));
    assert_eq!(cast(SqliteScalar::Real(1.0), "blob"), Ok(SqliteScalar::Blob(b"1.0".to_vec())));

    // From text.
    assert_eq!(cast(SqliteScalar::Text("  -12 ".into()), "int"), Ok(SqliteScalar::Int(-12)));
    assert!(cast(SqliteScalar::Text("12.3".into()), "int").is_err());
    assert!(cast(SqliteScalar::Text("999999999999999999999".into()), "int").is_err());
    assert_eq!(cast(SqliteScalar::Text(" 3.5e1 ".into()), "real"), Ok(SqliteScalar::Real(35.0)));
    assert!(cast(SqliteScalar::Text("nope".into()), "real").is_err());
    assert_eq!(cast(SqliteScalar::Text(" true ".into()), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Text("1".into()), "bool"), Ok(SqliteScalar::Bool(true)));
    assert_eq!(cast(SqliteScalar::Text(" false ".into()), "bool"), Ok(SqliteScalar::Bool(false)));
    assert_eq!(cast(SqliteScalar::Text("0".into()), "bool"), Ok(SqliteScalar::Bool(false)));
    assert!(cast(SqliteScalar::Text("yes".into()), "bool").is_err());
    assert!(cast(SqliteScalar::Text("TRUE".into()), "bool").is_err());
    assert_eq!(
        cast(SqliteScalar::Text("hi".into()), "blob"),
        Ok(SqliteScalar::Blob(b"hi".to_vec()))
    );

    // From blob.
    assert_eq!(
        cast(SqliteScalar::Blob(b"utf8".to_vec()), "text"),
        Ok(SqliteScalar::Text("utf8".into()))
    );
    assert_eq!(cast(SqliteScalar::Blob(b"1".to_vec()), "int"), Ok(SqliteScalar::Int(1)));
    assert_eq!(cast(SqliteScalar::Blob(b"1.5".to_vec()), "real"), Ok(SqliteScalar::Real(1.5)));
    assert_eq!(cast(SqliteScalar::Blob(b"1".to_vec()), "bool"), Ok(SqliteScalar::Bool(true)));
    assert!(cast(SqliteScalar::Blob(vec![0xff, 0xfe]), "text").is_err());
    assert!(cast(SqliteScalar::Blob(vec![1]), "int").is_err());
    assert!(cast(SqliteScalar::Blob(vec![1]), "real").is_err());
    assert!(cast(SqliteScalar::Blob(vec![1]), "bool").is_err());

    // Unknown target.
    assert!(cast(SqliteScalar::Int(1), "uuid").is_err());
}

#[test]
fn runtime_from_literal_ops_and_cmp() {
    let rt = SqliteRuntime;
    assert_eq!(rt.from_literal(&Literal::Bool(true)), Ok(SqliteScalar::Bool(true)));
    assert_eq!(rt.from_literal(&Literal::Int(7)), Ok(SqliteScalar::Int(7)));
    assert_eq!(rt.from_literal(&Literal::Float(1.25)), Ok(SqliteScalar::Real(1.25)));
    assert_eq!(
        rt.from_literal(&Literal::String("x".into())),
        Ok(SqliteScalar::Text("x".into()))
    );
    assert!(rt.from_literal(&Literal::Unknown).is_err());
    assert!(rt.from_literal(&Literal::Unit).is_err());

    assert_eq!(rt.as_bool(&SqliteScalar::Bool(false)), Some(false));
    assert_eq!(rt.as_bool(&SqliteScalar::Int(0)), None);
    assert_eq!(rt.as_int(&SqliteScalar::Int(3)), Some(3));
    assert_eq!(rt.as_int(&SqliteScalar::Bool(true)), None);

    // Unary ops.
    assert_eq!(rt.eval_unop(UnOp::Neg, &SqliteScalar::Int(5)), Ok(SqliteScalar::Int(-5)));
    assert!(rt.eval_unop(UnOp::Neg, &SqliteScalar::Int(i64::MIN)).is_err());
    assert_eq!(rt.eval_unop(UnOp::Neg, &SqliteScalar::Real(2.5)), Ok(SqliteScalar::Real(-2.5)));
    assert!(rt.eval_unop(UnOp::Not, &SqliteScalar::Bool(true)).is_err());

    // Int binary ops.
    assert_eq!(
        rt.eval_binop(BinOp::Add, &SqliteScalar::Int(2), &SqliteScalar::Int(3)),
        Ok(SqliteScalar::Int(5))
    );
    assert!(rt.eval_binop(BinOp::Add, &SqliteScalar::Int(i64::MAX), &SqliteScalar::Int(1)).is_err());
    assert!(rt.eval_binop(BinOp::Sub, &SqliteScalar::Int(i64::MIN), &SqliteScalar::Int(1)).is_err());
    assert!(rt.eval_binop(BinOp::Mul, &SqliteScalar::Int(i64::MAX), &SqliteScalar::Int(2)).is_err());
    assert!(rt.eval_binop(BinOp::Div, &SqliteScalar::Int(1), &SqliteScalar::Int(0)).is_err());
    assert!(rt.eval_binop(BinOp::Div, &SqliteScalar::Int(i64::MIN), &SqliteScalar::Int(-1)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &SqliteScalar::Int(1), &SqliteScalar::Int(0)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &SqliteScalar::Int(i64::MIN), &SqliteScalar::Int(-1)).is_err());
    assert_eq!(
        rt.eval_binop(BinOp::Mod, &SqliteScalar::Int(7), &SqliteScalar::Int(3)),
        Ok(SqliteScalar::Int(1))
    );
    assert!(rt.eval_binop(BinOp::Eq, &SqliteScalar::Int(1), &SqliteScalar::Int(1)).is_err());

    // Real binary ops.
    assert_eq!(
        rt.eval_binop(BinOp::Div, &SqliteScalar::Real(5.0), &SqliteScalar::Real(2.0)),
        Ok(SqliteScalar::Real(2.5))
    );
    assert_eq!(
        rt.eval_binop(BinOp::Mod, &SqliteScalar::Real(5.5), &SqliteScalar::Real(2.0)),
        Ok(SqliteScalar::Real(1.5))
    );
    assert!(rt.eval_binop(BinOp::Div, &SqliteScalar::Real(1.0), &SqliteScalar::Real(0.0)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &SqliteScalar::Real(1.0), &SqliteScalar::Real(0.0)).is_err());
    assert!(rt.eval_binop(BinOp::Add, &SqliteScalar::Int(1), &SqliteScalar::Real(1.0)).is_err());

    // Comparisons.
    assert_eq!(
        rt.cmp_scalar(&SqliteScalar::Bool(false), &SqliteScalar::Bool(true)),
        Ok(Ordering::Less)
    );
    assert_eq!(
        rt.cmp_scalar(&SqliteScalar::Int(2), &SqliteScalar::Int(2)),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        rt.cmp_scalar(&SqliteScalar::Real(2.0), &SqliteScalar::Real(1.0)),
        Ok(Ordering::Greater)
    );
    assert!(rt.cmp_scalar(&SqliteScalar::Real(f64::NAN), &SqliteScalar::Real(1.0)).is_err());
    assert_eq!(
        rt.cmp_scalar(&SqliteScalar::Text("a".into()), &SqliteScalar::Text("b".into())),
        Ok(Ordering::Less)
    );
    assert_eq!(
        rt.cmp_scalar(&SqliteScalar::Blob(vec![1, 2]), &SqliteScalar::Blob(vec![1, 3])),
        Ok(Ordering::Less)
    );
    assert!(rt.cmp_scalar(&SqliteScalar::Int(1), &SqliteScalar::Text("1".into())).is_err());
}

#[test]
fn sql_cast_int_to_bool_matches_eval_cast() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute("INSERT INTO t VALUES (1, 5)", []).unwrap();

    let src = r#"
import schema::t;
query q() {
    let script_int_eq = cast(5, bool) == true;
    t.map(\r -> {
        sql_int_eq: cast(r.n, bool) == true,
        script_int_eq: script_int_eq,
    }).one()
}
"#;
    let m = must_compile(src, &cat);
    let val = SqliteRunner::new(&conn)
        .execute_value(&m, "q", vec![])
        .unwrap();
    assert_eq!(val["sql_int_eq"], val["script_int_eq"]);
}

#[test]
fn sql_cast_text_to_bool_matches_eval_cast() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT NOT NULL);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute("INSERT INTO t VALUES (1, 'true')", []).unwrap();

    let src = r#"
import schema::t;
query q() {
    let script_str_eq = cast("true", bool) == true;
    t.map(\r -> {
        sql_str_eq: cast(r.s, bool) == true,
        script_str_eq: script_str_eq,
    }).one()
}
"#;
    let m = must_compile(src, &cat);
    let val = SqliteRunner::new(&conn)
        .execute_value(&m, "q", vec![])
        .unwrap();
    assert_eq!(val["sql_str_eq"], val["script_str_eq"]);
}

#[test]
fn sql_cast_numeric_text_and_blob_end_to_end() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER NOT NULL, f REAL NOT NULL, s TEXT NOT NULL, b BLOB NOT NULL);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute("INSERT INTO t VALUES (1, 7, 3.9, 'hi', X'6f6b')", [])
        .unwrap();

    let src = r#"
import schema::t;
query q() {
    t.map(\r -> {
        i_to_r: cast(r.i, real),
        f_to_i: cast(r.f, int),
        s_to_b: cast(r.s, blob),
        b_to_s: cast(r.b, text),
        i_to_bool: cast(r.i, bool),
    })
}
"#;
    let m = must_compile(src, &cat);
    let exec = SqliteRunner::new(&conn)
        .execute_with_sql(&m, "q", vec![])
        .unwrap();
    assert!(exec.sql.contains("CAST("));
    assert_eq!(exec.rows[0]["i_to_r"], s_real(7.0));
    assert_eq!(exec.rows[0]["f_to_i"], s_int(3));
    assert_eq!(exec.rows[0]["s_to_b"], s_blob(b"hi"));
    assert_eq!(exec.rows[0]["b_to_s"], s_text("ok"));
    assert_eq!(exec.rows[0]["i_to_bool"], s_bool(true));
}

// ============================================================================
// SQL lowering
// ============================================================================

#[test]
fn quote_ident_and_direct_quoted_table_execution() {
    assert_eq!(quote_ident("users"), "\"users\"");
    assert_eq!(quote_ident("select"), "\"select\"");
    assert_eq!(quote_ident("my col"), "\"my col\"");
    assert_eq!(quote_ident("a\"b\"c"), "\"a\"\"b\"\"c\"");
    assert_eq!(quote_ident(""), "\"\"");

    let ddl = r#"CREATE TABLE "order" ("select" INTEGER PRIMARY KEY, "a""b" TEXT NOT NULL);"#;
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    conn.execute(r#"INSERT INTO "order" VALUES (1, 'ok')"#, [])
        .unwrap();

    let row_ty = Type::Record(RecordType {
        fields: BTreeMap::from([
            ("select".into(), Type::int()),
            ("a\"b".into(), Type::scalar("text")),
        ]),
    });
    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: "order".into(),
                },
                row_type: row_ty.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred: ScalarIr {
                        kind: ScalarIrKind::Binary {
                            op: BinOp::Eq,
                            left: Box::new(ScalarIr {
                                kind: ScalarIrKind::Col {
                                    row: RowId(0),
                                    field: "select".into(),
                                },
                                ty: Type::int(),
                            }),
                            right: Box::new(scalar_lit(Literal::Int(1), Type::int())),
                        },
                        ty: Type::bool(),
                    },
                },
                row_type: row_ty,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let lowered = SqliteDialect.lower_to_sql(&graph, &[]).unwrap();
    assert!(lowered.sql.contains("\"order\""));
    assert!(lowered.sql.contains("\"a\"\"b\""));
    let got: String = conn
        .query_row(&lowered.sql, [], |r| r.get(0))
        .unwrap();
    assert_eq!(got, "ok");
}

#[test]
fn in_operator_empty_null_and_negated_3vl() {
    let ddl = "CREATE TABLE nums (id INTEGER PRIMARY KEY, x INTEGER);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch("INSERT INTO nums VALUES (1, 10), (2, 20), (3, NULL);")
        .unwrap();

    let src = r#"
import schema::nums;
query in_param(xs: List<Maybe<int>>) {
    nums.filter(\r -> r.x in xs).sort(:id asc).map(\r -> { id: r.id })
}
query not_in_param(xs: List<Maybe<int>>) {
    nums.filter(\r -> !(r.x in xs)).sort(:id asc).map(\r -> { id: r.id })
}
query in_lit_with_null() {
    nums.filter(\r -> r.x in [10, unknown]).sort(:id asc).map(\r -> { id: r.id })
}
query not_in_lit_with_null() {
    nums.filter(\r -> !(r.x in [10, unknown])).sort(:id asc).map(\r -> { id: r.id })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // Empty `in` lowers to `0`; `!(x in [])` matches all rows including NULL.
    let e_in = runner
        .execute_with_sql(&m, "in_param", vec![Value::List(vec![])])
        .unwrap();
    assert!(e_in.sql.contains("WHERE 0"), "sql: {}", e_in.sql);
    assert!(e_in.rows.is_empty());

    let e_not_in = runner
        .execute(&m, "not_in_param", vec![Value::List(vec![])])
        .unwrap();
    assert_eq!(e_not_in.len(), 3);

    // `[10, unknown]`: 10 matches, 20 -> unknown (excluded), NULL -> unknown (excluded).
    let list_with_null = Value::List(vec![s_int(10), Value::Unknown]);
    let in_res = runner
        .execute_value(&m, "in_param", vec![list_with_null.clone()])
        .unwrap();
    assert_eq!(in_res, serde_json::json!([{ "id": 1 }]));

    // `!(x in [10, unknown])`: 10 -> false, 20 -> unknown, NULL -> unknown -> 0 rows!
    let not_in_res = runner
        .execute_value(&m, "not_in_param", vec![list_with_null])
        .unwrap();
    assert_eq!(not_in_res, serde_json::json!([]));

    // Inline literal form matches param form.
    assert_eq!(
        runner.execute_value(&m, "in_lit_with_null", vec![]).unwrap(),
        serde_json::json!([{ "id": 1 }])
    );
    assert_eq!(
        runner.execute_value(&m, "not_in_lit_with_null", vec![]).unwrap(),
        serde_json::json!([])
    );
}

#[test]
fn limit_offset_and_nulls_first_last_sql_lowering() {
    let ddl = "CREATE TABLE items (id INTEGER PRIMARY KEY, score INTEGER);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch("INSERT INTO items VALUES (1, 20), (2, NULL), (3, 10), (4, NULL);")
        .unwrap();

    let src = r#"
import schema::items;
query only_offset(n: int) {
    items.sort(:id asc).offset(n).map(\r -> { id: r.id })
}
query limit_then_offset() {
    items.sort(:id asc).limit(2).offset(1).map(\r -> { id: r.id })
}
query offset_then_limit() {
    items.sort(:id asc).offset(1).limit(2).map(\r -> { id: r.id })
}
query limit_zero() {
    items.sort(:id asc).limit(0).map(\r -> { id: r.id })
}
query asc_nf() {
    items.sort(:score asc unknowns_first, :id asc).map(\r -> { id: r.id })
}
query asc_nl() {
    items.sort(:score asc unknowns_last, :id asc).map(\r -> { id: r.id })
}
query desc_nf() {
    items.sort(:score desc unknowns_first, :id asc).map(\r -> { id: r.id })
}
query desc_nl() {
    items.sort(:score desc unknowns_last, :id asc).map(\r -> { id: r.id })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    let off = runner
        .execute_with_sql(&m, "only_offset", vec![s_int(2)])
        .unwrap();
    assert!(off.sql.contains("LIMIT -1 OFFSET 2"), "sql: {}", off.sql);
    assert_eq!(off.rows.len(), 2);
    assert_eq!(off.rows[0]["id"], s_int(3));
    assert_eq!(off.rows[1]["id"], s_int(4));

    assert_eq!(runner.execute(&m, "only_offset", vec![s_int(0)]).unwrap().len(), 4);
    assert!(runner.execute(&m, "only_offset", vec![s_int(99)]).unwrap().is_empty());
    assert!(runner.execute(&m, "limit_zero", vec![]).unwrap().is_empty());

    assert_eq!(
        runner.execute_value(&m, "limit_then_offset", vec![]).unwrap(),
        serde_json::json!([{ "id": 2 }])
    );
    assert_eq!(
        runner.execute_value(&m, "offset_then_limit", vec![]).unwrap(),
        serde_json::json!([{ "id": 2 }, { "id": 3 }])
    );

    let e_anf = runner.execute_with_sql(&m, "asc_nf", vec![]).unwrap();
    assert!(e_anf.sql.contains("ASC NULLS FIRST"), "sql: {}", e_anf.sql);
    assert_eq!(
        e_anf.rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![s_int(2), s_int(4), s_int(3), s_int(1)]
    );

    let e_anl = runner.execute_with_sql(&m, "asc_nl", vec![]).unwrap();
    assert!(e_anl.sql.contains("ASC NULLS LAST"), "sql: {}", e_anl.sql);
    assert_eq!(
        e_anl.rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![s_int(3), s_int(1), s_int(2), s_int(4)]
    );

    let e_dnf = runner.execute_with_sql(&m, "desc_nf", vec![]).unwrap();
    assert!(e_dnf.sql.contains("DESC NULLS FIRST"), "sql: {}", e_dnf.sql);
    assert_eq!(
        e_dnf.rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![s_int(2), s_int(4), s_int(1), s_int(3)]
    );

    let e_dnl = runner.execute_with_sql(&m, "desc_nl", vec![]).unwrap();
    assert!(e_dnl.sql.contains("DESC NULLS LAST"), "sql: {}", e_dnl.sql);
    assert_eq!(
        e_dnl.rows.iter().map(|r| r["id"].clone()).collect::<Vec<_>>(),
        vec![s_int(1), s_int(3), s_int(2), s_int(4)]
    );
}

#[test]
fn ctes_set_ops_distinct_cross_join_and_scan_not_cte() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, grp TEXT NOT NULL, val INTEGER NOT NULL);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch("INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 20), (3, 'b', 30);")
        .unwrap();

    let src = r#"
import schema::t;
query shared_scan() {
    let s = t;
    s.map(\r -> { id: r.id }).union_all(s.map(\r -> { id: r.id })).sort(:id asc)
}
query nested_ctes() {
    let a = t.filter(\r -> r.val >= 10);
    let b = a.filter(\r -> r.val <= 20);
    a.map(\r -> { id: r.id })
        .union_all(b.map(\r -> { id: r.id }))
        .union_all(b.map(\r -> { id: r.id }))
        .sort(:id asc)
}
query set_ops() -> (rel { id: int }, rel { id: int }, rel { id: int }) {
    let left = t.filter(\r -> r.id <= 2).map(\r -> { id: r.id });
    let right = t.filter(\r -> r.id >= 2).map(\r -> { id: r.id });
    (
        left.intersect(right).sort(:id asc),
        left.except(right).sort(:id asc),
        left.union(right).sort(:id asc),
    )
}
query distinct_and_cross() -> (rel { grp: text }, rel { a: int, b: int }) {
    let d = t.map(\r -> { grp: r.grp }).distinct().sort(:grp asc);
    let small = t.filter(\r -> r.id <= 2);
    let c = small.cross_join(small, \(x, y) -> { a: x.id, b: y.id }).sort(:a asc, :b asc);
    (d, c)
}
query union_keeps_cols_for_dedup() {
    let l = t.filter(\r -> r.id == 1).map(\r -> { grp: r.grp, val: r.val });
    let r = t.filter(\r -> r.id == 2).map(\r -> { grp: r.grp, val: r.val });
    l.union(r).map(\x -> { grp: x.grp })
}
query union_all_prunes_unused() {
    let l = t.filter(\r -> r.id == 1).map(\r -> { grp: r.grp, val: r.val });
    let r = t.filter(\r -> r.id == 2).map(\r -> { grp: r.grp, val: r.val });
    l.union_all(r).map(\x -> { grp: x.grp })
}
query count_only() {
    t.aggregate(\r -> { n: count(), d: count_distinct(r.grp), av: avg(r.val), mn: min(r.val), mx: max(r.val) })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // Raw Scan reused directly must NOT be hoisted into a WITH CTE.
    let scan_exec = runner.execute_with_sql(&m, "shared_scan", vec![]).unwrap();
    assert!(!scan_exec.sql.starts_with("WITH "), "sql: {}", scan_exec.sql);
    assert_eq!(scan_exec.rows.len(), 6);

    // Shared non-scan nodes are hoisted into WITH CTEs in topological order.
    let cte_exec = runner.execute_with_sql(&m, "nested_ctes", vec![]).unwrap();
    assert!(cte_exec.sql.starts_with("WITH "), "sql: {}", cte_exec.sql);
    assert_eq!(cte_exec.rows.len(), 7);

    let ops = runner.execute_value(&m, "set_ops", vec![]).unwrap();
    assert_eq!(
        ops,
        serde_json::json!([
            [{ "id": 2 }],
            [{ "id": 1 }],
            [{ "id": 1 }, { "id": 2 }, { "id": 3 }]
        ])
    );

    let dc = runner
        .execute_value(&m, "distinct_and_cross", vec![])
        .unwrap();
    assert_eq!(dc[0], serde_json::json!([{ "grp": "a" }, { "grp": "b" }]));
    assert_eq!(dc[1].as_array().unwrap().len(), 4);

    // `union` must keep `val` before deduplicating so (a,10) and (a,20) remain 2 rows.
    assert_eq!(runner.execute(&m, "union_keeps_cols_for_dedup", vec![]).unwrap().len(), 2);

    // `union_all` prunes unused `val`.
    let ua_exec = runner
        .execute_with_sql(&m, "union_all_prunes_unused", vec![])
        .unwrap();
    assert!(!ua_exec.sql.contains("\"val\""), "sql: {}", ua_exec.sql);

    let agg = runner.execute_value(&m, "count_only", vec![]).unwrap();
    assert_eq!(
        agg,
        serde_json::json!([{ "n": 3, "d": 2, "av": 20.0, "mn": 10, "mx": 30 }])
    );
}

#[test]
fn window_ranking_range_offset_and_nulls_order() {
    let ddl = "CREATE TABLE scores (id INTEGER PRIMARY KEY, grp TEXT NOT NULL, v INTEGER);";
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch(
        "INSERT INTO scores VALUES (1, 'a', 10), (2, 'a', 10), (3, 'a', 25), (4, 'a', NULL);",
    )
    .unwrap();

    let src = r#"
import schema::scores;
query ranking() {
    scores
        .window(partition(:grp), sort(:v asc unknowns_last), \s -> {
            id: s.id,
            rk: rank(),
            drk: dense_rank(),
            nt: ntile(2),
            cnt: count(s.v),
        })
        .sort(:id asc)
}
query range_window() {
    scores
        .filter(\s -> !is_unknown(s.v))
        .window(sort(:v asc), range(@-5..=@+5), \s -> {
            id: s.id,
            near_sum: sum(s.v),
            first_v: nth_value(s.v, 1),
        })
        .sort(:id asc)
}
query window_over_cte() {
    let base = scores.filter(\s -> !is_unknown(s.v));
    let w = base.window(sort(:id asc), rows(..=@), \s -> { id: s.id, run: sum(s.v) });
    w.inner_join(base, \(a, b) -> a.id == b.id, \(a, b) -> { id: a.id, run: a.run })
        .sort(:id asc)
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    let rk = runner.execute_with_sql(&m, "ranking", vec![]).unwrap();
    assert!(rk.sql.contains("ASC NULLS LAST"), "sql: {}", rk.sql);
    assert_eq!(rk.rows[0]["rk"], s_int(1));
    assert_eq!(rk.rows[1]["rk"], s_int(1));
    assert_eq!(rk.rows[2]["rk"], s_int(3));
    assert_eq!(rk.rows[2]["drk"], s_int(2));
    assert_eq!(rk.rows[3]["rk"], s_int(4));

    let rng = runner.execute_value(&m, "range_window", vec![]).unwrap();
    assert_eq!(
        rng,
        serde_json::json!([
            { "id": 1, "near_sum": 20, "first_v": 10 },
            { "id": 2, "near_sum": 20, "first_v": 10 },
            { "id": 3, "near_sum": 25, "first_v": 25 }
        ])
    );

    let wc = runner.execute_value(&m, "window_over_cte", vec![]).unwrap();
    assert_eq!(
        wc,
        serde_json::json!([
            { "id": 1, "run": 10 },
            { "id": 2, "run": 20 },
            { "id": 3, "run": 45 }
        ])
    );
}

#[test]
fn filter_join_and_exclude_join_edge_cases() {
    let ddl = r#"
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, flag INTEGER NOT NULL DEFAULT 0);
CREATE TABLE empty_tbl (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL);
CREATE TABLE tags (user_id INTEGER NOT NULL, tag TEXT NOT NULL);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch(
        "INSERT INTO users VALUES (1, 'a', 0), (2, 'b', 0), (3, 'c', 0);
         INSERT INTO tags VALUES (1, 'vip'), (2, 'vip');",
    )
    .unwrap();

    let src = r#"
import schema::users;
import schema::empty_tbl;
import schema::tags;

query fj_empty() {
    users.filter_join(empty_tbl, \(u, e) -> u.id == e.user_id).map(\u -> { id: u.id })
}
query ej_empty() {
    users.exclude_join(empty_tbl, \(u, e) -> u.id == e.user_id).sort(:id asc).map(\u -> { id: u.id })
}
query self_ej() {
    users.exclude_join(users, \(a, b) -> b.id > a.id).map(\u -> { id: u.id })
}
query fj_count_empty_cols() {
    users.filter_join(tags, \(u, t) -> u.id == t.user_id).aggregate(\_ -> { n: count() })
}
query fj_cte_source() {
    let vips = tags.filter(\t -> t.tag == "vip");
    let both = vips.union(vips);
    users.filter_join(both, \(u, t) -> u.id == t.user_id).sort(:id asc).map(\u -> { id: u.id })
}
modify mark_non_vip() {
    users.exclude_join(tags, \(u, t) -> u.id == t.user_id).update(\u -> u { flag: 1 })
}
modify del_vip() {
    users.filter_join(tags, \(u, t) -> u.id == t.user_id).delete()
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    assert_eq!(runner.execute_value(&m, "fj_empty", vec![]).unwrap(), serde_json::json!([]));
    assert_eq!(
        runner.execute_value(&m, "ej_empty", vec![]).unwrap(),
        serde_json::json!([{ "id": 1 }, { "id": 2 }, { "id": 3 }])
    );
    assert_eq!(
        runner.execute_value(&m, "self_ej", vec![]).unwrap(),
        serde_json::json!([{ "id": 3 }])
    );
    assert_eq!(
        runner.execute_value(&m, "fj_count_empty_cols", vec![]).unwrap(),
        serde_json::json!([{ "n": 2 }])
    );
    assert_eq!(
        runner.execute_value(&m, "fj_cte_source", vec![]).unwrap(),
        serde_json::json!([{ "id": 1 }, { "id": 2 }])
    );
    assert_eq!(runner.execute_mod_count(&m, "mark_non_vip", vec![]).unwrap(), 1);
    assert_eq!(runner.execute_mod_count(&m, "del_vip", vec![]).unwrap(), 2);
}

#[test]
fn update_from_join_aggregate_cte_self_and_simultaneous_swap() {
    let ddl = r#"
CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL, prev INTEGER NOT NULL DEFAULT 0);
CREATE TABLE ledger (account_id INTEGER NOT NULL, delta INTEGER NOT NULL);
CREATE TABLE frozen (account_id INTEGER NOT NULL);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch(
        "INSERT INTO accounts VALUES (1, 100, 1), (2, 200, 2), (3, 300, 3);
         INSERT INTO ledger VALUES (1, 25), (1, -5), (2, 50), (3, 10);
         INSERT INTO frozen VALUES (3);",
    )
    .unwrap();

    let src = r#"
import schema::accounts;
import schema::ledger;
import schema::frozen;

modify apply_ledger_agg() {
    let totals = ledger.group_by(:account_id, \l -> {
        account_id: l.account_id,
        net: sum(l.delta),
    });
    accounts
        .exclude_join(frozen, \(a, f) -> a.id == f.account_id)
        .update_from_join(
            totals,
            \(a, t) -> a.id == t.account_id,
            \(a, t) -> a { balance: a.balance + (t.net ?? 0), prev: a.balance },
        )
        .returning(\a -> { id: a.id, balance: a.balance, prev: a.prev })
}

modify apply_cte_source() {
    let pos = ledger.filter(\l -> l.delta > 0);
    let doubled = pos.union_all(pos).group_by(:account_id, \l -> {
        account_id: l.account_id,
        bonus: sum(l.delta),
    });
    accounts
        .filter(\a -> a.id == 1)
        .update_from_join(
            doubled,
            \(a, d) -> a.id == d.account_id,
            \(a, d) -> a { balance: a.balance + (d.bonus ?? 0) },
        )
}

modify self_copy_from_next() {
    accounts.update_from_join(
        accounts,
        \(a, b) -> b.id == a.id + 1,
        \(a, b) -> a { prev: b.balance },
    )
}

modify swap_cols(target: int) {
    accounts
        .filter(\a -> a.id == target)
        .update(\a -> a { balance: a.prev, prev: a.balance })
        .returning(\a -> { balance: a.balance, prev: a.prev })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    let mut updated = runner
        .execute_mod_rows(&m, "apply_ledger_agg", vec![])
        .unwrap();
    updated.sort_by_key(|r| match r["id"] {
        Value::Scalar(SqliteScalar::Int(i)) => i,
        _ => 0,
    });
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0]["id"], s_int(1));
    assert_eq!(updated[0]["balance"], s_int(120));
    assert_eq!(updated[0]["prev"], s_int(100));
    assert_eq!(updated[1]["id"], s_int(2));
    assert_eq!(updated[1]["balance"], s_int(250));
    assert_eq!(updated[1]["prev"], s_int(200));

    // Account 1 gets +50 from doubled positive ledger (25 * 2) -> 170.
    let cte_exec = runner
        .execute_mod_with_sql(&m, "apply_cte_source", vec![])
        .unwrap();
    match cte_exec {
        ModExecution::Count { sql: Some(sql), affected } => {
            assert!(sql.contains("WITH "), "expected CTE in FROM subquery, got: {sql}");
            assert_eq!(affected, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Self update_from_join updates rows 1 and 2 (row 3 has no id=4).
    assert_eq!(
        runner.execute_mod_count(&m, "self_copy_from_next", vec![]).unwrap(),
        2
    );

    // Simultaneous swap on row 3 (balance=300, prev=3 -> balance=3, prev=300).
    let swapped = runner
        .execute_mod_rows(&m, "swap_cols", vec![s_int(3)])
        .unwrap();
    assert_eq!(swapped[0]["balance"], s_int(3));
    assert_eq!(swapped[0]["prev"], s_int(300));
}

#[test]
fn on_conflict_where1_composite_target_cte_and_returning() {
    let ddl = r#"
CREATE TABLE kv (
    ns TEXT NOT NULL,
    k TEXT NOT NULL,
    v INTEGER NOT NULL,
    PRIMARY KEY (ns, k)
);
CREATE TABLE incoming (
    ns TEXT NOT NULL,
    k TEXT NOT NULL,
    v INTEGER NOT NULL
);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch(
        "INSERT INTO kv VALUES ('a', 'x', 10);
         INSERT INTO incoming VALUES ('a', 'x', 5), ('a', 'y', 20);",
    )
    .unwrap();

    let src = r#"
import schema::kv;
import schema::incoming;

modify copy_plain() {
    kv.insert(incoming.filter(\i -> i.k == "none").map(\i -> { ns: i.ns, k: i.k, v: i.v }))
}

modify merge_cte() {
    let src = incoming.filter(\i -> i.v > 0);
    let dedup = src.union(src).map(\i -> { ns: i.ns, k: i.k, v: i.v });
    kv.insert(dedup)
        .on_conflict(:ns, :k, \(e, x) -> e { v: e.v + x.v })
        .returning(\r -> { ns: r.ns, k: r.k, v: r.v })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // Without `on_conflict`, `insert(rel)` must NOT emit `WHERE 1`.
    let plain = runner.execute_mod_with_sql(&m, "copy_plain", vec![]).unwrap();
    if let ModExecution::Count { sql: Some(sql), .. } = plain {
        assert!(!sql.contains("WHERE 1"), "unexpected WHERE 1: {sql}");
    } else {
        panic!("expected SQL");
    }

    // With `on_conflict`, `insert(rel)` emits `WHERE 1 ON CONFLICT` and handles CTE source + composite key.
    let merged = runner.execute_mod_with_sql(&m, "merge_cte", vec![]).unwrap();
    match merged {
        ModExecution::Rows { sql: Some(sql), mut rows } => {
            assert!(sql.contains("WHERE 1 ON CONFLICT"), "sql: {sql}");
            assert!(sql.contains("WITH "), "sql: {sql}");
            rows.sort_by_key(|r| match &r["k"] {
                Value::Scalar(SqliteScalar::Text(s)) => s.clone(),
                _ => String::new(),
            });
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["v"], s_int(15));
            assert_eq!(rows[1]["v"], s_int(20));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let upd_sql_check = r#"
import schema::kv;
type KvRow = { ns: text, k: text, v: int };
modify upsert_noop(ns: text, k: text, v: int, bump: bool) {
    var upd: \(KvRow, KvRow) -> KvRow = \(e, _x) -> e;
    if bump {
        upd = \(e, x) -> e { v: e.v + x.v };
    }
    kv.insert({ ns: ns, k: k, v: v })
        .on_conflict(:ns, :k, upd)
        .returning(\r -> { k: r.k, v: r.v })
}
"#;
    let mu = must_compile(upd_sql_check, &cat);
    let inserted_new = runner
        .execute_mod_with_sql(&mu, "upsert_noop", vec![s_text("a"), s_text("z"), s_int(1), s_bool(false)])
        .unwrap();
    match inserted_new {
        ModExecution::Rows { sql: Some(sql), rows } => {
            assert!(sql.contains("DO NOTHING"), "sql: {sql}");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["k"], s_text("z"));
        }
        other => panic!("unexpected: {other:?}"),
    }
    let skipped = runner
        .execute_mod_rows(&mu, "upsert_noop", vec![s_text("a"), s_text("z"), s_int(99), s_bool(false)])
        .unwrap();
    assert!(skipped.is_empty());
}

#[test]
fn on_conflict_insert_rel_into_table_named_src() {
    let ddl = r#"
CREATE TABLE _src (id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
CREATE TABLE staging (id INTEGER PRIMARY KEY, v INTEGER NOT NULL);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch("INSERT INTO _src VALUES (1, 10); INSERT INTO staging VALUES (1, 5), (2, 20);")
        .unwrap();
    let src = r#"
import schema::_src;
import schema::staging;
modify merge() {
    _src.insert(staging.map(\s -> { id: s.id, v: s.v }))
        .on_conflict(:id, \(e, x) -> e { v: e.v + x.v })
        .returning(\r -> { id: r.id, v: r.v })
}
"#;
    let m = must_compile(src, &cat);
    let mut rows = SqliteRunner::new(&conn)
        .execute_mod_rows(&m, "merge", vec![])
        .unwrap();
    rows.sort_by_key(|r| match r["id"] {
        Value::Scalar(SqliteScalar::Int(i)) => i,
        _ => 0,
    });
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["v"], s_int(15));
    assert_eq!(rows[1]["v"], s_int(20));
}

#[test]
fn default_values_explicit_unknown_dynamic_empty_updater_and_returning() {
    let ddl = r#"
CREATE TABLE auto_tbl (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    note TEXT DEFAULT 'fallback',
    cnt INTEGER NOT NULL DEFAULT 7,
    doubled INTEGER GENERATED ALWAYS AS (cnt * 2) VIRTUAL
);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    let src = r#"
import schema::auto_tbl;
type Row = { id: int, note: Maybe<text>, cnt: int, doubled: Maybe<int> };

modify ins_default() {
    auto_tbl.insert({})
}
modify ins_default_ret() {
    auto_tbl.insert({}).returning(\r -> { id: r.id, note: r.note, cnt: r.cnt, doubled: r.doubled })
}
modify ins_explicit_unknown() {
    auto_tbl.insert({ note: unknown }).returning(\r -> { id: r.id, note: r.note })
}
modify noop_ret(id: int, new_note: Maybe<text>) {
    var upd: \Row -> Row = \r -> r;
    if !is_unknown(new_note) {
        upd = \r -> r { note: new_note };
    }
    auto_tbl.filter(\r -> r.id == id).update(upd).returning(\r -> { id: r.id, note: r.note })
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    let d = runner.execute_mod_with_sql(&m, "ins_default", vec![]).unwrap();
    match d {
        ModExecution::Count { sql: Some(sql), affected } => {
            assert!(sql.contains("DEFAULT VALUES"), "sql: {sql}");
            assert_eq!(affected, 1);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let dr = runner.execute_mod_rows(&m, "ins_default_ret", vec![]).unwrap();
    assert_eq!(dr[0]["note"], s_text("fallback"));
    assert_eq!(dr[0]["cnt"], s_int(7));
    assert_eq!(dr[0]["doubled"], s_int(14));

    // `execute_mod_count` on a `returning` modify returns row count; `execute_mod_rows` on count errors.
    assert_eq!(runner.execute_mod_count(&m, "ins_default_ret", vec![]).unwrap(), 1);
    assert!(matches!(
        runner.execute_mod_rows(&m, "ins_default", vec![]),
        Err(SqliteError::Module(_))
    ));

    // Explicitly passing `unknown` inserts NULL, not `'fallback'`.
    let unk = runner
        .execute_mod_rows(&m, "ins_explicit_unknown", vec![])
        .unwrap();
    assert_eq!(unk[0]["note"], Value::Unknown);

    // Dynamic empty updater with `.returning(...)` returns `sql: None, rows: []`.
    let nr = runner
        .execute_mod_with_sql(&m, "noop_ret", vec![s_int(1), Value::Unknown])
        .unwrap();
    assert_eq!(
        nr,
        ModExecution::Rows {
            sql: None,
            rows: vec![]
        }
    );
}

#[test]
fn default_values_with_on_conflict_generates_valid_sql() {
    let ddl = "CREATE TABLE auto_tbl (id INTEGER PRIMARY KEY AUTOINCREMENT, note TEXT DEFAULT 'x');";
    let (conn, cat) = open_with_ddl(ddl);
    let m = must_compile(
        "import schema::auto_tbl;\nmodify ins() { auto_tbl.insert({}).on_conflict() }",
        &cat,
    );
    let count = SqliteRunner::new(&conn)
        .execute_mod_count(&m, "ins", vec![])
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn row_locking_rejected_at_compile_and_lowering_time() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY);";
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();

    for lock_call in [
        "lock_for_update()",
        "lock_for_update(nowait)",
        "lock_for_update(skip_locked)",
        "lock_for_share()",
        "lock_for_share(nowait)",
        "lock_for_share(skip_locked)",
    ] {
        let src = format!("query q() {{ schema::t.map(\\r -> {{ id: r.id }}).{lock_call} }}");
        let errs = compile(&src, &cat, &SqliteDialect).unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.contains("row locking")),
            "for `{lock_call}`, got: {errs:?}"
        );
    }

    let base_row = Type::Record(RecordType {
        fields: BTreeMap::from([("id".into(), Type::int())]),
    });
    for mode in [RowLockMode::Update, RowLockMode::Share] {
        for wait in [RowLockWait::Wait, RowLockWait::NoWait, RowLockWait::SkipLocked] {
            let graph = RelGraph {
                nodes: vec![RelNode {
                    id: RelId(0),
                    kind: RelNodeKind::Scan { table: "t".into() },
                    row_type: base_row.clone(),
                }],
                root: RelId(0),
                row_lock: Some(RowLock { mode, wait }),
            };
            let err = SqliteDialect.lower_to_sql(&graph, &[]).unwrap_err();
            assert!(err.0.contains("row-level locking"), "got: {}", err.0);
        }
    }
}

#[test]
fn direct_lowering_error_paths() {
    let base_row = Type::Record(RecordType {
        fields: BTreeMap::from([("id".into(), Type::int())]),
    });
    let mk_filter = |pred: ScalarIr| RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: base_row.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Filter {
                    input: RelId(0),
                    row: RowId(0),
                    pred,
                },
                row_type: base_row.clone(),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };

    // Unbound row.
    let g_unbound = mk_filter(ScalarIr {
        kind: ScalarIrKind::Col {
            row: RowId(99),
            field: "id".into(),
        },
        ty: Type::bool(),
    });
    assert!(SqliteDialect.lower_to_sql(&g_unbound, &[]).unwrap_err().0.contains("unbound row"));

    // Unexpected BinOp::In.
    let g_bin_in = mk_filter(ScalarIr {
        kind: ScalarIrKind::Binary {
            op: BinOp::In,
            left: Box::new(scalar_lit(Literal::Int(1), Type::int())),
            right: Box::new(scalar_lit(Literal::Int(1), Type::int())),
        },
        ty: Type::bool(),
    });
    assert!(SqliteDialect.lower_to_sql(&g_bin_in, &[]).unwrap_err().0.contains("BinOp::In"));

    // Missing param shape for InParam.
    let g_in_param = mk_filter(ScalarIr {
        kind: ScalarIrKind::InParam {
            expr: Box::new(scalar_lit(Literal::Int(1), Type::int())),
            param: 0,
        },
        ty: Type::bool(),
    });
    assert!(SqliteDialect.lower_to_sql(&g_in_param, &[]).unwrap_err().0.contains("param shape"));

    // Non-list param shape for InParam.
    assert!(SqliteDialect
        .lower_to_sql(&g_in_param, &[ParamShape::Scalar])
        .unwrap_err()
        .0
        .contains("list param shape"));

    // Unsupported cast target.
    let g_cast = mk_filter(ScalarIr {
        kind: ScalarIrKind::Cast {
            expr: Box::new(scalar_lit(Literal::Int(1), Type::int())),
            target: ScalarType::new("uuid"),
        },
        ty: Type::scalar("uuid"),
    });
    assert!(SqliteDialect.lower_to_sql(&g_cast, &[]).unwrap_err().0.contains("CAST"));

    // Window function outside window context.
    let g_win = mk_filter(ScalarIr {
        kind: ScalarIrKind::WindowCall {
            kind: WindowFnKind::RowNumber,
            args: vec![],
        },
        ty: Type::int(),
    });
    assert!(SqliteDialect
        .lower_to_sql(&g_win, &[])
        .unwrap_err()
        .0
        .contains("outside window context"));

    // filter_join missing predicate.
    let g_fj = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: base_row.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Filter,
                    left: RelId(0),
                    right: RelId(0),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: None,
                    proj: None,
                    merged_keys: vec![],
                },
                row_type: base_row.clone(),
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    assert!(SqliteDialect
        .lower_to_sql(&g_fj, &[])
        .unwrap_err()
        .0
        .contains("missing predicate"));

    let base_rec = RecordType {
        fields: BTreeMap::from([("id".into(), Type::int())]),
    };

    // Direct InsertMany with empty rows returns Ok(None).
    let plan_empty = ModPlan {
        table: "t".into(),
        row_type: base_rec.clone(),
        generated: Default::default(),
        kind: ModPlanKind::InsertMany {
            columns: vec!["id".into()],
            rows: vec![],
            on_conflict: None,
        },
        returning: None,
    };
    assert!(SqliteDialect.lower_mod_to_sql(&plan_empty, &[]).unwrap().is_none());

    // Direct Update with empty assignments returns Ok(None).
    let plan_noop = ModPlan {
        table: "t".into(),
        row_type: base_rec,
        generated: Default::default(),
        kind: ModPlanKind::Update {
            predicates: vec![],
            exists_filters: vec![],
            from: None,
            assignments: vec![],
            row: RowId(0),
        },
        returning: None,
    };
    assert!(SqliteDialect.lower_mod_to_sql(&plan_noop, &[]).unwrap().is_none());
}

// ============================================================================
// explain_query_plans
// ============================================================================

#[test]
fn explain_query_plans_memory_file_prefix_params_and_errors() {
    let ddl = "CREATE TABLE u (id INTEGER PRIMARY KEY, email TEXT NOT NULL);
               CREATE INDEX idx_u_email ON u(email);";

    let q_scan = SqlQuery {
        sql: "SELECT id FROM u".into(),
        param_bindings: vec![],
    };
    let q_idx = SqlQuery {
        sql: "SELECT id FROM u WHERE email = ?1".into(),
        param_bindings: vec![ParamBinding::Whole(0)],
    };
    let q_in = SqlQuery {
        sql: "SELECT id FROM u WHERE id IN (?1, ?2)".into(),
        param_bindings: vec![
            ParamBinding::ListElem { param: 0, index: 0 },
            ParamBinding::ListElem { param: 0, index: 1 },
        ],
    };
    let q_union = SqlQuery {
        sql: "SELECT id FROM u UNION SELECT id FROM u".into(),
        param_bindings: vec![],
    };
    let q_const = SqlQuery {
        sql: "SELECT 1".into(),
        param_bindings: vec![],
    };

    let p_email = [ParamValue::Scalar(SqliteScalar::Text("a@b.c".into()))];
    let p_list = [ParamValue::List(vec![Some(SqliteScalar::Int(1)), None])];

    // Empty slice -> empty result.
    assert_eq!(explain_query_plans(None, None, &[]).unwrap(), Vec::<Vec<String>>::new());

    // `None` with `None` DDL.
    let c = explain_query_plans(None, None, &[(&q_const, &[])]).unwrap();
    assert_eq!(c.len(), 1);
    assert!(c[0][0].starts_with("|--"));

    // Multiple statements in memory with DDL.
    let plans = explain_query_plans(
        None,
        Some(ddl),
        &[
            (&q_scan, &[]),
            (&q_idx, &p_email),
            (&q_in, &p_list),
            (&q_union, &[]),
        ],
    )
    .unwrap();
    assert_eq!(plans.len(), 4);
    assert!(plans[0].iter().any(|l| l.contains("SCAN")), "{:?}", plans[0]);
    assert!(plans[1].iter().any(|l| l.contains("idx_u_email")), "{:?}", plans[1]);
    assert!(plans[2].iter().any(|l| l.contains("SEARCH")), "{:?}", plans[2]);
    // Compound UNION has nested indented children.
    assert!(plans[3].iter().any(|l| l.starts_with("   |--")), "{:?}", plans[3]);

    // `:memory:` and `sqlite://:memory:`.
    assert_eq!(
        explain_query_plans(Some(":memory:"), Some(ddl), &[(&q_scan, &[])])
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        explain_query_plans(Some("sqlite://:memory:"), Some(ddl), &[(&q_scan, &[])])
            .unwrap()
            .len(),
        1
    );

    // Real file (plain path and `sqlite://` prefix).
    let path = unique_temp_db_path("explain");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(ddl).unwrap();
    }
    let path_str = path.to_str().unwrap();
    let uri = format!("sqlite://{path_str}");
    let f1 = explain_query_plans(Some(path_str), None, &[(&q_idx, &p_email)]).unwrap();
    let f2 = explain_query_plans(Some(&uri), None, &[(&q_idx, &p_email)]).unwrap();
    assert_eq!(f1, f2);
    assert!(f1[0].iter().any(|l| l.contains("idx_u_email")));
    let _ = std::fs::remove_file(&path);

    // Nonexistent file errors (opened read-only).
    assert!(matches!(
        explain_query_plans(Some("/tmp/definitely_missing_rpcql_sqlite.db"), None, &[(&q_const, &[])]),
        Err(SqliteError::Sqlite(_))
    ));

    // Invalid SQL and invalid DDL.
    let bad_q = SqlQuery {
        sql: "SELECT FROM WHERE".into(),
        param_bindings: vec![],
    };
    assert!(matches!(
        explain_query_plans(None, None, &[(&bad_q, &[])]),
        Err(SqliteError::Sqlite(_))
    ));
    assert!(matches!(
        explain_query_plans(None, Some("BAD DDL"), &[(&q_const, &[])]),
        Err(SqliteError::Sqlite(_))
    ));

    // Whole binding pointing to a list param errors.
    let bad_bind = SqlQuery {
        sql: "SELECT ?1".into(),
        param_bindings: vec![ParamBinding::Whole(0)],
    };
    assert!(matches!(
        explain_query_plans(None, None, &[(&bad_bind, &p_list)]),
        Err(SqliteError::Dialect(_))
    ));
}

// ============================================================================
// decode_args_json
// ============================================================================

#[test]
fn decode_args_json_scalars_blobs_lists_tuples_and_errors() {
    let cat = Catalog::new();
    let m = must_compile(
        r#"
query q(b: bool, i: int, r: real, t: text, bl: blob, opt: Maybe<int>, xs: List<int>, pair: (int, text)) -> int {
    0
}
"#,
        &cat,
    );
    let params = &m.queries[0].named_params;

    let decoded = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([true, -42, 3, "hi", "  aGVs\nbG8= ", null, [1, 2], [7, "ok"]]),
    )
    .unwrap();
    assert_eq!(decoded[0], s_bool(true));
    assert_eq!(decoded[1], s_int(-42));
    assert_eq!(decoded[2], s_real(3.0));
    assert_eq!(decoded[3], s_text("hi"));
    assert_eq!(decoded[4], s_blob(b"hello"));
    assert_eq!(decoded[5], Value::Unknown);
    assert_eq!(decoded[6], Value::List(vec![s_int(1), s_int(2)]));
    assert_eq!(decoded[7], Value::Tuple(vec![s_int(7), s_text("ok")]));

    // Hex blob, empty blob, present Maybe, null List -> empty List.
    let decoded2 = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([false, 0, 1.5, "", "\\x0aFF", 9, null, [0, ""]]),
    )
    .unwrap();
    assert_eq!(decoded2[4], s_blob(&[0x0a, 0xff]));
    assert_eq!(decoded2[5], s_int(9));
    assert_eq!(decoded2[6], Value::List(vec![]));

    // Empty hex and base64.
    let bl_only = vec![("bl".into(), Type::scalar("blob"))];
    assert_eq!(
        decode_args_json(&m, "query", "b", &bl_only, &serde_json::json!([""])).unwrap(),
        vec![s_blob(&[])]
    );
    assert_eq!(
        decode_args_json(&m, "query", "b", &bl_only, &serde_json::json!(["\\x"])).unwrap(),
        vec![s_blob(&[])]
    );

    // Top-level shape & arity errors.
    assert!(decode_args_json(&m, "query", "q", params, &serde_json::json!({})).is_err());
    let arity = decode_args_json(&m, "modify", "my_mod", params, &serde_json::json!([true]))
        .unwrap_err();
    assert!(arity.contains("modify `my_mod`"), "{arity}");
    assert!(arity.contains("expects 8"), "{arity}");

    // Type/nullability/blob errors.
    let check_err = |ty: Type, val: serde_json::Value| {
        let p = vec![("x".into(), ty)];
        assert!(
            decode_args_json(&m, "query", "e", &p, &serde_json::json!([val])).is_err(),
            "expected error for {p:?} = {val}"
        );
    };
    check_err(Type::int(), serde_json::json!(null));
    check_err(Type::int(), serde_json::json!("12"));
    check_err(Type::int(), serde_json::json!(1.5));
    check_err(Type::int(), serde_json::json!(1.0));
    check_err(Type::int(), serde_json::json!(true));
    check_err(Type::int(), serde_json::json!(u64::MAX));
    check_err(Type::bool(), serde_json::json!(1));
    check_err(Type::bool(), serde_json::json!("true"));
    check_err(Type::scalar("real"), serde_json::json!("1.5"));
    check_err(Type::scalar("text"), serde_json::json!(123));
    check_err(Type::scalar("blob"), serde_json::json!(123));
    check_err(Type::scalar("blob"), serde_json::json!("\\x123"));
    check_err(Type::scalar("blob"), serde_json::json!("\\xzz"));
    check_err(Type::scalar("blob"), serde_json::json!("abc"));
    check_err(Type::scalar("blob"), serde_json::json!("ab$d"));
    check_err(Type::Tuple(vec![Type::int(), Type::int()]), serde_json::json!([1]));
    check_err(Type::Tuple(vec![Type::int()]), serde_json::json!(1));
    check_err(Type::List(Box::new(Type::int())), serde_json::json!(123));
}

#[test]
fn decode_args_json_rejects_invalid_base64_padding() {
    let m = must_compile("query q() -> int { 0 }", &Catalog::new());
    let p = vec![("bl".into(), Type::scalar("blob"))];
    for bad in ["====", "A===", "=AAA", "AA=A", "AA==AA=="] {
        let res = decode_args_json(&m, "query", "q", &p, &serde_json::json!([bad]));
        assert!(res.is_err(), "expected invalid base64 `{bad}` to be rejected, got: {res:?}");
    }
}

#[test]
fn decode_args_json_generic_structs_and_enums() {
    let m = must_compile(
        r#"
struct Boxed<T> {
    value: T,
    note: Maybe<text>,
}
enum Either<L, R> {
    Empty,
    Left(L),
    Both(L, R),
    Named { right: R, tag: Maybe<text> },
}
query q(b: Boxed<int>, e: Either<int, text>) -> int { 0 }
"#,
        &Catalog::new(),
    );
    let params = &m.queries[0].named_params;

    // Omitted optional field on struct, unit enum.
    let v = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([{ "value": 5 }, "Empty"]),
    )
    .unwrap();
    match &v[0] {
        Value::Struct { fields, .. } => {
            assert_eq!(fields["value"], s_int(5));
            assert_eq!(fields["note"], Value::Unknown);
        }
        other => panic!("unexpected: {other:?}"),
    }
    assert!(matches!(&v[1], Value::Enum { variant, payload: EnumPayload::Unit, .. } if variant == "Empty"));

    // Single-tuple, multi-tuple, and struct enum variants (with omitted optional field).
    let v1 = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([{ "value": 1, "note": "n" }, { "Left": 9 }]),
    )
    .unwrap();
    assert!(matches!(&v1[1], Value::Enum { variant, payload: EnumPayload::Tuple(ts), .. } if variant == "Left" && ts == &vec![s_int(9)]));

    let v2 = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([{ "value": 1 }, { "Both": [2, "two"] }]),
    )
    .unwrap();
    assert!(matches!(&v2[1], Value::Enum { variant, payload: EnumPayload::Tuple(ts), .. } if variant == "Both" && ts == &vec![s_int(2), s_text("two")]));

    let v3 = decode_args_json(
        &m,
        "query",
        "q",
        params,
        &serde_json::json!([{ "value": 1 }, { "Named": { "right": "r" } }]),
    )
    .unwrap();
    match &v3[1] {
        Value::Enum {
            variant,
            payload: EnumPayload::Struct(fs),
            ..
        } => {
            assert_eq!(variant, "Named");
            assert_eq!(fs["right"], s_text("r"));
            assert_eq!(fs["tag"], Value::Unknown);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Error cases.
    let e_param = vec![params[1].clone()];
    let b_param = vec![params[0].clone()];
    assert!(decode_args_json(&m, "query", "q", &b_param, &serde_json::json!([{}])).is_err());
    assert!(decode_args_json(&m, "query", "q", &b_param, &serde_json::json!([42])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!(["NoSuch"])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!(["Left"])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!([{}])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!([{"Left": 1, "Empty": null}])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!([{"Both": [1]}])).is_err());
    assert!(decode_args_json(&m, "query", "q", &e_param, &serde_json::json!([{"Named": {}}])).is_err());
}

// ============================================================================
// run_test_plan: isolation, filtering, inheritance, and error reporting
// ============================================================================

#[test]
fn run_test_plan_filtering_inheritance_and_isolation() {
    let ddl = r#"
CREATE TABLE items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL DEFAULT 'def'
);
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();

    let extra_suite = r#"
suite sub {
    db root {
        items { { id: 1, name: "r" } }
    }
    test in_extra() using root {
        assert_eq(1, 1);
    }
}
"#;
    let entry = r#"
import schema::items;
query count_all() {
    items.aggregate(\_ -> { c: count() }).one()
}
modify add_item(name: text) {
    items.insert({ name: name }).returning(\i -> { id: i.id })
}
suite main_s {
    import extra::sub::root;
    db mid from root {
        items { { id: 2, name: "m" } }
    }
    db leaf from mid {
        items { { id: 3, name: "l" } }
    }

    test inherits_three_levels() using leaf {
        assert_eq(count_all().c, 3);
        seed items { {} };
        assert_eq(count_all().c, 4);
    }

    test param_isolation(tag: text) using root {
        let rows = add_item(tag);
        assert_eq(rows, [{ id: 2 }]);
        assert_eq(count_all().c, 2);
    } params {
        "first_case": "a",
        "second_case": "b",
    }

    test mutate_then_fail() using root {
        let _ = add_item("dirty");
        assert(false, "boom after mutate");
    }

    test clean_after_failure() using root {
        assert_eq(count_all().c, 1);
    }
}
"#;
    let plan = must_compile_tests(
        entry,
        vec![(vec!["extra".into()], extra_suite.into())],
        &cat,
    );

    // Filter by case label.
    let f_case = run_test_plan(&plan, ddl, Some("second_case")).unwrap();
    assert_eq!(f_case.passed, 1);
    assert_eq!(f_case.failed, 0);
    assert_eq!(f_case.outcomes[0].full_name, "main_s::param_isolation [second_case]");

    // Filter by imported module prefix.
    let f_mod = run_test_plan(&plan, ddl, Some("extra::sub")).unwrap();
    assert_eq!(f_mod.passed, 1);
    assert_eq!(f_mod.outcomes[0].full_name, "extra::sub::in_extra");

    // Filter matching nothing.
    let f_none = run_test_plan(&plan, ddl, Some("no_such_test")).unwrap();
    assert_eq!(f_none.passed, 0);
    assert_eq!(f_none.failed, 0);
    assert!(f_none.outcomes.is_empty());

    // Full run verifies 3-level inheritance, empty default seed, param isolation (including AUTOINCREMENT),
    // and rollback after failed test.
    let all = run_test_plan(&plan, ddl, None).unwrap();
    assert_eq!(all.passed, 5, "{:#?}", all.outcomes);
    assert_eq!(all.failed, 1, "{:#?}", all.outcomes);
    let fail = all.outcomes.iter().find(|o| o.error.is_some()).unwrap();
    assert_eq!(fail.full_name, "main_s::mutate_then_fail");
    assert!(fail.error.as_deref().unwrap().contains("boom after mutate"));
}

#[test]
fn run_test_plan_filter_skips_failing_param_in_unmatched_test() {
    let ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY);";
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let entry = r#"
suite s {
    test good() {
        assert(true);
    }
    test broken_params(x: int) {
        assert_eq(x, 1);
    } params {
        "div_zero": 1 / 0,
    }
}
"#;
    let plan = must_compile_tests(entry, vec![], &cat);
    let res = run_test_plan(&plan, ddl, Some("good"));
    assert!(
        res.is_ok(),
        "filtering to `good` should not abort on filtered-out `broken_params`: {res:?}"
    );
    assert_eq!(res.unwrap().passed, 1);
}

#[test]
fn run_test_plan_error_reporting_for_ddl_seed_and_params() {
    let ddl = r#"
CREATE TABLE p (id INTEGER PRIMARY KEY);
CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER NOT NULL REFERENCES p(id));
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();

    // Invalid DDL passed to `run_test_plan`.
    let p_ok = must_compile_tests("suite s { test t() { assert(true); } }", vec![], &cat);
    let err = run_test_plan(&p_ok, "INVALID DDL", None).unwrap_err();
    assert!(err.contains("DDL"), "{err}");

    // FK violation during `db` seeding (`PRAGMA foreign_keys = ON`).
    let p_fk = must_compile_tests(
        "suite s { db bad { c { { id: 1, pid: 999 } } } test t() using bad { assert(true); } }",
        vec![],
        &cat,
    );
    let err = run_test_plan(&p_fk, ddl, None).unwrap_err();
    assert!(err.contains("failed to seed `c`"), "{err}");

    // Runtime error in `db` seed expression.
    let p_seed_eval = must_compile_tests(
        "suite s { db bad { p { { id: 1 / 0 } } } test t() using bad { assert(true); } }",
        vec![],
        &cat,
    );
    let err = run_test_plan(&p_seed_eval, ddl, None).unwrap_err();
    assert!(err.contains("seed expression") && err.contains("bad"), "{err}");

    // Runtime error in `params` expression.
    let p_param_eval = must_compile_tests(
        "suite s { test t(x: int) { assert_eq(x, 1); } params { \"oops\": 1 / 0 } }",
        vec![],
        &cat,
    );
    let err = run_test_plan(&p_param_eval, ddl, None).unwrap_err();
    assert!(err.contains("oops") && err.contains("s::t"), "{err}");

    // Assertion failures are captured as failed outcomes (not top-level Err).
    let p_asserts = must_compile_tests(
        r#"
query ok_q() { schema::p.map(\r -> { id: r.id }) }
suite s {
    test bag_fail() { assert_bag_eq([1, 1], [1, 2]); }
    test err_fail() { assert_err(ok_q()); }
    test ne_fail() { assert_ne(1, 1); }
}
"#,
        vec![],
        &cat,
    );
    let summary = run_test_plan(&p_asserts, ddl, None).unwrap();
    assert_eq!(summary.passed, 0);
    assert_eq!(summary.failed, 3);
}

// ============================================================================
// execute_value / execute_value_typed composite, enum, cardinality edge cases
// ============================================================================

#[test]
fn execute_value_and_typed_cardinality_scalars_and_order() {
    let ddl = r#"
CREATE TABLE t1 (id INTEGER PRIMARY KEY, b BLOB NOT NULL);
CREATE TABLE t2 (id INTEGER PRIMARY KEY);
CREATE TABLE t3 (id INTEGER PRIMARY KEY);
"#;
    let (conn, cat) = open_with_ddl(ddl);
    conn.execute_batch(
        "INSERT INTO t1 VALUES (1, X'6162'), (2, X'6364');
         INSERT INTO t2 VALUES (10);",
    )
    .unwrap();

    let src = r#"
import schema::t1;
import schema::t2;
import schema::t3;

enum E {
    Pair(First<{ id: int }>, rel { id: int }),
    Obj { second: One<{ id: int }>, first: rel { id: int } },
}

query scalar_only() -> (int, text, bool, ()) {
    (42, "hi", true, ())
}
query blob_row() -> One<{ id: int, b: blob }> {
    t1.filter(\r -> r.id == 1).map(\r -> { id: r.id, b: r.b }).one()
}
query one_zero() -> One<{ id: int }> {
    t3.map(\r -> { id: r.id }).one()
}
query one_many() -> One<{ id: int }> {
    t1.map(\r -> { id: r.id }).one()
}
query first_many() -> First<{ id: int }> {
    t1.sort(:id asc).map(\r -> { id: r.id }).first()
}
query first_zero() -> First<{ id: int }> {
    t3.map(\r -> { id: r.id }).first()
}
query maybe_rel(load: bool) {
    if load { t2.map(\r -> { id: r.id }) } else { unknown }
}
query list_of_rels() -> List<rel { id: int }> {
    [
        t2.map(\r -> { id: r.id }),
        t3.map(\r -> { id: r.id }),
    ]
}
query enum_order_tuple() -> E {
    E::Pair(
        t2.map(\r -> { id: r.id }).first(),
        t3.map(\r -> { id: r.id }),
    )
}
query enum_order_struct() -> E {
    E::Obj {
        first: t3.map(\r -> { id: r.id }),
        second: t2.map(\r -> { id: r.id }).one(),
    }
}
"#;
    let m = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // Scalar/unit tuple runs 0 SQL queries.
    let (sqls, sv) = runner.execute_value_with_sql(&m, "scalar_only", vec![]).unwrap();
    assert!(sqls.is_empty());
    assert_eq!(sv, serde_json::json!([42, "hi", true, null]));
    assert_eq!(
        runner.execute_value_typed(&m, "scalar_only", vec![]).unwrap(),
        Value::Tuple(vec![s_int(42), s_text("hi"), s_bool(true), Value::Unit])
    );

    // Blob is base64 in JSON (`"ab"` -> `"YWI="`), raw bytes in typed.
    assert_eq!(
        runner.execute_value(&m, "blob_row", vec![]).unwrap(),
        serde_json::json!({ "id": 1, "b": "YWI=" })
    );
    match runner.execute_value_typed(&m, "blob_row", vec![]).unwrap() {
        Value::Record(r) => assert_eq!(r["b"], s_blob(b"ab")),
        other => panic!("unexpected: {other:?}"),
    }

    // `one()` errors on 0 rows and >1 rows in both JSON and typed APIs.
    assert!(runner.execute_value(&m, "one_zero", vec![]).unwrap_err().to_string().contains("got 0"));
    assert!(runner.execute_value_typed(&m, "one_zero", vec![]).unwrap_err().to_string().contains("got 0"));
    assert!(runner.execute_value(&m, "one_many", vec![]).unwrap_err().to_string().contains("more than 1"));
    assert!(runner.execute_value_typed(&m, "one_many", vec![]).unwrap_err().to_string().contains("more than 1"));

    // `first()` on multiple rows returns first; on 0 rows returns null / Unknown.
    assert_eq!(
        runner.execute_value(&m, "first_many", vec![]).unwrap(),
        serde_json::json!({ "id": 1 })
    );
    assert_eq!(runner.execute_value(&m, "first_zero", vec![]).unwrap(), serde_json::Value::Null);
    assert_eq!(runner.execute_value_typed(&m, "first_zero", vec![]).unwrap(), Value::Unknown);

    // `Maybe<rel R>` when present runs 1 SQL.
    let (msql, mval) = runner
        .execute_value_with_sql(&m, "maybe_rel", vec![s_bool(true)])
        .unwrap();
    assert_eq!(msql.len(), 1);
    assert_eq!(mval, serde_json::json!([{ "id": 10 }]));

    // List of relations preserves index order `0..n`.
    let (lsql, lval) = runner.execute_value_with_sql(&m, "list_of_rels", vec![]).unwrap();
    assert_eq!(lsql.len(), 2);
    assert!(lsql[0].contains("\"t2\""));
    assert!(lsql[1].contains("\"t3\""));
    assert_eq!(lval, serde_json::json!([[{ "id": 10 }], []]));

    // Enum tuple variant executes left-to-right.
    let (etsql, etval) = runner
        .execute_value_with_sql(&m, "enum_order_tuple", vec![])
        .unwrap();
    assert_eq!(etsql.len(), 2);
    assert!(etsql[0].contains("\"t2\""));
    assert!(etsql[1].contains("\"t3\""));
    assert_eq!(etval, serde_json::json!({ "Pair": [{ "id": 10 }, []] }));

    // Enum struct variant executes in declaration order (`second` before `first`).
    let (essql, esval) = runner
        .execute_value_with_sql(&m, "enum_order_struct", vec![])
        .unwrap();
    assert_eq!(essql.len(), 2);
    assert!(essql[0].contains("\"t2\""));
    assert!(essql[1].contains("\"t3\""));
    assert_eq!(
        esval,
        serde_json::json!({ "Obj": { "second": { "id": 10 }, "first": [] } })
    );

    // Unknown query / modify and calling `execute` on a `One<R>` query.
    assert!(runner.execute_value(&m, "nope", vec![]).is_err());
    assert!(runner.execute_mod_count(&m, "nope", vec![]).is_err());
    assert!(runner.execute(&m, "one_zero", vec![]).is_err());
}

#[test]
fn execute_value_non_finite_real_behavior() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let m = must_compile(
        r#"
query inf_q() -> real {
    cast("inf", real)
}
"#,
        &Catalog::new(),
    );
    // `sqlite_scalar_to_json` maps non-finite floats to JSON null (unlike FFI `encode_rows_json` which errors).
    let val = SqliteRunner::new(&conn)
        .execute_value(&m, "inf_q", vec![])
        .unwrap();
    assert_eq!(val, serde_json::Value::Null);
}

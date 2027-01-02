use rpcql_core::{
    AggKind, BinOp, Capabilities, Catalog, Dialect, FORMAT_VERSION, HostRuntime, JoinKind, Literal,
    ModExistsFilter, ModPlan, ModPlanKind, OnConflictAction, OnConflictClause, ParamBinding,
    ParamShape, RecordType, RelGraph, RelId, RelNode, RelNodeKind, ReturningClause, RowCardinality,
    RowId, RowLock, RowLockMode, RowLockWait, ScalarIr, ScalarIrKind, ScalarType, SchemaMismatch,
    TableSchema, Type, UnOp, WindowFnKind,
};
use rpcql_interp::{Budgets, Value};
use rpcql_mysql::ffi::{
    RpcqlMysqlModule, rpcql_mysql_module_free, rpcql_mysql_module_load,
    rpcql_mysql_plan_mod_json, rpcql_mysql_plan_query_json, rpcql_mysql_plan_query_value_json,
    rpcql_mysql_string_free, rpcql_mysql_verify_schema_json,
};
use rpcql_mysql::runtime::{decode_args_json, decode_value_json};
use rpcql_mysql::sql::{lower, lower_mod, quote_ident};
use rpcql_mysql::{
    MYSQL_INTROSPECT_SQL, MariadbDialect, MysqlColumnInfo, MysqlDialect, MysqlError,
    MysqlParamJson, MysqlPlanner, MysqlRuntime, MysqlScalar, PlannedQuerySlot, PlannedQueryValue,
    PlannedSql, REL_SLOT_KEY, attach_full_schema_hint, catalog_from_mysql_columns,
    verify_module_mysql_schema, verify_mysql_schema,
};
use serde_json::json;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::ptr;

fn st(name: &str) -> ScalarType {
    ScalarType::new(name)
}

fn col_info(
    table: &str,
    column: &str,
    data_type: &str,
    column_type: &str,
    not_null: bool,
) -> MysqlColumnInfo {
    MysqlColumnInfo {
        table: table.to_string(),
        column: column.to_string(),
        data_type: data_type.to_string(),
        column_type: column_type.to_string(),
        not_null,
    }
}

fn count_placeholders(sql: &str) -> usize {
    sql.bytes().filter(|&b| b == b'?').count()
}

fn parse_mysql_sql(sql: &str) -> Result<Vec<sqlparser::ast::Statement>, sqlparser::parser::ParserError> {
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::MySqlDialect {}, sql)
}

fn simple_scan_graph(table: &str, row_lock: Option<RowLock>) -> RelGraph {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    RelGraph {
        nodes: vec![RelNode {
            id: RelId(0),
            kind: RelNodeKind::Scan {
                table: table.to_string(),
            },
            row_type: Type::Record(RecordType::new(fields)),
        }],
        root: RelId(0),
        row_lock,
    }
}

// ============================================================================
// DDL parsing
// ============================================================================

#[test]
fn ddl_maps_all_mysql_scalar_and_unsigned_types() {
    let ddl = r#"
CREATE TABLE all_types (
    c_bool BOOL NOT NULL,
    c_boolean BOOLEAN NOT NULL,
    c_ti TINYINT NOT NULL,
    c_ti1 TINYINT(1) NOT NULL,
    c_ti4 TINYINT(4) NOT NULL,
    c_si SMALLINT NOT NULL,
    c_mi MEDIUMINT NOT NULL,
    c_i INT NOT NULL,
    c_int INTEGER NOT NULL,
    c_bi BIGINT NOT NULL,
    c_bit1 BIT(1) NOT NULL,
    c_bit8 BIT(8) NOT NULL,
    c_ti_u TINYINT UNSIGNED NOT NULL,
    c_si_u SMALLINT UNSIGNED NOT NULL,
    c_mi_u MEDIUMINT UNSIGNED NOT NULL,
    c_i_u INT UNSIGNED NOT NULL,
    c_bi_u BIGINT UNSIGNED NOT NULL,
    c_fl FLOAT NOT NULL,
    c_real REAL NOT NULL,
    c_dbl DOUBLE NOT NULL,
    c_dp DOUBLE PRECISION NOT NULL,
    c_dec DECIMAL(10, 2) NOT NULL,
    c_num NUMERIC(12, 4) NOT NULL,
    c_dec_short DEC(8, 2) NOT NULL,
    c_ch CHAR(4) NOT NULL,
    c_vc VARCHAR(64) NOT NULL,
    c_tt TINYTEXT NOT NULL,
    c_tx TEXT NOT NULL,
    c_mt MEDIUMTEXT NOT NULL,
    c_lt LONGTEXT NOT NULL,
    c_en ENUM('a', 'b') NOT NULL,
    c_set SET('x', 'y') NOT NULL,
    c_bin BINARY(16) NOT NULL,
    c_vbin VARBINARY(64) NOT NULL,
    c_tb TINYBLOB NOT NULL,
    c_b BLOB NOT NULL,
    c_mb MEDIUMBLOB NOT NULL,
    c_lb LONGBLOB NOT NULL,
    c_d DATE NOT NULL,
    c_tm TIME NOT NULL,
    c_tm6 TIME(6) NOT NULL,
    c_dt DATETIME NOT NULL,
    c_dt6 DATETIME(6) NOT NULL,
    c_ts TIMESTAMP NOT NULL,
    c_ts6 TIMESTAMP(6) NOT NULL,
    c_j JSON NOT NULL,
    c_y YEAR NOT NULL
);
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("all_types").unwrap();
    for (col, expected) in [
        ("c_bool", Type::bool()),
        ("c_boolean", Type::bool()),
        ("c_ti", Type::int()),
        ("c_ti1", Type::bool()),
        ("c_ti4", Type::int()),
        ("c_si", Type::int()),
        ("c_mi", Type::int()),
        ("c_i", Type::int()),
        ("c_int", Type::int()),
        ("c_bi", Type::int()),
        ("c_bit1", Type::int()),
        ("c_bit8", Type::int()),
        ("c_ti_u", Type::int()),
        ("c_si_u", Type::int()),
        ("c_mi_u", Type::int()),
        ("c_i_u", Type::int()),
        ("c_bi_u", Type::int()),
        ("c_fl", Type::scalar("float8")),
        ("c_real", Type::scalar("float8")),
        ("c_dbl", Type::scalar("float8")),
        ("c_dp", Type::scalar("float8")),
        ("c_dec", Type::scalar("numeric")),
        ("c_num", Type::scalar("numeric")),
        ("c_dec_short", Type::scalar("numeric")),
        ("c_ch", Type::scalar("text")),
        ("c_vc", Type::scalar("text")),
        ("c_tt", Type::scalar("text")),
        ("c_tx", Type::scalar("text")),
        ("c_mt", Type::scalar("text")),
        ("c_lt", Type::scalar("text")),
        ("c_en", Type::scalar("text")),
        ("c_set", Type::scalar("text")),
        ("c_bin", Type::scalar("blob")),
        ("c_vbin", Type::scalar("blob")),
        ("c_tb", Type::scalar("blob")),
        ("c_b", Type::scalar("blob")),
        ("c_mb", Type::scalar("blob")),
        ("c_lb", Type::scalar("blob")),
        ("c_d", Type::scalar("date")),
        ("c_tm", Type::scalar("time")),
        ("c_tm6", Type::scalar("time")),
        ("c_dt", Type::scalar("datetime")),
        ("c_dt6", Type::scalar("datetime")),
        ("c_ts", Type::scalar("timestamp")),
        ("c_ts6", Type::scalar("timestamp")),
        ("c_j", Type::scalar("json")),
        ("c_y", Type::int()),
    ] {
        assert_eq!(t.columns.get(col), Some(&expected), "column {col}");
    }

    // MariadbDialect shares the exact same DDL loader.
    let maria_cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
    assert_eq!(cat.tables, maria_cat.tables);
}

#[test]
fn ddl_maps_integer_unsigned_and_int248_unsigned_to_int() {
    let ddl = r#"
CREATE TABLE u (
    a INTEGER UNSIGNED NOT NULL,
    b INT2 UNSIGNED NOT NULL,
    c INT4 UNSIGNED NOT NULL,
    d INT8 UNSIGNED NOT NULL
);
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("u").unwrap();
    for col in ["a", "b", "c", "d"] {
        assert_eq!(t.columns.get(col), Some(&Type::int()), "column {col}");
    }
}

#[test]
fn ddl_tinyint_1_unsigned_matches_live_schema_introspection() {
    let ddl = "CREATE TABLE flags (id BIGINT PRIMARY KEY, enabled TINYINT(1) UNSIGNED NOT NULL);";
    let expected = MysqlDialect.load_schema_ddl(ddl).unwrap();
    // Live MySQL/MariaDB reports data_type="tinyint", column_type="tinyint(1) unsigned".
    let live = vec![
        col_info("flags", "id", "bigint", "bigint(20)", true),
        col_info("flags", "enabled", "tinyint", "tinyint(1) unsigned", true),
    ];
    verify_mysql_schema(&expected, &live).unwrap();
}

#[test]
fn ddl_parameterized_mysql_type_aliases_map_to_builtin_scalars() {
    let mut results = Vec::new();
    for (col_sql, expected) in [
        ("YEAR(4)", Type::int()),
        ("FIXED(10, 2)", Type::scalar("numeric")),
        ("NVARCHAR(10)", Type::scalar("text")),
        ("NCHAR(5)", Type::scalar("text")),
    ] {
        let ddl = format!("CREATE TABLE t (c {col_sql} NOT NULL);");
        let cat = MysqlDialect.load_schema_ddl(&ddl).unwrap();
        let got = cat.get("t").unwrap().columns.get("c").unwrap().clone();
        if got != expected {
            results.push(format!("{col_sql}: got {got}, expected {expected}"));
        }
    }
    assert!(results.is_empty(), "{results:#?}");
}

#[test]
fn ddl_auto_increment_defaults_primary_key_and_generated_columns() {
    let ddl = r#"
CREATE TABLE docs (
    id BIGINT auto_increment,
    opt_def INT DEFAULT 42,
    req_def INT NOT NULL DEFAULT 7,
    plain_null INT,
    explicit_null INT NULL,
    ts TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    expr_def INT NOT NULL DEFAULT (1 + 2),
    gen_stored VARCHAR(32) GENERATED ALWAYS AS ('s') STORED,
    gen_virtual INT NOT NULL GENERATED ALWAYS AS (req_def * 2) VIRTUAL,
    gen_short INT AS (req_def + 1),
    UNIQUE KEY uk_opt (opt_def),
    KEY idx_ts (ts)
) ENGINE=InnoDB AUTO_INCREMENT=100 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='docs';

CREATE TABLE pair_pk (
    a INT,
    b INT,
    val TEXT,
    CONSTRAINT pk_pair PRIMARY KEY (a, b)
);
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let docs = cat.get("docs").unwrap();
    assert_eq!(docs.columns.get("id"), Some(&Type::int()));
    assert!(docs.defaults.contains("id"));
    assert_eq!(docs.columns.get("opt_def"), Some(&Type::maybe(Type::int())));
    assert!(docs.defaults.contains("opt_def"));
    assert_eq!(docs.columns.get("req_def"), Some(&Type::int()));
    assert!(docs.defaults.contains("req_def"));
    assert_eq!(docs.columns.get("plain_null"), Some(&Type::maybe(Type::int())));
    assert!(!docs.defaults.contains("plain_null"));
    assert_eq!(docs.columns.get("explicit_null"), Some(&Type::maybe(Type::int())));
    assert!(docs.defaults.contains("ts"));
    assert!(docs.defaults.contains("expr_def"));
    assert_eq!(docs.columns.get("gen_stored"), Some(&Type::maybe(Type::scalar("text"))));
    assert!(docs.generated.contains("gen_stored"));
    assert!(docs.defaults.contains("gen_stored"));
    assert_eq!(docs.columns.get("gen_virtual"), Some(&Type::int()));
    assert!(docs.generated.contains("gen_virtual"));
    assert!(docs.defaults.contains("gen_virtual"));
    assert!(docs.generated.contains("gen_short"));
    assert!(docs.defaults.contains("gen_short"));

    let pair = cat.get("pair_pk").unwrap();
    assert_eq!(pair.columns.get("a"), Some(&Type::int()));
    assert_eq!(pair.columns.get("b"), Some(&Type::int()));
    assert_eq!(pair.columns.get("val"), Some(&Type::maybe(Type::scalar("text"))));

    // Compiler rejects inserting or updating generated columns.
    assert!(
        rpcql_compiler::compile(
            "modify m() { schema::docs.insert({ gen_virtual: 1 }) }",
            &cat,
            &MysqlDialect,
        )
        .is_err()
    );
    assert!(
        rpcql_compiler::compile(
            "modify m() { schema::docs.filter(\\d -> d.id == 1).update(\\d -> d { gen_virtual: 1 }) }",
            &cat,
            &MysqlDialect,
        )
        .is_err()
    );
}

#[test]
fn ddl_backtick_quoting_schema_qualification_and_case_folding() {
    let ddl = r#"
CREATE TABLE `MyDb`.`MyTable` (
    `ID` BIGINT PRIMARY KEY,
    `Select` VARCHAR(32) NOT NULL,
    `a``b` INT NOT NULL,
    `MixedCase` TEXT
);
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("mytable").unwrap();
    assert_eq!(t.columns.get("id"), Some(&Type::int()));
    assert_eq!(t.columns.get("select"), Some(&Type::scalar("text")));
    assert_eq!(t.columns.get("a`b"), Some(&Type::int()));
    assert_eq!(t.columns.get("mixedcase"), Some(&Type::maybe(Type::scalar("text"))));
}

#[test]
fn ddl_create_if_not_exists_like_and_duplicate_errors() {
    let ddl = r#"
CREATE TABLE base (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    code VARCHAR(16) NOT NULL DEFAULT 'x',
    g INT GENERATED ALWAYS AS (id + 1) STORED
);
CREATE TABLE IF NOT EXISTS base (other INT);
CREATE TABLE copy_of_base LIKE base;
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let base = cat.get("base").unwrap();
    let copy = cat.get("copy_of_base").unwrap();
    assert_eq!(base.columns, copy.columns);
    assert_eq!(base.defaults, copy.defaults);
    assert_eq!(base.generated, copy.generated);
    assert!(!base.columns.contains_key("other"));

    let dup_err = MysqlDialect
        .load_schema_ddl("CREATE TABLE t (id INT); CREATE TABLE t (id INT);")
        .unwrap_err();
    assert!(dup_err.0.contains("already exists"), "{}", dup_err.0);
}

#[test]
fn ddl_create_table_like_unknown_table_errors() {
    let res = MysqlDialect.load_schema_ddl("CREATE TABLE ghost LIKE nonexistent;");
    assert!(res.is_err(), "expected error for LIKE unknown table, got {res:?}");
}

#[test]
fn ddl_alter_table_operations_and_error_cases() {
    let ddl = r#"
CREATE TABLE t (
    id INT,
    a INT DEFAULT 1,
    g INT GENERATED ALWAYS AS (a + 1) STORED,
    keep_me VARCHAR(10)
);
ALTER TABLE t ADD CONSTRAINT pk_t PRIMARY KEY (id);
ALTER TABLE t ADD COLUMN added INT NOT NULL DEFAULT 5;
ALTER TABLE t RENAME COLUMN a TO a2;
ALTER TABLE t RENAME COLUMN g TO g2;
ALTER TABLE t ALTER COLUMN a2 DROP DEFAULT;
ALTER TABLE t ALTER COLUMN keep_me SET DEFAULT 'hi';
ALTER TABLE t ALTER COLUMN keep_me SET NOT NULL;
ALTER TABLE t ALTER COLUMN added DROP NOT NULL;
ALTER TABLE t ALTER COLUMN added DROP NOT NULL;
ALTER TABLE t DROP COLUMN IF EXISTS nope;
ALTER TABLE t CHANGE COLUMN keep_me keep_me BIGINT;
ALTER TABLE t RENAME TO t2, ADD COLUMN after_rename BOOL NOT NULL;
ALTER TABLE IF EXISTS missing ADD COLUMN x INT;
DROP TABLE IF EXISTS missing;
CREATE TABLE tmp1 (x INT);
CREATE TABLE tmp2 (x INT);
DROP TABLE tmp1, tmp2;
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    assert!(cat.get("t").is_none());
    assert!(cat.get("tmp1").is_none());
    assert!(cat.get("tmp2").is_none());
    let t2 = cat.get("t2").unwrap();
    assert_eq!(t2.name, "t2");
    assert_eq!(t2.columns.get("id"), Some(&Type::int()));
    assert_eq!(t2.columns.get("a2"), Some(&Type::maybe(Type::int())));
    assert!(!t2.defaults.contains("a"));
    assert!(!t2.defaults.contains("a2"));
    assert!(t2.generated.contains("g2"));
    assert!(!t2.generated.contains("g"));
    assert!(t2.defaults.contains("g2"));
    assert_eq!(t2.columns.get("keep_me"), Some(&Type::maybe(Type::int())));
    assert!(!t2.defaults.contains("keep_me"));
    assert_eq!(t2.columns.get("added"), Some(&Type::maybe(Type::int())));
    assert_eq!(t2.columns.get("after_rename"), Some(&Type::bool()));

    for bad in [
        "ALTER TABLE missing ADD COLUMN x INT;",
        "CREATE TABLE t (id INT); ALTER TABLE t DROP COLUMN missing;",
        "CREATE TABLE t (id INT); ALTER TABLE t RENAME COLUMN missing TO y;",
        "CREATE TABLE t (id INT); ALTER TABLE t CHANGE COLUMN missing y INT;",
        "CREATE TABLE t (id INT); ALTER TABLE t ALTER COLUMN missing SET DEFAULT 1;",
        "DROP TABLE missing;",
        "SELECT 1;",
        "NOT VALID SQL AT ALL;",
    ] {
        assert!(
            MysqlDialect.load_schema_ddl(bad).is_err(),
            "expected error for DDL: {bad}"
        );
    }
}

#[test]
fn ddl_alter_table_modify_column_updates_type_nullability_and_default() {
    let ddl = r#"
CREATE TABLE t (
    id BIGINT PRIMARY KEY,
    status VARCHAR(16),
    qty INT NOT NULL DEFAULT 0
);
ALTER TABLE t MODIFY COLUMN status VARCHAR(64) NOT NULL DEFAULT 'open';
ALTER TABLE t MODIFY qty BIGINT;
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("t").unwrap();
    assert_eq!(t.columns.get("status"), Some(&Type::scalar("text")));
    assert!(t.defaults.contains("status"));
    assert_eq!(t.columns.get("qty"), Some(&Type::maybe(Type::int())));
    assert!(!t.defaults.contains("qty"));
}

#[test]
fn ddl_alter_table_drop_column_clears_defaults_and_generated() {
    let ddl = r#"
CREATE TABLE t (
    id INT PRIMARY KEY,
    d INT DEFAULT 1,
    g INT GENERATED ALWAYS AS (id + 1) STORED
);
ALTER TABLE t DROP COLUMN d;
ALTER TABLE t DROP COLUMN g;
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let t = cat.get("t").unwrap();
    assert!(!t.defaults.contains("d"));
    assert!(!t.defaults.contains("g"));
    assert!(!t.generated.contains("g"));
}

#[test]
fn ddl_ignores_non_table_migration_statements() {
    let ddl = r#"
CREATE DATABASE IF NOT EXISTS app;
CREATE SCHEMA IF NOT EXISTS app2;
USE app;
SET foreign_key_checks = 0;
START TRANSACTION;
CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(64));
CREATE INDEX idx_name ON t (name);
DROP INDEX idx_name;
COMMIT;
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    assert_eq!(cat.tables.len(), 1);
    assert!(cat.get("t").is_some());
}

#[test]
fn ddl_ignores_set_names_statement() {
    let ddl = "SET NAMES utf8mb4; CREATE TABLE t (id INT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    assert!(cat.get("t").is_some());
}

// ============================================================================
// Dialect metadata, can_cast, eval_cast, and MysqlRuntime
// ============================================================================

#[test]
fn dialect_metadata_and_capabilities_mysql_vs_mariadb() {
    assert_eq!(MysqlDialect.name(), "mysql");
    assert_eq!(MariadbDialect.name(), "mariadb");
    assert_eq!(
        MysqlDialect.capabilities(),
        Capabilities {
            returning: false,
            full_outer_join: false,
            targeted_on_conflict: false,
            framed_ranking_windows: false,
            row_locking: true,
            row_lock_share_modifiers: true,
            row_lock_outer_join: true,
        }
    );
    assert_eq!(
        MariadbDialect.capabilities(),
        Capabilities {
            returning: false,
            full_outer_join: false,
            targeted_on_conflict: false,
            framed_ranking_windows: false,
            row_locking: true,
            row_lock_share_modifiers: false,
            row_lock_outer_join: true,
        }
    );

    assert_eq!(MysqlDialect.scalar_types(), MariadbDialect.scalar_types());
    assert_eq!(MysqlDialect.float_literal_type(), st("float8"));
    assert_eq!(MysqlDialect.string_literal_type(), st("text"));
    assert_eq!(MariadbDialect.float_literal_type(), st("float8"));
    assert_eq!(MariadbDialect.string_literal_type(), st("text"));

    for ty in MysqlDialect.scalar_types() {
        let s = st(ty);
        assert!(MysqlDialect.is_scalar(ty));
        assert!(MariadbDialect.is_scalar(ty));
        let expected_num = matches!(ty, "int" | "float8" | "numeric");
        assert_eq!(MysqlDialect.is_numeric(&s), expected_num);
        assert_eq!(MariadbDialect.is_numeric(&s), expected_num);
        let expected_ord = ty != "json";
        assert_eq!(MysqlDialect.is_orderable(&s), expected_ord);
        assert_eq!(MysqlDialect.is_equatable(&s), expected_ord);
        assert_eq!(MariadbDialect.is_orderable(&s), expected_ord);
        assert_eq!(MariadbDialect.is_equatable(&s), expected_ord);
    }

    assert!(!MysqlDialect.is_scalar("uuid"));
    assert!(!MysqlDialect.is_orderable(&st("uuid")));
    assert!(!MysqlDialect.is_equatable(&st("uuid")));

    assert_eq!(MysqlDialect.avg_return_type(&st("int")), Some(st("float8")));
    assert_eq!(MysqlDialect.avg_return_type(&st("float8")), Some(st("float8")));
    assert_eq!(MysqlDialect.avg_return_type(&st("numeric")), Some(st("numeric")));
    assert_eq!(MysqlDialect.avg_return_type(&st("bool")), None);
    assert_eq!(MysqlDialect.avg_return_type(&st("text")), None);
    assert_eq!(MariadbDialect.avg_return_type(&st("int")), Some(st("float8")));

    assert_eq!(MysqlDialect.scalar_fn_names(), MariadbDialect.scalar_fn_names());
    for name in MysqlDialect.scalar_fn_names() {
        assert!(MysqlDialect.scalar_fn_sig(name).is_some(), "missing sig for {name}");
        assert_eq!(
            MysqlDialect.scalar_fn_sig(name),
            MariadbDialect.scalar_fn_sig(name),
            "sig mismatch for {name}"
        );
    }
    assert!(MysqlDialect.scalar_fn_sig("does_not_exist").is_none());
}

#[test]
fn can_cast_matrix_and_mariadb_parity() {
    let all = MysqlDialect.scalar_types();
    let is_num_or_bool = |s: &str| matches!(s, "bool" | "int" | "float8" | "numeric");
    let is_num = |s: &str| matches!(s, "int" | "float8" | "numeric");
    let is_temp = |s: &str| matches!(s, "date" | "datetime" | "timestamp" | "time");

    for &a in &all {
        for &b in &all {
            let expected = a == b
                || a == "text"
                || b == "text"
                || (is_num_or_bool(a) && is_num_or_bool(b))
                || (is_temp(a) && (is_temp(b) || is_num(b)))
                || (is_num_or_bool(a) && b == "json")
                || (a == "json" && is_num(b))
                || (a == "blob" && is_num_or_bool(b))
                || (is_num_or_bool(a) && b == "blob");
            assert_eq!(
                MysqlDialect.can_cast(&st(a), &st(b)),
                expected,
                "MysqlDialect::can_cast({a}, {b})"
            );
            assert_eq!(
                MariadbDialect.can_cast(&st(a), &st(b)),
                expected,
                "MariadbDialect::can_cast({a}, {b})"
            );
        }
        assert!(!MysqlDialect.can_cast(&st(a), &st("uuid")));
        assert!(!MysqlDialect.can_cast(&st("uuid"), &st(a)));
    }
    assert!(!MysqlDialect.can_cast(&st("uuid"), &st("uuid")));
    // Explicit negative checks (including numeric -> temporal, temporal -> bool/json/blob, json <-> blob, json -> bool).
    assert!(!MysqlDialect.can_cast(&st("int"), &st("date")));
    assert!(!MysqlDialect.can_cast(&st("date"), &st("bool")));
    assert!(!MysqlDialect.can_cast(&st("date"), &st("json")));
    assert!(!MysqlDialect.can_cast(&st("date"), &st("blob")));
    assert!(!MysqlDialect.can_cast(&st("json"), &st("blob")));
    assert!(!MysqlDialect.can_cast(&st("blob"), &st("json")));
    assert!(!MysqlDialect.can_cast(&st("json"), &st("bool")));
}

#[test]
fn eval_cast_supported_conversions_and_invalid_inputs() {
    let rt = MysqlRuntime;
    let samples = [
        (MysqlScalar::Bool(true), "bool"),
        (MysqlScalar::Int(7), "int"),
        (MysqlScalar::Float8(1.5), "float8"),
        (MysqlScalar::Numeric("12.34".into()), "numeric"),
        (MysqlScalar::Text("hi".into()), "text"),
        (MysqlScalar::Blob(vec![1, 2]), "blob"),
        (MysqlScalar::Datetime("2025-01-01 00:00:00".into()), "datetime"),
        (MysqlScalar::Timestamp("2025-01-01 00:00:00".into()), "timestamp"),
        (MysqlScalar::Date("2025-01-01".into()), "date"),
        (MysqlScalar::Time("12:34:56".into()), "time"),
        (MysqlScalar::Json("{\"a\":1}".into()), "json"),
    ];
    for (val, ty) in &samples {
        assert_eq!(rt.eval_cast(val, &st(ty)).unwrap(), *val, "identity {ty}");
    }

    assert_eq!(rt.eval_cast(&MysqlScalar::Text(" 42 ".into()), &st("int")).unwrap(), MysqlScalar::Int(42));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text(" 3.25 ".into()), &st("float8")).unwrap(), MysqlScalar::Float8(3.25));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("12.50".into()), &st("numeric")).unwrap(), MysqlScalar::Numeric("12.50".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text(" true ".into()), &st("bool")).unwrap(), MysqlScalar::Bool(true));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("1".into()), &st("bool")).unwrap(), MysqlScalar::Bool(true));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("false".into()), &st("bool")).unwrap(), MysqlScalar::Bool(false));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("0".into()), &st("bool")).unwrap(), MysqlScalar::Bool(false));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("abc".into()), &st("blob")).unwrap(), MysqlScalar::Blob(b"abc".to_vec()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("2025-01-02".into()), &st("date")).unwrap(), MysqlScalar::Date("2025-01-02".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("01:02:03".into()), &st("time")).unwrap(), MysqlScalar::Time("01:02:03".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("2025-01-02 01:02:03".into()), &st("datetime")).unwrap(), MysqlScalar::Datetime("2025-01-02 01:02:03".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("2025-01-02 01:02:03".into()), &st("timestamp")).unwrap(), MysqlScalar::Timestamp("2025-01-02 01:02:03".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Text("[1,2]".into()), &st("json")).unwrap(), MysqlScalar::Json("[1,2]".into()));

    assert_eq!(rt.eval_cast(&MysqlScalar::Int(5), &st("numeric")).unwrap(), MysqlScalar::Numeric("5".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Float8(2.5), &st("numeric")).unwrap(), MysqlScalar::Numeric("2.5".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Int(5), &st("float8")).unwrap(), MysqlScalar::Float8(5.0));
    assert_eq!(rt.eval_cast(&MysqlScalar::Numeric(" 9.5 ".into()), &st("float8")).unwrap(), MysqlScalar::Float8(9.5));
    assert_eq!(rt.eval_cast(&MysqlScalar::Numeric(" 9 ".into()), &st("int")).unwrap(), MysqlScalar::Int(9));
    assert_eq!(rt.eval_cast(&MysqlScalar::Bool(true), &st("int")).unwrap(), MysqlScalar::Int(1));
    assert_eq!(rt.eval_cast(&MysqlScalar::Bool(false), &st("int")).unwrap(), MysqlScalar::Int(0));
    // Fractional input is not pinned here: `eval_cast` truncates while SQL `CAST` rounds (see
    // `polish_ix_backends_tests::bug_pg_and_mariadb_cast_float_to_int_rounds_unlike_eval_cast`).
    assert_eq!(rt.eval_cast(&MysqlScalar::Float8(9.0), &st("int")).unwrap(), MysqlScalar::Int(9));
    assert_eq!(rt.eval_cast(&MysqlScalar::Int(0), &st("bool")).unwrap(), MysqlScalar::Bool(false));
    assert_eq!(rt.eval_cast(&MysqlScalar::Int(-3), &st("bool")).unwrap(), MysqlScalar::Bool(true));

    assert_eq!(rt.eval_cast(&MysqlScalar::Bool(true), &st("text")).unwrap(), MysqlScalar::Text("1".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Bool(false), &st("text")).unwrap(), MysqlScalar::Text("0".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Int(-7), &st("text")).unwrap(), MysqlScalar::Text("-7".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Float8(1.25), &st("text")).unwrap(), MysqlScalar::Text("1.25".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Numeric("1.00".into()), &st("text")).unwrap(), MysqlScalar::Text("1.00".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Date("2025-01-01".into()), &st("text")).unwrap(), MysqlScalar::Text("2025-01-01".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Time("00:00:00".into()), &st("text")).unwrap(), MysqlScalar::Text("00:00:00".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Datetime("2025-01-01 00:00:00".into()), &st("text")).unwrap(), MysqlScalar::Text("2025-01-01 00:00:00".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Timestamp("2025-01-01 00:00:00".into()), &st("text")).unwrap(), MysqlScalar::Text("2025-01-01 00:00:00".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Json("{}".into()), &st("text")).unwrap(), MysqlScalar::Text("{}".into()));
    assert_eq!(rt.eval_cast(&MysqlScalar::Blob(b"ok".to_vec()), &st("text")).unwrap(), MysqlScalar::Text("ok".into()));

    // Invalid conversions error cleanly.
    assert!(rt.eval_cast(&MysqlScalar::Text("nope".into()), &st("int")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Text("nope".into()), &st("float8")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Text("yes".into()), &st("bool")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Text("TRUE".into()), &st("bool")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Blob(vec![0xff, 0xfe]), &st("text")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Bool(true), &st("date")).is_err());
    assert!(rt.eval_cast(&MysqlScalar::Int(1), &st("uuid")).is_err());
}

#[test]
fn eval_cast_handles_bool_float_numeric_pairs_allowed_by_can_cast() {
    let rt = MysqlRuntime;
    assert!(MysqlDialect.can_cast(&st("bool"), &st("float8")));
    assert_eq!(
        rt.eval_cast(&MysqlScalar::Bool(true), &st("float8")).unwrap(),
        MysqlScalar::Float8(1.0)
    );
    assert!(MysqlDialect.can_cast(&st("bool"), &st("numeric")));
    assert_eq!(
        rt.eval_cast(&MysqlScalar::Bool(true), &st("numeric")).unwrap(),
        MysqlScalar::Numeric("1".into())
    );
    assert!(MysqlDialect.can_cast(&st("float8"), &st("bool")));
    assert_eq!(
        rt.eval_cast(&MysqlScalar::Float8(2.5), &st("bool")).unwrap(),
        MysqlScalar::Bool(true)
    );
    assert!(MysqlDialect.can_cast(&st("numeric"), &st("bool")));
    assert_eq!(
        rt.eval_cast(&MysqlScalar::Numeric("0".into()), &st("bool")).unwrap(),
        MysqlScalar::Bool(false)
    );
}

#[test]
fn eval_cast_covers_all_remaining_can_cast_pairs_for_valid_inputs() {
    let rt = MysqlRuntime;
    let pairs = [
        ("int", MysqlScalar::Int(42), "json"),
        ("bool", MysqlScalar::Bool(true), "json"),
        ("float8", MysqlScalar::Float8(1.5), "json"),
        ("numeric", MysqlScalar::Numeric("3.5".into()), "json"),
        ("json", MysqlScalar::Json("42".into()), "int"),
        ("json", MysqlScalar::Json("1.5".into()), "float8"),
        ("json", MysqlScalar::Json("3.5".into()), "numeric"),
        ("int", MysqlScalar::Int(1), "blob"),
        ("bool", MysqlScalar::Bool(true), "blob"),
        ("blob", MysqlScalar::Blob(b"42".to_vec()), "int"),
        ("datetime", MysqlScalar::Datetime("2025-01-02 03:04:05".into()), "date"),
        ("date", MysqlScalar::Date("2025-01-02".into()), "datetime"),
        ("date", MysqlScalar::Date("2025-01-02".into()), "int"),
    ];
    let mut missing = Vec::new();
    for (from, val, to) in pairs {
        assert!(MysqlDialect.can_cast(&st(from), &st(to)), "expected can_cast({from}, {to})");
        if rt.eval_cast(&val, &st(to)).is_err() {
            missing.push(format!("{from}->{to}"));
        }
    }
    assert!(missing.is_empty(), "can_cast=true but eval_cast errored: {missing:?}");
}

#[test]
fn eval_cast_numeric_with_fraction_to_int() {
    let rt = MysqlRuntime;
    assert_eq!(
        rt.eval_cast(&MysqlScalar::Numeric("12.34".into()), &st("int")).unwrap(),
        MysqlScalar::Int(12)
    );
}

#[test]
fn runtime_literals_unop_binop_and_cmp_scalar() {
    let rt = MysqlRuntime;
    assert_eq!(rt.from_literal(&Literal::Bool(false)).unwrap(), MysqlScalar::Bool(false));
    assert_eq!(rt.from_literal(&Literal::Int(9)).unwrap(), MysqlScalar::Int(9));
    assert_eq!(rt.from_literal(&Literal::Float(2.5)).unwrap(), MysqlScalar::Float8(2.5));
    assert_eq!(rt.from_literal(&Literal::String("s".into())).unwrap(), MysqlScalar::Text("s".into()));
    assert!(rt.from_literal(&Literal::Unknown).is_err());
    assert!(rt.from_literal(&Literal::Unit).is_err());

    assert_eq!(rt.as_bool(&MysqlScalar::Bool(true)), Some(true));
    assert_eq!(rt.as_bool(&MysqlScalar::Int(1)), None);
    assert_eq!(rt.as_int(&MysqlScalar::Int(7)), Some(7));
    assert_eq!(rt.as_int(&MysqlScalar::Bool(true)), None);

    assert_eq!(rt.eval_unop(UnOp::Neg, &MysqlScalar::Int(5)).unwrap(), MysqlScalar::Int(-5));
    assert_eq!(rt.eval_unop(UnOp::Neg, &MysqlScalar::Float8(1.5)).unwrap(), MysqlScalar::Float8(-1.5));
    assert!(rt.eval_unop(UnOp::Neg, &MysqlScalar::Int(i64::MIN)).is_err());
    assert!(rt.eval_unop(UnOp::Not, &MysqlScalar::Bool(true)).is_err());

    assert_eq!(rt.eval_binop(BinOp::Add, &MysqlScalar::Int(2), &MysqlScalar::Int(3)).unwrap(), MysqlScalar::Int(5));
    assert_eq!(rt.eval_binop(BinOp::Sub, &MysqlScalar::Int(2), &MysqlScalar::Int(5)).unwrap(), MysqlScalar::Int(-3));
    assert_eq!(rt.eval_binop(BinOp::Mul, &MysqlScalar::Int(3), &MysqlScalar::Int(4)).unwrap(), MysqlScalar::Int(12));
    assert_eq!(rt.eval_binop(BinOp::Div, &MysqlScalar::Int(7), &MysqlScalar::Int(2)).unwrap(), MysqlScalar::Int(3));
    assert_eq!(rt.eval_binop(BinOp::Mod, &MysqlScalar::Int(7), &MysqlScalar::Int(2)).unwrap(), MysqlScalar::Int(1));
    assert!(rt.eval_binop(BinOp::Add, &MysqlScalar::Int(i64::MAX), &MysqlScalar::Int(1)).is_err());
    assert!(rt.eval_binop(BinOp::Sub, &MysqlScalar::Int(i64::MIN), &MysqlScalar::Int(1)).is_err());
    assert!(rt.eval_binop(BinOp::Mul, &MysqlScalar::Int(i64::MAX), &MysqlScalar::Int(2)).is_err());
    assert!(rt.eval_binop(BinOp::Div, &MysqlScalar::Int(i64::MIN), &MysqlScalar::Int(-1)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &MysqlScalar::Int(i64::MIN), &MysqlScalar::Int(-1)).is_err());
    assert!(rt.eval_binop(BinOp::Div, &MysqlScalar::Int(1), &MysqlScalar::Int(0)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &MysqlScalar::Int(1), &MysqlScalar::Int(0)).is_err());
    assert!(rt.eval_binop(BinOp::And, &MysqlScalar::Int(1), &MysqlScalar::Int(1)).is_err());

    assert_eq!(rt.eval_binop(BinOp::Add, &MysqlScalar::Float8(1.5), &MysqlScalar::Float8(2.0)).unwrap(), MysqlScalar::Float8(3.5));
    assert_eq!(rt.eval_binop(BinOp::Sub, &MysqlScalar::Float8(1.5), &MysqlScalar::Float8(2.0)).unwrap(), MysqlScalar::Float8(-0.5));
    assert_eq!(rt.eval_binop(BinOp::Mul, &MysqlScalar::Float8(1.5), &MysqlScalar::Float8(2.0)).unwrap(), MysqlScalar::Float8(3.0));
    assert_eq!(rt.eval_binop(BinOp::Div, &MysqlScalar::Float8(5.0), &MysqlScalar::Float8(2.0)).unwrap(), MysqlScalar::Float8(2.5));
    assert_eq!(rt.eval_binop(BinOp::Mod, &MysqlScalar::Float8(5.0), &MysqlScalar::Float8(2.0)).unwrap(), MysqlScalar::Float8(1.0));
    assert!(rt.eval_binop(BinOp::Div, &MysqlScalar::Float8(1.0), &MysqlScalar::Float8(0.0)).is_err());
    assert!(rt.eval_binop(BinOp::Mod, &MysqlScalar::Float8(1.0), &MysqlScalar::Float8(-0.0)).is_err());
    assert!(rt.eval_binop(BinOp::Eq, &MysqlScalar::Float8(1.0), &MysqlScalar::Float8(1.0)).is_err());
    assert!(rt.eval_binop(BinOp::Add, &MysqlScalar::Text("a".into()), &MysqlScalar::Text("b".into())).is_err());

    assert_eq!(rt.cmp_scalar(&MysqlScalar::Bool(false), &MysqlScalar::Bool(true)).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Int(2), &MysqlScalar::Int(1)).unwrap(), Ordering::Greater);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Float8(1.0), &MysqlScalar::Float8(1.0)).unwrap(), Ordering::Equal);
    assert!(rt.cmp_scalar(&MysqlScalar::Float8(f64::NAN), &MysqlScalar::Float8(1.0)).is_err());
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Text("a".into()), &MysqlScalar::Text("b".into())).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Blob(vec![1]), &MysqlScalar::Blob(vec![2])).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Date("2025-01-01".into()), &MysqlScalar::Date("2025-01-02".into())).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Time("01:00:00".into()), &MysqlScalar::Time("02:00:00".into())).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Datetime("2025-01-01 00:00:00".into()), &MysqlScalar::Datetime("2025-01-01 00:00:01".into())).unwrap(), Ordering::Less);
    assert_eq!(rt.cmp_scalar(&MysqlScalar::Timestamp("2025-01-01 00:00:00".into()), &MysqlScalar::Timestamp("2025-01-01 00:00:01".into())).unwrap(), Ordering::Less);
    assert!(rt.cmp_scalar(&MysqlScalar::Int(1), &MysqlScalar::Text("1".into())).is_err());
}

#[test]
fn runtime_numeric_script_arithmetic_and_comparison_matches_dialect_contract() {
    let rt = MysqlRuntime;
    assert!(MysqlDialect.is_numeric(&st("numeric")));
    assert!(MysqlDialect.is_orderable(&st("numeric")));
    assert_eq!(
        rt.cmp_scalar(&MysqlScalar::Numeric("2.0".into()), &MysqlScalar::Numeric("10.0".into())).unwrap(),
        Ordering::Less
    );
    assert_eq!(
        rt.eval_binop(BinOp::Add, &MysqlScalar::Numeric("1.25".into()), &MysqlScalar::Numeric("2.75".into())).unwrap(),
        MysqlScalar::Numeric("4.00".into())
    );
}

#[test]
fn sql_cast_lowering_for_mysql_and_mariadb() {
    let ddl = "CREATE TABLE t (i BIGINT NOT NULL, s VARCHAR(64) NOT NULL, b TINYINT(1) NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query q() {
    schema::t.map(\r -> {
        as_int: cast(r.s, int),
        as_bool: cast(r.i, bool),
        as_f: cast(r.i, float8),
        as_n: cast(r.i, numeric),
        as_t: cast(r.i, text),
        as_blob: cast(r.s, blob),
        as_dt: cast(r.s, datetime),
        as_ts: cast(r.s, timestamp),
        as_d: cast(r.s, date),
        as_tm: cast(r.s, time),
        as_j: cast(r.s, json),
    })
}
"#;
    let m_mod = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m_mod, "q", &json!([])).unwrap().sql;
    for expected in [
        "AS SIGNED)",
        "AS DOUBLE)",
        "AS DECIMAL(38, 10))",
        "AS CHAR)",
        "AS BINARY)",
        "AS DATETIME)",
        "AS DATE)",
        "AS TIME)",
        "AS JSON)",
    ] {
        assert!(sql.contains(expected), "missing {expected} in {sql}");
    }
    assert!(parse_mysql_sql(&sql).is_ok(), "unparseable SQL: {sql}");
}

#[test]
fn mariadb_cast_to_json_avoids_invalid_cast_as_json_syntax() {
    let ddl = "CREATE TABLE t (s VARCHAR(64) NOT NULL);";
    let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
    let src = "query q() { schema::t.map(\\r -> { j: cast(r.s, json) }) }";
    let m = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m, "q", &json!([])).unwrap().sql;
    // MariaDB rejects `CAST(... AS JSON)` with ERROR 1064.
    assert!(!sql.contains("AS JSON"), "MariaDB rejects CAST(... AS JSON): {sql}");
}

#[test]
fn mysql_integer_division_lowers_to_div_not_decimal_slash() {
    let ddl = "CREATE TABLE t (a BIGINT NOT NULL, b BIGINT NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = "query q() { schema::t.map(\\r -> { q: r.a / r.b }) }";
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m, "q", &json!([])).unwrap().sql;
    // In MySQL/MariaDB `5 / 2` yields DECIMAL `2.5000`, while `binop_type` is `int` and `eval_binop` yields `2`.
    assert!(sql.contains(" DIV "), "expected integer DIV in {sql}");
}

#[test]
fn mysql_cast_int_to_bool_normalizes_nonzero_to_boolean() {
    let ddl = "CREATE TABLE t (i BIGINT NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = "query q() { schema::t.map(\\r -> { b: cast(r.i, bool) }) }";
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m, "q", &json!([])).unwrap().sql;
    // `CAST(5 AS SIGNED)` stays 5 so `CAST(5 AS SIGNED) = TRUE` is 0, unlike `eval_cast(5, bool) == true`.
    assert!(sql.contains("<> 0") || sql.contains("!= 0"), "expected boolean normalization, got {sql}");
}

// ============================================================================
// MySQL vs MariaDB row locking and capability differences
// ============================================================================

#[test]
fn row_locking_all_variants_and_mariadb_rejections() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::jobs;
query u_wait() { jobs.map(\j -> { id: j.id }).lock_for_update() }
query u_nowait() { jobs.map(\j -> { id: j.id }).lock_for_update(nowait) }
query u_skip() { jobs.map(\j -> { id: j.id }).lock_for_update(skip_locked) }
query s_wait() { jobs.map(\j -> { id: j.id }).lock_for_share() }
query one_share(id: int) -> One<{ id: int }> {
    jobs.filter(\j -> j.id == id).map(\j -> { id: j.id }).one().lock_for_share()
}
"#;
    let planner = MysqlPlanner::new();
    let my = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let ma = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap().module;

    assert!(planner.plan_query_json(&my, "u_wait", &json!([])).unwrap().sql.ends_with(" FOR UPDATE"));
    assert!(planner.plan_query_json(&my, "u_nowait", &json!([])).unwrap().sql.ends_with(" FOR UPDATE NOWAIT"));
    assert!(planner.plan_query_json(&my, "u_skip", &json!([])).unwrap().sql.ends_with(" FOR UPDATE SKIP LOCKED"));
    assert!(planner.plan_query_json(&my, "s_wait", &json!([])).unwrap().sql.ends_with(" FOR SHARE"));
    assert!(
        planner
            .plan_query_value_json(&my, "one_share", &json!([1]))
            .unwrap()
            .queries[0]
            .sql
            .sql
            .ends_with(" FOR SHARE")
    );

    let my_sn = rpcql_compiler::compile(
        "query q() { schema::jobs.map(\\j -> { id: j.id }).lock_for_share(nowait) }",
        &cat,
        &MysqlDialect,
    )
    .unwrap()
    .module;
    assert!(planner.plan_query_json(&my_sn, "q", &json!([])).unwrap().sql.ends_with(" FOR SHARE NOWAIT"));

    assert!(planner.plan_query_json(&ma, "u_wait", &json!([])).unwrap().sql.ends_with(" FOR UPDATE"));
    assert!(planner.plan_query_json(&ma, "u_nowait", &json!([])).unwrap().sql.ends_with(" FOR UPDATE NOWAIT"));
    assert!(planner.plan_query_json(&ma, "u_skip", &json!([])).unwrap().sql.ends_with(" FOR UPDATE SKIP LOCKED"));
    assert!(planner.plan_query_json(&ma, "s_wait", &json!([])).unwrap().sql.ends_with(" LOCK IN SHARE MODE"));
    assert!(
        planner
            .plan_query_value_json(&ma, "one_share", &json!([1]))
            .unwrap()
            .queries[0]
            .sql
            .sql
            .ends_with(" LOCK IN SHARE MODE")
    );

    // MariaDB rejects nowait on lock_for_share at compile time.
    let errs = rpcql_compiler::compile(
        "query q() { schema::jobs.map(\\j -> { id: j.id }).lock_for_share(nowait) }",
        &cat,
        &MariadbDialect,
    )
    .unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("nowait") && e.message.contains("lock_for_share")),
        "{errs:?}"
    );

    // Direct lowering also rejects MariaDB share + nowait / skip_locked.
    for wait in [RowLockWait::NoWait, RowLockWait::SkipLocked] {
        let g = simple_scan_graph(
            "jobs",
            Some(RowLock {
                mode: RowLockMode::Share,
                wait,
            }),
        );
        let err = MariadbDialect.lower_to_sql(&g, &[]).unwrap_err();
        assert!(err.0.contains("LOCK IN SHARE MODE"), "{}", err.0);
    }
}

#[test]
fn unsupported_capabilities_rejected_on_mariadb_and_direct_lowering() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, sku VARCHAR(32) NOT NULL UNIQUE, x BIGINT NOT NULL);";
    let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();

    for (src, needle) in [
        (
            "modify m() { schema::items.insert({ id: 1, sku: \"a\", x: 1 }).returning(\\r -> { id: r.id }) }",
            "RETURNING",
        ),
        (
            "modify m() { schema::items.filter(\\r -> r.id == 1).update(\\r -> r { x: 2 }).returning(\\r -> { id: r.id }) }",
            "RETURNING",
        ),
        (
            "query q() { schema::items.outer_join(schema::items, \\(a, b) -> a.id == b.id, \\(a, b) -> { id: a.id }) }",
            "FULL OUTER JOIN",
        ),
        (
            "modify m() { schema::items.insert({ id: 1, sku: \"a\", x: 1 }).on_conflict(:sku) }",
            "targeted",
        ),
        (
            "query q() { schema::items.window(sort(:x asc), rows(..=@), \\r -> { rn: row_number() }) }",
            "frame",
        ),
    ] {
        let errs = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.to_lowercase().contains(&needle.to_lowercase())),
            "for `{src}` expected `{needle}`, got {errs:?}"
        );
        let my_errs = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap_err();
        assert!(!my_errs.is_empty(), "expected MySQL error too for `{src}`");
    }

    // Direct lowering guards.
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    let rt = Type::Record(RecordType::new(fields.clone()));
    let outer_graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "items".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Scan { table: "items".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Outer,
                    left: RelId(0),
                    right: RelId(1),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: None,
                    proj: None,
                    merged_keys: vec![],
                },
                row_type: rt,
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    assert!(lower(&outer_graph, &[]).unwrap_err().0.contains("FULL OUTER JOIN"));

    let ret_mod = ModPlan {
        table: "items".into(),
        row_type: RecordType::new(fields.clone()),
        generated: Default::default(),
        kind: ModPlanKind::Delete {
            predicates: vec![],
            exists_filters: vec![],
        },
        returning: Some(ReturningClause {
            row: RowId(0),
            proj: ScalarIr {
                kind: ScalarIrKind::Literal(Literal::Int(1)),
                ty: Type::int(),
            },
            row_type: Type::Record(RecordType::new(fields.clone())),
            cardinality: RowCardinality::Many,
        }),
    };
    assert!(lower_mod(&ret_mod, &[]).unwrap_err().0.contains("RETURNING"));

    let targeted_mod = ModPlan {
        table: "items".into(),
        row_type: RecordType::new(fields),
        generated: Default::default(),
        kind: ModPlanKind::InsertValues {
            columns: vec![],
            values: vec![],
            on_conflict: Some(OnConflictClause {
                target: vec!["sku".into()],
                action: OnConflictAction::DoNothing,
            }),
        },
        returning: None,
    };
    assert!(lower_mod(&targeted_mod, &[]).unwrap_err().0.contains("targeted"));
}

#[test]
fn mariadb_insert_rel_propagates_flavor_to_subquery() {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    let plan = ModPlan {
        table: "dst".into(),
        row_type: RecordType::new(fields),
        generated: Default::default(),
        kind: ModPlanKind::InsertRel {
            columns: vec!["id".into()],
            source: simple_scan_graph(
                "src",
                Some(RowLock {
                    mode: RowLockMode::Share,
                    wait: RowLockWait::Wait,
                }),
            ),
            on_conflict: None,
        },
        returning: None,
    };
    let sql = MariadbDialect.lower_mod_to_sql(&plan, &[]).unwrap().unwrap().sql;
    assert!(
        sql.contains("LOCK IN SHARE MODE") && !sql.contains("FOR SHARE"),
        "MariaDB InsertRel leaked MySQL FOR SHARE: {sql}"
    );
}

// ============================================================================
// Self-referencing UPDATE / DELETE NO_MERGE wrapping
// ============================================================================

#[test]
fn self_referencing_wrapping_mysql_vs_mariadb_across_shapes() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, referred_by BIGINT, grp VARCHAR(16) NOT NULL, score BIGINT NOT NULL);
CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL);
"#;
    let src = r#"
import schema::users;
import schema::orders;

query read_only_self() {
    users.filter_join(users, \(a, b) -> a.referred_by == b.id).map(\u -> { id: u.id })
}

modify upd_self_exists() {
    users.filter_join(users, \(a, b) -> a.referred_by == b.id).update(\u -> u { score: u.score + 1 })
}

modify upd_non_self() {
    users.filter_join(orders, \(u, o) -> u.id == o.user_id).update(\u -> u { score: u.score + 1 })
}

modify del_nested_join() {
    let linked = orders.inner_join(users, \(o, u) -> o.user_id == u.id, \(o, u) -> { uid: u.id });
    users.filter_join(linked, \(u, l) -> u.id == l.uid).delete()
}

modify del_cte_self() {
    let active = users.filter(\u -> u.score > 10);
    let both = active.union_all(active);
    users.exclude_join(both, \(u, b) -> u.referred_by == b.id).delete()
}

modify del_group_by_self() {
    let agg = users.group_by(:grp, \g -> { grp: g.grp, best: max(g.score) });
    users.filter_join(agg, \(u, a) -> u.grp == a.grp).delete()
}

modify del_setop_self() {
    let mixed = orders.map(\o -> { id: o.user_id }).union_all(users.map(\u -> { id: u.id }));
    users.filter_join(mixed, \(u, m) -> u.id == m.id).delete()
}

modify del_two_self_exists() {
    users
        .filter_join(users, \(a, b) -> a.referred_by == b.id)
        .exclude_join(users, \(a, c) -> a.id == c.referred_by)
        .delete()
}

modify upd_join_and_exists_both_self() {
    users
        .filter_join(users, \(a, c) -> a.id == c.referred_by)
        .update_from_join(
            users,
            \(a, b) -> a.referred_by == b.id,
            \(a, b) -> a { score: b.score },
        )
}

modify upd_join_other_exists_self() {
    users
        .filter_join(users, \(a, c) -> a.referred_by == c.id)
        .update_from_join(
            orders,
            \(u, o) -> u.id == o.user_id,
            \(u, _o) -> u { score: u.score + 1 },
        )
}

modify upd_join_cte_self() {
    let top = users.filter(\u -> u.score >= 50);
    let combined = top.union(top);
    users.update_from_join(
        combined,
        \(a, b) -> a.referred_by == b.id,
        \(a, b) -> a { score: b.score },
    )
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let my = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let ma = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    // Plain read query is never wrapped.
    let q_sql = planner.plan_query_json(&my, "read_only_self", &json!([])).unwrap().sql;
    assert!(!q_sql.contains("NO_MERGE"), "{q_sql}");

    // Non-self modification is never wrapped.
    let ns_sql = planner.plan_mod_json(&my, "upd_non_self", &json!([])).unwrap().unwrap().sql;
    assert!(!ns_sql.contains("NO_MERGE"), "{ns_sql}");

    // Every single-source self-referencing modification is wrapped on MySQL, not MariaDB.
    for name in [
        "upd_self_exists",
        "del_nested_join",
        "del_cte_self",
        "del_group_by_self",
        "del_setop_self",
        "upd_join_cte_self",
    ] {
        let my_sql = planner.plan_mod_json(&my, name, &json!([])).unwrap().unwrap().sql;
        assert!(my_sql.contains("/*+ NO_MERGE(__mat_"), "{name} (mysql): {my_sql}");
        let ma_sql = planner.plan_mod_json(&ma, name, &json!([])).unwrap().unwrap().sql;
        assert!(!ma_sql.contains("NO_MERGE"), "{name} (mariadb): {ma_sql}");
    }

    // CTE variants wrap `WITH` inside the `NO_MERGE` derived table on MySQL.
    let cte_sql = planner.plan_mod_json(&my, "del_cte_self", &json!([])).unwrap().unwrap().sql;
    assert!(cte_sql.contains("FROM (WITH "), "{cte_sql}");

    // Two self-referencing subqueries get two distinct `__mat_*` aliases.
    for name in ["del_two_self_exists", "upd_join_and_exists_both_self"] {
        let my_sql = planner.plan_mod_json(&my, name, &json!([])).unwrap().unwrap().sql;
        assert_eq!(my_sql.matches("/*+ NO_MERGE(").count(), 2, "{name}: {my_sql}");
        assert!(my_sql.contains("__mat_0") && my_sql.contains("__mat_1"), "{name}: {my_sql}");
        let ma_sql = planner.plan_mod_json(&ma, name, &json!([])).unwrap().unwrap().sql;
        assert!(!ma_sql.contains("NO_MERGE"), "{name} (mariadb): {ma_sql}");
    }

    // Only the EXISTS clause is self-referencing; the `orders` INNER JOIN must stay unwrapped.
    let mixed_sql = planner
        .plan_mod_json(&my, "upd_join_other_exists_self", &json!([]))
        .unwrap()
        .unwrap()
        .sql;
    assert_eq!(mixed_sql.matches("NO_MERGE").count(), 1, "{mixed_sql}");
    let where_pos = mixed_sql.find(" WHERE ").unwrap();
    let nm_pos = mixed_sql.find("NO_MERGE").unwrap();
    assert!(nm_pos > where_pos, "expected NO_MERGE only in WHERE: {mixed_sql}");
}

#[test]
fn self_referencing_detection_handles_mixed_case_scan_in_raw_ir() {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    let plan = ModPlan {
        table: "users".into(),
        row_type: RecordType::new(fields),
        generated: Default::default(),
        kind: ModPlanKind::Delete {
            predicates: vec![],
            exists_filters: vec![ModExistsFilter {
                positive: true,
                source: simple_scan_graph("USERS", None),
                left_row: RowId(0),
                right_row: RowId(1),
                pred: ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Bool(true)),
                    ty: Type::bool(),
                },
            }],
        },
        returning: None,
    };
    let sql = lower_mod(&plan, &[]).unwrap().unwrap().sql;
    assert!(sql.contains("NO_MERGE"), "expected case-insensitive self-ref wrap: {sql}");
}

// ============================================================================
// filter_join / exclude_join and update_from_join placeholder order
// ============================================================================

#[test]
fn filter_join_and_exclude_join_param_order_and_pruning() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, tier VARCHAR(16) NOT NULL, secret VARCHAR(64) NOT NULL);
CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, amount BIGINT NOT NULL, tag VARCHAR(16) NOT NULL);
CREATE TABLE bans (user_id BIGINT PRIMARY KEY, reason VARCHAR(32) NOT NULL);
"#;
    let src = r#"
import schema::users;
import schema::orders;
import schema::bans;

query eligible(tier: text, min_amt: int, tags: List<text>, bad_reason: text) {
    users
        .filter(\u -> u.tier == tier)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amt),
            \(u, o) -> u.id == o.user_id && o.tag in tags,
        )
        .exclude_join(bans, \(u, b) -> u.id == b.user_id && b.reason == bad_reason)
        .map(\u -> { id: u.id })
}

modify upd_params(new_tier: text, cur_tier: text, min_amt: int, min_oid: int, bad_reason: text) {
    users
        .filter(\u -> u.tier == cur_tier)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amt),
            \(u, o) -> u.id == o.user_id && o.id >= min_oid,
        )
        .exclude_join(bans, \(u, b) -> u.id == b.user_id && b.reason == bad_reason)
        .update(\u -> u { tier: new_tier })
}

modify del_params(cur_tier: text, bad_reason: text) {
    users
        .filter(\u -> u.tier == cur_tier)
        .filter_join(bans, \(u, b) -> u.id == b.user_id && b.reason == bad_reason)
        .delete()
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    let q = planner
        .plan_query_json(&m, "eligible", &json!(["gold", 100, ["a", "b"], "fraud"]))
        .unwrap();
    assert!(!q.sql.contains("secret"), "unused column leaked: {}", q.sql);
    assert_eq!(count_placeholders(&q.sql), q.params.len());
    assert_eq!(
        q.params,
        vec![
            Some(MysqlScalar::Text("gold".into())),
            Some(MysqlScalar::Int(100)),
            Some(MysqlScalar::Text("a".into())),
            Some(MysqlScalar::Text("b".into())),
            Some(MysqlScalar::Text("fraud".into())),
        ]
    );

    let u = planner
        .plan_mod_json(&m, "upd_params", &json!(["vip", "gold", 50, 9, "spam"]))
        .unwrap()
        .unwrap();
    assert_eq!(count_placeholders(&u.sql), u.params.len());
    assert_eq!(
        u.params,
        vec![
            Some(MysqlScalar::Text("vip".into())),
            Some(MysqlScalar::Text("gold".into())),
            Some(MysqlScalar::Int(50)),
            Some(MysqlScalar::Int(9)),
            Some(MysqlScalar::Text("spam".into())),
        ]
    );
    // Plain update uses unqualified LHS.
    assert!(u.sql.contains("UPDATE `users` SET `tier` = ? WHERE"), "{}", u.sql);

    let d = planner
        .plan_mod_json(&m, "del_params", &json!(["free", "abuse"]))
        .unwrap()
        .unwrap();
    assert_eq!(count_placeholders(&d.sql), d.params.len());
    assert_eq!(
        d.params,
        vec![
            Some(MysqlScalar::Text("free".into())),
            Some(MysqlScalar::Text("abuse".into())),
        ]
    );
}

#[test]
fn filter_join_missing_predicate_in_raw_ir_errors() {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    let rt = Type::Record(RecordType::new(fields));
    let g = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "a".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Scan { table: "b".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Join {
                    kind: JoinKind::Filter,
                    left: RelId(0),
                    right: RelId(1),
                    left_row: RowId(0),
                    right_row: RowId(1),
                    pred: None,
                    proj: None,
                    merged_keys: vec![],
                },
                row_type: rt,
            },
        ],
        root: RelId(2),
        row_lock: None,
    };
    assert!(lower(&g, &[]).unwrap_err().0.contains("missing predicate"));
}

#[test]
fn update_from_join_placeholder_order_qualified_lhs_unfiltered_and_empty_noop() {
    let ddl = r#"
CREATE TABLE products (sku VARCHAR(32) PRIMARY KEY, price BIGINT NOT NULL, active TINYINT(1) NOT NULL);
CREATE TABLE staging (sku VARCHAR(32) PRIMARY KEY, price BIGINT NOT NULL, batch BIGINT NOT NULL);
CREATE TABLE allowlist (sku VARCHAR(32) PRIMARY KEY, region VARCHAR(16) NOT NULL);
"#;
    let src = r#"
import schema::products;
import schema::staging;
import schema::allowlist;

type ProdRow = { sku: text, price: int, active: bool };
type StgRow = { sku: text, price: int, batch: int };

modify sync_full(
    only_active: bool,
    batches: List<int>,
    min_p: int,
    bonus: int,
    new_active: bool,
    region: text,
) {
    products
        .filter(\p -> p.active == only_active)
        .filter_join(allowlist, \(p, a) -> p.sku == a.sku && a.region == region)
        .update_from_join(
            staging.filter(\s -> s.batch in batches),
            \(p, s) -> p.sku == s.sku && s.price >= min_p,
            \(p, s) -> p { price: s.price + bonus, active: new_active },
        )
}

modify sync_unfiltered(bonus: int) {
    products.update_from_join(
        staging,
        \(p, s) -> p.sku == s.sku,
        \(p, s) -> p { price: s.price + bonus },
    )
}

modify sync_reused(x: int) {
    products
        .filter(\p -> p.price > x)
        .update_from_join(
            staging.filter(\s -> s.batch == x),
            \(p, s) -> p.sku == s.sku && s.price >= x,
            \(p, s) -> p { price: s.price + x },
        )
}

modify sync_dynamic(apply: bool) {
    var upd: \(ProdRow, StgRow) -> ProdRow = \(p, _s) -> p;
    if apply {
        upd = \(p, s) -> p { price: s.price };
    }
    products.update_from_join(staging, \(p, s) -> p.sku == s.sku, upd)
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    let full = planner
        .plan_mod_json(&m, "sync_full", &json!([true, [10, 20], 120, 5, false, "us"]))
        .unwrap()
        .unwrap();
    // Both LHS assignments must be table-qualified.
    assert!(full.sql.contains("`products`.`price` ="), "{}", full.sql);
    assert!(full.sql.contains("`products`.`active` ="), "{}", full.sql);
    // Exact placeholder order: JOIN (10, 20) -> ON (120) -> SET (active/price) -> WHERE (true) -> EXISTS (us).
    assert_eq!(count_placeholders(&full.sql), 7, "{}", full.sql);
    let active_pos = full.sql.find("`products`.`active` =").unwrap();
    let price_pos = full.sql.find("`products`.`price` =").unwrap();
    let (set_first, set_second) = if active_pos < price_pos {
        (Some(MysqlScalar::Bool(false)), Some(MysqlScalar::Int(5)))
    } else {
        (Some(MysqlScalar::Int(5)), Some(MysqlScalar::Bool(false)))
    };
    assert_eq!(
        full.params,
        vec![
            Some(MysqlScalar::Int(10)),
            Some(MysqlScalar::Int(20)),
            Some(MysqlScalar::Int(120)),
            set_first,
            set_second,
            Some(MysqlScalar::Bool(true)),
            Some(MysqlScalar::Text("us".into())),
        ]
    );

    // Unfiltered update_from_join omits WHERE clause.
    let unf = planner
        .plan_mod_json(&m, "sync_unfiltered", &json!([3]))
        .unwrap()
        .unwrap();
    assert!(!unf.sql.contains(" WHERE "), "{}", unf.sql);
    assert_eq!(unf.params, vec![Some(MysqlScalar::Int(3))]);

    // Reused param appears four times in exact order.
    let reused = planner
        .plan_mod_json(&m, "sync_reused", &json!([7]))
        .unwrap()
        .unwrap();
    assert_eq!(count_placeholders(&reused.sql), 4);
    assert_eq!(reused.params, vec![Some(MysqlScalar::Int(7)); 4]);

    // Dynamic empty updater yields None.
    assert!(planner.plan_mod_json(&m, "sync_dynamic", &json!([false])).unwrap().is_none());
    assert!(planner.plan_mod_json(&m, "sync_dynamic", &json!([true])).unwrap().is_some());
}

#[test]
fn update_from_join_with_group_by_and_cte_sources() {
    let ddl = r#"
CREATE TABLE accounts (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL, active TINYINT(1) NOT NULL);
CREATE TABLE ledger (id BIGINT PRIMARY KEY, acct_id BIGINT NOT NULL, delta BIGINT NOT NULL);
"#;
    let src = r#"
import schema::accounts;
import schema::ledger;

modify apply_totals(min_delta: int, min_sum: int, flag: bool) {
    let totals = ledger
        .filter(\l -> l.delta >= min_delta)
        .group_by(:acct_id, \g -> { acct_id: g.acct_id, total: sum(g.delta) });
    accounts
        .filter(\a -> a.active == flag)
        .update_from_join(
            totals,
            \(a, t) -> a.id == t.acct_id && (t.total ?? 0) >= min_sum,
            \(a, t) -> a { balance: a.balance + (t.total ?? 0) },
        )
}

modify apply_cte(cutoff: int, bonus: int) {
    let recent = ledger.filter(\l -> l.id > cutoff);
    let combined = recent.union_all(recent);
    accounts.update_from_join(
        combined,
        \(a, l) -> a.id == l.acct_id,
        \(a, l) -> a { balance: l.delta + bonus },
    )
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    let agg = planner.plan_mod_json(&m, "apply_totals", &json!([10, 50, true])).unwrap().unwrap();
    assert!(agg.sql.contains("GROUP BY"), "{}", agg.sql);
    assert!(agg.sql.contains("SET `accounts`.`balance` ="), "{}", agg.sql);
    assert_eq!(count_placeholders(&agg.sql), 3);
    assert_eq!(
        agg.params,
        vec![
            Some(MysqlScalar::Int(10)),
            Some(MysqlScalar::Int(50)),
            Some(MysqlScalar::Bool(true)),
        ]
    );

    let cte = planner.plan_mod_json(&m, "apply_cte", &json!([5, 3])).unwrap().unwrap();
    assert!(cte.sql.contains("INNER JOIN (WITH `__cte_"), "{}", cte.sql);
    assert_eq!(count_placeholders(&cte.sql), 2);
    assert_eq!(cte.params, vec![Some(MysqlScalar::Int(5)), Some(MysqlScalar::Int(3))]);
}

// ============================================================================
// on_conflict and insert variants
// ============================================================================

#[test]
fn on_conflict_dynamic_empty_updater_bulk_and_insert_rel() {
    let ddl = r#"
CREATE TABLE items (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    sku VARCHAR(64) NOT NULL DEFAULT 's',
    name VARCHAR(255) NOT NULL DEFAULT 'n',
    qty BIGINT NOT NULL DEFAULT 0
);
CREATE TABLE incoming (
    sku VARCHAR(64) NOT NULL,
    name VARCHAR(255) NOT NULL,
    qty BIGINT NOT NULL
);
"#;
    let src = r#"
import schema::items;
import schema::incoming;

type ItemRow = { id: int, sku: text, name: text, qty: int };
struct NewItem { sku: text, name: text, qty: int }

modify empty_ignore() {
    items.insert({}).on_conflict()
}

modify dyn_upsert(sku: text, name: text, qty: int, bump: Maybe<int>) {
    var upd: \(ItemRow, ItemRow) -> ItemRow = \(e, _x) -> e;
    if let b = bump {
        upd = \(e, x) -> e { name: x.name, qty: e.qty + b };
    }
    items.insert({ sku: sku, name: name, qty: qty }).on_conflict(upd)
}

modify bulk_ignore(rows: List<NewItem>) {
    items.insert(rows).on_conflict()
}

modify bulk_dyn_upsert(rows: List<NewItem>, apply: bool) {
    var upd: \(ItemRow, ItemRow) -> ItemRow = \(e, _x) -> e;
    if apply {
        upd = \(e, x) -> e { name: x.name };
    }
    items.insert(rows).on_conflict(upd)
}

modify from_rel_plain(min_q: int) {
    items.insert(incoming.filter(\i -> i.qty >= min_q).map(\i -> { sku: i.sku, name: i.name, qty: i.qty }))
}

modify from_rel_ignore(min_q: int) {
    items.insert(incoming.filter(\i -> i.qty >= min_q).map(\i -> { sku: i.sku, name: i.name, qty: i.qty })).on_conflict()
}

modify from_rel_upsert(min_q: int, bonus: int) {
    items
        .insert(incoming.filter(\i -> i.qty >= min_q).map(\i -> { sku: i.sku, name: i.name, qty: i.qty }))
        .on_conflict(\(e, x) -> e { qty: x.qty + bonus })
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    let ei = planner.plan_mod_json(&m, "empty_ignore", &json!([])).unwrap().unwrap();
    assert_eq!(
        ei.sql,
        "INSERT INTO `items` () VALUES () ON DUPLICATE KEY UPDATE `id` = `items`.`id`"
    );

    // Dynamic empty updater becomes a no-op ON DUPLICATE KEY UPDATE (per SEMANTICS.md).
    let d0 = planner.plan_mod_json(&m, "dyn_upsert", &json!(["A", "One", 1, null])).unwrap().unwrap();
    assert!(d0.sql.starts_with("INSERT INTO `items`"), "{}", d0.sql);
    assert!(
        d0.sql.ends_with("ON DUPLICATE KEY UPDATE `sku` = `items`.`sku`"),
        "{}",
        d0.sql
    );
    assert_eq!(d0.params.len(), 3);

    // Dynamic non-empty updater emits ON DUPLICATE KEY UPDATE with RHS param trailing insert params.
    let d1 = planner.plan_mod_json(&m, "dyn_upsert", &json!(["A", "One", 1, 9])).unwrap().unwrap();
    assert!(d1.sql.starts_with("INSERT INTO `items`"), "{}", d1.sql);
    assert!(d1.sql.contains("ON DUPLICATE KEY UPDATE"), "{}", d1.sql);
    assert!(d1.sql.contains("`items`.`qty`"), "{}", d1.sql);
    assert!(d1.sql.contains("VALUES(`name`)"), "{}", d1.sql);
    assert_eq!(count_placeholders(&d1.sql), 4);
    assert_eq!(d1.params.last(), Some(&Some(MysqlScalar::Int(9))));

    // Bulk ignore & empty bulk noop.
    assert!(planner.plan_mod_json(&m, "bulk_ignore", &json!([[]])).unwrap().is_none());
    let bi = planner
        .plan_mod_json(
            &m,
            "bulk_ignore",
            &json!([[{"sku": "A", "name": "One", "qty": 1}, {"sku": "B", "name": "Two", "qty": 2}]]),
        )
        .unwrap()
        .unwrap();
    assert!(bi.sql.starts_with("INSERT INTO `items`"), "{}", bi.sql);
    assert!(
        bi.sql.ends_with("ON DUPLICATE KEY UPDATE `sku` = `items`.`sku`"),
        "{}",
        bi.sql
    );
    assert_eq!(bi.params.len(), 6);

    let bd0 = planner
        .plan_mod_json(&m, "bulk_dyn_upsert", &json!([[{"sku": "A", "name": "One", "qty": 1}], false]))
        .unwrap()
        .unwrap();
    assert!(bd0.sql.starts_with("INSERT INTO `items`"), "{}", bd0.sql);
    assert!(
        bd0.sql.ends_with("ON DUPLICATE KEY UPDATE `sku` = `items`.`sku`"),
        "{}",
        bd0.sql
    );

    // InsertRel variants and param order.
    let rp = planner.plan_mod_json(&m, "from_rel_plain", &json!([5])).unwrap().unwrap();
    assert!(rp.sql.starts_with("INSERT INTO `items` ("), "{}", rp.sql);
    assert!(rp.sql.contains(") AS `_src`"), "{}", rp.sql);
    assert_eq!(rp.params, vec![Some(MysqlScalar::Int(5))]);

    let ri = planner.plan_mod_json(&m, "from_rel_ignore", &json!([5])).unwrap().unwrap();
    assert!(ri.sql.starts_with("INSERT INTO `items` ("), "{}", ri.sql);
    assert!(
        ri.sql.ends_with("ON DUPLICATE KEY UPDATE `name` = `items`.`name`"),
        "{}",
        ri.sql
    );

    let ru = planner.plan_mod_json(&m, "from_rel_upsert", &json!([5, 11])).unwrap().unwrap();
    assert!(ru.sql.contains("ON DUPLICATE KEY UPDATE `qty` = (VALUES(`qty`) + ?)"), "{}", ru.sql);
    assert_eq!(ru.params, vec![Some(MysqlScalar::Int(5)), Some(MysqlScalar::Int(11))]);
}

#[test]
fn insert_rel_empty_columns_does_not_emit_invalid_select_1() {
    let plan = ModPlan {
        table: "def_t".into(),
        row_type: RecordType::new(BTreeMap::new()),
        generated: Default::default(),
        kind: ModPlanKind::InsertRel {
            columns: vec![],
            source: simple_scan_graph("src", None),
            on_conflict: None,
        },
        returning: None,
    };
    let res = lower_mod(&plan, &[]);
    // MySQL/MariaDB rejects `INSERT INTO def_t () SELECT 1 FROM ...` with ERROR 1136.
    assert!(res.is_err(), "expected error for empty InsertRel columns, got {res:?}");
}

// ============================================================================
// Window functions, IS NULL sort-order emulation, and sort/limit/offset fusion
// ============================================================================

#[test]
fn sort_nulls_emulation_and_limit_offset_fusion() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::t;
query defaults() { t.map(\r -> { id: r.id, a: r.a, b: r.b }).sort(:a, :b desc) }
query explicit() { t.map(\r -> { id: r.id, a: r.a, b: r.b }).sort(:a asc unknowns_first, :b desc unknowns_last) }
query off_then_lim() { t.sort(:id asc).offset(5).limit(10).map(\r -> { id: r.id }) }
query lim_then_off() { t.sort(:id asc).limit(10).offset(5).map(\r -> { id: r.id }) }
query lim_only() { t.map(\r -> { id: r.id }).limit(0) }
query root_sort() { t.map(\r -> { id: r.id }).sort(:id asc) }
query inner_sort() { t.sort(:id asc).map(\r -> { id: r.id }) }
query shared_sort() {
    let s = t.sort(:id asc);
    s.limit(3).union_all(s.limit(5)).map(\r -> { id: r.id })
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    // Default: asc -> unknowns_last (`IS NULL ASC`), desc -> unknowns_first (`IS NULL DESC`).
    let def = planner.plan_query_json(&m, "defaults", &json!([])).unwrap().sql;
    assert!(def.contains(".`a` IS NULL) ASC, "), "{def}");
    assert!(def.contains(".`b` IS NULL) DESC, "), "{def}");

    let exp = planner.plan_query_json(&m, "explicit", &json!([])).unwrap().sql;
    assert!(exp.contains(".`a` IS NULL) DESC, "), "{exp}");
    assert!(exp.contains(".`b` IS NULL) ASC, "), "{exp}");

    // offset(5).limit(10) fuses into LIMIT 10 OFFSET 5.
    let ol = planner.plan_query_json(&m, "off_then_lim", &json!([])).unwrap().sql;
    assert!(ol.contains("ORDER BY") && ol.contains("LIMIT 10 OFFSET 5"), "{ol}");

    // limit(10).offset(5) must NOT fuse into LIMIT 10 OFFSET 5.
    let lo = planner.plan_query_json(&m, "lim_then_off", &json!([])).unwrap().sql;
    assert!(!lo.contains("LIMIT 10 OFFSET 5"), "{lo}");
    assert!(lo.contains("LIMIT 10") && lo.contains("LIMIT 18446744073709551615 OFFSET 5"), "{lo}");

    let l0 = planner.plan_query_json(&m, "lim_only", &json!([])).unwrap().sql;
    assert!(l0.ends_with("LIMIT 0"), "{l0}");

    // Root sort has no synthetic LIMIT; inner sort adds LIMIT 18446744073709551615.
    let rs = planner.plan_query_json(&m, "root_sort", &json!([])).unwrap().sql;
    assert!(!rs.contains("LIMIT"), "{rs}");
    let is = planner.plan_query_json(&m, "inner_sort", &json!([])).unwrap().sql;
    assert!(is.contains("LIMIT 18446744073709551615"), "{is}");

    // Shared sort becomes a CTE and keeps its own synthetic LIMIT inside the CTE.
    let ss = planner.plan_query_json(&m, "shared_sort", &json!([])).unwrap().sql;
    assert!(ss.starts_with("WITH `__cte_"), "{ss}");
    assert!(ss.contains("LIMIT 18446744073709551615"), "{ss}");
}

#[test]
fn window_functions_frames_and_unbounded_range_keeps_is_null() {
    let ddl = "CREATE TABLE sales (id BIGINT PRIMARY KEY, grp VARCHAR(16) NOT NULL, day BIGINT NOT NULL, amt BIGINT);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query q() {
    schema::sales
        .window(\s -> s { grand: sum(s.amt), cnt_all: count(), cnt_amt: count(s.amt) })
        .window(partition(:grp), \s -> s { grp_avg: avg(s.amt), grp_min: min(s.amt), grp_max: max(s.amt) })
        .window(sort(:day asc unknowns_first), range(..=@), \s -> s { run_range: sum(s.amt) })
        .window(sort(:day asc), rows(@-1..=@+1), \s -> s { slide: sum(s.amt) })
        .window(sort(:day asc), rows(..=), \s -> s { full_rows: sum(s.amt) })
        .window(sort(:day asc), rows(@..=), \s -> s { tail_rows: sum(s.amt) })
        .window(partition(:grp), sort(:day desc unknowns_first), \s -> {
            id: s.id,
            grand: s.grand,
            cnt_all: s.cnt_all,
            cnt_amt: s.cnt_amt,
            grp_avg: s.grp_avg,
            grp_min: s.grp_min,
            grp_max: s.grp_max,
            run_range: s.run_range,
            slide: s.slide,
            full_rows: s.full_rows,
            tail_rows: s.tail_rows,
            rk: rank(),
            drk: dense_rank(),
            nt: ntile(4),
            pr: percent_rank(),
            cd: cume_dist(),
            lg: lag(s.amt, 1, 0),
            ld: lead(s.amt),
            fv: first_value(s.amt),
            lv: last_value(s.amt),
            nv: nth_value(s.amt, 2),
        })
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m, "q", &json!([])).unwrap().sql;

    assert!(sql.contains("OVER ()"), "{sql}");
    assert!(sql.contains("OVER (PARTITION BY "), "{sql}");
    assert!(sql.contains("ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"), "{sql}");
    assert!(sql.contains("ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING"), "{sql}");
    assert!(sql.contains("ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"), "{sql}");
    // Unbounded `range(..=@)` has NO offset, so it must preserve the `IS NULL` prefix.
    let range_idx = sql.find("RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW").unwrap();
    let order_idx = sql[..range_idx].rfind("ORDER BY ").unwrap();
    assert!(
        sql[order_idx..range_idx].contains("IS NULL) DESC"),
        "expected IS NULL preserved for offset-free range: {}",
        &sql[order_idx..range_idx]
    );
    for fn_call in [
        "RANK() OVER",
        "DENSE_RANK() OVER",
        "NTILE(4) OVER",
        "PERCENT_RANK() OVER",
        "CUME_DIST() OVER",
        "LAG(",
        "LEAD(",
        "FIRST_VALUE(",
        "LAST_VALUE(",
        "NTH_VALUE(",
        "COUNT(*) OVER",
    ] {
        assert!(sql.contains(fn_call), "missing {fn_call} in {sql}");
    }
}

#[test]
fn window_call_outside_window_node_in_raw_ir_errors() {
    let mut fields = BTreeMap::new();
    fields.insert("rn".to_string(), Type::int());
    let rt = Type::Record(RecordType::new(fields));
    let proj_fields = vec![(
        "rn".to_string(),
        ScalarIr {
            kind: ScalarIrKind::WindowCall {
                kind: WindowFnKind::RowNumber,
                args: vec![],
            },
            ty: Type::int(),
        },
    )];
    let g = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(proj_fields),
                        ty: rt.clone(),
                    },
                },
                row_type: rt,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    assert!(lower(&g, &[]).unwrap_err().0.contains("outside window context"));
}

// ============================================================================
// MysqlPlanner, check_module_header, plan_query_value, decode_args_json, FFI
// ============================================================================

#[test]
fn check_module_header_accepts_mysql_and_mariadb_rejects_others() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let src = r#"
query q() { schema::t.map(\r -> { id: r.id }) }
modify m() { schema::t.insert({ id: 1 }) }
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let base = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();

    for ok_dialect in ["mysql", "mariadb"] {
        let mut m = base.clone();
        m.dialect = ok_dialect.to_string();
        assert!(planner.plan_query(&m, "q", vec![]).is_ok());
        assert!(planner.plan_query_json(&m, "q", &json!([])).is_ok());
        assert!(planner.plan_query_value(&m, "q", vec![]).is_ok());
        assert!(planner.plan_query_value_json(&m, "q", &json!([])).is_ok());
        assert!(planner.plan_mod(&m, "m", vec![]).is_ok());
        assert!(planner.plan_mod_json(&m, "m", &json!([])).is_ok());
    }

    for bad_dialect in ["postgres", "sqlite", "", "MYSQL", "MariaDB"] {
        let mut m = base.clone();
        m.dialect = bad_dialect.to_string();
        assert!(matches!(planner.plan_query(&m, "q", vec![]), Err(MysqlError::Module(_))));
        assert!(matches!(planner.plan_query_json(&m, "q", &json!([])), Err(MysqlError::Module(_))));
        assert!(matches!(planner.plan_query_value(&m, "q", vec![]), Err(MysqlError::Module(_))));
        assert!(matches!(planner.plan_query_value_json(&m, "q", &json!([])), Err(MysqlError::Module(_))));
        assert!(matches!(planner.plan_mod(&m, "m", vec![]), Err(MysqlError::Module(_))));
        assert!(matches!(planner.plan_mod_json(&m, "m", &json!([])), Err(MysqlError::Module(_))));
    }

    for bad_ver in [FORMAT_VERSION.wrapping_sub(1), FORMAT_VERSION + 1] {
        let mut m = base.clone();
        m.format_version = bad_ver;
        let err = planner.plan_query_json(&m, "q", &json!([])).unwrap_err();
        assert!(err.to_string().contains("format_version"), "{err}");
    }

    assert!(matches!(planner.plan_query_json(&base, "nope", &json!([])), Err(MysqlError::Module(_))));
    assert!(matches!(planner.plan_query_value_json(&base, "nope", &json!([])), Err(MysqlError::Module(_))));
    assert!(matches!(planner.plan_mod_json(&base, "nope", &json!([])), Err(MysqlError::Module(_))));
    assert!(matches!(planner.plan_query_json(&base, "q", &json!({})), Err(MysqlError::Args(_))));
    assert!(matches!(planner.plan_query_json(&base, "q", &json!([1])), Err(MysqlError::Args(_))));
}

#[test]
fn plan_query_value_nested_shapes_scalars_wire_and_cardinality() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::t;

enum Choice {
    Empty,
    Single(First<{ id: int }>),
    Pair(int, text),
    Named { rows: rel { id: int }, flag: bool },
}

struct Envelope {
    c: Choice,
    tup: (int, text),
    list: List<Choice>,
    raw: blob,
    js_ok: json,
    js_raw: json,
    num: numeric,
    d: date,
}

query env(flag: bool, raw: blob, js_ok: json, js_raw: json, num: numeric, d: date) -> Envelope {
    let r = t.map(\x -> { id: x.id });
    Envelope {
        c: Choice::Single(r.first()),
        tup: (9, "ok"),
        list: [Choice::Empty, Choice::Pair(1, "p"), Choice::Named { rows: r, flag: flag }],
        raw: raw,
        js_ok: js_ok,
        js_raw: js_raw,
        num: num,
        d: d,
    }
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();
    let planned = planner
        .plan_query_value_json(
            &m,
            "env",
            &json!([true, [1, 2, 3], {"k": "v"}, "not-json", "12.50", "2025-05-01"]),
        )
        .unwrap();
    assert_eq!(planned.queries.len(), 2);
    assert_eq!(planned.queries[0].cardinality, RowCardinality::Optional);
    assert_eq!(planned.queries[1].cardinality, RowCardinality::Many);

    let wire = planned.to_json_wire().unwrap();
    assert_eq!(wire.queries.len(), 2);
    assert_eq!(wire.template, planned.template);

    // Optional with >1 rows picks the first row.
    let mat = planned
        .materialize(
            "env",
            vec![
                vec![json!({"id": 10}), json!({"id": 20})],
                vec![json!({"id": 1})],
            ],
        )
        .unwrap();
    assert_eq!(
        mat,
        json!({
            "c": { "Single": { "id": 10 } },
            "tup": [9, "ok"],
            "list": ["Empty", { "Pair": [1, "p"] }, { "Named": { "rows": [{"id": 1}], "flag": true } }],
            "raw": "AQID",
            "js_ok": { "k": "v" },
            "js_raw": "not-json",
            "num": "12.50",
            "d": "2025-05-01",
        })
    );

    // Wrong result count errors.
    assert!(planned.materialize("env", vec![vec![]]).is_err());
    assert!(planned.materialize("env", vec![vec![], vec![], vec![]]).is_err());

    // Direct PlannedQueryValue with non-slot object containing `$rpcql_rel` alongside extra key is untouched.
    let pv = PlannedQueryValue {
        queries: vec![PlannedQuerySlot {
            sql: PlannedSql {
                sql: "SELECT 1".into(),
                params: vec![],
            },
            cardinality: RowCardinality::One,
        }],
        template: json!({
            "real": { REL_SLOT_KEY: 0 },
            "extra_key": { REL_SLOT_KEY: 0, "other": 1 },
            "oob": { REL_SLOT_KEY: 99 },
        }),
    };
    let out = pv.materialize("x", vec![vec![json!({"v": 7})]]).unwrap();
    assert_eq!(out["real"], json!({"v": 7}));
    assert_eq!(out["extra_key"], json!({ REL_SLOT_KEY: 0, "other": 1 }));
    assert_eq!(out["oob"], json!({ REL_SLOT_KEY: 99 }));
}

#[test]
fn materialize_does_not_overwrite_user_json_scalar_matching_rel_slot_sentinel() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
struct Resp { payload: json, row: One<{ id: int }> }
query q(payload: json) -> Resp {
    Resp { payload: payload, row: schema::t.map(\r -> { id: r.id }).one() }
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sentinel = json!({ REL_SLOT_KEY: 0 });
    let planned = MysqlPlanner::new()
        .plan_query_value_json(&m, "q", &json!([sentinel]))
        .unwrap();
    let out = planned
        .materialize("q", vec![vec![json!({ "id": 999 })]])
        .unwrap();
    assert_eq!(out["payload"], sentinel, "user JSON scalar was clobbered by slot splice");
    assert_eq!(out["row"], json!({ "id": 999 }));
}

#[test]
fn planner_respects_budgets() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query loop_q() {
    var i = 0;
    while i < 1000 { i = i + 1; }
    schema::t.map(\r -> { id: r.id })
}
query two_q() -> (rel { id: int }, rel { id: int }) {
    (schema::t.map(\r -> { id: r.id }), schema::t.map(\r -> { id: r.id }))
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let mut b = Budgets::default();
    b.max_steps = 20;
    assert!(matches!(
        MysqlPlanner::new().with_budgets(b).plan_query_json(&m, "loop_q", &json!([])),
        Err(MysqlError::Runtime(_))
    ));
    let mut b2 = Budgets::default();
    b2.max_queries = 1;
    assert!(matches!(
        MysqlPlanner::new().with_budgets(b2).plan_query_value_json(&m, "two_q", &json!([])),
        Err(MysqlError::Runtime(_))
    ));
}

#[test]
fn planned_sql_to_json_wire_all_variants_and_non_finite_float() {
    let ps = PlannedSql {
        sql: "SELECT ?".into(),
        params: vec![
            None,
            Some(MysqlScalar::Bool(true)),
            Some(MysqlScalar::Int(-42)),
            Some(MysqlScalar::Float8(1.5)),
            Some(MysqlScalar::Numeric("9.99".into())),
            Some(MysqlScalar::Text("hi".into())),
            Some(MysqlScalar::Blob(vec![])),
            Some(MysqlScalar::Blob(vec![b'f'])),
            Some(MysqlScalar::Blob(vec![b'f', b'o'])),
            Some(MysqlScalar::Blob(vec![b'f', b'o', b'o'])),
            Some(MysqlScalar::Datetime("2025-01-01 00:00:00".into())),
            Some(MysqlScalar::Timestamp("2025-01-01 00:00:00".into())),
            Some(MysqlScalar::Date("2025-01-01".into())),
            Some(MysqlScalar::Time("01:02:03".into())),
            Some(MysqlScalar::Json("{\"a\":1}".into())),
        ],
    };
    let wire = ps.to_json_wire().unwrap();
    assert_eq!(
        wire.params,
        vec![
            MysqlParamJson::Null,
            MysqlParamJson::Bool { value: true },
            MysqlParamJson::Int { value: -42 },
            MysqlParamJson::Float8 { value: 1.5 },
            MysqlParamJson::Numeric { value: "9.99".into() },
            MysqlParamJson::Text { value: "hi".into() },
            MysqlParamJson::Blob { value: "".into() },
            MysqlParamJson::Blob { value: "Zg==".into() },
            MysqlParamJson::Blob { value: "Zm8=".into() },
            MysqlParamJson::Blob { value: "Zm9v".into() },
            MysqlParamJson::Datetime { value: "2025-01-01 00:00:00".into() },
            MysqlParamJson::Timestamp { value: "2025-01-01 00:00:00".into() },
            MysqlParamJson::Date { value: "2025-01-01".into() },
            MysqlParamJson::Time { value: "01:02:03".into() },
            MysqlParamJson::Json { value: "{\"a\":1}".into() },
        ]
    );

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let bad_ps = PlannedSql {
            sql: "?".into(),
            params: vec![Some(MysqlScalar::Float8(bad))],
        };
        assert!(bad_ps.to_json_wire().is_err(), "expected error for {bad}");
    }
}

#[test]
fn decode_value_and_args_json_covers_scalars_blobs_structs_and_enums() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
struct S { req: int, opt: Maybe<text> }
enum E { U, One(int), Two(int, bool), St { a: int, b: Maybe<int> } }
query q(s: S, e: E, tup: (int, text), xs: List<int>) {
    schema::t.map(\r -> { id: r.id })
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let q = &m.queries[0];

    let args = decode_args_json(
        &m,
        "query",
        "q",
        &q.named_params,
        &json!([{"req": 1}, "U", [2, "x"], null]),
    )
    .unwrap();
    assert_eq!(args.len(), 4);
    assert_eq!(args[3], Value::List(vec![]));
    assert_eq!(decode_value_json(&m, &Type::Unit, &json!(null)).unwrap(), Value::Unit);
    assert_eq!(decode_value_json(&m, &Type::Unit, &json!({})).unwrap(), Value::Unit);

    // Blob formats: hex (lower/upper), empty hex, base64 (with whitespace and padding), byte array.
    let blob_ty = Type::scalar("blob");
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("\\x")).unwrap(), Value::Scalar(MysqlScalar::Blob(vec![])));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("\\x0aFF")).unwrap(), Value::Scalar(MysqlScalar::Blob(vec![0x0a, 0xff])));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("\\X1234")).unwrap(), Value::Scalar(MysqlScalar::Blob(vec![0x12, 0x34])));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("")).unwrap(), Value::Scalar(MysqlScalar::Blob(vec![])));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("Zg==")).unwrap(), Value::Scalar(MysqlScalar::Blob(b"f".to_vec())));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("Zm8=")).unwrap(), Value::Scalar(MysqlScalar::Blob(b"fo".to_vec())));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!("Zm 9v\n")).unwrap(), Value::Scalar(MysqlScalar::Blob(b"foo".to_vec())));
    assert_eq!(decode_value_json(&m, &blob_ty, &json!([0, 255])).unwrap(), Value::Scalar(MysqlScalar::Blob(vec![0, 255])));

    // Numeric & JSON accept both string and literal JSON values.
    assert_eq!(decode_value_json(&m, &Type::scalar("numeric"), &json!(12.5)).unwrap(), Value::Scalar(MysqlScalar::Numeric("12.5".into())));
    assert_eq!(decode_value_json(&m, &Type::scalar("numeric"), &json!("12.50")).unwrap(), Value::Scalar(MysqlScalar::Numeric("12.50".into())));
    assert_eq!(decode_value_json(&m, &Type::scalar("json"), &json!({"a": 1})).unwrap(), Value::Scalar(MysqlScalar::Json("{\"a\":1}".into())));

    // Valid enum forms.
    let e_ty = &q.named_params[1].1;
    assert!(decode_value_json(&m, e_ty, &json!("U")).is_ok());
    assert!(decode_value_json(&m, e_ty, &json!({"U": null})).is_ok());
    assert!(decode_value_json(&m, e_ty, &json!({"One": 5})).is_ok());
    assert!(decode_value_json(&m, e_ty, &json!({"Two": [5, true]})).is_ok());
    assert!(decode_value_json(&m, e_ty, &json!({"St": {"a": 1}})).is_ok());

    // Error cases.
    let s_ty = &q.named_params[0].1;
    let tup_ty = &q.named_params[2].1;
    for (ty, bad) in [
        (Type::int(), json!(null)),
        (Type::int(), json!(1.5)),
        (Type::bool(), json!(1)),
        (Type::scalar("float8"), json!("1.5")),
        (Type::scalar("text"), json!(123)),
        (Type::scalar("date"), json!(123)),
        (Type::scalar("time"), json!(123)),
        (Type::scalar("datetime"), json!(123)),
        (Type::scalar("timestamp"), json!(123)),
        (blob_ty.clone(), json!("\\x123")),
        (blob_ty.clone(), json!("\\xzz")),
        (blob_ty.clone(), json!("abc")),
        (blob_ty.clone(), json!("!!!!")),
        (blob_ty.clone(), json!([256])),
        (blob_ty.clone(), json!([-1])),
        (blob_ty.clone(), json!(42)),
        (Type::scalar("unknown_scalar"), json!("x")),
        (Type::list(Type::int()), json!("not-list")),
        (tup_ty.clone(), json!([1])),
        (tup_ty.clone(), json!("not-tuple")),
        (s_ty.clone(), json!({})),
        (s_ty.clone(), json!("not-obj")),
        (e_ty.clone(), json!("NoSuch")),
        (e_ty.clone(), json!("One")),
        (e_ty.clone(), json!({"A": 1, "B": 2})),
        (e_ty.clone(), json!({"NoSuch": 1})),
        (e_ty.clone(), json!({"Two": [1]})),
        (e_ty.clone(), json!({"Two": 1})),
        (e_ty.clone(), json!({"St": {}})),
        (e_ty.clone(), json!({"St": 1})),
    ] {
        assert!(decode_value_json(&m, &ty, &bad).is_err(), "expected err for {ty} <- {bad}");
    }
}

#[test]
fn decode_base64_rejects_misplaced_and_excess_padding() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile("query q() { schema::t.map(\\r -> { id: r.id }) }", &cat, &MysqlDialect)
        .unwrap()
        .module;
    let blob_ty = Type::scalar("blob");
    for bad in ["====", "A===", "A=AA", "AA==AA=="] {
        let res = decode_value_json(&m, &blob_ty, &json!(bad));
        assert!(res.is_err(), "expected invalid base64 `{bad}` to error, got {res:?}");
    }
}

#[test]
fn ffi_roundtrip_and_null_guards() {
    unsafe {
        // Introspection SQL, `free(NULL)`, and header rejection over the C ABI are covered by
        // `polish_ix_ffi_tests`.
        // Null pointer error checks.
        let mut out_mod: *mut RpcqlMysqlModule = ptr::null_mut();
        let mut out_err: *mut std::ffi::c_char = ptr::null_mut();
        assert_eq!(rpcql_mysql_module_load(ptr::null(), &mut out_mod, &mut out_err), 1);
        assert!(out_mod.is_null());
        assert!(!out_err.is_null());
        rpcql_mysql_string_free(out_err);

        let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT NOT NULL); CREATE TABLE u (id BIGINT PRIMARY KEY);";
        let src = r#"
query q() { schema::t.map(\r -> { id: r.id }).lock_for_share() }
query qv() -> First<{ id: int }> { schema::t.map(\r -> { id: r.id }).first() }
modify m() { schema::t.insert({ id: 1, x: 2 }) }
"#;
        let cat = MariadbDialect.load_schema_ddl(ddl).unwrap();
        let compiled = rpcql_compiler::compile(src, &cat, &MariadbDialect).unwrap();
        let mod_json = CString::new(serde_json::to_string(&compiled.module).unwrap()).unwrap();
        assert_eq!(rpcql_mysql_module_load(mod_json.as_ptr(), &mut out_mod, &mut out_err), 0);
        assert!(!out_mod.is_null());
        assert!(out_err.is_null());

        let mut out_plan: *mut std::ffi::c_char = ptr::null_mut();
        let q = CString::new("q").unwrap();
        let empty = CString::new("[]").unwrap();
        assert_eq!(
            rpcql_mysql_plan_query_json(out_mod, q.as_ptr(), empty.as_ptr(), &mut out_plan, &mut out_err),
            0
        );
        let plan_str = CStr::from_ptr(out_plan).to_str().unwrap().to_string();
        rpcql_mysql_string_free(out_plan);
        assert!(plan_str.contains("LOCK IN SHARE MODE"), "{plan_str}");

        let qv = CString::new("qv").unwrap();
        assert_eq!(
            rpcql_mysql_plan_query_value_json(out_mod, qv.as_ptr(), empty.as_ptr(), &mut out_plan, &mut out_err),
            0
        );
        let qv_str = CStr::from_ptr(out_plan).to_str().unwrap().to_string();
        rpcql_mysql_string_free(out_plan);
        assert!(qv_str.contains("$rpcql_rel"), "{qv_str}");

        let mm = CString::new("m").unwrap();
        assert_eq!(
            rpcql_mysql_plan_mod_json(out_mod, mm.as_ptr(), empty.as_ptr(), &mut out_plan, &mut out_err),
            0
        );
        rpcql_mysql_string_free(out_plan);

        // Schema verification via FFI attaches full schema hint when unreferenced table `u` is also missing.
        let bad_cols = CString::new("[]").unwrap();
        assert_eq!(rpcql_mysql_verify_schema_json(out_mod, bad_cols.as_ptr(), &mut out_err), 1);
        let err_str = CStr::from_ptr(out_err).to_str().unwrap().to_string();
        rpcql_mysql_string_free(out_err);
        assert!(err_str.contains("additional difference"), "{err_str}");

        // Null `mod` handle rejected.
        assert_eq!(
            rpcql_mysql_plan_query_json(ptr::null(), q.as_ptr(), empty.as_ptr(), &mut out_plan, &mut out_err),
            1
        );
        rpcql_mysql_string_free(out_err);

        rpcql_mysql_module_free(out_mod);
    }
}

#[test]
fn ffi_plan_mod_returns_json_null_for_noop_update() {
    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT NOT NULL);";
    let src = r#"
type Row = { id: int, x: int };
modify patch(id: int, v: Maybe<int>) {
    var u: \Row -> Row = \r -> r;
    if let nv = v { u = \r -> r { x: nv }; }
    schema::t.filter(\r -> r.id == id).update(u)
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let mod_json = CString::new(serde_json::to_string(&m).unwrap()).unwrap();
    let name = CString::new("patch").unwrap();
    let args = CString::new("[1, null]").unwrap();
    unsafe {
        let mut handle: *mut RpcqlMysqlModule = ptr::null_mut();
        let mut out_plan: *mut std::ffi::c_char = ptr::null_mut();
        let mut out_err: *mut std::ffi::c_char = ptr::null_mut();
        assert_eq!(rpcql_mysql_module_load(mod_json.as_ptr(), &mut handle, &mut out_err), 0);
        assert_eq!(
            rpcql_mysql_plan_mod_json(handle, name.as_ptr(), args.as_ptr(), &mut out_plan, &mut out_err),
            0
        );
        assert_eq!(CStr::from_ptr(out_plan).to_str().unwrap(), "null");
        rpcql_mysql_string_free(out_plan);
        rpcql_mysql_module_free(handle);
    }
}

// ============================================================================
// Escaping, quoting, joins, set ops, host calls, and IN edge cases
// ============================================================================

#[test]
fn quote_ident_and_string_literal_escaping() {
    assert_eq!(quote_ident("users"), "`users`");
    assert_eq!(quote_ident(""), "``");
    assert_eq!(quote_ident("select"), "`select`");
    assert_eq!(quote_ident("a`b"), "`a``b`");
    assert_eq!(quote_ident("a``b"), "`a````b`");
    assert_eq!(quote_ident("has space"), "`has space`");

    let ddl = "CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query q() {
    schema::t.filter(\r ->
        r.s == "it's" && r.s == "a\\b" && r.s == "\\'" && r.s == "line1\nline2\t\"q\"`bt`"
    ).map(\r -> { id: r.id })
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let sql = MysqlPlanner::new().plan_query_json(&m, "q", &json!([])).unwrap().sql;
    assert!(sql.contains("'it''s'"), "{sql}");
    assert!(sql.contains("'a\\\\b'"), "{sql}");
    assert!(sql.contains("'\\\\'''"), "{sql}");
    assert!(sql.contains("\"q\"`bt`"), "{sql}");
    assert!(parse_mysql_sql(&sql).is_ok(), "unparseable escaped SQL: {sql}");
}

#[test]
fn string_literal_nul_byte_is_escaped() {
    let mut fields = BTreeMap::new();
    fields.insert("s".to_string(), Type::scalar("text"));
    let rt = Type::Record(RecordType::new(fields));
    let proj = vec![(
        "s".to_string(),
        ScalarIr {
            kind: ScalarIrKind::Literal(Literal::String("a\0b".into())),
            ty: Type::scalar("text"),
        },
    )];
    let g = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(proj),
                        ty: rt.clone(),
                    },
                },
                row_type: rt,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    let sql = lower(&g, &[]).unwrap().sql;
    assert!(!sql.contains('\0'), "raw NUL byte emitted in SQL: {sql:?}");
    assert!(sql.contains("'a\\0b'"), "expected \\0 escape in SQL: {sql:?}");
}

#[test]
fn joins_set_ops_distinct_cte_param_dedup_and_host_calls() {
    let ddl = "CREATE TABLE a (k BIGINT PRIMARY KEY, s VARCHAR(32) NOT NULL, opt BIGINT); CREATE TABLE b (k BIGINT PRIMARY KEY, v BIGINT NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::a;
import schema::b;

query ops(pat: text, cutoff: int, ids: List<Maybe<int>>) {
    let base = a.filter(\x -> x.k > cutoff && like(x.s, pat));
    let u = base.map(\x -> { k: x.k }).union(base.map(\x -> { k: x.k })).distinct();
    let j = u
        .left_join(b, \(x, y) -> x.k == y.k, \(x, y) -> { k: x.k, v: y.v })
        .right_join(b, \(x, y) -> x.k == y.k, \(x, y) -> { k: y.k, v: x.v })
        .cross_join(a, \(x, y) -> { k: x.k, s: replace(lower(y.s), substr(y.s, 1, 2), upper("z")), c: y.opt ?? 0, flag: if is_unknown(y.opt) { 1 } else { 0 }, in_l: y.k in ids, in_empty: y.k in [1, 2], now_s: uuid() });
    j
}

query set_kinds() {
    let p = a.map(\x -> { k: x.k });
    let q = b.map(\x -> { k: x.k });
    p.union(q).union_all(q).intersect(p).except(q)
}
"#;
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planner = MysqlPlanner::new();
    let planned = planner
        .plan_query_json(&m, "ops", &json!(["%x%", 10, [1, null]]))
        .unwrap();
    assert!(planned.sql.starts_with("WITH `__cte_"), "{}", planned.sql);
    assert!(planned.sql.contains(" LIKE "), "{}", planned.sql);
    assert!(planned.sql.contains("SELECT DISTINCT "), "{}", planned.sql);
    assert!(planned.sql.contains("LEFT JOIN"), "{}", planned.sql);
    assert!(planned.sql.contains("RIGHT JOIN"), "{}", planned.sql);
    assert!(planned.sql.contains("CROSS JOIN"), "{}", planned.sql);
    assert!(planned.sql.contains("COALESCE("), "{}", planned.sql);
    assert!(planned.sql.contains("CASE WHEN"), "{}", planned.sql);
    assert!(planned.sql.contains("IS NULL"), "{}", planned.sql);
    assert!(planned.sql.contains("replace(lower("), "{}", planned.sql);
    assert!(planned.sql.contains("substr("), "{}", planned.sql);
    assert!(planned.sql.contains("uuid()"), "{}", planned.sql);
    assert!(planned.sql.contains("IN (1, 2)"), "{}", planned.sql);
    // CTE `base` is emitted once, so `cutoff` and `pat` each bind once, followed by `ids` (`1`, `null`).
    assert_eq!(count_placeholders(&planned.sql), planned.params.len());
    assert_eq!(
        planned.params,
        vec![
            Some(MysqlScalar::Int(10)),
            Some(MysqlScalar::Text("%x%".into())),
            Some(MysqlScalar::Int(1)),
            None,
        ]
    );

    let sk = planner.plan_query_json(&m, "set_kinds", &json!([])).unwrap().sql;
    assert!(sk.contains(" UNION "), "{sk}");
    assert!(sk.contains(" UNION ALL "), "{sk}");
    assert!(sk.contains(" INTERSECT "), "{sk}");
    assert!(sk.contains(" EXCEPT "), "{sk}");
}

#[test]
fn mysql_concat_host_fn_callable_in_query() {
    let ddl = "CREATE TABLE t (a VARCHAR(16) NOT NULL, b VARCHAR(16) NOT NULL);";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    assert!(MysqlDialect.scalar_fn_sig("concat").is_some());
    let src = "query q() { schema::t.map(\\r -> { s: concat(r.a, r.b) }) }";
    let compiled = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap();
    let sql = MysqlPlanner::new()
        .plan_query_json(&compiled.module, "q", &json!([]))
        .unwrap()
        .sql;
    assert!(sql.contains("concat("), "{sql}");
}

#[test]
fn mysql_and_mariadb_allow_left_join_row_lock_and_skip_generated_col_in_on_conflict() {
    let ddl = r#"
CREATE TABLE a (id BIGINT AUTO_INCREMENT PRIMARY KEY, a_gen BIGINT GENERATED ALWAYS AS (id + 1) STORED);
CREATE TABLE b (id BIGINT PRIMARY KEY, aid BIGINT NOT NULL);
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let lock_src = "query q() { schema::a.left_join(schema::b, \\(a, b) -> a.id == b.aid, \\(a, _b) -> { id: a.id }).lock_for_update() }";
    assert!(rpcql_compiler::compile(lock_src, &cat, &MysqlDialect).is_ok());
    assert!(rpcql_compiler::compile(lock_src, &cat, &MariadbDialect).is_ok());

    let ins_src = "modify m() { schema::a.insert({}).on_conflict() }";
    let compiled = rpcql_compiler::compile(ins_src, &cat, &MysqlDialect).unwrap();
    let sql = MysqlPlanner::new()
        .plan_mod_json(&compiled.module, "m", &json!([]))
        .unwrap()
        .unwrap()
        .sql;
    assert_eq!(
        sql,
        "INSERT INTO `a` () VALUES () ON DUPLICATE KEY UPDATE `id` = `a`.`id`"
    );
}

#[test]
fn raw_ir_noop_update_skips_generated_inserted_columns() {
    let mut fields = BTreeMap::new();
    fields.insert("a_gen".to_string(), Type::int());
    fields.insert("b".to_string(), Type::int());
    fields.insert("c_fallback".to_string(), Type::int());
    let plan = ModPlan {
        table: "t".into(),
        row_type: RecordType::new(fields),
        generated: std::collections::BTreeSet::from(["a_gen".to_string()]),
        kind: ModPlanKind::InsertValues {
            columns: vec!["a_gen".into(), "b".into()],
            values: vec![
                ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Int(1)),
                    ty: Type::int(),
                },
                ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Int(2)),
                    ty: Type::int(),
                },
            ],
            on_conflict: Some(OnConflictClause {
                target: vec![],
                action: OnConflictAction::DoNothing,
            }),
        },
        returning: None,
    };
    let sql = lower_mod(&plan, &[]).unwrap().unwrap().sql;
    assert_eq!(
        sql,
        "INSERT INTO `t` (`a_gen`, `b`) VALUES (1, 2) ON DUPLICATE KEY UPDATE `b` = `t`.`b`"
    );
}

#[test]
fn raw_ir_in_param_shape_errors() {
    let mut fields = BTreeMap::new();
    fields.insert("x".to_string(), Type::bool());
    let rt = Type::Record(RecordType::new(fields));
    let proj = vec![(
        "x".to_string(),
        ScalarIr {
            kind: ScalarIrKind::InParam {
                expr: Box::new(ScalarIr {
                    kind: ScalarIrKind::Literal(Literal::Int(1)),
                    ty: Type::int(),
                }),
                param: 0,
            },
            ty: Type::bool(),
        },
    )];
    let g = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan { table: "t".into() },
                row_type: rt.clone(),
            },
            RelNode {
                id: RelId(1),
                kind: RelNodeKind::Map {
                    input: RelId(0),
                    row: RowId(0),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(proj),
                        ty: rt.clone(),
                    },
                },
                row_type: rt,
            },
        ],
        root: RelId(1),
        row_lock: None,
    };
    assert!(lower(&g, &[]).unwrap_err().0.contains("missing param shape"));
    assert!(lower(&g, &[ParamShape::Scalar]).unwrap_err().0.contains("expected list param shape"));
    assert!(lower(&g, &[ParamShape::List(0)]).unwrap().sql.contains("FALSE"));
}

// ============================================================================
// Schema verification and catalog_from_mysql_columns
// ============================================================================

#[test]
fn catalog_from_mysql_columns_maps_all_types_and_normalizes_case() {
    let rows = vec![
        col_info("Users", "B1", "BOOL", "tinyint(1)", true),
        col_info("USERS", "B2", "boolean", "tinyint(1)", false),
        col_info("users", "t1", " tinyint ", " TINYINT(1) ", true),
        col_info("users", "t1u", "tinyint", "tinyint(1) unsigned zerofill", true),
        col_info("users", "t2", "tinyint", "tinyint(2)", true),
        col_info("users", "t10", "tinyint", "tinyint(10)", true),
        col_info("users", "tplain", "tinyint", "tinyint", true),
        col_info("users", "yr", "year", "year(4)", true),
        col_info("users", "bt", "bit", "bit(1)", true),
        col_info("users", "dp", "double precision", "double", true),
        col_info("users", "fx", "fixed", "decimal(10,0)", true),
        col_info("users", "st", "set", "set('a','b')", true),
        col_info("users", "en", "enum", "enum('a','b')", true),
        col_info("users", "lb", "longblob", "longblob", true),
        col_info("users", "geo", "geometry", "geometry", false),
    ];
    let cat = catalog_from_mysql_columns(&rows);
    let u = cat.get("users").unwrap();
    assert_eq!(u.columns.get("b1"), Some(&Type::bool()));
    assert_eq!(u.columns.get("b2"), Some(&Type::maybe(Type::bool())));
    assert_eq!(u.columns.get("t1"), Some(&Type::bool()));
    assert_eq!(u.columns.get("t1u"), Some(&Type::bool()));
    assert_eq!(u.columns.get("t2"), Some(&Type::int()));
    assert_eq!(u.columns.get("t10"), Some(&Type::int()));
    assert_eq!(u.columns.get("tplain"), Some(&Type::int()));
    assert_eq!(u.columns.get("yr"), Some(&Type::int()));
    assert_eq!(u.columns.get("bt"), Some(&Type::int()));
    assert_eq!(u.columns.get("dp"), Some(&Type::scalar("float8")));
    assert_eq!(u.columns.get("fx"), Some(&Type::scalar("numeric")));
    assert_eq!(u.columns.get("st"), Some(&Type::scalar("text")));
    assert_eq!(u.columns.get("en"), Some(&Type::scalar("text")));
    assert_eq!(u.columns.get("lb"), Some(&Type::scalar("blob")));
    assert_eq!(u.columns.get("geo"), Some(&Type::maybe(Type::scalar("geometry"))));

    assert!(parse_mysql_sql(MYSQL_INTROSPECT_SQL).is_ok());
    assert!(MYSQL_INTROSPECT_SQL.contains("information_schema.columns"));
}

#[test]
fn verify_module_mysql_schema_nullability_unreferenced_and_hints() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, bio TEXT, required_col INT NOT NULL, meta JSON);
CREATE TABLE unref_a (id INT PRIMARY KEY);
CREATE TABLE unref_b (id INT PRIMARY KEY);
"#;
    let src = "query q() { schema::users.map(\\u -> { id: u.id, bio: u.bio, required_col: u.required_col }) }";
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let m = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;

    // Narrowing `bio` (Maybe<text> -> text), omitting unreferenced `meta` and unreferenced tables `unref_a`/`unref_b`,
    // adding an extra table, and using uppercase names all succeed.
    let ok_live = vec![
        col_info("USERS", "ID", "bigint", "bigint(20)", true),
        col_info("USERS", "BIO", "text", "text", true),
        col_info("USERS", "REQUIRED_COL", "int", "int(11)", true),
        col_info("extra_tbl", "id", "int", "int", true),
    ];
    verify_module_mysql_schema(&m, &ok_live).unwrap();

    // Widening `required_col` (int -> Maybe<int>) and missing `bio` both fail and are reported.
    let bad_live = vec![
        col_info("users", "id", "bigint", "bigint(20)", true),
        col_info("users", "required_col", "int", "int(11)", false),
        col_info("users", "meta", "json", "json", false),
        col_info("unref_a", "id", "int", "int", true),
        col_info("unref_b", "id", "int", "int", true),
    ];
    let mut err0 = verify_module_mysql_schema(&m, &bad_live).unwrap_err();
    assert_eq!(err0.mismatches.len(), 2);
    assert!(err0.mismatches.iter().any(|mm| matches!(mm, SchemaMismatch::MissingColumn { column, .. } if column == "bio")));
    assert!(err0.mismatches.iter().any(|mm| matches!(mm, SchemaMismatch::ColumnTypeMismatch { column, .. } if column == "required_col")));

    // Zero additional diffs leaves `note` as None.
    attach_full_schema_hint(&mut err0, &m.schema, &bad_live);
    assert_eq!(err0.note, None);

    // One additional diff uses singular wording.
    let one_extra = vec![
        col_info("users", "id", "bigint", "bigint(20)", true),
        col_info("users", "required_col", "int", "int(11)", false),
        col_info("users", "meta", "json", "json", false),
        col_info("unref_a", "id", "int", "int", true),
    ];
    let mut err1 = verify_module_mysql_schema(&m, &one_extra).unwrap_err();
    attach_full_schema_hint(&mut err1, &m.schema, &one_extra);
    assert!(err1.note.as_deref().unwrap().contains("1 additional difference against"), "{:?}", err1.note);

    // Two additional diffs use plural wording.
    let two_extra = vec![
        col_info("users", "id", "bigint", "bigint(20)", true),
        col_info("users", "required_col", "int", "int(11)", false),
        col_info("users", "meta", "json", "json", false),
    ];
    let mut err2 = verify_module_mysql_schema(&m, &two_extra).unwrap_err();
    attach_full_schema_hint(&mut err2, &m.schema, &two_extra);
    assert!(err2.note.as_deref().unwrap().contains("2 additional differences against"), "{:?}", err2.note);

    // Missing referenced table.
    let err_tbl = verify_module_mysql_schema(&m, &[]).unwrap_err();
    assert!(matches!(err_tbl.mismatches.as_slice(), [SchemaMismatch::MissingTable { table }] if table == "users"));

    // Documented MariaDB behavior: JSON column reported as `longtext` mismatches DDL `JSON`.
    let json_src = "query q() { schema::users.map(\\u -> { meta: u.meta }) }";
    let json_mod = rpcql_compiler::compile(json_src, &cat, &MariadbDialect).unwrap().module;
    let maria_live = vec![col_info("users", "meta", "longtext", "longtext", false)];
    assert!(verify_module_mysql_schema(&json_mod, &maria_live).is_err());

    // Direct `verify_mysql_schema` checks an entire catalog, including empty tables.
    let mut empty_cat = Catalog::new();
    empty_cat.add_table(TableSchema::new("empty_tbl", BTreeMap::new()));
    assert!(verify_mysql_schema(&empty_cat, &[]).is_err());
}

// ============================================================================
// Positional `?` parameter ordering and placeholder collision safety
// ============================================================================

fn count_unquoted_qmarks(sql: &str) -> usize {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i = (i + 2).min(b.len());
                    } else if b[i] == q {
                        i += 1;
                        if i < b.len() && b[i] == q {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'`' => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'`' {
                        i += 1;
                        if i < b.len() && b[i] == b'`' {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i < b.len() {
                    if i + 1 < b.len() && b[i] == b'*' && b[i + 1] == b'/' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < b.len()
                && b[i + 1] == b'-'
                && (i + 2 == b.len() || b[i + 2] <= b' ') =>
            {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'?' => {
                count += 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    count
}

#[test]
fn positional_param_order_map_and_filter_both_dialects() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, tag VARCHAR(32) NOT NULL);";
    let src = r#"
import schema::items;

query map_where(min_id: int, bonus: int, label: text) {
    items
        .filter(\r -> r.id > min_id)
        .map(\r -> { a_label: label, b_total: r.val + bonus })
}

query nested_map_filter(w1: int, s1: int, w2: int, s2: int) {
    items
        .filter(\r -> r.id > w1)
        .map(\r -> { id: r.id, mid: r.val + s1 })
        .filter(\r -> r.mid < w2)
        .map(\r -> { out_v: r.mid * s2 })
}

query in_param_select_and_where(allowed: List<int>, target_tag: text, extra: List<int>) {
    items
        .filter(\r -> r.tag == target_tag && r.id in extra)
        .map(\r -> { ok: r.id in allowed })
}

query composite_slots(w1: int, s1: int, w2: int, s2: int) {
    (
        items.filter(\r -> r.id == w1).map(\r -> { v: r.val + s1 }),
        items.filter(\r -> r.id == w2).map(\r -> { v: r.val + s2 }),
    )
}
"#;
    let planner = MysqlPlanner::new();
    for dialect in [&MysqlDialect as &dyn Dialect, &MariadbDialect as &dyn Dialect] {
        let cat = dialect.load_schema_ddl(ddl).unwrap();
        let m = rpcql_compiler::compile(src, &cat, dialect).unwrap().module;

        // SELECT fields are emitted in BTreeMap key order: a_label, b_total, then FROM WHERE min_id.
        let p = planner
            .plan_query_json(&m, "map_where", &json!([10, 5, "hi"]))
            .unwrap();
        assert!(!p.sql.contains('\0'), "{}: {}", dialect.name(), p.sql);
        assert!(parse_mysql_sql(&p.sql).is_ok(), "{}: {}", dialect.name(), p.sql);
        assert_eq!(count_unquoted_qmarks(&p.sql), 3, "{}", p.sql);
        assert!(p.sql.find("`a_label`").unwrap() < p.sql.find("`b_total`").unwrap());
        assert!(p.sql.find("`b_total`").unwrap() < p.sql.find("WHERE").unwrap());
        assert_eq!(
            p.params,
            vec![
                Some(MysqlScalar::Text("hi".into())),
                Some(MysqlScalar::Int(5)),
                Some(MysqlScalar::Int(10)),
            ],
            "{}: {}",
            dialect.name(),
            p.sql
        );

        // Nested: outer SELECT (s2) -> inner SELECT (s1) -> inner WHERE (w1) -> outer WHERE (w2).
        let nested = planner
            .plan_query_json(&m, "nested_map_filter", &json!([1, 2, 3, 4]))
            .unwrap();
        assert!(!nested.sql.contains('\0'));
        assert!(parse_mysql_sql(&nested.sql).is_ok(), "{}", nested.sql);
        assert_eq!(count_unquoted_qmarks(&nested.sql), 4, "{}", nested.sql);
        assert_eq!(
            nested.params,
            vec![
                Some(MysqlScalar::Int(4)),
                Some(MysqlScalar::Int(2)),
                Some(MysqlScalar::Int(1)),
                Some(MysqlScalar::Int(3)),
            ],
            "{}: {}",
            dialect.name(),
            nested.sql
        );

        // IN list in SELECT precedes WHERE scalar and IN list.
        let in_p = planner
            .plan_query_json(&m, "in_param_select_and_where", &json!([[7, 8], "k", [9, 10]]))
            .unwrap();
        assert_eq!(count_unquoted_qmarks(&in_p.sql), 5, "{}", in_p.sql);
        assert_eq!(
            in_p.params,
            vec![
                Some(MysqlScalar::Int(7)),
                Some(MysqlScalar::Int(8)),
                Some(MysqlScalar::Text("k".into())),
                Some(MysqlScalar::Int(9)),
                Some(MysqlScalar::Int(10)),
            ]
        );

        // Empty IN list in SELECT lowers to FALSE without shifting WHERE params.
        let in_empty = planner
            .plan_query_json(&m, "in_param_select_and_where", &json!([[], "k", [9]]))
            .unwrap();
        assert!(in_empty.sql.contains("FALSE AS `ok`"), "{}", in_empty.sql);
        assert_eq!(
            in_empty.params,
            vec![Some(MysqlScalar::Text("k".into())), Some(MysqlScalar::Int(9))]
        );

        // Composite plan_query_value finalizes each slot independently.
        let cv = planner
            .plan_query_value_json(&m, "composite_slots", &json!([11, 22, 33, 44]))
            .unwrap();
        assert_eq!(cv.queries.len(), 2);
        assert_eq!(
            cv.queries[0].sql.params,
            vec![Some(MysqlScalar::Int(22)), Some(MysqlScalar::Int(11))]
        );
        assert_eq!(
            cv.queries[1].sql.params,
            vec![Some(MysqlScalar::Int(44)), Some(MysqlScalar::Int(33))]
        );
    }
}

#[test]
fn positional_param_order_group_by_aggregate_join_window_cte_and_set_op() {
    let ddl = r#"
CREATE TABLE sales (id BIGINT PRIMARY KEY, grp VARCHAR(16) NOT NULL, day BIGINT NOT NULL, amt BIGINT NOT NULL);
CREATE TABLE targets (grp VARCHAR(16) PRIMARY KEY, quota BIGINT NOT NULL);
"#;
    let src = r#"
import schema::sales;
import schema::targets;

query grouped(min_amt: int, bonus: int, min_total: int) {
    sales
        .filter(\s -> s.amt >= min_amt)
        .group_by(:grp, \g -> { grp: g.grp, total: (sum(g.amt) ?? 0) + bonus })
        .filter(\g -> g.total >= min_total)
}

query agg_all(min_amt: int, offset_v: int) {
    sales
        .filter(\s -> s.amt >= min_amt)
        .aggregate(\g -> { total: (sum(g.amt) ?? 0) + offset_v })
}

query joined(l_min: int, l_add: int, r_min: int, on_gap: int, sel_mul: int) {
    let l = sales.filter(\s -> s.amt > l_min).map(\s -> { grp: s.grp, v: s.amt + l_add });
    let r = targets.filter(\t -> t.quota > r_min);
    l.inner_join(
        r,
        \(x, y) -> x.grp == y.grp && x.v >= y.quota + on_gap,
        \(x, y) -> { grp: x.grp, score: (x.v - y.quota) * sel_mul },
    )
}

query windowed(min_amt: int, add_sum: int, lag_add: int, lag_def: int) {
    sales
        .filter(\s -> s.amt >= min_amt)
        .window(partition(:grp), sort(:day asc), \s -> {
            a_sum: (sum(s.amt) ?? 0) + add_sum,
            b_prev: lag(s.amt + lag_add, 1, lag_def),
        })
}

query sorted_limited(min_amt: int, add_v: int) {
    sales
        .filter(\s -> s.amt >= min_amt)
        .map(\s -> { id: s.id, v: s.amt + add_v })
        .sort(:v desc)
        .offset(1)
        .limit(5)
}

query with_cte_and_set_op(cte_w: int, cte_s: int, out_w: int, out_s: int, br_w: int, br_s: int) {
    let base = sales
        .filter(\s -> s.amt > cte_w)
        .map(\s -> { id: s.id, v: s.amt + cte_s });
    let branch = sales
        .filter(\s -> s.amt < br_w)
        .map(\s -> { id: s.id, v: s.amt + br_s });
    base.union_all(base)
        .union_all(branch)
        .filter(\r -> r.v > out_w)
        .map(\r -> { id: r.id, v: r.v + out_s })
}
"#;
    let planner = MysqlPlanner::new();
    for dialect in [&MysqlDialect as &dyn Dialect, &MariadbDialect as &dyn Dialect] {
        let cat = dialect.load_schema_ddl(ddl).unwrap();
        let m = rpcql_compiler::compile(src, &cat, dialect).unwrap().module;

        // GroupBy: SELECT (bonus=20) -> inner WHERE (min_amt=10) -> outer WHERE/HAVING (min_total=30).
        let g = planner.plan_query_json(&m, "grouped", &json!([10, 20, 30])).unwrap();
        assert!(parse_mysql_sql(&g.sql).is_ok(), "{}", g.sql);
        assert_eq!(count_unquoted_qmarks(&g.sql), 3, "{}", g.sql);
        assert_eq!(
            g.params,
            vec![
                Some(MysqlScalar::Int(20)),
                Some(MysqlScalar::Int(10)),
                Some(MysqlScalar::Int(30)),
            ]
        );

        // Aggregate: SELECT (offset_v=99) -> WHERE (min_amt=12).
        let a = planner.plan_query_json(&m, "agg_all", &json!([12, 99])).unwrap();
        assert_eq!(
            a.params,
            vec![Some(MysqlScalar::Int(99)), Some(MysqlScalar::Int(12))]
        );

        // Join: SELECT (sel_mul=5) -> left SELECT (l_add=2) -> left WHERE (l_min=1)
        //       -> right WHERE (r_min=3) -> ON (on_gap=4).
        let j = planner.plan_query_json(&m, "joined", &json!([1, 2, 3, 4, 5])).unwrap();
        assert!(parse_mysql_sql(&j.sql).is_ok(), "{}", j.sql);
        assert_eq!(count_unquoted_qmarks(&j.sql), 5, "{}", j.sql);
        assert_eq!(
            j.params,
            vec![
                Some(MysqlScalar::Int(5)),
                Some(MysqlScalar::Int(2)),
                Some(MysqlScalar::Int(1)),
                Some(MysqlScalar::Int(3)),
                Some(MysqlScalar::Int(4)),
            ]
        );

        // Window: MySQL emits LAG(val, 1, def) -> [add_sum, lag_add, lag_def, min_amt];
        // MariaDB emits CASE WHEN ... <= (1) THEN (def) ELSE LAG(val, 1) ... -> [add_sum, lag_def, lag_add, min_amt].
        let w = planner.plan_query_json(&m, "windowed", &json!([10, 20, 30, 40])).unwrap();
        assert_eq!(count_unquoted_qmarks(&w.sql), 4, "{}", w.sql);
        let expected_w = if dialect.name() == "mariadb" {
            vec![20, 40, 30, 10]
        } else {
            vec![20, 30, 40, 10]
        };
        assert_eq!(
            w.params,
            expected_w.into_iter().map(|v| Some(MysqlScalar::Int(v))).collect::<Vec<_>>(),
            "{}: {}",
            dialect.name(),
            w.sql
        );

        // Sort + Offset + Limit wrapping Map + Filter.
        let sl = planner.plan_query_json(&m, "sorted_limited", &json!([7, 3])).unwrap();
        assert_eq!(
            sl.params,
            vec![Some(MysqlScalar::Int(3)), Some(MysqlScalar::Int(7))]
        );

        // CTE (cte_s=2, cte_w=1) -> outer SELECT (out_s=4) -> branch SELECT (br_s=6)
        // -> branch WHERE (br_w=5) -> outer WHERE (out_w=3).
        let c = planner
            .plan_query_json(&m, "with_cte_and_set_op", &json!([1, 2, 3, 4, 5, 6]))
            .unwrap();
        assert!(c.sql.starts_with("WITH `__cte_"), "{}", c.sql);
        assert_eq!(count_unquoted_qmarks(&c.sql), 6, "{}", c.sql);
        assert_eq!(
            c.params,
            vec![2, 1, 4, 6, 5, 3]
                .into_iter()
                .map(|v| Some(MysqlScalar::Int(v)))
                .collect::<Vec<_>>(),
            "{}: {}",
            dialect.name(),
            c.sql
        );
    }
}

#[test]
fn positional_param_order_modifications_and_locked_roots() {
    let ddl = r#"
CREATE TABLE items (id BIGINT PRIMARY KEY, a BIGINT NOT NULL, b BIGINT NOT NULL);
CREATE TABLE src (id BIGINT PRIMARY KEY, a BIGINT NOT NULL, b BIGINT NOT NULL);
CREATE TABLE opt_items (id BIGINT PRIMARY KEY, v BIGINT);
"#;
    let src_code = r#"
import schema::items;
import schema::src;
import schema::opt_items;

modify upd_swap_and_exists(set_a: int, set_b: int, w_id: int, ex_w: int, ex_s: int, ex_p: int) {
    let ex = src.filter(\s -> s.id > ex_w).map(\s -> { id: s.id, k: s.a + ex_s });
    items
        .filter(\r -> r.id == w_id)
        .filter_join(ex, \(r, e) -> r.id == e.id && e.k > ex_p)
        .update(\r -> r { a: r.b + set_a, b: r.a + set_b })
}

modify upd_from_mapped(src_w: int, src_s: int, on_v: int, set_v: int, w_v: int, ex_w: int, ex_s: int) {
    let mapped = src.filter(\s -> s.id > src_w).map(\s -> { id: s.id, delta: s.a + src_s });
    let ex = src.filter(\s -> s.b > ex_w).map(\s -> { id: s.id, tag: s.a + ex_s });
    items
        .filter(\r -> r.b < w_v)
        .filter_join(ex, \(r, e) -> r.id == e.id && e.tag > 0)
        .update_from_join(
            mapped,
            \(r, s) -> r.id == s.id && s.delta > on_v,
            \(r, s) -> r { a: s.delta + set_v },
        )
}

modify upd_self_ref_mapped(src_w: int, src_s: int, set_v: int, w_v: int) {
    let mapped = items.filter(\s -> s.id > src_w).map(\s -> { id: s.id, delta: s.a + src_s });
    items
        .filter(\r -> r.b == w_v)
        .update_from_join(
            mapped,
            \(r, s) -> r.id == s.id,
            \(r, s) -> r { a: s.delta + set_v },
        )
}

modify ins_rel_plain(w: int, s: int) {
    items.insert(src.filter(\r -> r.id > w).map(\r -> { id: r.id, a: r.a + s, b: r.b }))
}

modify ins_rel_noop(w: int, s: int) {
    items.insert(src.filter(\r -> r.id > w).map(\r -> { id: r.id, a: r.a + s, b: r.b })).on_conflict()
}

modify ins_rel_upsert(w: int, s: int, u_a: int) {
    items
        .insert(src.filter(\r -> r.id > w).map(\r -> { id: r.id, a: r.a + s, b: r.b }))
        .on_conflict(\(e, x) -> e { a: x.a + u_a })
}

modify del_exists_mapped(w: int, ex_w: int, ex_s: int) {
    let ex = src.filter(\s -> s.id > ex_w).map(\s -> { id: s.id, k: s.a + ex_s });
    items
        .filter(\r -> r.id == w)
        .filter_join(ex, \(r, e) -> r.id == e.id && e.k > 0)
        .delete()
}

query lock_flat(w: int, s: int) {
    items
        .filter(\r -> r.id > w)
        .map(\r -> { id: r.id, x: r.a + s })
        .sort(:x asc)
        .limit(3)
        .lock_for_update()
}

query lock_flat_maybe_sort(w: int, s: int) {
    opt_items
        .filter(\r -> r.id > w)
        .map(\r -> { id: r.id, x: r.v + s })
        .sort(:x asc)
        .limit(2)
        .lock_for_share()
}

struct NewItem { id: int, a: int, b: int }

modify ins_values_upsert(id: int, a: int, b: int, u: int) {
    items.insert({ id: id, a: a, b: b }).on_conflict(\(e, x) -> e { a: x.a + u })
}

modify ins_many_upsert(rows: List<NewItem>, u: int) {
    items.insert(rows).on_conflict(\(e, x) -> e { a: x.a + u })
}

modify mod_noop_case() -> mod int {
    mod::noop
}

query lock_fallback_derived(w1: int, s1: int, w2: int) {
    items
        .filter(\r -> r.id > w1)
        .map(\r -> { id: r.id, x: r.a + s1 })
        .limit(5)
        .filter(\r -> r.x > w2)
        .lock_for_update()
}
"#;
    let ints = |vs: &[i64]| vs.iter().map(|&v| Some(MysqlScalar::Int(v))).collect::<Vec<_>>();
    let planner = MysqlPlanner::new();
    for dialect in [&MysqlDialect as &dyn Dialect, &MariadbDialect as &dyn Dialect] {
        let cat = dialect.load_schema_ddl(ddl).unwrap();
        let m = rpcql_compiler::compile(src_code, &cat, dialect).unwrap().module;

        // UPDATE swap + EXISTS mapped source: SET (a=1, b=2) -> WHERE (3) -> EXISTS SELECT (5) -> EXISTS WHERE (4) -> EXISTS pred (6).
        let u = planner
            .plan_mod_json(&m, "upd_swap_and_exists", &json!([1, 2, 3, 4, 5, 6]))
            .unwrap()
            .unwrap();
        assert!(u.sql.contains("@_rpcql_0"), "{}", u.sql);
        assert_eq!(count_unquoted_qmarks(&u.sql), 6, "{}", u.sql);
        assert_eq!(u.params, ints(&[1, 2, 3, 5, 4, 6]), "{}", u.sql);

        // UPDATE ... JOIN mapped source + ON + SET + WHERE + EXISTS mapped source.
        let uf = planner
            .plan_mod_json(&m, "upd_from_mapped", &json!([1, 2, 3, 4, 5, 6, 7]))
            .unwrap()
            .unwrap();
        assert_eq!(count_unquoted_qmarks(&uf.sql), 7, "{}", uf.sql);
        assert_eq!(uf.params, ints(&[2, 1, 3, 4, 5, 7, 6]), "{}", uf.sql);

        // Self-referencing UPDATE ... JOIN (MySQL wraps in `/*+ NO_MERGE(...) */`).
        let usr = planner
            .plan_mod_json(&m, "upd_self_ref_mapped", &json!([10, 20, 30, 40]))
            .unwrap()
            .unwrap();
        if dialect.name() == "mysql" {
            assert!(usr.sql.contains("/*+ NO_MERGE("), "{}", usr.sql);
        }
        assert_eq!(count_unquoted_qmarks(&usr.sql), 4, "{}", usr.sql);
        assert_eq!(usr.params, ints(&[20, 10, 30, 40]), "{}", usr.sql);

        // InsertRel plain, noop_update, and DoUpdate (no double-finalization).
        let irp = planner.plan_mod_json(&m, "ins_rel_plain", &json!([1, 2])).unwrap().unwrap();
        assert_eq!(irp.params, ints(&[2, 1]), "{}", irp.sql);

        let irn = planner.plan_mod_json(&m, "ins_rel_noop", &json!([1, 2])).unwrap().unwrap();
        assert!(irn.sql.contains("ON DUPLICATE KEY UPDATE `a` = `items`.`a`"), "{}", irn.sql);
        assert_eq!(irn.params, ints(&[2, 1]), "{}", irn.sql);

        let iru = planner
            .plan_mod_json(&m, "ins_rel_upsert", &json!([1, 2, 3]))
            .unwrap()
            .unwrap();
        assert_eq!(count_unquoted_qmarks(&iru.sql), 3, "{}", iru.sql);
        assert_eq!(iru.params, ints(&[2, 1, 3]), "{}", iru.sql);

        // DELETE with mapped EXISTS source: WHERE (1) -> EXISTS SELECT (3) -> EXISTS WHERE (2).
        let del = planner
            .plan_mod_json(&m, "del_exists_mapped", &json!([1, 2, 3]))
            .unwrap()
            .unwrap();
        assert_eq!(del.params, ints(&[1, 3, 2]), "{}", del.sql);

        // Flattened locked root: SELECT (s=2) -> WHERE (w=1) -> ORDER BY (s=2).
        let lf = planner.plan_query_json(&m, "lock_flat", &json!([1, 2])).unwrap();
        assert!(lf.sql.ends_with("FOR UPDATE"), "{}", lf.sql);
        assert!(!lf.sql.contains("FROM ("), "expected flattened lock SQL: {}", lf.sql);
        assert_eq!(lf.params, ints(&[2, 1, 2]), "{}", lf.sql);

        let lfs = planner.plan_query_json(&m, "lock_flat_maybe_sort", &json!([1, 2])).unwrap();
        if dialect.name() == "mariadb" {
            assert!(lfs.sql.ends_with("LOCK IN SHARE MODE"), "{}", lfs.sql);
        } else {
            assert!(lfs.sql.ends_with("FOR SHARE"), "{}", lfs.sql);
        }
        assert_eq!(count_unquoted_qmarks(&lfs.sql), lfs.params.len(), "{}", lfs.sql);
        assert_eq!(lfs.params, ints(&[2, 1, 2, 2]), "{}", lfs.sql);

        // InsertValues, InsertMany, and Noop.
        let iv = planner
            .plan_mod_json(&m, "ins_values_upsert", &json!([1, 2, 3, 4]))
            .unwrap()
            .unwrap();
        assert!(iv.sql.starts_with("INSERT INTO `items` (`id`, `a`, `b`)"), "{}", iv.sql);
        assert_eq!(iv.params, ints(&[1, 2, 3, 4]), "{}", iv.sql);

        let im = planner
            .plan_mod_json(
                &m,
                "ins_many_upsert",
                &json!([[{"id": 1, "a": 2, "b": 3}, {"id": 4, "a": 5, "b": 6}], 9]),
            )
            .unwrap()
            .unwrap();
        assert!(im.sql.starts_with("INSERT INTO `items` (`id`, `a`, `b`)"), "{}", im.sql);
        assert_eq!(im.params, ints(&[1, 2, 3, 4, 5, 6, 9]), "{}", im.sql);
        assert!(planner.plan_mod_json(&m, "mod_noop_case", &json!([])).unwrap().is_none());

        // Non-flattened locked root falls back to derived query: SELECT (s1=2) -> inner WHERE (w1=1) -> outer WHERE (w2=3).
        let lfb = planner
            .plan_query_json(&m, "lock_fallback_derived", &json!([1, 2, 3]))
            .unwrap();
        assert!(lfb.sql.ends_with("FOR UPDATE"), "{}", lfb.sql);
        assert!(lfb.sql.contains("FROM ("), "{}", lfb.sql);
        assert_eq!(lfb.params, ints(&[2, 1, 3]), "{}", lfb.sql);
    }
}

#[test]
fn positional_param_collision_safety_literals_and_identifiers() {
    let weird_tbl = "t\0?0\0";
    let weird_col = "c`b\0?1\0";
    let trail_bs_col = "trail\\";
    let weird_alias = "out\0?0\0";

    let mut scan_fields = BTreeMap::new();
    scan_fields.insert(weird_col.to_string(), Type::int());
    scan_fields.insert(trail_bs_col.to_string(), Type::int());
    let scan_rt = Type::Record(RecordType::new(scan_fields));

    let mut out_fields = BTreeMap::new();
    out_fields.insert("a_lit".to_string(), Type::scalar("text"));
    out_fields.insert(weird_alias.to_string(), Type::int());
    out_fields.insert("z_agg".to_string(), Type::int());
    let out_rt = Type::Record(RecordType::new(out_fields));

    let tricky_lit = "\0?0\0 \\' \\\\ '' \\\0?1\0' /* \0?0\0 */ -- \0?0\0 # \0?0\0 ? `bt` \"dq\"";
    let lit_expr = ScalarIr {
        kind: ScalarIrKind::Literal(Literal::String(tricky_lit.to_string())),
        ty: Type::scalar("text"),
    };
    let sel_param = ScalarIr {
        kind: ScalarIrKind::Param(1),
        ty: Type::int(),
    };
    let where_param = ScalarIr {
        kind: ScalarIrKind::Param(0),
        ty: Type::int(),
    };

    let graph = RelGraph {
        nodes: vec![
            RelNode {
                id: RelId(0),
                kind: RelNodeKind::Scan {
                    table: weird_tbl.to_string(),
                },
                row_type: scan_rt.clone(),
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
                                    field: trail_bs_col.to_string(),
                                },
                                ty: Type::int(),
                            }),
                            right: Box::new(where_param),
                        },
                        ty: Type::bool(),
                    },
                },
                row_type: scan_rt,
            },
            RelNode {
                id: RelId(2),
                kind: RelNodeKind::Map {
                    input: RelId(1),
                    row: RowId(1),
                    proj: ScalarIr {
                        kind: ScalarIrKind::RecordLit(vec![
                            ("a_lit".to_string(), lit_expr),
                            (
                                weird_alias.to_string(),
                                ScalarIr {
                                    kind: ScalarIrKind::Binary {
                                        op: BinOp::Add,
                                        left: Box::new(ScalarIr {
                                            kind: ScalarIrKind::Col {
                                                row: RowId(1),
                                                field: weird_col.to_string(),
                                            },
                                            ty: Type::int(),
                                        }),
                                        right: Box::new(sel_param),
                                    },
                                    ty: Type::int(),
                                },
                            ),
                            (
                                "z_agg".to_string(),
                                ScalarIr {
                                    kind: ScalarIrKind::Agg {
                                        kind: AggKind::CountAll,
                                        arg: None,
                                    },
                                    ty: Type::int(),
                                },
                            ),
                        ]),
                        ty: out_rt.clone(),
                    },
                },
                row_type: out_rt,
            },
        ],
        root: RelId(2),
        row_lock: None,
    };

    let q = lower(&graph, &[ParamShape::Scalar, ParamShape::Scalar]).unwrap();
    // SELECT param (1) precedes WHERE param (0) even though `trail\` ends with `\` right before `= ?`.
    assert_eq!(
        q.param_bindings,
        vec![ParamBinding::Whole(1), ParamBinding::Whole(0)],
        "{:?}",
        q.sql
    );
    assert_eq!(count_unquoted_qmarks(&q.sql), 2, "{:?}", q.sql);
    // Backticked table, column, and alias containing raw NUL-delimited marker tokens survive untouched.
    assert!(q.sql.contains(&quote_ident(weird_tbl)), "{:?}", q.sql);
    assert!(q.sql.contains(&quote_ident(weird_col)), "{:?}", q.sql);
    assert!(q.sql.contains(&quote_ident(weird_alias)), "{:?}", q.sql);
    assert!(q.sql.contains(&format!("{} = ?)", quote_ident(trail_bs_col))), "{:?}", q.sql);
    // String literal is escaped (`\` -> `\\`, `'` -> `''`, `\0` -> `\0`) and kept intact.
    let expected_lit = format!(
        "'{}'",
        tricky_lit
            .replace('\\', "\\\\")
            .replace('\'', "''")
            .replace('\0', "\\0")
    );
    assert!(q.sql.contains(&expected_lit), "{:?}", q.sql);

    // `noop_update` with a backticked column name resembling a placeholder preserves it and the VALUES param.
    let mut row_fields = BTreeMap::new();
    row_fields.insert(weird_col.to_string(), Type::int());
    let plan = ModPlan {
        table: weird_tbl.to_string(),
        row_type: RecordType::new(row_fields),
        generated: Default::default(),
        kind: ModPlanKind::InsertValues {
            columns: vec![weird_col.to_string()],
            values: vec![ScalarIr {
                kind: ScalarIrKind::Param(0),
                ty: Type::int(),
            }],
            on_conflict: Some(OnConflictClause {
                target: vec![],
                action: OnConflictAction::DoNothing,
            }),
        },
        returning: None,
    };
    let m = lower_mod(&plan, &[ParamShape::Scalar]).unwrap().unwrap();
    assert_eq!(m.param_bindings, vec![ParamBinding::Whole(0)]);
    assert_eq!(
        m.sql,
        format!(
            "INSERT INTO {} ({}) VALUES (?) ON DUPLICATE KEY UPDATE {} = {}.{}",
            quote_ident(weird_tbl),
            quote_ident(weird_col),
            quote_ident(weird_col),
            quote_ident(weird_tbl),
            quote_ident(weird_col),
        )
    );

    // Compiled string literals ending in `\` (`'\\'`) and `\'` (`'\\'''`) must not swallow following placeholders.
    let ddl = "CREATE TABLE s (id BIGINT PRIMARY KEY, txt TEXT NOT NULL);";
    let src = r#"
import schema::s;
query q(w: int, sel: int) {
    s.filter(\r -> r.txt == "\\" && r.txt == "\\'" && r.txt == "''" && r.txt == "?" && r.id == w)
        .map(\r -> { a: "\\", b: "\\'", c: r.id + sel })
}
"#;
    let cat = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let cm = rpcql_compiler::compile(src, &cat, &MysqlDialect).unwrap().module;
    let planned = MysqlPlanner::new().plan_query_json(&cm, "q", &json!([10, 20])).unwrap();
    assert_eq!(count_unquoted_qmarks(&planned.sql), 2, "{}", planned.sql);
    assert_eq!(
        planned.params,
        vec![Some(MysqlScalar::Int(20)), Some(MysqlScalar::Int(10))],
        "{}",
        planned.sql
    );
}

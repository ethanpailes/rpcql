use rpcql_compiler::compile;
use rpcql_core::{
    Catalog, CompiledModule, Dialect, Literal, ModPlan, ModPlanKind, RecordType, ReturningClause,
    RowCardinality, RowId, ScalarIr, ScalarIrKind, Type,
};
use rpcql_interp::Value;
use rpcql_mysql::ffi::{
    RpcqlMysqlModule, rpcql_mysql_module_free, rpcql_mysql_module_load,
    rpcql_mysql_plan_mod_json, rpcql_mysql_string_free,
};
use rpcql_mysql::sql::lower_mod;
use rpcql_mysql::{MariadbDialect, MysqlDialect, MysqlPlanner, MysqlScalar, PlannedSql};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};
use std::ptr;

fn assert_valid_mysql_sql(sql_str: &str) {
    let dialect = sqlparser::dialect::MySqlDialect {};
    sqlparser::parser::Parser::parse_sql(&dialect, sql_str)
        .unwrap_or_else(|e| panic!("invalid MySQL SQL:\n{sql_str}\n\nerror: {e}"));
}

fn compile_for(dialect: &dyn Dialect, ddl: &str, src: &str) -> CompiledModule {
    let cat: Catalog = dialect
        .load_schema_ddl(ddl)
        .unwrap_or_else(|e| panic!("DDL failed for {}: {e}\n{ddl}", dialect.name()));
    compile(src, &cat, dialect)
        .unwrap_or_else(|errs| {
            panic!(
                "compile failed for {}:\n{}",
                dialect.name(),
                errs.iter()
                    .map(|e| e.format(src))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .module
}

fn plan_query_ok(
    module: &CompiledModule,
    query: &str,
    args: Vec<Value<MysqlScalar>>,
) -> PlannedSql {
    let planned = MysqlPlanner::new()
        .plan_query(module, query, args)
        .unwrap_or_else(|e| panic!("plan_query `{query}` failed ({}): {e}", module.dialect));
    assert_valid_mysql_sql(&planned.sql);
    planned
}

fn plan_mod_ok(
    module: &CompiledModule,
    modify: &str,
    args: Vec<Value<MysqlScalar>>,
) -> Option<PlannedSql> {
    let planned = MysqlPlanner::new()
        .plan_mod(module, modify, args)
        .unwrap_or_else(|e| panic!("plan_mod `{modify}` failed ({}): {e}", module.dialect));
    if let Some(ref p) = planned {
        assert_valid_mysql_sql(&p.sql);
    }
    planned
}

fn count_occ(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

fn both_dialects() -> [&'static dyn Dialect; 2] {
    [&MysqlDialect, &MariadbDialect]
}

/// Extracts the top-level outer `SELECT` projection list (skipping any leading `WITH` CTEs).
fn outer_select_list(sql_str: &str) -> &str {
    let bytes = sql_str.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_backtick = false;
    let mut select_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            if b == b'`' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'`' => in_backtick = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if select_start.is_none() && sql_str[i..].starts_with("SELECT ") {
                    select_start = Some(i + "SELECT ".len());
                    i += "SELECT ".len();
                    continue;
                }
                if let Some(start) = select_start
                    && sql_str[i..].starts_with(" FROM ")
                {
                    return &sql_str[start..i];
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("could not find top-level SELECT ... FROM in SQL:\n{sql_str}");
}

unsafe fn take_c_string(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { rpcql_mysql_string_free(p) };
    Some(s)
}

// ============================================================================
// Decision #4: filter_join / exclude_join preserve sort order
// ============================================================================

const ORDER_DDL: &str = r#"
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    score BIGINT NOT NULL,
    grp VARCHAR(64) NOT NULL,
    active BOOLEAN NOT NULL
);
CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    user_id BIGINT NOT NULL,
    status VARCHAR(32) NOT NULL,
    amount BIGINT NOT NULL
);
CREATE TABLE bans (
    id BIGINT PRIMARY KEY,
    user_id BIGINT NOT NULL
);
CREATE TABLE nullable_users (
    id BIGINT PRIMARY KEY,
    score BIGINT NULL,
    tag VARCHAR(32) NOT NULL
);
CREATE TABLE allowed_tags (
    tag VARCHAR(32) PRIMARY KEY
);
CREATE TABLE collide (
    id BIGINT PRIMARY KEY,
    score BIGINT NOT NULL,
    `__rpcql_sort_0` BIGINT NOT NULL,
    `__RPCQL_SORT_1` BIGINT NOT NULL
);
CREATE TABLE groups_ok (
    grp VARCHAR(64) PRIMARY KEY
);
CREATE TABLE scores_ok (
    score BIGINT PRIMARY KEY
);
"#;

#[test]
fn mysql_and_mariadb_filter_join_flat_wrapped_and_derived_limits() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::bans;

query flat_filter() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query flat_exclude() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
}

query limit_then_filter() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .limit(2)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query offset_then_exclude() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .offset(3)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
}

query chained_filter_exclude() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
}

query filter_between_sort_and_join() {
    users
        .map(\u -> { id: u.id, score: u.score, active: u.active })
        .sort(:score desc, :id asc)
        .filter(\u -> u.active)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query derived_table_map_after_join() {
    users
        .sort(:score desc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .map(\u -> { id: u.id })
}

query derived_table_limit_fused() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .limit(2)
}

query derived_table_offset_fused() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .offset(3)
}

query derived_table_offset_limit_fused() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .offset(3)
        .limit(2)
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ORDER_DDL, src);

        let ff = plan_query_ok(&module, "flat_filter", vec![]);
        assert_eq!(count_occ(&ff.sql, "ORDER BY"), 1, "SQL:\n{}", ff.sql);
        assert!(ff.sql.find("ORDER BY").unwrap() > ff.sql.find("WHERE EXISTS").unwrap());
        assert!(!ff.sql.contains("AS `_s"), "redundant Sort subquery:\n{}", ff.sql);
        assert!(!ff.sql.contains("18446744073709551615"), "root must not add sentinel LIMIT:\n{}", ff.sql);

        let fe = plan_query_ok(&module, "flat_exclude", vec![]);
        assert_eq!(count_occ(&fe.sql, "ORDER BY"), 1, "SQL:\n{}", fe.sql);
        assert!(fe.sql.find("ORDER BY").unwrap() > fe.sql.find("NOT EXISTS").unwrap());
        assert!(!fe.sql.contains("AS `_s"), "redundant Sort subquery:\n{}", fe.sql);

        let lf = plan_query_ok(&module, "limit_then_filter", vec![]);
        assert_eq!(count_occ(&lf.sql, "ORDER BY"), 2, "SQL:\n{}", lf.sql);
        assert!(lf.sql.find("ORDER BY").unwrap() < lf.sql.find("LIMIT 2").unwrap());
        assert!(lf.sql.find("LIMIT 2").unwrap() < lf.sql.find("WHERE EXISTS").unwrap());
        assert!(lf.sql.rfind("ORDER BY").unwrap() > lf.sql.find("WHERE EXISTS").unwrap());

        let oe = plan_query_ok(&module, "offset_then_exclude", vec![]);
        assert_eq!(count_occ(&oe.sql, "ORDER BY"), 2, "SQL:\n{}", oe.sql);
        assert!(oe.sql.find("OFFSET 3").unwrap() < oe.sql.find("NOT EXISTS").unwrap());
        assert!(oe.sql.rfind("ORDER BY").unwrap() > oe.sql.find("NOT EXISTS").unwrap());

        let ch = plan_query_ok(&module, "chained_filter_exclude", vec![]);
        assert_eq!(count_occ(&ch.sql, "ORDER BY"), 1, "SQL:\n{}", ch.sql);
        assert!(ch.sql.find("ORDER BY").unwrap() > ch.sql.rfind("NOT EXISTS").unwrap());

        let fb = plan_query_ok(&module, "filter_between_sort_and_join", vec![]);
        assert_eq!(count_occ(&fb.sql, "ORDER BY"), 1, "SQL:\n{}", fb.sql);
        assert!(fb.sql.find("ORDER BY").unwrap() > fb.sql.rfind("EXISTS").unwrap());

        // Ordered filter_join inside a derived table emits LIMIT 18446744073709551615.
        let dm = plan_query_ok(&module, "derived_table_map_after_join", vec![]);
        assert!(
            dm.sql.contains("LIMIT 18446744073709551615"),
            "{} derived table missing sentinel LIMIT:\n{}",
            dialect.name(),
            dm.sql
        );
        assert!(!outer_select_list(&dm.sql).contains("__rpcql_sort_"));

        // Followed by limit(2): fused into LIMIT 2 without sentinel LIMIT.
        let dl = plan_query_ok(&module, "derived_table_limit_fused", vec![]);
        assert!(dl.sql.ends_with("LIMIT 2"), "SQL:\n{}", dl.sql);
        assert!(!dl.sql.contains("18446744073709551615"), "SQL:\n{}", dl.sql);

        // Followed by offset(3): LIMIT 18446744073709551615 OFFSET 3.
        let dof = plan_query_ok(&module, "derived_table_offset_fused", vec![]);
        assert!(
            dof.sql.ends_with("LIMIT 18446744073709551615 OFFSET 3"),
            "SQL:\n{}",
            dof.sql
        );

        // Followed by offset(3).limit(2): LIMIT 2 OFFSET 3.
        let dol = plan_query_ok(&module, "derived_table_offset_limit_fused", vec![]);
        assert!(dol.sql.ends_with("LIMIT 2 OFFSET 3"), "SQL:\n{}", dol.sql);
        assert!(!dol.sql.contains("18446744073709551615"), "SQL:\n{}", dol.sql);
    }
}

#[test]
fn mysql_and_mariadb_hidden_cols_unknowns_distinct_cte_empty_params() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::nullable_users;
import schema::allowed_tags;
import schema::collide;
import schema::groups_ok;
import schema::scores_ok;

query drop_before_join() {
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id })
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query overwrite_before_join() {
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id, score: -u.score })
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query rename_before_join() {
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id, pts: u.score })
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query drop_limit_join() {
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id })
        .limit(2)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query limit_drop_join() {
    users
        .sort(:score desc, :id asc)
        .limit(2)
        .map(\u -> { id: u.id })
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
}

query collision_avoidance() {
    collide
        .sort(:score desc)
        .map(\c -> { id: c.id, __rpcql_sort_0: c.__rpcql_sort_0 })
        .filter_join(orders, \(c, o) -> c.id == o.user_id)
}

query nulls_first_last() {
    nullable_users
        .map(\u -> { id: u.id, score: u.score, tag: u.tag })
        .sort(:score desc unknowns_first, :id asc unknowns_last)
        .filter_join(allowed_tags, \(u, t) -> u.tag == t.tag)
}

query distinct_kept_key() {
    users
        .map(\u -> { score: u.score })
        .sort(:score desc)
        .distinct()
        .filter_join(scores_ok, \(u, s) -> u.score == s.score)
}

query distinct_dropped_key() {
    users
        .sort(:score desc)
        .map(\u -> { grp: u.grp })
        .distinct()
        .filter_join(groups_ok, \(u, g) -> u.grp == g.grp)
}

query shared_cte_sort() {
    let s = users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc);
    s.filter_join(s.filter(\x -> x.score >= 30), \(a, b) -> a.id == b.id)
}

query empty_proj_join() {
    users
        .sort(:score desc)
        .map(\_ -> {})
        .filter_join(groups_ok, \(_, g) -> g.grp == "a")
}

query param_order(min_score: int, status: text, min_amount: int) {
    let left = users
        .filter(\u -> u.score >= min_score)
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc);
    let right = orders.filter(\o -> o.status == status);
    left.filter_join(right, \(u, o) -> u.id == o.user_id && o.amount >= min_amount)
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ORDER_DDL, src);

        for name in [
            "drop_before_join",
            "overwrite_before_join",
            "rename_before_join",
            "drop_limit_join",
            "limit_drop_join",
        ] {
            let p = plan_query_ok(&module, name, vec![]);
            assert!(
                !outer_select_list(&p.sql).contains("__rpcql_sort_"),
                "{name} ({}) leaked hidden sort col:\n{}",
                dialect.name(),
                p.sql
            );
            assert!(p.sql.contains("ORDER BY"), "{name} SQL:\n{}", p.sql);
        }

        let ov = plan_query_ok(&module, "overwrite_before_join", vec![]);
        assert!(ov.sql.contains("__rpcql_sort_"), "SQL:\n{}", ov.sql);

        let col = plan_query_ok(&module, "collision_avoidance", vec![]);
        assert!(col.sql.contains("`__rpcql_sort_2`"), "SQL:\n{}", col.sql);
        assert!(outer_select_list(&col.sql).contains("`__rpcql_sort_0`"));
        assert!(!outer_select_list(&col.sql).contains("`__rpcql_sort_2`"));

        // IS NULL emulation for unknowns_first / unknowns_last.
        let nf = plan_query_ok(&module, "nulls_first_last", vec![]);
        assert!(!nf.sql.contains("NULLS FIRST"), "SQL:\n{}", nf.sql);
        assert!(!nf.sql.contains("NULLS LAST"), "SQL:\n{}", nf.sql);
        assert!(nf.sql.contains("`score` IS NULL) DESC"), "SQL:\n{}", nf.sql);
        assert!(nf.sql.contains("`id` IS NULL) ASC"), "SQL:\n{}", nf.sql);
        assert_eq!(count_occ(&nf.sql, "ORDER BY"), 1, "SQL:\n{}", nf.sql);

        // Distinct with kept vs dropped sort key.
        let dk = plan_query_ok(&module, "distinct_kept_key", vec![]);
        assert!(dk.sql.rfind("ORDER BY").unwrap() > dk.sql.rfind("EXISTS").unwrap(), "SQL:\n{}", dk.sql);

        let dd = plan_query_ok(&module, "distinct_dropped_key", vec![]);
        assert!(!dd.sql.contains("__rpcql_sort_"), "SQL:\n{}", dd.sql);

        // Shared CTE sort emitted once, outer filter_join re-emits ORDER BY.
        let cte = plan_query_ok(&module, "shared_cte_sort", vec![]);
        assert_eq!(count_occ(&cte.sql, "WITH "), 1, "SQL:\n{}", cte.sql);
        assert_eq!(count_occ(&cte.sql, "`__cte_"), 3, "SQL:\n{}", cte.sql);
        assert!(cte.sql.rfind("ORDER BY").unwrap() > cte.sql.rfind("EXISTS").unwrap());

        // Empty projection.
        let emp = plan_query_ok(&module, "empty_proj_join", vec![]);
        assert!(outer_select_list(&emp.sql).contains("`__empty`"), "SQL:\n{}", emp.sql);
        assert!(!outer_select_list(&emp.sql).contains("__rpcql_sort_"), "SQL:\n{}", emp.sql);

        // Parameter order.
        let po = plan_query_ok(
            &module,
            "param_order",
            vec![
                Value::Scalar(MysqlScalar::Int(25)),
                Value::Scalar(MysqlScalar::Text("paid".into())),
                Value::Scalar(MysqlScalar::Int(150)),
            ],
        );
        assert_eq!(po.sql.bytes().filter(|&b| b == b'?').count(), 3, "SQL:\n{}", po.sql);
        assert_eq!(
            po.params,
            vec![
                Some(MysqlScalar::Int(25)),
                Some(MysqlScalar::Text("paid".into())),
                Some(MysqlScalar::Int(150)),
            ]
        );
    }
}

#[test]
fn mysql_and_mariadb_filter_join_distinct_preserves_only_lexicographic_prefix() {
    let ddl = r#"
CREATE TABLE t (
    a BIGINT NOT NULL,
    b BIGINT NOT NULL,
    c BIGINT NOT NULL
);
CREATE TABLE ok (
    v BIGINT PRIMARY KEY
);
"#;
    let src = r#"
import schema::t;
import schema::ok;

query drop_primary_before_distinct() {
    t.sort(:a asc, :b desc)
        .map(\r -> { b: r.b })
        .distinct()
        .filter_join(ok, \(r, o) -> r.b == o.v)
}

query keep_primary_before_distinct() {
    t.sort(:a asc, :b desc)
        .map(\r -> { a: r.a })
        .distinct()
        .filter_join(ok, \(r, o) -> r.a == o.v)
}

query drop_middle_before_distinct() {
    t.sort(:a asc, :b desc, :c asc)
        .map(\r -> { a: r.a, c: r.c })
        .distinct()
        .filter_join(ok, \(r, o) -> r.a == o.v)
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ddl, src);

        let dp = plan_query_ok(&module, "drop_primary_before_distinct", vec![]);
        let dp_tail = &dp.sql[dp.sql.rfind("EXISTS").unwrap()..];
        assert!(
            !dp_tail.contains("ORDER BY"),
            "{} promoted tie-breaker after DISTINCT:\n{}",
            dialect.name(),
            dp.sql
        );
        assert_eq!(count_occ(&dp.sql, "ORDER BY"), 1, "SQL:\n{}", dp.sql);
        assert!(!dp.sql.contains("__rpcql_sort_"), "SQL:\n{}", dp.sql);

        let kp = plan_query_ok(&module, "keep_primary_before_distinct", vec![]);
        let kp_tail = &kp.sql[kp.sql.rfind("EXISTS").unwrap()..];
        assert!(kp_tail.contains("ORDER BY"), "SQL:\n{}", kp.sql);
        assert!(kp_tail.contains("`a` ASC"), "SQL:\n{}", kp.sql);
        assert!(!kp_tail.contains("`b`"), "SQL:\n{}", kp.sql);
        assert!(!kp.sql.contains("__rpcql_sort_"), "SQL:\n{}", kp.sql);

        let dm = plan_query_ok(&module, "drop_middle_before_distinct", vec![]);
        let dm_tail = &dm.sql[dm.sql.rfind("EXISTS").unwrap()..];
        assert!(dm_tail.contains("ORDER BY"), "SQL:\n{}", dm.sql);
        assert!(dm_tail.contains("`a` ASC"), "SQL:\n{}", dm.sql);
        assert!(!dm_tail.contains("`b`"), "SQL:\n{}", dm.sql);
        assert!(!dm_tail.contains("`c`"), "SQL:\n{}", dm.sql);
        assert!(!dm.sql.contains("__rpcql_sort_"), "SQL:\n{}", dm.sql);
    }
}

// ============================================================================
// Decision #5a & #5b: RETURNING cardinality rejection and ModPlanKind::Noop
// ============================================================================

#[test]
fn mysql_and_mariadb_reject_returning_optional_and_one() {
    let mut fields = BTreeMap::new();
    fields.insert("id".to_string(), Type::int());
    for card in [RowCardinality::Optional, RowCardinality::One] {
        let plan = ModPlan {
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
                cardinality: card,
            }),
        };
        let err_fn = lower_mod(&plan, &[]).unwrap_err();
        assert!(err_fn.0.contains("RETURNING"), "{card:?}: {}", err_fn.0);
        for dialect in both_dialects() {
            let err = dialect.lower_mod_to_sql(&plan, &[]).unwrap_err();
            assert!(
                err.0.contains("RETURNING"),
                "{} {card:?}: {}",
                dialect.name(),
                err.0
            );
        }
    }
}

#[test]
fn mysql_and_mariadb_mod_noop_lowering_planner_and_ffi() {
    assert_eq!(lower_mod(&ModPlan::noop(), &[]).unwrap(), None);
    for dialect in both_dialects() {
        assert_eq!(dialect.lower_mod_to_sql(&ModPlan::noop(), &[]).unwrap(), None);
    }

    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, sku VARCHAR(64) NOT NULL);";
    let src = r#"
import schema::items;

modify noop_count() -> mod int { mod::noop }
modify maybe_ins(flag: bool, id: int, sku: text) -> mod int {
    if flag {
        items.insert({ id: id, sku: sku })
    } else {
        mod::noop
    }
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ddl, src);
        assert_eq!(plan_mod_ok(&module, "noop_count", vec![]), None);
        assert_eq!(
            plan_mod_ok(
                &module,
                "maybe_ins",
                vec![
                    Value::Scalar(MysqlScalar::Bool(false)),
                    Value::Scalar(MysqlScalar::Int(1)),
                    Value::Scalar(MysqlScalar::Text("X".into())),
                ],
            ),
            None
        );
        assert!(plan_mod_ok(
            &module,
            "maybe_ins",
            vec![
                Value::Scalar(MysqlScalar::Bool(true)),
                Value::Scalar(MysqlScalar::Int(1)),
                Value::Scalar(MysqlScalar::Text("X".into())),
            ],
        )
        .is_some());

        // FFI returns "null" for noop.
        let raw = CString::new(serde_json::to_string(&module).unwrap()).unwrap();
        let mut handle: *mut RpcqlMysqlModule = ptr::null_mut();
        let mut err: *mut c_char = ptr::null_mut();
        unsafe {
            assert_eq!(rpcql_mysql_module_load(raw.as_ptr(), &mut handle, &mut err), 0);
        }
        let m_c = CString::new("noop_count").unwrap();
        let a_c = CString::new("[]").unwrap();
        let mut out: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_mysql_plan_mod_json(handle, m_c.as_ptr(), a_c.as_ptr(), &mut out, &mut err)
        };
        let out_s = unsafe { take_c_string(out) };
        let err_s = unsafe { take_c_string(err) };
        unsafe { rpcql_mysql_module_free(handle) };
        assert_eq!(rc, 0, "FFI failed: {err_s:?}");
        assert_eq!(out_s.as_deref(), Some("null"));
    }
}

// ============================================================================
// Decision #6a: table.insert(struct_value)
// ============================================================================

#[test]
fn mysql_and_mariadb_insert_struct_value() {
    let ddl = r#"
CREATE TABLE products (
    id BIGINT PRIMARY KEY AUTO_INCREMENT,
    sku VARCHAR(64) NOT NULL UNIQUE,
    name VARCHAR(128) NOT NULL,
    note TEXT NULL
);
"#;
    let src = r#"
import schema::products;

struct NewProduct {
    sku: text,
    name: text,
    note: Maybe<text>,
}

modify ins_plain(p: NewProduct) {
    products.insert(p)
}

modify ins_upsert(p: NewProduct) {
    products
        .insert(p)
        .on_conflict(\(e, x) -> e { name: x.name, note: x.note })
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ddl, src);
        let sid = module.structs[0].id;
        let val = Value::Struct {
            struct_id: sid,
            fields: BTreeMap::from([
                ("sku".to_string(), Value::Scalar(MysqlScalar::Text("P1".into()))),
                ("name".to_string(), Value::Scalar(MysqlScalar::Text("Widget".into()))),
                ("note".to_string(), Value::Unknown),
            ]),
        };

        let plain = plan_mod_ok(&module, "ins_plain", vec![val.clone()]).unwrap();
        assert!(plain.sql.contains("INSERT INTO `products`"), "{}", plain.sql);
        assert!(plain.sql.contains("VALUES ("), "{}", plain.sql);
        assert!(!plain.sql.contains("SELECT"), "{}", plain.sql);

        let upsert = plan_mod_ok(&module, "ins_upsert", vec![val]).unwrap();
        assert!(upsert.sql.contains("INSERT INTO `products`"), "{}", upsert.sql);
        assert!(upsert.sql.contains("VALUES ("), "{}", upsert.sql);
        assert!(upsert.sql.contains("ON DUPLICATE KEY UPDATE"), "{}", upsert.sql);
    }
}

// ============================================================================
// Decision #2: r#ident SQL quoting
// ============================================================================

#[test]
fn mysql_and_mariadb_raw_ident_quoting() {
    let ddl = r#"
CREATE TABLE `type` (
    id BIGINT PRIMARY KEY AUTO_INCREMENT,
    `type` VARCHAR(64) NOT NULL
);
"#;
    let src = r#"
modify add_type(r#type: text) {
    schema::r#type.insert({ r#type })
}

query list_types() {
    schema::r#type
        .map(\r -> { id: r.id, r#type: r.r#type })
        .sort(:r#type asc)
}
"#;
    for dialect in both_dialects() {
        let module = compile_for(dialect, ddl, src);

        let ins = plan_mod_ok(
            &module,
            "add_type",
            vec![Value::Scalar(MysqlScalar::Text("kind".into()))],
        )
        .unwrap();
        assert!(!ins.sql.contains("r#"), "r# leaked into SQL: {}", ins.sql);
        assert!(ins.sql.contains("INSERT INTO `type`"), "{}", ins.sql);
        assert!(ins.sql.contains("(`type`)"), "{}", ins.sql);

        let q = plan_query_ok(&module, "list_types", vec![]);
        assert!(!q.sql.contains("r#"), "r# leaked into SQL: {}", q.sql);
        assert!(q.sql.contains("FROM `type`"), "{}", q.sql);
        assert!(q.sql.contains("`type` ASC"), "{}", q.sql);
    }
}

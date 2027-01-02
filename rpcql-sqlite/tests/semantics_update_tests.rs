use rpcql_compiler::{compile, compile_for_tests, MemoryModuleLoader};
use rpcql_core::{
    Catalog, CompiledModule, Dialect, ModPlan, ParamBinding, ParamShape, RowCardinality, Type,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_sqlite::ffi::{
    rpcql_sqlite_close, rpcql_sqlite_exec_batch, rpcql_sqlite_mod_rows_json,
    rpcql_sqlite_module_free, rpcql_sqlite_module_load, rpcql_sqlite_open,
    rpcql_sqlite_string_free, RpcqlSqliteDb, RpcqlSqliteModule,
};
use rpcql_sqlite::sql::lower_mod;
use rpcql_sqlite::{
    run_test_plan, ModExecution, SqliteDialect, SqliteRow, SqliteRunner, SqliteRuntime,
    SqliteScalar,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::ffi::{c_char, CStr, CString};
use std::ptr;

fn open_with_ddl(ddl: &str) -> (rusqlite::Connection, Catalog) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    let cat = SqliteDialect
        .load_schema_ddl(ddl)
        .unwrap_or_else(|e| panic!("DDL load failed: {e}\n{ddl}"));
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

fn must_compile_tests(entry: &str, cat: &Catalog) -> rpcql_core::CompiledTestPlan {
    let loader = MemoryModuleLoader::new();
    compile_for_tests(entry, Vec::new(), &loader, cat, &SqliteDialect).unwrap_or_else(|errs| {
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

fn s_text(s: &str) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Text(s.to_string()))
}

fn count_occ(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

/// Extracts the top-level outer `SELECT` projection list (skipping any leading `WITH` CTEs).
fn outer_select_list(sql: &str) -> &str {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut select_start: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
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
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if select_start.is_none() && sql[i..].starts_with("SELECT ") {
                    select_start = Some(i + "SELECT ".len());
                    i += "SELECT ".len();
                    continue;
                }
                if let Some(start) = select_start
                    && sql[i..].starts_with(" FROM ")
                {
                    return &sql[start..i];
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("could not find top-level SELECT ... FROM in SQL:\n{sql}");
}

fn col_ints(rows: &[SqliteRow], col: &str) -> Vec<i64> {
    rows.iter()
        .map(|r| match r.get(col) {
            Some(Value::Scalar(SqliteScalar::Int(v))) => *v,
            other => panic!("expected int in column `{col}`, got {other:?} in {r:?}"),
        })
        .collect()
}

fn col_texts(rows: &[SqliteRow], col: &str) -> Vec<String> {
    rows.iter()
        .map(|r| match r.get(col) {
            Some(Value::Scalar(SqliteScalar::Text(v))) => v.clone(),
            other => panic!("expected text in column `{col}`, got {other:?} in {r:?}"),
        })
        .collect()
}

fn col_opt_ints(rows: &[SqliteRow], col: &str) -> Vec<Option<i64>> {
    rows.iter()
        .map(|r| match r.get(col) {
            Some(Value::Scalar(SqliteScalar::Int(v))) => Some(*v),
            Some(Value::Unknown) => None,
            other => panic!("expected opt int in column `{col}`, got {other:?} in {r:?}"),
        })
        .collect()
}

unsafe fn take_c_string(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { rpcql_sqlite_string_free(p) };
    Some(s)
}

// ============================================================================
// Decision #4: filter_join / exclude_join preserve sort order
// ============================================================================

const ORDER_DDL: &str = r#"
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    score INTEGER NOT NULL,
    grp TEXT NOT NULL,
    active INTEGER NOT NULL
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    status TEXT NOT NULL,
    amount INTEGER NOT NULL
);
CREATE TABLE bans (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL
);
CREATE TABLE nullable_users (
    id INTEGER PRIMARY KEY,
    score INTEGER,
    tag TEXT NOT NULL
);
CREATE TABLE allowed_tags (
    tag TEXT PRIMARY KEY
);
CREATE TABLE collide (
    id INTEGER PRIMARY KEY,
    score INTEGER NOT NULL,
    "__rpcql_sort_0" INTEGER NOT NULL
);
CREATE TABLE groups_ok (
    grp TEXT PRIMARY KEY
);
CREATE TABLE scores_ok (
    score INTEGER PRIMARY KEY
);
"#;

const ORDER_SEED: &str = r#"
INSERT INTO users VALUES
    (1, 30, 'a', 1),
    (2, 50, 'b', 1),
    (3, 10, 'a', 1),
    (4, 40, 'b', 1),
    (5, 30, 'a', 0),
    (6, 20, 'c', 1);
-- user 2 (50) has NO paid order; users 4 (40), 1 (30), 5 (30), 6 (20) have paid orders.
INSERT INTO orders VALUES
    (10, 1, 'paid', 100),
    (11, 1, 'paid', 200),
    (12, 2, 'draft', 50),
    (13, 4, 'paid', 300),
    (14, 5, 'paid', 150),
    (15, 6, 'paid', 80);
-- user 5 is banned, user 3 is banned.
INSERT INTO bans VALUES
    (1, 5),
    (2, 3);
INSERT INTO nullable_users VALUES
    (1, NULL, 'keep'),
    (2, 20, 'keep'),
    (3, 10, 'keep'),
    (4, NULL, 'keep'),
    (5, 20, 'drop'),
    (6, 30, 'keep');
INSERT INTO allowed_tags VALUES ('keep');
INSERT INTO collide VALUES
    (1, 10, 111),
    (2, 30, 222),
    (3, 20, 333);
INSERT INTO groups_ok VALUES ('a'), ('b');
INSERT INTO scores_ok VALUES (20), (30), (50);
"#;

#[test]
fn filter_and_exclude_join_flat_and_wrapped_ordering_live() {
    let (conn, cat) = open_with_ddl(ORDER_DDL);
    conn.execute_batch(ORDER_SEED).unwrap();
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
    // Top 2 by score desc are 2 (50, unpaid) and 4 (40, paid); only 4 should survive filter_join.
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .limit(2)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query limit_then_exclude() {
    // Top 3 are 2 (50), 4 (40), 1 (30); top 4 adds 5 (30, banned).
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .limit(4)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
}

query offset_then_filter() {
    // Sorted: 2(50), 4(40), 1(30), 5(30), 6(20), 3(10). Offset 2 -> 1, 5, 6, 3. Paid -> 1, 5, 6.
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .offset(2)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query chained_filter_exclude() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
}

query filter_between_sort_and_join() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score, active: u.active })
        .sort(:score desc, :id asc)
        .filter(\u -> u.active == 1)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}
"#;
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // Flat filter_join: single ORDER BY on outermost query, after EXISTS, no inner Sort wrapper.
    let ff = runner.execute_with_sql(&module, "flat_filter", vec![]).unwrap();
    assert_eq!(count_occ(&ff.sql, "ORDER BY"), 1, "SQL:\n{}", ff.sql);
    let exists_pos = ff.sql.find("WHERE EXISTS").unwrap();
    let order_pos = ff.sql.find("ORDER BY").unwrap();
    assert!(order_pos > exists_pos, "SQL:\n{}", ff.sql);
    assert!(!ff.sql.contains("AS \"_s"), "redundant Sort subquery in SQL:\n{}", ff.sql);
    assert_eq!(col_ints(&ff.rows, "id"), vec![4, 1, 5, 6]);
    assert_eq!(col_ints(&ff.rows, "score"), vec![40, 30, 30, 20]);

    // Flat exclude_join: single ORDER BY after NOT EXISTS, no inner Sort wrapper.
    let fe = runner.execute_with_sql(&module, "flat_exclude", vec![]).unwrap();
    assert_eq!(count_occ(&fe.sql, "ORDER BY"), 1, "SQL:\n{}", fe.sql);
    assert!(
        fe.sql.find("ORDER BY").unwrap() > fe.sql.find("NOT EXISTS").unwrap(),
        "SQL:\n{}",
        fe.sql
    );
    assert!(!fe.sql.contains("AS \"_s"), "redundant Sort subquery in SQL:\n{}", fe.sql);
    assert_eq!(col_ints(&fe.rows, "id"), vec![2, 4, 1, 6]);

    // Wrapped subquery with limit before filter_join.
    let lf = runner
        .execute_with_sql(&module, "limit_then_filter", vec![])
        .unwrap();
    assert_eq!(count_occ(&lf.sql, "ORDER BY"), 2, "SQL:\n{}", lf.sql);
    let limit_pos = lf.sql.find("LIMIT 2").unwrap();
    let lf_exists = lf.sql.find("WHERE EXISTS").unwrap();
    assert!(lf.sql.find("ORDER BY").unwrap() < limit_pos, "SQL:\n{}", lf.sql);
    assert!(limit_pos < lf_exists, "SQL:\n{}", lf.sql);
    assert!(lf.sql.rfind("ORDER BY").unwrap() > lf_exists, "SQL:\n{}", lf.sql);
    assert_eq!(col_ints(&lf.rows, "id"), vec![4]);

    // Wrapped subquery with limit before exclude_join.
    let le = runner
        .execute_with_sql(&module, "limit_then_exclude", vec![])
        .unwrap();
    assert_eq!(count_occ(&le.sql, "ORDER BY"), 2, "SQL:\n{}", le.sql);
    assert!(le.sql.find("LIMIT 4").unwrap() < le.sql.find("NOT EXISTS").unwrap());
    assert!(le.sql.rfind("ORDER BY").unwrap() > le.sql.find("NOT EXISTS").unwrap());
    assert_eq!(col_ints(&le.rows, "id"), vec![2, 4, 1]);

    // Wrapped subquery with offset before filter_join.
    let of = runner
        .execute_with_sql(&module, "offset_then_filter", vec![])
        .unwrap();
    assert_eq!(count_occ(&of.sql, "ORDER BY"), 2, "SQL:\n{}", of.sql);
    assert!(of.sql.find("OFFSET 2").unwrap() < of.sql.find("WHERE EXISTS").unwrap());
    assert!(of.sql.rfind("ORDER BY").unwrap() > of.sql.find("WHERE EXISTS").unwrap());
    assert_eq!(col_ints(&of.rows, "id"), vec![1, 5, 6]);

    // Chained sort.filter_join.exclude_join: single flat ORDER BY on outermost NOT EXISTS.
    let ch = runner
        .execute_with_sql(&module, "chained_filter_exclude", vec![])
        .unwrap();
    assert_eq!(count_occ(&ch.sql, "ORDER BY"), 1, "SQL:\n{}", ch.sql);
    assert!(
        ch.sql.find("ORDER BY").unwrap() > ch.sql.rfind("NOT EXISTS").unwrap(),
        "SQL:\n{}",
        ch.sql
    );
    assert_eq!(col_ints(&ch.rows, "id"), vec![4, 1, 6]);

    // sort.filter.filter_join: single flat ORDER BY on outermost join.
    let fb = runner
        .execute_with_sql(&module, "filter_between_sort_and_join", vec![])
        .unwrap();
    assert_eq!(count_occ(&fb.sql, "ORDER BY"), 1, "SQL:\n{}", fb.sql);
    assert!(
        fb.sql.find("ORDER BY").unwrap() > fb.sql.rfind("EXISTS").unwrap(),
        "SQL:\n{}",
        fb.sql
    );
    assert_eq!(col_ints(&fb.rows, "id"), vec![4, 1, 6]);
}

#[test]
fn filter_join_hidden_sort_columns_and_collision_avoidance_live() {
    let (conn, cat) = open_with_ddl(ORDER_DDL);
    conn.execute_batch(ORDER_SEED).unwrap();
    let src = r#"
import schema::users;
import schema::orders;
import schema::collide;

query drop_before_join() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id })
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query overwrite_before_join() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id, score: -u.score })
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query rename_before_join() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id, pts: u.score })
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query drop_limit_join() {
    // Top 3 are 2(50, unpaid), 4(40, paid), 1(30, paid).
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .map(\u -> { id: u.id })
        .limit(3)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query limit_drop_join() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .limit(3)
        .map(\u -> { id: u.id })
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query join_then_drop() {
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .sort(:score desc, :id asc)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
        .map(\u -> { id: u.id })
}

query collision_avoidance() {
    let paid = orders.filter(\o -> o.status == "paid");
    collide
        .sort(:score desc)
        .map(\c -> { id: c.id, __rpcql_sort_0: c.__rpcql_sort_0 })
        .filter_join(paid, \(c, o) -> c.id == o.user_id || c.id == 2)
}
"#;
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    for (name, expected_ids) in [
        ("drop_before_join", vec![4, 1, 5, 6]),
        ("drop_limit_join", vec![4, 1]),
        ("limit_drop_join", vec![4, 1]),
        ("join_then_drop", vec![4, 1, 5, 6]),
    ] {
        let res = runner.execute_with_sql(&module, name, vec![]).unwrap();
        let outer = outer_select_list(&res.sql);
        assert!(
            !outer.contains("__rpcql_sort_"),
            "{name} leaked hidden sort column into outer SELECT `{outer}`:\n{}",
            res.sql
        );
        assert!(res.sql.contains("__rpcql_sort_") || name == "join_then_drop");
        assert_eq!(col_ints(&res.rows, "id"), expected_ids, "{name}");
        assert!(res.rows.iter().all(|r| r.len() == 1 && r.contains_key("id")));
    }

    // Overwritten score must sort by original score desc (40, 30, 30, 20), outputting -score.
    let ov = runner
        .execute_with_sql(&module, "overwrite_before_join", vec![])
        .unwrap();
    assert!(!outer_select_list(&ov.sql).contains("__rpcql_sort_"), "SQL:\n{}", ov.sql);
    assert!(ov.sql.contains("__rpcql_sort_"), "SQL:\n{}", ov.sql);
    assert_eq!(col_ints(&ov.rows, "id"), vec![4, 1, 5, 6]);
    assert_eq!(col_ints(&ov.rows, "score"), vec![-40, -30, -30, -20]);

    // Renamed sort key reuses renamed column without leaking hidden column.
    let rn = runner
        .execute_with_sql(&module, "rename_before_join", vec![])
        .unwrap();
    assert!(!outer_select_list(&rn.sql).contains("__rpcql_sort_"), "SQL:\n{}", rn.sql);
    assert_eq!(col_ints(&rn.rows, "id"), vec![4, 1, 5, 6]);
    assert_eq!(col_ints(&rn.rows, "pts"), vec![40, 30, 30, 20]);

    // Existing `__rpcql_sort_0` column must not collide with generated hidden alias.
    let col = runner
        .execute_with_sql(&module, "collision_avoidance", vec![])
        .unwrap();
    assert!(col.sql.contains("\"__rpcql_sort_1\""), "SQL:\n{}", col.sql);
    assert_eq!(col_ints(&col.rows, "id"), vec![2, 1]);
    assert_eq!(col_ints(&col.rows, "__rpcql_sort_0"), vec![222, 111]);
}

#[test]
fn filter_join_unknowns_distinct_cte_empty_and_params_live() {
    let (conn, cat) = open_with_ddl(ORDER_DDL);
    conn.execute_batch(ORDER_SEED).unwrap();
    let src = r#"
import schema::users;
import schema::orders;
import schema::nullable_users;
import schema::allowed_tags;
import schema::groups_ok;
import schema::scores_ok;

query nulls_first_asc() {
    nullable_users
        .map(\u -> { id: u.id, score: u.score, tag: u.tag })
        .sort(:score asc unknowns_first, :id desc)
        .filter_join(allowed_tags, \(u, t) -> u.tag == t.tag)
}

query nulls_last_desc() {
    nullable_users
        .map(\u -> { id: u.id, score: u.score, tag: u.tag })
        .sort(:score desc unknowns_last, :id asc)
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
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    // NULLS FIRST / NULLS LAST.
    let nf = runner
        .execute_with_sql(&module, "nulls_first_asc", vec![])
        .unwrap();
    assert!(nf.sql.contains("ASC NULLS FIRST"), "SQL:\n{}", nf.sql);
    assert_eq!(count_occ(&nf.sql, "ORDER BY"), 1, "SQL:\n{}", nf.sql);
    assert_eq!(col_ints(&nf.rows, "id"), vec![4, 1, 3, 2, 6]);
    assert_eq!(
        col_opt_ints(&nf.rows, "score"),
        vec![None, None, Some(10), Some(20), Some(30)]
    );

    let nl = runner
        .execute_with_sql(&module, "nulls_last_desc", vec![])
        .unwrap();
    assert!(nl.sql.contains("DESC NULLS LAST"), "SQL:\n{}", nl.sql);
    assert_eq!(count_occ(&nl.sql, "ORDER BY"), 1, "SQL:\n{}", nl.sql);
    assert_eq!(col_ints(&nl.rows, "id"), vec![6, 2, 3, 1, 4]);

    // Distinct with sort key kept.
    let dk = runner
        .execute_with_sql(&module, "distinct_kept_key", vec![])
        .unwrap();
    assert!(dk.sql.rfind("ORDER BY").unwrap() > dk.sql.rfind("EXISTS").unwrap(), "SQL:\n{}", dk.sql);
    assert_eq!(col_ints(&dk.rows, "score"), vec![50, 30, 20]);

    // Distinct with sort key dropped must NOT break deduplication by injecting a hidden column.
    let dd = runner
        .execute_with_sql(&module, "distinct_dropped_key", vec![])
        .unwrap();
    assert!(!dd.sql.contains("__rpcql_sort_"), "SQL:\n{}", dd.sql);
    let mut grps = col_texts(&dd.rows, "grp");
    grps.sort();
    assert_eq!(grps, vec!["a", "b"]);

    // Shared CTE sort emitted once and outer filter_join re-emits ORDER BY.
    let cte = runner
        .execute_with_sql(&module, "shared_cte_sort", vec![])
        .unwrap();
    assert_eq!(count_occ(&cte.sql, "WITH "), 1, "SQL:\n{}", cte.sql);
    assert_eq!(count_occ(&cte.sql, "\"__cte_"), 3, "expected 1 def + 2 refs in SQL:\n{}", cte.sql);
    assert!(
        cte.sql.rfind("ORDER BY").unwrap() > cte.sql.rfind("EXISTS").unwrap(),
        "SQL:\n{}",
        cte.sql
    );
    assert_eq!(col_ints(&cte.rows, "id"), vec![2, 4, 1, 5]);

    // Empty projection carries `__empty` and does not leak hidden sort column.
    let emp = runner
        .execute_with_sql(&module, "empty_proj_join", vec![])
        .unwrap();
    let emp_outer = outer_select_list(&emp.sql);
    assert!(emp_outer.contains("\"__empty\""), "SQL:\n{}", emp.sql);
    assert!(!emp_outer.contains("__rpcql_sort_"), "SQL:\n{}", emp.sql);
    assert_eq!(emp.rows.len(), 6);

    // Parameter binding order across left subquery, right subquery, and predicate.
    let interp = Interpreter::new(&module, &SqliteRuntime);
    let eval_out = interp
        .eval_query("param_order", vec![s_int(25), s_text("paid"), s_int(150)])
        .unwrap();
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = SqliteDialect.lower_to_sql(&eval_out.graph, &shapes).unwrap();
    assert_eq!(
        lowered.param_bindings,
        vec![
            ParamBinding::Whole(0),
            ParamBinding::Whole(1),
            ParamBinding::Whole(2)
        ],
        "SQL:\n{}",
        lowered.sql
    );
    assert!(lowered.sql.find("?1").unwrap() < lowered.sql.find("?2").unwrap());
    assert!(lowered.sql.find("?2").unwrap() < lowered.sql.find("?3").unwrap());
    let rows = runner
        .execute(
            &module,
            "param_order",
            vec![s_int(25), s_text("paid"), s_int(150)],
        )
        .unwrap();
    // score >= 25: 2(50), 4(40), 1(30), 5(30). Paid with amount >= 150: 4 (300), 1 (200), 5 (150).
    assert_eq!(col_ints(&rows, "id"), vec![4, 1, 5]);
}

// ============================================================================
// Decision #5a: Single-row returning `.first()` / `.one()`
// ============================================================================

const MOD_DDL: &str = r#"
CREATE TABLE items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sku TEXT NOT NULL UNIQUE,
    grp TEXT NOT NULL,
    qty INTEGER NOT NULL
);
"#;

const MOD_SRC: &str = r#"
import schema::items;

struct NewItem {
    sku: text,
    grp: text,
    qty: int,
}

modify ins_many(rows: List<NewItem>) -> mod rel { id: int, sku: text } {
    items.insert(rows).returning(\r -> { id: r.id, sku: r.sku })
}

modify ins_first(rows: List<NewItem>) -> mod First<{ id: int, sku: text }> {
    items.insert(rows).returning(\r -> { id: r.id, sku: r.sku }).first()
}

modify ins_one(rows: List<NewItem>) -> mod One<{ id: int, sku: text }> {
    items.insert(rows).returning(\r -> { id: r.id, sku: r.sku }).one()
}

modify upd_first(grp: text, new_qty: int) -> mod First<{ sku: text, qty: int }> {
    items
        .filter(\r -> r.grp == grp)
        .update(\r -> r { qty: new_qty })
        .returning(\r -> { sku: r.sku, qty: r.qty })
        .first()
}

modify upd_one(grp: text, new_qty: int) -> mod One<{ sku: text, qty: int }> {
    items
        .filter(\r -> r.grp == grp)
        .update(\r -> r { qty: new_qty })
        .returning(\r -> { sku: r.sku, qty: r.qty })
        .one()
}

modify del_first(grp: text) -> mod First<{ sku: text }> {
    items
        .filter(\r -> r.grp == grp)
        .delete()
        .returning(\r -> { sku: r.sku })
        .first()
}

modify del_one(grp: text) -> mod One<{ sku: text }> {
    items
        .filter(\r -> r.grp == grp)
        .delete()
        .returning(\r -> { sku: r.sku })
        .one()
}
"#;

fn mk_item(module: &CompiledModule, sku: &str, grp: &str, qty: i64) -> Value<SqliteScalar> {
    let sid = module.structs[0].id;
    Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("sku".to_string(), s_text(sku)),
            ("grp".to_string(), s_text(grp)),
            ("qty".to_string(), s_int(qty)),
        ]),
    }
}

#[test]
fn sqlite_returning_cardinality_runtime_and_no_limit() {
    let (conn, cat) = open_with_ddl(MOD_DDL);
    let module = must_compile(MOD_SRC, &cat);
    let runner = SqliteRunner::new(&conn);

    // Insert 0, 1, 2 with Many.
    let m0 = runner
        .execute_mod_rows(&module, "ins_many", vec![Value::List(vec![])])
        .unwrap();
    assert!(m0.is_empty());
    let m2 = runner
        .execute_mod_rows(
            &module,
            "ins_many",
            vec![Value::List(vec![
                mk_item(&module, "M1", "m", 1),
                mk_item(&module, "M2", "m", 2),
            ])],
        )
        .unwrap();
    assert_eq!(m2.len(), 2);

    // Insert 0, 1, 2 with Optional (.first()).
    let f0 = runner
        .execute_mod_with_sql(&module, "ins_first", vec![Value::List(vec![])])
        .unwrap();
    assert_eq!(f0, ModExecution::Rows { sql: None, rows: vec![] });

    let f1 = runner
        .execute_mod_with_sql(
            &module,
            "ins_first",
            vec![Value::List(vec![mk_item(&module, "F1", "f_one", 10)])],
        )
        .unwrap();
    match f1 {
        ModExecution::Rows { sql, rows } => {
            let s = sql.expect("expected SQL");
            assert!(s.contains("RETURNING"), "{s}");
            assert!(!s.contains("LIMIT"), "must not inject LIMIT into RETURNING: {s}");
            assert_eq!(rows.len(), 1);
            assert_eq!(col_texts(&rows, "sku"), vec!["F1"]);
        }
        other => panic!("expected Rows, got {other:?}"),
    }

    let f2 = runner
        .execute_mod_with_sql(
            &module,
            "ins_first",
            vec![Value::List(vec![
                mk_item(&module, "F2A", "f_two", 1),
                mk_item(&module, "F2B", "f_two", 2),
            ])],
        )
        .unwrap();
    match f2 {
        ModExecution::Rows { sql, rows } => {
            let s = sql.expect("expected SQL");
            assert!(!s.contains("LIMIT"), "must not inject LIMIT into RETURNING: {s}");
            assert_eq!(rows.len(), 1);
            assert_eq!(col_texts(&rows, "sku"), vec!["F2A"]);
        }
        other => panic!("expected Rows, got {other:?}"),
    }
    // Verify BOTH rows were inserted despite `.first()` returning only the first.
    let f_two_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items WHERE grp = 'f_two'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(f_two_count, 2);

    // Update 0, 1, 2 with Optional (.first()) and verify both rows were updated.
    let u0 = runner
        .execute_mod_with_sql(&module, "upd_first", vec![s_text("missing"), s_int(99)])
        .unwrap();
    match u0 {
        ModExecution::Rows { sql, rows } => {
            let s = sql.unwrap();
            assert!(!s.contains("LIMIT"), "{s}");
            assert!(rows.is_empty());
        }
        other => panic!("expected Rows, got {other:?}"),
    }
    let u2 = runner
        .execute_mod_rows(&module, "upd_first", vec![s_text("f_two"), s_int(77)])
        .unwrap();
    assert_eq!(u2.len(), 1);
    let updated_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE grp = 'f_two' AND qty = 77",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(updated_count, 2);

    // Delete 2 rows with Optional (.first()) and verify both rows were deleted.
    let d2 = runner
        .execute_mod_with_sql(&module, "del_first", vec![s_text("f_two")])
        .unwrap();
    match d2 {
        ModExecution::Rows { sql, rows } => {
            let s = sql.unwrap();
            assert!(!s.contains("LIMIT"), "{s}");
            assert_eq!(rows.len(), 1);
        }
        other => panic!("expected Rows, got {other:?}"),
    }
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM items WHERE grp = 'f_two'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining, 0);

    // Insert 0, 1, 2 with One (.one()).
    let o0 = runner
        .execute_mod_rows(&module, "ins_one", vec![Value::List(vec![])])
        .unwrap_err();
    assert!(o0.to_string().contains("expected exactly 1 row, got 0"), "{o0}");

    let o1 = runner
        .execute_mod_with_sql(
            &module,
            "ins_one",
            vec![Value::List(vec![mk_item(&module, "O1", "o_one", 5)])],
        )
        .unwrap();
    match o1 {
        ModExecution::Rows { sql, rows } => {
            let s = sql.unwrap();
            assert!(s.contains("RETURNING"), "{s}");
            assert!(!s.contains("LIMIT"), "{s}");
            assert_eq!(col_texts(&rows, "sku"), vec!["O1"]);
        }
        other => panic!("expected Rows, got {other:?}"),
    }

    let o2 = runner
        .execute_mod_rows(
            &module,
            "ins_one",
            vec![Value::List(vec![
                mk_item(&module, "O2A", "o_two", 1),
                mk_item(&module, "O2B", "o_two", 2),
            ])],
        )
        .unwrap_err();
    assert!(o2.to_string().contains("expected exactly 1 row, got 2"), "{o2}");
    let o_two_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items WHERE grp = 'o_two'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(o_two_count, 0, "failed ins_one must roll back inserted rows");

    // Update/Delete with One: 0 -> Err, 1 -> Ok, 2 -> Err (and 2-row DML rolls back).
    assert!(runner
        .execute_mod_rows(&module, "upd_one", vec![s_text("nope"), s_int(1)])
        .is_err());
    let uo1 = runner
        .execute_mod_rows(&module, "upd_one", vec![s_text("o_one"), s_int(42)])
        .unwrap();
    assert_eq!(col_ints(&uo1, "qty"), vec![42]);
    let uo2 = runner
        .execute_mod_rows(&module, "upd_one", vec![s_text("m"), s_int(99)])
        .unwrap_err();
    assert!(uo2.to_string().contains("expected exactly 1 row, got 2"), "{uo2}");
    let m_updated: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM items WHERE grp = 'm' AND qty = 99",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(m_updated, 0, "failed upd_one must roll back updated rows");
    assert!(runner
        .execute_mod_rows(&module, "del_one", vec![s_text("nope")])
        .is_err());
    let do1 = runner
        .execute_mod_rows(&module, "del_one", vec![s_text("o_one")])
        .unwrap();
    assert_eq!(col_texts(&do1, "sku"), vec!["O1"]);
    let do2 = runner
        .execute_mod_rows(&module, "del_one", vec![s_text("m")])
        .unwrap_err();
    assert!(do2.to_string().contains("expected exactly 1 row, got 2"), "{do2}");
    let m_remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM items WHERE grp = 'm'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(m_remaining, 2, "failed del_one must roll back deleted rows");
    assert!(conn.is_autocommit(), "savepoint must be released back to autocommit");
}

#[test]
fn sqlite_ffi_mod_rows_json_cardinality() {
    let cat = SqliteDialect.load_schema_ddl(MOD_DDL).unwrap();
    let module = must_compile(MOD_SRC, &cat);
    let mod_json = CString::new(serde_json::to_string(&module).unwrap()).unwrap();
    let mem = CString::new(":memory:").unwrap();
    let ddl_c = CString::new(MOD_DDL).unwrap();

    let mut db: *mut RpcqlSqliteDb = ptr::null_mut();
    let mut loaded: *mut RpcqlSqliteModule = ptr::null_mut();
    let mut err: *mut c_char = ptr::null_mut();

    unsafe {
        assert_eq!(rpcql_sqlite_open(mem.as_ptr(), &mut db, &mut err), 0);
        assert_eq!(rpcql_sqlite_exec_batch(db, ddl_c.as_ptr(), &mut err), 0);
        assert_eq!(
            rpcql_sqlite_module_load(mod_json.as_ptr(), &mut loaded, &mut err),
            0
        );
    }

    let call = |name: &str, args: serde_json::Value| -> Result<serde_json::Value, String> {
        let m_c = CString::new(name).unwrap();
        let a_c = CString::new(args.to_string()).unwrap();
        let mut out: *mut c_char = ptr::null_mut();
        let mut e: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            rpcql_sqlite_mod_rows_json(db, loaded, m_c.as_ptr(), a_c.as_ptr(), &mut out, &mut e)
        };
        let out_s = unsafe { take_c_string(out) };
        let err_s = unsafe { take_c_string(e) };
        if rc == 0 {
            Ok(serde_json::from_str(&out_s.unwrap()).unwrap())
        } else {
            Err(err_s.unwrap())
        }
    };

    // Many
    assert_eq!(call("ins_many", json!([[]])).unwrap(), json!([]));
    let many = call(
        "ins_many",
        json!([[
            {"sku": "A", "grp": "g1", "qty": 1},
            {"sku": "B", "grp": "g1", "qty": 2}
        ]]),
    )
    .unwrap();
    assert_eq!(many.as_array().unwrap().len(), 2);

    // Optional: 0 -> [], 1 -> [r], 2 -> [first]
    assert_eq!(call("ins_first", json!([[]])).unwrap(), json!([]));
    let f1 = call("ins_first", json!([[{"sku": "C", "grp": "g2", "qty": 3}]])).unwrap();
    assert_eq!(f1.as_array().unwrap().len(), 1);
    assert_eq!(f1[0]["sku"], "C");
    let f2 = call(
        "ins_first",
        json!([[
            {"sku": "D", "grp": "g3", "qty": 4},
            {"sku": "E", "grp": "g3", "qty": 5}
        ]]),
    )
    .unwrap();
    assert_eq!(f2.as_array().unwrap().len(), 1);
    assert_eq!(f2[0]["sku"], "D");

    // Both D and E exist in DB; updating g3 with upd_one sees 2 rows and fails.
    let u_err = call("upd_one", json!(["g3", 10])).unwrap_err();
    assert!(u_err.contains("expected exactly 1 row, got 2"), "{u_err}");

    // One: 0 -> Err, 1 -> [r], 2 -> Err.
    assert!(call("upd_one", json!(["missing", 1]))
        .unwrap_err()
        .contains("expected exactly 1 row, got 0"));
    let u_ok = call("upd_one", json!(["g2", 99])).unwrap();
    assert_eq!(u_ok, json!([{"sku": "C", "qty": 99}]));

    unsafe {
        rpcql_sqlite_module_free(loaded);
        rpcql_sqlite_close(db);
    }
}

#[test]
fn sqlite_test_suite_mod_first_and_one_semantics() {
    let (_conn, cat) = open_with_ddl(MOD_DDL);
    let src = format!(
        r#"
{MOD_SRC}

query list_items() -> rel {{ sku: text, grp: text, qty: int }} {{
    items.map(\r -> {{ sku: r.sku, grp: r.grp, qty: r.qty }}).sort(:sku asc)
}}

suite mod_card {{
    db seeded {{
        items {{
            {{ sku: "S1", grp: "one", qty: 1 }},
            {{ sku: "M1", grp: "two", qty: 2 }},
            {{ sku: "M2", grp: "two", qty: 3 }},
        }}
    }}

    test first_returns_unknown_or_record() using seeded {{
        assert_eq(upd_first("none", 10), unknown);
        assert_eq(upd_first("one", 10), {{ sku: "S1", qty: 10 }});
        let r = upd_first("two", 20);
        assert_ne(r, unknown);
    }}

    test one_returns_record_or_errors() using seeded {{
        let r = upd_one("one", 55);
        assert_eq(r, {{ sku: "S1", qty: 55 }});
        assert_err(upd_one("none", 55));
        assert_err(upd_one("two", 55));
        assert_err(del_one("two"));
        assert_err(ins_one([
            NewItem {{ sku: "X1", grp: "x", qty: 1 }},
            NewItem {{ sku: "X2", grp: "x", qty: 2 }},
        ]));
        // Prior 1-row update remains applied, while failed 2-row DMLs are completely rolled back.
        assert_eq(list_items(), [
            {{ sku: "M1", grp: "two", qty: 2 }},
            {{ sku: "M2", grp: "two", qty: 3 }},
            {{ sku: "S1", grp: "one", qty: 55 }},
        ]);
    }}
}}
"#
    );
    let plan = must_compile_tests(&src, &cat);
    let summary = run_test_plan(&plan, MOD_DDL, None).unwrap();
    assert_eq!(summary.failed, 0, "{:#?}", summary.outcomes);
    assert_eq!(summary.passed, 2, "{:#?}", summary.outcomes);
}

// ============================================================================
// Decision #5b: ModPlanKind::Noop
// ============================================================================

#[test]
fn sqlite_mod_noop_lowering_runtime_and_suite() {
    assert_eq!(lower_mod(&ModPlan::noop(), &[]).unwrap(), None);

    let (conn, cat) = open_with_ddl(MOD_DDL);
    let src = r#"
import schema::items;

modify noop_count() -> mod int {
    mod::noop
}

modify noop_rel() -> mod rel { sku: text } {
    mod::noop
}

modify noop_first() -> mod First<{ sku: text }> {
    mod::noop
}

modify maybe_insert(flag: bool, sku: text) -> mod First<{ sku: text, qty: int }> {
    if flag {
        items.insert({ sku: sku, grp: "g", qty: 7 }).returning(\r -> { sku: r.sku, qty: r.qty }).first()
    } else {
        mod::noop
    }
}

suite noop_suite {
    test conditional_noop() {
        assert_eq(maybe_insert(false, "NOPE"), unknown);
        assert_eq(maybe_insert(true, "YES"), { sku: "YES", qty: 7 });
        assert_eq(noop_count(), 0);
        assert_eq(noop_rel(), []);
        assert_eq(noop_first(), unknown);
    }
}
"#;
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    assert_eq!(
        runner.execute_mod_with_sql(&module, "noop_count", vec![]).unwrap(),
        ModExecution::Count {
            sql: None,
            affected: 0,
        }
    );
    assert_eq!(runner.execute_mod_count(&module, "noop_count", vec![]).unwrap(), 0);

    assert_eq!(
        runner.execute_mod_with_sql(&module, "noop_rel", vec![]).unwrap(),
        ModExecution::Rows {
            sql: None,
            rows: vec![],
        }
    );
    assert!(runner.execute_mod_rows(&module, "noop_rel", vec![]).unwrap().is_empty());

    assert_eq!(
        runner.execute_mod_with_sql(&module, "noop_first", vec![]).unwrap(),
        ModExecution::Rows {
            sql: None,
            rows: vec![],
        }
    );
    assert!(runner.execute_mod_rows(&module, "noop_first", vec![]).unwrap().is_empty());

    // Conditional if/else with mod::noop on both branches.
    let f_res = runner
        .execute_mod_with_sql(&module, "maybe_insert", vec![s_bool(false), s_text("SKIP")])
        .unwrap();
    assert_eq!(f_res, ModExecution::Rows { sql: None, rows: vec![] });

    let t_res = runner
        .execute_mod_with_sql(&module, "maybe_insert", vec![s_bool(true), s_text("KEEP")])
        .unwrap();
    match t_res {
        ModExecution::Rows { sql, rows } => {
            assert!(sql.is_some());
            assert_eq!(col_texts(&rows, "sku"), vec!["KEEP"]);
        }
        other => panic!("expected Rows, got {other:?}"),
    }
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);

    // Suite test passes.
    let plan = must_compile_tests(src, &cat);
    let summary = run_test_plan(&plan, MOD_DDL, None).unwrap();
    assert_eq!(summary.failed, 0, "{:#?}", summary.outcomes);
    assert_eq!(summary.passed, 1, "{:#?}", summary.outcomes);

    // Compile-time rejects `mod::noop` as `mod One<S>`.
    let bad_src = "modify bad() -> mod One<{ id: int }> { mod::noop }\n";
    let errs = compile(bad_src, &cat, &SqliteDialect).unwrap_err();
    let msg = errs.iter().map(|e| e.format(bad_src)).collect::<Vec<_>>().join("\n");
    assert!(msg.contains("mod::noop"), "{msg}");

    // Runtime rejects `ModPlanKind::Noop` when return_type is `mod One<S>`.
    let mut forged = module.clone();
    let m = forged
        .modifications
        .iter_mut()
        .find(|m| m.name == "noop_first")
        .unwrap();
    let row_ty = match &m.return_type {
        Type::Mod(inner) => match inner.as_ref() {
            Type::First(r) => (**r).clone(),
            other => panic!("unexpected inner type {other:?}"),
        },
        other => panic!("unexpected type {other:?}"),
    };
    assert_eq!(
        m.return_type.mod_return_row().map(|(c, _)| c),
        Some(RowCardinality::Optional)
    );
    m.return_type = Type::Mod(Box::new(Type::One(Box::new(row_ty))));
    let err = runner
        .execute_mod_rows(&forged, "noop_first", vec![])
        .unwrap_err()
        .to_string();
    assert!(err.contains("0 rows") && err.contains("1 row"), "{err}");
    assert!(runner
        .execute_mod_with_sql(&forged, "noop_first", vec![])
        .is_err());
}

// ============================================================================
// Decision #6a: table.insert(struct_value)
// ============================================================================

#[test]
fn sqlite_insert_struct_value_live() {
    let ddl = r#"
CREATE TABLE products (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sku TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    note TEXT
);
"#;
    let src = r#"
import schema::products;

struct NewProduct {
    sku: text,
    name: text,
    note: Maybe<text>,
}

modify ins_struct(p: NewProduct) {
    products.insert(p)
}

modify upsert_ret_many(p: NewProduct) {
    products
        .insert(p)
        .on_conflict(:sku, \(e, x) -> e { name: x.name, note: x.note })
        .returning(\r -> { sku: r.sku, name: r.name, note: r.note })
}

modify ins_struct_first(p: NewProduct) -> mod First<{ sku: text, name: text }> {
    products
        .insert(p)
        .on_conflict(:sku)
        .returning(\r -> { sku: r.sku, name: r.name })
        .first()
}

modify ins_struct_one(p: NewProduct) -> mod One<{ sku: text, name: text }> {
    products
        .insert(p)
        .returning(\r -> { sku: r.sku, name: r.name })
        .one()
}
"#;
    let (conn, cat) = open_with_ddl(ddl);
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);
    let sid = module.structs[0].id;
    let mk = |sku: &str, name: &str, note: Option<&str>| Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("sku".to_string(), s_text(sku)),
            ("name".to_string(), s_text(name)),
            (
                "note".to_string(),
                note.map(s_text).unwrap_or(Value::Unknown),
            ),
        ]),
    };

    let c = runner
        .execute_mod_with_sql(&module, "ins_struct", vec![mk("P1", "Widget", None)])
        .unwrap();
    match c {
        ModExecution::Count { sql, affected } => {
            let s = sql.unwrap();
            assert!(s.contains("INSERT INTO \"products\""), "{s}");
            assert!(s.contains("VALUES ("), "{s}");
            assert!(!s.contains("SELECT"), "{s}");
            assert_eq!(affected, 1);
        }
        other => panic!("expected Count, got {other:?}"),
    }

    // on_conflict + returning
    let up = runner
        .execute_mod_with_sql(
            &module,
            "upsert_ret_many",
            vec![mk("P1", "Widget v2", Some("updated"))],
        )
        .unwrap();
    match up {
        ModExecution::Rows { sql, rows } => {
            let s = sql.unwrap();
            assert!(s.contains("ON CONFLICT"), "{s}");
            assert!(s.contains("RETURNING"), "{s}");
            assert_eq!(col_texts(&rows, "name"), vec!["Widget v2"]);
            assert_eq!(col_texts(&rows, "note"), vec!["updated"]);
        }
        other => panic!("expected Rows, got {other:?}"),
    }

    // on_conflict do nothing + returning().first() -> [] on conflict, [r] on new row
    let dup = runner
        .execute_mod_rows(&module, "ins_struct_first", vec![mk("P1", "Dup", None)])
        .unwrap();
    assert!(dup.is_empty());
    let fresh = runner
        .execute_mod_rows(&module, "ins_struct_first", vec![mk("P2", "Gadget", None)])
        .unwrap();
    assert_eq!(col_texts(&fresh, "sku"), vec!["P2"]);

    // returning().one()
    let one = runner
        .execute_mod_rows(&module, "ins_struct_one", vec![mk("P3", "Gizmo", None)])
        .unwrap();
    assert_eq!(col_texts(&one, "sku"), vec!["P3"]);
}

// ============================================================================
// Decision #2: r#ident SQL quoting
// ============================================================================

#[test]
fn sqlite_raw_ident_quoting_and_execution() {
    let ddl = r#"
CREATE TABLE "type" (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    "type" TEXT NOT NULL
);
"#;
    let src = r#"
modify add_type(r#type: text) -> mod One<{ r#type: text }> {
    schema::r#type
        .insert({ r#type })
        .returning(\r -> { r#type: r.r#type })
        .one()
}

query list_types() {
    schema::r#type
        .map(\r -> { id: r.id, r#type: r.r#type })
        .sort(:r#type asc)
}

suite raw_ident_suite {
    test seed_and_query() {
        let r#type = "beta";
        seed r#type {
            { r#type },
            { r#type: "alpha" },
        };
        let added = add_type("gamma");
        assert_eq(added, { r#type: "gamma" });
        let rows = list_types();
        assert_eq(rows, [
            { id: 2, r#type: "alpha" },
            { id: 1, r#type: "beta" },
            { id: 3, r#type: "gamma" },
        ]);
    }
}
"#;
    let (conn, cat) = open_with_ddl(ddl);
    let module = must_compile(src, &cat);
    let runner = SqliteRunner::new(&conn);

    for val in ["charlie", "alpha", "bravo"] {
        let res = runner
            .execute_mod_with_sql(&module, "add_type", vec![s_text(val)])
            .unwrap();
        match res {
            ModExecution::Rows { sql, rows } => {
                let s = sql.unwrap();
                assert!(!s.contains("r#"), "r# leaked into SQL: {s}");
                assert!(s.contains("INSERT INTO \"type\""), "{s}");
                assert!(s.contains("(\"type\")"), "{s}");
                assert_eq!(col_texts(&rows, "type"), vec![val]);
            }
            other => panic!("expected Rows, got {other:?}"),
        }
    }

    let q = runner.execute_with_sql(&module, "list_types", vec![]).unwrap();
    assert!(!q.sql.contains("r#"), "r# leaked into SQL: {}", q.sql);
    assert!(q.sql.contains("FROM \"type\""), "{}", q.sql);
    assert!(q.sql.contains("\"type\" ASC"), "{}", q.sql);
    assert_eq!(col_texts(&q.rows, "type"), vec!["alpha", "bravo", "charlie"]);

    let plan = must_compile_tests(src, &cat);
    let summary = run_test_plan(&plan, ddl, None).unwrap();
    assert_eq!(summary.failed, 0, "{:#?}", summary.outcomes);
    assert_eq!(summary.passed, 1, "{:#?}", summary.outcomes);
}

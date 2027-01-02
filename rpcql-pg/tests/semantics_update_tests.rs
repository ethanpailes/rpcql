use rpcql_compiler::compile;
use rpcql_core::{
    Catalog, CompiledModule, Dialect, ModPlan, ParamBinding, ParamShape, SqlQuery, Type,
};
use rpcql_interp::{Interpreter, Value};
use rpcql_pg::{emit_sql_wrappers, sql, PgDialect, PgRuntime, PgScalar};
use std::collections::BTreeMap;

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

fn lower_query_ok(module: &CompiledModule, query: &str, args: Vec<Value<PgScalar>>) -> SqlQuery {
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

fn count_occ(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

/// Extracts the top-level outer `SELECT` projection list (skipping any leading `WITH` CTEs).
fn outer_select_list(sql_str: &str) -> &str {
    let bytes = sql_str.as_bytes();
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

// ============================================================================
// Decision #4: filter_join / exclude_join preserve sort order
// ============================================================================

const ORDER_DDL: &str = r#"
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    score BIGINT NOT NULL,
    grp TEXT NOT NULL,
    active BOOLEAN NOT NULL
);
CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    user_id BIGINT NOT NULL,
    status TEXT NOT NULL,
    amount BIGINT NOT NULL
);
CREATE TABLE bans (
    id BIGINT PRIMARY KEY,
    user_id BIGINT NOT NULL
);
CREATE TABLE nullable_users (
    id BIGINT PRIMARY KEY,
    score BIGINT,
    tag TEXT NOT NULL
);
CREATE TABLE allowed_tags (
    tag TEXT PRIMARY KEY
);
CREATE TABLE collide (
    id BIGINT PRIMARY KEY,
    score BIGINT NOT NULL,
    "__rpcql_sort_0" BIGINT NOT NULL
);
CREATE TABLE groups_ok (
    grp TEXT PRIMARY KEY
);
CREATE TABLE scores_ok (
    score BIGINT PRIMARY KEY
);
"#;

#[test]
fn pg_filter_and_exclude_join_flat_and_wrapped_ordering() {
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
    let paid = orders.filter(\o -> o.status == "paid");
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .limit(2)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}

query offset_then_exclude() {
    users
        .map(\u -> { id: u.id, score: u.score })
        .sort(:score desc, :id asc)
        .offset(3)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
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
        .filter(\u -> u.active)
        .filter_join(paid, \(u, o) -> u.id == o.user_id)
}
"#;
    let (_cat, module) = compile_ok(ORDER_DDL, src);

    let ff = lower_query_ok(&module, "flat_filter", vec![]);
    assert_eq!(count_occ(&ff.sql, "ORDER BY"), 1, "SQL:\n{}", ff.sql);
    assert!(ff.sql.find("ORDER BY").unwrap() > ff.sql.find("WHERE EXISTS").unwrap());
    // Ensure `q1` (users map wrapping scan) is not wrapped in a redundant inner `Sort` subquery.
    let before_exists = &ff.sql[..ff.sql.find("WHERE EXISTS").unwrap()];
    assert!(!before_exists.contains("ORDER BY"), "SQL:\n{}", ff.sql);
    assert!(!ff.sql.contains("AS \"_s"), "redundant Sort subquery in SQL:\n{}", ff.sql);
    assert_eq!(count_occ(before_exists, "FROM ("), 2, "redundant wrapper in SQL:\n{}", ff.sql);

    let fe = lower_query_ok(&module, "flat_exclude", vec![]);
    assert_eq!(count_occ(&fe.sql, "ORDER BY"), 1, "SQL:\n{}", fe.sql);
    assert!(fe.sql.find("ORDER BY").unwrap() > fe.sql.find("NOT EXISTS").unwrap());

    let lf = lower_query_ok(&module, "limit_then_filter", vec![]);
    assert_eq!(count_occ(&lf.sql, "ORDER BY"), 2, "SQL:\n{}", lf.sql);
    let lp = lf.sql.find("LIMIT 2").unwrap();
    let ep = lf.sql.find("WHERE EXISTS").unwrap();
    assert!(lf.sql.find("ORDER BY").unwrap() < lp && lp < ep, "SQL:\n{}", lf.sql);
    assert!(lf.sql.rfind("ORDER BY").unwrap() > ep, "SQL:\n{}", lf.sql);

    let oe = lower_query_ok(&module, "offset_then_exclude", vec![]);
    assert_eq!(count_occ(&oe.sql, "ORDER BY"), 2, "SQL:\n{}", oe.sql);
    let op = oe.sql.find("OFFSET 3").unwrap();
    let nep = oe.sql.find("NOT EXISTS").unwrap();
    assert!(oe.sql.find("ORDER BY").unwrap() < op && op < nep, "SQL:\n{}", oe.sql);
    assert!(oe.sql.rfind("ORDER BY").unwrap() > nep, "SQL:\n{}", oe.sql);

    let ch = lower_query_ok(&module, "chained_filter_exclude", vec![]);
    assert_eq!(count_occ(&ch.sql, "ORDER BY"), 1, "SQL:\n{}", ch.sql);
    assert!(ch.sql.find("ORDER BY").unwrap() > ch.sql.rfind("NOT EXISTS").unwrap());

    let fb = lower_query_ok(&module, "filter_between_sort_and_join", vec![]);
    assert_eq!(count_occ(&fb.sql, "ORDER BY"), 1, "SQL:\n{}", fb.sql);
    assert!(fb.sql.find("ORDER BY").unwrap() > fb.sql.rfind("EXISTS").unwrap());
}

#[test]
fn pg_filter_join_hidden_sort_columns_and_collision() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::collide;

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

query join_then_drop() {
    users
        .sort(:score desc, :id asc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .map(\u -> { id: u.id })
}

query collision_avoidance() {
    collide
        .sort(:score desc)
        .map(\c -> { id: c.id, __rpcql_sort_0: c.__rpcql_sort_0 })
        .filter_join(orders, \(c, o) -> c.id == o.user_id)
}
"#;
    let (_cat, module) = compile_ok(ORDER_DDL, src);

    for name in [
        "drop_before_join",
        "overwrite_before_join",
        "rename_before_join",
        "drop_limit_join",
        "limit_drop_join",
        "join_then_drop",
    ] {
        let q = lower_query_ok(&module, name, vec![]);
        let outer = outer_select_list(&q.sql);
        assert!(
            !outer.contains("__rpcql_sort_"),
            "{name} leaked hidden sort col into `{outer}`:\n{}",
            q.sql
        );
        if name != "join_then_drop" {
            assert!(q.sql.contains("__rpcql_sort_"), "{name} SQL:\n{}", q.sql);
        }
    }

    let col = lower_query_ok(&module, "collision_avoidance", vec![]);
    assert!(col.sql.contains("\"__rpcql_sort_1\""), "SQL:\n{}", col.sql);
    let outer = outer_select_list(&col.sql);
    assert!(outer.contains("\"__rpcql_sort_0\""), "SQL:\n{}", col.sql);
    assert!(!outer.contains("\"__rpcql_sort_1\""), "SQL:\n{}", col.sql);
}

#[test]
fn pg_filter_join_unknowns_distinct_cte_empty_and_params() {
    let src = r#"
import schema::users;
import schema::orders;
import schema::bans;
import schema::nullable_users;
import schema::allowed_tags;
import schema::groups_ok;
import schema::scores_ok;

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

query distinct_empty_proj() {
    users
        .sort(:score desc)
        .map(\_ -> {})
        .distinct()
        .filter_join(groups_ok, \(_, g) -> g.grp == "a")
}

query sort_filter_join_then_distinct() {
    users
        .map(\u -> { id: u.id, score: u.score, grp: u.grp })
        .sort(:score desc)
        .filter_join(orders, \(u, o) -> u.id == o.user_id)
        .map(\u -> { grp: u.grp })
        .distinct()
}

query sort_exclude_join_then_distinct() {
    users
        .map(\u -> { id: u.id, score: u.score, grp: u.grp })
        .sort(:score desc)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
        .map(\u -> { grp: u.grp })
        .distinct()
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
    let (_cat, module) = compile_ok(ORDER_DDL, src);

    let nf = lower_query_ok(&module, "nulls_first_last", vec![]);
    assert!(nf.sql.contains("DESC NULLS FIRST"), "SQL:\n{}", nf.sql);
    assert!(nf.sql.contains("ASC NULLS LAST"), "SQL:\n{}", nf.sql);
    assert_eq!(count_occ(&nf.sql, "ORDER BY"), 1, "SQL:\n{}", nf.sql);

    let dk = lower_query_ok(&module, "distinct_kept_key", vec![]);
    assert!(dk.sql.contains("DISTINCT ON"), "SQL:\n{}", dk.sql);
    assert!(dk.sql.contains("ROW_NUMBER()"), "SQL:\n{}", dk.sql);
    assert!(dk.sql.rfind("ORDER BY").unwrap() > dk.sql.rfind("EXISTS").unwrap(), "SQL:\n{}", dk.sql);

    // Distinct with dropped sort key: DISTINCT ON only groups by `grp`, NOT `__rpcql_sort_0`.
    let dd = lower_query_ok(&module, "distinct_dropped_key", vec![]);
    let don_start = dd.sql.find("DISTINCT ON (").expect(&dd.sql) + "DISTINCT ON (".len();
    let don_end = dd.sql[don_start..].find(')').unwrap() + don_start;
    let don_keys = &dd.sql[don_start..don_end];
    assert!(don_keys.contains("\"grp\""), "SQL:\n{}", dd.sql);
    assert!(!don_keys.contains("__rpcql_sort_"), "SQL:\n{}", dd.sql);
    assert!(dd.sql.contains("ROW_NUMBER()"), "SQL:\n{}", dd.sql);
    assert!(!outer_select_list(&dd.sql).contains("__rpcql_sort_"), "SQL:\n{}", dd.sql);

    let de = lower_query_ok(&module, "distinct_empty_proj", vec![]);
    assert!(!de.sql.contains("SELECT DISTINCT \"__rpcql_sort_"), "SQL:\n{}", de.sql);
    assert!(de.sql.contains("LIMIT 1"), "SQL:\n{}", de.sql);
    assert!(outer_select_list(&de.sql).contains("\"__empty\""), "SQL:\n{}", de.sql);

    // PG `sort.filter_join.distinct` and `sort.exclude_join.distinct` trigger DISTINCT ON + ROW_NUMBER().
    for name in [
        "sort_filter_join_then_distinct",
        "sort_exclude_join_then_distinct",
    ] {
        let q = lower_query_ok(&module, name, vec![]);
        assert!(q.sql.contains("DISTINCT ON"), "{name} SQL:\n{}", q.sql);
        assert!(q.sql.contains("ROW_NUMBER()"), "{name} SQL:\n{}", q.sql);
    }

    // Shared CTE sort emitted once, outer filter_join re-emits ORDER BY.
    let cte = lower_query_ok(&module, "shared_cte_sort", vec![]);
    assert_eq!(count_occ(&cte.sql, "WITH "), 1, "SQL:\n{}", cte.sql);
    assert_eq!(count_occ(&cte.sql, "\"__cte_"), 3, "SQL:\n{}", cte.sql);
    assert!(cte.sql.rfind("ORDER BY").unwrap() > cte.sql.rfind("EXISTS").unwrap());

    // Empty projection.
    let emp = lower_query_ok(&module, "empty_proj_join", vec![]);
    let emp_outer = outer_select_list(&emp.sql);
    assert!(emp_outer.contains("\"__empty\""), "SQL:\n{}", emp.sql);
    assert!(!emp_outer.contains("__rpcql_sort_"), "SQL:\n{}", emp.sql);

    // Parameter binding order.
    let po = lower_query_ok(
        &module,
        "param_order",
        vec![
            Value::Scalar(PgScalar::Int(25)),
            Value::Scalar(PgScalar::Text("paid".into())),
            Value::Scalar(PgScalar::Int(150)),
        ],
    );
    assert_eq!(
        po.param_bindings,
        vec![
            ParamBinding::Whole(0),
            ParamBinding::Whole(1),
            ParamBinding::Whole(2)
        ],
        "SQL:\n{}",
        po.sql
    );
    assert!(po.sql.find("$1").unwrap() < po.sql.find("$2").unwrap());
    assert!(po.sql.find("$2").unwrap() < po.sql.find("$3").unwrap());
}

// ============================================================================
// Decision #5a & #5b: Single-row returning and ModPlanKind::Noop
// ============================================================================

#[test]
fn pg_returning_cardinality_and_wrappers() {
    let ddl = r#"
CREATE TABLE items (
    id BIGSERIAL PRIMARY KEY,
    sku TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL
);
"#;
    let src = r#"
import schema::items;

modify ins_first(sku: text, name: text) -> mod First<{ id: int, sku: text }> {
    items.insert({ sku: sku, name: name }).returning(\r -> { id: r.id, sku: r.sku }).first()
}

modify ins_one(sku: text, name: text) -> mod One<{ id: int, sku: text }> {
    items.insert({ sku: sku, name: name }).returning(\r -> { id: r.id, sku: r.sku }).one()
}

modify ins_first_empty(sku: text, name: text) -> mod First<{}> {
    items.insert({ sku: sku, name: name }).returning(\_ -> {}).first()
}

modify ins_one_empty(sku: text, name: text) -> mod One<{}> {
    items.insert({ sku: sku, name: name }).returning(\_ -> {}).one()
}
"#;
    let (cat, module) = compile_ok(ddl, src);

    for name in ["ins_first", "ins_one", "ins_first_empty", "ins_one_empty"] {
        let q = lower_mod_ok(
            &module,
            name,
            vec![
                Value::Scalar(PgScalar::Text("S1".into())),
                Value::Scalar(PgScalar::Text("Item".into())),
            ],
            Some(&cat),
        )
        .unwrap();
        assert!(q.sql.contains("RETURNING"), "{name}: {}", q.sql);
        assert!(!q.sql.contains("LIMIT"), "{name} must not inject LIMIT: {}", q.sql);
    }

    let wrappers = emit_sql_wrappers("app", &module).unwrap();
    for (fn_name, expected_ret) in [
        ("ins_first", "RETURNS TABLE (\"id\" BIGINT, \"sku\" TEXT)"),
        ("ins_one", "RETURNS TABLE (\"id\" BIGINT, \"sku\" TEXT)"),
        ("ins_first_empty", "RETURNS TABLE (\"__empty\" INTEGER)"),
        ("ins_one_empty", "RETURNS TABLE (\"__empty\" INTEGER)"),
    ] {
        let start = wrappers
            .find(&format!("FUNCTION rpcql.\"{fn_name}\""))
            .unwrap_or_else(|| panic!("missing wrapper for {fn_name}:\n{wrappers}"));
        let end = wrappers[start..].find("$$;").unwrap() + start;
        let def = &wrappers[start..end];
        assert!(def.contains(expected_ret), "{fn_name} wrapper:\n{def}");
        assert!(def.contains("FROM rpcql._exec_mod("), "{fn_name} wrapper:\n{def}");
    }

    // Non-record mod First/One fails cleanly.
    for bad in [
        Type::Mod(Box::new(Type::First(Box::new(Type::int())))),
        Type::Mod(Box::new(Type::One(Box::new(Type::int())))),
    ] {
        let mut forged = module.clone();
        forged.modifications[0].return_type = bad;
        let err = emit_sql_wrappers("app", &forged).unwrap_err();
        assert!(err.0.contains("not a record"), "{}", err.0);
    }
}

#[test]
fn pg_mod_noop_lowering() {
    let ddl = "CREATE TABLE items (id BIGSERIAL PRIMARY KEY, sku TEXT NOT NULL);";
    let (cat, module) = compile_ok(
        ddl,
        r#"
import schema::items;

modify noop_count() -> mod int { mod::noop }
modify noop_rel() -> mod rel { id: int } { mod::noop }
modify noop_first() -> mod First<{ id: int }> { mod::noop }
modify maybe_ins(flag: bool, sku: text) -> mod First<{ id: int }> {
    if flag {
        items.insert({ sku: sku }).returning(\r -> { id: r.id }).first()
    } else {
        mod::noop
    }
}
"#,
    );

    assert_eq!(sql::lower_mod(&ModPlan::noop(), &[]).unwrap(), None);
    assert_eq!(
        sql::lower_mod_with_catalog(&ModPlan::noop(), &[], Some(&cat)).unwrap(),
        None
    );

    for name in ["noop_count", "noop_rel", "noop_first"] {
        assert_eq!(lower_mod_ok(&module, name, vec![], Some(&cat)), None);
    }
    assert_eq!(
        lower_mod_ok(
            &module,
            "maybe_ins",
            vec![
                Value::Scalar(PgScalar::Bool(false)),
                Value::Scalar(PgScalar::Text("X".into())),
            ],
            Some(&cat),
        ),
        None
    );
    assert!(lower_mod_ok(
        &module,
        "maybe_ins",
        vec![
            Value::Scalar(PgScalar::Bool(true)),
            Value::Scalar(PgScalar::Text("X".into())),
        ],
        Some(&cat),
    )
    .is_some());
}

// ============================================================================
// Decision #6a: table.insert(struct_value)
// ============================================================================

#[test]
fn pg_insert_struct_value_lowering() {
    let ddl = r#"
CREATE TABLE products (
    id BIGSERIAL PRIMARY KEY,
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

modify ins_plain(p: NewProduct) {
    products.insert(p)
}

modify ins_upsert_ret(p: NewProduct) -> mod One<{ id: int, sku: text }> {
    products
        .insert(p)
        .on_conflict(:sku, \(e, x) -> e { name: x.name, note: x.note })
        .returning(\r -> { id: r.id, sku: r.sku })
        .one()
}
"#;
    let (cat, module) = compile_ok(ddl, src);
    let sid = module.structs[0].id;
    let val = Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("sku".to_string(), Value::Scalar(PgScalar::Text("P1".into()))),
            ("name".to_string(), Value::Scalar(PgScalar::Text("Widget".into()))),
            ("note".to_string(), Value::Unknown),
        ]),
    };

    let plain = lower_mod_ok(&module, "ins_plain", vec![val.clone()], Some(&cat)).unwrap();
    assert!(plain.sql.contains("INSERT INTO \"products\""), "{}", plain.sql);
    assert!(plain.sql.contains("VALUES ("), "{}", plain.sql);
    assert!(!plain.sql.contains("SELECT"), "{}", plain.sql);

    let upsert = lower_mod_ok(&module, "ins_upsert_ret", vec![val], Some(&cat)).unwrap();
    assert!(upsert.sql.contains("INSERT INTO \"products\""), "{}", upsert.sql);
    assert!(upsert.sql.contains("VALUES ("), "{}", upsert.sql);
    assert!(upsert.sql.contains("ON CONFLICT"), "{}", upsert.sql);
    assert!(upsert.sql.contains("RETURNING"), "{}", upsert.sql);
    assert!(!upsert.sql.contains("LIMIT"), "{}", upsert.sql);
}

// ============================================================================
// Decision #2: r#ident SQL quoting
// ============================================================================

#[test]
fn pg_raw_ident_quoting() {
    let ddl = r#"
CREATE TABLE "type" (
    id BIGSERIAL PRIMARY KEY,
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
"#;
    let (cat, module) = compile_ok(ddl, src);

    let ins = lower_mod_ok(
        &module,
        "add_type",
        vec![Value::Scalar(PgScalar::Text("kind".into()))],
        Some(&cat),
    )
    .unwrap();
    assert!(!ins.sql.contains("r#"), "r# leaked into SQL: {}", ins.sql);
    assert!(ins.sql.contains("INSERT INTO \"type\""), "{}", ins.sql);
    assert!(ins.sql.contains("(\"type\")"), "{}", ins.sql);

    let q = lower_query_ok(&module, "list_types", vec![]);
    assert!(!q.sql.contains("r#"), "r# leaked into SQL: {}", q.sql);
    assert!(q.sql.contains("FROM \"type\""), "{}", q.sql);
    assert!(q.sql.contains("\"type\" ASC"), "{}", q.sql);
}

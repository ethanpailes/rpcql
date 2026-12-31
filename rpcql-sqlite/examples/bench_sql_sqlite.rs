//! Lowered SQL benchmarks on in-memory SQLite for `rpcql-sqlite`.
//!
//! Implements the shared SQL dataset, 11 case names, and `lower/`, `exec/`, `raw/` groups
//! specified in `benchmarks/README.md`.

#[path = "../../benchmarks/harness.rs"]
mod harness;

use rpcql_compiler::compile;
use rpcql_core::{CompiledModule, Dialect, ParamBinding, ParamShape, ParamValue};
use rpcql_interp::{Interpreter, Value};
use rpcql_sqlite::{SqliteDialect, SqliteRuntime, SqliteScalar};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, Row, Statement};

const DDL: &str = r#"
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    region TEXT
);

CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    customer_id INTEGER NOT NULL,
    status TEXT NOT NULL,
    total INTEGER NOT NULL
);

CREATE INDEX idx_orders_customer_id ON orders (customer_id);
"#;

const SCHEMA_RPCQL: &str = r#"
import schema::customers;
import schema::orders;

query point_lookup(id: int) {
    orders
        .filter(\o -> o.id == id)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
}

query filter_sort_limit(status: text, min_total: int, lim: int) {
    orders
        .filter(\o -> o.status == status && o.total >= min_total)
        .sort(:total desc, :id asc)
        .limit(lim)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
}

query in_list_100(ids: List<int>) {
    orders
        .filter(\o -> o.id in ids)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
}

query join_group() {
    customers
        .inner_join(orders, \(c, o) -> c.id == o.customer_id, \(c, o) -> {
            region: c.region,
            order_id: o.id,
            total: o.total,
        })
        .group_by(:region, \r -> {
            region: r.region,
            order_count: count(r.order_id),
            total_sum: sum(r.total),
        })
}

query window_top3() {
    orders
        .window(partition(:customer_id), sort(:total desc, :id asc), \o -> o { rn: row_number() })
        .filter(\o -> o.rn <= 3)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total, rn: o.rn })
}

query filter_join(status: text) {
    customers
        .filter_join(orders.filter(\o -> o.status == status), \(c, o) -> c.id == o.customer_id)
        .map(\c -> { id: c.id, name: c.name, region: c.region })
}

query exclude_join(status: text) {
    customers
        .exclude_join(orders.filter(\o -> o.status == status), \(c, o) -> c.id == o.customer_id)
        .map(\c -> { id: c.id, name: c.name, region: c.region })
}

modify insert_one(id: int, customer_id: int, status: text, total: int) {
    orders.insert({ id: id, customer_id: customer_id, status: status, total: total })
}

modify update_by_id(id: int, status: text) {
    orders.filter(\o -> o.id == id).update(\o -> o { status: status })
}

modify update_from_join(region: text, status: text) {
    orders.update_from_join(
        customers.filter(\c -> c.region == region),
        \(o, c) -> o.customer_id == c.id,
        \(o, _c) -> o { status: status },
    )
}

modify delete_by_customer(customer_id: int) {
    orders.filter(\o -> o.customer_id == customer_id).delete()
}
"#;

const CUSTOMER_COUNT: i64 = 10_000;
const ORDER_COUNT: i64 = 100_000;

const ALL_CASES: &[&str] = &[
    "point_lookup",
    "filter_sort_limit",
    "in_list_100",
    "join_group",
    "window_top3",
    "filter_join",
    "exclude_join",
    "insert_one",
    "update_by_id",
    "update_from_join",
    "delete_by_customer",
];

fn int_val(n: i64) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Int(n))
}

fn text_val(s: &str) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Text(s.to_string()))
}

fn load_dataset(conn: &mut Connection) {
    conn.execute_batch(DDL).expect("create schema");
    let tx = conn.transaction().expect("begin load transaction");
    {
        let mut ins_customer = tx
            .prepare("INSERT INTO customers (id, name, region) VALUES (?1, ?2, ?3)")
            .expect("prepare customer insert");
        for id in 1..=CUSTOMER_COUNT {
            let name = format!("customer {id}");
            let region = if id % 10 == 0 {
                None
            } else {
                Some(format!("r{}", id % 8))
            };
            ins_customer
                .execute(rusqlite::params![id, name, region])
                .expect("insert customer");
        }

        let mut ins_order = tx
            .prepare(
                "INSERT INTO orders (id, customer_id, status, total) VALUES (?1, ?2, ?3, ?4)",
            )
            .expect("prepare order insert");
        for id in 1..=ORDER_COUNT {
            let customer_id = (id * 31) % CUSTOMER_COUNT + 1;
            let status = match id % 13 {
                0 => "open",
                1..=6 => "paid",
                7..=10 => "shipped",
                11..=12 => "cancelled",
                _ => unreachable!(),
            };
            let total = (id * 7919) % 10_007;
            ins_order
                .execute(rusqlite::params![id, customer_id, status, total])
                .expect("insert order");
        }
    }
    tx.commit().expect("commit load transaction");
    conn.execute_batch("ANALYZE").expect("analyze");
}

fn bind_params(
    params: &[ParamValue<SqliteScalar>],
    bindings: &[ParamBinding],
) -> Vec<SqlValue> {
    let mut bound = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let val = match binding {
            ParamBinding::Whole(idx) => match &params[*idx] {
                ParamValue::Scalar(s) => SqlValue::from(s),
                ParamValue::Unknown => SqlValue::Null,
                ParamValue::List(_) => panic!("unexpected whole list param in SQLite"),
            },
            ParamBinding::ListElem { param, index } => match &params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => SqlValue::from(s),
                    None => SqlValue::Null,
                },
                _ => panic!("expected list param for ListElem binding"),
            },
        };
        bound.push(val);
    }
    bound
}

fn lower_query(
    module: &CompiledModule,
    name: &str,
    args: Vec<Value<SqliteScalar>>,
) -> (String, Vec<SqlValue>) {
    let interp = Interpreter::new(module, &SqliteRuntime);
    let eval_out = interp
        .eval_query(name, args)
        .unwrap_or_else(|e| panic!("eval_query `{name}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = SqliteDialect
        .lower_to_sql(&eval_out.graph, &shapes)
        .unwrap_or_else(|e| panic!("lower_to_sql `{name}` failed: {e}"));
    let params = bind_params(&eval_out.params, &lowered.param_bindings);
    (lowered.sql, params)
}

fn lower_modify(
    module: &CompiledModule,
    name: &str,
    args: Vec<Value<SqliteScalar>>,
) -> (String, Vec<SqlValue>) {
    let interp = Interpreter::new(module, &SqliteRuntime);
    let eval_out = interp
        .eval_modify(name, args)
        .unwrap_or_else(|e| panic!("eval_modify `{name}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let lowered = SqliteDialect
        .lower_mod_to_sql(&eval_out.plan, &shapes)
        .unwrap_or_else(|e| panic!("lower_mod_to_sql `{name}` failed: {e}"))
        .unwrap_or_else(|| panic!("modify `{name}` lowered to empty no-op"));
    let params = bind_params(&eval_out.params, &lowered.param_bindings);
    (lowered.sql, params)
}

fn fetch_all<T>(
    stmt: &mut Statement<'_>,
    params: &[SqlValue],
    mut decode: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Vec<T> {
    let mut rows = stmt
        .query(params_from_iter(params.iter()))
        .expect("execute query");
    let mut out = Vec::new();
    while let Some(row) = rows.next().expect("fetch row") {
        out.push(decode(row).expect("decode row"));
    }
    out
}

fn decode_order(row: &Row<'_>) -> rusqlite::Result<(i64, i64, String, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn decode_order_rn(row: &Row<'_>) -> rusqlite::Result<(i64, i64, i64, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn decode_customer(row: &Row<'_>) -> rusqlite::Result<(i64, String, Option<String>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decode_region_agg(row: &Row<'_>) -> rusqlite::Result<(i64, Option<String>, Option<i64>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

struct ReadCase<'a, T> {
    name: &'a str,
    args: Vec<Value<SqliteScalar>>,
    raw_sql: String,
    raw_params: Vec<SqlValue>,
    expected_rows: usize,
    ordered: bool,
    decode: fn(&Row<'_>) -> rusqlite::Result<T>,
}

fn run_read_case<T: Ord + std::fmt::Debug>(
    suite: &mut harness::Suite,
    module: &CompiledModule,
    conn: Option<&Connection>,
    notes: &str,
    case: &ReadCase<'_, T>,
) {
    let lower_name = format!("lower/{}", case.name);
    let exec_name = format!("exec/{}", case.name);
    let raw_name = format!("raw/{}", case.name);

    let (lowered_sql, lowered_params) = lower_query(module, case.name, case.args.clone());
    assert!(
        !lowered_sql.is_empty(),
        "{}: lowered SQL is empty",
        case.name
    );

    if suite.enabled(&lower_name) {
        suite.bench(&lower_name, notes, || {
            lower_query(module, case.name, case.args.clone())
        });
    }

    let run_exec = suite.enabled(&exec_name);
    let run_raw = suite.enabled(&raw_name);
    if !run_exec && !run_raw {
        return;
    }
    let conn = conn.expect("database must be loaded when exec/raw is enabled");

    let mut exec_stmt = conn
        .prepare(&lowered_sql)
        .unwrap_or_else(|e| panic!("prepare lowered `{}` failed: {e}\n{lowered_sql}", case.name));
    let mut raw_stmt = conn
        .prepare(&case.raw_sql)
        .unwrap_or_else(|e| panic!("prepare raw `{}` failed: {e}", case.name));

    // Verify column alignment, row count, and exact parity between lowered and raw SQL once before timing.
    let exec_cols: Vec<String> = exec_stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    let raw_cols: Vec<String> = raw_stmt
        .column_names()
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(
        exec_cols, raw_cols,
        "{}: lowered and raw column names differ",
        case.name
    );

    let mut exec_rows = fetch_all(&mut exec_stmt, &lowered_params, case.decode);
    let mut raw_rows = fetch_all(&mut raw_stmt, &case.raw_params, case.decode);
    assert_eq!(
        exec_rows.len(),
        case.expected_rows,
        "{}: unexpected lowered row count",
        case.name
    );
    assert_eq!(
        raw_rows.len(),
        case.expected_rows,
        "{}: unexpected raw row count",
        case.name
    );
    if !case.ordered {
        exec_rows.sort();
        raw_rows.sort();
    }
    assert_eq!(
        exec_rows, raw_rows,
        "{}: lowered and raw results differ",
        case.name
    );

    if run_exec {
        suite.bench(&exec_name, notes, || {
            fetch_all(&mut exec_stmt, &lowered_params, case.decode)
        });
    }
    if run_raw {
        suite.bench(&raw_name, notes, || {
            fetch_all(&mut raw_stmt, &case.raw_params, case.decode)
        });
    }
}

struct WriteCase<'a> {
    name: &'a str,
    args: Vec<Value<SqliteScalar>>,
    raw_sql: &'a str,
    raw_params: Vec<SqlValue>,
    expected_affected: usize,
}

fn exec_write_in_savepoint(
    conn: &Connection,
    stmt: &mut Statement<'_>,
    params: &[SqlValue],
) -> usize {
    conn.execute_batch("SAVEPOINT bench")
        .expect("start savepoint");
    let affected = stmt
        .execute(params_from_iter(params.iter()))
        .expect("execute write");
    conn.execute_batch("ROLLBACK TO SAVEPOINT bench; RELEASE SAVEPOINT bench")
        .expect("rollback savepoint");
    affected
}

fn run_write_case(
    suite: &mut harness::Suite,
    module: &CompiledModule,
    conn: Option<&Connection>,
    notes: &str,
    case: &WriteCase<'_>,
) {
    let lower_name = format!("lower/{}", case.name);
    let exec_name = format!("exec/{}", case.name);
    let raw_name = format!("raw/{}", case.name);

    let (lowered_sql, lowered_params) = lower_modify(module, case.name, case.args.clone());
    assert!(
        !lowered_sql.is_empty(),
        "{}: lowered SQL is empty",
        case.name
    );

    if suite.enabled(&lower_name) {
        suite.bench(&lower_name, notes, || {
            lower_modify(module, case.name, case.args.clone())
        });
    }

    let run_exec = suite.enabled(&exec_name);
    let run_raw = suite.enabled(&raw_name);
    if !run_exec && !run_raw {
        return;
    }
    let conn = conn.expect("database must be loaded when exec/raw is enabled");

    let mut exec_stmt = conn
        .prepare(&lowered_sql)
        .unwrap_or_else(|e| panic!("prepare lowered `{}` failed: {e}\n{lowered_sql}", case.name));
    let mut raw_stmt = conn
        .prepare(case.raw_sql)
        .unwrap_or_else(|e| panic!("prepare raw `{}` failed: {e}", case.name));

    // Verify affected row counts and rollback parity once before timing.
    let exec_affected = exec_write_in_savepoint(conn, &mut exec_stmt, &lowered_params);
    let raw_affected = exec_write_in_savepoint(conn, &mut raw_stmt, &case.raw_params);
    assert_eq!(
        exec_affected, case.expected_affected,
        "{}: unexpected lowered affected count",
        case.name
    );
    assert_eq!(
        raw_affected, case.expected_affected,
        "{}: unexpected raw affected count",
        case.name
    );

    if run_exec {
        let mut ctx = (conn, exec_stmt);
        suite.bench_with(
            &exec_name,
            notes,
            &mut ctx,
            |(c, _)| c.execute_batch("SAVEPOINT bench").expect("start savepoint"),
            |(_, s), ()| {
                s.execute(params_from_iter(lowered_params.iter()))
                    .expect("execute lowered write")
            },
            |(c, _), _| {
                c.execute_batch("ROLLBACK TO SAVEPOINT bench; RELEASE SAVEPOINT bench")
                    .expect("rollback savepoint");
            },
        );
    }
    if run_raw {
        let mut ctx = (conn, raw_stmt);
        suite.bench_with(
            &raw_name,
            notes,
            &mut ctx,
            |(c, _)| c.execute_batch("SAVEPOINT bench").expect("start savepoint"),
            |(_, s), ()| {
                s.execute(params_from_iter(case.raw_params.iter()))
                    .expect("execute raw write")
            },
            |(c, _), _| {
                c.execute_batch("ROLLBACK TO SAVEPOINT bench; RELEASE SAVEPOINT bench")
                    .expect("rollback savepoint");
            },
        );
    }
}

fn main() {
    let mut suite = harness::Suite::from_args("sql-sqlite");
    let notes = format!("sqlite {}", rusqlite::version());

    let catalog = SqliteDialect
        .load_schema_ddl(DDL)
        .expect("load DDL into catalog");
    let compiled = compile(SCHEMA_RPCQL, &catalog, &SqliteDialect).unwrap_or_else(|errs| {
        panic!(
            "compile benchmark module failed:\n{}",
            errs.iter()
                .map(|e| e.format(SCHEMA_RPCQL))
                .collect::<Vec<_>>()
                .join("\n")
        )
    });
    let module = &compiled.module;

    let need_db = ALL_CASES
        .iter()
        .any(|c| suite.enabled(&format!("exec/{c}")) || suite.enabled(&format!("raw/{c}")));
    let conn = if need_db {
        let mut c = Connection::open_in_memory().expect("open in-memory sqlite");
        load_dataset(&mut c);
        Some(c)
    } else {
        None
    };

    // Deterministic expected count of customers having at least one open order (id % 13 == 0).
    let mut has_open = vec![false; CUSTOMER_COUNT as usize];
    for id in 1..=ORDER_COUNT {
        if id % 13 == 0 {
            let cid = ((id * 31) % CUSTOMER_COUNT) as usize;
            has_open[cid] = true;
        }
    }
    let open_customer_count = has_open.iter().filter(|&&b| b).count();
    let no_open_customer_count = CUSTOMER_COUNT as usize - open_customer_count;

    // point_lookup
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "point_lookup",
            args: vec![int_val(42_421)],
            raw_sql: "SELECT customer_id, id, status, total FROM orders WHERE id = ?1".to_string(),
            raw_params: vec![SqlValue::Integer(42_421)],
            expected_rows: 1,
            ordered: true,
            decode: decode_order,
        },
    );

    // filter_sort_limit
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "filter_sort_limit",
            args: vec![text_val("paid"), int_val(5000), int_val(50)],
            raw_sql: "SELECT customer_id, id, status, total FROM orders \
                      WHERE status = ?1 AND total >= ?2 \
                      ORDER BY total DESC, id ASC \
                      LIMIT ?3"
                .to_string(),
            raw_params: vec![
                SqlValue::Text("paid".to_string()),
                SqlValue::Integer(5000),
                SqlValue::Integer(50),
            ],
            expected_rows: 50,
            ordered: true,
            decode: decode_order,
        },
    );

    // in_list_100
    let in_ids: Vec<i64> = (0..100).map(|i| i * 997 + 1).collect();
    let placeholders: Vec<String> = (1..=in_ids.len()).map(|i| format!("?{i}")).collect();
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "in_list_100",
            args: vec![Value::List(in_ids.iter().copied().map(int_val).collect())],
            raw_sql: format!(
                "SELECT customer_id, id, status, total FROM orders WHERE id IN ({})",
                placeholders.join(", ")
            ),
            raw_params: in_ids.into_iter().map(SqlValue::Integer).collect(),
            expected_rows: 100,
            ordered: false,
            decode: decode_order,
        },
    );

    // join_group
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "join_group",
            args: vec![],
            raw_sql: "SELECT COUNT(o.id) AS order_count, c.region AS region, SUM(o.total) AS total_sum \
                      FROM customers c \
                      INNER JOIN orders o ON c.id = o.customer_id \
                      GROUP BY c.region"
                .to_string(),
            raw_params: vec![],
            expected_rows: 9,
            ordered: false,
            decode: decode_region_agg,
        },
    );

    // window_top3
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "window_top3",
            args: vec![],
            raw_sql: "SELECT customer_id, id, rn, status, total FROM (\
                          SELECT customer_id, id, status, total, \
                                 ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY total DESC, id ASC) AS rn \
                          FROM orders\
                      ) WHERE rn <= 3"
                .to_string(),
            raw_params: vec![],
            expected_rows: (CUSTOMER_COUNT * 3) as usize,
            ordered: false,
            decode: decode_order_rn,
        },
    );

    // filter_join
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "filter_join",
            args: vec![text_val("open")],
            raw_sql: "SELECT c.id, c.name, c.region FROM customers c \
                      WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND o.status = ?1)"
                .to_string(),
            raw_params: vec![SqlValue::Text("open".to_string())],
            expected_rows: open_customer_count,
            ordered: false,
            decode: decode_customer,
        },
    );

    // exclude_join
    run_read_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &ReadCase {
            name: "exclude_join",
            args: vec![text_val("open")],
            raw_sql: "SELECT c.id, c.name, c.region FROM customers c \
                      WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND o.status = ?1)"
                .to_string(),
            raw_params: vec![SqlValue::Text("open".to_string())],
            expected_rows: no_open_customer_count,
            ordered: false,
            decode: decode_customer,
        },
    );

    // insert_one
    run_write_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &WriteCase {
            name: "insert_one",
            args: vec![
                int_val(ORDER_COUNT + 1),
                int_val(42),
                text_val("open"),
                int_val(1234),
            ],
            raw_sql: "INSERT INTO orders (id, customer_id, status, total) VALUES (?1, ?2, ?3, ?4)",
            raw_params: vec![
                SqlValue::Integer(ORDER_COUNT + 1),
                SqlValue::Integer(42),
                SqlValue::Text("open".to_string()),
                SqlValue::Integer(1234),
            ],
            expected_affected: 1,
        },
    );

    // update_by_id
    run_write_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &WriteCase {
            name: "update_by_id",
            args: vec![int_val(42_421), text_val("shipped")],
            raw_sql: "UPDATE orders SET status = ?1 WHERE id = ?2",
            raw_params: vec![
                SqlValue::Text("shipped".to_string()),
                SqlValue::Integer(42_421),
            ],
            expected_affected: 1,
        },
    );

    // update_from_join
    let r2_customer_count = (1..=CUSTOMER_COUNT)
        .filter(|&id| id % 10 != 0 && id % 8 == 2)
        .count();
    run_write_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &WriteCase {
            name: "update_from_join",
            args: vec![text_val("r2"), text_val("cancelled")],
            raw_sql: "UPDATE orders SET status = ?1 \
                      FROM customers \
                      WHERE orders.customer_id = customers.id AND customers.region = ?2",
            raw_params: vec![
                SqlValue::Text("cancelled".to_string()),
                SqlValue::Text("r2".to_string()),
            ],
            expected_affected: r2_customer_count * 10,
        },
    );

    // delete_by_customer
    run_write_case(
        &mut suite,
        module,
        conn.as_ref(),
        &notes,
        &WriteCase {
            name: "delete_by_customer",
            args: vec![int_val(42)],
            raw_sql: "DELETE FROM orders WHERE customer_id = ?1",
            raw_params: vec![SqlValue::Integer(42)],
            expected_affected: 10,
        },
    );

    // Sanity check that rolled-back writes left the dataset intact.
    if let Some(conn) = conn {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM orders", [], |r| r.get(0))
            .expect("count orders");
        assert_eq!(count, ORDER_COUNT, "orders count drifted after writes");
    }
}

#[path = "../../benchmarks/harness.rs"]
mod harness;

use postgres::types::{Format, IsNull, ToSql, Type as PgType};
use postgres::{Client, NoTls, Statement};
use rpcql_compiler::compile;
use rpcql_core::{CompiledModule, Dialect, ParamBinding, ParamShape, ParamValue, SqlQuery};
use rpcql_interp::{Interpreter, Value};
use rpcql_pg::{PgDialect, PgRuntime, PgScalar};
use std::error::Error;

const CUSTOMER_COUNT: i64 = 10_000;
const ORDER_COUNT: i64 = 100_000;

const DDL: &str = r#"
CREATE TABLE customers (
    id BIGINT PRIMARY KEY,
    name TEXT NOT NULL,
    region TEXT
);
CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    customer_id BIGINT NOT NULL,
    status TEXT NOT NULL,
    total BIGINT NOT NULL
);
CREATE INDEX idx_orders_customer_id ON orders (customer_id);
"#;

const SEED_SQL: &str = r#"
INSERT INTO customers (id, name, region)
SELECT
    g,
    'customer ' || g::text,
    CASE WHEN g % 10 = 0 THEN NULL ELSE 'r' || (g % 8)::text END
FROM generate_series(1, 10000) AS g;

INSERT INTO orders (id, customer_id, status, total)
SELECT
    g,
    (g * 31) % 10000 + 1,
    CASE
        WHEN g % 13 = 0 THEN 'open'
        WHEN g % 13 BETWEEN 1 AND 6 THEN 'paid'
        WHEN g % 13 BETWEEN 7 AND 10 THEN 'shipped'
        ELSE 'cancelled'
    END,
    (g * 7919) % 10007
FROM generate_series(1, 100000) AS g;

ANALYZE;
"#;

const RPCQL_SOURCE: &str = r#"
import schema::customers;
import schema::orders;

query point_lookup(id: int) -> First<{ id: int, customer_id: int, status: text, total: int }> {
    orders
        .filter(\o -> o.id == id)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
        .first()
}

query filter_sort_limit(status: text, min_total: int) {
    orders
        .filter(\o -> o.status == status && o.total >= min_total)
        .sort(:total desc, :id asc)
        .limit(50)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
}

query in_list_100(ids: List<int>) {
    orders
        .filter(\o -> o.id in ids)
        .map(\o -> { id: o.id, customer_id: o.customer_id, status: o.status, total: o.total })
}

query join_group() {
    orders
        .inner_join(customers, \(o, c) -> o.customer_id == c.id, \(o, c) -> {
            region: c.region,
            total: o.total,
        })
        .group_by(:region, \g -> {
            region: g.region,
            order_count: count(),
            total_sum: sum(g.total),
        })
}

query window_top3() {
    orders
        .window(partition(:customer_id), sort(:total desc, :id asc), \o -> o {
            rn: row_number(),
        })
        .filter(\o -> o.rn <= 3)
        .map(\o -> { id: o.id, customer_id: o.customer_id, total: o.total, rn: o.rn })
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
    orders
        .filter(\o -> o.id == id)
        .update(\o -> o { status: status })
}

modify update_from_join(region: text, status: text) {
    orders.update_from_join(
        customers.filter(\c -> c.region == region),
        \(o, c) -> o.customer_id == c.id,
        \(o, c) -> o { status: status },
    )
}

modify delete_by_customer(customer_id: int) {
    orders
        .filter(\o -> o.customer_id == customer_id)
        .delete()
}

modify insert_returning(id: int, customer_id: int, status: text, total: int) {
    orders
        .insert({ id: id, customer_id: customer_id, status: status, total: total })
        .returning(\o -> { id: o.id, status: o.status, total: o.total })
}

modify update_returning(id: int, status: text) {
    orders
        .filter(\o -> o.id == id)
        .update(\o -> o { status: status })
        .returning(\o -> { id: o.id, status: o.status })
}

query lock_for_update(customer_id: int) {
    orders
        .filter(\o -> o.customer_id == customer_id)
        .sort(:id asc)
        .limit(5)
        .map(\o -> { id: o.id, status: o.status })
        .lock_for_update(skip_locked)
}
"#;

const CASE_NAMES: &[&str] = &[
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
    "insert_returning",
    "update_returning",
    "lock_for_update",
];

// Parameter binding helpers matching rpcqlc/src/pg_test.rs.
struct PgAnyNull;

impl std::fmt::Debug for PgAnyNull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NULL")
    }
}

impl ToSql for PgAnyNull {
    fn to_sql(
        &self,
        _ty: &PgType,
        _out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        Ok(IsNull::Yes)
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }

    postgres::types::to_sql_checked!();
}

#[derive(Debug)]
struct PgTextParam(String);

impl ToSql for PgTextParam {
    fn to_sql(
        &self,
        _ty: &PgType,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_ty: &PgType) -> bool {
        true
    }

    fn encode_format(&self, _ty: &PgType) -> Format {
        Format::Text
    }

    postgres::types::to_sql_checked!();
}

#[derive(Debug)]
enum PgParam {
    Null(PgAnyNull),
    Bool(bool),
    Int(i64),
    Float8(f64),
    Bytea(Vec<u8>),
    Text(PgTextParam),
}

impl PgParam {
    fn from_scalar(s: &PgScalar) -> Self {
        match s {
            PgScalar::Bool(b) => Self::Bool(*b),
            PgScalar::Int(i) => Self::Int(*i),
            PgScalar::Float8(f) => Self::Float8(*f),
            PgScalar::Bytea(b) => Self::Bytea(b.clone()),
            PgScalar::Numeric(t)
            | PgScalar::Text(t)
            | PgScalar::Uuid(t)
            | PgScalar::Timestamp(t)
            | PgScalar::Timestamptz(t)
            | PgScalar::Date(t)
            | PgScalar::Time(t)
            | PgScalar::Interval(t)
            | PgScalar::Json(t)
            | PgScalar::Jsonb(t)
            | PgScalar::Inet(t)
            | PgScalar::Opaque { value: t, .. } => Self::Text(PgTextParam(t.clone())),
        }
    }

    fn as_to_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Null(n) => n,
            Self::Bool(b) => b,
            Self::Int(i) => i,
            Self::Float8(f) => f,
            Self::Bytea(b) => b,
            Self::Text(t) => t,
        }
    }
}

fn format_pg_array(items: &[Option<PgScalar>]) -> String {
    let mut out = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            None => out.push_str("NULL"),
            Some(PgScalar::Int(n)) => out.push_str(&n.to_string()),
            Some(PgScalar::Bool(b)) => out.push_str(if *b { "true" } else { "false" }),
            Some(PgScalar::Float8(f)) => out.push_str(&f.to_string()),
            Some(PgScalar::Text(t)) => {
                out.push('"');
                for ch in t.chars() {
                    if ch == '\\' || ch == '"' {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out.push('"');
            }
            Some(other) => panic!("unsupported array element in benchmark: {other:?}"),
        }
    }
    out.push('}');
    out
}

fn bind_pg_params(
    eval_params: &[ParamValue<PgScalar>],
    bindings: &[ParamBinding],
) -> Vec<PgParam> {
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        match binding {
            ParamBinding::Whole(idx) => match &eval_params[*idx] {
                ParamValue::Scalar(s) => out.push(PgParam::from_scalar(s)),
                ParamValue::Unknown => out.push(PgParam::Null(PgAnyNull)),
                ParamValue::List(items) => {
                    out.push(PgParam::Text(PgTextParam(format_pg_array(items))));
                }
            },
            ParamBinding::ListElem { param, index } => match &eval_params[*param] {
                ParamValue::List(items) => match &items[*index] {
                    Some(s) => out.push(PgParam::from_scalar(s)),
                    None => out.push(PgParam::Null(PgAnyNull)),
                },
                _ => panic!("expected list param for ListElem binding"),
            },
        }
    }
    out
}

fn lower_query_once(
    module: &CompiledModule,
    name: &str,
    args: Vec<Value<PgScalar>>,
) -> (SqlQuery, Vec<ParamValue<PgScalar>>) {
    let interp = Interpreter::new(module, &PgRuntime);
    let eval_out = interp
        .eval_query_value(name, args)
        .unwrap_or_else(|e| panic!("eval_query_value `{name}` failed: {e}"));
    assert_eq!(
        eval_out.queries.len(),
        1,
        "expected single SQL slot for query `{name}`, got {}",
        eval_out.queries.len()
    );
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let sql_query = PgDialect
        .lower_to_sql(&eval_out.queries[0].graph, &shapes)
        .unwrap_or_else(|e| panic!("lower_to_sql `{name}` failed: {e}"));
    (sql_query, eval_out.params)
}

fn lower_mod_once(
    module: &CompiledModule,
    name: &str,
    args: Vec<Value<PgScalar>>,
) -> (SqlQuery, Vec<ParamValue<PgScalar>>) {
    let interp = Interpreter::new(module, &PgRuntime);
    let eval_out = interp
        .eval_modify(name, args)
        .unwrap_or_else(|e| panic!("eval_modify `{name}` failed: {e}"));
    let shapes: Vec<ParamShape> = eval_out.params.iter().map(ParamShape::from_value).collect();
    let sql_query = PgDialect
        .lower_mod_to_sql(&eval_out.plan, &shapes)
        .unwrap_or_else(|e| panic!("lower_mod_to_sql `{name}` failed: {e}"))
        .unwrap_or_else(|| panic!("modify `{name}` lowered to no-op"));
    (sql_query, eval_out.params)
}

fn scalar_int(n: i64) -> Value<PgScalar> {
    Value::Scalar(PgScalar::Int(n))
}

fn scalar_text(s: &str) -> Value<PgScalar> {
    Value::Scalar(PgScalar::Text(s.to_string()))
}

struct ReadCase<'a> {
    name: &'a str,
    rpcql_args: Vec<Value<PgScalar>>,
    raw_sql: &'a str,
    raw_params: Vec<&'a (dyn ToSql + Sync)>,
    expected_rows: Option<usize>,
    in_tx: bool,
    notes: &'a str,
}

struct WriteCase<'a> {
    name: &'a str,
    rpcql_args: Vec<Value<PgScalar>>,
    raw_sql: &'a str,
    raw_params: Vec<&'a (dyn ToSql + Sync)>,
    expected_count: Option<u64>,
    returns_rows: bool,
    vacuum_after: bool,
    notes: &'a str,
}

fn fmt_note(base: &str, extra: &str) -> String {
    match (base.is_empty(), extra.is_empty()) {
        (true, true) => String::new(),
        (false, true) => base.to_string(),
        (true, false) => extra.to_string(),
        (false, false) => format!("{base}; {extra}"),
    }
}

fn prepare_or_panic(client: &mut Client, label: &str, sql: &str) -> Statement {
    client
        .prepare(sql)
        .unwrap_or_else(|e| panic!("prepare `{label}` failed: {e}\nSQL: {sql}"))
}

fn bench_read_pair(
    suite: &mut harness::Suite,
    client: &mut Client,
    module: &CompiledModule,
    pg_note: &str,
    case: &ReadCase<'_>,
) -> Option<usize> {
    let exec_name = format!("exec/{}", case.name);
    let raw_name = format!("raw/{}", case.name);
    let run_exec = suite.enabled(&exec_name);
    let run_raw = suite.enabled(&raw_name);
    if !run_exec && !run_raw {
        return None;
    }

    let note = fmt_note(pg_note, case.notes);
    let (sql_query, eval_params) = lower_query_once(module, case.name, case.rpcql_args.clone());
    let exec_bound = bind_pg_params(&eval_params, &sql_query.param_bindings);
    let exec_stmt = prepare_or_panic(client, &exec_name, &sql_query.sql);
    let exec_refs: Vec<&(dyn ToSql + Sync)> = exec_bound.iter().map(PgParam::as_to_sql).collect();
    let raw_stmt = prepare_or_panic(client, &raw_name, case.raw_sql);

    // Check results once before timing so both exec and raw agree.
    let exec_n = {
        if case.in_tx {
            client.batch_execute("BEGIN").expect("BEGIN failed");
        }
        let rows = client
            .query(&exec_stmt, &exec_refs)
            .unwrap_or_else(|e| panic!("verify `{exec_name}` failed: {e}"));
        if case.in_tx {
            client.batch_execute("ROLLBACK").expect("ROLLBACK failed");
        }
        rows.len()
    };
    let raw_n = {
        if case.in_tx {
            client.batch_execute("BEGIN").expect("BEGIN failed");
        }
        let rows = client
            .query(&raw_stmt, &case.raw_params)
            .unwrap_or_else(|e| panic!("verify `{raw_name}` failed: {e}"));
        if case.in_tx {
            client.batch_execute("ROLLBACK").expect("ROLLBACK failed");
        }
        rows.len()
    };

    assert_eq!(
        exec_n, raw_n,
        "`{exec_name}` returned {exec_n} rows but `{raw_name}` returned {raw_n}"
    );
    if let Some(expected) = case.expected_rows {
        assert_eq!(
            exec_n, expected,
            "`{}` expected {expected} rows, got {exec_n}",
            case.name
        );
    }

    if run_exec {
        if case.in_tx {
            suite.bench_with(
                &exec_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.query(&exec_stmt, &exec_refs).expect("exec query failed"),
                |c, _rows| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        } else {
            suite.bench(&exec_name, &note, || {
                client.query(&exec_stmt, &exec_refs).expect("exec query failed")
            });
        }
    }

    if run_raw {
        if case.in_tx {
            suite.bench_with(
                &raw_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.query(&raw_stmt, &case.raw_params).expect("raw query failed"),
                |c, _rows| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        } else {
            suite.bench(&raw_name, &note, || {
                client
                    .query(&raw_stmt, &case.raw_params)
                    .expect("raw query failed")
            });
        }
    }

    Some(exec_n)
}

fn bench_write_pair(
    suite: &mut harness::Suite,
    client: &mut Client,
    module: &CompiledModule,
    pg_note: &str,
    case: &WriteCase<'_>,
) {
    let exec_name = format!("exec/{}", case.name);
    let raw_name = format!("raw/{}", case.name);
    let run_exec = suite.enabled(&exec_name);
    let run_raw = suite.enabled(&raw_name);
    if !run_exec && !run_raw {
        return;
    }

    let note = fmt_note(pg_note, case.notes);
    let (sql_query, eval_params) = lower_mod_once(module, case.name, case.rpcql_args.clone());
    let bound = bind_pg_params(&eval_params, &sql_query.param_bindings);
    let exec_stmt = prepare_or_panic(client, &exec_name, &sql_query.sql);
    let raw_stmt = prepare_or_panic(client, &raw_name, case.raw_sql);
    let exec_refs: Vec<&(dyn ToSql + Sync)> = bound.iter().map(PgParam::as_to_sql).collect();

    // Check results once before timing inside rolled-back transactions.
    let exec_n = {
        client.batch_execute("BEGIN").expect("BEGIN failed");
        let n = if case.returns_rows {
            client
                .query(&exec_stmt, &exec_refs)
                .unwrap_or_else(|e| panic!("verify `{exec_name}` failed: {e}"))
                .len() as u64
        } else {
            client
                .execute(&exec_stmt, &exec_refs)
                .unwrap_or_else(|e| panic!("verify `{exec_name}` failed: {e}"))
        };
        client.batch_execute("ROLLBACK").expect("ROLLBACK failed");
        n
    };
    let raw_n = {
        client.batch_execute("BEGIN").expect("BEGIN failed");
        let n = if case.returns_rows {
            client
                .query(&raw_stmt, &case.raw_params)
                .unwrap_or_else(|e| panic!("verify `{raw_name}` failed: {e}"))
                .len() as u64
        } else {
            client
                .execute(&raw_stmt, &case.raw_params)
                .unwrap_or_else(|e| panic!("verify `{raw_name}` failed: {e}"))
        };
        client.batch_execute("ROLLBACK").expect("ROLLBACK failed");
        n
    };
    assert_eq!(
        exec_n, raw_n,
        "`{exec_name}` affected/returned {exec_n} rows but `{raw_name}` got {raw_n}"
    );
    if let Some(expected) = case.expected_count {
        assert_eq!(
            exec_n, expected,
            "`{}` expected {expected} rows, got {exec_n}",
            case.name
        );
    }

    if run_exec {
        if case.returns_rows {
            suite.bench_with(
                &exec_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.query(&exec_stmt, &exec_refs).expect("exec query failed"),
                |c, _rows| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        } else {
            suite.bench_with(
                &exec_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.execute(&exec_stmt, &exec_refs).expect("exec modify failed"),
                |c, _n| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        }
        if case.vacuum_after {
            client
                .batch_execute("VACUUM ANALYZE orders")
                .expect("VACUUM ANALYZE orders failed");
        }
    }

    if run_raw {
        if case.returns_rows {
            suite.bench_with(
                &raw_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.query(&raw_stmt, &case.raw_params).expect("raw query failed"),
                |c, _rows| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        } else {
            suite.bench_with(
                &raw_name,
                &note,
                client,
                |c| c.batch_execute("BEGIN").expect("BEGIN failed"),
                |c, ()| c.execute(&raw_stmt, &case.raw_params).expect("raw modify failed"),
                |c, _n| c.batch_execute("ROLLBACK").expect("ROLLBACK failed"),
            );
        }
        if case.vacuum_after {
            client
                .batch_execute("VACUUM ANALYZE orders")
                .expect("VACUUM ANALYZE orders failed");
        }
    }
}

fn connect_and_seed() -> (Client, String) {
    let url = std::env::var("BENCH_PG_URL")
        .expect("BENCH_PG_URL must be set (run via benchmarks/record.sh or benchmarks/with_pg.sh)");
    let mut client = Client::connect(&url, NoTls)
        .unwrap_or_else(|e| panic!("failed to connect to PostgreSQL at `{url}`: {e}"));
    let version: String = client
        .query_one("SHOW server_version", &[])
        .expect("SHOW server_version failed")
        .get(0);

    client
        .batch_execute(DDL)
        .expect("failed to create benchmark tables");
    client
        .batch_execute(SEED_SQL)
        .expect("failed to seed benchmark dataset");

    let customers: i64 = client
        .query_one("SELECT COUNT(*) FROM customers", &[])
        .expect("count customers failed")
        .get(0);
    let orders: i64 = client
        .query_one("SELECT COUNT(*) FROM orders", &[])
        .expect("count orders failed")
        .get(0);
    assert_eq!(customers, CUSTOMER_COUNT, "unexpected customers row count");
    assert_eq!(orders, ORDER_COUNT, "unexpected orders row count");

    let pg_note = format!("pg {version}");
    (client, pg_note)
}

fn main() {
    let mut suite = harness::Suite::from_args("sql-pg");

    let catalog = PgDialect
        .load_schema_ddl(DDL)
        .expect("failed to load DDL into PgDialect catalog");
    let compiled = compile(RPCQL_SOURCE, &catalog, &PgDialect).unwrap_or_else(|errs| {
        panic!(
            "failed to compile benchmark rpcql module:\n{}",
            errs.iter()
                .map(|e| e.format(RPCQL_SOURCE))
                .collect::<Vec<_>>()
                .join("\n")
        )
    });
    let module = &compiled.module;

    // Deterministic inputs shared across lower/, exec/, and raw/.
    let point_id: i64 = 42_424;
    let status_paid = "paid";
    let status_open = "open";
    let status_shipped = "shipped";
    let status_cancelled = "cancelled";
    let min_total: i64 = 5_000;
    let in_ids: Vec<i64> = (0..100).map(|i| 1 + i * 997).collect();
    let in_ids_val = Value::List(in_ids.iter().copied().map(scalar_int).collect());
    let insert_id: i64 = 200_001;
    let insert_ret_id: i64 = 200_002;
    let customer_id: i64 = 42;
    let insert_total: i64 = 1_234;
    let insert_ret_total: i64 = 2_345;
    let region_r3 = "r3";

    // Lowering benchmarks (no database required).
    let lower_queries: &[(&str, Vec<Value<PgScalar>>, usize, &str)] = &[
        ("point_lookup", vec![scalar_int(point_id)], 1, ""),
        (
            "filter_sort_limit",
            vec![scalar_text(status_paid), scalar_int(min_total)],
            2,
            "",
        ),
        ("in_list_100", vec![in_ids_val.clone()], 1, "100 ids"),
        ("join_group", vec![], 0, ""),
        ("window_top3", vec![], 0, ""),
        ("filter_join", vec![scalar_text(status_open)], 1, ""),
        ("exclude_join", vec![scalar_text(status_open)], 1, ""),
        ("lock_for_update", vec![scalar_int(customer_id)], 1, "pg-only"),
    ];
    for (name, args, expected_params, notes) in lower_queries {
        let bench_name = format!("lower/{name}");
        if !suite.enabled(&bench_name) {
            continue;
        }
        let (sql_q, _) = lower_query_once(module, name, args.clone());
        assert!(!sql_q.sql.is_empty(), "empty SQL for `{bench_name}`");
        assert_eq!(
            sql_q.param_bindings.len(),
            *expected_params,
            "unexpected param count for `{bench_name}`: {}",
            sql_q.sql
        );
        suite.bench(&bench_name, notes, || {
            lower_query_once(module, name, args.clone())
        });
    }

    let lower_mods: &[(&str, Vec<Value<PgScalar>>, usize, &str)] = &[
        (
            "insert_one",
            vec![
                scalar_int(insert_id),
                scalar_int(customer_id),
                scalar_text(status_open),
                scalar_int(insert_total),
            ],
            4,
            "",
        ),
        (
            "update_by_id",
            vec![scalar_int(point_id), scalar_text(status_shipped)],
            2,
            "",
        ),
        (
            "update_from_join",
            vec![scalar_text(region_r3), scalar_text(status_cancelled)],
            2,
            "",
        ),
        (
            "delete_by_customer",
            vec![scalar_int(customer_id)],
            1,
            "",
        ),
        (
            "insert_returning",
            vec![
                scalar_int(insert_ret_id),
                scalar_int(customer_id),
                scalar_text(status_open),
                scalar_int(insert_ret_total),
            ],
            4,
            "pg-only",
        ),
        (
            "update_returning",
            vec![scalar_int(point_id), scalar_text(status_shipped)],
            2,
            "pg-only",
        ),
    ];
    for (name, args, expected_params, notes) in lower_mods {
        let bench_name = format!("lower/{name}");
        if !suite.enabled(&bench_name) {
            continue;
        }
        let (sql_q, _) = lower_mod_once(module, name, args.clone());
        assert!(!sql_q.sql.is_empty(), "empty SQL for `{bench_name}`");
        assert_eq!(
            sql_q.param_bindings.len(),
            *expected_params,
            "unexpected param count for `{bench_name}`: {}",
            sql_q.sql
        );
        suite.bench(&bench_name, notes, || {
            lower_mod_once(module, name, args.clone())
        });
    }

    let needs_db = CASE_NAMES
        .iter()
        .any(|c| suite.enabled(&format!("exec/{c}")) || suite.enabled(&format!("raw/{c}")));
    if !needs_db {
        return;
    }

    let (mut client, pg_note) = connect_and_seed();

    // Read execution benchmarks (exec/ and raw/).
    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "point_lookup",
            rpcql_args: vec![scalar_int(point_id)],
            raw_sql: "SELECT id, customer_id, status, total FROM orders WHERE id = $1 LIMIT 1",
            raw_params: vec![&point_id],
            expected_rows: Some(1),
            in_tx: false,
            notes: "1 row",
        },
    );

    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "filter_sort_limit",
            rpcql_args: vec![scalar_text(status_paid), scalar_int(min_total)],
            raw_sql: "SELECT id, customer_id, status, total FROM orders WHERE status = $1 AND total >= $2 ORDER BY total DESC, id ASC LIMIT 50",
            raw_params: vec![&status_paid, &min_total],
            expected_rows: Some(50),
            in_tx: false,
            notes: "50 rows",
        },
    );

    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "in_list_100",
            rpcql_args: vec![in_ids_val],
            raw_sql: "SELECT id, customer_id, status, total FROM orders WHERE id = ANY($1)",
            raw_params: vec![&in_ids],
            expected_rows: Some(100),
            in_tx: false,
            notes: "100 ids",
        },
    );

    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "join_group",
            rpcql_args: vec![],
            raw_sql: "SELECT c.region, COUNT(*) AS order_count, SUM(o.total) AS total_sum FROM orders o INNER JOIN customers c ON o.customer_id = c.id GROUP BY c.region",
            raw_params: vec![],
            expected_rows: Some(9),
            in_tx: false,
            notes: "9 groups",
        },
    );

    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "window_top3",
            rpcql_args: vec![],
            raw_sql: "SELECT id, customer_id, total, rn FROM (SELECT id, customer_id, total, ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY total DESC, id ASC) AS rn FROM orders) AS ranked WHERE rn <= 3",
            raw_params: vec![],
            expected_rows: Some(30_000),
            in_tx: false,
            notes: "30000 rows",
        },
    );

    let filter_join_n = bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "filter_join",
            rpcql_args: vec![scalar_text(status_open)],
            raw_sql: "SELECT c.id, c.name, c.region FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND o.status = $1)",
            raw_params: vec![&status_open],
            expected_rows: None,
            in_tx: false,
            notes: "",
        },
    );

    let exclude_join_n = bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "exclude_join",
            rpcql_args: vec![scalar_text(status_open)],
            raw_sql: "SELECT c.id, c.name, c.region FROM customers c WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer_id = c.id AND o.status = $1)",
            raw_params: vec![&status_open],
            expected_rows: None,
            in_tx: false,
            notes: "",
        },
    );

    if let (Some(fj), Some(ej)) = (filter_join_n, exclude_join_n) {
        assert_eq!(
            (fj + ej) as i64,
            CUSTOMER_COUNT,
            "filter_join ({fj}) + exclude_join ({ej}) must equal {CUSTOMER_COUNT}"
        );
    }

    // PG-only read case with row locking inside a rolled-back transaction.
    bench_read_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &ReadCase {
            name: "lock_for_update",
            rpcql_args: vec![scalar_int(customer_id)],
            raw_sql: "SELECT id, status FROM orders WHERE customer_id = $1 ORDER BY id ASC LIMIT 5 FOR UPDATE SKIP LOCKED",
            raw_params: vec![&customer_id],
            expected_rows: Some(5),
            in_tx: true,
            notes: "pg-only; 5 rows",
        },
    );

    // Write execution benchmarks (each iteration runs in BEGIN .. ROLLBACK).
    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "insert_one",
            rpcql_args: vec![
                scalar_int(insert_id),
                scalar_int(customer_id),
                scalar_text(status_open),
                scalar_int(insert_total),
            ],
            raw_sql: "INSERT INTO orders (id, customer_id, status, total) VALUES ($1, $2, $3, $4)",
            raw_params: vec![&insert_id, &customer_id, &status_open, &insert_total],
            expected_count: Some(1),
            returns_rows: false,
            vacuum_after: false,
            notes: "1 row",
        },
    );

    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "update_by_id",
            rpcql_args: vec![scalar_int(point_id), scalar_text(status_shipped)],
            raw_sql: "UPDATE orders SET status = $2 WHERE id = $1",
            raw_params: vec![&point_id, &status_shipped],
            expected_count: Some(1),
            returns_rows: false,
            vacuum_after: false,
            notes: "1 row",
        },
    );

    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "update_from_join",
            rpcql_args: vec![scalar_text(region_r3), scalar_text(status_cancelled)],
            raw_sql: "UPDATE orders o SET status = $2 FROM customers c WHERE o.customer_id = c.id AND c.region = $1",
            raw_params: vec![&region_r3, &status_cancelled],
            expected_count: None,
            returns_rows: false,
            vacuum_after: true,
            notes: "region r3",
        },
    );

    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "delete_by_customer",
            rpcql_args: vec![scalar_int(customer_id)],
            raw_sql: "DELETE FROM orders WHERE customer_id = $1",
            raw_params: vec![&customer_id],
            expected_count: Some(10),
            returns_rows: false,
            vacuum_after: false,
            notes: "10 rows",
        },
    );

    // PG-only write cases with RETURNING.
    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "insert_returning",
            rpcql_args: vec![
                scalar_int(insert_ret_id),
                scalar_int(customer_id),
                scalar_text(status_open),
                scalar_int(insert_ret_total),
            ],
            raw_sql: "INSERT INTO orders (id, customer_id, status, total) VALUES ($1, $2, $3, $4) RETURNING id, status, total",
            raw_params: vec![&insert_ret_id, &customer_id, &status_open, &insert_ret_total],
            expected_count: Some(1),
            returns_rows: true,
            vacuum_after: false,
            notes: "pg-only; 1 row",
        },
    );

    bench_write_pair(
        &mut suite,
        &mut client,
        module,
        &pg_note,
        &WriteCase {
            name: "update_returning",
            rpcql_args: vec![scalar_int(point_id), scalar_text(status_shipped)],
            raw_sql: "UPDATE orders SET status = $2 WHERE id = $1 RETURNING id, status",
            raw_params: vec![&point_id, &status_shipped],
            expected_count: Some(1),
            returns_rows: true,
            vacuum_after: false,
            notes: "pg-only; 1 row",
        },
    );
}

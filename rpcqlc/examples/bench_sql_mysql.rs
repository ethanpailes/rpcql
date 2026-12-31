//! Lowered SQL benchmarks on live MariaDB covering `mariadb` and `mysql` dialects.
//!
//! Run via:
//!   benchmarks/record.sh --suite sql-mysql --quick
//!   benchmarks/with_mariadb.sh cargo run --offline --release -p rpcqlc --example bench_sql_mysql -- --quick

#[path = "../../benchmarks/harness.rs"]
mod harness;

use mysql::prelude::*;
use mysql::{Conn, Opts, Params, Row, Statement};
use rpcql_core::{CompiledModule, Dialect};
use rpcql_interp::Value;
use rpcql_mysql::{MariadbDialect, MysqlDialect, MysqlPlanner, MysqlScalar, PlannedSql};

const CUSTOMER_COUNT: i64 = 10_000;
const ORDER_COUNT: i64 = 100_000;
const INSERT_BATCH: i64 = 1_000;

const SCHEMA_DDL: &str = r#"
CREATE TABLE customers (
    id BIGINT PRIMARY KEY,
    name VARCHAR(64) NOT NULL,
    region VARCHAR(16)
);
CREATE TABLE orders (
    id BIGINT PRIMARY KEY,
    customer_id BIGINT NOT NULL,
    status VARCHAR(16) NOT NULL,
    total BIGINT NOT NULL
);
CREATE INDEX idx_orders_customer_id ON orders (customer_id);
"#;

const RPCQL_SRC: &str = r#"
import schema::customers;
import schema::orders;

query point_lookup(order_id: int) {
    orders
        .filter(\o -> o.id == order_id)
        .map(\o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
        })
}

query filter_sort_limit(status: text, min_total: int, lim: int) {
    orders
        .filter(\o -> o.status == status && o.total >= min_total)
        .sort(:total desc, :id asc)
        .limit(lim)
        .map(\o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
        })
}

query in_list_100(ids: List<int>) {
    orders
        .filter(\o -> o.id in ids)
        .map(\o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
        })
}

query join_group() {
    orders
        .inner_join(
            customers,
            \(o, c) -> o.customer_id == c.id,
            \(o, c) -> { region: c.region, total: o.total },
        )
        .group_by(:region, \r -> {
            region: r.region,
            order_count: count(),
            total_sum: sum(r.total),
        })
}

query window_top3() {
    orders
        .window(partition(:customer_id), sort(:total desc, :id asc), \o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
            rn: row_number(),
        })
        .filter(\o -> o.rn <= 3)
        .map(\o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
        })
}

query filter_join(status: text) {
    customers
        .filter_join(
            orders.filter(\o -> o.status == status),
            \(c, o) -> c.id == o.customer_id,
        )
        .map(\c -> {
            id: c.id,
            name: c.name,
            region: c.region,
        })
}

query exclude_join(status: text) {
    customers
        .exclude_join(
            orders.filter(\o -> o.status == status),
            \(c, o) -> c.id == o.customer_id,
        )
        .map(\c -> {
            id: c.id,
            name: c.name,
            region: c.region,
        })
}

modify insert_one(id: int, customer_id: int, status: text, total: int) {
    orders.insert({
        id: id,
        customer_id: customer_id,
        status: status,
        total: total,
    })
}

modify update_by_id(id: int, new_status: text) {
    orders
        .filter(\o -> o.id == id)
        .update(\o -> o { status: new_status })
}

modify update_from_join(target_region: text, new_status: text) {
    orders.update_from_join(
        customers.filter(\c -> c.region == target_region),
        \(o, c) -> o.customer_id == c.id,
        \(o, _c) -> o { status: new_status },
    )
}

modify delete_by_customer(customer_id: int) {
    orders
        .filter(\o -> o.customer_id == customer_id)
        .delete()
}

query lock_for_share(order_id: int) {
    orders
        .filter(\o -> o.id == order_id)
        .map(\o -> {
            id: o.id,
            customer_id: o.customer_id,
            status: o.status,
            total: o.total,
        })
        .lock_for_share()
}

modify self_ref_delete(customer_id: int, min_total: int) {
    orders
        .filter(\o -> o.customer_id == customer_id)
        .filter_join(
            orders.filter(\o -> o.customer_id == customer_id && o.total >= min_total),
            \(a, b) -> a.id == b.id,
        )
        .delete()
}
"#;

const RAW_POINT_LOOKUP: &str =
    "SELECT `id`, `customer_id`, `status`, `total` FROM `orders` WHERE `id` = ?";

const RAW_FILTER_SORT_LIMIT: &str = "\
SELECT `id`, `customer_id`, `status`, `total` \
FROM `orders` \
WHERE `status` = ? AND `total` >= ? \
ORDER BY `total` DESC, `id` ASC \
LIMIT 50";

const RAW_JOIN_GROUP: &str = "\
SELECT `c`.`region`, COUNT(*) AS `order_count`, SUM(`o`.`total`) AS `total_sum` \
FROM `orders` AS `o` \
INNER JOIN `customers` AS `c` ON `o`.`customer_id` = `c`.`id` \
GROUP BY `c`.`region`";

const RAW_WINDOW_TOP3: &str = "\
SELECT `t`.`id`, `t`.`customer_id`, `t`.`status`, `t`.`total` \
FROM (\
    SELECT `id`, `customer_id`, `status`, `total`, \
           ROW_NUMBER() OVER (PARTITION BY `customer_id` ORDER BY `total` DESC, `id` ASC) AS `rn` \
    FROM `orders`\
) AS `t` \
WHERE `t`.`rn` <= 3";

const RAW_FILTER_JOIN: &str = "\
SELECT `c`.`id`, `c`.`name`, `c`.`region` \
FROM `customers` AS `c` \
WHERE EXISTS (SELECT 1 FROM `orders` AS `o` WHERE `o`.`customer_id` = `c`.`id` AND `o`.`status` = ?)";

const RAW_EXCLUDE_JOIN: &str = "\
SELECT `c`.`id`, `c`.`name`, `c`.`region` \
FROM `customers` AS `c` \
WHERE NOT EXISTS (SELECT 1 FROM `orders` AS `o` WHERE `o`.`customer_id` = `c`.`id` AND `o`.`status` = ?)";

const RAW_INSERT_ONE: &str =
    "INSERT INTO `orders` (`id`, `customer_id`, `status`, `total`) VALUES (?, ?, ?, ?)";

const RAW_UPDATE_BY_ID: &str = "UPDATE `orders` SET `status` = ? WHERE `id` = ?";

const RAW_UPDATE_FROM_JOIN: &str = "\
UPDATE `orders` AS `o` \
INNER JOIN `customers` AS `c` ON `o`.`customer_id` = `c`.`id` \
SET `o`.`status` = ? \
WHERE `c`.`region` = ?";

const RAW_DELETE_BY_CUSTOMER: &str = "DELETE FROM `orders` WHERE `customer_id` = ?";

const RAW_LOCK_FOR_SHARE: &str = "\
SELECT `id`, `customer_id`, `status`, `total` \
FROM `orders` \
WHERE `id` = ? \
LOCK IN SHARE MODE";

const RAW_SELF_REF_DELETE: &str = "\
DELETE FROM `orders` \
WHERE `customer_id` = ? \
AND EXISTS (\
    SELECT 1 FROM `orders` AS `o2` \
    WHERE `o2`.`customer_id` = ? AND `o2`.`total` >= ? AND `orders`.`id` = `o2`.`id`\
)";

fn raw_in_list_100_sql() -> String {
    let placeholders = vec!["?"; 100].join(", ");
    format!(
        "SELECT `id`, `customer_id`, `status`, `total` FROM `orders` WHERE `id` IN ({placeholders})"
    )
}

fn compile_module<D: Dialect>(dialect: &D) -> CompiledModule {
    let catalog = dialect
        .load_schema_ddl(SCHEMA_DDL)
        .expect("failed to parse benchmark schema DDL");
    match rpcql_compiler::compile(RPCQL_SRC, &catalog, dialect) {
        Ok(out) => out.module,
        Err(diags) => {
            for d in &diags {
                eprintln!("compile error ({}): {}", dialect.name(), d.message);
            }
            panic!("failed to compile benchmark rpcql for {}", dialect.name());
        }
    }
}

fn scalar_to_mysql(s: &MysqlScalar) -> mysql::Value {
    match s {
        MysqlScalar::Bool(b) => mysql::Value::Int(i64::from(*b)),
        MysqlScalar::Int(i) => mysql::Value::Int(*i),
        MysqlScalar::Float8(f) => mysql::Value::Double(*f),
        MysqlScalar::Blob(b) => mysql::Value::Bytes(b.clone()),
        MysqlScalar::Numeric(t)
        | MysqlScalar::Text(t)
        | MysqlScalar::Datetime(t)
        | MysqlScalar::Timestamp(t)
        | MysqlScalar::Date(t)
        | MysqlScalar::Time(t)
        | MysqlScalar::Json(t) => mysql::Value::Bytes(t.as_bytes().to_vec()),
    }
}

fn planned_params(planned: &PlannedSql) -> Vec<mysql::Value> {
    planned
        .params
        .iter()
        .map(|p| match p {
            Some(s) => scalar_to_mysql(s),
            None => mysql::Value::NULL,
        })
        .collect()
}

fn v_int(i: i64) -> Value<MysqlScalar> {
    Value::Scalar(MysqlScalar::Int(i))
}

fn v_text(s: &str) -> Value<MysqlScalar> {
    Value::Scalar(MysqlScalar::Text(s.to_string()))
}

fn m_int(i: i64) -> mysql::Value {
    mysql::Value::Int(i)
}

fn m_text(s: &str) -> mysql::Value {
    mysql::Value::Bytes(s.as_bytes().to_vec())
}

fn seed_database(conn: &mut Conn) {
    conn.query_drop("SET SESSION sql_mode = 'STRICT_TRANS_TABLES,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION'")
        .expect("failed to set sql_mode");
    conn.query_drop("DROP TABLE IF EXISTS orders").unwrap();
    conn.query_drop("DROP TABLE IF EXISTS customers").unwrap();
    for stmt in SCHEMA_DDL.split(';') {
        let trimmed = stmt.trim();
        if !trimmed.is_empty() {
            conn.query_drop(trimmed)
                .unwrap_or_else(|e| panic!("DDL failed:\n{trimmed}\n{e}"));
        }
    }

    conn.query_drop("START TRANSACTION").unwrap();

    // Seed customers: id 1..=10_000, name = 'customer ' + id,
    // region = null if id % 10 == 0 else 'r' + (id % 8).
    let mut start = 1;
    while start <= CUSTOMER_COUNT {
        let end = (start + INSERT_BATCH - 1).min(CUSTOMER_COUNT);
        let mut sql = String::with_capacity(64 + ((end - start + 1) as usize) * 32);
        sql.push_str("INSERT INTO customers (id, name, region) VALUES ");
        for id in start..=end {
            if id > start {
                sql.push(',');
            }
            if id % 10 == 0 {
                sql.push_str(&format!("({id},'customer {id}',NULL)"));
            } else {
                let r = id % 8;
                sql.push_str(&format!("({id},'customer {id}','r{r}')"));
            }
        }
        conn.query_drop(&sql).expect("failed to seed customers");
        start = end + 1;
    }

    // Seed orders: id 1..=100_000, customer_id = (id * 31) % 10000 + 1,
    // status = open/paid/shipped/cancelled for id % 13 = 0, 1..=6, 7..=10, 11..=12,
    // total = (id * 7919) % 10007.
    let mut start = 1;
    while start <= ORDER_COUNT {
        let end = (start + INSERT_BATCH - 1).min(ORDER_COUNT);
        let mut sql = String::with_capacity(64 + ((end - start + 1) as usize) * 36);
        sql.push_str("INSERT INTO orders (id, customer_id, status, total) VALUES ");
        for id in start..=end {
            if id > start {
                sql.push(',');
            }
            let customer_id = (id * 31) % CUSTOMER_COUNT + 1;
            let status = match id % 13 {
                0 => "open",
                1..=6 => "paid",
                7..=10 => "shipped",
                _ => "cancelled",
            };
            let total = (id * 7919) % 10_007;
            sql.push_str(&format!("({id},{customer_id},'{status}',{total})"));
        }
        conn.query_drop(&sql).expect("failed to seed orders");
        start = end + 1;
    }

    conn.query_drop("COMMIT").unwrap();
    conn.query_drop("ANALYZE TABLE customers, orders")
        .expect("ANALYZE TABLE failed");
}

struct QueryCase {
    name: &'static str,
    rpcql_args: Vec<Value<MysqlScalar>>,
    raw_sql: String,
    raw_params: Vec<mysql::Value>,
    verify_rows: Box<dyn Fn(&[Row])>,
}

struct ModCase {
    name: &'static str,
    rpcql_args: Vec<Value<MysqlScalar>>,
    raw_sql: String,
    raw_params: Vec<mysql::Value>,
    expected_affected: u64,
}

fn verify_row_count(rows: &[Row], expected: usize, label: &str) {
    assert_eq!(
        rows.len(),
        expected,
        "{label}: expected {expected} rows, got {}",
        rows.len()
    );
}

fn exec_query_all(conn: &mut Conn, stmt: &Statement, params: &[mysql::Value]) -> Vec<Row> {
    conn.exec(stmt, Params::Positional(params.to_vec()))
        .expect("query execution failed")
}

fn exec_mod_count(conn: &mut Conn, stmt: &Statement, params: &[mysql::Value]) -> u64 {
    conn.exec_drop(stmt, Params::Positional(params.to_vec()))
        .expect("modify execution failed");
    conn.affected_rows()
}

fn bench_query_lower(
    suite: &mut harness::Suite,
    planner: &MysqlPlanner,
    module: &CompiledModule,
    group: &str,
    name: &str,
    args: &[Value<MysqlScalar>],
    notes: &str,
) -> PlannedSql {
    let planned = planner
        .plan_query(module, name, args.to_vec())
        .unwrap_or_else(|e| panic!("plan_query({name}) failed: {e}"));
    assert!(!planned.sql.is_empty(), "empty SQL for {name}");
    let full = format!("{group}/{name}");
    suite.bench(&full, notes, || {
        planner
            .plan_query(module, name, args.to_vec())
            .expect("plan_query failed")
    });
    planned
}

fn bench_mod_lower(
    suite: &mut harness::Suite,
    planner: &MysqlPlanner,
    module: &CompiledModule,
    group: &str,
    name: &str,
    args: &[Value<MysqlScalar>],
    notes: &str,
) -> PlannedSql {
    let planned = planner
        .plan_mod(module, name, args.to_vec())
        .unwrap_or_else(|e| panic!("plan_mod({name}) failed: {e}"))
        .unwrap_or_else(|| panic!("plan_mod({name}) unexpectedly returned noop"));
    assert!(!planned.sql.is_empty(), "empty SQL for {name}");
    let full = format!("{group}/{name}");
    suite.bench(&full, notes, || {
        planner
            .plan_mod(module, name, args.to_vec())
            .expect("plan_mod failed")
            .expect("plan_mod returned noop")
    });
    planned
}

fn bench_query_exec(
    suite: &mut harness::Suite,
    conn: &mut Conn,
    full_name: &str,
    sql: &str,
    params: &[mysql::Value],
    notes: &str,
    verify: &dyn Fn(&[Row]),
) {
    if !suite.enabled(full_name) {
        return;
    }
    let stmt = conn
        .prep(sql)
        .unwrap_or_else(|e| panic!("prepare failed for {full_name}:\n{sql}\n{e}"));
    let check_rows = exec_query_all(conn, &stmt, params);
    verify(&check_rows);
    let mut ctx = (conn, stmt);
    suite.bench_with(
        full_name,
        notes,
        &mut ctx,
        |_| {},
        |(conn, stmt), ()| exec_query_all(conn, stmt, params),
        |_, rows| drop(rows),
    );
}

fn bench_query_exec_in_tx(
    suite: &mut harness::Suite,
    conn: &mut Conn,
    full_name: &str,
    sql: &str,
    params: &[mysql::Value],
    notes: &str,
    verify: fn(&[Row]),
) {
    if !suite.enabled(full_name) {
        return;
    }
    let stmt = conn
        .prep(sql)
        .unwrap_or_else(|e| panic!("prepare failed for {full_name}:\n{sql}\n{e}"));
    conn.query_drop("START TRANSACTION").unwrap();
    let check_rows = exec_query_all(conn, &stmt, params);
    verify(&check_rows);
    conn.query_drop("ROLLBACK").unwrap();
    let mut ctx = (conn, stmt);
    suite.bench_with(
        full_name,
        notes,
        &mut ctx,
        |(conn, _)| conn.query_drop("START TRANSACTION").unwrap(),
        |(conn, stmt), ()| exec_query_all(conn, stmt, params),
        |(conn, _), rows| {
            drop(rows);
            conn.query_drop("ROLLBACK").unwrap();
        },
    );
}

fn bench_mod_exec(
    suite: &mut harness::Suite,
    conn: &mut Conn,
    full_name: &str,
    sql: &str,
    params: &[mysql::Value],
    notes: &str,
    expected_affected: u64,
) {
    if !suite.enabled(full_name) {
        return;
    }
    let stmt = conn
        .prep(sql)
        .unwrap_or_else(|e| panic!("prepare failed for {full_name}:\n{sql}\n{e}"));
    conn.query_drop("START TRANSACTION").unwrap();
    let affected = exec_mod_count(conn, &stmt, params);
    conn.query_drop("ROLLBACK").unwrap();
    assert_eq!(
        affected, expected_affected,
        "{full_name}: expected {expected_affected} affected rows, got {affected}\nSQL: {sql}"
    );
    let mut ctx = (conn, stmt);
    suite.bench_with(
        full_name,
        notes,
        &mut ctx,
        |(conn, _)| conn.query_drop("START TRANSACTION").unwrap(),
        |(conn, stmt), ()| exec_mod_count(conn, stmt, params),
        |(conn, _), _| conn.query_drop("ROLLBACK").unwrap(),
    );
}

fn expected_open_customers() -> usize {
    let mut has_open = vec![false; CUSTOMER_COUNT as usize];
    for id in 1..=ORDER_COUNT {
        if id % 13 == 0 {
            let cid = ((id * 31) % CUSTOMER_COUNT) as usize;
            has_open[cid] = true;
        }
    }
    has_open.into_iter().filter(|&b| b).count()
}

fn expected_self_ref_delete_count(customer_id: i64, min_total: i64) -> u64 {
    let mut count = 0u64;
    for id in 1..=ORDER_COUNT {
        let cid = (id * 31) % CUSTOMER_COUNT + 1;
        let total = (id * 7919) % 10_007;
        if cid == customer_id && total >= min_total {
            count += 1;
        }
    }
    count
}

fn main() {
    let mut suite = harness::Suite::from_args("sql-mysql");
    let planner = MysqlPlanner::new();
    let maria_mod = compile_module(&MariadbDialect);
    let mysql_mod = compile_module(&MysqlDialect);

    let in_ids_rpcql: Vec<Value<MysqlScalar>> = (1..=100).map(|i| v_int(i * 997)).collect();
    let in_ids_mysql: Vec<mysql::Value> = (1..=100).map(|i| m_int(i * 997)).collect();

    let open_customers = expected_open_customers();
    let non_open_customers = (CUSTOMER_COUNT as usize) - open_customers;
    let self_ref_cid = 42;
    let self_ref_min_total = 5_000;
    let self_ref_expected = expected_self_ref_delete_count(self_ref_cid, self_ref_min_total);

    let query_cases = vec![
        QueryCase {
            name: "point_lookup",
            rpcql_args: vec![v_int(42_424)],
            raw_sql: RAW_POINT_LOOKUP.to_string(),
            raw_params: vec![m_int(42_424)],
            verify_rows: Box::new(|rows| {
                verify_row_count(rows, 1, "point_lookup");
                let id: i64 = rows[0].get("id").unwrap();
                assert_eq!(id, 42_424);
            }),
        },
        QueryCase {
            name: "filter_sort_limit",
            rpcql_args: vec![v_text("paid"), v_int(5_000), v_int(50)],
            raw_sql: RAW_FILTER_SORT_LIMIT.to_string(),
            raw_params: vec![m_text("paid"), m_int(5_000)],
            verify_rows: Box::new(|rows| {
                verify_row_count(rows, 50, "filter_sort_limit");
                let mut prev = (i64::MAX, i64::MIN);
                for row in rows {
                    let id: i64 = row.get("id").unwrap();
                    let status: String = row.get("status").unwrap();
                    let total: i64 = row.get("total").unwrap();
                    assert_eq!(status, "paid");
                    assert!(total >= 5_000);
                    assert!(
                        total < prev.0 || (total == prev.0 && id > prev.1),
                        "unsorted row ({total}, {id}) after {prev:?}"
                    );
                    prev = (total, id);
                }
            }),
        },
        QueryCase {
            name: "in_list_100",
            rpcql_args: vec![Value::List(in_ids_rpcql)],
            raw_sql: raw_in_list_100_sql(),
            raw_params: in_ids_mysql,
            verify_rows: Box::new(|rows| verify_row_count(rows, 100, "in_list_100")),
        },
        QueryCase {
            name: "join_group",
            rpcql_args: vec![],
            raw_sql: RAW_JOIN_GROUP.to_string(),
            raw_params: vec![],
            verify_rows: Box::new(|rows| {
                // NULL region + r0..r7 = 9 groups, summing to all 100,000 orders.
                verify_row_count(rows, 9, "join_group");
                let total_orders: i64 = rows
                    .iter()
                    .map(|r| r.get::<i64, _>("order_count").unwrap())
                    .sum();
                assert_eq!(total_orders, ORDER_COUNT);
            }),
        },
        QueryCase {
            name: "window_top3",
            rpcql_args: vec![],
            raw_sql: RAW_WINDOW_TOP3.to_string(),
            raw_params: vec![],
            verify_rows: Box::new(|rows| {
                // 10,000 customers * 10 orders each -> top 3 per customer = 30,000 rows.
                verify_row_count(rows, (CUSTOMER_COUNT * 3) as usize, "window_top3");
            }),
        },
        QueryCase {
            name: "filter_join",
            rpcql_args: vec![v_text("open")],
            raw_sql: RAW_FILTER_JOIN.to_string(),
            raw_params: vec![m_text("open")],
            verify_rows: Box::new(move |rows| {
                verify_row_count(rows, open_customers, "filter_join");
            }),
        },
        QueryCase {
            name: "exclude_join",
            rpcql_args: vec![v_text("open")],
            raw_sql: RAW_EXCLUDE_JOIN.to_string(),
            raw_params: vec![m_text("open")],
            verify_rows: Box::new(move |rows| {
                verify_row_count(rows, non_open_customers, "exclude_join");
            }),
        },
    ];

    let mod_cases = vec![
        ModCase {
            name: "insert_one",
            rpcql_args: vec![v_int(ORDER_COUNT + 1), v_int(1), v_text("open"), v_int(420)],
            raw_sql: RAW_INSERT_ONE.to_string(),
            raw_params: vec![m_int(ORDER_COUNT + 1), m_int(1), m_text("open"), m_int(420)],
            expected_affected: 1,
        },
        ModCase {
            name: "update_by_id",
            // Order 50,000 has 50000 % 13 == 1 ("paid"), so updating to "shipped" modifies 1 row.
            rpcql_args: vec![v_int(50_000), v_text("shipped")],
            raw_sql: RAW_UPDATE_BY_ID.to_string(),
            raw_params: vec![m_text("shipped"), m_int(50_000)],
            expected_affected: 1,
        },
        ModCase {
            name: "update_from_join",
            // Region 'r1' (id % 8 == 1, always odd) has 1,250 customers * 10 orders = 12,500 rows.
            rpcql_args: vec![v_text("r1"), v_text("archived")],
            raw_sql: RAW_UPDATE_FROM_JOIN.to_string(),
            raw_params: vec![m_text("archived"), m_text("r1")],
            expected_affected: 12_500,
        },
        ModCase {
            name: "delete_by_customer",
            // gcd(31, 10000) == 1, so every customer has exactly 10 orders.
            rpcql_args: vec![v_int(42)],
            raw_sql: RAW_DELETE_BY_CUSTOMER.to_string(),
            raw_params: vec![m_int(42)],
            expected_affected: 10,
        },
    ];

    // Extra dialect-differentiating cases.
    let lock_args = vec![v_int(42_424)];
    let self_ref_args = vec![v_int(self_ref_cid), v_int(self_ref_min_total)];

    // Lowering benchmarks (no database connection required).
    let mut planned_queries = Vec::with_capacity(query_cases.len());
    for case in &query_cases {
        let planned = bench_query_lower(
            &mut suite,
            &planner,
            &maria_mod,
            "lower",
            case.name,
            &case.rpcql_args,
            "dialect=mariadb",
        );
        let mysql_planned = planner
            .plan_query(&mysql_mod, case.name, case.rpcql_args.clone())
            .expect("mysql plan_query failed");
        assert_eq!(
            planned.sql, mysql_planned.sql,
            "unexpected mysql/mariadb SQL divergence for {}",
            case.name
        );
        planned_queries.push(planned);
    }

    let mut planned_mods = Vec::with_capacity(mod_cases.len());
    for case in &mod_cases {
        let planned = bench_mod_lower(
            &mut suite,
            &planner,
            &maria_mod,
            "lower",
            case.name,
            &case.rpcql_args,
            "dialect=mariadb",
        );
        let mysql_planned = planner
            .plan_mod(&mysql_mod, case.name, case.rpcql_args.clone())
            .expect("mysql plan_mod failed")
            .expect("mysql plan_mod returned noop");
        assert_eq!(
            planned.sql, mysql_planned.sql,
            "unexpected mysql/mariadb SQL divergence for {}",
            case.name
        );
        planned_mods.push(planned);
    }

    let lock_notes_maria =
        "dialect=mariadb; FOR SHARE NOWAIT/SKIP LOCKED skipped (unsupported on MariaDB 10.6+)";
    let planned_lock_maria = bench_query_lower(
        &mut suite,
        &planner,
        &maria_mod,
        "lower",
        "lock_for_share",
        &lock_args,
        lock_notes_maria,
    );
    let planned_lock_mysql = bench_query_lower(
        &mut suite,
        &planner,
        &mysql_mod,
        "lower_mysql",
        "lock_for_share",
        &lock_args,
        "dialect=mysql; lower-only (MariaDB uses LOCK IN SHARE MODE; FOR SHARE NOWAIT/SKIP LOCKED skipped)",
    );
    assert_ne!(
        planned_lock_maria.sql, planned_lock_mysql.sql,
        "expected mariadb/mysql SQL divergence for lock_for_share"
    );

    let planned_self_ref_maria = bench_mod_lower(
        &mut suite,
        &planner,
        &maria_mod,
        "lower",
        "self_ref_delete",
        &self_ref_args,
        "dialect=mariadb",
    );
    let planned_self_ref_mysql = bench_mod_lower(
        &mut suite,
        &planner,
        &mysql_mod,
        "lower_mysql",
        "self_ref_delete",
        &self_ref_args,
        "dialect=mysql; NO_MERGE self-ref wrapper",
    );
    assert_ne!(
        planned_self_ref_maria.sql, planned_self_ref_mysql.sql,
        "expected mariadb/mysql SQL divergence for self_ref_delete"
    );

    // Check whether any database execution benchmark is enabled before connecting and seeding.
    let needs_db = query_cases.iter().any(|c| {
        suite.enabled(&format!("exec/{}", c.name)) || suite.enabled(&format!("raw/{}", c.name))
    }) || mod_cases.iter().any(|c| {
        suite.enabled(&format!("exec/{}", c.name)) || suite.enabled(&format!("raw/{}", c.name))
    }) || suite.enabled("exec/lock_for_share")
        || suite.enabled("raw/lock_for_share")
        || suite.enabled("exec/self_ref_delete")
        || suite.enabled("raw/self_ref_delete")
        || suite.enabled("exec_mysql/self_ref_delete");

    if !needs_db {
        return;
    }

    let url = std::env::var("BENCH_MYSQL_URL")
        .expect("BENCH_MYSQL_URL must be set (run via benchmarks/with_mariadb.sh or benchmarks/record.sh)");
    let opts = Opts::from_url(&url).expect("invalid BENCH_MYSQL_URL");
    let mut conn = Conn::new(opts).expect("failed to connect to MariaDB");
    let version: String = conn
        .query_first("SELECT VERSION()")
        .expect("SELECT VERSION() failed")
        .expect("missing server version");

    eprintln!("sql-mysql: connected to MariaDB {version}; seeding {CUSTOMER_COUNT} customers, {ORDER_COUNT} orders...");
    seed_database(&mut conn);
    eprintln!("sql-mysql: seed and ANALYZE complete");

    let maria_exec_notes = format!("dialect=mariadb; server={version}");
    let raw_notes = format!("dialect=raw; server={version}");

    for (case, planned) in query_cases.iter().zip(planned_queries.iter()) {
        let params = planned_params(planned);
        let exec_name = format!("exec/{}", case.name);
        let raw_name = format!("raw/{}", case.name);

        bench_query_exec(
            &mut suite,
            &mut conn,
            &exec_name,
            &planned.sql,
            &params,
            &maria_exec_notes,
            &*case.verify_rows,
        );
        bench_query_exec(
            &mut suite,
            &mut conn,
            &raw_name,
            &case.raw_sql,
            &case.raw_params,
            &raw_notes,
            &*case.verify_rows,
        );
    }

    for (case, planned) in mod_cases.iter().zip(planned_mods.iter()) {
        let params = planned_params(planned);
        bench_mod_exec(
            &mut suite,
            &mut conn,
            &format!("exec/{}", case.name),
            &planned.sql,
            &params,
            &maria_exec_notes,
            case.expected_affected,
        );
        bench_mod_exec(
            &mut suite,
            &mut conn,
            &format!("raw/{}", case.name),
            &case.raw_sql,
            &case.raw_params,
            &raw_notes,
            case.expected_affected,
        );
    }

    let lock_exec_notes = format!(
        "dialect=mariadb; server={version}; FOR SHARE NOWAIT/SKIP LOCKED skipped (unsupported on MariaDB 10.6+)"
    );
    let lock_raw_notes = format!("dialect=raw; server={version}");
    let lock_params = planned_params(&planned_lock_maria);
    bench_query_exec_in_tx(
        &mut suite,
        &mut conn,
        "exec/lock_for_share",
        &planned_lock_maria.sql,
        &lock_params,
        &lock_exec_notes,
        |rows| verify_row_count(rows, 1, "exec/lock_for_share"),
    );
    bench_query_exec_in_tx(
        &mut suite,
        &mut conn,
        "raw/lock_for_share",
        RAW_LOCK_FOR_SHARE,
        &[m_int(42_424)],
        &lock_raw_notes,
        |rows| verify_row_count(rows, 1, "raw/lock_for_share"),
    );

    let self_ref_params_maria = planned_params(&planned_self_ref_maria);
    bench_mod_exec(
        &mut suite,
        &mut conn,
        "exec/self_ref_delete",
        &planned_self_ref_maria.sql,
        &self_ref_params_maria,
        &maria_exec_notes,
        self_ref_expected,
    );
    bench_mod_exec(
        &mut suite,
        &mut conn,
        "raw/self_ref_delete",
        RAW_SELF_REF_DELETE,
        &[m_int(self_ref_cid), m_int(self_ref_cid), m_int(self_ref_min_total)],
        &raw_notes,
        self_ref_expected,
    );

    let self_ref_params_mysql = planned_params(&planned_self_ref_mysql);
    let mysql_exec_notes =
        format!("dialect=mysql; server={version}; NO_MERGE self-ref wrapper");
    bench_mod_exec(
        &mut suite,
        &mut conn,
        "exec_mysql/self_ref_delete",
        &planned_self_ref_mysql.sql,
        &self_ref_params_mysql,
        &mysql_exec_notes,
        self_ref_expected,
    );
}

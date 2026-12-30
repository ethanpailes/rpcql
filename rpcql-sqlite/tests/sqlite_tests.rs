use rpcql_compiler::compile;
use rpcql_core::{Catalog, Dialect, Type};
use rpcql_interp::{EnumPayload, Value};
use rpcql_sqlite::{SqliteDialect, SqliteRow, SqliteRunner, SqliteScalar};
use std::collections::BTreeMap;

const DDL: &str = r#"
CREATE TABLE users (
    user_id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    active BOOLEAN NOT NULL,
    age INTEGER
);

CREATE TABLE orders (
    order_id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    amount INTEGER NOT NULL
);

CREATE TABLE a (
    k INTEGER PRIMARY KEY,
    va TEXT NOT NULL
);

CREATE TABLE b (
    k INTEGER PRIMARY KEY,
    vb TEXT NOT NULL
);
"#;

fn setup_db() -> (rusqlite::Connection, Catalog) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(DDL).unwrap();
    conn.execute_batch(
        r#"
INSERT INTO users (user_id, name, active, age) VALUES
    (1, 'alice', 1, 30),
    (2, 'bob', 1, NULL),
    (3, 'carol', 0, 25);

INSERT INTO orders (order_id, user_id, amount) VALUES
    (10, 1, 100),
    (11, 1, 50),
    (12, 3, 200);

INSERT INTO a (k, va) VALUES (1, 'a1'), (2, 'a2');
INSERT INTO b (k, vb) VALUES (2, 'b2'), (3, 'b3');
"#,
    )
    .unwrap();
    let catalog = SqliteDialect.load_schema_ddl(DDL).unwrap();
    (conn, catalog)
}

fn int(n: i64) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Int(n))
}
fn bool_v(b: bool) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Bool(b))
}
fn text(s: &str) -> Value<SqliteScalar> {
    Value::Scalar(SqliteScalar::Text(s.to_string()))
}

fn run(conn: &rusqlite::Connection, cat: &Catalog, src: &str, query: &str, args: Vec<Value<SqliteScalar>>) -> Vec<SqliteRow> {
    let out = compile(src, cat, &SqliteDialect).unwrap_or_else(|errs| {
        panic!(
            "compile failed:\n{}",
            errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n")
        )
    });
    let runner = SqliteRunner::new(conn);
    runner
        .execute(&out.module, query, args)
        .unwrap_or_else(|e| panic!("execute `{query}` failed: {e}"))
}

#[test]
fn ddl_loader_maps_types_and_pk_non_null() {
    let (_, cat) = setup_db();
    let users = cat.get("users").unwrap();
    assert_eq!(users.columns.get("user_id"), Some(&Type::int()));
    assert_eq!(users.columns.get("name"), Some(&Type::scalar("text")));
    assert_eq!(users.columns.get("active"), Some(&Type::bool()));
    assert_eq!(users.columns.get("age"), Some(&Type::maybe(Type::int())));
}

#[test]
fn worked_example_joins_groupby_sort_and_pagination() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::users;
import schema::orders;

enum SortBy { Name, TotalDesc }

struct Filter {
    only_active: bool,
    min_amount: Maybe<int>,
    sort_by: SortBy,
    limit: Maybe<int>,
    offset: int,
}

query summarize(f: Filter) {
    var u = users;
    if f.only_active {
        u = u.filter(\r -> r.active);
    }
    var o = orders;
    if !is_unknown(f.min_amount) {
        o = o.filter(\r -> r.amount >= f.min_amount);
    }
    let joined = u.left_join(o, \(u, o) -> u.user_id == o.user_id);
    let grouped = joined.group_by((:user_id, :name), \r -> {
        user_id: r.user_id,
        name: r.name,
        order_count: count(r.order_id),
        total_spent: sum(r.amount),
    });
    let sorted = match f.sort_by {
        SortBy::Name => grouped.sort(:name asc),
        SortBy::TotalDesc => grouped.sort(:total_spent desc unknowns_last, :user_id asc),
    };
    var out = sorted.offset(f.offset);
    if let n = f.limit {
        out = out.limit(n);
    }
    out
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let sid = compiled.module.structs[0].id;
    let eid = compiled.module.enums[0].id;
    let filter = Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("only_active".into(), bool_v(true)),
            ("min_amount".into(), Value::Unknown),
            (
                "sort_by".into(),
                Value::Enum {
                    enum_id: eid,
                    variant: "TotalDesc".into(),
                    payload: EnumPayload::Unit,
                },
            ),
            ("limit".into(), Value::Unknown),
            ("offset".into(), int(0)),
        ]),
    };
    let rows = SqliteRunner::new(&conn)
        .execute(&compiled.module, "summarize", vec![filter])
        .unwrap();
    assert_eq!(rows.len(), 2);
    // alice has 150 (2 orders), bob has NULL (0 orders) -> sorted TotalDesc unknowns_last.
    assert_eq!(rows[0]["name"], text("alice"));
    assert_eq!(rows[0]["order_count"], int(2));
    assert_eq!(rows[0]["total_spent"], int(150));
    assert_eq!(rows[1]["name"], text("bob"));
    assert_eq!(rows[1]["order_count"], int(0));
    assert_eq!(rows[1]["total_spent"], Value::Unknown);

    // Test bare offset(1) without limit.
    let filter2 = Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("only_active".into(), bool_v(false)),
            ("min_amount".into(), Value::Unknown),
            (
                "sort_by".into(),
                Value::Enum {
                    enum_id: eid,
                    variant: "Name".into(),
                    payload: EnumPayload::Unit,
                },
            ),
            ("limit".into(), Value::Unknown),
            ("offset".into(), int(1)),
        ]),
    };
    let rows2 = SqliteRunner::new(&conn)
        .execute(&compiled.module, "summarize", vec![filter2])
        .unwrap();
    assert_eq!(rows2.len(), 2);
    assert_eq!(rows2[0]["name"], text("bob"));
    assert_eq!(rows2[1]["name"], text("carol"));
}

#[test]
fn outer_and_right_join_equi_merge() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::a;
import schema::b;

query full() {
    a.outer_join(b, \(x, y) -> x.k == y.k)
        .sort(:k asc)
        .map(\r -> { k: r.k, va: r.va, vb: r.vb })
}

query right_j() {
    a.right_join(b, \(x, y) -> x.k == y.k)
        .sort(:k asc)
        .map(\r -> { k: r.k, va: r.va, vb: r.vb })
}
"#;
    let rows = run(&conn, &cat, src, "full", vec![]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["k"], int(1));
    assert_eq!(rows[0]["va"], text("a1"));
    assert_eq!(rows[0]["vb"], Value::Unknown);
    assert_eq!(rows[1]["k"], int(2));
    assert_eq!(rows[1]["va"], text("a2"));
    assert_eq!(rows[1]["vb"], text("b2"));
    assert_eq!(rows[2]["k"], int(3));
    assert_eq!(rows[2]["va"], Value::Unknown);
    assert_eq!(rows[2]["vb"], text("b3"));

    let rrows = run(&conn, &cat, src, "right_j", vec![]);
    assert_eq!(rrows.len(), 2);
    assert_eq!(rrows[0]["k"], int(2));
    assert_eq!(rrows[1]["k"], int(3));
}

#[test]
fn in_list_empty_and_nonempty_dynamic_or_and_sql_injection_safety() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::users;

query by_ids(ids: List<int>) {
    users.filter(\u -> u.user_id in ids).sort(:user_id asc).map(\u -> { user_id: u.user_id, name: u.name })
}

query by_names(names: List<text>) {
    var pred = \u -> false;
    for n in names {
        let prev = pred;
        pred = \u -> prev(u) || u.name == n;
    }
    users.filter(pred).sort(:user_id asc).map(\u -> { user_id: u.user_id, name: u.name })
}

query by_name(n: text) {
    users.filter(\u -> u.name == n).map(\u -> { user_id: u.user_id, name: u.name })
}

query starts_a() {
    users.filter(\u -> like(u.name, "a%")).map(\u -> { user_id: u.user_id, name: u.name })
}
"#;
    let rows = run(&conn, &cat, src, "by_ids", vec![Value::List(vec![int(3), int(1)])]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], text("alice"));
    assert_eq!(rows[1]["name"], text("carol"));

    // Empty `in` list must return 0 rows (lowered to `0`, not invalid SQL `IN ()`).
    let empty = run(&conn, &cat, src, "by_ids", vec![Value::List(vec![])]);
    assert!(empty.is_empty());

    // Dynamic OR via callback inlining.
    let by_names = run(
        &conn,
        &cat,
        src,
        "by_names",
        vec![Value::List(vec![text("bob"), text("carol")])],
    );
    assert_eq!(by_names.len(), 2);

    // SQL injection attempt is safely parameterized.
    let inj = run(&conn, &cat, src, "by_name", vec![text("' OR '1'='1")]);
    assert!(inj.is_empty());

    let a_rows = run(&conn, &cat, src, "starts_a", vec![]);
    assert_eq!(a_rows.len(), 1);
    assert_eq!(a_rows[0]["name"], text("alice"));
}

#[test]
fn record_update_aggregate_empty_set_ops_cte_and_pointers() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::users;

query swapped() {
    users.filter(\u -> u.user_id == 1)
         .map(\u -> { x: u.user_id, y: u.name, z: u.active })
         .map(\r -> r { x => y, y => x, -z, extra: 42 })
         .map(\r -> r { extra: 99 })
}

query empty_agg() {
    users.filter(\_ -> false).aggregate(\u -> {
        n: count(),
        total: sum(u.user_id),
    })
}

fn only_active(q: *typeof(users)) {
    *q = q.filter(\u -> u.active);
}

query cte_and_ptr() {
    var q = users;
    only_active(&q);
    var min_id = 1;
    let p = &min_id;
    let filtered = q.filter(\u -> u.user_id >= *p);
    *p = 999; // must not affect `filtered`
    let u = filtered.union(filtered).sort(:user_id asc);
    u.map(\r -> { user_id: r.user_id, name: r.name })
}
"#;
    let sw = run(&conn, &cat, src, "swapped", vec![]);
    assert_eq!(sw.len(), 1);
    assert_eq!(sw[0]["x"], text("alice"));
    assert_eq!(sw[0]["y"], int(1));
    assert_eq!(sw[0]["extra"], int(99));
    assert!(!sw[0].contains_key("z"));

    let agg = run(&conn, &cat, src, "empty_agg", vec![]);
    assert_eq!(agg.len(), 1);
    assert_eq!(agg[0]["n"], int(0));
    assert_eq!(agg[0]["total"], Value::Unknown);

    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let exec = SqliteRunner::new(&conn)
        .execute_with_sql(&compiled.module, "cte_and_ptr", vec![])
        .unwrap();
    assert!(exec.sql.starts_with("WITH "), "expected CTE in SQL, got: {}", exec.sql);
    assert_eq!(exec.rows.len(), 2);
}

#[test]
fn sqlite_prunes_unused_columns_and_verifies_schema() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::users;
query names() {
    users.sort(:user_id asc).map(\u -> { name: u.name })
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);
    assert_eq!(runner.execute(&compiled.module, "names", vec![]).unwrap().len(), 3);

    // Dropping an unreferenced column (`age`) and adding a new column stays compatible and runnable.
    conn.execute_batch("ALTER TABLE users DROP COLUMN age; ALTER TABLE users ADD COLUMN bio TEXT;")
        .unwrap();
    let fresh_runner = SqliteRunner::new(&conn);
    let exec = fresh_runner
        .execute_with_sql(&compiled.module, "names", vec![])
        .unwrap();
    assert!(!exec.sql.contains("\"age\""), "expected pruned SQL, got: {}", exec.sql);
    assert_eq!(exec.rows.len(), 3);

    // Dropping a referenced column (`name`) fails schema verification on a fresh runner.
    conn.execute_batch("ALTER TABLE users DROP COLUMN name;").unwrap();
    let err = SqliteRunner::new(&conn)
        .execute(&compiled.module, "names", vec![])
        .unwrap_err();
    assert!(err.to_string().contains("missing column `users.name`"), "got: {err}");

    // Dialect/version mismatch is rejected.
    let mut bad_mod = compiled.module.clone();
    bad_mod.dialect = "postgres".to_string();
    assert!(runner.verify_schema(&bad_mod).is_err());
    let mut bad_ver = compiled.module;
    bad_ver.format_version = 999;
    assert!(runner.verify_schema(&bad_ver).is_err());
}

#[test]
fn sqlite_modify_insert_update_dynamic_noop_and_returning() {
    let ddl = "
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            note TEXT,
            status TEXT NOT NULL DEFAULT 'open'
        );
    ";
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();

    let src = r#"
import schema::items;

type ItemRow = { id: int, name: text, note: Maybe<text>, status: text };

modify create_item(name: text, note: Maybe<text>) {
    items.insert({ name: name, note: note }).returning(\row -> { id: row.id, status: row.status })
}

modify duplicate_open() {
    items.insert(
        items
            .filter(\row -> row.status == "open")
            .map(\row -> { name: row.name, note: row.note })
    )
}

modify patch_item(target_id: int, new_name: Maybe<text>, new_status: Maybe<text>) {
    var updater: \ItemRow -> ItemRow = \row -> row;
    if let name = new_name {
        let prev = updater;
        updater = \row -> prev(row) { name: name };
    }
    if let status = new_status {
        let prev = updater;
        updater = \row -> prev(row) { status: status };
    }
    items
        .filter(\row -> row.id == target_id)
        .update(updater)
}

modify close_item(target_id: int) {
    items
        .filter(\row -> row.id == target_id)
        .update(\row -> row { status: "closed", note: unknown })
        .returning(\row -> { id: row.id, status: row.status, note: row.note })
}
"#;
    let catalog = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);

    let inserted = runner
        .execute_mod_rows(
            &compiled.module,
            "create_item",
            vec![
                Value::Scalar(SqliteScalar::Text("wrench".to_string())),
                Value::Scalar(SqliteScalar::Text("10mm".to_string())),
            ],
        )
        .unwrap();
    assert_eq!(inserted.len(), 1);
    assert_eq!(inserted[0]["id"], Value::Scalar(SqliteScalar::Int(1)));
    assert_eq!(
        inserted[0]["status"],
        Value::Scalar(SqliteScalar::Text("open".to_string()))
    );

    // Dynamic empty patch executes no SQL and returns 0.
    let noop = runner
        .execute_mod_with_sql(
            &compiled.module,
            "patch_item",
            vec![
                Value::Scalar(SqliteScalar::Int(1)),
                Value::Unknown,
                Value::Unknown,
            ],
        )
        .unwrap();
    assert_eq!(
        noop,
        rpcql_sqlite::ModExecution::Count {
            sql: None,
            affected: 0
        }
    );

    // Dynamic patch updates only the requested column.
    let count = runner
        .execute_mod_count(
            &compiled.module,
            "patch_item",
            vec![
                Value::Scalar(SqliteScalar::Int(1)),
                Value::Scalar(SqliteScalar::Text("socket wrench".to_string())),
                Value::Unknown,
            ],
        )
        .unwrap();
    assert_eq!(count, 1);

    // `insert(rel)` copies open items.
    let copied = runner
        .execute_mod_count(&compiled.module, "duplicate_open", vec![])
        .unwrap();
    assert_eq!(copied, 1);

    // `update(...).returning(...)` clears `note` to NULL and updates `status`.
    let closed = runner
        .execute_mod_rows(
            &compiled.module,
            "close_item",
            vec![Value::Scalar(SqliteScalar::Int(1))],
        )
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(
        closed[0]["status"],
        Value::Scalar(SqliteScalar::Text("closed".to_string()))
    );
    assert_eq!(closed[0]["note"], Value::Unknown);
}

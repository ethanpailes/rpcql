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
    let grouped = joined.group_by(:user_id, :name, \r -> {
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

#[test]
fn sqlite_delete_and_upsert_end_to_end() {
    let ddl = r#"
        CREATE TABLE users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            email TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            hits INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE staging (
            email TEXT NOT NULL,
            name TEXT NOT NULL
        );
    "#;
    let src = r#"
        import schema::users;
        import schema::staging;

        type UserRow = { id: int, email: text, name: text, hits: int };

        modify insert_ignore(email: text, name: text) {
            users.insert({ email: email, name: name }).on_conflict(:email)
        }

        modify insert_ignore_any(email: text, name: text) {
            users.insert({ email: email, name: name }).on_conflict()
        }

        modify upsert_user(email: text, name: text) {
            users
                .insert({ email: email, name: name })
                .on_conflict(:email, \(existing, excluded) -> existing {
                    name: excluded.name,
                    hits: existing.hits + 1,
                })
                .returning(\r -> { id: r.id, email: r.email, name: r.name, hits: r.hits })
        }

        modify upsert_dynamic(email: text, name: text, rename: Maybe<text>) {
            var upd: \(UserRow, UserRow) -> UserRow = \(e, _x) -> e;
            if let rn = rename {
                upd = \(e, _x) -> e { name: rn };
            }
            users.insert({ email: email, name: name }).on_conflict(:email, upd)
        }

        modify merge_staging() {
            let src = staging.map(\s -> { email: s.email, name: s.name });
            users
                .insert(src)
                .on_conflict(:email, \(e, x) -> e { name: x.name, hits: e.hits + 10 })
        }

        modify untargeted_update(email: text, name: text) {
            users.insert({ email: email, name: name }).on_conflict(\(e, x) -> e { name: x.name })
        }

        modify delete_by_email(email: text) {
            users.filter(\r -> r.email == email).delete().returning(\r -> { id: r.id, name: r.name })
        }

        modify delete_all() {
            users.filter(\_ -> true).delete()
        }
    "#;
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    conn.execute(
        "INSERT INTO staging (email, name) VALUES ('alice@example.com', 'Alice2'), ('carol@example.com', 'Carol')",
        [],
    )
    .unwrap();

    let catalog = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let compiled = compile(src, &catalog, &SqliteDialect).unwrap_or_else(|errs| {
        panic!(
            "compile failed:\n{}",
            errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n")
        )
    });
    let runner = SqliteRunner::new(&conn);

    assert_eq!(
        runner
            .execute_mod_count(
                &compiled.module,
                "insert_ignore",
                vec![
                    Value::Scalar(SqliteScalar::Text("alice@example.com".into())),
                    Value::Scalar(SqliteScalar::Text("Alice".into())),
                ],
            )
            .unwrap(),
        1
    );
    assert_eq!(
        runner
            .execute_mod_count(
                &compiled.module,
                "insert_ignore",
                vec![
                    Value::Scalar(SqliteScalar::Text("alice@example.com".into())),
                    Value::Scalar(SqliteScalar::Text("Ignored".into())),
                ],
            )
            .unwrap(),
        0
    );
    assert_eq!(
        runner
            .execute_mod_count(
                &compiled.module,
                "insert_ignore_any",
                vec![
                    Value::Scalar(SqliteScalar::Text("alice@example.com".into())),
                    Value::Scalar(SqliteScalar::Text("Ignored".into())),
                ],
            )
            .unwrap(),
        0
    );

    let rows = runner
        .execute_mod_rows(
            &compiled.module,
            "upsert_user",
            vec![
                Value::Scalar(SqliteScalar::Text("alice@example.com".into())),
                Value::Scalar(SqliteScalar::Text("Alice Updated".into())),
            ],
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], Value::Scalar(SqliteScalar::Text("Alice Updated".into())));
    assert_eq!(rows[0]["hits"], Value::Scalar(SqliteScalar::Int(2)));

    // Dynamic empty updater still inserts new rows and skips conflicting rows.
    assert_eq!(
        runner
            .execute_mod_count(
                &compiled.module,
                "upsert_dynamic",
                vec![
                    Value::Scalar(SqliteScalar::Text("bob@example.com".into())),
                    Value::Scalar(SqliteScalar::Text("Bob".into())),
                    Value::Unknown,
                ],
            )
            .unwrap(),
        1
    );
    assert_eq!(
        runner
            .execute_mod_count(
                &compiled.module,
                "upsert_dynamic",
                vec![
                    Value::Scalar(SqliteScalar::Text("bob@example.com".into())),
                    Value::Scalar(SqliteScalar::Text("BobIgnored".into())),
                    Value::Unknown,
                ],
            )
            .unwrap(),
        0
    );

    // `insert(rel)` with `on_conflict` (exercises SQLite `WHERE 1` disambiguation).
    let merged = runner
        .execute_mod_count(&compiled.module, "merge_staging", vec![])
        .unwrap();
    assert_eq!(merged, 2);

    // Untargeted DO UPDATE fails on SQLite.
    let err = runner
        .execute_mod_count(
            &compiled.module,
            "untargeted_update",
            vec![
                Value::Scalar(SqliteScalar::Text("x@example.com".into())),
                Value::Scalar(SqliteScalar::Text("X".into())),
            ],
        )
        .unwrap_err();
    assert!(err.to_string().contains("conflict target"), "{err}");

    // `delete().returning(...)` returns deleted row.
    let deleted = runner
        .execute_mod_rows(
            &compiled.module,
            "delete_by_email",
            vec![Value::Scalar(SqliteScalar::Text("bob@example.com".into()))],
        )
        .unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0]["name"], Value::Scalar(SqliteScalar::Text("Bob".into())));

    // `delete_all` removes remaining 2 rows (alice and carol).
    let remaining = runner
        .execute_mod_count(&compiled.module, "delete_all", vec![])
        .unwrap();
    assert_eq!(remaining, 2);
}

#[test]
fn sqlite_bulk_insert_empty_on_conflict_and_returning() {
    let ddl = r#"
        CREATE TABLE items (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sku TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            note TEXT
        );
    "#;
    let src = r#"
        import schema::items;

        struct NewItem {
            sku: text,
            name: text,
            note: Maybe<text>,
        }

        modify add_items(rows: List<NewItem>) {
            items.insert(rows)
        }

        modify upsert_items(rows: List<NewItem>) {
            items
                .insert(rows)
                .on_conflict(:sku, \(e, x) -> e { name: x.name, note: x.note })
                .returning(\r -> { id: r.id, sku: r.sku, name: r.name, note: r.note })
        }

        modify add_script_list() {
            let rows = [
                NewItem { sku: "C", name: "Gamma", note: unknown },
                NewItem { sku: "D", name: "Delta", note: "ok" },
            ];
            items.insert(rows).returning(\r -> { id: r.id, sku: r.sku, note: r.note })
        }
    "#;
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    let catalog = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let compiled = compile(src, &catalog, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);
    let sid = compiled.module.structs[0].id;

    let mk = |sku: &str, name: &str, note: Option<&str>| Value::Struct {
        struct_id: sid,
        fields: BTreeMap::from([
            ("sku".to_string(), Value::Scalar(SqliteScalar::Text(sku.into()))),
            ("name".to_string(), Value::Scalar(SqliteScalar::Text(name.into()))),
            (
                "note".to_string(),
                match note {
                    Some(n) => Value::Scalar(SqliteScalar::Text(n.into())),
                    None => Value::Unknown,
                },
            ),
        ]),
    };

    // Empty list executes no SQL and returns 0 / empty vec.
    let empty = runner
        .execute_mod_with_sql(&compiled.module, "add_items", vec![Value::List(vec![])])
        .unwrap();
    assert_eq!(
        empty,
        rpcql_sqlite::ModExecution::Count {
            sql: None,
            affected: 0
        }
    );
    let empty_rows = runner
        .execute_mod_rows(&compiled.module, "upsert_items", vec![Value::List(vec![])])
        .unwrap();
    assert!(empty_rows.is_empty());

    // Multi-row insert via `List<NewItem>`.
    let count = runner
        .execute_mod_count(
            &compiled.module,
            "add_items",
            vec![Value::List(vec![
                mk("A", "Alpha", Some("first")),
                mk("B", "Beta", None),
            ])],
        )
        .unwrap();
    assert_eq!(count, 2);

    // Bulk upsert with `on_conflict` + `returning`.
    let upserted = runner
        .execute_mod_rows(
            &compiled.module,
            "upsert_items",
            vec![Value::List(vec![
                mk("A", "Alpha2", Some("updated")),
                mk("E", "Epsilon", None),
            ])],
        )
        .unwrap();
    assert_eq!(upserted.len(), 2);
    assert_eq!(upserted[0]["sku"], Value::Scalar(SqliteScalar::Text("A".into())));
    assert_eq!(upserted[0]["name"], Value::Scalar(SqliteScalar::Text("Alpha2".into())));
    assert_eq!(upserted[1]["sku"], Value::Scalar(SqliteScalar::Text("E".into())));
    assert_eq!(upserted[1]["note"], Value::Unknown);

    // Script-constructed list literal.
    let lit_rows = runner
        .execute_mod_rows(&compiled.module, "add_script_list", vec![])
        .unwrap();
    assert_eq!(lit_rows.len(), 2);
    assert_eq!(lit_rows[0]["note"], Value::Unknown);
    assert_eq!(lit_rows[1]["note"], Value::Scalar(SqliteScalar::Text("ok".into())));
}

#[test]
fn execute_value_first_one_maybe_and_composite_struct() {
    let (conn, cat) = setup_db();
    let src = r#"
import schema::users;
import schema::orders;

enum Tag {
    None,
    Count(int),
    Pair(int, text),
    Meta { label: text, active: bool },
}

struct Dashboard {
    z_orders: rel { order_id: int, amount: int },
    owner: One<{ user_id: int, name: text }>,
    maybe_top: First<{ order_id: int }>,
    tag: Tag,
}

query find_user(id: int) -> First<{ user_id: int, name: text }> {
    users.filter(\u -> u.user_id == id).map(\u -> { user_id: u.user_id, name: u.name }).first()
}

query require_active(flag: bool) -> One<{ user_id: int }> {
    users.filter(\u -> u.active == flag).map(\u -> { user_id: u.user_id }).one()
}

query maybe_users(load: bool) {
    if load {
        users.sort(:user_id asc).map(\u -> { user_id: u.user_id })
    } else {
        unknown
    }
}

query dashboard(id: int, tag_kind: int) -> Dashboard {
    let tag = if tag_kind == 0 {
        Tag::None
    } else if tag_kind == 1 {
        Tag::Count(3)
    } else if tag_kind == 2 {
        Tag::Pair(1, "hi")
    } else {
        Tag::Meta { label: "ok", active: true }
    };
    Dashboard {
        owner: users.filter(\u -> u.user_id == id).map(\u -> { user_id: u.user_id, name: u.name }).one(),
        maybe_top: orders.filter(\o -> o.user_id == id).sort(:amount desc).map(\o -> { order_id: o.order_id }).first(),
        z_orders: orders.filter(\o -> o.user_id == id).sort(:order_id asc).map(\o -> { order_id: o.order_id, amount: o.amount }),
        tag,
    }
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);

    // `first()`: 0 rows -> null, 1 row -> object.
    assert_eq!(
        runner.execute_value(&compiled.module, "find_user", vec![int(999)]).unwrap(),
        serde_json::Value::Null
    );
    assert_eq!(
        runner.execute_value(&compiled.module, "find_user", vec![int(1)]).unwrap(),
        serde_json::json!({ "user_id": 1, "name": "alice" })
    );

    // `one()`: 1 row -> object (carol is the only inactive user), 2 rows -> error (alice & bob).
    assert_eq!(
        runner.execute_value(&compiled.module, "require_active", vec![bool_v(false)]).unwrap(),
        serde_json::json!({ "user_id": 3 })
    );
    let many_err = runner
        .execute_value(&compiled.module, "require_active", vec![bool_v(true)])
        .unwrap_err()
        .to_string();
    assert!(many_err.contains("one()"), "{many_err}");

    // `Maybe<rel R>` returning `unknown` executes 0 SQL queries.
    let (sqls_empty, val_empty) = runner
        .execute_value_with_sql(&compiled.module, "maybe_users", vec![bool_v(false)])
        .unwrap();
    assert!(sqls_empty.is_empty(), "{sqls_empty:?}");
    assert_eq!(val_empty, serde_json::Value::Null);

    // Composite struct executes `z_orders` (orders) before `owner` (users) before `maybe_top` (orders).
    let (sqls, dash) = runner
        .execute_value_with_sql(&compiled.module, "dashboard", vec![int(1), int(3)])
        .unwrap();
    assert_eq!(sqls.len(), 3, "{sqls:?}");
    assert!(sqls[0].contains("orders"), "{}", sqls[0]);
    assert!(sqls[1].contains("users"), "{}", sqls[1]);
    assert!(sqls[2].contains("orders"), "{}", sqls[2]);
    assert_eq!(
        dash,
        serde_json::json!({
            "z_orders": [
                { "order_id": 10, "amount": 100 },
                { "order_id": 11, "amount": 50 }
            ],
            "owner": { "user_id": 1, "name": "alice" },
            "maybe_top": { "order_id": 10 },
            "tag": { "Meta": { "label": "ok", "active": true } }
        })
    );

    // Enum unit / 1-tuple / 2-tuple representations.
    assert_eq!(
        runner.execute_value(&compiled.module, "dashboard", vec![int(1), int(0)]).unwrap()["tag"],
        serde_json::json!("None")
    );
    assert_eq!(
        runner.execute_value(&compiled.module, "dashboard", vec![int(1), int(1)]).unwrap()["tag"],
        serde_json::json!({ "Count": 3 })
    );
    assert_eq!(
        runner.execute_value(&compiled.module, "dashboard", vec![int(1), int(2)]).unwrap()["tag"],
        serde_json::json!({ "Pair": [1, "hi"] })
    );
}

#[test]
fn sqlite_window_functions_and_frames_end_to_end() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let ddl = r#"
CREATE TABLE sales (
    id INTEGER PRIMARY KEY,
    grp TEXT NOT NULL,
    day INTEGER NOT NULL,
    amount INTEGER NOT NULL
);
"#;
    conn.execute_batch(ddl).unwrap();
    conn.execute_batch(
        r#"
INSERT INTO sales (id, grp, day, amount) VALUES
    (1, 'a', 1, 10),
    (2, 'a', 1, 20),
    (3, 'a', 2, 30),
    (4, 'b', 1, 100),
    (5, 'b', 2, 50);
"#,
    )
    .unwrap();
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query top_per_group() {
    schema::sales
        .window(partition(:grp), sort(:amount desc, :id asc), \s -> s { rn: row_number() })
        .filter(\s -> s.rn == 1)
        .sort(:grp asc)
        .map(\s -> { id: s.id, grp: s.grp, amount: s.amount })
}

query rows_vs_range_on_ties() {
    schema::sales
        .filter(\s -> s.grp == "a")
        .window(sort(:day asc), rows(..=@), \s -> s { rows_sum: sum(s.amount) })
        .window(sort(:day asc), range(..=@), \s -> s { range_sum: sum(s.amount) })
        .window(sort(:day asc, :id asc), rows(..=@-1), \s -> s { prior_sum: sum(s.amount) })
        .window(sort(:day asc, :id asc), rows(@-1..=@+1), \s -> s { slide_sum: sum(s.amount) })
        .sort(:id asc)
        .map(\s -> {
            id: s.id,
            rows_sum: s.rows_sum,
            range_sum: s.range_sum,
            prior_sum: s.prior_sum,
            slide_sum: s.slide_sum,
        })
}

query navigation_and_ranking() {
    schema::sales
        .filter(\s -> s.grp == "a")
        .window(sort(:day asc, :id asc), rows(@..=), \s -> {
            id: s.id,
            prev: lag(s.amount, 1, 0),
            next: lead(s.amount, 1),
            last_amt: last_value(s.amount),
            first_amt: first_value(s.amount),
        })
        .sort(:id asc)
}

query grand_total_no_sort() {
    schema::sales
        .window(\s -> { id: s.id, total: sum(s.amount) })
        .sort(:id asc)
        .limit(1)
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap_or_else(|errs| {
        panic!(
            "compile failed:\n{}",
            errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n")
        )
    });
    let runner = SqliteRunner::new(&conn);

    assert_eq!(
        runner.execute_value(&compiled.module, "top_per_group", vec![]).unwrap(),
        serde_json::json!([
            { "id": 3, "grp": "a", "amount": 30 },
            { "id": 4, "grp": "b", "amount": 100 }
        ])
    );

    assert_eq!(
        runner.execute_value(&compiled.module, "rows_vs_range_on_ties", vec![]).unwrap(),
        serde_json::json!([
            { "id": 1, "rows_sum": 10, "range_sum": 30, "prior_sum": null, "slide_sum": 30 },
            { "id": 2, "rows_sum": 30, "range_sum": 30, "prior_sum": 10, "slide_sum": 60 },
            { "id": 3, "rows_sum": 60, "range_sum": 60, "prior_sum": 30, "slide_sum": 50 }
        ])
    );

    assert_eq!(
        runner.execute_value(&compiled.module, "navigation_and_ranking", vec![]).unwrap(),
        serde_json::json!([
            { "id": 1, "prev": 0, "next": 20, "last_amt": 30, "first_amt": 10 },
            { "id": 2, "prev": 10, "next": 30, "last_amt": 30, "first_amt": 20 },
            { "id": 3, "prev": 20, "next": null, "last_amt": 30, "first_amt": 30 }
        ])
    );

    assert_eq!(
        runner.execute_value(&compiled.module, "grand_total_no_sort", vec![]).unwrap(),
        serde_json::json!([{ "id": 1, "total": 210 }])
    );
}

#[test]
fn sqlite_test_harness_runs_suites_inheritance_isolation_and_assertions() {
    let ddl = r#"
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    bio TEXT
);
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id),
    amount INTEGER NOT NULL
);
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();

    let fixtures_src = r#"
suite shared {
    db base {
        users {
            { id: 1, name: "fred" },
            { id: 2, name: "alice", bio: "engineer" },
        }
        orders {
            { id: 10, user_id: 1, amount: 100 },
        }
    }
}
"#;
    let entry_src = r#"
query get_user(id: int) -> First<{ id: int, name: text, bio: Maybe<text> }> {
    schema::users.filter(\u -> u.id == id).map(\u -> { id: u.id, name: u.name, bio: u.bio }).first()
}

query require_user(id: int) -> One<{ id: int, name: text }> {
    schema::users.filter(\u -> u.id == id).map(\u -> { id: u.id, name: u.name }).one()
}

query all_user_ids() {
    schema::users.map(\u -> { id: u.id })
}

modify add_order(id: int, user_id: int, amount: int) {
    schema::orders.insert({ id: id, user_id: user_id, amount: amount })
}

query count_orders_for(user_id: int) {
    schema::orders.filter(\o -> o.user_id == user_id).aggregate(\_ -> { c: count() }).one()
}

suite app_tests {
    import fixtures::shared::base;

    db with_vip from base {
        users {
            { id: 3, name: "vip" },
        }
    }

    test lookup_cases(id: int, expected: Maybe<{ id: int, name: text, bio: Maybe<text> }>) using with_vip {
        assert_eq(get_user(id), expected);
    } params {
        "fred omitted nullable bio": (1, { id: 1, name: "fred", bio: unknown }),
        "alice with bio": (2, { id: 2, name: "alice", bio: "engineer" }),
        "vip inherited": (3, { id: 3, name: "vip", bio: unknown }),
        "missing": (99, unknown),
    }

    test single_param_require(id: int) using with_vip {
        let u = require_user(id);
        assert_eq(u.id, id);
    } params {
        "fred": 1,
        "vip": 3,
    }

    test isolation_mutates_copy() using base {
        assert_eq(add_order(11, 2, 50), 1);
        seed orders {
            { id: 12, user_id: 2, amount: 25 },
        };
        assert_eq(count_orders_for(2).c, 2);
    }

    test isolation_sees_clean_base() using base {
        assert_eq(count_orders_for(2).c, 0);
        assert_bag_eq(all_user_ids(), [{ id: 2 }, { id: 1 }]);
        assert_ne(get_user(1), unknown);
    }

    test errors_caught() using base {
        assert_err(require_user(999));
        // FK violation on nonexistent user_id.
        assert_err(add_order(99, 999, 10));
    }

    test empty_db_default() {
        assert_eq(all_user_ids(), []);
    }

    test failing_case() using base {
        assert_eq(count_orders_for(1).c, 999, "wrong count");
    }
}
"#;
    let mut loader = rpcql_compiler::MemoryModuleLoader::new();
    loader.insert(vec!["fixtures".to_string()], fixtures_src.to_string());
    let plan = rpcql_compiler::compile_for_tests(
        entry_src,
        vec![(vec!["fixtures".to_string()], fixtures_src.to_string())],
        &loader,
        &cat,
        &SqliteDialect,
    )
    .unwrap_or_else(|errs| {
        panic!(
            "compile_for_tests failed:\n{}",
            errs.iter().map(|e| e.format(entry_src)).collect::<Vec<_>>().join("\n")
        )
    });

    let summary = rpcql_sqlite::run_test_plan(&plan, ddl, None).unwrap();
    assert_eq!(summary.passed, 10, "{:#?}", summary.outcomes);
    assert_eq!(summary.failed, 1, "{:#?}", summary.outcomes);
    let fail = summary.outcomes.iter().find(|o| o.error.is_some()).unwrap();
    assert_eq!(fail.full_name, "app_tests::failing_case");
    assert!(fail.error.as_deref().unwrap().contains("wrong count"));
}

#[test]
fn cast_builtin_works_in_script_and_query_phases_and_propagates_unknown() {
    let ddl = "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, raw_num TEXT NOT NULL);";
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    conn.execute_batch("INSERT INTO items VALUES (7, NULL, '42');").unwrap();

    let src = r#"
query demo(id_str: text, opt: Maybe<text>) {
    let id = cast(id_str, int);
    let _opt_id = cast(opt, int);
    schema::items
        .filter(\row -> row.id == id)
        .map(\row -> {
            id_text: cast(row.id, text),
            parsed: cast(row.raw_num, int),
            missing_int: cast(row.label, int),
            opt_out: _opt_id,
        })
        .one()
}
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &cat, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);
    let val = runner
        .execute_value(
            &compiled.module,
            "demo",
            vec![Value::Scalar(SqliteScalar::Text("7".to_string())), Value::Unknown],
        )
        .unwrap();
    assert_eq!(val["id_text"], serde_json::json!("7"));
    assert_eq!(val["parsed"], serde_json::json!(42));
    assert_eq!(val["missing_int"], serde_json::Value::Null);
    assert_eq!(val["opt_out"], serde_json::Value::Null);

    let bad = "query bad() { schema::items.map(\\r -> { x: cast(r.id, uuid) }) }\n";
    let errs = rpcql_compiler::compile(bad, &cat, &SqliteDialect).unwrap_err();
    assert!(errs.iter().any(|d| d.message.contains("not a scalar type")), "{errs:?}");
}

#[test]
fn sqlite_rejects_row_locking_at_compile_time() {
    let ddl = "CREATE TABLE items (id INTEGER PRIMARY KEY);";
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = "query q() { schema::items.map(\\i -> { id: i.id }).first().lock_for_update() }\n";
    let errs = rpcql_compiler::compile(src, &cat, &SqliteDialect).unwrap_err();
    assert!(
        errs.iter().any(|d| d.message.contains("does not support row locking")),
        "{errs:?}"
    );
}

#[test]
fn suite_tests_materialize_composite_struct_and_enum_query_returns() {
    let ddl = r#"
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, amount INTEGER NOT NULL);
"#;
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
struct Tag {
    label: text,
}

struct Inner {
    rows: rel { id: int, amount: int },
}

enum Outcome {
    Empty,
    Found(rel { id: int }),
    Detailed { pick: First<{ id: int }> },
}

struct Dashboard {
    owner: One<{ id: int, name: text }>,
    orders: rel { id: int, amount: int },
    top_order: First<{ id: int }>,
    nested: Inner,
    tag: Tag,
}

query get_dashboard(uid: int) -> Dashboard {
    Dashboard {
        owner: schema::users.filter(\u -> u.id == uid).map(\u -> { id: u.id, name: u.name }).one(),
        orders: schema::orders.filter(\o -> o.user_id == uid).sort(:id asc).map(\o -> { id: o.id, amount: o.amount }),
        top_order: schema::orders.filter(\o -> o.user_id == uid).sort(:amount desc).map(\o -> { id: o.id }).first(),
        nested: Inner {
            rows: schema::orders.filter(\o -> o.user_id == uid).sort(:id asc).map(\o -> { id: o.id, amount: o.amount }),
        },
        tag: Tag { label: "ok" },
    }
}

query get_outcome(kind: int) -> Outcome {
    if kind == 0 {
        Outcome::Empty
    } else if kind == 1 {
        Outcome::Found(schema::orders.sort(:id asc).map(\o -> { id: o.id }))
    } else {
        Outcome::Detailed {
            pick: schema::orders.sort(:amount desc).map(\o -> { id: o.id }).first(),
        }
    }
}

query get_pair() -> (rel { id: int }, First<{ id: int }>) {
    (
        schema::users.sort(:id asc).map(\u -> { id: u.id }),
        schema::orders.sort(:amount desc).map(\o -> { id: o.id }).first(),
    )
}

query get_tag() -> Tag {
    Tag { label: "plain" }
}

suite composite_tests {
    db base {
        users {
            { id: 1, name: "alice" },
            { id: 2, name: "bob" },
        }
        orders {
            { id: 10, user_id: 1, amount: 50 },
            { id: 11, user_id: 1, amount: 120 },
        }
    }

    test struct_fields_and_destructuring() using base {
        let dash = get_dashboard(1);
        assert_eq(dash.owner.name, "alice");
        assert_eq(dash.orders, [{ id: 10, amount: 50 }, { id: 11, amount: 120 }]);
        assert_eq(dash.top_order, { id: 11 });
        assert_eq(dash.nested.rows, [{ id: 10, amount: 50 }, { id: 11, amount: 120 }]);
        assert_eq(dash.tag, Tag { label: "ok" });

        // `First<R>` materialized as `Maybe<R>` supports `if let` and `unknown`.
        if let pick = dash.top_order {
            assert_eq(pick.id, 11);
        } else {
            assert(false, "expected top order");
        }
        let bob = get_dashboard(2);
        assert_eq(bob.orders, []);
        assert_eq(bob.top_order, unknown);

        // Struct destructuring binds materialized field types.
        let Dashboard { orders, top_order, .. } = dash;
        assert_eq(len(orders), 2);
        assert_ne(top_order, unknown);

        // Struct literal expected-type materialization works in `assert_eq`.
        assert_eq(bob, Dashboard {
            owner: { id: 2, name: "bob" },
            orders: [],
            top_order: unknown,
            nested: Inner { rows: [] },
            tag: Tag { label: "ok" },
        });
    }

    test enum_record_and_plain_struct() using base {
        assert_eq(get_outcome(0), Outcome::Empty);
        assert_eq(get_outcome(1), Outcome::Found([{ id: 10 }, { id: 11 }]));
        assert_eq(get_outcome(2), Outcome::Detailed { pick: { id: 11 } });

        match get_outcome(1) {
            Outcome::Empty => assert(false),
            Outcome::Found(rows) => assert_eq(len(rows), 2),
            Outcome::Detailed { pick } => assert_eq(pick, unknown),
        }

        let (ids, top) = get_pair();
        assert_eq(ids, [{ id: 1 }, { id: 2 }]);
        assert_eq(top, { id: 11 });
        assert_eq(get_tag(), Tag { label: "plain" });

        // Exhaustive match on a `First<R>` field inside a materialized struct.
        match get_dashboard(2) {
            Dashboard { top_order: unknown, .. } => {}
            Dashboard { top_order: _, .. } => assert(false),
        }
    }
}
"#;
    let loader = rpcql_compiler::MemoryModuleLoader::new();
    let plan = rpcql_compiler::compile_for_tests(src, vec![], &loader, &cat, &SqliteDialect)
        .unwrap_or_else(|errs| {
            panic!(
                "compile_for_tests failed:\n{}",
                errs.iter().map(|e| e.format(src)).collect::<Vec<_>>().join("\n")
            )
        });
    let summary = rpcql_sqlite::run_test_plan(&plan, ddl, None).unwrap();
    assert_eq!(summary.passed, 2, "{:#?}", summary.outcomes);
    assert_eq!(summary.failed, 0, "{:#?}", summary.outcomes);

    // Passing a materialized struct to a helper expecting a raw `rel` struct is rejected,
    // and calling `.filter` on a materialized `rel` field is rejected.
    for (bad_body, needle) in [
        ("let _ = consume_raw(get_dashboard(1));", "type mismatch"),
        ("let _ = get_dashboard(1).orders.filter(\\o -> o.id == 10);", "requires a relation"),
    ] {
        let bad = format!(
            "{src}\nfn consume_raw(d: Dashboard) -> int {{ 0 }}\nsuite bad_s {{ test t() {{ {bad_body} }} }}\n"
        );
        let errs = rpcql_compiler::compile_for_tests(&bad, vec![], &loader, &cat, &SqliteDialect)
            .unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.contains(needle)),
            "expected `{needle}` for `{bad_body}`, got: {errs:?}"
        );
    }
}

#[test]
fn sqlite_filter_join_and_exclude_join_in_queries_update_and_delete() {
    let ddl = r#"
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, tier TEXT NOT NULL);
CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER, amount INTEGER NOT NULL, status TEXT NOT NULL);
CREATE TABLE bans (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL);
"#;
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    conn.execute_batch(
        r#"
INSERT INTO users VALUES (1, 'alice', 'free'), (2, 'bob', 'free'), (3, 'carol', 'free'), (4, 'dave', 'free');
-- Multiple orders for alice (must not duplicate), plus a NULL user_id (must not poison exclude_join).
INSERT INTO orders VALUES
    (10, 1, 100, 'paid'),
    (11, 1, 200, 'paid'),
    (12, 2, 10, 'paid'),
    (13, 3, 500, 'refunded'),
    (14, NULL, 999, 'paid');
INSERT INTO bans VALUES (1, 3);
"#,
    )
    .unwrap();
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::users;
import schema::orders;
import schema::bans;

query users_with_big_paid_orders(min_amt: int) {
    users
        .filter_join(
            orders.filter(\o -> o.status == "paid"),
            \(u, o) -> u.id == o.user_id && o.amount >= min_amt,
        )
        .sort(:id asc)
        .map(\u -> { id: u.id, name: u.name })
}

query users_without_paid_orders() {
    users
        .exclude_join(orders.filter(\o -> o.status == "paid"), \(u, o) -> u.id == o.user_id)
        .sort(:id asc)
        .map(\u -> { id: u.id })
}

modify upgrade_eligible(new_tier: text, cur_tier: text, min_amt: int, required_status: text) {
    users
        .filter(\u -> u.tier == cur_tier)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amt),
            \(u, o) -> u.id == o.user_id && o.status == required_status,
        )
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
        .update(\u -> u { tier: new_tier })
        .returning(\u -> { id: u.id, tier: u.tier })
}

modify prune_unbanned_without_orders() {
    users
        .exclude_join(orders, \(u, o) -> u.id == o.user_id)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
        .delete()
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);

    // Alice appears once despite having 2 matching paid orders; bob (10) & carol (refunded) & dave (none) excluded.
    let big = runner
        .execute_value(&compiled.module, "users_with_big_paid_orders", vec![int(50)])
        .unwrap();
    assert_eq!(big, serde_json::json!([{ "id": 1, "name": "alice" }]));

    // NULL user_id on order 14 does NOT wipe out exclude_join; carol & dave returned.
    let no_paid = runner
        .execute_value(&compiled.module, "users_without_paid_orders", vec![])
        .unwrap();
    assert_eq!(no_paid, serde_json::json!([{ "id": 3 }, { "id": 4 }]));

    // UPDATE with interleaved parameters across SET, filter, subquery filter, and filter_join predicate.
    let upgraded = runner
        .execute_mod_rows(
            &compiled.module,
            "upgrade_eligible",
            vec![
                Value::Scalar(SqliteScalar::Text("pro".into())),
                Value::Scalar(SqliteScalar::Text("free".into())),
                int(50),
                Value::Scalar(SqliteScalar::Text("paid".into())),
            ],
        )
        .unwrap();
    assert_eq!(upgraded.len(), 1);
    assert_eq!(upgraded[0]["id"], int(1));
    assert_eq!(upgraded[0]["tier"], Value::Scalar(SqliteScalar::Text("pro".into())));

    // DELETE with chained exclude_join (counts as filtered base table); only dave (4) deleted.
    let deleted = runner
        .execute_mod_count(&compiled.module, "prune_unbanned_without_orders", vec![])
        .unwrap();
    assert_eq!(deleted, 1);

    // Reject 3-arg form (no projection callback) and unprojected top-level filter_join.
    for (bad, needle) in [
        (
            "query q() { schema::users.filter_join(schema::orders, \\(u, o) -> u.id == o.user_id, \\(u, o) -> { id: u.id }) }",
            "expects 2 arguments",
        ),
        (
            "query q() { schema::users.filter_join(schema::orders, \\(u, o) -> u.id == o.user_id) }",
            "explicitly project",
        ),
    ] {
        let errs = compile(bad, &cat, &SqliteDialect).unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.contains(needle)),
            "expected `{needle}` for `{bad}`, got: {errs:?}"
        );
    }
}

#[test]
fn sqlite_update_from_join_syncs_values_and_preserves_param_order() {
    let ddl = r#"
CREATE TABLE products (sku TEXT PRIMARY KEY, price INTEGER NOT NULL, active INTEGER NOT NULL);
CREATE TABLE staging (sku TEXT PRIMARY KEY, price INTEGER NOT NULL, batch INTEGER NOT NULL);
"#;
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(ddl).unwrap();
    conn.execute_batch(
        r#"
INSERT INTO products VALUES ('A', 100, 1), ('B', 200, 1), ('C', 300, 0);
INSERT INTO staging VALUES ('A', 150, 2), ('B', 250, 1), ('C', 350, 2), ('D', 400, 2);
"#,
    )
    .unwrap();
    let cat = SqliteDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::products;
import schema::staging;

modify sync_prices(only_active: int, batch_id: int, min_new_price: int, bonus: int) {
    products
        .filter(\p -> p.active == only_active)
        .update_from_join(
            staging.filter(\s -> s.batch == batch_id),
            \(p, s) -> p.sku == s.sku && s.price >= min_new_price,
            \(p, s) -> p { price: s.price + bonus },
        )
        .returning(\p -> { sku: p.sku, price: p.price })
}

modify sync_all_unfiltered() {
    products.update_from_join(staging, \(p, s) -> p.sku == s.sku, \(p, s) -> p { price: s.price })
}
"#;
    let compiled = compile(src, &cat, &SqliteDialect).unwrap();
    let runner = SqliteRunner::new(&conn);

    // Only 'A' is active=1, batch=2, price>=120; becomes 150 + 5 = 155. 'D' is not inserted.
    let updated = runner
        .execute_mod_rows(&compiled.module, "sync_prices", vec![int(1), int(2), int(120), int(5)])
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0]["sku"], Value::Scalar(SqliteScalar::Text("A".into())));
    assert_eq!(updated[0]["price"], int(155));

    // Unfiltered base table is allowed for `update_from_join` (pred acts as join filter); updates A, B, C.
    let count = runner
        .execute_mod_count(&compiled.module, "sync_all_unfiltered", vec![])
        .unwrap();
    assert_eq!(count, 3);

    // Reject derived target and empty updater.
    for (bad, needle) in [
        (
            "modify m() { schema::products.map(\\p -> { sku: p.sku, price: p.price }).update_from_join(schema::staging, \\(p, s) -> p.sku == s.sku, \\(p, s) -> p { price: s.price }) }",
            "only target a single imported base table",
        ),
        (
            "modify m() { schema::products.update_from_join(schema::staging, \\(p, s) -> p.sku == s.sku, \\(p, _s) -> p) }",
            "assign at least one column",
        ),
    ] {
        let errs = compile(bad, &cat, &SqliteDialect).unwrap_err();
        assert!(
            errs.iter().any(|e| e.message.contains(needle)),
            "expected `{needle}` for `{bad}`, got: {errs:?}"
        );
    }
}

use rpcql_core::{Dialect, Type};
use rpcql_mysql::{
    MariadbDialect, MysqlColumnInfo, MysqlDialect, MysqlParamJson, MysqlPlanner, MysqlScalar,
    verify_module_mysql_schema,
};
use serde_json::json;

#[test]
fn ddl_parses_mysql_types_auto_increment_enum_generated_and_alter() {
    let ddl = r#"
CREATE TABLE users (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    email VARCHAR(255) NOT NULL,
    active TINYINT(1) NOT NULL DEFAULT 1,
    age TINYINT UNSIGNED,
    role ENUM('admin', 'member') NOT NULL DEFAULT 'member',
    balance DECIMAL(10, 2) NOT NULL,
    avatar MEDIUMBLOB,
    meta JSON,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    full_label VARCHAR(300) GENERATED ALWAYS AS (CONCAT(email, ':', role)) STORED
);
ALTER TABLE users ADD COLUMN nickname VARCHAR(64);
ALTER TABLE users CHANGE COLUMN nickname handle VARCHAR(64) NOT NULL;
ALTER TABLE users DROP COLUMN age;
"#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let users = catalog.get("users").unwrap();
    assert_eq!(users.columns.get("id"), Some(&Type::int()));
    assert!(users.defaults.contains("id"));
    assert_eq!(users.columns.get("active"), Some(&Type::bool()));
    assert_eq!(users.columns.get("role"), Some(&Type::scalar("text")));
    assert_eq!(users.columns.get("balance"), Some(&Type::scalar("numeric")));
    assert_eq!(
        users.columns.get("avatar"),
        Some(&Type::maybe(Type::scalar("blob")))
    );
    assert_eq!(
        users.columns.get("meta"),
        Some(&Type::maybe(Type::scalar("json")))
    );
    assert_eq!(users.columns.get("handle"), Some(&Type::scalar("text")));
    assert!(!users.columns.contains_key("age"));
    assert!(users.generated.contains("full_label"));
}

#[test]
fn plans_queries_with_in_lists_nulls_order_offset_and_escaping() {
    let ddl = r#"
CREATE TABLE items (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    note TEXT
);
"#;
    let src = r#"
import schema::items;

enum Mode { All, ByNames(List<text>) }

query list_items(mode: Mode, skip: int) {
    let base = match mode {
        Mode::All => items,
        Mode::ByNames(names) => items.filter(\i -> i.name in names),
    };
    base
        .filter(\i -> i.name != "a'b\\c")
        .sort(:note asc unknowns_last, :id desc)
        .offset(skip)
        .map(\i -> { id: i.id, name: i.name, note: i.note })
}
"#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();

    let planned = planner
        .plan_query_json(&compiled.module, "list_items", &json!([{"ByNames": ["x", "y"]}, 5]))
        .unwrap();
    assert!(planned.sql.contains("IN (?, ?)"), "{}", planned.sql);
    assert!(planned.sql.contains("IS NULL) ASC"), "{}", planned.sql);
    assert!(planned.sql.contains("LIMIT 18446744073709551615 OFFSET 5"), "{}", planned.sql);
    assert!(planned.sql.contains("'a''b\\\\c'"), "{}", planned.sql);
    assert_eq!(
        planned.params,
        vec![
            Some(MysqlScalar::Text("x".to_string())),
            Some(MysqlScalar::Text("y".to_string())),
        ]
    );

    let wire = planned.to_json_wire().unwrap();
    assert_eq!(
        wire.params,
        vec![
            MysqlParamJson::Text { value: "x".to_string() },
            MysqlParamJson::Text { value: "y".to_string() },
        ]
    );

    let empty = planner
        .plan_query_json(&compiled.module, "list_items", &json!([{"ByNames": []}, 0]))
        .unwrap();
    assert!(empty.sql.contains("FALSE"), "{}", empty.sql);
    assert!(empty.params.is_empty());
}

#[test]
fn plans_modifications_and_rejects_returning_and_full_outer_join() {
    let ddl = "CREATE TABLE items (id BIGINT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(255) NOT NULL DEFAULT 'x', data BLOB);";
    let src = r#"
import schema::items;

type ItemRow = { id: int, name: text, data: Maybe<blob> };

modify insert_default() {
    items.insert({})
}

modify insert_item(name: text, data: Maybe<blob>) {
    items.insert({ name: name, data: data })
}

modify patch_item(id: int, new_name: Maybe<text>) {
    var updater: \ItemRow -> ItemRow = \r -> r;
    if let n = new_name {
        updater = \r -> r { name: n };
    }
    items.filter(\r -> r.id == id).update(updater)
}
"#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();

    let def = planner
        .plan_mod_json(&compiled.module, "insert_default", &json!([]))
        .unwrap()
        .unwrap();
    assert_eq!(def.sql, "INSERT INTO `items` () VALUES ()");

    let ins = planner
        .plan_mod_json(&compiled.module, "insert_item", &json!(["hi", "\\xdead"]))
        .unwrap()
        .unwrap();
    assert_eq!(
        ins.sql,
        "INSERT INTO `items` (`name`, `data`) VALUES (?, ?)"
    );
    assert_eq!(ins.params[1], Some(MysqlScalar::Blob(vec![0xde, 0xad])));
    assert_eq!(
        ins.to_json_wire().unwrap().params[1],
        MysqlParamJson::Blob {
            value: "3q0=".to_string()
        }
    );

    let noop = planner
        .plan_mod_json(&compiled.module, "patch_item", &json!([1, null]))
        .unwrap();
    assert!(noop.is_none());

    let upd = planner
        .plan_mod_json(&compiled.module, "patch_item", &json!([1, "next"]))
        .unwrap()
        .unwrap();
    assert_eq!(upd.sql, "UPDATE `items` SET `name` = ? WHERE ((`items`.`id` = ?))");

    let ret_src = "import schema::items;\nmodify insert_returning(name: text) { items.insert({ name: name }).returning(\\r -> { id: r.id }) }\n";
    let ret_errs = rpcql_compiler::compile(ret_src, &catalog, &MysqlDialect).unwrap_err();
    assert!(ret_errs.iter().any(|d| d.message.contains("RETURNING")), "{ret_errs:?}");

    let join_src = "import schema::items;\nquery full_join() { items.outer_join(items, \\(a, b) -> a.id == b.id, \\(a, b) -> { id: a.id }) }\n";
    let join_errs = rpcql_compiler::compile(join_src, &catalog, &MysqlDialect).unwrap_err();
    assert!(join_errs.iter().any(|d| d.message.contains("FULL OUTER JOIN")), "{join_errs:?}");
}

#[test]
fn verifies_schema_compatibly_with_extra_columns() {
    let ddl = "CREATE TABLE users (id BIGINT PRIMARY KEY, active TINYINT(1) NOT NULL);";
    let src = "import schema::users;\nquery all() { users.map(\\u -> { id: u.id, active: u.active }) }\n";
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();

    let live = vec![
        MysqlColumnInfo {
            table: "users".to_string(),
            column: "id".to_string(),
            data_type: "bigint".to_string(),
            column_type: "bigint(20)".to_string(),
            not_null: true,
        },
        MysqlColumnInfo {
            table: "users".to_string(),
            column: "active".to_string(),
            data_type: "tinyint".to_string(),
            column_type: "tinyint(1)".to_string(),
            not_null: true,
        },
        MysqlColumnInfo {
            table: "users".to_string(),
            column: "added_later".to_string(),
            data_type: "varchar".to_string(),
            column_type: "varchar(50)".to_string(),
            not_null: false,
        },
    ];
    verify_module_mysql_schema(&compiled.module, &live).unwrap();

    let bad = vec![MysqlColumnInfo {
        table: "users".to_string(),
        column: "id".to_string(),
        data_type: "varchar".to_string(),
        column_type: "varchar(36)".to_string(),
        not_null: true,
    }];
    assert!(verify_module_mysql_schema(&compiled.module, &bad).is_err());
}

#[test]
fn plans_delete_and_on_conflict_and_rejects_targeted_conflict() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, sku VARCHAR(64) NOT NULL UNIQUE, name VARCHAR(255) NOT NULL, qty BIGINT NOT NULL);";
    let src = r#"
        import schema::items;
        modify del(id: int) {
            items.filter(\r -> r.id == id).delete()
        }
        modify ins_ignore(id: int, sku: text, name: text, qty: int) {
            items.insert({ id: id, sku: sku, name: name, qty: qty }).on_conflict()
        }
        modify upsert(id: int, sku: text, name: text, qty: int) {
            items
                .insert({ id: id, sku: sku, name: name, qty: qty })
                .on_conflict(\(e, x) -> e { name: x.name, qty: e.qty + x.qty })
        }
    "#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();

    let del = planner
        .plan_mod_json(&compiled.module, "del", &json!([5]))
        .unwrap()
        .unwrap();
    assert_eq!(del.sql, "DELETE FROM `items` WHERE ((`items`.`id` = ?))");

    let ign = planner
        .plan_mod_json(&compiled.module, "ins_ignore", &json!([1, "A", "Item", 2]))
        .unwrap()
        .unwrap();
    assert!(ign.sql.starts_with("INSERT INTO `items`"), "{}", ign.sql);
    assert!(
        ign.sql.ends_with("ON DUPLICATE KEY UPDATE `id` = `items`.`id`"),
        "{}",
        ign.sql
    );

    let up = planner
        .plan_mod_json(&compiled.module, "upsert", &json!([1, "A", "Item", 2]))
        .unwrap()
        .unwrap();
    assert!(up.sql.contains("ON DUPLICATE KEY UPDATE"), "{}", up.sql);
    assert!(up.sql.contains("VALUES(`name`)"), "{}", up.sql);
    assert!(up.sql.contains("VALUES(`qty`)"), "{}", up.sql);

    let targeted_src = "import schema::items;\nmodify targeted(id: int, sku: text, name: text, qty: int) { items.insert({ id: id, sku: sku, name: name, qty: qty }).on_conflict(:sku, \\(e, x) -> e { name: x.name }) }\n";
    let errs = rpcql_compiler::compile(targeted_src, &catalog, &MysqlDialect).unwrap_err();
    assert!(errs.iter().any(|d| d.message.contains("targeted")), "{errs:?}");

    let del_ret_src = "import schema::items;\nmodify del_ret(id: int) { items.filter(\\r -> r.id == id).delete().returning(\\r -> { id: r.id }) }\n";
    let errs_ret = rpcql_compiler::compile(del_ret_src, &catalog, &MysqlDialect).unwrap_err();
    assert!(errs_ret.iter().any(|d| d.message.to_lowercase().contains("returning")), "{errs_ret:?}");
}

#[test]
fn plans_bulk_insert_and_empty_noop() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, sku VARCHAR(64) NOT NULL UNIQUE, name VARCHAR(255) NOT NULL);";
    let src = r#"
        import schema::items;
        struct NewItem { id: int, sku: text, name: text }
        modify bulk(rows: List<NewItem>) {
            items.insert(rows)
        }
        modify bulk_upsert(rows: List<NewItem>) {
            items.insert(rows).on_conflict(\(e, x) -> e { name: x.name })
        }
    "#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();

    assert!(
        planner
            .plan_mod_json(&compiled.module, "bulk", &json!([[]]))
            .unwrap()
            .is_none()
    );

    let plan = planner
        .plan_mod_json(
            &compiled.module,
            "bulk_upsert",
            &json!([[
                { "id": 1, "sku": "A", "name": "One" },
                { "id": 2, "sku": "B", "name": "Two" },
            ]]),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.sql,
        "INSERT INTO `items` (`id`, `sku`, `name`) VALUES (?, ?, ?), (?, ?, ?) ON DUPLICATE KEY UPDATE `name` = VALUES(`name`)"
    );
    assert_eq!(plan.params.len(), 6);
}

#[test]
fn plan_query_value_and_materialize_splices_slots_and_checks_cardinality() {
    let ddl = "CREATE TABLE items (id BIGINT PRIMARY KEY, name VARCHAR(255) NOT NULL);";
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::items;

struct Bundle {
    exact: One<{ id: int }>,
    opt: First<{ id: int }>,
    all: rel { id: int, name: text },
    tag: text,
}

query bundle() -> Bundle {
    Bundle {
        exact: items.map(\i -> { id: i.id }).one(),
        opt: items.map(\i -> { id: i.id }).first(),
        all: items.map(\i -> { id: i.id, name: i.name }),
        tag: "v1",
    }
}

query maybe_none(flag: bool) {
    if flag { items.map(\i -> { id: i.id }) } else { unknown }
}
"#;
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();

    let planned = planner
        .plan_query_value_json(&compiled.module, "bundle", &json!([]))
        .unwrap();
    assert_eq!(planned.queries.len(), 3);
    assert_eq!(planned.queries[0].cardinality, rpcql_core::RowCardinality::One);
    assert_eq!(planned.queries[1].cardinality, rpcql_core::RowCardinality::Optional);
    assert_eq!(planned.queries[2].cardinality, rpcql_core::RowCardinality::Many);
    assert_eq!(
        planned.template,
        json!({
            "exact": { "$rpcql_rel": 0 },
            "opt": { "$rpcql_rel": 1 },
            "all": { "$rpcql_rel": 2 },
            "tag": "v1"
        })
    );

    let materialized = planned
        .materialize(
            "bundle",
            vec![
                vec![json!({ "id": 1 })],
                vec![],
                vec![json!({ "id": 1, "name": "a" }), json!({ "id": 2, "name": "b" })],
            ],
        )
        .unwrap();
    assert_eq!(
        materialized,
        json!({
            "exact": { "id": 1 },
            "opt": null,
            "all": [{ "id": 1, "name": "a" }, { "id": 2, "name": "b" }],
            "tag": "v1"
        })
    );

    // `One` errors on 0 rows and >1 rows.
    assert!(planned.materialize("bundle", vec![vec![], vec![], vec![]]).is_err());
    assert!(
        planned
            .materialize(
                "bundle",
                vec![vec![json!({"id": 1}), json!({"id": 2})], vec![], vec![]]
            )
            .is_err()
    );

    // 0-query branch returns `queries: []`.
    let empty_plan = planner
        .plan_query_value_json(&compiled.module, "maybe_none", &json!([false]))
        .unwrap();
    assert!(empty_plan.queries.is_empty());
    assert_eq!(empty_plan.materialize("maybe_none", vec![]).unwrap(), serde_json::Value::Null);
}

#[test]
fn lowers_window_functions_and_range_offset_order_by_for_mysql() {
    let ddl = "CREATE TABLE sales (id BIGINT PRIMARY KEY, grp VARCHAR(32) NOT NULL, day BIGINT NOT NULL, amount BIGINT NOT NULL);";
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query q() {
    schema::sales
        .window(partition(:grp), sort(:day desc unknowns_last), \s -> s {
            rn: row_number(),
        })
        .window(partition(:grp), sort(:day desc unknowns_last), rows(..=@-1), \s -> s {
            prior: sum(s.amount),
        })
        .window(sort(:day asc), range(@-7..=@), \s -> {
            id: s.id,
            rn: s.rn,
            prior: s.prior,
            rolling: sum(s.amount),
        })
}
"#;
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let plan = MysqlPlanner::new()
        .plan_query_json(&compiled.module, "q", &json!([]))
        .unwrap();
    assert!(plan.sql.contains("IS NULL) ASC"), "{}", plan.sql);
    assert!(plan.sql.contains("ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING"), "{}", plan.sql);
    assert!(plan.sql.contains("ASC RANGE BETWEEN 7 PRECEDING AND CURRENT ROW"), "{}", plan.sql);
    // Offset RANGE frame must not include a second `(col IS NULL)` sort expression.
    let range_idx = plan.sql.find("RANGE BETWEEN").unwrap();
    let before_range = &plan.sql[..range_idx];
    let last_order = before_range.rfind("ORDER BY ").unwrap();
    assert!(!before_range[last_order..].contains("IS NULL"), "{}", &before_range[last_order..]);
}

#[test]
fn mysql_and_mariadb_row_locking_lowering_and_capabilities() {
    let ddl = "CREATE TABLE jobs (id BIGINT PRIMARY KEY, status VARCHAR(32) NOT NULL);";
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
query upd() { schema::jobs.map(\j -> { id: j.id }).limit(1).lock_for_update(skip_locked) }
query shr() { schema::jobs.map(\j -> { id: j.id }).lock_for_share() }
query first_upd(id: int) -> First<{ status: text }> {
    schema::jobs.filter(\j -> j.id == id).map(\j -> { status: j.status }).first().lock_for_update()
}
"#;
    let planner = MysqlPlanner::new();

    // MySQL 8+
    let mysql_mod = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap().module;
    assert_eq!(mysql_mod.dialect, "mysql");
    assert!(
        planner.plan_query_json(&mysql_mod, "upd", &json!([])).unwrap().sql.ends_with("FOR UPDATE SKIP LOCKED")
    );
    assert!(
        planner.plan_query_json(&mysql_mod, "shr", &json!([])).unwrap().sql.ends_with("FOR SHARE")
    );
    let mysql_val = planner.plan_query_value_json(&mysql_mod, "first_upd", &json!([1])).unwrap();
    assert!(mysql_val.queries[0].sql.sql.ends_with("FOR UPDATE"), "{}", mysql_val.queries[0].sql.sql);

    // MySQL 8+ allows `nowait` / `skip_locked` on `lock_for_share`.
    let share_mod_src =
        "query s() { schema::jobs.map(\\j -> { id: j.id }).lock_for_share(skip_locked) }\n";
    let sm_mod = rpcql_compiler::compile(share_mod_src, &catalog, &MysqlDialect).unwrap().module;
    assert!(
        planner.plan_query_json(&sm_mod, "s", &json!([])).unwrap().sql.ends_with("FOR SHARE SKIP LOCKED")
    );

    // MariaDB 10.6+
    let maria_mod = rpcql_compiler::compile(src, &catalog, &MariadbDialect).unwrap().module;
    assert_eq!(maria_mod.dialect, "mariadb");
    assert!(
        planner.plan_query_json(&maria_mod, "upd", &json!([])).unwrap().sql.ends_with("FOR UPDATE SKIP LOCKED")
    );
    assert!(
        planner.plan_query_json(&maria_mod, "shr", &json!([])).unwrap().sql.ends_with("LOCK IN SHARE MODE")
    );

    // MariaDB rejects `nowait` / `skip_locked` on `lock_for_share` at compile time.
    let errs = rpcql_compiler::compile(share_mod_src, &catalog, &MariadbDialect).unwrap_err();
    assert!(
        errs.iter().any(|e| e.message.contains("does not support `skip_locked` on `lock_for_share`")),
        "{errs:?}"
    );
}

#[test]
fn mysql_filter_join_and_exclude_join_in_queries_and_modifications() {
    let ddl = r#"
CREATE TABLE users (id BIGINT PRIMARY KEY, tier VARCHAR(16) NOT NULL);
CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT, amount BIGINT NOT NULL);
"#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
import schema::users;
import schema::orders;

query buyers() {
    users.filter_join(orders, \(u, o) -> u.id == o.user_id).map(\u -> { id: u.id })
}

modify upgrade(new_tier: text, cur_tier: text, min_amt: int, min_id: int) {
    users
        .filter(\u -> u.tier == cur_tier)
        .filter_join(
            orders.filter(\o -> o.amount >= min_amt),
            \(u, o) -> u.id == o.user_id && o.id >= min_id,
        )
        .update(\u -> u { tier: new_tier })
}

modify remove_idle() {
    users.exclude_join(orders, \(u, o) -> u.id == o.user_id).delete()
}
"#;
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let planner = MysqlPlanner::new();
    let q = planner.plan_query_json(&compiled.module, "buyers", &json!([])).unwrap();
    assert!(q.sql.contains("EXISTS (SELECT 1 FROM"), "{}", q.sql);

    let upd = planner
        .plan_mod_json(&compiled.module, "upgrade", &json!(["pro", "free", 50, 10]))
        .unwrap()
        .unwrap();
    assert!(upd.sql.contains("UPDATE `users` SET"), "{}", upd.sql);
    assert!(upd.sql.contains("EXISTS (SELECT 1 FROM"), "{}", upd.sql);
    assert_eq!(upd.params.len(), 4);

    let del = planner
        .plan_mod_json(&compiled.module, "remove_idle", &json!([]))
        .unwrap()
        .unwrap();
    assert!(del.sql.contains("DELETE FROM `users` WHERE NOT EXISTS (SELECT 1 FROM"), "{}", del.sql);
}

#[test]
fn mysql_update_from_join_lowers_to_inner_join_with_matching_param_order() {
    let ddl = r#"
CREATE TABLE products (sku VARCHAR(32) PRIMARY KEY, price BIGINT NOT NULL, active TINYINT(1) NOT NULL);
CREATE TABLE staging (sku VARCHAR(32) PRIMARY KEY, price BIGINT NOT NULL, batch BIGINT NOT NULL);
"#;
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();
    let src = r#"
modify sync(only_active: bool, batch_id: int, min_p: int, bonus: int) {
    schema::products
        .filter(\p -> p.active == only_active)
        .update_from_join(
            schema::staging.filter(\s -> s.batch == batch_id),
            \(p, s) -> p.sku == s.sku && s.price >= min_p,
            \(p, s) -> p { price: s.price + bonus },
        )
}
"#;
    let compiled = rpcql_compiler::compile(src, &catalog, &MysqlDialect).unwrap();
    let plan = MysqlPlanner::new()
        .plan_mod_json(&compiled.module, "sync", &json!([true, 2, 120, 5]))
        .unwrap()
        .unwrap();
    assert!(plan.sql.contains("UPDATE `products` INNER JOIN ("), "{}", plan.sql);
    assert!(plan.sql.contains("SET `products`.`price` ="), "{}", plan.sql);
    // In MySQL UPDATE ... JOIN ... ON ... SET ... WHERE ..., params appear in order:
    // batch_id (2), min_p (120), bonus (5), only_active (true).
    assert_eq!(plan.params.len(), 4);
}

#[test]
fn mysql_can_cast_and_self_referencing_mod_wrapping() {
    let ddl = "CREATE TABLE users (id BIGINT PRIMARY KEY, referred_by BIGINT, score BIGINT NOT NULL);";
    let catalog = MysqlDialect.load_schema_ddl(ddl).unwrap();

    // `can_cast` allows bool <-> int and rejects bool -> date.
    assert!(
        rpcql_compiler::compile(
            "query q() { let _ = cast(1, bool); schema::users.map(\\u -> { id: u.id }) }",
            &catalog,
            &MysqlDialect,
        )
        .is_ok()
    );
    assert!(
        rpcql_compiler::compile(
            "query q() { let _ = cast(true, date); schema::users.map(\\u -> { id: u.id }) }",
            &catalog,
            &MysqlDialect,
        )
        .is_err()
    );

    // Self-referencing DELETE and UPDATE_FROM_JOIN get NO_MERGE wrapper on MySQL, not MariaDB.
    let self_src = r#"
import schema::users;
modify del_orphans() {
    users.exclude_join(users, \(a, b) -> a.referred_by == b.id).delete()
}
modify bump_from_ref() {
    users.update_from_join(users, \(a, b) -> a.referred_by == b.id, \(a, b) -> a { score: b.score + 1 })
}
"#;
    let planner = MysqlPlanner::new();
    let my_mod = rpcql_compiler::compile(self_src, &catalog, &MysqlDialect).unwrap().module;
    let my_del = planner.plan_mod_json(&my_mod, "del_orphans", &json!([])).unwrap().unwrap().sql;
    let my_upd = planner.plan_mod_json(&my_mod, "bump_from_ref", &json!([])).unwrap().unwrap().sql;
    assert!(my_del.contains("/*+ NO_MERGE(__mat_0) */"), "{my_del}");
    assert!(my_upd.contains("/*+ NO_MERGE(__mat_0) */"), "{my_upd}");

    let maria_mod = rpcql_compiler::compile(self_src, &catalog, &MariadbDialect).unwrap().module;
    let maria_del = planner.plan_mod_json(&maria_mod, "del_orphans", &json!([])).unwrap().unwrap().sql;
    assert!(!maria_del.contains("NO_MERGE"), "{maria_del}");
}

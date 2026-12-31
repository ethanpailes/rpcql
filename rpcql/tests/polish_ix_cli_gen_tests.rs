//! Cross-crate interaction tests: `rpcql` <-> `rpcqlc` <-> `interface.json` <-> `rpcql-gen`.
//!
//! Covers end-to-end contracts across all 4 dialects (`sqlite`, `postgres`, `mysql`, `mariadb`)
//! and all 6 supported target languages (`rust`, `go`, `python`, `java`, `kotlin`, `typescript`;
//! Zig is not supported by this workspace). Also verifies determinism, content-hash stability,
//! `--pg-versioned` consistency, `[codegen.<lang>.<dialect>.types]` orchestration, subcommand
//! error propagation & exit codes (note: `rpcql` has `init`/`gen`/`check`/`test`/`explain`, no
//! `build` subcommand), and relative/nested project paths.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

const ALL_LANGS: &[(&str, &str)] = &[
    ("rust", "rs"),
    ("go", "go"),
    ("python", "py"),
    ("java", "java"),
    ("kotlin", "kt"),
    ("typescript", "ts"),
];

const ALL_DIALECTS: &[&str] = &["sqlite", "postgres", "mysql", "mariadb"];

fn rpcql_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql"))
}

fn sibling_tool(name: &str) -> PathBuf {
    let dir = rpcql_bin().parent().expect("rpcql binary has parent dir").to_path_buf();
    let bin = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        bin.exists(),
        "expected `{}` next to `rpcql`; run `cargo build --offline -p rpcqlc -p rpcql-gen` first",
        bin.display()
    );
    bin
}

fn rpcqlc_bin() -> PathBuf {
    sibling_tool("rpcqlc")
}

fn rpcql_gen_bin() -> PathBuf {
    sibling_tool("rpcql-gen")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_ix_cli_gen_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn run_cmd(bin: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute `{}`: {e}", bin.display()))
}

fn assert_ok(out: &Output, label: &str) {
    assert!(
        out.status.success(),
        "{label} failed (status: {:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn collect_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        if !dir.is_dir() {
            return;
        }
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(base, &p, out);
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn concat_tree_text(tree: &BTreeMap<String, Vec<u8>>) -> String {
    let mut buf = String::new();
    for (k, v) in tree {
        buf.push_str(&format!("\n--- FILE: {k} ---\n"));
        buf.push_str(&String::from_utf8_lossy(v));
    }
    buf
}

/// Extracts a top-level string field `"key": "value"` from pretty-printed `interface.json`
/// without adding a `serde_json` dev-dependency to `rpcql`.
fn extract_json_string_field(json: &str, key: &str) -> String {
    let needle = format!("\"{key}\": \"");
    let start = json
        .find(&needle)
        .unwrap_or_else(|| panic!("missing `{needle}` in json:\n{json}"))
        + needle.len();
    let rest = &json[start..];
    let end = rest.find('"').expect("unterminated json string");
    rest[..end].to_string()
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---------------------------------------------------------------------------
// Rich multi-module fixture builders (dialect-aware)
// ---------------------------------------------------------------------------

fn schema_for_dialect(dialect: &str) -> &'static str {
    match dialect {
        "sqlite" => "\
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT,
    active BOOLEAN NOT NULL,
    score REAL NOT NULL,
    avatar BLOB
);
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    sku TEXT NOT NULL UNIQUE,
    price INTEGER NOT NULL,
    note TEXT
);
CREATE TABLE staging (
    sku TEXT NOT NULL,
    price INTEGER NOT NULL
);
CREATE TABLE tags (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL,
    label TEXT NOT NULL
);
CREATE TABLE bans (
    user_id INTEGER NOT NULL
);
",
        "postgres" => "\
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    ext_id UUID NOT NULL,
    name TEXT NOT NULL,
    email TEXT,
    active BOOLEAN NOT NULL,
    score DOUBLE PRECISION NOT NULL,
    balance NUMERIC NOT NULL,
    avatar BYTEA,
    meta JSONB NOT NULL,
    ip INET,
    created_at TIMESTAMPTZ NOT NULL,
    birth_date DATE
);
CREATE TABLE items (
    id BIGINT PRIMARY KEY,
    owner_id BIGINT NOT NULL,
    sku TEXT NOT NULL UNIQUE,
    price BIGINT NOT NULL,
    note TEXT
);
CREATE TABLE staging (
    sku TEXT NOT NULL,
    price BIGINT NOT NULL
);
CREATE TABLE tags (
    id BIGINT PRIMARY KEY,
    item_id BIGINT NOT NULL,
    label TEXT NOT NULL
);
CREATE TABLE bans (
    user_id BIGINT NOT NULL
);
",
        "mysql" | "mariadb" => "\
CREATE TABLE users (
    id BIGINT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    email VARCHAR(255),
    active BOOLEAN NOT NULL,
    score DOUBLE NOT NULL,
    balance DECIMAL(12, 2) NOT NULL,
    avatar BLOB,
    meta JSON NOT NULL,
    created_at DATETIME NOT NULL,
    birth_date DATE
);
CREATE TABLE items (
    id BIGINT PRIMARY KEY,
    owner_id BIGINT NOT NULL,
    sku VARCHAR(64) NOT NULL UNIQUE,
    price BIGINT NOT NULL,
    note TEXT
);
CREATE TABLE staging (
    sku VARCHAR(64) NOT NULL,
    price BIGINT NOT NULL
);
CREATE TABLE tags (
    id BIGINT PRIMARY KEY,
    item_id BIGINT NOT NULL,
    label VARCHAR(64) NOT NULL
);
CREATE TABLE bans (
    user_id BIGINT NOT NULL
);
",
        other => panic!("unexpected dialect: {other}"),
    }
}

/// Writes a rich multi-module project covering composite returns, `First`/`One`, `rel`,
/// `modify` (with `returning` where supported), bulk insert, `update_from_join`,
/// `filter_join`/`exclude_join`, row locks (where supported), nested & aliased modules,
/// recursive structs/enums, `Maybe<T>`, dialect scalars, custom `type` aliases, and doc comments.
fn write_rich_project(root: &Path, dialect: &str, with_suite: bool) {
    write_file(&root.join("schema.sql"), schema_for_dialect(dialect));

    // Deeply nested module defining shared recursive types, type aliases, and a simple query.
    write_file(
        &root.join("rpcql/nested/deep/tags.rpcql"),
        r#"
import schema::tags;

/// Custom alias for tag identifiers.
type TagId = int;

/// Parameterized alias over a list.
type OptList<T> = Maybe<List<T>>;

/// Structural record type alias.
type TagRow = { id: int, label: text };

/// Recursive category tree node.
struct TreeNode {
    /// Display label for this node.
    label: text,
    /// Child nodes in depth-first order.
    children: List<TreeNode>,
}

/// Recursive filter expression with unit, tuple, and struct variants.
enum FilterExpr {
    /// Matches every record.
    All,
    /// Matches a single label string.
    Eq(text),
    /// Negates an inner expression.
    Not {
        /// Wrapped expression to negate.
        inner: List<FilterExpr>,
        /// Optional human-readable hint.
        hint: Maybe<text>,
    },
}

/// Returns all tags for a specific item.
query list_tags(item_id: int) {
    tags
        .filter(\t -> t.item_id == item_id)
        .sort(:id asc)
        .map(\t -> { id: t.id, label: t.label })
}
"#,
    );

    // Mid-level nested module exercising bulk insert, update_from_join, filter_join, exclude_join,
    // returning (when supported), First/One, and aliased imports.
    let returning_mod = if matches!(dialect, "sqlite" | "postgres") {
        r#"
/// Inserts a single item and returns its assigned columns.
modify insert_item_returning(id: int, owner_id: int, sku: text, price: int, note: Maybe<text>) {
    items
        .insert({ id: id, owner_id: owner_id, sku: sku, price: price, note: note })
        .returning(\r -> { id: r.id, sku: r.sku, note: r.note })
}
"#
    } else {
        ""
    };

    write_file(
        &root.join("rpcql/nested/items.rpcql"),
        &format!(
            r#"
import schema::items;
import schema::staging;
import schema::tags;
import schema::users;
import schema::bans;
import nested::deep::tags as deep_tags;

/// Alias for an item price in cents.
type PriceCents = int;

/// Input row for bulk item creation.
struct NewItem {{
    /// Primary key.
    id: int,
    /// Owning user id.
    owner_id: int,
    /// Stock keeping unit.
    sku: text,
    /// Price in minor units.
    price: PriceCents,
    /// Optional note.
    note: Maybe<text>,
}}

/// Returns the first item matching a SKU, if any.
query find_by_sku(sku: text) {{
    items
        .filter(\i -> i.sku == sku)
        .map(\i -> {{ id: i.id, sku: i.sku, price: i.price }})
        .first()
}}

/// Returns the unique item for an exact id.
query get_one_item(id: int) {{
    items
        .filter(\i -> i.id == id)
        .map(\i -> {{ id: i.id, sku: i.sku, price: i.price }})
        .one()
}}

/// Lists active users who own at least one item and are not banned.
query active_owners() {{
    users
        .filter_join(items, \(u, i) -> u.id == i.owner_id)
        .exclude_join(bans, \(u, b) -> u.id == b.user_id)
        .sort(:id asc)
        .map(\u -> {{ id: u.id, name: u.name }})
}}

/// Bulk-inserts new items from a list of structs.
modify bulk_insert_items(rows: List<NewItem>) {{
    items.insert(rows)
}}

/// Syncs item prices from the staging table via update_from_join.
modify sync_prices() {{
    items.update_from_join(
        staging,
        \(i, s) -> i.sku == s.sku,
        \(i, s) -> i {{ price: s.price }},
    )
}}

/// Deletes items whose owners are banned and have no tags.
modify purge_banned_untagged() {{
    items
        .filter_join(bans, \(i, b) -> i.owner_id == b.user_id)
        .exclude_join(tags, \(i, t) -> i.id == t.item_id)
        .delete()
}}
{returning_mod}
"#
        ),
    );

    // Dialect-specific scalar query + row-locking queries.
    let (scalar_query, lock_queries) = match dialect {
        "sqlite" => (
            r#"
/// Fetches users exposing all SQLite scalar types.
query all_scalars(min_score: real, only_active: bool) {
    users
        .filter(\u -> u.score >= min_score && (!only_active || u.active))
        .sort(:id asc)
        .map(\u -> { id: u.id, name: u.name, email: u.email, active: u.active, score: u.score, avatar: u.avatar })
}
"#,
            "",
        ),
        "postgres" => (
            r#"
/// Fetches users exposing PostgreSQL dialect scalars.
query all_scalars(ext: Maybe<uuid>, min_score: float8) {
    var q = users.filter(\u -> u.score >= min_score);
    if let target = ext {
        q = q.filter(\u -> u.ext_id == target);
    }
    q.sort(:id asc).map(\u -> {
        id: u.id,
        ext_id: u.ext_id,
        name: u.name,
        email: u.email,
        active: u.active,
        score: u.score,
        balance: u.balance,
        avatar: u.avatar,
        meta: u.meta,
        ip: u.ip,
        created_at: u.created_at,
        birth_date: u.birth_date,
    })
}
"#,
            r#"
/// Locks matching user rows for update (must emit VOLATILE wrapper).
query lock_users_for_update(min_id: int) {
    users
        .filter(\u -> u.id >= min_id)
        .map(\u -> { id: u.id, name: u.name })
        .lock_for_update(skip_locked)
}

/// Locks a single user row for share via First (must emit VOLATILE value wrapper).
query lock_first_user_shared(uid: int) {
    users
        .filter(\u -> u.id == uid)
        .map(\u -> { id: u.id, name: u.name })
        .first()
        .lock_for_share(nowait)
}

/// Locks a row inside a composite tuple return (must emit VOLATILE value wrapper).
query lock_composite_user(uid: int, tag: text) {
    let locked = users
        .filter(\u -> u.id == uid)
        .map(\u -> { id: u.id, name: u.name })
        .first()
        .lock_for_update();
    (locked, tag)
}
"#,
        ),
        "mysql" => (
            r#"
/// Fetches users exposing MySQL dialect scalars.
query all_scalars(min_score: float8) {
    users
        .filter(\u -> u.score >= min_score)
        .sort(:id asc)
        .map(\u -> {
            id: u.id,
            name: u.name,
            email: u.email,
            active: u.active,
            score: u.score,
            balance: u.balance,
            avatar: u.avatar,
            meta: u.meta,
            created_at: u.created_at,
            birth_date: u.birth_date,
        })
}
"#,
            r#"
/// Locks matching user rows for update (MySQL supports skip_locked).
query lock_users_for_update(min_id: int) {
    users
        .filter(\u -> u.id >= min_id)
        .map(\u -> { id: u.id, name: u.name })
        .lock_for_update(skip_locked)
}

/// Locks matching user rows for share with modifier (MySQL 8+).
query lock_users_shared(min_id: int) {
    users
        .filter(\u -> u.id >= min_id)
        .map(\u -> { id: u.id, name: u.name })
        .lock_for_share(nowait)
}
"#,
        ),
        "mariadb" => (
            r#"
/// Fetches users exposing MariaDB dialect scalars.
query all_scalars(min_score: float8) {
    users
        .filter(\u -> u.score >= min_score)
        .sort(:id asc)
        .map(\u -> {
            id: u.id,
            name: u.name,
            email: u.email,
            active: u.active,
            score: u.score,
            balance: u.balance,
            avatar: u.avatar,
            meta: u.meta,
            created_at: u.created_at,
            birth_date: u.birth_date,
        })
}
"#,
            r#"
/// Locks matching user rows for update.
query lock_users_for_update(min_id: int) {
    users
        .filter(\u -> u.id >= min_id)
        .map(\u -> { id: u.id, name: u.name })
        .lock_for_update()
}

/// Bare lock_for_share (MariaDB lowers to LOCK IN SHARE MODE).
query lock_users_shared(min_id: int) {
    users
        .filter(\u -> u.id >= min_id)
        .map(\u -> { id: u.id, name: u.name })
        .lock_for_share()
}
"#,
        ),
        other => panic!("unexpected dialect: {other}"),
    };

    // Root entry module with aliased imports, composite return combining rel + First + One + tuple +
    // recursive struct/enum params, and doc comments.
    write_file(
        &root.join("rpcql/queries.rpcql"),
        &format!(
            r#"
import schema::users;
import schema::items;
import nested::items as it;
import nested::deep::tags;
import nested::deep::tags::TreeNode as CatNode;
import nested::deep::tags::FilterExpr;

/// Alias for user primary key.
type UserId = int;

/// Composite dashboard payload mixing rel, First, One, and script scalars.
struct Dashboard {{
    /// Optional primary user row.
    primary: First<{{ id: int, name: text }}>,
    /// Owned items relation.
    owned: rel {{ id: int, sku: text }},
    /// Echoed category tree from input.
    tree: Maybe<CatNode>,
    /// Total request tag tuple.
    tag_pair: (text, int),
}}

/// Returns a composite dashboard combining multiple staged queries.
query user_dashboard(uid: UserId, tree: Maybe<CatNode>, expr: FilterExpr) -> Dashboard {{
    let primary = users
        .filter(\u -> u.id == uid)
        .map(\u -> {{ id: u.id, name: u.name }})
        .first();
    let owned = items
        .filter(\i -> i.owner_id == uid)
        .sort(:id asc)
        .map(\i -> {{ id: i.id, sku: i.sku }});
    let tag_pair = match expr {{
        FilterExpr::All => ("all", 0),
        FilterExpr::Eq(s) => (s, 1),
        FilterExpr::Not {{ .. }} => ("not", 2),
    }};
    Dashboard {{
        primary: primary,
        owned: owned,
        tree: tree,
        tag_pair: tag_pair,
    }}
}}

/// Plain tuple return combining One<R> and a scalar.
query exact_user_with_flag(uid: UserId, flag: bool) {{
    let u = users
        .filter(\u -> u.id == uid)
        .map(\u -> {{ id: u.id, name: u.name }})
        .one();
    (u, flag)
}}
{scalar_query}
{lock_queries}
"#
        ),
    );

    if with_suite {
        write_file(
            &root.join("rpcql/smoke_test.rpcql"),
            r#"
suite smoke {
    db empty_db {}
    test sanity() using empty_db {
        assert_eq(1 + 1, 2);
    }
}
"#,
        );
    }
}

// ---------------------------------------------------------------------------
// 1. Full 4 dialects x 6 languages end-to-end matrix via rpcqlc -> interface.json -> rpcql-gen
// ---------------------------------------------------------------------------

#[test]
fn e2e_rich_matrix_rpcqlc_to_interface_json_to_rpcql_gen() {
    let rpcqlc = rpcqlc_bin();
    let rpcql_gen = rpcql_gen_bin();

    for &dialect in ALL_DIALECTS {
        let dir = TempDir::new(&format!("matrix_{dialect}"));
        write_rich_project(dir.path(), dialect, false);

        let iface_path = dir.path().join("interface.json");
        let mod_path = dir.path().join("module.rpcqlc");
        let sql_path = dir.path().join("queries.sql");

        let mut compile_args: Vec<String> = vec![
            "compile".into(),
            "rpcql/queries.rpcql".into(),
            "--dialect".into(),
            dialect.into(),
            "--ddl".into(),
            "schema.sql".into(),
            "--interface-out".into(),
            iface_path.to_string_lossy().into_owned(),
            "--module-out".into(),
            mod_path.to_string_lossy().into_owned(),
        ];
        if dialect == "postgres" {
            compile_args.push("--pg-sql-out".into());
            compile_args.push(sql_path.to_string_lossy().into_owned());
            compile_args.push("--pg-versioned".into());
        }
        let arg_refs: Vec<&str> = compile_args.iter().map(String::as_str).collect();
        let out = run_cmd(&rpcqlc, dir.path(), &arg_refs);
        assert_ok(&out, &format!("rpcqlc compile ({dialect})"));

        let iface_raw = fs::read_to_string(&iface_path).unwrap();
        assert_eq!(extract_json_string_field(&iface_raw, "dialect"), dialect);
        let hash = extract_json_string_field(&iface_raw, "content_hash");
        assert!(is_lower_hex_64(&hash), "{dialect}: bad hash `{hash}`");
        let hash12 = &hash[..12];

        // Verify doc comments and nested/aliased modules survived into interface.json.
        assert!(iface_raw.contains("Returns a composite dashboard"), "{dialect}");
        assert!(iface_raw.contains("Recursive category tree node"), "{dialect}");
        assert!(iface_raw.contains("\"TreeNode\""), "{dialect}");
        assert!(iface_raw.contains("\"FilterExpr\""), "{dialect}");
        assert!(iface_raw.contains("\"bulk_insert_items\""), "{dialect}");
        assert!(iface_raw.contains("\"sync_prices\""), "{dialect}");
        assert!(iface_raw.contains("\"active_owners\""), "{dialect}");
        if matches!(dialect, "sqlite" | "postgres") {
            assert!(iface_raw.contains("\"insert_item_returning\""), "{dialect}");
        }

        if dialect == "postgres" {
            let sql = fs::read_to_string(&sql_path).unwrap();
            let vschema = format!("rpcql_{hash12}");
            assert!(sql.contains(&vschema), "missing versioned schema");
            let fn_body = |fn_name: &str| {
                let sig = format!("CREATE OR REPLACE FUNCTION \"{vschema}\".\"{fn_name}\"");
                let pos = sql
                    .find(&sig)
                    .unwrap_or_else(|| panic!("missing `{sig}` in queries.sql:\n{sql}"));
                let rest = &sql[pos..];
                let end = rest.find("$$;").map(|i| i + 3).unwrap_or(rest.len());
                &rest[..end]
            };
            // Locked flat query -> VOLATILE + _exec_volatile.
            let lock_flat = fn_body("lock_users_for_update");
            assert!(lock_flat.contains("VOLATILE"), "expected VOLATILE:\n{lock_flat}");
            assert!(
                lock_flat.contains("rpcql._exec_volatile"),
                "expected _exec_volatile:\n{lock_flat}"
            );
            // Locked First query -> VOLATILE + _exec_value_volatile.
            let lock_val = fn_body("lock_first_user_shared");
            assert!(lock_val.contains("VOLATILE"), "expected VOLATILE:\n{lock_val}");
            assert!(
                lock_val.contains("rpcql._exec_value_volatile"),
                "expected _exec_value_volatile:\n{lock_val}"
            );
            // Locked query inside a composite tuple return -> VOLATILE + _exec_value_volatile.
            let lock_comp = fn_body("lock_composite_user");
            assert!(lock_comp.contains("VOLATILE"), "expected VOLATILE:\n{lock_comp}");
            assert!(
                lock_comp.contains("rpcql._exec_value_volatile"),
                "expected _exec_value_volatile:\n{lock_comp}"
            );
            // Non-locked aliased module query & unaliased deeply nested module query -> STABLE.
            let aliased = fn_body("it__active_owners");
            assert!(aliased.contains("STABLE"), "expected STABLE:\n{aliased}");
            let nested = fn_body("nested__deep__tags__list_tags");
            assert!(nested.contains("STABLE"), "expected STABLE:\n{nested}");
        }

        for &(lang, ext) in ALL_LANGS {
            let out_dir = dir.path().join(format!("gen_{lang}"));
            let mut gen_args: Vec<String> = vec![
                "--interface-json".into(),
                iface_path.to_string_lossy().into_owned(),
                "--lang".into(),
                lang.into(),
                "--dialect".into(),
                dialect.into(),
                "--module-name".into(),
                "queries".into(),
                "--out-dir".into(),
                out_dir.to_string_lossy().into_owned(),
            ];
            if matches!(dialect, "sqlite" | "mysql" | "mariadb") {
                gen_args.push("--module-in".into());
                gen_args.push(mod_path.to_string_lossy().into_owned());
            }
            if dialect == "postgres" {
                gen_args.push("--pg-versioned".into());
            }
            if lang == "go" {
                gen_args.push("--go-import-prefix".into());
                gen_args.push("example.com/e2e/gen_go".into());
            }
            let gen_refs: Vec<&str> = gen_args.iter().map(String::as_str).collect();
            let gout = run_cmd(&rpcql_gen, dir.path(), &gen_refs);
            assert_ok(&gout, &format!("rpcql-gen ({dialect}/{lang})"));

            let tree = collect_tree(&out_dir);
            assert!(
                tree.keys().any(|k| k.ends_with(&format!(".{ext}"))),
                "{dialect}/{lang}: no .{ext} files generated; got: {:?}",
                tree.keys().collect::<Vec<_>>()
            );
            let all_text = concat_tree_text(&tree);
            // Every language must preserve recursive types, doc comment, and nested entries.
            assert!(all_text.contains("TreeNode"), "{dialect}/{lang}: missing TreeNode");
            assert!(all_text.contains("FilterExpr"), "{dialect}/{lang}: missing FilterExpr");
            assert!(
                all_text.contains("Returns a composite dashboard"),
                "{dialect}/{lang}: missing doc comment"
            );
            if dialect == "postgres" {
                assert!(
                    all_text.contains(&format!("rpcql_{hash12}")),
                    "{dialect}/{lang}: missing versioned PG schema rpcql_{hash12}"
                );
                assert!(
                    all_text.contains("it__active_owners"),
                    "{dialect}/{lang}: missing aliased PG wrapper name it__active_owners"
                );
                assert!(
                    all_text.contains("nested__deep__tags__list_tags"),
                    "{dialect}/{lang}: missing nested PG wrapper name nested__deep__tags__list_tags"
                );
                assert!(
                    all_text.contains("lock_users_for_update"),
                    "{dialect}/{lang}: missing lock_users_for_update"
                );
            }
        }
    }
}

#[test]
fn e2e_rpcql_gen_matches_manual_rpcqlc_plus_rpcql_gen_pipeline() {
    let rpcqlc = rpcqlc_bin();
    let rpcql_gen = rpcql_gen_bin();
    let rpcql = rpcql_bin();

    for &dialect in ALL_DIALECTS {
        for &(lang, _) in ALL_LANGS {
            let dir = TempDir::new(&format!("parity_{dialect}_{lang}"));
            write_rich_project(dir.path(), dialect, false);
            if lang == "go" {
                write_file(&dir.path().join("go.mod"), "module example.com/parity\n\ngo 1.22\n");
            }
            let pg_section = if dialect == "postgres" {
                "[postgres]\nsql_out = \"rpcql/sql\"\nversioned = true\n"
            } else {
                ""
            };
            write_file(
                &dir.path().join("rpcql.toml"),
                &format!(
                    "dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n{pg_section}[codegen]\nlang = \"{lang}\"\nout = \"out_orch\"\n"
                ),
            );

            // Pipeline A: `rpcql gen`
            let out_a = run_cmd(&rpcql, dir.path(), &["gen"]);
            assert_ok(&out_a, &format!("rpcql gen ({dialect}/{lang})"));

            // Pipeline B: `rpcqlc compile` -> `rpcql-gen --interface-json`
            let iface = dir.path().join("iface.json");
            let modf = dir.path().join("mod.rpcqlc");
            let sqlf = dir.path().join("manual.sql");
            let mut cargs = vec![
                "compile",
                "rpcql/queries.rpcql",
                "--dialect",
                dialect,
                "--ddl",
                "schema.sql",
                "--interface-out",
                "iface.json",
                "--module-out",
                "mod.rpcqlc",
            ];
            if dialect == "postgres" {
                cargs.extend(["--pg-sql-out", "manual.sql", "--pg-versioned"]);
            }
            assert_ok(&run_cmd(&rpcqlc, dir.path(), &cargs), "manual compile");
            let _ = (&iface, &modf);

            let mut gargs = vec![
                "--interface-json",
                "iface.json",
                "--lang",
                lang,
                "--dialect",
                dialect,
                "--module-name",
                "queries",
                "--out-dir",
                "out_manual",
            ];
            if matches!(dialect, "sqlite" | "mysql" | "mariadb") {
                gargs.extend(["--module-in", "mod.rpcqlc"]);
            }
            if dialect == "postgres" {
                gargs.push("--pg-versioned");
            }
            if lang == "go" {
                // Match the import path that `rpcql gen` detects for `out_orch`.
                gargs.extend(["--go-import-prefix", "example.com/parity/out_orch"]);
            }
            assert_ok(&run_cmd(&rpcql_gen, dir.path(), &gargs), "manual gen");

            let tree_a = collect_tree(&dir.path().join("out_orch"));
            let tree_b = collect_tree(&dir.path().join("out_manual"));
            assert_eq!(
                tree_a.keys().collect::<Vec<_>>(),
                tree_b.keys().collect::<Vec<_>>(),
                "{dialect}/{lang}: file set mismatch between `rpcql gen` and manual pipeline"
            );
            for (rel, bytes_a) in &tree_a {
                let bytes_b = &tree_b[rel];
                assert_eq!(
                    bytes_a, bytes_b,
                    "{dialect}/{lang}: content mismatch on `{rel}` between `rpcql gen` and manual pipeline"
                );
            }
            if dialect == "postgres" {
                let sql_a = fs::read(dir.path().join("rpcql/sql/queries.sql")).unwrap();
                let sql_b = fs::read(&sqlf).unwrap();
                assert_eq!(sql_a, sql_b, "postgres/{lang}: queries.sql mismatch");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Determinism, content hash stability, and `--pg-versioned` consistency
// ---------------------------------------------------------------------------

#[test]
fn determinism_path_independence_and_suite_exclusion_across_pipeline() {
    let rpcqlc = rpcqlc_bin();
    let rpcql = rpcql_bin();

    let dir_a = TempDir::new("det_alpha_dir");
    let dir_b = TempDir::new("det_beta_different_length_dir");
    write_rich_project(dir_a.path(), "postgres", false);
    write_rich_project(dir_b.path(), "postgres", true);

    let compile_pg = |dir: &Path| {
        let out = run_cmd(
            &rpcqlc,
            dir,
            &[
                "compile",
                "rpcql/queries.rpcql",
                "--dialect",
                "postgres",
                "--ddl",
                "schema.sql",
                "--interface-out",
                "interface.json",
                "--module-out",
                "module.rpcqlc",
                "--pg-sql-out",
                "queries.sql",
                "--pg-versioned",
            ],
        );
        assert_ok(&out, "compile_pg");
        (
            fs::read(dir.join("interface.json")).unwrap(),
            fs::read(dir.join("module.rpcqlc")).unwrap(),
            fs::read(dir.join("queries.sql")).unwrap(),
        )
    };

    let (iface_a1, mod_a1, sql_a1) = compile_pg(dir_a.path());
    let (iface_a2, mod_a2, sql_a2) = compile_pg(dir_a.path());
    assert_eq!(iface_a1, iface_a2, "interface.json not deterministic across repeated runs");
    assert_eq!(mod_a1, mod_a2, "module.rpcqlc not deterministic across repeated runs");
    assert_eq!(sql_a1, sql_a2, "queries.sql not deterministic across repeated runs");

    // Different project path + presence of `suite` file must not change any compiled artifact.
    let (iface_b, mod_b, sql_b) = compile_pg(dir_b.path());
    assert_eq!(iface_a1, iface_b, "interface.json differs across paths / suite presence");
    assert_eq!(mod_a1, mod_b, "module.rpcqlc differs across paths / suite presence");
    assert_eq!(sql_a1, sql_b, "queries.sql differs across paths / suite presence");

    // Verify `content_hash` in interface.json matches PG SQL header & INSERT & schema name.
    let iface_str = String::from_utf8(iface_a1).unwrap();
    let sql_str = String::from_utf8(sql_a1).unwrap();
    let hash = extract_json_string_field(&iface_str, "content_hash");
    assert!(sql_str.contains(&format!("content_hash: {hash}")));
    assert!(sql_str.contains(&format!("'{hash}'")));
    assert!(sql_str.contains(&format!("rpcql_{}", &hash[..12])));

    // Verify `rpcql gen --check` passes after adding a `suite` block inline to queries.rpcql.
    write_file(
        &dir_a.path().join("rpcql.toml"),
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[postgres]\nversioned = true\n[codegen]\nlang = \"rust\"\n",
    );
    assert_ok(&run_cmd(&rpcql, dir_a.path(), &["gen"]), "initial gen");
    write_file(
        &dir_a.path().join("rpcql/extra_suite_test.rpcql"),
        "suite extra {\n  db d {}\n  test t() using d { assert_eq(true, true); }\n}\n",
    );
    assert_ok(
        &run_cmd(&rpcql, dir_a.path(), &["gen", "--check"]),
        "gen --check after adding suite",
    );
}

#[test]
fn pg_versioned_hash_updates_consistently_on_query_change() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("pg_ver_change");
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT NOT NULL);\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "query list_t() { schema::t.map(\\r -> { id: r.id, v: r.v }) }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[postgres]\nversioned = true\n[codegen]\nlang = \"typescript\"\n",
    );

    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "gen v1");
    let sql_v1 = fs::read_to_string(dir.path().join("rpcql/sql/queries.sql")).unwrap();
    let ts_v1 = concat_tree_text(&collect_tree(&dir.path().join("src/rpcql")));
    let schema_v1 = extract_versioned_pg_schema(&sql_v1);
    assert!(ts_v1.contains(&schema_v1));

    // Mutate query body (add filter).
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "query list_t() { schema::t.filter(\\r -> r.id > 0).map(\\r -> { id: r.id, v: r.v }) }\n",
    );
    let check = run_cmd(&rpcql, dir.path(), &["gen", "--check"]);
    assert!(!check.status.success(), "gen --check should report out of date after query edit");

    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "gen v2");
    let sql_v2 = fs::read_to_string(dir.path().join("rpcql/sql/queries.sql")).unwrap();
    let ts_v2 = concat_tree_text(&collect_tree(&dir.path().join("src/rpcql")));
    let schema_v2 = extract_versioned_pg_schema(&sql_v2);
    assert_ne!(schema_v1, schema_v2, "versioned schema must change when query body changes");
    assert!(ts_v2.contains(&schema_v2), "TS client must reference new versioned schema");
    assert!(!ts_v2.contains(&schema_v1), "TS client must not retain old versioned schema");
}

fn extract_versioned_pg_schema(sql: &str) -> String {
    let needle = "content_hash: ";
    let start = sql.find(needle).expect("content_hash comment") + needle.len();
    let hash = &sql[start..start + 12];
    format!("rpcql_{hash}")
}

// ---------------------------------------------------------------------------
// 3. `rpcql.toml` `[codegen.<lang>.<dialect>.types]` & client_name orchestration
// ---------------------------------------------------------------------------

#[test]
fn rpcql_toml_type_mappings_flow_end_to_end_across_languages_and_dialects() {
    let rpcql = rpcql_bin();

    // (lang, dialect, ddl, query_expr, scalar_key, custom_type, expected_substring)
    let cases: &[(&str, &str, &str, &str, &str, &str, &str)] = &[
        (
            "rust",
            "postgres",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, u UUID NOT NULL);",
            "type MyId = uuid;\nquery q(x: Maybe<MyId>) { schema::t.map(\\r -> { id: r.id, u: r.u }) }\n",
            "uuid",
            "my_crate::CustomUuid",
            "my_crate::CustomUuid",
        ),
        (
            "rust",
            "sqlite",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, b BLOB);",
            "query q() { schema::t.map(\\r -> { id: r.id, b: r.b }) }\n",
            "blob",
            "bytes::Bytes",
            "bytes::Bytes",
        ),
        (
            "go",
            "postgres",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, u UUID NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, u: r.u }) }\n",
            "uuid",
            "github.com/google/uuid.UUID",
            "uuid.UUID",
        ),
        (
            "go",
            "mysql",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, d DECIMAL(10,2) NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, d: r.d }) }\n",
            "numeric",
            "github.com/shopspring/decimal.Decimal",
            "decimal.Decimal",
        ),
        (
            "python",
            "postgres",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, u UUID NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, u: r.u }) }\n",
            "uuid",
            "uuid.UUID",
            "UUID",
        ),
        (
            "java",
            "postgres",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, u UUID NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, u: r.u }) }\n",
            "uuid",
            "java.util.UUID",
            "UUID",
        ),
        (
            "kotlin",
            "postgres",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, u UUID NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, u: r.u }) }\n",
            "uuid",
            "java.util.UUID",
            "UUID",
        ),
        (
            "typescript",
            "sqlite",
            "CREATE TABLE t (id INTEGER PRIMARY KEY, n TEXT NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, n: r.n }) }\n",
            "int",
            "bigint",
            "bigint",
        ),
        (
            "typescript",
            "mysql",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, d DECIMAL(10,2) NOT NULL);",
            "query q() { schema::t.map(\\r -> { id: r.id, d: r.d }) }\n",
            "numeric",
            "BrandDecimal",
            "BrandDecimal",
        ),
    ];

    for &(lang, dialect, ddl, query, scalar_key, custom_ty, expected) in cases {
        let dir = TempDir::new(&format!("tymap_{lang}_{dialect}"));
        write_file(&dir.path().join("schema.sql"), ddl);
        write_file(&dir.path().join("rpcql/queries.rpcql"), query);
        write_file(
            &dir.path().join("rpcql.toml"),
            &format!(
                "dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
                 [codegen]\nlang = \"{lang}\"\nout = \"out\"\n\
                 [codegen.{lang}.{dialect}.types]\n{scalar_key} = \"{custom_ty}\"\n"
            ),
        );
        assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), &format!("{lang}/{dialect}"));
        let text = concat_tree_text(&collect_tree(&dir.path().join("out")));
        assert!(
            text.contains(expected),
            "{lang}/{dialect}: expected custom type `{expected}` in generated code:\n{text}"
        );
        assert_ok(
            &run_cmd(&rpcql, dir.path(), &["gen", "--check"]),
            &format!("{lang}/{dialect} gen --check"),
        );
    }
}

#[test]
fn rpcql_gen_shared_out_and_pg_sql_out_dir_do_not_clobber_each_other() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("shared_out_dir");
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE t (id BIGINT PRIMARY KEY);\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "query list_t() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"postgres\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
         [postgres]\nsql_out = \"generated\"\n\
         [codegen]\nlang = \"rust\"\nout = \"generated\"\n",
    );

    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "first gen");
    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "second gen");
    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen", "--check"]), "gen --check");

    let tree = collect_tree(&dir.path().join("generated"));
    assert!(tree.keys().any(|k| k.ends_with(".rs")), "missing .rs file");
    assert!(tree.contains_key("queries.sql"), "missing queries.sql");
}

#[test]
#[ignore = "BUG: `[codegen.rust] client_name` in rpcql.toml renames submodule clients too, while `rpcql-gen --client-name` and Python/TypeScript only rename the root client"]
fn rust_multi_module_client_name_only_renames_root_client() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("rust_client_name");
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE t (id INTEGER PRIMARY KEY);\n",
    );
    write_file(
        &dir.path().join("rpcql/sub.rpcql"),
        "query sub_q() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import sub;\nquery root_q() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
         [codegen]\nlang = \"rust\"\nout = \"out\"\n\
         [codegen.rust]\nclient_name = \"RootAppClient\"\n",
    );

    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "gen");
    let root_rs = fs::read_to_string(dir.path().join("out/mod.rs")).unwrap();
    let sub_rs = fs::read_to_string(dir.path().join("out/sub.rs")).unwrap();
    assert!(root_rs.contains("pub struct RootAppClient"), "root should be renamed");
    assert!(
        sub_rs.contains("pub struct SubClient"),
        "submodule should keep `SubClient`, got:\n{sub_rs}"
    );
}

#[test]
#[ignore = "BUG: `[codegen.go] client_name` in rpcql.toml renames submodule clients too (ignoring generate_multi clearing client_name_override)"]
fn go_multi_module_client_name_only_renames_root_client() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("go_client_name");
    write_file(
        &dir.path().join("schema.sql"),
        "CREATE TABLE t (id INTEGER PRIMARY KEY);\n",
    );
    write_file(
        &dir.path().join("rpcql/sub.rpcql"),
        "query sub_q() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "import sub;\nquery root_q() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
         [codegen]\nlang = \"go\"\nout = \"out\"\n\
         [codegen.go]\nclient_name = \"RootAppClient\"\n",
    );

    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "gen");
    let root_go = fs::read_to_string(dir.path().join("out/rpcql.go")).unwrap();
    let sub_go = fs::read_to_string(dir.path().join("out/sub/sub.go")).unwrap();
    assert!(root_go.contains("type RootAppClient struct"), "root should be renamed");
    assert!(
        sub_go.contains("type Client struct"),
        "submodule should keep `Client`, got:\n{sub_go}"
    );
}

#[test]
fn python_and_ts_multi_module_client_name_only_rename_root_client() {
    let rpcql = rpcql_bin();
    for &(lang, root_file, sub_file, root_sig, sub_sig) in &[
        (
            "python",
            "out/__init__.py",
            "out/sub.py",
            "class RootAppClient:",
            "class SubClient:",
        ),
        (
            "typescript",
            "out/index.ts",
            "out/sub.ts",
            "export class RootAppClient",
            "export class SubClient",
        ),
    ] {
        let dir = TempDir::new(&format!("{lang}_client_name"));
        write_file(
            &dir.path().join("schema.sql"),
            "CREATE TABLE t (id INTEGER PRIMARY KEY);\n",
        );
        write_file(
            &dir.path().join("rpcql/sub.rpcql"),
            "query sub_q() { schema::t.map(\\r -> { id: r.id }) }\n",
        );
        write_file(
            &dir.path().join("rpcql/queries.rpcql"),
            "import sub;\nquery root_q() { schema::t.map(\\r -> { id: r.id }) }\n",
        );
        write_file(
            &dir.path().join("rpcql.toml"),
            &format!(
                "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
                 [codegen]\nlang = \"{lang}\"\nout = \"out\"\n\
                 [codegen.{lang}]\nclient_name = \"RootAppClient\"\n"
            ),
        );
        assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), lang);
        let tree = collect_tree(dir.path());
        let root_src = String::from_utf8(
            tree.get(root_file)
                .unwrap_or_else(|| panic!("{lang}: missing {root_file}, have {:?}", tree.keys().collect::<Vec<_>>()))
                .clone(),
        )
        .unwrap();
        let sub_src = String::from_utf8(
            tree.get(sub_file)
                .unwrap_or_else(|| panic!("{lang}: missing {sub_file}, have {:?}", tree.keys().collect::<Vec<_>>()))
                .clone(),
        )
        .unwrap();
        assert!(root_src.contains(root_sig), "{lang}: root missing `{root_sig}`");
        assert!(sub_src.contains(sub_sig), "{lang}: sub missing `{sub_sig}`");
    }
}

// ---------------------------------------------------------------------------
// 4. Error propagation, exit codes, and relative/nested project paths
// ---------------------------------------------------------------------------

#[test]
fn subcommand_error_propagation_and_exit_codes() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("err_prop");

    // `build` is not a supported subcommand -> clap exits with code 2.
    let build_out = run_cmd(&rpcql, dir.path(), &["build"]);
    assert_eq!(build_out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&build_out.stderr).contains("unrecognized subcommand"),
        "stderr: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    // `init` targeting an existing regular file fails cleanly (exit 1).
    write_file(&dir.path().join("blocker"), "not a dir");
    let init_out = run_cmd(&rpcql, dir.path(), &["init", "blocker"]);
    assert_eq!(init_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&init_out.stderr).contains("error:"));

    // Project with a type error inside a nested imported module.
    let bad = dir.path().join("bad_proj");
    write_file(
        &bad.join("schema.sql"),
        "CREATE TABLE t (id INTEGER PRIMARY KEY);\n",
    );
    write_file(
        &bad.join("rpcql/nested/broken.rpcql"),
        "query boom() { schema::t.map(\\r -> { x: r.no_such_col }) }\n",
    );
    write_file(
        &bad.join("rpcql/queries.rpcql"),
        "import nested::broken;\n",
    );
    write_file(
        &bad.join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[codegen]\nlang = \"rust\"\nout = \"out\"\n",
    );

    for sub in [&["check"][..], &["gen"][..], &["test"][..], &["explain", "nested::broken::boom"][..]] {
        let out = run_cmd(&rpcql, &bad, sub);
        assert_eq!(
            out.status.code(),
            Some(1),
            "`rpcql {:?}` should exit 1 on compile error",
            sub
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("no_such_col"),
            "`rpcql {:?}` stderr should include nested diagnostic:\n{stderr}",
            sub
        );
    }
    assert!(!bad.join("out").exists(), "failed `rpcql gen` must not create `out`");

    // Valid compile, invalid driver -> `rpcql-gen` fails, `rpcql gen` exits 1 and surfaces driver error.
    let bad_drv = dir.path().join("bad_drv");
    write_file(&bad_drv.join("schema.sql"), "CREATE TABLE t (id INTEGER PRIMARY KEY);\n");
    write_file(
        &bad_drv.join("rpcql/queries.rpcql"),
        "query q() { schema::t.map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &bad_drv.join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[codegen]\nlang = \"rust\"\ndriver = \"nonexistent-driver\"\n",
    );
    let drv_out = run_cmd(&rpcql, &bad_drv, &["gen"]);
    assert_eq!(drv_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&drv_out.stderr).contains("nonexistent-driver"),
        "stderr: {}",
        String::from_utf8_lossy(&drv_out.stderr)
    );
}

#[test]
fn relative_and_nested_project_paths_across_subcommands() {
    let rpcql = rpcql_bin();
    let root = TempDir::new("rel_paths");

    // `init` into a deeply nested relative nonexistent directory.
    let init_out = run_cmd(
        &rpcql,
        root.path(),
        &["init", "a/b/svc", "--dialect", "sqlite", "--lang", "rust"],
    );
    assert_ok(&init_out, "nested init");
    let svc = root.path().join("a/b/svc");
    assert!(svc.join("rpcql.toml").is_file());

    // Populate schema, entry with nested import, and suite test.
    write_file(
        &svc.join("schema.sql"),
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);\n",
    );
    write_file(
        &svc.join("rpcql/catalog/read.rpcql"),
        "query get_item(id: int) { schema::items.filter(\\i -> i.id == id).map(\\i -> { id: i.id, name: i.name }).first() }\n",
    );
    write_file(
        &svc.join("rpcql/queries.rpcql"),
        "import catalog::read;\n",
    );
    write_file(
        &svc.join("rpcql/catalog_test.rpcql"),
        "import catalog::read::get_item;\nsuite cat {\n  db s { items { { id: 1, name: \"x\" } } }\n  test found() using s { assert_eq(get_item(1), { id: 1, name: \"x\" }); }\n}\n",
    );

    // Run from a deeply nested subdirectory inside the project (upward discovery).
    let deep_cwd = svc.join("rpcql/catalog");
    write_file(&deep_cwd.join("args.json"), "{\"id\": 1}");
    assert_ok(&run_cmd(&rpcql, &deep_cwd, &["check"]), "deep check");
    assert_ok(&run_cmd(&rpcql, &deep_cwd, &["gen"]), "deep gen");
    assert_ok(&run_cmd(&rpcql, &deep_cwd, &["gen", "--check"]), "deep gen --check");
    assert_ok(&run_cmd(&rpcql, &deep_cwd, &["test"]), "deep test");
    let exp = run_cmd(
        &rpcql,
        &deep_cwd,
        &["explain", "catalog::read::get_item", "--args-file", "args.json", "--sql-only"],
    );
    assert_ok(&exp, "deep explain with relative args-file");
    assert!(String::from_utf8_lossy(&exp.stdout).contains("SELECT"));

    // Run from a sibling directory using relative `--config`.
    let sibling_cwd = root.path().join("a/other/caller");
    fs::create_dir_all(&sibling_cwd).unwrap();
    assert_ok(
        &run_cmd(&rpcql, &sibling_cwd, &["--config", "../../b/svc/rpcql.toml", "check"]),
        "sibling --config check",
    );
    assert_ok(
        &run_cmd(&rpcql, &sibling_cwd, &["--config", "../../b/svc/rpcql.toml", "gen", "--check"]),
        "sibling --config gen --check",
    );
    assert_ok(
        &run_cmd(&rpcql, &sibling_cwd, &["--config", "../../b/svc/rpcql.toml", "test"]),
        "sibling --config test",
    );
}

#[test]
fn rpcql_test_with_bare_root_entry_does_not_duplicate_suites() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("bare_entry_test");
    write_file(&dir.path().join("schema.sql"), "CREATE TABLE t (id INTEGER PRIMARY KEY);\n");
    write_file(
        &dir.path().join("queries.rpcql"),
        "suite root_s {\n  db s {}\n  test one() using s { assert_eq(1, 1); }\n}\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"queries.rpcql\"\n",
    );

    let out = run_cmd(&rpcql, dir.path(), &["test"]);
    assert_ok(&out, "rpcql test bare entry");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "expected 1 passed (no duplication when `rpcql` resolves bare entry), got:\n{stdout}"
    );
}

#[test]
#[ignore = "BUG: `rpcql gen` detect_go_import_path does not normalize `..` in relative `codegen.out`, emitting invalid Go import path containing `..`"]
fn go_import_prefix_normalizes_parent_segments_in_relative_out_dir() {
    let rpcql = rpcql_bin();
    let root = TempDir::new("go_dotdot");
    write_file(&root.path().join("go.mod"), "module example.com/myrepo\n\ngo 1.22\n");
    let sub = root.path().join("services/api");
    write_file(&sub.join("schema.sql"), "CREATE TABLE t (id INTEGER PRIMARY KEY);\n");
    write_file(
        &sub.join("rpcql/types.rpcql"),
        "struct Shared { id: int }\n",
    );
    write_file(
        &sub.join("rpcql/queries.rpcql"),
        "import types::Shared;\nquery q(s: Shared) { schema::t.filter(\\r -> r.id == s.id).map(\\r -> { id: r.id }) }\n",
    );
    write_file(
        &sub.join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n\
         [codegen]\nlang = \"go\"\nout = \"../gen/rpcql\"\n",
    );

    assert_ok(&run_cmd(&rpcql, &sub, &["gen"]), "go gen with ../ out");
    let generated = concat_tree_text(&collect_tree(&root.path().join("services/gen/rpcql")));
    assert!(
        generated.contains("\"example.com/myrepo/services/gen/rpcql/types\""),
        "expected normalized Go import path without `..`, got:\n{generated}"
    );
    assert!(
        !generated.contains("/../"),
        "Go import path must not contain `/../`:\n{generated}"
    );
}

#[test]
#[ignore = "BUG: `rpcql test` passes `--ddl` even when `schema` is a `.json` file, causing a confusing SQL syntax error instead of a clear schema.json unsupported message"]
fn rpcql_test_with_schema_json_reports_clear_error_instead_of_sql_parse_error() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("test_schema_json");
    write_file(
        &dir.path().join("schema.json"),
        "{\"format_version\": 0, \"tables\": {}}\n",
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "suite s { db d {} test t() using d { assert_eq(1, 1); } }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.json\"\nentry = \"rpcql/queries.rpcql\"\n",
    );

    let out = run_cmd(&rpcql, dir.path(), &["test"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("schema.json") || stderr.contains("DDL") || stderr.contains("SQL"),
        "expected clear error explaining `rpcql test` requires SQL DDL (not schema.json), got:\n{stderr}"
    );
    assert!(
        !stderr.contains("unrecognized token") && !stderr.contains("failed to execute sqlite DDL"),
        "should not feed JSON into SQLite DDL parser:\n{stderr}"
    );
}

#[test]
fn schema_json_works_end_to_end_across_check_gen_and_explain() {
    let rpcql = rpcql_bin();
    let dir = TempDir::new("schema_json_e2e");
    write_file(
        &dir.path().join("schema.json"),
        r#"{
  "format_version": 0,
  "tables": {
    "notes": {
      "name": "notes",
      "columns": {
        "id": { "Scalar": "int" },
        "body": { "Scalar": "text" }
      }
    }
  }
}
"#,
    );
    write_file(
        &dir.path().join("rpcql/queries.rpcql"),
        "query list_notes(min_id: int) { schema::notes.filter(\\n -> n.id >= min_id).map(\\n -> { id: n.id, body: n.body }) }\n",
    );
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"schema.json\"\nentry = \"rpcql/queries.rpcql\"\n[codegen]\nlang = \"rust\"\nout = \"out\"\n",
    );

    assert_ok(&run_cmd(&rpcql, dir.path(), &["check"]), "check with schema.json");
    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen"]), "gen with schema.json");
    assert_ok(&run_cmd(&rpcql, dir.path(), &["gen", "--check"]), "gen --check with schema.json");
    let exp = run_cmd(
        &rpcql,
        dir.path(),
        &["explain", "list_notes", "--args", "[1]", "--sql-only"],
    );
    assert_ok(&exp, "explain --sql-only with schema.json");
    assert!(String::from_utf8_lossy(&exp.stdout).contains("SELECT"));
}

#[test]
fn rich_generated_python_and_go_parse_cleanly_across_all_dialects() {
    let rpcql = rpcql_bin();
    for &dialect in ALL_DIALECTS {
        // Python syntax check via `python3 -m ast` (stdlib, offline).
        let py_dir = TempDir::new(&format!("parse_py_{dialect}"));
        write_rich_project(py_dir.path(), dialect, false);
        write_file(
            &py_dir.path().join("rpcql.toml"),
            &format!(
                "dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[codegen]\nlang = \"python\"\nout = \"out\"\n"
            ),
        );
        assert_ok(&run_cmd(&rpcql, py_dir.path(), &["gen"]), &format!("py gen ({dialect})"));
        let py_tree = collect_tree(&py_dir.path().join("out"));
        for rel in py_tree.keys().filter(|k| k.ends_with(".py")) {
            let full = py_dir.path().join("out").join(rel);
            let check = Command::new("python3")
                .args([
                    "-c",
                    "import ast, pathlib, sys; ast.parse(pathlib.Path(sys.argv[1]).read_text(), filename=sys.argv[1])",
                ])
                .arg(&full)
                .output()
                .expect("python3 must be available");
            assert_ok(&check, &format!("python ast.parse ({dialect}/{rel})"));
        }

        // Go syntax check via `gofmt -e` (stdlib, offline).
        let go_dir = TempDir::new(&format!("parse_go_{dialect}"));
        write_rich_project(go_dir.path(), dialect, false);
        write_file(
            &go_dir.path().join("go.mod"),
            "module example.com/syntaxcheck\n\ngo 1.22\n",
        );
        write_file(
            &go_dir.path().join("rpcql.toml"),
            &format!(
                "dialect = \"{dialect}\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n[codegen]\nlang = \"go\"\nout = \"out\"\n"
            ),
        );
        assert_ok(&run_cmd(&rpcql, go_dir.path(), &["gen"]), &format!("go gen ({dialect})"));
        let go_tree = collect_tree(&go_dir.path().join("out"));
        for rel in go_tree.keys().filter(|k| k.ends_with(".go")) {
            let full = go_dir.path().join("out").join(rel);
            let check = Command::new("gofmt")
                .arg("-e")
                .arg(&full)
                .output()
                .expect("gofmt must be available");
            assert_ok(&check, &format!("gofmt -e ({dialect}/{rel})"));
            assert!(
                check.stderr.is_empty(),
                "gofmt -e reported syntax errors on {dialect}/{rel}:\n{}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }
}

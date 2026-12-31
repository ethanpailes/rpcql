use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn rpcqlc_bin() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap();
    let bin = workspace_root.join("target").join("debug").join("rpcqlc");
    assert!(
        bin.exists(),
        "expected `{}` to exist; run `cargo build -p rpcqlc` first",
        bin.display()
    );
    bin
}

fn rpcql_gen_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql-gen"))
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rpcql_gen_int_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn generates_sqlite_rust_client_with_embedded_module_and_recursive_enum() {
    let dir = TempDir::new("sqlite");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("orders.rpcql");
    let out = dir.0.join("orders_client.rs");

    fs::write(
        &ddl,
        "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

/// Recursive arithmetic expression.
enum Expr {
    Lit(int),
    Add(Expr, Expr),
}

enum SortBy { Name, IdDesc }

struct Filter {
    sort: SortBy,
    limit: Maybe<int>,
    expr: Expr,
}

fn eval_expr(e: Expr) -> int {
    match e {
        Expr::Lit(n) => n,
        Expr::Add(a, b) => eval_expr(a) + eval_expr(b),
    }
}

/// Fetch matching items.
query list_items(f: Filter) {
    let min_id = eval_expr(f.expr);
    let q = items.filter(\i -> i.id >= min_id).map(\i -> { id: i.id, name: i.name, note: i.note });
    let sorted = match f.sort {
        SortBy::Name => q.sort(:name asc),
        SortBy::IdDesc => q.sort(:id desc),
    };
    if let n = f.limit {
        sorted.limit(n)
    } else {
        sorted
    }
}
"#,
    )
    .unwrap();

    let res = Command::new(rpcql_gen_bin())
        .arg(&src)
        .args([
            "--lang",
            "rust",
            "--dialect",
            "sqlite",
            "--ddl",
            ddl.to_str().unwrap(),
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        res.status.success(),
        "rpcql-gen failed:\n{}",
        String::from_utf8_lossy(&res.stderr)
    );

    let code = fs::read_to_string(&out).unwrap();
    assert!(code.contains("const __RPCQL_MODULE_JSON: &str = r#\""));
    assert!(code.contains("pub struct OrdersClient<'a>"));
    assert!(code.contains("Add(Box<Expr>, Box<Expr>)"));
    assert!(code.contains("/// Fetch matching items."));
    assert!(code.contains("pub fn list_items(&self, f: Filter) -> Result<Vec<ListItemsRow>, Error>"));
    assert!(code.contains("pub note: Option<String>,"));
}

#[test]
fn generates_postgres_clients_for_all_drivers_config_and_versioned_schema() {
    let dir = TempDir::new("pg");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("catalog.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");
    let sql_out = dir.0.join("catalog.sql");

    fs::write(
        &ddl,
        r#"
CREATE TABLE events (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL,
    amount NUMERIC(10, 2) NOT NULL,
    span INTERVAL NOT NULL,
    at TIMESTAMPTZ NOT NULL,
    payload JSONB NOT NULL,
    src_ip INET NOT NULL
);
"#,
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::events;

struct Req {
    min_amount: numeric,
}

query find_event(id: uuid, req: Req, span: interval, src_ip: inet) {
    events
        .filter(\e -> e.id == id && e.amount >= req.min_amount && e.span == span && e.src_ip == src_ip)
        .map(\e -> { id: e.id, kind: e.kind, span: e.span, at: e.at, payload: e.payload })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        r#"
[rust]
client_name = "EventsApi"

[rust.postgres.types]
numeric = "String"
timestamptz = "time::OffsetDateTime"
"#,
    )
    .unwrap();

    for (driver, expected_sig, expected_call) in [
        (
            "tokio-postgres",
            "pub struct EventsApi<'a, C: tokio_postgres::GenericClient>",
            "self.client.query(__SQL, &[",
        ),
        (
            "postgres",
            "pub struct EventsApi<'a, C: postgres::GenericClient>",
            "pub fn find_event(&mut self,",
        ),
        (
            "sqlx",
            "pub struct EventsApi<'a> {\n    pool: &'a sqlx::PgPool,",
            "sqlx::query(__SQL)",
        ),
    ] {
        let out = dir.0.join(format!("{driver}.rs"));
        let mut cmd = Command::new(rpcql_gen_bin());
        cmd.arg(&src).args([
            "--dialect",
            "postgres",
            "--driver",
            driver,
            "--ddl",
            ddl.to_str().unwrap(),
            "--config",
            cfg.to_str().unwrap(),
            "--pg-versioned",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
        ]);
        if driver == "tokio-postgres" {
            cmd.args(["--pg-sql-out", sql_out.to_str().unwrap()]);
        }
        let res = cmd.output().unwrap();
        assert!(
            res.status.success(),
            "rpcql-gen ({driver}) failed:\n{}",
            String::from_utf8_lossy(&res.stderr)
        );
        let code = fs::read_to_string(&out).unwrap();
        assert!(code.contains(expected_sig), "{driver}:\n{code}");
        assert!(code.contains(expected_call), "{driver}:\n{code}");
        assert!(code.contains("id: uuid::Uuid"));
        assert!(code.contains("pub min_amount: String"));
        assert!(code.contains("pub at: time::OffsetDateTime"));
        assert!(code.contains("pub payload: serde_json::Value"));
        assert!(code.contains("src_ip: std::net::IpAddr"));
        assert!(code.contains("CAST(CAST($3 AS TEXT) AS INTERVAL)"));
        assert!(code.contains("CAST(\\\"span\\\" AS TEXT) AS \\\"span\\\""));
        assert!(code.contains("FROM \\\"rpcql_"));
    }

    let sql = fs::read_to_string(&sql_out).unwrap();
    assert!(sql.contains("CREATE SCHEMA IF NOT EXISTS \"rpcql_"));
    assert!(sql.contains("find_event"));
}

#[test]
fn accepts_pregenerated_interface_json_and_rejects_bad_version() {
    let dir = TempDir::new("iface");
    let iface = dir.0.join("bad.json");
    fs::write(
        &iface,
        r#"{"format_version": 99, "dialect": "postgres", "content_hash": "000000000000", "queries": []}"#,
    )
    .unwrap();
    let res = Command::new(rpcql_gen_bin())
        .args(["--interface-json", iface.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("format_version 99"));
}

#[test]
fn generates_go_clients_for_postgres_and_sqlite_with_enums_and_modify() {
    let dir = TempDir::new("go");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");

    fs::write(
        &ddl,
        "CREATE TABLE items (id UUID PRIMARY KEY, name TEXT NOT NULL, note TEXT);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

enum Sort { Name, Id }

enum Patch<T> {
    Keep,
    Set(T),
}

struct Filter {
    tags: List<text>,
    sort: Sort,
    note_patch: Patch<Maybe<text>>,
}

query find(f: Filter, ids: List<uuid>) {
    items.filter(\r -> r.id in ids).map(\r -> { id: r.id, name: r.name })
}

modify add_item(id: uuid, name: text) {
    items.insert({ id: id, name: name })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        "[go.postgres.types]\nuuid = \"github.com/google/uuid.UUID\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args(["--lang", "go", "--rpcqlc", rpcqlc_bin().to_str().unwrap()])
            .args(["--ddl", ddl.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let pgx = run(&["--dialect", "postgres", "--config", cfg.to_str().unwrap()]);
    assert!(pgx.starts_with("// Code generated by rpcql-gen"));
    assert!(pgx.contains("package items"));
    assert!(pgx.contains("\"github.com/google/uuid\""));
    assert!(pgx.contains("\"github.com/jackc/pgx/v5\""));
    assert!(pgx.contains("type Sort string"));
    assert!(pgx.contains("SortName Sort = \"Name\""));
    assert!(pgx.contains("type Patch[T any] interface"));
    assert!(pgx.contains("func (v Filter) MarshalJSON()"));
    assert!(pgx.contains("func (c *Client) AddItem(ctx context.Context, id uuid.UUID, name string) (zero int64, err error)"));

    let dbsql = run(&["--dialect", "postgres", "--driver", "database-sql"]);
    assert!(dbsql.contains("\"database/sql\""));
    assert!(dbsql.contains("formatPgArray"));
    assert!(dbsql.contains("CAST($1 AS JSONB)"));

    let sqlite_src = dir.0.join("sqlite_items.rpcql");
    let sqlite_ddl = dir.0.join("sqlite_schema.sql");
    fs::write(
        &sqlite_ddl,
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT NOT NULL);",
    )
    .unwrap();
    fs::write(
        &sqlite_src,
        "import schema::items;\nquery all_items() { items.map(\\r -> { id: r.id, name: r.name }) }\nmodify add_item(id: text, name: text) { items.insert({ id: id, name: name }) }\n",
    )
    .unwrap();
    let sqlite_out = Command::new(rpcql_gen_bin())
        .arg(&sqlite_src)
        .args([
            "--lang",
            "go",
            "--dialect",
            "sqlite",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--ddl",
            sqlite_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sqlite_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sqlite_out.stderr)
    );
    let sqlite = String::from_utf8(sqlite_out.stdout).unwrap();
    assert!(sqlite.contains("const rpcqlModuleJSON ="));
    assert!(sqlite.contains("type Executor interface"));
    assert!(sqlite.contains("c.exec.ModCountJSON"));
}

#[test]
fn generates_python_clients_for_postgres_and_sqlite_with_enums_and_modify() {
    let dir = TempDir::new("python");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");

    fs::write(
        &ddl,
        "CREATE TABLE items (id UUID PRIMARY KEY, name TEXT NOT NULL, note TEXT, raw BYTEA, meta JSONB);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

enum Sort { NameAsc, IdDesc }

enum Patch<T> {
    Keep,
    Set(T),
}

struct Filter {
    tags: List<text>,
    sort: Sort,
    note_patch: Patch<Maybe<text>>,
}

/// Find items by ID.
query find(f: Filter, ids: List<uuid>, extra: Maybe<jsonb>) {
    items.filter(\r -> r.id in ids).map(\r -> { id: r.id, name: r.name, raw: r.raw, meta: r.meta })
}

modify add_item(id: uuid, name: text) {
    items.insert({ id: id, name: name })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        "[python.postgres.types]\nuuid = \"uuid.UUID\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args(["--lang", "python", "--rpcqlc", rpcqlc_bin().to_str().unwrap()])
            .args(["--ddl", ddl.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let sync_pg = run(&["--dialect", "postgres", "--config", cfg.to_str().unwrap()]);
    assert!(sync_pg.starts_with("# @generated by rpcql-gen"));
    assert!(sync_pg.contains("from __future__ import annotations"));
    assert!(sync_pg.contains("import uuid"));
    assert!(sync_pg.contains("class Sort(str, Enum):"));
    assert!(sync_pg.contains("NAME_ASC = \"NameAsc\""));
    assert!(sync_pg.contains("ID_DESC = \"IdDesc\""));
    assert!(sync_pg.contains("class PatchKeep:"));
    assert!(sync_pg.contains("class PatchSet(Generic[T]):"));
    assert!(sync_pg.contains("Patch: TypeAlias = PatchKeep | PatchSet[T]"));
    assert!(sync_pg.contains("class ItemsClient:"));
    assert!(sync_pg.contains("def add_item(self, id: uuid.UUID, name: str) -> int:"));
    assert!(sync_pg.contains("CAST(%s AS JSONB)"));
    assert!(sync_pg.contains("bytes(_rpcql_row["));

    let default_pg = run(&["--dialect", "postgres", "--pg-versioned"]);
    assert!(default_pg.contains("CAST(CAST(%s AS TEXT[]) AS UUID[])"));
    assert!(default_pg.contains("CAST(\\\"id\\\" AS TEXT) AS \\\"id\\\""));
    assert!(default_pg.contains("FROM \\\"rpcql_"));

    let async_pg = run(&["--dialect", "postgres", "--driver", "psycopg-async"]);
    assert!(async_pg.contains("class AsyncConnection(Protocol):"));
    assert!(async_pg.contains("async def find("));
    assert!(async_pg.contains("async with self._conn.cursor() as _rpcql_cur:"));
    assert!(async_pg.contains("await _rpcql_cur.execute("));

    let sqlite_src = dir.0.join("sqlite_items.rpcql");
    let sqlite_ddl = dir.0.join("sqlite_schema.sql");
    fs::write(
        &sqlite_ddl,
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT NOT NULL, data BLOB);",
    )
    .unwrap();
    fs::write(
        &sqlite_src,
        "import schema::items;\nquery all_items() { items.map(\\r -> { id: r.id, name: r.name, data: r.data }) }\nmodify add_item(id: text, name: text, data: Maybe<blob>) { items.insert({ id: id, name: name, data: data }) }\n",
    )
    .unwrap();
    let sqlite_out = Command::new(rpcql_gen_bin())
        .arg(&sqlite_src)
        .args([
            "--lang",
            "python",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--ddl",
            sqlite_ddl.to_str().unwrap(),
        ])
        .args(["--dialect", "sqlite"])
        .output()
        .unwrap();
    assert!(
        sqlite_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sqlite_out.stderr)
    );
    let sqlite = String::from_utf8(sqlite_out.stdout).unwrap();
    assert!(sqlite.contains("_RPCQL_MODULE_JSON: str ="));
    assert!(sqlite.contains("class Executor(Protocol):"));
    assert!(sqlite.contains("self._executor.mod_count_json"));
    assert!(sqlite.contains("_base64.b64decode("));
}

#[test]
fn generates_java_clients_for_postgres_and_sqlite_with_enums_and_modify() {
    let dir = TempDir::new("java");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");

    fs::write(
        &ddl,
        "CREATE TABLE items (id UUID PRIMARY KEY, name TEXT NOT NULL, note TEXT, raw BYTEA, meta JSONB);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

enum Sort { NameAsc, IdDesc }

enum Patch<T> {
    Keep,
    Set(T),
}

struct Filter {
    tags: List<text>,
    sort: Sort,
    note_patch: Patch<Maybe<text>>,
}

/// Find items by ID.
query find(f: Filter, ids: List<uuid>, extra: Maybe<jsonb>) {
    items.filter(\r -> r.id in ids).map(\r -> { id: r.id, name: r.name, raw: r.raw, meta: r.meta })
}

modify add_item(id: uuid, name: text) {
    items.insert({ id: id, name: name })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        "[java]\npackage_name = \"com.example.rpcql\"\n\n[java.postgres.types]\nuuid = \"java.util.UUID\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args(["--lang", "java", "--rpcqlc", rpcqlc_bin().to_str().unwrap()])
            .args(["--ddl", ddl.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let custom_pg = run(&["--dialect", "postgres", "--config", cfg.to_str().unwrap()]);
    assert!(custom_pg.starts_with("// @generated by rpcql-gen"));
    assert!(custom_pg.contains("package com.example.rpcql;"));
    assert!(custom_pg.contains("public final class ItemsClient"));
    assert!(custom_pg.contains("public enum Sort"));
    assert!(custom_pg.contains("NAME_ASC(\"NameAsc\")"));
    assert!(custom_pg.contains("public sealed interface Patch<T> permits Patch.Keep, Patch.Set"));
    assert!(custom_pg.contains("public long addItem(java.util.UUID id, String name) throws SQLException"));
    assert!(custom_pg.contains("CAST(? AS JSONB)"));

    let default_pg = run(&["--dialect", "postgres", "--pg-versioned"]);
    assert!(default_pg.contains("package rpcql;"));
    assert!(default_pg.contains("CAST(CAST(? AS TEXT[]) AS UUID[])"));
    assert!(default_pg.contains("CAST(\\\"id\\\" AS TEXT) AS \\\"id\\\""));
    assert!(default_pg.contains("FROM \\\"rpcql_"));

    let sqlite_src = dir.0.join("sqlite_items.rpcql");
    let sqlite_ddl = dir.0.join("sqlite_schema.sql");
    fs::write(
        &sqlite_ddl,
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT NOT NULL, data BLOB);",
    )
    .unwrap();
    fs::write(
        &sqlite_src,
        "import schema::items;\nquery all_items() { items.map(\\r -> { id: r.id, name: r.name, data: r.data }) }\nmodify add_item(id: text, name: text, data: Maybe<blob>) { items.insert({ id: id, name: name, data: data }) }\n",
    )
    .unwrap();
    let sqlite_out = Command::new(rpcql_gen_bin())
        .arg(&sqlite_src)
        .args([
            "--lang",
            "java",
            "--dialect",
            "sqlite",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--ddl",
            sqlite_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sqlite_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sqlite_out.stderr)
    );
    let sqlite = String::from_utf8(sqlite_out.stdout).unwrap();
    assert!(sqlite.contains("import rpcqlsqlite.Executor;"));
    assert!(sqlite.contains("buildModuleJson()"));
    assert!(sqlite.contains("executor.modCountJson"));
    assert!(sqlite.contains("decodeBase64("));
}

#[test]
fn generates_kotlin_clients_for_postgres_and_sqlite_with_enums_and_modify() {
    let dir = TempDir::new("kotlin");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");

    fs::write(
        &ddl,
        "CREATE TABLE items (id UUID PRIMARY KEY, name TEXT NOT NULL, note TEXT, raw BYTEA, meta JSONB);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

enum Sort { NameAsc, IdDesc }

enum Patch<T> {
    Keep,
    Set(T),
}

struct Filter {
    tags: List<text>,
    sort: Sort,
    note_patch: Patch<Maybe<text>>,
}

/// Find items by ID.
query find(f: Filter, ids: List<uuid>, extra: Maybe<jsonb>) {
    items.filter(\r -> r.id in ids).map(\r -> { id: r.id, name: r.name, raw: r.raw, meta: r.meta })
}

modify add_item(id: uuid, name: text) {
    items.insert({ id: id, name: name })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        "[kotlin]\npackage_name = \"com.example.rpcql\"\n\n[kotlin.postgres.types]\nuuid = \"java.util.UUID\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args(["--lang", "kotlin", "--rpcqlc", rpcqlc_bin().to_str().unwrap()])
            .args(["--ddl", ddl.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let custom_pg = run(&["--dialect", "postgres", "--config", cfg.to_str().unwrap()]);
    assert!(custom_pg.starts_with("// @generated by rpcql-gen"));
    assert!(custom_pg.contains("package com.example.rpcql"));
    assert!(custom_pg.contains("class ItemsClient(private val conn: Connection)"));
    assert!(custom_pg.contains("enum class Sort(val wireValue: String)"));
    assert!(custom_pg.contains("NAME_ASC(\"NameAsc\"),"));
    assert!(custom_pg.contains("sealed interface Patch<out T>"));
    assert!(custom_pg.contains("data object Keep : Patch<Nothing>"));
    assert!(custom_pg.contains("data class Set<out T>(val value: T) : Patch<T>"));
    assert!(custom_pg.contains("fun addItem(id: java.util.UUID, name: String): Long"));
    assert!(custom_pg.contains("CAST(? AS JSONB)"));

    let default_pg = run(&["--dialect", "postgres", "--pg-versioned"]);
    assert!(default_pg.contains("package rpcql"));
    assert!(default_pg.contains("CAST(CAST(? AS TEXT[]) AS UUID[])"));
    assert!(default_pg.contains("CAST(\\\"id\\\" AS TEXT) AS \\\"id\\\""));
    assert!(default_pg.contains("FROM \\\"rpcql_"));

    let sqlite_src = dir.0.join("sqlite_items.rpcql");
    let sqlite_ddl = dir.0.join("sqlite_schema.sql");
    fs::write(
        &sqlite_ddl,
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT NOT NULL, data BLOB);",
    )
    .unwrap();
    fs::write(
        &sqlite_src,
        "import schema::items;\nquery all_items() { items.map(\\r -> { id: r.id, name: r.name, data: r.data }) }\nmodify add_item(id: text, name: text, data: Maybe<blob>) { items.insert({ id: id, name: name, data: data }) }\n",
    )
    .unwrap();
    let sqlite_out = Command::new(rpcql_gen_bin())
        .arg(&sqlite_src)
        .args([
            "--lang",
            "kotlin",
            "--dialect",
            "sqlite",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--ddl",
            sqlite_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sqlite_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sqlite_out.stderr)
    );
    let sqlite = String::from_utf8(sqlite_out.stdout).unwrap();
    assert!(sqlite.contains("import rpcqlsqlite.Executor"));
    assert!(sqlite.contains("val MODULE_JSON: String = buildString("));
    assert!(sqlite.contains("executor.modCountJson"));
    assert!(sqlite.contains("decodeBase64Nullable("));
}

#[test]
fn generates_typescript_clients_for_postgres_and_sqlite_with_enums_and_modify() {
    let dir = TempDir::new("ts");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let cfg = dir.0.join("rpcql-gen.toml");

    fs::write(
        &ddl,
        "CREATE TABLE items (id UUID PRIMARY KEY, name TEXT NOT NULL, count BIGINT, raw BYTEA, meta JSONB);",
    )
    .unwrap();
    fs::write(
        &src,
        r#"
import schema::items;

enum Sort { NameAsc, IdDesc }

enum Patch<T> {
    Keep,
    Set(T),
}

struct Filter {
    tags: List<text>,
    sort: Sort,
    note_patch: Patch<Maybe<text>>,
}

/// Find items by ID.
query find(f: Filter, ids: List<uuid>, extra: Maybe<jsonb>) {
    items.filter(\r -> r.id in ids).map(\r -> { id: r.id, name: r.name, count: r.count, raw: r.raw, meta: r.meta })
}

modify add_item(id: uuid, name: text) {
    items.insert({ id: id, name: name })
}
"#,
    )
    .unwrap();
    fs::write(
        &cfg,
        "[typescript.postgres.types]\nint = \"bigint\"\n",
    )
    .unwrap();

    let run = |args: &[&str]| {
        let out = Command::new(rpcql_gen_bin())
            .arg(&src)
            .args(["--lang", "typescript", "--rpcqlc", rpcqlc_bin().to_str().unwrap()])
            .args(["--ddl", ddl.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let custom_pg = run(&["--dialect", "postgres", "--config", cfg.to_str().unwrap()]);
    assert!(custom_pg.starts_with("// @generated by rpcql-gen"));
    assert!(custom_pg.contains("export const Sort = {"));
    assert!(custom_pg.contains("export type Sort = (typeof Sort)[keyof typeof Sort];"));
    assert!(custom_pg.contains("export type Patch<T> ="));
    assert!(custom_pg.contains("| \"Keep\""));
    assert!(custom_pg.contains("| { readonly Set: T }"));
    assert!(custom_pg.contains("export class ItemsClient"));
    assert!(custom_pg.contains("readonly #db: Queryable;"));
    assert!(custom_pg.contains("BigInt(_rpcqlRow[\"count\"]"));
    assert!(custom_pg.contains("CAST($1 AS JSONB)"));
    assert!(custom_pg.contains("CAST(CAST($2 AS TEXT[]) AS UUID[])"));
    assert!(custom_pg.contains("AS \\\"__count\\\""));

    let default_pg = run(&["--dialect", "postgres", "--pg-versioned"]);
    assert!(default_pg.contains("Number(_rpcqlRow[\"count\"])"));
    assert!(default_pg.contains("FROM \\\"rpcql_"));

    let sqlite_src = dir.0.join("sqlite_items.rpcql");
    let sqlite_ddl = dir.0.join("sqlite_schema.sql");
    fs::write(
        &sqlite_ddl,
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT NOT NULL, data BLOB);",
    )
    .unwrap();
    fs::write(
        &sqlite_src,
        "import schema::items;\nquery all_items() { items.map(\\r -> { id: r.id, name: r.name, data: r.data }) }\nmodify add_item(id: text, name: text, data: Maybe<blob>) { items.insert({ id: id, name: name, data: data }) }\n",
    )
    .unwrap();
    let sqlite_out = Command::new(rpcql_gen_bin())
        .arg(&sqlite_src)
        .args([
            "--lang",
            "typescript",
            "--dialect",
            "sqlite",
            "--rpcqlc",
            rpcqlc_bin().to_str().unwrap(),
            "--ddl",
            sqlite_ddl.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        sqlite_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sqlite_out.stderr)
    );
    let sqlite = String::from_utf8(sqlite_out.stdout).unwrap();
    assert!(sqlite.contains("export interface Executor"));
    assert!(sqlite.contains("const _RPCQL_MODULE_JSON: string ="));
    assert!(sqlite.contains("this.#executor.modCountJson"));
    assert!(sqlite.contains("_rpcqlDecodeBase64("));
}

#[test]
fn generates_mysql_clients_for_all_six_languages_and_rejects_returning() {
    let dir = TempDir::new("mysql_all");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("items.rpcql");
    let ret_src = dir.0.join("ret_items.rpcql");

    fs::write(
        &ddl,
        "\
CREATE TABLE items (
    id VARCHAR(36) PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    active BOOLEAN NOT NULL DEFAULT TRUE,
    count BIGINT NOT NULL,
    note TEXT
);
",
    )
    .unwrap();
    fs::write(
        &src,
        "\
import schema::items;

enum Patch<T> { Keep, Set(T) }

struct ItemPatch {
    name: Patch<text>,
    note: Patch<Maybe<text>>,
}

query list_items(active_only: bool) {
    var rows = items;
    if active_only {
        rows = rows.filter(\\r -> r.active);
    }
    rows.map(\\r -> { id: r.id, name: r.name, active: r.active, count: r.count, note: r.note })
}

modify add_item(id: text, name: text, count: int) {
    items.insert({ id: id, name: name, count: count })
}

modify patch_item(id: text, patch: ItemPatch) {
    let (set_name, next_name) = match patch.name {
        Patch::Keep => (false, \"\"),
        Patch::Set(v) => (true, v),
    };
    items
        .filter(\\r -> r.id == id)
        .update(\\r -> r {
            name: if set_name { next_name } else { r.name },
        })
}
",
    )
    .unwrap();
    fs::write(
        &ret_src,
        "\
import schema::items;

modify add_returning(id: text, name: text, count: int) {
    items
        .insert({ id: id, name: name, count: count })
        .returning(\\r -> { id: r.id })
}
",
    )
    .unwrap();

    let run = |lang: &str, file: &Path| {
        Command::new(rpcql_gen_bin())
            .arg(file)
            .args([
                "--lang",
                lang,
                "--dialect",
                "mysql",
                "--rpcqlc",
                rpcqlc_bin().to_str().unwrap(),
                "--ddl",
                ddl.to_str().unwrap(),
            ])
            .output()
            .unwrap()
    };

    let rust_out = run("rust", &src);
    assert!(rust_out.status.success(), "rust: {}", String::from_utf8_lossy(&rust_out.stderr));
    let rust = String::from_utf8(rust_out.stdout).unwrap();
    assert!(rust.contains("pub trait MysqlExecutor"));
    assert!(rust.contains("rpcql_mysql::MysqlPlanner"));
    assert!(rust.contains("pub fn verify_schema"));
    assert!(rust.contains("const __RPCQL_MODULE_JSON: &str = r#\""));

    let go_out = run("go", &src);
    assert!(go_out.status.success(), "go: {}", String::from_utf8_lossy(&go_out.stderr));
    let go = String::from_utf8(go_out.stdout).unwrap();
    assert!(go.contains("\"github.com/rpcql/rpcql/go/rpcqlmysql\""));
    assert!(go.contains("type DBTX interface"));
    assert!(go.contains("func (c *Client) VerifySchema(ctx context.Context) error"));
    assert!(go.contains("rpcqlmysql.DefaultPlanner().PlanMod"));

    let py_out = run("python", &src);
    assert!(py_out.status.success(), "python: {}", String::from_utf8_lossy(&py_out.stderr));
    let py = String::from_utf8(py_out.stdout).unwrap();
    assert!(py.contains("import rpcqlmysql as _rpcqlmysql"));
    assert!(py.contains("_rpcqlmysql.qmark_to_pyformat"));
    assert!(py.contains("def verify_schema(self) -> None:"));
    assert!(py.contains("bool(_rpcql_row[0])"));

    let java_out = run("java", &src);
    assert!(java_out.status.success(), "java: {}", String::from_utf8_lossy(&java_out.stderr));
    let java = String::from_utf8(java_out.stdout).unwrap();
    assert!(java.contains("import rpcqlmysql.Planner;"));
    assert!(java.contains("private static String buildModuleJson()"));
    assert!(java.contains("public void verifySchema() throws SQLException"));
    assert!(java.contains("if (_rpcqlPlan == null)"));

    let kt_out = run("kotlin", &src);
    assert!(kt_out.status.success(), "kotlin: {}", String::from_utf8_lossy(&kt_out.stderr));
    let kt = String::from_utf8(kt_out.stdout).unwrap();
    assert!(kt.contains("import rpcqlmysql.Planner"));
    assert!(kt.contains("val MODULE_JSON: String = buildString"));
    assert!(kt.contains("fun verifySchema()"));
    assert!(kt.contains("?: return 0L"));

    let ts_out = run("typescript", &src);
    assert!(ts_out.status.success(), "ts: {}", String::from_utf8_lossy(&ts_out.stderr));
    let ts = String::from_utf8(ts_out.stdout).unwrap();
    assert!(ts.contains("export interface Queryable"));
    assert!(ts.contains("export interface Planner"));
    assert!(ts.contains("async verifySchema(): Promise<void>"));
    assert!(ts.contains("Boolean(_rpcqlRow[\"active\"])"));

    for lang in ["rust", "go", "python", "java", "kotlin", "typescript"] {
        let bad = run(lang, &ret_src);
        assert!(!bad.status.success(), "{lang} unexpectedly accepted .returning(...)");
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            stderr.contains("RETURNING") || stderr.contains("returning"),
            "{lang} unexpected stderr: {stderr}"
        );
    }
}

#[test]
fn generates_composite_and_single_row_query_returns() {
    let dir = TempDir::new("composite_returns");
    let ddl = dir.0.join("schema.sql");
    let src = dir.0.join("queries.rpcql");

    fs::write(&ddl, "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);").unwrap();
    fs::write(
        &src,
        concat!(
            "import schema::items;\n",
            "struct Page {\n",
            "    items: rel { id: int, name: text },\n",
            "    featured: First<{ id: int }>,\n",
            "    label: text,\n",
            "}\n",
            "enum Lookup {\n",
            "    Found(One<{ id: int, name: text }>),\n",
            "    Missing,\n",
            "}\n",
            "query all_items() -> rel { id: int, name: text } {\n",
            "    items.map(\\i -> { id: i.id, name: i.name })\n",
            "}\n",
            "query get_item(id: int) -> First<{ id: int, name: text }> {\n",
            "    items.filter(\\i -> i.id == id).map(\\i -> { id: i.id, name: i.name }).first()\n",
            "}\n",
            "query require_item(id: int) -> One<{ id: int }> {\n",
            "    items.filter(\\i -> i.id == id).map(\\i -> { id: i.id }).one()\n",
            "}\n",
            "query label_for(flag: bool) -> text {\n",
            "    if flag { \"yes\" } else { \"no\" }\n",
            "}\n",
            "query maybe_items(include: bool) -> Maybe<rel { id: int }> {\n",
            "    if include { items.map(\\i -> { id: i.id }) } else { unknown }\n",
            "}\n",
            "query page() -> Page {\n",
            "    Page {\n",
            "        items: items.map(\\i -> { id: i.id, name: i.name }),\n",
            "        featured: items.map(\\i -> { id: i.id }).first(),\n",
            "        label: \"ok\",\n",
            "    }\n",
            "}\n",
            "query lookup(id: int) -> Lookup {\n",
            "    if id > 0 {\n",
            "        Lookup::Found(items.filter(\\i -> i.id == id).map(\\i -> { id: i.id, name: i.name }).one())\n",
            "    } else {\n",
            "        Lookup::Missing\n",
            "    }\n",
            "}\n",
        ),
    )
    .unwrap();

    let dialects = ["sqlite", "postgres", "mysql"];
    let langs = ["rust", "go", "python", "java", "kotlin", "typescript"];

    for dialect in dialects {
        for lang in langs {
            let out = Command::new(rpcql_gen_bin())
                .arg(&src)
                .args(["--dialect", dialect, "--lang", lang, "--ddl"])
                .arg(&ddl)
                .arg("--rpcqlc")
                .arg(rpcqlc_bin())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{lang}/{dialect} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let code = String::from_utf8(out.stdout).unwrap();
            assert!(code.contains("GetItemRow"), "{lang}/{dialect} missing GetItemRow");
            assert!(code.contains("RequireItemRow"), "{lang}/{dialect} missing RequireItemRow");
            assert!(code.contains("Page"), "{lang}/{dialect} missing Page");
            assert!(code.contains("Lookup"), "{lang}/{dialect} missing Lookup");
            assert!(code.contains("AllItemsRow"), "{lang}/{dialect} missing AllItemsRow");

            match (lang, dialect) {
                ("rust", "sqlite") => assert!(code.contains("execute_value"), "rust/sqlite"),
                ("rust", "postgres") => assert!(code.contains("AS _val"), "rust/postgres"),
                ("rust", "mysql") => assert!(code.contains("plan_query_value_json"), "rust/mysql"),
                ("go", "sqlite") => assert!(code.contains("QueryValueJSON"), "go/sqlite"),
                ("go", "postgres") => assert!(code.contains("get_item"), "go/postgres"),
                ("go", "mysql") => assert!(code.contains("PlanQueryValueJSON"), "go/mysql"),
                ("python", "sqlite") => assert!(code.contains("query_value_json"), "python/sqlite"),
                ("python", "postgres") => assert!(code.contains("get_item"), "python/postgres"),
                ("python", "mysql") => {
                    assert!(code.contains("plan_query_value_json"), "python/mysql");
                }
                ("java", "sqlite") => assert!(code.contains("queryValueJson"), "java/sqlite"),
                ("java", "postgres") => assert!(code.contains("get_item"), "java/postgres"),
                ("java", "mysql") => assert!(code.contains("planQueryValueJson"), "java/mysql"),
                ("kotlin", "sqlite") => assert!(code.contains("queryValueJson"), "kotlin/sqlite"),
                ("kotlin", "postgres") => assert!(code.contains("get_item"), "kotlin/postgres"),
                ("kotlin", "mysql") => {
                    assert!(code.contains("planQueryValueJson"), "kotlin/mysql");
                }
                ("typescript", "sqlite") => {
                    assert!(code.contains("queryValueJson"), "typescript/sqlite");
                }
                ("typescript", "postgres") => {
                    assert!(code.contains("get_item"), "typescript/postgres");
                }
                ("typescript", "mysql") => {
                    assert!(code.contains("planQueryValue"), "typescript/mysql");
                }
                _ => unreachable!(),
            }
        }
    }
}
